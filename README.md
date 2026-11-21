# Ultimiadash

<div align="center">
  <img src="assets/img/icon.png" alt="Ultimiadash Icon" width="128">
</div>

**Admin dashboard for the Ultimia SoulWorker server emulator — accounts, characters, items, live stats, config, wallpapers.**

> Part of the **[Ultimia](https://github.com/AliesterEroan) suite**: [ultimia-launcher](https://github.com/AliesterEroan/ultimia-launcher) · [ultimia-server](https://github.com/AliesterEroan/ultimia-server) · [ultimia-sniff](https://github.com/AliesterEroan/ultimia-sniff) — four apps for running SoulWorker locally.

---

## 📜 Table of Contents

- [✨ Features](#-features)
- [🚀 Installation](#-installation)
- [📖 Usage](#-usage)
- [🏗️ Architecture](#-architecture)
- [🛠️ Technologies Used](#-technologies-used)
- [⚠️ Limitations](#-limitations)
- [🔒 Privacy](#-privacy)
- [📜 License](#-license)
- [📧 Contact](#-contact)

---

## ✨ Features

### Management
- **Server lifecycle** — START / STOP / RESTART the emulator from Overview, with busy states, port-watch feedback and an action feed.
- **Accounts & characters** — list, inspect, and manage emulator accounts and characters (GM toggle, new accounts).
- **Items & quests** — item data browse/edit, plus per-character quest progress grouped account → character with filter and expand/collapse.
- **Config editor** — every `ultimia.json` setting as a grouped form with friendly labels; SAVE writes the file, RESTART applies it.
- **Logs** — live server log view.
- **Live status** — Overview stat cards (accounts, characters, items, quests, maze clears, uptime) update over SSE; LOGIN / GAME / BIND chips and the LIVE badge reflect the emulator's actual port state.

### Experience
- Dark ember theme with official-art hero banner and wallpaper support (bundled posters + custom uploads).
- **Appearance picker** — Config → **Appearance** offers two preview cards: **Ember** (warm amber on toasted brown) and **Midnight** (cool slate on near-black, matching the Ultimia Launcher). Each card paints its own palette, so you see the look before choosing; a click applies it instantly. Colour-only — layout and fonts unchanged; the choice persists.
- Boot splash with branded icon, credits page naming the owner, and a Help page explaining every tab and control.
- Single-instance Tauri window — a second launch (exe or the launcher's OPEN DASHBOARD button) focuses the existing window and restores it if minimized, never opens a duplicate.

---

## 🚀 Installation

### Prerequisites
- Windows 10/11
- Rust toolchain
- The Ultimia server emulator running (or its `run/` config dir reachable)

### Steps
1. `cd dashboard && cargo build --release` → `target/release/ultimiadash.exe`
2. Run it. It binds `127.0.0.1:8377` (override with the `DASH_PORT` env var) and opens a native window — the URL is never shown.
3. The page loads `index.html` (embedded) and assets from `assets/` resolved relative to CWD or beside the exe.

---

## 📖 Usage

- The window opens straight into the dashboard — no URL to type. Tabs: Overview, Accounts, Characters, Items, Quests, Config, Logs, Wallpapers, Credits, Help.
- From the Ultimia Launcher: PLAY PRIVATE → Dashboard tab → **OPEN DASHBOARD** opens or focuses this app.
- Chips at the top show LOGIN / GAME / BIND endpoints; click a chip to copy it.
- Config → **SAVE CONFIG** writes `ultimia.json`; use **RESTART** afterwards to apply the new values to the running emulator.

---

## 🏗️ Architecture

```
dashboard/
├── index.html          # entire UI — embedded via include_str!, served by Axum
├── assets/             # hero art, wallpapers, fonts, icons (served from disk)
├── src/lib.rs          # Axum router: JSON APIs, SSE stream, static assets
└── src/main.rs         # Tauri shell: binds port, opens webview window
```

### Data Flow
1. Axum server binds `127.0.0.1:DASH_PORT` in-process; Tauri webview loads it.
2. UI fetches JSON APIs for accounts/config; SSE pushes live updates.
3. Static assets resolve through `assets_root()`: CWD `assets/` first, then beside the exe, then repo root — path traversal is blocked.

---

## 🛠️ Technologies Used

### Core
- **Rust** — Axum HTTP/SSE server + Tauri shell in one binary
- **Tauri 2** — native window, single-instance plugin

### Frontend
- Vanilla HTML/CSS/JS — no framework, no build step
- Embedded fonts and imagery

---

## ⚠️ Limitations

### Technical
- Binds loopback only (`127.0.0.1`) — not reachable from other machines by design.
- Requires the emulator's config/data layout; it manages, it does not replace, the server.
- Old `swemu-dashboard.exe` artifacts may remain in `target/release/` from before the rebrand — use `ultimiadash.exe`.

### Testing Limitations
- Verified on the dev machine against the live emulator: pages load, APIs respond, config writes persist.
- Path containment is unit-tested (`cargo test`) and was probed over live HTTP: traversal, absolute and drive-prefixed URLs all return 403 while normal assets still serve.
- What a clone cannot re-check: live data depends on a running emulator with real accounts.

---

## 🔒 Privacy

- Loopback-only binding; no external network calls.
- Account data shown is whatever the local emulator serves — nothing leaves the machine.
- Asset and wallpaper routes are confined to their own directories: `..`, absolute paths and Windows drive prefixes (`C:/…`, `E:…`) are refused, so a crafted URL cannot read or delete files elsewhere on disk.

---

## 🖼️ Asset Credits

Character portraits, emblems, hero art and the bundled `kit/soulworker_kit/` pack are official SoulWorker fan-kit assets (© Gamecom / official SoulWorker fan kit terms), used under the kit's non-commercial fan-use license. See `assets/img/CREDITS.md` for the full list. Fonts are SIL Open Font License.

---

## 📜 License

Ultimiadash is proprietary software — see [LICENSE](LICENSE) for the full terms.

**Copyright © 2026 AliesterEroan. All rights reserved.**

Personal, non-commercial use only. SoulWorker and all game assets belong to their respective owners.

## 📧 Contact

- GitHub: [AliesterEroan/ultimiadash](https://github.com/AliesterEroan/ultimiadash)
- Issues: [Create an issue](https://github.com/AliesterEroan/ultimiadash/issues)

---

Built with ❤️ by AliesterEroan
