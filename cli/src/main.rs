//! WatchBridge CLI: sign and install an IPA (with Apple Watch companion)
//! to a USB-connected iPhone + paired Apple Watch, without any GUI.
//!
//! Usage:
//!   watchbridge-cli prepare            Pair with the Watch and reveal the
//!                                      Developer Mode switch if needed.
//!   watchbridge-cli install <ipa>      Log in, sign, install to iPhone+Watch.
//!   watchbridge-cli devices            List USB devices seen by usbmuxd.
//!
//! Options (anywhere): --anisette <url>  Anisette server (default
//! https://new.ani.sidestore.io). Environment: WATCHBRIDGE_ANISETTE,
//! WATCHBRIDGE_APPLE_ID.

mod watch_setup;

use std::{
    io::{BufRead, Write},
    path::PathBuf,
    sync::Arc,
};

use futures::FutureExt;
use idevice::{
    provider::UsbmuxdProvider,
    usbmuxd::{Connection, UsbmuxdAddr, UsbmuxdConnection},
};
use isideload::{
    anisette::{AnisetteClientInfo, remote_v3::RemoteV3AnisetteProvider},
    auth::apple_account::{AppleAccount, TwoFactorCallbackParams, TwoFactorCallbackResponse},
    dev::developer_session::DeveloperSession,
    sideload::{
        SideloaderBuilder,
        builder::MaxCertsBehavior,
        progress::{InstallProgress, InstallStage},
    },
    util::fs_storage::FsStorage,
};

type BoxError = Box<dyn std::error::Error + Send + Sync>;

fn storage_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("WATCHBRIDGE_DATA_DIR") {
        return PathBuf::from(dir);
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    PathBuf::from(home).join(".local/share/watchbridge-cli")
}

fn make_storage() -> FsStorage {
    let dir = storage_dir();
    let _ = std::fs::create_dir_all(&dir);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    }
    FsStorage::new(dir)
}

fn prompt(label: &str) -> String {
    print!("{label}");
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    let _ = std::io::stdin().lock().read_line(&mut line);
    line.trim().to_string()
}

// Match the GUI's interactive sign-in identity (iLoader v2.4.5 alignment).
fn interactive_client_identity() -> AnisetteClientInfo {
    AnisetteClientInfo {
        client_info:
            "<MacBookPro17,1> <Mac OS X;27.2.1;26B131> <com.apple.AuthKit/1 (com.apple.akd/1.0)>"
                .into(),
        user_agent: "akd/1.0 CFNetwork/3896.200.61 Darwin/27.2.0".into(),
    }
}

fn fallback_client_identity() -> AnisetteClientInfo {
    AnisetteClientInfo {
        client_info: "<Mac15,7> <macOS;27.0;26A428> <com.apple.AuthKit/1 (com.apple.akd/1.0)>"
            .into(),
        user_agent: "akd/1.0 CFNetwork/811.5.4".into(),
    }
}

async fn two_factor(params: TwoFactorCallbackParams) -> Result<TwoFactorCallbackResponse, rootcause::Report> {
    if let Some(err) = &params.last_error {
        eprintln!("上一次验证失败: {err}");
    }
    println!("需要双重认证。");
    if params.sms || params.unknown {
        if !params.numbers.is_empty() {
            println!("可用的受信任电话号码:");
            for (i, n) in params.numbers.iter().enumerate() {
                println!("  [{}] {} (尾号 {})", i + 1, n.number_with_dial_code, n.last_two_digits);
            }
            println!("输入 6 位验证码直接提交；或输入 sms<序号> 发送短信（如 sms1）；或输入 device 把验证码发到受信任设备；输入 abort 取消。");
        } else {
            println!("输入 6 位验证码直接提交；或输入 device 把验证码发到受信任设备；输入 abort 取消。");
        }
    } else {
        println!("验证码已发送到你的受信任设备。输入 6 位验证码；输入 resend 重发；输入 abort 取消。");
    }
    loop {
        let input = prompt("验证码/指令: ");
        let lower = input.to_lowercase();
        if lower == "abort" || lower == "q" {
            return Ok(TwoFactorCallbackResponse::Abort);
        }
        if lower == "device" {
            return Ok(TwoFactorCallbackResponse::SendToDevices);
        }
        if lower == "resend" {
            return Ok(TwoFactorCallbackResponse::ResendCode);
        }
        if let Some(rest) = lower.strip_prefix("sms") {
            if let Ok(idx) = rest.trim().parse::<usize>() {
                if idx >= 1 && idx <= params.numbers.len() {
                    return Ok(TwoFactorCallbackResponse::SendSms(params.numbers[idx - 1].id));
                }
            }
            println!("序号不对，重新输入。");
            continue;
        }
        if input.len() == 6 && input.bytes().all(|b| b.is_ascii_digit()) {
            return Ok(TwoFactorCallbackResponse::SubmitCode(input));
        }
        println!("格式不对：需要 6 位数字验证码，或上面列出的指令。");
    }
}

pub struct UsbDevice {
    pub provider: UsbmuxdProvider,
    pub udid: String,
}

pub async fn select_usb_device() -> Result<UsbDevice, BoxError> {
    let mut mux = UsbmuxdConnection::default()
        .await
        .map_err(|e| format!("连不上 usbmuxd（{e}）。请确认 usbmuxd 服务在运行：sudo systemctl enable --now usbmuxd"))?;
    let devices = mux
        .get_devices()
        .await
        .map_err(|e| format!("读取 usbmuxd 设备列表失败: {e}"))?;
    let usb: Vec<_> = devices
        .into_iter()
        .filter(|d| matches!(d.connection_type, Connection::Usb))
        .collect();
    if usb.is_empty() {
        return Err("没有检测到 USB 连接的 iPhone。用数据线连接、解锁手机，并在手机上点「信任」后重试。".into());
    }
    let chosen = if usb.len() == 1 {
        &usb[0]
    } else {
        println!("检测到多台 USB 设备:");
        for (i, d) in usb.iter().enumerate() {
            println!("  [{}] UDID {}", i + 1, d.udid);
        }
        let idx: usize = prompt("选择序号: ").parse().unwrap_or(1);
        usb.get(idx.saturating_sub(1)).unwrap_or(&usb[0])
    };
    // Fail early with a clear message if the phone was never paired/trusted.
    if mux.get_pair_record(&chosen.udid).await.is_err() {
        return Err("这台 iPhone 还没有和本机配对。解锁手机，重新插线，在手机上点「信任此电脑」并输入锁屏密码，然后重试。".into());
    }
    let provider = chosen.to_provider(UsbmuxdAddr::from_env_var().unwrap(), "watchbridge-cli");
    Ok(UsbDevice {
        provider,
        udid: chosen.udid.clone(),
    })
}

fn progress_observer(update: InstallProgress) {
    let stage = match update.stage {
        InstallStage::Preparing => "准备",
        InstallStage::Signing => "签名",
        InstallStage::PhoneInstall => "安装到 iPhone",
        InstallStage::WatchConnect => "连接 Apple Watch",
        InstallStage::WatchTransfer => "传输到 Apple Watch",
        InstallStage::WatchInstall => "安装到 Apple Watch",
    };
    match update.percent {
        Some(p) => println!("[{stage}] {p}%"),
        None => println!("[{stage}] ..."),
    }
}

async fn cmd_install(ipa: PathBuf, anisette_url: String) -> Result<(), BoxError> {
    if !ipa.is_file() {
        return Err(format!("IPA 文件不存在: {}", ipa.display()).into());
    }
    let device = select_usb_device().await?;
    println!("已选择 iPhone: {}", device.udid);

    let email = match std::env::var("WATCHBRIDGE_APPLE_ID") {
        Ok(v) if !v.trim().is_empty() => v.trim().to_lowercase(),
        _ => prompt("Apple ID 邮箱: ").to_lowercase(),
    };
    if email.is_empty() {
        return Err("Apple ID 不能为空".into());
    }
    let password = rpassword::prompt_password("Apple ID 密码（输入时不显示）: ")?;
    if password.is_empty() {
        return Err("密码不能为空".into());
    }

    println!("正在登录 Apple ID ...");
    let tfa = |params: TwoFactorCallbackParams| async move { two_factor(params).await }.boxed();
    let mut account = AppleAccount::builder(&email)
        .anisette_provider(
            RemoteV3AnisetteProvider::default()
                .map_err(|e| e.to_string())?
                .set_serial_number("0".to_string())
                .set_storage(Box::new(make_storage()))
                .set_client_info_override(interactive_client_identity())
                .set_url(&anisette_url),
        )
        .fallback_client_identity(Some(fallback_client_identity()))
        .login(&password, Box::new(tfa))
        .await
        .map_err(|e| format!("登录失败: {e}"))?;
    println!("登录成功，正在创建开发者会话 ...");
    let dev_session = DeveloperSession::from_account(&mut account)
        .await
        .map_err(|e| format!("创建开发者会话失败: {e}"))?;

    let max_certs = |certs: &Vec<isideload::dev::certificates::DevelopmentCertificate>| {
        println!("开发证书数量已达上限，需要吊销旧证书才能继续。现有证书:");
        for (i, c) in certs.iter().enumerate() {
            println!(
                "  [{}] {} (机器: {}, 序列号: {})",
                i + 1,
                c.name.as_deref().unwrap_or("-"),
                c.machine_name.as_deref().unwrap_or("-"),
                c.serial_number.as_deref().unwrap_or("-")
            );
        }
        let input = prompt("输入要吊销的序号（多个用逗号分隔，留空取消）: ");
        if input.is_empty() {
            return None;
        }
        let mut serials = Vec::new();
        for part in input.split(',') {
            if let Ok(idx) = part.trim().parse::<usize>() {
                if let Some(c) = certs.get(idx.saturating_sub(1)) {
                    if let Some(s) = &c.serial_number {
                        serials.push(s.clone());
                    }
                }
            }
        }
        if serials.is_empty() { None } else { Some(serials) }
    };

    let mut sideloader = SideloaderBuilder::new(dev_session, email)
        .machine_name("watchbridge-cli".into())
        .storage(Box::new(make_storage()))
        .max_certs_behavior(MaxCertsBehavior::Prompt(Box::new(max_certs)))
        .build();

    println!("开始签名并安装（iPhone + Apple Watch）...");
    sideloader
        .install_app_observed(
            &device.provider,
            ipa,
            false,
            None::<fn(f32) -> std::future::Ready<()>>,
            &progress_observer,
        )
        .await
        .map_err(|e| format!("安装失败: {e}"))?;
    println!("完成。iPhone 和 Apple Watch 上的应用应该已经装好，打开 Watch 上的应用确认一下。");
    println!("注意：免费 Apple ID 的证书 7 天过期，到期后重新运行本命令即可续签。");
    Ok(())
}

async fn cmd_prepare() -> Result<(), BoxError> {
    let device = select_usb_device().await?;
    println!("已选择 iPhone: {}", device.udid);
    let status = watch_setup::prepare_watch(&device.provider).await?;
    println!("Apple Watch: {}", status.name);
    match status.developer_mode {
        Some(true) => println!("开发者模式已经开启，可以直接运行 install。"),
        Some(false) => {
            if status.switch_revealed {
                println!("已让 Watch 显示开发者模式开关。现在在手表上操作：设置 → 隐私与安全性 → 开发者模式 → 打开，重启手表并确认。");
                println!("完成后运行: watchbridge-cli install <ipa路径>");
            } else {
                println!("开发者模式未开启。");
            }
        }
        None => println!("无法确认开发者模式状态。"),
    }
    Ok(())
}

async fn cmd_devices() -> Result<(), BoxError> {
    let mut mux = UsbmuxdConnection::default()
        .await
        .map_err(|e| format!("连不上 usbmuxd: {e}"))?;
    let devices = mux.get_devices().await.map_err(|e| e.to_string())?;
    if devices.is_empty() {
        println!("usbmuxd 没有看到任何设备。");
    }
    for d in devices {
        let kind = match d.connection_type {
            Connection::Usb => "USB",
            Connection::Network(_) => "Network",
            Connection::Unknown(_) => "Unknown",
        };
        println!("{kind}  UDID {}", d.udid);
    }
    Ok(())
}

fn usage() {
    println!(
        "WatchBridge CLI — 在 Linux 上把 IPA（含 Watch 应用）装到 iPhone + Apple Watch\n\n\
         用法:\n  \
         watchbridge-cli prepare            配对 Watch 并显示开发者模式开关（首次用）\n  \
         watchbridge-cli install <ipa>      登录 Apple ID，签名并安装\n  \
         watchbridge-cli devices            列出 usbmuxd 看到的设备\n\n\
         选项:\n  \
         --anisette <url>   Anisette 服务器（默认 https://new.ani.sidestore.io）\n\n\
         环境变量: WATCHBRIDGE_APPLE_ID, WATCHBRIDGE_ANISETTE, WATCHBRIDGE_DATA_DIR"
    );
}

#[tokio::main]
async fn main() {
    // reqwest is built with rustls-no-provider; install aws-lc-rs like the GUI.
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .init();
    if let Err(e) = isideload::init() {
        eprintln!("初始化失败: {e}");
        std::process::exit(1);
    }

    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let mut anisette_url = std::env::var("WATCHBRIDGE_ANISETTE")
        .unwrap_or_else(|_| "https://new.ani.sidestore.io".into());
    if let Some(pos) = args.iter().position(|a| a == "--anisette") {
        if pos + 1 < args.len() {
            anisette_url = args[pos + 1].clone();
            args.drain(pos..=pos + 1);
        }
    }
    if !anisette_url.starts_with("http") {
        anisette_url = format!("https://{anisette_url}");
    }

    let result = match args.first().map(|s| s.as_str()) {
        Some("prepare") => cmd_prepare().await,
        Some("devices") => cmd_devices().await,
        Some("install") => match args.get(1) {
            Some(path) => cmd_install(PathBuf::from(path), anisette_url).await,
            None => {
                usage();
                Err("install 需要 IPA 路径".into())
            }
        },
        _ => {
            usage();
            Ok(())
        }
    };
    if let Err(e) = result {
        eprintln!("错误: {e}");
        std::process::exit(1);
    }
}

// Keep Arc referenced for the boxed 2FA closure type inference in some toolchains.
#[allow(dead_code)]
fn _arc_marker(_: Arc<()>) {}
