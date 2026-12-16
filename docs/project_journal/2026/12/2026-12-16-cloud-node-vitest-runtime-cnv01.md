---
id: 20261216-cnv01
title: Cloud CI Node and Vitest runtime
status: completed
created: 2026-12-16
updated: 2026-12-16
branch:
pr: 112
supersedes: []
superseded_by:
---

# Cloud CI Node and Vitest runtime

## Current State

- The repository pins Node.js 26.15.0 LTS in `.nvmrc`. Cloud CI reads the same
  version for npm installation, type checks, local tests, and the bundle dry run.
- Cloud tests use Vitest 5.1.2 and retain Cloudflare's Vitest plugin 1.11.3
  from PR #113. The plugin reads Vitest's module cache on the host and forwards
  the contents to workerd.

## Evidence

- [Dependency update PR #112](https://github.com/Joey-Project/Telegram-Video-Downloader/pull/112)
- [Cloudflare filesystem module cache fix](https://github.com/cloudflare/workers-sdk/pull/16163)
