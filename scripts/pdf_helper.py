from __future__ import annotations

import argparse
import asyncio
import errno
import fcntl
import html as html_lib
import os
import re
import stat
import sys
import urllib.request
from contextlib import suppress
from dataclasses import dataclass
from datetime import datetime
from html.parser import HTMLParser
from pathlib import Path
from urllib.parse import urlparse

DESKTOP_CHROME_USER_AGENT = (
    "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) "
    "AppleWebKit/537.36 (KHTML, like Gecko) "
    "Chrome/125.0.0.0 Safari/537.36"
)

LAZY_IMAGE_SOURCE_ATTRIBUTES = (
    "data-src",
    "data-original",
    "data-lazy-src",
    "data-backsrc",
    "data-origin-src",
    "data-croporisrc",
)
PLACEHOLDER_IMAGE_SOURCE_TOKENS = (
    "placeholder",
    "transparent",
    "spacer",
    "blank",
    "loading",
    "pixel",
)
ZHIHU_HOSTS = frozenset({"zhihu.com", "www.zhihu.com", "zhuanlan.zhihu.com"})
ZHIHU_PROFILE_RELATIVE_PATH = Path(".config/telegram-video-downloader/zhihu-chrome")
ZHIHU_PROFILE_LOCK_NAME = ".telegram-login.lock"
ZHIHU_PRINT_CSS = """
@media print {
  .AppHeader,
  .ColumnPageHeader {
    display: none !important;
  }

  html,
  body {
    background: #fff !important;
  }
}
"""


class ZhihuPdfError(RuntimeError):
    """A fixed, non-sensitive error suitable for the PDF helper CLI."""


def _zhihu_url_parts(url: str):
    try:
        parsed = urlparse(url)
        hostname = parsed.hostname
        port = parsed.port
    except ValueError:
        return None

    if (
        parsed.scheme.lower() != "https"
        or hostname is None
        or hostname.lower() not in ZHIHU_HOSTS
        or parsed.username is not None
        or parsed.password is not None
        or "@" in parsed.netloc
        or parsed.netloc.endswith(":")
        or port not in (None, 443)
    ):
        return None

    return parsed


def is_zhihu_site_url(url: str) -> bool:
    return _zhihu_url_parts(url) is not None


def _is_positive_decimal(value: str) -> bool:
    return bool(value) and value.isascii() and value.isdecimal() and any(
        digit != "0" for digit in value
    )


def _zhihu_route_identity(url: str) -> tuple[str, ...] | None:
    parsed = _zhihu_url_parts(url)
    if parsed is None:
        return None

    post_match = re.fullmatch(r"/p/([0-9]+)/?", parsed.path)
    if post_match and _is_positive_decimal(post_match.group(1)):
        return ("post", post_match.group(1).lstrip("0"))

    question_match = re.fullmatch(
        r"/question/([0-9]+)(?:/answer/([0-9]+))?/?", parsed.path
    )
    if not question_match:
        return None

    question_id, answer_id = question_match.groups()
    if not _is_positive_decimal(question_id):
        return None
    if answer_id is not None and not _is_positive_decimal(answer_id):
        return None
    return (
        "question",
        question_id.lstrip("0"),
        answer_id.lstrip("0") if answer_id is not None else "",
    )


def is_zhihu_article_url(url: str) -> bool:
    return _zhihu_route_identity(url) is not None


def _private_directory_info(path: Path) -> os.stat_result | None:
    try:
        info = path.lstat()
    except FileNotFoundError:
        return None
    except OSError:
        raise ZhihuPdfError("Zhihu browser profile is unavailable; PDF was not created") from None

    if (
        not stat.S_ISDIR(info.st_mode)
        or stat.S_IMODE(info.st_mode) != 0o700
        or info.st_uid != os.getuid()
    ):
        raise ZhihuPdfError("Zhihu browser profile is unavailable; PDF was not created")
    return info


def safe_zhihu_profile(profile: Path | None = None) -> Path | None:
    use_default_profile = profile is None
    profile = profile or (Path.home() / ZHIHU_PROFILE_RELATIVE_PATH)
    parent_info = _private_directory_info(profile.parent)
    if parent_info is None:
        return None
    if use_default_profile:
        try:
            canonical_parent = profile.parent.resolve(strict=True)
        except (OSError, RuntimeError):
            raise ZhihuPdfError(
                "Zhihu browser profile is unavailable; PDF was not created"
            ) from None
        if canonical_parent != profile.parent.absolute():
            raise ZhihuPdfError("Zhihu browser profile is unavailable; PDF was not created")

    profile_info = _private_directory_info(profile)
    if profile_info is None:
        return None
    if use_default_profile:
        try:
            canonical_profile = profile.resolve(strict=True)
        except (OSError, RuntimeError):
            raise ZhihuPdfError(
                "Zhihu browser profile is unavailable; PDF was not created"
            ) from None
        if canonical_profile != profile.absolute():
            raise ZhihuPdfError("Zhihu browser profile is unavailable; PDF was not created")

    default_info = _private_directory_info(profile / "Default")
    if default_info is None:
        # Do not let Chrome create a missing profile directory as a side effect.
        return None
    return profile


class ZhihuProfileLock:
    def __init__(self, lock_fd: int, directory_fd: int) -> None:
        self._lock_fd = lock_fd
        self._directory_fd = directory_fd

    def close(self) -> None:
        if self._lock_fd < 0:
            return
        with suppress(OSError):
            fcntl.flock(self._lock_fd, fcntl.LOCK_UN)
        with suppress(OSError):
            os.close(self._lock_fd)
        self._lock_fd = -1
        with suppress(OSError):
            os.close(self._directory_fd)
        self._directory_fd = -1


def acquire_zhihu_profile_lock(profile: Path) -> ZhihuProfileLock:
    safe_profile = safe_zhihu_profile(profile)
    if safe_profile is None:
        raise ZhihuPdfError("Zhihu browser profile is unavailable; PDF was not created")

    expected = safe_profile.lstat()
    directory_flags = os.O_RDONLY | getattr(os, "O_DIRECTORY", 0) | os.O_NOFOLLOW
    try:
        directory_fd = os.open(safe_profile, directory_flags)
    except OSError:
        raise ZhihuPdfError("Zhihu browser profile is unavailable; PDF was not created") from None

    lock_fd = -1
    try:
        opened = os.fstat(directory_fd)
        if (
            not stat.S_ISDIR(opened.st_mode)
            or opened.st_dev != expected.st_dev
            or opened.st_ino != expected.st_ino
            or opened.st_uid != os.getuid()
            or stat.S_IMODE(opened.st_mode) != 0o700
        ):
            raise ZhihuPdfError("Zhihu browser profile is unavailable; PDF was not created")

        lock_flags = os.O_RDWR | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW
        created = False
        try:
            lock_fd = os.open(
                ZHIHU_PROFILE_LOCK_NAME,
                lock_flags,
                0o600,
                dir_fd=directory_fd,
            )
            created = True
        except FileExistsError:
            lock_fd = os.open(
                ZHIHU_PROFILE_LOCK_NAME,
                os.O_RDWR | os.O_NONBLOCK | os.O_NOFOLLOW,
                dir_fd=directory_fd,
            )

        if created:
            os.fchmod(lock_fd, 0o600)
        lock_info = os.fstat(lock_fd)
        if (
            not stat.S_ISREG(lock_info.st_mode)
            or stat.S_IMODE(lock_info.st_mode) != 0o600
            or lock_info.st_uid != os.getuid()
            or lock_info.st_nlink != 1
        ):
            raise ZhihuPdfError("Zhihu browser profile is unavailable; PDF was not created")

        try:
            fcntl.flock(lock_fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except OSError as exc:
            if exc.errno in (errno.EACCES, errno.EAGAIN):
                raise ZhihuPdfError(
                    "Zhihu browser profile is in use; PDF was not created"
                ) from None
            raise

        return ZhihuProfileLock(lock_fd, directory_fd)
    except ZhihuPdfError:
        if lock_fd >= 0:
            with suppress(OSError):
                os.close(lock_fd)
        with suppress(OSError):
            os.close(directory_fd)
        raise
    except OSError:
        if lock_fd >= 0:
            with suppress(OSError):
                os.close(lock_fd)
        with suppress(OSError):
            os.close(directory_fd)
        raise ZhihuPdfError("Zhihu browser profile is unavailable; PDF was not created") from None


def safe_stem(title: str, url: str, max_length: int = 96) -> str:
    source = title.strip() or urlparse(url).netloc or "page"
    cleaned = re.sub(r"[^\w .-]+", "-", source, flags=re.UNICODE)
    cleaned = re.sub(r"\s+", " ", cleaned).strip(" .-_")
    cleaned = cleaned[:max_length].strip(" .-_")
    return cleaned or "page"


def is_wechat_article_url(url: str) -> bool:
    return urlparse(url).netloc.lower() == "mp.weixin.qq.com"


def is_bilibili_opus_url(url: str) -> bool:
    parsed = urlparse(url)
    host = parsed.netloc.lower()
    if host != "bilibili.com" and not host.endswith(".bilibili.com"):
        return False

    segments = [segment for segment in parsed.path.split("/") if segment]
    return len(segments) >= 2 and segments[0] == "opus" and segments[1].isdigit()


def should_render_snapshot(url: str) -> bool:
    return is_wechat_article_url(url) or is_bilibili_opus_url(url)


def ensure_base_tag(html: str, url: str) -> str:
    parsed = urlparse(url)
    if not parsed.scheme or not parsed.netloc:
        return html

    base_tag = f'<base href="{parsed.scheme}://{parsed.netloc}/">'
    if re.search(r"<base\b", html, flags=re.IGNORECASE):
        return html

    head_match = re.search(r"<head\b[^>]*>", html, flags=re.IGNORECASE)
    if head_match:
        insert_at = head_match.end()
        return f"{html[:insert_at]}{base_tag}{html[insert_at:]}"

    return f"{base_tag}{html}"


def inject_head_style(html: str, css: str) -> str:
    if not css.strip():
        return html

    style_tag = f"<style>{css}</style>"
    head_end = re.search(r"</head\s*>", html, flags=re.IGNORECASE)
    if head_end:
        insert_at = head_end.start()
        return f"{html[:insert_at]}{style_tag}{html[insert_at:]}"

    head_start = re.search(r"<head\b[^>]*>", html, flags=re.IGNORECASE)
    if head_start:
        insert_at = head_start.end()
        return f"{html[:insert_at]}{style_tag}{html[insert_at:]}"

    return f"{style_tag}{html}"


def archive_print_css(url: str) -> str:
    if is_wechat_article_url(url):
        # WeChat reveals the article body with scripts that the snapshot strips.
        return """
@media print {
  #js_content {
    visibility: visible !important;
    opacity: 1 !important;
  }
}
"""

    if not is_bilibili_opus_url(url):
        return ""

    return """
@media screen, print {
  html,
  body {
    background: #fff !important;
  }

  body {
    margin: 0 !important;
  }

  #bili-header-container,
  .bg,
  .bgc,
  .opus-toc,
  .opus-more,
  .opus-module-bottom__feedback,
  .opus-module-bottom__share,
  .opus-module-author__more {
    display: none !important;
  }

  #app,
  .opus-detail,
  .bili-opus-view-wrap {
    width: 100% !important;
    max-width: none !important;
    margin: 0 !important;
    background: #fff !important;
    box-shadow: none !important;
  }

  .bili-opus-view {
    max-width: 820px !important;
    margin: 0 auto !important;
    padding: 0 !important;
    background: #fff !important;
  }

  .opus-module-title__text {
    color: #18191c !important;
    font-size: 28px !important;
    line-height: 1.35 !important;
  }

  .opus-module-content {
    color: #18191c !important;
    font-size: 16px !important;
    line-height: 1.75 !important;
  }

  .opus-para-pic,
  .bili-dyn-pic,
  .opus-pic-view {
    break-inside: avoid !important;
    page-break-inside: avoid !important;
  }

  img,
  video {
    max-width: 100% !important;
    height: auto !important;
  }
}
"""


def prepare_snapshot_html(html: str, url: str) -> str:
    html = strip_scripts(html)
    html = ensure_base_tag(html, url)
    html = rewrite_lazy_image_sources(html)
    return inject_head_style(html, archive_print_css(url))


def strip_scripts(html: str) -> str:
    return re.sub(r"(?is)<script\b[^>]*>.*?</script>", "", html)


def clean_text(value: str) -> str:
    value = re.sub(r"(?is)<[^>]+>", "", value)
    value = html_lib.unescape(value)
    return re.sub(r"\s+", " ", value).strip()


def extract_title_from_html(html: str, url: str) -> str:
    patterns = [
        r'(?is)<h1\b[^>]*id=["\']activity-name["\'][^>]*>(.*?)</h1>',
        r'(?is)<h1\b[^>]*class=["\'][^"\']*\brich_media_title\b[^"\']*["\'][^>]*>(.*?)</h1>',
        r'(?is)<meta\b[^>]*(?:property|name)=["\'](?:og:title|twitter:title)["\'][^>]*content=["\']([^"\']+)["\']',
        r"(?is)<title\b[^>]*>(.*?)</title>",
    ]

    for pattern in patterns:
        match = re.search(pattern, html)
        if match:
            title = clean_text(match.group(1))
            if title:
                return title

    return urlparse(url).netloc or "page"


def fetch_page_html(url: str) -> str:
    request = urllib.request.Request(
        url,
        headers={
            "User-Agent": DESKTOP_CHROME_USER_AGENT,
            "Accept": "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
            "Accept-Language": "zh-CN,zh;q=0.9,en;q=0.8,ja;q=0.7",
        },
    )
    with urllib.request.urlopen(request, timeout=60) as response:
        charset = response.headers.get_content_charset() or "utf-8"
        return response.read().decode(charset, errors="replace")


def is_placeholder_image_source(src: str | None) -> bool:
    if not src:
        return True

    normalized = src.strip().lower()
    return (
        not normalized
        or normalized in {"#", "about:blank"}
        or normalized.startswith("data:")
        or any(token in normalized for token in PLACEHOLDER_IMAGE_SOURCE_TOKENS)
    )


def rewrite_image_attrs(attrs: list[tuple[str, str | None]]) -> list[tuple[str, str | None]]:
    lower_values = {name.lower(): value for name, value in attrs}
    lazy_src = next(
        (lower_values[attr] for attr in LAZY_IMAGE_SOURCE_ATTRIBUTES if lower_values.get(attr)),
        None,
    )
    lazy_srcset = lower_values.get("data-srcset")
    current_src = lower_values.get("src")
    current_srcset = lower_values.get("srcset")

    rewritten = []
    saw_src = False
    saw_srcset = False
    saw_loading = False
    for name, value in attrs:
        lower_name = name.lower()
        if lower_name == "src":
            saw_src = True
            if lazy_src and is_placeholder_image_source(value):
                value = lazy_src
        elif lower_name == "srcset":
            saw_srcset = True
            if lazy_srcset and not current_srcset:
                value = lazy_srcset
        elif lower_name == "loading":
            saw_loading = True
            value = "eager"

        rewritten.append((name, value))

    if lazy_src and not saw_src and is_placeholder_image_source(current_src):
        rewritten.append(("src", lazy_src))
    if lazy_srcset and not saw_srcset:
        rewritten.append(("srcset", lazy_srcset))
    if not saw_loading:
        rewritten.append(("loading", "eager"))

    return rewritten


def render_html_start_tag(tag: str, attrs: list[tuple[str, str | None]], self_closing: bool) -> str:
    rendered_attrs = []
    for name, value in attrs:
        if value is None:
            rendered_attrs.append(name)
        else:
            rendered_attrs.append(f'{name}="{html_lib.escape(value, quote=True)}"')

    attr_text = "" if not rendered_attrs else " " + " ".join(rendered_attrs)
    suffix = " /" if self_closing else ""
    return f"<{tag}{attr_text}{suffix}>"


class LazyImageHtmlRewriter(HTMLParser):
    def __init__(self) -> None:
        super().__init__(convert_charrefs=False)
        self.parts: list[str] = []

    def handle_starttag(self, tag: str, attrs: list[tuple[str, str | None]]) -> None:
        if tag.lower() == "img":
            attrs = rewrite_image_attrs(attrs)
        self.parts.append(render_html_start_tag(tag, attrs, self_closing=False))

    def handle_startendtag(self, tag: str, attrs: list[tuple[str, str | None]]) -> None:
        if tag.lower() == "img":
            attrs = rewrite_image_attrs(attrs)
        self.parts.append(render_html_start_tag(tag, attrs, self_closing=True))

    def handle_endtag(self, tag: str) -> None:
        self.parts.append(f"</{tag}>")

    def handle_data(self, data: str) -> None:
        self.parts.append(data)

    def handle_entityref(self, name: str) -> None:
        self.parts.append(f"&{name};")

    def handle_charref(self, name: str) -> None:
        self.parts.append(f"&#{name};")

    def handle_comment(self, data: str) -> None:
        self.parts.append(f"<!--{data}-->")

    def handle_decl(self, decl: str) -> None:
        self.parts.append(f"<!{decl}>")

    def handle_pi(self, data: str) -> None:
        self.parts.append(f"<?{data}>")

    def rewritten_html(self) -> str:
        return "".join(self.parts)


def rewrite_lazy_image_sources(html: str) -> str:
    rewriter = LazyImageHtmlRewriter()
    rewriter.feed(html)
    rewriter.close()
    return rewriter.rewritten_html()


@dataclass(frozen=True)
class ReservedPdfPath:
    path: Path
    lock_path: Path

    def release(self) -> None:
        self.lock_path.unlink(missing_ok=True)


def reserve_unique_pdf_path(
    output_dir: Path, title: str, url: str, now: datetime | None = None
) -> ReservedPdfPath:
    timestamp = (now or datetime.now()).strftime("%Y%m%d-%H%M%S")
    stem = safe_stem(title, url)
    name_limit = os.pathconf(output_dir, "PC_NAME_MAX")
    if name_limit > 0:
        stem_bytes = name_limit - len(f"{timestamp}--999.pdf.lock")
        if stem_bytes < 1:
            raise OSError(errno.ENAMETOOLONG, "PDF output directory has a short name limit")
        stem = (
            stem.encode("utf-8")[:stem_bytes].decode("utf-8", "ignore").rstrip(" .-_")
            or "page"[:stem_bytes]
        )

    for index in range(1, 1000):
        suffix = "" if index == 1 else f"-{index}"
        candidate = output_dir / f"{timestamp}-{stem}{suffix}.pdf"
        lock_path = candidate.with_suffix(f"{candidate.suffix}.lock")
        if candidate.exists():
            continue

        try:
            with lock_path.open("x"):
                pass
        except FileExistsError:
            continue

        if candidate.exists():
            lock_path.unlink(missing_ok=True)
            continue

        return ReservedPdfPath(path=candidate, lock_path=lock_path)

    raise RuntimeError("could not allocate unique PDF path")


async def scroll_until_stable(page, max_rounds: int = 80, stable_rounds: int = 3) -> None:
    stable_count = 0
    previous_height = -1

    for _ in range(max_rounds):
        height = await page.evaluate(
            "() => Math.max(document.body.scrollHeight, document.documentElement.scrollHeight)"
        )
        viewport_height = await page.evaluate("() => window.innerHeight")
        await page.evaluate(
            "(amount) => window.scrollBy(0, amount)", max(200, viewport_height - 100)
        )
        await page.wait_for_timeout(500)

        new_height = await page.evaluate(
            "() => Math.max(document.body.scrollHeight, document.documentElement.scrollHeight)"
        )
        at_bottom = await page.evaluate(
            "() => window.scrollY + window.innerHeight >= "
            "Math.max(document.body.scrollHeight, document.documentElement.scrollHeight) - 4"
        )

        if at_bottom and new_height == previous_height:
            stable_count += 1
        else:
            stable_count = 0

        if stable_count >= stable_rounds:
            break

        previous_height = new_height if new_height != height else height

    await page.evaluate("() => window.scrollTo(0, 0)")
    await page.wait_for_timeout(500)


ZHIHU_DOCUMENT_INFO_SCRIPT = r"""
([kind, questionId, answerId]) => {
  const isVisible = (element) => {
    const style = window.getComputedStyle(element);
    const rect = element.getBoundingClientRect();
    return style.display !== 'none' && style.visibility !== 'hidden' &&
      Number(style.opacity) !== 0 && rect.width > 0 && rect.height > 0;
  };
  const visibleText = (selectors) => {
    for (const selector of selectors) {
      for (const element of document.querySelectorAll(selector)) {
        if (!isVisible(element)) continue;
        const text = (element.innerText || element.textContent || '')
          .replace(/\s+/g, ' ').trim();
        if (text) return text;
      }
    }
    return '';
  };
  const titleSelectors = kind === 'post'
    ? ['.Post-Title', '.PostHeader-title', '.Post-Main h1']
    : ['.QuestionHeader-title'];
  const bodySelectors = kind === 'post'
    ? ['.Post-RichText', '.Post-Main .RichText']
    : ['.QuestionRichText', '.AnswerItem .RichContent-inner'];
  const title = visibleText(titleSelectors);
  const body = kind === 'answer' ? '' : visibleText(bodySelectors);
  const normalizeId = (value) => {
    const text = String(value ?? '');
    if (!/^[0-9]+$/.test(text)) return '';
    return text.replace(/^0+/, '');
  };
  const answerItems = [];

  if (kind === 'answer') {
    const expectedQuestionId = normalizeId(questionId);
    const hosts = new Set(['zhihu.com', 'www.zhihu.com', 'zhuanlan.zhihu.com']);
    for (const item of document.querySelectorAll('.AnswerItem')) {
      if (!isVisible(item)) continue;

      const candidateIds = new Set();
      const addId = (value) => {
        const normalized = normalizeId(value);
        if (normalized) candidateIds.add(normalized);
      };
      const detailId = item.getAttribute('data-za-detail-view-id') || '';
      addId(detailId);
      for (const match of detailId.matchAll(/(?:answer(?:item)?|item)[_:-]?([0-9]+)/ig)) {
        addId(match[1]);
      }

      const schemaText = item.getAttribute('data-zop') || '';
      try {
        const schema = JSON.parse(schemaText);
        if (schema && typeof schema === 'object' && !Array.isArray(schema)) {
          for (const [key, child] of Object.entries(schema)) {
            if (/^(?:answer_?id|item_?id)$/i.test(key)) {
              if (typeof child === 'string' || Number.isSafeInteger(child)) addId(child);
            }
          }
        }
        const schemaId = /"(?:answer_?id|item_?id)"\s*:\s*(?:"([0-9]+)"|([0-9]+))/ig;
        for (const match of schemaText.matchAll(schemaId)) {
          let depth = 0;
          let inString = false;
          let escaped = false;
          for (let index = 0; index < match.index; index += 1) {
            const character = schemaText[index];
            if (inString) {
              if (escaped) escaped = false;
              else if (character === '\\') escaped = true;
              else if (character === '"') inString = false;
            } else if (character === '"') inString = true;
            else if (character === '{' || character === '[') depth += 1;
            else if (character === '}' || character === ']') depth -= 1;
          }
          if (depth === 1) addId(match[1] || match[2]);
        }
      } catch (_) {
        // Ignore malformed page metadata; scoped permalink evidence may still identify it.
      }

      const addPermalink = (value) => {
        if (!value) return;
        try {
          const link = new URL(value, window.location.href);
          if (link.protocol !== 'https:' || !hosts.has(link.hostname.toLowerCase())) return;
          const match = link.pathname.match(/^\/question\/([0-9]+)\/answer\/([0-9]+)\/?$/);
          if (match && normalizeId(match[1]) === expectedQuestionId) addId(match[2]);
        } catch (_) {
          // Ignore malformed candidate URLs.
        }
      };
      for (const node of item.querySelectorAll(
        'meta[itemprop="url"][content], a[itemprop="url"][href], .ContentItem-time a[href]'
      )) {
        if (node.closest('.AnswerItem') !== item ||
            node.closest('.RichContent-inner, .RichText')) continue;
        addPermalink(node.getAttribute('content') || node.getAttribute('href'));
      }

      let answerBodyLength = 0;
      for (const bodyElement of item.querySelectorAll('.RichContent-inner')) {
        if (bodyElement.closest('.AnswerItem') !== item || !isVisible(bodyElement)) continue;
        let bodyText = bodyElement.innerText || '';
        if (bodyElement.querySelector('.AnswerItem')) {
          const ownText = [];
          const walker = document.createTreeWalker(bodyElement, NodeFilter.SHOW_TEXT);
          for (let node = walker.nextNode(); node; node = walker.nextNode()) {
            const parent = node.parentElement;
            if (parent.closest('.AnswerItem') === item && isVisible(parent)) {
              ownText.push(node.nodeValue);
            }
          }
          bodyText = ownText.join('');
        }
        answerBodyLength = Math.max(answerBodyLength, bodyText.trim().length);
      }
      if (!candidateIds.has(normalizeId(answerId))) continue;
      answerItems.push({
        candidateIds: Array.from(candidateIds),
        bodyLength: answerBodyLength,
      });
    }
  }

  return { title, bodyLength: body.length, answerItems };
}
"""

ZHIHU_PREPARE_PRINT_SCRIPT = """
(title) => {
  document.title = title;
  let style = document.getElementById('telegram-pdf-zhihu-print-style');
  if (!style) {
    style = document.createElement('style');
    style.id = 'telegram-pdf-zhihu-print-style';
    document.head.appendChild(style);
  }
  style.textContent = `%s`;
}
""" % ZHIHU_PRINT_CSS


async def validate_zhihu_page(page, response, source_url: str) -> str:
    status = getattr(response, "status", None)
    if not isinstance(status, int) or not 200 <= status < 300:
        if status == 401:
            raise ZhihuPdfError("Zhihu login is required (401); PDF was not created")
        if status == 403:
            raise ZhihuPdfError("Zhihu access is restricted (403); PDF was not created")
        if status == 429:
            raise ZhihuPdfError("Zhihu rate limited the request (429); PDF was not created")
        if status == 404:
            raise ZhihuPdfError("Zhihu article was unavailable (404); PDF was not created")
        raise ZhihuPdfError("Zhihu returned an error; PDF was not created")

    final_url = getattr(page, "url", "")
    if not is_zhihu_site_url(final_url):
        raise ZhihuPdfError("Zhihu redirected outside the supported site; PDF was not created")
    requested_identity = _zhihu_route_identity(source_url)
    final_identity = _zhihu_route_identity(final_url)
    if final_identity is None:
        final_path = urlparse(final_url).path.lower()
        if re.fullmatch(r"/(?:signin|sign-in|login)/?", final_path):
            raise ZhihuPdfError("Zhihu login is required; PDF was not created")
        raise ZhihuPdfError("Zhihu verification or content was unavailable; PDF was not created")
    if final_identity != requested_identity:
        raise ZhihuPdfError("Zhihu redirected to a different article; PDF was not created")

    if final_identity[0] == "post":
        kind, question_id, answer_id = "post", "", ""
    else:
        question_id, answer_id = final_identity[1:]
        kind = "answer" if answer_id else "question"

    info = await page.evaluate(
        ZHIHU_DOCUMENT_INFO_SCRIPT, [kind, question_id, answer_id]
    )
    title = re.sub(r"\s+", " ", str(info.get("title", ""))).strip()
    if kind == "answer":
        body_length = matching_zhihu_answer_body_length(info, answer_id)
    else:
        try:
            body_length = int(info.get("bodyLength", 0))
        except (TypeError, ValueError):
            body_length = 0
    if not title or body_length <= 0:
        raise ZhihuPdfError("Zhihu article content was unavailable; PDF was not created")
    return title


def matching_zhihu_answer_body_length(info: dict, answer_id: str) -> int:
    expected_answer_id = answer_id.lstrip("0")
    answer_items = info.get("answerItems", [])
    if not isinstance(answer_items, list):
        return 0

    matching_lengths = []
    for item in answer_items:
        if not isinstance(item, dict):
            continue
        candidate_ids = item.get("candidateIds", [])
        if not isinstance(candidate_ids, list):
            continue
        if not any(
            isinstance(candidate, str) and candidate.lstrip("0") == expected_answer_id
            for candidate in candidate_ids
        ):
            continue
        try:
            matching_lengths.append(max(0, int(item.get("bodyLength", 0))))
        except (TypeError, ValueError):
            continue
    return max(matching_lengths, default=0)


async def capture_zhihu_page_pdf(page, response, output_dir: Path, source_url: str) -> Path:
    title = await validate_zhihu_page(page, response, source_url)
    await scroll_until_stable(page)
    await wait_for_images(page)
    await scroll_until_stable(page, max_rounds=20, stable_rounds=2)

    # Recheck after lazy loading in case the page navigated away during capture.
    title = await validate_zhihu_page(page, response, source_url)
    await page.evaluate(ZHIHU_PREPARE_PRINT_SCRIPT, title)
    return await print_page_pdf(page, output_dir, title, source_url)


async def print_page_pdf(page, output_dir: Path, title: str, url: str) -> Path:
    reservation = reserve_unique_pdf_path(output_dir, title, url)
    try:
        await page.pdf(
            path=str(reservation.path),
            format="A4",
            print_background=True,
            margin={"top": "12mm", "right": "12mm", "bottom": "12mm", "left": "12mm"},
            prefer_css_page_size=True,
        )
        return reservation.path
    except Exception:
        reservation.path.unlink(missing_ok=True)
        raise
    finally:
        reservation.release()


async def prepare_snapshot_dom(page) -> str:
    await page.evaluate(
        """
        () => {
          const imageAttrs = [
            'data-src',
            'data-original',
            'data-lazy-src',
            'data-backsrc',
            'data-origin-src',
            'data-croporisrc',
          ];

          for (const img of document.querySelectorAll('img')) {
            const src = imageAttrs.map((attr) => img.getAttribute(attr)).find(Boolean);
            const currentSrc = (img.getAttribute('src') || '').trim().toLowerCase();
            const isPlaceholder = !currentSrc ||
              currentSrc === '#' ||
              currentSrc === 'about:blank' ||
              currentSrc.startsWith('data:') ||
              ['placeholder', 'transparent', 'spacer', 'blank', 'loading', 'pixel']
                .some((token) => currentSrc.includes(token));

            if (src && isPlaceholder) {
              img.setAttribute('src', src);
            }

            const srcset = img.getAttribute('data-srcset');
            if (srcset && !img.getAttribute('srcset')) {
              img.setAttribute('srcset', srcset);
            }

            img.setAttribute('loading', 'eager');
            img.style.visibility = 'visible';
            img.style.opacity = '1';
          }

          if (document.documentElement) {
            document.documentElement.style.visibility = 'visible';
          }
          if (document.body) {
            document.body.style.display = 'block';
            document.body.style.visibility = 'visible';
            document.body.style.opacity = '1';
          }

          for (const source of document.querySelectorAll('source')) {
            const srcset = source.getAttribute('data-srcset');
            if (srcset && !source.getAttribute('srcset')) {
              source.setAttribute('srcset', srcset);
            }
          }

          for (const script of document.querySelectorAll('script')) {
            script.remove();
          }
        }
        """
    )
    return await page.content()


async def wait_for_images(page, timeout_ms: int = 15_000) -> None:
    await page.evaluate(
        """
        async (timeoutMs) => {
          const waitForImage = (img) => new Promise((resolve) => {
            if (img.complete) {
              resolve();
              return;
            }

            const timer = setTimeout(resolve, timeoutMs);
            img.onload = img.onerror = () => {
              clearTimeout(timer);
              resolve();
            };
          });

          await Promise.all(Array.from(document.images).map(waitForImage));
        }
        """,
        timeout_ms,
    )


async def render_snapshot_pdf(browser, url: str, output_dir: Path) -> Path:
    from playwright.async_api import Error as PlaywrightError

    html = fetch_page_html(url)
    title = extract_title_from_html(html, url)
    html = prepare_snapshot_html(html, url)

    snapshot_context = await browser.new_context(
        user_agent=DESKTOP_CHROME_USER_AGENT,
        extra_http_headers={"Referer": url},
        viewport={"width": 1440, "height": 1000},
    )
    try:
        snapshot_page = await snapshot_context.new_page()
        await snapshot_page.set_content(html, wait_until="domcontentloaded", timeout=60_000)
        await prepare_snapshot_dom(snapshot_page)
        await wait_for_images(snapshot_page)
        await scroll_until_stable(snapshot_page, max_rounds=12, stable_rounds=2)
        return await print_page_pdf(snapshot_page, output_dir, title, url)
    finally:
        with suppress(PlaywrightError):
            await snapshot_context.close()


async def render_zhihu_page(page, url: str, output_dir: Path, timeout_error_type) -> Path:
    try:
        response = await page.goto(url, wait_until="domcontentloaded", timeout=60_000)
        with suppress(timeout_error_type):
            await page.wait_for_load_state("networkidle", timeout=15_000)
        return await capture_zhihu_page_pdf(page, response, output_dir, url)
    except ZhihuPdfError:
        raise
    except Exception:
        raise ZhihuPdfError("Zhihu page could not be rendered; PDF was not created") from None


async def render_pdf(
    url: str,
    output_dir: Path,
    chrome: Path,
    *,
    use_zhihu_profile: bool = False,
) -> Path:
    from playwright.async_api import Error as PlaywrightError
    from playwright.async_api import TimeoutError as PlaywrightTimeoutError
    from playwright.async_api import async_playwright

    output_dir.mkdir(parents=True, exist_ok=True)

    if is_zhihu_article_url(url):
        async with async_playwright() as playwright:
            profile = safe_zhihu_profile() if use_zhihu_profile else None
            if profile is None:
                try:
                    browser = await playwright.chromium.launch(
                        executable_path=str(chrome),
                        headless=True,
                        args=["--disable-gpu"],
                    )
                except Exception:
                    raise ZhihuPdfError(
                        "Zhihu page could not be rendered; PDF was not created"
                    ) from None
                try:
                    page = await browser.new_page(viewport={"width": 1440, "height": 1000})
                    return await render_zhihu_page(
                        page, url, output_dir, PlaywrightTimeoutError
                    )
                finally:
                    with suppress(PlaywrightError):
                        await browser.close()

            profile_lock = acquire_zhihu_profile_lock(profile)
            try:
                try:
                    context = await playwright.chromium.launch_persistent_context(
                        user_data_dir=str(profile),
                        executable_path=str(chrome),
                        headless=True,
                        args=["--disable-gpu"],
                        ignore_default_args=["--password-store=basic", "--use-mock-keychain"],
                        viewport={"width": 1440, "height": 1000},
                    )
                except Exception:
                    raise ZhihuPdfError(
                        "Zhihu browser profile could not be opened; PDF was not created"
                    ) from None
                try:
                    page = context.pages[0] if context.pages else await context.new_page()
                    return await render_zhihu_page(
                        page, url, output_dir, PlaywrightTimeoutError
                    )
                finally:
                    with suppress(PlaywrightError):
                        await context.close()
            finally:
                profile_lock.close()

    async def render_with_browser(executable_path: Path | None) -> Path:
        launch_options = {
            "headless": True,
            "args": ["--disable-gpu"],
        }
        if executable_path is not None:
            launch_options["executable_path"] = str(executable_path)

        browser = await playwright.chromium.launch(**launch_options)
        try:
            if should_render_snapshot(url):
                return await render_snapshot_pdf(browser, url, output_dir)

            page = await browser.new_page(viewport={"width": 1440, "height": 1000})
            await page.goto(url, wait_until="domcontentloaded", timeout=60_000)
            with suppress(PlaywrightTimeoutError):
                await page.wait_for_load_state("networkidle", timeout=20_000)

            await scroll_until_stable(page)
            with suppress(PlaywrightTimeoutError):
                await page.wait_for_load_state("networkidle", timeout=10_000)

            title = await page.title()
            return await print_page_pdf(page, output_dir, title, url)
        finally:
            with suppress(PlaywrightError):
                await browser.close()

    async with async_playwright() as playwright:
        try:
            return await render_with_browser(chrome)
        except PlaywrightError:
            if not should_render_snapshot(url):
                raise

            return await render_with_browser(None)


def parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(description="Render a lazy-loaded web page to PDF.")
    parser.add_argument("--url", required=True)
    parser.add_argument("--output-dir", required=True, type=Path)
    parser.add_argument("--chrome", required=True, type=Path)
    parser.add_argument("--use-zhihu-profile", action="store_true")
    return parser.parse_args()


async def async_main() -> int:
    args = parse_args()
    try:
        output_path = await render_pdf(
            args.url,
            args.output_dir,
            args.chrome,
            use_zhihu_profile=args.use_zhihu_profile,
        )
    except ZhihuPdfError as exc:
        print(str(exc), file=sys.stderr)
        return 1
    print(output_path)
    return 0


def main() -> int:
    return asyncio.run(async_main())


if __name__ == "__main__":
    raise SystemExit(main())
