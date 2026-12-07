# 08 - AI Changelog

v0.4.7 (tag `v0.4.7` on `15b1461`, published 2026-12-07) carries the 0.4.6 stabilisation run (never tagged on its own), the memory-pressure relief
(#175), the dev-only `evalfixture` work (#179, #180) and the 2026-12 reliability arc (U0 #184, U1
#185, U2 #187, part 2 PR #189). Their full record is archived at
`specs/archive/08_CHANGELOG_AI.v0.4.7.md` (the v0.4.5 arc at `specs/archive/08_CHANGELOG_AI.v0.4.5.md`);
those archives are frozen and this live file carries only the current arc.

## Current arc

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

### 2026-12-07 - Kernel test flake fixed (`06` #171)

`crates/kernel/src/graph_backfill.rs` test support: `capture_scope` returns a `CaptureScope` that
keeps a second live `tracing::Dispatch`, so `tracing-core`'s single-dispatcher path can no longer
cache the completion line's callsite as disabled. Test-only; stress 60/60 green at 32 threads
(2/30 failed before). Branch `fix/kernel-tracing-capture-flake`.
