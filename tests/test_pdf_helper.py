from __future__ import annotations

import asyncio
import os
import stat
import sys
import tempfile
import unittest
from datetime import datetime
from pathlib import Path
from types import ModuleType, SimpleNamespace
from unittest.mock import AsyncMock, patch

from scripts.pdf_helper import (
    ZHIHU_DOCUMENT_INFO_SCRIPT,
    ZHIHU_PREPARE_PRINT_SCRIPT,
    ZHIHU_PRINT_CSS,
    acquire_zhihu_profile_lock,
    archive_print_css,
    capture_zhihu_page_pdf,
    ensure_base_tag,
    extract_title_from_html,
    inject_head_style,
    is_bilibili_opus_url,
    is_placeholder_image_source,
    is_wechat_article_url,
    is_zhihu_article_url,
    matching_zhihu_answer_body_length,
    parse_args,
    prepare_snapshot_html,
    print_page_pdf,
    render_pdf,
    render_snapshot_pdf,
    reserve_unique_pdf_path,
    rewrite_lazy_image_sources,
    safe_stem,
    safe_zhihu_profile,
    should_render_snapshot,
)


class FailingPdfPage:
    async def pdf(self, path: str, **_: object) -> None:
        Path(path).write_text("partial")
        raise RuntimeError("print failed")


class FakeZhihuResponse:
    def __init__(self, status: int) -> None:
        self.status = status


class FakeZhihuPage:
    def __init__(
        self,
        url: str,
        title: str = "A Zhihu title",
        body_length: int = 24,
        answer_items: list[dict[str, object]] | None = None,
    ) -> None:
        self.url = url
        self.title = title
        self.body_length = body_length
        self.answer_items = answer_items or []
        self.print_title: str | None = None
        self.evaluations: list[str] = []

    async def evaluate(self, script: str, *args: object) -> dict[str, object] | None:
        self.evaluations.append(script)
        if script == ZHIHU_DOCUMENT_INFO_SCRIPT:
            return {
                "title": self.title,
                "bodyLength": self.body_length,
                "answerItems": self.answer_items,
            }
        if script == ZHIHU_PREPARE_PRINT_SCRIPT:
            self.print_title = str(args[0])
            return None
        raise AssertionError("unexpected evaluation in the offline capture test")


class FakeBrowser:
    async def new_page(self, **_: object) -> object:
        return object()

    async def close(self) -> None:
        return None


class FakePlaywrightManager:
    def __init__(self, chromium: object) -> None:
        self.chromium = chromium

    async def __aenter__(self) -> SimpleNamespace:
        return SimpleNamespace(chromium=self.chromium)

    async def __aexit__(self, *_: object) -> None:
        return None


class PdfHelperTests(unittest.TestCase):
    def test_safe_stem_uses_title(self) -> None:
        self.assertEqual(safe_stem(" A / B: C? ", "https://example.com"), "A - B- C")

    def test_safe_stem_falls_back_to_host(self) -> None:
        self.assertEqual(safe_stem("", "https://example.com/article"), "example.com")

    def test_detects_wechat_article_url(self) -> None:
        self.assertTrue(is_wechat_article_url("https://mp.weixin.qq.com/s?__biz=abc"))
        self.assertFalse(is_wechat_article_url("https://example.com/s?__biz=abc"))

    def test_detects_bilibili_opus_url(self) -> None:
        self.assertTrue(is_bilibili_opus_url("https://www.bilibili.com/opus/1206098216310800386"))
        self.assertTrue(is_bilibili_opus_url("https://m.bilibili.com/opus/1206098216310800386"))
        self.assertFalse(is_bilibili_opus_url("https://www.bilibili.com/video/BV123"))
        self.assertFalse(is_bilibili_opus_url("https://www.bilibili.com/opus/not-a-number"))

    def test_snapshot_rendering_domains(self) -> None:
        self.assertTrue(should_render_snapshot("https://mp.weixin.qq.com/s?__biz=abc"))
        self.assertTrue(should_render_snapshot("https://www.bilibili.com/opus/1206098216310800386"))
        self.assertFalse(should_render_snapshot("https://example.com/article"))

    def test_detects_only_supported_zhihu_content_routes(self) -> None:
        accepted = (
            "https://zhuanlan.zhihu.com/p/2095095452555391143",
            "https://ZHihu.com/p/00012/?from=share#section",
            "https://www.zhihu.com/question/123",
            "https://www.zhihu.com/question/123/answer/00456/",
            "https://zhihu.com/question/1/answer/2?utm_source=mail",
        )
        rejected = (
            "http://zhihu.com/p/123",
            "https://zhihu.com/p/0",
            "https://zhihu.com/p/000",
            "https://zhihu.com/p/not-a-number",
            "https://zhihu.com/p/123/extra",
            "https://zhihu.com/question/1/answer/0",
            "https://zhihu.com/question/1/answer/2/extra",
            "https://zhihu.com/question/1/answer/2//",
            "https://www.zhihu.com:444/p/123",
            "https://www.zhihu.com:/p/123",
            "https://user@zhihu.com/p/123",
            "https://zhihu.com.evil.example/p/123",
            "https://example.com/p/123",
            "https://zhihu.com/pdf/123",
        )

        for url in accepted:
            with self.subTest(url=url):
                self.assertTrue(is_zhihu_article_url(url))
        for url in rejected:
            with self.subTest(url=url):
                self.assertFalse(is_zhihu_article_url(url))

    def test_cli_zhihu_profile_flag_defaults_off_and_can_be_enabled(self) -> None:
        base_argv = [
            "pdf_helper.py",
            "--url",
            "https://zhuanlan.zhihu.com/p/123",
            "--output-dir",
            "/tmp/pdfs",
            "--chrome",
            "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
        ]
        with patch.object(sys, "argv", base_argv):
            self.assertFalse(parse_args().use_zhihu_profile)
        with patch.object(sys, "argv", [*base_argv, "--use-zhihu-profile"]):
            self.assertTrue(parse_args().use_zhihu_profile)

    def test_zhihu_profile_is_not_inspected_by_default(self) -> None:
        class FakePlaywrightError(Exception):
            pass

        class FakePlaywrightTimeoutError(FakePlaywrightError):
            pass

        class FakeChromium:
            def __init__(self) -> None:
                self.launch = AsyncMock(return_value=FakeBrowser())
                self.launch_persistent_context = AsyncMock(return_value=FakeBrowser())

        chromium = FakeChromium()
        manager = FakePlaywrightManager(chromium)
        playwright_package = ModuleType("playwright")
        playwright_package.__path__ = []  # type: ignore[attr-defined]
        async_api = ModuleType("playwright.async_api")
        async_api.Error = FakePlaywrightError  # type: ignore[attr-defined]
        async_api.TimeoutError = FakePlaywrightTimeoutError  # type: ignore[attr-defined]
        async_api.async_playwright = lambda: manager  # type: ignore[attr-defined]
        output_path = Path("fake.pdf")
        chrome = Path("/fake/Chrome")

        with tempfile.TemporaryDirectory() as tmp, patch.dict(
            sys.modules,
            {"playwright": playwright_package, "playwright.async_api": async_api},
        ), patch(
            "scripts.pdf_helper.safe_zhihu_profile",
            side_effect=AssertionError("default path must not inspect the profile"),
        ) as profile_check, patch(
            "scripts.pdf_helper.render_zhihu_page", new=AsyncMock(return_value=output_path)
        ):
            result = asyncio.run(
                render_pdf(
                    "https://zhuanlan.zhihu.com/p/123",
                    Path(tmp) / "pdfs",
                    chrome,
                )
            )

        self.assertEqual(result, output_path)
        profile_check.assert_not_called()
        chromium.launch.assert_awaited_once_with(
            executable_path=str(chrome), headless=True, args=["--disable-gpu"]
        )
        chromium.launch_persistent_context.assert_not_awaited()

    def test_zhihu_denied_response_stops_before_reservation_and_print(self) -> None:
        page = FakeZhihuPage("https://zhuanlan.zhihu.com/p/123")
        with tempfile.TemporaryDirectory() as tmp, patch(
            "scripts.pdf_helper.reserve_unique_pdf_path"
        ) as reserve, patch("scripts.pdf_helper.print_page_pdf", new=AsyncMock()) as print_pdf:
            with self.assertRaisesRegex(RuntimeError, r"access is restricted \(403\)"):
                asyncio.run(
                    capture_zhihu_page_pdf(
                        page,
                        FakeZhihuResponse(403),
                        Path(tmp),
                        "https://zhuanlan.zhihu.com/p/123",
                    )
                )

            reserve.assert_not_called()
            print_pdf.assert_not_awaited()
            self.assertEqual(page.evaluations, [])

    def test_zhihu_rejects_login_redirect_before_reservation(self) -> None:
        page = FakeZhihuPage("https://www.zhihu.com/signin?next=%2Fp%2F123")
        with tempfile.TemporaryDirectory() as tmp, patch(
            "scripts.pdf_helper.reserve_unique_pdf_path"
        ) as reserve, patch("scripts.pdf_helper.print_page_pdf", new=AsyncMock()) as print_pdf:
            with self.assertRaisesRegex(RuntimeError, "login is required"):
                asyncio.run(
                    capture_zhihu_page_pdf(
                        page,
                        FakeZhihuResponse(200),
                        Path(tmp),
                        "https://zhuanlan.zhihu.com/p/123",
                    )
                )

            reserve.assert_not_called()
            print_pdf.assert_not_awaited()

    def test_zhihu_rejects_redirect_to_a_different_article_before_reservation(self) -> None:
        page = FakeZhihuPage("https://www.zhihu.com/p/124")
        with tempfile.TemporaryDirectory() as tmp, patch(
            "scripts.pdf_helper.reserve_unique_pdf_path"
        ) as reserve, patch("scripts.pdf_helper.print_page_pdf", new=AsyncMock()) as print_pdf:
            with self.assertRaisesRegex(RuntimeError, "different article"):
                asyncio.run(
                    capture_zhihu_page_pdf(
                        page,
                        FakeZhihuResponse(200),
                        Path(tmp),
                        "https://zhuanlan.zhihu.com/p/00123/",
                    )
                )

            reserve.assert_not_called()
            print_pdf.assert_not_awaited()
            self.assertEqual(page.evaluations, [])

    def test_zhihu_requires_visible_heading_and_body_before_reservation(self) -> None:
        page = FakeZhihuPage("https://zhuanlan.zhihu.com/p/123", title="", body_length=0)
        with tempfile.TemporaryDirectory() as tmp, patch(
            "scripts.pdf_helper.reserve_unique_pdf_path"
        ) as reserve, patch("scripts.pdf_helper.print_page_pdf", new=AsyncMock()) as print_pdf:
            with self.assertRaisesRegex(RuntimeError, "content was unavailable"):
                asyncio.run(
                    capture_zhihu_page_pdf(
                        page,
                        FakeZhihuResponse(200),
                        Path(tmp),
                        "https://zhuanlan.zhihu.com/p/123",
                    )
                )

            reserve.assert_not_called()
            print_pdf.assert_not_awaited()

    def test_zhihu_answer_payload_uses_only_the_requested_visible_answer_node(self) -> None:
        payload = {
            "bodyLength": 900,
            "answerItems": [
                {"candidateIds": ["999"], "bodyLength": 80, "citedAnswerIds": ["456"]},
                {"candidateIds": ["456"], "bodyLength": 0},
                {"candidateIds": ["000456"], "bodyLength": 27},
            ],
        }
        self.assertEqual(matching_zhihu_answer_body_length(payload, "456"), 27)
        self.assertEqual(matching_zhihu_answer_body_length(payload, "789"), 0)

        self.assertIn("document.querySelectorAll('.AnswerItem')", ZHIHU_DOCUMENT_INFO_SCRIPT)
        self.assertIn("data-za-detail-view-id", ZHIHU_DOCUMENT_INFO_SCRIPT)
        self.assertIn("data-zop", ZHIHU_DOCUMENT_INFO_SCRIPT)
        self.assertIn(".ContentItem-time a[href]", ZHIHU_DOCUMENT_INFO_SCRIPT)
        self.assertNotIn("item.querySelectorAll('a[href]')", ZHIHU_DOCUMENT_INFO_SCRIPT)
        self.assertNotIn("const visit =", ZHIHU_DOCUMENT_INFO_SCRIPT)

    def test_zhihu_answer_rejects_other_answer_citing_requested_answer_before_reservation(self) -> None:
        source_url = "https://www.zhihu.com/question/123/answer/456"
        page = FakeZhihuPage(
            source_url,
            title="Question title",
            body_length=900,
            answer_items=[
                {"candidateIds": ["999"], "bodyLength": 80, "citedAnswerIds": ["456"]}
            ],
        )
        with tempfile.TemporaryDirectory() as tmp, patch(
            "scripts.pdf_helper.reserve_unique_pdf_path"
        ) as reserve, patch("scripts.pdf_helper.print_page_pdf", new=AsyncMock()) as print_pdf:
            with self.assertRaisesRegex(RuntimeError, "content was unavailable"):
                asyncio.run(
                    capture_zhihu_page_pdf(
                        page,
                        FakeZhihuResponse(200),
                        Path(tmp),
                        source_url,
                    )
                )

            reserve.assert_not_called()
            print_pdf.assert_not_awaited()

    def test_zhihu_uses_clean_heading_as_pdf_title_and_hides_only_page_chrome(self) -> None:
        page = FakeZhihuPage("https://zhuanlan.zhihu.com/p/123", title="  Clean\nTitle  ")
        expected_pdf = Path("capture.pdf")
        with tempfile.TemporaryDirectory() as tmp, patch(
            "scripts.pdf_helper.scroll_until_stable", new=AsyncMock()
        ), patch("scripts.pdf_helper.wait_for_images", new=AsyncMock()), patch(
            "scripts.pdf_helper.print_page_pdf", new=AsyncMock(return_value=expected_pdf)
        ) as print_pdf:
            result = asyncio.run(
                capture_zhihu_page_pdf(
                    page,
                    FakeZhihuResponse(200),
                    Path(tmp),
                    "https://zhuanlan.zhihu.com/p/000123/",
                )
            )

        self.assertEqual(result, expected_pdf)
        self.assertEqual(page.print_title, "Clean Title")
        print_pdf.assert_awaited_once_with(
            page, Path(tmp), "Clean Title", "https://zhuanlan.zhihu.com/p/000123/"
        )
        self.assertIn(".AppHeader", ZHIHU_PRINT_CSS)
        self.assertIn(".ColumnPageHeader", ZHIHU_PRINT_CSS)
        self.assertNotIn(".Post-RichText", ZHIHU_PRINT_CSS)
        self.assertIn(".Post-RichText", ZHIHU_DOCUMENT_INFO_SCRIPT)
        self.assertIn(".QuestionRichText", ZHIHU_DOCUMENT_INFO_SCRIPT)
        self.assertIn(".AnswerItem .RichContent-inner", ZHIHU_DOCUMENT_INFO_SCRIPT)
        self.assertNotIn(
            "visibleText(['.Post-Title', '.QuestionHeader-title', 'h1'])",
            ZHIHU_DOCUMENT_INFO_SCRIPT,
        )

    def test_zhihu_profile_lock_is_private_nonblocking_and_reusable(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            profile = Path(tmp) / "zhihu-chrome"
            profile.mkdir(mode=0o700)
            (profile / "Default").mkdir(mode=0o700)
            os.chmod(profile, 0o700)
            os.chmod(profile / "Default", 0o700)

            lock = acquire_zhihu_profile_lock(profile)
            try:
                lock_info = (profile / ".telegram-login.lock").stat()
                self.assertEqual(stat.S_IMODE(lock_info.st_mode), 0o600)
                self.assertEqual(lock_info.st_uid, os.getuid())
                with self.assertRaisesRegex(RuntimeError, "profile is in use"):
                    acquire_zhihu_profile_lock(profile)
            finally:
                lock.close()

            second_lock = acquire_zhihu_profile_lock(profile)
            second_lock.close()

    def test_zhihu_profile_rejects_nonprivate_directories_and_falls_back_when_missing(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            missing_profile = Path(tmp) / "missing"
            self.assertIsNone(safe_zhihu_profile(missing_profile))

            unsafe_profile = Path(tmp) / "unsafe"
            unsafe_profile.mkdir(mode=0o755)
            (unsafe_profile / "Default").mkdir(mode=0o700)
            os.chmod(unsafe_profile, 0o755)
            with self.assertRaisesRegex(RuntimeError, "profile is unavailable"):
                safe_zhihu_profile(unsafe_profile)

    def test_ensure_base_tag_inserts_into_head(self) -> None:
        self.assertEqual(
            ensure_base_tag(
                "<html><head><title>x</title></head></html>", "https://mp.weixin.qq.com/s?x=1"
            ),
            '<html><head><base href="https://mp.weixin.qq.com/"><title>x</title></head></html>',
        )

    def test_ensure_base_tag_preserves_existing_base(self) -> None:
        html = '<html><head><base href="https://cdn.example/"></head></html>'
        self.assertEqual(ensure_base_tag(html, "https://mp.weixin.qq.com/s?x=1"), html)

    def test_inject_head_style_inserts_before_head_close(self) -> None:
        self.assertEqual(
            inject_head_style("<html><head><title>x</title></head></html>", "body{color:red}"),
            "<html><head><title>x</title><style>body{color:red}</style></head></html>",
        )

    def test_inject_head_style_handles_missing_head(self) -> None:
        self.assertEqual(
            inject_head_style("<main>Article</main>", "body{color:red}"),
            "<style>body{color:red}</style><main>Article</main>",
        )

    def test_bilibili_opus_archive_print_css_hides_page_chrome(self) -> None:
        css = archive_print_css("https://www.bilibili.com/opus/1206098216310800386")
        self.assertIn("#bili-header-container", css)
        self.assertIn(".opus-toc", css)
        self.assertIn(".opus-module-bottom__share", css)
        self.assertIn("max-width: 820px", css)
        self.assertNotIn("#js_content", css)
        self.assertEqual(archive_print_css("https://example.com/article"), "")

    def test_prepare_snapshot_html_injects_bilibili_archive_css(self) -> None:
        html = (
            "<html><head><title>x</title></head><body>"
            "<script>const snapshotProbe = 1;</script>"
            '<img src="data:image/gif;base64,R0lGODlhAQABAAAAACw=" '
            'data-src="//i0.hdslb.com/article.jpg">'
            "</body></html>"
        )

        prepared = prepare_snapshot_html(html, "https://www.bilibili.com/opus/1206098216310800386")

        self.assertIn('<base href="https://www.bilibili.com/">', prepared)
        self.assertIn("#bili-header-container", prepared)
        self.assertIn('src="//i0.hdslb.com/article.jpg"', prepared)
        self.assertIn("<script>const snapshotProbe = 1;</script>", prepared)

    def test_wechat_snapshot_reveals_article_body_with_print_css(self) -> None:
        prepared = prepare_snapshot_html(
            "<html><head></head><body>"
            '<div id="js_content" style="visibility: hidden; opacity: 0">Article</div>'
            "<script>const snapshotProbe = 1;</script>"
            "</body></html>",
            "https://mp.weixin.qq.com/s?__biz=abc",
        )

        self.assertIn('<base href="https://mp.weixin.qq.com/">', prepared)
        self.assertIn('style="visibility: hidden; opacity: 0">Article</div>', prepared)
        self.assertIn("@media print", prepared)
        self.assertIn("#js_content {", prepared)
        self.assertIn("visibility: visible !important", prepared)
        self.assertIn("opacity: 1 !important", prepared)
        self.assertIn("<script>const snapshotProbe = 1;</script>", prepared)
        self.assertNotIn("#bili-header-container", prepared)

    def test_snapshot_disables_javascript_before_html_and_closes_context(self) -> None:
        events: list[tuple[str, object]] = []
        source_html = (
            "<html><head></head><body>"
            "<script>const snapshotProbe = 1;</script><p>Article</p>"
            "</body></html>"
        )
        expected_pdf = Path("snapshot.pdf")
        url = "https://mp.weixin.qq.com/s?__biz=abc"

        class FakePlaywrightError(Exception):
            pass

        playwright_package = ModuleType("playwright")
        playwright_package.__path__ = []  # type: ignore[attr-defined]
        async_api = ModuleType("playwright.async_api")
        async_api.Error = FakePlaywrightError  # type: ignore[attr-defined]

        class SnapshotPage:
            async def set_content(self, html: str, **_: object) -> None:
                events.append(("set_content", html))

        class SnapshotContext:
            async def new_page(self) -> SnapshotPage:
                events.append(("new_page", None))
                return SnapshotPage()

            async def close(self) -> None:
                events.append(("close", None))

        context = SnapshotContext()

        class SnapshotBrowser:
            async def new_context(self, **options: object) -> SnapshotContext:
                events.append(("new_context", options))
                return context

        async def fake_print_page_pdf(*_: object, **__: object) -> Path:
            events.append(("print", None))
            return expected_pdf

        with (
            tempfile.TemporaryDirectory() as tmp,
            patch.dict(
                sys.modules,
                {"playwright": playwright_package, "playwright.async_api": async_api},
            ),
            patch("scripts.pdf_helper.fetch_page_html", return_value=source_html),
            patch("scripts.pdf_helper.prepare_snapshot_dom", new=AsyncMock()),
            patch("scripts.pdf_helper.wait_for_images", new=AsyncMock()),
            patch("scripts.pdf_helper.scroll_until_stable", new=AsyncMock()),
            patch("scripts.pdf_helper.print_page_pdf", new=fake_print_page_pdf),
        ):
            result = asyncio.run(render_snapshot_pdf(SnapshotBrowser(), url, Path(tmp)))

        self.assertEqual(result, expected_pdf)
        self.assertEqual(
            [name for name, _ in events],
            ["new_context", "new_page", "set_content", "print", "close"],
        )
        options = events[0][1]
        self.assertIsInstance(options, dict)
        self.assertIs(options["java_script_enabled"], False)
        loaded_html = events[2][1]
        self.assertIsInstance(loaded_html, str)
        self.assertIn("<script>const snapshotProbe = 1;</script>", loaded_html)

    def test_extract_title_from_wechat_html(self) -> None:
        html = '<h1 id="activity-name"> Example&nbsp;Title </h1><title>Fallback</title>'
        self.assertEqual(
            extract_title_from_html(html, "https://mp.weixin.qq.com/s?x=1"), "Example Title"
        )

    def test_detects_placeholder_image_source(self) -> None:
        self.assertTrue(is_placeholder_image_source(""))
        self.assertTrue(is_placeholder_image_source("data:image/gif;base64,R0lGODlhAQABAAAAACw="))
        self.assertTrue(is_placeholder_image_source("/assets/transparent.gif"))
        self.assertFalse(is_placeholder_image_source("https://example.com/image.jpg"))

    def test_rewrite_lazy_image_sources_replaces_placeholder_src(self) -> None:
        html = (
            '<main><img src="data:image/gif;base64,R0lGODlhAQABAAAAACw=" '
            'data-src="https://res.wx.qq.com/article.jpg"></main>'
        )

        self.assertEqual(
            rewrite_lazy_image_sources(html),
            '<main><img src="https://res.wx.qq.com/article.jpg" '
            'data-src="https://res.wx.qq.com/article.jpg" loading="eager"></main>',
        )

    def test_rewrite_lazy_image_sources_keeps_real_src(self) -> None:
        html = (
            '<main><img src="https://example.com/already.jpg" '
            'data-src="https://res.wx.qq.com/article.jpg"></main>'
        )

        self.assertEqual(
            rewrite_lazy_image_sources(html),
            '<main><img src="https://example.com/already.jpg" '
            'data-src="https://res.wx.qq.com/article.jpg" loading="eager"></main>',
        )

    def test_unique_pdf_path_adds_collision_suffix(self) -> None:
        now = datetime(2026, 5, 16, 12, 30, 0)
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            first = tmp_path / "20260516-123000-Title.pdf"
            first.write_text("exists")

            self.assertEqual(
                reserve_unique_pdf_path(tmp_path, "Title", "https://example.com", now).path,
                tmp_path / "20260516-123000-Title-2.pdf",
            )

    def test_reserved_pdf_path_limits_multibyte_names_including_the_lock(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            output_dir = Path(directory)
            first = reserve_unique_pdf_path(output_dir, "很长的标题" * 32, "https://example.com")
            try:
                second = reserve_unique_pdf_path(output_dir, "很长的标题" * 32, "https://example.com")
                try:
                    self.assertTrue(second.lock_path.exists())
                    self.assertNotEqual(first.path, second.path)
                    self.assertLessEqual(
                        len(os.fsencode(second.lock_path.name)),
                        os.pathconf(output_dir, "PC_NAME_MAX"),
                    )
                finally:
                    second.release()
            finally:
                first.release()

    def test_reserved_pdf_path_skips_existing_lock(self) -> None:
        now = datetime(2026, 5, 16, 12, 30, 0)
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            lock = tmp_path / "20260516-123000-Title.pdf.lock"
            lock.write_text("locked")

            reservation = reserve_unique_pdf_path(tmp_path, "Title", "https://example.com", now)
            try:
                self.assertEqual(reservation.path, tmp_path / "20260516-123000-Title-2.pdf")
            finally:
                reservation.release()

    def test_print_page_pdf_removes_partial_file_on_failure(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)

            with self.assertRaisesRegex(RuntimeError, "print failed"):
                asyncio.run(
                    print_page_pdf(FailingPdfPage(), tmp_path, "Title", "https://example.com")
                )

            self.assertEqual(list(tmp_path.iterdir()), [])


if __name__ == "__main__":
    unittest.main()
