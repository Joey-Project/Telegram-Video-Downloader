---
id: 20261202-zpc02
title: Render structured Zhihu exports as PDF
status: completed
created: 2026-12-02
updated: 2026-12-14
branch: "codex/zhihu-structured-pdf"
pr: ""
supersedes: []
superseded_by: ""
---

# Render structured Zhihu exports as PDF

## Scope

- A local PDF tool reads a versioned answer or article export, or Markdown
  exported by Zhihu++.
- Configured owner-only Telegram PDF jobs resolve individual Zhihu articles and
  answers through a separately licensed Zhihu++ macOS app on a Unix socket.
  The Bot verifies the connected peer's user ID before sending credentials. The app
  supplies content, metadata, and raster image bytes in a single response.
  The Downloader renders the response offline and identifies unavailable images.
- The production Bot builds this integration from the tracked source. The
  December 11 refresh dropped the previous installation's integration because
  it had only been built from a separate branch. The existing
  `[pdf.zhihu_local]` configuration then had no effect and recent jobs received
  HTTP 403 on the browser capture path.
- Browser rendering uses a static document, inline raster images supplied with
  the export, and the same PDF naming and write path as the existing helper.
- Manual imports can optionally prepare missing public CDN images. The Telegram
  route takes all Zhihu data from Zhihu++ and uses the same offline printer.

## Verification

- Local Python tests cover source identity, both inputs, rejected active content,
  and synthetic body and image fixtures.
- A local Chromium run printed both input formats. PDF text and embedded images
  were inspected, and corrupt images and mismatched answer IDs were rejected.
- A trial build of the separately licensed Zhihu++ macOS fork exported the
  answer whose direct page capture returned a restriction. The exported source,
  title, author, date, and opening and ending body text matched the PDF. The
  complete PDF had 11 pages and four embedded source images.
- A macOS trial bundle served the same answer over IPv4 loopback and
  rejected unauthenticated and unrelated URL requests. The offline PDF retained
  the four original illustrations and the author, question, and answer links.
- The final macOS bridge and local Downloader CLI produced an 11-page answer
  with four embedded images and a 13-page column with 22 embedded images. Both
  PDFs had zero missing-image placeholders. The final column check recovered all
  seven images that the earlier trial omitted.
- On December 14 the restored route handled a recently failed column and
  answer through the installed, signed-in Zhihu++ app. The release candidate
  produced PDFs with extractable body text in an isolated output directory.
