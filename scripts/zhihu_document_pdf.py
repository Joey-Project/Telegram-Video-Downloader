"""Print a local, structured Zhihu export without a browser login or network."""

from __future__ import annotations

import argparse
import asyncio
import base64
import binascii
import json
import re
import sys
from dataclasses import dataclass
from pathlib import Path

from playwright.async_api import Error as PlaywrightError
from playwright.async_api import async_playwright

from scripts.pdf_helper import _zhihu_route_identity, print_page_pdf
from scripts.zhihu_document_html import (
    NO_RENDERABLE_BODY_MESSAGE,
    EmbeddedImageBudgetError,
    render_document_html,
)
from scripts.zhihu_document_images import prepare_public_images, raster_format

MAX_DOCUMENT_BYTES = 64 * 1024 * 1024
MAX_BODY_CHARACTERS = 4 * 1024 * 1024


class DocumentError(ValueError):
    """A fixed diagnostic that does not include private export content."""


def canonical_document_url(url: str) -> str:
    identity = _zhihu_route_identity(url)
    if identity is None:
        raise DocumentError("Expected a Zhihu article or individual answer URL")
    if identity[0] == "post":
        return f"https://zhuanlan.zhihu.com/p/{identity[1]}"
    _, question_id, answer_id = identity
    if not answer_id:
        raise DocumentError("Expected a Zhihu article or individual answer URL")
    return f"https://www.zhihu.com/question/{question_id}/answer/{answer_id}"


def export_text(export: dict, key: str, *, required: bool = False) -> str | None:
    value = export.get(key)
    if value is None and not required:
        return None
    if not isinstance(value, str) or not value.strip() or len(value) > 2048:
        raise DocumentError(f"Invalid document field: {key}")
    return re.sub(r"\s+", " ", value).strip()


def load_images(value: object) -> dict[str, str]:
    if not isinstance(value, dict):
        raise DocumentError("Invalid document field: images")
    images = {}
    for source, encoded in value.items():
        if not source.strip() or not isinstance(encoded, str) or not encoded:
            raise DocumentError("Each image requires a source and base64-encoded raster bytes")
        try:
            data = base64.b64decode(encoded, validate=True)
        except (binascii.Error, ValueError):
            raise DocumentError("An image does not contain valid base64") from None
        raster = raster_format(data)
        if raster is None:
            raise DocumentError("An image is not a supported raster format")
        images[source] = f"data:image/{raster};base64,{encoded}"
    return images


def read_export_bytes(path: Path) -> bytes:
    try:
        with path.open("rb") as source:
            payload = source.read(MAX_DOCUMENT_BYTES + 1)
    except OSError:
        raise DocumentError("Could not read the local document export") from None
    if len(payload) > MAX_DOCUMENT_BYTES:
        raise DocumentError("Document export exceeds 64 MiB")
    return payload


def decode_export_json(path: Path) -> object:
    payload = read_export_bytes(path)
    try:
        return json.loads(payload)
    except (ValueError, RecursionError):
        raise DocumentError("Document export is not valid JSON") from None


@dataclass(frozen=True)
class ZhihuDocument:
    source_url: str
    title: str
    author: str | None
    published_at: str | None
    updated_at: str | None
    body_html: str
    images: dict[str, str]
    author_url: str | None = None
    question_url: str | None = None

    @classmethod
    def read(cls, path: Path, source_url: str) -> ZhihuDocument:
        expected_url = canonical_document_url(source_url)
        export = decode_export_json(path)
        if not isinstance(export, dict) or type(export.get("version")) is not int:
            raise DocumentError("Expected a versioned document export")
        if export["version"] != 1:
            raise DocumentError("Unsupported document export version")
        actual_url = export.get("source_url")
        if not isinstance(actual_url, str) or canonical_document_url(actual_url) != expected_url:
            raise DocumentError("Export URL does not match the requested article or answer")
        title = export_text(export, "title", required=True)
        body = export.get("body_html")
        if not isinstance(body, str) or not body.strip() or len(body) > MAX_BODY_CHARACTERS:
            raise DocumentError("Document export requires a complete body_html field")
        return cls(
            source_url=expected_url,
            title=title,
            author=export_text(export, "author"),
            published_at=export_text(export, "published_at"),
            updated_at=export_text(export, "updated_at"),
            body_html=body,
            images=load_images(export.get("images", {})),
            author_url=export_text(export, "author_url"),
            question_url=export_text(export, "question_url"),
        )

    @classmethod
    def read_markdown(cls, path: Path, source_url: str, image_assets: Path | None) -> ZhihuDocument:
        # Zhihu++ clipboard exports omit the source identifier and timestamps.
        # The operator supplies the publication URL for this input format.
        canonical_url = canonical_document_url(source_url)
        try:
            text = read_export_bytes(path).decode("utf-8-sig")
        except UnicodeError:
            raise DocumentError("Markdown export must use UTF-8") from None
        if len(text) > MAX_BODY_CHARACTERS:
            raise DocumentError("Markdown export exceeds 4 Mi characters")
        sections = re.split(r"(?m)^---[ \t]*$", text.replace("\r\n", "\n"), maxsplit=1)
        if len(sections) != 2 or not sections[1].strip():
            raise DocumentError("Expected a complete Zhihu++ Copy Markdown export")
        header, body = sections
        title_match = re.match(r"# +([^\n]+)", header)
        if title_match is None:
            raise DocumentError("Expected a heading in the Zhihu++ export")
        author_match = re.search(r"(?m)^\*\*作者\*\*:[ \t]*(.+)$", header)
        title = export_text({"title": title_match[1]}, "title", required=True)
        author = export_text({"author": author_match[1] if author_match else None}, "author")
        images = load_images(decode_export_json(image_assets)) if image_assets else {}
        from markdown_it import MarkdownIt

        body_html = MarkdownIt("commonmark", {"html": False}).enable("table").render(body)
        return cls(canonical_url, title, author, None, None, body_html, images)


def document_html(document: ZhihuDocument, public_images: dict[str, str] | None) -> tuple[str, int]:
    arguments = dict(
        title=document.title,
        author=document.author,
        published_at=document.published_at,
        updated_at=document.updated_at,
        source_url=document.source_url,
        body_html=document.body_html,
        images=document.images,
        author_url=document.author_url,
        question_url=document.question_url,
    )
    try:
        return render_document_html(**arguments, public_images=public_images)
    except EmbeddedImageBudgetError:
        if not public_images:
            raise
        return render_document_html(**arguments)


_IMAGE_DECODING_SCRIPT = """
() => {
    const images = Array.from(document.images);
    const broken = images.filter(img => !img.complete || !img.naturalWidth);
    if (broken.some(img => !img.hasAttribute('data-public-image'))) {
        return { requiredImageFailed: true };
    }
    const bodyHasText = document.querySelector('.document-body').dataset.renderableText === '1';
    for (const image of broken) {
        const placeholder = document.createElement('span');
        placeholder.className = 'omitted-image';
        placeholder.textContent = image.alt
            ? `[Image unavailable: ${image.alt}]`
            : '[Image unavailable]';
        image.replaceWith(placeholder);
    }
    return {
        requiredImageFailed: false,
        noBody: !bodyHasText && images.length === broken.length,
        omitted: broken.length,
    };
}
"""


async def render_pdf(
    document: ZhihuDocument,
    output_dir: Path,
    chrome: Path,
    *,
    public_images: dict[str, str] | None = None,
) -> tuple[Path, int]:
    html, omitted = document_html(document, public_images)
    output_dir.mkdir(parents=True, exist_ok=True)
    async with async_playwright() as playwright:
        browser = await playwright.chromium.launch(
            executable_path=str(chrome),
            args=["--mute-audio", "--disable-background-networking"],
            headless=True,
            chromium_sandbox=True,
        )
        try:
            cdp = await browser.new_browser_cdp_session()
            arguments = (await cdp.send("Browser.getBrowserCommandLine"))["arguments"]
            if "--mute-audio" not in arguments:
                raise DocumentError("Could not verify that Chromium audio is muted")
            context = await browser.new_context(
                java_script_enabled=False, offline=True, service_workers="block"
            )
            await context.route(re.compile(r"^(?!data:)"), lambda route: route.abort())
            page = await context.new_page()
            await page.set_content(html, wait_until="load", timeout=30_000)
            # Playwright evaluation is available even when document scripts are disabled.
            decoding = await page.evaluate(_IMAGE_DECODING_SCRIPT)
            if decoding["requiredImageFailed"]:
                raise DocumentError("Chromium could not decode a supplied image")
            if decoding["noBody"]:
                raise DocumentError(NO_RENDERABLE_BODY_MESSAGE)
            pdf = await print_page_pdf(page, output_dir, document.title, document.source_url)
            return pdf, omitted + decoding["omitted"]
        finally:
            await browser.close()


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    input_group = parser.add_mutually_exclusive_group(required=True)
    input_group.add_argument("--input", type=Path, help="Local version-1 JSON export")
    input_group.add_argument("--markdown", type=Path, help="Local Zhihu++ Copy Markdown export")
    parser.add_argument("--image-assets", type=Path, help="Local image map for Markdown input")
    parser.add_argument(
        "--fetch-public-images", action="store_true", help="Fetch public Zhihu CDN images first"
    )
    parser.add_argument("--url", required=True, help="Source Zhihu article or answer URL")
    parser.add_argument("--output-dir", required=True, type=Path)
    parser.add_argument("--chrome", required=True, type=Path)
    args = parser.parse_args()
    if args.image_assets and not args.markdown:
        parser.error("--image-assets requires --markdown")
    try:
        if args.markdown:
            document = ZhihuDocument.read_markdown(args.markdown, args.url, args.image_assets)
        else:
            document = ZhihuDocument.read(args.input, args.url)
        public_images = None
        if args.fetch_public_images:
            images = prepare_public_images(document.body_html, document.images)
            public_images = {
                key: value for key, value in images.items() if key not in document.images
            }
        path, omitted = asyncio.run(
            render_pdf(document, args.output_dir, args.chrome, public_images=public_images)
        )
    except ValueError as error:
        print(str(error), file=sys.stderr)
        return 1
    except (PlaywrightError, OSError):
        print("Could not write the PDF with Chromium", file=sys.stderr)
        return 1
    if omitted:
        print(f"Warning: {omitted} image(s) were not supplied in the export", file=sys.stderr)
    print(path)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
