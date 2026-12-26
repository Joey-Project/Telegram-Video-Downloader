---
id: 20261121-smr01
title: Download Instagram and X media and reply with originals
status: completed
created: 2026-11-21
updated: 2026-12-26
branch: "codex/social-media-mtproto"
pr: ""
supersedes: []
superseded_by: ""
---

# Download Instagram and X media and reply with originals

- Route supported Instagram and X links through the persistent queue. Only the configured private owner can submit a social reply task.
- Accept Instagram post and Reel share links and resolve them on the Mac. Keep the submitted share link in the verified archive so attachment retries can proceed after the redirect expires.
- Attach bounded preview diagnostics when acquisition, rendering, or metadata retention fails. Accept missing optional identity and caption metadata without a diagnostic attachment. Let the private owner render fresh cards from verified archived originals through `/preview`. Keep only display metadata for future rendering.
- Allow a dedicated, owner-private social archive directory in the downloads configuration. Stage social downloads inside that archive and retain their completed task records in the queue history.
- Run gallery-dl for Instagram with the Mac's preferred browser profile and account-specific fallback. Run yt-dlp for X status videos. Preserve downloaded bytes and keep interrupted staging for recovery.
- Atomically publish original files into the selected library and reply directly to the submitting Telegram message as the existing Bot over MTProto. Bind each task to its originating Bot ID, keep its originals outside ordinary file moves, record a receipt or size-limit disposition per attachment and reuse published files and stable MTProto random IDs on retry.
- Reply to new Instagram post and Story archives with ordered document groups of up to ten attachments, including any preview cards. Record each confirmed group as one receipt, and preserve per-file random IDs across uncertain delivery and queue retry.
- Reuse the identity-verified Telegram MTProto authorization across individual files, albums, and PDF replies. Keep the session under the Mac user's private configuration directory with mode `0600`, bound to the Bot and its current credentials. Serialize each session's connections across helper processes and renew revoked authorizations before sending.
- Render high-resolution Instagram post cards from provider metadata and local media. Include the complete post caption and any available individual captions. Prefer HEIC with a JPEG fallback. Name new originals and preview files from the available author, posting time, post shortcode and ordinal, and keep cards outside the original-media inventory.
- Track the gallery-dl fork in `vendor/gallery-dl`. The fork binds each explicit carousel child's caption by media ID, exposes each Story item's author caption, and supports macOS Chromium v11 cookies. Keep direct downloads and session recovery on the same installed fork version.
- Prefer the author avatar supplied with an Instagram post, then fall back to the profile lookup. Fetch the original avatar from the provider CDN without session cookies and keep it in private temporary storage for rendering.
- Use a media-first post layout and a portrait Story layout. Stage downloaded avatars in an owner-private directory so the offline renderer can open them. Name each Story original and its paired preview using the available owner, item timestamp, media ID and ordinal. Preserve the delivery format for existing archives.
- Display source publication times in UTC and retain the full expanded post caption. The Story card overlays its creator in white without a background panel or text shadow, and the white position bar reflects that item's ordinal within the archive. When the extractor supplies an author caption, show it in a caption bubble and retain its full text for future rendering.
- Checkpoint verified Story originals before rendering optional cards so an interrupted task can deliver the saved files after the source Story expires. Recover the per-item display metadata before clearing raw provider sidecars.
- Exercise the real queue and publication logic with fake Telegram and local downloader processes, plus protocol-level tests with a fake Telegram sender.
- Failed downloads distinguish confirmed Instagram API failures from gallery-dl errors and report the downloader exit status when available. Telegram MTProto attachment failures expose the known phase, safe error category and RPC code. The terminal error log includes the queue task ID and generation, and actionable details also appear in `/queue`. Diagnostics use fixed labels and numeric codes so provider responses and browser credentials stay private.
- Distinguish a missing or expired local Instagram cookie, an explicit provider login requirement, and an unavailable local session check. A failed Instagram attempt can try a verified read-only backup from its configured Chrome profile once while staging is empty. The bot owns the temporary copy used for that retry. The operator can use the same script to check, back up, and restore either Chrome profile.

## Verification

- Mock Telegram end-to-end testing exercises partial delivery, stable replay IDs, durable preservation of originals, and resuming from the queue.
- Session tests cover authorization reuse across a single reply and an album, concurrent helpers, token rotation, revoked sessions, and preserving the session when Telegram reports RPC 420. Final-send failures retain the delivery-unknown result.
- Authenticated gallery-dl checks on the two supplied exact Highlight links produced a JPEG with the primary profile and an MP4 with the fallback profile after removal of tracking parameters.
- The independent live Bot returned `USER_MIGRATE` during initial MTProto authentication. The sender retries authentication once after the pinned Telethon client switches to Telegram's requested data center. Regression tests cover a completed switch, an unconfirmed switch, and repeated migrations.
- Production deployment and real large-file Telegram delivery remain release acceptance steps.
