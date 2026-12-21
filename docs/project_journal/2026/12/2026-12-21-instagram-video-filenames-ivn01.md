---
id: 20261221-ivn01
title: Name Instagram Reel and IGTV downloads
status: completed
created: 2026-12-21
updated: 2026-12-21
branch: wip/instagram-video-filenames
pr:
supersedes: []
superseded_by:
---

# Name Instagram Reel and IGTV downloads

## Current State

- Reel and legacy IGTV downloads use the existing Instagram filename format
  with an optional author and timestamp from extraction metadata and a shortcode
  from the resolved content URL. The same name is used in the archive and the
  Telegram document reply.
- New names are assigned before publication. Retries of existing archives
  continue to use their stored filenames and delivery receipts.

## Validation

- Offline Rust checks cover metadata collection and recovery, including Reel
  and IGTV sidecars. A simulated Reel share redirect and a direct IGTV request
  exercise publication, raw sidecar cleanup, and the filename and content hash
  passed to the document sender.
