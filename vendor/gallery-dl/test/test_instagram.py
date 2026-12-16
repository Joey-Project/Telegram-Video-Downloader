#!/usr/bin/env python3
# -*- coding: utf-8 -*-

# This program is free software; you can redistribute it and/or modify
# it under the terms of the GNU General Public License version 2 as
# published by the Free Software Foundation.

import json
import os
import sys
import unittest
from unittest import mock

sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
from gallery_dl import extractor  # noqa E402
from gallery_dl.extractor import instagram  # noqa E402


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
            "taken_at": 1700000000,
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

        parsed = self.extractor._parse_post(post)
        files = {str(file["media_id"]): file for file in parsed["_files"]}

        self.assertEqual(parsed["description"], "parent caption")
        self.assertEqual(parsed["owner_avatar_url"],
                         "https://cdn.example/avatar.jpg")
        self.assertEqual(files["101"]["item_caption"], "child 🐈")
        self.assertEqual(files["102"]["item_caption"], "second child")
        self.assertNotIn("item_caption", files["103"])
        self.assertNotIn("item_caption", files["105"])
        duplicate_files = [
            file for file in parsed["_files"] if file["media_id"] == 104
        ]
        self.assertEqual(len(duplicate_files), 2)
        self.assertTrue(all("item_caption" not in file
                            for file in duplicate_files))

    def test_graphql_caption_fields_match_child_ids(self):
        files = [{"media_id": str(media_id)} for media_id in range(201, 206)]
        children = [
            {"id": "201", "edge_media_to_caption": {
                "edges": [{"node": {"text": "Graph child 🌌"}}],
            }},
            {"id": "202", "caption": "explicit string",
             "accessibility_caption": "not a caption"},
            {"id": "203", "edge_media_to_caption": {
                "edges": [{"node": {
                    "text": "wrong owner",
                    "owner_id": "321",
                    "user_id": "999",
                }}],
            }, "owner": {"id": "321"}},
            {"id": "204", "accessibility_caption": "alt only"},
            {"id": "205", "caption": {"text": "duplicate"}},
            {"id": "205", "caption": {"text": "duplicate"}},
        ]

        instagram._add_child_captions(files, children, "321", "id")
        by_id = {file["media_id"]: file for file in files}

        self.assertEqual(by_id["201"]["item_caption"], "Graph child 🌌")
        self.assertEqual(by_id["202"]["item_caption"], "explicit string")
        self.assertNotIn("item_caption", by_id["203"])
        self.assertNotIn("item_caption", by_id["204"])
        self.assertNotIn("item_caption", by_id["205"])

    def test_graphql_story_connection_edge_shape(self):
        stories = extractor.find(
            "https://www.instagram.com/stories/fixture/")
        stories.initialize()
        owner = {
            "id": "321",
            "pk": 321,
            "username": "fixture",
            "full_name": "Fixture User",
        }
        story = {
            "id": "321",
            "seen": 1700000000,
            "user": owner,
            "items": [
                _rest_image(
                    501, caption={"text": "GraphQL edge caption 🌙"},
                    user={"pk": 321}),
            ],
        }
        response = mock.Mock(text=json.dumps({
            "data": {
                "xdt_api__v1__feed__reels_media__connection": {
                    "edges": [{"node": story}],
                    "page_info": {
                        "has_next_page": False,
                        "end_cursor": None,
                    },
                },
            },
        }))
        headers = {"X-CSRFToken": "synthetic"}
        body = {"doc_id": "fixture", "variables": "{}"}
        stories._user = owner

        with mock.patch.object(
                stories.api, "user", return_value=owner), \
                mock.patch.object(
                    stories.api, "_prepare_graphql",
                    return_value=(headers, body)) as prepare, \
                mock.patch.object(
                    stories, "request", return_value=response) as request:
            posts = list(stories.posts())

        self.assertEqual(len(posts), 1)
        parsed = stories._parse_post(posts[0])
        self.assertEqual(
            parsed["_files"][0]["story_caption"], "GraphQL edge caption 🌙")
        self.assertEqual(
            prepare.call_args.args[0],
            "PolarisStoriesV3ReelPageGalleryQuery")
        self.assertEqual(
            prepare.call_args.args[2],
            "xdt_api__v1__feed__reels_media__connection")
        self.assertTrue(request.call_args.args[0].endswith("/graphql/query"))


    def test_story_captions_stay_on_their_exact_items(self):
        post = {
            "id": "900",
            "seen": 1700000000,
            "user": {
                "pk": 321,
                "username": "fixture",
                "full_name": "Fixture User",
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

        parsed = self.extractor._parse_post(post)
        files = {str(file["media_id"]): file for file in parsed["_files"]}

        self.assertEqual(parsed["type"], "story")
        self.assertNotIn("owner_avatar_url", parsed)
        self.assertEqual(files["301"]["story_caption"], "first 🌤️")
        self.assertNotIn("story_caption", files["302"])
        self.assertEqual(files["303"]["story_caption"], "second item")
        self.assertNotIn("story_caption", files["304"])
        self.assertNotIn("story_caption", files["305"])

    def test_story_media_id_tuple_adds_cover_first(self):
        stories = extractor.find(
            "https://www.instagram.com/s/aGlnaGxpZ2h0OjMyMQ=="
            "?story_media_id=301")
        stories.initialize()
        stories._highlight_covers = True
        owner = {
            "pk": 321,
            "username": "fixture",
            "full_name": "Fixture User",
        }
        original_items = [
            _rest_image("301", caption={"text": "selected story"}),
            _rest_image("302", caption={"text": "unselected story"}),
        ]
        reel = {
            "id": "highlight:321",
            "seen": 1700000000,
            "user": owner,
            "items": original_items,
            "cover_media": {
                "full_image_version": {
                    "url": "https://cdn.example/highlight-cover.jpg",
                    "width": 640,
                    "height": 480,
                },
            },
        }

        with mock.patch.object(
                stories.api, "reels_media", return_value=[reel]):
            posts = list(stories.posts())

        self.assertEqual(stories.media_id, "301")
        self.assertEqual(len(posts), 1)
        self.assertIsInstance(posts[0]["items"], tuple)
        self.assertEqual(posts[0]["items"], (original_items[0],))
        parsed = stories._parse_post(posts[0])

        self.assertEqual(parsed["type"], "highlight")
        self.assertEqual(
            [file["media_id"] for file in parsed["_files"]],
            ["321_cover", "301"])
        self.assertEqual(len(original_items), 2)
        self.assertEqual(original_items[0]["pk"], "301")
        self.assertEqual(original_items[1]["pk"], "302")

    def test_split_story_keeps_item_owner_evidence(self):
        stories = extractor.find(
            "https://www.instagram.com/stories/fixture/")
        stories.initialize()
        stories._highlight_covers = True
        owner = {
            "pk": 321,
            "username": "fixture",
            "full_name": "Fixture User",
        }
        reel = {
            "id": "900",
            "seen": 1700000000,
            "user": owner,
            "items": [
                _rest_image(401, caption={"text": "wrong author"},
                            user={"pk": 999}),
                _rest_image(402, caption={"text": "matching author"},
                            user={"pk": 321}),
            ],
            "cover_media": {
                "full_image_version": {
                    "url": "https://cdn.example/story-cover.jpg",
                    "width": 640,
                    "height": 480,
                },
            },
        }

        with mock.patch.object(
                stories.api, "user", return_value={"id": "321"}), \
                mock.patch.object(
                    stories.api, "reels_media", return_value=[reel]), \
                mock.patch.object(
                    stories, "config",
                    side_effect=lambda key, default=None:
                    True if key == "split" else default):
            split_posts = stories.posts()

        parsed = [stories._parse_post(post) for post in split_posts]
        self.assertEqual(len(parsed), 2)
        self.assertEqual(
            [[file["media_id"] for file in post["_files"]]
             for post in parsed],
            [["900_cover", 401], ["900_cover", 402]])
        first_files = {
            str(file["media_id"]): file for file in parsed[0]["_files"]
        }
        second_files = {
            str(file["media_id"]): file for file in parsed[1]["_files"]
        }
        self.assertNotIn("story_caption", first_files["401"])
        self.assertEqual(
            second_files["402"]["story_caption"], "matching author")
        self.assertEqual(reel["items"][0]["user"]["pk"], 999)


if __name__ == "__main__":
    unittest.main()
