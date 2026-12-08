"""Build a self-contained WeChat article with inert, locally embedded content."""

from __future__ import annotations

import argparse
import base64
import html
import os
import re
import sys
import tempfile
import urllib.request
from collections import Counter
from datetime import datetime
from http.client import HTTPException
from pathlib import Path
from time import monotonic
from urllib.parse import unquote_to_bytes, urlsplit, urlunsplit

ARTICLE_HOST = "mp.weixin.qq.com"
IMAGE_HOSTS = frozenset({"mmbiz.qpic.cn", "mmbiz.qlogo.cn", "wx.qlogo.cn", "res.wx.qq.com"})
USER_AGENT = (
    "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) "
    "AppleWebKit/537.36 (KHTML, like Gecko) Chrome/125.0.0.0 Safari/537.36"
)
MAX_PAGE_BYTES = 8 * 1024 * 1024
MAX_IMAGE_BYTES = 8 * 1024 * 1024
MAX_TOTAL_IMAGE_BYTES = 30 * 1024 * 1024
MAX_IMAGES = 100
READ_CHUNK_BYTES = 64 * 1024
DOWNLOAD_PROGRESS_SECONDS = 5


class ArchiveError(ValueError):
    """An archive failure that is safe to show without exposing the URL."""


def checked_https_url(url: str, hosts: frozenset[str]) -> str:
    error = ArchiveError("The archive resource is outside its supported HTTPS origins.")
    if not url or len(url) > 8192 or re.search(r"[\x00-\x20\x7f\\]", url):
        raise error
    try:
        parsed = urlsplit(url)
        port = parsed.port
    except ValueError:
        raise error from None
    if (
        parsed.scheme != "https"
        or parsed.hostname not in hosts
        or "@" in parsed.netloc
        or parsed.netloc.endswith(":")
        or port not in (None, 443)
    ):
        raise error
    return urlunsplit((parsed.scheme, parsed.netloc, parsed.path, parsed.query, ""))


def checked_article_url(url: str) -> str:
    try:
        url = checked_https_url(url, frozenset({ARTICLE_HOST}))
        path = urlsplit(url).path
        if path == "/s" or (path.startswith("/s/") and len(path) > 3):
            return url
    except ArchiveError:
        pass
    raise ArchiveError("An HTTPS WeChat article URL is required.")


class CheckedRedirect(urllib.request.HTTPRedirectHandler):
    def __init__(self, validate_url):
        self.validate_url = validate_url

    def redirect_request(self, request, file, code, message, headers, new_url):
        return super().redirect_request(
            request, file, code, message, headers, self.validate_url(new_url)
        )


def fetch_resource(url: str, maximum: int, validate_url, accept: str) -> bytes:
    request = urllib.request.Request(
        validate_url(url),
        headers={
            "User-Agent": USER_AGENT,
            "Accept": accept,
            "Accept-Language": "zh-CN,zh;q=0.9,en;q=0.7",
        },
    )
    opener = urllib.request.build_opener(CheckedRedirect(validate_url))
    data = bytearray()
    try:
        with opener.open(request, timeout=20) as response:
            next_progress = monotonic() + DOWNLOAD_PROGRESS_SECONDS
            while len(data) <= maximum:
                chunk = response.read1(min(READ_CHUNK_BYTES, maximum + 1 - len(data)))
                if not chunk:
                    break
                data.extend(chunk)
                now = monotonic()
                if now >= next_progress:
                    print("Reading a WeChat archive resource.", file=sys.stderr, flush=True)
                    next_progress = now + DOWNLOAD_PROGRESS_SECONDS
    except (HTTPException, OSError):
        raise ArchiveError("Could not download a required WeChat archive resource.") from None
    if len(data) > maximum:
        raise ArchiveError("The WeChat archive exceeded its download size limit.")
    print("Fetched a WeChat archive resource.", file=sys.stderr, flush=True)
    return bytes(data)


def fetch_page(url: str) -> str:
    return fetch_resource(
        url,
        MAX_PAGE_BYTES,
        checked_article_url,
        "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
    ).decode("utf-8", errors="replace")


def image_mime_type(data: bytes) -> str:
    if data.startswith(b"\xff\xd8\xff"):
        return "image/jpeg"
    if data.startswith(b"\x89PNG\r\n\x1a\n"):
        return "image/png"
    if data.startswith((b"GIF87a", b"GIF89a")):
        return "image/gif"
    if data.startswith(b"RIFF") and data[8:12] == b"WEBP":
        return "image/webp"
    raise ArchiveError("A WeChat article image used an unsupported format.")


def fetch_image(url: str, max_bytes: int) -> tuple[bytes, str]:
    limit = min(MAX_IMAGE_BYTES, max_bytes)
    if url.startswith("data:"):
        if len(url) > 4 * limit + 64:
            raise ArchiveError("A WeChat article image exceeded the size limit.")
        try:
            media, encoded = url[5:].split(",", 1)
            data = unquote_to_bytes(encoded)
            if media.endswith(";base64"):
                data = base64.b64decode(data, validate=True)
        except ValueError:
            raise ArchiveError("Could not decode an inline WeChat image.") from None
        if len(data) > limit:
            raise ArchiveError("A WeChat article image exceeded the size limit.")
    else:
        if url.startswith("http://"):
            url = "https://" + url[7:]
        data = fetch_resource(
            url, limit, lambda value: checked_https_url(value, IMAGE_HOSTS), "image/*"
        )
    return data, image_mime_type(data)


def render_document(article: dict, source_url: str) -> str:
    """Wrap the reader's reconstructed article markup in the offline document."""
    url = html.escape(checked_article_url(source_url), quote=True)
    title = html.escape(article["title"])
    byline = html.escape(" · ".join(article["byline"]))
    byline_markup = f'<p class="byline">{byline}</p>\n' if byline else ""
    return f"""<!doctype html>
<html lang="zh-CN">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<meta name="referrer" content="no-referrer">
<meta http-equiv="Content-Security-Policy"
 content="default-src 'none'; img-src data:; style-src 'unsafe-inline';
          base-uri 'none'; form-action 'none'">
<title>{title}</title>
<style>{READER_CSS}</style>
</head>
<body>
<main>
<header>
<h1>{title}</h1>
{byline_markup}<nav aria-label="文章来源">
<a href="{url}" rel="noreferrer noopener">微信公众号原文</a>
</nav>
</header>
{article["body"]}
</main>
</body>
</html>
"""


def fetch_images(urls: list[str]) -> dict[str, str]:
    if len(urls) > MAX_IMAGES:
        raise ArchiveError("The WeChat article has too many images to archive.")
    result = {}
    remaining = MAX_TOTAL_IMAGE_BYTES
    for url, count in Counter(urls).items():
        data, mime_type = fetch_image(url, remaining // count)
        remaining -= len(data) * count
        encoded = base64.b64encode(data).decode("ascii")
        result[url] = f"data:{mime_type};base64,{encoded}"
    return result


def write_archive(output_dir: Path, title: str, content: str) -> Path:
    output_dir = output_dir.resolve()
    stem = re.sub(r'[<>:"/\\|?*\x00-\x1f\x7f]', "_", title)
    stem = stem.encode("utf-8")[:160].decode("utf-8", errors="ignore").strip(" ._")
    timestamp = datetime.now().strftime("%Y%m%d-%H%M%S")
    stem = f"{timestamp}-{stem or 'wechat-article'}"
    with tempfile.NamedTemporaryFile(dir=output_dir) as staging:
        staging.write(content.encode("utf-8"))
        staging.flush()
        for index in range(1000):
            suffix = f"-{index + 1}" if index else ""
            path = output_dir / f"{stem}{suffix}.html"
            try:
                os.link(staging.name, path)
            except FileExistsError:
                continue
            return path
    raise ArchiveError("Could not allocate an available WeChat archive filename.")


def render_archive(url: str, output_dir: Path, chrome: Path) -> Path:
    from playwright.sync_api import Error, sync_playwright

    url = checked_article_url(url)
    markup = fetch_page(url)
    try:
        with sync_playwright() as playwright:
            browser = playwright.chromium.launch(
                executable_path=chrome if chrome.is_file() else None,
                headless=True,
                args=["--mute-audio", "--disable-background-networking", "--no-first-run"],
            )
            try:
                context = browser.new_context(offline=True, java_script_enabled=False)
                context.route("**/*", lambda route: route.abort())
                page = context.new_page()
                inputs = {"markup": markup, "url": url, "images": None}
                inputs["images"] = fetch_images(page.evaluate(EXTRACT_ARTICLE, inputs))
                article = page.evaluate(EXTRACT_ARTICLE, inputs)
            finally:
                browser.close()
    except Error:
        raise ArchiveError("Could not read the WeChat article into an offline archive.") from None
    return write_archive(output_dir, article["title"], render_document(article, url))


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--url", required=True)
    parser.add_argument("--output-dir", required=True, type=Path)
    parser.add_argument("--chrome", required=True, type=Path)
    args = parser.parse_args()
    try:
        path = render_archive(args.url, args.output_dir, args.chrome)
    except ArchiveError as error:
        print(str(error), file=sys.stderr)
        return 1
    except OSError:
        print("Could not write the WeChat article archive.", file=sys.stderr)
        return 1
    print(path)
    return 0


EXTRACT_ARTICLE = r"""
async ({markup, url, images}) => {
  const source = new DOMParser().parseFromString(markup, "text/html");
  const article = source.querySelector("#js_content");
  const title = source.querySelector("#activity-name, h1.rich_media_title")?.textContent?.trim();
  if (!article || !title) throw new Error("Missing WeChat article content");

  function sourceUrl(image) {
    const candidates = [
      "data-src", "data-original", "data-lazy-src", "data-backsrc",
      "data-origin-src", "data-croporisrc", "src",
    ];
    for (const attribute of candidates) {
      const value = image.getAttribute(attribute)?.trim();
      if (value) return new URL(value, url).href;
    }
    throw new Error("Missing article image source");
  }

  if (images === null) {
    return [...article.querySelectorAll("img")].map(sourceUrl);
  }

  const byline = [...new Set(
    ["#js_author_name", "#js_name"]
      .map(selector => source.querySelector(selector)?.textContent?.trim())
      .filter(Boolean)
  )];
  const published = source.querySelector('meta[property="article:published_time"]')?.content;
  if (/^\d{4}-\d\d-\d\d/.test(published ?? "")) byline.push(published.slice(0, 10));

  const result = document.createElement("article");
  const contentTags = new Set([
    "a", "abbr", "b", "blockquote", "br", "caption", "cite", "code", "dd", "del",
    "div", "dl", "dt", "em", "figcaption", "figure", "h2", "h3", "h4", "h5",
    "hr", "i", "li", "mark", "ol", "p", "pre", "q", "s", "section", "small",
    "span", "strong", "sub", "sup", "table", "tbody", "td", "tfoot", "th", "thead",
    "tr", "u", "ul",
  ]);
  const skip = new Set([
    "audio", "button", "dialog", "embed", "iframe", "input", "link", "noscript",
    "object", "script", "style", "svg", "template", "video",
  ]);
  let imageCount = 0;

  function illustration(sourceImage) {
    const key = sourceUrl(sourceImage);
    if (!Object.hasOwn(images, key)) throw new Error("Missing archived image bytes");
    imageCount += 1;
    const element = document.createElement("span");
    element.className = "illustration";
    const toggle = document.createElement("input");
    toggle.type = "checkbox";
    toggle.className = "zoom-toggle";
    toggle.id = "zoom-" + imageCount;
    toggle.setAttribute("aria-label", "以原尺寸查看插图 " + imageCount);
    const frame = document.createElement("label");
    frame.htmlFor = toggle.id;
    frame.className = "image-frame";
    const image = document.createElement("img");
    image.src = images[key];
    image.alt = sourceImage.getAttribute("alt")?.trim() || "正文插图 " + imageCount;
    frame.append(image);
    const control = document.createElement("label");
    control.htmlFor = toggle.id;
    control.className = "image-action";
    const zoomIn = document.createElement("span");
    zoomIn.className = "zoom-in";
    zoomIn.textContent = "查看原尺寸";
    const zoomOut = document.createElement("span");
    zoomOut.className = "zoom-out";
    zoomOut.textContent = "适应屏幕";
    control.append(zoomIn, zoomOut);
    element.append(toggle, frame, control);
    return element;
  }

  function copyChildren(source, destination) {
    for (const child of source.childNodes) {
      if (child.nodeType === Node.TEXT_NODE) {
        destination.append(document.createTextNode(child.data));
        continue;
      }
      if (child.nodeType !== Node.ELEMENT_NODE) continue;
      const tag = child.localName;
      if (skip.has(tag)) continue;
      if (tag === "img") {
        destination.append(illustration(child));
        continue;
      }
      if (child.classList.contains("wx-quote-strip") && child.querySelector(".wx-quote-card")) {
        const group = document.createElement("section");
        group.className = "quote-group";
        const hint = document.createElement("span");
        hint.className = "quote-hint";
        hint.textContent = "左右滑动查看引言";
        const strip = document.createElement("div");
        strip.className = "quote-strip";
        strip.tabIndex = 0;
        strip.setAttribute("role", "region");
        strip.setAttribute("aria-label", "可横滑的引言卡");
        copyChildren(child, strip);
        group.append(hint, strip);
        destination.append(group);
        continue;
      }
      if (!contentTags.has(tag)) {
        copyChildren(child, destination);
        continue;
      }
      const element = document.createElement(tag);
      if (child.classList.contains("wx-quote-card")) element.className = "quote-card";
      if (tag === "td" || tag === "th") {
        if (child.hasAttribute("colspan")) element.colSpan = child.colSpan;
        if (child.hasAttribute("rowspan")) element.rowSpan = child.rowSpan;
      }
      if (tag === "ol") {
        if (child.hasAttribute("start")) element.start = child.start;
        if (child.hasAttribute("type")) element.type = child.type;
        element.reversed = child.reversed;
      }
      if (tag === "li" && child.hasAttribute("value")) element.value = child.value;
      if (tag === "a") {
        try {
          const href = child.getAttribute("href");
          const target = href && new URL(href, url);
          if (target?.protocol === "https:") {
            element.href = target.href;
            element.rel = "noreferrer noopener";
          }
        } catch {}
      }
      for (const property of ["font-weight", "font-style", "text-align", "text-decoration-line"]) {
        const value = child.style?.getPropertyValue(property);
        if (value && /^[a-z0-9 -]+$/i.test(value)) element.style.setProperty(property, value);
      }
      copyChildren(child, element);
      destination.append(element);
    }
  }

  copyChildren(article, result);
  const original = article.cloneNode(true);
  original.querySelectorAll([...skip].join(",")).forEach(element => element.remove());
  const archived = result.cloneNode(true);
  archived.querySelectorAll(".quote-hint,.image-action").forEach(element => element.remove());
  const text = node => node.textContent.replace(/\s+/g, "");
  if (text(original) !== text(archived) || (!text(archived) && !imageCount)) {
    throw new Error("Incomplete archived article content");
  }
  await Promise.all([...result.querySelectorAll("img")].map(image => image.decode()));
  return {title, byline, body: result.outerHTML};
}
"""

READER_CSS = """
:root {
  color-scheme: light dark;
  --bg: #f7f6f1;
  --text: #24251f;
  --muted: #575950;
  --accent: #235946;
  --line: #d9dcd2;
  --panel: #eef1e9;
  --card: #e6eee2;
  --card-alt: #ecebe2;
}
@media (prefers-color-scheme: dark) {
  :root {
    --bg: #191b17;
    --text: #eeefe7;
    --muted: #b9bdb0;
    --accent: #a5d5bc;
    --line: #3e4539;
    --panel: #252c23;
    --card: #2b392c;
    --card-alt: #333427;
  }
}
* { box-sizing: border-box; }
html { background: var(--bg); }
body {
  margin: 0;
  color: var(--text);
  font: 1.0625rem/1.85 -apple-system, BlinkMacSystemFont, "PingFang SC", sans-serif;
  overflow-wrap: anywhere;
}
main {
  max-width: 50rem;
  margin: 0 auto;
  padding: clamp(1.875rem, 6vw, 4rem) clamp(1.125rem, 4vw, 2.5rem) 4rem;
}
header { margin-bottom: 2rem; padding-bottom: 1.125rem; border-bottom: 1px solid var(--line); }
h1 {
  margin: 0 0 .9rem;
  font-size: clamp(2rem, 5.4vw, 3.35rem);
  line-height: 1.23;
  letter-spacing: -.025em;
}
.byline { color: var(--muted); font-size: .9375rem; }
a { color: var(--accent); text-underline-offset: .16em; }
header nav { margin-top: .7rem; font-size: .9rem; }
article { min-width: 0; }
article p { margin: 0 0 .95rem; }
article h2, article h3, article h4 { line-height: 1.45; margin: 1.9em 0 .6em; }
article blockquote {
  margin: 1em 0;
  border-inline-start: 3px solid var(--line);
  padding-inline-start: 1rem;
}
article ul, article ol { padding-inline-start: 1.5rem; }
article hr { margin: 1.75rem 0; border: 0; border-top: 1px solid var(--line); }
article pre { white-space: pre-wrap; }
table { width: 100%; border-collapse: collapse; }
td, th { padding: .45rem .65rem; border: 1px solid var(--line); }
.quote-group { margin: 1.5rem 0 2rem; }
.quote-hint { display: block; margin-bottom: .55rem; color: var(--muted); font-size: .875rem; }
.quote-strip {
  display: flex;
  gap: .8rem;
  overflow-x: auto;
  overscroll-behavior-inline: contain;
  scroll-snap-type: x mandatory;
  padding: .25rem .1rem .75rem;
  -webkit-overflow-scrolling: touch;
}
.quote-card {
  flex: 0 0 100%;
  min-width: 0;
  padding: clamp(1rem, 4vw, 1.75rem);
  border: 1px solid var(--line);
  border-radius: .75rem;
  background: var(--card);
  scroll-snap-align: start;
  font-size: 1rem;
  line-height: 1.75;
}
.quote-card:nth-child(even) { background: var(--card-alt); }
.quote-card > :last-child { margin-bottom: 0; }
.illustration { display: block; position: relative; min-width: 0; margin-block: 1.5rem; }
.zoom-toggle {
  position: absolute;
  width: 1px;
  height: 1px;
  clip-path: inset(50%);
  overflow: hidden;
}
.image-frame {
  display: block;
  max-width: 100%;
  overflow-x: auto;
  background: var(--panel);
  border: 1px solid var(--line);
  border-radius: .55rem;
}
.image-frame img { display: block; margin-inline: auto; max-width: 100%; height: auto; }
.zoom-toggle:checked + .image-frame img { max-width: none; margin-inline: 0; }
.image-action {
  display: inline-flex;
  align-items: center;
  min-height: 44px;
  padding-inline: .625rem;
  color: var(--accent);
  cursor: pointer;
  font-size: .875rem;
  text-decoration: underline;
  text-underline-offset: .15em;
}
.zoom-toggle:focus-visible ~ .image-action, .quote-strip:focus-visible {
  outline: 2px solid var(--accent);
  outline-offset: 3px;
}
.zoom-out, .zoom-toggle:checked ~ .image-action .zoom-in { display: none; }
.zoom-toggle:checked ~ .image-action .zoom-out { display: inline; }
"""


if __name__ == "__main__":
    raise SystemExit(main())
