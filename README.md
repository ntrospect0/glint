# GlinTUI

**GlinTUI** is a fast, keyboard-driven terminal dashboard for keeping useful information in one place. Forked from /ntrospect0/glint intended to make feature it rich, easier to use, cross-platform and integration in Agentic workflows.

Stocks, forex and crypto, weather, calendar, news, email, notes, system resources, image feeds, and more — arranged in a dashboard you control.

Built in **Rust** with **ratatui**.

> GlinTUI is designed to stay local-first: configuration, notes, caches, and credentials live on your machine. Remote data is fetched directly from the configured upstream services.

---

## Features

- **Composable dashboard**
  - Build your own grid of panes.
  - Put a single widget in a cell or stack multiple widgets.
  - Rotate stacked widgets without changing the layout.

- **Multiple instances**
  - Run the same widget multiple times with independent configuration.
  - Examples: `stocks@watchlist1`, `stocks@watchlist2`, `clock@home`, `clock@office`.

- **Profiles**
  - Run isolated configurations with `glint --profile <name>`.
  - Profiles can have their own layout, widgets, themes, and accounts.

- **Live configuration reload**
  - Modify widget TOML files and reload them without restarting the dashboard.

- **Focus Zoom**
  - Enlarge a focused widget into a full-screen view without losing its state.
  - Zoomed widgets can expose richer layouts and more information.

- **Themes**
  - Bundled colour schemes.
  - Per-widget colour overrides.
  - Custom schemes can be defined in TOML.

- **Setup wizard**
  - First launch automatically starts the configuration wizard.
  - Configure layout, widgets, locations, feeds, accounts, and authentication interactively.

- **Local-first storage**
  - Configuration lives under `~/.config/glint/`.
  - Notes are plain Markdown files.
  - Credentials are stored locally with restrictive file permissions.
  - There is no GlinTUI-owned cloud backend or telemetry.

- **Cross-platform clipboard**
  - Desktop: direct OS clipboard access through `arboard`.
  - Android/Termux: Termux clipboard integration.
  - OSC 52 is used as a write fallback.

- **Android support**
  - ARMv7 Android (`armeabi-v7a`) release builds are supported and tested.
  - ARM64 Android builds use the same Rust/NDK architecture and are part of the target design.
  - Android builds use Rustls for the shared HTTP stack and avoid desktop-only clipboard dependencies.

---

## Widgets

| Widget | Description | External services |
|---|---|---|
| **Clock** | Local time, world clocks, configurable display styles | None |
| **Weather** | Current conditions and forecasts | Open-Meteo |
| **Calendar** | Day, week, and month views with agenda support | Google Calendar, Outlook, CalDAV, local events |
| **News** | RSS/Atom feeds, filtering, article extraction, optional LLM summaries | RSS/Atom feeds, optional LLM provider |
| **Stocks** | Watchlists, price changes, charts, configurable periods | Yahoo Finance |
| **Forex** | Fiat and crypto pairs, period selection, primary-currency switching | Yahoo Finance |
| **Email** | Mailbox preview, reading pane, optional LLM summaries | Gmail, Outlook, IMAP |
| **Resources** | CPU, memory, and process monitoring | Local system information |
| **Gallery** | Rotating image viewer with terminal image protocols | None |
| **Notes** | Vim-style Markdown notes with editing, undo/redo, and mouse support | None |
| **Feeds** | Image-enabled feed reader built on the News infrastructure | RSS/Atom feeds |

Widgets are independently feature-gated. You can build a small binary containing only the functionality you need.

---

## Installation

### From source

A recent Rust toolchain is required.

```bash
git clone https://github.com/Chetan-Nimbulkar/GlinTUI.git
cd GlinTUI

cargo build --release --features widgets-all