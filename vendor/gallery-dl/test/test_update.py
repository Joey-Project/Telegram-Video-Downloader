#!/usr/bin/env python3
# -*- coding: utf-8 -*-

# This program is free software; you can redistribute it and/or modify
# it under the terms of the GNU General Public License version 2 as
# published by the Free Software Foundation.

import os
import sys
import unittest

sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
from gallery_dl.update import UpdateJob  # noqa E402


class TestUpdateVersion(unittest.TestCase):

    def test_local_build_suffix_compares_as_its_upstream_release(self):
        self.assertFalse(UpdateJob._check_update(None, {
            "_exact": False,
            "tag_name": "v1.32.21",
        }))
        self.assertTrue(UpdateJob._check_update(None, {
            "_exact": False,
            "tag_name": "v1.32.22",
        }))


if __name__ == "__main__":
    unittest.main()
