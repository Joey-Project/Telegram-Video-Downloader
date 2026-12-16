from __future__ import annotations

import asyncio
import importlib.util
import json
import os
import shutil
import stat
import subprocess
import sys
import tempfile
import unittest
from contextlib import redirect_stderr
from io import StringIO
from pathlib import Path
from types import ModuleType, SimpleNamespace
from unittest.mock import AsyncMock, patch

from scripts import instagram_post_preview as preview

PNG = b"\x89PNG\r\n\x1a\nsynthetic-png"
JPEG = b"\xff\xd8synthetic-jpeg\xff\xd9"
HEIC = b"\x00\x00\x00\x18ftypheicsynthetic-heif"


class InstagramPreviewTests(unittest.TestCase):
    def setUp(self) -> None:
        self.temporary = tempfile.TemporaryDirectory()
        self.root = Path(self.temporary.name)
        self.input_dir = self.root / "input"
        self.output_dir = self.root / "output"
        self.input_dir.mkdir(mode=0o700)
        self.output_dir.mkdir(mode=0o700)
        os.chmod(self.input_dir, 0o700)
        os.chmod(self.output_dir, 0o700)

    def tearDown(self) -> None:
        self.temporary.cleanup()

    def sidecar(self, filename: str, **fields: object) -> None:
        value = {
            "username": "creator",
            "fullname": "Creator Name",
            "description": "A full post caption",
            "post_date": "2026-12-14T12:00:00+00:00",
            "location_name": "London",
            "post_url": "https://www.instagram.com/p/AbC123/",
        }
        value.update(fields)
        path = self.input_dir / f"{filename}.json"
        path.write_text(json.dumps(value, ensure_ascii=False), encoding="utf-8")
        os.chmod(path, 0o600)

    def test_post_metadata_extracts_supported_gallery_dl_fields(self) -> None:
        metadata = preview.PostMetadata.from_mapping(
            {
                "username": "creator",
                "fullname": "Creator Name",
                "description": "Full caption\nsecond line",
                "post_date": "2026-12-14T12:00:00+00:00",
                "location_name": "London",
                "post_url": "https://www.instagram.com/p/AbC123/",
                "owner_profile_pic_url": "https://untrusted.example/avatar.jpg",
                "audio_artist": ["Artist One", "Artist Two"],
                "audio_title": "Track",
            }
        )

        self.assertEqual(metadata.username, "creator")
        self.assertEqual(metadata.fullname, "Creator Name")
        self.assertEqual(metadata.caption, "Full caption\nsecond line")
        self.assertEqual(metadata.published_at, "2026-12-14 12:00:00 UTC")
        self.assertEqual(metadata.location, "London")
        self.assertEqual(metadata.post_url, "https://www.instagram.com/p/AbC123/")
        self.assertEqual(metadata.audio_credit, "Artist One, Artist Two · Track")
        self.assertFalse(hasattr(metadata, "owner_profile_pic_url"))

    def test_story_metadata_prefers_item_date_and_uses_only_local_media(self) -> None:
        metadata = preview._story_metadata(
            {
                "username": "creator",
                "date": "2026-12-15T09:30:00+00:00",
                "post_date": "2026-12-14T12:00:00+00:00",
                "media_url": "https://cdn.example/private-story.mp4?token=secret",
            },
            None,
        )

        self.assertEqual(metadata.published_at, "2026-12-15 09:30:00 UTC")
        no_item_date = preview._story_metadata(
            {"post_date": "2026-12-14T12:00:00+00:00"}, "fallback_user"
        )
        self.assertIsNone(no_item_date.published_at)
        self.assertEqual(no_item_date.username, "fallback_user")

        ignores_post_date = preview._story_metadata(
            {
                "date": "not a timestamp",
                "post_date": "2026-12-14T12:00:00+00:00",
            },
            None,
        )
        self.assertIsNone(ignores_post_date.published_at)

    def test_story_caption_is_read_only_from_its_dedicated_story_field(self) -> None:
        story = preview._story_metadata(
            {
                "description": "Linked Reel description must not appear",
                "story_caption": "A caption for this Story",
            },
            None,
        )
        post = preview.PostMetadata.from_mapping(
            {
                "description": "Post caption",
                "story_caption": "This field is not post metadata",
            }
        )

        self.assertEqual(story.story_caption, "A caption for this Story")
        self.assertEqual(story.caption, "")
        self.assertEqual(post.caption, "Post caption")
        self.assertIsNone(post.story_caption)

    def test_absent_or_malformed_story_caption_creates_no_bubble(self) -> None:
        invalid_values = (
            None,
            "",
            " \n\t ",
            7,
            ["caption"],
            {"text": "caption"},
            "x" * (preview.MAX_CAPTION_BYTES + 1),
            "invalid \ud800 caption",
        )
        for value in invalid_values:
            with self.subTest(value_type=type(value).__name__):
                source = {} if value is None else {"story_caption": value}
                metadata = preview._story_metadata(source, None)
                markup = preview._story_card_html(
                    metadata,
                    "data:image/png;base64,c3ludGhldGlj",
                    None,
                    ordinal=1,
                    total=1,
                )

                self.assertIsNone(metadata.story_caption)
                self.assertNotIn('class="story-caption-bubble"', markup)

    def test_story_caption_escapes_markup_and_keeps_long_text_bounded(self) -> None:
        caption = "第一行 <img src=x onerror=alert(1)>\n\n" + ("漢" * 6_000)
        avatar_uri = "data:image/png;base64,cmVhbC1hdmF0YXI="
        metadata = preview._story_metadata({"story_caption": caption}, None)
        markup = preview._story_card_html(
            metadata,
            "data:image/png;base64,c3ludGhldGlj",
            avatar_uri,
            ordinal=1,
            total=1,
        )
        row_style = markup.split(".story-caption{", 1)[1].split("}", 1)[0]
        bubble_style = markup.split(".story-caption-bubble{", 1)[1].split("}", 1)[0]
        text_style = markup.split(".story-caption-text{", 1)[1].split("}", 1)[0]

        self.assertIn(
            '<aside class="story-caption" aria-label="Story caption">'
            f'<img class="story-caption-avatar" src="{avatar_uri}" alt="">'
            '<div class="story-caption-bubble">',
            markup,
        )
        self.assertEqual(markup.count(f'src="{avatar_uri}"'), 2)
        self.assertIn(preview.html.escape(caption, quote=True), markup)
        self.assertNotIn("<img src=x", markup)
        self.assertIn("max-width:min(560px,", row_style)
        self.assertNotIn("border:", bubble_style)
        self.assertIn("overflow:hidden", bubble_style)
        self.assertIn("white-space:pre-wrap", text_style)
        self.assertIn("overflow-wrap:anywhere", text_style)
        self.assertIn("-webkit-line-clamp:12", text_style)

    def test_post_timestamps_normalize_offsets_and_skip_invalid_candidates(self) -> None:
        metadata = preview.PostMetadata.from_mapping(
            {
                "post_date": "not a timestamp",
                "date": "2026-12-15T00:30:00+02:00",
            }
        )
        self.assertEqual(metadata.published_at, "2026-12-14 22:30:00 UTC")

        for value in ("yesterday", "2026-12-15", "2026-13-01T00:00:00Z"):
            with self.subTest(value=value):
                invalid = preview.PostMetadata.from_mapping({"post_date": value})
                self.assertIsNone(invalid.published_at)

        for offset in ("+00:60", "-0060", "+24:00"):
            with self.subTest(offset=offset):
                metadata = preview.PostMetadata.from_mapping(
                    {
                        "post_date": f"2026-12-15T00:30:00{offset}",
                        "date": "2026-12-14 22:30:00",
                    }
                )
                self.assertEqual(metadata.published_at, "2026-12-14 22:30:00 UTC")

    def test_naive_gallery_dl_timestamp_is_interpreted_as_utc(self) -> None:
        metadata = preview.PostMetadata.from_mapping({"post_date": "2026-12-14 23:45:06"})

        self.assertEqual(metadata.published_at, "2026-12-14 23:45:06 UTC")

    def test_metadata_text_rejects_lone_surrogates_without_rejecting_unicode(self) -> None:
        self.assertEqual(preview._text("小林 🌱", preview.MAX_FIELD_BYTES), "小林 🌱")
        with self.assertRaises(preview.PreviewError):
            preview._text("invalid \ud800 value", preview.MAX_FIELD_BYTES)

        metadata = preview._story_metadata(
            {"username": "creator", "fullname": "\ud800", "date": "2026 🌱"}, None
        )
        self.assertEqual(metadata.username, "creator")
        self.assertIsNone(metadata.fullname)
        self.assertIsNone(metadata.published_at)

    def test_audio_credit_requires_sanitized_artist_and_title_pair(self) -> None:
        self.assertEqual(
            preview._audio_credit(
                {"audio_artist": ["Artist One", "Artist Two"], "audio_title": "Track"}
            ),
            "Artist One, Artist Two · Track",
        )
        self.assertIsNone(preview._audio_credit({"audio_artist": "Artist", "audio_title": ""}))
        oversized = {"audio_artist": "Artist", "audio_title": "x" * 81}
        self.assertIsNone(preview._audio_credit(oversized))

    def test_story_html_preserves_portrait_with_clean_white_overlay_and_real_progress(self) -> None:
        metadata = preview._story_metadata(
            {
                "username": "creator",
                "fullname": "Creator Name",
                "date": "2026-12-15T09:30:00+00:00",
                "description": "Baked-in caption text must not be repeated",
                "media_url": "https://cdn.example/private-story.mp4?token=secret",
            },
            None,
        )
        markup = preview._story_card_html(
            metadata,
            "data:image/png;base64,c3ludGhldGlj",
            None,
            ordinal=2,
            total=7,
            music="Artist · Track",
        )

        self.assertIn("height:1280px", markup)
        self.assertIn("object-fit:contain", markup)
        self.assertIn('class="story-overlay"', markup)
        overlay_rule = markup.split(".story-overlay{", 1)[1].split("}", 1)[0]
        self.assertIn("color:#fff", overlay_rule)
        self.assertNotIn("background:", overlay_rule)
        self.assertNotIn("text-shadow", markup)
        self.assertNotIn("box-shadow", markup)
        self.assertNotIn("linear-gradient", markup)
        self.assertNotIn('class="avatar-empty"', markup)
        self.assertNotIn('<img class="avatar"', markup)
        self.assertIn('class="creator-name">creator</div>', markup)
        self.assertNotIn("@creator", markup)
        self.assertIn('class="story-fullname">Creator Name</span>', markup)
        self.assertIn("2026-12-15 09:30:00 UTC", markup)
        self.assertIn('class="position-cue" aria-label="Story 2 of 7"', markup)
        self.assertIn('class="position-cue-fill" style="width:28.57%"', markup)
        self.assertLess(markup.index('class="creator-name"'), markup.index('class="story-time"'))
        self.assertLess(markup.index('class="story-time"'), markup.index('class="story-music"'))
        self.assertIn("♪ Artist · Track", markup)
        self.assertNotIn("Baked-in caption text", markup)
        self.assertNotIn("cdn.example", markup)
        self.assertNotIn("reply", markup.lower())

    def test_single_story_without_identity_metadata_has_no_fake_avatar_or_counter(self) -> None:
        metadata = preview._story_metadata({}, None)
        markup = preview._story_card_html(
            metadata,
            "data:image/png;base64,c3ludGhldGlj",
            None,
            ordinal=1,
            total=1,
        )

        self.assertIn('class="creator-name">Creator unavailable</div>', markup)
        self.assertNotIn('<img class="avatar"', markup)
        self.assertNotIn('class="avatar-empty"', markup)
        self.assertIn('class="position-cue" aria-label="Story 1 of 1"', markup)
        self.assertIn('class="position-cue-fill" style="width:100.00%"', markup)
        self.assertNotIn('class="story-time"', markup)
        self.assertNotIn('class="story-music"', markup)

    def test_story_avatar_is_shown_only_from_supplied_provider_image(self) -> None:
        metadata = preview._story_metadata({"username": "creator"}, None)
        markup = preview._story_card_html(
            metadata,
            "data:image/png;base64,c3ludGhldGlj",
            "data:image/png;base64,cmVhbC1wcm92aWRlci1hdmF0YXI=",
            ordinal=1,
            total=1,
        )

        self.assertIn(
            '<img class="avatar" src="data:image/png;base64,cmVhbC1wcm92aWRlci1hdmF0YXI="',
            markup,
        )
        self.assertIn('class="creator-name">creator</div>', markup)

    def test_story_username_fallback_is_strictly_validated(self) -> None:
        self.assertEqual(preview._validated_username("story_owner.1"), "story_owner.1")
        for value in ("@owner", "owner with spaces", "x" * 31):
            with self.subTest(value=value), self.assertRaises(preview.PreviewError):
                preview._validated_username(value)

    def test_empty_time_and_location_are_omitted(self) -> None:
        metadata = preview.PostMetadata.from_mapping(
            {"username": "creator", "description": "Caption", "post_date": "", "location_name": " "}
        )
        markup = preview._card_html(metadata, None, None)

        self.assertNotIn("Publication time unavailable", markup)
        self.assertNotIn("Location not provided", markup)
        self.assertNotIn("Published</span>", markup)
        self.assertNotIn("Location</span>", markup)

    def test_post_card_places_complete_caption_below_hero_and_utc_footer(self) -> None:
        caption = "A readable caption.\n\nSecond paragraph stays intact."
        source_url = "https://www.instagram.com/p/AbC123/"
        metadata = preview.PostMetadata.from_mapping(
            {
                "username": "creator",
                "fullname": "Creator Name",
                "description": caption,
                "post_date": "2026-12-14T12:00:00+00:00",
                "post_url": source_url,
                "audio_artist": "Verified Artist",
                "audio_title": "Verified Track",
            }
        )
        markup = preview._card_html(metadata, "data:image/png;base64,c3ludGhldGlj", None)

        self.assertNotIn("POST RECORD", markup)
        self.assertIn("width:calc(100% + 56px)", markup)
        self.assertLess(markup.index('class="identity"'), markup.index('class="hero-wrap"'))
        self.assertIn('<div class="name">creator</div>', markup)
        caption_position = markup.index(preview.html.escape(caption, quote=True))
        self.assertLess(markup.index('class="hero-wrap"'), caption_position)
        self.assertIn("white-space:pre-wrap", markup)
        self.assertIn("A readable caption.\n\nSecond paragraph stays intact.", markup)
        credit_position = markup.index("Verified Artist · Verified Track")
        self.assertLess(credit_position, markup.index('class="hero-wrap"'))
        footer_position = markup.index('<footer class="preview-footer">')
        self.assertLess(caption_position, footer_position)
        footer = markup[footer_position:]
        self.assertIn(f"Source record · {source_url}", footer)
        self.assertIn("2026-12-14 12:00:00 UTC", footer)
        self.assertNotIn("<a ", footer)

    def test_long_caption_is_kept_complete_and_escaped(self) -> None:
        caption = "line one\n" + ("long caption 🌱 " * 900) + "<script>not markup</script>"
        metadata = preview.PostMetadata.from_mapping({"description": caption})
        markup = preview._card_html(metadata, None, None)

        self.assertIn(preview.html.escape(caption, quote=True), markup)
        self.assertNotIn("<script>", markup)
        self.assertIn("line one", markup)

    def test_caption_over_bound_is_rejected_without_truncation(self) -> None:
        caption = "x" * (preview.MAX_CAPTION_BYTES + 1)
        with self.assertRaises(preview.PreviewError):
            preview.PostMetadata.from_mapping({"description": caption})

    def test_untrusted_post_url_is_not_rendered_as_a_link(self) -> None:
        metadata = preview.PostMetadata.from_mapping(
            {"description": "Caption", "post_url": "https://attacker.example/"}
        )
        markup = preview._card_html(metadata, None, None)

        self.assertNotIn("attacker.example", markup)
        self.assertNotIn("<a ", markup)
        self.assertNotIn("Source record", markup)

    def test_shared_post_description_and_multi_captions_do_not_create_item_caption(self) -> None:
        self.assertIsNone(
            preview._caption_for_item(
                {"description": "Post caption", "multi_captions": ["slide caption"]},
                "Post caption",
            )
        )

    def test_only_explicit_distinct_item_caption_fields_are_used(self) -> None:
        self.assertIsNone(
            preview._caption_for_item({"item_caption": "Same caption"}, "Same caption")
        )
        self.assertIsNone(
            preview._caption_for_item({"description": "A repeated post caption"}, "Post caption")
        )
        self.assertEqual(
            preview._caption_for_item({"media_caption": "Slide two"}, "Post caption"),
            "Slide two",
        )
        self.assertEqual(
            preview._caption_for_item({"item_caption": "Slide one"}, "Post caption"),
            "Slide one",
        )

    def test_gallery_dl_carousel_captions_follow_media_ids_and_render_distinct_text(self) -> None:
        plugin_path = (
            Path(__file__).resolve().parents[1] / "scripts" / "instagram_carousel_captions.py"
        )
        spec = importlib.util.spec_from_file_location(
            "test_instagram_carousel_captions", plugin_path
        )
        self.assertIsNotNone(spec)
        self.assertIsNotNone(spec.loader if spec is not None else None)

        class NativeInstagramPostExtractor:
            category = "instagram"
            subcategory = "post"
            pattern = r"instagram\.com/p/([^/?#]+)"
            example = "https://www.instagram.com/p/example/"

            def _parse_post(self, post: dict[str, object]) -> dict[str, object]:
                # Model gallery-dl's normalized _files after a skipped item and a
                # caller-side reorder. Downloads retain their original records.
                ids = post["parsed_media_ids"]
                assert isinstance(ids, list)
                files = [
                    {"media_id": media_id, "display_url": f"https://media.test/{media_id}.jpg"}
                    for media_id in ids
                ]
                return {
                    "description": post["caption"]["text"],  # type: ignore[index]
                    "_files": files,
                }

        gallery_dl_stub = ModuleType("gallery_dl")
        gallery_dl_stub.__path__ = []  # type: ignore[attr-defined]
        gallery_dl_stub.__version__ = "1.32.21"  # type: ignore[attr-defined]
        extractor_package = ModuleType("gallery_dl.extractor")
        extractor_package.__path__ = []  # type: ignore[attr-defined]
        instagram_module = ModuleType("gallery_dl.extractor.instagram")
        instagram_module.InstagramPostExtractor = NativeInstagramPostExtractor  # type: ignore[attr-defined]
        gallery_dl_stub.extractor = extractor_package  # type: ignore[attr-defined]
        extractor_package.instagram = instagram_module  # type: ignore[attr-defined]
        file_records = ["40", "10", "20", "20", "21", "21", "30", "31", "50"]
        post_caption = "Shared post caption"
        owner_avatar_url = "https://scontent.cdninstagram.com/avatar.jpg?size=640"
        post = {
            "caption": {"text": post_caption},
            "user": {"profile_pic_url": owner_avatar_url},
            "multi_captions": ["Must not be inferred"],
            "parsed_media_ids": file_records,
            "carousel_media": [
                {"pk": "10", "caption": {"text": "Distinct ten"}},
                {"pk": "15", "caption": {"text": "Skipped native media"}},
                {"pk": "20", "caption": {"text": "Duplicate raw first"}},
                {"pk": 20, "caption": {"text": "Duplicate raw second"}},
                {"pk": "21", "caption": {"text": "Duplicate parsed ID"}},
                {"pk": "30", "caption": {"text": "x" * (preview.MAX_CAPTION_BYTES + 1)}},
                {"pk": "31", "caption": {"text": "Invalid \ud800 caption"}},
                {"pk": "40", "caption": {"text": post_caption}},
                {"pk": "50", "caption": {"text": "Distinct fifty"}},
                {"pk": "not-an-id", "caption": {"text": "Malformed ID"}},
                {"caption": {"text": "Missing ID"}},
            ],
        }
        module = importlib.util.module_from_spec(spec)  # type: ignore[arg-type]
        with patch.dict(
            sys.modules,
            {
                "gallery_dl": gallery_dl_stub,
                "gallery_dl.extractor": extractor_package,
                "gallery_dl.extractor.instagram": instagram_module,
            },
        ):
            assert spec is not None and spec.loader is not None
            spec.loader.exec_module(module)
            extractor = module.InstagramCarouselCaptionExtractor()
            parsed = extractor._parse_post(post)

        files = parsed["_files"]
        self.assertEqual(
            [(entry["media_id"], entry.get("item_caption")) for entry in files],  # type: ignore[index,union-attr]
            [
                ("40", post_caption),
                ("10", "Distinct ten"),
                ("20", None),
                ("20", None),
                ("21", None),
                ("21", None),
                ("30", None),
                ("31", None),
                ("50", "Distinct fifty"),
            ],
        )
        self.assertEqual(
            [entry["display_url"] for entry in files],  # type: ignore[index,union-attr]
            [f"https://media.test/{media_id}.jpg" for media_id in file_records],
        )
        self.assertEqual(parsed["owner_avatar_url"], owner_avatar_url)

        single_media = extractor._parse_post(
            {
                "caption": {"text": "Single-media post"},
                "user": {"profile_pic_url": owner_avatar_url},
                "parsed_media_ids": ["60"],
            }
        )
        self.assertEqual(single_media["owner_avatar_url"], owner_avatar_url)

        for ordinal, file in enumerate(files, 1):  # type: ignore[union-attr]
            filename = f"{ordinal:03}.jpg"
            (self.input_dir / filename).write_bytes(b"synthetic media")
            os.chmod(self.input_dir / filename, 0o600)
            self.sidecar(
                filename,
                description=post_caption,
                item_caption=file.get("item_caption"),
                alt_text="Alt text is not a carousel caption",
                multi_captions=["Multi-caption data is not normalized"],
            )

        chrome = self.root / "chrome"
        ffmpeg = self.root / "ffmpeg"
        chrome.touch(mode=0o700)
        ffmpeg.touch(mode=0o700)
        os.chmod(chrome, 0o700)
        os.chmod(ffmpeg, 0o700)
        capture = AsyncMock(
            return_value=[
                preview.RenderedCard("post.jpg", JPEG),
                preview.RenderedCard("item-002.jpg", JPEG),
                preview.RenderedCard("item-009.jpg", JPEG),
            ]
        )
        filenames = [f"{ordinal:03}.jpg" for ordinal in range(1, len(files) + 1)]  # type: ignore[arg-type]
        with (
            patch.object(preview, "_media_frame", return_value=PNG),
            patch.object(preview, "_avatar_frame", return_value=None),
            patch.object(preview, "_capture_cards", new=capture),
        ):
            names = preview.render_previews(
                self.input_dir,
                self.output_dir,
                filenames,
                chrome,
                ffmpeg,
                sips=None,
            )

        self.assertEqual(names, ["post.jpg", "item-002.jpg", "item-009.jpg"])
        cards = capture.await_args.args[0]
        self.assertEqual([card.stem for card in cards], ["post", "item-002", "item-009"])
        self.assertIn("Distinct ten", cards[1].html)
        self.assertIn("Distinct fifty", cards[2].html)
        self.assertNotIn("Duplicate", "\n".join(card.html for card in cards))
        self.assertNotIn(
            "Alt text is not a carousel caption", "\n".join(card.html for card in cards)
        )
        self.assertNotIn("Multi-caption data", "\n".join(card.html for card in cards))

    def test_gallery_dl_13221_rest_and_graphql_parser_hooks(self) -> None:
        plugin_path = (
            Path(__file__).resolve().parents[1] / "scripts" / "instagram_carousel_captions.py"
        )
        spec = importlib.util.spec_from_file_location(
            "test_instagram_carousel_captions_upstream", plugin_path
        )
        self.assertIsNotNone(spec)
        self.assertIsNotNone(spec.loader if spec is not None else None)

        class NativeInstagramPostExtractor:
            category = "instagram"
            subcategory = "post"
            pattern = r"instagram\.com/p/([^/?#]+)"
            example = "https://www.instagram.com/p/example/"

            def _parse_post_rest(self, post: dict[str, object]) -> dict[str, object]:
                # Model the normalized REST files produced from carousel_media.
                children = post.get("carousel_media", [])
                assert isinstance(children, list)
                return {
                    "_files": [
                        {"media_id": child["pk"]}
                        for child in children
                        if isinstance(child, dict) and "pk" in child
                    ]
                }

            def _parse_post_graphql(self, post: dict[str, object]) -> dict[str, object]:
                # Match upstream's GraphSidecar edge/node media ID normalization.
                sidecar = post.get("edge_sidecar_to_children")
                assert isinstance(sidecar, dict)
                edges = sidecar["edges"]
                assert isinstance(edges, list)
                return {
                    "_files": [
                        {"media_id": edge["node"]["id"]}
                        for edge in edges
                        if isinstance(edge, dict)
                        and isinstance(edge.get("node"), dict)
                        and "id" in edge["node"]
                    ]
                }

        gallery_dl_stub = ModuleType("gallery_dl")
        gallery_dl_stub.__path__ = []  # type: ignore[attr-defined]
        gallery_dl_stub.__version__ = "1.32.21"  # type: ignore[attr-defined]
        extractor_package = ModuleType("gallery_dl.extractor")
        extractor_package.__path__ = []  # type: ignore[attr-defined]
        instagram_module = ModuleType("gallery_dl.extractor.instagram")
        instagram_module.InstagramPostExtractor = NativeInstagramPostExtractor  # type: ignore[attr-defined]
        gallery_dl_stub.extractor = extractor_package  # type: ignore[attr-defined]
        extractor_package.instagram = instagram_module  # type: ignore[attr-defined]
        module = importlib.util.module_from_spec(spec)  # type: ignore[arg-type]
        with patch.dict(
            sys.modules,
            {
                "gallery_dl": gallery_dl_stub,
                "gallery_dl.extractor": extractor_package,
                "gallery_dl.extractor.instagram": instagram_module,
            },
        ):
            assert spec is not None and spec.loader is not None
            spec.loader.exec_module(module)
            extractor = module.InstagramCarouselCaptionExtractor()
            owner_avatar_url = "https://scontent.cdninstagram.com/avatar.jpg"

            rest = extractor._parse_post_rest(
                {
                    "user": {"profile_pic_url": owner_avatar_url},
                    "carousel_media": [
                        {"pk": "101", "caption": {"text": "REST child one"}},
                        {"pk": "102", "caption": {"text": "REST child two"}},
                    ],
                }
            )
            graphql = extractor._parse_post_graphql(
                {
                    "__typename": "GraphSidecar",
                    "owner": {"profile_pic_url": owner_avatar_url},
                    "edge_sidecar_to_children": {
                        "edges": [
                            {
                                "node": {
                                    "id": "201",
                                    "accessibility_caption": "Alt text is not an item caption",
                                }
                            },
                            {"node": {"id": "202"}},
                        ]
                    },
                }
            )

        self.assertEqual(rest["owner_avatar_url"], owner_avatar_url)
        self.assertEqual(
            [(file["media_id"], file.get("item_caption")) for file in rest["_files"]],
            [("101", "REST child one"), ("102", "REST child two")],
        )
        self.assertEqual(graphql["owner_avatar_url"], owner_avatar_url)
        self.assertEqual(
            [(file["media_id"], file.get("item_caption")) for file in graphql["_files"]],
            [("201", None), ("202", None)],
        )

    def test_media_summary_counts_archived_photos_and_videos(self) -> None:
        files = ["001.PNG", "002.jpg", "003.mp4"]
        self.assertEqual(preview._media_summary(files), "3 items · 2 photos · 1 video")
        self.assertEqual(preview._media_summary(["001.jpg"]), "1 item · 1 photo · 0 videos")

    def test_sidecar_is_bounded_and_missing_sidecar_is_optional(self) -> None:
        self.sidecar("001.jpg", description="caption")
        descriptor = preview._open_private_directory(self.input_dir)
        try:
            value = preview._read_sidecar(descriptor, "001.jpg")
            self.assertEqual(value["description"], "caption")
            self.assertIsNone(preview._read_sidecar(descriptor, "002.jpg"))
        finally:
            os.close(descriptor)

        oversized = self.input_dir / "003.jpg.json"
        oversized.write_bytes(b"{" + b" " * preview.MAX_METADATA_BYTES + b"}")
        os.chmod(oversized, 0o600)
        descriptor = preview._open_private_directory(self.input_dir)
        try:
            with self.assertRaises(preview.PreviewError):
                preview._read_sidecar(descriptor, "003.jpg")
        finally:
            os.close(descriptor)

    def test_metadata_reads_only_exact_adjacent_basename_and_rejects_symlink(self) -> None:
        self.sidecar("001.jpg", description="safe")
        descriptor = preview._open_private_directory(self.input_dir)
        try:
            for bad_name in ("../001.jpg", "folder/001.jpg", r"..\001.jpg", ".hidden.jpg"):
                with self.subTest(name=bad_name), self.assertRaises(preview.PreviewError):
                    preview._valid_basename(bad_name)
            self.assertEqual(preview._read_sidecar(descriptor, "001.jpg")["description"], "safe")
        finally:
            os.close(descriptor)

        target = self.root / "secret.json"
        target.write_text('{"description":"not adjacent"}', encoding="utf-8")
        os.chmod(target, 0o600)
        os.symlink(target, self.input_dir / "002.jpg.json")
        descriptor = preview._open_private_directory(self.input_dir)
        try:
            with self.assertRaises(preview.PreviewError):
                preview._read_sidecar(descriptor, "002.jpg")
        finally:
            os.close(descriptor)

    @unittest.skipUnless(hasattr(os, "mkfifo"), "FIFO fixtures require mkfifo")
    def test_media_and_sidecar_opens_are_nonblocking_before_file_type_checks(self) -> None:
        media_fifo = self.input_dir / "001.jpg"
        sidecar_fifo = self.input_dir / "001.jpg.json"
        os.mkfifo(media_fifo, 0o600)
        os.mkfifo(sidecar_fifo, 0o600)
        regular = self.root / "regular.json"
        regular.write_text('{"description":"safe"}', encoding="utf-8")
        os.chmod(regular, 0o600)
        directory_fd = preview._open_private_directory(self.input_dir)
        real_open = os.open
        observed_flags: list[int] = []

        def open_regular_for_probe(name: str, flags: int, *, dir_fd: int) -> int:
            observed_flags.append(flags)
            return real_open(regular, flags)

        try:
            with patch.object(preview.os, "open", side_effect=open_regular_for_probe):
                media_fd, _ = preview._open_owned_file_at(directory_fd, "001.jpg", 1024)
                os.close(media_fd)
                metadata = preview._read_sidecar(directory_fd, "001.jpg")
            self.assertEqual(metadata["description"], "safe")
            self.assertEqual(len(observed_flags), 2)
            for flags in observed_flags:
                self.assertTrue(flags & os.O_NONBLOCK)
                self.assertTrue(flags & os.O_NOFOLLOW)
        finally:
            os.close(directory_fd)

    def test_heic_conversion_uses_requested_quality_and_validates_output(self) -> None:
        def fake_sips(arguments: list[str], **_: object) -> SimpleNamespace:
            self.assertIn("heic", arguments)
            self.assertIn("88", arguments)
            Path(arguments[-1]).write_bytes(HEIC)
            return SimpleNamespace(returncode=0)

        with patch.object(preview.subprocess, "run", side_effect=fake_sips):
            converted = preview._convert_heic(PNG, Path("/usr/bin/sips"), self.root, "post")
        self.assertEqual(converted, HEIC)
        self.assertEqual(stat.S_IMODE((self.root / "post.capture.heic").stat().st_mode), 0o600)

    def test_capture_uses_offline_two_x_context_and_selects_one_output_format(self) -> None:
        observations: dict[str, object] = {}

        class FakePage:
            async def set_content(self, content: str, **_: object) -> None:
                observations["content"] = content

            async def wait_for_function(self, *_: object, **__: object) -> None:
                return None

            def locator(self, selector: str) -> FakePage:
                observations["locator"] = selector
                return self

            async def screenshot(self, *, type: str, **_: object) -> bytes:
                observations.setdefault("screenshots", []).append(type)
                return PNG if type == "png" else JPEG

        class FakeContext:
            async def route(self, pattern: object, handler: object) -> None:
                observations["route_pattern"] = pattern
                observations["route_handler"] = handler

            async def new_page(self) -> FakePage:
                return FakePage()

            async def close(self) -> None:
                return None

        class FakeCdp:
            async def send(self, _: str) -> dict[str, object]:
                return {"arguments": ["--mute-audio"]}

        class FakeBrowser:
            async def new_browser_cdp_session(self) -> FakeCdp:
                return FakeCdp()

            async def new_context(self, **kwargs: object) -> FakeContext:
                observations["context"] = kwargs
                return FakeContext()

            async def close(self) -> None:
                return None

        class FakeChromium:
            async def launch(self, **kwargs: object) -> FakeBrowser:
                observations["launch"] = kwargs
                return FakeBrowser()

        class FakeManager:
            async def __aenter__(self) -> SimpleNamespace:
                return SimpleNamespace(chromium=FakeChromium())

            async def __aexit__(self, *_: object) -> None:
                return None

        playwright_package = ModuleType("playwright")
        playwright_package.__path__ = []  # type: ignore[attr-defined]
        async_api = ModuleType("playwright.async_api")
        async_api.async_playwright = FakeManager  # type: ignore[attr-defined]
        metadata = preview.PostMetadata.from_mapping({"description": "caption"})
        card = preview.PreviewCard("post", preview._card_html(metadata, None, None))
        with (
            patch.dict(
                sys.modules,
                {"playwright": playwright_package, "playwright.async_api": async_api},
            ),
            patch.object(preview, "_convert_heic", return_value=HEIC),
        ):
            rendered = asyncio.run(
                preview._capture_cards([card], Path("/fake/chrome"), self.root, Path("/fake/sips"))
            )

        self.assertEqual([entry.filename for entry in rendered], ["post.heic"])
        self.assertEqual(observations["screenshots"], ["png"])
        self.assertEqual(observations["locator"], ".sheet")
        self.assertIn("device_scale_factor", observations["context"])
        self.assertEqual(observations["context"]["device_scale_factor"], 2)
        self.assertTrue(observations["context"]["offline"])
        self.assertFalse(observations["context"]["java_script_enabled"])
        self.assertIn("--disable-background-networking", observations["launch"]["args"])

    def test_capture_falls_back_to_high_quality_jpeg_without_sending_png(self) -> None:
        observations: list[tuple[str, object]] = []

        class FakePage:
            async def set_content(self, *_: object, **__: object) -> None:
                return None

            async def wait_for_function(self, *_: object, **__: object) -> None:
                return None

            def locator(self, _: str) -> FakePage:
                return self

            async def screenshot(self, *, type: str, **kwargs: object) -> bytes:
                observations.append((type, kwargs.get("quality")))
                return PNG if type == "png" else JPEG

        class FakeContext:
            async def route(self, *_: object) -> None:
                return None

            async def new_page(self) -> FakePage:
                return FakePage()

            async def close(self) -> None:
                return None

        class FakeCdp:
            async def send(self, _: str) -> dict[str, object]:
                return {"arguments": ["--mute-audio"]}

        class FakeBrowser:
            async def new_browser_cdp_session(self) -> FakeCdp:
                return FakeCdp()

            async def new_context(self, **_: object) -> FakeContext:
                return FakeContext()

            async def close(self) -> None:
                return None

        class FakeChromium:
            async def launch(self, **_: object) -> FakeBrowser:
                return FakeBrowser()

        class FakeManager:
            async def __aenter__(self) -> SimpleNamespace:
                return SimpleNamespace(chromium=FakeChromium())

            async def __aexit__(self, *_: object) -> None:
                return None

        playwright_package = ModuleType("playwright")
        playwright_package.__path__ = []  # type: ignore[attr-defined]
        async_api = ModuleType("playwright.async_api")
        async_api.async_playwright = FakeManager  # type: ignore[attr-defined]
        card = preview.PreviewCard("post", "<html><body>local</body></html>")
        with (
            patch.dict(
                sys.modules,
                {"playwright": playwright_package, "playwright.async_api": async_api},
            ),
            patch.object(preview, "_convert_heic", return_value=None),
        ):
            rendered = asyncio.run(
                preview._capture_cards([card], Path("/fake/chrome"), self.root, None)
            )

        self.assertEqual([entry.filename for entry in rendered], ["post.jpg"])
        self.assertEqual(observations, [("png", None), ("jpeg", 94)])

    def test_publish_outputs_leaves_only_private_deterministic_files(self) -> None:
        staging = self.output_dir / "stage"
        staging.mkdir(mode=0o700)
        os.chmod(staging, 0o700)
        output_fd = preview._open_private_directory(self.output_dir)
        try:
            preview._publish_outputs(
                output_fd,
                staging,
                [
                    preview.RenderedCard("post.jpg", JPEG),
                    preview.RenderedCard("item-001.jpg", JPEG),
                ],
            )
            self.assertEqual(
                set(os.listdir(self.output_dir)), {"stage", "post.jpg", "item-001.jpg"}
            )
            for name in ("post.jpg", "item-001.jpg"):
                info = (self.output_dir / name).stat()
                self.assertEqual(stat.S_IMODE(info.st_mode), 0o600)
            preview._publish_outputs(output_fd, staging, [preview.RenderedCard("post.heic", HEIC)])
            self.assertEqual(set(os.listdir(self.output_dir)), {"stage", "post.heic"})
        finally:
            os.close(output_fd)

    def test_render_previews_creates_post_card_and_only_distinct_item_cards(self) -> None:
        (self.input_dir / "001.jpg").write_bytes(b"synthetic media")
        (self.input_dir / "002.jpg").write_bytes(b"synthetic media")
        os.chmod(self.input_dir / "001.jpg", 0o600)
        os.chmod(self.input_dir / "002.jpg", 0o600)
        self.sidecar("001.jpg", item_caption="Slide-specific caption")
        self.sidecar("002.jpg")
        chrome = self.root / "chrome"
        ffmpeg = self.root / "ffmpeg"
        chrome.touch(mode=0o700)
        ffmpeg.touch(mode=0o700)
        os.chmod(chrome, 0o700)
        os.chmod(ffmpeg, 0o700)
        capture = AsyncMock(
            return_value=[
                preview.RenderedCard("post.jpg", JPEG),
                preview.RenderedCard("item-001.jpg", JPEG),
            ]
        )
        with (
            patch.object(preview, "_media_frame", return_value=PNG),
            patch.object(preview, "_avatar_frame", return_value=None),
            patch.object(preview, "_capture_cards", new=capture),
        ):
            names = preview.render_previews(
                self.input_dir,
                self.output_dir,
                ["001.jpg", "002.jpg"],
                chrome,
                ffmpeg,
                sips=None,
            )

        self.assertEqual(names, ["post.jpg", "item-001.jpg"])
        cards = capture.await_args.args[0]
        self.assertEqual([card.stem for card in cards], ["post", "item-001"])
        self.assertIn("Slide-specific caption", cards[1].html)
        self.assertNotIn("item-002", "\n".join(card.stem for card in cards))
        self.assertTrue((self.output_dir / "post.jpg").is_file())

    def test_render_previews_does_not_infer_item_caption_from_description(self) -> None:
        (self.input_dir / "001.jpg").write_bytes(b"synthetic media")
        os.chmod(self.input_dir / "001.jpg", 0o600)
        self.sidecar("001.jpg", description="Post caption", multi_captions=["not normalized"])
        chrome = self.root / "chrome"
        ffmpeg = self.root / "ffmpeg"
        chrome.touch(mode=0o700)
        ffmpeg.touch(mode=0o700)
        os.chmod(chrome, 0o700)
        os.chmod(ffmpeg, 0o700)
        capture = AsyncMock(return_value=[preview.RenderedCard("post.jpg", JPEG)])
        with (
            patch.object(preview, "_media_frame", return_value=PNG),
            patch.object(preview, "_avatar_frame", return_value=None),
            patch.object(preview, "_capture_cards", new=capture),
        ):
            names = preview.render_previews(
                self.input_dir,
                self.output_dir,
                ["001.jpg"],
                chrome,
                ffmpeg,
                sips=None,
            )

        self.assertEqual(names, ["post.jpg"])
        self.assertEqual([card.stem for card in capture.await_args.args[0]], ["post"])

    def test_metadata_dir_uses_ordinal_sidecars_for_post_and_story(self) -> None:
        (self.input_dir / "renamed.jpg").write_bytes(b"synthetic media")
        os.chmod(self.input_dir / "renamed.jpg", 0o600)
        self.sidecar(
            "renamed.jpg",
            username="stale_creator",
            description="Stale caption",
            story_caption="Stale Story caption",
        )

        metadata_dir = self.root / "refresh-metadata"
        metadata_dir.mkdir(mode=0o700)
        os.chmod(metadata_dir, 0o700)
        refreshed = metadata_dir / "001.jpg.json"
        refreshed.write_text(
            json.dumps(
                {
                    "username": "fresh_creator",
                    "description": "Refreshed post caption",
                    "item_caption": "Refreshed item caption",
                    "story_caption": "Refreshed Story caption",
                    "date": "2026-12-15T09:30:00+00:00",
                }
            ),
            encoding="utf-8",
        )
        os.chmod(refreshed, 0o600)

        chrome = self.root / "chrome"
        ffmpeg = self.root / "ffmpeg"
        chrome.touch(mode=0o700)
        ffmpeg.touch(mode=0o700)
        os.chmod(chrome, 0o700)
        os.chmod(ffmpeg, 0o700)

        async def capture(
            cards: object,
            *_: object,
            on_rendered: object = None,
        ) -> list[preview.RenderedCard] | list[str]:
            captured = list(cards)  # type: ignore[arg-type]
            outputs = [
                preview.RenderedCard(preview._jpeg_name(card.stem), JPEG) for card in captured
            ]
            if on_rendered is None:
                return outputs
            for output in outputs:
                on_rendered(output)  # type: ignore[operator]
            return [output.filename for output in outputs]

        for story in (False, True):
            with self.subTest(story=story):
                output_dir = self.root / ("story-output" if story else "post-output")
                output_dir.mkdir(mode=0o700)
                os.chmod(output_dir, 0o700)
                observed: list[preview.PreviewCard] = []

                async def capture_observed(
                    cards: object,
                    *args: object,
                    on_rendered: object = None,
                    observed_cards: list[preview.PreviewCard] = observed,
                ) -> list[preview.RenderedCard] | list[str]:
                    captured = list(cards)  # type: ignore[arg-type]
                    observed_cards.extend(captured)
                    return await capture(captured, *args, on_rendered=on_rendered)

                with (
                    patch.object(preview, "_media_frame", return_value=PNG),
                    patch.object(preview, "_avatar_frame", return_value=None),
                    patch.object(preview, "_capture_cards", new=capture_observed),
                ):
                    names = preview.render_previews(
                        self.input_dir,
                        output_dir,
                        ["renamed.jpg"],
                        chrome,
                        ffmpeg,
                        metadata_dir=metadata_dir,
                        story=story,
                    )

                self.assertEqual(
                    names,
                    ["item-001.jpg"] if story else ["post.jpg", "item-001.jpg"],
                )
                self.assertEqual(len(observed), 1 if story else 2)
                self.assertIn("fresh_creator", observed[0].html)
                self.assertNotIn("stale_creator", observed[0].html)
                if story:
                    self.assertIn("2026-12-15 09:30:00 UTC", observed[0].html)
                    self.assertIn("Refreshed Story caption", observed[0].html)
                    self.assertNotIn("Stale Story caption", observed[0].html)
                else:
                    self.assertIn("Refreshed post caption", observed[0].html)
                    self.assertNotIn("Refreshed Story caption", observed[0].html)
                    self.assertNotIn("Stale caption", observed[0].html)
                    self.assertIn("Refreshed item caption", observed[1].html)

    def test_cli_emits_deduplicated_sanitized_decode_diagnostics(self) -> None:
        (self.input_dir / "001.jpg").write_bytes(b"synthetic media")
        os.chmod(self.input_dir / "001.jpg", 0o600)
        self.sidecar("001.jpg")
        avatar = self.input_dir / "avatar.jpg"
        avatar.write_bytes(b"synthetic avatar")
        os.chmod(avatar, 0o600)

        chrome = self.root / "chrome"
        chrome.touch(mode=0o700)
        os.chmod(chrome, 0o700)
        ffmpeg = self.root / "ffmpeg"
        ffmpeg.write_text(
            f"#!{sys.executable}\n"
            "import sys\n"
            "sys.stderr.write('FFMPEG_PRIVATE_DETAIL_SHOULD_NOT_LEAK\\n')\n"
            "raise SystemExit(9)\n",
            encoding="utf-8",
        )
        os.chmod(ffmpeg, 0o700)
        capture = AsyncMock(return_value=[preview.RenderedCard("post.jpg", JPEG)])
        stderr = StringIO()

        with patch.object(preview, "_capture_cards", new=capture), redirect_stderr(stderr):
            status = preview.main(
                [
                    "--chrome",
                    str(chrome),
                    "--ffmpeg",
                    str(ffmpeg),
                    "--input-dir",
                    str(self.input_dir),
                    "--output-dir",
                    str(self.output_dir),
                    "--files",
                    "001.jpg",
                    "--avatar",
                    str(avatar),
                ]
            )

        self.assertEqual(status, 0)
        self.assertTrue((self.output_dir / "post.jpg").is_file())
        self.assertEqual(
            stderr.getvalue().splitlines(),
            [
                "instagram-preview: media_decode_error",
                "instagram-preview: avatar_decode_error",
            ],
        )
        self.assertNotIn("FFMPEG_PRIVATE_DETAIL_SHOULD_NOT_LEAK", stderr.getvalue())
        self.assertNotIn(str(self.root), stderr.getvalue())

    def test_story_render_emits_each_local_item_and_falls_back_per_item(self) -> None:
        (self.input_dir / "001.jpg").write_bytes(b"synthetic media")
        os.chmod(self.input_dir / "001.jpg", 0o600)
        first = self.input_dir / "001.jpg.json"
        first.write_text(
            json.dumps(
                {
                    "username": "creator",
                    "fullname": "Creator 名 🌱",
                    "date": "2026-12-15T09:30:00+00:00",
                    "post_date": "2026-12-14T12:00:00+00:00",
                    "description": "bad \ud800 caption not rendered by Story",
                    "story_caption": "Dedicated caption <for this Story>",
                    "media_url": "https://cdn.example/private-story.mp4?token=secret",
                    "audio_artist": "Verified Artist",
                    "audio_title": "Verified Track",
                },
                ensure_ascii=True,
            ),
            encoding="utf-8",
        )
        os.chmod(first, 0o600)
        second = self.input_dir / "002.jpg.json"
        second.write_text(
            json.dumps(
                {
                    "description": "Linked post text without a Story caption",
                    "audio_artist": "Artist",
                    "audio_title": "bad \ud800 title",
                },
                ensure_ascii=True,
            ),
            encoding="utf-8",
        )
        os.chmod(second, 0o600)
        chrome = self.root / "chrome"
        ffmpeg = self.root / "ffmpeg"
        chrome.touch(mode=0o700)
        ffmpeg.touch(mode=0o700)
        os.chmod(chrome, 0o700)
        os.chmod(ffmpeg, 0o700)
        observed: list[preview.PreviewCard] = []

        async def capture_story(
            cards: object,
            _: Path,
            __: Path,
            ___: Path | None,
            *,
            on_rendered: object = None,
        ) -> list[str]:
            self.assertFalse(isinstance(cards, list), "Story cards must be produced lazily")
            self.assertTrue(callable(on_rendered))
            names = []
            for card in cards:  # type: ignore[union-attr]
                observed.append(card)
                filename = preview._jpeg_name(card.stem)
                output = preview.RenderedCard(filename, JPEG)
                on_rendered(output)  # type: ignore[operator]
                names.append(filename)
            return names

        def media_frame(_: object, __: object, ___: str, ____: Path, ordinal: int) -> bytes | None:
            if ordinal == 1:
                return PNG
            raise preview.PreviewError("local input unavailable")

        with (
            patch.object(preview, "_media_frame", side_effect=media_frame),
            patch.object(preview, "_avatar_frame", return_value=None),
            patch.object(preview, "_report_preview_issue") as report_issue,
            patch.object(preview, "_capture_cards", new=capture_story),
        ):
            names = preview.render_previews(
                self.input_dir,
                self.output_dir,
                ["001.jpg", "002.jpg"],
                chrome,
                ffmpeg,
                story=True,
                username="fallback_creator",
            )

        self.assertEqual(names, ["item-001.jpg", "item-002.jpg"])
        self.assertEqual([card.stem for card in observed], ["item-001", "item-002"])
        self.assertIn("2026-12-15 09:30:00 UTC", observed[0].html)
        self.assertNotIn("2026-12-14 12:00:00 UTC", observed[0].html)
        self.assertIn("Creator 名 🌱", observed[0].html)
        self.assertIn("Verified Artist · Verified Track", observed[0].html)
        self.assertIn('class="story-caption-bubble"', observed[0].html)
        self.assertIn("Dedicated caption &lt;for this Story&gt;", observed[0].html)
        self.assertNotIn("cdn.example", observed[0].html)
        self.assertNotIn("bad", observed[0].html)
        self.assertIn('class="creator-name">fallback_creator</div>', observed[1].html)
        self.assertNotIn('class="story-caption-bubble"', observed[1].html)
        self.assertNotIn("Linked post text without a Story caption", observed[1].html)
        self.assertNotIn("@fallback_creator", observed[1].html)
        self.assertNotIn("bad", observed[1].html)
        self.assertIn("Local media preview unavailable", observed[1].html)
        self.assertEqual(set(os.listdir(self.output_dir)), {"item-001.jpg", "item-002.jpg"})
        report_issue.assert_any_call("media_no_frame")

    def test_story_render_supports_100_items_without_output_accumulation(self) -> None:
        files = [f"{index:03}.jpg" for index in range(1, preview.MAX_FILES + 1)]
        chrome = self.root / "chrome"
        ffmpeg = self.root / "ffmpeg"
        chrome.touch(mode=0o700)
        ffmpeg.touch(mode=0o700)
        os.chmod(chrome, 0o700)
        os.chmod(ffmpeg, 0o700)
        observed: list[str] = []

        async def capture_story(
            cards: object,
            _: Path,
            __: Path,
            ___: Path | None,
            *,
            on_rendered: object = None,
        ) -> list[str]:
            self.assertFalse(isinstance(cards, list), "Story cards must be produced lazily")
            self.assertTrue(callable(on_rendered))
            names = []
            for card in cards:  # type: ignore[union-attr]
                filename = preview._jpeg_name(card.stem)
                output = preview.RenderedCard(filename, JPEG)
                on_rendered(output)  # type: ignore[operator]
                observed.append(filename)
                names.append(filename)
            return names

        with (
            patch.object(preview, "_media_frame", return_value=None),
            patch.object(preview, "_avatar_frame", return_value=None),
            patch.object(preview, "_capture_cards", new=capture_story),
        ):
            names = preview.render_previews(
                self.input_dir,
                self.output_dir,
                files,
                chrome,
                ffmpeg,
                story=True,
                username="creator",
            )

        expected = [f"item-{index:03}.jpg" for index in range(1, preview.MAX_FILES + 1)]
        self.assertEqual(names, expected)
        self.assertEqual(observed, expected)
        self.assertEqual(set(os.listdir(self.output_dir)), set(expected))
        self.assertFalse(any(name.startswith("post.") for name in os.listdir(self.output_dir)))

    @unittest.skipUnless(
        os.environ.get("RUN_INSTAGRAM_PREVIEW_SMOKE") == "1",
        "set RUN_INSTAGRAM_PREVIEW_SMOKE=1 for the local Chrome/FFmpeg smoke",
    )
    def test_real_chrome_ffmpeg_and_heic_smoke(self) -> None:
        try:
            __import__("playwright.async_api")
        except ImportError:
            self.skipTest("Playwright is not installed in this Python environment")
        chrome = Path("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome")
        ffmpeg_text = shutil.which("ffmpeg")
        sips = Path("/usr/bin/sips")
        if not chrome.is_file() or ffmpeg_text is None or not sips.is_file():
            self.skipTest("local Chrome, FFmpeg, or sips is unavailable")
        ffmpeg = Path(ffmpeg_text)
        image = self.input_dir / "001.png"
        video = self.input_dir / "002.mp4"
        subprocess.run(
            [
                str(ffmpeg),
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=c=green:s=640x480:r=1:d=1",
                "-frames:v",
                "1",
                "-an",
                "-y",
                str(image),
            ],
            check=True,
            timeout=20,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        subprocess.run(
            [
                str(ffmpeg),
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=c=blue:s=480x640:r=1:d=1",
                "-t",
                "1",
                "-an",
                "-c:v",
                "mpeg4",
                "-pix_fmt",
                "yuv420p",
                "-y",
                str(video),
            ],
            check=True,
            timeout=20,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        for path in (image, video):
            os.chmod(path, 0o600)
        self.sidecar("001.png", count=2, story_caption="Story caption · 中文 🌿")
        self.sidecar("002.mp4", count=2, media_caption="A genuine second-frame caption")

        names = preview.render_previews(
            self.input_dir,
            self.output_dir,
            ["001.png", "002.mp4"],
            chrome,
            ffmpeg,
            sips=sips,
        )

        self.assertEqual(names, ["post.heic", "item-002.heic"])
        self.assertFalse((self.output_dir / "post.jpg").exists())
        self.assertFalse((self.output_dir / "post.png").exists())
        self.assertFalse((self.output_dir / "item-002.jpg").exists())
        for name in names:
            output = self.output_dir / name
            self.assertEqual(stat.S_IMODE(output.stat().st_mode), 0o600)
            details = subprocess.run(
                [str(sips), "-g", "pixelWidth", "-g", "pixelHeight", str(output)],
                check=True,
                capture_output=True,
                text=True,
                timeout=10,
            ).stdout
            self.assertIn("pixelWidth: 1440", details)

        story_output = self.root / "story-output"
        story_output.mkdir(mode=0o700)
        os.chmod(story_output, 0o700)
        story_names = preview.render_previews(
            self.input_dir,
            story_output,
            ["001.png", "002.mp4"],
            chrome,
            ffmpeg,
            sips=sips,
            story=True,
            username="creator",
        )

        self.assertEqual(story_names, ["item-001.heic", "item-002.heic"])
        for name in story_names:
            output = story_output / name
            self.assertEqual(stat.S_IMODE(output.stat().st_mode), 0o600)
            details = subprocess.run(
                [str(sips), "-g", "pixelWidth", "-g", "pixelHeight", str(output)],
                check=True,
                capture_output=True,
                text=True,
                timeout=10,
            ).stdout
            self.assertIn("pixelWidth: 1440", details)
            self.assertIn("pixelHeight: 2560", details)


if __name__ == "__main__":
    unittest.main()
