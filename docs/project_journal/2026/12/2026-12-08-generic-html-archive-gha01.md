---
id: 20261208-gha01
title: Save public webpages as offline HTML
status: completed
created: 2026-12-08
updated: 2026-12-08
branch: "wip/generic-html-archive"
pr: ""
supersedes: []
superseded_by: ""
---

# Save public webpages as offline HTML

## Scope

- Add `/html URL` to the document queue and return the verified standalone
  HTML file in the original owner conversation.
- Build the separate SingleFile CLI from the owner fork at v2.31.0 with its
  dependency sources available locally. Keep its version and license with the
  vendored files.
- Capture through a fresh, muted Chrome with public-only network forwarding.
  Keep the saved HTML readable with scripts and network resources disabled.
- Refuse non-HTTP(S) resource fallback under the capture proxy. Report failed
  webpage responses without publishing the returned HTML.

## Validation

- Verify that the capture proxy connects to a public HTTPS endpoint and refuses
  a private destination before opening an upstream connection.
- Replay the OpenOrigin URL through the Bot's `/html` command and inspect its
  output in offline Chrome at 390 px. The post retains 56 paragraphs, six
  decoded inline images, its headings, table, and code block. Opening it
  initiates no external requests.
- Repeat the same replay with a document fragment and verify the response
  status and archived body are still available.
- Compile the CLI with an empty package-registry cache and preseeded Deno
  runtime toolchain. Dependency resolution uses the local vendor tree.
