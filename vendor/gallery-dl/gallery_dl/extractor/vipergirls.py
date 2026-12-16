# -*- coding: utf-8 -*-

# Copyright 2023-2026 Mike Fährmann
#
# This program is free software; you can redistribute it and/or modify
# it under the terms of the GNU General Public License version 2 as
# published by the Free Software Foundation.

"""Extractors for https://vipergirls.to/"""

from .common import Extractor, Message
from .. import text, util

BASE_PATTERN = (r"(?:https?://)?(?:www\.)?(?:viper(?:"
                r"(?:girls)?\.to|bb\.rocks|kats\.eu|ohilia\.art|proxy\.org"
                r"|vault\.link)|planetviper\.club)")


class VipergirlsExtractor(Extractor):
    """Base class for vipergirls extractors"""
    category = "vipergirls"
    root = "https://vipergirls.to"
    request_interval = 0.5
    request_interval_min = 0.2
    cookies_domain = ".vipergirls.to"
    cookies_names = ("vg_userid", "vg_password")

    def initialize(self):
        if domain := self.config("domain"):
            pos = domain.find("://")
            if pos >= 0:
                self.root = domain.rstrip("/")
                self.cookies_domain = "." + domain[pos+1:].strip("/")
            else:
                domain = domain.strip("/")
                self.root = "https://" + domain
                self.cookies_domain = "." + domain
        else:
            self.root = "https://viper.click"
            self.cookies_domain = ".viper.click"
        Extractor.initialize(self)

    def items(self):
        self.login()
        root = self.posts()

        kw = self.kwdict
        kw["forum_title"] = root[1].attrib.get("title")
        kw["thread_title"] = root[2].attrib.get("title")
        kw["thread_id"] = self.thread_id

        if like := self.config("like"):
            user_hash = root[0].get("hash")
            if len(user_hash) < 16:
                self.log.warning("Login required to like posts")
                like = False

        posts = root.iter("post")
        if (order := self.config("order-posts")) and \
                order[0] not in ("d", "r"):
            if self.page:
                util.advance(posts, (text.parse_int(self.page[5:]) - 1) * 15)
        else:
            posts = list(posts)
            if self.page:
                offset = text.parse_int(self.page[5:]) * 15
                posts = posts[:offset]
            posts.reverse()

        for post in posts:
            images = list(post)

            data = post.attrib
            data["post_id"] = data.pop("id")
            data["post_num"] = data.pop("number")
            data["post_title"] = data.pop("title")
            data["count"] = len(images)
            del data["imagecount"]

            yield Message.Directory, "", data
            if images:
                for data["num"], image in enumerate(images, 1):
                    yield Message.Queue, image.attrib["main_url"], data
                if like:
                    self.like(post, user_hash)

    def request_api(self, params):
        # https://vipergirls.to/threads/16459526-Viper-Ripper-API
        root = self.request_xml(self.root + "/vr.php", params=params)

        if root[1].tag == "error":
            msg = root[1].attrib.get("details")
            if not msg:
                pass
            elif msg.startswith("hread too large", 1):
                return None
            elif msg.endswith("Access Denied!"):
                raise self.exc.AuthRequired(
                    ("username & password", "authenticated cookies"),
                    "thread", msg)
            raise self.exc.AbortExtraction(msg)

        return root

    def login(self):
        if self.cookies_check(self.cookies_names):
            return

        username, password = self._get_auth_info()
        if username:
            return self.cookies_update(self.cache(
                self._login_impl, username, password,
                _exp=90*86400, _mem=False))

    def _login_impl(self, username, password):
        self.log.info("Logging in as %s", username)

        root = self.root
        if root == "https://viper.click":
            root = VipergirlsExtractor.root

        url = root + "/login.php?do=login"
        data = {
            "vb_login_username": username,
            "vb_login_password": password,
            "do"               : "login",
            "cookieuser"       : "1",
        }

        response = self.request(url, method="POST", data=data)
        if not response.cookies.get("vg_password"):
            raise self.exc.AuthenticationError()

        return {cookie.name: cookie.value
                for cookie in response.cookies}

    def like(self, post, user_hash):
        url = self.root + "/post_thanks.php"
        params = {
            "do"           : "post_thanks_add",
            "p"            : post.get("id"),
            "securitytoken": user_hash,
        }

        with self.request(url, params=params, allow_redirects=False):
            pass


class VipergirlsThreadExtractor(VipergirlsExtractor):
    """Extractor for vipergirls threads"""
    subcategory = "thread"
    pattern = (BASE_PATTERN +
               r"/threads/(\d+)(?:-[^/?#]+)?(/page\d+)?(?:$|#|\?(?!p=))")
    example = "https://vipergirls.to/threads/12345-TITLE"

    def posts(self):
        self.thread_id, self.page = self.groups

        params = {"t": self.thread_id}
        if thread := self.request_api(params):
            return thread

        self.log.info("Collecting posts of thread %s", self.thread_id)
        params["limit"] = "1000"
        thread = root = self.request_api(params)

        while True:
            pager = root[-2]
            if pager.tag != "pager" or pager.get("more") != "1":
                break
            params["since"] = pager.get("next_after")
            root = self.request_api(params)
            thread.extend(root.iter("post"))

        return thread


class VipergirlsPostExtractor(VipergirlsExtractor):
    """Extractor for vipergirls posts"""
    subcategory = "post"
    pattern = (BASE_PATTERN +
               r"/threads/(\d+)(?:-[^/?#]+)?\?p=\d+[^#]*#post(\d+)")
    example = "https://vipergirls.to/threads/12345-TITLE?p=23456#post23456"

    def posts(self):
        self.page = 0
        self.thread_id, post_id = self.groups
        return self.request_api({"p": post_id})
