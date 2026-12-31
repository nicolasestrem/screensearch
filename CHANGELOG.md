# Changelog

All notable changes to ScreenSearch V2c are documented here.
The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

> Detailed AI build records live in `specs/08_CHANGELOG_AI.md`; this file is the
> human-facing summary.

## [Unreleased]

### Changed

- **Memory reports open with a time table.** Each report starts with the apps and windows seen and an
  estimate of the time each was on screen. The app computes this part; the model does not write it.
- **Every activity line points to its capture.** Lines show the real time of the capture they cite, and
  lines that cite nothing are removed. Daily and weekly reports now cover the windows you spent time in
  rather than an even spread of captures.
- **One checked list of possible decisions and follow-ups** replaces the three former lists. Each entry
  quotes the screen text it comes from, and an entry whose quote is not in that capture is removed. The
  report says how many lines were removed. Quotes are never sent to Telegram.
- **Shorter time tables where they got in the way.** A weekly report lists the rows of five minutes or
  more and sums up the shorter ones in one line. The Telegram digest sends the five rows with the most
  time and says how many more the saved report has, so the follow-ups fit in the message again.

### Fixed

- **A report that says nothing happened is no longer marked OK.** When captures exist but no activity
  line can be traced to one, the report is marked PARTIAL and says why.
- **Insights from other days no longer appear in a report.** An insight is used only when its own dates
  fall inside the reported period.
- **Text from a second monitor is no longer filed under the focused window's name.**
- **A day with only the lock screen or parts of Windows says "Nothing to report".** Such a day failed
  before, and its weekly report was marked PARTIAL because of it.
- **A model context that is too small for a report is named as the cause.** The message says which two
  settings to change, and the report is not retried in vain.

## [0.4.8] - 2026-12-07

### Fixed

- **A development build can no longer take over "Run at startup".** Launching a debug build on a
  machine where the setting was on rewrote the Windows startup entry to `target\debug`, so the next
  logon opened a console window and a WebView stuck on "localhost refused to connect". Dev builds now
  never touch the startup entry, and at boot an installed release re-points the entry at itself, so
  a machine already in that state repairs itself on the next launch. With the setting off, launch
  now also removes a leftover startup entry that was disabled in Task Manager.

## Older versions

Releases 0.4.7 and earlier are archived in [CHANGELOG-ARCHIVE.md](./CHANGELOG-ARCHIVE.md).
