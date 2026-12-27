# 05 - Build Review

v0.4.8 (tag `v0.4.8`) ships the launch-at-login fix (`06` #170, PR #192). Its build record and the
v0.4.7 release record are archived at `specs/archive/05_BUILD_REVIEW.v0.4.8.md`; v0.4.7 (the 0.4.6
stabilisation, the memory-pressure relief, `evalfixture` and the 2026-12 reliability arc) is at
`specs/archive/05_BUILD_REVIEW.v0.4.7.md` and the v0.4.5 arc at
`specs/archive/05_BUILD_REVIEW.v0.4.5.md`. New entries start below.

## Current arc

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
