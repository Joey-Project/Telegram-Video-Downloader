#!/usr/bin/env python3
"""Render bounded, offline Instagram post previews from private local inputs."""

from __future__ import annotations

import argparse
import asyncio
import base64
import html
import json
import os
import re
import shutil
import stat
import subprocess
import sys
import tempfile
from collections.abc import Callable, Iterable
from contextlib import suppress
from contextvars import ContextVar
from dataclasses import dataclass, replace
from datetime import UTC, datetime
from pathlib import Path
from typing import Any

MAX_METADATA_BYTES = 256 * 1024
MAX_MEDIA_BYTES = 2_097_152_000
MAX_AVATAR_BYTES = 5 * 1024 * 1024
MAX_FRAME_BYTES = 8 * 1024 * 1024
MAX_CARD_BYTES = 24 * 1024 * 1024
MAX_CAPTION_BYTES = 32 * 1024
MAX_FIELD_BYTES = 4 * 1024
MAX_FILES = 100
MAX_TOTAL_CARD_BYTES = MAX_FILES * MAX_CARD_BYTES
CSS_WIDTH = 720
FFMPEG_TIMEOUT_SECONDS = 12
SIPS_TIMEOUT_SECONDS = 12
PAGE_TIMEOUT_MS = 30_000
SIPS_PATH = Path("/usr/bin/sips")
_PREVIEW_DIAGNOSTIC_CODES = frozenset(
    {
        "media_timeout",
        "media_spawn_error",
        "media_decode_error",
        "media_no_frame",
        "avatar_timeout",
        "avatar_spawn_error",
        "avatar_decode_error",
        "avatar_no_frame",
        "avatar_input_invalid",
        "render_failed",
    }
)
MEDIA_EXTENSIONS = frozenset(
    {"avif", "gif", "jpeg", "jpg", "mkv", "mov", "mp4", "png", "webm", "webp"}
)
PHOTO_EXTENSIONS = frozenset({"avif", "gif", "jpeg", "jpg", "png", "webp"})
VIDEO_EXTENSIONS = frozenset({"mkv", "mov", "mp4", "webm"})
_ITEM_NAME = re.compile(r"item-[0-9]{3,3}\.(?:heic|jpg)\Z")
_USERNAME = re.compile(r"[A-Za-z0-9._]{1,30}\Z")
_ABSOLUTE_DATETIME = re.compile(
    r"\d{4}-\d{2}-\d{2}[Tt ]\d{2}:\d{2}:\d{2}"
    r"(?:[.,]\d{1,6})?(?:[Zz]|[+-](?:[01][0-9]|2[0-3])(?::?[0-5][0-9])?)?\Z"
)


class PreviewError(ValueError):
    """A fixed, non-sensitive preview validation error."""


class _PreviewDiagnostics:
    """Write each fixed preview reason at most once per invocation."""

    def __init__(self) -> None:
        self._seen: set[str] = set()

    def emit(self, code: str) -> None:
        if code not in _PREVIEW_DIAGNOSTIC_CODES or code in self._seen:
            return
        self._seen.add(code)
        sys.stderr.write(f"instagram-preview: {code}\n")


_ACTIVE_PREVIEW_DIAGNOSTICS: ContextVar[_PreviewDiagnostics | None] = ContextVar(
    "instagram_preview_diagnostics", default=None
)


def _report_preview_issue(code: str) -> None:
    diagnostics = _ACTIVE_PREVIEW_DIAGNOSTICS.get()
    if diagnostics is not None:
        diagnostics.emit(code)


@dataclass(frozen=True)
class PostMetadata:
    username: str | None
    fullname: str | None
    caption: str
    published_at: str | None
    location: str | None
    post_url: str | None
    audio_credit: str | None = None
    story_caption: str | None = None

    @classmethod
    def from_mapping(cls, value: dict[str, Any]) -> PostMetadata:
        caption = _text(value.get("description"), MAX_CAPTION_BYTES) or ""
        return cls(
            username=_optional_text(value.get("username"), MAX_FIELD_BYTES),
            fullname=_optional_text(value.get("fullname"), MAX_FIELD_BYTES),
            caption=caption,
            published_at=_absolute_utc(value.get("post_date"), value.get("date")),
            location=_optional_text(value.get("location_name"), MAX_FIELD_BYTES),
            post_url=_instagram_post_url(value.get("post_url")),
            audio_credit=_audio_credit(value),
        )


@dataclass(frozen=True)
class PreviewCard:
    stem: str
    html: str


@dataclass(frozen=True)
class RenderedCard:
    filename: str
    data: bytes


def _text(value: object, limit: int) -> str | None:
    if value is None:
        return None
    if not isinstance(value, str):
        return None
    try:
        encoded = value.encode("utf-8", errors="strict")
    except UnicodeEncodeError:
        raise PreviewError("metadata text is invalid") from None
    if len(encoded) > limit:
        raise PreviewError("metadata text exceeds its size limit")
    # Keep caption line breaks and tabs while removing terminal and markup controls.
    cleaned = "".join(
        character for character in value if character in "\n\r\t" or ord(character) >= 0x20
    ).strip()
    return cleaned or None


def _optional_text(value: object, limit: int) -> str | None:
    try:
        return _text(value, limit)
    except PreviewError:
        return None


def _absolute_utc(*values: object) -> str | None:
    for value in values:
        text = _optional_text(value, MAX_FIELD_BYTES)
        if text is None or _ABSOLUTE_DATETIME.fullmatch(text) is None:
            continue
        candidate = text
        if candidate[-1:] in {"Z", "z"}:
            candidate = f"{candidate[:-1]}+00:00"
        try:
            parsed = datetime.fromisoformat(candidate)
            # gallery-dl 1.32.21 derives Instagram dates from gmtime(), so
            # its timezone-naive strings represent UTC rather than local time.
            if parsed.tzinfo is not None:
                parsed = parsed.astimezone(UTC)
        except (OverflowError, ValueError):
            continue
        return (
            f"{parsed.year:04d}-{parsed.month:02d}-{parsed.day:02d} "
            f"{parsed.hour:02d}:{parsed.minute:02d}:{parsed.second:02d} UTC"
        )
    return None


def _instagram_post_url(value: object) -> str | None:
    text = _optional_text(value, MAX_FIELD_BYTES)
    if text is None:
        return None
    if not text.startswith("https://www.instagram.com/"):
        return None
    if any(character in text for character in "\r\n\0"):
        return None
    return text


def _valid_basename(value: object) -> str:
    if not isinstance(value, str) or not value or value.startswith("."):
        raise PreviewError("invalid media filename")
    if "/" in value or "\\" in value or any(ord(char) < 0x20 for char in value):
        raise PreviewError("invalid media filename")
    if len(value.encode("utf-8")) > 255:
        raise PreviewError("invalid media filename")
    if Path(value).suffix.lower().lstrip(".") not in MEDIA_EXTENSIONS:
        raise PreviewError("unsupported media filename")
    return value


def _open_private_directory(path: Path) -> int:
    if not path.is_absolute() or ".." in path.parts:
        raise PreviewError("invalid private directory")
    flags = os.O_RDONLY | getattr(os, "O_DIRECTORY", 0) | getattr(os, "O_CLOEXEC", 0)
    flags |= getattr(os, "O_NOFOLLOW", 0)
    try:
        descriptor = os.open(path, flags)
    except OSError:
        raise PreviewError("private directory is unavailable") from None
    info = os.fstat(descriptor)
    if (
        not stat.S_ISDIR(info.st_mode)
        or info.st_uid != os.getuid()
        or stat.S_IMODE(info.st_mode) != 0o700
    ):
        os.close(descriptor)
        raise PreviewError("private directory permissions are invalid")
    return descriptor


def _open_owned_file_at(directory_fd: int, name: str, maximum: int) -> tuple[int, os.stat_result]:
    flags = (
        os.O_RDONLY
        | getattr(os, "O_CLOEXEC", 0)
        | getattr(os, "O_NOFOLLOW", 0)
        | getattr(os, "O_NONBLOCK", 0)
    )
    try:
        descriptor = os.open(name, flags, dir_fd=directory_fd)
    except OSError:
        raise PreviewError("local input is unavailable") from None
    info = os.fstat(descriptor)
    if (
        not stat.S_ISREG(info.st_mode)
        or info.st_uid != os.getuid()
        or info.st_nlink != 1
        or info.st_size < 1
        or info.st_size > maximum
    ):
        os.close(descriptor)
        raise PreviewError("local input failed validation")
    return descriptor, info


def _read_sidecar(directory_fd: int, media_name: str) -> dict[str, Any] | None:
    sidecar_name = f"{media_name}.json"
    flags = (
        os.O_RDONLY
        | getattr(os, "O_CLOEXEC", 0)
        | getattr(os, "O_NOFOLLOW", 0)
        | getattr(os, "O_NONBLOCK", 0)
    )
    try:
        descriptor = os.open(sidecar_name, flags, dir_fd=directory_fd)
    except FileNotFoundError:
        return None
    except OSError:
        raise PreviewError("local metadata is unavailable") from None
    try:
        info = os.fstat(descriptor)
        if (
            not stat.S_ISREG(info.st_mode)
            or info.st_uid != os.getuid()
            or info.st_nlink != 1
            or info.st_size < 1
            or info.st_size > MAX_METADATA_BYTES
        ):
            raise PreviewError("local metadata failed validation")
        chunks = bytearray()
        while len(chunks) <= MAX_METADATA_BYTES:
            part = os.read(descriptor, min(16 * 1024, MAX_METADATA_BYTES + 1 - len(chunks)))
            if not part:
                break
            chunks.extend(part)
        if len(chunks) > MAX_METADATA_BYTES or len(chunks) != info.st_size:
            raise PreviewError("local metadata exceeds its size limit")
        after = os.fstat(descriptor)
        if (info.st_dev, info.st_ino, info.st_size, info.st_mtime_ns) != (
            after.st_dev,
            after.st_ino,
            after.st_size,
            after.st_mtime_ns,
        ):
            raise PreviewError("local metadata changed while reading")
        try:
            result = json.loads(chunks)
        except (ValueError, RecursionError):
            raise PreviewError("local metadata is invalid") from None
        if not isinstance(result, dict):
            raise PreviewError("local metadata is invalid")
        return result
    finally:
        os.close(descriptor)


def _caption_for_item(metadata: dict[str, Any], post_caption: str) -> str | None:
    # gallery-dl 1.32.21 exposes the post caption as `description` on every child.
    # Only explicitly item-scoped fields are eligible; `description` and
    # `multi_captions` are deliberately not treated as per-image captions.
    for key in ("item_caption", "media_caption"):
        candidate = _optional_text(metadata.get(key), MAX_CAPTION_BYTES)
        if candidate and candidate != post_caption:
            return candidate
    return None


def _data_uri(png: bytes | None) -> str | None:
    if png is None:
        return None
    if not png.startswith(b"\x89PNG\r\n\x1a\n") or len(png) > MAX_FRAME_BYTES:
        return None
    encoded = base64.b64encode(png).decode("ascii")
    return f"data:image/png;base64,{encoded}"


def _escape(value: str | None, fallback: str = "") -> str:
    return html.escape(value or fallback, quote=True)


def _identity_html(metadata: PostMetadata, avatar_uri: str | None) -> str:
    if avatar_uri:
        avatar = f'<img class="avatar" src="{html.escape(avatar_uri, quote=True)}" alt="">'
    else:
        avatar = '<div class="avatar avatar-empty" aria-hidden="true"></div>'
    name = _escape(metadata.username or metadata.fullname, "Creator")
    detail = metadata.audio_credit or (
        metadata.fullname if metadata.username and metadata.fullname != metadata.username else None
    )
    subtitle = f'<div class="handle">{_escape(detail)}</div>' if detail else ""
    return (
        '<header class="identity">'
        f'{avatar}<div><div class="name">{name}</div>{subtitle}</div></header>'
    )


def _card_html(
    metadata: PostMetadata,
    hero_uri: str | None,
    avatar_uri: str | None,
    *,
    item_caption: str | None = None,
    ordinal: int | None = None,
    total: int | None = None,
    media_summary: str | None = None,
) -> str:
    summary_parts = []
    if metadata.location:
        summary_parts.append(f"Location · {_escape(metadata.location)}")
    if media_summary:
        summary_parts.append(_escape(media_summary))
    facts_html = f'<div class="facts">{" · ".join(summary_parts)}</div>' if summary_parts else ""
    hero = (
        f'<img class="hero" src="{html.escape(hero_uri, quote=True)}" alt="">'
        if hero_uri
        else '<div class="hero unavailable">Local media preview unavailable</div>'
    )
    caption = metadata.caption if ordinal is None else (item_caption or "")
    caption_html = _escape(caption, "No caption was provided in the source metadata.")
    footer_parts = []
    if ordinal is not None and total is not None and total > 1:
        footer_parts.append(f'<span class="item-position">Item {ordinal} / {total}</span>')
    if metadata.published_at:
        footer_parts.append(f'<span class="published-at">{_escape(metadata.published_at)}</span>')
    if metadata.post_url:
        footer_parts.append(
            f'<span class="source-record">Source record · {_escape(metadata.post_url)}</span>'
        )
    footer = (
        f'<footer class="preview-footer">{"".join(footer_parts)}</footer>' if footer_parts else ""
    )
    return f"""<!doctype html>
<html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width={CSS_WIDTH}">
<style>
*{{box-sizing:border-box}} body{{margin:0;width:{CSS_WIDTH}px;background:#fff;color:#171717;
font-family:-apple-system,BlinkMacSystemFont,"Avenir Next","Helvetica Neue",Arial,sans-serif}}
.sheet{{width:{CSS_WIDTH}px;padding:28px;background:#fff;border:1px solid #e5e5e5}}
.identity{{display:flex;align-items:center;gap:12px;padding:14px 0}}
.avatar{{width:48px;height:48px;flex:0 0 48px;border-radius:50%;object-fit:cover;
background:#f2f2f2}}
.avatar-empty{{border:1px solid #e5e5e5}}
.name{{font-size:19px;line-height:1.2;font-weight:700}}
.handle{{margin-top:4px;color:#616161;font-size:15px}}
.facts{{padding:12px 2px 0;color:#555;font-size:12px;font-weight:600;line-height:1.4}}
.hero-wrap{{width:calc(100% + 56px);margin-left:-28px;min-height:120px;max-height:1200px;
background:#f4f4f4;display:flex;align-items:center;justify-content:center;overflow:hidden}}
.hero{{display:block;max-width:100%;max-height:1200px;
width:auto;height:auto;object-fit:contain}}
.unavailable{{width:100%;padding:50px 20px;text-align:center;color:#616161}}
.caption-block{{padding:16px 2px 8px}}
.caption{{font-size:16px;line-height:1.58;white-space:pre-wrap;overflow-wrap:anywhere}}
.preview-footer{{display:flex;flex-wrap:wrap;gap:6px 16px;margin-top:12px;padding:12px 2px 0;
border-top:1px solid #e5e5e5;color:#616161;font-size:10px;line-height:1.4;overflow-wrap:anywhere}}
.source-record{{overflow-wrap:anywhere}}
</style></head><body><main class="sheet">
{_identity_html(metadata, avatar_uri)}
<div class="hero-wrap">{hero}</div>
{facts_html}
<section class="caption-block"><div class="caption">{caption_html}</div></section>
{footer}
</main></body></html>"""


def _story_metadata(value: dict[str, Any] | None, fallback_username: str | None) -> PostMetadata:
    source = value if isinstance(value, dict) else {}
    normalized: dict[str, str] = {}
    # Story cards use the dedicated per-item caption field, never related-post descriptions.
    try:
        story_caption = _text(source.get("story_caption"), MAX_CAPTION_BYTES)
    except PreviewError:
        story_caption = None
    limits = {
        "username": MAX_FIELD_BYTES,
        "fullname": MAX_FIELD_BYTES,
        "date": MAX_FIELD_BYTES,
    }
    for key, limit in limits.items():
        try:
            text = _text(source.get(key), limit)
        except PreviewError:
            continue
        if text:
            normalized[key] = text

    # Story sidecars can inherit an aggregate post_date from a related Reel. The
    # per-media `date` is the only Story timestamp rendered here. `media_url` is
    # intentionally discarded; preview pixels always come from the local file.
    metadata = PostMetadata.from_mapping(normalized)
    metadata = replace(metadata, story_caption=story_caption)
    if metadata.username is None and fallback_username is not None:
        metadata = replace(metadata, username=fallback_username)
    return metadata


def _audio_credit(value: dict[str, Any] | None) -> str | None:
    if not isinstance(value, dict):
        return None
    try:
        title = _text(value.get("audio_title"), 80)
    except PreviewError:
        return None
    artist_value = value.get("audio_artist")
    if isinstance(artist_value, str):
        artists = [artist_value]
    elif isinstance(artist_value, list) and 0 < len(artist_value) <= 4:
        artists = artist_value
    else:
        return None
    try:
        safe_artists = [_text(artist, 80) for artist in artists]
    except PreviewError:
        return None
    if not title or any(artist is None for artist in safe_artists):
        return None
    artist = ", ".join(artist for artist in safe_artists if artist is not None)
    if not artist or len(f"{artist} · {title}".encode()) > 160:
        return None
    return f"{artist} · {title}"


def _story_card_html(
    metadata: PostMetadata,
    hero_uri: str | None,
    avatar_uri: str | None,
    *,
    ordinal: int,
    total: int,
    music: str | None = None,
) -> str:
    hero = (
        f'<img class="story-image" src="{html.escape(hero_uri, quote=True)}" alt="">'
        if hero_uri
        else '<div class="story-image unavailable">Local media preview unavailable</div>'
    )
    display_name = metadata.username or metadata.fullname
    name = _escape(display_name, "Creator unavailable")
    avatar = (
        f'<img class="avatar" src="{html.escape(avatar_uri, quote=True)}" alt="">'
        if avatar_uri
        else ""
    )
    timestamp = (
        f'<span class="story-time">{_escape(metadata.published_at)}</span>'
        if metadata.published_at
        else ""
    )
    progress = ""
    if total > 0:
        progress_percent = min(100, max(0, ordinal * 100 / total))
        progress = (
            f'<div class="position-cue" aria-label="Story {ordinal} of {total}">'
            f'<span class="position-cue-fill" style="width:{progress_percent:.2f}%"></span></div>'
        )
    subline_parts = []
    if metadata.fullname and metadata.username:
        subline_parts.append(f'<span class="story-fullname">{_escape(metadata.fullname)}</span>')
    if music:
        subline_parts.append(f'<span class="story-music">♪ {_escape(music)}</span>')
    if subline_parts:
        subline = f'<div class="creator-subline">{"".join(subline_parts)}</div>'
    else:
        subline = ""
    caption_bubble = ""
    if metadata.story_caption:
        caption_avatar = (
            f'<img class="story-caption-avatar" src="{html.escape(avatar_uri, quote=True)}" alt="">'
            if avatar_uri
            else ""
        )
        caption_bubble = (
            '<aside class="story-caption" aria-label="Story caption">'
            f'{caption_avatar}<div class="story-caption-bubble">'
            f'<div class="story-caption-text">{_escape(metadata.story_caption)}</div>'
            "</div></aside>"
        )
    theme = "has-media" if hero_uri else "media-missing"
    return f"""<!doctype html>
<html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width={CSS_WIDTH}">
<style>
*{{box-sizing:border-box}} body{{margin:0;width:{CSS_WIDTH}px;height:1280px;
background:#e9e4da;color:#202b30;
font-family:-apple-system,BlinkMacSystemFont,"Avenir Next","Helvetica Neue",Arial,sans-serif}}
.story-sheet{{position:relative;width:{CSS_WIDTH}px;height:1280px;overflow:hidden;
background:#171b1b}}
.story-image{{position:absolute;inset:0;width:100%;height:100%;object-fit:contain;
display:block}}
.unavailable{{display:flex;align-items:center;justify-content:center;padding:30px;text-align:center;
color:#fff;font-size:18px}}
.position-cue{{position:absolute;z-index:2;top:15px;left:15px;right:15px;height:3px;
overflow:hidden;border-radius:2px;background:rgba(255,255,255,.42)}}
.position-cue-fill{{display:block;height:100%;border-radius:inherit;background:#fff}}
.story-overlay{{position:absolute;z-index:2;top:31px;left:21px;right:21px;
display:flex;align-items:center;gap:16px;color:#fff}}
.avatar{{width:48px;height:48px;flex:0 0 48px;border-radius:50%;object-fit:cover;
}}
.creator-lines{{display:flex;flex-direction:column;justify-content:center;gap:4px;
min-width:0;max-width:calc(100% - 64px)}}
.creator-main{{display:flex;align-items:baseline;gap:12px;min-width:0}}
.creator-name{{min-width:0;max-width:340px;flex:0 1 auto;font-size:16px;line-height:19px;
font-weight:650;letter-spacing:.1px;white-space:nowrap;overflow:hidden;text-overflow:ellipsis}}
.story-time{{flex:0 0 auto;font-size:12px;line-height:15px;
font-variant-numeric:tabular-nums;white-space:nowrap}}
.creator-subline{{display:flex;align-items:center;gap:10px;min-width:0}}
.story-fullname{{min-width:0;max-width:230px;flex:0 1 auto;color:#fff;font-size:12px;
line-height:15px;white-space:nowrap;overflow:hidden;text-overflow:ellipsis}}
.story-music{{min-width:0;max-width:100%;color:#fff;font-size:13px;
line-height:16px;white-space:nowrap;overflow:hidden;text-overflow:ellipsis}}
.story-caption{{position:absolute;z-index:2;left:24px;bottom:39px;display:flex;
align-items:flex-end;gap:12px;width:max-content;max-width:min(560px,calc(100% - 48px))}}
.story-caption-bubble{{min-width:0;overflow:hidden;padding:12px 21px;
background:rgba(251,247,239,.96);border-radius:28px;color:#242320}}
.story-caption-avatar{{width:46px;height:46px;flex:0 0 46px;border-radius:50%;
object-fit:cover;transform:translateY(5px)}}
.story-caption-text{{min-width:0;overflow:hidden;
font-size:23px;line-height:1.3;white-space:pre-wrap;overflow-wrap:anywhere;
display:-webkit-box;-webkit-box-orient:vertical;-webkit-line-clamp:12}}
</style></head><body><main class="sheet story-sheet {theme}">
{hero}{progress}<header class="story-overlay">{avatar}<div class="creator-lines">
<div class="creator-main"><div class="creator-name">{name}</div>{timestamp}</div>
{subline}</div></header>{caption_bubble}
</main></body></html>"""


def _frame_from_descriptor(
    ffmpeg: Path,
    descriptor: int,
    size: int,
    destination: Path,
    *,
    source: str = "media",
) -> bytes | None:
    if size < 1 or size > MAX_MEDIA_BYTES:
        _report_preview_issue(f"{source}_no_frame")
        return None
    input_path = f"/dev/fd/{descriptor}"
    command = [
        str(ffmpeg),
        "-hide_banner",
        "-loglevel",
        "error",
        "-nostdin",
        "-protocol_whitelist",
        "file,pipe",
        "-max_alloc",
        str(128 * 1024 * 1024),
        "-max_pixels",
        "40000000",
        "-ss",
        "0",
        "-t",
        "1",
        "-i",
        input_path,
        "-map",
        "0:v:0",
        "-frames:v",
        "1",
        "-an",
        "-sn",
        "-dn",
        "-vf",
        "scale=1280:1280:force_original_aspect_ratio=decrease",
        "-threads",
        "1",
        "-filter_threads",
        "1",
        "-c:v",
        "png",
        "-compression_level",
        "6",
        "-fs",
        str(MAX_FRAME_BYTES),
        "-f",
        "image2",
        str(destination),
    ]
    try:
        result = subprocess.run(
            command,
            pass_fds=(descriptor,),
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            timeout=FFMPEG_TIMEOUT_SECONDS,
            check=False,
        )
    except subprocess.TimeoutExpired:
        _report_preview_issue(f"{source}_timeout")
        return None
    except OSError:
        _report_preview_issue(f"{source}_spawn_error")
        return None
    if result.returncode != 0:
        _report_preview_issue(f"{source}_decode_error")
        return None
    try:
        info = destination.stat()
    except FileNotFoundError:
        _report_preview_issue(f"{source}_no_frame")
        return None
    except OSError:
        _report_preview_issue(f"{source}_decode_error")
        return None
    if not stat.S_ISREG(info.st_mode) or info.st_size > MAX_FRAME_BYTES:
        _report_preview_issue(f"{source}_decode_error")
        return None
    if info.st_size < 1:
        _report_preview_issue(f"{source}_no_frame")
        return None
    try:
        os.chmod(destination, 0o600)
        data = destination.read_bytes()
    except OSError:
        _report_preview_issue(f"{source}_decode_error")
        return None
    if not data.startswith(b"\x89PNG\r\n\x1a\n"):
        _report_preview_issue(f"{source}_decode_error")
        return None
    return data


def _media_frame(
    ffmpeg: Path,
    input_fd: int,
    filename: str,
    temporary_dir: Path,
    ordinal: int,
) -> bytes | None:
    try:
        name = _valid_basename(filename)
        descriptor, info = _open_owned_file_at(input_fd, name, MAX_MEDIA_BYTES)
    except PreviewError:
        _report_preview_issue("media_no_frame")
        raise
    destination = temporary_dir / f"frame-{ordinal:03}.png"
    try:
        return _frame_from_descriptor(ffmpeg, descriptor, info.st_size, destination)
    finally:
        os.close(descriptor)
        with suppress(FileNotFoundError):
            destination.unlink()


def _avatar_frame(ffmpeg: Path, avatar: Path | None, temporary_dir: Path) -> bytes | None:
    if avatar is None:
        return None
    if not avatar.is_absolute() or ".." in avatar.parts:
        _report_preview_issue("avatar_input_invalid")
        return None
    extension = avatar.suffix.lower().lstrip(".")
    if extension not in {"avif", "gif", "jpeg", "jpg", "png", "webp"}:
        _report_preview_issue("avatar_input_invalid")
        return None
    try:
        parent_fd = _open_private_directory(avatar.parent)
    except PreviewError:
        _report_preview_issue("avatar_input_invalid")
        return None
    try:
        try:
            descriptor, info = _open_owned_file_at(parent_fd, avatar.name, MAX_AVATAR_BYTES)
        except PreviewError:
            _report_preview_issue("avatar_input_invalid")
            return None
        try:
            return _frame_from_descriptor(
                ffmpeg,
                descriptor,
                info.st_size,
                temporary_dir / "avatar.png",
                source="avatar",
            )
        finally:
            os.close(descriptor)
            with suppress(FileNotFoundError):
                (temporary_dir / "avatar.png").unlink()
    finally:
        os.close(parent_fd)


def _is_heif(data: bytes) -> bool:
    return (
        len(data) >= 12
        and data[4:8] == b"ftyp"
        and data[8:12]
        in {
            b"heic",
            b"heix",
            b"hevc",
            b"hevx",
            b"mif1",
        }
    )


def _convert_heic(png: bytes, sips: Path | None, temporary_dir: Path, stem: str) -> bytes | None:
    if sips is None or not png.startswith(b"\x89PNG\r\n\x1a\n"):
        return None
    source = temporary_dir / f"{stem}.capture.png"
    destination = temporary_dir / f"{stem}.capture.heic"
    try:
        source.write_bytes(png)
        os.chmod(source, 0o600)
        result = subprocess.run(
            [
                str(sips),
                "-s",
                "format",
                "heic",
                "-s",
                "formatOptions",
                "88",
                str(source),
                "--out",
                str(destination),
            ],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            timeout=SIPS_TIMEOUT_SECONDS,
            check=False,
        )
        if result.returncode != 0:
            return None
        info = destination.stat()
        if not stat.S_ISREG(info.st_mode) or not 1 <= info.st_size <= MAX_CARD_BYTES:
            return None
        os.chmod(destination, 0o600)
        data = destination.read_bytes()
    except (OSError, subprocess.TimeoutExpired):
        return None
    return data if _is_heif(data) else None


def _jpeg_name(stem: str) -> str:
    return f"{stem}.jpg"


def _output_name(stem: str, extension: str) -> str:
    if stem == "post":
        return f"post.{extension}"
    if re.fullmatch(r"item-[0-9]{3,3}", stem) is None:
        raise PreviewError("invalid preview label")
    return f"{stem}.{extension}"


async def _capture_cards(
    cards: Iterable[PreviewCard],
    chrome: Path,
    temporary_dir: Path,
    sips: Path | None,
    *,
    on_rendered: Callable[[RenderedCard], None] | None = None,
) -> list[RenderedCard] | list[str]:
    try:
        from playwright.async_api import async_playwright
    except Exception:
        raise PreviewError("preview renderer is unavailable") from None

    async with async_playwright() as playwright:
        try:
            browser = await playwright.chromium.launch(
                executable_path=str(chrome),
                headless=True,
                args=["--mute-audio", "--disable-background-networking", "--disable-gpu"],
            )
        except Exception:
            raise PreviewError("preview browser is unavailable") from None
        try:
            cdp = await browser.new_browser_cdp_session()
            arguments = (await cdp.send("Browser.getBrowserCommandLine"))["arguments"]
            if "--mute-audio" not in arguments:
                raise PreviewError("browser audio mute could not be verified")
            context = await browser.new_context(
                viewport={"width": CSS_WIDTH, "height": 1200},
                device_scale_factor=2,
                java_script_enabled=False,
                offline=True,
                service_workers="block",
            )

            async def deny_external(route: Any) -> None:
                try:
                    if route.request.url.startswith("data:"):
                        await route.continue_()
                    else:
                        await route.abort()
                except Exception:
                    return

            await context.route(re.compile(r"^(?!data:)"), deny_external)
            page = await context.new_page()
            rendered: list[RenderedCard] = []
            rendered_names: list[str] = []
            for card in cards:
                try:
                    await page.set_content(card.html, wait_until="load", timeout=PAGE_TIMEOUT_MS)
                    await page.wait_for_function(
                        "Array.from(document.images)"
                        ".every(image => image.complete && image.naturalWidth > 0)",
                        timeout=PAGE_TIMEOUT_MS,
                    )
                    card_element = page.locator(".sheet")
                    png = await card_element.screenshot(type="png", animations="disabled")
                    if (
                        not isinstance(png, bytes)
                        or len(png) > MAX_CARD_BYTES
                        or not png.startswith(b"\x89PNG\r\n\x1a\n")
                    ):
                        raise PreviewError("browser returned an invalid preview image")
                    heic = await asyncio.to_thread(
                        _convert_heic, png, sips, temporary_dir, card.stem
                    )
                    if heic is not None:
                        output = RenderedCard(_output_name(card.stem, "heic"), heic)
                        if on_rendered is None:
                            rendered.append(output)
                        else:
                            on_rendered(output)
                            rendered_names.append(output.filename)
                        continue
                    jpeg = await card_element.screenshot(
                        type="jpeg", quality=94, animations="disabled"
                    )
                    if not isinstance(jpeg, bytes) or not jpeg.startswith(b"\xff\xd8"):
                        raise PreviewError("browser returned an invalid preview image")
                    if len(jpeg) > MAX_CARD_BYTES:
                        raise PreviewError("preview image exceeds its size limit")
                    output = RenderedCard(_jpeg_name(card.stem), jpeg)
                    if on_rendered is None:
                        rendered.append(output)
                    else:
                        on_rendered(output)
                        rendered_names.append(output.filename)
                except PreviewError:
                    raise
                except Exception:
                    raise PreviewError("preview rendering failed") from None
                finally:
                    for suffix in ("capture.png", "capture.heic"):
                        with suppress(FileNotFoundError):
                            (temporary_dir / f"{card.stem}.{suffix}").unlink()
            await context.close()
            return rendered if on_rendered is None else rendered_names
        finally:
            await browser.close()


def _validate_output_contents(
    directory_fd: int, allowed_private_directory: str | None = None
) -> list[str]:
    names = os.listdir(directory_fd)
    for name in names:
        if name == allowed_private_directory:
            info = os.stat(name, dir_fd=directory_fd, follow_symlinks=False)
            if (
                not stat.S_ISDIR(info.st_mode)
                or info.st_uid != os.getuid()
                or stat.S_IMODE(info.st_mode) != 0o700
            ):
                raise PreviewError("preview work directory failed validation")
            continue
        if name not in {"post.heic", "post.jpg"} and _ITEM_NAME.fullmatch(name) is None:
            raise PreviewError("preview output directory contains an unexpected entry")
        info = os.stat(name, dir_fd=directory_fd, follow_symlinks=False)
        if (
            not stat.S_ISREG(info.st_mode)
            or info.st_uid != os.getuid()
            or info.st_nlink != 1
            or stat.S_IMODE(info.st_mode) != 0o600
        ):
            raise PreviewError("existing preview output failed validation")
    return names


def _validated_rendered_data(card: RenderedCard) -> None:
    if (
        card.filename not in {"post.heic", "post.jpg"}
        and _ITEM_NAME.fullmatch(card.filename) is None
    ):
        raise PreviewError("rendered preview failed validation")
    if not card.data or len(card.data) > MAX_CARD_BYTES:
        raise PreviewError("rendered preview failed validation")
    if card.filename.endswith(".heic") and not _is_heif(card.data):
        raise PreviewError("rendered preview failed validation")
    if card.filename.endswith(".jpg") and not card.data.startswith(b"\xff\xd8"):
        raise PreviewError("rendered preview failed validation")


def _spool_rendered_card(staging_fd: int, card: RenderedCard) -> None:
    _validated_rendered_data(card)
    flags = os.O_WRONLY | os.O_CREAT | os.O_EXCL | getattr(os, "O_NOFOLLOW", 0)
    try:
        descriptor = os.open(card.filename, flags, 0o600, dir_fd=staging_fd)
    except OSError:
        raise PreviewError("preview staging failed") from None
    try:
        view = memoryview(card.data)
        while view:
            view = view[os.write(descriptor, view) :]
        os.fchmod(descriptor, 0o600)
        os.fsync(descriptor)
    finally:
        os.close(descriptor)


def _publish_staged_outputs(directory_fd: int, temporary_dir: Path, filenames: list[str]) -> None:
    existing = _validate_output_contents(directory_fd, temporary_dir.name)
    staging_fd = _open_private_directory(temporary_dir)
    try:
        if os.fstat(staging_fd).st_dev != os.fstat(directory_fd).st_dev:
            raise PreviewError("preview work directory is on another volume")
        if len(filenames) > MAX_FILES or len(set(filenames)) != len(filenames):
            raise PreviewError("preview output count is invalid")
        new_names = set(filenames)
        total_bytes = 0
        for filename in filenames:
            if filename not in {"post.heic", "post.jpg"} and _ITEM_NAME.fullmatch(filename) is None:
                raise PreviewError("rendered preview failed validation")
            descriptor, info = _open_owned_file_at(staging_fd, filename, MAX_CARD_BYTES)
            try:
                prefix = os.read(descriptor, 12)
                after = os.fstat(descriptor)
                if (info.st_dev, info.st_ino, info.st_size, info.st_mtime_ns) != (
                    after.st_dev,
                    after.st_ino,
                    after.st_size,
                    after.st_mtime_ns,
                ):
                    raise PreviewError("staged preview changed while validating")
            finally:
                os.close(descriptor)
            if filename.endswith(".heic") and not _is_heif(prefix):
                raise PreviewError("rendered preview failed validation")
            if filename.endswith(".jpg") and not prefix.startswith(b"\xff\xd8"):
                raise PreviewError("rendered preview failed validation")
            total_bytes += info.st_size
            if total_bytes > MAX_TOTAL_CARD_BYTES:
                raise PreviewError("preview outputs exceed their size limit")
        for filename in filenames:
            os.replace(filename, filename, src_dir_fd=staging_fd, dst_dir_fd=directory_fd)
        for name in existing:
            if name != temporary_dir.name and name not in new_names:
                os.unlink(name, dir_fd=directory_fd)
        os.fsync(directory_fd)
    finally:
        os.close(staging_fd)


def _publish_outputs(directory_fd: int, temporary_dir: Path, rendered: list[RenderedCard]) -> None:
    staging_fd = _open_private_directory(temporary_dir)
    try:
        if (
            len(rendered) > MAX_FILES
            or sum(len(card.data) for card in rendered) > MAX_TOTAL_CARD_BYTES
        ):
            raise PreviewError("preview outputs exceed their size limit")
        for card in rendered:
            _spool_rendered_card(staging_fd, card)
    finally:
        os.close(staging_fd)
    _publish_staged_outputs(directory_fd, temporary_dir, [card.filename for card in rendered])


def _sips_executable() -> Path | None:
    if sys.platform != "darwin" or not SIPS_PATH.is_file() or not os.access(SIPS_PATH, os.X_OK):
        return None
    return SIPS_PATH


def _resolve_executable(path: Path, *, allow_path_lookup: bool) -> Path:
    candidate = path
    if not candidate.is_absolute():
        if (
            not allow_path_lookup
            or candidate.name != str(candidate)
            or str(candidate) in {"", ".", ".."}
        ):
            raise PreviewError("renderer paths must be absolute")
        found = shutil.which(str(candidate))
        if found is None:
            raise PreviewError("preview decoder is unavailable")
        candidate = Path(found)
    try:
        resolved = candidate.resolve(strict=True)
        info = resolved.stat()
    except OSError:
        raise PreviewError("preview executable is unavailable") from None
    if not stat.S_ISREG(info.st_mode) or not os.access(resolved, os.X_OK):
        raise PreviewError("preview executable is unavailable")
    return resolved


def _media_summary(files: list[str]) -> str:
    photos = 0
    videos = 0
    for filename in files:
        extension = Path(filename).suffix.lower().lstrip(".")
        photos += int(extension in PHOTO_EXTENSIONS)
        videos += int(extension in VIDEO_EXTENSIONS)
    total = photos + videos
    item_label = "item" if total == 1 else "items"
    photo_label = "photo" if photos == 1 else "photos"
    video_label = "video" if videos == 1 else "videos"
    return f"{total} {item_label} · {photos} {photo_label} · {videos} {video_label}"


def _validated_username(value: str | None) -> str | None:
    if value is None:
        return None
    if not isinstance(value, str) or _USERNAME.fullmatch(value) is None:
        raise PreviewError("invalid fallback username")
    return value


def _story_cards(
    input_fd: int,
    files: list[str],
    ffmpeg: Path,
    temporary_dir: Path,
    avatar_uri: str | None,
    fallback_username: str | None,
    metadata_fd: int | None = None,
) -> Iterable[PreviewCard]:
    total = len(files)
    for ordinal, filename in enumerate(files, 1):
        try:
            row = _read_sidecar(
                metadata_fd if metadata_fd is not None else input_fd,
                f"{ordinal:03}.jpg" if metadata_fd is not None else filename,
            )
        except PreviewError:
            row = None
        metadata = _story_metadata(row, fallback_username)
        try:
            frame = _media_frame(ffmpeg, input_fd, filename, temporary_dir, ordinal)
        except PreviewError:
            _report_preview_issue("media_no_frame")
            frame = None
        yield PreviewCard(
            f"item-{ordinal:03}",
            _story_card_html(
                metadata,
                _data_uri(frame),
                avatar_uri,
                ordinal=ordinal,
                total=total,
                music=_audio_credit(row),
            ),
        )


def render_previews(
    input_dir: Path,
    output_dir: Path,
    files: list[str],
    chrome: Path,
    ffmpeg: Path,
    *,
    avatar: Path | None = None,
    metadata_dir: Path | None = None,
    sips: Path | None = None,
    story: bool = False,
    username: str | None = None,
) -> list[str]:
    if not 1 <= len(files) <= MAX_FILES:
        raise PreviewError("invalid preview file count")
    safe_files = [_valid_basename(name) for name in files]
    if len(set(safe_files)) != len(safe_files):
        raise PreviewError("duplicate preview filename")
    chrome = _resolve_executable(chrome, allow_path_lookup=False)
    try:
        ffmpeg = _resolve_executable(ffmpeg, allow_path_lookup=True)
    except PreviewError:
        _report_preview_issue("media_spawn_error")
        raise
    fallback_username = _validated_username(username) if story else None

    input_fd = _open_private_directory(input_dir)
    metadata_fd: int | None = None
    output_fd: int | None = None
    temporary: tempfile.TemporaryDirectory[str] | None = None
    try:
        if metadata_dir is not None:
            metadata_fd = _open_private_directory(metadata_dir)
        output_fd = _open_private_directory(output_dir)
        _validate_output_contents(output_fd)
        temporary = tempfile.TemporaryDirectory(prefix="instagram-preview-", dir=output_dir)
        temporary_dir = Path(temporary.name)
        if story:
            try:
                avatar_frame = _avatar_frame(ffmpeg, avatar, temporary_dir)
            except PreviewError:
                avatar_frame = None
            cards = _story_cards(
                input_fd,
                safe_files,
                ffmpeg,
                temporary_dir,
                _data_uri(avatar_frame),
                fallback_username,
                metadata_fd,
            )
            staging_fd = _open_private_directory(temporary_dir)
            staged_names: list[str] = []
            total_bytes = 0

            def spool(card: RenderedCard) -> None:
                nonlocal total_bytes
                _validated_rendered_data(card)
                total_bytes += len(card.data)
                if total_bytes > MAX_TOTAL_CARD_BYTES or len(staged_names) >= MAX_FILES:
                    raise PreviewError("preview outputs exceed their size limit")
                expected = f"item-{len(staged_names) + 1:03}"
                if not card.filename.startswith(expected + "."):
                    raise PreviewError("story preview order is invalid")
                _spool_rendered_card(staging_fd, card)
                staged_names.append(card.filename)

            try:
                try:
                    captured_names = asyncio.run(
                        _capture_cards(
                            cards,
                            chrome,
                            temporary_dir,
                            sips if sips is not None else _sips_executable(),
                            on_rendered=spool,
                        )
                    )
                except Exception:
                    _report_preview_issue("render_failed")
                    raise
            finally:
                os.close(staging_fd)
            if captured_names != staged_names or len(staged_names) != len(safe_files):
                raise PreviewError("story previews are incomplete")
            _publish_staged_outputs(output_fd, temporary_dir, staged_names)
            return staged_names

        metadata_rows = []
        for ordinal, name in enumerate(safe_files, 1):
            try:
                metadata_rows.append(
                    _read_sidecar(
                        metadata_fd if metadata_fd is not None else input_fd,
                        f"{ordinal:03}.jpg" if metadata_fd is not None else name,
                    )
                )
            except PreviewError:
                metadata_rows.append(None)
        source_metadata = next((row for row in metadata_rows if row is not None), None)
        if source_metadata is None:
            raise PreviewError("Instagram post metadata is unavailable")
        metadata = PostMetadata.from_mapping(source_metadata)
        media_summary = _media_summary(safe_files)

        hero_frame = _media_frame(ffmpeg, input_fd, safe_files[0], temporary_dir, 0)
        avatar_frame = _avatar_frame(ffmpeg, avatar, temporary_dir)
        hero_uri = _data_uri(hero_frame)
        avatar_uri = _data_uri(avatar_frame)
        cards = [
            PreviewCard(
                "post",
                _card_html(metadata, hero_uri, avatar_uri, media_summary=media_summary),
            )
        ]
        for ordinal, row in enumerate(metadata_rows, 1):
            if row is None:
                continue
            item_caption = _caption_for_item(row, metadata.caption)
            if item_caption is None:
                continue
            frame = (
                hero_frame
                if ordinal == 1
                else _media_frame(ffmpeg, input_fd, safe_files[ordinal - 1], temporary_dir, ordinal)
            )
            cards.append(
                PreviewCard(
                    f"item-{ordinal:03}",
                    _card_html(
                        metadata,
                        _data_uri(frame),
                        avatar_uri,
                        item_caption=item_caption,
                        ordinal=ordinal,
                        total=len(safe_files),
                        media_summary=media_summary,
                    ),
                )
            )
        try:
            rendered = asyncio.run(
                _capture_cards(
                    cards,
                    chrome,
                    temporary_dir,
                    sips if sips is not None else _sips_executable(),
                )
            )
        except Exception:
            _report_preview_issue("render_failed")
            raise
        _publish_outputs(output_fd, temporary_dir, rendered)
        return [card.filename for card in rendered]
    finally:
        if temporary is not None:
            temporary.cleanup()
        os.close(input_fd)
        if metadata_fd is not None:
            os.close(metadata_fd)
        if output_fd is not None:
            os.close(output_fd)


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--chrome", type=Path, required=True)
    parser.add_argument("--ffmpeg", type=Path, required=True)
    parser.add_argument("--input-dir", type=Path, required=True)
    parser.add_argument("--output-dir", type=Path, required=True)
    parser.add_argument("--files", nargs="+", required=True)
    parser.add_argument("--avatar", type=Path)
    parser.add_argument("--metadata-dir", type=Path)
    parser.add_argument("--story", action="store_true")
    parser.add_argument("--username")
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    diagnostics = _PreviewDiagnostics()
    token = _ACTIVE_PREVIEW_DIAGNOSTICS.set(diagnostics)
    try:
        args = parse_args(argv)
        render_previews(
            args.input_dir,
            args.output_dir,
            args.files,
            args.chrome,
            args.ffmpeg,
            avatar=args.avatar,
            metadata_dir=args.metadata_dir,
            story=args.story,
            username=args.username,
        )
        return 0
    except PreviewError:
        _report_preview_issue("render_failed")
        sys.stderr.write("Instagram preview generation failed\n")
        return 1
    except Exception:
        # Do not surface metadata, local paths, provider URLs, or media errors.
        _report_preview_issue("render_failed")
        sys.stderr.write("Instagram preview generation failed\n")
        return 1
    finally:
        _ACTIVE_PREVIEW_DIAGNOSTICS.reset(token)


if __name__ == "__main__":
    raise SystemExit(main())
