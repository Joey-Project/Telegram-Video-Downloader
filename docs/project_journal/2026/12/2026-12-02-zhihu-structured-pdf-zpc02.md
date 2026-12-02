---
id: 20261202-zpc02
title: Render structured Zhihu exports as PDF
status: active
created: 2026-12-02
updated: 2026-12-02
branch: "codex/zhihu-structured-pdf"
pr: ""
supersedes: []
superseded_by: ""
---

# Render structured Zhihu exports as PDF

## Scope

- A local PDF tool reads a versioned answer or article export, or Markdown
  exported by Zhihu++. The existing Telegram `/pdf` capture route is independent.
- Browser rendering uses a static document, inline raster images supplied with
  the export, and the same PDF naming and write path as the existing helper.

## Verification

- Local Python tests cover source identity, both inputs, rejected active content,
  and synthetic body and image fixtures.
- A local Chromium run printed both input formats. PDF text and embedded images
  were inspected, and corrupt images and mismatched answer IDs were rejected.

## Next steps

- Verify JSON export from the separately licensed Zhihu++ macOS fork with an
  existing loaded answer, including the canonical link and rendered body.
