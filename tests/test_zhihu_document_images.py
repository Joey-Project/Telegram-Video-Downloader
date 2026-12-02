from __future__ import annotations

import base64
import json
import subprocess
import unittest
from unittest.mock import patch

from scripts.zhihu_document_images import (
    fetch_public_images,
    prepare_public_images,
    raster_format,
)

PNG_BYTES = base64.b64decode(
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVQIHWP4z8DwHwAFgAI/ScL8VwAAAABJRU5ErkJggg=="
)
PNG_DATA_URI = f"data:image/png;base64,{base64.b64encode(PNG_BYTES).decode('ascii')}"


class FakeSocket:
    def __init__(self) -> None:
        self.timeouts: list[float] = []

    def settimeout(self, value: float) -> None:
        self.timeouts.append(value)


class FakeResponse:
    def __init__(
        self, status: int, body: bytes = b"", headers: dict[str, str] | None = None
    ) -> None:
        self.status = status
        self.body = bytearray(body)
        self.headers = headers or {}
        self.read_sizes: list[int] = []
        self.closed = False

    def getheader(self, name: str) -> str | None:
        return next(
            (value for key, value in self.headers.items() if key.lower() == name.lower()), None
        )

    def read1(self, size: int) -> bytes:
        self.read_sizes.append(size)
        chunk = bytes(self.body[:size])
        del self.body[:size]
        return chunk

    def read(self, size: int) -> bytes:
        return self.read1(size)

    def close(self) -> None:
        self.closed = True


class FakeConnection:
    def __init__(
        self,
        host: str,
        response: FakeResponse,
        requests: list[dict[str, object]],
    ) -> None:
        self.host = host
        self.response = response
        self.requests = requests
        self.sock = FakeSocket()
        self.closed = False

    def request(
        self,
        method: str,
        target: str,
        body: bytes | None = None,
        headers: dict[str, str] | None = None,
    ) -> None:
        self.requests.append(
            {"host": self.host, "method": method, "target": target, "headers": headers or {}}
        )

    def getresponse(self) -> FakeResponse:
        return self.response

    def close(self) -> None:
        self.closed = True


class FakeConnectionFactory:
    def __init__(self, responses: list[FakeResponse]) -> None:
        self.responses = list(responses)
        self.connections: list[FakeConnection] = []
        self.requests: list[dict[str, object]] = []

    def __call__(self, host: str, **_: object) -> FakeConnection:
        if not self.responses:
            raise AssertionError("unexpected network request")
        connection = FakeConnection(host, self.responses.pop(0), self.requests)
        self.connections.append(connection)
        return connection


class ZhihuDocumentImagesTests(unittest.TestCase):
    def test_raster_format_requires_approved_magic(self) -> None:
        self.assertEqual(raster_format(b"\xff\xd8\xff\x00"), "jpeg")
        self.assertEqual(raster_format(PNG_BYTES), "png")
        self.assertEqual(raster_format(b"GIF89a\x01\x00\x01\x00"), "gif")
        self.assertEqual(raster_format(b"RIFF\x00\x00\x00\x00WEBPVP8 "), "webp")
        avif = (20).to_bytes(4, "big") + b"ftypavif\x00\x00\x00\x00mif1"
        self.assertEqual(raster_format(avif), "avif")
        self.assertIsNone(raster_format(b"<svg><script>bad</script></svg>"))

    def test_fetches_deduplicated_allowlisted_urls_and_retains_existing_map(self) -> None:
        url = "https://pic1.zhimg.com/answer.png"
        body = f'<img data-original="{url}"><img data-original="//pic1.zhimg.com/answer.png">'
        existing = {"provided.png": "data:image/jpeg;base64,AQID"}
        factory = FakeConnectionFactory([FakeResponse(200, PNG_BYTES)])

        with patch("scripts.zhihu_document_images.http.client.HTTPSConnection", factory):
            merged = fetch_public_images(body, existing)

        self.assertEqual(merged["provided.png"], existing["provided.png"])
        self.assertEqual(merged[url], PNG_DATA_URI)
        self.assertEqual(merged["//pic1.zhimg.com/answer.png"], PNG_DATA_URI)
        self.assertEqual(len(factory.connections), 1)
        self.assertEqual(factory.requests[0]["target"], "/answer.png")
        self.assertEqual(factory.requests[0]["headers"], {})
        self.assertEqual(existing, {"provided.png": "data:image/jpeg;base64,AQID"})

    def test_uses_first_allowlisted_candidate_in_original_source_priority(self) -> None:
        body = (
            '<img data-original="https://evil.example/not-an-image.png" '
            'data-actualsrc="https://pic2.zhimg.com/original.png" '
            'src="https://pic3.zhimg.com/placeholder.png">'
        )
        factory = FakeConnectionFactory([FakeResponse(200, PNG_BYTES)])

        with patch("scripts.zhihu_document_images.http.client.HTTPSConnection", factory):
            merged = fetch_public_images(body, {})

        self.assertEqual(
            merged,
            {"https://pic2.zhimg.com/original.png": PNG_DATA_URI},
        )
        self.assertEqual(factory.requests[0]["host"], "pic2.zhimg.com")

    def test_falls_back_to_next_allowlisted_candidate_after_denial(self) -> None:
        body = (
            '<img data-original="https://pic1.zhimg.com/denied.png" '
            'data-actualsrc="https://pic2.zhimg.com/fallback.png" '
            'src="https://pic3.zhimg.com/placeholder.png">'
        )
        factory = FakeConnectionFactory([FakeResponse(403), FakeResponse(200, PNG_BYTES)])

        with patch("scripts.zhihu_document_images.http.client.HTTPSConnection", factory):
            merged = fetch_public_images(body, {})

        self.assertEqual(merged, {"https://pic2.zhimg.com/fallback.png": PNG_DATA_URI})
        self.assertEqual(
            [request["host"] for request in factory.requests],
            ["pic1.zhimg.com", "pic2.zhimg.com"],
        )

    def test_supplied_mapping_for_any_candidate_prevents_network_fetch(self) -> None:
        body = (
            '<img data-original="https://pic1.zhimg.com/original.png" '
            'src="https://pic2.zhimg.com/supplied.png">'
        )
        existing = {"https://pic2.zhimg.com/supplied.png": PNG_DATA_URI}
        factory = FakeConnectionFactory([])

        with patch("scripts.zhihu_document_images.http.client.HTTPSConnection", factory):
            merged = fetch_public_images(body, existing)

        self.assertEqual(merged, existing)
        self.assertEqual(factory.connections, [])

    def test_rejects_untrusted_schemes_hosts_credentials_and_suffixes(self) -> None:
        body = (
            '<img src="http://pic1.zhimg.com/a.png">'
            '<img src="https://pic1.zhimg.com.evil.example/b.png">'
            '<img src="https://user@pic1.zhimg.com/c.png">'
            '<img src="https://www.zhihu.com/d.png">'
        )
        factory = FakeConnectionFactory([])

        with patch("scripts.zhihu_document_images.http.client.HTTPSConnection", factory):
            merged = fetch_public_images(body, {"existing": PNG_DATA_URI})

        self.assertEqual(merged, {"existing": PNG_DATA_URI})
        self.assertEqual(factory.connections, [])

    def test_follows_only_an_allowlisted_https_redirect(self) -> None:
        body = '<img src="//pic1.zhimg.com/start.png">'
        factory = FakeConnectionFactory(
            [
                FakeResponse(302, headers={"Location": "https://pic2.zhimg.com/final.png"}),
                FakeResponse(200, PNG_BYTES),
            ]
        )

        with patch("scripts.zhihu_document_images.http.client.HTTPSConnection", factory):
            merged = fetch_public_images(body, {})

        self.assertEqual(merged, {"//pic1.zhimg.com/start.png": PNG_DATA_URI})
        self.assertEqual(
            [request["host"] for request in factory.requests], ["pic1.zhimg.com", "pic2.zhimg.com"]
        )
        self.assertTrue(all(request["headers"] == {} for request in factory.requests))

    def test_external_redirect_is_rejected_before_following(self) -> None:
        factory = FakeConnectionFactory(
            [FakeResponse(302, headers={"Location": "https://evil.example/redirect.png"})]
        )

        with patch("scripts.zhihu_document_images.http.client.HTTPSConnection", factory):
            merged = fetch_public_images('<img src="https://pic1.zhimg.com/a.png">', {})

        self.assertEqual(merged, {})
        self.assertEqual(len(factory.connections), 1)
        self.assertTrue(factory.connections[0].closed)

    def test_denials_and_non_raster_bytes_remain_unmapped(self) -> None:
        body = (
            '<img src="https://pic1.zhimg.com/denied.png">'
            '<img src="https://pic2.zhimg.com/svg.png">'
        )
        factory = FakeConnectionFactory(
            [FakeResponse(403), FakeResponse(200, b"<svg><script>not raster</script></svg>")]
        )

        with patch("scripts.zhihu_document_images.http.client.HTTPSConnection", factory):
            merged = fetch_public_images(body, {})

        self.assertEqual(merged, {})
        self.assertEqual(len(factory.connections), 2)

    def test_limits_response_bytes_before_accepting_image(self) -> None:
        response = FakeResponse(200, PNG_BYTES, headers={"Content-Length": "100"})
        factory = FakeConnectionFactory([response])

        with (
            patch("scripts.zhihu_document_images.MAX_IMAGE_BYTES", 32),
            patch("scripts.zhihu_document_images.http.client.HTTPSConnection", factory),
        ):
            merged = fetch_public_images('<img src="https://pic1.zhimg.com/a.png">', {})

        self.assertEqual(merged, {})
        self.assertEqual(response.read_sizes, [])

    def test_global_download_byte_budget_stops_following_images(self) -> None:
        body = '<img src="https://pic1.zhimg.com/a.png"><img src="https://pic2.zhimg.com/b.png">'
        response = FakeResponse(200, PNG_BYTES)
        factory = FakeConnectionFactory([response])

        with (
            patch("scripts.zhihu_document_images.MAX_IMAGE_BYTES", 1024),
            patch("scripts.zhihu_document_images.MAX_TOTAL_IMAGE_BYTES", 10),
            patch("scripts.zhihu_document_images.http.client.HTTPSConnection", factory),
        ):
            merged = fetch_public_images(body, {})

        self.assertEqual(merged, {})
        self.assertEqual(len(factory.connections), 1)
        self.assertEqual(sum(response.read_sizes), 10)

    def test_bounds_total_bytes_encoded_size_and_image_count(self) -> None:
        body = '<img src="https://pic1.zhimg.com/a.png"><img src="https://pic2.zhimg.com/b.png">'
        factory = FakeConnectionFactory([FakeResponse(200, PNG_BYTES)])

        with (
            patch("scripts.zhihu_document_images.MAX_IMAGE_COUNT", 1),
            patch("scripts.zhihu_document_images.MAX_TOTAL_ENCODED_BYTES", 1),
            patch("scripts.zhihu_document_images.http.client.HTTPSConnection", factory),
        ):
            merged = fetch_public_images(body, {})

        self.assertEqual(merged, {})
        self.assertEqual(len(factory.connections), 1)

    def test_total_duration_expiry_stops_before_opening_connection(self) -> None:
        factory = FakeConnectionFactory([])
        with (
            patch("scripts.zhihu_document_images.http.client.HTTPSConnection", factory),
            patch("scripts.zhihu_document_images.time.monotonic", side_effect=[0.0, 31.0]),
        ):
            merged = fetch_public_images('<img src="https://pic1.zhimg.com/a.png">', {})

        self.assertEqual(merged, {})
        self.assertEqual(factory.connections, [])

    def test_child_timeout_returns_existing_map_and_uses_json_stdin(self) -> None:
        body = '<img src="https://pic1.zhimg.com/a.png">'
        existing = {"supplied.png": PNG_DATA_URI}
        timeout = subprocess.TimeoutExpired(cmd="image-worker", timeout=32.0)

        with patch("scripts.zhihu_document_images.subprocess.run", side_effect=timeout) as run:
            merged = prepare_public_images(body, existing)

        self.assertEqual(merged, existing)
        arguments, options = run.call_args
        self.assertEqual(arguments[0][2], "--worker")
        self.assertEqual(
            json.loads(options["input"].decode("utf-8")),
            {
                "body_html": body,
                "existing": existing,
            },
        )
        self.assertEqual(options["timeout"], 32.0)
        self.assertNotIn("env", options)


if __name__ == "__main__":
    unittest.main()
