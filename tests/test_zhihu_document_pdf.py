from __future__ import annotations

import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

from scripts.zhihu_document_pdf import DocumentError, ZhihuDocument, document_html

ANSWER_URL = "https://www.zhihu.com/question/1000000000000000001/answer/1000000000000000002"
ARTICLE_URL = "https://zhuanlan.zhihu.com/p/123"
PNG = (
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVQIHWP4z8DwHwAFgAI/"
    "ScLbtAAAAABJRU5ErkJggg=="
)


class ZhihuDocumentTests(unittest.TestCase):
    def setUp(self) -> None:
        folder = self.enterContext(tempfile.TemporaryDirectory())
        self.path = Path(folder) / "document.json"

    def export(self, **changes: object) -> None:
        document = {
            "version": 1,
            "source_url": ANSWER_URL,
            "title": "标题",
            "author": "作者",
            "published_at": "2026-12-02T12:08:00+08:00",
            "body_html": '<p>完整正文</p><img src="cover.png">',
            "images": {"cover.png": PNG},
        }
        document.update(changes)
        self.path.write_text(json.dumps(document, ensure_ascii=False), encoding="utf-8")

    def test_structured_module_bootstraps_without_markdown_it_py(self) -> None:
        command = "import sys; sys.modules['markdown_it'] = None; import scripts.zhihu_document_pdf"
        completed = subprocess.run(
            [sys.executable, "-c", command],
            cwd=Path(__file__).resolve().parents[1],
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(completed.returncode, 0, completed.stderr)

    def test_normalizes_source_url_and_preserves_exact_answer_id(self) -> None:
        self.export(source_url=f"{ANSWER_URL}/?share=example#ref")
        document = ZhihuDocument.read(self.path, ANSWER_URL)
        self.assertEqual(document.source_url, ANSWER_URL)
        self.assertEqual(document.title, "标题")
        self.assertEqual(document.author, "作者")
        self.assertEqual(document.published_at, "2026-12-02T12:08:00+08:00")
        self.assertIsNone(document.updated_at)
        self.assertIn("完整正文", document.body_html)
        self.assertEqual(document.images, {"cover.png": f"data:image/png;base64,{PNG}"})

    def test_rejects_wrong_answer_on_same_question(self) -> None:
        self.export(source_url=ANSWER_URL[:-1] + "3")
        with self.assertRaisesRegex(DocumentError, "does not match"):
            ZhihuDocument.read(self.path, ANSWER_URL)

    def test_accepts_individual_column_article(self) -> None:
        self.export(source_url=ARTICLE_URL)
        self.assertEqual(ZhihuDocument.read(self.path, ARTICLE_URL).source_url, ARTICLE_URL)

    def test_rejects_question_without_an_answer(self) -> None:
        self.export(source_url="https://www.zhihu.com/question/123")
        with self.assertRaisesRegex(DocumentError, "individual answer"):
            ZhihuDocument.read(self.path, "https://www.zhihu.com/question/123")

    def test_rejects_question_and_non_zhihu_url(self) -> None:
        self.export()
        for url in (
            ANSWER_URL.split("/answer/")[0],
            ANSWER_URL.replace("www.zhihu.com", "example.com"),
        ):
            with self.subTest(url=url), self.assertRaisesRegex(DocumentError, "individual answer"):
                ZhihuDocument.read(self.path, url)

    def test_requires_version_and_body(self) -> None:
        self.export(version=True)
        with self.assertRaisesRegex(DocumentError, "versioned"):
            ZhihuDocument.read(self.path, ANSWER_URL)
        self.export(body_html="")
        with self.assertRaisesRegex(DocumentError, "body_html"):
            ZhihuDocument.read(self.path, ANSWER_URL)

    def test_rejects_non_raster_image_assets(self) -> None:
        self.export(images={"cover.png": "PHN2Zy8+"})
        with self.assertRaisesRegex(DocumentError, "raster"):
            ZhihuDocument.read(self.path, ANSWER_URL)
        self.export(images={"cover.png": "bad!"})
        with self.assertRaisesRegex(DocumentError, "base64"):
            ZhihuDocument.read(self.path, ANSWER_URL)

    def test_reads_zhihu_plus_plus_markdown_and_local_image_map(self) -> None:
        markdown = self.path.with_suffix(".md")
        markdown.write_bytes(
            "\ufeff# 回答标题\r\n\r\n**作者**: 作者名\r\n\r\n**简介**: 简介\r\n\r\n"
            "---\r\n\r\n正文。\r\n\r\n![插图](cover.png)\r\n\r\n---\r\n\r\n结尾。\r\n".encode()
        )
        self.path.write_text(json.dumps({"cover.png": PNG}))
        document = ZhihuDocument.read_markdown(markdown, ANSWER_URL, self.path)
        self.assertEqual(document.source_url, ANSWER_URL)
        self.assertEqual(document.title, "回答标题")
        self.assertEqual(document.author, "作者名")
        self.assertIsNone(document.published_at)
        self.assertIn("<p>正文。</p>", document.body_html)
        self.assertIn('<img src="cover.png" alt="插图"', document.body_html)
        self.assertIn("<p>结尾。</p>", document.body_html)
        self.assertEqual(document.images, {"cover.png": f"data:image/png;base64,{PNG}"})

    def test_renders_optional_author_and_question_links_as_safe_metadata(self) -> None:
        self.export(
            author_url="https://www.zhihu.com/people/example",
            question_url="https://www.zhihu.com/question/1000000000000000001",
            body_html='<p>正文</p><img src="missing">',
            images={},
        )
        document = ZhihuDocument.read(self.path, ANSWER_URL)
        html, omitted = document_html(document, None)
        self.assertEqual(omitted, 1)
        self.assertIn(
            '<a href="https://www.zhihu.com/people/example">作者</a>',
            html,
        )
        self.assertIn(
            '<a href="https://www.zhihu.com/question/1000000000000000001">Open question</a>',
            html,
        )
        self.assertIn("[Image unavailable]", html)

    def test_omits_unsafe_optional_metadata_links(self) -> None:
        self.export(
            author_url="javascript:alert(1)",
            question_url="https://zhihu.com.evil.example/question/123",
        )
        html, _ = document_html(ZhihuDocument.read(self.path, ANSWER_URL), None)
        self.assertIn("Author:</strong> 作者", html)
        self.assertNotIn("javascript:", html)
        self.assertNotIn("Open question", html)

    def test_resolves_bounded_original_token_to_the_fixed_canonical_image_key(self) -> None:
        for token in ("v2-aB09_xY.-4", "v2-" + "a" * 250):
            with self.subTest(token_length=len(token)):
                self.export(
                    body_html=f'<p>正文</p><img data-original-token="{token}">',
                    images={f"https://pic1.zhimg.com/{token}": PNG},
                )
                html, omitted = document_html(ZhihuDocument.read(self.path, ANSWER_URL), None)
                self.assertEqual(omitted, 0)
                self.assertIn(f"data:image/png;base64,{PNG}", html)
                self.assertNotIn("https://pic1.zhimg.com/", html)

    def test_rejects_malformed_or_oversized_original_image_tokens(self) -> None:
        for token in ("v2-a/b", "v2-" + "a" * 251, "V2-valid"):
            with self.subTest(token=token):
                self.export(
                    body_html=f'<p>正文</p><img data-original-token="{token}">',
                    images={f"https://pic1.zhimg.com/{token}": PNG},
                )
                html, omitted = document_html(ZhihuDocument.read(self.path, ANSWER_URL), None)
                self.assertEqual(omitted, 1)
                self.assertNotIn(f"https://pic1.zhimg.com/{token}", html)

    def test_rejects_plain_text_and_empty_markdown_exports(self) -> None:
        for text in ("# Missing export header separator\n\nBody", "# No body\n\n---\n"):
            self.path.write_text(text)
            with self.subTest(text=text), self.assertRaisesRegex(DocumentError, "Copy Markdown"):
                ZhihuDocument.read_markdown(self.path, ANSWER_URL, None)

    def test_provided_image_takes_priority_when_public_url_is_shared(self) -> None:
        self.export(
            body_html='<img data-original="shared" src="cover.png"><img src="shared">',
        )
        document = ZhihuDocument.read(self.path, ANSWER_URL)
        html, omitted = document_html(document, {"shared": "data:image/webp;base64,QUJD"})
        self.assertEqual(omitted, 0)
        self.assertEqual(html.count("data-public-image"), 1)
        self.assertLess(html.index(f"data:image/png;base64,{PNG}"), html.index("image/webp"))

    def test_optional_assets_cannot_exhaust_document_image_budget(self) -> None:
        self.export(body_html='<p>Article</p><img src="cover.png"><img src="remote">')
        document = ZhihuDocument.read(self.path, ANSWER_URL)
        with patch(
            "scripts.zhihu_document_html.MAX_EMBEDDED_IMAGE_CHARACTERS",
            len(document.images["cover.png"]),
        ):
            html, omitted = document_html(document, {"remote": "data:image/webp;base64,QUJD"})
        self.assertEqual(omitted, 1)
        self.assertIn(document.images["cover.png"], html)
        self.assertNotIn("data-public-image", html)
