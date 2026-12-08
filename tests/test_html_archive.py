from __future__ import annotations

import socket
import unittest
from unittest import mock

from scripts import html_archive
from scripts.html_archive import (
    ArchiveError,
    checked_capture_url,
    prepare_snapshot,
    public_endpoints,
)


class CaptureResponseTests(unittest.TestCase):
    def test_accepts_successful_final_response(self) -> None:
        html_archive.check_capture_response(b'{"response":{"status":200}}')

    def test_reports_http_error_instead_of_publishing_error_page(self) -> None:
        with self.assertRaisesRegex(ArchiveError, r"HTTP 403"):
            html_archive.check_capture_response(b'{"response":{"status":403}}')

    def test_requires_bounded_metadata_with_actual_status(self) -> None:
        for metadata in (b"{}", b"invalid", b" " * (html_archive.MAX_METADATA_BYTES + 1)):
            with (
                self.subTest(length=len(metadata)),
                self.assertRaisesRegex(ArchiveError, r"did not report"),
            ):
                html_archive.check_capture_response(metadata)


class HtmlArchiveTests(unittest.TestCase):
    source_url = "https://openorigin.link/msg?id=829"

    def test_checked_capture_url_accepts_public_http_syntax(self) -> None:
        for url in (
            self.source_url,
            "http://example.com/article",
        ):
            with self.subTest(url=url):
                self.assertEqual(checked_capture_url(url), url)

    def test_checked_capture_url_rejects_unsupported_or_malformed_urls(self) -> None:
        rejected_urls = (
            "",
            "file:///private/tmp/article.html",
            "javascript:alert(1)",
            "ftp://example.com/article",
            "https://",
            "https://user@example.com/article",
            "https://example.com:",
            "https://example.com:0/article",
            "https://example.com:99999/article",
            " https://example.com/article",
            "https://example.com\\@127.0.0.1/",
        )
        for url in rejected_urls:
            with self.subTest(url=url), self.assertRaises(ArchiveError):
                checked_capture_url(url)

    @staticmethod
    def addrinfo(family: int, address: tuple) -> tuple:
        return (family, socket.SOCK_STREAM, socket.IPPROTO_TCP, "", address)

    def test_public_endpoints_preserves_resolved_global_ipv4_and_ipv6(self) -> None:
        ipv4 = ("93.184.216.34", 443)
        ipv6 = ("2606:4700:4700::1111", 443, 0, 0)
        resolved = [
            self.addrinfo(socket.AF_INET, ipv4),
            self.addrinfo(socket.AF_INET6, ipv6),
        ]
        with mock.patch.object(html_archive.socket, "getaddrinfo", return_value=resolved) as lookup:
            endpoints = public_endpoints("archive.example", 443)

        lookup.assert_called_once_with("archive.example", 443, type=socket.SOCK_STREAM)
        self.assertEqual(
            endpoints,
            [(socket.AF_INET, ipv4), (socket.AF_INET6, ipv6)],
        )

    def test_public_endpoints_blocks_direct_local_addresses(self) -> None:
        local_addresses = (
            (socket.AF_INET, ("127.0.0.1", 80)),
            (socket.AF_INET, ("10.0.0.8", 80)),
            (socket.AF_INET6, ("::1", 80, 0, 0)),
            (socket.AF_INET6, ("fd00::8", 80, 0, 0)),
            (socket.AF_INET6, ("fec0::8", 80, 0, 0)),
        )
        for family, address in local_addresses:
            with (
                self.subTest(address=address),
                mock.patch.object(
                    html_archive.socket,
                    "getaddrinfo",
                    return_value=[self.addrinfo(family, address)],
                ) as lookup,
            ):
                self.assertEqual(public_endpoints(address[0], address[1]), [])
                lookup.assert_called_once_with(address[0], address[1], type=socket.SOCK_STREAM)

    def test_public_endpoints_filters_local_results_from_public_dns(self) -> None:
        public = ("93.184.216.34", 443)
        private = ("192.168.1.10", 443)
        local = ("127.0.0.1", 443)
        resolved = [
            self.addrinfo(socket.AF_INET, public),
            self.addrinfo(socket.AF_INET, private),
            self.addrinfo(socket.AF_INET, local),
        ]
        with mock.patch.object(html_archive.socket, "getaddrinfo", return_value=resolved):
            endpoints = public_endpoints("mixed.example", 443)

        self.assertEqual(endpoints, [(socket.AF_INET, public)])

    def test_absolute_form_proxy_request_uses_url_host_and_drops_proxy_headers(self) -> None:
        connection = mock.Mock()
        connection.request_head.return_value = (
            b"GET http://archive.example/path?x=1 HTTP/1.1",
            [
                b"Host: attacker.example",
                b"Proxy-Connection: keep-alive",
                b"Proxy-Authorization: fixture-only",
                b"User-Agent: archive-test",
            ],
            b"",
        )

        host, port, tunnel, forwarded = html_archive.ProxyConnection.upstream_request(connection)

        self.assertEqual((host, port, tunnel), ("archive.example", 80, False))
        lines = forwarded.decode("ascii").split("\r\n")
        self.assertIn("GET /path?x=1 HTTP/1.1", lines)
        self.assertIn("Host: archive.example", lines)
        self.assertIn("User-Agent: archive-test", lines)
        self.assertFalse(any(line.lower().startswith("proxy-") for line in lines))
        self.assertNotIn("attacker.example", forwarded.decode("ascii"))
        self.assertNotIn("fixture-only", forwarded.decode("ascii"))

    def test_connect_authority_rejects_credentials_and_url_schemes(self) -> None:
        invalid_targets = (
            "user:secret@archive.example:443",
            "https://archive.example:443",
        )
        for target in invalid_targets:
            with self.subTest(target=target):
                connection = mock.Mock()
                connection.request_head.return_value = (
                    f"CONNECT {target} HTTP/1.1".encode("ascii"),
                    [],
                    b"",
                )
                with self.assertRaises(ValueError):
                    html_archive.ProxyConnection.upstream_request(connection)
                connection.request_head.assert_called_once_with()

    def test_prepare_snapshot_inserts_early_offline_policy_and_preserves_body(self) -> None:
        body = (
            '<body class="captured"><main id="captured-dom">'
            '<figure><img src="data:image/gif;base64,AA==">'
            "<figcaption>Caption</figcaption></figure>"
            "<table><tbody><tr><td>Cell &amp; detail</td></tr></tbody></table>"
            "<pre><code>captured &lt;code&gt;</code></pre>"
            "</main></body>"
        )
        markup = (
            "<!doctype html><html><head>"
            '<meta http-equiv="refresh" content="0;url=https://unexpected.example/">'
            '<meta http-equiv="Content-Security-Policy" content="old-policy">'
            "<title>Captured &amp; title</title></head>" + body + "</html>"
        )

        hardened, title = prepare_snapshot(markup)
        lowered = hardened.lower()

        self.assertEqual(title, "Captured & title")
        self.assertIn(body, hardened)
        self.assertNotIn('http-equiv="refresh"', lowered)
        self.assertNotIn("old-policy", hardened)
        head_index = lowered.index("<head>")
        policy_index = lowered.index('http-equiv="content-security-policy"')
        title_index = lowered.index("<title>")
        self.assertLess(head_index, policy_index)
        self.assertLess(policy_index, title_index)
        self.assertIn("default-src 'none'", hardened)

    def test_prepare_snapshot_rejects_incomplete_documents(self) -> None:
        for markup in (
            "<!doctype html><html><body>content</body></html>",
            "<!doctype html><html><head><title>title</title></head></html>",
        ):
            with self.subTest(markup=markup), self.assertRaises(ArchiveError):
                prepare_snapshot(markup)


if __name__ == "__main__":
    unittest.main()
