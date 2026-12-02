from __future__ import annotations

import json
import tempfile
import unittest
from pathlib import Path

from scripts.zhihu_document_pdf import DocumentError, ZhihuDocument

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

    def test_rejects_plain_text_and_empty_markdown_exports(self) -> None:
        for text in ("# Missing export header separator\n\nBody", "# No body\n\n---\n"):
            self.path.write_text(text)
            with self.subTest(text=text), self.assertRaisesRegex(DocumentError, "Copy Markdown"):
                ZhihuDocument.read_markdown(self.path, ANSWER_URL, None)
