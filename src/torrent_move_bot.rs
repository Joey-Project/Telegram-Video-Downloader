//! Private Telegram confirmation flow for moving a torrent's files.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};

use crate::BotContext;
use crate::telegram::{CallbackQuery, InlineKeyboardButton, InlineKeyboardMarkup, Message};
use crate::torrent_move::{RelocationOutcome, RelocationPlan};
use crate::torrent_runtime::TorrentService;

const SESSION_TTL: Duration = Duration::from_secs(5 * 60);
const MAX_SESSIONS: usize = 16;
const CALLBACK_PREFIX: &str = "tmove:";

#[derive(Clone)]
struct DestinationPrompt {
    hash: String,
    nonce: String,
}

struct PendingMove {
    nonce: String,
    plan: RelocationPlan,
}

#[derive(Default)]
struct Sessions {
    prompts: HashMap<(i64, i64), (Instant, DestinationPrompt)>,
    previews: HashMap<(i64, i64), (Instant, PendingMove)>,
    counter: u64,
}

impl Sessions {
    fn expire(&mut self) {
        self.prompts
            .retain(|_, (expires, _)| *expires > Instant::now());
        self.previews
            .retain(|_, (expires, _)| *expires > Instant::now());
    }

    fn nonce(&mut self) -> String {
        self.counter = self.counter.wrapping_add(1);
        format!("{:x}", self.counter)
    }

    fn reserve(&mut self) -> Result<()> {
        self.expire();
        ensure!(
            self.prompts.len() + self.previews.len() < MAX_SESSIONS,
            "Too many open torrent move prompts. Finish or cancel one first."
        );
        Ok(())
    }
}

#[derive(Default)]
pub(crate) struct TorrentMovePrompts(Mutex<Sessions>);

impl TorrentMovePrompts {
    fn lock(&self) -> Result<std::sync::MutexGuard<'_, Sessions>> {
        self.0
            .lock()
            .map_err(|_| anyhow::anyhow!("Torrent move prompts are temporarily unavailable."))
    }
}

pub(crate) async fn prompt(bot: &BotContext, owner: i64, hash: &str) -> Result<()> {
    let service = bot
        .torrent
        .as_ref()
        .context("Torrent moves are disabled.")?;
    ensure!(
        owner > 0 && bot.config.telegram.allowed_chat_ids.contains(&owner) && !hash.is_empty(),
        "Invalid torrent move target."
    );
    let snapshot = service.remote_snapshot(hash.to_owned()).await?;
    ensure!(
        snapshot.hash.eq_ignore_ascii_case(hash),
        "The torrent changed. Select it again."
    );
    let nonce = {
        let mut sessions = service.torrent_move_prompts.lock()?;
        sessions.reserve()?;
        sessions.nonce()
    };
    let prompt_id = bot
        .telegram
        .send_reply_prompt(
            owner,
            format!(
                "Reply with a destination folder for {} ({}). Use an absolute path or ~/path; spaces are allowed. This request expires in five minutes.",
                safe_text(&snapshot.name), short_hash(hash)
            ),
        )
        .await?;
    let mut sessions = service.torrent_move_prompts.lock()?;
    sessions.reserve()?;
    sessions.prompts.insert(
        (owner, prompt_id),
        (
            Instant::now() + SESSION_TTL,
            DestinationPrompt {
                hash: hash.to_owned(),
                nonce,
            },
        ),
    );
    Ok(())
}

pub(crate) async fn handle_message(bot: &BotContext, message: &Message) -> bool {
    let Some(text) = message.text.as_deref() else {
        return false;
    };
    let Some(reply) = message.reply_to_message.as_ref() else {
        return false;
    };
    let Some(owner) = private_owner(bot, message, message.from.as_ref().map(|user| user.id)) else {
        return false;
    };
    let Some(service) = bot.torrent.as_ref() else {
        return false;
    };
    let key = (owner, reply.message_id);
    let pending = {
        let Ok(mut sessions) = service.torrent_move_prompts.lock() else {
            return true;
        };
        sessions.expire();
        sessions.prompts.remove(&key)
    };
    let Some((_, pending)) = pending else {
        return false;
    };
    if text.trim() == "/cancel" {
        crate::send_or_log(&bot.telegram, owner, "Torrent move cancelled.".to_owned()).await;
        return true;
    }
    let result = preview_destination(bot, service, owner, key, pending.clone(), text).await;
    if let Err(error) = result {
        if let Ok(mut sessions) = service.torrent_move_prompts.lock() {
            sessions.expire();
            sessions
                .prompts
                .insert(key, (Instant::now() + SESSION_TTL, pending));
        }
        crate::send_or_log(&bot.telegram, owner, format!("{}\nReply to the original destination prompt with a corrected path, or cancel it by sending /cancel.", safe_text(&error.to_string()))).await;
    }
    true
}

async fn preview_destination(
    bot: &BotContext,
    service: &TorrentService,
    owner: i64,
    prompt_key: (i64, i64),
    prompt: DestinationPrompt,
    text: &str,
) -> Result<()> {
    let destination = expand_destination(text)?;
    let plan = service.preview_move(prompt.hash, destination).await?;
    let nonce = prompt.nonce;
    let short_hash = short_hash(plan.hash());
    let source = preview_path(plan.source())?;
    let destination = preview_path(plan.destination())?;
    let final_path = preview_path(plan.target_content())?;
    let text = format!(
        "Move {} ({})?\nCurrent payload path: {}\nqBittorrent destination directory: {}\nExpected final payload path: {}\nNo existing payload paths were detected at preview time. External changes can still create a conflict.",
        safe_text(plan.name()),
        short_hash,
        source,
        destination,
        final_path,
    );
    ensure!(
        text.encode_utf16().count() <= 4096,
        "The move paths are too long to display in one Telegram preview."
    );
    let keyboard = InlineKeyboardMarkup {
        inline_keyboard: vec![vec![
            button("Move files", &format!("{nonce}:confirm")),
            button("Cancel", &format!("{nonce}:cancel")),
        ]],
    };
    let id = bot
        .telegram
        .send_message_with_inline_keyboard(owner, text, keyboard)
        .await?;
    let mut sessions = service.torrent_move_prompts.lock()?;
    sessions.reserve()?;
    sessions.previews.insert(
        (owner, id),
        (Instant::now() + SESSION_TTL, PendingMove { nonce, plan }),
    );
    sessions.prompts.remove(&prompt_key);
    Ok(())
}

pub(crate) async fn handle_callback(bot: &BotContext, query: &CallbackQuery) -> bool {
    let Some(action) = query
        .data
        .as_deref()
        .and_then(|v| v.strip_prefix(CALLBACK_PREFIX))
    else {
        return false;
    };
    let result = if let Some(message) = &query.message
        && let Some(owner) = private_owner(bot, message, query.from.as_ref().map(|user| user.id))
    {
        apply_callback(bot, owner, message.message_id, action).await
    } else {
        Err(anyhow::anyhow!(
            "This torrent move confirmation is unavailable."
        ))
    };
    let answer = match result {
        Ok(answer) => answer.to_owned(),
        Err(error) => callback_text(&error.to_string()),
    };
    crate::answer_callback_or_log(&bot.telegram, query.id.clone(), answer).await;
    true
}

async fn apply_callback(
    bot: &BotContext,
    owner: i64,
    id: i64,
    action: &str,
) -> Result<&'static str> {
    let service = bot
        .torrent
        .as_ref()
        .context("Torrent moves are disabled.")?;
    let (nonce, choice) = action.split_once(':').context("Invalid move action.")?;
    ensure!(
        choice == "confirm" || choice == "cancel",
        "Invalid move action."
    );
    let key = (owner, id);
    let pending = {
        let mut sessions = service.torrent_move_prompts.lock()?;
        sessions.expire();
        let (_, entry) = sessions
            .previews
            .get(&key)
            .context("This move preview expired or was already used.")?;
        ensure!(entry.nonce == nonce, "This move confirmation is stale.");
        sessions
            .previews
            .remove(&key)
            .map(|(_, entry)| entry)
            .unwrap()
    };
    if choice == "cancel" {
        bot.telegram
            .edit_message_text_without_inline_keyboard(owner, id, "Torrent move cancelled.".into())
            .await?;
        return Ok("Torrent move cancelled.");
    }
    let telegram = bot.telegram.clone();
    let service = std::sync::Arc::clone(service);
    let plan = pending.plan;
    tokio::spawn(async move {
        if let Err(error) = telegram
            .edit_message_text_without_inline_keyboard(
                owner,
                id,
                "Move confirmed. Status will update here.".into(),
            )
            .await
        {
            tracing::warn!("Could not update torrent move progress: {error}");
        }
        let message = crate::torrent_types::TorrentMoveMessage {
            owner,
            message_id: id,
        };
        let result = service.execute_move(plan.clone(), message).await;
        let status = match result {
            Ok(RelocationOutcome::Applied(snapshot)) => verified_success(&plan, &snapshot),
            Ok(RelocationOutcome::Pending(snapshot)) => {
                let interim = format!(
                    "Move was accepted and completion is still unconfirmed. qBittorrent reports {}. Waiting for a verified location update.",
                    safe_text(&snapshot.save_path.to_string_lossy())
                );
                if let Err(error) = telegram
                    .edit_message_text_without_inline_keyboard(owner, id, interim)
                    .await
                {
                    tracing::warn!("Could not update pending torrent move status: {error}");
                }
                reconcile_status(&service, &plan, message).await
            }
            Ok(RelocationOutcome::OutcomeUnknown(detail)) => {
                let interim = format!(
                    "Move outcome is uncertain: {}. Waiting for qBittorrent readback before suggesting any retry.",
                    safe_text(&detail)
                );
                if let Err(error) = telegram
                    .edit_message_text_without_inline_keyboard(owner, id, interim)
                    .await
                {
                    tracing::warn!("Could not update uncertain torrent move status: {error}");
                }
                reconcile_status(&service, &plan, message).await
            }
            Err(error) => format!(
                "Move could not start: {}. Request a new destination prompt to try again.",
                safe_text(&error.to_string())
            ),
        };
        update_status(&telegram, owner, id, status).await;
    });
    Ok("Move confirmed. Processing the request.")
}

async fn reconcile_status(
    service: &TorrentService,
    plan: &RelocationPlan,
    message: crate::torrent_types::TorrentMoveMessage,
) -> String {
    match service.reconcile_move(plan.clone(), message).await {
        Some(snapshot) => verified_success(plan, &snapshot),
        None => {
            "Move outcome remains unconfirmed. Check qBittorrent's location before requesting another move.".to_owned()
        }
    }
}

pub(crate) fn verified_success(
    plan: &RelocationPlan,
    snapshot: &crate::torrent_types::TorrentRemoteSnapshot,
) -> String {
    let path = snapshot
        .content_path
        .as_deref()
        .unwrap_or(&snapshot.save_path);
    let activity = if plan.activity_preserved(snapshot) {
        String::new()
    } else {
        "\nThe torrent's active or paused state differs from the state you approved.".to_owned()
    };
    format!(
        "Torrent move verified at {}.\nqBittorrent state: {}.{}",
        safe_text(&path.to_string_lossy()),
        safe_text(&snapshot.state),
        activity
    )
}

async fn update_status(
    telegram: &crate::telegram::TelegramClient,
    owner: i64,
    message_id: i64,
    status: String,
) {
    if let Err(error) = telegram
        .edit_message_text_without_inline_keyboard(owner, message_id, status)
        .await
    {
        tracing::warn!("Could not update torrent move status: {error}");
    }
}

fn preview_path(path: &std::path::Path) -> Result<&str> {
    let path = path
        .to_str()
        .context("A local path cannot be displayed as text.")?;
    ensure!(
        !path
            .chars()
            .any(|c| c.is_control()
                || matches!(c, '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')),
        "A local path contains hidden formatting characters."
    );
    Ok(path)
}

fn expand_destination(input: &str) -> Result<PathBuf> {
    let input = input.trim();
    ensure!(
        !input.is_empty() && !input.chars().any(char::is_control),
        "Destination path is empty or contains control characters."
    );
    let expanded = if input == "~" || input.starts_with("~/") {
        let home = std::env::var_os("HOME").context("Home directory is unavailable.")?;
        let suffix = input.strip_prefix("~/").unwrap_or("");
        ensure!(!suffix.starts_with('/'), "Use one slash after ~/.");
        PathBuf::from(home).join(suffix)
    } else {
        PathBuf::from(input)
    };
    ensure!(
        expanded.is_absolute(),
        "Destination must be an absolute path or begin with ~/."
    );
    Ok(expanded)
}

fn safe_text(value: &str) -> String {
    value
        .chars()
        .map(|c| if c.is_control() { '�' } else { c })
        .collect()
}

fn short_hash(hash: &str) -> String {
    hash.chars().take(8).collect()
}

fn callback_text(value: &str) -> String {
    safe_text(value).chars().take(200).collect()
}

fn button(text: &str, action: &str) -> InlineKeyboardButton {
    InlineKeyboardButton {
        text: text.to_owned(),
        callback_data: format!("{CALLBACK_PREFIX}{action}"),
        web_app: None,
    }
}

fn private_owner(bot: &BotContext, message: &Message, sender: Option<i64>) -> Option<i64> {
    let owner = message.chat.id;
    (message.chat.is_private()
        && owner > 0
        && sender == Some(owner)
        && bot.config.telegram.allowed_chat_ids.contains(&owner))
    .then_some(owner)
}
