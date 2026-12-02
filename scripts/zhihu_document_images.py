"""Best-effort, allowlisted public raster preparation for offline Zhihu exports."""

from __future__ import annotations

import base64
import http.client
import re
import ssl
import time
from dataclasses import dataclass
from html.parser import HTMLParser
from urllib.parse import urljoin, urlsplit, urlunsplit

MAX_IMAGE_COUNT = 24
MAX_PARSED_IMAGE_ELEMENTS = 256
MAX_REDIRECTS_PER_IMAGE = 3
MAX_TOTAL_REQUESTS = 48
MAX_IMAGE_BYTES = 8 * 1024 * 1024
MAX_TOTAL_IMAGE_BYTES = 16 * 1024 * 1024
MAX_TOTAL_ENCODED_BYTES = 24 * 1024 * 1024
MAX_TOTAL_DURATION_SECONDS = 30.0
MAX_CONNECTION_TIMEOUT_SECONDS = 5.0
MAX_URL_LENGTH = 4096
MAX_BODY_CHARACTERS = 4 * 1024 * 1024
MAX_SUPPRESSED_TAG_DEPTH = 64
_READ_CHUNK_BYTES = 64 * 1024

_ALLOWED_HOST = re.compile(r"pic[a-z0-9]*\.zhimg\.com\Z", re.IGNORECASE)
IMAGE_SOURCE_ATTRIBUTES = (
    "data-original",
    "data-actualsrc",
    "data-actual-src",
    "data-original-src",
    "data-origin-src",
    "data-backsrc",
    "data-croporisrc",
    "data-lazy-src",
    "data-src",
    "data-thumbnail",
    "data-default-watermark-src",
    "src",
)
_DROP_CONTENT_TAGS = frozenset(
    {
        "applet",
        "audio",
        "button",
        "canvas",
        "datalist",
        "embed",
        "form",
        "frame",
        "frameset",
        "head",
        "iframe",
        "math",
        "noscript",
        "object",
        "option",
        "portal",
        "script",
        "select",
        "style",
        "svg",
        "template",
        "textarea",
        "title",
        "video",
    }
)
_VOID_DROP_TAGS = frozenset({"embed", "frame"})
_REDIRECT_STATUSES = frozenset({301, 302, 303, 307, 308})


def raster_format(data: bytes) -> str | None:
    """Return an approved raster MIME subtype only when its magic is present."""

    if data.startswith(b"\xff\xd8\xff"):
        return "jpeg"
    if data.startswith(b"\x89PNG\r\n\x1a\n"):
        return "png"
    if data.startswith((b"GIF87a", b"GIF89a")):
        return "gif"
    if len(data) >= 12 and data[:4] == b"RIFF" and data[8:12] == b"WEBP":
        return "webp"
    if len(data) >= 16 and data[4:8] == b"ftyp":
        box_size = int.from_bytes(data[:4], "big")
        if 16 <= box_size <= len(data) and (
            data[8:12] in {b"avif", b"avis"}
            or any(
                data[index : index + 4] in {b"avif", b"avis"} for index in range(16, box_size, 4)
            )
        ):
            return "avif"
    return None


class _ArticleImageParser(HTMLParser):
    def __init__(self) -> None:
        super().__init__(convert_charrefs=True)
        self.image_candidates: list[list[str]] = []
        self._suppressed_tags: list[str] = []
        self._suppression_overflow = False
        self._image_elements_seen = 0

    def _attrs_by_name(self, attrs: list[tuple[str, str | None]]) -> dict[str, str | None]:
        result: dict[str, str | None] = {}
        for name, value in attrs:
            result.setdefault(name.lower(), value)
        return result

    def _record_image(self, attrs: list[tuple[str, str | None]]) -> None:
        self._image_elements_seen += 1
        if self._image_elements_seen > MAX_PARSED_IMAGE_ELEMENTS:
            return
        values = self._attrs_by_name(attrs)
        candidates = []
        for name in IMAGE_SOURCE_ATTRIBUTES:
            value = values.get(name)
            if value is not None and value.strip():
                candidates.append(value)
        if candidates:
            self.image_candidates.append(candidates)

    def handle_starttag(self, tag: str, attrs: list[tuple[str, str | None]]) -> None:
        tag = tag.lower()
        if self._suppression_overflow:
            return
        if self._suppressed_tags:
            if tag in _DROP_CONTENT_TAGS and tag not in _VOID_DROP_TAGS:
                if len(self._suppressed_tags) >= MAX_SUPPRESSED_TAG_DEPTH:
                    self._suppression_overflow = True
                    return
                self._suppressed_tags.append(tag)
            return
        if tag in _DROP_CONTENT_TAGS:
            if tag in _VOID_DROP_TAGS:
                return
            self._suppressed_tags.append(tag)
        elif tag == "img":
            self._record_image(attrs)

    def handle_startendtag(self, tag: str, attrs: list[tuple[str, str | None]]) -> None:
        tag = tag.lower()
        if self._suppression_overflow:
            return
        if self._suppressed_tags:
            return
        if tag == "img":
            self._record_image(attrs)

    def handle_endtag(self, tag: str) -> None:
        tag = tag.lower()
        if self._suppression_overflow:
            return
        if tag in self._suppressed_tags:
            index = len(self._suppressed_tags) - 1 - self._suppressed_tags[::-1].index(tag)
            del self._suppressed_tags[index:]


def _public_https_url(value: str, *, base_url: str | None = None) -> str | None:
    if not value or len(value) > MAX_URL_LENGTH:
        return None
    if any(ord(char) <= 0x20 or ord(char) > 0x7E for char in value) or "\\" in value:
        return None

    candidate = value
    if candidate.startswith("//"):
        candidate = "https:" + candidate
    elif base_url is not None:
        try:
            candidate = urljoin(base_url, candidate)
        except ValueError:
            return None

    try:
        parsed = urlsplit(candidate)
        hostname = parsed.hostname
        port = parsed.port
    except ValueError:
        return None
    if (
        parsed.scheme.lower() != "https"
        or not parsed.netloc
        or hostname is None
        or not _ALLOWED_HOST.fullmatch(hostname.lower())
        or parsed.username is not None
        or parsed.password is not None
        or port not in (None, 443)
    ):
        return None

    normalized_host = hostname.lower()
    path = parsed.path or "/"
    return urlunsplit(("https", normalized_host, path, parsed.query, ""))


@dataclass
class _FetchBudget:
    deadline: float
    requests: int = 0
    downloaded_bytes: int = 0


class _FetchRejected(Exception):
    """Internal bounded failure; callers leave that image unmapped."""


def _remaining_seconds(budget: _FetchBudget) -> float:
    remaining = budget.deadline - time.monotonic()
    if remaining <= 0:
        raise _FetchRejected("time budget exhausted")
    return remaining


def _request_target(url: str) -> str:
    parsed = urlsplit(url)
    path = parsed.path or "/"
    return f"{path}?{parsed.query}" if parsed.query else path


def _download_public_image(url: str, budget: _FetchBudget) -> bytes:
    current_url = _public_https_url(url)
    if current_url is None:
        raise _FetchRejected("URL is not an allowlisted HTTPS image")

    for redirect_count in range(MAX_REDIRECTS_PER_IMAGE + 1):
        remaining = _remaining_seconds(budget)
        if budget.requests >= MAX_TOTAL_REQUESTS:
            raise _FetchRejected("request count budget exhausted")
        budget.requests += 1

        parsed = urlsplit(current_url)
        hostname = parsed.hostname
        if hostname is None:
            raise _FetchRejected("URL has no host")
        timeout = min(remaining, MAX_CONNECTION_TIMEOUT_SECONDS)
        connection = http.client.HTTPSConnection(
            hostname,
            port=parsed.port or 443,
            timeout=timeout,
            context=ssl.create_default_context(),
        )
        response = None
        try:
            connection.request("GET", _request_target(current_url))
            remaining = _remaining_seconds(budget)
            if connection.sock is not None:
                connection.sock.settimeout(min(remaining, MAX_CONNECTION_TIMEOUT_SECONDS))
            response = connection.getresponse()
            if response.status in _REDIRECT_STATUSES:
                if redirect_count >= MAX_REDIRECTS_PER_IMAGE:
                    raise _FetchRejected("redirect limit exhausted")
                location = response.getheader("Location")
                next_url = _public_https_url(location or "", base_url=current_url)
                if next_url is None:
                    raise _FetchRejected("redirect target is not allowlisted")
                current_url = next_url
                continue
            if response.status != 200:
                raise _FetchRejected("image request was not successful")

            content_length = response.getheader("Content-Length")
            if content_length is not None:
                if not content_length.isdecimal():
                    raise _FetchRejected("invalid image length")
                if int(content_length) > MAX_IMAGE_BYTES:
                    raise _FetchRejected("image exceeds byte limit")

            image_bytes = bytearray()
            while True:
                remaining = _remaining_seconds(budget)
                image_remaining = MAX_IMAGE_BYTES - len(image_bytes)
                total_remaining = MAX_TOTAL_IMAGE_BYTES - budget.downloaded_bytes
                if image_remaining < 0 or total_remaining < 0:
                    raise _FetchRejected("image byte budget exhausted")
                read_size = min(_READ_CHUNK_BYTES, image_remaining + 1, total_remaining + 1)
                if connection.sock is not None:
                    connection.sock.settimeout(min(remaining, MAX_CONNECTION_TIMEOUT_SECONDS))
                read_chunk = getattr(response, "read1", response.read)
                chunk = read_chunk(read_size)
                if not chunk:
                    break
                budget.downloaded_bytes += len(chunk)
                image_bytes.extend(chunk)
                if len(image_bytes) > MAX_IMAGE_BYTES:
                    raise _FetchRejected("image exceeds byte limit")
                if budget.downloaded_bytes > MAX_TOTAL_IMAGE_BYTES:
                    raise _FetchRejected("total image byte budget exhausted")
            _remaining_seconds(budget)
            return bytes(image_bytes)
        finally:
            if response is not None:
                response.close()
            connection.close()

    raise _FetchRejected("redirect limit exhausted")


def _data_uri(image_bytes: bytes) -> str | None:
    image_type = raster_format(image_bytes)
    if image_type is None:
        return None
    encoded = base64.b64encode(image_bytes).decode("ascii")
    return f"data:image/{image_type};base64,{encoded}"


def fetch_public_images(body_html: str, existing: dict[str, str]) -> dict[str, str]:
    """Fetch eligible public raster images, preserving all pre-supplied mappings."""

    merged = dict(existing)
    if not isinstance(body_html, str) or len(body_html) > MAX_BODY_CHARACTERS:
        return merged
    parser = _ArticleImageParser()
    try:
        parser.feed(body_html)
        parser.close()
    except Exception:
        return merged

    grouped_sources: dict[str, list[str]] = {}
    for candidates in parser.image_candidates:
        if any(source in merged for source in candidates):
            continue
        for source in candidates:
            request_url = _public_https_url(source)
            if request_url is None:
                continue
            sources = grouped_sources.setdefault(request_url, [])
            if source not in sources:
                sources.append(source)
            break

    existing_encoded_bytes = sum(len(value) for value in merged.values() if isinstance(value, str))
    encoded_bytes = existing_encoded_bytes
    budget = _FetchBudget(deadline=time.monotonic() + MAX_TOTAL_DURATION_SECONDS)

    for image_index, (request_url, source_keys) in enumerate(grouped_sources.items()):
        if image_index >= MAX_IMAGE_COUNT:
            break
        if budget.requests >= MAX_TOTAL_REQUESTS:
            break
        if budget.downloaded_bytes >= MAX_TOTAL_IMAGE_BYTES:
            break
        if encoded_bytes >= MAX_TOTAL_ENCODED_BYTES:
            break
        try:
            image_bytes = _download_public_image(request_url, budget)
        except (  # Best effort: failures remain unmapped for the renderer warning.
            _FetchRejected,
            OSError,
            http.client.HTTPException,
            TimeoutError,
        ):
            continue

        data_uri = _data_uri(image_bytes)
        if data_uri is None:
            continue
        next_encoded_bytes = encoded_bytes + len(data_uri) * len(source_keys)
        if next_encoded_bytes > MAX_TOTAL_ENCODED_BYTES:
            continue
        encoded_bytes = next_encoded_bytes
        for source in source_keys:
            merged.setdefault(source, data_uri)
    return merged
