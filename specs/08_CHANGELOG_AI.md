# 08 - AI Changelog

v0.4.8 (tag `v0.4.8`) ships the launch-at-login fix (`06` #170, PR #192); its record and the
v0.4.7 release record are archived at `specs/archive/08_CHANGELOG_AI.v0.4.8.md`. v0.4.7 (the 0.4.6
stabilisation, the memory-pressure relief, `evalfixture` and the 2026-12 reliability arc) is at
`specs/archive/08_CHANGELOG_AI.v0.4.7.md` and the v0.4.5 arc at `specs/archive/08_CHANGELOG_AI.v0.4.5.md`;
those archives are frozen and this live file carries only the current arc.

## Current arc

### 2026-12-31 - Two contradictions in `03` corrected (`06` #181, #182)

Text only, after the maintainer's ruling. `03 §7f.6` now says that `daily_run_ids` is no part of a public
response; `03 §8c` names the headings that reports have today. Both follow the code, which is unchanged. The unset
`synchronous` of the store stays as it is (`07`). Branch `spec-saved-report-fields`.

### 2026-12-31 - Report quality arc, leftovers of Part 1 (`06` #177-#180)

A window whose text-bearing captures are all left out ends NO_DATA before a model is acquired
(`report_service.rs` `empty_window`, `reports.rs` `only_left_out`), for the week too, and such a day no
longer makes its week PARTIAL. A context without room for one capture ends `INVALID_CONFIG` before any
pass and names both settings. The weekly time table folds rows under 5 minutes into one line
(`report_facts.rs`), and the digest sends the first five rows (`memory_telegram.rs`). The insights bound of
1,000 counts after the date rule, over a read bounded at 10,000. Tests added for the rules of the cited
engine that none covered, and for real engine output through the digest and promotion. No schema change
(stays 15). Normative text in `03 §8c` to `§8e`. Branch `report-quality-leftovers`.

### 2026-12-30 - Report quality arc, Part 1 build (`06` #173-#176, A167 approved)

Durable and weekly reports are written from notes per window, and code checks every citation and quote
(`crates/kernel/src/reports/cited.rs`, `report_notes.rs`); the time table and the frame selection are
computed (`report_facts.rs`) from two new store reads (`crates/store/src/report_frames.rs`). Recall
reports and session recaps keep free prose and get the same table, labels and insights rule. The app
adds the PARTIAL reason, `coverage_rule: 3`, a digest without item quotes and promotion of the new list;
the UI shows the new marks. After review, a model that answers nothing is named as the cause of a failed
report, and longer quoted text in any digest line becomes an ellipsis. After the PR review, a window left out of Activity
is recognised by its full identity, not by its cut title; a line speaks only for the references it shows; and
the ellipsis rule covers window titles in the digest. No schema change (stays 15). Normative text in `03 §8`, `§8b` to `§8e`.

### 2026-12-30 - Report quality arc, Part 1 proposal and replay tool (`06` #173-#176)

Proposed amendment A167 (approved later the same day): labelled material, a computed time section,
checked citations and quotes, a PARTIAL reason for reports that say nothing happened, insights limited
to the report window. Q7 is decided as one "Possible decisions and follow-ups" list and Q8 as quotes
in the saved report but never in Telegram; Q1 to Q6 are open. Added the dev-only `ssv2c-evalfixture
report` subcommand (`crates/evalfixture/src/report.rs`; the answer-sidecar setup in `serve.rs` is now
shared) and measured today's engine (50 runs of one day) and two prototypes with the results recorded in A167. Known gaps
in `07`, build record in `05`, usage in `docs/TESTING.md`. Branch `report-quality-2026-12`.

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
