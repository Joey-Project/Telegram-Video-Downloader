#!/usr/bin/env python3
# -*- coding: utf-8 -*-

# Copyright 2026 Mike Fährmann
#
# This program is free software; you can redistribute it and/or modify
# it under the terms of the GNU General Public License version 2 as
# published by the Free Software Foundation.

import logging
import os
import sys
import unittest
from unittest.mock import patch

from gallery_dl import config, output, server
import gallery_dl


class TestServerCLI(unittest.TestCase):

    def setUp(self):
        self.config_patch = patch.dict(config._config, {}, clear=True)
        self.config_patch.start()
        self.addCleanup(self.config_patch.stop)

    def test_environment_dict(self):
        class StopAfterEnvironment(Exception):
            pass

        config.setg("environment", {"GDL_TEST_SERVER_CLI": "configured"})
        with patch.dict(os.environ, {}, clear=False):
            with patch.object(
                    output, "configure_standard_streams",
                    side_effect=StopAfterEnvironment):
                with patch.object(
                        sys, "argv", ["gallery-dl", "--config-ignore"]):
                    with self.assertRaises(StopAfterEnvironment):
                        gallery_dl.main()

            self.assertEqual(os.environ["GDL_TEST_SERVER_CLI"], "configured")

    def test_disabled_progress(self):
        manager = server.InputManager()
        manager.add_url("https://example.org/")
        manager.close()

        self.assertEqual(next(manager), "https://example.org/")

    def test_server_send_exit_status(self):
        for sent, expected in ((True, 0), (False, 1)):
            with self.subTest(sent=sent):
                with patch.object(
                        output, "initialize_logging",
                        return_value=logging.getLogger("test")):
                    with patch.object(output, "configure_standard_streams"):
                        with patch.object(output, "configure_units"):
                            with patch.object(
                                    output, "setup_logging_handler",
                                    return_value=None):
                                with patch.object(server, "send",
                                                  return_value=sent):
                                    with patch.object(sys, "argv", [
                                            "gallery-dl", "--config-ignore",
                                            "--server",
                                            "https://example.org/",
                                    ]):
                                        self.assertEqual(
                                            gallery_dl.main(), expected)


if __name__ == "__main__":
    unittest.main()
