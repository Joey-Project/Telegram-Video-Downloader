#!/usr/bin/env python3
# -*- coding: utf-8 -*-

# This program is free software; you can redistribute it and/or modify
# it under the terms of the GNU General Public License version 2 as
# published by the Free Software Foundation.

import os
import sys
import unittest
from unittest import mock

sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
from gallery_dl import extractor  # noqa E402


def _extractor():
    post_extractor = extractor.find(
        "https://www.instagram.com/p/test_caption_fixture/")
    post_extractor.initialize()
    return post_extractor


def _rest_image(media_id, **metadata):
    return {
        "pk": media_id,
        "image_versions2": {
            "candidates": [{
                "url": f"https://cdn.example/{media_id}.jpg",
                "width": 640,
                "height": 480,
            }],
        },
        **metadata,
    }


class TestInstagramCaptions(unittest.TestCase):

    def setUp(self):
        self.extractor = _extractor()

    def test_rest_carousel_captions_match_unique_children(self):
        post = {
            "pk": 900,
            "code": "post_fixture",
            "caption": {"text": "parent caption"},
            "user": {
                "pk": 321,
                "username": "fixture",
                "full_name": "Fixture User",
                "profile_pic_url": "https://cdn.example/avatar.jpg",
            },
            "carousel_media": [
                _rest_image(101, caption={"text": " \n\x00child 🐈 "}),
                _rest_image(102, caption={"text": "second child"}),
                _rest_image(103, accessibility_caption="alt text only"),
                _rest_image(104, caption={"text": "ambiguous"}),
                _rest_image(104),
                _rest_image(105, caption={"text": "wrong owner"},
                            user={"pk": 999}),
            ],
        }

        parsed = self.extractor._parse_post_rest(post)
        files = {file["media_id"]: file for file in parsed["_files"]}

        self.assertEqual(parsed["description"], "parent caption")
        self.assertEqual(parsed["owner_avatar_url"],
                         "https://cdn.example/avatar.jpg")
        self.assertEqual(files[101]["item_caption"], "child 🐈")
        self.assertEqual(files[102]["item_caption"], "second child")
        self.assertNotIn("item_caption", files[103])
        self.assertNotIn("item_caption", files[105])
        duplicate_files = [
            file for file in parsed["_files"] if file["media_id"] == 104
        ]
        self.assertEqual(len(duplicate_files), 2)
        self.assertTrue(all("item_caption" not in file
                            for file in duplicate_files))

    def test_graphql_sidecar_captions_use_child_fields(self):
        post = {
            "__typename": "GraphSidecar",
            "id": "post_fixture_id",
            "is_video": False,
            "shortcode": "graphql_fixture",
            "taken_at_timestamp": 1700000000,
            "edge_media_preview_like": {"count": 2},
            "edge_media_to_caption": {
                "edges": [{"node": {"text": "parent only"}}],
            },
            "owner": {
                "id": "321",
                "username": "fixture",
                "full_name": "Fixture User",
                "profile_pic_url": "https://cdn.example/graphql-avatar.jpg",
            },
            "edge_sidecar_to_children": {
                "edges": [
                    {"node": {
                        "id": "201",
                        "shortcode": "child_one",
                        "dimensions": {"width": 640, "height": 480},
                        "display_url": "https://cdn.example/201.jpg",
                        "edge_media_to_caption": {
                            "edges": [{"node": {"text": "Graph child 🌌"}}],
                        },
                    }},
                    {"node": {
                        "id": "202",
                        "shortcode": "child_two",
                        "dimensions": {"width": 640, "height": 480},
                        "display_url": "https://cdn.example/202.jpg",
                        "caption": "explicit string",
                        "accessibility_caption": "not a caption",
                    }},
                    {"node": {
                        "id": "203",
                        "shortcode": "child_three",
                        "dimensions": {"width": 640, "height": 480},
                        "display_url": "https://cdn.example/203.jpg",
                        "edge_media_to_caption": {
                            "edges": [{"node": {
                                "text": "wrong owner",
                                "owner_id": "321",
                                "user_id": "999",
                            }}],
                        },
                        "owner": {"id": "321"},
                    }},
                    {"node": {
                        "id": "204",
                        "shortcode": "child_four",
                        "dimensions": {"width": 640, "height": 480},
                        "display_url": "https://cdn.example/204.jpg",
                        "accessibility_caption": "alt only",
                    }},
                ],
            },
        }

        parsed = self.extractor._parse_post_graphql(post)
        files = {file["media_id"]: file for file in parsed["_files"]}

        self.assertEqual(parsed["description"], "parent only")
        self.assertEqual(parsed["owner_avatar_url"],
                         "https://cdn.example/graphql-avatar.jpg")
        self.assertEqual(files["201"]["item_caption"], "Graph child 🌌")
        self.assertEqual(files["202"]["item_caption"], "explicit string")
        self.assertNotIn("item_caption", files["203"])
        self.assertNotIn("item_caption", files["204"])

    def test_story_captions_stay_on_their_exact_items(self):
        post = {
            "id": "reel:900",
            "expiring_at": 1700003600,
            "user": {
                "pk": 321,
                "username": "fixture",
                "full_name": "Fixture User",
                "profile_pic_url": "https://cdn.example/story-avatar.jpg",
            },
            "items": [
                _rest_image(301, caption={"text": " first 🌤️ "}),
                _rest_image(302, accessibility_caption="alt only"),
                _rest_image(303, caption="second item"),
                _rest_image(
                    304, caption={"text": "viewer text", "user_id": 999}),
                _rest_image(305, reshared_story_media={
                    "caption": {"text": "reshared post only"},
                }, story_comment="viewer comment"),
            ],
        }

        parsed = self.extractor._parse_post_rest(post)
        files = {file["media_id"]: file for file in parsed["_files"]}

        self.assertEqual(parsed["type"], "story")
        self.assertNotIn("owner_avatar_url", parsed)
        self.assertEqual(files[301]["story_caption"], "first 🌤️")
        self.assertNotIn("story_caption", files[302])
        self.assertEqual(files[303]["story_caption"], "second item")
        self.assertNotIn("story_caption", files[304])
        self.assertNotIn("story_caption", files[305])

    def test_split_story_keeps_item_owner_evidence(self):
        stories = extractor.find(
            "https://www.instagram.com/stories/fixture/")
        stories.initialize()
        owner = {
            "pk": 321,
            "username": "fixture",
            "full_name": "Fixture User",
        }
        reel = {
            "id": "reel:900",
            "expiring_at": 1700003600,
            "user": owner,
            "items": [
                _rest_image(401, caption={"text": "wrong author"},
                            user={"pk": 999}),
                _rest_image(402, caption={"text": "matching author"},
                            user={"pk": 321}),
            ],
        }

        with mock.patch.object(
                stories.api, "user_id", return_value="321"), \
                mock.patch.object(
                    stories.api, "reels_media", return_value=[reel]), \
                mock.patch.object(
                    stories, "config",
                    side_effect=lambda key, default=None:
                    True if key == "split" else default):
            split_posts = stories.posts()

        parsed = [stories._parse_post_rest(post) for post in split_posts]
        self.assertEqual(len(parsed), 2)
        self.assertNotIn("story_caption", parsed[0]["_files"][0])
        self.assertEqual(
            parsed[1]["_files"][0]["story_caption"], "matching author")
        self.assertEqual(reel["items"][0]["user"]["pk"], 999)


if __name__ == "__main__":
    unittest.main()
