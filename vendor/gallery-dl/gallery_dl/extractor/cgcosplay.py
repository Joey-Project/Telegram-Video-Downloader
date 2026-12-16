# -*- coding: utf-8 -*-

# This program is free software; you can redistribute it and/or modify
# it under the terms of the GNU General Public License version 2 as
# published by the Free Software Foundation.

"""Extractors for https://cgcosplay.org/"""

from .common import Extractor, Message
from .. import text

BASE_PATTERN = r"(?:https?://)?(?:www\.)?cgcosplay\.org"


class CgcosplayExtractor(Extractor):
    """Base class for cgcosplay extractors"""
    category = "cgcosplay"
    root = "https://cgcosplay.org"
    directory_fmt = ("{category}", "{post_id} {title}")
    filename_fmt = "{num:>03} {filename[:180]}.{extension}"
    archive_fmt = "{post_id}_{num}"
    request_interval = (0.5, 1.5)


class CgcosplayPostExtractor(CgcosplayExtractor):
    """Extractor for individual cgcosplay posts"""
    subcategory = "post"
    pattern = BASE_PATTERN + r"/(\d+)"
    example = "https://cgcosplay.org/12345/"

    def items(self):
        post_id = self.groups[0]
        url = f"{self.root}/{post_id}/"
        page = self.request(url, notfound=self.subcategory).text

        extr = text.extract_from(page)
        descr = extr('name="description" content="', '"')
        title = (extr("<h2", "<") or
                 extr("<title", "<").replace(" – CG Cosplay", ""))
        categories = text.extract_iter(
            extr('itemprop="about"', "</li>"),
            'href="https://cgcosplay.org/category/', "/")
        date = extr('<time>', '<')
        tags = text.extract_iter(
            extr('itemprop="about"', "</li>"),
            'href="https://cgcosplay.org/tag/', "/")
        date = f"{date} {extr('<time>', '<')}"

        data = {
            "post_id": text.parse_int(post_id),
            "title"  : text.unescape(title[title.find(">")+1:].strip()),
            "date"   : self.parse_datetime(date, "%B %d, %Y %I:%M %p"),
            "tags"   : [text.unquote(t) for t in tags],
            "categories" : [text.unquote(c) for c in categories],
            "description": text.unescape(descr),
        }

        seen = set()
        files = []
        videos = self.config("videos", True)
        pattern = text.re(
            r"(?s)<(?:"
            r"figure class='gallery-item(.+?)</figure>|"
            r"iframe([^>]+))")
        for figure, iframe in pattern.findall(page):
            if figure:
                # images from the elementor image-gallery widgets
                url = text.extr(figure, 'src="', '"')
                if url and "wp-content/uploads/" in url and url not in seen:
                    seen.add(url)
                    files.append({
                        "url": url,
                        "width": text.parse_int(text.extr(
                            figure, 'width="', '"')),
                        "height": text.parse_int(text.extr(
                            figure, 'height="', '"')),
                    })
            elif videos:
                # iframe video embed
                url = text.extr(iframe, 'src="', '"')
                if url and url not in seen:
                    seen.add(url)
                    headers = {"Referer": self.root + "/"}
                    page = self.request(
                        text.unescape(url), headers=headers).text
                    if m3u8 := text.extr(page, "var urlPlaylistUrl = '", "'"):
                        files.append({
                            "url": "ytdl:" + m3u8,
                            "_ytdl_manifest": "hls",
                            "_ytdl_manifest_headers": headers,
                            "_ytdl_extra": {"http_headers": headers},
                        })
        data["count"] = len(files)

        yield Message.Directory, "", data
        for data["num"], file in enumerate(files, 1):
            url = file["url"]
            file.update(data)
            yield Message.Url, url, text.nameext_from_url(url, file)
