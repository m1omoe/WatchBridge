//! Watch developer-mode preparation, ported from the GUI's watch_setup.rs
//! (which follows oacevedo/xtool's experimental-watchos helper).
//! Only AMFI action 0 (reveal the setting) is ever sent; enabling,
//! restarting and confirming are always done by the user on the Watch.

use std::{future::Future, time::Duration};

use idevice::{
    Idevice, IdeviceError, IdeviceService, lockdown::LockdownClient, pairing_file::PairingFile,
    provider::IdeviceProvider, services::companion_proxy::CompanionProxy,
};
use plist::{Dictionary, Value};

const LOCKDOWN: u16 = 62078;
const AMFI: &str = "com.apple.amfi.lockdown";
const SERVICE_TIMEOUT: Duration = Duration::from_secs(10);

pub struct WatchStatus {
    pub name: String,
    pub developer_mode: Option<bool>,
    pub switch_revealed: bool,
}

type BoxError = Box<dyn std::error::Error + Send + Sync>;

async fn step<T>(
    message: &str,
    work: impl Future<Output = Result<T, IdeviceError>>,
) -> Result<T, BoxError> {
    match tokio::time::timeout(SERVICE_TIMEOUT, work).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(IdeviceError::UserDeniedPairing)) => {
            Err("Watch 上拒绝了配对，请重试并在手表上点信任。".into())
        }
        Ok(Err(IdeviceError::PasswordProtected | IdeviceError::DeviceLocked)) => {
            Err("Watch 已锁定，解锁手表后重试。".into())
        }
        Ok(Err(error)) => Err(format!("{message}: {error}").into()),
        Err(_) => Err(format!("{message}: 超时（手表可能睡着了，抬腕唤醒后重试）").into()),
    }
}

fn reveal_request() -> Dictionary {
    let mut request = Dictionary::new();
    // Action 0 reveals the setting. Never send enable/reboot/accept actions 1 or 2.
    request.insert("action".into(), Value::Integer(0.into()));
    request
}

async fn reveal(connection: &mut Idevice) -> Result<(), IdeviceError> {
    let mut body = Vec::new();
    Value::Dictionary(reveal_request()).to_writer_xml(&mut body)?;
    let mut frame = (body.len() as u32).to_be_bytes().to_vec();
    frame.extend_from_slice(&body);
    connection.send_raw(&frame).await?;
    let prefix = connection.read_raw(4).await?;
    let length = u32::from_be_bytes(
        prefix
            .try_into()
            .map_err(|_| IdeviceError::UnexpectedResponse("Invalid AMFI frame".into()))?,
    ) as usize;
    if length > 65536 {
        return Err(IdeviceError::UnexpectedResponse(
            "AMFI response is too large".into(),
        ));
    }
    let response: Dictionary = plist::from_bytes(&connection.read_raw(length).await?)?;
    if response.get("success").and_then(Value::as_boolean) == Some(true) {
        Ok(())
    } else {
        Err(IdeviceError::UnexpectedResponse(
            "Watch did not reveal the setting".into(),
        ))
    }
}

async fn forward(
    provider: &impl IdeviceProvider,
    port: u16,
    service: &str,
) -> Result<u16, BoxError> {
    let mut proxy = step("连接 CompanionProxy 失败", CompanionProxy::connect(provider)).await?;
    step(
        "转发 Watch 服务失败",
        proxy.start_forwarding_service_port(port, Some(service), None),
    )
    .await
}

async fn close_forward(provider: &impl IdeviceProvider, port: u16) -> Result<(), BoxError> {
    let mut proxy = step("连接 CompanionProxy 失败", CompanionProxy::connect(provider)).await?;
    step(
        "关闭 Watch 服务转发失败",
        proxy.stop_forwarding_service_port(port),
    )
    .await
}

async fn connect_forwarded(
    provider: &impl IdeviceProvider,
    port: u16,
) -> Result<Idevice, BoxError> {
    for _ in 0..20 {
        if let Ok(Ok(connection)) =
            tokio::time::timeout(Duration::from_secs(1), provider.connect(port)).await
        {
            return Ok(connection);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Err("连接转发的 Watch 服务超时".into())
}

async fn watch_value(lockdown: &mut LockdownClient, key: &str) -> Option<Value> {
    for _ in 0..3 {
        if let Ok(Ok(value)) =
            tokio::time::timeout(SERVICE_TIMEOUT, lockdown.get_value(Some(key), None)).await
        {
            return Some(value);
        }
        tokio::time::sleep(Duration::from_millis(400)).await;
    }
    None
}

async fn finish<T>(
    result: Result<T, BoxError>,
    cleanup: impl Future<Output = Result<(), BoxError>>,
) -> Result<T, BoxError> {
    let cleaned = cleanup.await;
    match result {
        Err(error) => Err(error),
        Ok(value) => cleaned.map(|_| value),
    }
}

/// Pair with the single paired Watch (user confirms trust on the Watch),
/// read Developer Mode state, and reveal the switch if it is off.
pub async fn prepare_watch(provider: &impl IdeviceProvider) -> Result<WatchStatus, BoxError> {
    let mut proxy = step("连接 CompanionProxy 失败", CompanionProxy::connect(provider)).await?;
    let registry = step("读取配对 Watch 列表失败", proxy.get_device_registry()).await?;
    let watch_id = match registry.as_slice() {
        [id] => id.clone(),
        [] => return Err("这台 iPhone 没有配对的 Apple Watch。".into()),
        _ => return Err("配对了多块 Watch，本工具只支持一块。".into()),
    };
    drop(proxy);

    let port = forward(provider, LOCKDOWN, "com.apple.mobile.lockdownd").await?;
    let result = async {
        let mut lockdown = LockdownClient::new(connect_forwarded(provider, port).await?);
        println!("正在与 Watch 配对，请在手表上确认信任（如有弹窗）...");
        let phone_pairing = step("读取 iPhone 配对记录失败", provider.get_pairing_file()).await?;
        let pairing: PairingFile = match tokio::time::timeout(
            Duration::from_secs(45),
            lockdown.pair(
                phone_pairing.host_id,
                phone_pairing.system_buid,
                Some("WatchBridge"),
            ),
        )
        .await
        {
            Ok(Ok(record)) => record,
            Ok(Err(IdeviceError::UserDeniedPairing)) => {
                return Err("Watch 上拒绝了配对，请重试。".into());
            }
            Ok(Err(e)) => return Err(format!("与 Watch 配对失败: {e}").into()),
            Err(_) => return Err("与 Watch 配对超时，请在手表上确认信任后重试。".into()),
        };
        let legacy = step("Watch 信任验证失败", lockdown.start_session(&pairing)).await?;
        let actual_id = step(
            "读取 Watch UDID 失败",
            lockdown.get_value(Some("UniqueDeviceID"), None),
        )
        .await?;
        if actual_id.as_string() != Some(watch_id.as_str()) {
            return Err("转发的设备不是目标 Watch，已中止。".into());
        }
        let name = watch_value(&mut lockdown, "DeviceName")
            .await
            .and_then(|v| v.as_string().map(str::to_owned))
            .unwrap_or_else(|| "Apple Watch".to_owned());
        if let Some(class) = watch_value(&mut lockdown, "DeviceClass")
            .await
            .and_then(|v| v.as_string().map(str::to_owned))
        {
            if class != "Watch" {
                return Err("转发的设备不是 Apple Watch，已中止。".into());
            }
        }
        let enabled = step(
            "读取开发者模式状态失败",
            lockdown.get_value(
                Some("DeveloperModeStatus"),
                Some("com.apple.security.mac.amfi"),
            ),
        )
        .await?
        .as_boolean()
        .ok_or::<BoxError>("开发者模式状态未知".into())?;

        let mut revealed = false;
        if !enabled {
            let (remote_port, ssl) =
                step("启动 Watch AMFI 服务失败", lockdown.start_service(AMFI)).await?;
            let local_port = forward(provider, remote_port, AMFI).await?;
            let result = async {
                let mut connection = connect_forwarded(provider, local_port).await?;
                if ssl {
                    step(
                        "Watch 安全会话建立失败",
                        connection.start_session(&pairing, legacy),
                    )
                    .await?;
                }
                step("让 Watch 显示开发者模式开关失败", reveal(&mut connection)).await
            }
            .await;
            finish(result, close_forward(provider, remote_port)).await?;
            revealed = true;
        }
        Ok(WatchStatus {
            name,
            developer_mode: Some(enabled),
            switch_revealed: revealed,
        })
    }
    .await;
    finish(result, close_forward(provider, LOCKDOWN)).await
}
