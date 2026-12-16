#!/usr/bin/env python3
# -*- coding: utf-8 -*-

# Copyright 2026 Mike Fährmann
#
# This program is free software; you can redistribute it and/or modify
# it under the terms of the GNU General Public License version 2 as
# published by the Free Software Foundation.

import os
import sys
import unittest

sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
from gallery_dl.extractor import bluesky  # noqa E402


def _media_item(kind, cid):
    return {
        kind: {
            "ref": {"$link": cid},
            "mimeType": "image/jpeg" if kind == "image" else "video/mp4",
        },
        "aspectRatio": {"width": 640, "height": 480},
        "alt": cid,
    }


class TestBlueskyVideoOption(unittest.TestCase):

    def setUp(self):
        self.extractor = bluesky.BlueskyPostExtractor.from_url(
            "https://bsky.app/profile/example.test/post/test-id")
        self.extractor.videos = False

    def test_video_carousel_items_respect_videos_option(self):
        post = {
            "embed": {"media": {"items": [
                _media_item("image", "image-1"),
                _media_item("video", "video-1"),
                _media_item("image", "image-2"),
            ]}},
        }

        files = self.extractor._extract_files(post)

        self.assertEqual([file["filename"] for file in files],
                         ["image-1", "image-2"])
        self.assertEqual(post["count"], 2)

        post = {"embed": {"video": _media_item("video", "standalone")}}
        self.assertEqual(self.extractor._extract_files(post), [])
        self.assertEqual(post["count"], 0)
