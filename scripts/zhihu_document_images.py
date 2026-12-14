"""Best-effort, allowlisted public raster preparation for offline Zhihu exports."""

from __future__ import annotations

import base64
import http.client
import json
import re
import ssl
import subprocess
import sys
import time
from dataclasses import dataclass
from html.parser import HTMLParser
from pathlib import Path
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
MAX_WORKER_TIMEOUT_SECONDS = MAX_TOTAL_DURATION_SECONDS + 2.0
MAX_WORKER_INPUT_BYTES = 80 * 1024 * 1024
MAX_WORKER_OUTPUT_BYTES = MAX_WORKER_INPUT_BYTES + MAX_TOTAL_ENCODED_BYTES + 1024 * 1024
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

    def __init__(self, message: str, *, stop_fetching: bool = False) -> None:
        super().__init__(message)
        self.stop_fetching = stop_fetching


def _remaining_seconds(budget: _FetchBudget) -> float:
    remaining = budget.deadline - time.monotonic()
    if remaining <= 0:
        raise _FetchRejected("time budget exhausted", stop_fetching=True)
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
            raise _FetchRejected("request count budget exhausted", stop_fetching=True)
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

            content_length_header = response.getheader("Content-Length")
            content_length: int | None = None
            if content_length_header is not None:
                if not content_length_header.isdecimal():
                    raise _FetchRejected("invalid image length")
                content_length = int(content_length_header)
                if content_length > MAX_IMAGE_BYTES:
                    raise _FetchRejected("image exceeds byte limit")
                if content_length > MAX_TOTAL_IMAGE_BYTES - budget.downloaded_bytes:
                    raise _FetchRejected("image exceeds remaining total byte budget")

            image_bytes = bytearray()
            while True:
                remaining = _remaining_seconds(budget)
                image_remaining = MAX_IMAGE_BYTES - len(image_bytes)
                total_remaining = MAX_TOTAL_IMAGE_BYTES - budget.downloaded_bytes
                if image_remaining < 0:
                    raise _FetchRejected("image byte budget exhausted")
                if total_remaining <= 0:
                    if content_length is not None and len(image_bytes) >= content_length:
                        break
                    raise _FetchRejected("total image byte budget exhausted", stop_fetching=True)
                read_size = min(_READ_CHUNK_BYTES, image_remaining + 1, total_remaining)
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

    existing_encoded_bytes = sum(len(value) for value in merged.values() if isinstance(value, str))
    encoded_bytes = existing_encoded_bytes
    budget = _FetchBudget(deadline=time.monotonic() + MAX_TOTAL_DURATION_SECONDS)
    attempted_urls: set[str] = set()
    url_results: dict[str, str | None] = {}

    for candidates in parser.image_candidates:
        if any(source in merged for source in candidates):
            continue
        stop_fetching = False
        for source in candidates:
            request_url = _public_https_url(source)
            if request_url is None:
                continue
            if request_url in url_results:
                data_uri = url_results[request_url]
                if data_uri is None:
                    continue
                if encoded_bytes + len(data_uri) > MAX_TOTAL_ENCODED_BYTES:
                    continue
                merged[source] = data_uri
                encoded_bytes += len(data_uri)
                break

            if (
                encoded_bytes >= MAX_TOTAL_ENCODED_BYTES
                or budget.downloaded_bytes >= MAX_TOTAL_IMAGE_BYTES
                or budget.requests >= MAX_TOTAL_REQUESTS
                or len(attempted_urls) >= MAX_IMAGE_COUNT
            ):
                stop_fetching = True
                break

            attempted_urls.add(request_url)
            try:
                image_bytes = _download_public_image(request_url, budget)
            except _FetchRejected as error:
                url_results[request_url] = None
                if error.stop_fetching:
                    stop_fetching = True
                    break
                continue
            except (OSError, http.client.HTTPException, TimeoutError):
                url_results[request_url] = None
                continue

            data_uri = _data_uri(image_bytes)
            url_results[request_url] = data_uri
            if data_uri is None or encoded_bytes + len(data_uri) > MAX_TOTAL_ENCODED_BYTES:
                continue
            merged[source] = data_uri
            encoded_bytes += len(data_uri)
            break
        if stop_fetching:
            break
    return merged


def prepare_public_images(body_html: str, existing: dict[str, str]) -> dict[str, str]:
    """Run public image preparation in a child that the caller can time out."""

    merged = dict(existing)
    try:
        payload = json.dumps(
            {"body_html": body_html, "existing": existing},
            ensure_ascii=False,
            separators=(",", ":"),
        ).encode("utf-8")
        if len(payload) > MAX_WORKER_INPUT_BYTES:
            return merged
        completed = subprocess.run(
            [sys.executable, str(Path(__file__).resolve()), "--worker"],
            input=payload,
            capture_output=True,
            timeout=MAX_WORKER_TIMEOUT_SECONDS,
            check=False,
        )
        if completed.returncode != 0 or len(completed.stdout) > MAX_WORKER_OUTPUT_BYTES:
            return merged
        result = json.loads(completed.stdout.decode("utf-8"))
        if not isinstance(result, dict) or not all(
            isinstance(source, str) and isinstance(uri, str) for source, uri in result.items()
        ):
            return merged
        if any(result.get(source) != uri for source, uri in merged.items()):
            return merged
        return result
    except (OSError, subprocess.SubprocessError, UnicodeError, ValueError, TypeError):
        return merged


def _image_worker_main() -> int:
    try:
        payload = sys.stdin.buffer.read(MAX_WORKER_INPUT_BYTES + 1)
        if len(payload) > MAX_WORKER_INPUT_BYTES:
            return 1
        request = json.loads(payload.decode("utf-8"))
        if not isinstance(request, dict):
            return 1
        body_html = request.get("body_html")
        existing = request.get("existing")
        if not isinstance(body_html, str) or not isinstance(existing, dict):
            return 1
        if not all(
            isinstance(source, str) and isinstance(uri, str) for source, uri in existing.items()
        ):
            return 1
        result = fetch_public_images(body_html, existing)
        output = json.dumps(result, ensure_ascii=False, separators=(",", ":")).encode("utf-8")
        if len(output) > MAX_WORKER_OUTPUT_BYTES:
            return 1
        sys.stdout.buffer.write(output)
        return 0
    except (OSError, UnicodeError, ValueError, TypeError):
        return 1


if __name__ == "__main__" and sys.argv[1:] == ["--worker"]:
    raise SystemExit(_image_worker_main())
