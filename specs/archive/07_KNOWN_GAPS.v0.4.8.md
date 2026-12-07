# 07 — Known Gaps

Archived on the v0.4.8 release sweep (2026-12-07). v0.4.8 ships one fix: dev builds never touch the Windows launch-at-login entry, and a release build re-points it at itself (`06` #170, PR #192). This file also holds the v0.4.7 release record, written after the v0.4.7 sweep. Text below is moved verbatim from the live log.

## 2026-12-07 — Launch-at-login vs dev builds (`06` #170)

- **Resolved (maintainer-approved plan, 2026-12-07):** `03 §7d` was silent on dev builds and on a
  Run value pointing at another copy of the app. Decision: dev (`debug_assertions`) builds never
  register or unregister launch-at-login; a release build with the setting on re-enables at boot,
  re-pointing the entry at the running exe, so the last release copy launched owns the entry.
  `03 §7d` and `docs/DEV_STATE_OVERRIDE.md` updated.
- **Review follow-up (PR #192):** with the setting off, a release build always deletes the Run value
  (best-effort when the probe does not report it registered), because `is_enabled` is false for an
  entry disabled in Task Manager. The setting itself stays shared: a value saved from a dev build
  is applied by the installed release at its next boot (documented in `03 §7d`; isolate with the
  `identifier` overlay in `docs/DEV_STATE_OVERRIDE.md`).
