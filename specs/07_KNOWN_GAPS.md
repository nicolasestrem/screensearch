# 07 - Known Gaps

The 0.4.5 arc shipped: P1 through P10, landed as PRs #150-#166. Its full record is archived at
`specs/archive/07_KNOWN_GAPS.v0.4.5.md`, including every phase decision and grant; that archive is
frozen.

On 2026-11-09 every carried-forward item was re-checked against the v0.4.5 tree (`9c45ae8`, #172) and the
git history. Resolved and superseded items are recorded, one line of evidence each, in the archive's
`## 2026-11-09: Carried-forward items closed in the post-0.4.5 specs cleanup` section; the text of
each item at release time stays in the archive. What follows is that carried-forward backlog, still
open, grouped once. Row numbers (`#123`) are kept so other specs can cite them.

Resolved rows from earlier arcs are in `specs/archive/07_KNOWN_GAPS.v0.1.0.md`, `.v0.3.0.md`,
`.v0.3.1.md`, `.v0.3.2.md`, `.v0.4.1.md`, `.v0.4.2.md` and `.v0.4.5.md` (ids preserved). Where another
spec cites a row that is not below, read it there.

The deferrals the 0.4.5 phases recorded against themselves (P2-P10 and the release QA, in the archive's
phase sections) are a separate ledger and are not repeated here. Re-checked on 2026-11-09, 57 of them
were still open, each with an owner in the archive; the ones still worth acting on include the P10
screenshot set held out of the PR because some cells carry live desktop text, the retained `Expander`
primitive and v1 icon set, the still-registered `get_insights` aggregate, and the promotion surface
that only Settings reaches. Promote any of them here when it enters an approved arc.

## Current arc

### 2026-11-09 — Off-arc: four gaps in the throttle and the sidecar lifecycle (in flight)

Branch `feat/memory-pressure-throttle`, built from a measurement pass against the installed 0.4.5
build (32 GiB RAM, RTX 5060 Ti, screenpipe capturing alongside). It is deliberately **not** an arc and
adds no phase: the four gaps were found by that measurement and each one is a small, self-contained
change inside existing seams.

1. **Memory arm for the enrichment throttle** (`03 §5/§8`): physical usage (`GlobalMemoryStatusEx`)
   and system commit charge (`GetPerformanceInfo`, `CommitTotal`/`CommitLimit` × `PageSize`), same
   hysteresis and dwell model as CPU/GPU, four new `file-only` keys, so another application can
   throttle enrichment while ScreenSearch itself is idle.
2. **Level-2 relief** (`03 §5/§6`): entering Sustained now asks the supervisor to release the resident
   `llama-server` through a `PressureRelief` hook, outranking the backfill's keep-warm and never an
   explicit pin (a pinned model is left resident and the skip is logged).
3. **Embedder idle-unload** (`03 §8`): the in-process fastembed model is dropped after
   `enrich.embed_idle_ttl_secs` (default 900 s, `0` = never) with no embed and no embed in flight —
   eviction is refused while a session is in use — and reloaded on demand; the fifth new `file-only`
   key, behind a lazy holder that loads on first use.
4. **`06` #23 GPU blindness**: re-measured and recorded with three fix options; no implementation.

Recorded here because the measurement itself is the finding: CPU/GPU arms cannot see a machine that is
out of RAM while this app is idle, and the shipped throttle's level 2 only paused lanes — it freed no
memory at all, because the 6–8 GiB is held by the sidecar rather than by the workers. Status at the
time of writing: the code is on the branch, and an isolated harness with the real cached model has
verified the embedder's load → idle-unload → reload lifecycle (`05`); **no whole-app run has been
measured for memory** — the installed-0.4.5 numbers in `05` are baseline, not the changed build's
footprint — and the first ordered gate passed its build stages but failed its full test on the new
Windows `idle_ttl_bounds_eviction` test. After the forward-only clock and completion-handle fixes,
gate2's targeted and workspace suites passed (embeddings unit 8/2 ignored, both ignored real-model
tests 2/0 on the final code; `inference` 125; `no_orphan` 1; `reap` 3; kernel 228 incl. throttle 3 and
settings 32) but the full gate stopped at `rebuild::settings::spec_table_parses_to_the_committed_sets`
(49 against an incidental hardcoded 44, now corrected in the test). The narrow rebuild test then
passed 6/0, and gate3 (`artifact://327`/`331`) recorded EXIT=0 on every build and test step with the
full workspace aggregate `{"suites":86,"passed":1650,"failed":0,"ignored":17}` and
`BINDINGS_REGEN_CHANGED=[]`; its `bindings_git_diff` EXIT=1 was the pre-commit caveat (nothing
committed, no commit authorized). Since then the user authorized committing on the new branch
`feat/system-memory-relief`; all 31 feature paths are staged with the generated bindings, and
`git diff --exit-code -- ui/src/bindings` now exits 0 with no output (the staged diff check excluding
generated TypeScript also exits 0), so the guard is satisfied by the staged tree. Nothing is committed
yet. No whole-app runtime footprint, reload latency, real level-2 relief or changed-build native
acceptance is claimed. Left open by this change: `06` #23 (GPU arm), `06` #150
(the 0.4.5 launch panic, unrelated and untouched), the whole-app idle-footprint and timed-reload
measurement, one real level-2 relief on a starved machine, and the pinned rule in Maintainer
decisions below, decided but reversible.

## Open, carried forward

### Maintainer decisions

- **#76 Custom GGUF "bring-your-own-model" path.** Owner: maintainer. Status: deferred product item;
  no implementation exists (no custom-model-path surface in `crates/inference` or the Settings UI).
  Decide whether the tinkerer escape hatch is built.
- **#77 Proactive nudges / notifications.** Owner: maintainer. Status: reaffirmed non-goal in
  `02 §7` (pull-based only); a push mechanism would be a separate opt-in design conversation.
- **#79 API write scopes beyond marks.** Owner: maintainer. Status: deferred — the API stays
  read-only except `POST /v1/marks` and marks resolve (`crates/api/src/routes.rs:169-171,226`).
- **Weekly synthesis citing a revision rather than the base run** (archive line 1271). Owner:
  maintainer. Status: undecided since G3/G5; the engine still consumes base + revisions
  (`weekly_consumed_with_dates`, `crates/kernel/src/reports.rs:997-1000`), so one day can be narrated
  twice.
- **Weeks that closed during a disabled interval.** Owner: maintainer. Status: current behaviour —
  a re-enable neither backfills nor lists them as missed (`src-tauri/src/memory_weekly.rs:191-194`);
  keep that, or record them as missed at disable time.
- **Failed-week edge cases (a)–(d).** Owner: maintainer. Status: implemented as readings and pinned by
  tests (`src-tauri/src/memory_weekly.rs:307-313,737-781`) but never ratified: manual runs are not
  schedule coverage; a failed regeneration leaves the earlier result standing; BLOCKED is not
  recorded as missed; a missed record stays as history after a later success.
- **Existing profile loses customised file-only values.** Owner: maintainer. Status: still undecided.
  `advanced.toml` is the only source for 48 of the 49 file-only rows — `app.tray_toast_done` is a
  settings-KV marker with no file row — and the loader reads only that file
  (`crates/kernel/src/settings.rs:364-491`): seed it from the KV at first boot, or accept the reset and say so in the release notes; due before Gate A (never closed).
- **`06` #32 rebuild carry set and #33 stale `03 §8` defaults.** Owner: maintainer. Status: both still
  open in `06_PATCH_PLAN.md`; the carry set ships in `crates/rebuild/src/lib.rs`, and the `03 §8` table
  still reads `storage.max_width` 1280 / `retention_days` "0 = keep" / `chrome_suppress_min_seen` 12
  against code defaults 0 / 30 / 4 (`03 §8` table).
- **Density: no settings key, and `UI_REFERENCE §8` still calls it a Settings choice.** Owner:
  maintainer. Status: unchanged at `UI_REFERENCE.md:396`; the P7 ruling is comfortable-only and no
  density key exists (`ui/src/app/theme.ts:6-8`); `06` #29 tracks the key decision.
- **#92 UIA circuit-breaker thresholds are named constants, not settings.** Owner: maintainer.
  Status: **amended 2026-12-06 by `06` #165.** Real use showed the 3-bad-walks / 30-minute back-off
  was wrong (14 openings; walks of 2.5 s and 10.4 s). The thresholds remain named constants in
  `crates/uia/src/breaker.rs`: 3 consecutive bad walks; cooldown 30 min × 4^(k−1), capped at 7 days;
  one level dropped per 7 quiet days; a walk ≥ 20 × the latency budget opens the breaker at once;
  every walk ≥ 1 s logs one unsampled WARN. State persists in the internal KV row
  `uia.breaker_state` (`03 §8`). `capture.uia_text_enabled` stays `true` until the maintainer's
  two-day UIA-off trial.
- **#107 User-editable taxonomy override file.** Owner: maintainer. Status: deferred by 0.4.0 D6; the
  taxonomy is still the bundled `crates/sessions/taxonomy.toml` (v3).
- **#108 Dedicated Sessions NavRail route.** Owner: maintainer. Status: standing not-planned
  deferral (D13, `UI_REFERENCE.md:178-180`); the rail is Deck · Ask · Work · Recall · Insights ·
  Settings (`ui/src/app/nav.ts:26-28`).
- **Usage-signals reading procedure, no script.** Owner: maintainer. Status: the procedure stands as
  written (release-asset counts, traffic clones/views against a personal baseline); the optional
  `scripts/` helper was never built.
- **Pinned model vs level-2 memory relief.** Owner: maintainer. Status: decided as rule A and
  implemented on `feat/memory-pressure-throttle` (not shipped) — an explicit user preload
  (`ModelSupervisor::preload` sets `pinned`) outranks level-2 relief: the model
  stays resident and relief logs `level-2 memory relief skipped: model pinned by an explicit load`.
  Rationale: a pin is the user saying "keep this loaded", and silently evicting it on an
  already-stressed machine is the app overruling an explicit instruction. Alternatives, if the
  maintainer disagrees: **(B)** relief outranks the pin too, so nothing survives a memory emergency;
  **(C)** relief unloads at L2 and re-preloads on exit from L2, which pays the cold start twice;
  **(D)** the pin expires after N idle minutes. Flipping to **B** is one argument — the relief call
  site calls `unload_reasoned("level-2 memory relief", true)` in
  `crates/inference/src/supervisor.rs`, so it passes `false` for `skip_if_pinned` (the manual Unload
  path already passes `false` after clearing the pin) — plus its matrix test. The pin's other job,
  suppressing idle-TTL eviction, is a separate check and is unaffected by the flip.
- **`06` #23: the GPU arm is blind to the sidecar — options recorded, nothing implemented.** Owner:
  maintainer. Status: re-measured 2026-11-09 on the installed build; the numbers are in `06` #23. Three
  shapes: **(1) Optional runtime-loaded NVML probe.** `LoadLibrary("nvml.dll")` + `GetProcAddress` for
  `nvmlInit_v2`/`nvmlDeviceGetHandleByIndex_v2`/`nvmlDeviceGetUtilizationRates`, falling back to the
  PDH probe when the DLL or a symbol is absent (AMD/Intel machines, driver-less VMs). On this box
  `nvml.dll` came with the installed NVIDIA driver and all three calls returned rc 0 without bundling
  anything, so the shape works at least here. If it is built, load the DLL at runtime and do not copy
  it into the installer — NVIDIA's redistribution terms are not evaluated here and would need their own
  source before any bundling claim. Cost: a new `unsafe` module in `sysmon`, a device-selection rule
  for multi-GPU machines, and the GPU percentage would then disagree with Task Manager's (which still
  reads PDH). **(2) Per-`engtype` counter audit.** The
  sidecar's Vulkan work is filed under `engtype_3d` alone (max 25.5 %) and `compute 0/1` read 0 % for
  that process, so no `engtype` filter can recover it; the only variation left is taking per-engine
  maxima instead of the sum, and 25.5 % still never reaches a 90 % enter threshold. Cheap but
  ineffective. **(3) Accept the blindness and say so.** The memory arm reads whole-machine totals, so
  any process that pushes host usage past the threshold fires it — including this app's own sidecar on
  a machine with little headroom — but on this box the measured vision peak was 77 % physical / 67 %
  commit, below the 90 % defaults, so it does not fire for this workload here. The uncovered case is a
  GPU-heavy, low-host-memory workload (a game, an external renderer) that also stays under the memory
  thresholds. Documenting that limit is the honest baseline; `03 §5` now records it, and
  `gpu_monitored` still promises only that the counters were read, not that they see every workload.

### Acceptance gates not yet passed

- **Code-signing certificate.** Owner: maintainer. Status: the NSIS installer stays unsigned;
  `03 §11b` is the authority and the vendor path (SignPath / Azure Trusted Signing / Certum) is still
  undecided. Only the updater `.sig` is signed today (`.github/workflows/release.yml`).
- **Gate A was never closed as a tag.** Owner: maintainer. Status: `v0.4.3`/`v0.4.4` do not exist, so
  two items that waited on Gate A are unresolved: the P6 optional per-stage candidate cap
  (archive line 1110 — counts are recorded per turn on the terminal `done` event, no numeric gate
  stated) and the P4 eval metric conventions (`crates/harness/src/eval/report.rs:344-346` — printed in
  the report, not ratified). Confirm, or state that neither is wanted.
- **G6 live Telegram test send.** Owner: maintainer. Status: needs an explicitly approved recipient;
  no live send has been made or authorized.
- **Separate-machine HTTP authentication and interactive Settings acceptance (configurable bind).**
  Owner: maintainer. Status: only same-host runs exist; the local credential was seeded rather than
  created through the UI, and no cross-machine authentication has completed
  (`specs/archive/05_BUILD_REVIEW.v0.4.2.md:848-855`).
- **Before-network-release evidence set.** Owner: maintainer. Status: still unrecorded from a
  cross-machine run — real separate-machine HTTP authentication, local MCP, restart, disable/enable,
  Ask cancellation and inference bind evidence (archive line 1297).
- **Before-automation-acceptance set.** Owner: maintainer. Status: still needs a user-selected test
  folder, an installed model and an explicitly approved Telegram destination; no fabricated receipts
  or private-history defaults.
- **Product acceptance on diverse setups, not one personal score.** Owner: maintainer. Status:
  standing criterion; no diverse-setups acceptance is recorded, and implementation verification stays
  in `05`.
- **Real installed-model report quality.** Owner: maintainer. Status: never accepted on a real
  installed model with real history; engineering tests are not product acceptance.
- **Slow / unavailable-folder native acceptance.** Owner: maintainer. Status: durable intents are
  implemented, but no native run has checked the behaviour (OS file operations can finish after async
  cancellation).
- **#58 Live multi-DPI / secondary-monitor `target_rect` acceptance.** Owner: maintainer. Status:
  status unverified: the repo holds no record that the manual multi-monitor, mixed-DPI run was made
  before background/system suppression is relied on.
- **External-agent memory API gates.** Owner: maintainer. Status: native Settings interaction
  (read-token controls) was blocked in SSH Session 0 (no WebView2 renderer) and is not passed;
  separate-machine MCP → Windows app traversal timed out under Windows' default inbound block with no
  firewall/port-proxy workaround. Remote report generation/retry/delivery stay excluded by scope.
- **Website source absent; external privacy-copy review.** Owner: maintainer. Status: the website is
  not in this repository, so the review remains open.
- **Sparse-content sampling caveat.** Owner: maintainer. Status: standing — sparse content can need a
  larger frame budget and must never be read as proof that a window had no data.

### Engineering hardening and known defects

- **Host gate environment: the default target's API tests cannot create temporary directories
  (2026-11-10).** Owner: maintainer (host). `crates/api/tests/http_api.rs:814,1996` reproducibly
  fail with `PermissionDenied` (Win32 code 5) under
  `C:/Users/nicol/Documents/GitHub/screensearch/target`. The same tests pass from the external
  control tree (58 passed, 0 failed). Copying each executable both ways reproduces the difference:
  the executable in the repository target fails, its copy outside that target passes, independent
  of working directory or a fresh `TEMP` directory. The binaries themselves have different build
  hashes; the two-way copy experiment, not equal file sizes, establishes the location effect.
  The cause is unknown. No test, timeout, assertion or host security setting was changed.
  **Verified workaround:** set
  `CARGO_TARGET_DIR=C:/Users/nicol/screensearch-evidence/0.4.6/target`.
  The full workspace gate then passes. This is environment evidence, not a product fix.
- **#91 Monitor hot-unplug mid-session stalls capture silently.** Owner: agent. Status: still open and
  out of scope for 0.4.5 by maintainer decision; no display-topology handling exists (no
  `WM_DISPLAYCHANGE` handling in `crates/capture`); sessions make the stall visible but silent data
  loss remains possible (`UI_REFERENCE.md:234`).
  - **2026-11-10 (0.4.6 stabilisation run, item 8): blocked on spec silence, no code change.** The
    0.4.6 queue asked for this row to be reproduced in a test seam and closed. Reading the row, the
    `03` capture sections and the cited `UI_REFERENCE.md:234` line shows the specs prescribe no
    behaviour for a topology change: `03` has no sentence on hot-plug, unplug, re-enumeration, capture
    restart or a monitor-level capture state. Its nearest sentences are the `CaptureSource` shape
    (`:64-71`), "one frame per monitor" for `capture_now` (`:787-791`), `capture.monitors`
    (`:1791`), the corrupt-frame skip (`:2462`) and the multi-monitor v1.0 DoD line (`:2468`).
    `UI_REFERENCE.md:234` requires only "an unplugged monitor degrades honestly" and states in the
    same cell that `#91` stays out of scope. Implementing a trigger, recovery policy or status flip
    here would invent a product decision, so the item stops and asks.
  - **#91 question (blocks implementation).** Which behaviour is required when the display topology
    changes mid-session? Each of the following is currently unspecified and must be decided before
    code:
    1. **Trigger.** Is a change detected by `WM_DISPLAYCHANGE`/`WM_DEVICECHANGE` on a message-only
       window in `crates/capture`, by the WGC `GraphicsCaptureItem.Closed` event per monitor, or by
       both? (A frame-timeout watchdog is not admissible: `03 §7f.2` says absent frames cannot prove
       inactivity, and limits interruption records to observed start/stop and worker errors.)
    2. **Capture action.** On a change, must the worker re-enumerate and recreate sessions for the
       surviving monitors, stop the loop and let the kernel restart it, or only report and leave
       recovery to the user's manual STOP/START (today's two-click path)?
    3. **Status.** Which `ComponentStatus` must `readiness.capture` hold while the topology is
       unresolved (`error`, or `unavailable` as for "no capturable monitor"), and must `/v1/health`
       stop reporting `capturing:true` (it currently reflects handle presence only,
       `crates/kernel/src/lib.rs:958-961`)?
    4. **UI state.** `UI_REFERENCE.md:234` requires only "degrades honestly": is that a StatusRail
       chip plus tray error glyph plus a toast naming the missing display, or something else, and does
       the Settings · Capture "Paused" line (`ui/src/routes/settings/Capture.tsx:243`) participate?
    5. **Re-indexing.** `monitor_index` is OS enumeration order (`crates/capture/src/monitors.rs:69`)
       and is persisted in `frames.monitor_index`; `capture.monitors` stores indices. After
       re-enumeration, does a saved index follow the physical display, or stay positional (today's
       behaviour, which can silently capture a different display)?
    6. **Replug.** Does capture resume automatically when the display returns, or does recovery stay a
       user action?
    The answer belongs in `03` as the normative sentence this row lacks; then `#91` can be un-deferred.
  - **Reproduction seam (identified, not committed).** A `FakeCapture` whose `next_frame()` never
    yields reproduces the *user-visible* stall through the existing kernel factory seam
    (`crates/kernel/src/lib.rs:661-664`, tests at `crates/kernel/tests/pipeline.rs:28-58`): readiness
    stays `Ready` and `is_capturing()` stays true while nothing is stored. It cannot verify a fix, and
    a committed test asserting the stall would encode the very behaviour no spec authorises, so this
    run left it as the reproduction recipe. The capture-crate cause has no seam at all:
    `monitors::enumerate()` is called directly from `crates/capture/src/wgc.rs:108`, and
    `MonitorState::new` needs a real `HMONITOR` (`:155`).
  - **2026-12-07: answered by `03 §7k` (A159, approved 2026-12-06); implemented in PR #189 (`06`
    #159).** A supervisor rebuilds the capture source on positive evidence: loop `SourceShutdown`, a
    loop-task panic, a display-topology change (`WM_DISPLAYCHANGE` on a hidden top-level window,
    debounced 2 s, or `GraphicsCaptureItem.Closed`) and, by the 2026-12-07 ruling, a stall confirmed
    by a frame-pool liveness probe (`capture.stall_rebuild_secs`). Backoff runs from 2 s doubling to
    300 s; readiness shows `recovering (attempt n)`; there is one error toast and one recovery toast
    per episode; a stop cancels. An explicit monitor selection plus a changed display set halts with
    an error until the user re-selects (Q5/Q6: positional indices stay; replug recovery is the
    user's re-selection). The own-window skip is per monitor. `§7f.2` bars reporting inferred
    inactivity, not recovery: a rebuild records an observed `worker_error`, closed by the next
    start. Not yet verified on real hardware (`05`).
- **`06` #116 An Ask turn whose provider never answers stays open indefinitely.** Owner: P6 (the
  `06` patch-plan row; this is not the session-model `#116` listed under `#112 / #116 / #117`).
  Status: open, and **blocked on a spec decision** as of 2026-11-10 (`0.4.6` stabilisation run,
  item 2). The surviving non-terminal path was confirmed from the source at this base; no code
  changed, because closing it needs a bound the specs do not give.
  - **Confirmed at this base.** `answer_provider()` returns `Some` whenever the slot is filled
    (`crates/kernel/src/lib.rs:1351`, `:1364-1366`), `crates/kernel/src/ask.rs:136-139` only rejects
    `None`, the turn is persisted before generation (`ask.rs:202-215`), and the forwarder's whole
    wait is a two-arm `select!` on the consumer's closure and `prx.recv()`
    (`crates/kernel/src/ask.rs:466-476`) with no elapsed-time arm; its only timeout is the 250 ms
    cancel grace (`crates/kernel/src/ask.rs:636`). With no answer weights,
    `AnswerSidecar::ensure_spec` enters the first-use download
    (`crates/inference/src/answer.rs:94-113` then `crates/inference/src/download.rs:773-782`),
    whose total time is unbounded (only a 180 s no-bytes stall and the 15 s/30 s fetch timeouts
    bound it), so no delta and no terminal event reach the turn. The 30 s connect and 30 s
    per-chunk idle timeouts apply only after the streaming request starts
    (`crates/inference/src/client.rs:32-33`, `:305-326`). The UI phase changes only on
    `done`/`error`, so it stays `streaming` (`ui/src/lib/ipc/useAskConversation.ts:111-119`).
  - **Already correct and reusable.** A provider task `Err` becomes an `error` delta; a provider
    `Error` delta is forwarded and nothing is persisted; `Stop` produces the documented failed
    state plus the persisted NULL row. `docs/API.md` (terminal `error`, 503 with no answer model),
    `03 §7i.4` (answer NULL on failure) and `UI_REFERENCE.md:229` (a failed turn keeps the question
    with a retry) agree with each other, so this is not a `06` contradiction: the gap is the
    missing bound. One latent path is worth fixing with the same change: a provider that returns
    `Ok` after zero deltas makes the forwarder synthesize `Citations` + `Done` and persist an empty
    answer (`crates/kernel/src/ask.rs:543-616`). It is unreachable today because the only
    production provider always sends a terminal delta first, and a new deadline arm must not make
    "no delta" mean success.
  - **`06` #116 question (blocks implementation).** When a turn's provider produces no delta, what
    bound makes the turn terminal? `03 §7i` defines no turn deadline, and `§7c` says the 30 s
    header deadline is not a body deadline, so long Ask responses can stay open by design.
    (a) May an Ask start the first-use answer-model download, or must it fail before the turn with
    `no_answer_model` / a terminal `error` delta until "Load answer model" has run?
    (b) If a first-delta (first-token) deadline is required, what is its value?
    (c) Does it start at turn creation, therefore covering a legitimate multi-GB model download, or
    only once the model is resident?
    `03 §8` requires thresholds to be settings and never hardcoded, and the Settings key set is a
    closed 26-key ceiling, so a new threshold also needs a disposition (`file-only` in
    `advanced.toml`) or a key-set amendment. Answer (a) to (c) and name the threshold's home, then
    the forwarder's third `select!` arm (or the pre-turn failure) can be implemented and tested.
- **e2e capture test fails on `main`.** Owner: agent. Status: `src-tauri/tests/e2e_capture.rs` is
  `#[ignore]`d, and on a real desktop it fails at `assert_eq!(frame.raw_text, frame.content_text)`
  (`:108-113`); it fails identically on unmodified `main`. Decide whether the chrome filter makes the
  two texts differ by design, then correct the assertion or the code. Not to be deleted before that is
  known.
- **Review nits never changed.** Owner: agent (next owner of each file). Status: three kernel settings
  tests are vacuous (`crates/kernel/tests/settings.rs:24,523,1120`); `ssv2c-rebuild` resolves image
  paths against the copied DB's folder (`crates/rebuild/src/lib.rs:546-556`); the harness ignores an
  empty terminal `citations` event (`crates/harness/src/eval/client.rs:113-120`) and cannot match
  non-ASCII reference text, because SQLite's `lower()` is ASCII-only
  (`crates/harness/src/eval/facts.rs:298-300`).
- **`advanced.toml` provenance is honest only until the first rewrite.** Owner: agent. Status: the
  one-shot rewrite still writes every effective value back (`crates/kernel/src/settings.rs:510-517`),
  so from the next start every key reads "from the file"; keep Settings · Advanced read-only and do not
  promise per-key override flags until the rewrite keeps only user-set keys.
- **#124 A lane's setup failure is cleared by lane, not by model.** Owner: agent. Status: valid narrow
  race needing overlapping tier switches on one lane (`crates/kernel/src/lib.rs:1585`); fix is to
  remember the failed model id per lane and clear only on a matching `SidecarStatus.model`, plus a
  late-`Ready` kernel test.
- **#96 The API-selected sidecar asset is downloaded unverified.** Owner: agent. Status: `GithubAsset`
  parses only `name` and `browser_download_url` (`crates/inference/src/download.rs:181-185`), so only the
  pinned fallback carries a digest; defence-in-depth hardening for the next inference change.
- **#95 UIA spawn vs concurrent settings-save residual race.** Owner: agent. Status: accepted,
  not human-reachable two-save micro-race; self-heals on the next save (`src-tauri/src/lib.rs:2755-2756,
  2807-2817`). Revisit only if it proves reachable.
- **#123 Setup chip truncates its stage text at rail width.** Owner: agent. Status: unchanged
  (`ui/src/components/domain/SetupIndicator.tsx:44-46,56`); the width cap is now a deliberate
  stable-width rule per `UI_REFERENCE §8`, so a fix must work inside that contract.
- **#94 No in-app retry after a failed first bootstrap.** Owner: maintainer. Status: engine and
  embeddings failure copy still says restart (`ui/src/lib/setup.ts:100-101`), and "Try again" only
  refetches the snapshot; re-running a failed engine step without restart is unbuilt.
- **TelegramSnapshot has two parse contracts.** Owner: agent. Status: the dispatch loop still
  deserializes per receipt and hard-errors an unparseable payload (`src-tauri/src/memory.rs:2295-2301`)
  while `redirect_stale_telegram_deliveries` guards the same parse with `continue`
  (`src-tauri/src/memory.rs:708-712`); share one contract.
- **Agent readings the maintainer may override.** Owner: agent. Status: all still accurate in code —
  a missing note has no canonical identity, so case-only spellings get different fallback keys
  (`src-tauri/src/promotion.rs:152-163`); a legacy spelling-keyed ownership row becomes unreachable once
  the output folder is respelled; a week with raw evidence but no saved dailies is refused with
  `GENERATION_FAILED`; weekly citation syntax is unspecified, so a bare whole number counts as a
  citation (`crates/kernel/src/reports.rs:1063-1069`); a consumed day rewritten by a linked revision
  renders as a plain-text date in `Index.md`; daily and weekly zones are independent but the weekly
  engine matches saved dailies by exact zone string, so different selections can leave days uncovered
  (the UI warns).
- **#82 `jobs.kind` has no `CHECK` constraint.** Owner: agent. Status: optional hardening, never built;
  adding it is its own baseline edit + `schema_version` bump (`03 §4` DDL comment,
  `crates/store/src/schema.rs:223-226`).
- **#89 v1-API scope residuals.** Owner: agent. Status: all three still deferred — export is JSON-only
  (`crates/api/src/export.rs:177-195`), there is no per-request rate limiting (only the 64-connection cap
  and 30 s header deadline), and the export cursor still scans by id from 0.
- **#109 `browser_url` is dormant in production capture.** Owner: agent. Status: still
  `browser_url: None` (`crates/kernel/src/capture_loop.rs:159-160`); the browser-domain refinements and
  the browser-ai domain match stay dormant until a UIA address-bar read lands, which also gates the
  sharpening half of #116(b).
- **#106 NavRail ghost/duplication (WebView2 compositor).** Owner: agent. Status: upstream artifact;
  the CSS mitigation is shipped and must be kept (`ui/src/components/shell/NavRail.tsx:106-113`,
  `ui/src/components/shell/AppShell.tsx:33-36`). Flip only on a runtime fix or a durable field
  confirmation.
- **#112 / #116 / #117 Accepted session-model limitations.** Owner: agent. Status: (a) same-tool
  instances still fold into one track; (b) `browser-ai` is a single taxonomy id, gated on #109; (c)
  merged-handoff interior splits, spinner ambiguity and thin-overlap evidence are unchanged;
  foreground-only diff-gated capture cannot represent concurrent AI agents. Re-verify on every newly
  labelled day.
- **#113 Anchorless-focus density gate.** Owner: agent. Status: live at 30 fph
  (`crates/traits/src/sessions.rs:19`, `crates/sessions/src/segmenter.rs:440-448`); the owed
  sparse-legitimate false-suppression check on a fresh labelled day is still outstanding.
- **#115 Ground truth from the capture, not recall; non-work fullscreen is uncapturable.** Owner:
  agent. Status: digest-first labelling is standard practice; a non-work category still needs a
  taxonomy entry plus fullscreen-surviving capture.
- **Development dependency advisories.** Owner: maintainer. Status: no recorded re-audit since
  2026-09-09 and the lockfile still pins the four named packages (`ui/package-lock.json`); one re-audit
  under a separate approval is the decisive check (js-yaml 4.3.2 may already be the fixed version).
- **`braces` 3.0.3 build-tool advisory.** Owner: maintainer. Status: upstream has no patched release
  (GHSA-vfj7-8cjw-p6xm, via `chokidar` → `micromatch` → `fast-glob` → `tailwindcss`,
  `ui/package-lock.json:2218`); keep globs fixed in `ui/tailwind.config.js`, reassess on an upstream
  patch or before accepting untrusted build patterns.
- **Regression suite is not in CI.** Owner: maintainer. Status: `ui/test/` holds 26 Node tests but CI
  runs UI lint and build only, so the suite is unit-level protection that no pipeline enforces.

- **#46 residual orphaned-writer risk on the hf-hub single-stream fallback.** Owner: agent. Status:
  mostly resolved — the chunked path awaits its chunks inside the watchdog task and is abort-safe
  (`crates/inference/src/download.rs:1391-1414`); the range-less-server fallback still uses hf-hub
  with bounded mitigations. A cancellable owned chunker for that path remains a larger deferred change.
- **#72 60-frame host-RAM retest on a current bundled build** (`06` #15, #169). Owner: agent.
  Status: **retest done 2026-12-07 on build 12629 only** (the installed build; `05` U7). The vision
  sidecar grew 180.9 MB per request with default flags; the growth is llama-server's host-RAM prompt
  cache (`--cache-ram`, default 8192 MiB), not an unbounded leak, and `--cache-ram 0` flattens it
  (1.0 MB per request over 120 requests, same speed). The vision lane now launches with `--cache-ram
  0` when the binary lists the flag (`06` #15, `03 §6`). The newest release, the fallback `b11739`
  and the CUDA build were not measured (new entry below). The recycle valve stays active.

### Standalone deliverable (Your-Universe, not product code)

`Your-Universe/` is a separate Three.js viewer built against the same export shape; it touches no
crate, schema, IPC or UI. Its gate failures were documented in `05` and `08` as recorded here, and the
measurements behind them are in `Your-Universe/ITERATIONS.md`.

- **fps bench gate.** Owner: Your-Universe owner. Status: the gate did not pass in cycle 21 — a
  recurring 1.0-1.1 s tail frame, and `p1LowFps` regressed from 169.5 to 41.7 with the crowd and asset
  pass, against a floor of 55 (desktop). Not waived; the deliverable ships with the regression recorded.
- **Draw-call line.** Owner: Your-Universe owner. Status: the header still says under 80 calls, while
  the committed tree re-measured over HTTP at 1600x900, hour 17, awake reports 101 with the asset fleet,
  95 with `?post=0` and 55 with `?noassets=1`. No cycle restated the call budget, so the header and the
  measurement disagree until one of them is corrected.
- **Triangle peak.** Owner: Your-Universe owner. Status: bench-time peaks of 393k-398k triangles were
  measured against the 390k line (the committed snapshot `4c7fbea`, with the modelled fleet on,
  re-measures 388,884 of 400,000, so the shipped assembly is under the 400k cap while the recorded
  peaks were not).
- **Violet dream watch item.** Owner: Your-Universe owner. Status: the dream night sky sits at 5.5-5.6
  percent of frame against the watch target; recorded, not tuned.
- **No human visual pass.** Owner: maintainer. Status: the build has only ever been judged by pixel
  measurement plus written verdicts; nobody has looked at the final frames on a real display.
- **Green wave stays on after its session ends** (PR #173 review). Owner: Your-Universe owner.
  Status: valid, fix not yet shipped. `agents.mjs` gates the wave on `longestSessionBefore(t)`, which
  returns the longest session that *started* by `t` rather than the one open at `t`; over the shipped
  sample that leaves the wave on and the 1.28 avenue multiplier engaged for 472 of 892 sampled minutes
  (52.9 percent) with no session open, against a comment that says "still open at tData". The fix is
  one swap: `activeSessionAt(t)` is already on the model, so the gate becomes `!!active && active.q >= 0`
  and `safeLongest` loses its only caller (the `safeLongest(tData)` in the green-wave gate, line 4969 at
  the merge commit), leaving it dead and due for deletion in the same
  change. Expiry: this lands with the owner loop's snapshot commit of its uncommitted `src/` work;
  **drop this row when that commit carries it**. It cannot be committed on its own because `index.html`
  is generated by `tools/assemble.mjs` from the working-tree `src/`, so a fix committed from a clean
  tree would be reverted by the loop's next commit of files that never contained it.
- **Dream cards survive an export reload** (PR #173 review). Owner: Your-Universe owner. Status: valid,
  fix not yet shipped. `dream.mjs` owns the `.dream-card` nodes and their click handlers in an internal
  `cards` array, and `hideCards()` is not part of the returned API, so `install()` in `main.mjs` can
  only dispose the Three.js group: loading another export while hypotheses are showing leaves the old
  cards in `#cards`, bound to the discarded dream, and the next waking exceeds the two-card limit. The
  fix is two lines there or three here: add `clearCards: hideCards` to `dream.mjs`'s return object, then
  call `dream.clearCards()` in `install()` next to `disposeGroup(dream ? dream.group : null)` and before
  `dream = null`. Expiry: same trigger and same reason as the row above.
- **The startup sample replaces an export imported during the asset wait** (PR #173 review, round
  three). Owner: Your-Universe owner. Status: valid, proved from the committed call order, fix not
  shipped. `main.mjs` starts with `wireInput(); boot();`, so a drop is handled while `boot()`'s own
  `Promise.all([fetchSample(), loadAssets()])` is still waiting, up to the 8000 ms pack deadline.
  `loadExport()` installs the user's district, and the callback then calls `install(next)` with the
  sample regardless. Because `install()` begins by disposing the world, agent and dream groups and
  nulling them, that second call does not overwrite a field: it throws away the district the user just
  imported, and their history is gone without a message. The fix is a module-level
  `let userModel = null`, set to `next` in `loadExport()` after `usable()` passes, then one guard in
  the `boot()` callback around **both** the sample `install(next)` and the portrait-phone
  `rig.setTier('block', false)`, which was chosen for the sample's framing and must not be applied over
  the user's own district. The block after the guard (the declutter interval, the animation loop, the
  cache registration and the bench timeout) must still run, so the guard wraps those two statements
  rather than returning early. Expiry: same trigger as the two rows above, the loop's snapshot commit.
- **The replaced world's shadow render target is never disposed** (PR #173 review, round four). Owner:
  Your-Universe owner. Status: valid, proved from ownership, fix not shipped. `world.mjs` adds the sun
  to the group `install()` disposes (`group.add(sun)`), and `disposeGroup` traverses that group, but it
  returns for any object with no material, and a `DirectionalLight` has none: `sun.shadow.map` survives
  the only thing that referenced it, and removing the light from the scene does not release the GPU
  allocation. Importing another export therefore costs one shadow target on desktop with shadows on,
  accumulating per import until the page unloads. Two shapes, both already available: a light branch in
  `disposeGroup` (`if (object.isLight && object.shadow && object.shadow.map) { object.shadow.map.dispose();
  object.shadow.map = null; }`) placed before the material return, which also covers any other light
  that ever carries a map, or one call in `install()` before `disposeGroup(world ? world.group : null)`
  through `world.lights.setShadowMapSize(0)`, which already disposes and nulls the map
  (line 10353 at the merge commit). Prefer the first: it keeps the rule that a disposed group releases everything it
  owns, instead of requiring each caller to remember the lights. Expiry: same trigger as the three rows
  above, the loop's snapshot commit.


- **City track: no dreaming** (2026-11-14). Owner: Your-Universe owner; design decisions: maintainer.
  Status: the dream is a core feature of the brief, modelled on OpenClaw's dreaming, and the city
  track (Blender, Unity, Unreal, Godot, all outside this repository) implements none of it: no night
  consolidation, no hypotheses at waking, no diary. Localtime's `dream.mjs` is the only version and
  has no phases, ranking or diary. The requirement and the open design points are in `05` under
  2026-11-14. Blocked on the city reading the ScreenSearch export.
- **City track: repository districts missing** (2026-11-14). Owner: Your-Universe owner. Status: the
  Blender city has no per-repository district and the ten `tower_repo_*` assets are rejected (office
  look); the feature exists only in the frozen procedural cities, with hard-coded commit counts.
- **City track: street-level assets** (2026-11-14). Owner: Your-Universe owner. Status: the Unity
  street view uses box walkers and primitive vehicles next to kit facades; kit people and vehicles
  exist as FBX in `youruniverse-assets` but are not wired in.
- **City track: no physical device run** (2026-11-14). Owner: maintainer. Status: only the x86_64
  emulator has drawn the scene; fps on a real arm64 phone is unknown, and shadows were cut to one
  cascade for the city to load.
- **City track: no ScreenSearch data** (2026-11-14). Owner: Your-Universe owner. Status: nothing in
  the city track reads the ScreenSearch export.
- **City track: Unreal and Godot frozen** (2026-11-14). Owner: maintainer. Status: 261 commits across
  two engines with no port of the Blender city; keep or drop is undecided.
- **City track: city edge, portrait framing, day cycle** (2026-11-14). Owner: Your-Universe owner.
  Status: the city is surrounded by a plain meadow, close to the owner's "nothing rural" rule; the
  Blender city scene has no portrait framing and no day and night cycle.

## 2026-11-20 — Off-arc: synthetic-dataset scale in the dev-only `evalfixture`

**Question (spec silent).** Neither `02` nor `03` defines a synthetic-dataset tool beyond the
committed P4/P5/P6 fixture, and the repository has no approved arc past 0.4.5. The maintainer asked
for a tool that builds **large** synthetic datasets for testing, and in this session chose: extend
`crates/evalfixture` (not a new generic generator or a DSH tool), generate ScreenSearch history, and
go past the then-current caps (52 weeks, 10,000 frames/week, fixed 2026-09-07 start).

**Resolution (owner: maintainer; requested 2026-11-20).** `ssv2c-evalfixture gen` keeps the
production-Store-writer path and a byte-identical default fixture, and gains
`--start <Monday on or after 1970-01-05>`, `--weeks` 1-1040, `--frames-per-week` 2-50,000, guarded
by a 2,000,000-frame ceiling per fixture (~3 h / ~18 GB at the measured rate). The read-back digest
streams page by page so memory stays bounded, and model work is bounded by `--no-embeddings` /
`--embed-frames <n>` (embed-all remains the default only up to 20,000 frames). Dev-only: no schema,
settings, IPC or shipped-runtime change.

## 2026-11-21 — Off-arc: `evalfixture` personas and JSON export (dev-only)

**Question (spec silent; one contradiction).** Neither `02` nor `03` defines synthetic personas
or a JSON export, and the repository has no approved arc past 0.4.5; the maintainer asked for
both as an off-arc extension of the dev-only `evalfixture` crate. The brief's environment axis
asked for "all three OS flavours" (Windows/macOS/Linux), which contradicts the product's hard
Windows-only rule (`CLAUDE.md`) and the maintainer's in-session correction of 2026-11-21 ("It's
a windows only app RTFM").

**Resolution (owner: maintainer; requested 2026-11-21).**

- Personas are **data definitions**: `crates/evalfixture/src/gen/personas/` holds three files of
  `Persona { .. }` literals plus shared localized label packs. A definition sets who (occupation,
  age band, invented name, employer or none), environment (language and locale, country, fixed
  UTC offset, one or two monitors), Windows tools (apps with `app_hint` stems, sites, file types,
  folders), rhythm (a cycle of weekday patterns so shifts/part-time/weekends are data, the active
  window, a daily nap, national holidays and whole vacation weeks) and content (contexts with
  week ranges that encode started/dropped/resumed work, documents, searches, media). Adding a
  persona later is one literal, no new Rust logic; `gen/life.rs` plans the timeline and
  `gen/render.rs` draws the screens generically from the data.
- The catalogue is 33 personas across 14 languages and 25 countries; 29 are non-technical lives
  (no terminal, no code editor, no code host). **Every persona is a Windows desktop user**: the
  OS axis was removed after the correction above, and the persisted `os` is always `"windows"`.
  The brief's "all three OS flavours" coverage is deliberately dropped as contradictory with
  product scope; the catalogue varies the other axes instead.
- CLI: `gen --persona <id>`, `gen --persona random` (picked from the seed) and
  `gen --list-personas` (`id<TAB>description`, one line each). Without `--persona` the pinned
  default fixture is unchanged (committed digest `69dac6e6...`); the same seed and persona print
  the same digest, and another persona produces different frames, apps and text.
- `export --db <path> --out <file.json>` writes one plain UTF-8 JSON file (persona, range,
  projects, sessions with apps/titles/word fragments, per-day activity): no SQLite, no vectors,
  no images, no full captured text. The same database always produces a byte-identical file, and
  the project-grouping rule, timestamps and word rules are documented in `docs/TESTING.md`.
- The persona identity is persisted in the `evalfixture.persona` settings key; a fixture
  generated without `--persona` writes no such key and exports with the documented
  `northwind-tech` identity. Dev-only: no schema, settings, IPC, runtime or network change, and
  nothing outside the dev-only crate.

## 2026-12-06 — Reliability arc: spec-silent points (decided 2026-12-06/07; see each point)

Found while drafting the SPEC units of `docs/kickoffs/RELIABILITY-2026-12.md`. Each point is
silent in `02`/`03`; none was guessed in code. Proposals are in `06` (#157–#168).

1. **Windows session end.** `03 §7d` defines quit (tray menu, or window close with close-to-tray
   off) as a clean shutdown but says nothing about sign-out, restart or power-off. Production log
   gaps were all power-offs (step 1, `05`). Question: should `WM_ENDSESSION` run the graceful
   shutdown, and within what budget? → `06` #168.
   **Resolved** by `06` #168 (PR #189). `03 §7d` "Session end" now specifies it:
   `WM_QUERYENDSESSION` is answered yes; a confirmed `WM_ENDSESSION` (including Restart Manager
   `ENDSESSION_CLOSEAPP`) runs the one graceful shutdown under `SESSION_END_BUDGET_MS = 4000`; the
   run marker is cleared only when the shutdown completed; the log is always flushed; a shutdown
   block reason is held only while a Telegram send is in flight. The handler ends the process itself
   after flushing. The 4 s worst case is not measured (new entry below).
2. **On-demand vision vs `embed_text` priority.** The code gives on-demand vision priority 10 and
   cites `03 §5`, but `§5` only says "`embed_text` (priority normal)" (`03:579`). Question: which
   lane is claimed first when both are queued? → `06` #161 / A161.
   **Resolved** by `06` #161 (PR #189). `03 §5` now names the ladder as kernel constants:
   `PRIO_EMBED_TEXT = 20` > `PRIO_VISION_ONDEMAND = 10` > 0 for every background kind, so a fresh
   frame becomes searchable before any vision backlog, including an explicit range request.
   `session_summarize` is claimed only in a second claim step when nothing else is claimable (`06`
   #162, ruled 2026-12-07). Existing priority-0 `embed_text` rows still drain.
3. **A failed scheduled week is a missed week.** This rule (PR #140) is recorded only in
   `specs/archive/07_KNOWN_GAPS.v0.4.2.md:16-26`, never in `03 §8e`; its edge cases (a)–(d) are
   still open. Question: write it into `§8e`, and does it hold once automatic retry exists? →
   `06` #157 / A157 (d).
   **Partly resolved** by `06` #157 (PR #189). `03 §8e` now carries the rule with A157 (a)–(e): a
   FAILED scheduled week counts as missed only when it is terminal, i.e. no automatic retry is
   pending (`191a462`; `docs/API.md`). Case (d) (does a recorded missed week stay after a later
   successful regeneration?) remains open, and R5 (listing terminally FAILED scheduled days in
   `missed_windows`) stays deferred as approved.
4. **Reasoning in report passes.** `03 §8b`/`§8c` budget report passes in tokens but do not say
   whether a reasoning model may think inside them; both registry answer models reason and the
   reasoning shares the 2048-token reply budget. Question: request reasoning off per pass? →
   `06` #160 / A160 (decision T).
   **Resolved** by `06` #160 (PR #189), with a deviation ruled 2026-12-07. Measured on llama.cpp
   build 12629 with the Quality answer model: the per-request switches
   (`chat_template_kwargs.enable_thinking=false`, `reasoning_effort`, `reasoning_budget`,
   `thinking_budget_tokens`) are ignored, and a 2048- or 4096-token reply is spent entirely on
   reasoning. Report passes therefore append a closed, non-empty `<think>` assistant prefill when
   the loaded template contains `<think>` (`GET /props`, read once per spawn). `03 §8b` records the
   mechanism; reasoning text never counts as summary text. The Default tier is not measured (new
   entry below).

**Resolved in this arc, recorded elsewhere:** crash tracing (panic hook, unclean-exit marker, log
retention) was spec-silent and is now normative in `03 §9`/`§6`, merged in #185 (`06` #155). Shutdown
cancellation of a report run was not silent: `03 §8c` already requires the run to return to
queued; the code is fixed in PR #187 (U2, `fix/memory-pipeline-visibility`).

## 2026-12-07 — Reliability arc part 2: readings and new gaps

Recorded while implementing `06` #154–#168 on `feat/reliability-arc-2` (PR #189,
`docs/kickoffs/RELIABILITY-2026-12-PART2.md`). Readings are how the code answers a point the spec
leaves open; gaps are open items with an owner.

### Readings (implemented; recorded so they are not re-asked)

- **Heartbeat tick lifetime (A158, trap 5).** The capture heartbeat tick runs for the kernel's
  whole life once started, with capture on or off: every 60 s it rolls the counter window and
  refreshes the `/v1/health` snapshot. Only its INFO log line needs capture intent. Owner: agent.
  Status: implemented (`snapshot_refreshes_while_capture_is_off`).
- **Stall accounting (A159, trap 7).** A frame or `unchanged` on any monitor resets the stall
  timer. Gated cycles (lock, own window, excluded app), cycles while locked or idle (input ≥ 60 s or
  unreadable), error-only cycles and an all-`no_frame` cycle with an `own_window` monitor neither
  count nor reset. A probe error counts as no frame. Owner: agent. Status: implemented.
- **Report coverage stamp edge (A160).** A run enqueued before the upgrade but generated after it
  has no `coverage_rule` stamp although its outcome follows the new rule, and re-delivering a legacy
  run adds the coverage-counts line, so the note bytes change while its frontmatter keeps no stamp.
  Owner: maintainer (accept or ask for a stamp at generation time). Status: open, low impact.
- **Automatic-retry ownership and receipts (A157).** Ownership is checked at due time only: a
  disable and re-enable before the due time with the same `schedule_id` keeps the retry; a
  cancelled retry is not revived by re-enabling. A FAILED attempt with a pending retry still
  records vault, index and Telegram skip receipts, as manual Retry does; a later success creates
  linked attempts. Retry timing follows the wall clock. Owner: agent. Status: implemented.
- **Legacy FAILED runs (A157).** Runs that failed before automatic retry existed carry no
  `auto_retry` and are not retried automatically (for example the production runs of 2026-12-02
  and 2026-12-03); manual Retry remains the path. Owner: maintainer. Status: by design.

### Gaps

- **No UI line for a pending automatic retry (A157).** The optional "Automatic retry n of 2 at
  HH:MM" line on a FAILED run was not added; the retry is visible only in the run payload
  (`auto_retry`) and the log. Owner: maintainer (UI decision). Status: open.
- **Insights are not re-armed after background summaries (A162, trap 18).** An idle stretch that
  begins with a session-summary backlog ends with insights stale: the insights producer takes its
  one pass per idle episode before the summaries land, and `upstream_busy` counts graph work and
  `session_embed` pending only, which is 0 before the summaries exist. `semantic_neighbour` and
  session-level insights catch up only at the next idle episode. Evidence: test
  `summary_backlog_and_insight_rearm` (`crates/kernel/src/session_summaries.rs`). Candidate fix
  (needs a decision): count pending `session_summarize` jobs and summary candidates in
  `upstream_busy`. Owner: maintainer. Status: open.
- **`advanced.toml` pins the old vision defaults (A161 U6.f).** `rewrite_advanced_config` writes
  every key when a load is dirty, so a profile that was ever rewritten pins every default of that
  time; the new `enrich.vision_batch_size = 200` and `enrich.vision_idle_enabled = true` do not
  reach it. A161 approved no migration. Owner: maintainer (hand edit, or a narrowly approved
  one-time rewrite). Status: open.
- **Deck Start/Stop follows readiness, not intent (A159).** `ui/src/routes/Deck.tsx` derives the
  button from readiness, so while capture is recovering or halted it shows Start, which is a no-op
  because intent is already on; the user must use the tray toggle (which reads intent) to stop.
  The fix needs capture intent over IPC (a binding change). Owner: agent, after a decision.
  Status: open.
- **A resolution change may rebuild capture twice (A159).** `WM_DISPLAYCHANGE` is debounced 2 s
  but `GraphicsCaptureItem.Closed` is not, so a change that raises both can log two
  `capture rebuilt` lines about 2 s apart. Harmless (topology rebuilds never back off and send no
  toast when they succeed) but noisy. Owner: agent. Status: open, not observed live yet.
- **Recovery toast after a rebuilt source that never delivers (A159).** "Recovered" means the
  rebuilt source answered a cycle, so a source that answers `no_frame` and later stalls again also
  sends "Capture recovered" before the next error. Asserted in `22c9f0d`. Owner: maintainer.
  Status: by the A159 definition; revisit if the soak shows toast noise.
- **Session-end budget not measured (#168).** By static count the graceful shutdown can exceed
  `SESSION_END_BUDGET_MS = 4000` (memory worker stop up to 5 s, an open Ask SSE drain up to about
  3 s, sidecar kill confirmation, run sequentially). When it runs out the marker stays and U1
  reports "previous run ended uncleanly … system restarted since". Owner: maintainer (the native
  check ends the Windows session). Status: open; the handler logs `elapsed_ms`.
- **Single-linkage chaining keeps one dominant thread (A163).** After hub suppression and the
  rules-versioned rebuild, a copy of the real database went from 1 thread (44 sessions) to 2
  (37 and 2); one thread still holds 37 of 39 sessions. That is chaining through mid-frequency
  entities, not hubs; the fixtures show the same (one thread each), so the A163 ">1 thread on the
  fixture" check was accepted as not met (2026-12-07). A chaining rule (for example a minimum
  shared-entity count or average linkage) is a separate decision. Owner: maintainer. Status: open.
- **Unbounded `graph_extract` rows (A166, Task 10d).** Done-job pruning (`03 §5`) exempts every
  `graph_extract` row, not only the checkpoint row A166 named. The backfill cursor is `MAX(frame_id)`
  over those rows (`graph_backfill_status` in `crates/store/src/graph.rs`), and
  `done_extract` / `ClusterProgress` compare their done count, so pruning any of them would
  re-extract history or re-trigger clustering. They grow by about one row per captured frame
  without bound; pruning frees mostly `embed_text` and `vision_tag` rows. Follow-up: move the
  cursor and the extract-done count to internal KV rows, then prune `graph_extract` like any other
  kind (code only, no schema change; needs its own approval). Owner: maintainer. Status: open.
- **Default-tier (Ministral) reasoning not measured (A160).** The Default answer model was not
  measured: its download was blocked in that session. Its template uses `[THINK]`, not `<think>`,
  so it gets no prefill; whether it reasons inside report passes, and how much of the 2048-token
  reply that takes, is unknown. The `/props` `chat_template` shape and the prefill's effect inside
  the app were not observed natively either. Owner: agent (native check). Status: open.
- **U7: newer and CUDA llama.cpp builds not measured (`06` #15, #169).** Only the installed build
  12629 was measured; the newest release, the fixed fallback `b11739` and the CUDA build were not,
  because their downloads were refused in that session. Per-process dedicated GPU memory was not
  sampled. A retest must name the build it validated. Owner: agent (measurement), maintainer (pin
  decision, `06` #169). Status: open.
- **PR #140 case (d) and R5 (A157).** Still open as approved: whether a recorded missed week stays
  after a later successful regeneration, and listing terminally FAILED scheduled days in
  `missed_windows`. Owner: maintainer. Status: deferred.
- **Block-reason skip.** Not taken: the Telegram block reason was implemented (#168), so there is
  no skip to record.
- **Thread-plan write hold above about 45,000 sessions (A166 "Bounded background writes").** The
  spec asks for the thread plan to be staged and switched in one short final transaction; it is
  still one writer transaction (atomic to readers). Ruled 2026-12-07: no code change, because the
  maintainer's database has 46 sessions. Measured on a release build with a file database:

  | Writer transaction | p50 | p99 | max |
  |---|---|---|---|
  | Thread plan, 20,000 sessions | 87.7 ms | 97.1 ms | 97.1 ms |
  | Capture behind it, n=200 | 73.8 ms | 82.6 ms | 84.3 ms |
  | Thread plan, 60,000 sessions | 307.8 ms | 313.7 ms | 313.7 ms |
  | Capture behind it, n=200 | 305.8 ms | 391.7 ms | 394.7 ms |
  | Done-job prune batch, 5,000 rows | 5.2 ms | | |
  | Capture transaction, idle writer | 0.5 ms | 1.2 ms | 2.7 ms |

  About 5 µs per session; the 250 ms bound is crossed near 45,000–50,000 sessions. If a database
  approaches about 30,000 sessions, the proposed fix is a diff-based apply that writes only changed
  threads and members (no TEMP tables). Other background writers were not measured (sized per
  unit or batch). Owner: maintainer. Status: open, met at current scale.
- **Low-disk degrade target (A166).** Spec-silent stopping point; **resolved** by ruling
  2026-12-07: while low on disk the sweep degrades the oldest screenshots, text kept, until free
  space reaches `storage.min_free_gb` + 1 GiB, then stops (`03 §8` row amended). Recorded here as
  decided.
- **"Capture never waits" in `03 §7e` and `§8c` (A166).** A166 amended only `§5` and `§7h.7`;
  **resolved** by ruling 2026-12-07: both now carry the bounded-wait wording.
- **#156 PDB identity not checked on a real release exe.** Panic records and a startup line log
  the exe's PDB GUID+age read from its CodeView record; the unit test runs on a dev test binary.
  Comparing the id logged by a `strip = true` release exe with `llvm-pdbutil dump --summary` of the
  published PDB is the open check. Owner: agent (native check). Status: open.

### Confirm items (maintainer)

These readings are implemented and await a yes/no; each is named in the PR description.

- A160 banner copy: `**Partial coverage:** {causes}.` naming the loss that occurred.
- A165: `03 §8` says `capture.uia_text_enabled` is read at startup (spec corrected to the code).
- #168: block reason held only while a Telegram send is in flight.
- A157: catch-up cap off-by-one (7 daily / 4 weekly most recent windows up to the cursor,
  DST-rounded).
- A164: a terminal title with no ` - ` is read whole as the directory.
- A163/A164: a rename that named a clusterer thread replaced by the re-plan is lost.
- A165: decay is measured from the opening time, so a level-6 opening saturates at 6.
