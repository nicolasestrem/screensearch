# 08 - AI Changelog

v0.4.8 (tag `v0.4.8`) ships the launch-at-login fix (`06` #170, PR #192); its record and the
v0.4.7 release record are archived at `specs/archive/08_CHANGELOG_AI.v0.4.8.md`. v0.4.7 (the 0.4.6
stabilisation, the memory-pressure relief, `evalfixture` and the 2026-12 reliability arc) is at
`specs/archive/08_CHANGELOG_AI.v0.4.7.md` and the v0.4.5 arc at `specs/archive/08_CHANGELOG_AI.v0.4.5.md`;
those archives are frozen and this live file carries only the current arc.

## Current arc

### 2026-12-27 - CSS selector parser security update

Raised the UI override floor for `postcss-selector-parser` to 7.1.8 and
locked 7.2.1 for Dependabot #63.

### 2026-12-07 - v0.4.8 release preparation

Version 0.4.7 -> 0.4.8 across all declaration sites, release notes `docs/release-notes/v0.4.8.md`,
`CHANGELOG.md` `[0.4.8]` (with `[0.4.7]`/`[0.4.6]` archived), README and `01 §8` updated, `05`-`08`
archived to `specs/archive/*.v0.4.8.md`. Ordered gate ALL STEPS PASSED, 1919 passed / 0 failed /
18 ignored. Branch `release/v0.4.8`.

### 2026-12-07 - Kernel test flake fixed (`06` #171)

`crates/kernel/src/graph_backfill.rs` test support: `capture_scope` returns a `CaptureScope` that
keeps a second live `tracing::Dispatch`, so `tracing-core`'s single-dispatcher path can no longer
cache the completion line's callsite as disabled. Test-only; stress 60/60 green at 32 threads
(2/30 failed before). Branch `fix/kernel-tracing-capture-flake`.

### 2026-12-27 - Archive dependency security update (`06` #172)

Raised the updater dependency floor to 2.14.1. This removes its separate `zip`
4.6.1 copy and resolves the patched 9.9.0 release already used by inference.
