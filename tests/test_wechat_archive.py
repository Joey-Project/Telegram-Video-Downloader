from __future__ import annotations

import base64
import os
import tempfile
import unittest
from html.parser import HTMLParser
from pathlib import Path
from unittest import mock

from scripts import wechat_archive
from scripts.wechat_archive import render_document


class HeaderLinksParser(HTMLParser):
    def __init__(self) -> None:
        super().__init__()
        self.in_header = False
        self.header_link_hrefs: list[str | None] = []

    def handle_starttag(self, tag: str, attrs: list[tuple[str, str | None]]) -> None:
        if tag == "header":
            self.in_header = True
        elif tag == "a" and self.in_header:
            self.header_link_hrefs.append(dict(attrs).get("href"))

    def handle_endtag(self, tag: str) -> None:
        if tag == "header":
            self.in_header = False


class WechatArchiveTests(unittest.TestCase):
    source_url = "https://mp.weixin.qq.com/s?__biz=example&mid=123"

    def make_article(self, **overrides: str | list[str]) -> dict[str, str | list[str]]:
        article: dict[str, str | list[str]] = {
            "title": "A captured article",
            "byline": ["Author", "2026-12-08"],
            "body": "<article><p>Captured <strong>article</strong> body.</p></article>",
        }
        article.update(overrides)
        return article

    def test_header_contains_only_original_source_link(self) -> None:
        rendered = render_document(self.make_article(), self.source_url)
        parser = HeaderLinksParser()
        parser.feed(rendered)

        self.assertEqual(parser.header_link_hrefs, [self.source_url])

    def test_accepts_supported_wechat_source_paths(self) -> None:
        for url in (
            "https://mp.weixin.qq.com/s?__biz=example",
            "https://mp.weixin.qq.com/s/article-id?from=share",
        ):
            with self.subTest(url=url):
                rendered = render_document(self.make_article(), url)
                self.assertIn(url, rendered)

    def test_rejects_unsupported_source_urls(self) -> None:
        rejected_urls = (
            "http://mp.weixin.qq.com/s?__biz=example",
            "https://mp.weixin.qq.com.evil.example/s?__biz=example",
            "https://user@mp.weixin.qq.com/s?__biz=example",
            "https://mp.weixin.qq.com/other/article-id",
        )
        for url in rejected_urls:
            with self.subTest(url=url), self.assertRaises(ValueError):
                render_document(self.make_article(), url)

    def test_title_is_html_escaped(self) -> None:
        rendered = render_document(
            self.make_article(title='<script>alert("x")</script>'),
            self.source_url,
        )

        self.assertIn("&lt;script&gt;alert(&quot;x&quot;)&lt;/script&gt;", rendered)
        self.assertNotIn('<script>alert("x")</script>', rendered)

    def test_captured_article_body_is_preserved(self) -> None:
        body = '<article><p>Body &amp; detail.</p><img src="data:image/png;base64,AA=="></article>'
        rendered = render_document(self.make_article(body=body), self.source_url)

        self.assertIn(body, rendered)

    def test_repeated_images_count_toward_total_embedded_size(self) -> None:
        image_url = "https://mmbiz.qpic.cn/example"
        with (
            mock.patch.object(wechat_archive, "MAX_TOTAL_IMAGE_BYTES", 18),
            mock.patch.object(
                wechat_archive, "fetch_image", return_value=(b"image", "image/png")
            ) as fetch_image,
        ):
            images = wechat_archive.fetch_images([image_url, image_url, image_url])

        fetch_image.assert_called_once_with(image_url, 6)
        self.assertEqual(images, {image_url: "data:image/png;base64,aW1hZ2U="})

    def test_resource_reader_flushes_progress_before_download_finishes(self) -> None:
        chunks = iter([b"abc", b"def", b""])
        stderr = mock.Mock()

        def read_chunk(size: int) -> bytes:
            chunk = next(chunks)
            self.assertLessEqual(len(chunk), size)
            if chunk == b"def":
                stderr.write.assert_any_call("Reading a WeChat archive resource.")
                stderr.flush.assert_called_once()
            return chunk

        with (
            mock.patch.object(wechat_archive.urllib.request, "build_opener") as build_opener,
            mock.patch.object(wechat_archive, "monotonic", side_effect=[100, 106, 107]),
            mock.patch.object(wechat_archive.sys, "stderr", stderr),
        ):
            response = build_opener.return_value.open.return_value.__enter__.return_value
            response.read1.side_effect = read_chunk
            data = wechat_archive.fetch_resource(
                self.source_url, 6, wechat_archive.checked_article_url, "text/html"
            )

        self.assertEqual(data, b"abcdef")
        self.assertEqual(stderr.flush.call_count, 2)

    @unittest.skipUnless(
        os.environ.get("WECHAT_ARCHIVE_TEST_CHROME"),
        "Set WECHAT_ARCHIVE_TEST_CHROME to run the offline Chromium regression.",
    )
    def test_tables_and_ordered_lists_survive_offline_reconstruction(self) -> None:
        source = """
        <h1 id="activity-name">Merged cells</h1>
        <div id="js_content">
        <table>
          <thead>
            <tr><th rowspan="2">Category</th><th colspan="2">Value</th></tr>
            <tr><th>Min</th><th>Max</th></tr>
          </thead>
          <tbody>
            <tr><td rowspan="0">A</td><td>0</td><td>10</td></tr>
            <tr><td colspan="2">No additional limit</td></tr>
          </tbody>
          <tfoot><tr><td colspan="3">End</td></tr></tfoot>
        </table>
        <ol start="5" reversed type="I">
          <li>First</li><li value="2">Second</li><li>Third</li>
        </ol>
        </div>
        """
        with (
            tempfile.TemporaryDirectory() as directory,
            mock.patch.object(wechat_archive, "fetch_page", return_value=source),
        ):
            path = wechat_archive.render_archive(
                self.source_url,
                Path(directory),
                Path(os.environ["WECHAT_ARCHIVE_TEST_CHROME"]),
            )
            archived = path.read_text()

        self.assertIn('<th rowspan="2">Category</th><th colspan="2">Value</th>', archived)
        self.assertIn('<td rowspan="0">A</td>', archived)
        self.assertIn('<td colspan="2">No additional limit</td>', archived)
        self.assertIn('<tfoot><tr><td colspan="3">End</td></tr></tfoot>', archived)
        self.assertIn('<ol start="5" type="I" reversed="">', archived)
        self.assertIn('<li value="2">Second</li>', archived)

    @unittest.skipUnless(
        os.environ.get("WECHAT_ARCHIVE_TEST_CHROME"),
        "Set WECHAT_ARCHIVE_TEST_CHROME to run the offline Chromium regression.",
    )
    def test_lazy_image_urls_take_precedence_over_valid_placeholders(self) -> None:
        placeholder = "R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7"
        image = "R0lGODlhAQABAIAAAAD/AP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7"
        attributes = ["data-backsrc", "data-origin-src", "data-croporisrc"]
        images = {
            attribute: f"https://mmbiz.qpic.cn/wechat-test/{index}.gif"
            for index, attribute in enumerate(attributes, 1)
        }
        tags = "".join(
            f'<img src="data:image/gif;base64,{placeholder}" {attribute}="{url}">'
            for attribute, url in images.items()
        )
        source = f'<h1 id="activity-name">Images</h1><div id="js_content">{tags}</div>'
        with (
            tempfile.TemporaryDirectory() as directory,
            mock.patch.object(wechat_archive, "fetch_page", return_value=source),
            mock.patch.object(
                wechat_archive, "fetch_image", return_value=(base64.b64decode(image), "image/gif")
            ) as fetch_image,
        ):
            path = wechat_archive.render_archive(
                self.source_url,
                Path(directory),
                Path(os.environ["WECHAT_ARCHIVE_TEST_CHROME"]),
            )
            archived = path.read_text()

        self.assertEqual(
            [call.args[0] for call in fetch_image.call_args_list], list(images.values())
        )
        self.assertEqual(archived.count(f"data:image/gif;base64,{image}"), 3)
        self.assertNotIn(placeholder, archived)

    def test_archive_uses_a_new_filename_and_preserves_existing_bytes(self) -> None:
        with (
            tempfile.TemporaryDirectory() as directory,
            mock.patch.object(wechat_archive, "datetime") as clock,
        ):
            clock.now.return_value.strftime.return_value = "20261208-120000"
            first = wechat_archive.write_archive(Path(directory), "文章", "first")
            second = wechat_archive.write_archive(Path(directory), "文章", "second")

            self.assertEqual(first.name, "20261208-120000-文章.html")
            self.assertEqual(second.name, "20261208-120000-文章-2.html")
            self.assertEqual(first.read_text(), "first")
            self.assertEqual(second.read_text(), "second")
            self.assertEqual(set(Path(directory).resolve().iterdir()), {first, second})


if __name__ == "__main__":
    unittest.main()
