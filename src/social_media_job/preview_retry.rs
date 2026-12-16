//! Best-effort preview diagnostics and explicit re-rendering of archived Instagram media.

use super::{
    INSTAGRAM_ALBUM_MANIFEST_VERSION, MAX_INSTAGRAM_METADATA, Originals, archive_path, bot_id,
    collect_instagram_previews, instagram_preview_avatar, instagram_story_owner, load_originals,
    owner_matches, private_directory_identity, private_instagram_avatar_directory,
    social_storage_root, story_avatar_author_allowed, valid_instagram_username, valid_name,
    verified_file_digest,
};
use crate::config::AppConfig;
use crate::queue::{TaskRecord, TaskStatus};
use crate::router::JobRequest;
use crate::safe_fs::{BoundEntry, EntryIdentity, RootedFs};
use crate::social_media::{
    InstagramPreviewOptions, canonicalize_url, is_instagram_post, is_instagram_story,
    render_instagram_preview,
};
use crate::telegram::TelegramClient;
use anyhow::{Context, Result, ensure};
use serde_json::value::RawValue;
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const METADATA_DIR: &str = ".instagram-preview-metadata";
const MAX_CARD_BYTES: usize = 24 * 1024 * 1024;
const MAX_STORY_AUTHOR_COMMENTS: usize = 100;
const MAX_STORY_AUTHOR_COMMENT_BYTES: usize = 32 * 1024;
const STORY_TEXT_FIELDS: &[&str] = &[
    "username",
    "fullname",
    "date",
    "audio_title",
    "story_caption",
];
const POST_TEXT_FIELDS: &[&str] = &[
    "username",
    "fullname",
    "date",
    "post_date",
    "location_name",
    "description",
    "item_caption",
    "media_caption",
    "audio_title",
];

fn preview_metadata(value: &Value, resolved_url: &str) -> Value {
    let mut metadata = Map::new();
    let story = is_instagram_story(resolved_url);
    let fields = if story {
        STORY_TEXT_FIELDS
    } else {
        POST_TEXT_FIELDS
    };
    for &name in fields {
        let limit = if matches!(
            name,
            "description" | "item_caption" | "media_caption" | "story_caption"
        ) {
            32 * 1024
        } else {
            4 * 1024
        };
        if let Some(text) = value.get(name).and_then(Value::as_str).filter(|text| {
            text.len() <= limit && (name != "story_caption" || !text.trim().is_empty())
        }) {
            metadata.insert(name.to_owned(), text.into());
        }
    }
    if story && let Some(comments) = value.get("story_author_comments") {
        metadata.insert("story_author_comments".into(), comments.clone());
    }
    if !metadata.contains_key("username")
        && let Some(username) = value.pointer("/user/username").and_then(Value::as_str)
        && valid_instagram_username(username)
    {
        metadata.insert("username".into(), username.into());
    }
    if let Some(artists) = value.get("audio_artist")
        && (artists.as_str().is_some_and(|artist| artist.len() <= 80)
            || artists.as_array().is_some_and(|list| {
                list.len() <= 4
                    && list
                        .iter()
                        .all(|entry| entry.as_str().is_some_and(|artist| artist.len() <= 80))
            }))
    {
        metadata.insert("audio_artist".into(), artists.clone());
    }
    if is_instagram_post(resolved_url) {
        metadata.insert("post_url".into(), resolved_url.into());
    }
    Value::Object(metadata)
}

fn bounded_story_author_comments(value: &RawValue) -> Option<Value> {
    let comments = serde_json::from_str::<Vec<&RawValue>>(value.get()).ok()?;
    let mut output = Vec::new();
    let mut total_bytes = 0;
    for comment in comments {
        if output.len() >= MAX_STORY_AUTHOR_COMMENTS {
            break;
        }
        let Ok(comment) = serde_json::from_str::<String>(comment.get()) else {
            continue;
        };
        let comment_bytes = comment.len();
        if comment.trim().is_empty() || comment_bytes > MAX_STORY_AUTHOR_COMMENT_BYTES {
            continue;
        }
        if total_bytes + comment_bytes > MAX_STORY_AUTHOR_COMMENT_BYTES {
            break;
        }
        total_bytes += comment_bytes;
        output.push(Value::String(comment));
    }
    (!output.is_empty()).then_some(Value::Array(output))
}

pub(super) fn read_instagram_sidecar(bytes: &[u8], story: bool) -> Option<Value> {
    if !story {
        return serde_json::from_slice(bytes).ok();
    }
    // A provider may escape an invalid surrogate in an optional field. Decode
    // each selected field on its own so a valid Story caption still survives.
    let raw = serde_json::from_slice::<BTreeMap<String, &RawValue>>(bytes).ok()?;
    let fields = raw
        .into_iter()
        .filter(|(name, _)| {
            STORY_TEXT_FIELDS.contains(&name.as_str())
                || matches!(
                    name.as_str(),
                    "user"
                        | "audio_artist"
                        | "media_id"
                        | "owner_avatar_url"
                        | "story_author_comments"
                )
        })
        .filter_map(|(name, value)| {
            let value = if name == "story_author_comments" {
                bounded_story_author_comments(value)
            } else {
                serde_json::from_str(value.get()).ok()
            }?;
            Some((name, value))
        })
        .collect::<Map<String, Value>>();
    Some(Value::Object(fields))
}

fn metadata_name(index: usize) -> String {
    format!("{index:03}.jpg.json")
}

pub(super) struct PreviewSidecars {
    pub(super) raw: Vec<(BoundEntry, EntryIdentity)>,
    pub(super) display: Vec<(usize, Value)>,
}

pub(super) fn read_preview_sidecars(
    root: &RootedFs,
    directory: &Path,
    originals: &Originals,
) -> Result<PreviewSidecars> {
    let mut raw = Vec::new();
    let mut display = Vec::new();
    let story = is_instagram_story(&originals.url);
    for (index, original) in originals.files.iter().enumerate() {
        let path = directory.join(format!("{}.json", original.name));
        let Some(file) = root.open_bound_file(&path)? else {
            continue;
        };
        let policy = file.access_policy()?;
        ensure!(
            policy.owner == unsafe { libc::geteuid() } && policy.link_count == 1,
            "Instagram metadata sidecar is not exclusively owned by the bot user"
        );
        let entry = root.bind_entry(&path, false)?;
        raw.push((entry, file.identity()));
        if let Some(row) = file
            .read_limited(MAX_INSTAGRAM_METADATA)
            .ok()
            .and_then(|bytes| read_instagram_sidecar(&bytes, story))
        {
            display.push((index + 1, preview_metadata(&row, &originals.url)));
        }
    }
    Ok(PreviewSidecars { raw, display })
}

pub(super) fn save_preview_metadata(
    root: &RootedFs,
    archive: &Path,
    items: Vec<(usize, Value)>,
) -> Result<()> {
    if items.is_empty() {
        return Ok(());
    }
    let directory = archive.join(METADATA_DIR);
    root.create_dir(&directory, 0o700)?;
    private_directory_identity(root, &directory)?;
    let mut result = Ok(());
    for (index, metadata) in items {
        let path = directory.join(metadata_name(index));
        let row = save_preview_metadata_row(root, &path, &metadata);
        if result.is_ok() {
            result = row;
        }
    }
    result
}

fn save_preview_metadata_row(root: &RootedFs, path: &Path, metadata: &Value) -> Result<()> {
    let bytes = serde_json::to_vec(metadata)?;
    ensure!(
        bytes.len() <= MAX_INSTAGRAM_METADATA,
        "Instagram preview metadata is too large"
    );
    if let Some(existing) = root.open_bound_file(path)? {
        existing.validate_private_single_link(0o600)?;
        if existing.read_limited(MAX_INSTAGRAM_METADATA)? == bytes {
            return Ok(());
        }
        // A stopped render may have left a partially written file. The raw
        // sidecar is still available while repairing it.
        let entry = root.bind_entry(path, false)?;
        root.remove_bound_file_if_identity(&entry, existing.identity())?;
    }
    root.create_new_bound_file(path, &bytes, 0o600)?;
    Ok(())
}

fn issue_description(code: &str) -> Option<&'static str> {
    Some(match code {
        "media_timeout" => "FFmpeg timed out while extracting the media frame.",
        "media_spawn_error" => "The media frame extraction process could not be started.",
        "media_decode_error" => "FFmpeg reported an error while decoding the media.",
        "media_no_frame" => "FFmpeg did not produce a valid media frame.",
        "avatar_timeout" => "FFmpeg timed out while decoding the avatar.",
        "avatar_spawn_error" => "The avatar decode process could not be started.",
        "avatar_decode_error" => "FFmpeg reported an error while decoding the avatar.",
        "avatar_no_frame" => "FFmpeg did not produce a valid avatar image.",
        "avatar_input_invalid" => "The downloaded avatar could not be validated.",
        "avatar_lookup_timeout" => "The Instagram avatar lookup timed out.",
        "avatar_lookup_failed" => "The Instagram avatar lookup did not return a usable file.",
        "render_timeout" => "The preview renderer reached its overall time limit.",
        "render_failed" => "The preview renderer could not produce a valid card.",
        "render_interrupted" => "The previous preview render was interrupted before publication.",
        "metadata_unavailable" => "Instagram preview metadata was unavailable.",
        "metadata_save_failed" => "Preview metadata could not be saved for a future refresh.",
        _ => return None,
    })
}

fn diagnostic_document(diagnostics: &[String]) -> Option<Vec<u8>> {
    let mut descriptions = std::collections::BTreeSet::new();
    for code in diagnostics {
        if let Some(description) = issue_description(code) {
            descriptions.insert((code.as_str(), description));
        }
    }
    if descriptions.is_empty() {
        return None;
    }
    let mut text = String::from("Instagram preview diagnostics\n");
    for (code, description) in descriptions {
        text.push_str(&format!("- {code}: {description}\n"));
    }
    Some(text.into_bytes())
}

async fn send_diagnostics(
    telegram: &TelegramClient,
    task: &TaskRecord,
    reply_message_id: i64,
    diagnostics: &[String],
) -> Result<bool> {
    let Some(bytes) = diagnostic_document(diagnostics) else {
        return Ok(false);
    };
    let caption = format!(
        "Instagram preview diagnostics. To render again, send /preview {}.",
        task.id
    );
    telegram
        .send_document_reply(
            task.chat_id,
            reply_message_id,
            "instagram-preview.log",
            &caption,
            bytes,
        )
        .await?;
    Ok(true)
}

fn saved_instagram_archive(
    config: &AppConfig,
    task: &TaskRecord,
) -> Result<(RootedFs, PathBuf, Originals)> {
    ensure!(
        task.status == TaskStatus::Completed
            && owner_matches(
                config,
                task.chat_id,
                task.submitter_user_id,
                task.message_id
            )
            && bot_id(config).is_some_and(|id| task.social_bot_id == Some(id)),
        "Instagram preview tools require a completed task from this private bot chat"
    );
    let JobRequest::Social { url } = &task.job else {
        anyhow::bail!("This task has no Instagram preview");
    };
    let root = social_storage_root(config, false)?;
    let archive = archive_path(config, task)?;
    let originals = load_originals(&root, &archive, task, url)?;
    Ok((root, archive, originals))
}

pub(crate) async fn send_preview_diagnostics(
    config: &AppConfig,
    task: &TaskRecord,
    telegram: &TelegramClient,
) -> Result<bool> {
    let (_, _, originals) = saved_instagram_archive(config, task)?;
    send_diagnostics(
        telegram,
        task,
        task.message_id,
        &originals.preview_diagnostics,
    )
    .await
}

fn legacy_metadata(name: &str, url: &str) -> Value {
    // Names were generated from the Instagram identity and UTC timestamp at download.
    let stem = Path::new(name)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or_default();
    let parsed = stem.match_indices('_').find_map(|(split, _)| {
        let username = &stem[..split];
        let remainder = &stem[split + 1..];
        let (date, source) = remainder.split_once('_')?;
        let digits = date.as_bytes();
        if !valid_instagram_username(username)
            || source.is_empty()
            || digits.len() != 15
            || digits[8] != b'-'
            || !digits[..8]
                .iter()
                .chain(&digits[9..])
                .all(u8::is_ascii_digit)
        {
            return None;
        }
        Some((username, date, source))
    });
    let username = parsed
        .map(|(owner, _, _)| owner)
        .or_else(|| instagram_story_owner(url));
    let mut result = preview_metadata(&Value::Null, url);
    if let Some(owner) = username.filter(|owner| valid_instagram_username(owner)) {
        result["username"] = owner.into();
    }
    if let Some((_, date, source)) = parsed {
        result["date"] = format!(
            "{}-{}-{} {}:{}:{}",
            &date[..4],
            &date[4..6],
            &date[6..8],
            &date[9..11],
            &date[11..13],
            &date[13..15]
        )
        .into();
        if !is_instagram_story(url)
            && result.get("post_url").is_none()
            && let Some((code, index)) = source.rsplit_once('_')
            && index.len() == 3
            && index.bytes().all(|byte| byte.is_ascii_digit())
            && let Some(resolved) =
                canonicalize_url(&format!("https://www.instagram.com/p/{code}/"))
            && is_instagram_post(&resolved)
        {
            result["post_url"] = resolved.into();
        }
    }
    result
}

fn read_saved_preview_metadata(root: &RootedFs, path: &Path) -> Result<Option<Value>> {
    let Some(file) = root.open_bound_file(path)? else {
        return Ok(None);
    };
    file.validate_private_single_link(0o600)?;
    let row: Value = serde_json::from_slice(&file.read_limited(MAX_INSTAGRAM_METADATA)?)?;
    ensure!(
        row.is_object(),
        "Saved Instagram preview metadata is invalid"
    );
    Ok(Some(row))
}

#[derive(Debug)]
struct RefreshInputs {
    files: Vec<PathBuf>,
    author: Option<String>,
    avatar_author: Option<String>,
    legacy: bool,
    damaged_metadata: bool,
}

fn preview_author(row: &Value) -> Option<&str> {
    row.get("username")
        .and_then(Value::as_str)
        .filter(|name| valid_instagram_username(name))
}

fn refresh_inputs(
    root: &RootedFs,
    archive: &Path,
    originals: &Originals,
    scratch_root: &RootedFs,
    scratch: &Path,
) -> Result<RefreshInputs> {
    let directory = archive.join(METADATA_DIR);
    let archive_identity = private_directory_identity(root, archive)?;
    let (has_saved_metadata, mut damaged_metadata) =
        match root.entry_identity_if_parent_exists(&directory) {
            Ok(None) => (false, false),
            Ok(Some(_)) if private_directory_identity(root, &directory).is_ok() => (true, false),
            _ => (false, true),
        };
    let mut files = Vec::with_capacity(originals.files.len());
    let mut metadata = Vec::new();
    let mut row_authors = Vec::with_capacity(originals.files.len());
    let mut author = None;
    for (index, original) in originals.files.iter().enumerate() {
        let path = archive.join(&original.name);
        let file = root
            .open_bound_file(&path)?
            .context("An archived Instagram original is missing")?;
        ensure!(
            verified_file_digest(&file)? == original.sha256,
            "An archived Instagram original changed since download"
        );
        files.push(path);
        let stored = if has_saved_metadata {
            match read_saved_preview_metadata(root, &directory.join(metadata_name(index + 1))) {
                Ok(row) => row,
                Err(_) => {
                    damaged_metadata = true;
                    None
                }
            }
        } else {
            None
        };
        row_authors.push(stored.as_ref().and_then(preview_author).map(str::to_owned));
        let row = stored.unwrap_or_else(|| legacy_metadata(&original.name, &originals.url));
        if author.is_none() {
            author = preview_author(&row).map(str::to_owned);
        }
        metadata.push((index + 1, row));
    }
    ensure!(
        private_directory_identity(root, archive)? == archive_identity,
        "The Instagram archive changed during preview refresh"
    );
    let avatar_author = if is_instagram_story(&originals.url)
        && !story_avatar_author_allowed(row_authors.iter().map(Option::as_deref), author.as_deref())
    {
        None
    } else {
        author.clone()
    };
    save_preview_metadata(scratch_root, scratch, metadata)?;
    Ok(RefreshInputs {
        files,
        author,
        avatar_author,
        legacy: !has_saved_metadata,
        damaged_metadata,
    })
}

fn refreshed_filename(archive_file: Option<&Path>, card_name: &str, item: usize) -> String {
    let filename = archive_file.and_then(|path| {
        let stem = path.file_stem()?.to_str()?;
        let (prefix, index) = stem.rsplit_once('_')?;
        if index.len() != 3 || !index.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        let extension = Path::new(card_name).extension()?.to_str()?;
        Some(format!("{prefix}_{item:03}-preview.{extension}"))
    });
    filename
        .filter(|name| valid_name(name))
        .unwrap_or_else(|| card_name.into())
}

pub(crate) async fn refresh_instagram_preview(
    config: &AppConfig,
    task: &TaskRecord,
    telegram: &TelegramClient,
    reply_message_id: i64,
) -> Result<()> {
    let (root, archive, originals) = saved_instagram_archive(config, task)?;
    ensure!(
        originals.version == INSTAGRAM_ALBUM_MANIFEST_VERSION,
        "This task has no Instagram post or Story preview"
    );
    let story = is_instagram_story(&originals.url);
    let count = originals.files.len();
    let scratch = private_instagram_avatar_directory()?;
    let scratch_root = RootedFs::new(scratch.path())?;
    let stage = scratch.path().to_owned();
    let output = stage.join("cards");
    scratch_root.create_dir(&output, 0o700)?;
    let RefreshInputs {
        files,
        author,
        avatar_author,
        legacy,
        damaged_metadata,
    } = tokio::task::spawn_blocking({
        let archive = archive.clone();
        let stage = stage.clone();
        let scratch_root = scratch_root.clone();
        move || refresh_inputs(&root, &archive, &originals, &scratch_root, &stage)
    })
    .await
    .context("Instagram preview input verification did not finish")??;

    let mut diagnostics: Vec<String> = Vec::new();
    if damaged_metadata {
        diagnostics.push("metadata_unavailable".into());
    }
    let avatar = if let Some(author) = avatar_author.as_deref() {
        match instagram_preview_avatar(config, author, None).await {
            Ok(avatar) => Some(avatar),
            Err(code) => {
                diagnostics.push(code.into());
                None
            }
        }
    } else {
        None
    };
    let metadata_dir = stage.join(METADATA_DIR);
    let rendered = render_instagram_preview(
        config,
        &archive,
        &output,
        &files,
        InstagramPreviewOptions {
            story,
            story_username: author.as_deref(),
            avatar: avatar.as_ref().map(|(_, file)| file.as_path()),
            metadata_dir: Some(&metadata_dir),
        },
    )
    .await;

    diagnostics.extend(rendered.diagnostics.into_iter().map(str::to_owned));
    let cards = if rendered.success {
        collect_instagram_previews(&scratch_root, &output, count, story)
    } else {
        Ok(Vec::new())
    };
    match cards {
        Ok(cards) => {
            for card in cards {
                let file = scratch_root
                    .open_bound_file(&output.join(&card.file.name))?
                    .context("A refreshed Instagram preview is missing")?;
                file.validate_private_single_link(0o600)?;
                let bytes = file.read_limited(MAX_CARD_BYTES)?;
                let caption = if legacy && !story {
                    "Refreshed Instagram preview with the metadata available in this archive."
                } else {
                    "Refreshed Instagram preview"
                };
                let ordinal = card.item.unwrap_or(0);
                let filename = refreshed_filename(
                    files.get(ordinal.saturating_sub(1)).map(PathBuf::as_path),
                    &card.file.name,
                    ordinal,
                );
                telegram
                    .send_document_reply(task.chat_id, reply_message_id, &filename, caption, bytes)
                    .await?;
            }
        }
        Err(_) => diagnostics.push("render_failed".into()),
    }
    send_diagnostics(telegram, task, reply_message_id, &diagnostics).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instagram_preview_log_accepts_only_known_sanitized_codes() {
        let codes = vec![
            "media_timeout".to_owned(),
            "SECRET=https://example.com".to_owned(),
            "avatar_lookup_timeout".to_owned(),
            "media_timeout".to_owned(),
            "avatar_identity_unavailable".to_owned(),
            "legacy_metadata_unavailable".to_owned(),
        ];
        let log = String::from_utf8(diagnostic_document(&codes).unwrap()).unwrap();
        assert_eq!(log.matches("media_timeout").count(), 1);
        assert!(log.contains("avatar_lookup_timeout"));
        assert!(!log.contains("SECRET"));
        assert!(!log.contains("https://"));
        assert!(!log.contains("avatar_identity_unavailable"));
        assert!(!log.contains("legacy_metadata_unavailable"));
        assert!(
            diagnostic_document(&[
                "unknown".into(),
                "avatar_identity_unavailable".into(),
                "legacy_metadata_unavailable".into(),
            ])
            .is_none()
        );
    }

    #[test]
    fn instagram_preview_metadata_keeps_display_fields_and_discards_download_urls() {
        let metadata = preview_metadata(
            &serde_json::json!({
                "user": {"username":"example_user","profile_pic_url":"https://cdn.invalid/secret"},
                "description":"Caption",
                "story_caption":"Story text",
                "audio_title":"Track",
                "audio_artist":["Artist"],
                "post_url":"https://example.com",
                "url":"https://cdn.invalid/ephemeral",
            }),
            "https://www.instagram.com/p/Example/",
        );
        assert_eq!(metadata["username"], "example_user");
        assert_eq!(metadata["description"], "Caption");
        assert!(!metadata.as_object().unwrap().contains_key("story_caption"));
        assert_eq!(metadata["post_url"], "https://www.instagram.com/p/Example/");
        assert!(!metadata.to_string().contains("cdn.invalid"));
    }

    #[test]
    fn instagram_story_author_comments_skip_bad_entries_and_preserve_native_caption() {
        let row = read_instagram_sidecar(
            br#"{"story_caption":"Native caption","story_author_comments":["First",7,"\ud800","  ","Second"]}"#,
            true,
        )
        .expect("valid Story metadata should be read");
        assert_eq!(row["story_caption"], "Native caption");
        assert_eq!(
            row["story_author_comments"],
            serde_json::json!(["First", "Second"])
        );

        let story = preview_metadata(&row, "https://www.instagram.com/stories/example_user/");
        assert_eq!(
            story["story_author_comments"],
            serde_json::json!(["First", "Second"])
        );
        let post = preview_metadata(&row, "https://www.instagram.com/p/Example/");
        assert!(post.get("story_author_comments").is_none());
    }

    #[test]
    fn instagram_story_author_comments_skip_oversized_entries_and_truncate_at_limits() {
        let parse = |row: &Value| {
            let bytes = serde_json::to_vec(row).unwrap();
            read_instagram_sidecar(&bytes, true).unwrap()
        };
        let oversized = "x".repeat(MAX_STORY_AUTHOR_COMMENT_BYTES + 1);
        let row = serde_json::json!({
            "story_caption": "Caption survives",
            "story_author_comments": [oversized, "healthy after oversized"]
        });
        let metadata = preview_metadata(
            &parse(&row),
            "https://www.instagram.com/stories/example_user/",
        );
        assert_eq!(metadata["story_caption"], "Caption survives");
        assert_eq!(
            metadata["story_author_comments"],
            serde_json::json!(["healthy after oversized"])
        );

        let first = "a".repeat(MAX_STORY_AUTHOR_COMMENT_BYTES / 2 + 1);
        let second = "b".repeat(MAX_STORY_AUTHOR_COMMENT_BYTES / 2 + 1);
        let row = serde_json::json!({
            "story_author_comments": [first.clone(), second, "after byte limit"]
        });
        let metadata = preview_metadata(
            &parse(&row),
            "https://www.instagram.com/stories/example_user/",
        );
        let comments = metadata["story_author_comments"].as_array().unwrap();
        assert_eq!(comments, &[Value::String(first)]);

        let values = (0..=MAX_STORY_AUTHOR_COMMENTS)
            .map(|index| format!("comment {index}"))
            .collect::<Vec<_>>();
        let row = serde_json::json!({"story_author_comments": values});
        let metadata = preview_metadata(
            &parse(&row),
            "https://www.instagram.com/stories/example_user/",
        );
        let comments = metadata["story_author_comments"].as_array().unwrap();
        assert_eq!(comments.len(), MAX_STORY_AUTHOR_COMMENTS);
        assert_eq!(comments.last().unwrap(), "comment 99");
    }

    #[test]
    fn instagram_legacy_preview_fields_are_recovered_from_archive_name() {
        let result = legacy_metadata(
            "example_user_20251205-135809_TestMediaCode_001.jpg",
            "https://www.instagram.com/share/ShortCode/",
        );
        assert_eq!(result["username"], "example_user");
        assert_eq!(result["date"], "2025-12-05 13:58:09");
        assert_eq!(
            result["post_url"],
            "https://www.instagram.com/p/TestMediaCode/"
        );
    }

    #[test]
    fn instagram_preview_saves_other_rows_after_one_save_fails() {
        let source = private_instagram_avatar_directory().unwrap();
        let root = RootedFs::new(source.path()).unwrap();
        let metadata_dir = source.path().join(METADATA_DIR);
        root.create_dir(&metadata_dir, 0o700).unwrap();
        root.create_dir(&metadata_dir.join(metadata_name(1)), 0o700)
            .unwrap();
        let rows = vec![
            (1, serde_json::json!({"story_caption":"Blocked"})),
            (2, serde_json::json!({"story_caption":"Saved"})),
        ];
        assert!(save_preview_metadata(&root, source.path(), rows).is_err());
        let row: Value =
            serde_json::from_slice(&std::fs::read(metadata_dir.join(metadata_name(2))).unwrap())
                .unwrap();
        assert_eq!(row["story_caption"], "Saved");
    }

    #[test]
    fn instagram_story_refresh_preserves_healthy_caption_after_a_damaged_row() {
        let source = private_instagram_avatar_directory().unwrap();
        let root = RootedFs::new(source.path()).unwrap();
        let archive = source.path().join("archive");
        root.create_dir(&archive, 0o700).unwrap();
        let mut files = Vec::new();
        for name in ["001.jpg", "002.jpg"] {
            let path = archive.join(name);
            root.create_new_bound_file(&path, name.as_bytes(), 0o600)
                .unwrap();
            let file = root.open_bound_file(&path).unwrap().unwrap();
            files.push(super::super::Original {
                name: name.into(),
                sha256: verified_file_digest(&file).unwrap(),
            });
        }
        let originals = Originals {
            version: INSTAGRAM_ALBUM_MANIFEST_VERSION,
            chat_id: 100,
            message_id: 200,
            url: "https://www.instagram.com/stories/example_user/".into(),
            files,
            previews: Vec::new(),
            preview_diagnostics: Vec::new(),
        };
        save_preview_metadata(
            &root,
            &archive,
            vec![(
                2,
                serde_json::json!({"username":"example_user","story_caption":"Second Story caption"}),
            )],
        )
        .unwrap();
        root.create_dir(&archive.join(METADATA_DIR).join(metadata_name(1)), 0o700)
            .unwrap();
        let scratch = private_instagram_avatar_directory().unwrap();
        let scratch_root = RootedFs::new(scratch.path()).unwrap();
        let inputs =
            refresh_inputs(&root, &archive, &originals, &scratch_root, scratch.path()).unwrap();
        assert!(inputs.damaged_metadata);
        assert_eq!(inputs.author.as_deref(), Some("example_user"));
        assert_eq!(
            inputs.avatar_author, None,
            "an ambiguous batch cannot share the fallback author"
        );
        assert_eq!(
            inputs.files,
            [archive.join("001.jpg"), archive.join("002.jpg")]
        );
        assert_eq!(
            read_saved_preview_metadata(
                &scratch_root,
                &scratch.path().join(METADATA_DIR).join(metadata_name(2)),
            )
            .unwrap()
            .unwrap()["story_caption"],
            "Second Story caption"
        );
    }

    #[test]
    fn instagram_preview_refresh_reuses_metadata_and_rejects_changed_originals() {
        let source = private_instagram_avatar_directory().unwrap();
        let root = RootedFs::new(source.path()).unwrap();
        let archive = source.path().join("archive");
        root.create_dir(&archive, 0o700).unwrap();
        let name = "example_user_20251205-135809_TestMediaCode_001.jpg";
        let media = archive.join(name);
        let (_, identity) = root
            .create_new_bound_file(&media, b"original", 0o600)
            .unwrap();
        let file = root.open_bound_file(&media).unwrap().unwrap();
        let originals = Originals {
            version: INSTAGRAM_ALBUM_MANIFEST_VERSION,
            chat_id: 100,
            message_id: 200,
            url: "https://www.instagram.com/p/TestMediaCode/".into(),
            files: vec![super::super::Original {
                name: name.into(),
                sha256: verified_file_digest(&file).unwrap(),
            }],
            previews: Vec::new(),
            preview_diagnostics: Vec::new(),
        };
        save_preview_metadata(
            &root,
            &archive,
            vec![(
                1,
                serde_json::json!({"username":"example_user","description":"Original caption"}),
            )],
        )
        .unwrap();
        // An unrelated archive entry has no effect on verified media content.
        root.create_new_bound_file(&archive.join(".unrelated"), b"marker", 0o600)
            .unwrap();
        let scratch = private_instagram_avatar_directory().unwrap();
        let scratch_root = RootedFs::new(scratch.path()).unwrap();
        let inputs =
            refresh_inputs(&root, &archive, &originals, &scratch_root, scratch.path()).unwrap();
        assert_eq!(inputs.files.as_slice(), std::slice::from_ref(&media));
        assert_eq!(inputs.author.as_deref(), Some("example_user"));
        assert_eq!(inputs.avatar_author.as_deref(), Some("example_user"));
        assert!(!inputs.legacy);
        assert!(!inputs.damaged_metadata);
        let sidecar = scratch.path().join(METADATA_DIR).join(metadata_name(1));
        let copied: Value = serde_json::from_slice(&std::fs::read(sidecar).unwrap()).unwrap();
        assert_eq!(copied["description"], "Original caption");
        assert_eq!(std::fs::read(&media).unwrap(), b"original");
        assert_eq!(
            root.open_bound_file(&media).unwrap().unwrap().identity(),
            identity
        );

        let damaged = archive.join(METADATA_DIR).join(metadata_name(1));
        std::fs::write(&damaged, b"{").unwrap();
        let inputs =
            refresh_inputs(&root, &archive, &originals, &scratch_root, scratch.path()).unwrap();
        assert!(inputs.damaged_metadata);
        assert_eq!(inputs.author.as_deref(), Some("example_user"));

        std::fs::remove_file(&damaged).unwrap();
        root.create_dir(&damaged, 0o700).unwrap();
        let inputs =
            refresh_inputs(&root, &archive, &originals, &scratch_root, scratch.path()).unwrap();
        assert!(inputs.damaged_metadata);
        assert_eq!(inputs.author.as_deref(), Some("example_user"));

        std::fs::write(&media, b"modified").unwrap();
        let error =
            refresh_inputs(&root, &archive, &originals, &scratch_root, scratch.path()).unwrap_err();
        assert!(error.to_string().contains("original changed"));
    }
}
