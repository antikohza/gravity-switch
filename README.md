<p align="center">
  <img src="assets/github-banner.png" alt="GravitySwitch — Quota switching built for macOS" width="100%" />
</p>

# GravitySwitch

Native macOS quota switcher, auto-resume daemon, and on-demand local reverse proxy for Antigravity accounts. Built with SwiftUI and Rust to stay small, quiet, and fast.

- **App bundle:** `6.4 MB` (`GravitySwitch.app`, universal/arm64 native SwiftUI + Rust)
- **Daemon footprint:** `2.8 MB` physical (`~15 MB` RSS, `0.0%` idle CPU, 2 Tokio worker threads)
- **Standalone storage:** `~/.gravity-switch/accounts.db` (SQLite WAL, zero external services)

## Features

- **Live Pool Overview** — 2×2 circular gauges for Gemini and Claude `5h` / `weekly` pools, reset countdowns, and burn-rate ETA.
- **Automatic Switching & Always-On Resume** — monitors the active account, rotates to the next best ready account (`Highest Quota` or `Soonest Reset`), and automatically resumes the active Cascade conversation after authenticating.
- **Global Hotkey & Menu Bar** — `⌃⌥⌘N` switches immediately to the next best account; Menu Bar popover shows live quota `%`, top candidates, and 1-click proxy controls.
- **On-Demand Local Reverse Proxy (`:8045`)** — OpenAI (`/v1`), Anthropic (`/v1/messages`), and Gemini (`/v1beta`) compatible proxy powered by `hyper` 1.x with SSE streaming, sticky sessions (`x-session-id`), circuit-breaker cooldowns, live `fetchAvailableModels` catalog caching, idle auto-stop (`30m` default), API key auth, and built-in zero-quota Self-Test / Live Test tools.
- **RAM-Focused Efficient Mode** — keeps every feature and polling speed identical while tearing down the main window (`isReleasedWhenClosed`), switching to `.accessory` when closed, flushing `URLCache` / malloc pages, and capping in-memory proxy logs.
- **Headless Daemon Mode** — 1-click handoff to `gravity-switch daemon` (`~2.8 MB` footprint) with zero SwiftUI/AppKit memory while keeping auto-switching, auto-resume, and polling active.

## Requirements

- macOS 14+ (Apple Silicon / Intel)
- Rust toolchain (`cargo`, `rustc`)
- Swift 5.9+ (Xcode or Command Line Tools)
- Your own Google OAuth client credentials for Antigravity

## OAuth Configuration

No OAuth client IDs or secrets are committed to this repository. Supply your own credentials either via environment variables or `~/.gravity-switch/oauth.env` (`chmod 600`):

```bash
mkdir -p ~/.gravity-switch && chmod 700 ~/.gravity-switch
cat > ~/.gravity-switch/oauth.env <<'EOF'
ANTIGRAVITY_CLIENT_ID=your-oauth-client-id.apps.googleusercontent.com
ANTIGRAVITY_CLIENT_SECRET=your-oauth-client-secret
EOF
chmod 600 ~/.gravity-switch/oauth.env
```

See [`.env.example`](.env.example).

## Build & Install

```bash
# 1. Build the Rust engine
RUSTFLAGS="-D warnings" cargo build --release

# 2. Build the native macOS app
cd macos && swift build -c release && cd ..

# 3. Run unit tests
cargo test
```

## CLI Usage

```bash
gravity-switch status                  # Show active account and pool status
gravity-switch refresh                 # Poll all account quotas
gravity-switch add                     # Add a Google account via loopback OAuth
gravity-switch switch <email>          # Switch account and auto-resume chat
gravity-switch next                    # Switch to next best ready account
gravity-switch remove <email>          # Remove an account from local DB
gravity-switch daemon                  # Run headless background switcher
gravity-switch proxy --port 8045       # Run on-demand local reverse proxy
```

Optional proxy flags: `--lan` (bind `0.0.0.0`), `--api-key <key>`, `--idle-timeout <secs>`.

## Reverse Proxy Endpoints

| Format | Base URL | Auth Header |
| :--- | :--- | :--- |
| OpenAI | `http://127.0.0.1:8045/v1` | `Authorization: Bearer <key>` |
| Anthropic | `http://127.0.0.1:8045` | `x-api-key: <key>` |
| Gemini | `http://127.0.0.1:8045/v1beta` | `x-goog-api-key: <key>` |

Health checks (`GET /health`, `GET /healthz`) are unauthenticated. Leave the API key empty for open localhost access.

## Privacy & Security

- Account tokens and quota snapshots stay strictly local in `~/.gravity-switch/accounts.db`.
- macOS Keychain credentials are read/written via `/usr/bin/security` and never leave your machine.
- Local credential files, databases, logs, and `.env` files are excluded via [`.gitignore`](.gitignore).

## License

[MIT](LICENSE)
