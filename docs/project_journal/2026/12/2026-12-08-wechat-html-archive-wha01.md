---
id: 20261208-wha01
title: Archive WeChat articles as offline HTML
status: completed
created: 2026-12-08
updated: 2026-12-08
branch: "wip/wechat-html-archive"
pr: ""
supersedes: []
superseded_by: ""
---

# Archive WeChat articles as offline HTML

## Scope

- Save ordinary HTTPS WeChat article links as a single HTML file in the
  document download directory. Preserve the original link, article text,
  embedded illustrations, and scrollable cards.
- Keep the explicit `/pdf` command and previously queued PDF jobs on the PDF
  path. Use the existing Telegram document reply flow for verified HTML output.

## Validation

- Cover URL routing, stored job format, archive output, and HTML attachment MIME
  type with regression tests.
- Verify a slow resource emits progress while bytes are still arriving so the
  Bot's idle timeout can distinguish active downloads from stalled ones.
- Reconstruct a table with merged cells and a footer in offline Chromium and
  verify its row and column spans survive. Also verify custom ordered-list
  numbering and that lazy image URLs take precedence over valid GIF placeholders.
- Generate an archive from a public WeChat article and open it offline in
  Chromium at 390 px with scripting disabled. Verify the single header link,
  eight decoded images, four scrollable cards, and image zoom.
