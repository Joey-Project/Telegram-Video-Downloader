---
id: 20261224-mcv01
title: Defer media content verification to move execution
status: completed
created: 2026-12-24
updated: 2026-12-24
branch: wip/defer-move-content-verification
pr:
supersedes: []
superseded_by:
---

# Defer media content verification to move execution

## Context

A five-file move preview covering roughly 12.5 GB took six minutes and
seventeen seconds from receipt to review. A later whole-library migration
preview was observed spending CPU time on full-file SHA-256.

## Behavior

- Move and migration previews bind paths, file identities and access policy.
  Content verification begins when a confirmed move executes.
- The private execution record persists the source proof before moving a
  file. The target must match it. Legacy content-bound previews and
  interrupted moves keep the checks associated with their saved records.
- Cross-library migration retains its copied-chunk verification and exact
  content checks around source cleanup.
