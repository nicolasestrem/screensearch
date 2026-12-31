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
`.v0.3.1.md`, `.v0.3.2.md`, `.v0.4.1.md`, `.v0.4.2.md`, `.v0.4.5.md`, `.v0.4.7.md` and `.v0.4.8.md` (ids preserved). Where another
spec cites a row that is not below, read it there.

The deferrals the 0.4.5 phases recorded against themselves (P2-P10 and the release QA, in the archive's
phase sections) are a separate ledger and are not repeated here. Re-checked on 2026-11-09, 57 of them
were still open, each with an owner in the archive; the ones still worth acting on include the P10
screenshot set held out of the PR because some cells carry live desktop text, the retained `Expander`
primitive and v1 icon set, the still-registered `get_insights` aggregate, and the promotion surface
that only Settings reaches. Promote any of them here when it enters an approved arc.

## Current arc

The 2026-12 report quality arc: Part 1 (`06` #173-#176, A167) was approved on 2026-12-30 and is built
on branch `report-quality-2026-12`; push, PR and merge wait for the maintainer. Its gaps are the last
section of this file. The 2026-11-09 throttle section ships in v0.4.7 and is archived;
the open items of the 2026-12 reliability arc are at the end of this file.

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

## 2026-12-07 — Reliability arc part 2: readings and new gaps

Recorded while implementing `06` #154–#168 on `feat/reliability-arc-2` (PR #189,
`docs/kickoffs/RELIABILITY-2026-12-PART2.md`). Readings are how the code answers a point the spec
leaves open; gaps are open items with an owner.

### Readings (implemented; recorded so they are not re-asked)

- **Report coverage stamp edge (A160).** A run enqueued before the upgrade but generated after it
  has no `coverage_rule` stamp although its outcome follows the new rule, and re-delivering a legacy
  run adds the coverage-counts line, so the note bytes change while its frontmatter keeps no stamp.
  Owner: maintainer (accept or ask for a stamp at generation time). Status: open, low impact.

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

### Updater dependency verification (`06` #172)

The maintainer must observe a signed old-to-new update installation on Windows before
shipping the updater dependency change; none has been observed. Windows CI build and
test passed on `3d10b14` (Actions run 52147796730), which does not exercise an update
installation.

## 2026-12-30: Report quality arc, gaps found while planning

- **An excluded app on another monitor is still captured.** Owner: maintainer. Status: open, outside
  this arc. The excluded-apps gate checks only the focused window (`crates/capture/src/lib.rs:569`),
  so an excluded app that is visible but not focused on another monitor is stored and searchable.
- **Capture stores the focused window's app and title on every monitor's frame.** Owner: maintainer.
  Status: open. The report repair stops trusting those labels (`06` #176); search, sessions, export
  and the graph still read them. Of 51,094 frames in the maintainer's database on 2026-12-30, 7,669
  carry a title from another monitor. A capture change needs its own approval.
- **Two windows named in the design cannot be checked.** Owner: none. Status: closed as not possible.
  The database holds no frames for 2026-10-25 and 2026-10-31; the oldest frame is from 2026-12-14.
- **The Default answer tier is not checked for report quality.** Owner: maintainer. Status: open. Only
  the Quality tier (Qwen3 4B) is installed on the maintainer's PC.
- **Three spec texts are out of step with the code.** Owner: agent. Status: closed.
  `01 §8` names v0.4.8 and the unreleased report repair, and `03 §8c` lists `SavedReport.daily_run_ids`;
  the headings text of `03 §8e` was already corrected in PR #200.

- **The built-in 4B model cannot sort screen text into decisions, open questions and next steps.**
  Owner: maintainer, Part 2 (a report writer from a model server on this PC). Status: open, limited by
  `06` A167 Q7. A checked quote proves the words were on screen, not that they are a decision. The
  single "Possible decisions and follow-ups" list lowers the claim; it does not make the items right.
- **A report can cite real frames and still leave out most of the day.** Owner: maintainer, with A167.
  Status: narrowed. Run 49 of the baseline did so and said nothing else happened (`06` A167). The
  PARTIAL rule does not catch it. The computed section now shows where the time went, and a window
  with its own group that the activity lines leave out keeps its first note.
- **Activity lines often cannot be promoted into the project note.** Owner: agent, Part 1 build. Status:
  fixed for new reports: code writes the headings. Promotion looks for a section named exactly
  `Activity`; 38 of 50 measured reports and 3 of 4 saved ones name it otherwise. Reports already saved
  are not rewritten, so theirs stay so.
- **Writing the Activity of a long window in parts is not measured.** Owner: agent, Part 1 build.
  Status: open. On a busy day the prototype cut 78 and 82 notes to fit one final pass (`06` A167).
  The change that should prevent it has not been tried on a real day.
- **A window with nothing but left-out captures fails instead of saying so.** Owner: agent. Status:
  decided 2026-12-30, built in PR #202. When every capture was the lock screen, the Windows shell or had no
  app, the run ended FAILED (`GENERATION_FAILED`), and a day that failed this way made its week PARTIAL.
  Maintainer's ruling: such a window says "nothing to report". It now ends NO_DATA and does not make its
  week PARTIAL (`06` #177; `03 §8c`, `§8e`).
- **A week with pruned days can read "0 frames sampled, 14 summarized".** Owner: maintainer. Status: open.
  `03 §8c` makes the count equal to the full frame-id list, which also holds the frames that pruned
  days recorded. Correct by that rule, confusing to read.
- **The insights read stops at 1,000 rows before the date filter.** Owner: agent. Status: fixed in PR #202.
  With more rows than that, an insight that belongs to the window could be missed. The limit now counts
  after the date filter. The read before it is bounded at 10,000 rows, because it shares the connection
  capture writes through.
- **An item can misread its own quote.** Owner: maintainer. Status: open. The check proves that the quote was
  on screen, not that the model read it right: in a hand check 3 of 43 items were wrong about who decided or
  whether a step was done, and 13 were noise (`05`). A larger model (Part 2) is the planned answer.
- **A long time table pushes the follow-ups out of the Telegram digest.** Owner: maintainer. Status: decided
  2026-12-31, built in PR #202 (`06` #179). The computed section comes first and could fill the digest's length
  bound: on real reports the longest day and the week sent no item. The digest now sends the five rows with
  the most time and says how many more the saved report lists (`03 §8d`).
- **The ellipsis rule of the Telegram digest.** Owner: maintainer. Status: decided 2026-12-30, the maintainer
  keeps the rule; built in PR #200. Quoted text of 15 letters or digits or more in any line other than an item is sent as an ellipsis
  (`03 §8d`). A167 covers item quotes only; the rule was added because the model can quote the screen in
  an activity line too.
- **The time table of a week is long.** Owner: maintainer. Status: decided 2026-12-31, built in PR
  #202 (`06` #180). A real week gave 89 rows, many of them "other windows" rows under one minute, because an app
  above the limit always gets that row. Rows under 5 minutes are now summed in one line (`03 §8e`).
- **Rules of the cited engine that no test would miss.** Owner: agent. Status: tests added in PR #202. Breaking
  the insight date rule per kind, the note labels of later passes, the saved time zone, the focus-prompt
  labels, the pass-ceiling mark or the weekly evidence limit failed no kernel test, and no test fed real
  engine output through the digest and promotion.
- **A weekly line whose own words name another day of the week is removed.** Owner: maintainer. Status:
  open. `03 §8e` asks a line to be traceable to the day it names, so "send it by Wednesday's date" goes,
  even when it is a due date. A date inside the checked quote no longer counts.
- **A run queued before the upgrade keeps its rule number.** Owner: none. Status: accepted. It can get the
  new no-activity reason while its note still says `coverage_rule: 2`.
- **Reports with a focus prompt skip the selection rules.** Owner: maintainer. Status: open. They keep the
  relevance search, so left-out apps, film windows and other screens are not limited there.
- **A focused window that capture could not place reads as another screen.** Owner: none. Status: accepted,
  cannot be known from stored data. A window that is minimized, or whose centre is on no captured monitor,
  leaves only `unknown` spans. The window rect is not stored, so this cannot be told apart later. Frames
  with only `chrome` text are undetermined too, but have no report text, so no report changes.
- **Finding frames with only `unknown` spans is slow on long ranges.** Owner: agent. Status: narrowed.
  `text_spans.role` has no index and a schema change is outside this arc; long ranges are read in slices.
- **The one-day baseline is one day on one PC.** Owner: maintainer. Status: open. One empty report in 50
  runs shows that the fault exists; it is not a reliable failure rate for other days.
- **A very small model context fails even a tiny report.** Owner: agent. Status: fixed in PR #202 by a clear
  message. Codex's last comment on PR #200, confirmed: with `sidecar.ctx_size = 1024` and
  `reports.reply_budget = 384` no capture fits beside the prompt and the reply. It also happens with 512
  and 256. The run now ends `INVALID_CONFIG` and names both settings (`06` #178; `03 §8c`); the
  prompt is left as it is. The default settings are not affected.
- **Two timing tests of `crates/store` failed in the Windows CI.** Owner: agent. Status: tests changed in
  PR #202, cause inferred. On 2026-12-30 run 52819529496 failed in
  `capture_waits_at_most_one_bounded_background_write` (561.7 ms against 500 ms) and run 52822328762 in
  `concurrent_handles_allocate_unique_increasing_ids` ("database is locked"). In the second run five tests
  on separate database files stood still for about 5.5 s at once, which points to the runner's disk. Neither
  failed in repeated runs on the development PC. The app opens one store, so its writers wait on a mutex,
  not on the busy timeout. The allocator test now tries again when the database is busy (maintainer's
  approval 2026-12-31) and still demands the ids 1 to 80, each once and rising. A test added in PR #200 no
  longer flushes 1,201 inserts beside the capture test, whose limit is unchanged; a long stall of the runner
  could still fail that one.
- **The store never sets `synchronous`.** Owner: maintainer. Status: left as it is (maintainer's ruling
  2026-12-31); look at it again if delayed captures are noticed. SQLite's
  default (FULL) flushes the disk at every commit, so one slow flush can hold a capture longer than the
  250 ms bound of a background write. `03` does not name the setting.