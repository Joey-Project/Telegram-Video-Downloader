import asyncio
import fcntl
import hashlib
import io
import json
import os
import sys
import tempfile
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest import mock

REPO_ROOT = Path(__file__).resolve().parent.parent
if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))

from scripts import social_media_reply as reply


# Synthetic catalog fixture: active api-key-a, used only by mocked TelegramClient.
SYNTHETIC_BOT_TOKEN = "codex_synth_v1_api_key_a"
# Synthetic catalog fixture: active api-key-b, representing a rotated token for the same mock bot.
ROTATED_SYNTHETIC_BOT_TOKEN = "JoeyPrivateV3ApiKeySlotB7Q9M3X5"


def _tl_class(name):
    def init(self, **kwargs):
        self.__dict__.update(kwargs)

    return type(name, (), {"__init__": init})


class RandomIdDuplicateError(Exception):
    pass


class FakeRpcError(Exception):
    def __init__(self, code, message):
        self.code = code
        super().__init__(message)


class UserMigrateError(Exception):
    def __init__(self, new_dc):
        self.new_dc = new_dc


class AuthKeyUnregisteredError(Exception):
    pass


class AuthKeyNotFound(Exception):
    pass


class FakeFloodWaitError(Exception):
    def __init__(self):
        self.code = 420
        self.seconds = 600
        super().__init__("synthetic flood wait")


class FakeStringSession:
    def __init__(self, session=""):
        self.session = session
        self.dc_id = 2

    def save(self):
        return self.session


class FakeClient:
    instances = []
    bindings = None
    send_error = None
    send_multi_media_error = None
    upload_error = None
    upload_media_error = None
    start_error = None
    connect_error = None
    migrations = []
    bot_id = 123456

    def __init__(self, session, api_id, api_hash, **options):
        self.session = session
        self.api_id = api_id
        self.api_hash = api_hash
        self.options = options
        self.calls = []
        self.started = False
        self.start_attempts = 0
        self.connect_attempts = 0
        self.disconnected = False
        self.upload_media_count = 0
        type(self).instances.append(self)

    async def start(self, *, bot_token):
        self.start_attempts += 1
        if type(self).start_error is not None:
            raise type(self).start_error
        if type(self).migrations:
            destination, switched = type(self).migrations.pop(0)
            if switched:
                self.session.dc_id = destination
            raise UserMigrateError(destination)
        self.started = True
        self.bot_token = bot_token
        self.session.session = "synthetic-authenticated-session"

    async def connect(self):
        self.connect_attempts += 1
        if type(self).connect_error is not None:
            error = type(self).connect_error
            type(self).connect_error = None
            raise error
        self.started = bool(self.session.session)

    async def get_me(self, *, input_peer=False):
        if input_peer:
            if not self.started:
                return None
            return SimpleNamespace(user_id=type(self).bot_id)
        return SimpleNamespace(id=type(self).bot_id, bot=True)

    async def __call__(self, request):
        self.calls.append(request)
        bindings = type(self).bindings
        if type(request) in {
            bindings.save_file_part_request_type,
            bindings.save_big_file_part_request_type,
        }:
            error = type(self).upload_error
            if error is not None:
                raise error
            return True
        if type(request) is bindings.upload_media_request_type:
            error = type(self).upload_media_error
            if error is not None:
                raise error
            self.upload_media_count += 1
            document_id = self.upload_media_count
            return SimpleNamespace(
                document=SimpleNamespace(
                    id=document_id,
                    access_hash=-document_id,
                    file_reference=f"synthetic-file-reference-{document_id}".encode(),
                )
            )
        if type(request) is bindings.send_multi_media_request_type:
            error = type(self).send_multi_media_error
            if error is not None:
                raise error
            return SimpleNamespace(updates=[])
        if type(request) is bindings.send_media_request_type:
            error = type(self).send_error
            if error is not None:
                raise error
            return SimpleNamespace(updates=[])
        raise AssertionError("unexpected Telegram request")

    async def disconnect(self):
        self.disconnected = True


class FakeBindings:
    def __init__(self):
        self.input_peer_user_type = _tl_class("InputPeerUser")
        self.input_media_uploaded_document_type = _tl_class("InputMediaUploadedDocument")
        self.document_attribute_filename_type = _tl_class("DocumentAttributeFilename")
        self.input_reply_to_message_type = _tl_class("InputReplyToMessage")
        self.send_media_request_type = _tl_class("SendMediaRequest")
        self.upload_media_request_type = _tl_class("UploadMediaRequest")
        self.send_multi_media_request_type = _tl_class("SendMultiMediaRequest")
        self.input_document_type = _tl_class("InputDocument")
        self.input_media_document_type = _tl_class("InputMediaDocument")
        self.input_single_media_type = _tl_class("InputSingleMedia")
        self.save_file_part_request_type = _tl_class("SaveFilePartRequest")
        self.save_big_file_part_request_type = _tl_class("SaveBigFilePartRequest")
        self.input_file_type = _tl_class("InputFile")
        self.input_file_big_type = _tl_class("InputFileBig")
        self.client_type = FakeClient
        FakeClient.bindings = self
        FakeClient.instances = []
        FakeClient.send_error = None
        FakeClient.send_multi_media_error = None
        FakeClient.upload_error = None
        FakeClient.upload_media_error = None
        FakeClient.start_error = None
        FakeClient.connect_error = None
        FakeClient.migrations = []

    def as_bindings(self):
        return reply.TelegramBindings(
            client_type=self.client_type,
            string_session_type=FakeStringSession,
            auth_loss_error_types=(AuthKeyUnregisteredError, AuthKeyNotFound),
            user_migrate_error_type=UserMigrateError,
            input_peer_user_type=self.input_peer_user_type,
            input_media_uploaded_document_type=self.input_media_uploaded_document_type,
            document_attribute_filename_type=self.document_attribute_filename_type,
            input_reply_to_message_type=self.input_reply_to_message_type,
            send_media_request_type=self.send_media_request_type,
            upload_media_request_type=self.upload_media_request_type,
            send_multi_media_request_type=self.send_multi_media_request_type,
            input_document_type=self.input_document_type,
            input_media_document_type=self.input_media_document_type,
            input_single_media_type=self.input_single_media_type,
            save_file_part_request_type=self.save_file_part_request_type,
            save_big_file_part_request_type=self.save_big_file_part_request_type,
            input_file_type=self.input_file_type,
            input_file_big_type=self.input_file_big_type,
        )


class SocialMediaReplyTests(unittest.IsolatedAsyncioTestCase):
    def setUp(self):
        self.owner = tempfile.TemporaryDirectory()
        self.addCleanup(self.owner.cleanup)
        self.base = Path(self.owner.name).resolve(strict=True)
        self.home = self.base / "home"
        self.home.mkdir(mode=0o700)
        self.home.chmod(0o700)
        self.credentials_dir = self.home / ".config/telegram-video-downloader"
        self.credentials_dir.mkdir(parents=True, mode=0o700)
        self.credentials_dir.chmod(0o700)
        self.credentials_path = self.credentials_dir / "mtproto.json"
        self.job_dir = self.base / "private-job"
        self.job_dir.mkdir(mode=0o700)
        self.job_dir.chmod(0o700)
        self.file_path = self.job_dir / "original.mp4"
        self.bindings = FakeBindings()
        token_id_patch = mock.patch.object(
            reply,
            "_bot_id_from_token",
            return_value=FakeClient.bot_id,
        )
        token_id_patch.start()
        self.addCleanup(token_id_patch.stop)

    def _request(
        self,
        payload=b"verified media bytes",
        expected_sha256=None,
        file_name="original.mp4",
    ):
        self.file_path.write_bytes(payload)
        self.file_path.chmod(0o600)
        value = {
            "bot_token": SYNTHETIC_BOT_TOKEN,
            "credentials_path": str(self.credentials_path),
            "chat_id": 123456,
            "reply_to_message_id": 77,
            "random_id": -987654321,
            "file_path": str(self.file_path),
            "file_name": file_name,
            "expected_sha256": expected_sha256 or hashlib.sha256(payload).hexdigest(),
        }
        return reply.validate_request(value, self.home), value

    def _album_request(self, payloads=(b"first media", b"second media"), file_names=None):
        files = []
        for index, payload in enumerate(payloads):
            path = self.job_dir / f"original-{index}.mp4"
            path.write_bytes(payload)
            path.chmod(0o600)
            file_name = file_names[index] if file_names is not None else path.name
            files.append(
                {
                    "random_id": -987654321 - index,
                    "file_path": str(path),
                    "file_name": file_name,
                    "expected_sha256": hashlib.sha256(payload).hexdigest(),
                }
            )
        value = {
            "bot_token": SYNTHETIC_BOT_TOKEN,
            "credentials_path": str(self.credentials_path),
            "chat_id": 123456,
            "reply_to_message_id": 77,
            "files": files,
        }
        return reply.validate_request(value, self.home), value

    async def test_uploads_as_document_and_replies_without_receiving_updates(self):
        request, _ = self._request()

        await reply.send_reply(
            request,
            {"api_id": 123, "api_hash": "test"},
            self.bindings.as_bindings(),
        )

        client = FakeClient.instances[-1]
        self.assertTrue(client.started)
        self.assertTrue(client.disconnected)
        self.assertIsInstance(client.session, FakeStringSession)
        self.assertIs(client.options["receive_updates"], False)
        self.assertIs(client.options["catch_up"], False)
        send = client.calls[-1]
        self.assertIs(type(send), self.bindings.send_media_request_type)
        self.assertEqual(send.random_id, request.random_id)
        self.assertEqual(send.peer.user_id, request.chat_id)
        self.assertEqual(send.peer.access_hash, 0)
        self.assertEqual(send.reply_to.reply_to_msg_id, request.reply_to_message_id)
        self.assertEqual(send.media.mime_type, "application/octet-stream")
        self.assertIs(send.media.force_file, True)
        self.assertEqual(send.media.attributes[0].file_name, request.file_name)
        self.assertIs(type(send.media.file), self.bindings.input_file_type)
        self.assertEqual(
            sum(type(call) is self.bindings.save_file_part_request_type for call in client.calls),
            1,
        )

    async def test_single_then_album_reuses_private_authenticated_session(self):
        single, _ = self._request(payload=b"single media")
        album, _ = self._album_request((b"album first", b"album second"))

        await reply.send_reply(
            single, {"api_id": 123, "api_hash": "test"}, self.bindings.as_bindings()
        )
        await reply.send_reply(
            album, {"api_id": 123, "api_hash": "test"}, self.bindings.as_bindings()
        )

        first_client, second_client = FakeClient.instances
        self.assertEqual(first_client.start_attempts, 1)
        self.assertEqual(second_client.start_attempts, 0)
        self.assertEqual(second_client.connect_attempts, 1)
        self.assertEqual(
            sum(type(call) is self.bindings.send_media_request_type for call in first_client.calls),
            1,
        )
        self.assertEqual(
            sum(
                type(call) is self.bindings.send_multi_media_request_type
                for call in second_client.calls
            ),
            1,
        )

        identity_key = reply._session_identity_key(
            FakeClient.bot_id, {"api_id": 123, "api_hash": "test"}
        )
        session_path = self.credentials_dir / reply._session_names(identity_key)[0]
        info = session_path.stat()
        self.assertEqual(info.st_mode & 0o777, 0o600)
        self.assertEqual(info.st_nlink, 1)
        saved = json.loads(session_path.read_text(encoding="utf-8"))
        self.assertEqual(
            saved["token_sha256"], hashlib.sha256(SYNTHETIC_BOT_TOKEN.encode()).hexdigest()
        )
        self.assertNotIn(SYNTHETIC_BOT_TOKEN, session_path.read_text(encoding="utf-8"))

    async def test_rotated_token_does_not_reuse_previous_authenticated_session(self):
        first_request, _ = self._request(payload=b"first token media")
        await reply.send_reply(
            first_request, {"api_id": 123, "api_hash": "test"}, self.bindings.as_bindings()
        )

        _, rotated_value = self._request(payload=b"rotated token media")
        rotated_value["bot_token"] = ROTATED_SYNTHETIC_BOT_TOKEN
        rotated_request = reply.validate_request(rotated_value, self.home)
        await reply.send_reply(
            rotated_request, {"api_id": 123, "api_hash": "test"}, self.bindings.as_bindings()
        )
        await reply.send_reply(
            rotated_request, {"api_id": 123, "api_hash": "test"}, self.bindings.as_bindings()
        )

        first_client, rotated_client, reused_client = FakeClient.instances
        self.assertEqual(first_client.start_attempts, 1)
        self.assertEqual(rotated_client.start_attempts, 1)
        self.assertEqual(reused_client.start_attempts, 0)

    async def test_expired_cached_session_is_repaired_once_before_sending(self):
        request, _ = self._request()
        credentials = {"api_id": 123, "api_hash": "test"}
        bindings = self.bindings.as_bindings()
        await reply.send_reply(request, credentials, bindings)
        for lost_key in (AuthKeyUnregisteredError, AuthKeyNotFound):
            with self.subTest(error=lost_key.__name__):
                client_count = len(FakeClient.instances)
                FakeClient.connect_error = lost_key()
                await reply.send_reply(request, credentials, bindings)

                self.assertEqual(len(FakeClient.instances), client_count + 2)
                expired_client, repaired_client = FakeClient.instances[-2:]
                self.assertTrue(expired_client.disconnected)
                self.assertEqual(expired_client.calls, [])
                self.assertEqual(repaired_client.start_attempts, 1)
                self.assertEqual(
                    sum(
                        type(call) is self.bindings.send_media_request_type
                        for call in repaired_client.calls
                    ),
                    1,
                )

    async def test_cached_flood_wait_is_not_reauthenticated_or_invalidated(self):
        request, _ = self._request()
        credentials = {"api_id": 123, "api_hash": "test"}
        bindings = self.bindings.as_bindings()
        await reply.send_reply(request, credentials, bindings)
        identity_key = reply._session_identity_key(FakeClient.bot_id, credentials)
        session_path = self.credentials_dir / reply._session_names(identity_key)[0]
        saved_before = session_path.read_bytes()
        FakeClient.connect_error = FakeFloodWaitError()

        with self.assertRaises(reply.ReplyError) as raised:
            await reply.send_reply(request, credentials, bindings)

        self.assertEqual(raised.exception.category, "rate_limited")
        self.assertEqual(raised.exception.phase, "auth")
        self.assertEqual(raised.exception.diagnostic_kind, "rate_limited")
        self.assertEqual(raised.exception.rpc_code, 420)
        self.assertEqual(len(FakeClient.instances), 2)
        reconnect_client = FakeClient.instances[-1]
        self.assertEqual(reconnect_client.start_attempts, 0)
        self.assertTrue(reconnect_client.disconnected)
        self.assertEqual(session_path.read_bytes(), saved_before)

    async def test_concurrent_calls_share_one_stable_lock_without_duplicate_sends(self):
        first_request, first_value = self._request(payload=b"first concurrent media")
        second_path = self.job_dir / "second-concurrent.mp4"
        second_payload = b"second concurrent media"
        second_path.write_bytes(second_payload)
        second_path.chmod(0o600)
        second_value = dict(first_value)
        second_value.update(
            {
                "bot_token": ROTATED_SYNTHETIC_BOT_TOKEN,
                "file_path": str(second_path),
                "random_id": -987654322,
                "expected_sha256": hashlib.sha256(second_payload).hexdigest(),
            }
        )
        second_request = reply.validate_request(second_value, self.home)
        entered_send = asyncio.Event()
        release_send = asyncio.Event()
        original_call = FakeClient.__call__

        async def block_first_final_send(client, telegram_request):
            if type(telegram_request) is self.bindings.send_media_request_type:
                entered_send.set()
                await release_send.wait()
            return await original_call(client, telegram_request)

        with mock.patch.object(FakeClient, "__call__", block_first_final_send):
            first_task = asyncio.create_task(
                reply.send_reply(
                    first_request,
                    {"api_id": 123, "api_hash": "test"},
                    self.bindings.as_bindings(),
                )
            )
            await asyncio.wait_for(entered_send.wait(), 1)
            second_task = asyncio.create_task(
                reply.send_reply(
                    second_request,
                    {"api_id": 123, "api_hash": "test"},
                    self.bindings.as_bindings(),
                )
            )
            await asyncio.sleep(0.05)
            self.assertEqual(len(FakeClient.instances), 1)
            release_send.set()
            await asyncio.gather(first_task, second_task)

        self.assertEqual(len(FakeClient.instances), 2)
        self.assertEqual(FakeClient.instances[0].start_attempts, 1)
        self.assertEqual(FakeClient.instances[1].start_attempts, 1)
        for client in FakeClient.instances:
            self.assertEqual(
                sum(
                    type(call) is self.bindings.send_media_request_type
                    for call in client.calls
                ),
                1,
            )

    async def test_session_cache_rejects_symlink_and_hard_link_storage(self):
        request, _ = self._request()
        identity_key = reply._session_identity_key(
            FakeClient.bot_id, {"api_id": 123, "api_hash": "test"}
        )
        session_path = self.credentials_dir / reply._session_names(identity_key)[0]
        target = self.credentials_dir / "session-target"
        target.write_text("private synthetic session", encoding="utf-8")
        target.chmod(0o600)

        session_path.symlink_to(target.name)
        with self.assertRaises(reply.ReplyError) as symlink_failure:
            await reply.send_reply(
                request, {"api_id": 123, "api_hash": "test"}, self.bindings.as_bindings()
            )
        self.assertEqual(symlink_failure.exception.category, "session_storage_unavailable")

        session_path.unlink()
        session_path.write_text(
            json.dumps(
                {
                    "version": 1,
                    "token_sha256": hashlib.sha256(SYNTHETIC_BOT_TOKEN.encode()).hexdigest(),
                    "session": "synthetic-authenticated-session",
                }
            ),
            encoding="utf-8",
        )
        session_path.chmod(0o600)
        linked_copy = self.credentials_dir / "linked-copy"
        os.link(session_path, linked_copy)
        with self.assertRaises(reply.ReplyError) as hardlink_failure:
            await reply.send_reply(
                request, {"api_id": 123, "api_hash": "test"}, self.bindings.as_bindings()
            )
        self.assertEqual(hardlink_failure.exception.category, "session_storage_unavailable")
        self.assertEqual(FakeClient.instances, [])

    async def test_session_lock_timeout_is_bounded_and_pre_send(self):
        request, _ = self._request()
        identity_key = reply._session_identity_key(
            FakeClient.bot_id, {"api_id": 123, "api_hash": "test"}
        )
        lock_path = self.credentials_dir / reply._session_names(identity_key)[1]
        lock_fd = os.open(lock_path, os.O_CREAT | os.O_RDWR, 0o600)
        os.fchmod(lock_fd, 0o600)
        fcntl.flock(lock_fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        try:
            with (
                mock.patch.object(reply, "SESSION_LOCK_WAIT_SECONDS", 0.02),
                self.assertRaises(reply.ReplyError) as raised,
            ):
                await reply.send_reply(
                    request,
                    {"api_id": 123, "api_hash": "test"},
                    self.bindings.as_bindings(),
                )
        finally:
            fcntl.flock(lock_fd, fcntl.LOCK_UN)
            os.close(lock_fd)

        self.assertEqual(raised.exception.category, "session_busy")
        self.assertEqual(raised.exception.phase, "auth")
        self.assertEqual(FakeClient.instances, [])

    async def test_auth_loss_during_final_send_is_unknown_and_invalidates_without_retry(self):
        request, _ = self._request()
        FakeClient.send_error = AuthKeyNotFound()

        with self.assertRaises(reply.ReplyError) as raised:
            await reply.send_reply(
                request, {"api_id": 123, "api_hash": "test"}, self.bindings.as_bindings()
            )

        self.assertEqual(raised.exception.category, "delivery_unknown")
        self.assertEqual(raised.exception.phase, "final_send")
        first_client = FakeClient.instances[-1]
        self.assertEqual(
            sum(type(call) is self.bindings.send_media_request_type for call in first_client.calls),
            1,
        )
        FakeClient.send_error = None
        await reply.send_reply(
            request, {"api_id": 123, "api_hash": "test"}, self.bindings.as_bindings()
        )
        second_client = FakeClient.instances[-1]
        self.assertEqual(second_client.start_attempts, 1)
        self.assertEqual(
            sum(
                type(call) is self.bindings.send_media_request_type
                for call in second_client.calls
            ),
            1,
        )

    async def test_legacy_single_image_keeps_document_mime(self):
        for filename in ("profile.jpg", "story.png"):
            with self.subTest(filename=filename):
                request, _ = self._request(file_name=filename)
                await reply.send_reply(
                    request,
                    {"api_id": 123, "api_hash": "test"},
                    self.bindings.as_bindings(),
                )
                send = FakeClient.instances[-1].calls[-1]
                self.assertEqual(send.media.mime_type, "application/octet-stream")
                self.assertIs(send.media.force_file, True)

    async def test_single_image_document_flag_enables_raster_mime(self):
        for filename, expected_mime in (
            ("profile.jpg", "image/jpeg"),
            ("profile.jpeg", "image/jpeg"),
            ("story.png", "image/png"),
        ):
            with self.subTest(filename=filename):
                _, value = self._request(file_name=filename)
                value["image_document"] = True
                request = reply.validate_request(value, self.home)
                self.assertIs(request.image_document, True)

                await reply.send_reply(
                    request,
                    {"api_id": 123, "api_hash": "test"},
                    self.bindings.as_bindings(),
                )

                send = FakeClient.instances[-1].calls[-1]
                self.assertEqual(send.media.mime_type, expected_mime)
                self.assertIs(send.media.force_file, True)

    async def test_pdf_filename_uses_pdf_mime_case_insensitively(self):
        request, _ = self._request(file_name="report.PDF")

        await reply.send_reply(
            request,
            {"api_id": 123, "api_hash": "test"},
            self.bindings.as_bindings(),
        )

        send = FakeClient.instances[-1].calls[-1]
        self.assertIs(type(send), self.bindings.send_media_request_type)
        self.assertEqual(send.media.mime_type, "application/pdf")
        self.assertIs(send.media.force_file, True)
        self.assertEqual(send.media.attributes[0].file_name, "report.PDF")

    async def test_html_filename_uses_html_mime_case_insensitively(self):
        request, _ = self._request(file_name="article.HTML")

        await reply.send_reply(
            request,
            {"api_id": 123, "api_hash": "test"},
            self.bindings.as_bindings(),
        )

        send = FakeClient.instances[-1].calls[-1]
        self.assertIs(type(send), self.bindings.send_media_request_type)
        self.assertEqual(send.media.mime_type, "text/html")
        self.assertIs(send.media.force_file, True)
        self.assertEqual(send.media.attributes[0].file_name, "article.HTML")

    async def test_album_uploads_as_documents_then_sends_one_ordered_reply_group(self):
        payloads = tuple(f"verified media {index}".encode() for index in range(10))
        request, _ = self._album_request(
            payloads,
            (
                "clip.mp4",
                "caption.html",
                "preview.PNG",
                "preview.jpg",
                "preview.jpeg",
                "preview.HEIC",
                "preview.heif",
                "original.WEBP",
                "original.avif",
                "original.gif",
            ),
        )

        await reply.send_reply(
            request,
            {"api_id": 123, "api_hash": "test"},
            self.bindings.as_bindings(),
        )

        client = FakeClient.instances[-1]
        self.assertEqual(client.start_attempts, 1)
        self.assertTrue(client.disconnected)
        self.assertEqual(
            sum(type(call) is self.bindings.upload_media_request_type for call in client.calls),
            len(request.files),
        )
        self.assertFalse(
            any(type(call) is self.bindings.send_media_request_type for call in client.calls)
        )
        send = client.calls[-1]
        self.assertIs(type(send), self.bindings.send_multi_media_request_type)
        self.assertEqual(send.peer.user_id, request.chat_id)
        self.assertEqual(send.reply_to.reply_to_msg_id, request.reply_to_message_id)
        self.assertEqual(
            [item.random_id for item in send.multi_media],
            [item.random_id for item in request.files],
        )
        self.assertEqual(
            [item.media.id.id for item in send.multi_media],
            list(range(1, len(request.files) + 1)),
        )
        self.assertEqual(
            [item.media.id.file_reference for item in send.multi_media],
            [
                f"synthetic-file-reference-{index}".encode()
                for index in range(1, len(request.files) + 1)
            ],
        )
        uploads = [
            call for call in client.calls if type(call) is self.bindings.upload_media_request_type
        ]
        self.assertEqual(
            [call.media.attributes[0].file_name for call in uploads],
            [item.file_name for item in request.files],
        )
        self.assertEqual(
            [call.media.mime_type for call in uploads],
            [
                "application/octet-stream",
                "text/html",
                "image/png",
                "image/jpeg",
                "image/jpeg",
                "image/heic",
                "image/heif",
                "image/webp",
                "image/avif",
                "image/gif",
            ],
        )
        self.assertTrue(all(call.media.force_file is True for call in uploads))
        self.assertTrue(
            all(
                type(item.media) is self.bindings.input_media_document_type
                for item in send.multi_media
            )
        )

    async def test_album_hash_failure_prevents_group_send(self):
        request, _ = self._album_request((b"first verified media", b"second media"))
        second = request.files[1]
        request = reply.ReplyAlbumRequest(
            bot_token=request.bot_token,
            credentials_path=request.credentials_path,
            chat_id=request.chat_id,
            reply_to_message_id=request.reply_to_message_id,
            files=(request.files[0], reply.ReplyFileRequest(
                random_id=second.random_id,
                file_path=second.file_path,
                file_name=second.file_name,
                expected_sha256="0" * 64,
            )),
        )

        with self.assertRaises(reply.ReplyError) as raised:
            await reply.send_reply(
                request,
                {"api_id": 123, "api_hash": "test"},
                self.bindings.as_bindings(),
            )

        self.assertEqual(raised.exception.category, "file_integrity_error")
        client = FakeClient.instances[-1]
        self.assertFalse(
            any(type(call) is self.bindings.send_multi_media_request_type for call in client.calls)
        )
        self.assertFalse(
            any(type(call) is self.bindings.send_media_request_type for call in client.calls)
        )

    async def test_album_too_large_failure_identifies_zero_based_file_index(self):
        request, _ = self._album_request((b"one", b"second"))
        with mock.patch.object(reply, "MAX_FILE_BYTES", 5):
            with self.assertRaises(reply.ReplyError) as raised:
                await reply.send_reply(
                    request,
                    {"api_id": 123, "api_hash": "test"},
                    self.bindings.as_bindings(),
                )

        self.assertEqual(raised.exception.category, "file_too_large")
        self.assertEqual(raised.exception.file_index, 1)
        self.assertEqual(
            reply._failure_response(raised.exception),
            {"ok": False, "error": "file_too_large", "file_index": 1},
        )
        self.assertNotIn(
            "file_index",
            reply._failure_response(reply.ReplyError("file_too_large")),
        )

    async def test_album_final_send_failure_is_unknown_and_is_not_retried(self):
        request, _ = self._album_request()
        FakeClient.send_multi_media_error = RandomIdDuplicateError()

        with self.assertRaises(reply.ReplyError) as raised:
            await reply.send_reply(
                request,
                {"api_id": 123, "api_hash": "test"},
                self.bindings.as_bindings(),
            )

        self.assertEqual(raised.exception.category, "delivery_unknown")
        self.assertEqual(raised.exception.phase, "final_send")
        client = FakeClient.instances[-1]
        self.assertEqual(
            sum(type(call) is self.bindings.send_multi_media_request_type for call in client.calls),
            1,
        )

    async def test_large_file_uses_big_parts_and_big_input_file(self):
        request, _ = self._request(b"this is over the patched test threshold")

        with mock.patch.object(reply, "BIG_FILE_THRESHOLD", 3):
            await reply.send_reply(
                request,
                {"api_id": 123, "api_hash": "test"},
                self.bindings.as_bindings(),
            )

        client = FakeClient.instances[-1]
        send = client.calls[-1]
        self.assertIs(type(send.media.file), self.bindings.input_file_big_type)
        self.assertEqual(
            sum(
                type(call) is self.bindings.save_big_file_part_request_type
                for call in client.calls
            ),
            1,
        )

    async def test_hash_mismatch_prevents_send_media(self):
        request, _ = self._request(expected_sha256="0" * 64)

        with self.assertRaises(reply.ReplyError) as raised:
            await reply.send_reply(
                request,
                {"api_id": 123, "api_hash": "test"},
                self.bindings.as_bindings(),
            )

        self.assertEqual(raised.exception.category, "file_integrity_error")
        client = FakeClient.instances[-1]
        self.assertFalse(
            any(type(call) is self.bindings.send_media_request_type for call in client.calls)
        )

    async def test_random_id_duplicate_is_delivery_unknown(self):
        request, _ = self._request()
        FakeClient.send_error = RandomIdDuplicateError()

        with self.assertRaises(reply.ReplyError) as raised:
            await reply.send_reply(
                request,
                {"api_id": 123, "api_hash": "test"},
                self.bindings.as_bindings(),
            )

        self.assertEqual(raised.exception.category, "delivery_unknown")
        self.assertEqual(raised.exception.phase, "final_send")
        self.assertEqual(raised.exception.diagnostic_kind, "random_id_duplicate")

    async def test_auth_failure_response_contains_only_allowlisted_diagnostics(self):
        request, _ = self._request()
        FakeClient.start_error = FakeRpcError(401, "secret token and private path")

        with self.assertRaises(reply.ReplyError) as raised:
            await reply.send_reply(
                request,
                {"api_id": 123, "api_hash": "test"},
                self.bindings.as_bindings(),
            )

        self.assertEqual(raised.exception.phase, "auth")
        self.assertEqual(raised.exception.rpc_code, 401)
        self.assertEqual(
            reply._failure_response(raised.exception),
            {
                "ok": False,
                "error": "telegram_error",
                "phase": "auth",
                "diagnostic": {"kind": "rpc_error", "rpc_code": 401},
            },
        )
        self.assertNotIn("secret", json.dumps(reply._failure_response(raised.exception)))

    async def test_upload_part_failure_reports_phase_and_bounded_rpc_code(self):
        request, _ = self._request()
        FakeClient.upload_error = FakeRpcError(500, "do not expose this exception")

        with self.assertRaises(reply.ReplyError) as raised:
            await reply.send_reply(
                request,
                {"api_id": 123, "api_hash": "test"},
                self.bindings.as_bindings(),
            )

        self.assertEqual(raised.exception.phase, "upload_part")
        self.assertEqual(raised.exception.rpc_code, 500)
        self.assertNotIn("exception", json.dumps(reply._failure_response(raised.exception)))

    async def test_final_send_rpc_failure_reports_delivery_unknown_without_message(self):
        request, _ = self._request()
        FakeClient.send_error = FakeRpcError(500, "private exception details")

        with self.assertRaises(reply.ReplyError) as raised:
            await reply.send_reply(
                request,
                {"api_id": 123, "api_hash": "test"},
                self.bindings.as_bindings(),
            )

        self.assertEqual(raised.exception.category, "delivery_unknown")
        self.assertEqual(raised.exception.phase, "final_send")
        response = reply._failure_response(raised.exception)
        self.assertEqual(response["diagnostic"], {"kind": "rpc_error", "rpc_code": 500})
        self.assertNotIn("private exception details", json.dumps(response))

    def test_diagnostic_fields_are_allowlisted_and_rpc_codes_are_bounded(self):
        response = reply._failure_response(
            reply.ReplyError(
                "untrusted category",
                phase="/private/path",
                diagnostic_kind="exception details",
                rpc_code=10000,
            )
        )

        self.assertEqual(response, {"ok": False, "error": "internal_error"})

    async def test_authenticated_bot_must_match_token_prefix_identity(self):
        request, _ = self._request()

        with mock.patch.object(reply, "_bot_id_from_token", return_value=654321):
            with self.assertRaises(reply.ReplyError) as raised:
                await reply.send_reply(
                    request,
                    {"api_id": 123, "api_hash": "test"},
                    self.bindings.as_bindings(),
                )

        self.assertEqual(raised.exception.category, "bot_identity_invalid")
        self.assertEqual(FakeClient.instances[-1].calls, [])

    async def test_auth_retries_once_after_telethon_switches_data_centers(self):
        request, _ = self._request()
        FakeClient.migrations = [(4, True)]

        await reply.send_reply(
            request, {"api_id": 123, "api_hash": "test"}, self.bindings.as_bindings()
        )

        client = FakeClient.instances[-1]
        self.assertEqual(client.start_attempts, 2)
        self.assertEqual(client.session.dc_id, 4)
        self.assertEqual(client.options["request_retries"], 0)
        self.assertIs(type(client.calls[-1]), self.bindings.send_media_request_type)

    async def test_auth_does_not_retry_an_unconfirmed_switch_or_a_second_migration(self):
        request, _ = self._request()
        cases = ((((4, False),), 1), (((4, True), (5, True)), 2))
        for migrations, attempts in cases:
            with self.subTest(migrations=migrations):
                FakeClient.migrations = list(migrations)
                with self.assertRaises(reply.ReplyError) as raised:
                    await reply.send_reply(
                        request, {"api_id": 123, "api_hash": "test"}, self.bindings.as_bindings()
                    )
                self.assertEqual(raised.exception.category, "telegram_error")
                client = FakeClient.instances[-1]
                self.assertEqual(client.start_attempts, attempts)
                self.assertEqual(client.calls, [])

    def test_private_request_validation_requires_positive_dm_id_and_stable_random_id(self):
        _, value = self._request()
        invalid_values = (
            {**value, "chat_id": 0},
            {**value, "chat_id": -123},
            {**value, "reply_to_message_id": 0},
            {**value, "random_id": 0},
            {**value, "expected_sha256": "not-a-digest"},
        )
        for invalid in invalid_values:
            with self.subTest(invalid=invalid):
                with self.assertRaises(reply.ReplyError):
                    reply.validate_request(invalid, self.home)

    def test_single_image_document_flag_is_optional_strict_and_rejects_extras(self):
        _, value = self._request(file_name="preview.png")
        self.assertIs(reply.validate_request(value, self.home).image_document, False)
        self.assertIs(
            reply.validate_request({**value, "image_document": False}, self.home).image_document,
            False,
        )

        invalid_values = (
            {**value, "image_document": 1},
            {**value, "image_document": "true"},
            {**value, "image_document": None},
            {**value, "image_document": True, "unexpected": False},
        )
        for invalid in invalid_values:
            with self.subTest(image_document=invalid.get("image_document")):
                with self.assertRaises(reply.ReplyError):
                    reply.validate_request(invalid, self.home)

        _, album_value = self._album_request()
        with self.assertRaises(reply.ReplyError):
            reply.validate_request({**album_value, "image_document": True}, self.home)

    def test_album_request_shape_is_strict_and_random_ids_are_unique(self):
        _, value = self._album_request()
        accepted = reply.validate_request(value, self.home)
        self.assertIsInstance(accepted, reply.ReplyAlbumRequest)

        invalid_values = (
            {**value, "random_id": -1},
            {**value, "files": value["files"][:1]},
            {**value, "files": value["files"] * 6},
            {
                **value,
                "files": [value["files"][0], {**value["files"][1], "unexpected": True}],
            },
            {
                **value,
                "files": [
                    value["files"][0],
                    {
                        **value["files"][1],
                        "random_id": value["files"][0]["random_id"],
                    },
                ],
            },
        )
        for invalid in invalid_values:
            with self.subTest(files=invalid.get("files")):
                with self.assertRaises(reply.ReplyError):
                    reply.validate_request(invalid, self.home)

    def test_album_budget_scales_by_file_count_and_keeps_rpc_allowance(self):
        with (
            mock.patch.object(reply, "MAX_DEADLINE_SECONDS", 60),
            mock.patch.object(reply, "RPC_TIMEOUT_SECONDS", 10),
        ):
            self.assertEqual(reply._album_work_budget_seconds(2), 140)
            self.assertEqual(reply._album_work_budget_seconds(10), 620)
            with self.assertRaises(reply.ReplyError):
                reply._album_work_budget_seconds(1)

    def test_source_symlink_is_rejected(self):
        target = self.base / "target"
        target.write_bytes(b"private data")
        target.chmod(0o600)
        self.file_path.symlink_to(target)

        with self.assertRaises(reply.ReplyError) as raised:
            reply._open_source_file(self.file_path)

        self.assertEqual(raised.exception.category, "file_unavailable")

    def test_credentials_require_private_files_and_canonical_location(self):
        self.credentials_path.write_text(
            json.dumps({"api_id": 123, "api_hash": SYNTHETIC_BOT_TOKEN}),
            encoding="utf-8",
        )
        self.credentials_path.chmod(0o600)

        with self.assertRaises(reply.ReplyError) as raised:
            reply.read_credentials(self.credentials_path, self.home)
        self.assertEqual(raised.exception.category, "credentials_unavailable")

        linked_target = self.credentials_dir / "linked-target.json"
        linked_target.write_text(
            json.dumps({"api_id": 123, "api_hash": SYNTHETIC_BOT_TOKEN}),
            encoding="utf-8",
        )
        linked_target.chmod(0o600)
        self.credentials_path.unlink()
        self.credentials_path.symlink_to(linked_target)
        with self.assertRaises(reply.ReplyError) as linked:
            reply.read_credentials(self.credentials_path, self.home)
        self.assertEqual(linked.exception.category, "credentials_unavailable")

    def test_oversize_is_a_separate_safe_category(self):
        self.file_path.write_bytes(b"x" * 8)
        self.file_path.chmod(0o600)

        with mock.patch.object(reply, "MAX_FILE_BYTES", 7):
            with self.assertRaises(reply.ReplyError) as raised:
                reply._open_source_file(self.file_path)
        self.assertEqual(raised.exception.category, "file_too_large")

    def test_duplicate_json_fields_are_rejected(self):
        with self.assertRaises(reply.ReplyError):
            reply.read_request(io.BytesIO(b""))

        with self.assertRaises(reply.ReplyError):
            reply.read_request(io.BytesIO(b'{"chat_id":1,"chat_id":2}'))


if __name__ == "__main__":
    unittest.main()
