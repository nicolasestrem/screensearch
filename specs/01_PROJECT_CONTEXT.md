# 01 — Project Context

> **Question this file answers:** *"What is true today?"* — and only that. It does **not** decide
> what to change (that's `02_STRATEGIC_PLAN.md`) or how to build it (that's
> `03_MASTER_PRODUCTION_SPEC.md`). Source: `00_PROJECT_INTAKE.md`.

---

## 1. What exists today

**Nothing is built yet.** `screensearch-v2c` is a greenfield, standalone repository
(`<repo>`) initialized with git (branch `main`) and a
`specs/` folder. There is **no source code, no dependencies installed, no scaffold**. This
document records the *starting truth* — environment, decisions already made, and the knowledge
inherited as reference — so later layers don't re-derive it.

**Relationship to "V1" (the prior `screensearch` project):** V2c is **standalone**. There is no
shared code, no database import, and no runtime link. V1 is used **only as reference knowledge**:
it proved which engines are reliable and which approaches failed (see §5).

## 2. Audience & purpose (today's understanding)

- **Product:** an open-source, local-first Windows app that continuously captures the screen,
  makes it searchable by **text and meaning**, and answers questions about what was seen.
- **Distribution intent:** unsigned NSIS installer (signing pending), website **screensearch.app**.
- **Audience: a single user — the maintainer.** Distribution intent (public repo, NSIS installer)
  is unchanged, but no compatibility, adaptation, pilot-validation or multi-installation
  obligation exists toward anyone else (0.4.5 D1).
- **Privacy stance (non-negotiable):** all data local; no cloud upload; no telemetry by default.

## 3. Target environment

| Aspect | Truth today |
|---|---|
| OS | Windows 10/11 only (WinRT/WGC/WebView2 APIs). |
| GPU | Vulkan-capable GPU assumed for ~99% of users; **CPU fallback required**. |
| Runtime deps | WebView2 runtime (ships with Win11); models downloaded on first use. **No Python in the end-user runtime** (Python is fine for build/dev tooling). |
| Language/toolchain | Rust 2021 + Cargo; Node/npm for the React UI; Tauri 2 CLI. |

## 4. Intended stack (decided, not yet implemented)

These are **decisions already locked** in intake — recorded here as "true today" so the strategic
plan and spec build on a fixed base:

- **Shell:** Tauri 2 + WebView2; UI in React 18 + TS + Vite; IPC via Tauri commands/events typed
  with `ts-rs`.
- **Core:** Rust + tokio, a modular **kernel** with trait-bounded modules over a typed event bus.
- **Processing model:** **capture-cheap, enrich-deferred** — a durable **SQLite job queue** with
  worker pools triggered **on-demand / on-timer / when-idle**.
- **Capture:** Windows.Graphics.Capture (WGC). **OCR:** WinRT `Media.Ocr` (in-process, STA).
- **Embeddings:** fastembed (in-process ONNX) — EmbeddingGemma-300M text (768-dim). *(0.3.0 removed
  the optional nomic-embed-vision image lane — `02 §5c`.)*
- **Inference:** a single supervised, **model-agnostic llama.cpp sidecar** (Vulkan + CPU) that
  loads the user-selected tier on demand across two lanes — **vision** (Default Qwen3-VL-4B /
  Quality Qwen3-VL-8B) and **answer** (Default Ministral-3-3B-Reasoning / Quality
  Qwen3-4B-Thinking-2507). *(0.3.0 retired the Beta tier — `02 §5c`.)* The child is **bound to the
  app via a Windows Job Object** so it cannot orphan after a crash.
- **Data:** SQLite (WAL) + FTS5 (porter) + sqlite-vec (`vec0`, cosine); hybrid retrieval via RRF.

## 5. Inherited knowledge from V1 (reference only — what's true about the problem space)

**Proven reliable (reuse the *approach*, not the code):**
- SQLite + FTS5 + sqlite-vec at 768-dim with RRF hybrid retrieval works well on Windows.
- Native WinRT `Media.Ocr` is fast (~70–80 ms/frame) and needs no model download.
- In-process Rust embeddings via fastembed are validated on Windows (no Python).
- A llama.cpp server (Vulkan GPU + CPU fallback) over an OpenAI-compatible API is a solid local
  inference path.

**Proven to fail / to avoid (do not repeat):**
- A **Python ML sidecar** (PaddleOCR / Qwen-as-OCR) — fragile, reverted; not used here.
- An **in-memory vector index** (O(n), full load on startup) — superseded by sqlite-vec.
- **Real-time per-frame vision** — too slow/resource-hungry; V2c defers vision to on-demand/timed.
- **Qwen3-VL-Embedding on llama.cpp** — ignores images (cos≈1.0); use fastembed for image vectors.

## 6. Constraints true today

- **COM STA threading:** WinRT OCR and WGC capture must run on the thread that initialized COM.
- **EmbeddingGemma-Q cannot batch:** embed one input at a time.
- **mmproj must be same-family** as the VL model (else llama-server crashes).
- **OCR must run on the full-resolution frame** before any JPEG resize.
- **Sidecar must not orphan:** the llama.cpp child must die with the app (crash included).
- **No deadline:** correctness is prioritized over speed; phasing is unconstrained by time.
- **Single user (0.4.5 D1):** no forward-compat shims, no retired-key tolerance, no
  multi-environment validation.
- **Baseline schema, not a migration chain (0.4.5 D2):** `03 §4` holds the full DDL at
  `schema_version = 15`; a schema change edits the baseline and bumps the version. No
  populated-DB migration tests. The 0.2.x–0.4.2 forward-only migrations are history, not the rule.
- **History is carried, not migrated (0.4.5 D3):** the dev-only `ssv2c-rebuild` tool copies a v13
  DB into the current baseline read-only; the old file is kept as `*.v13.bak`.
- **Local-only (0.4.5 D15):** no new network destination; inference stays on the local sidecar;
  fonts and icons ship as bundled files.

## 7. Explicit non-goals (today)

macOS/Linux desktop/capture support (the approved standalone stdio HTTP-client wrapper exception
permits other OSes and explicitly selected HTTP/HTTPS remote destinations; it uses `.no_proxy()`,
refuses redirects and leaves app/inference Windows-only, inference loopback-only, and API listener/
CORS unchanged; approval is not implementation evidence) · OS automation (deferred to a later phase) · cloud sync or default telemetry ·
mobile · multi-user / accounts / tenancy · real-time vision · importing V1 data · compatibility
obligations toward other installations, retired-key load tolerance, and multi-environment pilot
validation (0.4.5 D1).

## 8a. Approved external-agent increment versus observed base (2026-10-16)

The historical greenfield inventory above describes intake, not the present checkout. The
external-agent planning base is `cd9f5fecfa35970962be0067f76105553b24bfba`, version 0.4.1, schema
12. Existing configurable-bind HTTP API, stdio MCP and durable saved reports are dependencies,
not features to rebuild. The new chronological feed, allocator continuity, read-only credential,
coverage and saved-report API/MCP projections are approved contracts in `03 §7f`, not behavior
verified at that base. Nico authorized plan execution including recommendations; the draft
attachment's pending-GO text is superseded, but that approval authorized no merge/release
(the increment has since merged and ships in v0.4.2, §8).

Local storage/inference and API default-off/default-loopback remain. Explicitly configured
external API readers may receive full raw and filtered captured text; retrieval/report defaults
remain content-text. Only the standalone stdio HTTP-client wrapper has the portable/explicit
remote-destination exception above; capture/Tauri/inference stay Windows-only. No listener,
CORS, cloud inference or default-upload expansion. Saved-output reads are approved; remote
report generation/retry/delivery are not. The implementation must protect distinct persistent
api.history_id and monotonic allocator metadata against reset/import/retirement; it cannot
claim continuity across old writers or restores. See `02 §5h` for ordered delivery and `03 §7f`
for self-contained contracts and source-inspected inventory.

## 8. Status

- **All context items decided.** License is **MIT**. Nothing outstanding.
- **Current state (2026-12-31):** latest published release **v0.4.8** (tag `v0.4.8` on `d5e5d8a`,
  2026-12-07), auto-update live since v0.3.2. DB **schema 15** (`crates/store/src/schema.rs:19`), created from one
  baseline (`03 §4`, 0.4.5 D2) with no migration chain: a database at any other version is refused
  untouched, and the dev-only `ssv2c-rebuild` tool carries a v13 history into the new file
  read-only, keeping the old file as `*.v13.bak` (0.4.5 D3). **Audience is a single user** (0.4.5
  D1). Release assets are the Windows NSIS installer, its updater `.sig`, `latest.json` and, from
  v0.4.7, `screensearch.pdb` (`06` #156); standalone MCP wrapper archives are not published.
  Code-signing is the lone packaging follow-up (`03 §11b`). The app is a Rust workspace of
  **18 module crates** plus `src-tauri` (the Tauri composition root) and a React/TS UI.

- **Merged on `main`, unreleased:** the report repair (`06` #173–#176; PR #200, `fc3fdcf`, 2026-12-30;
  `03 §8b`/`§8c`/`§8e`) and its leftovers (`06` #177–#180; PR #202, `057dd67`, 2026-12-31;
  `03 §8b` to `§8e`).

- **v0.4.8 (2026-12-07), a fix release:** dev builds never touch the Windows launch-at-login
  entry, and a release build re-points it at itself on launch (`06` #170, PR #192, `262a8bf`; `03 §7d`).
  The version bump, release notes (`docs/release-notes/v0.4.8.md`) and the 05–08 sweep
  (`specs/archive/*.v0.4.8.md`, plus the `[0.4.7]`/`[0.4.6]` CHANGELOG sections) went through the
  release PR #193; the tag `v0.4.8` is on its merge commit. Schema stays **15**, no migration, no
  new setting or network destination.

- **v0.4.7 released (2026-12-07):** the maintainer chose to release the reliability arc as
  **0.4.7**. The arc merged as PR #189 (`ae91850`) and the version bump, release notes
  (`docs/release-notes/v0.4.7.md`) and archive sweep as PR #190 (`15b1461`); the maintainer tagged
  `v0.4.7` on `15b1461`. Release run 47744771232 succeeded and published a non-draft release with
  `ScreenSearch_0.4.7_x64-setup.exe`, its `.sig`, `latest.json` (version `0.4.7`) and
  `screensearch.pdb`. An updater delivery from an installed 0.4.5 has not been observed yet.
  **0.4.6 was never tagged**: its stabilisation fixes (the 0.4.5 launch
  panic, the memory-pressure relief) first ship in 0.4.7, together with reliability units U0–U2
  (#184, #185, #187) and the rest of the arc (U3–U12, Windows session end, release symbols;
  `06` #154–#168). The 05–08 logs and the `[0.4.5]` CHANGELOG section were archived on this sweep.

- **0.4.7 changes no persisted format or reach:** schema stays **15** with no migration (new state
  lives in KV rows or an existing JSON payload), new settings are `file-only` `advanced.toml` keys
  (the closed Settings UI set gains no key), and there is no new network destination. On first
  start the work graph re-extracts history once under the new rules (`03 §7h`).

- **Arcs shipped** (full history: `CHANGELOG-ARCHIVE.md`, `specs/archive/`): **v0.4.5**
  (2026-11-07) — work intelligence + design system v2, P1–P10 on `main` as PRs #150–#166
  (`02 §5k`); **v0.4.2** (2026-10-19) — external-agent memory API (`§1b`) and F3 deeper memory
  (`§1c`); **v0.4.1** (2026-10-15) — configurable-bind network API (`03 §7c`) and memory reports
  (`03 §8c`/`§8d`); **v0.4.0** (2026-07-11) — sessions arc; earlier arcs (v0.2.x–v0.3.3) are in
  the archives.

- **Open work:** the `Open, carried forward` list in `07_KNOWN_GAPS.md`, the open rows in
  `06_PATCH_PLAN.md`, and the deferred-but-specced entries in `TODO.md`; active build-loop logs
  live in `05`–`08`. Gate A (`v0.4.3`) and Gate B (`v0.4.4`) were never tagged: the arc shipped as
  v0.4.5 without them, and the questions they would have settled are named in `07`.

- Pre-cleanup §8 status history (the per-phase v0.4.5 narratives and earlier current-state text,
  moved 2026-11-09): `specs/archive/01_STATUS_HISTORY.md`.

---

*Next layer:* `02_STRATEGIC_PLAN.md` — "what should change, and why" (the capture-cheap /
enrich-deferred thesis, phased delivery, risks).
