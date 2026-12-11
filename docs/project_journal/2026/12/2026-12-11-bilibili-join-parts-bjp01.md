---
id: 20261211-bjp01
title: Join Bilibili video parts without transcoding
status: completed
created: 2026-12-11
updated: 2026-12-11
branch: wip/bilibili-join-parts
pr:
supersedes: []
superseded_by:
---

# Join Bilibili Video Parts Without Transcoding

## Agreed design

- Offer a one-click join on the existing Telegram completion message after all
  pages of one Bilibili BV are verified. Update that message for job status and
  make the action available for verified existing parts in the File Manager.
- Validate the expected CID list and use Bilibili page order. Report missing
  parts, ambiguous copies, and incompatible stream layouts without modifying
  the originals. Keep joins scoped to one BV, including within UGC collections.
- Stream-copy video and audio into a new MKV, and use one measured presentation
  timeline for chapters, subtitles and danmaku. Keep the original files and
  per-CID XML. Preserve standalone subtitle and danmaku tracks and provide an
  additional optional ASS track combining dialogue and danmaku for players that
  activate only one subtitle track. Keep danmaku-bearing tracks off by default
  and confine cues to their source page’s visible time range. Publish the complete
  rebased VTT alongside its Matroska subtitle track to preserve stylesheet and
  region information for players that load VTT sidecars.
- Rebase native VTT inline timestamps that fit within their visible cues.
  An embedded subtitle that crosses the source page boundary prevents
  publication, preserving the original packet data. The clipped end of a custom
  ASS event can affect transforms whose duration is implicit.
- Publish the verified result and its matching NFO from private staging. Store
  versioned CID, order, title and half-open time ranges tied to the output.
  Verify the basename-relative subtitle companions recorded in the NFO before
  returning an existing join.
  Recognize the joined asset and its original parts separately when rebuilding
  the duplicate index. A ranged match can prevent a redundant download but is
  never an overwrite target for one part.

## Validation plan

- Use synthetic FFmpeg fixtures for streamcopy, chapter boundaries, missing
  subtitle sections, separate and combined ASS tracks, and incompatible input.
- Verify moved and missing join outputs, repeated join requests, exact CID
  duplicates, and that half-published or modified output cannot mask a download.
- Exercise the Telegram action and the File Manager workflow with mock services.
  Verify actual subtitle selection and presentation in Infuse separately.

## Release order

Apply the inbox migration, install and verify the matching desktop service, then
publish the Worker and Mini App. An Infuse acceptance pass should check chapter
seeking and switch among the subtitle, danmaku, and combined ASS tracks at a page
boundary.

## Verification

- The H.264/AAC fixture checks compressed packet payloads and chapter timing,
  including AAC preroll. The mock-service workflow joins real synthetic media
  through the File Manager with SRT and raw danmaku XML, verifies the combined
  ASS and untouched sources, and reuses the result from a Telegram callback.
- A joined NFO associates each verified source CID with its measured range.
  Separate tests cover renamed outputs, changed media, mixed CID evidence,
  edited display titles, and exclusion from ordinary overwrite decisions.
- The desktop binds inputs to their scanned file identities, rechecks input and
  request proofs before reuse, and verifies current joined bytes before
  exposing a foldable group. The Cloud dispatcher reserves a separate
  execution slot for joins. A request contending with an active join on the
  same library retries without holding the ordinary management slot.
