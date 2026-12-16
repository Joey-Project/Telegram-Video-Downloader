#!/usr/bin/env python3
# -*- coding: utf-8 -*-

import os
import sys
import unittest
from unittest.mock import patch

sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
from gallery_dl import extractor  # noqa: E402
from gallery_dl.extractor import reddit  # noqa: E402
from gallery_dl.extractor.common import Message  # noqa: E402


class TestRedditComments(unittest.TestCase):

    def test_comment_only_entry_with_pinned_disabled(self):
        extr = extractor.find("https://www.reddit.com/r/test/")
        comment = {"body_html": ""}
        pinned = {"id": "pinned", "pinned": True}

        class FakeAPI:
            comments = 1

        with patch.object(
                extr, "config",
                side_effect=lambda key, default=None:
                False if key == "pinned" else default):
            with patch.object(
                    extr, "submissions",
                    return_value=((None, (comment,)), (pinned, ()))):
                with patch.object(reddit, "RedditAPI",
                                  return_value=FakeAPI()):
                    messages = list(extr.items())

        self.assertEqual(messages, [(Message.Directory, "", comment)])


if __name__ == "__main__":
    unittest.main()
