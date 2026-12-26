#!/usr/bin/env python3
"""Send one verified original file as a reply from the configured Telegram bot."""

from __future__ import annotations

import asyncio
import contextlib
import fcntl
import hashlib
import json
import logging
import os
import pwd
import re
import secrets
import select
import stat
import sys
import time
from dataclasses import dataclass
from pathlib import Path
from typing import Any

MAX_REQUEST_BYTES = 64 * 1024
MAX_CREDENTIAL_BYTES = 8 * 1024
REQUEST_READ_TIMEOUT_SECONDS = 10
PART_SIZE = 512 * 1024
# Conservative fixed cap: Telegram documents 4,000 default/non-Premium parts.
MAX_FILE_PARTS = 4000
MAX_FILE_BYTES = PART_SIZE * MAX_FILE_PARTS
BIG_FILE_THRESHOLD = 10 * 1024 * 1024
MAX_DEADLINE_SECONDS = 30 * 60
MAX_ALBUM_FILES = 10
RPC_TIMEOUT_SECONDS = 45
DISCONNECT_TIMEOUT_SECONDS = 5
SESSION_LOCK_WAIT_SECONDS = 30
MAX_SESSION_RECORD_BYTES = 8 * 1024
UPLOAD_CONCURRENCY = 4
REPLY_CATEGORIES = frozenset(
    {
        "bot_identity_invalid",
        "credentials_unavailable",
        "deadline_exceeded",
        "dependency_unavailable",
        "delivery_unknown",
        "file_changed",
        "file_integrity_error",
        "file_too_large",
        "file_unavailable",
        "internal_error",
        "invalid_request",
        "rate_limited",
        "request_timeout",
        "session_busy",
        "session_storage_unavailable",
        "storage_unavailable",
        "telegram_error",
    }
)
REPLY_PHASES = frozenset({"auth", "upload_part", "final_send"})
DIAGNOSTIC_KINDS = frozenset(
    {"network_error", "rpc_error", "timeout", "random_id_duplicate", "rate_limited"}
)
API_HASH = re.compile(r"[0-9a-fA-F]{32}\Z")
SHA256 = re.compile(r"[0-9a-f]{64}\Z")
REQUEST_FIELDS = frozenset(
    {
        "bot_token",
        "credentials_path",
        "chat_id",
        "reply_to_message_id",
        "random_id",
        "file_path",
        "file_name",
        "expected_sha256",
    }
)
SINGLE_IMAGE_REQUEST_FIELDS = REQUEST_FIELDS | {"image_document"}
OUTER_REQUEST_FIELDS = frozenset(
    {"bot_token", "credentials_path", "chat_id", "reply_to_message_id"}
)
FILE_REQUEST_FIELDS = frozenset(
    {"random_id", "file_path", "file_name", "expected_sha256"}
)
ALBUM_REQUEST_FIELDS = OUTER_REQUEST_FIELDS | {"files"}


class ReplyError(Exception):
    """A failure represented by a safe category and optional fixed diagnostics."""

    def __init__(
        self,
        category: str,
        *,
        phase: str | None = None,
        diagnostic_kind: str | None = None,
        rpc_code: int | None = None,
        file_index: int | None = None,
        auth_lost: bool = False,
    ):
        self.category = category
        self.phase = phase
        self.diagnostic_kind = diagnostic_kind
        self.rpc_code = rpc_code
        self.file_index = file_index
        self.auth_lost = auth_lost
        super().__init__(category)


@dataclass(frozen=True)
class ReplyRequest:
    bot_token: str
    credentials_path: Path
    chat_id: int
    reply_to_message_id: int
    random_id: int
    file_path: Path
    file_name: str
    expected_sha256: str
    image_document: bool = False


@dataclass(frozen=True)
class ReplyFileRequest:
    random_id: int
    file_path: Path
    file_name: str
    expected_sha256: str


@dataclass(frozen=True)
class ReplyAlbumRequest:
    bot_token: str
    credentials_path: Path
    chat_id: int
    reply_to_message_id: int
    files: tuple[ReplyFileRequest, ...]


@dataclass(frozen=True)
class TelegramBindings:
    client_type: type
    string_session_type: type
    auth_loss_error_types: tuple[type[Exception], ...]
    user_migrate_error_type: type[Exception]
    input_peer_user_type: type
    input_media_uploaded_document_type: type
    document_attribute_filename_type: type
    input_reply_to_message_type: type
    send_media_request_type: type
    upload_media_request_type: type
    send_multi_media_request_type: type
    input_document_type: type
    input_media_document_type: type
    input_single_media_type: type
    save_file_part_request_type: type
    save_big_file_part_request_type: type
    input_file_type: type
    input_file_big_type: type


def _load_telethon() -> TelegramBindings:
    try:
        from telethon import TelegramClient
        from telethon.errors import (
            AuthKeyDuplicatedError,
            AuthKeyInvalidError,
            AuthKeyNotFound,
            AuthKeyUnregisteredError,
            SessionExpiredError,
            SessionRevokedError,
            UnauthorizedError,
            UserMigrateError,
        )
        from telethon.sessions import StringSession
        from telethon.tl.functions.messages import (
            SendMediaRequest,
            SendMultiMediaRequest,
            UploadMediaRequest,
        )
        from telethon.tl.functions.upload import (
            SaveBigFilePartRequest,
            SaveFilePartRequest,
        )
        from telethon.tl.types import (
            DocumentAttributeFilename,
            InputDocument,
            InputFile,
            InputFileBig,
            InputMediaDocument,
            InputMediaUploadedDocument,
            InputPeerUser,
            InputReplyToMessage,
            InputSingleMedia,
        )
    except Exception:
        raise ReplyError("dependency_unavailable") from None
    return TelegramBindings(
        client_type=TelegramClient,
        string_session_type=StringSession,
        auth_loss_error_types=(
            AuthKeyDuplicatedError,
            AuthKeyInvalidError,
            AuthKeyNotFound,
            AuthKeyUnregisteredError,
            SessionExpiredError,
            SessionRevokedError,
            UnauthorizedError,
        ),
        user_migrate_error_type=UserMigrateError,
        input_peer_user_type=InputPeerUser,
        input_media_uploaded_document_type=InputMediaUploadedDocument,
        document_attribute_filename_type=DocumentAttributeFilename,
        input_reply_to_message_type=InputReplyToMessage,
        send_media_request_type=SendMediaRequest,
        upload_media_request_type=UploadMediaRequest,
        send_multi_media_request_type=SendMultiMediaRequest,
        input_document_type=InputDocument,
        input_media_document_type=InputMediaDocument,
        input_single_media_type=InputSingleMedia,
        save_file_part_request_type=SaveFilePartRequest,
        save_big_file_part_request_type=SaveBigFilePartRequest,
        input_file_type=InputFile,
        input_file_big_type=InputFileBig,
    )


def _real_home() -> Path:
    try:
        home = Path(pwd.getpwuid(os.getuid()).pw_dir)
    except (KeyError, OSError):
        raise ReplyError("credentials_unavailable") from None
    if not home.is_absolute():
        raise ReplyError("credentials_unavailable")
    return home


def _path_text(value: Any, category: str = "invalid_request") -> Path:
    if not isinstance(value, str) or not value or "\0" in value:
        raise ReplyError(category)
    try:
        encoded = value.encode("utf-8")
    except UnicodeError:
        raise ReplyError(category) from None
    path = Path(value)
    if len(encoded) > 4096 or not path.is_absolute() or ".." in path.parts:
        raise ReplyError(category)
    return path


def _validate_outer_request(value: dict[str, Any], home: Path) -> tuple[str, Path, int, int]:
    token = value["bot_token"]
    chat_id = value["chat_id"]
    reply_id = value["reply_to_message_id"]
    if (
        not isinstance(token, str)
        or not token
        or len(token) > 256
        or any(character.isspace() for character in token)
    ):
        raise ReplyError("invalid_request")
    if type(chat_id) is not int or not 0 < chat_id <= (1 << 63) - 1:
        raise ReplyError("invalid_request")
    if type(reply_id) is not int or not 0 < reply_id <= (1 << 31) - 1:
        raise ReplyError("invalid_request")

    credentials_path = _path_text(value["credentials_path"], "credentials_unavailable")
    expected_credentials = home / ".config/telegram-video-downloader/mtproto.json"
    if credentials_path != expected_credentials:
        raise ReplyError("invalid_request")

    return token, credentials_path, chat_id, reply_id


def _validate_file_request(value: Any) -> ReplyFileRequest:
    if not isinstance(value, dict) or set(value) != FILE_REQUEST_FIELDS:
        raise ReplyError("invalid_request")
    random_id = value["random_id"]
    file_name = value["file_name"]
    expected_sha256 = value["expected_sha256"]
    if type(random_id) is not int or not -(1 << 63) <= random_id < (1 << 63) or random_id == 0:
        raise ReplyError("invalid_request")
    if (
        not isinstance(file_name, str)
        or not file_name
        or file_name in {".", ".."}
        or "/" in file_name
        or "\\" in file_name
        or any(ord(character) < 32 or ord(character) == 127 for character in file_name)
    ):
        raise ReplyError("invalid_request")
    try:
        if len(file_name.encode("utf-8")) > 255:
            raise ReplyError("invalid_request")
    except UnicodeError:
        raise ReplyError("invalid_request") from None
    if not isinstance(expected_sha256, str) or not SHA256.fullmatch(expected_sha256):
        raise ReplyError("invalid_request")

    return ReplyFileRequest(
        random_id=random_id,
        file_path=_path_text(value["file_path"]),
        file_name=file_name,
        expected_sha256=expected_sha256,
    )


def validate_request(value: Any, home: Path | None = None) -> ReplyRequest | ReplyAlbumRequest:
    if not isinstance(value, dict):
        raise ReplyError("invalid_request")
    home = home or _real_home()
    fields = set(value)
    if fields in (REQUEST_FIELDS, SINGLE_IMAGE_REQUEST_FIELDS):
        image_document = value.get("image_document", False)
        if type(image_document) is not bool:
            raise ReplyError("invalid_request")
        token, credentials_path, chat_id, reply_id = _validate_outer_request(value, home)
        file_request = _validate_file_request(
            {field: value[field] for field in FILE_REQUEST_FIELDS}
        )
        return ReplyRequest(
            bot_token=token,
            credentials_path=credentials_path,
            chat_id=chat_id,
            reply_to_message_id=reply_id,
            random_id=file_request.random_id,
            file_path=file_request.file_path,
            file_name=file_request.file_name,
            expected_sha256=file_request.expected_sha256,
            image_document=image_document,
        )
    if fields != ALBUM_REQUEST_FIELDS:
        raise ReplyError("invalid_request")

    files_value = value["files"]
    if not isinstance(files_value, list) or not 2 <= len(files_value) <= MAX_ALBUM_FILES:
        raise ReplyError("invalid_request")
    files = tuple(_validate_file_request(item) for item in files_value)
    if len({item.random_id for item in files}) != len(files):
        raise ReplyError("invalid_request")

    token, credentials_path, chat_id, reply_id = _validate_outer_request(value, home)
    return ReplyAlbumRequest(
        bot_token=token,
        credentials_path=credentials_path,
        chat_id=chat_id,
        reply_to_message_id=reply_id,
        files=files,
    )


def _open_directory_path(path: Path) -> int:
    flags = (
        os.O_RDONLY
        | getattr(os, "O_DIRECTORY", 0)
        | getattr(os, "O_NOFOLLOW", 0)
        | getattr(os, "O_CLOEXEC", 0)
    )
    descriptor = os.open(path.anchor, flags)
    try:
        for component in path.parts[1:]:
            next_descriptor = os.open(component, flags, dir_fd=descriptor)
            os.close(descriptor)
            descriptor = next_descriptor
        return descriptor
    except OSError:
        os.close(descriptor)
        raise


def _check_private_directory(descriptor: int) -> None:
    info = os.fstat(descriptor)
    if (
        not stat.S_ISDIR(info.st_mode)
        or info.st_uid != os.getuid()
        or stat.S_IMODE(info.st_mode) != 0o700
    ):
        raise ReplyError("storage_unavailable")


def _read_bounded(descriptor: int, limit: int) -> bytes:
    chunks: list[bytes] = []
    remaining = limit + 1
    while remaining:
        chunk = os.read(descriptor, min(remaining, 4096))
        if not chunk:
            break
        chunks.append(chunk)
        remaining -= len(chunk)
    result = b"".join(chunks)
    if len(result) > limit:
        raise ReplyError("credentials_unavailable")
    return result


def read_credentials(path: Path, home: Path | None = None) -> dict[str, Any]:
    home = home or _real_home()
    if path != home / ".config/telegram-video-downloader/mtproto.json":
        raise ReplyError("credentials_unavailable")
    directory_fd = None
    descriptor = None
    try:
        directory_fd = _open_directory_path(path.parent)
        _check_private_directory(directory_fd)
        descriptor = os.open(
            path.name,
            os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0) | getattr(os, "O_CLOEXEC", 0),
            dir_fd=directory_fd,
        )
        info = os.fstat(descriptor)
        if (
            not stat.S_ISREG(info.st_mode)
            or info.st_uid != os.getuid()
            or stat.S_IMODE(info.st_mode) != 0o600
            or info.st_nlink != 1
            or info.st_size > MAX_CREDENTIAL_BYTES
        ):
            raise ReplyError("credentials_unavailable")
        raw = _read_bounded(descriptor, MAX_CREDENTIAL_BYTES)
        values = json.loads(raw.decode("utf-8"))
    except ReplyError:
        raise
    except Exception:
        raise ReplyError("credentials_unavailable") from None
    finally:
        if descriptor is not None:
            os.close(descriptor)
        if directory_fd is not None:
            os.close(directory_fd)
    if (
        not isinstance(values, dict)
        or set(values) != {"api_id", "api_hash"}
        or type(values.get("api_id")) is not int
        or not 0 < values["api_id"] <= (1 << 31) - 1
        or not isinstance(values.get("api_hash"), str)
        or not API_HASH.fullmatch(values["api_hash"])
    ):
        raise ReplyError("credentials_unavailable")
    return {"api_id": values["api_id"], "api_hash": values["api_hash"]}


def _open_source_file(path: Path) -> tuple[int, int]:
    directory_fd = None
    descriptor = None
    try:
        directory_fd = _open_directory_path(path.parent)
        _check_private_directory(directory_fd)
        descriptor = os.open(
            path.name,
            os.O_RDONLY
            | getattr(os, "O_NOFOLLOW", 0)
            | getattr(os, "O_CLOEXEC", 0)
            | getattr(os, "O_NONBLOCK", 0),
            dir_fd=directory_fd,
        )
        info = os.fstat(descriptor)
        if (
            not stat.S_ISREG(info.st_mode)
            or info.st_uid != os.getuid()
            or stat.S_IMODE(info.st_mode) != 0o600
            or info.st_nlink != 1
        ):
            raise ReplyError("file_unavailable")
        if info.st_size <= 0:
            raise ReplyError("file_unavailable")
        if info.st_size > MAX_FILE_BYTES:
            raise ReplyError("file_too_large")
        return descriptor, info.st_size
    except ReplyError:
        if descriptor is not None:
            os.close(descriptor)
        raise
    except Exception:
        if descriptor is not None:
            os.close(descriptor)
        raise ReplyError("file_unavailable") from None
    finally:
        if directory_fd is not None:
            os.close(directory_fd)


def _safe_rpc_error(
    error: BaseException,
    phase: str,
    *,
    auth_lost: bool = False,
) -> ReplyError:
    if isinstance(error, ReplyError):
        return error
    name = type(error).__name__.casefold()
    diagnostic_kind = None
    try:
        rpc_code = getattr(error, "code", None)
    except Exception:
        rpc_code = None
    if type(rpc_code) is not int or not 0 < rpc_code <= 9999:
        rpc_code = None
    if "randomidduplicate" in name:
        category = "delivery_unknown"
        diagnostic_kind = "random_id_duplicate"
    elif "flood" in name:
        category = "rate_limited"
        diagnostic_kind = "rate_limited"
    elif isinstance(error, (asyncio.TimeoutError, TimeoutError)):
        category = "delivery_unknown" if phase == "final_send" else "request_timeout"
        diagnostic_kind = "timeout"
        rpc_code = None
    elif isinstance(error, (ConnectionError, OSError)):
        category = "delivery_unknown" if phase == "final_send" else "telegram_error"
        diagnostic_kind = "network_error"
        rpc_code = None
    else:
        category = "delivery_unknown" if phase == "final_send" else "telegram_error"
        if rpc_code is not None:
            diagnostic_kind = "rpc_error"
    return ReplyError(
        category,
        phase=phase if phase in REPLY_PHASES else None,
        diagnostic_kind=diagnostic_kind,
        rpc_code=rpc_code,
        auth_lost=auth_lost,
    )


def _failure_response(error: ReplyError) -> dict[str, Any]:
    category = error.category if error.category in REPLY_CATEGORIES else "internal_error"
    result: dict[str, Any] = {"ok": False, "error": category}
    if (
        category == "file_too_large"
        and type(error.file_index) is int
        and 0 <= error.file_index < 10
    ):
        result["file_index"] = error.file_index
    if error.phase in REPLY_PHASES:
        result["phase"] = error.phase
    if error.diagnostic_kind in DIAGNOSTIC_KINDS:
        diagnostic: dict[str, Any] = {"kind": error.diagnostic_kind}
        if type(error.rpc_code) is int and 0 < error.rpc_code <= 9999:
            diagnostic["rpc_code"] = error.rpc_code
        result["diagnostic"] = diagnostic
    return result


def _album_work_budget_seconds(file_count: int) -> int:
    if not 2 <= file_count <= MAX_ALBUM_FILES:
        raise ReplyError("invalid_request")
    return file_count * MAX_DEADLINE_SECONDS + 2 * RPC_TIMEOUT_SECONDS


def _bot_id_from_token(token: str) -> int | None:
    prefix, separator, secret = token.partition(":")
    if (
        not separator
        or not prefix.isascii()
        or not prefix.isdigit()
        or not secret
    ):
        return None
    try:
        bot_id = int(prefix)
    except ValueError:
        return None
    return bot_id if 0 < bot_id <= (1 << 63) - 1 else None


def _session_storage_failure() -> ReplyError:
    return ReplyError("session_storage_unavailable", phase="auth")


def _session_lock_failure() -> ReplyError:
    return ReplyError("session_busy", phase="auth")


def _session_identity_key(token_bot_id: int, credentials: dict[str, Any]) -> str:
    identity = json.dumps(
        [token_bot_id, credentials["api_id"], credentials["api_hash"]],
        separators=(",", ":"),
        ensure_ascii=True,
    ).encode("ascii")
    return hashlib.sha256(identity).hexdigest()


def _session_names(identity_key: str) -> tuple[str, str]:
    return (
        f"mtproto-reply-{identity_key}.json",
        f"mtproto-reply-{identity_key}.lock",
    )


def _checked_session_file(descriptor: int) -> os.stat_result:
    info = os.fstat(descriptor)
    if (
        not stat.S_ISREG(info.st_mode)
        or info.st_uid != os.getuid()
        or stat.S_IMODE(info.st_mode) != 0o600
        or info.st_nlink != 1
        or info.st_size > MAX_SESSION_RECORD_BYTES
    ):
        raise _session_storage_failure()
    return info


def _read_session_record(directory_fd: int, name: str) -> dict[str, str] | None:
    descriptor = None
    try:
        descriptor = os.open(
            name,
            os.O_RDONLY
            | getattr(os, "O_NOFOLLOW", 0)
            | getattr(os, "O_CLOEXEC", 0)
            | getattr(os, "O_NONBLOCK", 0),
            dir_fd=directory_fd,
        )
        _checked_session_file(descriptor)
        raw = _read_bounded(descriptor, MAX_SESSION_RECORD_BYTES)
        record = json.loads(raw.decode("utf-8"), object_pairs_hook=_unique_object)
    except FileNotFoundError:
        return None
    except ReplyError:
        raise _session_storage_failure() from None
    except Exception:
        raise _session_storage_failure() from None
    finally:
        if descriptor is not None:
            os.close(descriptor)
    if (
        not isinstance(record, dict)
        or set(record) != {"version", "token_sha256", "session"}
        or type(record.get("version")) is not int
        or record["version"] != 1
        or not isinstance(record.get("token_sha256"), str)
        or not SHA256.fullmatch(record["token_sha256"])
        or not isinstance(record.get("session"), str)
        or not record["session"]
    ):
        raise _session_storage_failure()
    try:
        session_size = len(record["session"].encode("ascii"))
    except UnicodeError:
        raise _session_storage_failure() from None
    if session_size > 4096:
        raise _session_storage_failure()
    return {"token_sha256": record["token_sha256"], "session": record["session"]}


def _open_session_lock(directory_fd: int, name: str) -> int:
    descriptor = None
    created = False
    flags = os.O_RDWR | getattr(os, "O_NOFOLLOW", 0) | getattr(os, "O_CLOEXEC", 0)
    try:
        try:
            descriptor = os.open(
                name,
                flags | os.O_CREAT | os.O_EXCL | getattr(os, "O_NONBLOCK", 0),
                0o600,
                dir_fd=directory_fd,
            )
            created = True
        except FileExistsError:
            descriptor = os.open(
                name,
                flags | getattr(os, "O_NONBLOCK", 0),
                dir_fd=directory_fd,
            )
        if created:
            os.fchmod(descriptor, 0o600)
        _checked_session_file(descriptor)
        return descriptor
    except Exception:
        if descriptor is not None:
            os.close(descriptor)
        raise _session_storage_failure() from None


def _atomic_save_session(
    directory_fd: int,
    name: str,
    token_fingerprint: str,
    session_value: str,
) -> dict[str, str]:
    try:
        session_bytes = session_value.encode("ascii")
    except UnicodeError:
        raise _session_storage_failure() from None
    if not session_bytes or len(session_bytes) > 4096:
        raise _session_storage_failure()
    record = {
        "version": 1,
        "token_sha256": token_fingerprint,
        "session": session_value,
    }
    raw = json.dumps(record, separators=(",", ":"), sort_keys=True).encode("utf-8")
    if len(raw) > MAX_SESSION_RECORD_BYTES:
        raise _session_storage_failure()

    temporary_name = f".{name}.{secrets.token_hex(16)}.tmp"
    descriptor = None
    try:
        _read_session_record(directory_fd, name)
        descriptor = os.open(
            temporary_name,
            os.O_WRONLY
            | os.O_CREAT
            | os.O_EXCL
            | getattr(os, "O_NOFOLLOW", 0)
            | getattr(os, "O_CLOEXEC", 0),
            0o600,
            dir_fd=directory_fd,
        )
        os.fchmod(descriptor, 0o600)
        offset = 0
        while offset < len(raw):
            written = os.write(descriptor, raw[offset:])
            if written <= 0:
                raise OSError("short session write")
            offset += written
        os.fsync(descriptor)
        _checked_session_file(descriptor)
        os.close(descriptor)
        descriptor = None
        os.replace(
            temporary_name,
            name,
            src_dir_fd=directory_fd,
            dst_dir_fd=directory_fd,
        )
        os.fsync(directory_fd)
    except ReplyError:
        raise
    except Exception:
        raise _session_storage_failure() from None
    finally:
        if descriptor is not None:
            os.close(descriptor)
        with contextlib.suppress(OSError):
            os.unlink(temporary_name, dir_fd=directory_fd)
    saved = _read_session_record(directory_fd, name)
    if saved != {"token_sha256": token_fingerprint, "session": session_value}:
        raise _session_storage_failure()
    return saved


def _remove_matching_session(
    directory_fd: int,
    name: str,
    expected: dict[str, str],
) -> None:
    current = _read_session_record(directory_fd, name)
    if current is None:
        return
    if current != expected:
        raise _session_storage_failure()
    try:
        os.unlink(name, dir_fd=directory_fd)
        os.fsync(directory_fd)
    except FileNotFoundError:
        return
    except Exception:
        raise _session_storage_failure() from None


def _is_auth_loss(error: BaseException, bindings: TelegramBindings) -> bool:
    return bool(bindings.auth_loss_error_types) and isinstance(
        error, bindings.auth_loss_error_types
    )


async def _disconnect_reply_client(client: Any) -> None:
    with contextlib.suppress(BaseException):
        await asyncio.wait_for(client.disconnect(), DISCONNECT_TIMEOUT_SECONDS)


def _client_session_value(client: Any) -> str:
    try:
        session_value = client.session.save()
        if not isinstance(session_value, str):
            raise ValueError("invalid session")
        session_bytes = session_value.encode("ascii")
        if not session_bytes or len(session_bytes) > 4096:
            raise ValueError("invalid session")
        return session_value
    except Exception:
        raise _session_storage_failure() from None


async def _cached_session_identity(
    client: Any,
    token_bot_id: int,
    deadline: float,
) -> bool:
    remaining = deadline - time.monotonic()
    if remaining <= 0:
        raise ReplyError("deadline_exceeded")
    await asyncio.wait_for(client.connect(), min(RPC_TIMEOUT_SECONDS, remaining))
    remaining = deadline - time.monotonic()
    if remaining <= 0:
        raise ReplyError("deadline_exceeded")
    bot = await asyncio.wait_for(
        client.get_me(input_peer=True), min(RPC_TIMEOUT_SECONDS, remaining)
    )
    if bot is None:
        return False
    cached_id = getattr(bot, "user_id", None)
    if type(cached_id) is int and cached_id == token_bot_id:
        return True
    raise ReplyError("bot_identity_invalid")


@contextlib.asynccontextmanager
async def _authenticated_reply_client(
    request: ReplyRequest | ReplyAlbumRequest,
    credentials: dict[str, Any],
    bindings: TelegramBindings,
    deadline: float,
):
    token_bot_id = _bot_id_from_token(request.bot_token)
    if token_bot_id is None:
        raise ReplyError("invalid_request")
    identity_key = _session_identity_key(token_bot_id, credentials)
    session_name, lock_name = _session_names(identity_key)
    directory_fd = None
    lock_fd = None
    client = None
    current_record = None
    invalidate_after_disconnect = False
    lock_deadline = min(deadline, time.monotonic() + SESSION_LOCK_WAIT_SECONDS)
    try:
        try:
            directory_fd = _open_directory_path(request.credentials_path.parent)
            try:
                _check_private_directory(directory_fd)
            except ReplyError:
                raise _session_storage_failure() from None
            lock_fd = _open_session_lock(directory_fd, lock_name)
        except ReplyError:
            raise
        except Exception:
            raise _session_storage_failure() from None

        while True:
            try:
                fcntl.flock(lock_fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
                break
            except BlockingIOError:
                if time.monotonic() >= lock_deadline:
                    raise _session_lock_failure() from None
                await asyncio.sleep(min(0.025, lock_deadline - time.monotonic()))
            except OSError:
                raise _session_storage_failure() from None

        token_fingerprint = hashlib.sha256(request.bot_token.encode("utf-8")).hexdigest()
        cached_record = _read_session_record(directory_fd, session_name)
        if cached_record is not None and cached_record["token_sha256"] == token_fingerprint:
            try:
                client = _create_reply_client(credentials, bindings, cached_record["session"])
                authorized = await _cached_session_identity(client, token_bot_id, deadline)
            except asyncio.CancelledError:
                raise
            except BaseException as error:
                if not _is_auth_loss(error, bindings):
                    if isinstance(error, ReplyError):
                        raise
                    raise _safe_rpc_error(error, "auth") from None
                authorized = False

            if authorized:
                current_record = cached_record
            else:
                await _disconnect_reply_client(client)
                client = None
                _remove_matching_session(directory_fd, session_name, cached_record)

        if client is None:
            client = _create_reply_client(credentials, bindings)
            await _authenticate_reply_client(
                client, request.bot_token, token_bot_id, bindings, deadline
            )
            session_value = _client_session_value(client)
            current_record = _atomic_save_session(
                directory_fd,
                session_name,
                token_fingerprint,
                session_value,
            )

        try:
            yield client
        except ReplyError as error:
            invalidate_after_disconnect = error.auth_lost
            raise
    finally:
        if client is not None:
            await _disconnect_reply_client(client)
        if (
            invalidate_after_disconnect
            and directory_fd is not None
            and current_record is not None
        ):
            with contextlib.suppress(ReplyError):
                _remove_matching_session(directory_fd, session_name, current_record)
        if lock_fd is not None:
            os.close(lock_fd)
        if directory_fd is not None:
            os.close(directory_fd)


async def _invoke(
    client: Any,
    request: Any,
    deadline: float,
    phase: str,
    bindings: TelegramBindings,
) -> Any:
    remaining = deadline - time.monotonic()
    if remaining <= 0:
        raise ReplyError("deadline_exceeded")
    try:
        return await asyncio.wait_for(client(request), min(RPC_TIMEOUT_SECONDS, remaining))
    except asyncio.CancelledError:
        raise
    except BaseException as error:
        raise _safe_rpc_error(
            error,
            phase,
            auth_lost=_is_auth_loss(error, bindings),
        ) from None


async def _flush_uploads(pending: list[asyncio.Task[Any]]) -> None:
    if not pending:
        return
    results = await asyncio.gather(*pending, return_exceptions=True)
    pending.clear()
    for result in results:
        if isinstance(result, asyncio.CancelledError):
            raise result
        if isinstance(result, BaseException):
            raise result
        if result is False:
            raise ReplyError("telegram_error", phase="upload_part")


async def _upload_parts(
    client: Any,
    descriptor: int,
    size: int,
    expected_sha256: str,
    bindings: TelegramBindings,
    deadline: float,
) -> tuple[int, int, str, str]:
    part_count = (size + PART_SIZE - 1) // PART_SIZE
    if not 1 <= part_count <= MAX_FILE_PARTS:
        raise ReplyError("file_too_large")
    file_id = int.from_bytes(os.urandom(8), "big") & ((1 << 63) - 1)
    if file_id == 0:
        file_id = 1
    sha256 = hashlib.sha256()
    md5 = hashlib.md5(usedforsecurity=False)
    pending: list[asyncio.Task[Any]] = []
    request_type = (
        bindings.save_big_file_part_request_type
        if size > BIG_FILE_THRESHOLD
        else bindings.save_file_part_request_type
    )
    for part_index in range(part_count):
        offset = part_index * PART_SIZE
        length = min(PART_SIZE, size - offset)
        try:
            part = await asyncio.to_thread(os.pread, descriptor, length, offset)
        except OSError:
            raise ReplyError("file_unavailable") from None
        if len(part) != length:
            raise ReplyError("file_changed")
        sha256.update(part)
        md5.update(part)
        if size > BIG_FILE_THRESHOLD:
            request = request_type(
                file_id=file_id,
                file_part=part_index,
                file_total_parts=part_count,
                bytes=part,
            )
        else:
            request = request_type(file_id=file_id, file_part=part_index, bytes=part)
        pending.append(
            asyncio.create_task(_invoke(client, request, deadline, "upload_part", bindings))
        )
        if len(pending) >= UPLOAD_CONCURRENCY:
            await _flush_uploads(pending)
    await _flush_uploads(pending)
    digest = sha256.hexdigest()
    if digest != expected_sha256:
        raise ReplyError("file_integrity_error")
    return file_id, part_count, digest, md5.hexdigest()


async def _authenticate_bot(client: Any, token: str, bindings: TelegramBindings) -> Any:
    try:
        await client.start(bot_token=token)
    except bindings.user_migrate_error_type as migration:
        # Telethon switches DC before exhausting request_retries=0. Retry only
        # authentication, after confirming the switch completed.
        if migration.new_dc <= 0 or client.session.dc_id != migration.new_dc:
            raise
        await client.start(bot_token=token)
    return await client.get_me()


def _create_reply_client(
    credentials: dict[str, Any],
    bindings: TelegramBindings,
    session_value: str | None = None,
) -> Any:
    logging.getLogger("telethon").disabled = True
    try:
        session = bindings.string_session_type(session_value or "")
    except Exception:
        raise _session_storage_failure() from None
    return bindings.client_type(
        session,
        credentials["api_id"],
        credentials["api_hash"],
        timeout=RPC_TIMEOUT_SECONDS,
        request_retries=0,
        connection_retries=0,
        retry_delay=0,
        auto_reconnect=False,
        flood_sleep_threshold=0,
        raise_last_call_error=True,
        receive_updates=False,
        catch_up=False,
    )


async def _authenticate_reply_client(
    client: Any,
    token: str,
    token_bot_id: int,
    bindings: TelegramBindings,
    deadline: float,
) -> None:
    remaining = deadline - time.monotonic()
    if remaining <= 0:
        raise ReplyError("deadline_exceeded")
    try:
        bot = await asyncio.wait_for(
            _authenticate_bot(client, token, bindings),
            min(RPC_TIMEOUT_SECONDS, remaining),
        )
    except asyncio.CancelledError:
        raise
    except BaseException as error:
        raise _safe_rpc_error(
            error,
            "auth",
            auth_lost=_is_auth_loss(error, bindings),
        ) from None
    if bot is None or getattr(bot, "bot", None) is not True:
        raise ReplyError("bot_identity_invalid")
    if getattr(bot, "id", None) != token_bot_id:
        raise ReplyError("bot_identity_invalid")


async def _send_reply(
    request: ReplyRequest,
    credentials: dict[str, Any],
    bindings: TelegramBindings | None = None,
) -> None:
    bindings = bindings or _load_telethon()
    descriptor, size = _open_source_file(request.file_path)
    deadline = time.monotonic() + MAX_DEADLINE_SECONDS
    try:
        async with _authenticated_reply_client(
            request, credentials, bindings, deadline
        ) as client:
            uploaded_id, part_count, digest, md5_hex = await _upload_parts(
                client,
                descriptor,
                size,
                request.expected_sha256,
                bindings,
                deadline,
            )
            if digest != request.expected_sha256:
                raise ReplyError("file_integrity_error")
            input_file = _uploaded_file(
                request,
                size,
                uploaded_id,
                part_count,
                md5_hex,
                bindings,
            )
            peer = bindings.input_peer_user_type(user_id=request.chat_id, access_hash=0)
            media = _uploaded_document_media(request, input_file, bindings)
            reply_to = bindings.input_reply_to_message_type(
                reply_to_msg_id=request.reply_to_message_id
            )
            send_request = bindings.send_media_request_type(
                peer=peer,
                reply_to=reply_to,
                media=media,
                message="",
                random_id=request.random_id,
            )
            await _invoke(client, send_request, deadline, "final_send", bindings)
    finally:
        os.close(descriptor)


def _album_file_error(error: ReplyError, file_index: int) -> ReplyError:
    if error.category != "file_too_large":
        return error
    return ReplyError(
        error.category,
        phase=error.phase,
        diagnostic_kind=error.diagnostic_kind,
        rpc_code=error.rpc_code,
        file_index=file_index,
    )


def _uploaded_file(
    file_request: ReplyRequest | ReplyFileRequest,
    size: int,
    uploaded_id: int,
    part_count: int,
    md5_hex: str,
    bindings: TelegramBindings,
) -> Any:
    if size > BIG_FILE_THRESHOLD:
        return bindings.input_file_big_type(
            id=uploaded_id,
            parts=part_count,
            name=file_request.file_name,
        )
    return bindings.input_file_type(
        id=uploaded_id,
        parts=part_count,
        name=file_request.file_name,
        md5_checksum=md5_hex,
    )


def _uploaded_document_media(
    file_request: ReplyRequest | ReplyFileRequest,
    input_file: Any,
    bindings: TelegramBindings,
) -> Any:
    extension = Path(file_request.file_name).suffix.lower()
    mime_types = {
        ".pdf": "application/pdf",
        ".html": "text/html",
        ".heic": "image/heic",
        ".heif": "image/heif",
    }
    if isinstance(file_request, ReplyFileRequest) or file_request.image_document:
        mime_types.update(
            {
                ".avif": "image/avif",
                ".gif": "image/gif",
                ".jpg": "image/jpeg",
                ".jpeg": "image/jpeg",
                ".png": "image/png",
                ".webp": "image/webp",
            }
        )
    return bindings.input_media_uploaded_document_type(
        file=input_file,
        mime_type=mime_types.get(extension, "application/octet-stream"),
        attributes=[
            bindings.document_attribute_filename_type(file_name=file_request.file_name)
        ],
        force_file=True,
    )


def _document_reference(uploaded_media: Any, bindings: TelegramBindings) -> Any:
    document = getattr(uploaded_media, "document", None)
    document_id = getattr(document, "id", None)
    access_hash = getattr(document, "access_hash", None)
    file_reference = getattr(document, "file_reference", None)
    if (
        type(document_id) is not int
        or not 0 < document_id <= (1 << 63) - 1
        or type(access_hash) is not int
        or not isinstance(file_reference, bytes)
        or not file_reference
    ):
        raise ReplyError("telegram_error", phase="upload_part")
    try:
        return bindings.input_media_document_type(
            id=bindings.input_document_type(
                id=document_id,
                access_hash=access_hash,
                file_reference=file_reference,
            )
        )
    except Exception:
        raise ReplyError("telegram_error", phase="upload_part") from None


async def _send_album(
    request: ReplyAlbumRequest,
    credentials: dict[str, Any],
    bindings: TelegramBindings | None = None,
) -> None:
    bindings = bindings or _load_telethon()
    opened: list[tuple[int, int]] = []
    try:
        for file_index, file_request in enumerate(request.files):
            try:
                opened.append(_open_source_file(file_request.file_path))
            except ReplyError as error:
                raise _album_file_error(error, file_index) from None

        deadline = time.monotonic() + _album_work_budget_seconds(len(request.files))
        async with _authenticated_reply_client(
            request, credentials, bindings, deadline
        ) as client:
            peer = bindings.input_peer_user_type(user_id=request.chat_id, access_hash=0)
            uploaded_media_items = []
            for file_index, (file_request, (descriptor, size)) in enumerate(
                zip(request.files, opened, strict=True)
            ):
                try:
                    file_deadline = min(deadline, time.monotonic() + MAX_DEADLINE_SECONDS)
                    uploaded_id, part_count, digest, md5_hex = await _upload_parts(
                        client,
                        descriptor,
                        size,
                        file_request.expected_sha256,
                        bindings,
                        file_deadline,
                    )
                    if digest != file_request.expected_sha256:
                        raise ReplyError("file_integrity_error")
                    input_file = _uploaded_file(
                        file_request,
                        size,
                        uploaded_id,
                        part_count,
                        md5_hex,
                        bindings,
                    )
                    media = _uploaded_document_media(file_request, input_file, bindings)
                    upload_request = bindings.upload_media_request_type(peer=peer, media=media)
                    uploaded_media = await _invoke(
                        client, upload_request, file_deadline, "upload_part", bindings
                    )
                    document_media = _document_reference(uploaded_media, bindings)
                    uploaded_media_items.append(
                        bindings.input_single_media_type(
                            media=document_media,
                            random_id=file_request.random_id,
                            message="",
                        )
                    )
                except ReplyError as error:
                    raise _album_file_error(error, file_index) from None

            reply_to = bindings.input_reply_to_message_type(
                reply_to_msg_id=request.reply_to_message_id
            )
            send_request = bindings.send_multi_media_request_type(
                peer=peer,
                reply_to=reply_to,
                multi_media=uploaded_media_items,
            )
            await _invoke(client, send_request, deadline, "final_send", bindings)
    finally:
        for descriptor, _ in opened:
            os.close(descriptor)


async def send_reply(
    request: ReplyRequest | ReplyAlbumRequest,
    credentials: dict[str, Any],
    bindings: TelegramBindings | None = None,
) -> None:
    send = _send_album if isinstance(request, ReplyAlbumRequest) else _send_reply
    timeout = MAX_DEADLINE_SECONDS
    if isinstance(request, ReplyAlbumRequest):
        timeout = _album_work_budget_seconds(len(request.files)) + DISCONNECT_TIMEOUT_SECONDS
    try:
        await asyncio.wait_for(
            send(request, credentials, bindings),
            timeout=timeout,
        )
    except TimeoutError:
        raise ReplyError("deadline_exceeded") from None


def _unique_object(pairs: list[tuple[str, Any]]) -> dict[str, Any]:
    result: dict[str, Any] = {}
    for key, value in pairs:
        if key in result:
            raise ValueError("duplicate field")
        result[key] = value
    return result


def read_request(stream: Any) -> Any:
    try:
        descriptor = stream.fileno()
    except Exception:
        descriptor = None
    if descriptor is None:
        try:
            raw = stream.read(MAX_REQUEST_BYTES + 1)
        except Exception:
            raise ReplyError("invalid_request") from None
    else:
        deadline = time.monotonic() + REQUEST_READ_TIMEOUT_SECONDS
        chunks: list[bytes] = []
        total = 0
        while True:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise ReplyError("request_timeout")
            try:
                ready, _, _ = select.select([descriptor], [], [], remaining)
                if not ready:
                    raise ReplyError("request_timeout")
                chunk = os.read(descriptor, min(4096, MAX_REQUEST_BYTES + 1 - total))
            except ReplyError:
                raise
            except Exception:
                raise ReplyError("invalid_request") from None
            if not chunk:
                break
            chunks.append(chunk)
            total += len(chunk)
            if total > MAX_REQUEST_BYTES:
                raise ReplyError("invalid_request")
        raw = b"".join(chunks)
    if len(raw) > MAX_REQUEST_BYTES:
        raise ReplyError("invalid_request")
    try:
        return json.loads(raw.decode("utf-8"), object_pairs_hook=_unique_object)
    except Exception:
        raise ReplyError("invalid_request") from None


def main() -> int:
    logging.disable(logging.CRITICAL)
    try:
        request = validate_request(read_request(sys.stdin.buffer))
        credentials = read_credentials(request.credentials_path)
        asyncio.run(send_reply(request, credentials))
        result = {"ok": True}
    except ReplyError as error:
        result = _failure_response(error)
    except BaseException:
        result = {"ok": False, "error": "internal_error"}
    try:
        sys.stdout.write(json.dumps(result, separators=(",", ":")) + "\n")
        sys.stdout.flush()
    except Exception:
        return 1
    return 0 if result["ok"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
