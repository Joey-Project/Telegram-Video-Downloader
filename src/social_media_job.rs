//! Publish original social media before sending it back to the Telegram message.

use crate::config::AppConfig;
use crate::downloader::{JobProgressSender, JobReport, send_progress};
use crate::queue::TaskRecord;
use crate::safe_fs::{EntryIdentity, RootedFs};
use crate::social_media::{is_instagram_post, max_files_for_url};
use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

pub(crate) const STAGING_DIR: &str = ".telegram-video-downloader-social-staging";
const ARCHIVE_DIR: &str = ".telegram-video-downloader-social";
const MANIFEST: &str = ".telegram-video-downloader-social-originals.json";
const SINGLE_REPLY_MANIFEST_VERSION: u32 = 1;
const INSTAGRAM_ALBUM_MANIFEST_VERSION: u32 = 2;
const PREVIEW_DIR: &str = ".instagram-previews";
const MAX_INSTAGRAM_METADATA: usize = 256 * 1024;
const MAX_MANIFEST: usize = 32 * 1024;
const MAX_HELPER_RESPONSE: usize = 1024;
const MAX_ALBUM_FILES: usize = 10;
const MAX_ALBUM_RECEIPT: usize = 512;
const REPLY_TIMEOUT: Duration = Duration::from_secs(31 * 60);
const REPLY_HELPER: &str = include_str!("../scripts/social_media_reply.py");

#[derive(Debug, Deserialize, Serialize)]
struct Originals {
    version: u32,
    chat_id: i64,
    message_id: i64,
    url: String,
    files: Vec<Original>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    previews: Vec<Preview>,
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
    let root = RootedFs::new(config.video_storage_root())?;
    let archive = archive_path(config, task)?;
    let originals = if root.entry_identity_if_parent_exists(&archive)?.is_some() {
        load_originals(&root, &archive, task, url)?
    } else {
        send_progress(progress, "Downloading original media on the Mac".into());
        download_and_publish(config, &root, &archive, task, url).await?
    };

    // Preserve the original delivery mode across retries, including v1 archives
    // whose standalone sends may have reached Telegram without a local receipt.
    if originals.version == INSTAGRAM_ALBUM_MANIFEST_VERSION {
        return deliver_instagram_post(config, task, &root, &archive, &originals, progress).await;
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

async fn deliver_instagram_post(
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
                        category = rejection.category_label(),
                        phase = rejection.phase_label(),
                        diagnostic = rejection.diagnostic_label(),
                        rpc_code = ?rejection.rpc_code(),
                        "Telegram Instagram post attachment group failed"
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
    Ok(config.downloads.video_dir.join(ARCHIVE_DIR).join(&task.id))
}

async fn download_and_publish(
    config: &AppConfig,
    root: &RootedFs,
    archive: &Path,
    task: &TaskRecord,
    url: &str,
) -> Result<Originals> {
    let staging_root = root.logical_root_path().join(STAGING_DIR);
    root.create_dir(&staging_root, 0o700)?;
    private_directory_identity(root, &staging_root)?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let staging = staging_root.join(format!("{}-{}-{now}", task.id, task.generation));
    let staging_identity = root
        .create_dir(&staging, 0o700)?
        .context("Social download staging directory already exists")?;
    let files = crate::social_media::download(config, url, &staging).await?;
    ensure!(private_directory_identity(root, &staging)? == staging_identity);
    let worker_root = root.clone();
    let worker_staging = staging.clone();
    let maximum_files = max_files_for_url(url);
    let version = if is_instagram_post(url) {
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
    if originals.version == INSTAGRAM_ALBUM_MANIFEST_VERSION {
        let (mut previews, prefix) =
            prepare_instagram_previews(config, root, &staging, &originals).await?;
        for (index, original) in originals.files.iter_mut().enumerate() {
            rename_instagram_attachment(root, &staging, original, &prefix, index + 1, false)?;
        }
        for preview in &mut previews {
            rename_instagram_attachment(
                root,
                &staging.join(PREVIEW_DIR),
                &mut preview.file,
                &prefix,
                preview.item.unwrap_or(0),
                true,
            )?;
        }
        originals.previews = previews;
    }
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
    Ok(originals)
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
    file.validate_private_single_link(0o600)?;
    let stamp = file.content_stamp()?;
    ensure!(stamp.0 > 0, "Downloaded media is empty");
    let sha256 = hex_digest(&file.sha256()?);
    ensure!(
        stamp == file.content_stamp()?,
        "Downloaded media changed while hashing"
    );
    file.sync_all()?;
    Ok(Original {
        name: name.to_owned(),
        sha256,
    })
}

async fn prepare_instagram_previews(
    config: &AppConfig,
    root: &RootedFs,
    staging: &Path,
    originals: &Originals,
) -> Result<(Vec<Preview>, String)> {
    let files = originals
        .files
        .iter()
        .map(|file| staging.join(&file.name))
        .collect::<Vec<_>>();
    let mut sidecars = Vec::new();
    let mut author = None;
    let mut timestamp = None;
    for original in &originals.files {
        let path = staging.join(format!("{}.json", original.name));
        let Some(file) = root.open_bound_file(&path)? else {
            continue;
        };
        let policy = file.access_policy()?;
        ensure!(
            policy.owner == unsafe { libc::geteuid() } && policy.link_count == 1,
            "Instagram metadata sidecar is not exclusively owned by the bot user"
        );
        let entry = root.bind_entry(&path, false)?;
        sidecars.push((entry, file.identity()));
        if (author.is_none() || timestamp.is_none())
            && let Ok(bytes) = file.read_limited(MAX_INSTAGRAM_METADATA)
            && let Ok(metadata) = serde_json::from_slice::<serde_json::Value>(&bytes)
        {
            if author.is_none() {
                author = metadata
                    .get("username")
                    .and_then(serde_json::Value::as_str)
                    .filter(|username| {
                        !username.is_empty()
                            && username.len() <= 30
                            && !username.starts_with('.')
                            && username.bytes().all(|byte| {
                                byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_')
                            })
                    })
                    .map(str::to_owned);
            }
            if timestamp.is_none() {
                timestamp = ["post_date", "date"].into_iter().find_map(|field| {
                    metadata
                        .get(field)
                        .and_then(serde_json::Value::as_str)
                        .and_then(instagram_filename_time)
                });
            }
        }
    }
    let shortcode = originals
        .url
        .strip_prefix("https://www.instagram.com/p/")
        .and_then(|path| path.strip_suffix('/'))
        .filter(|code| {
            !code.is_empty()
                && code.len() <= 90
                && code
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        })
        .context("Invalid canonical Instagram post URL")?;
    let username = author.as_deref().unwrap_or("instagram");
    let prefix = match timestamp {
        Some(time) => format!("{username}_{time}_{shortcode}"),
        None => format!("{username}_{shortcode}"),
    };
    if sidecars.is_empty() {
        return Ok((Vec::new(), prefix));
    }

    let avatar = if let Some(author) = author {
        instagram_preview_avatar(config, &author).await
    } else {
        None
    };
    let output = staging.join(PREVIEW_DIR);
    let output_identity = root
        .create_dir(&output, 0o700)?
        .context("Instagram preview directory already exists")?;
    let result = crate::social_media::render_instagram_preview(
        config,
        staging,
        &output,
        &files,
        avatar.as_ref().map(|(_, path)| path.as_path()),
    )
    .await;
    // gallery-dl's sidecars may contain temporary CDN URLs. Only the rendered cards
    // and their hashes belong in the published archive.
    for (entry, identity) in sidecars {
        root.remove_bound_file_if_identity(&entry, identity)?;
    }
    let result = match result {
        Ok(()) => {
            let worker_root = root.clone();
            let worker_output = output.clone();
            let original_count = originals.files.len();
            tokio::task::spawn_blocking(move || {
                collect_instagram_previews(&worker_root, &worker_output, original_count)
            })
            .await
            .context("Instagram preview verification worker failed")?
        }
        Err(error) => Err(error),
    };
    match result {
        Ok(previews) => Ok((previews, prefix)),
        Err(_) => {
            tracing::warn!(
                "Instagram preview could not be generated; original files will still be delivered"
            );
            let output_entry = root.bind_entry(&output, false)?;
            root.remove_bound_tree_if_identity(&output_entry, output_identity)?;
            Ok((Vec::new(), prefix))
        }
    }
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

async fn instagram_preview_avatar(
    config: &AppConfig,
    username: &str,
) -> Option<(tempfile::TempDir, PathBuf)> {
    let url = crate::social_media::canonicalize_url(&format!(
        "https://www.instagram.com/{username}/avatar/"
    ))?;
    let directory = tempfile::tempdir().ok()?;
    let files = tokio::time::timeout(
        Duration::from_secs(15),
        crate::social_media::download(config, &url, directory.path()),
    )
    .await
    .ok()?
    .ok()?;
    let [file] = <[PathBuf; 1]>::try_from(files).ok()?;
    Some((directory, file))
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
    ensure!(
        cards.contains_key(&None),
        "Instagram post preview is missing"
    );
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
    let is_album = originals.version == INSTAGRAM_ALBUM_MANIFEST_VERSION && is_instagram_post(url);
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
                && originals.previews[0].item.is_none()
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
    let root = RootedFs::new(config.video_storage_root())?;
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
        crate::music_transfer::expected_python_path()?,
        crate::music_transfer::expected_credentials_path()?,
    );
    #[cfg(test)]
    let (python, credentials_path) = (
        _config.music.helper_python.clone(),
        _config.music.credentials_path.clone(),
    );
    ensure!(
        python.is_file(),
        "The private Telegram Python runtime is unavailable"
    );
    Ok((python, credentials_path))
}

async fn call_reply_helper(
    python: &Path,
    request: &impl Serialize,
    timeout: Duration,
) -> Result<()> {
    let mut child = tokio::process::Command::new(python)
        .args(["-I", "-c", REPLY_HELPER])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("Could not start the private Telegram file sender")?;
    let mut input = child
        .stdin
        .take()
        .context("Telegram sender stdin unavailable")?;
    let output = child
        .stdout
        .take()
        .context("Telegram sender stdout unavailable")?;
    let mut bytes = serde_json::to_vec(request)?;
    bytes.push(b'\n');
    let response = tokio::time::timeout(timeout, async {
        input.write_all(&bytes).await?;
        drop(input);
        let mut response = Vec::new();
        output
            .take((MAX_HELPER_RESPONSE + 1) as u64)
            .read_to_end(&mut response)
            .await?;
        if response.len() > MAX_HELPER_RESPONSE {
            bail!("Private Telegram file sender exceeded its response limit");
        }
        let status = child.wait().await?;
        let response: ReplyResponse = serde_json::from_slice(&response)
            .map_err(|_| anyhow!("No verified result from the private Telegram file sender"))?;
        if !status.success() || !response.ok {
            return Err(reply_error(&response).into());
        }
        Ok(())
    })
    .await;
    response.context("Telegram original-file upload timed out")?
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
        parts.push(self.category.to_owned());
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
                "Telegram attachment: {}. Telegram did not confirm whether the original file was delivered",
                info.safe_summary()
            ),
            Self::Other(message, info) => {
                write!(
                    formatter,
                    "Telegram attachment: {}. {message}",
                    info.safe_summary()
                )
            }
        }
    }
}

impl std::error::Error for ReplyRejection {}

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
        .map(|info| format!("Telegram attachment: {}. ", info.safe_summary()))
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
        .map(|info| format!("Telegram attachment: {}. ", info.safe_summary()))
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

    #[test]
    fn reply_diagnostics_are_allowlisted_and_keep_legacy_categories() {
        let legacy: ReplyResponse =
            serde_json::from_str(r#"{"ok":false,"error":"delivery_unknown"}"#).unwrap();
        let rejection = reply_error(&legacy);
        assert!(rejection.is_delivery_unknown());
        assert_eq!(
            rejection.to_string(),
            "Telegram attachment: delivery_unknown. Telegram did not confirm whether the original file was delivered"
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
                "authentication, network error",
            ),
            (
                unconfirmed_delivery_message(1, Some(&duplicate), archive),
                "final send, duplicate random ID, RPC 500",
            ),
            (
                retryable_reply_error(
                    anyhow!("No verified result from the private Telegram file sender"),
                    archive,
                )
                .to_string(),
                "No verified result from the private Telegram file sender",
            ),
        ] {
            task.error = Some(message);
            let detail = crate::queue_task_detail_notice(&task).unwrap();
            assert!(detail.contains(short_detail), "{detail}");
        }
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
