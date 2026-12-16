---
id: 20261216-isr01
title: Instagram Story extractor refresh
status: completed
created: 2026-12-16
updated: 2026-12-16
branch: codex/instagram-story-500
pr:
supersedes: []
superseded_by:
---

# Instagram Story extractor refresh

## Current State

- The previously deployed Story extractor could return HTTP 500 before
  retrieving any media. The upstream gallery-dl 1.32.22 release uses the
  updated Story and Highlight extraction path.
- The versioned Bot runtime preserves the fork's per-item captions, Story
  captions and macOS Chromium cookie handling. Downloads and session recovery
  use the same installed version.

## Evidence

- [Upstream gallery-dl release](https://codeberg.org/mikf/gallery-dl/releases/tag/v1.32.22)
- [Upstream Story HTTP 500 report](https://github.com/mikf/gallery-dl/issues/9765)
