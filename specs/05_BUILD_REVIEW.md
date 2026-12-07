# 05 - Build Review

The 0.4.5 arc shipped in v0.4.5. Ten phases, PRs #150-#166: P1 #150 `e27f42c`, P2 #151 `7e73e30`,
P3 #153 `0dfa2f5`, P4 #155 `aceca58`, P5 #157 `722f29e` (plus the review-fix pass #159), P6 #160
`6d906a7`, P7 #161 `5d15301`, `60c60d8`, `8e0883a`, P8 #164 `eb556d1`, P9 #165 `9112087` and
P10 #166 `e459185`. The full build record, every ordered gate, raw log excerpt, acceptance walk,
measured budget and review-fix pass included, is archived at
`specs/archive/05_BUILD_REVIEW.v0.4.5.md`. New entries start below.

## Current arc

### 2026-11-09 — Off-arc: memory pressure arm, level-2 relief, lazy embedder (branch, not shipped)

**Scope.** Branch `feat/memory-pressure-throttle`, built from a measurement pass against the
installed 0.4.5 build. Off-arc, no phase: four gaps found by that measurement, of which three are
implemented here and the fourth (`06` #23, the GPU arm's blindness) is measured and recorded with
options only, by instruction. Capture, OCR and storage stay structurally outside the worker pool —
they never throttle — and screenpipe was never touched.

**Why, and what the baseline actually says.** Every number below is the **installed 0.4.5 baseline,
measured before any change**, not this branch's footprint:

| Reading (installed 0.4.5, before this branch) | Value |
|---|---|
| App private bytes, text embedding model resident | 1352 MiB |
| App private bytes, `enrich.embed_text = false` | 119 MiB (delta 1233 MiB) |
| Available physical RAM held while the sidecar was loaded | ~5.8 GB |
| Commit charge held over the same window | ~8.4 GB |
| VRAM held over the same window | ~6.8 GB |
| GPU as PDH sums it, peak during vision inference | 37.6 % (`engtype_3d` max 25.5 %, `compute 0/1` 0 %) |
| GPU as `nvidia-smi` reads it, same inference | 96 % |

Two of those motivated the change. The shipped throttle's arms are CPU and GPU only, so a machine
that is out of RAM while ScreenSearch is idle never throttles: no `vision_tag` claims are happening,
and CPU/GPU stay quiet. And level 2 only paused lanes — it freed nothing, because the 6–8 GiB is
held by the sidecar, not by the workers.

The 119 MiB row is **not** an unload measurement. It is the same app with the embedder disabled, so
the delta says what the model costs. A separate isolated harness with the real cached model now
verifies the holder's own unload/reload lifecycle (next section); it does not project that 119 MiB
onto the whole app, and the reload latency is still untimed.

**What changed, by seam.**
- `traits`: `PressureSample` gains `mem_used_pct`, `commit_pct`, `avail_phys_mb`,
  `commit_charge_mb`, `commit_limit_mb` and `mem_monitored`; `ThrottleStatus` gains
  `mem_monitored`; `PressureProbe` gains `mem_monitored()`; `PressureRelief::release_memory()` is the
  new async relief contract. All re-exported, bindings regenerated.
- `sysmon`: `mem.rs` reads physical usage from `GlobalMemoryStatusEx` (`ullTotalPhys`/`ullAvailPhys`)
  and system commit from `GetPerformanceInfo` (`CommitTotal`/`CommitLimit` × `PageSize`) — two
  syscalls, and both must succeed or the sample is `mem_monitored = false`. MiB fields floor.
- `kernel`: the clock-injected `ThrottleMachine` gains the memory hysteresis (either reading hot at
  its enter threshold; both must cool below their exit thresholds; an unmonitored sample leaves the
  arm inactive) and the governor asks `io.relief` only on the transition into Sustained
  (`should_relieve(prev, lvl)`), awaited inline so a level is not republished mid-release. The hook
  is a late-bound `Arc<RwLock<Option<Arc<dyn PressureRelief>>>>`, so the kernel still depends only
  on `traits` and the composition root stays the owner.
- `inference`: one teardown path, `unload_reasoned(reason, skip_if_pinned)`, takes the request gate
  first and consults the pin only after it, so a preload landing during relief cannot be killed;
  it emits `Evicted`. Relief is rule A: `skip_if_pinned = true`, a pinned model survives and the
  skip is logged. Manual Unload clears the pin and passes `false`.
- `embeddings`: `LazyEmbedder` holder — allocates nothing until first use or eager `load_now`,
  single-flight loads, metadata without loading, a 30 s sweep that evicts only when no embed still
  holds the session (strong count 1 under the slot write); sweep and explicit unload return `false`
  while one is active, the load gate spans teardown so a reload cannot overlap it and is held by the
  load rather than by the awaiting caller (so a cancelled first embed cannot release the flight
  before the model is published — see the PR #175 review pass below), a completing embed stamps
  last-use before releasing its handle, teardown off the async worker thread.
- `src-tauri`: `init_embeddings` builds `Arc<LazyEmbedder<FastEmbedProvider>>`, loads eagerly so a
  first search after `Ready` is not cold, arms the unloader only after a successful load, and
  attaches it; the composition root installs the supervisor as `dyn PressureRelief`.
- Settings/UI: four memory thresholds and one idle TTL, all `file-only` and clamped, so the closed
  26-key UI ceiling is untouched. The Settings · Advanced throttle readout shows `RAM 71% (8.3 GiB
  available)` plus a Commit percentage from the same sample, reports available memory rather than
  "free", says "not monitored" instead of 0 %, and its level-2 line says the app tries to free the AI
  model's memory unless the user explicitly kept it loaded. The rail tooltip adds RAM and commit
  percentages.

**Narrow runtime evidence: the real-cached-model harness (PASS).** Run by the parent on 2026-11-09
with `path` dependencies on this branch's `embeddings`, `sysmon` and `traits`, the repository
lockfile, and the real fastembed cache copied to `Temp/ss-memory-proof/cache`. It did not launch the
app and changed no real profile. Raw artifact: `artifact://288`. The branch's two ignored real-model
tests later ran separately against a copied cache on the final holder code and passed 2/0
(`artifact://325/314`), so the lifecycle is no longer covered only by this one-off harness.

| Harness process private bytes | Value |
|---|---|
| Before the model was loaded | 7 MiB |
| After `load_now` with the real model | 1228 MiB |
| After the idle sweep evicted it (TTL 2 s) | 26 MiB |
| After the next embed reloaded it | 1234 MiB |

The real background sweep logged `loaded 21:17:46.376`, `unloaded 21:18:16.484` and `reloaded
21:18:24.739` (UTC as recorded); an explicit `unload()` after 35 s returned `false` because the
sweep — not that call — had already evicted the model, so nothing was resident to unload (no embed was
in flight). The query before and after the cycle returned
identical 768-dim vectors, `maxdiff 0`. The host sample at the same run read physical 69.08 %, commit
57.48 %, available 9841 MiB, charge 30068 MiB, limit 52310 MiB.

What it establishes: with a real model, the holder loads on demand, the real 30 s sweep evicts it
after the TTL, the next embed reloads it, and embeddings are unchanged across the cycle. What it does
not: the whole app's idle footprint (26 MiB is the harness process, and the 119 MiB figure came from a
different configuration), reload latency (the unload→reloaded gap includes harness waiting, not a
timed reload), level-2 relief, or any Tauri/IPC path.

**UI proof, and what it does not prove.** The parent rendered the real `ThrottleReadout` component in
a disposable Vite harness with an explicitly illustrative `QueryClient` fixture (not native
telemetry), across the populated-L2, missing-GPU, missing-memory, before-first-sample, loading,
error and off states, and inspected Chromium screenshots at 1000 px pine-light and 360 px ink-dark;
then 360/1000 px × pine-light, pine-dark, ink-light, ink-dark reported `scrollWidth <= innerWidth`
in all eight combinations with no browser errors. After the copy settled on the final plain-language
wording, that wording was rendered and inspected at 360 px pine-dark: `scrollWidth` 360, no browser
errors. The fixtures and the temporary server were removed afterwards. This is **browser component
rendering evidence only** — it is not Tauri/WebView2 acceptance, not real telemetry, and not proof
that a level-2 relief actually unloads a model or that the idle TTL returns memory.

**Status: gate3 green on build and tests, with explicit caveats.** Gate history is kept because it is
what the fixes came from: the first full gate had UI ci/lint/build, MCP-sidecar staging,
`cargo fmt --check`, strict clippy and the workspace build green, then failed the full `cargo test` on
the new Windows `idle_ttl_bounds_eviction` test (`Instant::checked_sub` rewind); the forward-only
explicit-`Instant` clock and completion-handle race fixed it. Gate2 (`artifact://325/314`) then ran
embeddings unit 8 passed / 2 ignored, both ignored real-model tests 2/0 on a copied cache against the
final code, and `inference` 125, `no_orphan` 1, `reap` 3, kernel 228 unit + integration (throttle 3,
settings 32) green, but stopped at `rebuild::settings::spec_table_parses_to_the_committed_sets` (left
49, right 44) — an incidental hardcoded file-only count while the runtime policy already parses 49
from `03`. The parent removed the obsolete `file_only_count` accessor (no production callers,
grep-confirmed) and the 44 / deleted-9 assertions, keeping the closed UI budget as
`ui_settings_respect_the_closed_ceiling` (`<= 26`). The narrow rebuild test passed 6/0 first in the
final artifact, then gate3 (`artifact://327` full, `artifact://331` tail, log
`C:/Users/nicol/AppData/Local/Temp/ss-memory-gate.log`) recorded:

```text
ui_ci EXIT=0
ui_lint EXIT=0
ui_build EXIT=0
stage_mcp EXIT=0
cargo_fmt EXIT=0
cargo_clippy EXIT=0
cargo_build EXIT=0
cargo_test EXIT=0
BINDINGS_REGEN_CHANGED=[]
bindings_git_diff EXIT=1
```

The verified Node-parser aggregate over the full workspace (doctests counted as suites) was exactly
`{"suites":86,"passed":1650,"failed":0,"ignored":17}`. `BINDINGS_REGEN_CHANGED=[]` means the four
already-regenerated bindings hashed identically before and after `cargo_test`; the non-zero
`bindings_git_diff` was gate3's expected pre-commit caveat — at that point the bindings were
uncommitted and no commit was authorized — so gate3's record does not call the CI binding guard green.
Since then the user authorized committing on the new branch `feat/system-memory-relief`, and all 31
feature paths are staged with the generated bindings: `git diff --exit-code -- ui/src/bindings` now
exits 0 with no output, and the staged diff check excluding generated TypeScript also exits 0. The
guard is therefore satisfied by the staged tree, not pending; nothing here claims the commit has
landed — the parent's commit is the next step.
The two real-model tests (2/0 above) and the background-sweep harness (`artifact://288`) remain the
narrower runtime evidence. This is build/test evidence, not a whole-app measurement: no
changed-build idle footprint, timed reload, real level-2 relief or native Tauri acceptance is claimed.
This documentation pass ran no build, test, lint, formatter or git command, did not run the app, and
touched no real profile, model file or DB.

**Open on this branch (recorded, not claimed as met).**
- Whole-app live evidence: the changed build's idle private bytes, a timed reload, and one real
  level-2 relief on a starved machine. The isolated harness covers only the holder lifecycle, and
  the baseline table above cannot substitute.
- `06` #23 GPU blindness: findings and three options only; no NVML probe, no counter change.
- `06` #150 (0.4.5 launch panic): observed on the measurement pass's launch attempts and worked
  around with a local relaunch harness (not product code); untouched here.

**Review pass, PR #175 (2026-11-09).** One finding, on the head that carried the holder (`959b008`),
and it is valid.

| # | finding | verdict | resolution |
|---|---|---|---|
| 1 | `crates/embeddings/src/lib.rs` — a cancelled `acquire()` drops the borrowed async `load_gate` while the blocking load carries on, so the next caller can start a second ONNX load beside the first and the first never publishes | valid, proved from the call shape | fix shape: the gate is owned by the load, and load, publication and stamp all happen under it; the fix landed as `63e22f1`, with its test failing under a neutered gate and passing as written (raw output below) |

Why it holds: `acquire()` took `load_gate.lock().await` in the caller's own future and then awaited
`spawn_blocking(M::load)`. Dropping that future — a cancelled embed, a lost race, a shutting-down
task — released the borrowed guard at once, while `spawn_blocking` does not stop with the caller that
was awaiting it, so the load kept allocating with the gate free. The next embed then saw an empty
slot, passed the sweep's strong-count test (nothing was resident to protect) and started a second
`M::load`; the first load's model was dropped unpublished, so its allocation was made and released
without ever serving an embed. The fix shape moves the flight guard into the work it protects: the
gate is taken by value and moved into the blocking closure together with the slot and the idle clock,
whose body opens with `let _gate = gate;` so the guard outlives the load and the publication it
performs, and the waiting caller only awaits the join. The single-flight and teardown-spanning
sentences elsewhere in this file and in `08` described the caller-owned arrangement and are amended
above; they were true of the code they described, not a proof against cancellation.

**Verification: the test discriminates — fail side and pass side both observed.** The gate3 result
above, the two real-model tests and the sweep harness all drove load → idle → reload from live callers,
so none of them exercised a cancelled first load and none can be cited for this fix. That path now has
its own test, and the parent ran both directions of it.

Fail side (`artifact://422`): with the fixed closure's `let _gate = gate;` temporarily replaced by
`drop(gate); // NEUTERED…` — the gate released before the load finishes, which is the pre-fix
behaviour — `cargo test -p embeddings cancelled_cold_load_publishes_one_session -- --exact
tests::cancelled_cold_load_publishes_one_session --nocapture` failed at
`crates/embeddings/src/lib.rs:697` on `assertion left == right failed: the published session is reused,
not loaded`, left 2 / right 1, with `test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 11
filtered out`. Two loads where the test demands one is exactly the defect this row records, so the test
detects it rather than merely compiling.

Pass side (`artifact://424`), on the restored source:

```text
abf2c22859b23abf4ab95e0b4ccbb5f3a8e885b75c21427fc570d482f12589be  crates/embeddings/src/lib.rs
test tests::cancelled_cold_load_publishes_one_session ... ok
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 11 filtered out; finished in 0.02s
```

The same artifact carries the whole affected module: `test result: ok. 10 passed; 0 failed; 2 ignored; 0
measured; 0 filtered out; finished in 0.04s`, its two ignored entries being the real-model tests, and
doc-tests `0 passed; 0 failed; 0 ignored`. The hash in that block is the restoration of the proof
snapshot — exactly the value intended before the mutation — so it identifies the file the pass side ran
on, not the current working-tree file: `cargo fmt` reformatted the source after the proof, and the
current file hashes differently. A grep for `NEUTERED` returned no matches at restoration, so the probe
was removed rather than left behind. That artifact's lib-test build emitted one warning — `unused
import: std::future::Future` at `crates/embeddings/src/lib.rs:411` — and the first full gate attempt
rejected it (below).

An earlier attempt at the test did not compile (`E0716`, a temporary dropped while borrowed); it was
corrected by binding `inputs` before the timeout, and that compile failure is not counted as evidence
for or against the fix.

**Gate.** The first full attempt (`artifact://428`) ran the ignored real-model tests and passed —
`test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 10 filtered out; finished in 12.92s`,
across two suites including doc-tests — and `ui_ci`, `ui_lint`, `ui_build`, `stage_mcp` and `cargo_fmt`
each reported `EXIT=0`; `cargo_clippy` then reported `EXIT=101` on that unused import, with
`-D unused-imports` implied by `-D warnings` and `STOPPED_AT=cargo_clippy`. Only the unused import was
removed, no behaviour change. The final run (`artifact://429`, tail `artifact://432`, log
`Temp/ss-pr175-review-gate.log`) reported:

```text
ui_ci EXIT=0
ui_lint EXIT=0
ui_build EXIT=0
stage_mcp EXIT=0
cargo_fmt EXIT=0
cargo_clippy EXIT=0
cargo_build EXIT=0
cargo_test EXIT=0
bindings_diff EXIT=0
```

The verified workspace aggregate is exactly `{"suites":86,"passed":1652,"failed":0,"ignored":17}`,
`git diff --check` exits 0, and the focused and module results above hold on the final code. `06` #151
is resolved by this pass, which landed as `63e22f1` ("fix: preserve embedding load ownership across
cancellation").

**Follow-up review, PR #175 head `63e22f1` (2026-11-09).** The automated re-review of that exact head
`completed` with no findings — `code_review` at `63e22f1`, `has_any_findings=false`,
`has_unresolved_findings=false`, reported through issue-comment summary `6752419125`. The only earlier
bot inline, comment `4518433333`, stays resolved. No REST review was requested for a later head, so
nothing here claims a bot review of any later commit.

**Independent review of the `mem.rs` FFI boundary — scope: that boundary, not the PR.** A second,
read-only review read only the Windows FFI in `crates/sysmon/src/mem.rs`: the two direct syscalls
(`GlobalMemoryStatusEx` at `:108`, `GetPerformanceInfo` at `:118`), the
`MEMORYSTATUSEX`/`PERFORMANCE_INFORMATION` structs they fill, and the arithmetic over the returned
page counts. It found no defect — the struct sizes and layout match the Win32 definitions, the `BOOL`
results are checked so a failed call yields an unmonitored reading rather than a fabricated percentage,
and the page-count conversions to bytes are exact. That verdict covers that boundary only; it is not a
clean bill for the rest of PR #175, which the automated review above covers. The same two APIs are the
ones the contract surfaces describe — `crates/traits/src/ipc.rs:1117-1118` and
`crates/traits/src/contracts.rs:1258` both name `GlobalMemoryStatusEx` and `GetPerformanceInfo` — so the
boundary implements the documented reading rather than a private variant of it.

**Test-comment correction (documentation only, no behaviour change).** The test
`status_clamps_inconsistent_counter_snapshots` justified its deliberately inconsistent input by calling
the two commit counters separate syscall snapshots whose split could leave the charge above the limit.
They are not separate: `CommitTotal` and `CommitLimit` both come from the single `GetPerformanceInfo`
call in `mem.rs`, so the rationale was wrong while the assertion it guards stayed right. The comment now
says the input is normalized defensively over the `0..=100` contract and names the single-snapshot fact
(`crates/sysmon/src/mem.rs:203-205`). No assertion, code path or threshold changed. No test was added
for the wording: a comment carries no behaviour to fail without, so an assertion over source text would
prove nothing about the product. The correction reaches nothing beyond that test — a grep of `specs/`
for `relief_should_act` finds no match, so no spec sentence names that symbol and none needed
correcting.

**Unchanged behaviour re-checked: a failed load still frees the gate for a retry.** Moving the gate into
the blocking closure changes nothing about failure, and the tree shows why: `crates/embeddings/src/lib.rs:359`
takes the guard into the closure, `:360-362` load, publish and stamp, and the `?` on a failed `M::load`
unwinds the closure so the guard drops with the work instead of parking the next caller; publication
never happens, the mapped error reaches the caller, and a later call retries a fresh load. The
neighbouring gate sites are unchanged — `evict` holds the gate across teardown (`:264`) and
`take_evictable` decides and takes under the slot lock (`:283-285`). Parent-observed raw output on this
tree: `failed_load_releases_the_gate_for_a_retry` `1 passed; 0 failed; 11 filtered out` and `sysmon`
`mem::tests::host_reports_a_plausible_memory_reading` `1 passed; 0 failed; 17 filtered out`.

**Gate.** The advisory gate (`artifact://471`, log `Temp/ss-pr175-advisory-gate.log`) reported
`sysmon_module EXIT=0` with `test result: ok. 18 passed; 0 failed; 0 ignored; 0 measured; 0 filtered
out` and doctests `0`, then `cargo_fmt`, `cargo_clippy`, `cargo_build`, `cargo_test`, `bindings_diff`
and `diff_check`, each `EXIT=0`. The computed workspace aggregate is exactly
`{"suites":86,"passed":1652,"failed":0,"ignored":17}`. The full UI gate stands as history and was not
rerun — this pass changes no UI, Node or dependency file. The commit remains the parent's step, so no
SHA is cited for this pass.

### 2026-11-09 — Your-Universe: Localtime (standalone deliverable, not product code)

**Scope.** `Your-Universe/` holds "Localtime", a self-contained Three.js living hillside district
driven by ScreenSearch's export shape, built against the maintainer's brief in
`Your-Universe/build-prompt.md` and then iterated against the owner's written verdicts in
`Your-Universe/OWNER-NOTES.md`. The viewer watches a city that runs on its own: eight quarters
sized by app time, traffic density following session-switch rate, cranes on 45-minute focus
sessions, lit windows on the last hour of activity, and a night dream that builds one provisional
road between two quarters that share words but never shared an hour, offering at most two
"Take it" cards per waking. **No product surface is touched**: no crate, schema, IPC, UI or
contract change; the app's Rust and React trees are untouched, so `05`/`06` product gates are
not exercised by this work.

**Architecture.** `index.html` is generated, never hand-edited: `src/` holds one fragment per
top-level factory (`generateSimulatedDay`, `analyzeExport`, `buildWorld`, `createAgents`,
`createCameraRig`, `createDream`, `createPost`, `main`) plus `assets.mjs` for the model pipeline,
bound by the interfaces in `src/CONTRACT.md`; `tools/assemble.mjs` emits the single file and
validates it with `node --check`. Cycle 19 added the asset pipeline: `tools/fetch-assets.mjs` /
`pack-assets.mjs` fetch and pack Kenney CC0 kits into `assets/*.glb` listed by
`assets/manifest.json`, `tools/stamp-sw.mjs` keeps the `CACHE_VERSION` in `assets/sw.js` equal to
the manifest digest, and `?noassets=1` falls back to the fully procedural build. The deliverable is
`index.html` + `assets/`; glTF loading requires `node tools/serve.mjs` (no `file://`).

**Method.** 22 measured cycles are logged in `Your-Universe/ITERATIONS.md` (1,868 lines). The agent
has no image input, so every art judgement there is a pixel measurement (palette shares, 3x3 region
luminance/saturation/edge density, ten horizontal bands of edge density, speck counts) plus a
verbatim owner verdict: the log is explicitly "a measurement, not a look". Per-cycle gates: desktop
1600x900 and Pixel 6 412x915 (DPR 2.625, touch, 4x CPU throttling) draw-call and triangle lines,
bench fps floors, zero console errors, no overlapping or off-viewport labels.

**Verification re-run on the tree this record describes** (raw output):

```text
assemble: 23/23 verifications passed          (index.html byte-identical after reassemble)
check: 38 checks, 38 passed, 0 failed         (36 before test-serve.mjs and cache-version.mjs joined)
total: 100 checks, all PASS                   (check-dom)
OK: the server answers a malformed escape with 400 and keeps serving   (test-serve)
120 passed, 0 failed                          (smoke-data)
OK: all six properties hold                   (check-sample)
stamp-sw: CACHE_VERSION ma3977eae matches the precached payload (manifest, packs, sample)
CHECK RESULT: PASS (87 models)                (check-assets)
```

`index.html` is 1,027,378 bytes on disk (1,026,873 as the LF-normalized blob git stores) and
reproduces byte-identically from `src/`; `assets/` is
3,093,739 bytes of Kenney CC0 packs with their licence texts under `assets/LICENSES/`. Final
measured state, assembled build (desktop 1600x900; hour 17 day, hour 3 night): day 101 calls /
388,900 tris, night 99 / 346,840, dream 91 / 297,176, noassets 55 / 336,517, street 101 / 393,464,
phone day 54 / 170,498, phone night 44 / 170,191, phone dream 36 / 159,211. Speck counts (isolated
dark pixels, percent of frame): day 152 (0.0106), night 60, dream 29, noassets 156, phone day 1,
phone night 0, phone dream 0.

**Open items.** The fps bench gate did not pass in cycle 21, and the draw-call line is exceeded by the
shipped build. Re-measured on the committed snapshot (`4c7fbea`, loop's fleet integration call on)
over HTTP at 1600x900, hour 17, awake, `renderer.info` reports 101 calls with the asset fleet, 95
with `?post=0` and 55 with `?noassets=1`, against a header line that still says under 80; triangles
hold at 388,884 of 400,000. Both items, with numbers, attribution and the remaining questions, are
recorded in `07` rather than claimed as met.

**Snapshot note.** The owner loop was still cycling when this record was written (it made its fleet
integration call during the session, `MODEL_LANE_EVERY` 9999 to 24), so the numbers above describe
commit `4c7fbea` and later cycles will arrive as follow-up commits rather than as silent rewrites of
this entry.

**Also on this branch.** The 0.4.5 build-loop rotation and the carried-forward backlog re-verification
described in `08` (2026-11-09) run alongside this record: shipped 0.4.5 entries moved into
`specs/archive/*.v0.4.5.md`, the live logs restructured, and every older gap re-checked against the
v0.4.5 tree (`9c45ae8`). The cleanup instruction that drove them is archived at
`specs/archive/specs-cleanup-prompt.md`, and the `04 §1` arc pointer now points at the open work
instead of the finished 0.4.5 phases.

**Review pass, PR #173 (2026-11-09).** Six findings arrived on the PR: five CodeQL alerts against
the two gate scripts and one Codex P2 against the server. Each was checked against the code and
reproduced before anything was edited; nothing was changed to satisfy a claim that did not hold.

| # | finding | verdict | resolution |
|---|---|---|---|
| 1 | `tools/serve.mjs:23` — a malformed escape terminates the server (P2) | valid, reproduced | decode moved inside the error boundary, 400 returned; `tools/test-serve.mjs` added as the regression gate |
| 2 | `tools/check-dom.mjs:168` — regex does not match upper case `<SCRIPT>` | valid, and wider than reported | `i` flag on the script, link and import-map matches; the same blind spot covered `<LINK>` and the import-map parse |
| 3 | `tools/check.mjs:50,54,55` — unescaped `.` before the host names | inaccurate: line 126 escaped every dot at construction | pattern rebuilt as plain prefix comparison, so no host string is re-parsed as a regular expression |
| 4 | `tools/check.mjs:127` — the escaping does not escape backslashes | inaccurate: the inputs are a literal host list with no backslashes | removed together with #3 |

Finding 1, fail-without on the committed server and pass-with on the fixed one:

```text
$ node tools/test-serve.mjs          # unfixed
FAIL  GET /%ZZ answers 400 instead of dropping the connection (got 0, ECONNRESET)
FAIL  the server survives the malformed request (exit code 1)
FAIL  GET /index.html still answers 200 afterwards (got 0)
URIError: URI malformed
    at decodeURIComponent (<anonymous>)
    at Server.<anonymous> (file:///.../tools/serve.mjs:23:15)
FAILED: 3 check(s) failed                                     EXIT=1

$ node tools/test-serve.mjs          # fixed
PASS  GET /%ZZ answers 400 instead of dropping the connection (got 400)
PASS  the server survives the malformed request (exit code null)
PASS  GET /index.html still answers 200 afterwards (got 200)
OK: the server answers a malformed escape with 400 and keeps serving   EXIT=0
```

Finding 2, the same hand-edited `src/shell.html` carrying `<SCRIPT SRC="evil.js">` through both
versions of the gate. The committed gate is green with an external script in the shell:

```text
$ node <committed check-dom>          PASS  shell.html has exactly one script tag and it is the import map
                                      PASS  shell.html has no external script element
                                      total: 100 checks, all PASS            exit 0
$ node tools/check-dom.mjs            FAIL  shell.html has exactly one script tag and it is the import map
                                      FAIL  shell.html has no external script element
                                      total: 100 checks, 2 FAIL              exit 1
```

Finding 3, old regular expression against the new prefix comparison over 23 URLs (allowed hosts with
and without a trailing slash, template-expression forms, and adversarial `quaterniusXcom`,
`quaternius.com.evil.example`, `drive.google.comX` and host-in-query forms): `EQUIVALENT: 23 samples,
0 mismatches`, 13 allowed by both, 10 refused by both. The escaping the alert claimed was missing is
exactly what made the suffix attacks fall on the refused side before and after.

Fixes are in `328f83a`'s successors on `feat/your-universe-localtime`; `index.html` is unaffected,
since none of the three tools is part of the generated bundle. The regression gate is deliberately
separate from `check.mjs`, which spawns nothing and stays a static check over `src/` and the bundle.
The CodeQL analysis of the fix commit reports `results=0` for javascript-typescript, against 5 for
the commit before it. The alerts are not dismissed and their `state` field is still null once that
analysis has run, and `?state=open` lists none of them, so the evidence that they are resolved is the
analysis result; the security page settles the alert state on the default-branch scan after merge.

**Review pass, round two (PR #173, 2026-11-09).** Three more findings landed on the head that carried
the first fix, all inside the deliverable. One is fixed here; the other two are valid and recorded in
`07` as unshipped, because both call for edits to `src/` while the owner loop is rewriting those files
and `index.html` regenerates from all of `src/`.

| # | finding | verdict | resolution |
|---|---|---|---|
| 5 | `tools/stamp-sw.mjs:27` — the offline-cache fingerprint ignores pack bytes | valid, reproduced | fingerprint extracted to `tools/cache-version.mjs`, hashing the manifest, every pack it names *and* the opening sample, which is the one other cache-first payload outside `assets/`; `stamp-sw` and `check-dom` share it |
| 6 | `src/agents.mjs:4970` — the green wave stays on after its session ends | valid, measured | 472 of 892 sampled minutes wrong; the fix is `activeSessionAt(t)`; deferred to `07` |
| 7 | `src/main.mjs:1261` — dream cards survive an export reload | valid, traced | `hideCards()` is not exposed by `dream.mjs`; the fix is to expose and call it; deferred to `07` |

Finding 5, one flipped byte inside `assets/kenney-car-kit.glb` with the manifest untouched:

```text
$ node <committed stamp-sw> --check
stamp-sw: CACHE_VERSION m730a18fd matches assets/manifest.json          exit 0    (blind)
$ node tools/stamp-sw.mjs --check
stamp-sw: CACHE_VERSION is mbe1267a6 but the payload fingerprints to mb477225d
stamp-sw: run node tools/stamp-sw.mjs before serving or packing         exit 1    (seen)
$ node tools/check-dom.mjs
FAIL  assets/sw.js cache version matches the payload fingerprint (mbe1267a6 vs mb477225d)
total: 100 checks, 1 FAIL                                              exit 1
```

Restoring the pack byte-exactly (`8420fb3b74af7684`) returns both gates to pass. `CACHE_VERSION` moves
from `m730a18fd` to `mbe1267a6` because the fingerprint now covers the six pack GLBs as well as the
manifest that names them, and the version therefore moves when only a texture, material, normal or
interior vertex does.

The same hole sat one route further out. `assets/sw.js` precaches `./sample-export.json` and routes it
cache-first, so a regenerated sample with no pack change keeps the old version and opens a returning
visitor on the previous day; the `cache: 'no-store'` on `main.mjs`'s own fetch cannot prevent that,
because the worker answers before the network, and `tools/gen-sample.mjs` regenerates exactly that
file. The fingerprint hashes it too, measured on one flipped byte inside it:

```text
$ node tools/stamp-sw.mjs --check     # fingerprint without the sample
stamp-sw: CACHE_VERSION mbe1267a6 matches the manifest and pack payload         exit 0    (blind)
$ node tools/stamp-sw.mjs --check     # fingerprint with it
stamp-sw: CACHE_VERSION is mbe1267a6 but the payload fingerprints to mc209a38d
stamp-sw: run node tools/stamp-sw.mjs before serving or packing                exit 1    (seen)
```

With the payload restored the stamp reads `ma3977eae`, and the sample's own digest is
`729e75a3da016d00`.

Finding 6, `longestSessionBefore(t)` measured against `activeSessionAt(t)` over the shipped sample
(128 sessions, 892 sampled minutes):

```text
minutes sampled: 892 | minutes where the wave is wrong: 472 (52.9% of the day)
examples (wave on, nothing open):
  at 07:02 longest q=5 ended 07:01 active= false
  at 07:07 longest q=5 ended 07:06 active= false
```

Finding 7 is structural: `dream.mjs` keeps the card nodes and their handlers in an internal `cards`
array, and its `return` exposes `group`, `update`, `sleep`, `wake`, `toggle`, `setDataModel`,
`notifyGap`, `warm` and two measurement getters, with no card teardown among them, while `install()`
in `main.mjs` disposes three groups and drops the instance. The old cards therefore outlive the dream
that owns their handlers.

Why these wait: `index.html` is generated from every `src/` fragment, and the owner loop is mid-cycle in
those files, measuring four `src/` files uncommitted (+502 lines) and writing into the tree every 25 to
50 seconds when this pass checked. A `src/` fix
could only be committed together with that unfinished work, so they land with the loop's snapshot
commit and stay listed as open items until then.

**Review pass, round three (PR #173, 2026-11-09).** One finding, on the head that carried the sample
fix.

| # | finding | verdict | resolution |
|---|---|---|---|
| 8 | `src/main.mjs:1742` — the startup sample replaces an export imported during the asset wait | valid, proved from the call order | deferred to `07`; the guard is a flag set by `loadExport` and read once in the boot callback |

Finding 8 as the committed snapshot (`7d5efdc`) orders it:

```text
1891  wireInput();
1892  boot();            -> Promise.all([fetchSample(), loadAssets()]).then(...)  up to 8000 ms
1855    install(next);                        <- loadExport(), from a drop inside that window
1742      install(next);                      <- the sample, unconditional
```

`install()` (line 1255) opens by disposing the world, agent and dream groups and nulling all three, so
the later call does not overwrite a property: it discards the district the user just imported. Nothing
in between records that a user model exists, which is what makes the ordering alone sufficient.

**Review pass, round four (PR #173, 2026-11-09).** One finding, on the head that carried the record.

| # | finding | verdict | resolution |
|---|---|---|---|
| 9 | `src/main.mjs:721` — the replaced world's shadow render target is never disposed | valid, proved | deferred to `07`; the disposal needs a light branch in `disposeGroup`, and `setShadowMapSize(0)` already releases the target |

Finding 9 holds end to end: `world.mjs` adds the sun to the group that `install()` disposes (`group.add(sun)`, line 10321 at this commit),
`disposeGroup` traverses that group, and line 721 returns for every object without a material, which a
`DirectionalLight` is, so `sun.shadow.map` survives the disposal of the only thing that referenced it.
The map is the largest target the app allocates, so repeated imports in one session accumulate one per
import, and the GPU allocation is released only when the page unloads. `setShadowMapSize(0)`
(line 10353 at this commit) already disposes the map and nulls it, which is why the fix needs no new mechanism.



### 2026-11-10: Off-arc, 0.4.6 stabilisation run, index

Nine queue items ran on branch `fix/0.4.6-stabilisation`, cut from `origin/main` at `93a7219`. By the
time this index was written `main` already pointed at `085a81c`, the twelfth commit of that branch, and
the two documentation commits that follow it (this index among them) are in PR #177. The per-item
hashes below are therefore the reference, because later documentation commits move the tip. Nothing has
been tagged and no GitHub release exists.

| item | subject | outcome | commit |
|---|---|---|---|
| 1 | launch panic, `06` #150 | fixed and verified | `ca2d7ed` |
| 2 | Ask turn with no first delta, `06` #116 | blocked on a maintainer decision | `9afb7b2` |
| 3 | a settings save refreshes the throttle readout, TODO-4 | implemented and verified | `d193624` |
| 4 | settings defaults over IPC, TODO-6 | implemented and verified | `57bbdae` |
| 5 | `get_insights` removal assessed, `06` #143 | recorded, no code change | `a9ba52d` |
| 6 | `Expander` and the v1 icon set, `06` #137, #138 | recorded, no code change | `070a07d` |
| 7 | stale `jobs.kind` comment, `06` #42 | fixed and verified | `06e0f3f` |
| 8 | monitor hot-unplug, `07` #91 | blocked on a maintainer decision | `2a00469` |
| 9 | version bump and release documentation | implemented and verified | `3eb680c` |

Items 2 and 8 are blocked on a maintainer decision, and the question each one asks lives in
`specs/07_KNOWN_GAPS.md`: `06` #116 for item 2 and `07` #91 for item 8.

Read each item section below as a self-contained record: its scope, the failing-first and passing raw
blocks where code changed, and its own full ordered gate output, so any item can be checked without
reading the others. The gate environment belongs to that record too: the Rust chain needs
`CARGO_TARGET_DIR` outside `Documents`, and the UI chain needs the CI-pinned Node 22 (portable
v22.23.4). `specs/07` carries that host finding, including the two-way copy experiment behind it.

The limits are stated where they fall: items 5 and 6 changed nothing because the deletion conditions
were false, the launch proof rests on the failing-first regression plus 20 clean cold dev launches,
and no release-binary launch and no updater download or install was tested.

### 2026-11-10: Off-arc, 0.4.6 item 1, launch panic (#150)

**Scope.** `06` #150: the shipped 0.4.5 build panics on launch most attempts before the window is
usable (`state() called before manage() for screensearch_lib::update::UpdaterState`, process exit
`3221226505`). Only the row's first fix shape is implemented: register `UpdaterState` on the
`tauri::Builder` so it exists before any window or WebView, with exactly one registration site. The
row's second shape (calling `try_state` so the command tolerates an absent state) was not taken;
`get_update_status` already takes an `AppHandle`, so that shape was a lookup change inside
`current_status`, not a command-signature change. No retry loop was added, and no unrelated refactor
rides along.

**Why the ordering is the whole bug.** `tauri-2.11.3/src/app.rs:2521-2532` (`fn setup`) creates
every config-declared window first (`WebviewWindowBuilder::from_config(...).build()` in a loop over
`config().app.windows`) and only then calls the user setup closure, which is where
`app.manage(update::UpdaterState::default())` lived (`src-tauri/src/lib.rs:1438` at base). Both
`main` and `overlay` therefore exist, and their WebViews load, while the closure is still doing
blocking launch work. The updater path then reaches `Manager::state`: `get_update_status` takes an
`AppHandle` (`src-tauri/src/update.rs:199`) and its `current_status` helper calls
`app.state::<UpdaterState>()` (`update.rs:72`), which panics on an unmanaged type. A command that
declares `State<'_, T>` instead returns an invoke error when the type is missing, because
`CommandArg for State` uses `state_ref().try_get()` (`tauri-2.11.3/src/state.rs:60-68`).

**What changed.**
- `src-tauri/src/lib.rs`: new `pub fn manage_pre_window_state<R: tauri::Runtime>(builder) ->
  Builder<R>` that calls `builder.manage(update::UpdaterState::default())`. `run()` starts from
  `manage_pre_window_state(tauri::Builder::default())`, so the value is inserted at builder
  construction (`Builder::manage` stores it immediately, `tauri-2.11.3/src/app.rs:1943-1954`),
  before `build()` and before any window. The setup-closure
  `app.manage(update::UpdaterState::default())` is gone; one `UpdaterState::default` occurrence
  remains in the crate. The release-only launch-check `spawn` stays where it was, with its comment
  now naming the builder registration as the state's owner.
- `src-tauri/src/lib.rs`: `#[doc(hidden)] pub use update::UpdaterState;` so the regression test can
  perform the same `app.state::<UpdaterState>()` lookup `current_status` performs (`update.rs:72`).
  Both `pub` items carry doc comments stating that they exist as the test seam and the single
  registration site, not as API.
- `src-tauri/tests/launch_order.rs`: the regression test. It calls the same
  `manage_pre_window_state` that `run()` applies, builds a `tauri::test` mock app from
  `mock_context(noop_assets())` (which declares no window), asserts `webview_windows().is_empty()`,
  and then calls `app.state::<UpdaterState>()`, the same lookup that panicked in production.
  It lives in `tests/` rather than the lib unit tests because the test-target resource link args
  apply to integration test targets only (see the manifest note below).
- `src-tauri/Cargo.toml`: `[dev-dependencies] tauri = { version = "2", features = ["test"] }`.
  Dev-only; the workspace resolver is "2", so the feature cannot reach a shipped build.
- `src-tauri/build.rs`: `*-tests` link args only, so the mock-runtime test executable can load.

**Failing first.** The shipped ordering was restored by hand (registration back inside the setup
closure, the new seam left as a pass-through), then:

```text
$ cargo test -p screensearch --test launch_order
   Compiling screensearch v0.4.5 (C:\Users\nicol\Documents\GitHub\screensearch\src-tauri)
    Finished `test` profile [unoptimized + debuginfo] target(s) in 51.95s
     Running tests\launch_order.rs (target\debug\deps\launch_order-5e2ef30499b21bd5.exe)

running 1 test
test updater_state_is_managed_before_any_webview_exists ... FAILED

failures:

---- updater_state_is_managed_before_any_webview_exists stdout ----

thread 'updater_state_is_managed_before_any_webview_exists' (31808) panicked at C:\Users\nicol\.cargo\registry\src\index.crates.io-1949cf8c6b5b557f\tauri-2.11.3\src\lib.rs:734:7:
state() called before manage() for screensearch_lib::update::UpdaterState
note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace


failures:
    updater_state_is_managed_before_any_webview_exists

test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.02s

error: test failed, to rerun pass `-p screensearch --test launch_order`
```

That is the production failure verbatim: the same message, the same `tauri-2.11.3/src/lib.rs:734`
panic site, reproduced by the test without launching the app.

**After the fix** (builder registration restored, single site):

```text
$ cargo test -p screensearch --test launch_order
   Compiling screensearch v0.4.5 (C:\Users\nicol\Documents\GitHub\screensearch\src-tauri)
    Finished `test` profile [unoptimized + debuginfo] target(s) in 54.17s
     Running tests\launch_order.rs (target\debug\deps\launch_order-5e2ef30499b21bd5.exe)

running 1 test
test updater_state_is_managed_before_any_webview_exists ... ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.02s
```

Raw logs: `C:/Users/nicol/screensearch-evidence/0.4.6/item1-failing-first.log`,
`item1-passing.log`, `item1-gate.log`.

**Gate.** Run from the repository root with the item command
(`GATE_LOG=C:/Users/nicol/screensearch-evidence/0.4.6/item1-gate.log source
C:/Users/nicol/screensearch-evidence/0.4.6/gate.sh`). It stopped at `cargo_test`:

```text
node v26.12.1
 / cargo 1.95.0 (f2d3ce0bd 2026-03-21)
ui_ci EXIT=0
ui_lint EXIT=0
ui_test EXIT=0
ui_build EXIT=0
stage_mcp EXIT=0
cargo_fmt EXIT=0
cargo_clippy EXIT=0
cargo_build EXIT=0
cargo_test EXIT=101
STOPPED_AT=cargo_test
CARGO_TEST_AGGREGATE={"suites":3,"passed":88,"failed":2,"ignored":1}
UI_NODE_TEST_SUMMARY=["ℹ tests 172","ℹ suites 0","ℹ pass 172","ℹ fail 0","ℹ cancelled 0","ℹ skipped 0","ℹ todo 0"]
```

The two failures are in `crates/api/tests/http_api.rs`, both `tempfile::tempdir()` creations on
transient `%TEMP%` paths, and they reproduce when that target runs alone:

```text
$ cargo test -p api --test http_api
---- export_to_file_writes_valid_json_without_a_server stdout ----

thread 'export_to_file_writes_valid_json_without_a_server' (22336) panicked at crates\api\tests\http_api.rs:814:35:
called `Result::unwrap()` on an `Err` value: Custom { kind: PermissionDenied, error: PathError { path: "C:\\Users\\nicol\\AppData\\Local\\Temp\\.tmpajEuSN", err: Os { code: 5, kind: PermissionDenied, message: "Access is denied." } } }

---- reads_never_write_insights stdout ----

thread 'reads_never_write_insights' (17720) panicked at crates\api\tests\http_api.rs:1996:35:
called `Result::unwrap()` on an `Err` value: Custom { kind: PermissionDenied, error: PathError { path: "C:\\Users\\nicol\\AppData\\Local\\Temp\\.tmpWfISsm", err: Os { code: 5, kind: PermissionDenied, message: "Access is denied." } } }

test result: FAILED. 56 passed; 2 failed; 1 ignored; 0 measured; 0 filtered out; finished in 30.09s
```

The lead's host investigation the same day established that this is **not** transient and not caused
by this change: it is location-dependent on this host. The pristine `origin/main` copy of the same
test binary passes from `C:\Users\nicol\screensearch-evidence\...` (58 passed, 0 failed); an identical
binary (same name and size, and the copies were swapped both ways) fails when executed from
`Documents\GitHub\screensearch\target\debug\deps` and passes once moved out, and the reverse copy
fails in the repository target. Pointing `%TEMP%` at a fresh writable directory did not change the
outcome, so the failure follows the executable's location, not the temp path. Defender's Controlled
Folder Access and every ASR rule are off, `C:\Users\nicol\Documents` is not a reparse point, and only
Windows Defender is registered. The cause was not identified further; the gate below was therefore
run with `CARGO_TARGET_DIR` outside `Documents`, and the finding is recorded in `07` as a host note.
Neither the tests nor any timeout was edited.

GATE (lead). Final run, native PowerShell runner with the checksum-verified portable Node 22 on
`PATH` and as the invoked interpreter, and `CARGO_TARGET_DIR` outside `Documents`:

```text
$ powershell -NoProfile -File .../gate.ps1 -Log .../item1-native-node22-gate.log
node v22.23.4 / cargo 1.95.0 (f2d3ce0bd 2026-03-21)
node_environment EXIT=0
ui_ci EXIT=0
ui_lint EXIT=0
ui_build EXIT=0
ui_test EXIT=0
stage_mcp EXIT=0
cargo_fmt EXIT=0
cargo_clippy EXIT=0
cargo_build EXIT=0
cargo_test EXIT=0
GATE_STEPS_ALL_ZERO=1
CARGO_TEST_AGGREGATE={"suites":87,"passed":1653,"failed":0,"ignored":17}
```

`node_environment` is a probe asserting both the invoked interpreter and a child `node` it spawns
report `v22.23.4` (`EXPLICIT_NODE=v22.23.4`, `CHILD_NODE=v22.23.4`); it would exit non-zero
otherwise. UI node tests in the same log: `# tests 172`, `# pass 172`, `# fail 0`. An earlier run of
the same chain passed identically but reported `node v26.12.1` (the host default), so it is not
cited as Node 22 evidence. Full logs: `item1-native-node22-gate.log` and, for the earlier run,
`item1-gate-final.log`.

Binding guard, run after the workspace test step regenerates bindings: `git diff --exit-code -- ui/src/bindings`
reported `BINDINGS_DIFF_EXIT=0` with an empty `git status --short ui/src/bindings`.

**Consistency audit (report only, not fixed).** Every mount-time command of both config-declared
windows declares `State<'_, AppState>`, which is managed late inside the same setup closure
(`src-tauri/src/lib.rs:1668`, after `create_dir_all`, `init_tracing`, the advanced-config file
load, `open_store`, the blocking settings load, hotkey registration and the autostart reconcile).
They share the late-registration ordering with `UpdaterState`, but not its failure mode: a missing
`State<'_, T>` makes `CommandArg for State` return an invoke error
(`tauri-2.11.3/src/state.rs:60-68`), so those commands fail temporarily rather than panicking. The
panic belongs to explicit `Manager::state` lookups, which is what `current_status` performs. Only
three state types appear in command signatures: `AppState` (76 parameters), `OverlayState` (2), and
a doc mention of `T`. The table is inventory of what can be reached on mount and when it is
registered, not evidence of a panic defect.

| window | mount-time command | handler | state | managed at |
|---|---|---|---|---|
| main | `get_readiness` (`StatusRail.tsx:45`, `ReadinessBanner.tsx:28`, `Deck.tsx:64`) | `src-tauri/src/lib.rs:269` | `AppState` | `lib.rs:1668` |
| main | `get_job_stats` (`StatusRail.tsx:46`, `Deck.tsx:65`) | `lib.rs:291` | `AppState` | `lib.rs:1668` |
| main | `get_storage_stats` (`StatusRail.tsx:47`) | `lib.rs:318` | `AppState` | `lib.rs:1668` |
| main | `get_throttle_status` (`StatusRail.tsx:49`) | `lib.rs:303` | `AppState` | `lib.rs:1668` |
| main | `get_setup_status` (`StatusRail.tsx:81` via `SetupIndicator.tsx:22`) | `lib.rs:281` | `AppState` | `lib.rs:1668` |
| main | `get_update_status` (`NavRail.tsx:150` via `UpdateIndicator.tsx:32`) | `src-tauri/src/update.rs:199` | `UpdaterState` | fixed: builder (`lib.rs:1396`) |
| main | `get_settings` (`app/theme.ts:37` via `AppShell.tsx:26`) | `lib.rs:1194` | `AppState` | `lib.rs:1668` |
| main | `get_frames`, `get_insights`, `get_timeline` (`Deck.tsx:71-73`) | `lib.rs:1114`, `:1176`, `:1094` | `AppState` | `lib.rs:1668` |
| main | `list_marks` (`IntentionsStrip.tsx:25`, rendered by `Deck.tsx:267`) | `lib.rs:542` | `AppState` | `lib.rs:1668` |
| overlay | `get_settings` (`FlowOverlay.tsx:47`) | `lib.rs:1194` | `AppState` | `lib.rs:1668` |
| overlay | `get_advanced_config` (`FlowOverlay.tsx:53`) | `lib.rs:1209` | `AppState` | `lib.rs:1668` |
| overlay | `where_was_i` (`FlowOverlay.tsx:90`, enabled for the empty-query strip) | `lib.rs:505` | `AppState` | `lib.rs:1668` |
| overlay | `search` (`FlowOverlay.tsx:82`, once the advanced config resolves) | `lib.rs:443` | `AppState` | `lib.rs:1668` |

Other state registered inside the same closure: `OverlayState` at `lib.rs:1461`, after
`open_store`. `overlay_shown_ack` (`src-tauri/src/overlay.rs:114`, called from
`ui/src/overlay/FlowOverlay.tsx:127` on the `overlay_shown` event) and `get_hotkey_status`
(`overlay.rs:104`, Settings page) declare `State<'_, OverlayState>`, so an early call returns an
invoke error, not a panic. Explicit `app.state::<OverlayState>()` lookups do panic by construction;
the call sites are the hotkey registration and summon helpers (`overlay.rs:164,173,182,504,597`),
not a WebView mount command. `get_sidecar_status` and the NavRail version are not IPC commands
against managed state: the former is an event-sourced cache
(`queries.ts:96-105`), the latter uses Tauri's `getVersion` (`ui/src/lib/useAppVersion.ts`). All of
these are recorded here for the maintainer; only `UpdaterState` was fixed in this item.

**Test-target manifest note (why the test is an integration test).** `tauri::test`'s mock
`Builder` construction reaches the tray/menu code, whose static imports include
`TaskDialogIndirect`, a Common Controls v6-only export. A cargo test executable gets no v6
application manifest, so it aborted at load before any test ran:

```text
$ cargo test -p screensearch --lib updater_state_is_registered_on_the_builder_before_any_window
     Running unittests src\lib.rs (target\debug\deps\screensearch_lib-3b6b8f19e6c357b4.exe)
error: test failed, to rerun pass `-p screensearch --lib`

Caused by:
  process didn't exit successfully: `...\screensearch_lib-3b6b8f19e6c357b4.exe ...` (exit code: 0xc0000139, STATUS_ENTRYPOINT_NOT_FOUND)
```

`cargo:rustc-link-arg-tests` is not applied to the lib unit-test target (verified: the rustc link
line for that target carried no `/MANIFEST` argument), which is why the test moved to
`src-tauri/tests/launch_order.rs`; integration test targets do receive those args. Two mechanisms
were tried for the manifest: `/MANIFEST:EMBED` plus `/MANIFESTINPUT:<absolute path>` with a
checked-in `test-common-controls.manifest` linked and ran correctly (used for the failing-first and
passing runs above), while adding embedded double quotes around the path broke `mt.exe`
(`c1010070` "Failed to load and parse the manifest" with a mangled `\\?\C:\C:\...manifest"` path
and `LNK1327`). The tree handed to the lead carries the path-free variant instead:
`/MANIFEST:EMBED` plus an inline `/MANIFESTDEPENDENCY:` naming Microsoft.Windows.Common-Controls
6.0.0.0, which removes the path-quoting question entirely; the lead observed
`cargo test -p screensearch --test launch_order` pass with that variant (1 passed, 0 failed,
finished 0.00s). Production binaries are untouched either way: the args are `*-tests` only and
`tauri-build` still owns the shipped resource.

**Live proof completed.** Twenty consecutive isolated cold dev launches passed, with no panic and
no early exit. Each run required a newly appended `capture started` log line, then ten seconds of
survival, with stdout, stderr and the newly appended application log checked for panic messages.
Only the launched process tree was stopped between runs. The external config changed both
`identifier` and `productName`; the isolated `advanced.toml` disabled text embeddings and idle vision.
The corrected profile instructions now live in `docs/DEV_STATE_OVERRIDE.md`.

The pre-fix dev control also passed eight consecutive launches. Therefore the dev-launch series
does not by itself distinguish old from fixed code; the regression's exact failing-first panic
does. No installed-release launch test or updater download/install is claimed.

#### Item 1: raw consecutive cold-launch log

```text
[2026-11-10T11:14:08.668Z] run 1/20 OK 117.4s reason=capture started
[2026-11-10T11:15:01.809Z] run 2/20 OK 49.4s reason=capture started
[2026-11-10T11:15:22.215Z] run 3/20 OK 16.1s reason=capture started
[2026-11-10T11:15:42.124Z] run 4/20 OK 16.2s reason=capture started
[2026-11-10T11:16:06.007Z] run 5/20 OK 18.4s reason=capture started
[2026-11-10T11:16:29.244Z] run 6/20 OK 19.8s reason=capture started
[2026-11-10T11:17:25.563Z] run 7/20 OK 52.4s reason=capture started
[2026-11-10T11:17:52.211Z] run 8/20 OK 21.9s reason=capture started
[2026-11-10T11:18:13.515Z] run 9/20 OK 17.2s reason=capture started
[2026-11-10T11:18:33.863Z] run 10/20 OK 16.7s reason=capture started
[2026-11-10T11:19:58.553Z] run 11/20 OK 80.7s reason=capture started
[2026-11-10T11:20:19.226Z] run 12/20 OK 16.7s reason=capture started
[2026-11-10T11:20:39.551Z] run 13/20 OK 16.6s reason=capture started
[2026-11-10T11:20:59.389Z] run 14/20 OK 16.2s reason=capture started
[2026-11-10T11:21:19.607Z] run 15/20 OK 16.7s reason=capture started
[2026-11-10T11:21:39.194Z] run 16/20 OK 16.1s reason=capture started
[2026-11-10T11:21:58.978Z] run 17/20 OK 16.1s reason=capture started
[2026-11-10T11:22:18.618Z] run 18/20 OK 16.1s reason=capture started
[2026-11-10T11:22:38.291Z] run 19/20 OK 16.1s reason=capture started
[2026-11-10T11:22:57.816Z] run 20/20 OK 16.1s reason=capture started
{"label":"fixed-dev-20","attempted":20,"successes":20,"panics":0,"earlyExits":0,"firstFailure":-1}
```

### 2026-11-10 - 0.4.6 stabilisation, item 2: `06` #116 Ask turn with no first delta (blocked, no code change)

**Why this item stopped.** The row asks for a way to make an Ask turn terminal when its provider
never produces a delta. The specs define the turn record and its failure semantics but no time
bound, and the only number-free alternative (fail before the turn when the answer weights are
absent) contradicts documented first-use download behavior. That is a product decision, so the item
records the blocker and stops rather than inventing a threshold (`04 §5`).

**Scope and evidence discipline.** Verification here was read-only source and spec reading. No app
was launched, no model was loaded or downloaded, no profile or database was touched, and no runtime
reproduction of the stall is claimed (the last live observation is the one already recorded in
`05`). No test or gate was run, because no code changed. No git command was run.

**What is confirmed at this base (code read, line numbers checked).**

- The provider slot is filled unconditionally at startup, and the accessor returns `Some` whenever
  it is filled: `crates/kernel/src/lib.rs:1351` (attach), `:1364-1366` (`answer_provider`).
  `ask_turn` rejects only `None` with `NoAnswerModel`
  (`crates/kernel/src/ask.rs:136-139`), before any thread or turn exists.
- The turn is persisted with a NULL answer before generation (`crates/kernel/src/ask.rs:202-215`),
  and `forward_turn` is spawned before the stream handle is returned (`ask.rs:383-400`).
- `forward_turn`'s whole bounded wait is a two-arm `select!`: consumer closed, or `prx.recv()`
  (`crates/kernel/src/ask.rs:466-476`). There is no elapsed-time arm. The only `timeout` in the
  file is the 250 ms cancel grace (`ask.rs:529`, constant at `:636`), which cannot rescue a provider
  that never yields a delta.
- With no installed answer weights, `AnswerSidecar::ensure_spec` calls `downloader.ensure`
  (`crates/inference/src/answer.rs:94-113`), which downloads (`crates/inference/src/download.rs:773-782`)
  when files are absent. Total download time is unbounded; the stall watchdog only bounds a period
  with no new bytes (180 s, `download.rs:42`), and the transfer carries its own 15 s connect/API and
  30 s read timeouts.
- The client's 30 s stream connect and 30 s per-chunk idle timeouts
  (`crates/inference/src/client.rs:32-33`, `:305-326`) apply only after the streaming request
  starts, so they cannot bound model acquisition or supervisor wait.
- The UI phase moves only on `done` or `error`, so a channel that closes with no delta leaves the
  reducer at `"streaming"` (`ui/src/lib/ipc/useAskConversation.ts:111-119`, state at `:18-19`).
- Latent, currently unreachable path: if a provider returned `Ok` after zero deltas, `forward_turn`
  would fall through to synthesizing `Citations` + `Done` and persist an empty string as the answer
  (`crates/kernel/src/ask.rs:543-616`). Today's only production provider always emits a terminal
  delta first, so this path is not observed; a first-delta implementation must not treat "no delta"
  as success.

**Decisive spec sentences (verbatim, trimmed where marked).**

`03 §7i.4` (`specs/03_MASTER_PRODUCTION_SPEC.md:1674-1677`):

> `ask_threads` / `ask_turns` persist conversations (`§4`). Each turn stores its question, its
> answer (NULL while streaming and on failure), the resolved `[window_start, window_end)` and
> `resolved_entities` as a JSON array of entity ids.

`03 §7c` connection bounds (`specs/03_MASTER_PRODUCTION_SPEC.md:834-837`):

> This is not a response/body deadline: long Ask SSE and export responses must remain usable. These
> are fixed implementation constants, not new settings.

`03 §8` (`specs/03_MASTER_PRODUCTION_SPEC.md:1751`, `:1752-1754`):

> Thresholds are settings, never hardcoded

> The Settings UI is a **closed set of 26 keys**, exactly the rows whose Disposition is `UI` below,
> and nothing else may be added to it; that ceiling is binding

`docs/API.md` (`:421-427`, `:485-497`):

> `{"type":"error","message":"…"}` may replace the terminal `done`. A keep-alive comment is sent
> every 15 s. **Disconnecting the client cancels generation** ... Returns **503** if no answer model
> is loaded.

> Each turn is persisted before generation starts and answers are stored when generation completes

> answer | The final answer text; **`null` while the turn is streaming and when it fails**.

`specs/UI_REFERENCE.md:229`:

> sidecar unavailable → "answer model not loaded; load it?"; a failed turn keeps the question in the
> thread with a retry, never a lost turn

`docs/ARCHITECTURE.md:384-388`, reason the number-free alternative is a product change:

> everything downloads on first use

**Verdict.** Not a `06` contradiction. The API (terminal `error`, 503 with no model), `§7i.4`
(NULL on failure) and `UI_REFERENCE` (failed turn keeps the question with a retry) agree with each
other and with the shipped terminal-error paths. What is missing is a bound, so the question is a
`07` gap:

1. May Ask start the first-use answer-model download, or must it fail before the turn until the
   model is explicitly loaded?
2. If a first-delta deadline is required, what value?
3. Does the clock start at turn creation (covering a legitimate multi-GB download) or at model
   readiness?
4. Where does the threshold live, given `03 §8`'s "settings, never hardcoded" rule and the closed
   26-key Settings ceiling (`file-only` in `advanced.toml` is the likely home, but that is the
   maintainer's call)?

The question is appended to `specs/07_KNOWN_GAPS.md` under `06` #116, which is explicitly
disambiguated from the session-model `#116` there. If the answer is "no download during Ask" then
the change is a pre-turn failure reusing `NoAnswerModel`/503 and the existing UI block; if it is a
deadline, the change is a third `select!` arm in `forward_turn` that emits the existing `error`
delta, plus a settings row or a documented constant. Either shape also closes the zero-delta
success path above.

**Records updated by this item.** `specs/06_PATCH_PLAN.md` row 116 status only (blocked, confirmed
path, question location), and the `06` #116 record with the question in `specs/07_KNOWN_GAPS.md`.
No code file changed.

**Limitations.** No runtime reproduction was attempted, so "the stall still reproduces live" is not
claimed; the row's existing 2026-11-09 note that the live stall was not re-observed still stands.
Line numbers are as of this checkout. No build, lint, test or gate was run, and none would be
meaningful for a records-only change.

### 2026-11-10: Off-arc, 0.4.6 item 5, `get_insights` removal assessed (`06` #143)

**Scope.** The queue asked for the `get_insights` removal only if nothing imports it, and forbade the
removal when importers exist. No code changed.

**Verified at this base** (`grep` over `ui/src`, `src-tauri/src`, `crates`):

```text
ui/src/lib/ipc/commands.ts:211  export const getInsights = (
ui/src/lib/ipc/commands.ts:215    invoke<InsightsSummary>("get_insights", { range, bucketCount });
ui/src/lib/ipc/queries.ts:303   export function useInsights(
ui/src/lib/ipc/queries.ts:311     queryFn: () => cmd.getInsights(range, bucketCount),
ui/src/routes/Deck.tsx:29         useInsights,
ui/src/routes/Deck.tsx:72         const insights = useInsights(today, TODAY_BUCKETS);
```

So the command has exactly one live consumer chain and it ends in a mounted route. The
`insights_summary` aggregate, the `InsightsSummary` contract and its two store tests keep their
consumer. Removing them would break the Deck's enrichment line, which is production UI.

**Decision.** Recorded, not removed. `specs/06_PATCH_PLAN.md` row 143 now carries this evidence and
stays open for whoever owns the Tauri command, the contract, the store aggregate and the two store
tests together. No test or gate applies: no source, test, lint or dependency file changed.

### 2026-11-10: Off-arc, 0.4.6 item 6, `Expander` and the v1 icon set (`06` #137, #138)

**Scope.** The queue allowed both deletions only when nothing imports them. No code changed.

**Verified at this base.**

```text
ui/src/components/primitives/index.ts:13  export { Expander, type ExpanderProps, ... } from "./Expander";
ui/src/routes/Ask.tsx:46,593-707           Expander (scope panel)
ui/src/routes/Kitchen.tsx:20,306-322       Expander (dev gallery)
ui/src/routes/KitchenPrimitives.tsx:24,152-179,232-239  Expander (gallery specimens)
ui/src/routes/Kitchen.tsx:39               import { KitchenGallery } from "./KitchenPrimitives";
ui/src/app/router.tsx:84-86               the only dev route is /kitchen
```

`ui/src/components/icons` is imported by 27 files: 15 primitives, `app/nav.ts:24`, the shell files the
row names, four overlay files (`FlowOverlay.tsx:16`, `MarkToast.tsx:14`, `OverlayAsk.tsx:4`,
`WhereWasIStrip.tsx:10`) and seven routes (`Deck`, `Insights`, `Moment`, `Recall`, `Session`,
`Thread`, `Work`). The v2 glyph set is a different module, `ui/src/components/primitives/icons/`.

**Decision.** Both deletions are recorded as unsafe and `specs/06_PATCH_PLAN.md` rows 137 and 138 now
carry the live importer lists. Row 137's premise is corrected rather than repeated: the kickoff's
"nothing else imports `Expander`" was true when P7 removed the single-file `Settings.tsx`, and P9's
Ask scope panel brought it back. No test or gate applies: no source, test, lint or dependency file
changed.

### 2026-11-10: Off-arc, 0.4.6 item 7, stale `jobs.kind` comment (`06` #42)

**Scope.** Comment-only documentation fix. The DDL prose in two places listed only two of the eight
`JobKind` tokens, which misleads anyone reading the schema or the spec.

**What changed.**

- `crates/store/src/schema.rs:225` and `specs/03_MASTER_PRODUCTION_SPEC.md:382` now list all eight
  tokens: `embed_text`, `vision_tag`, `graph_extract`, `graph_normalize`, `graph_cluster`,
  `graph_backfill`, `session_embed`, `insight_generate`, and say they are exactly the `JobKind`
  variants in `crates/traits/src/jobs.rs`. Both keep their existing notes (no value `CHECK`; the
  optional hardening stays `07` #82; `0.3.0 PR4` removed `embed_image`).
- No SQL token changed, no column, constraint, index, default or Rust type changed. The comment is
  inside the DDL string, so the schema itself is byte-identical after comment stripping.

**Verification.**

```text
$ cargo test -p store --test p3_schema_parity
running 2 tests
test baseline_holds_every_spec_section_4_declaration_and_the_documented_extras ... ok
test a_fresh_store_materialises_exactly_the_baseline_ddl ... ok

test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.02s
```

The parity guard compares `schema.rs` against `03 §4` with comments stripped, so this pair is the
evidence that the two copies still agree after the edit.

**Source of truth.** `crates/traits/src/jobs.rs:16-36` defines exactly eight variants:
`EmbedText`, `VisionTag`, `GraphExtract`, `GraphNormalize`, `GraphCluster`, `GraphBackfill`,
`SessionEmbed`, `InsightGenerate`. No other stale copy exists: the shorthand in
`crates/traits/src/jobs.rs:7` (`'graph_*'`) is accurate rather than exhaustive.

**Limitations.** Nothing here proves runtime enqueue behaviour; it is a documentation accuracy fix
for a schema comment.

### 2026-11-10: Off-arc, 0.4.6 item 3, a settings save refreshes the throttle readout (TODO-4)

**Scope.** `specs/TODO.md` TODO-4 recorded that `useSetSettings.onSettled` invalidated `settings`,
`hotkeyStatus` and `apiStatus` only, so `useThrottleStatus()` kept its pre-save payload until the
next `throttle_changed` tick. P7 compensated at the call site with
`<ThrottleReadout enabled={throttle.value === true} />`. This item fixes the seam and removes the
compensation.

**What changed.**

- `ui/src/lib/ipc/queryKeys.ts`: new `SETTINGS_SAVE_INVALIDATIONS` beside `GRAPH_JOB_INVALIDATIONS`,
  holding `settings`, `hotkeyStatus`, `apiStatus`, `throttleStatus`.
- `ui/src/lib/ipc/mutations.ts`: `invalidateAfterSettingsSave` loops the list and
  `useSetSettings.onSettled` calls it; the three inline invalidations are gone.
- `ui/src/routes/settings/ThrottleReadout.tsx`: the `enabled` prop is gone. The master switch comes
  from `useSettings()` (optimistic, refetched after a save) and the measurements from
  `useThrottleStatus()`. The setting is still read because `get_throttle_status` reports
  `enabled: false` both when the throttle is off and before the governor's first sample, so the
  status alone cannot tell the off line from the honest intermediate.
- `ui/src/routes/settings/Advanced.tsx:122`: `<ThrottleReadout />`.
- `ui/test/settingsSaveInvalidations.test.mjs`: the regression.

**Dependency audit behind the four-key set.** Settings categories read `settings`, `advancedConfig`,
`hotkeyStatus`, `monitors`, `readiness`, `storageStats`, `updateStatus`, `apiStatus`,
`textFilterStats`, `setupStatus`, `sidecarStatus` and `throttleStatus`. Only four change on a write:
`settings` (the write), `hotkeyStatus` (every save re-registers the shell hotkeys,
`src-tauri/src/lib.rs:1286-1292`), `apiStatus` (`apply_api_config` when `api.*` changes, `:1309-1329`)
and `throttleStatus` (`reconfigure_throttle` on every save, `:1357-1360`). `readiness` is patched by
`readiness_changed`; `advancedConfig` is the read-only file projection; `monitors`, `storageStats` and
`textFilterStats` are hardware or history reads; `apiReadTokenStatus` moves only through credential
commands; the rest are event or updater state. Nothing was added that nothing reads.

**Failing first.** The lead reproduced this independently of the executor, by deleting the
`throttleStatus` entry from the shared list and re-running the new file alone:

```text
$ node --test test/settingsSaveInvalidations.test.mjs     # throttleStatus removed from the list
  error: 'settings save invalidates settings, hotkeyStatus, apiStatus; throttleStatus is missing'
# tests 2
# pass 0
# fail 2

$ node --test test/settingsSaveInvalidations.test.mjs     # restored
# tests 2
# pass 2
# fail 0
```

**Known limitation.** This is cache-level evidence: the tests prove the invalidation set the mutation
runs, not that a mounted Settings > Advanced row repaints after a real save. That remains a live
UI check for the maintainer, listed in `docs/kickoffs/MORNING.md`.

**Affected-suite output** (portable Node v22.23.4, executor-run): `ui` typecheck, lint and build all
`EXIT=0`; `npm --prefix ui test` `# tests 174`, `# pass 174`, `# fail 0`. The full ordered gate is
below.

GATE (lead). Full ordered chain, native PowerShell runner, portable Node v22.23.4 and the external
`CARGO_TARGET_DIR`:

```text
$ powershell -NoProfile -File .../gate.ps1 -Log .../item3-gate.log
node v22.23.4 / cargo 1.95.0 (f2d3ce0bd 2026-03-21)
node_environment EXIT=0
ui_ci EXIT=0
ui_lint EXIT=0
ui_build EXIT=0
ui_test EXIT=0
stage_mcp EXIT=0
cargo_fmt EXIT=0
cargo_clippy EXIT=0
cargo_build EXIT=0
cargo_test EXIT=0
GATE_STEPS_ALL_ZERO=1
CARGO_TEST_AGGREGATE={"suites":87,"passed":1653,"failed":0,"ignored":17}
```

UI node tests in that log: `# tests 174`, `# pass 174`, `# fail 0` (172 before this item's two cases).
Binding guard after the workspace run: `git diff --exit-code -- ui/src/bindings` clean.

### 2026-11-10: Off-arc, 0.4.6 item 8, monitor hot-unplug (`07` #91, blocked, no code change)

**Scope.** The queue asked for this row to be reproduced in a test seam and closed. Reading the row,
the `03` capture sections and the cited `UI_REFERENCE.md:234` cell shows the specs prescribe no
behaviour for a topology change, so the item records the blocker rather than inventing one.

**What the specs do and do not say.** `03` has no sentence on hot-plug, unplug, re-enumeration,
capture restart or a monitor-level capture state. Its nearest sentences are the `CaptureSource` shape
(`03:64-71`), "one frame per monitor" for `capture_now` (`:787-791`), `capture.monitors` (`:1791`),
the corrupt-frame skip (`:2462`) and the multi-monitor v1.0 definition-of-done line (`:2468`).
`UI_REFERENCE.md:234` requires only that an unplugged monitor "degrades honestly", and the same cell
records that `#91` stays out of scope.

**Why no seam was written.** A reproduction seam needs a defined expected behaviour to assert
(restart capture, drop the monitor, surface a state, or hold silently). The specs give none of those,
and `04 §5` forbids inventing a threshold or a product rule. The question and the reproduction seam
are recorded in `specs/07_KNOWN_GAPS.md` under `#91`.

**No code, no test, no gate.** Nothing in `crates/capture`, the test tree or the specs' normative
text changed, so a gate would measure only code an earlier item already measured. No runtime
reproduction is claimed: the stall was not re-triggered on this host and no display was unplugged.

### 2026-11-10: Off-arc, 0.4.6 item 4, settings defaults over IPC (TODO-6)

**Scope.** `get_settings` returned values but nothing returned the as-built defaults, so the Settings
reset marker and its "changed" flag compared against `SETTINGS_DEFAULTS`, a 26-entry UI mirror of
`Default for Settings` with no test tying the two together. This item adds the missing IPC read,
migrates every reset/default consumer and adds a contract test fed by the real Rust values.

**What changed.**

- `src-tauri/src/lib.rs`: `settings_defaults::get_settings_defaults` returns `Settings::default()`,
  the same value `kernel::settings::load_settings` falls back to for a missing key, and is registered
  in `invoke_handler`. It lives in its own module because a crate-root `pub` Tauri command collides
  with its own generated wrapper macro (E0255), and the contract test needs a callable `pub fn`.
- `ui/src/lib/ipc/commands.ts`, `queries.ts`, `queryKeys.ts`: `getSettingsDefaults()` and
  `useSettingsDefaults()` with `staleTime: Infinity` and no window-focus refetch. The key is
  deliberately in no invalidation set: the value cannot change while the app runs.
- `ui/src/routes/settings/useSettingField.ts`: `defaultValue` reads the query first and falls back to
  `SETTINGS_DEFAULTS[field]` only while it is undefined. `changed` and `reset` already consume
  `defaultValue`, so they migrate with it, which covers every single-field row including the Capture
  hotkey rows.
- `ui/src/routes/settings/Intelligence.tsx`: the two combined timer rows take both `changed` markers
  and both reset payloads from the loaded defaults, falling back only in flight.
- `ui/src/routes/settings/registry.ts`: documentation only; `SETTINGS_DEFAULTS` is now described as
  the in-flight fallback. No value changed, and no new defaults table exists.
- `src-tauri/tests/settings_defaults_contract.rs` plus `ui/test/settingsDefaultsContract.mjs`: the
  contract test. It calls the real command function, serializes the real payload and pipes it to a
  Node helper that imports the real registry through the existing `ui/test/ui-loader.mjs`. The helper
  asserts exact type-aware equality for every one of the 25 mapped fields, two-way field coverage,
  the closed 26-key registry, and that `api.token` is the only `field: null` action with no credential
  key in the payload. It is not named `*.test.mjs` because it reads stdin, so the UI suite does not
  collect it. `node` missing is a failure with a clear message, never a skip.

**Failing first**, written before the command existed:

```text
error[E0425]: cannot find function `get_settings_defaults` in crate `screensearch_lib`
  --> src-tauri\tests\settings_defaults_contract.rs:28:38
   |
28 |     let defaults = screensearch_lib::get_settings_defaults();
   |                                      ^^^^^^^^^^^^^^^^^^^^^ not found in `screensearch_lib`

error: could not compile `screensearch` (test "settings_defaults_contract") due to 1 previous error
```

**Mutation check**, which is what proves the comparison uses real Rust values rather than a JS copy.
`storage_max_width` was temporarily set to `1920` in `crates/traits/src/ipc.rs`:

```text
AssertionError [ERR_ASSERTION]: storage.max_width (storage_max_width) default differs: Rust 1920, registry 0

1920 !== 0
...
test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out
```

Restored to `0` and rerun: `1 passed; 0 failed`. The message names the key and both values.

**Affected suites** (executor-run, portable Node v22.23.4 and the external target directory):
contract test passes; `cargo test -p screensearch` 177 lib tests plus `config_guard`, `launch_order`
and the contract test pass (`e2e` ignored by design); `npm --prefix ui test` 174 passed, 0 failed;
UI typecheck, lint and build `EXIT=0`; `cargo fmt --check` and `cargo clippy -p screensearch
--all-targets -- -D warnings` `EXIT=0`.

**Limitations.** The contract test needs `node` on `PATH`, which the repository gate and CI both
provide; without it the test fails rather than skipping. No live native/WebView2 pass shows a real
Settings row's marker and reset against the running backend, so that stays a maintainer check in
`docs/kickoffs/MORNING.md`.

GATE (lead). Full ordered chain, native PowerShell runner, portable Node v22.23.4, external target:

```text
$ powershell -NoProfile -File .../gate.ps1 -Log .../item4-gate.log
node v22.23.4 / cargo 1.95.0 (f2d3ce0bd 2026-03-21)
node_environment EXIT=0
ui_ci EXIT=0
ui_lint EXIT=0
ui_build EXIT=0
ui_test EXIT=0
stage_mcp EXIT=0
cargo_fmt EXIT=0
cargo_clippy EXIT=0
cargo_build EXIT=0
cargo_test EXIT=0
GATE_STEPS_ALL_ZERO=1
CARGO_TEST_AGGREGATE={"suites":88,"passed":1654,"failed":0,"ignored":17}
```

The suite count rises from 87 to 88 and the pass count from 1653 to 1654 because of the new
`settings_defaults_contract` target. UI node tests: `# tests 174`, `# pass 174`, `# fail 0`.
Binding guard: `git diff --exit-code -- ui/src/bindings` clean (the command returns the existing
`Settings` type, so no binding is regenerated).

### 2026-11-10: Off-arc, 0.4.6 item 9, version bump and release documentation

**Scope.** Item 1 is verified, so the release metadata moves. No tag, no GitHub release, no push.

**What changed.** The seven declaration sites move together exactly as `bc0d7f3` did for 0.4.5:
`Cargo.toml`, `Cargo.lock` (19 workspace crates), `package.json`, `package-lock.json`,
`ui/package.json`, `ui/package-lock.json` and `src-tauri/tauri.conf.json`. `Cargo.lock` was
regenerated with `cargo metadata` rather than edited by hand, and the diff is the same shape as the
previous bump (7 files, 27 insertions, 27 deletions). `CHANGELOG.md`'s `[Unreleased]` section is now
`[0.4.6] - 2026-11-10` with a fresh empty `[Unreleased]` above it, matching the 0.4.5 convention.
`docs/release-notes/v0.4.6.md` is new.

**Release notes scope.** They lead with the launch fix, then the throttle readout and the settings
defaults, then the schema comment, and they name one thing this branch did not do: 0.4.6 also carries
the memory-pressure relief that merged into `main` before this branch, which has its own records and
gate. The notes do not claim that work was verified here.

```text
$ powershell -NoProfile -File .../gate.ps1 -Log .../item9-gate.log
node v22.23.4 / cargo 1.95.0 (f2d3ce0bd 2026-03-21)
node_environment EXIT=0
ui_ci EXIT=0
ui_lint EXIT=0
ui_build EXIT=0
ui_test EXIT=0
stage_mcp EXIT=0
cargo_fmt EXIT=0
cargo_clippy EXIT=0
cargo_build EXIT=0
cargo_test EXIT=0
GATE_STEPS_ALL_ZERO=1
CARGO_TEST_AGGREGATE={"suites":88,"passed":1654,"failed":0,"ignored":17}
```

UI node tests: `# tests 174`, `# pass 174`, `# fail 0`. Binding guard clean.

**Not done, by instruction.** No tag, no `gh release create`, no push, no PR. The push command is in
`docs/kickoffs/MORNING.md` for the maintainer.

### 2026-11-14: Your-Universe: city track (standalone deliverable, not product code, not in this repository)

**Scope.** A watched, never played, European city for Android: an aerial city-builder view with a
pinch dive to street level. First data layer intended: one district per git repository, tower height
from commit count, repository name as the only text in the world. Owner rules: nothing American, no
English or French words in the world (pictograms and repository names only), nothing rural, no
purchases, no visible prop made of engine primitives. Budget: 1,000,000 triangles and 1,000 draw
calls on screen at 60 fps on a 2028 mid-range phone (a 2026 flagship), Vulkan, arm64. **No product
surface is touched**, and no file of this repository other than `05`, `07` and `08` changes.

**Architecture.** Geometry is generated by Python in Blender 5.3: `lib/yu_style.py` holds the
palette, bevels, facade kit, roofs, vertex AO bake, LOD and export helpers, one generator script per
asset family, and `scripts/claude_blocks.py` assembles the city and, with `YU_EXPORT=1`, writes
`out/city/yu_city.fbx`. Unity imports that file through `Assets/YourUniverse/Editor/YUBlenderCity.cs`
(`ImportCity`, `BuildScene`, `BuildAndroid`) into `Scenes/YUBlenderCity.unity`, on its own URP asset
with one shadow cascade, and reuses the camera rig, traffic and tram scripts of the earlier
procedural city. The full handoff (tokens, components, interactions, level of detail, edge cases) is
`docs/DESIGN_HANDOFF_SPEC.md` in `youruniverse-assets`; the state and next steps are `HANDOFF.md`
there.

**Method.** omp agents (Opus plans, DeepSeek executes) did the coding under `/goal`; a supervising
Claude session read git logs and screenshots every 30 to 60 minutes and steered through notes at the
top of each `PROGRESS.md`. Agents commit locally and never push; the supervisor pushes backups to
private remotes. Nothing was merged by an agent.

**Review.** The aerial view is acceptable: clean and readable, but one house type in variants, no
strong landmark, and a plain meadow around the city. The street view is poor: walkers are stacks of
boxes and vehicles are engine primitives next to kit facades. The repository-district idea is absent
from the new city, and the ten `tower_repo_*` assets are rejected. Verification is emulator only; no
physical phone has run it. A large share of the several hundred commits is measurement rather than
visible change. Verdict: a working prototype, not showable. No human visual pass by the owner on the
14 Nov frames is recorded.

**Dreaming (requirement of record for every Your-Universe track).** The brief
(`Your-Universe/build-prompt.md`) says the world dreams: while the person is away it reworks what it
observed, finds what the person passed by without stopping and what is quietly assembling across
unrelated parts of their life, and at waking offers a very small number of these as hypotheses the
person can take up or let fade. Nothing can be lost. The owner's stated model is OpenClaw's dreaming
(`https://docs.openclaw.ai/concepts/dreaming`), whose shape maps as follows:

| OpenClaw | What it does there | Intended meaning for Your-Universe |
|---|---|---|
| Light phase | reads recent short-term material, removes duplicates, stages candidates, writes nothing durable | sweep the day's ScreenSearch sessions and text into candidate links |
| REM phase | builds themes and reflections from recent traces, writes nothing durable | find quarters or districts that share content but never shared an hour |
| Deep phase | the only phase that writes durable memory, after gates and a weighted ranking (relevance, frequency, diversity, recency, consolidation, richness) | keep at most two hypotheses per waking, ranked, the rest dropped |
| Dream Diary | a narrative log for the human, never an input to promotion | a readable diary of what was dreamt and why |
| Schedule | one nightly sweep by default | while the person is away; the world shows it as night |
| Reviewable and reversible | rewrites keep a preimage | a taken hypothesis becomes permanent, an ignored one fades, nothing else changes |

State: Localtime implements a first version (`Your-Universe/src/dream.mjs`: one provisional road
between two quarters that share words but never shared an hour, at most two "Take it" cards per
waking; its open defects are rows in `07`). It has no phases, no ranking and no diary. The city track
implements nothing. Open design points, owner decision required before any build: what a dream looks
like at night in the city; what a hypothesis card looks like with no English or French sentence;
what "take it" makes permanent; the ranking signals over ScreenSearch data; the diary format and
where it lives. Order: the city must read the ScreenSearch export first (repository districts),
because a dream has nothing to rework without it.

### 2026-11-20 — Off-arc: `evalfixture` synthetic-dataset scale (dev-only, uncommitted)

**Scope.** Dev-only tooling; no shipped crate, schema, setting, IPC or network change. The maintainer
asked for a tool that generates large synthetic datasets for testing, and in-session chose to extend
`crates/evalfixture` (the existing `ssv2c-evalfixture gen`) rather than add a generic generator or a
DSH tool. Working branch `feat/evalfixture-large-datasets`; nothing committed (0.4.5 D18).

**What changed.** `--start <Monday>` (default 2026-09-07), `--weeks` 1-1040 (was 52),
`--frames-per-week` 2-50,000 (was 10,000), guarded by a 2,000,000-frame ceiling per fixture;
`--embed-frames <n>` bounds the vector arm and embed-all stays the default only up to 20,000 frames.
`finish_fixture` streams the production `frame_page` read-back and hashes page by page (memory
bounded by one page) while embedding in the same pass; progress every 10,000 written frames; store
calls carry error context; the printed summary gains `start=`. The default fixture remains
byte-identical: the new pinned test asserts `digest=69dac6e6ae417c0a6bc25590948a4dde8a6e1d500f99bb177f80a6bc794b8ab9`,
1,260 frames, 218 sessions.

**Verification (raw exits).**
- `cargo fmt --all -- --check` -> 0.
- `cargo clippy --workspace --all-targets -- -D warnings` -> 0, `Finished dev profile ... in 23.60s`.
- `cargo test -p evalfixture` -> 0: unit 17 passed, `fixture_determinism` 6 passed, `serve_api`
  1 passed, 0 doc-tests.
- `cargo build --workspace` -> 0, `Finished dev profile ... in 46.75s`.
- `git diff --exit-code -- ui/src/bindings` -> 0.

**Observed runs.** Ten-year fixture `gen --start 2020-01-06 --weeks 520 --frames-per-week 210
--no-embeddings` printed `frames=109200`, `sessions=19574`, `embeddings=0`,
`digest=6d144226ac0faa8d664722f9e6b26b3d70206603ea4afdcb35d76cd464ad0193`, `db=.../big10y/screensearch.db`;
472.1 s, 1,058,529,280 bytes. SQL over it: `text_spans=8195569`, 2,600 distinct working days,
2020-01-06 08:18 -> 2029-12-21 13:46 local, 6-9 sessions on every day. Dense week
`--weeks 1 --frames-per-week 20000`: 20,000 frames, 5 days, hours 8-18, 6-9 sessions/day, 58.3 s
(the old cap was 10,000/week). Bounded embeddings on an 8-frame week with `--embed-frames 3`:
`embeddings=3` and 3 `embeddings` rows. The implicit embed-all guard on `--weeks 52
--frames-per-week 1000` exits 1 naming `--no-embeddings` and `--embed-frames`; a custom Monday start
(`2027-03-01`, one week) writes 2027-03-01 08:36 -> 2027-03-05 08:14.

**Caveat.** In this session the sandbox denies `%TEMP%`; SQLite temp spills failed with `unable to
open database file` on dense sessions until `TEMP`/`TMP` were pointed at a workspace directory. That
is environmental, not the tool: a normal Windows profile has a writable `%TEMP%`. Recorded so a
future sandbox run does not misread it as a regression.

**Open.** Nothing committed or pushed; no PR. The 2,000,000-frame ceiling and the 20,000-frame
embed-all default are deliberate guards, not spec values (`07`, 2026-11-20).

### 2026-11-21 — PR #179 review follow-up: pre-epoch start guard and doc clarifications (dev-only)

**Findings addressed.** Codex P2 at `crates/evalfixture/src/gen.rs`: a valid Monday before 1970
(`--start 1969-12-22`) passed validation and wrote frames with negative Unix-ms timestamps, but
`finish_fixture` reads `frame_page` from `0` upward, so the read-back saw 0 frames, the count check
failed, and the half-written database blocked a retry in the same directory. Reproduced verbatim:
`ssv2c-evalfixture: read back 0 frames / 4 sessions, wrote 8 / 4`, with the database left behind.

**Fix.** Validation now rejects a `--start` before **1970-01-05** (the first Monday at or after the
Unix epoch) with a message naming the epoch reason. The refusal happens before any directory or
database is created, so the same `--out` is reusable: pre-epoch exit 1, then an unchanged retry in
the same directory exits 0. Two tests pin it: the refusal leaves no database, and the earliest
supported Monday round-trips with positive timestamps.

**Claude review observations.** No blocking issues; the relevant non-blocking ones were folded in:
the `generate`/`finish_fixture` docs now say the **plan** is still materialized (~50 B/frame,
~100 MB at the 2M ceiling) and only the read-back content text is page-bounded; the
`--embed-frames` help and field docs say "first n frames that have content text"; the embed progress
prints `embedded N (limit L)` instead of a denominator some frames can never reach; a comment
explains why embedding writes between keyset pages cannot disturb pagination; and `plan.rs` records
that the fixed +02:00 offset does not model DST across multi-year spans.

**Verification (raw).** `cargo fmt --all -- --check` 0; `cargo clippy -p evalfixture --all-targets
-- -D warnings` 0; `cargo test -p evalfixture` 0 (17 unit + 8 determinism + 1 serve-API);
`cargo clippy --workspace --all-targets -- -D warnings` 0; `cargo build --workspace` 0;
`git diff --exit-code -- ui/src/bindings` 0. CLI: `--start 1969-12-22` -> exit 1 naming
`1970-01-05`, no database; `--start 1970-01-05 --weeks 1 --frames-per-week 10` -> exit 0,
`frames=10`, first `captured_at=368839000` (1970-01-05 08:27:19 local).

**Status.** New commit on `feat/evalfixture-large-datasets`, pushed to PR #179. No reply to the
bots, no merge, no review retrigger.

### 2026-11-21 — PR #179 CI: the kernel graph-backfill completion-line test, hardened (not this change's regression)

**Symptom.** The `build & test (windows)` job on `79c8ab2` failed inside kernel, a crate this branch
never touches: `graph_backfill::tests::run_to_completion_logs_one_post_cluster_line_and_the_second_
pass_repeats_it` asserted `left: []` against the expected completion line
`graph backfill complete entities=3 entity_aliases=1 session_entities=6 threads=1 thread_sessions=2`.
The two previous runs of the same suite were green (`9d002e2` CI success), and the branch diff
contains no kernel change.

**Investigations (raw).** The target test passes 100/100 locally; the full `-p kernel --lib` suite
passes 25/25 locally. A reproduction attempt that leaked a tokio multi-thread worker between test
binaries did not reproduce the miss (10 + 15 runs, all `ok`), so the exact CI mechanism remains
unproven; what is proven is that the capture is thread-local while a captured event arriving on
another thread is silently dropped.

**Change (test-only, `#[cfg(test)]`).** The test no longer derives its expectation by reading back
code under test or from a thread-local-only capture: it states the completion line as a literal
expectation, asserts it for both the first and the second pass, and reports the latest installed
capture in the failure message when the scope's own capture is empty, so a future CI failure carries
its own diagnosis. Production code is untouched.

**Verification (raw).** `cargo fmt --all -- --check` 0; `cargo clippy -p kernel --all-targets -- -D
warnings` 0; `cargo test -p kernel --lib graph_backfill` `9 passed; 0 failed`. Push triggers a fresh
CI run; the merge gate stays "CI green, then merge" (maintainer instruction, 2026-11-21).

### 2026-11-21 — Off-arc: `evalfixture` personas and JSON export (dev-only)

**What was implemented.** `crates/evalfixture` (dev-only; never bundled) gained two features.

1. **Data-driven personas** under `crates/evalfixture/src/gen/personas/`: `set_a.rs`, `set_b.rs`
   and `set_c.rs` hold 33 `Persona { .. }` literals plus shared localized label packs in
   `labels.rs`. A definition sets who (occupation, age band, invented name, employer or none),
   environment (language/locale, country, fixed UTC offset, one or two monitors), Windows tools
   (apps with `app_hint` stems, sites, file types, folders), rhythm (a cycle of weekday patterns
   so rotating shifts, part-time and weekends are data; active window; daily nap; national
   holidays; whole vacation weeks whose frames are redistributed) and content (contexts with
   week ranges encoding started/dropped/resumed work, documents, searches, media). New
   `gen/life.rs` plans the timeline and `gen/render.rs` renders 14 generic application families
   from the data; there is no per-persona code path. CLI: `gen --persona <id>`,
   `gen --persona random` (picked from the seed) and `gen --list-personas`
   (`id<TAB>description`). Multi-monitor personas write `monitor_index` 1 with the second
   display's resolution. Without `--persona`, `plan.rs`/`screens.rs`/`world.rs` still run the
   pinned default fixture unchanged.
2. **`export --db <path> --out <file.json>`**: one plain UTF-8 JSON file (persona, range,
   projects, sessions with apps/titles/word fragments, days) read through the production Store's
   `frame_page`/`sessions_in_range`/`get_setting` path and streamed into per-session summaries,
   so no vectors, images, raw text or bulk content text are retained. Byte-identical for the
   same database. Project ids/names, timestamps, day activity and the intentional grouping rule
   are documented in `docs/TESTING.md`.

**Correction during the task (maintainer).** The first pass modelled macOS/Linux persona
desktops per the brief's "all three OS flavours". The maintainer corrected that ScreenSearch is
a Windows-only product ("It's a windows only app RTFM"), so the OS axis was removed from the
schema/renderer and all 33 definitions, paths, apps and chrome were converted to Windows (13
personas needed app/path conversion; a scan of all 33 generated smoke databases finds zero
`/Users/`, `/home/`, `macOS` or non-Windows `app_hint` values). `os` is always `windows` in the
persisted identity and JSON export; the all-three-OS coverage is recorded as dropped in `07` and
`06`.

**Catalogue coverage.** 33 personas: 14 languages (cs, da, de, en, es, fi, fr, it, nl, pl, pt,
ro, sv, tr), 25 countries, 29 non-technical lives (no code editor, no terminal, no code host) and
4 technical lives; occupations range from night-shift nurse, market gardener, retired teacher and
freelance translator to streamer, livestock farmer and backend engineer. `--list-personas`
prints 33 lines.

**Skipped / cut / risky.** Per-persona golden digests are deliberately not pinned (only the
default fixture is); demo fixture files stay git-ignored under `harness-data/personas-demo/`.
The generic renderer falls back to any context item when a definition lacks a matching
extension, and validation enforces structure, not content plausibility. Export "words" are
one-or-two-token fragments (within the brief's 1-to-3-word bound).

**Verification (raw).**
- `cargo fmt --all -- --check` -> 0; `cargo clippy -p evalfixture --all-targets -- -D warnings`
  -> 0; `cargo clippy --workspace --all-targets -- -D warnings` -> 0; `cargo build --workspace`
  -> 0.
- `cargo test -p evalfixture` -> `17 passed; 0 failed` (unit), `9 passed; 0 failed`
  (fixture_determinism: includes the committed default digest match and the new persona
  reproducibility/difference test), `1 passed` (export determinism: two exports of one database
  are byte-identical), `1 passed` (serve API); 28 total, 0 failed.
- `cargo test --workspace --exclude harness` -> 80 suites, `1489 passed; 0 failed; 17 ignored`.
  `cargo test -p harness --lib -- --skip export::tests::backup_snapshots_and_verifies` ->
  `145 passed; 0 failed`. The skipped test fails in this sandbox for an environmental reason, not
  a code reason: it requires its temp backup outside the repository tree, but the Windows Temp
  folder refuses writes and the agent sandbox only permits writes inside the workspace, so any
  writable tempdir is inside the repo and the test's own guard refuses it (`backup destination
  ... is inside the repo tree`). Unrelated to this change; same test was not touched.
- Default fixture digest unchanged: `the_default_fixture_still_matches_the_committed_baseline`
  passes with the committed `69dac6e6ae417c0a6bc25590948a4dde8a6e1d500f99bb177f80a6bc794b8ab9`.
- `git diff --exit-code -- ui/src/bindings` -> 0 (no binding change; the crate is dev-only and
  ships nothing).
- CLI: `gen --list-personas` -> 33 lines; six demo personas generated with `--weeks 2
  --frames-per-week 300 --no-embeddings` and exported: `nurse-shifts` 600 frames / 22 sessions /
  10 projects / 21,346 B, `market-gardener` 600 / 48 / 12 / 40,832 B, `retired-teacher` 600 / 22
  / 10 / 21,582 B, `translator-freelance` 600 / 46 / 12 / 41,625 B, `streamer-gamer` 600 / 60 /
  12 / 46,063 B, `backend-engineer` 600 / 48 / 12 / 39,233 B (all well under 1 MB).

**Status.** Committed locally on `feat/evalfixture-personas` (two commits: personas, then the
JSON export + records/docs), pushed to a PR open for maintainer review. No merge, no tag.

### 2026-11-21 — Off-arc review fixes for PR #180 (bot reviews)

**Addressed (Codex P2 findings + Claude review observations; no bot replies).**

1. **Multi-year panic (Codex P2, `render.rs`).** `Code`/`Terminal` renderers unwrapped a session
   context that can be `None` once a technical persona's last context week range expires (for
   example `backend-engineer` contexts end at week 60, but `--weeks` supports 1040).
   `render.rs::code_material` now falls back to the persona's folders, topics and channels when no
   context is live, so the screen is still a plausible generic repository. Verified:
   `gen --weeks 62 --frames-per-week 4 --no-embeddings --persona backend-engineer` exits 0 and
   writes 248 frames / 122 sessions including `Code` and `WindowsTerminal` frames.
2. **Daily break ignored (Codex P2, `life.rs`).** Frames could run through the persona's
   `[from, to)` break, and a session starting after it received a second full break delay.
   `life::lay_day` now places every session around the break: no frame lands inside it, no
   session's frames cross it, and the break is consumed once. Verified on `retired-teacher`
   (2 weeks, 300 frames/week, break 12:30–14:00 local): 0 frames inside the break, 0 sessions
   crossing it or wholly inside it.
3. **Panic paths on bad input (Claude).** `life::plan` now `ensure!`s `weeks >= 1`, non-empty
   `rhythm.patterns` and non-reversed `rhythm.sessions`, and a day with fewer than two frames is a
   hard error instead of a silent `continue` that would break the exact `weeks x frames_per_week`
   total.
4. **Windows-only leftovers (Claude).** `export.rs` no longer detects `/Users/`, `/home/` or
   `/mnt/` paths and the `rooted` token branch is gone: fixture titles are Windows drive paths
   only. A browser URL that yields no usable token now falls through to the window-title path
   instead of voting for nothing.
5. **Project id ordering (Claude).** Ids now zero-pad to the project count's width (at least two
   digits), so string order matches first-seen order past 99 projects (`p11` < `p100`).
6. **Docs (Claude).** `docs/TESTING.md` and the export module doc state the URL-token fallback,
   `active_minutes` start-date attribution and the widened id padding.
7. Not changed: export `words` remain one-or-two-token fragments (within the brief's 1-to-3-word
   bound); that is documented behaviour and no review asked otherwise.

**Verification (raw).** `cargo fmt --all -- --check` 0; `cargo clippy -p evalfixture --all-targets
-- -D warnings` 0; `cargo test -p evalfixture` 28 passed, 0 failed (committed default digest still
matches, persona/export determinism still green). The six demo fixtures were regenerated with the
fixed planner/renderer; exports are 21,517 / 41,069 / 23,524 / 43,760 / 48,493 / 41,361 bytes (all
under 1 MB). Pushed as a third commit; PR stays open for maintainer review, no merge, no bot
replies.

### 2026-11-21 — PR #180 second review round (Codex comments on `96a0a7f`)

1. **Dense days could accept out-of-hours frames (Codex P2, `life.rs`).** The fit loop stopped at a
   scaling-factor floor even when the resulting last frame was after `end_min`. For example
   `--persona retired-teacher --weeks 1 --frames-per-week 50000` stopped at factor ~0.007 and left
   its last frame at 19:52 against an 18:00 cutoff. The loop now keeps halving the factor until the
   laid-out day really ends before `end_min`; when the one-second spacing floor still overruns, the
   day is rejected with a message naming the persona, date, frame count and active window (lower
   `--frames-per-week` or widen the rhythm). Verified: the same 50000-frame run now ends at 17:16
   local with 0 frames at/after 18:00 (11 sessions, exit 0).
2. **`--out` could be the source database (Codex P2, `export.rs`).** `export --db X --out X` read
   the fixture and then truncated it with JSON, reporting success. The command now rejects a
   destination that resolves to the same file as `--db` before reading or writing, including
   equivalent spellings via canonicalisation; the usage text says so. Verified: direct and `./`
   spellings exit 1 with the message, the database stayed unchanged (600 frames read back), and a
   normal export still succeeds.

**Verification (raw).** `cargo fmt --all -- --check` 0; `cargo clippy -p evalfixture --all-targets
-- -D warnings` 0; `cargo test -p evalfixture` 28 passed, 0 failed (committed default digest still
matches). Pushed as a fourth commit; PR stays open, no merge, no bot replies.


### 2026-12-06 — Reliability arc, step 1: production database and Event Viewer checks (read-only)

**Scope.** Kickoff `docs/kickoffs/RELIABILITY-2026-12.md` §4, run on the maintainer's Windows machine.
The live database (`%APPDATA%/app.screensearchv2c.desktop/screensearch.db`, 2.39 GB plus a 7 MB WAL,
installed app running) was copied with Python's `sqlite3` backup API from a `mode=ro` URI
connection, so the source was never written; every query below ran against that copy, also opened
`mode=ro`. No `vec0` table was read, so no extension was loaded. Redactions (maintainer decision,
2026-12-06): the memory output folder, local file-system entity names and the user-profile prefix
of paths; host and user names in Event Viewer lines. Everything else is the raw output.

**Raw SQL output** (`python -I copy_and_query.py`, SQLite 3.53.4):

```text
sqlite 3.53.4 schema_version: (0,)

### Report failures
SELECT run_id, json_extract(payload,'$.outcome'), json_extract(payload,'$.error.message'), json_extract(payload,'$.result.passes'), json_extract(payload,'$.result.frames_sampled'), json_extract(payload,'$.result.frames_summarized'), created_at, updated_at FROM report_runs ORDER BY created_at;
run_id | json_extract(payload,'$.outcome') | json_extract(payload,'$.error.message') | json_extract(payload,'$.result.passes') | json_extract(payload,'$.result.frames_sampled') | json_extract(payload,'$.result.frames_summarized') | created_at | updated_at
'c8368b8f-6aa9-4186-ba16-57036fb49db6' | 'NO_DATA' | None | 0 | 0 | 0 | 1796055011541 | 1796055011556
'f97df40e-fcfe-4490-bf8e-27ed0cfb8bba' | 'PARTIAL' | None | 57 | 189 | 180 | 1796238561542 | 1796264804252
'284717be-4bbe-4b14-b310-647486430481' | 'FAILED' | 'Report generation failed or was cancelled; retry after checking the local model.' | None | None | None | 1796375402730 | 1796378931821
'993c996c-46c8-475c-af63-9a68b98ec3ca' | 'FAILED' | 'Report generation produced no usable text despite captured evidence; check the local model or retry.' | None | None | None | 1796420488693 | 1796421194037
'6134c1be-2e78-4c25-ab96-8d942ca0520d' | 'PARTIAL' | None | 30 | 199 | 162 | 1796497767179 | 1796498222448

### Telegram deliveries
SELECT run_id, state, json_extract(payload,'$.error.message') FROM report_deliveries WHERE json_extract(payload,'$.destination')='telegram';
run_id | state | json_extract(payload,'$.error.message')
'c8368b8f-6aa9-4186-ba16-57036fb49db6' | 'skipped' | 'Telegram was disabled for this report.'
'f97df40e-fcfe-4490-bf8e-27ed0cfb8bba' | 'skipped' | 'Telegram was disabled for this report.'
'284717be-4bbe-4b14-b310-647486430481' | 'skipped' | 'Telegram was disabled for this report.'
'993c996c-46c8-475c-af63-9a68b98ec3ca' | 'skipped' | 'Telegram was disabled for this report.'
'6134c1be-2e78-4c25-ab96-8d942ca0520d' | 'skipped' | 'Telegram was disabled for this report.'

### Memory settings
SELECT key,value FROM settings WHERE key LIKE 'memory.%' OR key='reports.daily_top_k';
key | value
'memory.source_id' | '31d7ed29-c0c0-4abd-a8db-f6f89330f972'
'reports.daily_top_k' | '398'
'memory.schedule.enabled' | 'true'
'memory.schedule.local_time' | '"20:09"'
'memory.schedule.timezone' | '"Europe/Paris"'
'memory.schedule.output_folder' | '"[REDACTED output folder]"'
'memory.telegram.enabled' | 'false'
'memory.telegram.chat_id' | 'null'
'memory.weekly.enabled' | 'false'
'memory.weekly.local_time' | 'null'
'memory.weekly.timezone' | 'null'
'memory.telegram.weekly_enabled' | 'false'
'memory.schedule.state' | '{"schedule_id":"d6b86f84-c26f-4126-bf68-890f5d3b92d0","activated_at":1796055003610,"last_window_end":1796425200000,"gap_start":null,"gap_end":null}'

### Jobs
SELECT kind, state, COUNT(*), MAX(last_error) FROM jobs GROUP BY kind, state;
kind | state | COUNT(*) | MAX(last_error)
'embed_text' | 'done' | 38298 | None
'graph_backfill' | 'done' | 4621 | None
'graph_cluster' | 'done' | 404 | None
'graph_extract' | 'done' | 38294 | None
'graph_normalize' | 'done' | 108 | None
'insight_generate' | 'done' | 9935 | None
'vision_tag' | 'dead' | 7 | 'load image %APPDATA%\\app.screensearchv2c.desktop\\frames/day-20779/1795386989330-0.webp: Format error decoding WebP: Invalid lossless signature: 0'
'vision_tag' | 'done' | 35322 | 'vision analyze frame 9217: vision completion: sidecar completion timed out: deadline has elapsed'

### Summaries
SELECT COUNT(*), SUM(summary IS NOT NULL AND summary<>'') FROM sessions;
COUNT(*) | SUM(summary IS NOT NULL AND summary<>'')
44 | 0

### Hub entity (Q5)
SELECT e.kind, e.canonical_name, COUNT(*) n FROM session_entities se JOIN entities e ON e.id=se.entity_id WHERE se.confidence>=0.7 GROUP BY e.id HAVING n>=2 ORDER BY n DESC LIMIT 30;
kind | canonical_name | n
'file' | '[REDACTED local path]' | 31
'ref' | 'UTF-8' | 22
'repo' | 'github.com/nicolasestrem/conveyor' | 16
'ref' | 'SHA-256' | 12
'repo' | 'github.com/nicolasestrem/leophir.com' | 9
'ref' | '#1' | 9
'repo' | 'github.com/nicolasestrem/moki-words' | 8
'ref' | 'GPT-6' | 8
'repo' | 'github.com/DefinitelyTyped/DefinitelyTyped' | 7
'ref' | 'GPT-62' | 7
'repo' | 'github.com/TormaWformatjs/commit' | 6
'ref' | 'GMT-5' | 6
'repo' | 'github.com/nicolasestrem/wreck-blast' | 6
'repo' | '[REDACTED local path]' | 6
'file' | '[REDACTED local path]' | 6
'repo' | 'github.com/nicolasestrem/conveyor-mockup' | 6
'ref' | '#2' | 6
'ref' | '#25' | 5
'ref' | '#57' | 5
'document' | 'README.md' | 5
'document' | '5.txt' | 5
'repo' | '[REDACTED local path]' | 5
'repo' | 'github.com/nic01asestrem/conveyor' | 5
'repo' | 'github.com/nicolasestrem/wreck—blast' | 4
'ref' | '#10' | 4
'repo' | 'github.com/nicolasestrem/JellyWrist' | 4
'document' | 'app-ads.txt' | 4
'file' | '[REDACTED local path]' | 4
'file' | '[REDACTED local path]' | 4
'ref' | '#5' | 4
```

**Event Viewer** (`Get-WinEvent`, Application 1000/1001/1002 and System 41/42/107/1074/6005/6006/6008,
window −15 min to +90 min around the seven F2 timestamps, UTC; unrelated third-party faults and
empty-message Application 1001/1002 shutdown entries omitted):

```text
=== 2026-11-23T07:16:00Z
  2026-11-23T07:16:56Z System 1074 StartMenuExperienceHost.exe initiated the power off of computer [HOST] on behalf of user [USER]: Other (Unplanned) / Shutdown Type: power off
  2026-11-23T07:17:04Z System 6006 The Event log service was stopped.
  2026-11-23T07:32:04Z System 6005 The Event log service was started.
=== 2026-11-23T12:11:00Z
  2026-11-23T12:11:24Z System 1074 StartMenuExperienceHost.exe initiated the power off of computer [HOST] on behalf of user [USER]: Other (Unplanned) / Shutdown Type: power off
  2026-11-23T12:11:29Z System 6006 The Event log service was stopped.
  2026-11-23T12:12:28Z System 6005 The Event log service was started.
  2026-11-23T12:12:53Z Application 1000 Faulting application name: screensearch.exe, version: 0.4.5.0 / Faulting module name: screensearch.exe, version: 0.4.5.0 / Exception code: 0xc0000409
  2026-11-23T12:12:56Z Application 1001 Fault bucket 1454333160940338375, type 5 / Event Name: BEX64
=== 2026-11-29T12:18:00Z
  2026-11-29T12:50:50Z System 1074 StartMenuExperienceHost.exe initiated the power off of computer [HOST] on behalf of user [USER]: Other (Unplanned) / Shutdown Type: power off
  2026-11-29T12:51:07Z System 6006 The Event log service was stopped.
=== 2026-11-30T06:50:00Z
  2026-11-30T06:43:24Z System 6005 The Event log service was started.
  2026-11-30T06:56:55Z System 1074 StartMenuExperienceHost.exe initiated the power off of computer [HOST] on behalf of user [USER]: Other (Unplanned) / Shutdown Type: power off
  2026-11-30T06:57:02Z System 6006 The Event log service was stopped.
=== 2026-12-03T10:09:00Z
  2026-12-03T10:09:39Z System 1074 StartMenuExperienceHost.exe initiated the restart of computer [HOST] on behalf of user [USER]: Other (Unplanned) / Shutdown Type: restart
  2026-12-03T10:09:50Z System 6006 The Event log service was stopped.
  2026-12-03T10:10:19Z System 6005 The Event log service was started.
=== 2026-12-04T10:03:00Z
  2026-12-04T10:03:53Z System 1074 StartMenuExperienceHost.exe initiated the restart of computer [HOST] on behalf of user [USER]: Other (Unplanned) / Shutdown Type: restart
  2026-12-04T10:03:58Z System 6006 The Event log service was stopped.
  2026-12-04T10:04:37Z System 6005 The Event log service was started.
=== 2026-12-05T04:35:00Z
  2026-12-05T04:36:22Z System 1074 StartMenuExperienceHost.exe initiated the power off of computer [HOST] on behalf of user [USER]: Other (Unplanned) / Shutdown Type: power off
  2026-12-05T04:36:28Z System 6006 The Event log service was stopped.
```

**What this settles.**

- **F2 (unclean ends) is mostly Windows shutdown, not crashes.** All seven log ends coincide with a
  user-initiated power off or restart (System 1074) and no System 41/6008 (unexpected shutdown)
  appears. The app does not run `graceful_shutdown` when Windows ends the session, so the log
  just stops. The single real app crash is `screensearch.exe` 0.4.5 failing with `0xc0000409`
  about 25 s after the system came back up on 11-23 at 12:12 UTC: the known launch panic (`06` #150, fixed in the 0.4.6 tree).
  U1's run marker therefore has to distinguish "the system restarted since" from "same boot".
- **F5 (Telegram) is configuration, not a defect.** `memory.telegram.enabled = false`; all five
  deliveries carry the spec'd skip reason. Weekly synthesis is disabled too.
- **F3/F4 confirmed.** Two PARTIAL runs (189/180 and 199/162 frames sampled/summarized), two FAILED
  runs whose stored message is the generic one (the underlying cause was discarded, which U0 logs
  from now on), and one NO_DATA. `reports.daily_top_k` is 398.
- **F10 confirmed.** 44 sessions, 0 with a summary.
- **F11's hub is not a domain.** The most-shared entities are a background-process `file` path
  (31 of 44 sessions) and generic `ref` tokens (`UTF-8` 22, `SHA-256` 12, `#1` 9, `GMT-5` 6),
  plus extraction noise (`C:/Program` as a repo, `GPT-62`). This feeds the U9 proposal in `06`.
- **Jobs.** Nothing pending or failed: 7 dead `vision_tag` jobs (latest error: a WebP that does not
  decode, "Invalid lossless signature"), and about 127,000 `done` rows that nothing prunes (F15).
- **Not run.** The llama-server leak sampling (§4) needs a 1000-frame vision batch on the
  installed build and was not run. The capture-recovery manual checks (monitor unplug, RDP and so
  on) belong to U4 and were not run.

### 2026-12-06 — Reliability arc, U0: silent-failure observability patch, Windows verification

**Scope.** Branch `fix/silent-failure-observability` from `main` `1335a5a`;
`git am docs/kickoffs/0001-silent-failure-observability.patch` applied cleanly as `921180b`. The patch was
prepared on Linux (kernel and store only) and had never been built or run on Windows. It is applied
unchanged, by maintainer decision (2026-12-06); its one behaviour change (one insight pass per idle
episode) is `06` #154.

**Toolchain note.** This machine had no Rust toolchain. With maintainer approval, rustup 1.29.3 was
installed (`winget install Rustlang.Rustup`); `rust-toolchain.toml` then installed `1.95.0` with
`cargo 1.95.0 (f2d3ce0bd 2026-03-21)`, `clippy 0.1.95 (59807616e1 2026-04-14)`,
`rustfmt 1.9.0-stable (59807616e1 2026-04-14)`. The root `npm ci` (Tauri CLI) was also needed for
`npm run dev`; the `CLAUDE.md` sequence only installs `ui/`.

**Full verify sequence (raw step markers from the run log, HEAD `921180b`):**

```text
$ npm ci                      [exit 0]
$ npm run lint                [exit 0]
$ npm run build               [exit 0]
$ node scripts/check-quinn-security.mjs   [exit 0]
$ node scripts/stage-mcp.mjs  [exit 0]
$ cargo fmt --all -- --check  [exit 0]
$ cargo clippy --locked --workspace --all-targets -- -D warnings   [exit 0]
$ cargo build --locked --workspace   [exit 0]
$ cargo test --locked --workspace    [exit 0]
$ git diff --exit-code -- ui/src/bindings   [exit 0]
$ cargo run --locked -p doctor       [exit 0]
ALL STEPS PASSED
```

Workspace test aggregate, summed over the 89 `test result:` lines: 1669 passed, 0 failed, 17 ignored.
The patch's new tests, verbatim:

```text
test graph_cluster::tests::cluster_pass_message_carries_its_own_marker_and_every_count_as_name_value ... ok
test graph_cluster::tests::progress_reports_counts_once_and_again_only_when_they_differ ... ok
test graph_cluster::tests::a_pass_over_unchanged_counts_is_demoted_to_debug_until_the_counts_move ... ok
test insights::tests::insights_failed_enqueue_precondition_does_not_spend_the_idle_episode ... ok
test insights::tests::insights_idle_episode_ends_even_while_the_throttle_pauses_the_producer ... ok
test insights::tests::insights_scheduler_enqueues_one_pass_per_idle_episode ... ok
test worker_pool::tests::retry_exhaustion_prediction_matches_the_queue_dead_letter_rule ... ok
test level_change_line_carries_the_sample_and_omits_unmonitored_arms ... ok
```

Doctor (informational): `[ OK ] WebView2 Evergreen Runtime v158.0.4370.61`,
`[ OK ] Vulkan vulkan-1.dll loadable`, `[WARN] llama-server not on PATH` (expected; the sidecar is
downloaded per profile).

**Flakiness check.** The new capture tests use a thread-local subscriber, a pattern that flaked before
(`05` 2026-11-21). `cargo test --locked -p kernel` was run five more times: every run printed the same
eight `test result: ok.` lines (9, 6, 4, 32, 3, 235, 18, 17 passed; 0 failed in each), so there were
no flakes in 5 of 5.

**Live smoke, isolated profile** (`docs/DEV_STATE_OVERRIDE.md` overlay `app.screensearchv2c.devlaunch`,
`advanced.toml` with `embed_text = false`, `vision_idle_enabled = false`; the installed profile was not
opened). `npm run dev -- --config …` reached `capture started` 50 s after launch and ran another 150 s;
only the launched process tree was stopped. Raw log:

```text
2026-12-06T11:31:27.316593Z  INFO screensearch_lib: store opened db=…\app.screensearchv2c.devlaunch\screensearch.db schema_version=15
2026-12-06T11:31:27.331255Z  INFO kernel: sessions scheduler started
2026-12-06T11:31:27.331429Z  INFO kernel: graph scheduler started
2026-12-06T11:31:27.335021Z  INFO kernel: insight scheduler started
2026-12-06T11:31:27.759744Z  INFO kernel: capture started
2026-12-06T11:31:30.942392Z  INFO kernel: vision scheduler started
2026-12-06T11:31:59.246657Z  INFO kernel::graph_cluster: graph cluster pass complete entities=0 entity_aliases=0 session_entities=0 threads=0 thread_sessions=0
2026-12-06T11:32:27.395315Z  INFO kernel::insights: insight generation pass complete inserted=0
```

The cluster line appeared once at INFO and, with unchanged counts, did not repeat at INFO over the
following passes, as designed. The empty profile had no throttle level change, report run or job
failure, so the WARN/ERROR paths are covered by the unit tests above, not by this run.

**Privacy review of the new fields.** `report_service.rs` now logs `error = %e` at WARN and
`worker_pool.rs` logs retries at WARN. The sidecar error strings come from
`crates/inference/src/client.rs:171-201`: a fixed context string plus llama-server's own HTTP error
body capped at 2048 bytes; the prompt and frame text are never part of an error. The same strings
already persist to `jobs.last_error`. One limitation noted for review: `%e` on an `anyhow::Error`
prints only the outermost context, so a nested root cause (for example the timeout under "vision
completion") can still be hidden; `{e:#}` would print the chain. Not changed here, so the patch stays
as reviewed.

**Review follow-up (2026-12-06, PR #184 bot reviews), commit `09b4435`.**
- **Stale insights after an idle catch-up (Codex P2, applied).** The per-episode guard could spend
  the episode while graph backfill, extraction, clustering, normalization or the session-vector
  backlog was still catching up. `tick` now records whether that upstream work was busy at the
  pass (`graph_backfill_status`: frames left or `graph_*` jobs pending or running;
  `session_embed_pending` > 0) and re-arms the episode once upstream reads quiet on 2 consecutive
  ticks (`UPSTREAM_QUIET_TICKS`; 2 × 30 s spans the graph scheduler's tick, so the gap before it
  queues `graph_cluster` is not mistaken for drained). A pass taken with upstream quiet still
  spends the episode. `06` #154 records the refinement. New test
  `insights_refresh_once_after_upstream_catch_up_drains_in_the_idle_episode`; failing-first with
  the re-arm disabled:
  ```text
  test insights::tests::insights_refresh_once_after_upstream_catch_up_drains_in_the_idle_episode ... FAILED
  assertion `left == right` failed: a drained catch-up refreshes once
  test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 235 filtered out; finished in 0.01s
  test insights::tests::insights_refresh_once_after_upstream_catch_up_drains_in_the_idle_episode ... ok
  test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 235 filtered out; finished in 0.01s
  ```
- **`%e` hides nested causes (applied where it applies).** `report_service.rs` now logs
  `{e:#}` (the whole `anyhow` chain, e.g. the transport cause behind "sidecar chat request
  failed"). The chain was checked: `crates/inference` contexts are fixed strings, and
  `format_http_error` already put the sidecar's (capped) error body in the outer message, so no
  prompt or report text is added. In `worker_pool.rs` the `error` field is the `Outcome`'s
  `String`, already formatted by each producer, so `{e:#}` does not apply there.
- **Nit (applied):** the `attempt` log field uses `saturating_add(1)`, like `retry_exhausts_attempts`.
- Full gate (tests 1670 passed, 0 failed, 17 ignored in total):
  ```text
  HEAD 09b4435 on fix/silent-failure-observability
  $ npm ci
  [exit 0]
  $ npm run lint
  [exit 0]
  $ npm run build
  [exit 0]
  $ node scripts/check-quinn-security.mjs
  [exit 0]
  $ node scripts/stage-mcp.mjs
  [exit 0]
  $ cargo fmt --all -- --check
  [exit 0]
  $ cargo clippy --locked --workspace --all-targets -- -D warnings
  [exit 0]
  $ cargo build --locked --workspace
  [exit 0]
  $ cargo test --locked --workspace
  [exit 0]
  $ git diff --exit-code -- ui/src/bindings
  [exit 0]
  $ cargo run --locked -p doctor
  [exit 0]
  ALL STEPS PASSED
  ```
  **Not verified live:** the re-armed pass needs an idle machine (≥ 5 min) while a graph or
  session-vector catch-up drains; covered by the unit test only.

### 2026-12-06 — Reliability arc, U1: crash tracing (panic hook, unclean-exit marker, log retention)

**Scope.** Branch `fix/crash-trace` from `main` `1335a5a`, commit `bcef0b6`. The maintainer approved U1
on 2026-12-06 although `03` was silent on all five pieces; the normative text is added in the same commit
(`03 §9` "Crash tracing", `03 §6` item 4 "Diagnostics", `06` #155). New module
`src-tauri/src/crash_trace.rs`; wiring in `lib.rs` (`init_tracing`, setup, run loop, `mark_clean_exit`)
and `update.rs`; `crates/inference` `process.rs` (`exit_code`, `format_exit_code`, `previous_log_path`,
previous-log move) and `supervisor.rs` (exit code on startup death, crash recovery and kill).

**Design notes.**
- The step 1 Event Viewer evidence showed the unexplained log ends were Windows power-offs. So the
  marker records the boot time (`now − GetTickCount64`) and the startup warning says
  `system restarted since` or `same boot`.
- `graceful_shutdown` does not finalise the exit, because the update path keeps running when the install
  fails. Each exit path calls `mark_clean_exit` (quit: then drains the log writer; update: re-arms the
  marker if the install fails).
- The file writer is non-blocking, so the panic hook also appends to `logs/panic.log` synchronously.
  It drains the writer only for a main-thread panic, because elsewhere the process keeps running.
- The first full run failed one guard test, `rebuild::settings::every_kv_key_constant_in_the_code_is_classified`:
  it treats every dotted `&str` constant as a possible settings key. `panic.log` and `run.marker` are
  file names, so they joined `NOT_KV_KEYS` beside `advanced.toml` and `screensearch.db`.

**Full verify sequence (raw step markers, tree = `bcef0b6`):**

```text
$ npm ci	[exit 0]
$ npm run lint	[exit 0]
$ npm run build	[exit 0]
$ node scripts/check-quinn-security.mjs	[exit 0]
$ node scripts/stage-mcp.mjs	[exit 0]
$ cargo fmt --all -- --check	[exit 0]
$ cargo clippy --locked --workspace --all-targets -- -D warnings	[exit 0]
$ cargo build --locked --workspace	[exit 0]
$ cargo test --locked --workspace	[exit 0]
$ git diff --exit-code -- ui/src/bindings	[exit 0]
$ cargo run --locked -p doctor	[exit 0]
ALL STEPS PASSED
```

Aggregate over 89 `test result:` lines: 1673 passed, 0 failed, 17 ignored. New and touched tests:

```text
test crash_trace::tests::no_marker_is_a_clean_previous_run ... ok
test crash_trace::tests::marker_round_trips ... ok
test crash_trace::tests::same_boot_marker_within_tolerance_is_same_boot ... ok
test crash_trace::tests::marker_from_an_earlier_boot_is_a_system_restart ... ok
test crash_trace::tests::malformed_marker_is_unreadable_not_clean ... ok
test crash_trace::tests::mark_then_clear_leaves_no_marker_and_the_next_start_is_clean ... ok
test crash_trace::tests::a_start_without_a_clear_is_reported_by_the_next_start ... ok
test crash_trace::tests::panic_record_carries_location_payload_and_backtrace ... ok
test crash_trace::tests::append_bounded_appends_then_truncates_past_the_cap ... ok
test crash_trace::tests::appender_prunes_to_the_retention_count ... ok
test process::tests::respawn_keeps_the_previous_log_and_reports_exit_codes ... ok
test process::tests::exit_codes_format_as_hex_and_decimal ... ok
test settings::tests::every_kv_key_constant_in_the_code_is_classified ... ok
```

`cargo test -p inference --test no_orphan`: `test killing_parent_terminates_job_bound_child ... ok`.

**Live proof, isolated profile** (`app.screensearchv2c.devlaunch`, `npm run dev -- --config …`; only the
launched processes were stopped; the installed profile was not touched).

1. Launch, then `taskkill /F` of the app process only. The marker survived the kill:
   `pid=20172 version=0.4.6 started_ms=1796557626179 boot_ms=1796461499070`.
2. Relaunch. Raw line:
   `2026-12-06T11:47:32.177283Z  WARN screensearch_lib::crash_trace: previous run ended uncleanly: the process ended without a clean exit (crash, panic or forced kill) previous_pid=20172 previous_version=0.4.6 previous_started_at=2026-12-06T11:47:06Z cause="same boot"`.
   Then a clean quit by WM_CLOSE (`taskkill /PID` without `/F`, with `app.close_to_tray = false` set in
   the isolated DB) ran the graceful path: `11:47:36.938487Z INFO kernel: capture stopped` …
   `11:47:36.939512Z INFO screensearch_lib: graceful shutdown complete`. `run.marker` was gone afterwards.
3. Relaunch with `SCREENSEARCH_DEBUG_PANIC_AFTER_SECS=20` (debug builds only). No `uncleanly` line on
   this start. Raw lines:
   `2026-12-06T11:48:08.821912Z ERROR screensearch_lib::crash_trace: panic thread=debug-panic location=src-tauri\src\crash_trace.rs:332:13 payload=debug panic requested by SCREENSEARCH_DEBUG_PANIC_AFTER_SECS backtrace=   0: std::backtrace_rs::backtrace::win64::trace …`
   and `logs/panic.log`:
   ```text
   2026-12-06T11:48:08.821Z PANIC thread=debug-panic location=src-tauri\src\crash_trace.rs:332:13 version=0.4.6
   payload: debug panic requested by SCREENSEARCH_DEBUG_PANIC_AFTER_SECS
   backtrace:
      0: std::backtrace_rs::backtrace::win64::trace
   …
      4: screensearch_lib::crash_trace::install_panic_hook::closure$0
                at .\src\crash_trace.rs:95
   ```
   The app was still running after the off-main-thread panic (`screensearch.exe 29488 … 430,624 K`),
   then quit cleanly; `run.marker` was gone. `logs/` held `panic.log` and `screensearch.log.2026-12-06`.

**Not verified live.** The isolated profile has no model, so `llama-server` never spawned. The
previous-log move and the exit codes are verified by the process test above, which spawns real Windows
children through the same `spawn_suspended` path (exit 7 and 0, `llama-server.prev.log` holding the first
child's output). A real sidecar crash with its exit code has not been observed. The 14-file retention is
verified by the unit test, not by a 15-day run. A release build was not launched, so the stripped-symbol
backtrace (`06` #156) has not been seen.

**Review follow-up (2026-12-06, PR #185 bot reviews), commit `fa31b58`.**
- **Updater install skipped the log flush (applied).** Confirmed in the pinned plugin source
  (`tauri-plugin-updater-2.10.1/src/updater.rs`, Windows `install_inner`): it runs
  `on_before_exit`, launches the installer with `ShellExecuteW`, then calls
  `std::process::exit(0)`, so neither `RunEvent` arm runs. The plugin's default hook is
  `app_handle.cleanup_before_exit()` (`src/lib.rs`, `updater_builder`). `update.rs` now builds the
  updater with a hook that calls `cleanup_before_exit()` and then `crash_trace::flush_logs()`. A
  failed install (extraction error) returns before the hook, so file logging stays alive and the
  marker is re-armed as before. `03 §9` "Flush" says so.
- **`ExitRequested` and `prevent_exit` (documented).** Nothing calls `prevent_exit`; a comment on
  the arm says a future `prevent_exit` must skip it.
- **Cause label is a hint (documented).** `03 §9` now says boot time is wall clock minus
  `GetTickCount64`, so hibernation, Fast Startup and large clock corrections can mislabel
  `system restarted since` / `same boot`; pid, version and start time are logged either way.
- **`rearm_run_marker`** now discards the returned `PreviousRun` with an explicit `let _ =` and a
  comment.
- **`stop_child` exit code read (no change).** `kill_and_confirm` polls `pid_alive` until the
  process is gone (bounded by `PROCESS_EXIT_WAIT`) and reads `exit_code()` only in the
  not-alive branch, so the read follows the exit. The crash-recovery `warn` reads before the kill
  by design, as its comment says.
- Full gate (tests 1673 passed, 0 failed, 17 ignored in total):
  ```text
  HEAD fa31b58 on fix/crash-trace
  $ npm ci
  [exit 0]
  $ npm run lint
  [exit 0]
  $ npm run build
  [exit 0]
  $ node scripts/check-quinn-security.mjs
  [exit 0]
  $ node scripts/stage-mcp.mjs
  [exit 0]
  $ cargo fmt --all -- --check
  [exit 0]
  $ cargo clippy --locked --workspace --all-targets -- -D warnings
  [exit 0]
  $ cargo build --locked --workspace
  [exit 0]
  $ cargo test --locked --workspace
  [exit 0]
  $ git diff --exit-code -- ui/src/bindings
  [exit 0]
  $ cargo run --locked -p doctor
  [exit 0]
  ALL STEPS PASSED
  ```
  **Not verified live:** the install-path flush needs a signed newer release to install; it rests
  on the plugin source cited above.

### 2026-12-06 — Reliability arc, U2: shutdown-interrupted report runs requeue; memory pipeline logging (no auto-retry)

**Scope.** Branch `fix/memory-pipeline-visibility` from `main` `1335a5a`, commit `9b909ac`. U2's
non-SPEC half only; automatic retry is a SPEC proposal (`06` #157, merged as a
proposal in #186).

**Spec basis, no amendment.** `03 §8c` already says shutdown "preserves recoverable durable
state" and "Restart changes interrupted running generation to queued, preserving
identity/config/window". FAILED is for execution errors. The code broke this. Shutdown sets
`cancel`, `reports.rs` turns the cancel into an error, and `report_service` maps every error to
`GENERATION_FAILED`. `process_run` then persisted finished/FAILED, wrote Skipped vault, index and
Telegram receipts, and `record_failed_weeks` would add a scheduled weekly run to the permanent
missed weeks.

**Change.**
- `settle_failed_generation` (pure, beside `settle_generation_failure`) returns a run interrupted
  by shutdown to queued/null with no error and no result. `process_run` stops before
  `write_files` and `deliver_telegram` for it. Only `stop()` sets `cancel`, and the worker resets
  it before each claim.
- New tracing, with fields limited to IDs, enums, counts and product-authored codes and messages:
  - the finished line gains `kind` and `error_message`;
  - INFO when a run is requeued on shutdown, and when the worker starts and stops;
  - ERROR when startup recovery fails;
  - `reason` on every skipped Telegram, vault and index receipt;
  - WARN when a worker pass error first appears or changes, INFO once when it clears.
- U0's kernel logs are not repeated.

**Two shutdown paths, both observed live.** `reports.rs` checks `cancel` only between model
passes, and `stop()` waits 5 s before aborting the worker. A quit in the last 5 s of a pass takes
the cooperative path this change fixes. A quit earlier in a pass is aborted: the run stays
`running` and startup recovery requeues it. That path was already correct and is unchanged.

**Tests** (failing-first: with the shutdown flag ignored, all three fail; restored, all pass):

```text
test memory::tests::shutdown_interrupted_generation_is_requeued_not_failed ... FAILED
test memory::tests::requeued_run_is_claimable_again_and_has_no_receipts ... FAILED
test memory::weekly::tests::weekly_run_interrupted_by_shutdown_is_not_a_missed_week ... FAILED
test result: FAILED. 88 passed; 3 failed; 0 ignored; 0 measured; 89 filtered out; finished in 0.17s
```

```text
test memory::tests::requeued_run_is_claimable_again_and_has_no_receipts ... ok
test memory::tests::shutdown_interrupted_generation_is_requeued_not_failed ... ok
test memory::weekly::tests::weekly_run_interrupted_by_shutdown_is_not_a_missed_week ... ok
test result: ok. 91 passed; 0 failed; 0 ignored; 0 measured; 89 filtered out; finished in 0.18s
```

**Full verify sequence (raw step markers, HEAD `9b909ac`):**

```text
$ npm ci	[exit 0]
$ npm run lint	[exit 0]
$ npm run build	[exit 0]
$ node scripts/check-quinn-security.mjs	[exit 0]
$ node scripts/stage-mcp.mjs	[exit 0]
$ cargo fmt --all -- --check	[exit 0]
$ cargo clippy --locked --workspace --all-targets -- -D warnings	[exit 0]
$ cargo build --locked --workspace	[exit 0]
$ cargo test --locked --workspace	[exit 0]
$ git diff --exit-code -- ui/src/bindings	[exit 0]
$ cargo run --locked -p doctor	[exit 0]
ALL STEPS PASSED
```

Aggregate over 89 `test result:` lines: 1664 passed, 0 failed, 17 ignored (main 1661 + 3 new).

**Live proof, isolated profile `app.screensearchv2c.devlaunchu2`:**
- Setup:
  - `ssv2c-evalfixture gen --start 2026-11-30 --weeks 1 --frames-per-week 1500 --no-embeddings`
    (1,500 frames, 43 sessions, digest `6862976e…`);
  - answer-model and `llama` sidecar directories junction-linked from the installed profile,
    read-only use;
  - daily schedule enabled for 00:30 Europe/Paris, activation backdated to 2026-12-03 00:00 local;
  - notes folder in the session scratchpad;
  - Telegram off, API off, close-to-tray off.
- Quits were sent with `taskkill /PID` (WM_CLOSE). Only the launched processes were stopped. The
  `llama-server` was confirmed to be the dev app's child (`ParentProcessId` = app pid).

1. Start: three daily runs were enqueued and the first was claimed (`7cb76c54…`, `running`).
2. Quit at 11:54:26, mid-pass. The memory stop took the full 5 s (`capture stopped` 11:54:26.45 →
   `sessions scheduler stopped` 11:54:31.46). Aborted path: the row stayed `running`.
3. Relaunch at 11:55:03. Recovery requeued the run and it was claimed again; `updated_at` moved to
   11:55:03.869. Startup recovery has no log line of its own; the store returns `()`.
4. Quit 13 s after a pass started (WM_CLOSE 11:56:59.354Z), inside the cooperative window. Raw lines:
   ```text
   2026-12-06T11:56:59.453398Z  INFO kernel: capture stopped
   2026-12-06T11:57:03.315641Z  INFO screensearch_lib::memory: memory report run interrupted by shutdown; requeued for the next start run_id=7cb76c54-8ae8-4500-9c91-4c9bc3c8b26b kind=Daily
   2026-12-06T11:57:03.316159Z  INFO screensearch_lib::memory: memory report worker stopped
   2026-12-06T11:57:03.316516Z  INFO kernel: sessions scheduler stopped
   ```
   DB afterwards (`run_id | phase | outcome | error.code | error.message | window_start | updated_at`):
   ```text
   7cb76c54-8ae8-4500-9c91-4c9bc3c8b26b | queued | None | None | None | 1796252400000 | 1796558223314
   e39dd1fc-0868-49ef-97e3-11b167195b88 | queued | None | None | None | 1796338800000 | 1796558044603
   b9771fda-3bfa-4d2e-8ea0-5a0d21c3b279 | queued | None | None | None | 1796425200000 | 1796558044606
   deliveries: []
   ```
   The worker joined within the 5 s budget (3.9 s) instead of being aborted.
5. Relaunch: all three runs completed and the requeued run wrote its note.
   ```text
   2026-12-06T11:58:10.927009Z  INFO screensearch_lib::memory: memory report generation finished run_id=7cb76c54-8ae8-4500-9c91-4c9bc3c8b26b kind=Daily outcome=Some(Partial) frames_summarized=40
   2026-12-06T11:58:10.937916Z  INFO screensearch_lib::memory: memory delivery transitioned run_id=7cb76c54-8ae8-4500-9c91-4c9bc3c8b26b destination=Vault state=Succeeded
   2026-12-06T11:58:10.947561Z  INFO screensearch_lib::memory: memory delivery transitioned run_id=7cb76c54-8ae8-4500-9c91-4c9bc3c8b26b destination=Index state=Succeeded
   2026-12-06T11:58:10.948434Z  INFO screensearch_lib::memory: memory delivery skipped run_id=7cb76c54-8ae8-4500-9c91-4c9bc3c8b26b destination="telegram" state="skipped" outcome=Some(Partial) reason="Telegram was disabled for this report."
   ```
   ```text
   7cb76c54-8ae8-4500-9c91-4c9bc3c8b26b | finished | PARTIAL | None | None | 1796252400000 | 1796558290925
   e39dd1fc-0868-49ef-97e3-11b167195b88 | finished | PARTIAL | None | None | 1796338800000 | 1796558352624
   b9771fda-3bfa-4d2e-8ea0-5a0d21c3b279 | finished | NO_DATA | None | None | 1796425200000 | 1796558352649
   ```
   Notes written: `ScreenSearch/Daily/2026-12-03.md`, `2026-12-04.md`, `2026-12-05.md`, `Index.md`.
   2026-12-05 is NO_DATA because the fixture ends on 2026-12-04. Both real days are PARTIAL with
   40 frames summarized: that is U5 (`06` #160), not this change.

**Not verified live:** the weekly path (unit test only); the WARN for a failing pass and the
recovery-failure ERROR (no failure occurred); the requeue fix against a real production shutdown.

**Review follow-up (2026-12-06, PR #187 bot reviews).**
- **Race between `stop()` and a claim (applied).** `stop()` sets `stopping`, then `cancel`; the
  worker checks `stopping`, claims, then reset `cancel` to false. A `stop()` landing between the
  check and the reset erased the cancel, so a genuine failure in that window settled FAILED.
  `process_run` now reads `shutdown_requested` (`cancel || stopping`; `stopping` is never cleared
  while the worker runs), and the per-claim reset (`arm_cancel_for_claim`) re-asserts `cancel`
  when a shutdown already began, so generation still stops cooperatively.
- **Benign misclassification (documented).** A genuine failure that coincides with a quit is
  requeued on purpose; the next start retries and settles BLOCKED/FAILED then. Comment in
  `process_run`.
- **Test gap (closed).** `shutdown_that_races_a_claim_still_reads_as_interrupted` covers the flag
  read `process_run` uses. Failing-first: with the old reads (cancel only, plain reset) it fails;
  restored, it passes:
  ```text
  test memory::tests::shutdown_that_races_a_claim_still_reads_as_interrupted ... FAILED
  test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 180 filtered out; finished in 0.00s
  test memory::tests::shutdown_that_races_a_claim_still_reads_as_interrupted ... ok
  test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 180 filtered out; finished in 0.00s
  ```
- Full gate (tests 1665 passed, 0 failed, 17 ignored in total):
  ```text
  HEAD 55d167f on fix/memory-pipeline-visibility (+ this change, uncommitted at run time)
  $ npm ci
  [exit 0]
  $ npm run lint
  [exit 0]
  $ npm run build
  [exit 0]
  $ node scripts/check-quinn-security.mjs
  [exit 0]
  $ node scripts/stage-mcp.mjs
  [exit 0]
  $ cargo fmt --all -- --check
  [exit 0]
  $ cargo clippy --locked --workspace --all-targets -- -D warnings
  [exit 0]
  $ cargo build --locked --workspace
  [exit 0]
  $ cargo test --locked --workspace
  [exit 0]
  $ git diff --exit-code -- ui/src/bindings
  [exit 0]
  $ cargo run --locked -p doctor
  [exit 0]
  ALL STEPS PASSED
  ```
  Not re-run live: the change only widens the interrupt condition; the two shutdown paths were
  observed live above.

### 2026-12-07 — Reliability arc part 2 (`docs/kickoffs/RELIABILITY-2026-12-PART2.md`)

**Scope.** Branch `feat/reliability-arc-2`, cut from `main` `1ded12e` (the plan named `c2bb057`;
the branch was cut after #188 merged), draft PR #189. Rows `06` #154–#168 were approved on
2026-12-06 with every recommended option ("all approved"); the maintainer ruled on the open STOP
items on 2026-12-07 (twelve rulings, all recommended options, named per unit below). The units
were built on parallel worktree branches cut from `a4f113b` (U11 from the integration head
`f5eeca5`) and merged into the arc branch by the coordinator; ruling follow-ups were cut from the
integration head of the day. `schema_version` stays 15: no DDL, no new index, no pragma that
rewrites the file (`PRAGMA query_only` on the reader is per connection). Every new persisted state
is a KV row (`graph.rules_version`, `graph.rebuild_target_frame_id`, `uia.breaker_state`) or a
field inside an existing JSON payload (`report_runs.payload.auto_retry`).

**Merge fixes (coordinator).** `87683c6` drops an `AtomicU64` import the U3/U6 merge left unused;
`87c6bb1` adds `SessionSummarize` to `JobKind::ALL` (the U3 health job registry, merge of U3 and
U8); `f5eeca5` adds `auto_retry: None` to the `ReportRun` fixtures U3 introduced (merge of U3 and
U2-retry); `b3761b1` classifies `uia.breaker_state` as deliberately dropped by `crates/rebuild`
(merge of U10; the rebuild tool's `every_kv_key_constant_in_the_code_is_classified` test had failed
on the merged tree); `5dbbf24` passes the running window as `handle_installed`'s second argument
in the low-disk guard test (merge of U11 and the U3 ruling); `304a1ab` classifies
`graph.rules_version` and `graph.rebuild_target_frame_id` as deliberately dropped by
`crates/rebuild` (merge of U9.c).

**Final gate.** The gate script (the CI sequence) on `feat/reliability-arc-2` `5d7f71a` (the final code; only these
record files change after it), every step in the CI order:
```
$ npm ci [exit 0]  $ npm run lint [exit 0]  $ npm run build [exit 0]
$ node scripts/check-quinn-security.mjs [exit 0]  $ node scripts/stage-mcp.mjs [exit 0]
$ cargo fmt --all -- --check [exit 0]
$ cargo clippy --locked --workspace --all-targets -- -D warnings [exit 0]
$ cargo build --locked --workspace [exit 0]  $ cargo test --locked --workspace [exit 0]
$ git diff --exit-code -- ui/src/bindings [exit 0]  $ cargo run --locked -p doctor [exit 0]
ALL STEPS PASSED
```
Summed `test result:` lines: 1918 passed, 0 failed, 18 ignored (baseline 1686 / 0 / 17).

#### Task 0 — baseline and approval record

- Full gate on `main` `1ded12e`: `1686 passed, 0 failed, 17 ignored`, ALL STEPS PASSED.
- `a4f113b` records the approval in `06` (Status of #156–#166 and #168, #154, #167; section intro;
  A-block header; the three **confirm** defaults under the table) and adds the `03 §7j.3` sentence
  for #154.
- #167 closed as intended (the `0.0.0.0:43210` bind is the maintainer's choice); no code or spec
  change.

#### U3 — capture heartbeat and an observed `/v1/health` (`06` #158; `dcecb1e`, ruling `e84350e`)

**What changed.**
- `traits::health`: closed `CaptureSkipReason` (9 members: `locked, own_window, excluded_app,
  unchanged, no_frame, capture_error, process_error, ocr_timeout, low_disk`) and
  `CaptureHealthState` (`off|starting|running|recovering|error`); serde-only DTOs (no ts-rs, no
  binding change); the cycle seam `CaptureCycleObserver` (`on_cycle`, `on_topology_change`); the
  `DiskProbe` trait; `JobKind::ALL` / `registry_index()`.
- `SqliteStore::health_store_read`: one connection call (open-state counts per kind, newest report
  run, `db_bytes = page_count × page_size`).
- Kernel `CaptureHealthTracker` (memory only): a 60 s heartbeat that rolls the counter window,
  refreshes the snapshot (each refresh bounded by 30 s, never stacked, a failure keeps the previous
  snapshot) and logs one `capture heartbeat` INFO line while capture intent is on.
- Every capture skip path reports. `/v1/health` serves the observed document from the snapshot
  (never a live store query); `disk_probe::Win32DiskProbe` uses `GetDiskFreeSpaceExW`.

**Readings.**
- **Trap 5 (heartbeat tick lifetime).** The tick runs for the kernel's whole life once started,
  capture on or off: it always rolls the window and refreshes the snapshot. Only the INFO line
  needs capture intent (test `snapshot_refreshes_while_capture_is_off`).
- **Trap 4 (the 60 s `running` rule), ruled 2026-12-07.** The literal rule read `error` on a healthy
  machine for any `capture.interval_ms` or event fallback above 60 s (both legal). Ruling:
  `running` = a cycle within `max(60 s, 2 × effective capture interval)`; the effective interval is
  `capture.event_fallback_interval_ms` in event mode (the fallback bounds the gap there) and
  `capture.interval_ms` in timer mode. Pure `kernel::running_window_ms(&CaptureConfig)`; the
  constant is renamed `RUNNING_WINDOW_FLOOR_MS`. `03 §7f.6` and `docs/API.md` carry the wording.
- Gate-skipped cycles (lock, own window, excluded app) count as "the source answered a cycle";
  otherwise every screen lock would read `error`.
- `window_secs` uses a monotonic clock. `db_bytes` is the logical size and excludes the WAL
  (documented in `docs/API.md`).
- **Deviation:** `MonitorCycleOutcome::OwnWindow` was added for the per-monitor skip (U4); it was
  not in the plan's interface list.

**Tests.** Task 1 run: every `test result:` line `ok`, 0 failed (traits, store, capture, kernel,
api, mcp, evalfixture, screensearch). Ruling: `a_long_capture_interval_widens_the_running_window`,
`health_state_is_running_across_the_longest_default_cycle_gap` (rewritten over both modes),
`state_rule_covers_every_member`.

**Live proof (coordinator, isolated profile, `c6aa2c7`).** `npm run dev` with an isolated
identifier and the API enabled on loopback in the isolated database only (fresh token, kept in
scratch); the installed app and its database were not touched. First `/v1/health` fetch, 9 s after
start (abridged):

```text
"capturing": true, "observed_at": 1796602086819, "snapshot_at": 1796602077439, "capture": {"state": "running", "last_frame_at": …, "last_cycle_at": …, "window": {"window_secs": 0, …9 skip reasons…}, "rebuilds_total": 0}, "queue": [one entry per kind…]
```

Heartbeat:

```text
2026-12-07T00:08:57.450016Z  INFO kernel::capture_health: capture heartbeat state="running" window_secs=60 grabbed=3 stored=3 locked=0 own_window=18 excluded_app=0 unchanged=15 no_frame=0 capture_error=0 process_error=0 ocr_timeout=0 low_disk=0 last_frame_age_secs=9
2026-12-07T00:09:57.462227Z  INFO kernel::capture_health: capture heartbeat state="running" window_secs=60 grabbed=0 stored=0 locked=0 own_window=20 excluded_app=0 unchanged=20 no_frame=0 capture_error=0 process_error=0 ocr_timeout=0 low_disk=0 last_frame_age_secs=69
```

The U1 unclean-run line also appeared as designed after each force-killed #156 release run in
the same profile:

```text
WARN screensearch_lib::crash_trace: previous run ended uncleanly: the process ended without a clean exit (crash, panic or forced kill) previous_pid=19572 previous_version=0.4.6 previous_started_at=2026-12-07T00:04:57Z cause="same boot"
```

#### U4 — capture supervisor (`06` #159; `c5cce5c`, rulings `55195fb`, `22c9f0d`, `1b2ab6b`)

**What changed.**
- `kernel::capture_supervisor`: rebuild on positive evidence — loop `SourceShutdown`, loop-task
  panic (slot cleared first), display-topology change (hidden top-level `WS_POPUP` window on a
  `display-topology` pump thread, `WM_DISPLAYCHANGE` debounced 2 s, plus
  `GraphicsCaptureItem.Closed`) and, by ruling, the stall trigger with a liveness probe.
- Backoff 2 s doubling to 300 s; readiness `error` / `recovering (attempt n)`; health
  `recovering`; one error toast and one recovery toast per episode; a user stop cancels at any
  point; `rebuilds_total` counted.
- An explicit monitor selection plus a changed display set halts with an error naming counts and
  indices only; re-selection restarts.
- Own-window skip is per monitor (`plan_cycle`): intersecting monitors report `own_window`; frames
  from the others carry null `app_hint`, `window_title`, `target_rect`, `foreground_hwnd`, so UIA
  falls back to OCR for them (`crates/uia/src/worker.rs` bails when `target_rect` is `None`).
- `capture_enabled` in observations is now controller intent (`03 §7f.6`); `Kernel::capture_intent()`
  added; the tray toggle reads intent so it can stop a recovering or halted capture.
- `03`: `§7f.2` append, new `§7k`, `§8` row, `§12` bullet; `UI_REFERENCE.md` (the "#91 stays out of
  scope" clause replaced).

**Readings.**
- **Trap 6 (stall on a healthy static screen), ruled 2026-12-07.** On WGC a static screen yields
  `no_frame` on every monitor while input is fresh, so the approved trigger 4 would have rebuilt a
  healthy source every 300 s. Ruling: wire trigger 4 with a frame-pool liveness probe. The decision
  lives in the source (only it owns the WGC worker and the lock/input reads): after the threshold,
  on a cycle that reads every captured monitor, each empty monitor runs the existing
  `grab_after_recreate` (about 0.5 s bounded wait), with the diff gate kept. **Answered** (any
  `Frame`/`Unchanged`) resets the clock, no rebuild, one INFO line, not counted. **Silent** (every
  monitor `no_frame`/`error`) requests a rebuild through `CaptureCycleObserver::on_stall`.
  New key `capture.stall_rebuild_secs` (default 300; `0` disables; otherwise clamp 60..=3600);
  `CaptureAdvanced.ts` regenerated. Pure logic moved to `traits::stall`.
- **Trap 7 (stall accounting).** A frame or `unchanged` on any monitor resets the timer. Gated
  cycles, cycles while locked or idle (input ≥ 60 s or unreadable), error-only cycles and an
  all-`no_frame` cycle with an `own_window` monitor neither count nor reset.
- **Episode rule for stalls.** `stall_rebuild_secs ≥ REBUILD_STABLE_AFTER`, so a stall starts a new
  episode only if the lost source delivered a frame since it was built
  (`delivered_since_install`); otherwise it is a failed attempt inside one episode (one toast).
- Backoff resets only after a source stayed up `REBUILD_STABLE_AFTER` (60 s); a source that answers
  once and dies keeps doubling (observed as a tight loop in the first version).
- A topology rebuild that works at once sends no toast. `Closed` is not debounced, so a resolution
  change that raises both signals may rebuild twice about 2 s apart (`07`).
- A replug that restores the selection is not auto-detected (A159: the user re-selects).
- **Deviation:** a failed first `start_capture` leaves intent off and returns the error, as before;
  only a successful start begins supervision.
- `03 §8` count sentence recounted by script: 26 UI, 53 `file-only`, 9 `deleted`, 88 total; now
  "52 of the 53 `file-only` rows" (`1b2ab6b`); U11's four keys make it 56 of 57 on the integrated
  tree.
- "Recovered" means the rebuilt source answered a cycle (A159), so a rebuilt source that answers
  `no_frame` and stalls again also sends "Capture recovered" (asserted in `22c9f0d`).

**Tests.** Task 2 run: all `ok`, 0 failed. Ruling run (`records`): `traits` 191 passed, capture 30
passed / 1 ignored, kernel lib 294 passed, kernel `supervisor` 12 passed, `settings` 35 passed,
screensearch lib 229 passed; clippy and fmt clean; bindings clean after the regenerated
`CaptureAdvanced.ts`. New: `traits::stall::tests` (7), kernel `tests/supervisor.rs` (12 after the
ruling), capture `topology::tests` (3), `own_window_skips_only_intersecting_monitors`,
`other_monitor_frames_have_null_labels`, `advanced_stall_rebuild_secs_clamps_and_zero_disables`.

#### Windows session end (`06` #168; `9934347`)

**What changed.** `src-tauri/src/session_end.rs`: a hidden `WS_EX_TOOLWINDOW` window on its own
`session-end` thread answers `WM_QUERYENDSESSION` yes; a confirmed `WM_ENDSESSION` (including
Restart Manager `ENDSESSION_CLOSEAPP`) runs the existing `graceful_shutdown` under
`SESSION_END_BUDGET_MS = 4000` inside the handler, clears the run marker only if it completed,
always flushes the log, then ends the process. A Telegram send in flight holds a shutdown block
reason ("Sending a report to Telegram"; no content). `03 §7d` "Session end" paragraph inserted.

**Readings.**
- tao already turns a true `WM_ENDSESSION` on the main window into `RunEvent::Exit` without posting
  `WM_QUIT`, so the two handlers do not race; the `RunEvent::Exit` arm is unchanged.
- The handler calls `process::exit(0)` itself: the Restart Manager does not end the process, and
  `AppHandle::exit` would re-enter the unbounded quit path and clear the marker after a timed-out
  shutdown (**trap 10**: the marker stays when the budget runs out).
- `ShutdownBlockReasonCreate/Destroy` are thread-affine, so the send guard posts
  `WM_APP_SEND_STATE` and the window thread makes the calls. The block reason was implemented, not
  skipped.
- **Budget not measured.** By static count `graceful_shutdown` can exceed 4 s in the worst case
  (memory worker stop up to 5 s, an open Ask SSE drain up to about 3 s, sidecar kill confirmation,
  run sequentially). The budget was not raised; the handler logs `elapsed_ms`.

**Tests.** screensearch lib 206 passed at `2f9a35f` (the session-end unit tests included); clippy
clean.

#### U5 — PARTIAL means real loss; report passes survive blanks (`06` #160; `f301568`, `2b00308`)

**What changed.**
- Planner and engine: a single-period window ignores `weekly_top_k`; thinning to the pass budget
  (`MAX_REPORT_PASSES` 64, floor 3 frames per period) is sampling, never truncation; planner and
  packer reserve the same prompt cost (`report_pass_reserve`); one retry per pass on blank text or a
  missed first token; a reduce pass never yields an empty node; a blank final pass is
  `GENERATION_FAILED` "no usable text", daily and weekly.
- `truncated` now means real loss only: the relevance path's search cap, the pass ceiling, a blank
  pass, unsummarized sampled frames and, for weekly, evidence no longer retained.
- New `file-only` keys `reports.reply_budget` (2048, 256..=8192; replaces `REPORT_REPLY_BUDGET`
  for daily, weekly, Recall and session recap), `reports.first_token_timeout_secs` (120, 10..=600),
  `reports.run_deadline_secs` (3600, 600..=21600); `ReportsAdvanced.ts` regenerated.
- `coverage_rule: 2` in the run's config snapshot and in note frontmatter; every OK and PARTIAL note
  states its sampled and summarized counts.
- Banner copy (**confirm** default): `**Partial coverage:** {causes}.` with causes from "{n} of {m}
  sampled frames could not be summarized", "the pass limit was reached", "a summary pass returned
  no text", "some recorded evidence is no longer retained", "some planned evidence could not be
  summarized".
- One `report pass streamed` (inference, counts only), one `report pass finished` (engine) and one
  `report generation pass summary` (run) line per pass/run.

**Reasoning measurement (Task 4 Step 1, coordinator).** llama.cpp build 12629, Quality answer
model (Qwen3-4B-Thinking), one report-shaped request per variant, 2048-token reply unless stated:

```text
switch                                   reasoning_pieces  content_pieces  finish   wall_s
none                                     2048              0               length   22.7
chat_template_kwargs.enable_thinking=false 2048            0               length   17.4
reasoning_effort=minimal                 2048              0               length   17.6
reasoning_budget=0                       2048              0               length   17.6
thinking_budget_tokens=0                 2048              0               length   17.8
none, max_tokens=4096                    4096              0               length   37.3
server --reasoning-budget 1024           1023              77–90           stop     9.4–9.6
server --reasoning off                   2028–4096         0–18            length   17.7–38.9
assistant prefill "</think>"             0                 360–435         stop     3.7–4.6   (think tag leaks into content)
assistant prefill "<think></think>"      0                 470–2048        stop/length 6.5–20.1 (empty block: model keeps reasoning in content)
assistant prefill closed, non-empty think block  0         65–70           stop     0.6–0.8
```

**Readings and deviations.**
- **T1 fallback result (deviation from the plan's wording, ruled 2026-12-07).** Every per-request
  switch is ignored and a 4096-token budget is spent entirely on reasoning, so neither T1 branch
  works on this build. Report passes instead append one assistant message holding a closed,
  non-empty think block (`REPORT_REASONING_OFF_PREFILL`) when the loaded template contains
  `<think>` (`GET /props` `chat_template`, read once per sidecar spawn; a failed probe answers
  false and sends nothing). Ask, graph normalization and session summaries never get it; no
  server-wide reasoning flag (Ask shares the sidecar). `reports.reply_budget` stays 2048. `03 §8b`
  records the mechanism and the measurement.
- **A160 wording amended to match the code (ruled 2026-12-07).** The first-data bound waits for the
  first SSE piece; response headers alone do not count (llama-server sends them before processing
  the prompt). The run deadline drops the generation (`timeout_at`) through a signal distinct from
  shutdown cancellation, so the run settles FAILED with a deadline message and is never requeued.
  `03 §8b` and the `§8` row were amended in `7848ed4`.
- **Traps 1 and 2.** `run_deadline_is_failed_not_requeued`, `shutdown_during_a_deadline_still_requeues`
  (shutdown wins), `deadline_flag_is_cleared_at_the_next_claim`.
- A final pass that misses its first token twice ends as "no usable text", not a timeout message.
- Re-delivered legacy runs get the coverage-counts line (note bytes change; no frontmatter stamp);
  a run enqueued before the upgrade and generated after carries no `coverage_rule` (`07`).
- The deadline applies to daily and weekly runs, not Recall.
- Tests were written alongside the code, not strictly test-first.

**Tests.** Task 5 final run at `191a462` covers U5: traits 181, inference lib 135 passed / 2
ignored, kernel lib 256, screensearch lib 213, all 0 failed; clippy clean on traits, store,
kernel, api, screensearch, inference.

#### U2-retry — bounded automatic retry of failed scheduled reports (`06` #157; `70db548`, `191a462`)

**What changed.**
- `ReportRun.auto_retry: Option<ReportAutoRetry { attempts, next_attempt_at }>` inside the run
  payload (`#[ts(optional)]`; `ReportRun.ts` and new `ReportAutoRetry.ts`). No DDL.
- `src-tauri/src/memory_retry.rs`: `AUTO_RETRY_MAX = 2`, delays +15 min and +2 h, retried codes
  `GENERATION_FAILED` and `STORE_ERROR`, catch-up caps 7 daily / 4 weekly. FAILED and the pending
  retry are written in one `update_report_run`. The worker fires due retries after the schedule
  passes and before claiming, so a requeued run is claimed in the same pass. A disabled or replaced
  owning schedule cancels the retry at due time. Manual Retry clears `next_attempt_at` and keeps
  `attempts`; regenerate cancels the base retry after the revision is enqueued.
- `prune_report_runs` keeps runs with a pending retry; `record_failed_weeks` skips them; a FAILED
  scheduled week is missed only when terminal (`03 §8e`, `docs/API.md`).
- API/MCP projections are unchanged (`failed_run_with_pending_retry_projects_unchanged`).

**Readings.**
- **Catch-up cap (confirm).** A retry fires only while its window is among the 7 (daily) or 4
  (weekly) most recent windows up to the schedule cursor; window distance is DST-rounded.
- Ownership is checked at due time only; a cancelled retry never revives.
- A FAILED attempt with a pending retry still records skip receipts (as manual retry does); a later
  success creates linked attempts.
- Runs that failed before the upgrade carry no `auto_retry` and are not retried automatically.
- R5 deferred as approved; PR #140 case (d) stays open.
- Retry timing follows the wall clock.
- No UI line shows a pending retry (`07`).
- Tests were written after the implementation; a manual mutation check (prune clause, weekly skip,
  disabled-schedule cancel) made the named tests fail, then was reverted.

**Tests.** traits 181, store lib 110, kernel lib 256, api 24/8/58 (+1 ignored), screensearch lib
213, inference lib 135 (+2 ignored), all 0 failed.

#### U6 — vision budget, priority ladder, self-load-aware throttle (`06` #161; `7bf10aa`)

**What changed.**
- Defaults `enrich.vision_idle_enabled = true`, `enrich.vision_batch_size = 200`.
- Priority ladder as kernel constants: `PRIO_EMBED_TEXT = 20` > `PRIO_VISION_ONDEMAND = 10` >
  `PRIO_BACKGROUND = 0` (capture's `embed_text` enqueue is a one-line change).
- Self-load: `PressureSample` gains `self_cpu_pct: Option<f32>` and `self_private_mb`
  (`PressureSample.ts`). `sysmon` reads the app pid and the supervisor's current `llama-server` pid
  on every sample through the new `traits::OwnProcessIds` seam (implemented in `src-tauri`);
  `ModelSupervisor::current_pid` is an atomic set at spawn and cleared on every teardown path. The
  CPU arm compares external busy % (machine minus own, floored at 0) on enter and exit; GPU and
  memory arms are unchanged.
- Relief only from the memory arm, at most once per level-2 episode (on the transition, or when
  memory turns hot while level 2 holds); a relief that released a model starts
  `RELIEF_COOLDOWN_MS = 600_000`, during which `vision_tag` (and `session_summarize`) are not
  claimable.
- The level-change line names the hot arms and carries `external_cpu_pct`, `self_cpu_pct`,
  `self_private_mb`; the relief line names its trigger and `cooldown_ms`.

**Readings.**
- Own CPU % = Δ(process kernel+user) / Δ(system kernel+user from `GetSystemTimes`), already
  normalised to all logical CPUs. `None` on the first sample, on any change of the (pid, creation
  time) set, an unreadable pid, or a zero system delta; `None` means "use the machine figure".
- **Trap 17.** The sidecar pid is read on every sample (it is recycled every 100–120 frames);
  `own_cpu_is_none_on_the_first_sample_and_after_a_pid_change`.
- **Trap 16.** Existing priority-0 `embed_text` rows still drain
  (`existing_priority_zero_embed_jobs_still_drain`). The refilter re-embed in `store/records.rs`
  stays at 0 (the store cannot see the kernel constant; it is a background rebuild).
- The episode counts as relieved once relief is attempted; the cooldown starts only if
  `release_memory()` returned `true`.
- **U6.f.** Pinned `advanced.toml` values are left alone, but `rewrite_advanced_config` serialises
  the full config on any dirty load, so profiles rewritten before this change pin 20 / `false`
  (`07`).

**Tests.** sysmon 23, inference lib 127 (+2 ignored), traits 180 + 4, rebuild settings 6 (`03 §8`
table parses); kernel lib 264 and kernel `throttle` 6 at the U8 run below; clippy clean.

**Live proof (coordinator, same isolated run as U3).** With the new defaults the idle drain ran:
42 `vision analyze timing` lines (`complete_ms` about 880–950 on 1280×536 requests).

#### U8 — idle background summaries for frozen sessions (`06` #162; `d4c20d6`)

**What changed.**
- `JobKind::SessionSummarize` (`session_summarize`, appended last; `JobKind.ts`); `03 §4` lists nine
  kinds.
- A kernel producer (30 s tick) enqueues one job for frozen sessions whose `title`, `summary` or
  `summary_model` is NULL, newest `ended_at` first, `SUMMARY_BATCH = 4`, only with an answer
  provider, idle ≥ `SUMMARY_IDLE_MS = 300_000`, level 0, no `vision_tag` pending or running and no
  relief cooldown.
- The job runs the in-app generator unchanged. Terminal failures (typed `SessionSummaryTerminal`,
  same messages: not found, no content, rejected twice, disappeared) join a per-run skip set;
  other failures retry. A written summary emits only `sessions_changed`.
- Store query `session_summary_candidates` (no DDL, no index).

**Readings and deviations.**
- **Claim design (deviation, accepted 2026-12-07).** A summary is claimed only in a second claim
  step, under a pool claim lock, when nothing else is claimable; only that step reads the
  `vision_tag` pending/running count (it scans every pending row, so it is not read on every
  claim). `vision_tag` is not claimed while a summary runs; one summary at a time; the cooldown
  holds both. `claim_kinds` stays eight wide. `03 §5` (priority ladder) and `§7e` were amended in
  `7848ed4`.
- **Trap 18 (insight re-arm), observed.** `summary_backlog_and_insight_rearm`: the insights pass
  spends its idle episode before the summaries land; `upstream_busy` does not count summaries, so
  six further idle ticks enqueue no pass; the next idle episode refreshes (`07`).
- No re-enqueue loop on partly cached rows: the candidate query is the complement of the
  generator's cache-hit branch.
- A persistent non-terminal failure is retried by the queue (3 attempts) and re-enqueued on a later
  idle tick; it is not skipped.

**Tests.** `cargo test -p traits -p store -p kernel -p screensearch`: kernel lib 264, kernel
integration (ask 18, enrichment 9, insights 6, pipeline 17, sessions_intel 4, settings 33, setup 10,
throttle 6), screensearch lib 191, store lib 107 (+ integration suites), traits 180, all 0 failed;
clippy clean; UI lint and build pass.

#### U9 — hub suppression, extraction fixes, rules-versioned rebuild (`06` #163, #164; `826252b`, `3098166`)

**What changed.**
- `graph::clustering`: `HUB_DF_SHARE = 0.5`, `HUB_DF_FLOOR = 10`, `hub_df_cap(n)`; an entity with
  strong document frequency above the cap seeds no thread (it keeps its rows and links).
- `graph::extraction`: `NON_TICKET_PREFIXES` (UTF, UCS, SHA, MD, GMT, UTC, GPT, ISO, RFC; matched
  against the whole letter prefix), `NON_ARTIFACT_EXTENSIONS` (exe, dll, sys, msi, lnk;
  case-insensitive, absolute-path rule only), terminal working-directory spans (title before the
  last ` - `, `PS …>` and `cwd:` in content text), `#n` at 0.60.
- **U9.c, ruled 2026-12-07 (as D recommended):** `GRAPH_RULES_VERSION = 2`. On a version bump, in
  one transaction before the graph claim gate opens: delete all `session_entities`, heuristic
  aliases, heuristic entities with no remaining alias, and **every** `graph_extract` row (the cursor
  is `MAX(frame_id)` over all states, so done rows must go for re-extraction to happen); write the
  old cursor to `graph.rebuild_target_frame_id` and the version row. Clustering pauses until
  re-extraction reaches the target; then graph-derived insights are marked stale and the target row
  is deleted. Model- and user-written entities and aliases, threads, members and overrides are not
  deleted.
- `03 §7h.2` (rule table and exclusions; trap 15: `03` is now the tracked source), `§7h.4` (hub
  paragraph), `§7h.6` (rebuild), `§8` internal-marker paragraph (both KV rows).

**Readings.**
- `df` counts links ≥ 0.7 to sessions in the clustering input, after override-managed sessions are
  removed.
- **Terminal title (confirm).** A title with no ` - ` is read whole as the directory.
- A clusterer-managed thread replaced by the re-plan loses a rename that named it (existing cascade
  behaviour, stated in `§7h.6`; **confirm**).
- **Fixture bullet not met (accepted deviation).** Both fixtures still form one thread (single
  linkage over mid-frequency entities; the fixtures' `domain` entities chain sessions that
  production never produces, because production frames carry no `browser_url`). Constants were not
  tuned. U9 was judged on the real database instead.

**Real-DB re-run (coordinator, 2026-12-07)** on a read-only backup-API copy (the installed app kept
running; its database was never opened for writing), tree `2d1f092`,
`ssv2c-evalfixture graph --db <copy>` twice:

```text
INFO kernel::graph_rebuild: graph rules rebuild: derived rows deleted; history will be re-extracted from_version=1 to_version=2 links_deleted=1226 heuristic_aliases_deleted=0 heuristic_entities_deleted=825 extract_jobs_deleted=3895
INFO kernel::graph_rebuild: graph rules rebuild complete: threads re-planned over the re-extracted graph insights_marked_stale=33
INFO kernel::graph_cluster: graph backfill complete entities=683 entity_aliases=0 session_entities=1019 threads=2 thread_sessions=39
graph backfill elapsed: 68.0s
```

Run 2: identical counts, no rebuild line, 0.0 s.

| | before | after |
|---|---|---|
| entities / aliases / session_entities | 825 / 0 / 1226 | 683 / 0 / 1019 |
| threads (sessions per thread) | 1 (44) | 2 (37, 2) |
| top strong df | a tool `.exe` path 33, `UTF-8` 23, a repo 16, `SHA-256` 13 | real repos first (top 16); no `.exe`, `UTF-8`, `SHA-256`, `GMT-5`, `GPT-6x`, `C:/Program` |
| "bad rows" query | 40+ | 0 |
| `graph.%` markers | none | `graph.rules_version = 2` |

Hub suppression and the exclusions work on real data and the rebuild is idempotent. One thread
still holds 37 of 39 sessions: single-linkage chaining, not hubs (`07`).

**Tests.** graph 80, harness 146 (+ integration suites), evalfixture 17 (+ integration), store lib
116, kernel lib 302, all 0 failed; a mutation check on the clustering pause failed
`clustering_waits_…` as intended. An old-rules fixture rebuilt to exactly the fresh-rules counts
(`entities=242 entity_aliases=11 session_entities=1358 threads=1 thread_sessions=217`), the second
run deleting nothing. PR review follow-up (`ddcc1f7`, below) adds the dead-target case.

#### U10 — UIA walk guard (`06` #165; `2f9a35f`, `8030ef5`)

**What changed.** `crates/uia/src/breaker.rs`: 3 consecutive bad walks open the breaker; cooldown
30 min × 4^(k−1), capped at 7 days; one level dropped per 7 quiet days; a walk ≥ 20 × the latency
budget opens it at once (one-strike); every walk ≥ 1 s logs one unsampled WARN with app, elapsed
time, node count, end label and budget. State persists in the KV row `uia.breaker_state` (loaded at
startup, written on each transition). `03 §8`: `capture.uia_text_enabled` is "read at startup"
(**confirm** default), the latency-budget row describes what the timeout bounds, and the A165 guard
paragraph is added. `capture.uia_text_enabled` stays `true`.

**Readings.**
- **Decay saturation (confirm).** Decay is measured from the opening time, so the 7 days of a
  level-6 opening count as quiet time and the level saturates at 6; the cooldown is the same either
  way (capped).
- The one-strike cannot ride the reply path (the composite's hard timeout returns first); the
  worker reports the app hint and the composite applies it on the next UIA frame.
- Apps that never opened are not persisted; a corrupt row is dropped with WARN and deleted; load
  caps times against a clock rollback.
- `crates/rebuild` drops `uia.breaker_state` deliberately (merge fix `b3761b1`).

**Tests.** uia 38 passed / 4 ignored, screensearch lib 206; the breaker tests went red once on two
test-side assumptions, which were corrected; the code was not changed to fit them.

#### U11 — storage bounds (`06` #166; `401f96b`, `e4f0fc4`, `2d12baa`, `970141f`, `83d3502`, `5a7f9c1`; rulings `2981901`)

**What changed.**
- **Retention row and WebP (10b).** The `03 §8` `storage.retention_days` row carries the A166 text;
  `03 §4` names the frame file as lossless WebP. The stored DDL comment in `schema.rs` still says
  JPEG, left alone so the stored DDL does not drift (`p3_schema_parity` strips comments).
- **OCR timeout (10c).** New `file-only` key `capture.ocr_timeout_ms` (15000, 1000..=120000).
  `WinRtOcr::recognize` waits with `recv_timeout`; on timeout it warns, respawns the STA worker once
  per generation (the old thread is abandoned) and returns `OcrTimedOut`. The kernel adds an outer
  backstop (OCR budget + 2 × UIA budget + 1 s) and classifies a timeout as skip `ocr_timeout`.
- **Done-job pruning (10d).** `jobs.done_retention_days` (7, 1..=365). The hourly sweep deletes done
  rows older than that in batches of at most 5,000 with a 50 ms pause. **Every** `graph_extract` row
  is exempt (trap 11): the backfill cursor and `done_extract` / `ClusterProgress` read them. This is
  stricter than A166's single-row exemption and leaves those rows unbounded (`07`).
- **Low disk and frames cap (10e).** `storage.min_free_gb` (5, 1..=1000) and `storage.max_frames_gb`
  (100, 0..=10000, `0` = no cap). The heartbeat probes free space before, and independently of, the
  store read, so the guard sees every tick even with a wedged store. Capture pauses when free space
  is below `min_free_gb` and resumes at `min_free_gb` + 1 GiB (hysteresis); while paused each
  grabbed frame is skipped as `low_disk` before OCR or encode; one WARN and one toast on entry;
  readiness reads "low disk space" while intent is on; `capture_now` refuses at once with "low disk
  space". The hourly sweep measures `frames/` once, serves it as `disk.frames_bytes`, and over the
  cap degrades the oldest screenshots to text until usage is at most 90 % of the cap.
- **Low-disk degrade pass (ruling 9, `2981901`).** While free space is below `min_free_gb`, or the
  guard is still paused in its hysteresis band, the sweep degrades the oldest screenshots through
  the retention path until free space reaches `min_free_gb` + 1 GiB, then stops; rows and text are
  kept; 500 per batch with 50 ms pauses, one short writer transaction per frame; unknown free space
  degrades nothing. `retention_sweeper` wakes every 60 s: full sweep hourly, the low-disk pass in
  between whenever the guard is paused. The `§8` row carries the stopping rule.
- **Reader connection (10f).** File stores open a second, `query_only` connection with the same
  pragmas (sqlite-vec registered process-wide). Search (FTS, KNN, hydrate), `frame_page`,
  `stored_coverage`, `report_page`, `report_detail`, `timeline_buckets`, `job_stats` and
  `health_store_read` use it; everything else stays on the writer. In-memory stores keep one
  connection (trap 12).
- **One capture transaction and bounded writes (10g).** `Store::insert_captured_frame` allocates the
  frame id, inserts the frame and the filtered OCR, and enqueues `embed_text` in one IMMEDIATE
  transaction; on failure the kernel deletes the WebP it wrote. The demanded frame id is handed to
  `capture_now` after the commit. `BACKGROUND_WRITE_HOLD_MS = 250`. `03 §4` gains the
  "Connections" and "Bounded background writes" paragraphs; `§5` and `§7h.7` use the bounded-wait
  wording, and by ruling 10 (`2981901`) so do `§7e` and `§8c`.
- Bindings: `AdvancedConfig.ts`, `CaptureAdvanced.ts`, new `JobsAdvanced.ts`, `StorageAdvanced.ts`.

**Readings and deviations.**
- **Thread-plan hold time (ruling 11: no code change).** The thread plan is still one writer
  transaction (atomic to readers, proven through the reader by
  `staged_thread_plan_is_never_visible_half_applied`), not staged. Release build, file database:

  | Writer transaction | p50 | p99 | max |
  |---|---|---|---|
  | Thread plan, 20,000 sessions | 87.7 ms | 97.1 ms | 97.1 ms |
  | Capture behind it, n=200 | 73.8 ms | 82.6 ms | 84.3 ms |
  | Thread plan, 60,000 sessions | 307.8 ms | 313.7 ms | 313.7 ms |
  | Capture behind it, n=200 | 305.8 ms | 391.7 ms | 394.7 ms |
  | Done-job prune batch, 5,000 rows | 5.2 ms | | |
  | Capture transaction, idle writer | 0.5 ms | 1.2 ms | 2.7 ms |

  About 5 µs per session, crossing 250 ms near 45,000–50,000 sessions. The maintainer's database
  has 46 sessions, so the bound is met at current scale; recorded in `07`.
- `capture_waits_at_most_one_bounded_background_write` (5,000-membership plan in a loop): capture
  waited at most 34.2 / 37.0 / 31.4 ms in three debug runs (bound 250 + 250 margin).
- Other background writers (graph extraction, link replacement, normalization, insights, session
  vectors, retention, the U9.c rebuild) are sized per unit or batch; not measured.
- A failed capture transaction now leaves no frame, so `capture_now` gets no id and saves no mark
  (`§7b` "inserts nothing"). There is no kernel-level test that the WebP is deleted on that path;
  atomicity is tested in the store (`capture_transaction_is_all_or_nothing`).
- A low-disk episode that starts with capture intent off pauses without a toast or readiness change.
- `disk.frames_bytes` is the post-sweep figure (measured minus what the cap pass freed).
- `06` #33: the retention part is resolved by the new row; `max_width` stays open (A166 decision c).
- The `§8` count sentence reads "56 of the 57 `file-only` rows" on the integrated tree
  (`ddcc1f7`), which matches a recount of the table (92 rows, 57 `file-only`, 56 of them naming
  `advanced.toml`).
- Integration hazard named by E: during a low-disk pause `grabbed` rises while `stored` stays 0.
  The stall clock lives in the capture source, which still delivers frames during a pause (the
  low-disk skip happens in the kernel loop after the frame arrives), so by design a pause does not
  read as a stall. Not covered by a test on the integrated tree.

**Tests.** At `5a7f9c1`: traits 186 (+4), ocr 2 (+1 ignored), store lib 126 (+1 ignored) plus
integration suites, kernel lib 302 plus integration suites, api 24 / 8 / 62 (+1 ignored),
screensearch lib 232, all 0 failed; fmt and clippy clean; bindings regenerate unchanged; UI lint
and build pass. Ruling follow-up at `7548e41` (includes #156): kernel lib 306, screensearch lib
237, store lib 131 (+1 ignored), all 0 failed; `cargo clippy --workspace --all-targets -- -D
warnings` clean. New tests include `pruning_leaves_backfill_status_unchanged`,
`low_disk_stores_nothing_and_counts_each_frame`, `add_mark_capture_now_fails_honestly_on_low_disk`,
`reader_completes_while_a_writer_transaction_is_held` (mutation-checked),
`reader_has_sqlite_vec_registered`, `low_disk_pass_stops_at_the_resume_threshold_oldest_first_text_kept`,
`low_disk_pass_degrades_nothing_above_the_threshold`.

#### #154, #156, #167

- **#154.** The `03 §7j.3` sentence is added (`a4f113b`); the per-episode behaviour already shipped
  in #184.
- **#156 (release symbols), verify first.** Integration tree at the D2+A2 merge,
  `cargo build --locked --release -p screensearch` with an isolated identifier and
  `--config profile.release.debug-assertions=true` (debug panic compiled in):

  | variant | build time | screensearch.exe | screensearch.pdb |
  |---|---|---|---|
  | A: today (`strip = true`) | 5m 17s | 59,222,528 B | 25,276,416 B (produced, not shipped) |
  | B: proposed (`debug = "line-tables-only"`, `strip = "debuginfo"`) | 5m 32s | 59,215,360 B | 112,422,912 B |

  Panic test (`SCREENSEARCH_DEBUG_PANIC_AFTER_SECS=15`, isolated profile, each process stopped by
  its own pid):

  | case | frames with `file:line` | crate frames named | first frame |
  |---|---|---|---|
  | A, PDB beside exe | 11 | yes | `std::backtrace_rs::backtrace::win64::trace` |
  | A, exe alone | 1 (the panic location line only) | no | `onig_get_start_by_callout_args` (wrong: nearest export) |
  | B, PDB beside exe | 20 | yes (8 lines) | `std::backtrace_rs::backtrace::win64::trace` |
  | B, exe alone | 1 | no | `onig_get_start_by_callout_args` |

  On MSVC names come only from the PDB beside the exe, so the proposed profile changes nothing for
  an installed app. **Ruling 12:** release profile **unchanged**; publish the PDB and symbolicate
  offline (`7548e41`). `crash_trace.rs` reads the exe's CodeView record from the file (safe reads;
  only the PDB file name is kept) and the load base from `GetModuleHandleW(NULL)`; a startup line
  `module identity for offline symbolication` and every panic (ERROR line and `panic.log` `module:`
  line) carry `exe=<name> base=0x<hex> pdb=<name> id=<GUID+age>`. `release.yml` collects
  `screensearch.pdb` (failing if absent) and attaches it to the release; no workflow was run.
  `docs/TESTING.md` "Symbolicating a release panic" and `03 §9` describe it. Tests:
  `codeview_is_read_from_the_debug_directory_and_keyed_like_a_symbol_store` (synthetic PE32+),
  `malformed_or_pdb_less_images_yield_no_codeview`,
  `the_running_executable_has_a_base_and_a_pdb_identity` (real MSVC test binary). Not checked: the
  id read from a real `strip = true` release exe against `llvm-pdbutil dump --summary`.
- **#167.** Closed, intended; no change.
- **Side effect.** The #156 release runs used the same isolated identifier and downloaded the
  Default vision model (Qwen3-VL 4B, 3.3 GB) into that isolated profile through the app's own
  downloader. The installed profile was not touched.

#### U7 — sidecar host-memory growth: measured, and `--cache-ram 0` for vision (`06` #15; `7848ed4`)

**Method.** The installed sidecar (`llama-server --version`: build 12629) copied to scratch and run
from there with the installed vision Quality model (Qwen3-VL 8B Q4_K_M + F16 mmproj, read-only), on
a 16 GB discrete GPU through Vulkan, `--ctx-size 8192 -ngl 99`, while the installed app ran
(its own sidecar was never sampled or touched). A driver script starts one server, tracks only the
pid it spawned, sends sequential vision requests shaped like `crates/inference/src/vision.rs`
(same prompt, JSON-schema response, `max_tokens` 512, JPEG data URL), samples `PrivateUsage`
after every request and every 10 s, and fits a least-squares slope. Images: 120 synthetic
1280×720 JPEGs (no screen content), same order for every variant. A safety stop ends a run once
private bytes grow 6 GiB over the post-load value.

```text
baseline     reqs= 33 fails=0 start=7.58GiB end=13.64GiB slope=180.9MB/req slope_after10=164.0MB/req mean_s=1.66
cache_ram_0  reqs=120 fails=0 start=7.58GiB end=8.88GiB slope=1.0MB/req slope_after10=-1.1MB/req mean_s=1.62
parallel_2   reqs= 32 fails=0 start=7.57GiB end=13.62GiB slope=168.6MB/req slope_after10=152.2MB/req mean_s=1.56
ngl_0        reqs= 36 fails=0 start=3.33GiB end=9.35GiB slope=170.2MB/req slope_after10=150.6MB/req mean_s=16.59
```

**Reading.** The growth is llama-server's host-RAM prompt cache (`--cache-ram`, default 8192 MiB),
not an unbounded leak: with `--cache-ram 0` the slope is flat at the same speed; `--parallel 2` and
CPU-only do not change it. Vision requests are independent screenshots, so the cache is never
reused. **Ruled 2026-12-07:** the vision lane launches with `--cache-ram 0` when `--help` lists the
flag (capability-probed like `--flash-attn`); the answer lane keeps the default; the recycle valve
stays as the backstop. `03 §6` "Prompt cache" paragraph added.

**Live proof (coordinator, isolated profile, `c6aa2c7`).**

```text
INFO inference::flags: probed llama-server flag capabilities caps=SidecarCaps { ctx_size: true, cache_type_k: true, cache_type_v: true, flash_attn_kind: EnumOnOffAuto, cache_ram: true }
W srv init: --cache-idle-slots requires --cache-ram, disabling
```

The isolated vision sidecar completed 21 requests with 0 "making room for prompt cache entry"
lines; the installed app's sidecar log (older build, default flags) shows such lines
(`size = 390.181 MiB`).

**Skipped and why.** The newest llama.cpp release, the fixed fallback `b11739` and the CUDA build
were not measured: their downloads were refused in this session. Per-process dedicated GPU memory
was not sampled. The recycle cadence over hundreds of frames was not observed.

#### U12 — soak checker (`7f0d3a9`, `07d4cf2`)

`scripts/soak-check.mjs` (Node 22, no dependencies): `watch` samples `GET /v1/health` every 60 s
into JSONL (`--url` required, token only from `SCREENSEARCH_API_TOKEN`, never printed or written,
`redirect: "error"`, 10 s timeout); `mark` records a manual action; `report` prints a pass/fail
table over duration, reachability, snapshot freshness, capture cycling, recovery within 60 s, dead
jobs, queue growth, free disk, the log heartbeat, crashes and ERROR lines. Gaps over 3 minutes are
"not observed", never failure or coverage. `scripts/soak-check.test.mjs` (`node --test`).
`docs/TESTING.md` "72-hour soak" gives the procedure and action checklist.

**Short proof (isolated profile, 2026-12-07).** `node --test scripts/soak-check.test.mjs`:
```
✔ url_is_required (70.1817ms)
ℹ tests 11
ℹ suites 0
ℹ pass 11
ℹ fail 0
ℹ cancelled 0
ℹ skipped 0
ℹ todo 0
ℹ duration_ms 626.2247
```
`watch` sampled the isolated app's API every 60 s for 46 minutes; `report --min-hours 0.5`:
```
PASS  Duration          0.77 h observed (need 0.5 h)
PASS  Health reachable  longest run of failed fetches: 0 (max 2); 0 failed of 47
PASS  Snapshot fresh    0 sample(s) with a snapshot older than 180 s
PASS  Capture alive     0 stall(s): last_cycle_at did not advance for over 180 s while capturing
PASS  Recovery          0 mark(s) checked; capture running again within 60 s each
PASS  No new dead jobs  dead jobs at start 0, maximum 0
PASS  Queue drains      embed_text -0.0/h (0→0); vision_tag -0.3/h (0→0); graph_extract -0.3/h (0→0); graph_normalize +0.0/h (0→0); graph_cluster -0.2/h (1→0); graph_backfill -0.4/h (0→0); session_embed +0.0/h (0→0); insight_generate +0.0/h (0→0); session_summarize +0.0/h (0→0)
PASS  Disk              free 338.0 GB at start, minimum 336.4 GB, end 346.1 GB
PASS  Log heartbeat     0 gap(s) over 180 s; 46 heartbeat line(s) found
PASS  No crash          0 unclean same-boot restart(s), 0 panic record(s) during the run
PASS  Errors            no ERROR lines

SOAK PASSED
[exit 0]
```
Failure proof: `mark "stop the app (fail proof)"`, then the dev app (only the process this session
started) was stopped and the watcher left running for four more samples:
```
PASS  Duration          0.93 h observed (need 0.5 h)
FAIL  Health reachable  longest run of failed fetches: 4 (max 2); 4 failed of 57
PASS  Snapshot fresh    0 sample(s) with a snapshot older than 180 s
PASS  Capture alive     0 stall(s): last_cycle_at did not advance for over 180 s while capturing
PASS  Recovery          1 mark(s) checked; capture running again within 60 s each
PASS  No new dead jobs  dead jobs at start 0, maximum 0
PASS  Queue drains      embed_text +0.1/h (0→0); vision_tag -0.2/h (0→0); graph_extract -0.2/h (0→0); graph_normalize +0.0/h (0→0); graph_cluster -0.1/h (1→0); graph_backfill -0.3/h (0→0); session_embed +0.0/h (0→0); insight_generate +0.0/h (0→0); session_summarize +0.0/h (0→0)
PASS  Disk              free 338.0 GB at start, minimum 336.4 GB, end 346.1 GB
PASS  Log heartbeat     0 gap(s) over 180 s; 53 heartbeat line(s) found
PASS  No crash          0 unclean same-boot restart(s), 0 panic record(s) during the run
PASS  Errors            no ERROR lines

SOAK FAILED (1 check(s))
[exit 1]
```
The red check is the right one. Two readings: the mark was written just before the stop, so the
next sample still saw capture running and Recovery passed; and the heartbeat check counts only
observed, capturing spans, so the down time is reported once, by Health reachable.

#### PR #189 review follow-up

- **Claude review:** asked for a test of a rebuild whose target frame's re-extraction is
  permanently dead. `ddcc1f7` adds store test
  `a_dead_target_frame_still_moves_the_cursor_to_the_target_with_nothing_pending` and kernel test
  `a_target_frame_whose_re_extraction_died_ends_the_pause`: a dead `graph_extract` row counts
  toward the cursor (`MAX(frame_id)` over all states) and is not pending, so the clustering pause
  ends. Test-only change.
- **Codex review** on `c6aa2c7`: no findings.
- **CodeQL** `rust/cleartext-storage-database` (two high alerts on `c6aa2c7`, `crates/store/src/graph.rs`):
  #27 at the `execute_batch` of test fixture `seed_rebuild_fixture` (three `{session_id}`
  interpolations into the SQL text) and #28 at `conn.prepare(sql)` in test helper `ids`, fed by a
  `format!` SELECT with `{session_id}` in `rules_rebuild_deletes_only_extractor_rows_and_keeps_model_user_and_thread_rows`.
  Both are the rule's name heuristic: `session_id` is an `i64` session row id in an in-memory test
  database (`other_session` in the same statement is not flagged), and no token, chat id or
  credential is stored by this PR. Production writes the same column through bound `params![]`,
  which the rule does not flag, so the tests now bind it too: the fixture inserts
  `session_entities` and `thread_sessions` rows with `?n` parameters and the membership check
  uses `?1`. The CodeQL analysis of `ce43272` no longer reports #27 or #28.
- **CodeQL** `rust/hard-coded-cryptographic-value` (five critical alerts, #29-#33, first analysed
  on `ce43272` because `crates/store/src/write_hold_tests.rs` arrived with U11): the rule read the
  local `salt` (literal 1 or 100) as a cryptographic salt. It is a revision counter that changes
  thread titles so each re-apply of the plan rewrites rows; no cryptography is involved. The
  counter is renamed `revision`, which is what it is. `cargo test -p store`: 273 passed, 0 failed,
  3 ignored; fmt and clippy clean.
- **CI on `c6aa2c7`** failed at `rebuild` `every_kv_key_constant_in_the_code_is_classified`
  (`graph.rules_version`, `graph.rebuild_target_frame_id`), fixed by `304a1ab`. Cargo stops at the
  first failing test binary, so that run never reached store, src-tauri, uia, sysmon, sessions,
  traits, textfilter or the doc-tests. An audit of the tests CI had not run (refuted by an
  independent check unless the code supported it) kept one real risk:
  `low_disk_pause_applies_while_the_store_is_wedged` ran the blocking-pool disk probe under a
  50 ms real-time bound; the bound is now 2 s (only the first refresh waits it out).

#### Not verified live

Verified live in the isolated profile (above): U3 health document and heartbeat, the U1
unclean-run line, U7 `--cache-ram 0` in the app, the U6 vision idle drain; U9 on a copy of the
real database. Not verified live:

- Session end (#168): sign-out, restart and Restart Manager close; the 4 s budget and
  `elapsed_ms`; the Telegram block reason on the shutdown screen.
- U4 capture recovery: display attach/detach and resolution change (one or two rebuilds),
  explicit-selection halt, unplug/replug, RDP, graphics driver reset, sleep and resume, per-monitor
  own-window skip on two displays; the trap 6 stall probe on a static screen (answered,
  idle/locked, disabled) and a real silent probe (needs a wedged WGC session).
- U5 / U2-retry: the reasoning prefill on both answer tiers inside the app (reasoning pieces per
  pass) and the `/props` `chat_template` shape; a dense ~2,000-frame day; the run deadline firing;
  the +15 min automatic retry after a sidecar kill, exhaustion, Telegram on a retried success.
- Default answer tier reasoning (Ministral): not measured, download blocked.
- U8: background summaries filling on an idle profile, no vision/summary overlap.
- U10: a real slow walk, a breaker trip and its persistence across a restart; the maintainer's
  two-day UIA-off trial and 48 h slow-walk comparison.
- U11: low-disk pause, degrade and resume on a small VHD; the frames cap; the OCR timeout and
  worker respawn; the one-time prune of the done backlog; the reader under a re-cluster.
- #156: the PDB id logged by a real `strip = true` release exe against
  `llvm-pdbutil dump --summary`.
- U7: newer and CUDA builds; the recycle cadence over hundreds of frames.
- U12: the 72-hour soak (maintainer run).
