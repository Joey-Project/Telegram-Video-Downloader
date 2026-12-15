"""Add explicit Instagram carousel-child captions to gallery-dl metadata.

Load this module as an external gallery-dl extractor source. It deliberately
matches gallery-dl 1.32.21 only; other versions fall through to their built-in
extractors until this adapter is reviewed against their parser behavior.
"""

from __future__ import annotations

from collections import Counter
from typing import Any

import gallery_dl
from gallery_dl.extractor.instagram import InstagramPostExtractor as _InstagramPostExtractor

SUPPORTED_GALLERY_DL_VERSION = "1.32.21"
MAX_CAPTION_BYTES = 32 * 1024


def _media_id(value: object) -> str | None:
    """Return a canonical decimal Instagram media ID, or None if malformed."""
    if type(value) is int:
        if value < 0:
            return None
        return str(value)
    if not isinstance(value, str) or not value or len(value) > 64:
        return None
    if any(character < "0" or character > "9" for character in value):
        return None
    return str(int(value))


def _caption_text(value: object) -> str | None:
    """Validate a child caption with the preview renderer's 32 KiB bound."""
    if not isinstance(value, str):
        return None
    try:
        if len(value.encode("utf-8", errors="strict")) > MAX_CAPTION_BYTES:
            return None
    except UnicodeEncodeError:
        return None
    cleaned = "".join(
        character for character in value if character in "\n\r\t" or ord(character) >= 0x20
    ).strip()
    return cleaned or None


def _unique_child_captions(carousel_media: object) -> dict[str, str]:
    """Collect only unambiguous captions explicitly attached to carousel items."""
    if not isinstance(carousel_media, list):
        return {}

    counts: Counter[str] = Counter()
    captions: dict[str, str] = {}
    for item in carousel_media:
        if not isinstance(item, dict):
            continue
        media_id = _media_id(item.get("pk"))
        if media_id is None:
            continue
        counts[media_id] += 1
        caption = item.get("caption")
        if isinstance(caption, dict):
            text = _caption_text(caption.get("text"))
            if text is not None:
                captions[media_id] = text

    return {media_id: text for media_id, text in captions.items() if counts[media_id] == 1}


def _add_owner_avatar(parsed: dict[str, Any], owner: object) -> None:
    """Copy the provider avatar URL only when the source field is a string."""
    if isinstance(owner, dict):
        profile_pic_url = owner.get("profile_pic_url")
        if isinstance(profile_pic_url, str) and profile_pic_url:
            parsed["owner_avatar_url"] = profile_pic_url


def _add_child_captions(parsed: dict[str, Any], carousel_media: object) -> None:
    """Attach unambiguous REST child captions to their normalized media files."""
    captions = _unique_child_captions(carousel_media)
    files = parsed.get("_files")
    if not captions or not isinstance(files, list):
        return

    file_ids = [
        _media_id(file.get("media_id")) if isinstance(file, dict) else None for file in files
    ]
    file_counts = Counter(media_id for media_id in file_ids if media_id is not None)
    for file, media_id in zip(files, file_ids, strict=True):
        if (
            isinstance(file, dict)
            and media_id is not None
            and file_counts[media_id] == 1
            and media_id in captions
        ):
            file["item_caption"] = captions[media_id]


if (
    getattr(gallery_dl, "__version__", None) == SUPPORTED_GALLERY_DL_VERSION
    and (
        callable(getattr(_InstagramPostExtractor, "_parse_post", None))
        or (
            callable(getattr(_InstagramPostExtractor, "_parse_post_rest", None))
            and callable(getattr(_InstagramPostExtractor, "_parse_post_graphql", None))
        )
    )
    and hasattr(_InstagramPostExtractor, "pattern")
):

    class InstagramCarouselCaptionExtractor(_InstagramPostExtractor):
        """Instagram post extractor that adds unique carousel child captions."""

        def _parse_post(self, post: dict[str, Any]) -> dict[str, Any]:
            parsed = super()._parse_post(post)
            _add_owner_avatar(parsed, post.get("user"))
            # Stories, reels, and ordinary single-media posts never gain item labels.
            _add_child_captions(parsed, post.get("carousel_media"))
            return parsed

        def _parse_post_rest(self, post: dict[str, Any]) -> dict[str, Any]:
            parsed = super()._parse_post_rest(post)
            _add_owner_avatar(parsed, post.get("user"))
            _add_child_captions(parsed, post.get("carousel_media"))
            return parsed

        def _parse_post_graphql(self, post: dict[str, Any]) -> dict[str, Any]:
            parsed = super()._parse_post_graphql(post)
            _add_owner_avatar(parsed, post.get("owner"))
            # gallery-dl 1.32.21 normalizes GraphQL sidecar children without a
            # child caption text field, so GraphQL receives no inferred labels.
            return parsed
