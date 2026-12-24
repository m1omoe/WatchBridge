# WatchBridge CLI

Command-line version of WatchBridge for Linux (including arm64 and old
distributions such as UOS): no GUI, no WebKitGTK. The release artifact is a
static aarch64 musl binary.

## Usage

```bash
# 1. First time only: pair with the Watch and reveal the Developer Mode
#    switch. Then enable it on the Watch itself
#    (Settings -> Privacy & Security -> Developer Mode), restart the Watch.
./watchbridge-cli prepare

# 2. Sign and install an IPA that contains both the iPhone host app and
#    Watch/*.app. Prompts for Apple ID, password (no echo) and 2FA code.
./watchbridge-cli install /path/to/app.ipa

./watchbridge-cli devices   # list devices seen by usbmuxd
```

Requirements: iPhone connected by USB and trusted, `usbmuxd` running
(`sudo systemctl enable --now usbmuxd`), one paired Apple Watch.
Free Apple ID certificates expire after 7 days; re-run `install` to renew.

Options: `--anisette <url>` (default `https://new.ani.sidestore.io`).
State (anisette + signing key) is stored in `~/.local/share/watchbridge-cli`.
