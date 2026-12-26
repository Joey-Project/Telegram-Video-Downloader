---
id: 20261216-isr01
title: Instagram Story extractor refresh
status: completed
created: 2026-12-16
updated: 2026-12-26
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

- Initial Story previews prefer the author's avatar URL supplied with the reel,
  after verifying the author and CDN host. The extractor retains that URL when
  the profile lookup replaces the nested user object.
- Single Story links and profile Story queues save the first page of verified
  comments by each Story's author in provider order, within the archive limits.
  The existing bubble uses the native caption when present or the first saved
  comment otherwise. Each Story retains its own comment list and preview text.

- Highlight share links without a media ID resolve locally to the equivalent
  whole-Highlight address. Single-item shares retain the explicit media ID.
- Instagram share resolution and downloads retry identified transient failures
  within bounded budgets. Download retries require empty staging. Failure
  details preserve the available phase and status without including URLs,
  response data, or session secrets.

## Evidence

- [Upstream gallery-dl release](https://codeberg.org/mikf/gallery-dl/releases/tag/v1.32.22)
- [Upstream Story HTTP 500 report](https://github.com/mikf/gallery-dl/issues/9765)
- [Whole-Highlight support](https://github.com/Joey-Project/Telegram-Video-Downloader/pull/129)
