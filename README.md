# Desktop Alchemy Discord

A Windows x64 process plugin for [Desktop Alchemy](https://github.com/Desktop-Alchemy/Desktop-Alchemy). It uses the Discord desktop client's local RPC to show the signed-in account and current voice session on an M18 dynamic page. It controls microphone mute, deafen, and push-to-talk.

## Install and upgrade

Import the `.m18plugin` file in **Extensions**, enable Discord, and select **Authorize Discord** while the Discord desktop app is running. The account must be eligible for the Desktop Alchemy application's voice RPC scopes. Authorization is saved in Windows Credential Manager and refreshed automatically. The same plugin ID, Discord application, and credential entry are used across upgrades.

**Add Discord page** creates an editable control page. On hosts that support dynamic pages, **Add Discord dynamic page** creates the live page. Approve management for that page and optionally allow automatic entry. Upgrading from a version that only entered after connection asks you to approve automatic entry again because it now covers ringing as well. When a call ends, an automatically opened page returns to the ordinary page, and a manually opened page returns to standby.

## Dynamic page

The Discord logo in the top-left key opens the desktop app. The key beneath it shows the signed-in account's avatar with a read-only status badge when the desktop app exposes a recognized status through Windows Accessibility. The badge is hidden when the current status is unavailable.

| Discord state | Display and controls |
| --- | --- |
| Standby | Keeps the avatar, Discord shortcut, audio shortcuts, and optional alert setup. |
| Incoming private call | Shows the caller and **Open DM**, **Answer**, and **Decline**. |
| Private call | Shows the peer and **Hang up**, including while waiting for the other person. |
| Voice channel, group call, or stage | Shows the channel name, available roster details, and **Leave voice**. |
| Offline or authorization needed | Shows the connection state and the recovery step. |

Microphone, push-to-talk, and deafen stay in the same positions along the bottom row. Push-to-talk appears when Discord uses Push to Talk mode and is actionable when the microphone and output are enabled. The plugin reads profile fields from the existing authenticated Discord session. It fetches bounded avatar images from Discord's CDN and uses a local icon if an image is unavailable. Profile, voice, and avatar data stay in memory.

From the dynamic page, press **Enable alerts**, then approve the additional `rpc.notifications.read` scope in Discord. That scope requires partner approval for the application. A failed or declined alert upgrade keeps the previous voice authorization. Alerts expire when the caller leaves, the plugin disconnects, or 45 seconds pass. Answer and leave use the local Discord RPC. Decline uses the Discord desktop client's native control through Windows Accessibility, scoped to the authenticated account. Decline can bring Discord forward to verify the private conversation and the active call. If the client does not expose the expected control, the tile reports the failure and **Open DM** remains available.

The package includes 512×512 catalog icons. On hosts that advertise `dynamic_pages_canvas_2x`, the dynamic page renders a 640×384 canvas for the editor preview. Earlier dynamic-page hosts receive the original 320×192 canvas.

## Build on Windows

Use the x86-64 MSVC Rust toolchain and PowerShell.

```powershell
cargo test --locked --target x86_64-pc-windows-msvc
./scripts/pack.ps1
```

The pack script builds the executable and writes `output/Discord-<version>-windows-x64.m18plugin`. Set the matching version in `Cargo.toml` and `package/plugin.json` when releasing a new plugin version, and refresh `Cargo.lock`. The Windows CI workflow tests and builds the package as a downloadable workflow artifact.

The plugin uses the [Desktop Alchemy v3 plugin protocol](https://github.com/Desktop-Alchemy/Desktop-Alchemy/blob/main/docs/PLUGIN-PROTOCOL.md) over standard input and output. The project builds without the Desktop Alchemy checkout, SDK, or packer. The host owns the device queue, navigation and page grants. Plugin actions, icons, and page templates are declared in `package/plugin.json`. Asset attribution is recorded in `package/ASSET-NOTICES.txt`.

## Discord RPC diagnostics

Run the standalone diagnostic with an application you own and a Discord desktop test account eligible for its RPC scopes.

```powershell
cargo run --locked --bin alchemy-discord-check -- handshake <APP_ID>
cargo run --locked --bin alchemy-discord-check -- authorize <APP_ID> --redirect-uri http://127.0.0.1/callback --watch
```

Use the exact loopback redirect registered for the app. The authorization code returns over Discord IPC and is exchanged with PKCE. The diagnostic holds codes and tokens in memory. Use `--check-refresh` to exercise public-client token renewal. A rejected scope can be diagnosed using `--scope-check rpc` or `--scope-check voice-read`. [Discord RPC authorization](https://docs.discord.com/developers/topics/rpc#authorize) · [OAuth2 scopes](https://docs.discord.com/developers/topics/oauth2#oauth2-scopes)

Use `--check-voice-write`, `--check-ptt-release`, and `--check-ptt-pulse` in a controlled private test session. Use `--check-dm` with both test accounts in a private call while Discord is minimized. Verify voice activity and the M18 display and controls separately from Discord's RPC acknowledgments.

### Check for an incoming call before joining voice

```powershell
cargo run --locked --bin alchemy-discord-check -- authorize <APP_ID> --redirect-uri http://127.0.0.1/callback --check-incoming
```

This read-only check requests `rpc.notifications.read` in addition to base RPC and voice read access. Discord restricts the notification scope to approved partners. The diagnostic keeps its grant in memory. Start from standby and wait for **Ready to observe**. Use the second test account to place a one-to-one call while Discord is in the foreground and again while it is minimized. Cancel one call before answering and answer another. Compare those results against an outgoing call and an ordinary inbound DM. After each call, return to standby before the next scenario.

Compare the first notification's time with the observed ring, cancellation and `VOICE_CHANNEL_SELECT`. The diagnostic asks for `MESSAGE_UPDATE` on the first call's channel and samples `GET_CHANNEL` for up to 30 seconds per call, using the same grant. These checks show whether Discord exposes the end of the call. Use the same private channel throughout each run. Output includes relative times, the event and message kinds, field availability, and whether the message author matches the test account. A subscription acknowledgment or a notification received after joining voice does not establish incoming-call support. The window lasts three minutes and can be ended with Ctrl+C.
