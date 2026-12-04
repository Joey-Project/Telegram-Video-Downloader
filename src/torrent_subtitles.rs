//! Owner-scoped torrent subtitle search and Telegram attachment confirmations.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use unicode_normalization::UnicodeNormalization;

use crate::BotContext;
use crate::cloud::{CloudInbox, CloudRequest, InboxStatus};
use crate::telegram::{CallbackQuery, InlineKeyboardButton, InlineKeyboardMarkup, Message};
use crate::torrent_runtime::TorrentService;
use crate::torrent_subtitle_files::{self as files, PreparedSubtitle};
use crate::torrent_subtitle_search as provider;
use crate::torrent_types::CompletedTorrentFile;

const SESSION_TTL: Duration = Duration::from_secs(15 * 60);
const MAX_SESSIONS: usize = 16;
const CALLBACK_PREFIX: &str = "tsub:";
const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct TargetKey {
    pub(crate) task_id: String,
    pub(crate) inventory_revision: u64,
    pub(crate) file_index: u32,
}

impl TargetKey {
    fn validate(&self) -> Result<()> {
        ensure!(
            !self.task_id.is_empty()
                && self.task_id.len() <= 128
                && self
                    .task_id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
                && (1..=MAX_SAFE_INTEGER).contains(&self.inventory_revision)
                && self.file_index < 5_000,
            "Invalid torrent subtitle target."
        );
        Ok(())
    }
}

pub(crate) struct SubtitleTarget {
    pub(crate) source: CompletedTorrentFile,
    pub(crate) declared_siblings: Vec<String>,
}

impl SubtitleTarget {
    fn name(&self) -> Result<&str> {
        self.source
            .relative_path
            .file_name()
            .and_then(|name| name.to_str())
            .context("The torrent video has no usable file name.")
    }

    fn save(
        self,
        subtitle: std::sync::Arc<PreparedSubtitle>,
        language: Option<&str>,
        stamp: &str,
    ) -> Result<String> {
        let name = subtitle.destination_name(&self.source.relative_path, language)?;
        let folded = fold_filename(&name);
        ensure!(
            !self
                .declared_siblings
                .iter()
                .any(|entry| fold_filename(entry) == folded),
            "That subtitle filename belongs to the torrent. Choose another language suffix."
        );
        subtitle.save_checked(&self.source, language, stamp)
    }
}

fn fold_filename(name: &str) -> String {
    name.nfd().flat_map(char::to_lowercase).collect()
}

#[derive(Clone)]
struct UploadTarget {
    key: TargetKey,
    stamp: String,
}

struct Draft {
    target: UploadTarget,
    video: std::path::PathBuf,
    subtitle: std::sync::Arc<PreparedSubtitle>,
    language: Option<String>,
    saving: bool,
}

type ChatMessage = (i64, i64);

#[derive(Default)]
struct Sessions {
    prompts: HashMap<ChatMessage, (Instant, UploadTarget)>,
    drafts: HashMap<ChatMessage, (Instant, Draft)>,
}

impl Sessions {
    fn expire(&mut self) {
        self.prompts
            .retain(|_, (expires, _)| *expires > Instant::now());
        self.drafts
            .retain(|_, (expires, _)| *expires > Instant::now());
    }

    fn reserve(&mut self) -> Result<()> {
        self.expire();
        ensure!(
            self.prompts.len() + self.drafts.len() < MAX_SESSIONS,
            "Too many open subtitle uploads. Finish or cancel one first."
        );
        Ok(())
    }
}

#[derive(Default)]
pub(crate) struct SubtitleUploads(Mutex<Sessions>);

impl SubtitleUploads {
    fn lock(&self) -> Result<std::sync::MutexGuard<'_, Sessions>> {
        self.0
            .lock()
            .map_err(|_| anyhow::anyhow!("Subtitle uploads are temporarily unavailable."))
    }
}

#[derive(Deserialize)]
#[serde(tag = "operation", deny_unknown_fields)]
enum Action {
    #[serde(rename = "subtitle_upload")]
    Upload {
        task_id: String,
        inventory_revision: u64,
        file_index: u32,
    },
    #[serde(rename = "subtitle_search")]
    Search {
        task_id: String,
        inventory_revision: u64,
        file_index: u32,
        language: String,
        query: Option<String>,
    },
    #[serde(rename = "subtitle_download")]
    Download {
        task_id: String,
        inventory_revision: u64,
        file_index: u32,
        search_seq: u64,
        file_id: u64,
    },
}

async fn upload_prompt(
    bot: &BotContext,
    service: &TorrentService,
    owner: i64,
    key: TargetKey,
) -> Result<Value> {
    let (target, stamp) = inspected_target(service, owner, key.clone()).await?;
    service.subtitle_uploads.lock()?.reserve()?;
    let prompt_id = bot
        .telegram
        .send_reply_prompt(
            owner,
            format!(
                "Reply to this message with an .srt or .ass file for {}.",
                target.name()?
            ),
        )
        .await?;
    let mut entries = service.subtitle_uploads.lock()?;
    entries.reserve()?;
    entries.prompts.insert(
        (owner, prompt_id),
        (Instant::now() + SESSION_TTL, UploadTarget { key, stamp }),
    );
    Ok(
        json!({"operation": "subtitle_upload", "subtitle_action": "upload", "status": "waiting_for_file"}),
    )
}

async fn inspected_target(
    service: &TorrentService,
    owner: i64,
    key: TargetKey,
) -> Result<(SubtitleTarget, String)> {
    key.validate()?;
    let target = service.subtitle_target(owner, key).await?;
    tokio::task::spawn_blocking(move || {
        let stamp = files::target_stamp(&target.source).map_err(|_| {
            anyhow::anyhow!("The completed video cannot be read at its current location.")
        })?;
        Ok((target, stamp))
    })
    .await
    .context("Subtitle file check stopped.")?
}

pub(crate) async fn cloud_action(
    bot: &BotContext,
    service: &TorrentService,
    owner: i64,
    request: &CloudRequest,
    payload: Value,
    inbox: &std::sync::Arc<CloudInbox>,
) -> Result<Value> {
    let action: Action =
        serde_json::from_value(payload).context("Invalid torrent subtitle action.")?;
    match action {
        Action::Upload {
            task_id,
            inventory_revision,
            file_index,
        } => {
            upload_prompt(
                bot,
                service,
                owner,
                TargetKey {
                    task_id,
                    inventory_revision,
                    file_index,
                },
            )
            .await
        }
        Action::Search {
            task_id,
            inventory_revision,
            file_index,
            language,
            query,
        } => {
            ensure!(
                valid_language(&language),
                "Choose a valid subtitle language."
            );
            let query = query
                .as_deref()
                .map(str::trim)
                .filter(|text| !text.is_empty());
            ensure!(
                query.is_none_or(|text| text.len() <= 256 && !text.chars().any(char::is_control)),
                "Subtitle search text is invalid."
            );
            ensure!(
                provider::configured(),
                "Subtitle search requires OPENSUBTITLES_API_KEY on the Mac."
            );
            let key = TargetKey {
                task_id,
                inventory_revision,
                file_index,
            };
            let (target, stamp) = inspected_target(service, owner, key.clone()).await?;
            let (movie_hash, stamp_after) = tokio::task::spawn_blocking(move || {
                Ok::<_, anyhow::Error>((
                    files::movie_hash(&target.source)?,
                    files::target_stamp(&target.source)?,
                ))
            })
            .await
            .context("Subtitle fingerprint worker stopped.")?
            .map_err(|_| anyhow::anyhow!("Could not fingerprint the completed video."))?;
            ensure!(
                stamp == stamp_after,
                "The video changed during search. Try again."
            );
            let candidates = provider::search(movie_hash.as_deref(), query, &language).await?;
            Ok(json!({
                "operation": "subtitle_search",
                "subtitle_action": "search",
                "task_id": key.task_id,
                "inventory_revision": key.inventory_revision,
                "file_index": key.file_index,
                "target_stamp": stamp,
                "candidates": candidates,
            }))
        }
        Action::Download {
            task_id,
            inventory_revision,
            file_index,
            search_seq,
            file_id,
        } => {
            ensure!(
                search_seq > 0
                    && search_seq < request.seq
                    && (1..=MAX_SAFE_INTEGER).contains(&file_id),
                "Subtitle search receipt is invalid."
            );
            let key = TargetKey {
                task_id,
                inventory_revision,
                file_index,
            };
            key.validate()?;
            let inbox = std::sync::Arc::clone(inbox);
            let receipt = tokio::task::spawn_blocking(move || inbox.record(search_seq))
                .await
                .context("Subtitle search receipt lookup stopped.")??
                .context("Subtitle search expired. Search again.")?;
            ensure!(
                receipt.request.seq == search_seq
                    && receipt.request.kind == "torrent_action"
                    && receipt.status == InboxStatus::Completed
                    && receipt.error.is_none()
                    && crate::cloud_action_request_id(&receipt.request).is_some()
                    && crate::torrent_action_actor(
                        receipt
                            .request
                            .payload
                            .as_object()
                            .context("Invalid subtitle search receipt.")?,
                        owner,
                    )
                    .is_some(),
                "Subtitle search receipt does not belong to this owner."
            );
            let result = receipt.result.context("Subtitle search result expired.")?;
            let (candidate, stamp) = matched_candidate(&result, &key, file_id)?;
            let language = candidate
                .get("language")
                .and_then(Value::as_str)
                .filter(|s| valid_language(s));
            let name = candidate
                .get("name")
                .and_then(Value::as_str)
                .context("Subtitle result has no file name.")?;
            let (_, current_stamp) = inspected_target(service, owner, key.clone()).await?;
            ensure!(
                current_stamp == stamp,
                "The video changed after search. Search again."
            );
            let bytes = provider::download(file_id).await?;
            let subtitle = PreparedSubtitle::parse(name, bytes)?;
            let target = service.subtitle_target(owner, key).await?;
            let filename = save_subtitle(
                target,
                std::sync::Arc::new(subtitle),
                language.map(ToOwned::to_owned),
                stamp.to_string(),
            )
            .await?;
            Ok(
                json!({"operation": "subtitle_download", "subtitle_action": "download", "filename": filename}),
            )
        }
    }
}

fn matched_candidate<'a>(
    result: &'a Value,
    key: &TargetKey,
    file_id: u64,
) -> Result<(&'a Value, &'a str)> {
    ensure!(
        result.get("operation").and_then(Value::as_str) == Some("subtitle_search")
            && result.get("task_id").and_then(Value::as_str) == Some(key.task_id.as_str())
            && result.get("inventory_revision").and_then(Value::as_u64)
                == Some(key.inventory_revision)
            && result.get("file_index").and_then(Value::as_u64) == Some(u64::from(key.file_index)),
        "The subtitle search belongs to a different video."
    );
    let stamp = result
        .get("target_stamp")
        .and_then(Value::as_str)
        .context("Subtitle search result has no video identity.")?;
    let candidate = result
        .get("candidates")
        .and_then(Value::as_array)
        .and_then(|items| {
            items
                .iter()
                .find(|item| item.get("file_id").and_then(Value::as_u64) == Some(file_id))
        })
        .context("That subtitle was not returned by the search.")?;
    Ok((candidate, stamp))
}

async fn save_subtitle(
    target: SubtitleTarget,
    subtitle: std::sync::Arc<PreparedSubtitle>,
    language: Option<String>,
    stamp: String,
) -> Result<String> {
    tokio::task::spawn_blocking(move || target.save(subtitle, language.as_deref(), &stamp))
        .await
        .context("Subtitle save worker stopped.")?
        .map_err(|error| anyhow::anyhow!("{error}"))
}

fn valid_language(value: &str) -> bool {
    let (base, region) = value
        .split_once('-')
        .map_or((value, None), |(base, region)| (base, Some(region)));
    (2..=3).contains(&base.len())
        && base.bytes().all(|byte| byte.is_ascii_lowercase())
        && region.is_none_or(|part| {
            part.len() == 2 && part.bytes().all(|byte| byte.is_ascii_lowercase())
        })
}

pub(crate) async fn handle_document(bot: &BotContext, message: &Message) -> bool {
    let Some(document) = message.document.as_ref() else {
        return false;
    };
    let Some(name) = document.file_name.as_deref().filter(|name| {
        std::path::Path::new(name)
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("srt") || ext.eq_ignore_ascii_case("ass"))
    }) else {
        return false;
    };
    let Some(owner) = private_owner(bot, message, message.from.as_ref().map(|user| user.id)) else {
        return true;
    };
    let result = receive_document(bot, message, owner, name, document).await;
    if let Err(error) = result {
        crate::send_or_log(&bot.telegram, owner, format!("{error}")).await;
    }
    true
}

async fn receive_document(
    bot: &BotContext,
    message: &Message,
    owner: i64,
    name: &str,
    document: &crate::telegram::Document,
) -> Result<()> {
    let service = bot
        .torrent
        .as_ref()
        .context("Torrent subtitles are disabled.")?;
    let prompt_id = message
        .reply_to_message
        .as_ref()
        .map(|reply| reply.message_id)
        .context("Choose a video in /torrents and reply to its subtitle upload prompt.")?;
    let target = {
        let mut entries = service.subtitle_uploads.lock()?;
        entries.expire();
        entries
            .prompts
            .get(&(owner, prompt_id))
            .map(|(_, target)| target.clone())
            .context("This subtitle upload prompt expired. Choose the video again in /torrents.")?
    };
    ensure!(
        document
            .file_size
            .is_none_or(|size| size > 0 && size <= files::MAX_SUBTITLE_BYTES as u64),
        "Subtitle file exceeds the upload size limit."
    );
    let (video, stamp) = inspected_target(service, owner, target.key.clone()).await?;
    ensure!(
        stamp == target.stamp,
        "The selected video changed. Choose the video again."
    );
    let bytes = bot
        .telegram
        .download_small_file(&document.file_id, files::MAX_SUBTITLE_BYTES)
        .await
        .map_err(|_| {
            anyhow::anyhow!("Could not download the subtitle attachment. Reply again to retry.")
        })?;
    let subtitle = PreparedSubtitle::parse(name, bytes)?;
    let language = subtitle.language.clone().filter(|language| {
        subtitle
            .destination_name(&video.source.relative_path, Some(language))
            .is_ok()
    });
    let draft = Draft {
        target,
        video: video.source.relative_path,
        subtitle: std::sync::Arc::new(subtitle),
        language,
        saving: false,
    };
    let (text, keyboard) = preview(&draft)?;
    let prompt_key = (owner, prompt_id);
    let prompt = service
        .subtitle_uploads
        .lock()?
        .prompts
        .remove(&prompt_key)
        .context("A reply to this prompt was already processed.")?;
    let preview_id = match bot
        .telegram
        .send_message_with_inline_keyboard(owner, text, keyboard)
        .await
    {
        Ok(id) => id,
        Err(_) => {
            let mut entries = service.subtitle_uploads.lock()?;
            if prompt.0 > Instant::now() && entries.reserve().is_ok() {
                entries.prompts.insert(prompt_key, prompt);
            }
            anyhow::bail!("Could not send the subtitle preview. Reply again to retry.");
        }
    };
    let mut entries = service.subtitle_uploads.lock()?;
    entries.reserve()?;
    entries
        .drafts
        .insert((owner, preview_id), (Instant::now() + SESSION_TTL, draft));
    Ok(())
}

fn private_owner(bot: &BotContext, message: &Message, sender: Option<i64>) -> Option<i64> {
    let owner = message.chat.id;
    (message.chat.is_private()
        && crate::social_media_job::owner_matches(&bot.config, owner, sender, message.message_id))
    .then_some(owner)
}

fn preview(draft: &Draft) -> Result<(String, InlineKeyboardMarkup)> {
    let filename = draft
        .subtitle
        .destination_name(&draft.video, draft.language.as_deref())?;
    let language = draft.language.as_deref().unwrap_or("No language suffix");
    let mut keyboard = vec![
        vec![
            button("简体", "lang:zh-cn"),
            button("繁體", "lang:zh-tw"),
            button("中文", "lang:zh"),
        ],
        vec![
            button("English", "lang:en"),
            button("日本語", "lang:ja"),
            button("한국어", "lang:ko"),
        ],
        vec![
            button("Español", "lang:es"),
            button("Français", "lang:fr"),
            button("Deutsch", "lang:de"),
        ],
        vec![
            button("Italiano", "lang:it"),
            button("Русский", "lang:ru"),
            button("Português", "lang:pt"),
        ],
        vec![button("No language suffix", "lang:_")],
    ];
    keyboard.push(vec![
        button(
            "Save subtitle",
            &format!("save:{}", draft.language.as_deref().unwrap_or("_")),
        ),
        button("Cancel", "cancel"),
    ]);
    Ok((
        format!(
            "Save as: {filename}\nLanguage: {language}\nChoose a language or confirm the filename."
        ),
        InlineKeyboardMarkup {
            inline_keyboard: keyboard,
        },
    ))
}

fn button(text: &str, action: &str) -> InlineKeyboardButton {
    InlineKeyboardButton {
        text: text.to_string(),
        callback_data: format!("{CALLBACK_PREFIX}{action}"),
        web_app: None,
    }
}

pub(crate) async fn handle_callback(bot: &BotContext, query: &CallbackQuery) -> bool {
    let Some(action) = query
        .data
        .as_deref()
        .and_then(|data| data.strip_prefix(CALLBACK_PREFIX))
    else {
        return false;
    };
    let result = if let Some(message) = &query.message
        && let Some(owner) = private_owner(bot, message, query.from.as_ref().map(|user| user.id))
    {
        apply_callback(bot, owner, message.message_id, action).await
    } else {
        Err(anyhow::anyhow!("This subtitle choice is unavailable."))
    };
    let answer = match result {
        Ok(()) => "OK".to_string(),
        Err(error) => error.to_string(),
    };
    crate::answer_callback_or_log(&bot.telegram, query.id.clone(), answer).await;
    true
}

async fn apply_callback(bot: &BotContext, owner: i64, id: i64, action: &str) -> Result<()> {
    let service = bot
        .torrent
        .as_ref()
        .context("Torrent subtitles are disabled.")?;
    let index = (owner, id);
    if let Some(language) = action.strip_prefix("lang:") {
        ensure!(
            language == "_" || valid_language(language),
            "Invalid subtitle language."
        );
        let (text, keyboard) = {
            let mut entries = service.subtitle_uploads.lock()?;
            entries.expire();
            let (_, draft) = entries
                .drafts
                .get_mut(&index)
                .context("This subtitle preview expired.")?;
            ensure!(!draft.saving, "This subtitle is being saved.");
            let selected = (language != "_").then_some(language);
            draft.subtitle.destination_name(&draft.video, selected)?;
            draft.language = selected.map(ToOwned::to_owned);
            preview(draft)?
        };
        return bot
            .telegram
            .edit_message_text_with_inline_keyboard(owner, id, text, keyboard)
            .await;
    }
    let save_language = action.strip_prefix("save:");
    ensure!(
        action == "cancel" || save_language.is_some(),
        "Invalid subtitle action."
    );
    let work = {
        let mut entries = service.subtitle_uploads.lock()?;
        entries.expire();
        let (_, draft) = entries
            .drafts
            .get_mut(&index)
            .context("This subtitle preview expired.")?;
        ensure!(!draft.saving, "This subtitle is being saved.");
        if let Some(language) = save_language {
            ensure!(
                language == draft.language.as_deref().unwrap_or("_"),
                "The language changed. Check the new filename."
            );
            draft.saving = true;
            Some((
                draft.target.clone(),
                std::sync::Arc::clone(&draft.subtitle),
                draft.language.clone(),
            ))
        } else {
            entries.drafts.remove(&index);
            None
        }
    };
    let status = match work {
        None => "Subtitle upload cancelled.".to_string(),
        Some((upload, subtitle, language)) => {
            let saved = async {
                let (target, stamp) = inspected_target(service, owner, upload.key).await?;
                ensure!(
                    stamp == upload.stamp,
                    "The video changed. Start a new subtitle upload."
                );
                save_subtitle(target, subtitle, language, stamp).await
            }
            .await;
            let mut entries = service.subtitle_uploads.lock()?;
            match saved {
                Ok(filename) => {
                    entries.drafts.remove(&index);
                    format!("Saved subtitle: {filename}")
                }
                Err(error) => {
                    if let Some((_, draft)) = entries.drafts.get_mut(&index) {
                        draft.saving = false;
                    }
                    return Err(error);
                }
            }
        }
    };
    bot.telegram
        .edit_message_text_without_inline_keyboard(owner, id, status)
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subtitle_search_receipt_binds_the_exact_video_revision_and_candidate() {
        let mut target = TargetKey {
            task_id: "torrent-1".to_owned(),
            inventory_revision: 2,
            file_index: 3,
        };
        let result = json!({
            "operation": "subtitle_search",
            "task_id": "torrent-1",
            "inventory_revision": 2,
            "file_index": 3,
            "target_stamp": "opaque",
            "candidates": [{"file_id": 41, "language": "zh-tw"}],
        });
        assert_eq!(matched_candidate(&result, &target, 41).unwrap().1, "opaque");
        assert!(matched_candidate(&result, &target, 42).is_err());
        target.inventory_revision += 1;
        assert!(matched_candidate(&result, &target, 41).is_err());
    }
}
