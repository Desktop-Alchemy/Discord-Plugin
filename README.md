# Desktop Alchemy Discord

A Windows x64 process plugin for [Desktop Alchemy](https://github.com/Desktop-Alchemy/Desktop-Alchemy). It uses the Discord desktop client's local RPC to control microphone mute, deafen, and push-to-talk. Its M18 dynamic page shows the current one-to-one call, including the peer and a hang-up control.

## Install and upgrade

Import the `.m18plugin` file in **Extensions**, enable Discord, and select **Authorize Discord** while the Discord desktop app is running. The account must be eligible for the Desktop Alchemy application's voice RPC scopes. Authorization is saved in Windows Credential Manager and refreshed automatically. The same plugin ID, Discord application, and credential entry are used across upgrades.

**Add Discord page** creates an editable control page. On hosts that support dynamic pages, **Add Discord dynamic page** creates a page that runs the plugin's voice and call interface. Approve management for that page and optionally allow automatic entry. When a call ends, an automatically opened page returns to the ordinary page. A manually opened page returns to the plugin's idle voice controls.

Version 0.3.2 includes 512×512 catalog icons. On hosts that advertise `dynamic_pages_canvas_2x`, the dynamic page renders a 640×384 canvas for the editor preview. Earlier dynamic-page hosts receive the original 320×192 canvas.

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
