---
id: 20261216-tfm01
title: Filter and move torrents from Telegram
status: completed
created: 2026-12-16
updated: 2026-12-16
branch: "wip/torrent-filter-help"
pr: ""
supersedes: []
superseded_by: ""
---

# Filter and move torrents from Telegram

## Scope

- Extend `/torrents` with a paged, name-or-hash filter and a selected-task view.
- Document keyword search and the move confirmation flow in `/help`.
- Review the exact source and destination in the owner's private chat before
  submitting a move to qBittorrent. Check for collisions again at confirmation.
- Preserve active or paused state and verify the resulting path before reporting
  completion. Keep checking uncertain outcomes and prevent overlapping moves
  while qBittorrent's result is unresolved.

## Validation

- Use local mock qBittorrent and Telegram endpoints to exercise the command and
  task selection alongside path validation and relocation checks.
