//! Publish original social media before sending it back to the Telegram message.

use crate::config::AppConfig;
use crate::downloader::{JobProgressSender, JobReport, send_progress};
use crate::queue::TaskRecord;
use crate::safe_fs::{BoundFile, EntryIdentity, RootedFs};
use crate::social_media::{
    is_instagram_post, is_instagram_share_url, is_instagram_story, max_files_for_url,
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::Write;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tracing::Instrument;
use url::Url;

mod preview_retry;
pub(crate) use preview_retry::{refresh_instagram_preview, send_preview_diagnostics};

pub(crate) const STAGING_DIR: &str = ".telegram-video-downloader-social-staging";
const ARCHIVE_DIR: &str = ".telegram-video-downloader-social";
const MANIFEST: &str = ".telegram-video-downloader-social-originals.json";
const SINGLE_REPLY_MANIFEST_VERSION: u32 = 1;
const INSTAGRAM_ALBUM_MANIFEST_VERSION: u32 = 2;
const PREVIEW_DIR: &str = ".instagram-previews";
const STORY_CHECKPOINT: &str = ".instagram-story-recovery.json";
const STORY_CHECKPOINT_VERSION: u32 = 1;
const MAX_INSTAGRAM_METADATA: usize = 256 * 1024;
const MAX_MANIFEST: usize = 64 * 1024;
const MAX_HELPER_RESPONSE: usize = 1024;
const MAX_INSTAGRAM_AVATAR_BYTES: usize = 5 * 1024 * 1024;
const MAX_INSTAGRAM_AVATAR_URL_BYTES: usize = 4096;
const MAX_ALBUM_FILES: usize = 10;
const MAX_ALBUM_RECEIPT: usize = 512;
const REPLY_TIMEOUT: Duration = Duration::from_secs(31 * 60);
const REPLY_HELPER: &str = include_str!("../scripts/social_media_reply.py");
const INSTAGRAM_AVATAR_TIMEOUT: Duration = Duration::from_secs(15);
// Queue this process's senders before spawning the helper. Its file lock covers other processes.
static REPLY_HELPER_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[derive(Debug, Deserialize, Serialize)]
struct Originals {
    version: u32,
    chat_id: i64,
    message_id: i64,
    url: String,
    files: Vec<Original>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    previews: Vec<Preview>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    preview_diagnostics: Vec<String>,
}

#[derive(Debug, Deserialize, Serialize)]
struct Preview {
    #[serde(flatten)]
    file: Original,
    // None identifies the post cover. Individual cards follow their numbered original.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    item: Option<usize>,
}

#[derive(Debug, Deserialize, Serialize)]
struct Original {
    name: String,
    sha256: String,
}

#[derive(Debug, Deserialize, Serialize)]
struct StoryCheckpoint {
    version: u32,
    task_id: String,
    chat_id: i64,
    message_id: i64,
    url: String,
    source_generation: u64,
    staging_inode: u64,
    preview_inode: u64,
    source_staging_name: String,
    files: Vec<Original>,
}

struct InstagramPreviewPlan {
    prefixes: Vec<String>,
    author: Option<String>,
    avatar_author: Option<String>,
    owner_avatar_url: Option<String>,
}

#[derive(Serialize)]
struct ReplyRequest<'a> {
    bot_token: &'a str,
    credentials_path: &'a Path,
    chat_id: i64,
    reply_to_message_id: i64,
    #[serde(flatten)]
    file: ReplyFile<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    image_document: Option<bool>,
}

#[derive(Serialize)]
struct AlbumReplyRequest<'a> {
    bot_token: &'a str,
    credentials_path: &'a Path,
    chat_id: i64,
    reply_to_message_id: i64,
    files: Vec<ReplyFile<'a>>,
}

#[derive(Clone, Copy, Serialize)]
struct ReplyFile<'a> {
    random_id: i64,
    file_path: &'a Path,
    file_name: &'a str,
    expected_sha256: &'a str,
}

#[derive(Deserialize, Serialize)]
struct AlbumReceipt {
    members: Vec<(usize, i64)>,
}

#[derive(Deserialize)]
struct ReplyResponse {
    ok: bool,
    error: Option<String>,
    phase: Option<serde_json::Value>,
    diagnostic: Option<serde_json::Value>,
    file_index: Option<usize>,
}

pub(crate) fn owner_matches(
    config: &AppConfig,
    chat_id: i64,
    submitter_user_id: Option<i64>,
    message_id: i64,
) -> bool {
    !config.telegram.allow_all_chats
        && chat_id > 0
        && config.telegram.allowed_chat_ids.as_slice() == [chat_id]
        && submitter_user_id == Some(chat_id)
        && (1..=i64::from(i32::MAX)).contains(&message_id)
}

pub(crate) fn bot_id(config: &AppConfig) -> Option<i64> {
    let (prefix, secret) = config.telegram.token.split_once(':')?;
    if secret.is_empty() || !prefix.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    prefix.parse::<i64>().ok().filter(|id| *id > 0)
}

pub(crate) async fn run(
    config: &AppConfig,
    task: &TaskRecord,
    url: &str,
    progress: Option<&JobProgressSender>,
    download_permit: Option<tokio::sync::OwnedSemaphorePermit>,
) -> Result<JobReport> {
    ensure!(
        owner_matches(
            config,
            task.chat_id,
            task.submitter_user_id,
            task.message_id
        ),
        "Social media replies require the configured private owner and the original Telegram message"
    );
    ensure!(
        bot_id(config).is_some_and(|id| task.social_bot_id == Some(id)),
        "Use the Telegram Bot that received the original message to resume this download"
    );
    let root = social_storage_root(config, true)?;
    let archive = archive_path(config, task)?;
    let originals = if root.entry_identity_if_parent_exists(&archive)?.is_some() {
        load_originals(&root, &archive, task, url)?
    } else {
        send_progress(progress, "Downloading original media on the Mac".into());
        download_and_publish(
            config,
            &root,
            &archive,
            task,
            url,
            crate::social_media::resolve_instagram_share_url,
            crate::social_media::download,
        )
        .instrument(tracing::info_span!(
            "social_download",
            task_id = %task.id,
            generation = task.generation
        ))
        .await?
    };
    drop(download_permit);

    // Preserve the original delivery mode across retries, including v1 archives
    // whose standalone sends may have reached Telegram without a local receipt.
    if originals.version == INSTAGRAM_ALBUM_MANIFEST_VERSION {
        return deliver_instagram_album(config, task, &root, &archive, &originals, progress).await;
    }

    let mut paths = Vec::with_capacity(originals.files.len());
    let mut sent = 0;
    let mut oversized = 0;
    let mut awaiting_confirmation = 0;
    let mut first_delivery_failure = None;
    for (index, original) in originals.files.iter().enumerate() {
        let path = archive.join(&original.name);
        let receipt = attachment_receipt_path(&archive, index);
        let random_id = reply_random_id(task, index, original);
        let sent_receipt = format!("sent:{random_id}");
        let oversized_receipt = format!("too-large:{random_id}");

        let saved_receipt = read_reply_receipt(&root, &receipt, 32)?;
        if let Some(saved_receipt) = saved_receipt {
            if saved_receipt == sent_receipt.as_bytes() {
                sent += 1;
            } else if saved_receipt == oversized_receipt.as_bytes() {
                oversized += 1;
            } else {
                bail!("Saved Telegram reply receipt does not match the original media");
            }
        } else {
            let canonical_path = verified_reply_path(&root, &path)?;
            send_progress(
                progress,
                format!(
                    "Replying with original file {} of {}",
                    index + 1,
                    originals.files.len()
                ),
            );
            let result = send_verified_file_reply(
                config,
                task.chat_id,
                task.message_id,
                random_id,
                &canonical_path,
                &original.name,
                &original.sha256,
            )
            .await;
            if let Err(error) = &result
                && let Some(rejection) = error.downcast_ref::<ReplyRejection>()
            {
                tracing::warn!(
                    task_id = %task.id,
                    generation = task.generation,
                    attachment_ordinal = index + 1,
                    component = "Telegram MTProto",
                    category = rejection.category_label(),
                    phase = rejection.phase_label(),
                    diagnostic = rejection.diagnostic_label(),
                    rpc_code = ?rejection.rpc_code(),
                    "Telegram social attachment send failed"
                );
            }
            let proof = match result {
                Ok(()) => {
                    sent += 1;
                    sent_receipt
                }
                Err(error)
                    if error.downcast_ref::<ReplyRejection>()
                        == Some(&ReplyRejection::TooLarge) =>
                {
                    oversized += 1;
                    oversized_receipt
                }
                Err(error)
                    if error
                        .downcast_ref::<ReplyRejection>()
                        .is_some_and(ReplyRejection::is_delivery_unknown) =>
                {
                    if first_delivery_failure.is_none() {
                        first_delivery_failure = error
                            .downcast_ref::<ReplyRejection>()
                            .and_then(ReplyRejection::failure_info)
                            .cloned();
                    }
                    awaiting_confirmation += 1;
                    paths.push(path);
                    continue;
                }
                Err(error) => return Err(retryable_reply_error(error, &archive)),
            };
            persist_reply_receipt(&root, &archive, &receipt, task.generation, index, &proof)?;
        }
        paths.push(path);
    }
    if awaiting_confirmation > 0 {
        bail!(unconfirmed_delivery_message(
            awaiting_confirmation,
            first_delivery_failure.as_ref(),
            &archive
        ));
    }
    Ok(original_reply_report(&archive, paths, sent, oversized))
}

fn original_reply_report(
    archive: &Path,
    paths: Vec<PathBuf>,
    sent: usize,
    oversized: usize,
) -> JobReport {
    JobReport {
        saved_location: archive.display().to_string(),
        details: if oversized > 0 {
            format!(
                "{sent} uploaded to Telegram. {oversized} over the upload limit and saved locally."
            )
        } else if sent == 1 {
            "Replied with one original file.".into()
        } else {
            format!("Replied with {sent} original files.")
        },
        primary_media_paths: paths,
        existing_bilibili_evidence: None,
    }
}

fn attachment_receipt_path(archive: &Path, index: usize) -> PathBuf {
    archive.join(format!(
        ".telegram-video-downloader-social-delivery-{}",
        index + 1
    ))
}

fn album_receipt_path(archive: &Path, index: usize) -> PathBuf {
    archive.join(format!(
        ".telegram-video-downloader-social-album-{}",
        index + 1
    ))
}

fn read_reply_receipt(root: &RootedFs, path: &Path, limit: usize) -> Result<Option<Vec<u8>>> {
    root.open_bound_file(path)?
        .map(|file| {
            file.validate_private_single_link(0o600)?;
            file.read_limited(limit)
        })
        .transpose()
}

fn verified_reply_path(root: &RootedFs, path: &Path) -> Result<PathBuf> {
    let file = root
        .open_bound_file(path)?
        .context("Saved original is missing")?;
    file.validate_private_single_link(0o600)?;
    ensure!(file.byte_len()? > 0, "Saved original is empty");
    Ok(root
        .root_path()
        .join(path.strip_prefix(root.logical_root_path())?))
}

fn confirmed_album_members(
    root: &RootedFs,
    archive: &Path,
    random_ids: &[i64],
) -> Result<BTreeSet<usize>> {
    let mut confirmed = BTreeSet::new();
    for index in 0..random_ids.len() {
        let Some(album) = load_album_receipt(root, &album_receipt_path(archive, index))? else {
            continue;
        };
        let members = &album.members;
        ensure!(
            (1..=MAX_ALBUM_FILES).contains(&members.len())
                && members[0].0 == index
                && members.windows(2).all(|pair| pair[0].0 < pair[1].0)
                && members.iter().all(|(member, random_id)| {
                    random_ids.get(*member) == Some(random_id) && confirmed.insert(*member)
                }),
            "Saved Telegram album receipt does not match the original media"
        );
    }
    Ok(confirmed)
}

fn load_album_receipt(root: &RootedFs, receipt: &Path) -> Result<Option<AlbumReceipt>> {
    let invalid = "Saved Telegram album receipt is invalid";
    if let Some(data) = read_reply_receipt(root, receipt, MAX_ALBUM_RECEIPT)? {
        return Ok(Some(serde_json::from_slice(&data).context(invalid)?));
    }

    let pending = receipt.with_extension("pending");
    let Some(file) = root.open_bound_file(&pending)? else {
        return Ok(None);
    };
    file.validate_private_single_link(0o600)?;
    let data = file.read_limited(MAX_ALBUM_RECEIPT)?;
    match serde_json::from_slice(&data) {
        // A complete proof remains usable if the publication rename was interrupted.
        Ok(album) => Ok(Some(album)),
        Err(error) if error.is_eof() => {
            // A crash during the write leaves an incomplete draft. Discard only
            // that inode so the group can retry with the original send IDs.
            let entry = root.bind_entry(&pending, false)?;
            root.remove_bound_file_if_identity(&entry, file.identity())?;
            Ok(None)
        }
        Err(error) => Err(error).context(invalid),
    }
}

struct InstagramAttachment<'a> {
    file: &'a Original,
    path: PathBuf,
    receipt: PathBuf,
    random_id: i64,
    is_preview: bool,
}

fn instagram_attachment_order<'a>(
    task: &TaskRecord,
    archive: &Path,
    originals: &'a Originals,
) -> Vec<InstagramAttachment<'a>> {
    let preview_dir = archive.join(PREVIEW_DIR);
    let preview_attachment = |(index, preview): (usize, &'a Preview)| InstagramAttachment {
        file: &preview.file,
        path: preview_dir.join(&preview.file.name),
        receipt: attachment_receipt_path(&preview_dir, index),
        random_id: reply_random_id(
            task,
            max_files_for_url(&originals.url) + index,
            &preview.file,
        ),
        is_preview: true,
    };
    let mut attachments = Vec::with_capacity(originals.files.len() + originals.previews.len());
    let mut previews = originals.previews.iter().enumerate().peekable();
    if previews
        .peek()
        .is_some_and(|(_, preview)| preview.item.is_none())
    {
        attachments.push(preview_attachment(
            previews.next().expect("cover preview exists"),
        ));
    }
    for (index, file) in originals.files.iter().enumerate() {
        attachments.push(InstagramAttachment {
            file,
            path: archive.join(&file.name),
            receipt: attachment_receipt_path(archive, index),
            random_id: reply_random_id(task, index, file),
            is_preview: false,
        });
        if previews
            .peek()
            .is_some_and(|(_, preview)| preview.item == Some(index + 1))
        {
            attachments.push(preview_attachment(
                previews.next().expect("item preview exists"),
            ));
        }
    }
    attachments
}

async fn deliver_instagram_album(
    config: &AppConfig,
    task: &TaskRecord,
    root: &RootedFs,
    archive: &Path,
    originals: &Originals,
    progress: Option<&JobProgressSender>,
) -> Result<JobReport> {
    let attachments = instagram_attachment_order(task, archive, originals);
    let random_ids = attachments
        .iter()
        .map(|file| file.random_id)
        .collect::<Vec<_>>();
    let confirmed = confirmed_album_members(root, archive, &random_ids)?;
    let mut oversized = 0;
    let mut oversized_previews = 0;
    let mut unconfirmed_album_groups = 0;
    let mut unconfirmed_album_files = 0;
    let mut unconfirmed_album_info = None;
    let mut pending = VecDeque::new();
    for (index, attachment) in attachments.iter().enumerate() {
        let random_id = attachment.random_id;
        let saved = read_reply_receipt(root, &attachment.receipt, 32)?;
        let confirmed_in_album = confirmed.contains(&index);
        match saved.as_deref() {
            Some(bytes)
                if !confirmed_in_album && bytes == format!("too-large:{random_id}").as_bytes() =>
            {
                if attachment.is_preview {
                    oversized_previews += 1;
                } else {
                    oversized += 1;
                }
            }
            Some(_) => bail!("Saved Telegram reply receipt does not match the archived attachment"),
            None if !confirmed_in_album => pending.push_back(index),
            None => {}
        }
    }

    while !pending.is_empty() {
        let indices = pending
            .iter()
            .copied()
            .take(MAX_ALBUM_FILES)
            .collect::<Vec<_>>();
        let canonical_paths = indices
            .iter()
            .map(|&index| verified_reply_path(root, &attachments[index].path))
            .collect::<Result<Vec<_>>>()?;
        let files = indices
            .iter()
            .zip(&canonical_paths)
            .map(|(&index, path)| {
                let original = attachments[index].file;
                ReplyFile {
                    random_id: random_ids[index],
                    file_path: path,
                    file_name: &original.name,
                    expected_sha256: &original.sha256,
                }
            })
            .collect::<Vec<_>>();
        let first = indices[0];
        send_progress(
            progress,
            format!(
                "Replying with {} attachment(s) starting at {} of {}",
                indices.len(),
                first + 1,
                attachments.len()
            ),
        );
        let result = if let [file] = files.as_slice() {
            send_single_reply(config, task.chat_id, task.message_id, *file, Some(true)).await
        } else {
            send_album_reply(config, task, files).await
        };
        match result {
            Ok(()) => {
                // One receipt covers all attachments acknowledged by this RPC.
                let proof = serde_json::to_string(&AlbumReceipt {
                    members: indices
                        .iter()
                        .map(|&index| (index, random_ids[index]))
                        .collect(),
                })?;
                let receipt = album_receipt_path(archive, first);
                publish_reply_receipt(root, &receipt.with_extension("pending"), &receipt, &proof)?;
                pending.drain(..indices.len());
            }
            Err(error) => {
                let rejection = error.downcast_ref::<ReplyRejection>();
                let too_large = match rejection {
                    Some(ReplyRejection::TooLarge) if indices.len() == 1 => Some(0),
                    Some(ReplyRejection::AlbumFileTooLarge(index)) => Some(*index),
                    _ => None,
                };
                if let Some(position) = too_large.filter(|&index| index < indices.len()) {
                    let index = pending
                        .remove(position)
                        .expect("index is inside the current batch");
                    persist_reply_receipt(
                        root,
                        archive,
                        &attachments[index].receipt,
                        task.generation,
                        index,
                        &format!("too-large:{}", random_ids[index]),
                    )?;
                    if attachments[index].is_preview {
                        oversized_previews += 1;
                    } else {
                        oversized += 1;
                    }
                    continue;
                }
                if let Some(rejection) = rejection {
                    tracing::warn!(
                        task_id = %task.id,
                        generation = task.generation,
                        first_attachment = first + 1,
                        attachment_count = indices.len(),
                        component = "Telegram MTProto",
                        category = rejection.category_label(),
                        phase = rejection.phase_label(),
                        diagnostic = rejection.diagnostic_label(),
                        rpc_code = ?rejection.rpc_code(),
                        "Telegram Instagram attachment group failed"
                    );
                    if rejection.is_final_send_random_id_duplicate() {
                        // A duplicate random ID can mean Telegram accepted this group before
                        // the response was lost. Keep it unconfirmed, but let independent groups
                        // finish. Rescans preserve group membership: every full batch has
                        // MAX_ALBUM_FILES members, and successful later batches are skipped via
                        // their whole-group receipts, so only the final batch can be partial.
                        unconfirmed_album_groups += 1;
                        unconfirmed_album_files += indices.len();
                        unconfirmed_album_info = rejection.failure_info().cloned();
                        pending.drain(..indices.len());
                        continue;
                    }
                    if rejection.is_delivery_unknown() {
                        bail!(unconfirmed_delivery_message(
                            indices.len(),
                            rejection.failure_info(),
                            archive
                        ));
                    }
                }
                return Err(retryable_reply_error(error, archive));
            }
        }
    }
    if unconfirmed_album_groups > 0 {
        bail!(unconfirmed_instagram_delivery_message(
            unconfirmed_album_groups,
            unconfirmed_album_files,
            unconfirmed_album_info.as_ref(),
            archive,
        ));
    }
    let paths = originals
        .files
        .iter()
        .map(|file| archive.join(&file.name))
        .collect();
    let mut report =
        original_reply_report(archive, paths, originals.files.len() - oversized, oversized);
    let previews_sent = originals.previews.len() - oversized_previews;
    if previews_sent > 0 {
        report.details.push_str(&format!(
            " Included {previews_sent} Instagram preview card(s)."
        ));
    }
    if oversized_previews > 0 {
        report
            .details
            .push_str(" An Instagram preview exceeded the upload limit and was saved locally.");
    } else if originals.previews.is_empty() {
        report
            .details
            .push_str(" Instagram preview unavailable for this download.");
    }
    Ok(report)
}

fn retry_notice(archive: &Path) -> String {
    format!(
        "Originals saved in {}. Retry this task from /queue to finish sending them.",
        archive.display()
    )
}

fn retryable_reply_error(error: anyhow::Error, archive: &Path) -> anyhow::Error {
    anyhow!("{error:#}. {}", retry_notice(archive))
}

fn persist_reply_receipt(
    root: &RootedFs,
    archive: &Path,
    receipt: &Path,
    generation: u64,
    index: usize,
    delivery: &str,
) -> Result<()> {
    let pending = archive.join(format!(
        ".telegram-video-downloader-social-receipt-{generation}-{index}-pending"
    ));
    publish_reply_receipt(root, &pending, receipt, delivery)
}

fn publish_reply_receipt(
    root: &RootedFs,
    pending: &Path,
    receipt: &Path,
    delivery: &str,
) -> Result<()> {
    let (source, identity) = root.create_new_bound_file(pending, delivery.as_bytes(), 0o600)?;
    let target = root.bind_entry(receipt, false)?;
    root.rename_via_bound_parents_noreplace_if_identity(&source, &target, identity)
}

fn archive_path(config: &AppConfig, task: &TaskRecord) -> Result<PathBuf> {
    ensure!(
        !task.id.is_empty()
            && task
                .id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-'),
        "Social task ID is invalid"
    );
    let archive_root = config
        .downloads
        .social_archive_dir
        .as_deref()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| config.downloads.video_dir.join(ARCHIVE_DIR));
    Ok(archive_root.join(&task.id))
}

/// Uses the configured social archive as its own media boundary. The bound root is its parent,
/// so the configured archive entry itself is opened without following a replacement symlink.
fn social_storage_root(config: &AppConfig, create_archive_root: bool) -> Result<RootedFs> {
    let Some(archive_root) = config.downloads.social_archive_dir.as_deref() else {
        return RootedFs::new(config.video_storage_root());
    };

    let parent = archive_root
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .context("Configured social archive must have a parent directory")?;
    let name = archive_root
        .file_name()
        .context("Configured social archive must name a child directory")?;
    ensure!(
        parent.join(name).as_path() == archive_root,
        "Configured social archive must be a direct child of its parent directory"
    );

    let root = RootedFs::new(parent)
        .with_context(|| format!("Failed to bind social archive parent {}", parent.display()))?;
    if create_archive_root {
        let _ = root.create_dir(archive_root, 0o700)?;
    }
    private_directory_identity(&root, archive_root)
        .context("Configured social archive must be a real owner-private directory")?;
    Ok(root)
}

fn social_staging_root(config: &AppConfig, root: &RootedFs) -> PathBuf {
    config
        .downloads
        .social_archive_dir
        .as_deref()
        .map(|archive_root| archive_root.join(".staging"))
        .unwrap_or_else(|| root.logical_root_path().join(STAGING_DIR))
}

/// Returns the root used by the main completion verifier when hashing social outputs.
pub(crate) fn published_media_root(config: &AppConfig) -> &Path {
    config
        .downloads
        .social_archive_dir
        .as_deref()
        .unwrap_or(&config.downloads.video_dir)
}

async fn download_and_publish(
    config: &AppConfig,
    root: &RootedFs,
    archive: &Path,
    task: &TaskRecord,
    request_url: &str,
    resolve_share: impl AsyncFn(&str) -> Result<String>,
    download: impl AsyncFn(&AppConfig, &str, &Path) -> Result<Vec<PathBuf>>,
) -> Result<Originals> {
    let resolved_url = if is_instagram_share_url(request_url) {
        Some(resolve_share(request_url).await?)
    } else {
        None
    };
    let url = resolved_url.as_deref().unwrap_or(request_url);
    let staging_root = social_staging_root(config, root);
    root.create_dir(&staging_root, 0o700)?;
    private_directory_identity(root, &staging_root)?;
    if is_instagram_story(url)
        && let Some(originals) = recover_ready_story(config, root, archive, task, url).await?
    {
        return Ok(originals);
    }
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let mut staging = staging_root.join(format!("{}-{}-{now}", task.id, task.generation));
    let staging_identity = root
        .create_dir(&staging, 0o700)?
        .context("Social download staging directory already exists")?;
    let files = download(config, url, &staging).await?;
    ensure!(private_directory_identity(root, &staging)? == staging_identity);
    let worker_root = root.clone();
    let worker_staging = staging.clone();
    let maximum_files = max_files_for_url(url);
    let version = if is_instagram_post(url) || is_instagram_story(url) {
        INSTAGRAM_ALBUM_MANIFEST_VERSION
    } else {
        SINGLE_REPLY_MANIFEST_VERSION
    };
    let mut originals = Originals {
        version,
        chat_id: task.chat_id,
        message_id: task.message_id,
        url: url.to_owned(),
        files: Vec::new(),
        previews: Vec::new(),
        preview_diagnostics: Vec::new(),
    };
    // Hashes bind the file bytes to the retry and to the subsequent MTProto upload.
    let mut originals = tokio::task::spawn_blocking(move || {
        ensure!(
            (1..=maximum_files).contains(&files.len()),
            "Invalid number of social media files"
        );
        let root = &worker_root;
        let mut names = BTreeSet::new();
        for path in files {
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .filter(|name| valid_name(name))
                .context("Social download returned an invalid file name")?;
            ensure!(
                path.parent() == Some(worker_staging.as_path()) && names.insert(name.to_owned()),
                "Social download returned an unexpected file path"
            );
            originals.files.push(verified_original(root, &path, name)?);
        }
        Ok::<_, anyhow::Error>(originals)
    })
    .await
    .context("Social media hashing worker failed")??;
    let story_plan = if is_instagram_story(url) {
        Some(instagram_preview_plan(root, &staging, &originals)?)
    } else {
        None
    };
    let mut checkpoint = None;
    if let Some(plan) = story_plan.as_ref() {
        let source_names = originals
            .files
            .iter()
            .map(|original| original.name.clone())
            .collect::<Vec<_>>();
        for (index, (original, prefix)) in
            originals.files.iter_mut().zip(&plan.prefixes).enumerate()
        {
            rename_instagram_attachment(root, &staging, original, prefix, index + 1, false)?;
        }
        for (source_name, original) in source_names.iter().zip(&originals.files) {
            rename_instagram_sidecar(root, &staging, source_name, &original.name)?;
        }
        let preview_path = staging.join(PREVIEW_DIR);
        let preview_identity = root
            .create_dir(&preview_path, 0o700)?
            .context("Instagram preview directory already exists")?;
        root.validate_private_bound_directory(
            &root.bind_entry(&preview_path, false)?,
            preview_identity,
            0o700,
        )?;
        let story_checkpoint = StoryCheckpoint {
            version: STORY_CHECKPOINT_VERSION,
            task_id: task.id.clone(),
            chat_id: task.chat_id,
            message_id: task.message_id,
            url: url.to_owned(),
            source_generation: task.generation,
            staging_inode: staging_identity.inode(),
            preview_inode: preview_identity.inode(),
            source_staging_name: staging
                .file_name()
                .and_then(|name| name.to_str())
                .context("Social staging directory name is invalid")?
                .to_owned(),
            files: originals
                .files
                .iter()
                .map(|file| Original {
                    name: file.name.clone(),
                    sha256: file.sha256.clone(),
                })
                .collect(),
        };
        let body = serde_json::to_vec(&story_checkpoint)?;
        ensure!(
            body.len() <= MAX_MANIFEST,
            "Instagram Story checkpoint exceeds its size limit"
        );
        root.create_new_bound_file(&staging.join(STORY_CHECKPOINT), &body, 0o600)?;
        let ready = ready_story_path(config, root, task);
        let source = root.bind_entry(&staging, false)?;
        let target = root.bind_entry(&ready, false)?;
        root.rename_via_bound_parents_noreplace_if_identity(&source, &target, staging_identity)?;
        staging = ready;
        checkpoint = Some(story_checkpoint);
    }

    if originals.version == INSTAGRAM_ALBUM_MANIFEST_VERSION {
        let (mut previews, prefixes, diagnostics) = if let Some(plan) = story_plan {
            prepare_instagram_previews_with_plan(config, root, &staging, &originals, plan).await?
        } else {
            prepare_instagram_previews(config, root, &staging, &originals).await?
        };
        if checkpoint.is_none() {
            for (index, (original, prefix)) in originals.files.iter_mut().zip(&prefixes).enumerate()
            {
                rename_instagram_attachment(root, &staging, original, prefix, index + 1, false)?;
            }
        }
        for preview in &mut previews {
            let ordinal = preview.item.unwrap_or(0);
            rename_instagram_attachment(
                root,
                &staging.join(PREVIEW_DIR),
                &mut preview.file,
                &prefixes[ordinal.saturating_sub(1)],
                ordinal,
                true,
            )?;
        }
        originals.previews = previews;
        originals.preview_diagnostics = diagnostics;
    } else if crate::social_media::instagram_video_post_shortcode(url).is_some() {
        prepare_instagram_video_attachments(root, &staging, &mut originals)?;
    }
    // Keep the task's source link in the manifest so retry can load this archive
    // without resolving the share again, even if the redirect has expired.
    originals.url = request_url.to_owned();
    let body = serde_json::to_vec(&originals)?;
    ensure!(
        body.len() <= MAX_MANIFEST,
        "Social media manifest exceeds its size limit"
    );
    let source = root.bind_entry(&staging, false)?;
    root.validate_private_bound_directory(&source, staging_identity, 0o700)?;
    root.create_new_bound_file(&staging.join(MANIFEST), &body, 0o600)?;
    let parent = archive
        .parent()
        .context("Social archive parent is missing")?;
    root.create_dir(parent, 0o700)?;
    private_directory_identity(root, parent)?;
    let target = root.bind_entry(archive, false)?;
    root.rename_via_bound_parents_noreplace_if_identity(&source, &target, staging_identity)?;
    if checkpoint.is_some() {
        remove_story_checkpoint(root, archive, staging_identity)?;
    }
    Ok(originals)
}

fn ready_story_path(config: &AppConfig, root: &RootedFs, task: &TaskRecord) -> PathBuf {
    social_staging_root(config, root).join(format!("ready-{}", task.id))
}

async fn recover_ready_story(
    config: &AppConfig,
    root: &RootedFs,
    archive: &Path,
    task: &TaskRecord,
    url: &str,
) -> Result<Option<Originals>> {
    let ready = ready_story_path(config, root, task);
    let Some(staging_identity) = root.entry_identity_if_parent_exists(&ready)? else {
        return Ok(None);
    };
    let ready_entry = root.bind_entry(&ready, false)?;
    root.validate_private_bound_directory(&ready_entry, staging_identity, 0o700)?;
    let checkpoint_path = ready.join(STORY_CHECKPOINT);
    let checkpoint_file = root
        .open_bound_file(&checkpoint_path)?
        .context("Instagram Story recovery checkpoint is missing")?;
    checkpoint_file.validate_private_single_link(0o600)?;
    let checkpoint: StoryCheckpoint =
        serde_json::from_slice(&checkpoint_file.read_limited(MAX_MANIFEST)?)
            .context("Instagram Story recovery checkpoint is invalid")?;
    ensure!(
        checkpoint.version == STORY_CHECKPOINT_VERSION
            && checkpoint.task_id == task.id
            && checkpoint.chat_id == task.chat_id
            && checkpoint.message_id == task.message_id
            && checkpoint.url == url
            && checkpoint.source_generation <= task.generation
            && checkpoint.staging_inode == staging_identity.inode(),
        "Instagram Story recovery checkpoint belongs to another staging directory or request"
    );
    ensure!(
        valid_name(&checkpoint.source_staging_name)
            && checkpoint
                .source_staging_name
                .starts_with(&format!("{}-{}-", task.id, checkpoint.source_generation)),
        "Instagram Story recovery checkpoint has an invalid source staging identity"
    );
    ensure!(
        (1..=max_files_for_url(url)).contains(&checkpoint.files.len()),
        "Instagram Story recovery checkpoint contains an invalid file count"
    );
    let worker_root = root.clone();
    let worker_ready = ready.clone();
    let files = checkpoint.files;
    // A cancelled task can leave the blocking hash worker running. Only the
    // live task may remove staging files or publish the archive.
    let files = tokio::task::spawn_blocking(move || {
        let mut names = BTreeSet::new();
        for expected in &files {
            ensure!(
                valid_name(&expected.name)
                    && names.insert(&expected.name)
                    && valid_sha256(&expected.sha256),
                "Instagram Story recovery checkpoint contains invalid file records"
            );
            let file = worker_root
                .open_bound_file(&worker_ready.join(&expected.name))?
                .context("Instagram Story original is missing")?;
            ensure!(
                verified_file_digest(&file)? == expected.sha256,
                "Instagram Story original changed since its recovery checkpoint"
            );
        }
        Ok::<_, anyhow::Error>(files)
    })
    .await
    .context("Instagram Story recovery worker failed")??;
    root.validate_private_bound_directory(&ready_entry, staging_identity, 0o700)?;
    let mut originals = Originals {
        version: INSTAGRAM_ALBUM_MANIFEST_VERSION,
        chat_id: task.chat_id,
        message_id: task.message_id,
        url: url.to_owned(),
        files,
        previews: Vec::new(),
        preview_diagnostics: vec!["render_interrupted".into()],
    };

    let sidecars = preview_retry::read_preview_sidecars(root, &ready, &originals)?;
    if preview_retry::save_preview_metadata(root, &ready, sidecars.display).is_err() {
        tracing::warn!("Instagram preview metadata could not be retained during recovery");
        originals
            .preview_diagnostics
            .push("metadata_save_failed".into());
    }
    for (entry, identity) in sidecars.raw {
        root.remove_bound_file_if_identity(&entry, identity)?;
    }
    let preview_path = ready.join(PREVIEW_DIR);
    let preview_entry = root.bind_entry(&preview_path, false)?;
    if let Some(current) = root.bound_entry_identity(&preview_entry)? {
        ensure!(
            current.is_dir() && current.inode() == checkpoint.preview_inode,
            "Instagram Story preview directory identity changed during recovery"
        );
        root.validate_private_bound_directory(&preview_entry, current, 0o700)?;
        root.remove_bound_tree_if_identity(&preview_entry, current)?;
    }
    write_originals_manifest(root, &ready, &originals, true)?;

    let parent = archive
        .parent()
        .context("Social archive parent is missing")?;
    root.create_dir(parent, 0o700)?;
    private_directory_identity(root, parent)?;
    let target = root.bind_entry(archive, false)?;
    root.rename_via_bound_parents_noreplace_if_identity(&ready_entry, &target, staging_identity)?;
    remove_story_checkpoint(root, archive, staging_identity)?;
    Ok(Some(originals))
}

fn remove_story_checkpoint(
    root: &RootedFs,
    directory: &Path,
    expected: EntryIdentity,
) -> Result<()> {
    let checkpoint_path = directory.join(STORY_CHECKPOINT);
    let Some(file) = root.open_bound_file(&checkpoint_path)? else {
        return Ok(());
    };
    file.validate_private_single_link(0o600)?;
    let checkpoint: StoryCheckpoint = serde_json::from_slice(&file.read_limited(MAX_MANIFEST)?)
        .context("Instagram Story recovery checkpoint is invalid")?;
    ensure!(
        checkpoint.staging_inode == expected.inode(),
        "Instagram Story checkpoint no longer matches its archive directory"
    );
    let entry = root.bind_entry(&checkpoint_path, false)?;
    root.remove_bound_file_if_identity(&entry, file.identity())
}

fn write_originals_manifest(
    root: &RootedFs,
    directory: &Path,
    originals: &Originals,
    replace_existing: bool,
) -> Result<()> {
    let body = serde_json::to_vec(originals)?;
    ensure!(
        body.len() <= MAX_MANIFEST,
        "Social media manifest exceeds its size limit"
    );
    let path = directory.join(MANIFEST);
    let Some(existing) = root.open_bound_file(&path)? else {
        root.create_new_bound_file(&path, &body, 0o600)?;
        return Ok(());
    };
    ensure!(
        replace_existing,
        "Social media manifest already exists in staging"
    );
    existing.validate_private_single_link(0o600)?;
    let entry = root.bind_entry(&path, false)?;
    let temp = directory.join(format!(
        ".{MANIFEST}.next-{}",
        SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
    ));
    root.replace_bound_file_atomically_if_identity(
        &entry,
        existing.identity(),
        &temp,
        &body,
        0o600,
    )?;
    Ok(())
}

fn valid_sha256(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn verified_original(root: &RootedFs, path: &Path, name: &str) -> Result<Original> {
    let file = root
        .open_bound_file(path)?
        .context("Downloaded media is missing")?;
    let policy = file.access_policy()?;
    ensure!(
        policy.owner == unsafe { libc::geteuid() } && policy.link_count == 1,
        "Downloaded media is not exclusively owned by the bot user"
    );
    file.duplicate_std_file()?
        .set_permissions(std::fs::Permissions::from_mode(0o600))?;
    let sha256 = verified_file_digest(&file)?;
    file.sync_all()?;
    Ok(Original {
        name: name.to_owned(),
        sha256,
    })
}

fn verified_file_digest(file: &BoundFile) -> Result<String> {
    file.validate_private_single_link(0o600)?;
    let stamp = file.content_stamp()?;
    ensure!(stamp.0 > 0, "Downloaded media is empty");
    let sha256 = hex_digest(&file.sha256()?);
    ensure!(
        stamp == file.content_stamp()?,
        "Downloaded media changed while hashing"
    );
    Ok(sha256)
}

async fn prepare_instagram_previews(
    config: &AppConfig,
    root: &RootedFs,
    staging: &Path,
    originals: &Originals,
) -> Result<(Vec<Preview>, Vec<String>, Vec<String>)> {
    let plan = instagram_preview_plan(root, staging, originals)?;
    prepare_instagram_previews_with_plan(config, root, staging, originals, plan).await
}

fn instagram_preview_plan(
    root: &RootedFs,
    staging: &Path,
    originals: &Originals,
) -> Result<InstagramPreviewPlan> {
    let story = is_instagram_story(&originals.url);
    let mut metadata = Vec::with_capacity(originals.files.len());
    for original in &originals.files {
        let path = staging.join(format!("{}.json", original.name));
        let Some(file) = root.open_bound_file(&path)? else {
            metadata.push(InstagramNamingMetadata::default());
            continue;
        };
        let policy = file.access_policy()?;
        ensure!(
            policy.owner == unsafe { libc::geteuid() } && policy.link_count == 1,
            "Instagram metadata sidecar is not exclusively owned by the bot user"
        );
        let item = file
            .read_limited(MAX_INSTAGRAM_METADATA)
            .ok()
            .and_then(|bytes| preview_retry::read_instagram_sidecar(&bytes, story))
            .map(|value| InstagramNamingMetadata::from_sidecar(&value, story))
            .unwrap_or_default();
        metadata.push(item);
    }
    let author = metadata
        .iter()
        .find_map(|item| item.username.as_deref())
        .or_else(|| instagram_story_owner(&originals.url));
    let avatar_author = if story
        && !story_avatar_author_allowed(
            metadata.iter().map(|item| item.username.as_deref()),
            author,
        ) {
        None
    } else {
        author
    };
    let owner_avatar_url =
        instagram_owner_avatar_url(&metadata, avatar_author).map(ToOwned::to_owned);
    let prefixes = instagram_attachment_prefixes(originals, &metadata, author, story)?;
    Ok(InstagramPreviewPlan {
        prefixes,
        author: author.map(ToOwned::to_owned),
        avatar_author: avatar_author.map(ToOwned::to_owned),
        owner_avatar_url,
    })
}

async fn prepare_instagram_previews_with_plan(
    config: &AppConfig,
    root: &RootedFs,
    staging: &Path,
    originals: &Originals,
    plan: InstagramPreviewPlan,
) -> Result<(Vec<Preview>, Vec<String>, Vec<String>)> {
    let story = is_instagram_story(&originals.url);
    let files = originals
        .files
        .iter()
        .map(|file| staging.join(&file.name))
        .collect::<Vec<_>>();
    let sidecars = preview_retry::read_preview_sidecars(root, staging, originals)?;
    let InstagramPreviewPlan {
        prefixes,
        author,
        avatar_author,
        owner_avatar_url,
    } = plan;
    if sidecars.raw.is_empty() && !story {
        return Ok((Vec::new(), prefixes, vec!["metadata_unavailable".into()]));
    }

    let mut diagnostics = Vec::new();
    if preview_retry::save_preview_metadata(root, staging, sidecars.display).is_err() {
        tracing::warn!("Instagram preview metadata could not be retained for refresh");
        diagnostics.push("metadata_save_failed".into());
    }
    let avatar = if let Some(avatar_author) = avatar_author.as_deref() {
        match instagram_preview_avatar(config, avatar_author, owner_avatar_url.as_deref()).await {
            Ok(avatar) => Some(avatar),
            Err(issue) => {
                diagnostics.push(issue.into());
                None
            }
        }
    } else {
        None
    };
    let output = staging.join(PREVIEW_DIR);
    let output_identity = match root.entry_identity_if_parent_exists(&output)? {
        Some(identity) => {
            root.validate_private_bound_directory(
                &root.bind_entry(&output, false)?,
                identity,
                0o700,
            )?;
            identity
        }
        None => root
            .create_dir(&output, 0o700)?
            .context("Instagram preview directory was not created")?,
    };
    let result = crate::social_media::render_instagram_preview(
        config,
        staging,
        &output,
        &files,
        crate::social_media::InstagramPreviewOptions {
            avatar: avatar.as_ref().map(|(_, path)| path.as_path()),
            story,
            story_username: author.as_deref(),
            ..Default::default()
        },
    )
    .await;
    // Raw gallery-dl sidecars can contain temporary CDN URLs. The separate
    // refresh inputs retain only the fields displayed on the card.
    for (entry, identity) in sidecars.raw {
        root.remove_bound_file_if_identity(&entry, identity)?;
    }
    diagnostics.extend(result.diagnostics.into_iter().map(str::to_owned));
    let result = if result.success {
        let worker_root = root.clone();
        let worker_output = output.clone();
        let original_count = originals.files.len();
        tokio::task::spawn_blocking(move || {
            collect_instagram_previews(&worker_root, &worker_output, original_count, story)
        })
        .await
        .context("Instagram preview verification worker failed")?
    } else {
        Err(anyhow!("Instagram preview rendering failed"))
    };
    match result {
        Ok(previews) => Ok((previews, prefixes, diagnostics)),
        Err(_) => {
            tracing::warn!(
                "Instagram preview could not be generated; original files will still be delivered"
            );
            let output_entry = root.bind_entry(&output, false)?;
            root.remove_bound_tree_if_identity(&output_entry, output_identity)?;
            if !diagnostics.iter().any(|issue| issue == "render_failed") {
                diagnostics.push("render_failed".into());
            }
            Ok((Vec::new(), prefixes, diagnostics))
        }
    }
}

#[derive(Default)]
struct InstagramNamingMetadata {
    username: Option<String>,
    time: Option<String>,
    media_id: Option<String>,
    owner_avatar_url: Option<String>,
}

impl InstagramNamingMetadata {
    fn from_sidecar(value: &serde_json::Value, story: bool) -> Self {
        let time_keys: &[&str] = if story {
            &["date"]
        } else {
            &["post_date", "date"]
        };
        let username = instagram_sidecar_username(value).map(str::to_owned);
        let story_avatar_username = if story {
            value
                .pointer("/user/username")
                .and_then(serde_json::Value::as_str)
                .filter(|username| valid_instagram_username(username))
        } else {
            None
        };
        let owner_avatar_url = if story {
            let normalized_avatar = value
                .get("username")
                .and_then(serde_json::Value::as_str)
                .filter(|username| valid_instagram_username(username))
                .and_then(|_| value.get("owner_avatar_url"))
                .and_then(serde_json::Value::as_str)
                .filter(|url| url.len() <= MAX_INSTAGRAM_AVATAR_URL_BYTES)
                .filter(|url| trusted_instagram_avatar_url(url).is_some());
            let nested_avatar = story_avatar_username
                .filter(|avatar_owner| username.as_deref() == Some(*avatar_owner))
                .and_then(|_| value.pointer("/user/profile_pic_url"))
                .and_then(serde_json::Value::as_str)
                .filter(|url| url.len() <= MAX_INSTAGRAM_AVATAR_URL_BYTES)
                .filter(|url| trusted_instagram_avatar_url(url).is_some());
            normalized_avatar.or(nested_avatar).map(str::to_owned)
        } else {
            value
                .get("owner_avatar_url")
                .and_then(serde_json::Value::as_str)
                .filter(|url| url.len() <= MAX_INSTAGRAM_AVATAR_URL_BYTES)
                .map(str::to_owned)
        };
        Self {
            username,
            time: time_keys
                .iter()
                .find_map(|&field| value.get(field)?.as_str().and_then(instagram_filename_time)),
            media_id: if story {
                value.get("media_id").and_then(|id| {
                    id.as_str()
                        .filter(|id| valid_instagram_story_id(id))
                        .map(str::to_owned)
                        .or_else(|| id.as_u64().map(|id| id.to_string()))
                })
            } else {
                None
            },
            owner_avatar_url,
        }
    }
}

fn instagram_owner_avatar_url<'a>(
    metadata: &'a [InstagramNamingMetadata],
    author: Option<&str>,
) -> Option<&'a str> {
    let author = author?;
    metadata
        .iter()
        .filter(|item| item.username.as_deref() == Some(author))
        .filter_map(|item| item.owner_avatar_url.as_deref())
        .find(|url| trusted_instagram_avatar_url(url).is_some())
}

fn story_avatar_author_allowed<'a>(
    mut row_authors: impl ExactSizeIterator<Item = Option<&'a str>>,
    selected_author: Option<&str>,
) -> bool {
    match row_authors.len() {
        0 => false,
        1 => selected_author.is_some(),
        _ => selected_author.is_some_and(|author| row_authors.all(|row| row == Some(author))),
    }
}

fn instagram_sidecar_username(value: &serde_json::Value) -> Option<&str> {
    [value.get("username"), value.pointer("/user/username")]
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
        .find(|username| valid_instagram_username(username))
}

fn valid_instagram_username(username: &str) -> bool {
    !username.is_empty()
        && username.len() <= 30
        && !username.starts_with('.')
        && username
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_'))
}

fn valid_instagram_story_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 24 && id.bytes().all(|byte| byte.is_ascii_digit())
}

fn instagram_story_owner(url: &str) -> Option<&str> {
    let (owner, remainder) = url
        .strip_prefix("https://www.instagram.com/stories/")?
        .split_once('/')?;
    (valid_instagram_username(owner) && (owner != "highlights" || remainder.is_empty()))
        .then_some(owner)
}

fn instagram_story_id(url: &str) -> Option<&str> {
    let id = if let Some(path) = url.strip_prefix("https://www.instagram.com/stories/") {
        let (owner, remainder) = path.split_once('/')?;
        if owner == "highlights" {
            return None;
        }
        remainder.strip_suffix('/')?
    } else {
        url.split_once("?story_media_id=")?.1
    };
    valid_instagram_story_id(id).then_some(id)
}

fn instagram_attachment_prefixes(
    originals: &Originals,
    metadata: &[InstagramNamingMetadata],
    author: Option<&str>,
    story: bool,
) -> Result<Vec<String>> {
    let username = author.unwrap_or("instagram");
    if story {
        return Ok(originals
            .files
            .iter()
            .zip(metadata)
            .map(|(file, item)| {
                let owner = item.username.as_deref().unwrap_or(username);
                let mut prefix = owner.to_owned();
                if let Some(time) = &item.time {
                    prefix.push('_');
                    prefix.push_str(time);
                }
                prefix.push_str("_story");
                let filename_id = Path::new(&file.name)
                    .file_stem()
                    .and_then(|name| name.to_str())
                    .and_then(|stem| stem.split_once('-').map(|(_, id)| id))
                    .filter(|id| valid_instagram_story_id(id));
                if let Some(id) = item
                    .media_id
                    .as_deref()
                    .or(filename_id)
                    .or_else(|| instagram_story_id(&originals.url))
                {
                    prefix.push('_');
                    prefix.push_str(id);
                }
                prefix
            })
            .collect());
    }

    let shortcode = originals
        .url
        .strip_prefix("https://www.instagram.com/p/")
        .and_then(|path| path.strip_suffix('/'))
        .filter(|code| is_instagram_post(&originals.url) && !code.is_empty())
        .or_else(|| crate::social_media::instagram_video_post_shortcode(&originals.url))
        .context("Invalid canonical Instagram post URL")?;
    let prefix = match metadata.iter().find_map(|item| item.time.as_deref()) {
        Some(time) => format!("{username}_{time}_{shortcode}"),
        None => format!("{username}_{shortcode}"),
    };
    Ok(vec![prefix; originals.files.len()])
}

fn prepare_instagram_video_attachments(
    root: &RootedFs,
    staging: &Path,
    originals: &mut Originals,
) -> Result<()> {
    let sidecars = preview_retry::read_preview_sidecars(root, staging, originals)?;
    let metadata = sidecars
        .display
        .iter()
        .map(|(_, value)| InstagramNamingMetadata::from_sidecar(value, false))
        .collect::<Vec<_>>();
    let author = metadata.iter().find_map(|item| item.username.as_deref());
    let prefixes = instagram_attachment_prefixes(originals, &metadata, author, false)?;

    for (index, (original, prefix)) in originals.files.iter_mut().zip(prefixes).enumerate() {
        rename_instagram_attachment(root, staging, original, &prefix, index + 1, false)?;
    }
    for (entry, identity) in sidecars.raw {
        root.remove_bound_file_if_identity(&entry, identity)?;
    }
    Ok(())
}

fn instagram_filename_time(text: &str) -> Option<String> {
    let bytes = text.as_bytes().get(..19)?;
    if bytes.iter().enumerate().any(|(index, byte)| match index {
        4 | 7 => *byte != b'-',
        10 => !matches!(byte, b'T' | b' '),
        13 | 16 => *byte != b':',
        _ => !byte.is_ascii_digit(),
    }) {
        return None;
    }
    Some(format!(
        "{}{}{}-{}{}{}",
        &text[..4],
        &text[5..7],
        &text[8..10],
        &text[11..13],
        &text[14..16],
        &text[17..19]
    ))
}

fn rename_instagram_attachment(
    root: &RootedFs,
    directory: &Path,
    file: &mut Original,
    prefix: &str,
    ordinal: usize,
    preview: bool,
) -> Result<()> {
    let extension = Path::new(&file.name)
        .extension()
        .and_then(|ext| ext.to_str())
        .context("Instagram attachment filename is missing its extension")?;
    let variant = if preview { "-preview" } else { "" };
    let name = format!("{prefix}_{ordinal:03}{variant}.{extension}");
    ensure!(
        valid_name(&name),
        "Invalid generated Instagram attachment filename"
    );
    let source = root.bind_entry(&directory.join(&file.name), false)?;
    let identity = root
        .bound_entry_identity(&source)?
        .context("Instagram attachment is missing")?;
    let target = root.bind_entry(&directory.join(&name), false)?;
    root.rename_via_bound_parents_noreplace_if_identity(&source, &target, identity)?;
    file.name = name;
    Ok(())
}

fn rename_instagram_sidecar(
    root: &RootedFs,
    directory: &Path,
    source_name: &str,
    destination_name: &str,
) -> Result<()> {
    let source_path = directory.join(format!("{source_name}.json"));
    let destination_path = directory.join(format!("{destination_name}.json"));
    let Some(file) = root.open_bound_file(&source_path)? else {
        return Ok(());
    };
    let policy = file.access_policy()?;
    ensure!(
        policy.owner == unsafe { libc::geteuid() } && policy.link_count == 1,
        "Instagram metadata sidecar is not exclusively owned by the bot user"
    );
    let source = root.bind_entry(&source_path, false)?;
    let destination = root.bind_entry(&destination_path, false)?;
    root.rename_via_bound_parents_noreplace_if_identity(&source, &destination, file.identity())
}

fn trusted_instagram_avatar_url(raw: &str) -> Option<Url> {
    if raw.len() > MAX_INSTAGRAM_AVATAR_URL_BYTES || raw.chars().any(char::is_control) {
        return None;
    }
    let url = Url::parse(raw).ok()?;
    let host = url.host_str()?;
    (url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && url.fragment().is_none()
        && url.port().is_none()
        && (host.ends_with(".cdninstagram.com") || host.ends_with(".fbcdn.net")))
    .then_some(url)
}

async fn instagram_preview_avatar(
    config: &AppConfig,
    username: &str,
    owner_avatar_url: Option<&str>,
) -> std::result::Result<(tempfile::TempDir, PathBuf), &'static str> {
    if let Some(url) = owner_avatar_url.and_then(trusted_instagram_avatar_url)
        && let Some(avatar) = download_instagram_avatar_from_cdn(url).await
        && instagram_avatar_can_decode(config, &avatar.1).await
    {
        return Ok(avatar);
    }
    if !valid_instagram_username(username) {
        return Err("avatar_identity_unavailable");
    }
    let url = crate::social_media::canonicalize_url(&format!(
        "https://www.instagram.com/{username}/avatar/"
    ))
    .ok_or("avatar_identity_unavailable")?;
    let directory = private_instagram_avatar_directory().map_err(|_| "avatar_lookup_failed")?;
    let result = tokio::time::timeout(INSTAGRAM_AVATAR_TIMEOUT, async {
        let files = crate::social_media::download(config, &url, directory.path())
            .await
            .ok()?;
        let [file] = <[PathBuf; 1]>::try_from(files).ok()?;
        Some(file)
    })
    .await;
    match result {
        Ok(Some(file)) => Ok((directory, file)),
        Ok(None) | Err(_) => {
            tracing::warn!("Instagram preview avatar lookup did not finish successfully");
            if result.is_err() {
                Err("avatar_lookup_timeout")
            } else {
                Err("avatar_lookup_failed")
            }
        }
    }
}

async fn instagram_avatar_can_decode(config: &AppConfig, path: &Path) -> bool {
    let configured = &config.tools.ffmpeg;
    let ffmpeg = if configured.components().count() > 1 {
        config.resolve_project_path(configured)
    } else {
        configured.clone()
    };
    let mut command = tokio::process::Command::new(ffmpeg);
    command
        .args([
            "-hide_banner",
            "-nostdin",
            "-loglevel",
            "error",
            "-xerror",
            "-max_alloc",
            "33554432",
            "-protocol_whitelist",
            "file",
            "-threads",
            "1",
            "-f",
            "image2",
            "-pattern_type",
            "none",
            "-i",
        ])
        .arg(path)
        .args([
            "-frames:v",
            "1",
            "-abort_on",
            "empty_output",
            "-an",
            "-sn",
            "-dn",
            "-f",
            "null",
            "-",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    matches!(
        tokio::time::timeout(Duration::from_secs(3), command.status()).await,
        Ok(Ok(status)) if status.success()
    )
}

async fn download_instagram_avatar_from_cdn(url: Url) -> Option<(tempfile::TempDir, PathBuf)> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(3))
        .timeout(Duration::from_secs(6))
        .build()
        .ok()?;
    let mut response = client.get(url).send().await.ok()?;
    if response.status() != reqwest::StatusCode::OK
        || response
            .content_length()
            .is_some_and(|size| size > MAX_INSTAGRAM_AVATAR_BYTES as u64)
    {
        return None;
    }
    let mut bytes = Vec::with_capacity(
        response
            .content_length()
            .unwrap_or_default()
            .min(MAX_INSTAGRAM_AVATAR_BYTES as u64) as usize,
    );
    while let Some(chunk) = response.chunk().await.ok()? {
        if chunk.len() > MAX_INSTAGRAM_AVATAR_BYTES.saturating_sub(bytes.len()) {
            return None;
        }
        bytes.extend_from_slice(&chunk);
    }
    install_private_instagram_avatar(&bytes)
}

fn install_private_instagram_avatar(bytes: &[u8]) -> Option<(tempfile::TempDir, PathBuf)> {
    let extension = instagram_avatar_extension(bytes)?;
    if bytes.is_empty() || bytes.len() > MAX_INSTAGRAM_AVATAR_BYTES {
        return None;
    }
    let directory = private_instagram_avatar_directory().ok()?;
    let path = directory.path().join(format!("avatar.{extension}"));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .ok()?;
    file.write_all(bytes).ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file()
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.nlink() != 1
        || metadata.mode() & 0o7777 != 0o600
        || metadata.len() != bytes.len() as u64
    {
        return None;
    }
    Some((directory, path))
}

fn instagram_avatar_extension(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some("png");
    }
    if bytes.starts_with(b"\xff\xd8\xff") {
        return Some("jpg");
    }
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("webp");
    }
    None
}

fn private_instagram_avatar_directory() -> std::io::Result<tempfile::TempDir> {
    // The offline renderer only opens avatar files in owner-private directories.
    tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()
}

fn preview_file_extension(name: &str) -> bool {
    Path::new(name)
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|extension| matches!(extension, "heic" | "heif" | "jpg" | "jpeg"))
}

fn collect_instagram_previews(
    root: &RootedFs,
    directory: &Path,
    original_count: usize,
    story: bool,
) -> Result<Vec<Preview>> {
    let mut cards = BTreeMap::new();
    for entry in std::fs::read_dir(directory)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name
            .to_str()
            .context("Invalid Instagram preview filename")?;
        ensure!(
            preview_file_extension(name),
            "Invalid Instagram preview format"
        );
        let stem = Path::new(name)
            .file_stem()
            .and_then(|stem| stem.to_str())
            .context("Invalid Instagram preview filename")?;
        let item = if stem == "post" {
            None
        } else {
            let ordinal = stem
                .strip_prefix("item-")
                .filter(|number| {
                    number.len() == 3 && number.bytes().all(|byte| byte.is_ascii_digit())
                })
                .context("Invalid Instagram preview item number")?;
            let index = ordinal.parse::<usize>()?;
            ensure!(
                (1..=original_count).contains(&index),
                "Invalid Instagram preview item number"
            );
            Some(index)
        };
        ensure!(
            !cards.contains_key(&item),
            "Duplicate Instagram preview output"
        );
        cards.insert(
            item,
            Preview {
                file: verified_original(root, &entry.path(), name)?,
                item,
            },
        );
    }
    if story {
        ensure!(
            !cards.is_empty() && !cards.contains_key(&None),
            "Instagram Story previews are missing or invalid"
        );
    } else {
        ensure!(
            cards.contains_key(&None),
            "Instagram post preview is missing"
        );
    }
    Ok(cards.into_values().collect())
}

fn private_directory_identity(root: &RootedFs, path: &Path) -> Result<EntryIdentity> {
    let entry = root.bind_entry(path, false)?;
    let identity = root
        .bound_entry_identity(&entry)?
        .context("Social media directory is missing")?;
    root.validate_private_bound_directory(&entry, identity, 0o700)?;
    Ok(identity)
}

fn load_originals(
    root: &RootedFs,
    archive: &Path,
    task: &TaskRecord,
    url: &str,
) -> Result<Originals> {
    private_directory_identity(root, archive)?;
    let file = root
        .open_bound_file(&archive.join(MANIFEST))?
        .context("Existing social download has no verified original-media manifest")?;
    file.validate_private_single_link(0o600)?;
    let originals: Originals = serde_json::from_slice(&file.read_limited(MAX_MANIFEST)?)
        .context("Saved social media manifest is invalid")?;
    let story = is_instagram_story(url);
    let is_album = originals.version == INSTAGRAM_ALBUM_MANIFEST_VERSION
        && (is_instagram_post(url) || is_instagram_share_url(url) || story);
    ensure!(
        (originals.version == SINGLE_REPLY_MANIFEST_VERSION || is_album)
            && originals.chat_id == task.chat_id
            && originals.message_id == task.message_id
            && originals.url == url
            && (1..=max_files_for_url(url)).contains(&originals.files.len()),
        "Saved original-media manifest belongs to another request"
    );
    let mut names = BTreeSet::new();
    for original in &originals.files {
        ensure!(
            valid_name(&original.name)
                && names.insert(&original.name)
                && original.sha256.len() == 64
                && original.sha256.bytes().all(|byte| byte.is_ascii_hexdigit()),
            "Saved original-media manifest contains invalid file records"
        );
    }
    ensure!(
        originals.previews.is_empty()
            || (is_album
                && originals.previews.len() <= originals.files.len() + 1
                && (story == originals.previews[0].item.is_some())
                && originals
                    .previews
                    .windows(2)
                    .all(|pair| pair[0].item < pair[1].item)
                && originals.previews.iter().all(|preview| {
                    preview
                        .item
                        .is_none_or(|item| (1..=originals.files.len()).contains(&item))
                        && valid_name(&preview.file.name)
                        && preview_file_extension(&preview.file.name)
                        && names.insert(&preview.file.name)
                        && preview.file.sha256.len() == 64
                        && preview
                            .file
                            .sha256
                            .bytes()
                            .all(|byte| byte.is_ascii_hexdigit())
                })),
        "Saved Instagram preview manifest contains invalid file records"
    );
    if !originals.previews.is_empty() {
        private_directory_identity(root, &archive.join(PREVIEW_DIR))?;
    }
    Ok(originals)
}

pub(crate) fn verify_completed_hashes(
    config: &AppConfig,
    task: &TaskRecord,
    url: &str,
    hashes: &BTreeMap<String, String>,
) -> Result<()> {
    let root = social_storage_root(config, false)?;
    let archive = archive_path(config, task)?;
    let originals = load_originals(&root, &archive, task, url)?;
    ensure!(
        originals.files.len() == hashes.len()
            && originals.files.iter().all(|original| {
                let path = archive.join(&original.name);
                hashes.get(path.to_string_lossy().as_ref()) == Some(&original.sha256)
            }),
        "Archived originals changed before completion verification"
    );
    Ok(())
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && !name.contains(['/', '\\'])
        && !name.chars().any(char::is_control)
        && name.len() <= 255
}

fn hex_digest(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn reply_random_id(task: &TaskRecord, index: usize, file: &Original) -> i64 {
    let mut hash = Sha256::new();
    hash.update(b"social-original-v1\0");
    hash.update(task.chat_id.to_le_bytes());
    hash.update(task.message_id.to_le_bytes());
    hash.update(task.id.as_bytes());
    hash.update((index as u64).to_le_bytes());
    hash.update(file.sha256.as_bytes());
    let mut prefix = [0; 8];
    prefix.copy_from_slice(&hash.finalize()[..8]);
    let id = i64::from_le_bytes(prefix);
    if id == 0 { 1 } else { id }
}

/// Send an already-published file through the shared, identity-checked MTProto helper.
/// Callers bind the recipient to its admitting bot and provide the persisted digest; the helper
/// verifies the file bytes before Telegram delivery.
pub(crate) async fn send_verified_file_reply(
    config: &AppConfig,
    chat_id: i64,
    reply_to_message_id: i64,
    random_id: i64,
    path: &Path,
    file_name: &str,
    expected_sha256: &str,
) -> Result<()> {
    send_single_reply(
        config,
        chat_id,
        reply_to_message_id,
        ReplyFile {
            random_id,
            file_path: path,
            file_name,
            expected_sha256,
        },
        None,
    )
    .await
}

async fn send_single_reply(
    config: &AppConfig,
    chat_id: i64,
    reply_to_message_id: i64,
    file: ReplyFile<'_>,
    image_document: Option<bool>,
) -> Result<()> {
    let (python, credentials_path) = reply_runtime(config)?;
    let request = ReplyRequest {
        bot_token: &config.telegram.token,
        credentials_path: &credentials_path,
        chat_id,
        reply_to_message_id,
        file,
        image_document,
    };
    call_reply_helper(&python, &request, REPLY_TIMEOUT).await
}

async fn send_album_reply(
    config: &AppConfig,
    task: &TaskRecord,
    files: Vec<ReplyFile<'_>>,
) -> Result<()> {
    let (python, credentials_path) = reply_runtime(config)?;
    let timeout = REPLY_TIMEOUT * u32::try_from(files.len())?;
    call_reply_helper(
        &python,
        &AlbumReplyRequest {
            bot_token: &config.telegram.token,
            credentials_path: &credentials_path,
            chat_id: task.chat_id,
            reply_to_message_id: task.message_id,
            files,
        },
        timeout,
    )
    .await
}

fn reply_runtime(_config: &AppConfig) -> Result<(PathBuf, PathBuf)> {
    #[cfg(not(test))]
    let (python, credentials_path) = (
        crate::music_transfer::expected_python_path().with_context(reply_sender_unavailable)?,
        crate::music_transfer::expected_credentials_path()
            .with_context(reply_sender_unavailable)?,
    );
    #[cfg(test)]
    let (python, credentials_path) = (
        _config.music.helper_python.clone(),
        _config.music.credentials_path.clone(),
    );
    if !python.is_file() {
        return Err(reply_sender_unavailable().into());
    }
    Ok((python, credentials_path))
}

async fn call_reply_helper(
    python: &Path,
    request: &impl Serialize,
    timeout: Duration,
) -> Result<()> {
    let _reply_guard = tokio::time::timeout(timeout.min(REPLY_TIMEOUT), REPLY_HELPER_LOCK.lock())
        .await
        .map_err(|_| reply_error_fields(Some("session_busy"), Some("auth"), None))?;
    let mut child = tokio::process::Command::new(python)
        .args(["-I", "-c", REPLY_HELPER])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .with_context(reply_sender_unavailable)?;
    let mut input = child
        .stdin
        .take()
        .context("Telegram MTProto sender stdin unavailable")?;
    let output = child
        .stdout
        .take()
        .context("Telegram MTProto sender stdout unavailable")?;
    let mut bytes = serde_json::to_vec(request)?;
    bytes.push(b'\n');
    let response = tokio::time::timeout(timeout, async {
        input
            .write_all(&bytes)
            .await
            .context("Could not write the Telegram MTProto sender request")?;
        drop(input);
        let mut response = Vec::new();
        output
            .take((MAX_HELPER_RESPONSE + 1) as u64)
            .read_to_end(&mut response)
            .await
            .context("Could not read the Telegram MTProto sender response")?;
        if response.len() > MAX_HELPER_RESPONSE {
            bail!("Telegram MTProto sender exceeded its response limit");
        }
        let status = child
            .wait()
            .await
            .context("Could not wait for the Telegram MTProto sender")?;
        let response: ReplyResponse = serde_json::from_slice(&response)
            .map_err(|_| anyhow!("No verified result from the Telegram MTProto sender"))?;
        if !status.success() || !response.ok {
            return Err(reply_error(&response).into());
        }
        Ok(())
    })
    .await;
    response.context("Telegram MTProto upload timed out")?
}

#[derive(Debug, PartialEq, Eq)]
enum ReplyRejection {
    TooLarge,
    AlbumFileTooLarge(usize),
    DeliveryUnknown(ReplyFailureInfo),
    Other(&'static str, ReplyFailureInfo),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ReplyFailureInfo {
    category: &'static str,
    phase: Option<&'static str>,
    diagnostic: Option<&'static str>,
    rpc_code: Option<u32>,
}

impl ReplyFailureInfo {
    fn from_wire(
        category: Option<&str>,
        phase: Option<&str>,
        diagnostic: Option<&serde_json::Value>,
    ) -> Self {
        const CATEGORIES: &[&str] = &[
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
        ];
        let category = CATEGORIES
            .iter()
            .copied()
            .find(|candidate| Some(*candidate) == category)
            .unwrap_or("unknown_error");
        let phase = match phase {
            Some("auth") => Some("authentication"),
            Some("upload_part") => Some("upload part"),
            Some("final_send") => Some("final send"),
            _ => None,
        };
        let diagnostic_kind = diagnostic
            .and_then(|value| value.get("kind"))
            .and_then(serde_json::Value::as_str)
            .and_then(|value| match value {
                "network_error" => Some("network error"),
                "rpc_error" => Some("RPC error"),
                "timeout" => Some("timeout"),
                "random_id_duplicate" => Some("duplicate random ID"),
                "rate_limited" => Some("rate limited"),
                _ => None,
            });
        let rpc_code = diagnostic
            .and_then(|value| value.get("rpc_code"))
            .and_then(serde_json::Value::as_u64)
            .and_then(|code| u32::try_from(code).ok())
            .filter(|code| (1..=9999).contains(code))
            .filter(|_| diagnostic_kind.is_some());
        Self {
            category,
            phase,
            diagnostic: diagnostic_kind,
            rpc_code,
        }
    }

    fn safe_summary(&self) -> String {
        let mut parts = Vec::new();
        if let Some(phase) = self.phase {
            parts.push(phase.to_owned());
        }
        if let Some(diagnostic) = self.diagnostic {
            if diagnostic == "RPC error" {
                parts.push(match self.rpc_code {
                    Some(code) => format!("RPC {code}"),
                    None => diagnostic.to_owned(),
                });
            } else {
                parts.push(diagnostic.to_owned());
                if let Some(code) = self.rpc_code {
                    parts.push(format!("RPC {code}"));
                }
            }
        }
        let category = match self.category {
            "sender_unavailable" => "sender unavailable",
            "session_busy" => "session busy",
            "session_storage_unavailable" => "session storage unavailable",
            category => category,
        };
        parts.push(category.to_owned());
        parts.join(", ")
    }
}

impl ReplyRejection {
    fn is_delivery_unknown(&self) -> bool {
        matches!(self, Self::DeliveryUnknown(_))
    }

    fn is_final_send_random_id_duplicate(&self) -> bool {
        matches!(
            self,
            Self::DeliveryUnknown(info)
                if info.phase == Some("final send")
                    && info.diagnostic == Some("duplicate random ID")
        )
    }

    fn failure_info(&self) -> Option<&ReplyFailureInfo> {
        match self {
            Self::DeliveryUnknown(info) | Self::Other(_, info) => Some(info),
            Self::TooLarge | Self::AlbumFileTooLarge(_) => None,
        }
    }

    fn category_label(&self) -> &'static str {
        self.failure_info()
            .map_or("file_too_large", |info| info.category)
    }

    fn phase_label(&self) -> &'static str {
        self.failure_info()
            .and_then(|info| info.phase)
            .unwrap_or("unknown")
    }

    fn diagnostic_label(&self) -> &'static str {
        self.failure_info()
            .and_then(|info| info.diagnostic)
            .unwrap_or("unknown")
    }

    fn rpc_code(&self) -> Option<u32> {
        self.failure_info().and_then(|info| info.rpc_code)
    }
}

impl std::fmt::Display for ReplyRejection {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooLarge | Self::AlbumFileTooLarge(_) => {
                formatter.write_str("The original file exceeds this Telegram Bot's upload limit")
            }
            Self::DeliveryUnknown(info) => write!(
                formatter,
                "Telegram MTProto attachment: {}. Telegram did not confirm whether the original file was delivered",
                info.safe_summary()
            ),
            Self::Other(message, info) => {
                write!(
                    formatter,
                    "Telegram MTProto attachment: {}. {message}",
                    info.safe_summary()
                )
            }
        }
    }
}

impl std::error::Error for ReplyRejection {}

pub(crate) fn safe_reply_rejection_message(error: &anyhow::Error) -> Option<String> {
    error
        .downcast_ref::<ReplyRejection>()
        .map(ToString::to_string)
}

fn reply_sender_unavailable() -> ReplyRejection {
    ReplyRejection::Other(
        "The private Telegram MTProto sender is unavailable",
        ReplyFailureInfo {
            category: "sender_unavailable",
            phase: Some("startup"),
            diagnostic: None,
            rpc_code: None,
        },
    )
}

fn reply_error(response: &ReplyResponse) -> ReplyRejection {
    if response.error.as_deref() == Some("file_too_large")
        && let Some(index) = response.file_index
    {
        return ReplyRejection::AlbumFileTooLarge(index);
    }
    let phase = response.phase.as_ref().and_then(serde_json::Value::as_str);
    reply_error_fields(
        response.error.as_deref(),
        phase,
        response.diagnostic.as_ref(),
    )
}

fn reply_error_fields(
    category: Option<&str>,
    phase: Option<&str>,
    diagnostic: Option<&serde_json::Value>,
) -> ReplyRejection {
    let info = ReplyFailureInfo::from_wire(category, phase, diagnostic);
    match info.category {
        "file_too_large" => ReplyRejection::TooLarge,
        "delivery_unknown" => ReplyRejection::DeliveryUnknown(info),
        category => {
            let message = match category {
                "file_integrity_error"
                | "file_changed"
                | "file_unavailable"
                | "storage_unavailable" => "The original file no longer matches the saved download",
                "rate_limited" => "Telegram has temporarily limited uploads",
                "session_storage_unavailable" => "Telegram session storage is unavailable",
                "session_busy" => "Telegram session is busy",
                "bot_identity_invalid" | "credentials_unavailable" => {
                    "The Telegram file sender could not authenticate"
                }
                "dependency_unavailable" => {
                    "The private Telegram runtime is missing its MTProto dependency"
                }
                "deadline_exceeded" | "request_timeout" => {
                    "Telegram original-file upload timed out"
                }
                _ => "Telegram did not verify delivery of the original file",
            };
            ReplyRejection::Other(message, info)
        }
    }
}

fn unconfirmed_delivery_message(
    count: usize,
    info: Option<&ReplyFailureInfo>,
    archive: &Path,
) -> String {
    let detail = info
        .map(|info| format!("Telegram MTProto attachment: {}. ", info.safe_summary()))
        .unwrap_or_default();
    format!(
        "{detail}Telegram did not confirm delivery of {count} file(s). {}",
        retry_notice(archive)
    )
}

fn unconfirmed_instagram_delivery_message(
    groups: usize,
    count: usize,
    info: Option<&ReplyFailureInfo>,
    archive: &Path,
) -> String {
    let detail = info
        .map(|info| format!("Telegram MTProto attachment: {}. ", info.safe_summary()))
        .unwrap_or_default();
    format!(
        "{detail}Telegram did not confirm delivery of {count} file(s) in {groups} Instagram attachment group(s). {}",
        retry_notice(archive)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::router::JobRequest;
    use crate::social_media::MAX_FILES;

    #[test]
    fn instagram_album_recovers_acknowledged_receipt_before_rename() {
        let directory = tempfile::tempdir().unwrap();
        let root = RootedFs::new(directory.path()).unwrap();
        let archive = root.logical_root_path();
        let receipt = album_receipt_path(archive, 0);
        let pending = receipt.with_extension("pending");
        let proof = serde_json::to_vec(&AlbumReceipt {
            members: vec![(0, 123), (1, 456)],
        })
        .unwrap();
        root.create_new_bound_file(&pending, &proof, 0o600).unwrap();

        assert!(!receipt.exists());
        assert_eq!(
            confirmed_album_members(&root, archive, &[123, 456]).unwrap(),
            BTreeSet::from([0, 1]),
        );
        assert!(confirmed_album_members(&root, archive, &[123, 789]).is_err());
    }

    #[test]
    fn instagram_album_ignores_truncated_draft_and_loads_later_receipt() {
        let directory = tempfile::tempdir().unwrap();
        let root = RootedFs::new(directory.path()).unwrap();
        let archive = root.logical_root_path();
        let pending = album_receipt_path(archive, 0).with_extension("pending");
        root.create_new_bound_file(&pending, br#"{"members":[[0,100],"#, 0o600)
            .unwrap();

        let later = album_receipt_path(archive, 10);
        let proof = serde_json::to_vec(&AlbumReceipt {
            members: vec![(10, 110), (11, 111)],
        })
        .unwrap();
        root.create_new_bound_file(&later, &proof, 0o600).unwrap();

        let random_ids = (100..112).collect::<Vec<_>>();
        assert_eq!(
            confirmed_album_members(&root, archive, &random_ids).unwrap(),
            BTreeSet::from([10, 11]),
        );
        assert!(!pending.exists());
        assert!(later.exists());
    }

    #[test]
    fn instagram_single_attachment_enables_image_document_type() {
        let mut request = ReplyRequest {
            bot_token: "123:synthetic",
            credentials_path: Path::new("/fixture/mtproto.json"),
            chat_id: 100,
            reply_to_message_id: 20,
            file: ReplyFile {
                random_id: 123,
                file_path: Path::new("/fixture/post.jpg"),
                file_name: "post.jpg",
                expected_sha256: "fixture",
            },
            image_document: Some(true),
        };
        let photo = serde_json::to_value(&request).unwrap();
        assert_eq!(photo["image_document"], true);
        assert_eq!(photo["random_id"], 123);
        assert_eq!(photo["file_name"], "post.jpg");
        request.image_document = None;
        let legacy = serde_json::to_value(&request).unwrap();
        assert!(legacy.get("image_document").is_none());
    }

    #[test]
    fn instagram_avatar_directory_matches_the_renderer_access_policy() {
        let directory = private_instagram_avatar_directory().unwrap();
        let metadata = std::fs::symlink_metadata(directory.path()).unwrap();
        assert!(metadata.is_dir());
        assert_eq!(metadata.permissions().mode() & 0o777, 0o700);
    }

    #[test]
    fn instagram_avatar_cdn_urls_require_https_and_a_trusted_host() {
        assert!(
            trusted_instagram_avatar_url(
                "https://scontent.cdninstagram.com/v/t51.2885-19/avatar.jpg?stp=dst-jpg"
            )
            .is_some()
        );
        assert!(trusted_instagram_avatar_url("https://scontent.xx.fbcdn.net/avatar.png").is_some());
        for url in [
            "http://scontent.cdninstagram.com/avatar.jpg",
            "https://cdninstagram.com/avatar.jpg",
            "https://scontent.cdninstagram.com.evil.example/avatar.jpg",
            "https://user@scontent.cdninstagram.com/avatar.jpg",
            "https://user:password@scontent.cdninstagram.com/avatar.jpg",
            "https://scontent.cdninstagram.com:8443/avatar.jpg",
            "https://scontent.cdninstagram.com/avatar.jpg#fragment",
        ] {
            assert!(trusted_instagram_avatar_url(url).is_none());
        }
    }

    #[test]
    fn instagram_post_avatar_uses_a_trusted_candidate_for_the_selected_author() {
        let selected_url = "https://scontent.cdninstagram.com/avatar.jpg";
        let metadata = [
            InstagramNamingMetadata::from_sidecar(
                &serde_json::json!({"username":"other","owner_avatar_url":selected_url}),
                false,
            ),
            InstagramNamingMetadata::from_sidecar(
                &serde_json::json!({"username":"owner","description":"no avatar"}),
                false,
            ),
            InstagramNamingMetadata::from_sidecar(
                &serde_json::json!({"username":"owner","owner_avatar_url":selected_url}),
                false,
            ),
        ];
        assert_eq!(
            instagram_owner_avatar_url(&metadata, Some("owner")),
            Some(selected_url)
        );
        assert_eq!(
            instagram_owner_avatar_url(&metadata, Some("other")),
            Some(selected_url)
        );
        assert_eq!(
            instagram_owner_avatar_url(&metadata, Some("someone-else")),
            None
        );
        assert_eq!(
            instagram_owner_avatar_url(
                &[InstagramNamingMetadata::from_sidecar(
                    &serde_json::json!({
                        "username":"owner",
                        "owner_avatar_url":"https://cdninstagram.com/avatar.jpg"
                    }),
                    false,
                )],
                Some("owner"),
            ),
            None
        );
    }

    #[test]
    fn instagram_story_avatar_uses_matching_user_profile_pic_from_trusted_cdn() {
        let selected_url = "https://scontent.cdninstagram.com/avatar.jpg?stp=dst-jpg";
        let read_story_sidecar = |value: &serde_json::Value| {
            let bytes = serde_json::to_vec(value).unwrap();
            preview_retry::read_instagram_sidecar(&bytes, true)
                .expect("valid Story sidecar should be read")
        };

        let matching = read_story_sidecar(&serde_json::json!({
            "user": {
                "username": "owner",
                "profile_pic_url": selected_url,
            },
            "story_caption": "A saved Story caption",
            "url": "https://scontent.cdninstagram.com/story-media.jpg?token=media",
        }));
        assert_eq!(matching["user"]["profile_pic_url"], selected_url);
        assert_eq!(matching["story_caption"], "A saved Story caption");
        let metadata = [InstagramNamingMetadata::from_sidecar(&matching, true)];
        assert_eq!(
            instagram_owner_avatar_url(&metadata, Some("owner")),
            Some(selected_url)
        );

        let normalized_url = "https://scontent.cdninstagram.com/normalized-avatar.jpg?stp=dst-jpg";
        let normalized = read_story_sidecar(&serde_json::json!({
            "username": "owner",
            "owner_avatar_url": normalized_url,
            "user": {
                "username": "owner",
                "profile_pic_url": "https://scontent.cdninstagram.com/nested-avatar.jpg",
            },
        }));
        assert_eq!(
            instagram_owner_avatar_url(
                &[InstagramNamingMetadata::from_sidecar(&normalized, true)],
                Some("owner"),
            ),
            Some(normalized_url),
            "a trusted normalized reel avatar takes precedence over the nested profile"
        );

        let mismatched = read_story_sidecar(&serde_json::json!({
            "username": "owner",
            "user": {
                "username": "someone_else",
                "profile_pic_url": selected_url,
            },
        }));
        assert_eq!(
            instagram_owner_avatar_url(
                &[InstagramNamingMetadata::from_sidecar(&mismatched, true)],
                Some("owner"),
            ),
            None
        );

        let untrusted = read_story_sidecar(&serde_json::json!({
            "user": {
                "username": "owner",
                "profile_pic_url": "https://cdn.invalid/avatar.jpg?token=secret",
            },
        }));
        assert_eq!(
            instagram_owner_avatar_url(
                &[InstagramNamingMetadata::from_sidecar(&untrusted, true)],
                Some("owner"),
            ),
            None
        );

        let untrusted_normalized = read_story_sidecar(&serde_json::json!({
            "username": "owner",
            "owner_avatar_url": "https://cdn.invalid/avatar.jpg?token=secret",
            "user": {
                "username": "owner",
                "profile_pic_url": selected_url,
            },
        }));
        assert_eq!(
            instagram_owner_avatar_url(
                &[InstagramNamingMetadata::from_sidecar(
                    &untrusted_normalized,
                    true
                )],
                Some("owner"),
            ),
            Some(selected_url),
            "an untrusted normalized URL falls back to the matching nested profile"
        );

        let media_or_unbound_avatar = read_story_sidecar(&serde_json::json!({
            "user": {"username": "owner"},
            "url": selected_url,
            "owner_avatar_url": selected_url,
        }));
        assert_eq!(
            instagram_owner_avatar_url(
                &[InstagramNamingMetadata::from_sidecar(
                    &media_or_unbound_avatar,
                    true
                )],
                Some("owner"),
            ),
            None,
            "media URLs and unbound normalized avatars are not Story profile avatars"
        );
    }

    #[test]
    fn instagram_story_preview_plan_uses_normalized_avatar_and_sanitizes_display_metadata() {
        let directory = tempfile::tempdir().unwrap();
        let root = RootedFs::new(directory.path()).unwrap();
        let staging = root.logical_root_path().join("staging");
        root.create_dir(&staging, 0o700).unwrap();
        let avatar_url =
            "https://scontent.cdninstagram.com/avatar.jpg?stp=dst-jpg&opaque=avatar-fixture";
        let sidecar_bytes = serde_json::to_vec(&serde_json::json!({
            "username": "owner",
            "owner_avatar_url": avatar_url,
            "user": {
                "username": "owner",
            },
            "story_caption": "Saved caption",
            "url": "https://scontent.cdninstagram.com/story-media.jpg?opaque=media-fixture",
        }))
        .unwrap();
        root.create_new_bound_file(&staging.join("001.jpg.json"), &sidecar_bytes, 0o600)
            .unwrap();
        let originals = Originals {
            version: INSTAGRAM_ALBUM_MANIFEST_VERSION,
            chat_id: 100,
            message_id: 200,
            url: "https://www.instagram.com/stories/owner/123456/".into(),
            files: vec![Original {
                name: "001.jpg".into(),
                sha256: "a".repeat(64),
            }],
            previews: Vec::new(),
            preview_diagnostics: Vec::new(),
        };

        let plan = instagram_preview_plan(&root, &staging, &originals).unwrap();
        assert_eq!(plan.author.as_deref(), Some("owner"));
        assert_eq!(plan.avatar_author.as_deref(), Some("owner"));
        assert_eq!(plan.owner_avatar_url.as_deref(), Some(avatar_url));

        let sidecars = preview_retry::read_preview_sidecars(&root, &staging, &originals).unwrap();
        assert_eq!(sidecars.display.len(), 1);
        let display = &sidecars.display[0].1;
        assert_eq!(display["story_caption"], "Saved caption");
        let display_json = display.to_string();
        assert!(!display_json.contains("profile_pic_url"));
        assert!(!display_json.contains("cdninstagram.com"));
        assert!(!display_json.contains("avatar-fixture"));
        assert!(!display_json.contains("media-fixture"));
    }

    #[test]
    fn instagram_story_preview_plan_suppresses_shared_avatar_for_mixed_authors() {
        let directory = tempfile::tempdir().unwrap();
        let root = RootedFs::new(directory.path()).unwrap();
        let staging = root.logical_root_path().join("staging");
        root.create_dir(&staging, 0o700).unwrap();
        let items = [
            (
                "001.jpg",
                "owner",
                "https://scontent.cdninstagram.com/owner.jpg?stp=dst-jpg",
                "101",
            ),
            (
                "002.jpg",
                "someone_else",
                "https://scontent.cdninstagram.com/someone-else.jpg?stp=dst-jpg",
                "202",
            ),
        ];
        for (name, username, avatar_url, media_id) in items {
            let bytes = serde_json::to_vec(&serde_json::json!({
                "username": username,
                "owner_avatar_url": avatar_url,
                "user": {"username": username},
                "media_id": media_id,
            }))
            .unwrap();
            root.create_new_bound_file(&staging.join(format!("{name}.json")), &bytes, 0o600)
                .unwrap();
        }
        let originals = Originals {
            version: INSTAGRAM_ALBUM_MANIFEST_VERSION,
            chat_id: 100,
            message_id: 200,
            url: "https://www.instagram.com/stories/me/".into(),
            files: items
                .iter()
                .map(|(name, _, _, _)| Original {
                    name: (*name).into(),
                    sha256: "a".repeat(64),
                })
                .collect(),
            previews: Vec::new(),
            preview_diagnostics: Vec::new(),
        };

        let plan = instagram_preview_plan(&root, &staging, &originals).unwrap();
        assert_eq!(plan.author.as_deref(), Some("owner"));
        assert_eq!(plan.avatar_author, None);
        assert_eq!(plan.owner_avatar_url, None);
        assert_eq!(plan.prefixes, ["owner_story_101", "someone_else_story_202"]);

        let incomplete_staging = root.logical_root_path().join("incomplete-staging");
        root.create_dir(&incomplete_staging, 0o700).unwrap();
        let bytes = serde_json::to_vec(&serde_json::json!({
            "username": "owner",
            "owner_avatar_url": items[0].2,
            "user": {"username": "owner"},
        }))
        .unwrap();
        root.create_new_bound_file(&incomplete_staging.join("001.jpg.json"), &bytes, 0o600)
            .unwrap();
        let incomplete_plan =
            instagram_preview_plan(&root, &incomplete_staging, &originals).unwrap();
        assert_eq!(incomplete_plan.author.as_deref(), Some("owner"));
        assert_eq!(incomplete_plan.avatar_author, None);
        assert_eq!(incomplete_plan.owner_avatar_url, None);
    }

    #[test]
    fn instagram_cdn_avatar_is_spooled_as_one_private_renderer_input() {
        let bytes = b"\xff\xd8\xffsynthetic jpeg bytes";
        let (directory, path) = install_private_instagram_avatar(bytes).unwrap();
        assert_eq!(
            path.file_name().and_then(|name| name.to_str()),
            Some("avatar.jpg")
        );
        assert_eq!(std::fs::read(&path).unwrap(), bytes);

        let directory_metadata = std::fs::symlink_metadata(directory.path()).unwrap();
        assert!(directory_metadata.is_dir());
        assert_eq!(directory_metadata.uid(), unsafe { libc::geteuid() });
        assert_eq!(directory_metadata.permissions().mode() & 0o7777, 0o700);
        let file_metadata = std::fs::symlink_metadata(&path).unwrap();
        assert!(file_metadata.is_file());
        assert_eq!(file_metadata.uid(), unsafe { libc::geteuid() });
        assert_eq!(file_metadata.nlink(), 1);
        assert_eq!(file_metadata.permissions().mode() & 0o7777, 0o600);
        assert_eq!(
            std::fs::read_dir(directory.path()).unwrap().count(),
            1,
            "renderer input directory should contain only the normalized avatar"
        );
        assert!(install_private_instagram_avatar(b"not an image").is_none());
    }

    #[test]
    fn instagram_story_uses_each_media_date_and_stable_source_id() {
        let mut originals = Originals {
            version: INSTAGRAM_ALBUM_MANIFEST_VERSION,
            chat_id: 100,
            message_id: 200,
            url: "https://www.instagram.com/stories/archivist/".into(),
            files: ["001-111.jpg", "002-222.mp4"]
                .into_iter()
                .map(|name| Original {
                    name: name.into(),
                    sha256: "a".repeat(64),
                })
                .collect(),
            previews: Vec::new(),
            preview_diagnostics: Vec::new(),
        };
        let photo = InstagramNamingMetadata::from_sidecar(
            &serde_json::json!({
                "user": {"username":"archivist"},
                "post_date": "2026-12-16 15:04:05",
                "date": "2026-12-14 10:24:36",
                "media_id": 111,
            }),
            true,
        );
        assert_eq!(photo.username.as_deref(), Some("archivist"));
        assert!(
            InstagramNamingMetadata::from_sidecar(
                &serde_json::json!({"post_date": "2026-12-16 15:04:05"}),
                true,
            )
            .time
            .is_none()
        );
        let video = InstagramNamingMetadata::from_sidecar(
            &serde_json::json!({
                "date": "2026-12-15T17:08:09Z",
                "media_id": "../../something",
            }),
            true,
        );
        assert_eq!(
            instagram_attachment_prefixes(
                &originals,
                &[photo, video],
                instagram_story_owner(&originals.url),
                true,
            )
            .unwrap(),
            [
                "archivist_20261214-102436_story_111",
                "archivist_20261215-170809_story_222",
            ]
        );

        let highlight = "https://www.instagram.com/stories/highlights/333/";
        assert_eq!(instagram_story_owner(highlight), None);
        assert_eq!(instagram_story_id(highlight), None);
        originals.url = "https://www.instagram.com/s/aGlnaGxpZ2h0MTIz?story_media_id=333".into();
        originals.files.pop();
        originals.files[0].name = "001.jpg".into();
        assert_eq!(
            instagram_attachment_prefixes(
                &originals,
                &[InstagramNamingMetadata::default()],
                None,
                true,
            )
            .unwrap(),
            ["instagram_story_333"]
        );
    }

    #[tokio::test]
    async fn instagram_story_preparation_collects_the_card_and_removes_raw_metadata() {
        let directory = tempfile::tempdir().unwrap();
        let root = RootedFs::new(directory.path()).unwrap();
        let staging = root.logical_root_path().join("staging");
        root.create_dir(&staging, 0o700).unwrap();
        let mock_uv = root.logical_root_path().join("mock-uv");
        std::fs::write(
            &mock_uv,
            r#"#!/bin/sh
story=
output=
while [ "$#" -gt 0 ]; do
    case "$1" in
        --story) story=yes; shift ;;
        --output-dir) output="$2"; shift 2 ;;
        --files) shift; break ;;
        *) shift ;;
    esac
done
[ "$story" = yes ] && [ "$#" -eq 1 ] && [ "$1" = 001.jpg ] || exit 1
printf 'synthetic card' > "$output/item-001.jpg"
"#,
        )
        .unwrap();
        std::fs::set_permissions(&mock_uv, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut config = AppConfig::for_test();
        config.tools.uv = mock_uv;
        let media = staging.join("001.jpg");
        let sidecar = staging.join("001.jpg.json");
        root.create_new_bound_file(&media, b"original bytes", 0o600)
            .unwrap();
        root.create_new_bound_file(
            &sidecar,
            r#"{"date":"2026-12-15 12:02:03","media_id":"456","story_caption":"古早视频两条","story_author_comments":["第一条作者评论","Second author comment"],"description":"\ud800","post_date":"2026-12-14 12:02:03"}"#
                .as_bytes(),
            0o600,
        )
        .unwrap();
        let originals = Originals {
            version: INSTAGRAM_ALBUM_MANIFEST_VERSION,
            chat_id: 100,
            message_id: 200,
            url: "https://www.instagram.com/s/aGlnaGxpZ2h0MTIz?story_media_id=456".into(),
            files: vec![verified_original(&root, &media, "001.jpg").unwrap()],
            previews: Vec::new(),
            preview_diagnostics: Vec::new(),
        };
        let (previews, prefixes, diagnostics) =
            prepare_instagram_previews(&config, &root, &staging, &originals)
                .await
                .unwrap();
        assert_eq!(prefixes, ["instagram_20261215-120203_story_456"]);
        assert_eq!(previews.len(), 1);
        assert_eq!(previews[0].item, Some(1));
        assert_eq!(std::fs::read(media).unwrap(), b"original bytes");
        assert!(!sidecar.exists());
        assert!(diagnostics.is_empty());
        let archived: serde_json::Value = serde_json::from_slice(
            &std::fs::read(staging.join(".instagram-preview-metadata/001.jpg.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(archived["story_caption"], "古早视频两条");
        assert_eq!(
            archived["story_author_comments"],
            serde_json::json!(["第一条作者评论", "Second author comment"])
        );
        assert!(archived.get("description").is_none());
        assert!(archived.get("post_date").is_none());
    }

    #[tokio::test]
    async fn interrupted_instagram_story_preserves_captions_and_hashed_originals() {
        let directory = tempfile::tempdir().unwrap();
        let root = RootedFs::new(directory.path()).unwrap();
        let config = AppConfig::for_test();
        let staging_root = root.logical_root_path().join(STAGING_DIR);
        root.create_dir(&staging_root, 0o700).unwrap();
        let mut task = TaskRecord::new(
            "u300-0".into(),
            100,
            20,
            300,
            Some(20),
            0,
            JobRequest::Social {
                url: "https://www.instagram.com/stories/archivist/".into(),
            },
        );
        task.generation = 2;
        let url = task.original_url.clone();
        let ready = ready_story_path(&config, &root, &task);
        let staging_identity = root.create_dir(&ready, 0o700).unwrap().unwrap();
        let preview = ready.join(PREVIEW_DIR);
        let preview_identity = root.create_dir(&preview, 0o700).unwrap().unwrap();
        let stories = [
            ("archivist_20261215-120203_story_456_001.jpg", "Story one"),
            ("archivist_20261215-120204_story_457_002.jpg", "Story two"),
        ];
        let mut files = Vec::new();
        for (name, caption) in stories {
            let original_path = ready.join(name);
            root.create_new_bound_file(&original_path, caption.as_bytes(), 0o600)
                .unwrap();
            files.push(verified_original(&root, &original_path, name).unwrap());
            let raw = serde_json::json!({
                "media_url": "https://cdn.example/private-token",
                "date": "2026-12-15 12:02:03",
                "story_caption": caption,
            });
            root.create_new_bound_file(
                &ready.join(format!("{name}.json")),
                &serde_json::to_vec(&raw).unwrap(),
                0o644,
            )
            .unwrap();
        }
        let saved_dir = ready.join(".instagram-preview-metadata");
        root.create_dir(&saved_dir, 0o700).unwrap();
        root.create_new_bound_file(&saved_dir.join("001.jpg.json"), b"{", 0o600)
            .unwrap();
        root.create_new_bound_file(&preview.join("item-001.jpg"), b"partial preview", 0o600)
            .unwrap();
        let checkpoint = StoryCheckpoint {
            version: STORY_CHECKPOINT_VERSION,
            task_id: task.id.clone(),
            chat_id: task.chat_id,
            message_id: task.message_id,
            url: url.clone(),
            source_generation: 1,
            staging_inode: staging_identity.inode(),
            preview_inode: preview_identity.inode(),
            source_staging_name: format!("{}-1-123", task.id),
            files,
        };
        root.create_new_bound_file(
            &ready.join(STORY_CHECKPOINT),
            &serde_json::to_vec(&checkpoint).unwrap(),
            0o600,
        )
        .unwrap();

        let archive = root.logical_root_path().join(ARCHIVE_DIR).join(&task.id);
        let recovered = recover_ready_story(&config, &root, &archive, &task, &url)
            .await
            .unwrap()
            .expect("ready Story should recover");

        assert!(recovered.previews.is_empty());
        assert_eq!(recovered.files.len(), stories.len());
        for (index, (name, caption)) in stories.into_iter().enumerate() {
            assert_eq!(
                std::fs::read(archive.join(name)).unwrap(),
                caption.as_bytes()
            );
            assert!(!archive.join(format!("{name}.json")).exists());
            let saved = archive.join(format!(
                ".instagram-preview-metadata/{:03}.jpg.json",
                index + 1
            ));
            let row: serde_json::Value =
                serde_json::from_slice(&std::fs::read(saved).unwrap()).unwrap();
            assert_eq!(row["story_caption"], caption);
            assert!(row.get("media_url").is_none());
        }
        assert!(!archive.join(STORY_CHECKPOINT).exists());
        assert!(!archive.join(PREVIEW_DIR).exists());
        assert_eq!(std::fs::read_dir(&archive).unwrap().count(), 4);
        let published_manifest = std::fs::read(archive.join(MANIFEST)).unwrap();
        assert!(!String::from_utf8_lossy(&published_manifest).contains("cdn.example"));
        let loaded = load_originals(&root, &archive, &task, &url).unwrap();
        assert!(loaded.previews.is_empty());
    }

    #[test]
    fn instagram_story_archive_pairs_each_original_with_its_card() {
        let directory = tempfile::tempdir().unwrap();
        let root = RootedFs::new(directory.path()).unwrap();
        let archive = root.logical_root_path().join("stories");
        root.create_dir(&archive, 0o700).unwrap();
        root.create_dir(&archive.join(PREVIEW_DIR), 0o700).unwrap();
        let url = "https://www.instagram.com/stories/archivist/";
        let task = TaskRecord::new(
            "u200-0".into(),
            100,
            20,
            200,
            Some(20),
            0,
            JobRequest::Social { url: url.into() },
        );
        let originals = Originals {
            version: INSTAGRAM_ALBUM_MANIFEST_VERSION,
            chat_id: task.chat_id,
            message_id: task.message_id,
            url: url.into(),
            files: vec![
                Original {
                    name: "archivist_story_111_001.jpg".into(),
                    sha256: "a".repeat(64),
                },
                Original {
                    name: "archivist_story_222_002.mp4".into(),
                    sha256: "b".repeat(64),
                },
            ],
            previews: vec![
                Preview {
                    file: Original {
                        name: "archivist_story_111_001-preview.heic".into(),
                        sha256: "c".repeat(64),
                    },
                    item: Some(1),
                },
                Preview {
                    file: Original {
                        name: "archivist_story_222_002-preview.jpg".into(),
                        sha256: "d".repeat(64),
                    },
                    item: Some(2),
                },
            ],
            preview_diagnostics: Vec::new(),
        };
        root.create_new_bound_file(
            &archive.join(MANIFEST),
            &serde_json::to_vec(&originals).unwrap(),
            0o600,
        )
        .unwrap();
        let loaded = load_originals(&root, &archive, &task, url).unwrap();
        let attachments = instagram_attachment_order(&task, &archive, &loaded);
        assert_eq!(
            attachments
                .iter()
                .map(|attachment| attachment.file.name.as_str())
                .collect::<Vec<_>>(),
            [
                "archivist_story_111_001.jpg",
                "archivist_story_111_001-preview.heic",
                "archivist_story_222_002.mp4",
                "archivist_story_222_002-preview.jpg",
            ]
        );
        assert_eq!(
            attachments
                .iter()
                .map(|attachment| attachment.random_id)
                .collect::<BTreeSet<_>>()
                .len(),
            attachments.len(),
        );
    }

    #[test]
    fn instagram_attachment_names_preserve_bytes_and_media_type() {
        assert_eq!(
            instagram_filename_time("2026-11-02 03:04:05"),
            Some("20261102-030405".into())
        );
        assert_eq!(
            instagram_filename_time("2026-11-02T03:04:05+00:00"),
            Some("20261102-030405".into())
        );
        assert_eq!(instagram_filename_time("unknown"), None);
        assert_eq!(instagram_filename_time("2026/11/02 03:04:05"), None);

        let directory = tempfile::tempdir().unwrap();
        let root = RootedFs::new(directory.path()).unwrap();
        let source = directory.path().join("001.jpg");
        std::fs::write(&source, b"unchanged original").unwrap();
        let mut original = verified_original(&root, &source, "001.jpg").unwrap();
        rename_instagram_attachment(
            &root,
            directory.path(),
            &mut original,
            "author_20261102-030405_PostID",
            1,
            false,
        )
        .unwrap();
        assert_eq!(original.name, "author_20261102-030405_PostID_001.jpg");
        assert_eq!(
            std::fs::read(directory.path().join(&original.name)).unwrap(),
            b"unchanged original"
        );
        assert!(!source.exists());
    }

    #[tokio::test]
    async fn instagram_video_archives_use_current_names_and_single_reply_sender() {
        let directory = tempfile::tempdir().unwrap();
        let video_library = directory.path().join("video-library");
        std::fs::create_dir(&video_library).unwrap();
        std::fs::set_permissions(&video_library, std::fs::Permissions::from_mode(0o700)).unwrap();
        let root = RootedFs::new(&video_library).unwrap();
        let sender = directory.path().join("fake-mtproto-python");
        std::fs::write(
            &sender,
            r#"#!/usr/bin/env python3
import hashlib
import json
from pathlib import Path
import sys

request = json.load(sys.stdin)
file = Path(request["file_path"])
assert file.name == request["file_name"]
assert hashlib.sha256(file.read_bytes()).hexdigest() == request["expected_sha256"]
log = Path(__file__).with_name("reply-captures.jsonl")
with log.open("a") as stream:
    stream.write(json.dumps(request) + "\n")
print(json.dumps({"ok": True}))
"#,
        )
        .unwrap();
        std::fs::set_permissions(&sender, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut config = AppConfig::for_test();
        config.downloads.video_dir = video_library;
        config.music.helper_python = sender;
        config.music.credentials_path = directory.path().join("unused-mtproto.json");
        let captures = directory.path().join("reply-captures.jsonl");
        let cases = [
            (
                "https://www.instagram.com/share/reel/ShareCode9/",
                "https://www.instagram.com/reel/ReelCode9/",
                br#"{"username":"","user":{"username":"creator"},"post_date":"2026-12-14T10:24:36+00:00","media_url":"https://cdn.example/private-token"}"#
                    .as_slice(),
                true,
                "creator_20261214-102436_ReelCode9_001.mp4",
            ),
            (
                "https://www.instagram.com/tv/TvCode8/",
                "https://www.instagram.com/tv/TvCode8/",
                br#"{}"#.as_slice(),
                false,
                "instagram_TvCode8_001.mp4",
            ),
        ];

        for (index, (request_url, download_url, sidecar, is_share, expected_name)) in
            cases.into_iter().enumerate()
        {
            assert!(crate::social_media::instagram_video_post_shortcode(download_url).is_some());
            let task_id = format!("video-{index}");
            let chat_id = config.telegram.allowed_chat_ids[0];
            let message_id = 200 + index as i64;
            let task = TaskRecord::new(
                task_id,
                100 + index as i64,
                message_id,
                chat_id,
                Some(chat_id),
                0,
                JobRequest::Social {
                    url: request_url.into(),
                },
            );
            let archive = archive_path(&config, &task).unwrap();
            let originals = download_and_publish(
                &config,
                &root,
                &archive,
                &task,
                request_url,
                async |url: &str| -> Result<String> {
                    ensure!(
                        is_share,
                        "Direct Instagram video must not resolve a share URL"
                    );
                    ensure!(url == request_url, "Share resolver received the wrong URL");
                    Ok(download_url.to_owned())
                },
                async |_: &AppConfig, url: &str, staging: &Path| -> Result<Vec<PathBuf>> {
                    ensure!(url == download_url, "Extractor received the wrong URL");
                    let media = staging.join("001.mp4");
                    std::fs::write(&media, b"original video bytes")?;
                    std::fs::write(staging.join("001.mp4.json"), sidecar)?;
                    Ok(vec![media])
                },
            )
            .await
            .unwrap();

            assert_eq!(originals.url, request_url);
            assert_eq!(originals.version, SINGLE_REPLY_MANIFEST_VERSION);
            assert_eq!(originals.files[0].name, expected_name);
            assert!(originals.previews.is_empty());
            assert!(archive.is_dir());
            assert!(!archive.join("001.mp4.json").exists());
            assert!(!archive.join(format!("{expected_name}.json")).exists());
            assert!(!archive.join(PREVIEW_DIR).exists());
            assert!(!archive.join(".instagram-preview-metadata").exists());
            let archived_original = root
                .open_bound_file(&archive.join(expected_name))
                .unwrap()
                .unwrap();
            assert_eq!(
                verified_file_digest(&archived_original).unwrap(),
                originals.files[0].sha256
            );
            let loaded = load_originals(&root, &archive, &task, request_url).unwrap();
            assert_eq!(loaded.version, SINGLE_REPLY_MANIFEST_VERSION);
            assert_eq!(loaded.url, request_url);
            let original = &loaded.files[0];
            let send_path = verified_reply_path(&root, &archive.join(&original.name)).unwrap();
            send_verified_file_reply(
                &config,
                task.chat_id,
                task.message_id,
                reply_random_id(&task, 0, original),
                &send_path,
                &original.name,
                &original.sha256,
            )
            .await
            .unwrap();
            assert_eq!(std::fs::read(&send_path).unwrap(), b"original video bytes");
            let requests = std::fs::read_to_string(&captures).unwrap();
            let request: serde_json::Value = serde_json::from_str(
                requests
                    .lines()
                    .nth(index)
                    .expect("sender should capture each request"),
            )
            .unwrap();
            assert_eq!(request["file_name"], expected_name);
            assert_eq!(request["file_path"], send_path.to_string_lossy().as_ref());
            assert_eq!(request["expected_sha256"], original.sha256);
        }
    }

    #[tokio::test]
    async fn reply_helper_reports_busy_and_startup_failures_without_uploading() {
        let directory = tempfile::tempdir().unwrap();
        let missing_sender = directory.path().join("missing-sender");
        let guard = REPLY_HELPER_LOCK.lock().await;
        let busy = call_reply_helper(&missing_sender, &(), Duration::from_millis(5))
            .await
            .unwrap_err();
        drop(guard);
        assert_eq!(
            safe_reply_rejection_message(&busy).as_deref(),
            Some(
                "Telegram MTProto attachment: authentication, session busy. Telegram session is busy"
            )
        );

        let unavailable = call_reply_helper(&missing_sender, &(), Duration::from_secs(5))
            .await
            .unwrap_err();
        assert_eq!(
            safe_reply_rejection_message(&unavailable).as_deref(),
            Some(
                "Telegram MTProto attachment: startup, sender unavailable. The private Telegram MTProto sender is unavailable"
            )
        );
    }

    #[test]
    fn reply_diagnostics_are_allowlisted_and_keep_legacy_categories() {
        let legacy: ReplyResponse =
            serde_json::from_str(r#"{"ok":false,"error":"delivery_unknown"}"#).unwrap();
        let rejection = reply_error(&legacy);
        assert!(rejection.is_delivery_unknown());
        assert_eq!(
            rejection.to_string(),
            "Telegram MTProto attachment: delivery_unknown. Telegram did not confirm whether the original file was delivered"
        );

        let response = ReplyResponse {
            ok: false,
            error: Some("delivery_unknown".into()),
            phase: Some(serde_json::json!("final_send")),
            diagnostic: Some(serde_json::json!({"kind":"rpc_error", "rpc_code":500})),
            file_index: None,
        };
        let rejection = reply_error(&response);
        assert!(rejection.is_delivery_unknown());
        assert!(
            rejection
                .to_string()
                .contains("final send, RPC 500, delivery_unknown")
        );
        assert_eq!(rejection.rpc_code(), Some(500));

        for (category, safe_category, user_message) in [
            (
                "session_storage_unavailable",
                "session storage unavailable",
                "Telegram session storage is unavailable",
            ),
            ("session_busy", "session busy", "Telegram session is busy"),
        ] {
            let rejection = reply_error_fields(Some(category), Some("auth"), None);
            let text = rejection.to_string();
            assert!(
                text.starts_with(&format!(
                    "Telegram MTProto attachment: authentication, {safe_category}."
                )),
                "{text}"
            );
            assert!(text.contains(user_message), "{text}");
            assert!(!text.contains(category), "{text}");
            if category == "session_busy" {
                assert!(!text.contains("/queue"), "{text}");
            }
        }

        let invalid = ReplyFailureInfo::from_wire(
            Some("token=secret"),
            Some("/private/path"),
            Some(&serde_json::json!({
                "kind":"raw exception text",
                "rpc_code":50_000
            })),
        );
        let summary = invalid.safe_summary();
        assert_eq!(summary, "unknown_error");
        assert!(!summary.contains("secret"));
        assert!(!summary.contains("private"));
        assert!(!summary.contains("exception"));
        assert!(!summary.contains("50000"));
    }

    #[test]
    fn malformed_optional_diagnostics_preserve_typed_categories() {
        let delivery_unknown: ReplyResponse = serde_json::from_str(
            r#"{"ok":false,"error":"delivery_unknown","phase":17,"diagnostic":{"kind":"rpc_error","rpc_code":-1}}"#,
        )
        .unwrap();
        let rejection = reply_error(&delivery_unknown);
        assert!(rejection.is_delivery_unknown());
        assert!(rejection.to_string().contains("delivery_unknown"));
        assert!(!rejection.to_string().contains("RPC -1"));

        let file_too_large: ReplyResponse = serde_json::from_str(
            r#"{"ok":false,"error":"file_too_large","phase":["final_send"],"diagnostic":"not-an-object"}"#,
        )
        .unwrap();
        assert_eq!(reply_error(&file_too_large), ReplyRejection::TooLarge);
    }

    #[test]
    fn unconfirmed_queue_error_shows_rpc_detail_before_retry_notice() {
        let info = ReplyFailureInfo::from_wire(
            Some("delivery_unknown"),
            Some("final_send"),
            Some(&serde_json::json!({"kind":"rpc_error", "rpc_code":500})),
        );
        let message = unconfirmed_delivery_message(1, Some(&info), Path::new("/archive"));
        assert!(message.starts_with("Telegram MTProto attachment: final send, RPC 500"));
        let detail_position = message.find("RPC 500").unwrap();
        let retry_position = message.find("Originals saved in /archive").unwrap();
        assert!(detail_position < retry_position);
    }

    #[test]
    fn ordinary_reply_error_puts_safe_diagnostic_before_long_retry_notice() {
        let archive = Path::new("/archive/with/a/long/path/to/the/original/files");
        let rejection = reply_error_fields(
            Some("telegram_error"),
            Some("final_send"),
            Some(&serde_json::json!({"kind":"rpc_error", "rpc_code":500})),
        );
        let message = retryable_reply_error(anyhow::Error::new(rejection), archive).to_string();
        let detail_position = message.find("RPC 500").unwrap();
        let retry_position = message.find("Originals saved in").unwrap();
        assert!(detail_position < retry_position);
        assert!(message.contains("final send, RPC 500, telegram_error"));

        let legacy = reply_error_fields(Some("untrusted raw value"), None, None);
        let legacy_message = retryable_reply_error(anyhow::Error::new(legacy), archive).to_string();
        assert!(legacy_message.contains("unknown_error"));
        assert!(!legacy_message.contains("untrusted raw value"));
    }

    #[test]
    fn short_queue_reply_detail_keeps_phase_code_and_unstructured_failure() {
        let archive = Path::new("/archive/with/a/long/path/to/the/original/files");
        let auth = reply_error_fields(
            Some("telegram_error"),
            Some("auth"),
            Some(&serde_json::json!({"kind":"network_error"})),
        );
        let duplicate = ReplyFailureInfo::from_wire(
            Some("delivery_unknown"),
            Some("final_send"),
            Some(&serde_json::json!({"kind":"random_id_duplicate", "rpc_code":500})),
        );
        let mut task = TaskRecord::new(
            "social-queue-diagnostic".into(),
            1,
            1,
            123456789,
            Some(123456789),
            0,
            JobRequest::Social {
                url: "https://x.com/example/status/123".into(),
            },
        );
        task.status = crate::queue::TaskStatus::Failed;
        for (message, short_detail) in [
            (
                retryable_reply_error(auth.into(), archive).to_string(),
                "Telegram MTProto attachment: authentication, network error",
            ),
            (
                unconfirmed_delivery_message(1, Some(&duplicate), archive),
                "Telegram MTProto attachment: final send, duplicate random ID, RPC 500",
            ),
            (
                retryable_reply_error(
                    anyhow!("No verified result from the Telegram MTProto sender"),
                    archive,
                )
                .to_string(),
                "No verified result from the Telegram MTProto sender",
            ),
        ] {
            task.error = Some(message);
            let detail = crate::queue_task_detail_notice(&task).unwrap();
            assert!(detail.contains(short_detail), "{detail}");
        }

        let busy = reply_error_fields(Some("session_busy"), Some("auth"), None);
        task.error = Some(retryable_reply_error(busy.into(), archive).to_string());
        let detail = crate::queue_task_detail_notice(&task).unwrap();
        assert!(
            detail.starts_with("Telegram MTProto attachment: authentication, session busy"),
            "{detail}"
        );
    }

    #[test]
    fn reply_error_preserves_too_large_classification() {
        assert_eq!(
            reply_error_fields(Some("file_too_large"), None, None),
            ReplyRejection::TooLarge
        );

        let too_large = anyhow::Error::new(ReplyRejection::TooLarge).context("retry notice");
        assert_eq!(
            too_large.downcast_ref::<ReplyRejection>(),
            Some(&ReplyRejection::TooLarge)
        );

        let delivery_unknown = anyhow::Error::new(reply_error_fields(
            Some("delivery_unknown"),
            Some("final_send"),
            None,
        ))
        .context("retry notice");
        assert!(
            delivery_unknown
                .downcast_ref::<ReplyRejection>()
                .is_some_and(ReplyRejection::is_delivery_unknown)
        );
    }

    #[test]
    fn story_archive_recovers_more_files_than_an_ordinary_social_job() {
        let directory = tempfile::tempdir().unwrap();
        let root = RootedFs::new(directory.path()).unwrap();
        let count = MAX_FILES + 1;
        for (name, url, expected) in [
            (
                "stories",
                "https://www.instagram.com/stories/example/",
                true,
            ),
            ("post", "https://www.instagram.com/p/example/", false),
        ] {
            let archive = root.logical_root_path().join(name);
            root.create_dir(&archive, 0o700).unwrap();
            let task = TaskRecord::new(
                name.into(),
                100,
                23,
                123,
                Some(123),
                0,
                JobRequest::Social { url: url.into() },
            );
            let originals = Originals {
                version: SINGLE_REPLY_MANIFEST_VERSION,
                chat_id: task.chat_id,
                message_id: task.message_id,
                url: url.into(),
                files: (1..=count)
                    .map(|index| Original {
                        name: format!("{index:03}.jpg"),
                        sha256: "a".repeat(64),
                    })
                    .collect(),
                previews: Vec::new(),
                preview_diagnostics: Vec::new(),
            };
            let body = serde_json::to_vec(&originals).unwrap();
            root.create_new_bound_file(&archive.join(MANIFEST), &body, 0o600)
                .unwrap();
            let result = load_originals(&root, &archive, &task, url);
            if expected {
                assert_eq!(result.unwrap().files.len(), count);
            } else {
                assert!(result.is_err());
            }
        }
    }
}
