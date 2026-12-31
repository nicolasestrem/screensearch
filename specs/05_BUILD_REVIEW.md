# 05 - Build Review

v0.4.8 (tag `v0.4.8`) ships the launch-at-login fix (`06` #170, PR #192). Its build record and the
v0.4.7 release record are archived at `specs/archive/05_BUILD_REVIEW.v0.4.8.md`; v0.4.7 (the 0.4.6
stabilisation, the memory-pressure relief, `evalfixture` and the 2026-12 reliability arc) is at
`specs/archive/05_BUILD_REVIEW.v0.4.7.md` and the v0.4.5 arc at
`specs/archive/05_BUILD_REVIEW.v0.4.5.md`. New entries start below.

## Current arc

### 2026-12-31 - Report quality arc, leftovers of Part 1 (`06` #177-#180)

Branch `report-quality-leftovers`, from `main` at `fc3fdcf`. Two independent reviews, of the kernel and of the whole
diff, found four wrong texts, a spec sentence and two changelog entries that said too much, and gaps in the tests;
all are answered.

**Gate**, in CI order; the counts are summed over all test binaries:

```text
npm ci 0
lint 0
✓ built in 2.38s
fmt 0
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 5.70s
build 0
test 0
91 suites, 2065 passed, 0 failed, 18 ignored
bindings 0
```

**Failing first.** Before the change the new tests for the small context, the day, the mixed captures and the week
of left-out captures failed (5 failed, 159 passed in the kernel's report tests), and so did three digest tests (71
passed, 3 failed). The insights test fails with the former read limit of 1,000.

**On a copy of the real database** (temporary test, removed; counts only):

| Week from | Rows before | Rows now | Closing line |
|---|---|---|---|
| 2026-12-14 | 88 | 42 | 46 rows, about 1 h 48 min |
| 2026-12-21 | 89 | 46 | 43 rows, about 1 h 38 min |
| 2026-12-28 (partial) | 35 | 16 | 19 rows, about 50 min |

Three stretches whose captures looked left out went through the report service: two ended with "Nothing to report"
and no model; the third holds a capture of the second monitor and went on to a model. The check took at most 26 ms
on these weeks. Reading 10,000 insights took 239 ms in a debug build; the copy holds 15.

**Not run:** no report was written by a real model with this change, and no digest was sent to Telegram.

**CI tests of `crates/store`** (`07`): the changed allocator file passed 20 of 20 local runs. With the database
locked by a second connection for 7 s (temporary test, removed) a plain insert failed with "database is locked" and the
insert with the retry went through. The CI failure itself was never reproduced here, so only GitHub can show that it is
gone.

### 2026-12-30 - Report quality arc, Part 1: build and verification (`06` #173-#176, A167)

Branch `report-quality-2026-12`, after maintainer approval of A167. Four independent reviews (silent
failures, A167 line by line, code, test quality) were answered in code; what was left is in `07`.

**Gate**, in CI order; the counts are summed over all test binaries. After it, only one test phrase in
`src-tauri/src/memory_telegram.rs` changed (`18a2717`); fmt, clippy and the 260 app tests were rerun and pass:

```text
fmt 0
ui lint 0
✓ built in 3.81s
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 25.13s
test 0
91 suites, 2029 passed, 0 failed, 18 ignored
bindings 0
```

`cargo clippy --workspace --all-targets -- -D warnings` on the same code:
`Finished `dev` profile [unoptimized + debuginfo] target(s) in 8.80s`. `npm ci` ran on the branch before it.

**Replay of the new engine** (Quality tier, database copy, graphics card partly shared):

| Window | Runs | Seconds | Passes | Frames selected and read | Periods covered |
|---|---|---|---|---|---|
| 2026-12-29 | 5 | 71 to 85 | 18 | 40 of 40 | 1 of 1 |
| 2026-12-24 | 1 | 222 | 45 | 40 of 40 | 1 of 1 |
| 2026-12-14 to 12-29 | 1 | 273 | 55 | 64 of 64 | 16 of 16 |
| Each day 2026-12-14 to 12-20 and 12-28 | 8 | 49 to 370 | 18 to 44 | 40 of 40 | 1 of 1 |
| Recall, focus prompt, session recap | 3 | 16 to 36 | 7 to 10 | all | all |

No run failed, was truncated or had a blank pass. On 2026-12-29 the runs wrote 21 to 31 activity lines and
5 to 10 items and removed 2 to 13 lines; the 16-day report has 175 activity lines, 4 to 23 for each day.
Code writes the clock times; the check script found 299 of 299 within 5 minutes of the cited capture.
Frame 47079 is cited by none of the five 2026-12-29 reports.

**Items judged by hand** (the 43 items of the five 2026-12-29 runs, against the stored screen text): 27
useful, 13 noise (page menus, generic instructions), 3 wrong about their state (two present an
assistant's proposal as the user's decision, one lists a finished step as still to come). No quote was
invented. This is the limit of the installed 4B model, not of the check: a real quote does not prove that
the sentence in front of it reads it correctly.

**Trial in the app.** `npm run dev` with its own identifier on a database copy; Telegram off, output in a
scratch folder. The schedule's catch-up wrote seven dailies (2026-12-23 to 12-29) and two more were run by
hand for 12-21 and 12-22: nine runs, all OK, 18 to 45 passes. The saved files, `Index.md`, the history and the
report view were checked in the running app; the time table fits without sideways scrolling.
The weekly run for 2026-W52 ended PARTIAL and named 12-21 and 12-22, as `03 §8e` asks: runs of chosen dates are
not consumed. All 108 of its lines trace to the day they name (52 passes, 110 of 110 frames).
To check a full week too, the two hand-made runs were relabelled as scheduled ones directly in the test database
and the week was run again: OK, 7 of 7 days, 132 lines that all trace to their day (50 passes, 84 of 84 frames).
That run shows the engine on seven days, not what the app does by itself with such runs.

**Digest on real reports.** `digest_chunks` was run over the ten saved reports by a throwaway test, sending
nothing: no item quote appears in any of the ten texts, and 5 item lines were left out because their own words
hold quoted text or repeat the quote. For the longest day and for the week the length bound cuts the text before the items, for another day inside them
(`07`).

**Not verified.** The Default answer tier (not installed); a Telegram send (switched off in the trial;
the digest is covered by tests); other models.

**Review follow-up (PR #200).** The step that restores a window the activity pass left out recognised
windows by their heading. A heading is display text with a title cut at 80 characters, so two windows of a
period could share one; a line about the first then hid the loss of the second, and the report stayed OK.
Windows are now recognised by their full key. The new test
`a_left_out_window_is_not_mistaken_for_one_with_the_same_heading`, before the fix and in the gate after it:

```text
  left: ["- 00:00: all about one thing [frame 1]", "- 00:20: note [frame 9]"]
 right: ["- 00:00: all about one thing [frame 1]", "- 00:10: note [frame 5]", "- 00:20: note [frame 9]"]
test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 374 filtered out

FMT_OK
clippy exit 0
test exit 0
91 suites passed=2030 failed=0 ignored=18
BINDINGS_CLEAN
```

Second round, two more findings, each with a test that failed first. A line shows at most four references
but spoke for every window it cited, so a fifth window or day could lose its only source without getting its
note back; only the references shown count now. And the time table skipped the ellipsis rule of `03 §8d`, so
a long quotation in a window title reached the Telegram digest; the rule now covers the app and title of a
row, and its times stay. The gate after both:

```text
clippy exit 0
kernel exit 0
app exit 0
rest exit 0
91 suites passed=2032 failed=0 ignored=18
FMT_OK
BINDINGS_CLEAN
```

The replays above were not repeated for these changes.

### 2026-12-30 - Report quality arc: replay tool and baseline (`06` #173-#176, A167 proposed)

Branch `report-quality-2026-12`. No product code: the branch holds the A167 proposal and a dev-only
`report` subcommand in `crates/evalfixture`, which is not bundled with the app.

**Tool.** `ssv2c-evalfixture report` runs the shipped report engine N times over a copy of a database
and keeps every result. It refuses a database, scratch or output path inside the installed app's data
folder, uses its own pidfile so that it cannot stop the app's model server, and downloads nothing.
`cargo fmt --all -- --check`, then clippy and tests for the crate (`ts-rs` attribute warnings left
out):

```text
fmt exit 0
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 1.19s
clippy exit 0
     Running unittests src\lib.rs (target\debug\deps\evalfixture-7a608296cf5100bd.exe)
test result: ok. 24 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.06s
     Running unittests src\main.rs (target\debug\deps\ssv2c_evalfixture-9adcdef9297b38c8.exe)
test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s
     Running tests\export_determinism.rs (target\debug\deps\export_determinism-fb07bac29411f42d.exe)
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.42s
     Running tests\fixture_determinism.rs (target\debug\deps\fixture_determinism-7ffac2d4cfe7d489.exe)
test result: ok. 9 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 11.20s
     Running tests\serve_api.rs (target\debug\deps\serve_api-cff599412d70e7b1.exe)
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.17s
test exit 0
```

The full workspace gate and the UI build have not been run on this branch. They are due before a PR.

**Baseline.** Today's engine on 2026-12-29, output of the scoring script over all 50 runs (its
`examples` line is left out because it quotes report text):

```text
  runs: 50
  Activity has a clock time: 16
  items: 216
  items citing a shown frame: 0
  mentions insights block: 33
  headings differ from the required five: 39
  no-activity claim in Overview/Activity: 7
  Activity under 40 words, no bullets: 1
  seconds: median 33.5, max 53.6
```

The seven "no-activity" flags were read by eye: run 5 is an empty report over 35 summarized frames,
run 49 names two topics and wrongly says nothing else happened, the other five are false alarms. The "required five" line overstates the problem: it also demands an
Overview, which `03 §8c` does not require. Counted against the four headings of `03 §8c`:

```text
runs 50 all four asked-for headings present 12 missing one or more 38
Counter({'activity': 38, 'explicitly evidenced decisions': 6, 'open questions': 6, 'next steps': 6})
```

The Activity section is mostly renamed, not missing; the cause and its effect on promotion are in A167.
The prototype results and what they changed in the proposal are
in `06` A167, Measurements.

**Corrected on the way.** Prototype 1's valid citations were first read as support for the proposal.
Comparing its clock times with the stored capture times gave 0 of 64 within 5 minutes, so A167 (c) and
(d) were rewritten: code writes the times, and items need a quote that code can find.

**Multi-day baseline, finished later the same day** (same engine; the graphics card was shared with
other test runs, so the times are upper bounds):

| Window | Runs | Seconds | Passes | Frames sampled | Runs marked truncated | Runs citing no frame |
|---|---|---|---|---|---|---|
| 2026-12-24 to 12-29 | 10 | 119 to 419 | 37 to 39 | 192 | 2 (136 of 192 summarized) | 9 |
| 2026-12-14 to 12-29 | 2 | 394, 544 | 42, 43 | 188 | 1 (159 of 188, 14 of 16 days) | 1 (the other cites one frame) |

One of the ten six-day reports has a section named exactly `Activity`, and neither long one does.
Several name days that lie outside the window or skip days inside it.

**Not verified.** Writing Activity in parts was not tried;
the Default answer tier is not installed; two October windows named in the design have no frames left.

### 2026-12-27 - CSS selector parser security update

The UI lockfile resolves `postcss-selector-parser` 7.2.1. ESLint exited
successfully, and the UI suite and production build reported:

```text
ℹ tests 174
ℹ pass 174
ℹ fail 0
✓ built in 5.18s
```

Review follow-up (PR #197), re-run on Linux with Node 22.24.0 at `fcf35ab`. `npm ci`,
`npm run lint`, `npm test` and `npm run build`, excerpts with each exit code echoed:

```text
added 346 packages, and audited 347 packages in 4s
1 moderate severity vulnerability
ci exit 0

> screensearch-ui@0.4.8 lint
> eslint .

lint exit 0

# tests 174
# pass 174
# fail 0
test exit 0

✓ built in 3.30s
build exit 0
```

GHSA-67xj-gfww-g738 (Dependabot #63) lists `>= 7.0.0, < 7.1.8` as vulnerable and 7.1.8 as
the first patched version, which matches the override floor. `npm audit` no longer reports
`postcss-selector-parser`. The remaining finding is `semver` 6.0.0 - 6.3.1
(GHSA-rfgr-cjwv-66j6); `main` has it too, and this change does not address it.

### 2026-12-07 - v0.4.8 release preparation (maintainer request)

The maintainer merged PR #192 (`262a8bf`) and asked for a tag and a release, with the updater and
the website in mind. `release.yml` refuses a tag that disagrees with the declared version, so the
bump goes through its own PR (`release/v0.4.8`) and the tag goes on that PR's merge commit.

- Version: every declaration moved 0.4.7 -> 0.4.8 (`Cargo.toml`, `Cargo.lock` via
  `cargo update --workspace --offline`, `package.json`, `ui/package.json`, both npm locks,
  `src-tauri/tauri.conf.json`), plus the `docs/API.md` health example. Schema stays 15.
- Docs: `docs/release-notes/v0.4.8.md`, `CHANGELOG.md` `[0.4.8]` cut with `[0.4.7]` and the
  unpublished `[0.4.6]` moved to `CHANGELOG-ARCHIVE.md`, README status and "New in v0.4.8", `01 §8`,
  and the `05`-`08` sweep into `specs/archive/*.v0.4.8.md` (open `06`/`07` items left live).
- Ordered gate on the bumped tree, every step in order:

```
$ npm ci -> [exit 0]
$ cd ui && npm ci -> [exit 0]
$ cd ui && npm run lint -> [exit 0]
$ cd ui && npm run build -> [exit 0]
$ node scripts/check-quinn-security.mjs -> [exit 0]
$ node scripts/stage-mcp.mjs -> [exit 0]
$ cargo fmt --all -- --check -> [exit 0]
$ cargo clippy --locked --workspace --all-targets -- -D warnings -> [exit 0]
$ cargo build --locked --workspace -> [exit 0]
$ cargo test --locked --workspace -> [exit 0]
$ git diff --exit-code -- ui/src/bindings -> [exit 0]
$ cargo run --locked -p doctor -> [exit 0]
ALL STEPS PASSED
test results summed: passed=1919 failed=0 ignored=18
```

- Dependabot reports 3 open alerts (critical, high, moderate) on `zip` < 9.0.5. The workspace's own
  `zip` is 9.9.0; the vulnerable copy is `zip` 4.6.1, pulled only by `tauri-plugin-updater` 2.10.1
  (`cargo tree -i zip@4.6.1`). `cargo update -p tauri-plugin-updater --dry-run` offers 2.12.0
  (2.14.1 needs a manifest change). Not changed in this release: it is the updater path itself and
  goes through its own PR.
- Release dry run (maintainer-approved `workflow_dispatch` on `release/v0.4.8`, run 47828480825):
  `completed success`. Artifact `updater-bundle`: `ScreenSearch_0.4.8_x64-setup.exe` (16144716
  bytes), its `.sig`, `latest.json`, `screensearch.pdb` (25309184 bytes). `latest.json`:
  `version 0.4.8`, `windows-x86_64` URL
  `https://github.com/nicolasestrem/screensearch/releases/download/v0.4.8/ScreenSearch_0.4.8_x64-setup.exe`,
  signature equal to the `.sig` file. The minisign signature checked against the `tauri.conf.json`
  updater pubkey: `keyid match true`, `file signature: VALID`, `global signature: VALID`. The
  `screensearch.exe` extracted from the installer: `Subsystem: 2 (2=GUI,3=console)`,
  `FileVersion : 0.4.8`. The tagged run rebuilds; these facts are re-checked on the published assets.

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

### 2026-12-27 - Updater archive dependency (`06` #172)

The updater now resolves one archive crate with inference. A locked offline Cargo
resolution and a check of the updater's lockfile entry produced:

```text
Locked packages:
tauri 2.12.7
tauri-plugin-updater 2.14.1
zip 9.9.0
Updater resolves only the patched archive crate.
```

Windows build and updater installation behavior require native verification.

Review follow-up (PR #196), run on Linux at `8297d81`. `cargo tree --locked -i zip
--target x86_64-pc-windows-msvc` (checkout paths shortened):

```text
zip v9.9.0
├── inference v0.4.8 (crates/inference)
│   ├── evalfixture v0.4.8 (crates/evalfixture)
│   └── screensearch v0.4.8 (src-tauri)
└── tauri-plugin-updater v2.14.1
    └── screensearch v0.4.8 (src-tauri)
```

Lockfile scope: a script compared `Cargo.lock` with `main` `51d5cc7` and walked the
dependencies of `tauri`, `tauri-build` and `tauri-plugin-updater`:

```text
new/changed versions: 65 outside tauri/updater closure: []
```

The churn is not a blanket update. The updater 2.14.1 manifest requires `tauri` 2.12,
`minisign-verify` 0.3, `base64` 0.23 and, on Windows, `zip` 9. Resolving the same manifest
edit from `main`'s lockfile without holding Tauri back selects `tauri` 2.13.1 and changes
more crates, so this lockfile is the narrower one.

The signature check (`minisign-verify` 0.2.5 -> 0.3.2) and the archive reader (`zip` 4.6.1
-> 9.9.0) both change on the update path. A signed old-to-new installation on Windows has
not been observed (`07`, updater dependency verification).
