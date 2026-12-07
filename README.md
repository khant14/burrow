# Burrow SSH

Open source, self-hostable SSH client in the spirit of Termius. One Flutter codebase for iOS, Android, macOS, Windows and Linux, with the SSH engine and sync server in Rust. The optional sync server only stores end-to-end-encrypted data.

See [docs/PLAN.md](docs/PLAN.md) for the architecture and roadmap.

![Burrow desktop](docs/screenshots/02-split.png)

## Design
Burrow has its own look, deliberately warm and earthy rather than the cool navy of most SSH clients.
- **Palette:** Loam (dark, warm brown-black) and Sand (light, warm paper) with one ember accent and clay as a second tone. Terminal themes: Loam, Sandstone, Moss, Ember.
- **Type:** Fraunces for headings, Inter for UI, JetBrains Mono in the terminal.
- **Mark:** a tunnel entrance of nested arches on a ground line (`assets/icon/icon.png`, drawn in code by `BurrowMark`).
- **Palette first:** "Where to?" (⌘K, Ctrl+Shift+K elsewhere) sits at the top and handles hosts, snippets, tabs, themes and settings. The sidebar of Burrows (host groups) hides with ⌘B.
- **Terminal keys:** Ctrl keys belong to the shell. Copy and paste are ⌘C and ⌘V on Apple devices, and Ctrl+Shift+C and Ctrl+Shift+V elsewhere (Shift+Insert pastes too).
- **Signature details:** a tunnel animation while connecting, inline health per host (TCP round trip and a tiny history), arch-shaped tabs, and underground illustrations for empty states. Health is checked every couple of minutes while Burrow is on screen, less often for a host that's down, and never in the background. Each check shows up in the server's sshd log, so Settings can turn checks off.
- **Touch:** long-press a host in the sidebar for its menu (right-click with a mouse).
- **Voice:** friendly but clear. Buttons say exactly what they do.
- **Mobile:** Burrows list with health, "Where to?" search at the bottom for thumbs, full-screen terminal with a key bar (esc, sticky ctrl, tab, arrows, symbols).

## Layout
```
apps/client         Flutter app (xterm.dart terminal)
  lib/ui/desktop    Sidebar, tabs, split panes, command palette
  lib/ui/mobile     Host list, terminal, key bar
  lib/state         Hosts/settings store and open sessions
apps/client/rust    Bridge crate exposed to Dart via flutter_rust_bridge
crates/core         SSH sessions (russh), UI-independent
crates/proto        Wire types shared by the app and the server
server              Sync server (Axum + SQLite)
```

## Run the app
Needs Flutter 3.50+ (stable), Rust (rustup), and each platform's toolchain (Xcode, Android Studio, etc.).
```sh
cd apps/client
flutter run -d macos        # or ios, android, windows, linux
```
On Linux, also install `libsecret-1-dev` (the keychain for stored keys).

Cargokit builds the Rust crate automatically. After changing `apps/client/rust/src/api`, regenerate bindings:
```sh
cargo install flutter_rust_bridge_codegen --version 2.13.0
cd apps/client && flutter_rust_bridge_codegen generate
```

## Run the sync server
```sh
cargo run -p burrow-server            # listens on :8080, stores burrow.db
# or
docker build -f server/Dockerfile -t burrow-server .
docker run -p 8080:8080 -v burrow:/data burrow-server
```
Environment variables configure it:

| Variable | Default | What it does |
|---|---|---|
| `BURROW_ADDR` | `0.0.0.0:8080` | Where to listen. |
| `BURROW_DB` | `burrow.db` (`/data/burrow.db` in the image) | The SQLite database. |
| `BURROW_SIGNUPS` | open | `closed` stops anyone creating an account. Set it once yours exists. |
| `BURROW_INVITE_CODE` | none | New accounts need this code. The app asks for it when creating an account. |
| `BURROW_TOKEN_DAYS` | `90` | A device that hasn't synced for this many days has to sign in again. |
| `BURROW_TRUST_PROXY` | off | `1` behind a reverse proxy: limits sign-in attempts by the client address in `X-Forwarded-For`. Leave it off without a proxy, since clients could then fake that header. |

For example, `docker run -p 8080:8080 -v burrow:/data -e BURROW_SIGNUPS=closed burrow-server`. The server won't start with a value it can't read, so a typo can't leave sign-ups open. The image runs as an unprivileged user (uid 10001), so a bind-mounted data directory has to be writable by that user. Put it behind a TLS reverse proxy (Caddy, nginx) for real use; the app warns when a server address would send your sign-in over plain http to another machine.

Each address gets 10 sign-in or sign-up attempts, then one more every 6 seconds. Behind a proxy without `BURROW_TRUST_PROXY`, all clients share that allowance. Sign-in tokens are stored only as hashes, and signing out of a device ends its sign-in on the server.

Then in the app open Settings > Sync, enter the server (`localhost:8080`, `192.168.1.5:8080`, or `https://sync.example.com`), and create an account or sign in. Sync is optional and end-to-end encrypted; your password never leaves the device and can't be reset. Signing out or deleting the account keeps hosts on the device. Hosts sync today; private keys and snippets stay local.

Store builds (Android signing, Apple privacy manifests and export compliance) are covered in [docs/RELEASING.md](docs/RELEASING.md).

Sync end-to-end test (real server, several app profiles):
```sh
cargo build -p rust_lib_burrow -p burrow-server
cd apps/client && flutter test test/sync_e2e_test.dart
```

## Status
Early days. Password (including keyboard-interactive) and key logins, passphrase-protected keys, tabs and split panes, and optional sync work. Jump hosts and port forwards are saved with a host but not used yet; Burrow refuses to connect to a host that has a jump host set rather than going around it. Server keys are checked like OpenSSH does: Burrow shows a new server's fingerprint before signing in, saves it once you trust it, and stops with a warning if it ever changes. Trusted keys stay on each device and aren't synced.
