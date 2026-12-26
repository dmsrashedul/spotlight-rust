# Gemini fix-8 — autostart visible window (2026-12-26)

Bug (Rashed's PC, v0.1.7): after turning Windows on, the Spotlight
search box was already open on the desktop. Root cause audit:
`ui.rs` called `show_window(hwnd)` unconditionally on every launch,
there was no argument parsing, and the installer's HKCU Run value
(and tray "Start with Windows" toggle) launched `spotlight.exe`
with no flag — so logon autostart looked exactly like a manual launch.

## Fix instruction (summary)

- Hidden by default at logon: autostart launches with
  `--hidden` / `--tray`; manual launch (no flag) shows; `--show`
  forces visible. Last recognised flag wins, unknown args ignored.
- Installer Run value and tray autostart toggle both write
  `"spotlight.exe" --hidden`; upgrade rewrites the Run value.
  Post-install launch stays flagless (manual show = proof it works).
- Single visibility gate: every show/hide goes through one
  `set_visible(hwnd, visible, reason)` with reason logging
  `[START]` / `[SHOW]` / `[HIDE] reason=...` in the diag log
  (manual, force-show, smoke, autostart-hidden, hotkey, tray,
  tray-menu, second-instance, esc, focus-loss, open-result).
- Index publish / resume / display changes never show the window.
- Focus-loss hide keeps its 300ms post-show grace guard.
- Hotkey and tray toggle through the same gate.
- Second instance: manual/`--show` signals the first instance to
  show; `--hidden` second launch stays hidden (no signal).
- Explorer restart (`TaskbarCreated`): re-add tray icon only,
  window visibility unchanged.
- Unit tests: launch-mode parsing + visibility-gate transitions
  (pure logic in `crates/common`).
- Smoke/screenshot env (`SPOTLIGHT_SMOKE` / `SPOTLIGHT_QUERY`)
  still shows the window for verification.

Implemented in v0.1.8: `parse_launch_mode` + `VisibilityGate` in
`crates/common/src/lib.rs`, gate + reason logging in
`crates/app/src/ui.rs`, Run value in `installer.nsi`.
