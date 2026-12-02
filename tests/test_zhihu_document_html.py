from __future__ import annotations

import unittest
from html.parser import HTMLParser
from unittest.mock import patch

from scripts.zhihu_document_html import (
    MAX_TAG_DEPTH,
    NO_RENDERABLE_BODY_MESSAGE,
    render_document_html,
)

PNG_DATA_URI = "data:image/png;base64,AQID"
WEBP_DATA_URI = "data:image/webp;base64,BAUG"


def render(
    body_html: str, *, images: dict[str, str] | None = None, **overrides: object
) -> tuple[str, int]:
    arguments: dict[str, object] = {
        "title": "Article title",
        "author": "Author",
        "published_at": "2026-12-02",
        "updated_at": None,
        "source_url": "https://zhuanlan.zhihu.com/p/123",
        "body_html": body_html,
        "images": images or {},
    }
    arguments.update(overrides)
    return render_document_html(**arguments)  # type: ignore[arg-type]


class MainTextParser(HTMLParser):
    def __init__(self) -> None:
        super().__init__(convert_charrefs=True)
        self.main_depth = 0
        self.parts: list[str] = []

    def handle_starttag(self, tag: str, attrs: list[tuple[str, str | None]]) -> None:
        if tag == "main":
            self.main_depth += 1

    def handle_endtag(self, tag: str) -> None:
        if tag == "main" and self.main_depth:
            self.main_depth -= 1

    def handle_data(self, data: str) -> None:
        if self.main_depth:
            self.parts.append(data)


class ImageSourceParser(HTMLParser):
    def __init__(self) -> None:
        super().__init__(convert_charrefs=True)
        self.sources: list[str | None] = []

    def handle_starttag(self, tag: str, attrs: list[tuple[str, str | None]]) -> None:
        if tag == "img":
            self.sources.append(dict(attrs).get("src"))


class TagBalanceParser(HTMLParser):
    VOID_TAGS = {
        "area",
        "base",
        "br",
        "col",
        "embed",
        "hr",
        "img",
        "input",
        "link",
        "meta",
        "param",
        "source",
        "track",
        "wbr",
    }

    def __init__(self) -> None:
        super().__init__(convert_charrefs=True)
        self.stack: list[str] = []
        self.errors: list[str] = []

    def handle_starttag(self, tag: str, attrs: list[tuple[str, str | None]]) -> None:
        if tag not in self.VOID_TAGS:
            self.stack.append(tag)

    def handle_startendtag(self, tag: str, attrs: list[tuple[str, str | None]]) -> None:
        if tag not in self.VOID_TAGS:
            self.errors.append(f"non-void tag self-closed: {tag}")

    def handle_endtag(self, tag: str) -> None:
        if not self.stack or self.stack[-1] != tag:
            self.errors.append(f"unexpected closing tag: {tag}")
            return
        self.stack.pop()


class ZhihuDocumentHtmlTests(unittest.TestCase):
    def test_rejects_excessive_html_nesting(self) -> None:
        with self.assertRaisesRegex(ValueError, "too many HTML tags"):
            render("<div>" * (MAX_TAG_DEPTH + 1) + "Text")

    def test_limits_repeated_image_data_in_final_html(self) -> None:
        with (
            patch("scripts.zhihu_document_html.MAX_EMBEDDED_IMAGE_CHARACTERS", len(PNG_DATA_URI)),
            self.assertRaisesRegex(ValueError, "after expansion"),
        ):
            render('<img src="pic"><img src="pic">', images={"pic": PNG_DATA_URI})

    def test_renders_document_and_preserves_semantic_body_structure(self) -> None:
        source = "https://zhuanlan.zhihu.com/p/123"
        body = (
            "<h2>Section</h2><p>Text <strong>bold</strong> and <em>emphasis</em>.</p>"
            "<ul><li>First</li><li>Second</li></ul>"
            "<blockquote><p>Quoted text<br>continued.</p></blockquote>"
            '<figure><img data-src="image-key" alt="A &amp; B">'
            "<figcaption>Caption</figcaption></figure>"
            '<pre><code>if (a &lt; b) {\n  return "ok";\n}</code></pre>'
            '<table><thead><tr><th scope="col">Name</th></tr></thead>'
            "<tbody><tr><td>Value</td></tr></tbody></table>"
        )

        document, omitted = render(
            body,
            images={"image-key": PNG_DATA_URI},
            source_url=source,
        )

        self.assertEqual(omitted, 0)
        self.assertTrue(document.startswith("<!doctype html>"))
        self.assertIn('<meta charset="utf-8">', document)
        self.assertIn("@page { size: A4;", document)
        self.assertIn("white-space: pre-wrap", document)
        for tag in (
            "<h2>",
            "<ul>",
            "<li>",
            "<blockquote>",
            "<br />",
            "<figure>",
            "<figcaption>",
            "<pre>",
            "<code>",
            "<table>",
            '<th scope="col">',
        ):
            with self.subTest(tag=tag):
                self.assertIn(tag, document)
        self.assertIn('<img src="data:image/png;base64,AQID" alt="A &amp; B" />', document)

    def test_text_entities_round_trip_as_visible_text(self) -> None:
        document, _ = render(
            "<p>A &amp; B &lt; C &gt; D &quot;quoted&quot; and &#39;single&#39; &nbsp; end</p>"
        )
        parser = MainTextParser()
        parser.feed(document)
        parser.close()

        self.assertEqual(
            "".join(parser.parts),
            "A & B < C > D \"quoted\" and 'single' \xa0 end",
        )

    def test_malformed_closings_and_nested_structures_are_balanced(self) -> None:
        document, _ = render(
            "<h2>First<h3>Second</h3>"
            "<p>Paragraph<div>Block</div>tail</p>"
            "<ol><li>Parent<ul><li>Child</li></ul></li><li>Next</li></ol>"
            "<table><tr><td>Outer<table><tr><td>Inner</td></tr></table>tail</td></tr></table>"
        )
        parser = TagBalanceParser()
        parser.feed(document)
        parser.close()

        self.assertIn("<h2>First</h2><h3>Second</h3>", document)
        self.assertIn("<p>Paragraph</p><div>Block</div>tail", document)
        self.assertIn(
            "<ol><li>Parent<ul><li>Child</li></ul></li><li>Next</li></ol>",
            document,
        )
        self.assertEqual(parser.errors, [])
        self.assertEqual(parser.stack, [])

    def test_active_content_and_unsafe_attributes_are_removed(self) -> None:
        body = (
            '<p style="color:red" onclick="run()">Safe '
            '<a href="javascript:alert(1)" target="_blank">link</a></p>'
            "<script>script-secret</script>"
            "<style>.x { color: red } style-secret</style>"
            '<iframe src="https://evil.example/frame">iframe-secret</iframe>'
            '<svg onload="run()"><text>svg-secret</text></svg>'
            '<object data="https://evil.example/file">object-secret</object>'
            '<embed src="https://evil.example/plugin">'
            '<img src="https://evil.example/pixel.png" onerror="run()" '
            'style="display:none" alt="missing">'
            "<p>Preserved after embed</p>"
        )
        document, omitted = render(body)

        self.assertEqual(omitted, 1)
        self.assertIn("Safe ", document)
        self.assertIn(">link</a>", document)
        self.assertIn("Image unavailable: missing", document)
        self.assertIn("Preserved after embed", document)
        for forbidden in (
            "script-secret",
            "style-secret",
            "iframe-secret",
            "svg-secret",
            "object-secret",
            "javascript:",
            "evil.example",
            "onclick=",
            "onerror=",
            "style=",
        ):
            with self.subTest(forbidden=forbidden):
                self.assertNotIn(forbidden, document)

    def test_relative_links_resolve_to_source_and_other_schemes_are_removed(self) -> None:
        body = (
            '<p><a href="../answer/456?from=article">relative</a> '
            '<a href="https://example.com/read">external</a> '
            '<a href="mailto:author@example.com">email</a> '
            '<a href="//cdn.example.com/file">protocol-relative</a></p>'
        )
        document, _ = render(body)

        self.assertIn('href="https://zhuanlan.zhihu.com/answer/456?from=article"', document)
        self.assertIn('href="https://example.com/read"', document)
        self.assertIn('href="https://cdn.example.com/file"', document)
        self.assertNotIn("mailto:", document)
        self.assertIn(">email</a>", document)

    def test_image_only_body_is_renderable_and_lazy_source_priority_is_respected(self) -> None:
        document, omitted = render(
            '<figure><img src="placeholder.gif" data-src="lazy-key" '
            'data-original="original-key" alt="diagram"></figure>',
            images={
                "placeholder.gif": PNG_DATA_URI,
                "lazy-key": WEBP_DATA_URI,
                "original-key": PNG_DATA_URI,
            },
        )
        parser = ImageSourceParser()
        parser.feed(document)
        parser.close()

        self.assertEqual(omitted, 0)
        self.assertEqual(parser.sources, [WEBP_DATA_URI])
        self.assertIn('<img src="data:image/webp;base64,BAUG" alt="diagram" />', document)

    def test_unmapped_and_unsafe_image_maps_are_counted_as_omitted(self) -> None:
        document, omitted = render(
            '<p>Text</p><img src="one"><img data-original="two">'
            '<img src="three"><img src="four"><img src="five">'
            '<img src="data:image/png;base64,AQID">',
            images={
                "one": "https://example.com/image.png",
                "two": "data:image/svg+xml;base64,PHN2Zz4=",
                "three": "data:image/jpg;base64,AQID",
                "five": "data:image/png;base64,!!!!",
            },
        )

        self.assertEqual(omitted, 6)
        self.assertNotIn("https://example.com/image.png", document)
        self.assertNotIn("image/svg+xml", document)
        self.assertNotIn("image/jpg", document)
        self.assertNotIn("data:image/png;base64,AQID", document)

    def test_missing_renderable_content_raises_fixed_error(self) -> None:
        for body in ("", " \n\t", "<script>hidden</script>", '<img src="missing">'):
            with (
                self.subTest(body=body),
                self.assertRaisesRegex(ValueError, f"^{NO_RENDERABLE_BODY_MESSAGE}$"),
            ):
                render(body)

    def test_metadata_is_escaped_and_source_url_must_be_http(self) -> None:
        document, _ = render(
            "<p>Body</p>",
            title='Title <script>alert("x")</script>',
            author="A & B",
            published_at=None,
            updated_at="Updated <later>",
            source_url="javascript:alert(1)",
        )

        self.assertIn(
            "Title &lt;script&gt;alert(&quot;x&quot;)&lt;/script&gt;",
            document,
        )
        self.assertIn("A &amp; B", document)
        self.assertIn("Updated &lt;later&gt;", document)
        self.assertNotIn('href="javascript:', document)
        self.assertNotIn("Source:</strong>", document)


if __name__ == "__main__":
    unittest.main()
