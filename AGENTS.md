# CleanKakao

## Project Overview
KakaoTalk PC ad-blocking system tray app for Windows.

## Architecture
Walks the KakaoTalk window hierarchy via the Win32 API, identifies ad child windows, hides them with `ShowWindow(SW_HIDE)`, and reclaims the freed space by repositioning the content area with `SetWindowPos`. The host app lives in the tray; the iced settings window runs as a separate `--settings` subprocess. A WinEvent hook watches KakaoTalk window show/create/move/restore events so ad blocking is reapplied immediately after restore.

## Data Flow
1. On launch, load config from `%LocalAppData%\cleankakao\config.toml` (fall back to defaults if missing).
2. `process_watcher` periodically polls for the `KakaoTalk.exe` or `KakaoTalkUI.exe` process.
3. When KakaoTalk is detected and its main HWND is ready, `adblocker` scans the window hierarchy and hides ad surfaces.
4. `window_events` installs out-of-context WinEvent hooks for the KakaoTalk PID and triggers short reapply bursts after foreground, restore, create/show, and location-change events.
5. A periodic fallback worker reapplies blocking while KakaoTalk is running.
6. When the user opens settings from the tray menu, spawn the `--settings` subprocess and render the iced settings window there.
7. Settings changes are saved to disk; the tray process polls the config file, refreshes shared config, updates the tray icon/check state, and calls `apply_all` or `restore_all` live.

## Tech Stack
- **Language**: Rust 1.95
- **Win32 API**: `windows` crate v0.62 — `FindWindowW`, `EnumWindows`, `EnumChildWindows`, `EnumThreadWindows`, `ShowWindow`, `SetWindowPos`, `SetWinEventHook`, `CreateToolhelp32Snapshot`.
- **System tray**: `tray-icon` v0.26 + `muda` v0.21 (context menu).
- **Settings window UI**: `iced` v0.14 with a custom WinUI3 theme.
- **Settings storage**: `serde` v1 + `toml` v1.1.
- **Automatic updates**: `reqwest` v0.13 with native TLS against GitHub Releases. Automatic checks notify; settings offers manual check and deliberate download/apply/restart. Only matching-architecture EXE assets with a GitHub SHA-256 digest are offered. A copied helper waits for settings/tray exit, replaces the portable EXE with rollback on replacement/launch failure, and restarts with `--updated`.
- **Build / deployment**: `cargo` + `winres` for Windows executable metadata + GitHub Actions tag releases.

## Project Layout
- `src/main.rs` — entry point, tray + event loop, `#![windows_subsystem = "windows"]` so release builds have no console.
- `src/adblocker.rs` — ad-window detection and hide/resize logic.
- `src/adblocker/qt.rs` — ad slot detection and clipping for the Qt client.
- `src/adblocker/qt/frame.rs` — frame window that draws the border and shadow of the clipped main window.
- `src/process_watcher.rs` — KakaoTalk process discovery and lifecycle tracking.
- `src/window_events.rs` — WinEvent hook worker for restore/show/create/location-change reapply triggers.
- `src/config.rs` — TOML config load/save (defaults + user overrides).
- `src/tray.rs` — `tray-icon` + `muda` wiring, tray events.
- `src/ico.rs` — picks the best-fit image from embedded `.ico` bytes for the tray and window/taskbar icons.
- `src/win32.rs` — shared Win32 helpers (`class_name`, `window_text`).
- `src/constants.rs` — shared constants (e.g. KakaoTalk executable names).
- `src/ui/` — iced settings window.
  - `settings.rs` — window state + `Message` enum.
  - `theme.rs` — custom WinUI3-style theme.
- `src/updater.rs` — GitHub Releases update check, periodic update worker, and Windows toast notification.
- `src/update_install.rs` — verified download handoff, helper process, portable EXE replacement/rollback, and staging cleanup.
- `build.rs` — embeds Windows executable resources such as icon and version metadata.
- `.github/workflows/release.yml` — version-validated tag build/test, ZIP plus `cleankakao-windows-x86_64.exe` upload to a draft release. Publish manually; never replace published assets. Asset names must match `updater.rs` process-architecture selection.
- `assets/` — build-time embedded icons and fonts: `icon_active.ico`, `icon_inactive.ico`, `fonts/FluentSystemIcons-Regular.ttf`, `fonts/PretendardJP-Medium.otf`, and `fonts/PretendardJP-SemiBold.otf`.

## Build & Run
- Dev: `cargo run`
- Release: `cargo build --release` — produces a size-optimized binary (`opt-level = "z"`, LTO, strip, single codegen unit).
- Logging: set `RUST_LOG=cleankakao=debug` to see `log` crate output.

## Coding Conventions
- Rust 2024 edition.
- `snake_case` for items, modules, and files.
- Comments are written in English.
- Unsafe blocks are limited to Win32 API calls.
- Every `unsafe` block carries a `// SAFETY:` comment explaining why the invariants hold.

## KakaoTalk Window Structure
- Main window title: "카카오톡" / "KakaoTalk" / "カカオトーク" (match all three for locale coverage).
- Relevant classes: `EVA_ChildWindow`, `EVA_Window`, `EVA_Window_Dblclk`, Chrome render/widget surfaces, and `Chrome Legacy Window`.
- Qt client (`KakaoTalkUI.exe`, installed as a separate app): every window is `Qt<version>QWindowIcon`. The main view is a single HWND with no child panes, and the ad slot does not collapse. Ads come in two forms: painted into the main window with no HWND of their own, or a top-level WebView2 window owned by the main window.
- Qt client handling (`adblocker/qt.rs`): find the slot from the UI Automation tree (gap below the `StackView*` content), hide the WebView2 window, grow the main window by the slot height, and clip that height off with `SetWindowRgn`. Goal: the visible window keeps the size and look of an unmodified one. The main window loses `WS_CAPTION | WS_THICKFRAME` and its round-corner preference, because either makes DWM draw a shadow at the unclipped size; `qt/frame.rs` supplies border, shadow, corners, and resize borders at the visible size. The grown height is stored in `kakaotalk_height`, since KakaoTalk reopens at its last size.
- Qt client popup ads: the executable contains an `appUI_ad_richpop` module, but its window has not been observed. Hide only frameless Qt windows in the bottom-right corner that have the size of the legacy rich pop, hold web content, or expose a UI Automation class containing `richpop`. Message alerts (short strips) and menus (narrower) share the corner.
- Never toggle `DWMWA_NCRENDERING_POLICY` on the Qt main window: it then rejects regions until KakaoTalk restarts.
- Ad-area handling principle (legacy client): hide ad windows with `ShowWindow(SW_HIDE)`, then expand known main content panes with `SetWindowPos`.

## Icon & UI
- Tray icon switches between `icon_active.ico` and `icon_inactive.ico` based on the blocking toggle.
- Settings window icons render via Fluent UI System Icons, and text uses Pretendard JP fonts loaded as iced fonts.

## Pitfalls & Safeguards
- **False positives**: do not hide non-ad windows (birthday greetings, polls, settings dialogs). Require PID/image verification plus strict class, parent, descendant, and geometry checks.
- **Cross-process isolation**: never touch windows that do not belong to the KakaoTalk process. Verify with both `GetWindowThreadProcessId` and `QueryFullProcessImageNameW`.
- **CPU usage**: process polling and periodic fallback are intentionally modest, while WinEvent hooks handle restore/show/create/move bursts. `apply_all` skips while the main window is minimized.
- **Startup timing**: after detecting the KakaoTalk PID, wait for the HWND to appear, then reapply repeatedly during a short startup window so late-created ad surfaces are caught.
- **Persistent banner frames**: ad content window and its outer frame window must be handled as a pair; hiding only one leaves a ghost.
- **Z-order side effect**: always pass `SWP_NOZORDER | SWP_NOACTIVATE` to `SetWindowPos`. Omitting these pins the main window above the chat window.
- **Restart detection**: when KakaoTalk is closed and relaunched, clear the cached HWND and any per-process state so the new PID is picked up cleanly.
- **Media protection**: video playback windows can resemble ads. Prefer class, parent, PID/image, and geometry checks over title-text keyword rules.
