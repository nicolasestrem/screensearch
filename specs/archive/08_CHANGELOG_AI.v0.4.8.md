# 08 — AI Changelog

Archived on the v0.4.8 release sweep (2026-12-07). v0.4.8 ships one fix: dev builds never touch the Windows launch-at-login entry, and a release build re-points it at itself (`06` #170, PR #192). This file also holds the v0.4.7 release record, written after the v0.4.7 sweep. Text below is moved verbatim from the live log.

## Shipped in v0.4.8

### 2026-12-07 - v0.4.7 release preparation

Version 0.4.6 -> 0.4.7 across all declaration sites, release notes `docs/release-notes/v0.4.7.md`,
`CHANGELOG.md` `[0.4.7]`, README and `01 §8` updated, `05`-`08` archived to
`specs/archive/*.v0.4.7.md`. Ordered gate ALL STEPS PASSED, 1918 passed / 0 failed / 18 ignored.
PR #189 merged as `ae91850` and the release PR as #190 (`15b1461`); the maintainer tagged `v0.4.7`
on `15b1461`. Release run 47744771232 succeeded and published the installer, `.sig`, `latest.json`
(`0.4.7`) and `screensearch.pdb`; the website download pin moved to v0.4.7 (screensearch-website #52).


### 2026-12-07 - Launch-at-login no longer hijacked by dev builds (`06` #170)

`src-tauri/src/lib.rs`: `set_autostart` and `reconcile_autostart` now go through one pure
`autostart_op(dev_build, desired, registered)`; dev builds leave the OS registration alone, a
release build with the setting on always re-enables (re-pointing the Run value at the running exe);
with it off, the Run value is always deleted (`ClearIfPresent` when the probe does not report it
registered), so an entry disabled in Task Manager no longer survives (PR #192 review).
New test `autostart_op_decision_table`. `03 §7d`, `docs/DEV_STATE_OVERRIDE.md`, `CHANGELOG.md`
Unreleased updated. Branch `fix/autostart-dev-build-hijack`.
