# -*- coding: utf-8 -*-

# This program is free software; you can redistribute it and/or modify
# it under the terms of the GNU General Public License version 2 as
# published by the Free Software Foundation.

"""Extractors for https://www.porngifpic.com/"""

from .common import Extractor, Message
from .. import text

BASE_PATTERN = r"(?:https?://)?(?:www\.)?porngifpic\.com"
ID_PATTERN = r"(?:[^/?#]+-)?([0-9a-f]{24})"


class PorngifpicExtractor(Extractor):
    """Base class for porngifpic extractors"""
    category = "porngifpic"
    root = "https://www.porngifpic.com"
    root_api = root + "/api"
    directory_fmt = ("{category}",)
    filename_fmt = "{id}_{filename}.{extension}"
    archive_fmt = "{id}"

    def items(self):
        first = True

        for pin in self.pins():
            if first:
                first = False
                yield Message.Directory, "", {}

            url = pin["image"]
            data = self._pin_data(pin)
            yield Message.Url, url, text.nameext_from_url(url, data)

    def pins(self):
        raise NotImplementedError

    def _pagination(self, path, params=None, page_key="pg", callback=None):
        if params is None:
            params = {}
        url = self.root_api + path
        pnum = 1

        while True:
            params[page_key] = pnum
            data = self.request_json(url, params=params)

            pins = data.get("pins")
            if not pins:
                break
            if callback is not None:
                callback(data)
                callback = None
            yield from pins

            total_pages = data.get("totalPages")
            if total_pages is not None and pnum >= total_pages:
                return
            pnum += 1

    def _pin_data(self, pin):
        data = {
            "id"        : pin["_id"],
            "title"     : pin.get("title") or "",
            "tags"      : pin.get("tags") or (),
            "width"     : pin.get("width"),
            "height"    : pin.get("height"),
            "saves"     : pin.get("savesCount"),
            "media_type": pin.get("mediaType"),
        }

        if slug := pin.get("slug"):
            data["slug"] = slug

        if posted_by := pin.get("postedBy"):
            if posted_by.__class__ is dict:
                data["user"] = posted_by.get("username")
                data["user_id"] = posted_by.get("_id")
            else:
                data["user_id"] = posted_by

        if date := pin.get("createdAt"):
            data["date"] = self.parse_datetime_iso(date)

        return data


class PorngifpicPinExtractor(PorngifpicExtractor):
    """Extractor for individual pins on porngifpic.com"""
    subcategory = "pin"
    pattern = BASE_PATTERN + r"/pin/" + ID_PATTERN
    example = "https://www.porngifpic.com/pin/TITLE-0123456789abcdef01234567"

    def pins(self):
        pin_id = self.groups[0]
        return (self.request_json(
            f"{self.root_api}/pins/{pin_id}", notfound="pin"),)


class PorngifpicCategoryExtractor(PorngifpicExtractor):
    """Extractor for category listings on porngifpic.com"""
    subcategory = "category"
    directory_fmt = ("{category}", "{tag}")
    pattern = BASE_PATTERN + r"/category/([^/?#]+)"
    example = "https://www.porngifpic.com/category/CATEGORY"

    def pins(self):
        self.kwdict["tag"] = tag = text.unquote(self.groups[0])
        return self._pagination("/pins", {"tags": tag})


class PorngifpicSearchExtractor(PorngifpicExtractor):
    """Extractor for search results on porngifpic.com"""
    subcategory = "search"
    directory_fmt = ("{category}", "search", "{search}")
    pattern = BASE_PATTERN + r"/search/([^/?#]+)"
    example = "https://www.porngifpic.com/search/blonde"

    def pins(self):
        self.kwdict["search"] = term = text.unquote(self.groups[0])
        return self._pagination("/pins", {"search": term})


class PorngifpicUserExtractor(PorngifpicExtractor):
    """Extractor for user profiles on porngifpic.com"""
    subcategory = "user"
    directory_fmt = ("{category}", "{user}")
    pattern = BASE_PATTERN + r"/user-profile/([^/?#]+)"
    example = "https://www.porngifpic.com/user-profile/USER"

    def pins(self):
        self.kwdict["user_id"] = user_id = self.groups[0]
        user = self.request_json(
            f"{self.root_api}/users/{user_id}", notfound="user")
        self.kwdict["user"] = user.get("username") or user_id
        return self._pagination(f"/users/{user_id}/pins", page_key="page")


class PorngifpicBoardExtractor(PorngifpicExtractor):
    """Extractor for boards on porngifpic.com"""
    subcategory = "board"
    directory_fmt = ("{category}", "{board}")
    pattern = BASE_PATTERN + r"/board/" + ID_PATTERN
    example = "https://www.porngifpic.com/board/TITLE-0123456789abcdef01234567"

    def pins(self):
        return self._pagination(
            "/boards/" + self.groups[0], callback=self._extract_board)

    def _extract_board(self, data):
        board = data.get("board") or {}
        preview = data.get("boardPreview") or {}
        creator = board.get("creator") or {}
        kw = self.kwdict
        kw["board"] = preview.get("name") or self.groups[0]
        kw["board_id"] = self.groups[0]
        kw["board_creator"] = creator.get("username")
        kw["board_creator_id"] = creator.get("_id")
        kw["board_description"] = board.get("description")
