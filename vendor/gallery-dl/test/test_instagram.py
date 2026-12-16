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


def _story_owner():
    return {
        "id": "321",
        "pk": 321,
        "username": "fixture",
        "full_name": "Fixture User",
    }


def _story_reel(items, owner=None):
    return {
        "id": "321",
        "seen": 1700000000,
        "user": owner or _story_owner(),
        "items": items,
    }


def _owner_comment(media_id, text, **metadata):
    return {
        "media_id": str(media_id),
        "user": {"pk": 321},
        "is_created_by_media_owner": True,
        "parent_comment_id": 0,
        "content_type": "comment",
        "text": text,
        **metadata,
    }


def _comment_response(comments=(), status=200):
    response = mock.Mock()
    response.status_code = status
    response.headers = {}
    response.url = "https://www.instagram.com/api/v1/media/comments/"
    response.history = ()
    payload = {
        "status": "ok" if status == 200 else "fail",
        "comments": list(comments),
    }
    response.text = json.dumps(payload)
    response.content = response.text.encode("utf-8")
    response.json.return_value = payload
    return response


def _mock_story_comments(stories, responses):
    calls = []

    def request(endpoint, **kwargs):
        media_id = endpoint.rstrip("/").split("/")[-2]
        calls.append((endpoint, kwargs))
        result = responses.get(media_id, {})
        return _comment_response(
            result.get("comments", ()), result.get("status", 200))

    patcher = mock.patch.object(
        stories.api, "_call_response", side_effect=request)
    return patcher, calls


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

    def test_story_items_preserve_reel_owner_avatar(self):
        stories = extractor.find(
            "https://www.instagram.com/stories/fixture/")
        stories.initialize()
        stories._user = {
            "pk": 321,
            "username": "fixture",
            "full_name": "Fixture User",
        }
        reel = {
            "id": "900",
            "seen": 1700000000,
            "user": {
                "pk": 321,
                "username": "fixture",
                "full_name": "Fixture User",
                "profile_pic_url": "https://cdn.example/reel-avatar.jpg",
            },
            "items": [
                _rest_image(
                    601, caption={"text": "story caption"},
                    user={"pk": 321}),
            ],
        }

        with mock.patch.object(stories, "login"), \
                mock.patch.object(
                    stories.api, "story_author_comments", return_value=None), \
                mock.patch.object(stories, "posts", return_value=(reel,)):
            messages = list(stories.items())

        url_messages = [
            message for message in messages
            if message[0] == instagram.Message.Url
        ]
        self.assertEqual(len(url_messages), 1)
        _, url, metadata = url_messages[0]
        self.assertEqual(url, "https://cdn.example/601.jpg")
        self.assertNotIn("profile_pic_url", metadata["user"])
        self.assertEqual(
            metadata["owner_avatar_url"],
            "https://cdn.example/reel-avatar.jpg")
        self.assertEqual(metadata["story_caption"], "story caption")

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

    def test_story_profile_comment_fallback_is_verified_and_lazy(self):
        stories = extractor.find(
            "https://www.instagram.com/stories/fixture/")
        stories.initialize()
        owner = _story_owner()
        reel = _story_reel([
            _rest_image("701", user={"pk": 321}),
            _rest_image(
                "702", user={"pk": 321},
                caption={"text": "inline caption 🌙", "user_id": 321}),
            _rest_image(
                "703", user={"pk": 321},
                caption={"text": "mismatched inline", "user_id": 999}),
            _rest_image("704", user={"pk": 321}),
            _rest_image("705", user={"pk": 999}),
        ], owner)
        responses = {
            "701": {"comments": [
                _owner_comment("999", "different Story"),
                _owner_comment("701", "other user", user={"pk": 999}),
                _owner_comment("701", "nested reply",
                               parent_comment_id=55),
                _owner_comment("701", "not an ordinary comment",
                               content_type="reply"),
                _owner_comment("701_321", " \nowner comment 🐕\x00 "),
                _owner_comment("701", "later owner comment"),
            ]},
            "702": {"comments": [
                _owner_comment("702", "comment beside native caption"),
            ]},
            "703": {"comments": [
                _owner_comment("701", "must not leak from another Story"),
                _owner_comment("703", "other user", user={"pk": 999}),
                _owner_comment("703", "Story 703 owner comment"),
            ]},
            "704": {"comments": [
                _owner_comment("704", "viewer comment",
                               is_created_by_media_owner=False),
                _owner_comment("704", " \x00 \n "),
                _owner_comment("704", chr(0xD800)),
            ]},
            "705": {"comments": [
                _owner_comment("705", "must not be fetched for other owner"),
            ]},
        }
        comment_patcher, calls = _mock_story_comments(stories, responses)

        with mock.patch.object(stories, "login"), \
                mock.patch.object(
                    stories.api, "user", return_value=owner), \
                mock.patch.object(
                    stories.api, "reels_media", return_value=(reel,)), \
                comment_patcher:
            stream = stories.items()

            directory = next(stream)
            self.assertEqual(directory[0], instagram.Message.Directory)
            self.assertEqual(directory[2]["count"], 5)
            self.assertEqual(calls, [])

            first = next(stream)
            self.assertEqual(first[0], instagram.Message.Url)
            self.assertEqual(
                [call[0].rsplit("/", 3)[-3] for call in calls], ["701"])

            inline = next(stream)
            self.assertEqual(inline[0], instagram.Message.Url)
            self.assertEqual(
                [call[0].rsplit("/", 3)[-3] for call in calls],
                ["701", "702"])

            mismatched = next(stream)
            self.assertEqual(mismatched[0], instagram.Message.Url)
            self.assertEqual(
                [call[0].rsplit("/", 3)[-3] for call in calls],
                ["701", "702", "703"])

            unverified = next(stream)
            self.assertEqual(unverified[0], instagram.Message.Url)
            self.assertEqual(
                [call[0].rsplit("/", 3)[-3] for call in calls],
                ["701", "702", "703", "704"])

            mismatched_item_owner = next(stream)
            self.assertEqual(mismatched_item_owner[0], instagram.Message.Url)
            self.assertEqual(
                [call[0].rsplit("/", 3)[-3] for call in calls],
                ["701", "702", "703", "704"])
            with self.assertRaises(StopIteration):
                next(stream)

        self.assertEqual(first[2]["story_caption"], "owner comment 🐕")
        self.assertEqual(
            first[2]["story_author_comments"],
            ["owner comment 🐕", "later owner comment"])
        self.assertEqual(inline[2]["story_caption"], "inline caption 🌙")
        self.assertEqual(
            inline[2]["story_author_comments"],
            ["comment beside native caption"])
        self.assertEqual(mismatched[2]["story_caption"],
                         "Story 703 owner comment")
        self.assertEqual(
            mismatched[2]["story_author_comments"],
            ["Story 703 owner comment"])
        self.assertNotIn("story_caption", unverified[2])
        self.assertNotIn("story_author_comments", unverified[2])
        self.assertNotIn("story_caption", mismatched_item_owner[2])
        self.assertNotIn("story_author_comments", mismatched_item_owner[2])
        self.assertNotIn("_story_comment_owner_match",
                         mismatched_item_owner[2])

    def test_story_comment_archive_failure_preserves_caption_fallback(self):
        stories = extractor.find(
            "https://www.instagram.com/stories/fixture/")
        stories.initialize()
        owner = _story_owner()
        reel = _story_reel([
            _rest_image(
                "751", user={"pk": 321},
                caption={"text": "native caption", "user_id": 321}),
            _rest_image(
                "752", user={"pk": 321},
                caption={"text": "next native caption", "user_id": 321}),
            _rest_image("753", user={"pk": 321}),
        ], owner)
        comment_patcher, calls = _mock_story_comments(stories, {
            "751": {"status": 503},
            "752": {"comments": [
                _owner_comment("752", "skip subsequent archive-only lookup"),
            ]},
            "753": {"comments": [
                _owner_comment("753", "caption fallback from owner comment"),
            ]},
        })

        with mock.patch.object(stories, "login"), \
                mock.patch.object(
                    stories.api, "user", return_value=owner), \
                mock.patch.object(
                    stories.api, "reels_media", return_value=(reel,)), \
                comment_patcher:
            messages = list(stories.items())

        files = [message[2] for message in messages
                 if message[0] == instagram.Message.Url]
        self.assertEqual(len(files), 3)
        self.assertEqual(files[0]["story_caption"], "native caption")
        self.assertNotIn("story_author_comments", files[0])
        self.assertEqual(files[1]["story_caption"], "next native caption")
        self.assertNotIn("story_author_comments", files[1])
        self.assertEqual(
            files[2]["story_author_comments"],
            ["caption fallback from owner comment"])
        self.assertEqual(files[2]["story_caption"],
                         "caption fallback from owner comment")
        self.assertFalse(stories._story_comments_disabled)
        self.assertEqual([call[0] for call in calls],
                         ["/v1/media/751/comments/", "/v1/media/753/comments/"])

    def test_selected_single_story_fetches_only_its_comment(self):
        stories = extractor.find(
            "https://www.instagram.com/stories/fixture/812")
        stories.initialize()
        owner = _story_owner()
        reel = _story_reel([
            _rest_image("811", user={"pk": 321}),
            _rest_image("812", user={"pk": 321}),
            _rest_image("813", user={"pk": 321}),
        ], owner)
        comment_patcher, calls = _mock_story_comments(stories, {
            "812": {"comments": [
                _owner_comment("812", "selected Story owner comment"),
            ]},
        })

        with mock.patch.object(stories, "login"), \
                mock.patch.object(
                    stories.api, "user", return_value=owner), \
                mock.patch.object(
                    stories.api, "reels_media", return_value=(reel,)), \
                comment_patcher:
            stream = stories.items()
            directory = next(stream)
            self.assertEqual(directory[2]["count"], 1)
            self.assertEqual(calls, [])

            message = next(stream)
            self.assertEqual(message[0], instagram.Message.Url)
            self.assertEqual(message[2]["media_id"], "812")
            self.assertEqual(message[2]["story_caption"],
                             "selected Story owner comment")
            self.assertEqual(
                message[2]["story_author_comments"],
                ["selected Story owner comment"])
            with self.assertRaises(StopIteration):
                next(stream)

        self.assertEqual(len(calls), 1)
        self.assertTrue(calls[0][0].endswith("/v1/media/812/comments/"))

    def test_story_comment_rate_limit_stops_lookup_but_keeps_media(self):
        stories = extractor.find(
            "https://www.instagram.com/stories/fixture/")
        stories.initialize()
        owner = _story_owner()
        reel = _story_reel([
            _rest_image("821", user={"pk": 321}),
            _rest_image("822", user={"pk": 321}),
            _rest_image("823", user={"pk": 321}),
        ], owner)
        comment_patcher, calls = _mock_story_comments(stories, {
            "821": {"status": 429},
            "822": {"comments": [
                _owner_comment("822", "must not be requested"),
            ]},
        })

        with mock.patch.object(stories, "login"), \
                mock.patch.object(
                    stories.api, "user", return_value=owner), \
                mock.patch.object(
                    stories.api, "reels_media", return_value=(reel,)), \
                comment_patcher:
            stream = stories.items()
            directory = next(stream)
            self.assertEqual(directory[0], instagram.Message.Directory)
            self.assertEqual(calls, [])

            first = next(stream)
            self.assertEqual(first[0], instagram.Message.Url)
            self.assertNotIn("story_caption", first[2])
            self.assertEqual(len(calls), 1)

            remaining = list(stream)

        urls = [first, *remaining]
        self.assertEqual(len(urls), 3)
        self.assertEqual(
            [message[2]["media_id"] for message in urls],
            ["821", "822", "823"])
        self.assertTrue(all("story_caption" not in message[2]
                            for message in urls))
        self.assertTrue(all("story_author_comments" not in message[2]
                            for message in urls))
        self.assertEqual(len(calls), 1)
        self.assertTrue(calls[0][0].endswith("/v1/media/821/comments/"))

    def test_story_video_variants_share_one_comment_lookup(self):
        stories = extractor.find(
            "https://www.instagram.com/stories/fixture/")
        stories.initialize()
        stories._warn_video = False
        owner = _story_owner()
        reel = _story_reel([
            _rest_image(
                "831", user={"pk": 321},
                video_versions=[{
                    "url": "https://cdn.example/831.mp4",
                    "width": 640,
                    "height": 480,
                }]),
        ], owner)
        comment_patcher, calls = _mock_story_comments(stories, {
            "831": {"comments": [
                _owner_comment("831", "one caption for both variants"),
            ]},
        })

        with mock.patch.object(
                stories, "config",
                side_effect=lambda key, default=None:
                "video" if key == "previews" else default), \
                mock.patch.object(stories, "login"), \
                mock.patch.object(
                    stories.api, "user", return_value=owner), \
                mock.patch.object(
                    stories.api, "reels_media", return_value=(reel,)), \
                comment_patcher:
            messages = list(stories.items())

        urls = [message for message in messages
                if message[0] == instagram.Message.Url]
        self.assertEqual(
            [message[1] for message in urls],
            ["https://cdn.example/831.mp4",
             "https://cdn.example/831.jpg"])
        self.assertEqual(len(calls), 1)
        self.assertTrue(calls[0][0].endswith("/v1/media/831/comments/"))
        self.assertEqual(
            [message[2]["story_caption"] for message in urls],
            ["one caption for both variants"] * 2)
        self.assertEqual(
            [message[2]["story_author_comments"] for message in urls],
            [["one caption for both variants"]] * 2)

    def test_story_author_comments_are_bounded(self):
        stories = extractor.find(
            "https://www.instagram.com/stories/fixture/")
        stories.initialize()
        owner = _story_owner()
        reel = _story_reel([
            _rest_image("841", user={"pk": 321}),
            _rest_image("842", user={"pk": 321}),
        ], owner)
        count_comments = [
            _owner_comment("841", f"c{index:03d}")
            for index in range(105)
        ]
        large_text = "🌙" * (4 * 1024)
        byte_comments = [
            _owner_comment("842", large_text),
            _owner_comment("842", large_text),
            _owner_comment("842", "overflow"),
        ]
        comment_patcher, calls = _mock_story_comments(stories, {
            "841": {"comments": count_comments},
            "842": {"comments": byte_comments},
        })

        with mock.patch.object(stories, "login"), \
                mock.patch.object(
                    stories.api, "user", return_value=owner), \
                mock.patch.object(
                    stories.api, "reels_media", return_value=(reel,)), \
                comment_patcher:
            messages = list(stories.items())

        files = [message[2] for message in messages
                 if message[0] == instagram.Message.Url]
        self.assertEqual(len(calls), 2)
        self.assertEqual(
            files[0]["story_author_comments"],
            [f"c{index:03d}" for index in range(100)])
        self.assertEqual(files[0]["story_caption"], "c000")
        self.assertLessEqual(len(files[0]["story_author_comments"]), 100)
        self.assertEqual(
            files[1]["story_author_comments"], [large_text, large_text])
        self.assertEqual(
            sum(len(text.encode("utf-8"))
                for text in files[1]["story_author_comments"]),
            32 * 1024)


if __name__ == "__main__":
    unittest.main()
