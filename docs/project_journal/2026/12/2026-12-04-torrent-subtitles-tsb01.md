---
id: 20261204-tsb01
title: Attach subtitles to completed torrent videos
status: completed
created: 2026-12-04
updated: 2026-12-04
branch: "codex/torrent-subtitles"
pr: ""
supersedes: []
superseded_by: ""
---

# Attach subtitles to completed torrent videos

## Scope

- Add manual SRT/ASS attachment and optional OpenSubtitles search for completed
  videos in the Torrent Mini App.
- Use the video filename as the sidecar basename. Offer detected, selected,
  and unspecified subtitle languages in the Telegram confirmation.
- Resolve the exact selected video through the current qBittorrent task and
  write sidecars locally without replacing existing files or changing seeding.
- Keep the provider key and downloads on the Mac and use existing on-demand
  operations for Mini App requests and results.

## Validation

- Mock Telegram and qBittorrent exercise the upload reply, filename review,
  language change, stale confirmation, and verified sidecar write.
- Rust tests cover validation, suffix fallback, same-name collisions, and
  search-result binding. Worker and Mini App tests cover request validation,
  file eligibility, search results, and stale selection handling.
- Live OpenSubtitles requests require an operator-supplied API key.
