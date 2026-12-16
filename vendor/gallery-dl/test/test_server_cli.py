#!/usr/bin/env python3
# -*- coding: utf-8 -*-

# Copyright 2026 Mike Fährmann
#
# This program is free software; you can redistribute it and/or modify
# it under the terms of the GNU General Public License version 2 as
# published by the Free Software Foundation.

import logging
import os
import queue
import struct
import sys
import unittest
from unittest.mock import patch

from gallery_dl import config, output, server, util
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

    def test_listener_rejects_incomplete_and_failed_connections(self):
        class Connection:
            def __init__(self, chunks):
                self.chunks = list(chunks)

            def __enter__(self):
                return self

            def __exit__(self, *args):
                pass

            def settimeout(self, timeout):
                self.timeout = timeout

            def recv(self, size):
                if not self.chunks:
                    return b""
                chunk = self.chunks.pop(0)
                if isinstance(chunk, BaseException):
                    raise chunk
                if len(chunk) > size:
                    self.chunks.insert(0, chunk[size:])
                    chunk = chunk[:size]
                return chunk

        class Listener:
            def __init__(self, connections):
                self.connections = list(connections)
                self.accepted = 0

            def __enter__(self):
                return self

            def __exit__(self, *args):
                pass

            def setsockopt(self, *args):
                pass

            def bind(self, *args):
                pass

            def listen(self):
                pass

            def settimeout(self, *args):
                pass

            def accept(self):
                self.accepted += 1
                return self.connections.pop(0), None

        payload = util.json_dumps("https://example.org/").encode()
        frame = server.KEY + struct.pack(">I", len(payload)) + payload
        partial_payload_header = server.KEY + struct.pack(">I", 5)
        timed_out = Connection((server.KEY[:3], server.socket.timeout()))
        listener = Listener((
            Connection((server.KEY[:2], server.KEY[2:] + b"\x00", b"")),
            Connection((partial_payload_header, b"{")),
            timed_out,
            Connection((ConnectionResetError("reset"),)),
            Connection((frame[:1], frame[1:4], frame[4:9], frame[9:])),
        ))

        class StopAfterFiveConnections:
            def is_set(self):
                return listener.accepted == 5

        queue_obj = queue.Queue()
        with patch.object(server.socket, "socket", return_value=listener):
            with patch.object(server, "stop_event",
                              StopAfterFiveConnections()):
                with patch.object(server.log, "info"):
                    server.listen(queue_obj)

        self.assertEqual(timed_out.timeout, server.CLIENT_TIMEOUT)
        self.assertEqual(queue_obj.get_nowait(), "https://example.org/")
        self.assertIs(queue_obj.get_nowait(), util.SENTINEL)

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
