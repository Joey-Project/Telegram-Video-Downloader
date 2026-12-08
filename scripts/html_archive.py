"""Build an offline HTML archive using the vendored SingleFile CLI."""

from __future__ import annotations

import argparse
import ipaddress
import json
import os
import re
import select
import socket
import socketserver
import subprocess
import sys
import tempfile
import threading
import time
from contextlib import contextmanager
from datetime import datetime
from html.parser import HTMLParser
from pathlib import Path
from urllib.parse import urlsplit

MAX_ARCHIVE_BYTES = 40 * 1024 * 1024
MAX_NETWORK_BYTES = 120 * 1024 * 1024
MAX_METADATA_BYTES = 256 * 1024
OFFLINE_HEAD = (
    '<meta charset="utf-8">'
    '<meta http-equiv="Content-Security-Policy" '
    "content=\"default-src 'none'; img-src data: blob:; font-src data:; "
    "style-src 'unsafe-inline' data:; media-src data: blob:; frame-src data: blob:; "
    "base-uri 'none'; form-action 'none'\">"
)
CHROME_LAUNCHER = """#!/bin/sh
muted=false
proxy=false
bypass=false
for argument do
    case "$argument" in
        --no-sandbox|--no-sandbox=*|--no-proxy-server|--no-proxy-server=*) exit 1 ;;
        --mute-audio) muted=true ;;
        --proxy-server=*)
            [ "$argument" = "--proxy-server=$HTML_ARCHIVE_PROXY" ] || exit 1
            proxy=true
            ;;
        --proxy-bypass-list=*)
            [ "$argument" = '--proxy-bypass-list=<-loopback>' ] || exit 1
            bypass=true
            ;;
    esac
done
[ "$muted" = true ] && [ "$proxy" = true ] && [ "$bypass" = true ] || exit 1
exec "$HTML_ARCHIVE_CHROME" "$@"
"""


class ArchiveError(ValueError):
    """A capture failure that can be reported without revealing the page content."""


def checked_capture_url(url: str) -> str:
    try:
        if len(url) <= 8192 and not re.search(r"[\x00-\x20\x7f\\]", url):
            parsed = urlsplit(url)
            if (
                parsed.scheme in {"http", "https"}
                and parsed.hostname
                and "@" not in parsed.netloc
                and not parsed.netloc.endswith(":")
                and parsed.port != 0
            ):
                return url
    except ValueError:
        pass
    raise ArchiveError("Enter a public HTTP or HTTPS webpage URL.")


def public_endpoints(host: str, port: int) -> list[tuple[int, tuple]]:
    endpoints = []
    for family, _, _, _, address in socket.getaddrinfo(host, port, type=socket.SOCK_STREAM):
        if family not in {socket.AF_INET, socket.AF_INET6}:
            continue
        ip = ipaddress.ip_address(address[0])
        if isinstance(ip, ipaddress.IPv6Address):
            if ip.is_site_local:
                continue
            if ip.ipv4_mapped:
                ip = ip.ipv4_mapped
        if ip.is_global and not (ip.is_multicast or ip.is_reserved):
            endpoints.append((family, address))
    return endpoints


class CaptureProxy(socketserver.ThreadingTCPServer):
    daemon_threads = True

    def __init__(self) -> None:
        super().__init__(("127.0.0.1", 0), ProxyConnection)
        self.slots = threading.BoundedSemaphore(48)
        self.lock = threading.Lock()
        self.remaining = MAX_NETWORK_BYTES
        self.next_progress = time.monotonic() + 5

    def record_download(self, size: int) -> bool:
        with self.lock:
            self.remaining -= size
            if self.remaining < 0:
                return False
            now = time.monotonic()
            if now >= self.next_progress:
                print("Receiving webpage resources.", file=sys.stderr, flush=True)
                self.next_progress = now + 5
            return True


class ProxyConnection(socketserver.BaseRequestHandler):
    server: CaptureProxy

    def request_head(self) -> tuple[bytes, list[bytes], bytes]:
        request = bytearray()
        while b"\r\n\r\n" not in request:
            chunk = self.request.recv(4096)
            if not chunk:
                raise EOFError
            request.extend(chunk)
            if len(request) > 32 * 1024:
                raise ValueError
        head, _, pending = bytes(request).partition(b"\r\n\r\n")
        first_line, *headers = head.split(b"\r\n")
        return first_line, headers, pending

    def connect(self, hostname: str, port: int) -> socket.socket:
        # Connect to the exact address that passed the public-address check.
        for family, address in public_endpoints(hostname, port):
            candidate = socket.socket(family, socket.SOCK_STREAM)
            candidate.settimeout(4)
            try:
                candidate.connect(address)
            except OSError:
                candidate.close()
                continue
            return candidate
        raise OSError("No reachable public endpoint")

    def upstream_request(self) -> tuple[str, int, bool, bytes]:
        first_line, headers, pending = self.request_head()
        method, target, version = first_line.decode("ascii").split(" ")
        if version not in {"HTTP/1.0", "HTTP/1.1"}:
            raise ValueError
        if method == "CONNECT":
            parsed = urlsplit(f"//{target}")
            if (
                not parsed.hostname
                or not parsed.port
                or parsed.username is not None
                or parsed.path
                or parsed.query
                or parsed.fragment
            ):
                raise ValueError
            return parsed.hostname, parsed.port, True, pending

        parsed = urlsplit(checked_capture_url(target))
        if parsed.scheme != "http":
            raise ValueError
        path = parsed.path or "/"
        if parsed.query:
            path += "?" + parsed.query
        forwarded = [
            f"{method} {path} {version}".encode("ascii"),
            f"Host: {parsed.netloc}".encode("ascii"),
            b"Connection: close",
        ]
        for header in headers:
            key, separator, _ = header.partition(b":")
            if not separator or not re.fullmatch(rb"[!#$%&'*+.^_`|~0-9A-Za-z-]+", key):
                raise ValueError
            key = key.lower()
            if key not in {b"host", b"connection", b"proxy-connection", b"proxy-authorization"}:
                forwarded.append(header)
        request = b"\r\n".join(forwarded) + b"\r\n\r\n" + pending
        return parsed.hostname, parsed.port or 80, False, request

    def relay(self, remote: socket.socket) -> None:
        remote.settimeout(10)
        peers = {self.request: remote, remote: self.request}
        while peers:
            readable, _, _ = select.select(list(peers), [], [], 35)
            if not readable:
                return
            for source in readable:
                target = peers[source]
                chunk = source.recv(64 * 1024)
                if not chunk:
                    peers.pop(source)
                    target.shutdown(socket.SHUT_WR)
                    continue
                if source is remote and not self.server.record_download(len(chunk)):
                    return
                target.sendall(chunk)

    def handle(self) -> None:
        if not self.server.slots.acquire(blocking=False):
            return
        try:
            self.request.settimeout(10)
            hostname, port, tunnel, pending = self.upstream_request()
            try:
                remote = self.connect(hostname, port)
            except OSError:
                self.request.sendall(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n")
                return
            with remote:
                if tunnel:
                    self.request.sendall(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                if pending:
                    remote.sendall(pending)
                self.relay(remote)
        except (EOFError, OSError, ValueError):
            return
        finally:
            self.server.slots.release()


@contextmanager
def capture_proxy():
    with CaptureProxy() as server:
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            yield server
        finally:
            server.shutdown()
            thread.join()


class SnapshotParser(HTMLParser):
    def __init__(self, markup: str) -> None:
        super().__init__()
        self.markup = markup
        self.line_start = 0
        self.line_number = 1
        self.head_end = None
        self.meta_removals = []
        self.in_title = False
        self.title = []
        self.has_body = False

    def tag_bounds(self) -> tuple[int, int]:
        line_number, column = self.getpos()
        while self.line_number < line_number:
            self.line_start = self.markup.index("\n", self.line_start) + 1
            self.line_number += 1
        start = self.line_start + column
        return start, start + len(self.get_starttag_text())

    def handle_starttag(self, tag, attrs):
        if tag == "head" and self.head_end is None:
            _, self.head_end = self.tag_bounds()
        elif tag == "meta":
            if any(
                key == "http-equiv"
                and value
                and value.strip().lower() in {"refresh", "content-security-policy"}
                for key, value in attrs
            ):
                self.meta_removals.append((*self.tag_bounds(), ""))
        elif tag == "title" and not self.has_body:
            self.in_title = True
        elif tag == "body":
            self.has_body = True

    def handle_endtag(self, tag):
        if tag == "title":
            self.in_title = False

    def handle_data(self, data):
        if self.in_title:
            self.title.append(data)


def prepare_snapshot(markup: str) -> tuple[str, str]:
    parser = SnapshotParser(markup)
    parser.feed(markup)
    parser.close()
    if parser.head_end is None or not parser.has_body:
        raise ArchiveError("SingleFile did not produce a complete HTML document.")
    ranges = parser.meta_removals + [(parser.head_end, parser.head_end, OFFLINE_HEAD)]
    parts = []
    previous = 0
    for start, end, replacement in sorted(ranges):
        parts.extend((markup[previous:start], replacement))
        previous = end
    parts.append(markup[previous:])
    return "".join(parts), "".join(parser.title).strip()


def write_archive(output_dir: Path, title: str, content: str) -> Path:
    data = content.encode("utf-8")
    if len(data) > MAX_ARCHIVE_BYTES:
        raise ArchiveError("The resulting HTML archive exceeded the file size limit.")
    title = re.sub(r'[<>:"/\\|?*\x00-\x1f\x7f]', "_", title)
    title = title.encode("utf-8")[:160].decode("utf-8", errors="ignore").strip(" ._")
    timestamp = datetime.now().strftime("%Y%m%d-%H%M%S")
    stem = f"{timestamp}-{title or 'webpage'}"
    output_dir = output_dir.resolve(strict=True)
    with tempfile.NamedTemporaryFile(dir=output_dir) as staging:
        staging.write(data)
        staging.flush()
        for index in range(1, 1001):
            name = f"{stem}.html" if index == 1 else f"{stem}-{index}.html"
            path = output_dir / name
            try:
                os.link(staging.name, path)
            except FileExistsError:
                continue
            return path
    raise ArchiveError("Could not allocate an available HTML archive filename.")


def check_capture_response(metadata: bytes) -> None:
    try:
        if len(metadata) <= MAX_METADATA_BYTES:
            status = json.loads(metadata)["response"]["status"]
            if type(status) is int and 100 <= status <= 599:
                if 200 <= status < 300:
                    return
                raise ArchiveError(f"The webpage returned HTTP {status}.")
    except (KeyError, TypeError, UnicodeError, json.JSONDecodeError):
        pass
    raise ArchiveError("SingleFile did not report the webpage response status.")


def capture(url: str, output_dir: Path, chrome: Path, single_file: Path) -> Path:
    url = checked_capture_url(url)
    if not single_file.is_file() or not os.access(single_file, os.X_OK):
        raise ArchiveError("The pinned SingleFile CLI is not installed on this Mac.")
    if not chrome.is_file() or not os.access(chrome, os.X_OK):
        raise ArchiveError("The configured Chrome executable is unavailable.")
    with tempfile.TemporaryDirectory(prefix="telegram-html-archive-") as directory:
        scratch = Path(directory)
        output = scratch / "snapshot.html"
        metadata_path = scratch / "capture.json"
        launcher = scratch / "chrome"
        launcher.write_text(CHROME_LAUNCHER, encoding="utf-8")
        launcher.chmod(0o700)
        env = {
            "PATH": os.defpath,
            "HOME": str(scratch),
            "TMPDIR": str(scratch),
            "HTML_ARCHIVE_CHROME": str(chrome),
            "DENO_NO_UPDATE_CHECK": "1",
        }
        with capture_proxy() as proxy, metadata_path.open("wb") as metadata:
            host, port = proxy.server_address
            proxy_url = f"http://{host}:{port}"
            env["HTML_ARCHIVE_PROXY"] = proxy_url
            print("Capturing the webpage with SingleFile.", file=sys.stderr, flush=True)
            result = subprocess.run(
                [
                    str(single_file),
                    url,
                    str(output),
                    f"--browser-executable-path={launcher}",
                    "--browser-arg=--mute-audio",
                    f"--browser-arg=--proxy-server={proxy_url}",
                    "--browser-arg=--proxy-bypass-list=<-loopback>",
                    "--browser-arg=--disable-quic",
                    "--browser-arg=--force-webrtc-ip-handling-policy=disable_non_proxied_udp",
                    "--block-scripts=true",
                    "--block-audios=true",
                    "--block-videos=true",
                    "--compress-content=false",
                    "--compress-html=false",
                    "--dump-json=true",
                    "--max-resource-size-enabled=true",
                    "--max-resource-size=10",
                    f"--http-proxy-server={proxy_url}",
                ],
                env=env,
                cwd=scratch,
                stdout=metadata,
                stderr=subprocess.DEVNULL,
                timeout=120,
                check=False,
            )
            if proxy.remaining < 0:
                raise ArchiveError("The webpage exceeded the HTML capture download limit.")
        if result.returncode != 0 or not output.is_file():
            raise ArchiveError("SingleFile could not capture the webpage.")
        with metadata_path.open("rb") as metadata:
            check_capture_response(metadata.read(MAX_METADATA_BYTES + 1))
        with output.open("rb") as snapshot:
            data = snapshot.read(MAX_ARCHIVE_BYTES + 1)
        if len(data) > MAX_ARCHIVE_BYTES:
            raise ArchiveError("The resulting HTML archive exceeded the file size limit.")
        markup, title = prepare_snapshot(data.decode("utf-8"))
        return write_archive(output_dir, title or urlsplit(url).hostname or "webpage", markup)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--url", required=True)
    parser.add_argument("--output-dir", required=True, type=Path)
    parser.add_argument("--chrome", required=True, type=Path)
    parser.add_argument("--single-file", required=True, type=Path)
    args = parser.parse_args()
    try:
        path = capture(args.url, args.output_dir, args.chrome, args.single_file)
    except ArchiveError as error:
        print(error, file=sys.stderr)
        return 1
    except subprocess.TimeoutExpired:
        print("SingleFile reached its webpage capture time limit.", file=sys.stderr)
        return 1
    except (OSError, UnicodeError):
        print("Could not read or save the HTML archive.", file=sys.stderr)
        return 1
    print(path)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
