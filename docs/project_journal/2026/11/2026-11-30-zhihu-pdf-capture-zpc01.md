---
id: 20261130-zpc01
title: Save Zhihu articles and answers as PDF
status: completed
created: 2026-11-30
updated: 2026-11-30
branch: "wip/zhihu-pdf-capture"
pr: ""
supersedes: []
superseded_by: ""
---

# Save Zhihu articles and answers as PDF

## Scope

- Route supported Zhihu article, question, and answer URLs through the same PDF
  queue as WeChat. Keep explicit PDF domain configuration authoritative.
- Use the Mac's dedicated Zhihu profile for a task bound to the configured
  private owner and the admitting bot. Other jobs use anonymous capture.
- Serialize Zhihu captures before taking a general download slot. The profile's
  lock path is compatible with the separate local site-login workstream.
- Require an actual article heading and body before printing. Report HTTP
  restrictions, sign-in redirects, and unavailable content as failures.
- Ship the default PDF helper with the Bot release so a deployed binary uses the
  corresponding helper even when the canonical checkout is at another revision.

## Verification

- The provided Zhihu column URL returned HTTP 403 with error 40362 in the
  anonymous browser. The dedicated Chrome session returned HTTP 200 and printed
  13 pages with the article heading and four sampled paragraphs. The filename
  and extracted PDF content were checked for account notification counts.
- Mock Telegram covers a bare Zhihu URL from receipt through queue completion
  and the PDF reply. Offline helper tests cover restricted pages, wrong-content
  redirects, profile locking, and clean print titles.
- Offline Chromium checks accept an identified answer's own body and reject a
  citation, unrelated rich text, or nested answer as evidence for that body.
