"""Render a safe, self-contained HTML document from a Zhihu body fragment."""

from __future__ import annotations

import base64
import binascii
import html as html_lib
import re
from html.parser import HTMLParser
from urllib.parse import urljoin, urlsplit

from scripts.zhihu_document_images import IMAGE_SOURCE_ATTRIBUTES

NO_RENDERABLE_BODY_MESSAGE = "Document body contains no renderable content."
MAX_EMBEDDED_IMAGE_CHARACTERS = 64 * 1024 * 1024
MAX_TAG_DEPTH = 256
_ZHIHU_IMAGE_TOKEN = re.compile(r"v2-[A-Za-z0-9_.-]{1,250}\Z", re.ASCII)


class EmbeddedImageBudgetError(ValueError):
    """The complete document exceeds its inline image budget."""


_ALLOWED_IMAGE_MIMES = frozenset({"jpeg", "png", "webp", "gif", "avif"})
_IMAGE_DATA_URI = re.compile(
    r"data:image/(jpeg|png|webp|gif|avif);base64,([A-Za-z0-9+/]*={0,2})\Z",
    re.IGNORECASE,
)
_VOID_TAGS = frozenset({"br", "col", "embed", "frame", "hr", "img", "wbr"})
_P_CLOSING_TAGS = frozenset(
    {
        "article",
        "aside",
        "blockquote",
        "caption",
        "colgroup",
        "dd",
        "details",
        "div",
        "dl",
        "figure",
        "figcaption",
        "footer",
        "h1",
        "h2",
        "h3",
        "h4",
        "h5",
        "h6",
        "header",
        "hr",
        "li",
        "main",
        "ol",
        "pre",
        "section",
        "table",
        "tbody",
        "td",
        "tfoot",
        "th",
        "thead",
        "tr",
        "dt",
        "ul",
    }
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
_ALLOWED_TAGS = frozenset(
    {
        "a",
        "abbr",
        "article",
        "aside",
        "b",
        "bdi",
        "bdo",
        "blockquote",
        "br",
        "caption",
        "cite",
        "code",
        "col",
        "colgroup",
        "dd",
        "del",
        "details",
        "dfn",
        "div",
        "dl",
        "dt",
        "em",
        "figcaption",
        "figure",
        "footer",
        "h1",
        "h2",
        "h3",
        "h4",
        "h5",
        "h6",
        "header",
        "hr",
        "i",
        "img",
        "ins",
        "kbd",
        "li",
        "main",
        "mark",
        "ol",
        "p",
        "pre",
        "q",
        "rp",
        "rt",
        "ruby",
        "s",
        "samp",
        "section",
        "small",
        "span",
        "strong",
        "sub",
        "summary",
        "sup",
        "table",
        "tbody",
        "td",
        "tfoot",
        "th",
        "thead",
        "time",
        "tr",
        "u",
        "ul",
        "var",
        "wbr",
    }
)
_LANGUAGE_VALUE = re.compile(r"[A-Za-z0-9-]{1,35}\Z")
_INTEGER_VALUE = re.compile(r"-?[0-9]{1,6}\Z")
_POSITIVE_INTEGER_VALUE = re.compile(r"[0-9]{1,4}\Z")
_SCOPE_VALUES = frozenset({"row", "col", "rowgroup", "colgroup"})
_ORDERED_LIST_TYPES = frozenset({"1", "a", "A", "i", "I"})

_DOCUMENT_CSS = """
@page { size: A4; margin: 17mm 16mm; }
* { box-sizing: border-box; }
html, body { margin: 0; padding: 0; background: #fff; }
body {
  color: #202124;
  font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif;
  font-size: 10.5pt;
  line-height: 1.62;
  overflow-wrap: anywhere;
  word-break: break-word;
}
.document-header {
  margin: 0 0 1.5em;
  padding: 0 0 1em;
  border-bottom: 1px solid #d8dce1;
}
.document-title { margin: 0 0 .45em; font-size: 22pt; line-height: 1.25; }
.document-meta { color: #61666d; font-size: 9pt; }
.document-meta p { margin: .25em 0; }
.document-body { min-width: 0; }
h1, h2, h3, h4, h5, h6 { line-height: 1.3; break-after: avoid-page; }
p, ul, ol, blockquote, figure, table, pre { margin: 0 0 1em; }
ul, ol { padding-inline-start: 1.7em; }
blockquote {
  margin-inline: 0;
  padding: .15em 0 .15em 1em;
  border-left: 3px solid #c8cdd3;
  color: #4c5158;
}
figure { margin-inline: 0; max-width: 100%; break-inside: avoid-page; }
figcaption { color: #61666d; font-size: 9pt; margin-top: .4em; }
.omitted-image { display: block; color: #61666d; font-size: 9pt; }
img {
  display: block;
  max-width: 100%;
  max-height: 245mm;
  height: auto;
  margin: 1em auto;
  object-fit: contain;
  break-inside: avoid-page;
}
table {
  width: 100%;
  max-width: 100%;
  border-collapse: collapse;
  table-layout: fixed;
  break-inside: auto;
}
tr { break-inside: avoid-page; }
th, td {
  border: 1px solid #c8cdd3;
  padding: .35em .5em;
  text-align: left;
  vertical-align: top;
  overflow-wrap: anywhere;
  word-break: break-word;
}
pre, code, kbd, samp { font-family: ui-monospace, SFMono-Regular, Menlo, Consolas, monospace; }
pre { max-width: 100%; white-space: pre-wrap; overflow-wrap: anywhere; word-break: break-word; }
pre code { white-space: inherit; }
a { color: #185abc; overflow-wrap: anywhere; word-break: break-word; }
hr { border: 0; border-top: 1px solid #d8dce1; margin: 1.4em 0; }
"""


def _safe_data_uri(value: object) -> str | None:
    if not isinstance(value, str):
        return None
    match = _IMAGE_DATA_URI.fullmatch(value)
    if match is None:
        return None

    mime = match.group(1).lower()
    payload = match.group(2)
    if mime not in _ALLOWED_IMAGE_MIMES or not payload or len(payload) % 4:
        return None
    try:
        # Strict base64 validation avoids passing malformed or whitespace-bearing
        # data URIs through to the browser's image decoder.
        base64.b64decode(payload, validate=True)
    except (ValueError, binascii.Error):
        return None
    return f"data:image/{mime};base64,{payload}"


def _absolute_http_url(value: str) -> str | None:
    if not value or any(ord(char) < 0x20 or ord(char) == 0x7F for char in value):
        return None
    if "\\" in value:
        return None
    try:
        parsed = urlsplit(value)
        hostname = parsed.hostname
        port = parsed.port
    except ValueError:
        return None
    if (
        parsed.scheme.lower() not in {"http", "https"}
        or not parsed.netloc
        or not hostname
        or parsed.username is not None
        or parsed.password is not None
        or port == 0
    ):
        return None
    return value


def _safe_link(value: str | None, source_url: str) -> str | None:
    if value is None:
        return None
    candidate = value.strip()
    if not candidate or any(ord(char) < 0x20 or ord(char) == 0x7F for char in candidate):
        return None
    if "\\" in candidate:
        return None

    try:
        parsed = urlsplit(candidate)
    except ValueError:
        return None
    if parsed.scheme:
        return _absolute_http_url(candidate)

    safe_source = _absolute_http_url(source_url)
    if safe_source is None:
        return None
    try:
        resolved = urljoin(safe_source, candidate)
    except ValueError:
        return None
    return _absolute_http_url(resolved)


def _safe_zhihu_metadata_link(value: str | None, source_url: str) -> str | None:
    resolved = _safe_link(value, source_url)
    if resolved is None:
        return None
    try:
        parsed = urlsplit(resolved)
        hostname = parsed.hostname
        port = parsed.port
    except ValueError:
        return None
    if (
        parsed.scheme.lower() != "https"
        or not hostname
        or not (hostname.lower() == "zhihu.com" or hostname.lower().endswith(".zhihu.com"))
        or port not in (None, 443)
    ):
        return None
    return resolved


def _clean_text_attribute(value: str | None) -> str | None:
    if value is None or any(ord(char) < 0x20 and char not in "\t\n\r" for char in value):
        return None
    return value


class _BodySanitizer(HTMLParser):
    """Allowlist renderer that unwraps unknown tags and discards active subtrees."""

    def __init__(
        self, *, source_url: str, images: dict[str, str], public_images: dict[str, str]
    ) -> None:
        super().__init__(convert_charrefs=True)
        self.source_url = source_url
        self.images = images
        self.public_images = public_images
        self.parts: list[str] = []
        self.open_tags: list[str] = []
        self.suppressed_tags: list[str] = []
        self.has_renderable_text = False
        self.embedded_image_characters = 0
        self.resolved_image_count = 0
        self.omitted_image_count = 0

    def _emit_text(self, value: str) -> None:
        self.parts.append(html_lib.escape(value, quote=False))
        self.has_renderable_text = self.has_renderable_text or bool(value.strip())

    def _close_through(self, tag: str) -> bool:
        index = next(
            (
                index
                for index in range(len(self.open_tags) - 1, -1, -1)
                if self.open_tags[index] == tag
            ),
            None,
        )
        if index is None:
            return False
        for open_tag in reversed(self.open_tags[index:]):
            self.parts.append(f"</{open_tag}>")
        del self.open_tags[index:]
        return True

    def _close_last_in_container(self, tags: frozenset[str], containers: frozenset[str]) -> None:
        container_index = -1
        for index, open_tag in enumerate(self.open_tags):
            if open_tag in containers:
                container_index = index
        tag_index = next(
            (
                index
                for index in range(len(self.open_tags) - 1, container_index, -1)
                if self.open_tags[index] in tags
            ),
            None,
        )
        if tag_index is not None:
            self._close_through(self.open_tags[tag_index])

    def _auto_close_for(self, tag: str) -> None:
        if tag == "p" or tag in _P_CLOSING_TAGS:
            self._close_through("p")

        if tag == "li":
            self._close_last_in_container(frozenset({"li"}), frozenset({"ul", "ol"}))
        elif tag in {"dt", "dd"}:
            self._close_last_in_container(frozenset({"dt", "dd"}), frozenset({"dl"}))
        elif tag in {"td", "th"}:
            self._close_last_in_container(frozenset({"td", "th"}), frozenset({"table"}))
        elif tag == "tr":
            self._close_last_in_container(frozenset({"td", "th"}), frozenset({"table"}))
            self._close_last_in_container(frozenset({"tr"}), frozenset({"table"}))

        if tag in {"h1", "h2", "h3", "h4", "h5", "h6"}:
            for heading in ("h1", "h2", "h3", "h4", "h5", "h6"):
                if heading in self.open_tags:
                    self._close_through(heading)

    @staticmethod
    def _attrs_by_name(attrs: list[tuple[str, str | None]]) -> dict[str, str | None]:
        result: dict[str, str | None] = {}
        for name, value in attrs:
            result.setdefault(name.lower(), value)
        return result

    @staticmethod
    def _append_text_attribute(output: list[str], name: str, value: str | None) -> None:
        safe_value = _clean_text_attribute(value)
        if safe_value is not None:
            output.append(f' {name}="{html_lib.escape(safe_value, quote=True)}"')

    def _render_attrs(self, tag: str, attrs: dict[str, str | None]) -> str:
        output: list[str] = []
        self._append_text_attribute(output, "title", attrs.get("title"))

        if tag == "a":
            safe_href = _safe_link(attrs.get("href"), self.source_url)
            if safe_href is not None:
                output.append(f' href="{html_lib.escape(safe_href, quote=True)}"')
        elif tag == "img":
            self._append_text_attribute(output, "alt", attrs.get("alt"))
        elif tag in {"th", "td"}:
            scope = attrs.get("scope")
            if tag == "th" and scope is not None and scope.lower() in _SCOPE_VALUES:
                output.append(f' scope="{scope.lower()}"')
            for name in ("rowspan", "colspan"):
                value = attrs.get(name)
                if value is not None and _POSITIVE_INTEGER_VALUE.fullmatch(value):
                    output.append(f' {name}="{value}"')
        elif tag == "ol":
            start = attrs.get("start")
            if start is not None and _INTEGER_VALUE.fullmatch(start):
                output.append(f' start="{start}"')
            list_type = attrs.get("type")
            if list_type in _ORDERED_LIST_TYPES:
                output.append(f' type="{list_type}"')
            if "reversed" in attrs:
                output.append(" reversed")
        elif tag == "li":
            value = attrs.get("value")
            if value is not None and _INTEGER_VALUE.fullmatch(value):
                output.append(f' value="{value}"')
        elif tag == "details":
            # Keep disclosure content visible in print, regardless of the
            # interactive state represented by the input fragment.
            output.append(" open")
        elif tag == "time":
            self._append_text_attribute(output, "datetime", attrs.get("datetime"))

        lang = attrs.get("lang")
        if lang is not None and _LANGUAGE_VALUE.fullmatch(lang):
            output.append(f' lang="{html_lib.escape(lang, quote=True)}"')
        direction = attrs.get("dir")
        if direction is not None and direction.lower() in {"ltr", "rtl", "auto"}:
            output.append(f' dir="{direction.lower()}"')
        return "".join(output)

    def _handle_image(self, attrs: dict[str, str | None]) -> None:
        sources = [source for name in IMAGE_SOURCE_ATTRIBUTES if (source := attrs.get(name))]
        token = attrs.get("data-original-token")
        if token is not None and _ZHIHU_IMAGE_TOKEN.fullmatch(token):
            sources.insert(0, f"https://pic1.zhimg.com/{token}")
        resolved = next((self.images[src] for src in sources if src in self.images), None)
        public = resolved is None
        if public:
            resolved = next(
                (self.public_images[src] for src in sources if src in self.public_images), None
            )

        if resolved is None:
            self.omitted_image_count += 1
            alt = _clean_text_attribute(attrs.get("alt"))
            label = f"Image unavailable: {alt}" if alt else "Image unavailable"
            self.parts.append(f'<span class="omitted-image">[{html_lib.escape(label)}]</span>')
            return

        self.embedded_image_characters += len(resolved)
        if self.embedded_image_characters > MAX_EMBEDDED_IMAGE_CHARACTERS:
            raise EmbeddedImageBudgetError("Embedded image data exceeds 64 MiB after expansion.")
        self.parts.append(f'<img src="{html_lib.escape(resolved, quote=True)}"')
        if public:
            self.parts.append(" data-public-image")
        self.parts.append(self._render_attrs("img", attrs))
        self.parts.append(" />")
        self.resolved_image_count += 1

    def handle_starttag(self, tag: str, attrs: list[tuple[str, str | None]]) -> None:
        tag = tag.lower()
        if self.suppressed_tags:
            if tag in _DROP_CONTENT_TAGS and tag not in _VOID_TAGS:
                self._push_tag(self.suppressed_tags, tag)
            return
        if tag in _DROP_CONTENT_TAGS:
            if tag not in _VOID_TAGS:
                self._push_tag(self.suppressed_tags, tag)
            return

        attributes = self._attrs_by_name(attrs)
        if tag == "img":
            self._handle_image(attributes)
            return
        if tag not in _ALLOWED_TAGS:
            return

        if tag not in _VOID_TAGS:
            self._auto_close_for(tag)
        rendered_attrs = self._render_attrs(tag, attributes)
        if tag in _VOID_TAGS:
            self.parts.append(f"<{tag}{rendered_attrs} />")
            return
        self.parts.append(f"<{tag}{rendered_attrs}>")
        self._push_tag(self.open_tags, tag)

    @staticmethod
    def _push_tag(stack: list[str], tag: str) -> None:
        if len(stack) >= MAX_TAG_DEPTH:
            raise ValueError("Document body nests too many HTML tags.")
        stack.append(tag)

    def handle_startendtag(self, tag: str, attrs: list[tuple[str, str | None]]) -> None:
        tag = tag.lower()
        was_suppressed = bool(self.suppressed_tags)
        was_active_drop = tag in _DROP_CONTENT_TAGS
        open_count = len(self.open_tags)
        self.handle_starttag(tag, attrs)
        if was_active_drop and not was_suppressed:
            self.handle_endtag(tag)
        elif not was_suppressed and not was_active_drop and len(self.open_tags) > open_count:
            self._close_through(tag)

    def handle_endtag(self, tag: str) -> None:
        tag = tag.lower()
        if self.suppressed_tags:
            if tag in self.suppressed_tags:
                index = len(self.suppressed_tags) - 1 - self.suppressed_tags[::-1].index(tag)
                del self.suppressed_tags[index:]
            return
        if tag in _ALLOWED_TAGS and tag not in _VOID_TAGS:
            self._close_through(tag)

    def handle_data(self, data: str) -> None:
        if not self.suppressed_tags:
            self._emit_text(data)

    def handle_entityref(self, name: str) -> None:
        if not self.suppressed_tags:
            self._emit_text(f"&{name};")

    def handle_charref(self, name: str) -> None:
        if not self.suppressed_tags:
            self._emit_text(f"&#{name};")

    def close(self) -> None:
        super().close()
        while self.open_tags:
            self.parts.append(f"</{self.open_tags.pop()}>")


def _safe_image_map(images: dict[str, str]) -> dict[str, str]:
    if not isinstance(images, dict):
        return {}
    return {
        source: safe_data_uri
        for source, uri in images.items()
        if isinstance(source, str) and source and (safe_data_uri := _safe_data_uri(uri)) is not None
    }


def render_document_html(
    *,
    title: str,
    author: str | None,
    published_at: str | None,
    updated_at: str | None,
    source_url: str,
    body_html: str,
    images: dict[str, str],
    author_url: str | None = None,
    question_url: str | None = None,
    public_images: dict[str, str] | None = None,
) -> tuple[str, int]:
    """Return a sanitized, offline HTML document and the number of omitted images."""

    sanitizer = _BodySanitizer(
        source_url=source_url,
        images=_safe_image_map(images),
        public_images=_safe_image_map(public_images or {}),
    )
    sanitizer.feed(body_html)
    sanitizer.close()

    if not sanitizer.has_renderable_text and sanitizer.resolved_image_count == 0:
        raise ValueError(NO_RENDERABLE_BODY_MESSAGE)

    escaped_title = html_lib.escape(title, quote=True)
    source_href = _safe_link(source_url, source_url)
    metadata: list[str] = []
    for label, value, link in (
        ("Author", author, author_url),
        ("Published", published_at, None),
        ("Updated", updated_at, None),
    ):
        if value is not None and value.strip():
            safe_link = _safe_zhihu_metadata_link(link, source_url)
            rendered_value = (
                f'<a href="{html_lib.escape(safe_link, quote=True)}">'
                f"{html_lib.escape(value, quote=False)}</a>"
                if safe_link is not None
                else html_lib.escape(value, quote=False)
            )
            metadata.append(f"<p><strong>{label}:</strong> {rendered_value}</p>")
    safe_question_url = _safe_zhihu_metadata_link(question_url, source_url)
    if safe_question_url is not None:
        metadata.append(
            "<p><strong>Question:</strong> "
            f'<a href="{html_lib.escape(safe_question_url, quote=True)}">Open question</a></p>'
        )
    if source_href is not None:
        metadata.append(
            "<p><strong>Source:</strong> "
            f'<a href="{html_lib.escape(source_href, quote=True)}">'
            f"{html_lib.escape(source_url, quote=False)}</a></p>"
        )

    document = (
        "<!doctype html>\n"
        '<html lang="zh-CN">\n'
        "<head>\n"
        '<meta charset="utf-8">\n'
        '<meta name="viewport" content="width=device-width, initial-scale=1">\n'
        '<meta http-equiv="Content-Security-Policy" '
        "content=\"default-src 'none'; img-src data:; style-src 'unsafe-inline'; "
        "base-uri 'none'; form-action 'none'\">\n"
        f"<title>{escaped_title}</title>\n"
        f"<style>{_DOCUMENT_CSS}</style>\n"
        "</head>\n"
        "<body>\n"
        '<header class="document-header">\n'
        f'<h1 class="document-title">{escaped_title}</h1>\n'
        f"{''.join(metadata)}\n"
        "</header>\n"
        f'<main class="document-body" data-renderable-text="{int(sanitizer.has_renderable_text)}">'
        f"{''.join(sanitizer.parts)}</main>\n"
        "</body>\n"
        "</html>\n"
    )
    return document, sanitizer.omitted_image_count
