---
id: 20261216-pdf02
title: PDF snapshot script isolation
status: completed
created: 2026-12-16
updated: 2026-12-16
branch: codex/pdf-snapshot-codeql
pr:
supersedes: []
superseded_by:
---

# PDF snapshot script isolation

## Current State

- The WeChat and Bilibili Opus PDF snapshot renderer disables page JavaScript
  before loading fetched HTML. It keeps its lazy-image preparation, print
  styling, and isolated browser context.
- The CodeQL triage recorded the disposition of 22 other alerts individually.
  The gallery-dl assessments apply to the Bot's current Instagram-only
  invocation. Revisit them if the Bot enables additional extractors, OAuth
  setup, or debug page dumps.

## Evidence

- [CodeQL alert #3](https://github.com/Joey-Project/Telegram-Video-Downloader/security/code-scanning/3)
- Snapshot rendering and context regression coverage in `tests/test_pdf_helper.py`.
