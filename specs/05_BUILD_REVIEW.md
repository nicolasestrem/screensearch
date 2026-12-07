# 05 - Build Review

v0.4.7 (tag `v0.4.7` on `15b1461`, published 2026-12-07) carries the 0.4.6 stabilisation run (never tagged on its own), the memory-pressure relief
(#175), the dev-only `evalfixture` work (#179, #180) and the 2026-12 reliability arc (U0 #184, U1
#185, U2 #187, part 2 PR #189). Their full build records, every ordered gate and review-fix pass
included, are archived at `specs/archive/05_BUILD_REVIEW.v0.4.7.md`; the v0.4.5 arc is at
`specs/archive/05_BUILD_REVIEW.v0.4.5.md`. New entries start below.

## Current arc

### 2026-12-07 - v0.4.7 release preparation (maintainer decision)

The maintainer chose to release the reliability arc as **0.4.7** and to cut the tag after merging.
PR #189 was squash-merged (`ae91850`) before this commit was pushed to it, so the release prep
was re-applied unchanged on `release/v0.4.7` from `main` (tree identical to the gated one, `git diff`
empty) and goes through its own PR; the tag goes on that PR's merge commit. 0.4.6 was never tagged, so 0.4.7 also carries the 0.4.6
stabilisation, the memory-pressure relief and U0-U2.

- Version: every declaration moved 0.4.6 -> 0.4.7 (`Cargo.toml`, `Cargo.lock` via
  `cargo update --workspace --offline`, `package.json`, `ui/package.json`, both npm locks,
  `src-tauri/tauri.conf.json`), plus the `docs/API.md` health example. Schema stays 15.
- Docs: `docs/release-notes/v0.4.7.md` (the body `release.yml` publishes), `CHANGELOG.md`
  `[0.4.7]` cut with a note that `[0.4.6]` was never published, `[0.4.5]` moved to
  `CHANGELOG-ARCHIVE.md`, README status and "New in v0.4.7", `01 §8` rewritten (retired bullets
  in `specs/archive/01_STATUS_HISTORY.md`), and the `05`-`08` sweep into
  `specs/archive/*.v0.4.7.md` with open `06`/`07` items left live.
- Correction found while writing the notes: the PR description said one automatic report retry;
  the code (`src-tauri/src/memory_retry.rs`, `AUTO_RETRY_MAX = 2`,
  `AUTO_RETRY_DELAYS_MS = [900_000, 7_200_000]`) and `CHANGELOG.md` say two (15 min, then 2 h).
  The PR description was fixed.
- Ordered gate on the bumped tree, every step in order:

```
$ npm ci -> [exit 0]
> eslint . -> [exit 0]
> tsc --noEmit && vite build -> [exit 0]
$ node scripts/check-quinn-security.mjs -> [exit 0]
$ node scripts/stage-mcp.mjs -> [exit 0]
$ cargo fmt --all -- --check -> [exit 0]
$ cargo clippy --locked --workspace --all-targets -- -D warnings -> [exit 0]
$ cargo build --locked --workspace -> [exit 0]
$ cargo test --locked --workspace -> [exit 0]
$ git diff --exit-code -- ui/src/bindings -> [exit 0]
$ cargo run --locked -p doctor -> [exit 0]
ALL STEPS PASSED
test results summed: passed=1918 failed=0 ignored=18
```

- A local `tauri build` of `0193c80` (pre-bump, updater artifacts off because the minisign key
  lives only in repository secrets) produced `ScreenSearch_0.4.6_x64-setup.exe` for the
  maintainer's manual test. The signed 0.4.7 installer comes only from `release.yml` on the tag.
- Released: the release PR merged as #190 (`15b1461`) and the maintainer pushed tag `v0.4.7` on
  it. `release.yml` run 47744771232 concluded `success` and published v0.4.7 (not draft, not
  prerelease, 2026-12-07T04:00:37Z) with `ScreenSearch_0.4.7_x64-setup.exe` (16150138 bytes),
  `ScreenSearch_0.4.7_x64-setup.exe.sig`, `latest.json` and `screensearch.pdb` (25309184 bytes);
  `releases/latest/download/latest.json` reports `"version": "0.4.7"`. The website download pin
  moved to v0.4.7 (screensearch-website PR #52), and screensearch.app serves the 0.4.7 installer.
- Not done: an observed updater delivery from an installed 0.4.5 to 0.4.7.


### 2026-12-07 - Launch-at-login hijacked by a dev build (`06` #170)

- Symptom (maintainer screenshot): after v0.4.7, logon opened a console log window and a WebView
  on "localhost refused to connect". `HKCU\...\Run\ScreenSearch` was
  `E:\GitHub\screensearch\target\debug\screensearch.exe`; the installed copy was the local
  `ScreenSearch_0.4.6_x64-setup.exe` test build (FileVersion 0.4.6). The v0.4.7 asset is correct:
  run 47744771232 logged `Built application at: D:\a\...\target\release\screensearch.exe`, and the
  `screensearch.exe` extracted from the published installer reads `Subsystem: 2 (2=GUI,3=console)`,
  `FileVersion 0.4.7`.
- Fix: `autostart_op` (dev builds leave the registration; release + on always re-enables).
- PR #192 review follow-up: release + off now deletes the Run value even when `is_enabled` is
  false (a Task Manager-disabled entry still exists) and tolerates an absent value
  (`ClearIfPresent`), so a failed probe no longer fails the save; the dev-build log moved to the
  `Leave` arm.
  - Gates: `cargo fmt --all -- --check` -> `FMT_OK`; clippy `-D warnings` -> `Finished`;
    `cargo test --workspace` -> `passed=1919 failed=0` (incl. `tests::autostart_op_decision_table
    ... ok`); bindings -> `BINDINGS_CLEAN`.
  - Real check (covers the settings-toggle path too: both go through `set_autostart`): release
    build with the `identifier`/`productName` overlay (`ProductName : ScreenSearch DevLaunch`),
    isolated profile with `app.run_at_startup` unset (off). Seeded `Run\ScreenSearch DevLaunch
    REG_SZ C:\bogus\screensearch.exe` and `StartupApproved\Run\ScreenSearch DevLaunch REG_BINARY
    030000001122334455667701` (Task Manager-disabled, so `is_enabled` is false). One boot:
    `cleared after ~1s`, `reg query ... /v "ScreenSearch DevLaunch"` -> `ERROR: The system was unable
    to find the specified registry key or value.`; isolated log `autostart lines: 0` (no reconcile
    warning); `Run\ScreenSearch` and `StartupApproved\Run\ScreenSearch` unchanged
    (`...\ScreenSearch\screensearch.exe ` / `020000000000000000000000`). Only the launched process
    tree was stopped; the seeded StartupApproved value was deleted.
  - `debug_assertions` as the dev proxy: `[profile.release]` sets no `debug-assertions` and
    `release.yml` passes no `--debug`, so packaged builds are release builds.
- Gates on the branch: `cargo fmt --all -- --check` -> `FMT_OK`; `cargo clippy --workspace
  --all-targets -- -D warnings` -> `Finished`; `cargo test --workspace` -> `passed=1919 failed=0`
  (incl. `tests::autostart_op_decision_table ... ok`); `git diff --exit-code -- ui/src/bindings` ->
  clean.
- Real checks: `npm run dev` with the setting on logged `INFO screensearch_lib: dev build:
  launch-at-login left to the installed app desired=true`, Run value unchanged (installed path).
  With the Run value set to `target\debug\screensearch.exe`, the branch release build
  (`npx tauri build --no-bundle`) rewrote it on boot to
  `E:\GitHub\screensearch\target\release\screensearch.exe`; the value was then restored to the
  installed path.

### 2026-12-07 - Kernel test flake: graph backfill completion-line capture (`06` #171)

- Symptom: `graph_backfill::tests::run_to_completion_logs_one_post_cluster_line_and_the_second_pass_repeats_it`
  failed on CI for `main` `262a8bf` (run 47827133465) and for PR #193 (run 47831871265) with
  `completion capture mismatch; latest=Some([])`, `left: []`. Earlier hardening `595d8a9` did not fix it.
- Reproduced locally: `cargo test --locked -p kernel --lib -- --test-threads=32`, 30 runs ->
  `stress: 30 runs, 2 failed`, both on this test.
- Cause (`tracing-core` 0.1.36 `src/callsite.rs`): `Dispatchers::register_dispatch` sets
  `has_just_one` when one live dispatcher remains, and `Rebuilder::JustOne` then evaluates a newly
  registered callsite against the *current thread's* default. When another test thread first reached
  `log_completion`'s `tracing::info!` with no subscriber, the callsite was cached `Interest::never`
  for every thread, so the capture never saw the line.
- Fix (test only): `capture_scope` keeps a second live `tracing::Dispatch` for the scope, the
  pattern `graph_cluster`'s pass-line capture already uses. No production code changes.
- Same stress with the fix: `stress with fix: 60 runs, 0 failed`; last run `test result: ok. 307
  passed; 0 failed`. `cargo fmt --all -- --check` -> `FMT_OK`; `cargo clippy --locked -p kernel
  --all-targets -- -D warnings` -> `Finished`.
