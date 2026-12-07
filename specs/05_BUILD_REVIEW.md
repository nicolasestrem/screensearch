# 05 - Build Review

v0.4.8 (tag `v0.4.8`) ships the launch-at-login fix (`06` #170, PR #192). Its build record and the
v0.4.7 release record are archived at `specs/archive/05_BUILD_REVIEW.v0.4.8.md`; v0.4.7 (the 0.4.6
stabilisation, the memory-pressure relief, `evalfixture` and the 2026-12 reliability arc) is at
`specs/archive/05_BUILD_REVIEW.v0.4.7.md` and the v0.4.5 arc at
`specs/archive/05_BUILD_REVIEW.v0.4.5.md`. New entries start below.

## Current arc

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
