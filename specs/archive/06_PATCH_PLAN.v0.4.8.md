# 06 — Patch Plan

Archived on the v0.4.8 release sweep (2026-12-07). v0.4.8 ships one fix: dev builds never touch the Windows launch-at-login entry, and a release build re-points it at itself (`06` #170, PR #192). This file also holds the v0.4.7 release record, written after the v0.4.7 sweep. Text below is moved verbatim from the live log.

## Added by the 2026-12-06 reliability arc (closed in this release)

| # | Priority | Issue | Source (spec §, file:line) | Fix | Status |
|---|---|---|---|---|---|
| 170 | P2 | **A dev build hijacked the Windows launch-at-login entry.** After the v0.4.7 release, logon launched `target\debug\screensearch.exe` (console window + `devUrl` with no Vite server: "localhost refused to connect"). A debug build shares the installed app's Run value name and persisted `app.run_at_startup`, so `enable()` wrote the debug exe's path; `reconcile_autostart` trusted `is_enabled()`, which checks presence, not path, so the installed release never repaired it. The release asset itself was correct (run 47744771232: `Built application at: ...\target\release\screensearch.exe`). | `03 §7d`; `src-tauri/src/lib.rs` `set_autostart` / `reconcile_autostart`; `auto-launch` 0.5.0 `windows.rs` `is_enabled` | Pure `autostart_op(dev_build, desired, registered)`: dev builds `Leave`; release + desired on always `Enable` (re-points to the running exe); release + off `Disable` when the probe says registered, else `ClearIfPresent` (best-effort delete, since `is_enabled` is false for a Task Manager-disabled entry; PR #192 review). Table test `autostart_op_decision_table`. | Fixed on `fix/autostart-dev-build-hijack` (PR open, awaiting review) |
