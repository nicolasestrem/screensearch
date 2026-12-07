# Changelog

All notable changes to ScreenSearch V2c are documented here.
The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

> Detailed AI build records live in `specs/08_CHANGELOG_AI.md`; this file is the
> human-facing summary.

## [Unreleased]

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
