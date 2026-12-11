//! Discovery, source verification and publication for one joined Bilibili BV.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;

use anyhow::{Context, Result, bail, ensure};
use sha2::{Digest, Sha256};

use super::*;
use crate::bilibili_join_metadata::{JoinMetadata, JoinPart, JoinSidecar, parse_nfo, render_nfo};
use crate::bilibili_join_mux::{JoinMuxPart, mux_parts};
use crate::downloader::BilibiliJoinStaging;
use crate::library::{LibraryItem, PhysicalItemIdentity, Presence};
use crate::safe_fs::{BoundFile, EntryIdentity, RootedFs};

const MAX_PARTS: usize = 500;
const MAX_METADATA_BYTES: usize = 1024 * 1024;
const MAX_ATTACHMENTS_PER_PART: usize = 32;
const MAX_TOTAL_SUBTITLE_BYTES: u64 = 128 * 1024 * 1024;

#[derive(Debug)]
struct Page {
    cid: u64,
    title: String,
}

struct SourceVideo {
    bvid: String,
    title: String,
    pages: Vec<Page>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PartIdentity {
    bvid: String,
    cid: u64,
}

enum Selection {
    LibraryItems(Vec<String>),
    Download {
        bvid: String,
        published_paths: BTreeSet<PathBuf>,
    },
}

struct Run {
    path: PathBuf,
    part_count: usize,
    reused: bool,
    combined_warning: Option<String>,
}

impl Run {
    fn filename(&self) -> String {
        self.path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "Joined video.mkv".into())
    }

    fn message(&self) -> String {
        let mut message = if self.reused {
            format!("Joined video already exists ({} parts).", self.part_count)
        } else {
            format!("Joined {} parts without transcoding.", self.part_count)
        };
        if let Some(warning) = &self.combined_warning {
            message.push(' ');
            message.push_str(&truncate_utf16_units(
                &sanitize_queue_display_text(&redact_sensitive_text(warning)),
                390,
            ));
        }
        message
    }
}

fn is_bvid(value: &str) -> bool {
    value.len() == 12
        && value.starts_with("BV")
        && value.bytes().all(|byte| byte.is_ascii_alphanumeric())
}

fn part_identity(source_ids: &[String]) -> Option<PartIdentity> {
    let mut bvids = source_ids.iter().filter(|id| is_bvid(id));
    let bvid = bvids.next()?.to_owned();
    if bvids.any(|other| *other != bvid) {
        return None;
    }
    let mut cids = source_ids.iter().filter_map(|id| {
        id.strip_prefix("cid")
            .and_then(|cid| cid.parse::<u64>().ok())
            .filter(|cid| *cid != 0)
    });
    let cid = cids.next()?;
    (!cids.any(|other| other != cid)).then_some(PartIdentity { bvid, cid })
}

fn read_nfo(root: &RootedFs, path: &Path) -> Result<String> {
    let file = root.open_bound_file(path)?.context("NFO is missing")?;
    String::from_utf8(file.read_limited(MAX_METADATA_BYTES)?).context("NFO is not UTF-8")
}

fn identify(root: &RootedFs, item: &LibraryItem) -> Result<PartIdentity> {
    ensure!(
        item.presence == Presence::Present,
        "A selected part is missing from this library."
    );
    let nfo_path = item
        .authoritative_nfo_path
        .as_ref()
        .context("A selected part has no source NFO.")?;
    let content = read_nfo(root, &root.logical_root_path().join(nfo_path))?;
    ensure!(
        parse_nfo(&content)?.is_none(),
        "Select the original Bilibili parts to create a join."
    );
    part_identity(&crate::file_manager::nfo_source_ids(&content))
        .context("A selected part has no unambiguous Bilibili BV and CID.")
}

fn selected_items(
    root: &RootedFs,
    snapshot: &LibrarySnapshot,
    selection: &Selection,
) -> Result<(String, BTreeMap<u64, String>)> {
    let ids = match selection {
        Selection::LibraryItems(ids) => ids,
        Selection::Download { bvid, .. } => return Ok((bvid.clone(), BTreeMap::new())),
    };
    let mut bvid = None;
    let mut preferred = BTreeMap::new();
    for id in ids {
        let item = snapshot
            .items
            .iter()
            .find(|item| &item.id == id)
            .context("A selected part is no longer available. Refresh the library.")?;
        let identity = identify(root, item)?;
        ensure!(
            bvid.get_or_insert(identity.bvid.clone()) == &identity.bvid,
            "Select parts belonging to one Bilibili BV."
        );
        ensure!(
            preferred.insert(identity.cid, id.clone()).is_none(),
            "Select one copy of each Bilibili part."
        );
    }
    Ok((bvid.context("Select a Bilibili part.")?, preferred))
}

async fn resolve_pages(config: &AppConfig, bvid: &str) -> Result<SourceVideo> {
    ensure!(is_bvid(bvid), "Invalid Bilibili BV identifier.");
    downloader::sync_bilibili_rust_credentials(config).await?;
    let client = downloader::load_bilibili_client_for_metadata(config).await?;
    let url = format!("https://www.bilibili.com/video/{bvid}");
    let resolved = tokio::time::timeout(
        Duration::from_secs(45),
        client.resolve_input(&url, Some(bbdown_core::Selection::All)),
    )
    .await
    .context("Timed out looking up the complete Bilibili page list.")?
    .context("Could not verify the complete Bilibili page list.")?;
    let bbdown_core::ResolvedContent::Video(mut video) = resolved else {
        bail!("Only parts of one Bilibili BV can be joined.");
    };
    ensure!(
        video.bvid.as_deref() == Some(bvid) && (2..=MAX_PARTS).contains(&video.pages.len()),
        "The Bilibili video does not have a verifiable list of 2–{MAX_PARTS} parts."
    );
    video.pages.sort_by_key(|page| page.index);
    let mut cids = HashSet::new();
    let mut pages = Vec::with_capacity(video.pages.len());
    for (index, page) in video.pages.into_iter().enumerate() {
        ensure!(
            page.index as usize == index + 1
                && page.cid > 0
                && page.epid.is_none()
                && cids.insert(page.cid),
            "Bilibili returned an incomplete or ambiguous page list."
        );
        pages.push(Page {
            cid: page.cid,
            title: if page.title.trim().is_empty() {
                format!("P{:03}", index + 1)
            } else {
                sanitize_queue_display_text(&page.title)
            },
        });
    }
    Ok(SourceVideo {
        bvid: bvid.to_owned(),
        title: sanitize_queue_display_text(&video.title),
        pages,
    })
}

fn locate_parts<'a>(
    root: &RootedFs,
    snapshot: &'a LibrarySnapshot,
    selection: &Selection,
    bvid: &str,
    preferred: &BTreeMap<u64, String>,
    pages: &[Page],
) -> Result<Vec<&'a LibraryItem>> {
    let expected: HashSet<_> = pages.iter().map(|page| page.cid).collect();
    ensure!(
        preferred.keys().all(|cid| expected.contains(cid)),
        "A selected part does not belong to Bilibili's current page list."
    );
    let mut by_cid = BTreeMap::<u64, Vec<&LibraryItem>>::new();
    for item in &snapshot.items {
        if item.presence != Presence::Present
            || !item.source_ids.iter().any(|id| id == bvid)
            || !matches!(
                Path::new(&item.relative_path)
                    .extension()
                    .and_then(OsStr::to_str),
                Some("mp4" | "mkv" | "MP4" | "MKV")
            )
        {
            continue;
        }
        if let Ok(identity) = identify(root, item)
            && identity.bvid == bvid
            && expected.contains(&identity.cid)
        {
            by_cid.entry(identity.cid).or_default().push(item);
        }
    }
    let mut missing = Vec::new();
    let mut ambiguous = Vec::new();
    let mut result = Vec::with_capacity(pages.len());
    for (index, page) in pages.iter().enumerate() {
        let empty = Vec::new();
        let options = by_cid.get(&page.cid).unwrap_or(&empty);
        let preferred_id = preferred.get(&page.cid);
        let mut chosen = options.iter().copied().filter(|item| {
            if let Some(id) = preferred_id {
                return &item.id == id;
            }
            if let Selection::Download {
                published_paths, ..
            } = selection
                && options
                    .iter()
                    .any(|item| published_paths.contains(Path::new(&item.relative_path)))
            {
                return published_paths.contains(Path::new(&item.relative_path));
            }
            true
        });
        match (chosen.next(), chosen.next()) {
            (Some(item), None) => result.push(item),
            (None, _) => missing.push(format!("P{:03}", index + 1)),
            _ => ambiguous.push(format!("P{:03}", index + 1)),
        }
    }
    ensure!(
        missing.is_empty() && ambiguous.is_empty(),
        "{}{}",
        parts_problem("Missing or unverified parts", &missing),
        parts_problem("Select one copy in /file for", &ambiguous)
    );
    Ok(result)
}

fn parts_problem(label: &str, parts: &[String]) -> String {
    if parts.is_empty() {
        return String::new();
    }
    let shown = parts.len().min(15);
    let extra = if shown < parts.len() {
        format!(" and {} more", parts.len() - shown)
    } else {
        String::new()
    };
    format!("{label}: {}{extra}. ", parts[..shown].join(", "))
}

#[derive(Debug, PartialEq, Eq)]
struct ContentStat {
    bytes: u64,
    modified: (i64, i64),
    // A same-size write may restore mtime. Capture ctime after our own hard-link
    // creation and compare only the file's metadata, independent of directory churn.
    changed: (i64, i64),
}

fn content_stat(file: &std::fs::File) -> Result<ContentStat> {
    let info = file.metadata()?;
    Ok(ContentStat {
        bytes: info.len(),
        modified: (info.mtime(), info.mtime_nsec()),
        changed: (info.ctime(), info.ctime_nsec()),
    })
}

fn hash_file(file: &BoundFile) -> Result<(String, ContentStat)> {
    let mut reader = file.duplicate_std_file()?;
    reader.seek(SeekFrom::Start(0))?;
    let before = content_stat(&reader)?;
    let mut digest = Sha256::new();
    let mut buf = vec![0; 1024 * 1024];
    loop {
        let count = reader.read(&mut buf)?;
        if count == 0 {
            break;
        }
        digest.update(&buf[..count]);
    }
    ensure!(
        before == content_stat(&reader)?,
        "A file changed while it was being verified."
    );
    Ok((format!("{:x}", digest.finalize()), before))
}

struct SourceProof {
    source: PathBuf,
    staged: PathBuf,
    source_id: EntryIdentity,
    staged_id: EntryIdentity,
    source_stat: ContentStat,
    staged_stat: ContentStat,
}

impl SourceProof {
    fn validate(&self, root: &RootedFs) -> Result<()> {
        for (path, identity, stat) in [
            (&self.source, self.source_id, &self.source_stat),
            (&self.staged, self.staged_id, &self.staged_stat),
        ] {
            let entry = root.bind_entry(path, false)?;
            let file = root
                .open_bound_file_if_identity(&entry, identity)
                .context("A source file changed or moved while joining.")?;
            ensure!(
                &content_stat(&file.duplicate_std_file()?)? == stat,
                "A source file changed while joining."
            );
        }
        Ok(())
    }
}

fn stage_input(
    root: &RootedFs,
    relative: &str,
    staged: &Path,
    expected_media: Option<PhysicalItemIdentity>,
    recipe: &mut Sha256,
) -> Result<SourceProof> {
    crate::file_manager::validate_not_private_downloader_path(root, Path::new(relative))?;
    let source = root.logical_root_path().join(relative);
    let entry = root.bind_entry(&source, false)?;
    let file = root
        .open_bound_file(&source)?
        .context("A source file is missing.")?;
    if let Some(expected_media) = expected_media {
        ensure!(
            file.physical_identity()? == expected_media,
            "A selected Bilibili part changed since the library scan. Refresh and select it again."
        );
    }
    let source_id = file.identity();
    let target = root.bind_entry(staged, false)?;
    let mut reader = file.duplicate_std_file()?;
    // Adding a link changes ctime. Copy already-linked files so a second
    // selected name for that inode cannot invalidate an earlier input proof.
    let mut linked = false;
    if reader.metadata()?.nlink() == 1 {
        match root.hard_link_via_bound_parents_noreplace_if_identity(&entry, &target, source_id) {
            Ok(()) => linked = true,
            Err(error)
                if error.chain().any(|cause| {
                    cause.downcast_ref::<std::io::Error>().is_some_and(|io| {
                        matches!(
                            io.raw_os_error(),
                            Some(libc::ENOTSUP | libc::EXDEV | libc::EPERM)
                        )
                    })
                }) => {}
            Err(error) => {
                return Err(error.context("Could not stage a verified local source file."));
            }
        }
    }
    let staged_id = if linked {
        source_id
    } else {
        // Some provider volumes reject hard links. Copy from the bound input
        // descriptor into an exclusive private file, then verify both bytes.
        let original = content_stat(&reader)?;
        crate::disk_space::ensure_disk_space(root, original.bytes, "staging Bilibili join inputs")?;
        let identity = root.create_migration_staging_file(staged)?;
        let output = root.open_bound_file_read_write_if_identity(&target, identity)?;
        let mut writer = output.duplicate_std_file()?;
        let copied = std::io::copy(&mut reader.by_ref().take(original.bytes), &mut writer)?;
        writer.sync_all()?;
        ensure!(
            copied == original.bytes && original == content_stat(&reader)?,
            "A source file changed while staging it for the join."
        );
        identity
    };
    let (hash, source_stat) = hash_file(&file)?;
    let staged_file = root.open_bound_file_if_identity(&target, staged_id)?;
    let staged_stat = if staged_id == source_id {
        content_stat(&staged_file.duplicate_std_file()?)?
    } else {
        let (staged_hash, staged_stat) = hash_file(&staged_file)?;
        ensure!(
            hash == staged_hash,
            "Staged join bytes differ from the source."
        );
        staged_stat
    };
    ensure!(source_stat.bytes > 0, "A source file is empty.");
    recipe.update(hash.as_bytes());
    Ok(SourceProof {
        source,
        staged: staged.to_owned(),
        source_id,
        staged_id,
        source_stat,
        staged_stat,
    })
}

fn has_generated_danmaku_header(root: &RootedFs, relative: &str) -> Result<bool> {
    crate::file_manager::validate_not_private_downloader_path(root, Path::new(relative))?;
    let path = root.logical_root_path().join(relative);
    let file = root
        .open_bound_file(&path)?
        .context("An ASS attachment is missing.")?;
    let mut head = Vec::with_capacity(4096);
    file.duplicate_std_file()?
        .take(4096)
        .read_to_end(&mut head)?;
    Ok(String::from_utf8_lossy(&head)
        .lines()
        .any(|line| line.starts_with("; TelegramVideoDownloader Danmaku XML ")))
}

struct Prepared {
    parts: Vec<JoinMuxPart>,
    proofs: Vec<SourceProof>,
    recipe: String,
    final_dir: PathBuf,
    bytes: u64,
}

fn prepare(
    root: &RootedFs,
    staging: &Path,
    selection: &Selection,
    snapshot: &LibrarySnapshot,
    preferred: &BTreeMap<u64, String>,
    video: &SourceVideo,
    danmaku_config: &crate::config::BilibiliDanmakuConfig,
) -> Result<Prepared> {
    let bvid = video.bvid.as_str();
    let items = locate_parts(root, snapshot, selection, bvid, preferred, &video.pages)?;
    let mut recipe = Sha256::new();
    recipe.update(b"telegram-video-downloader:bilibili-join:v1\0");
    recipe.update(bvid.as_bytes());
    let final_dir = root.logical_root_path().join(
        Path::new(&items[0].relative_path)
            .parent()
            .context("The first part has no media directory.")?,
    );
    let mut parts = Vec::with_capacity(items.len());
    let mut proofs = Vec::new();
    let mut bytes = 0_u64;
    let mut subtitle_bytes = 0_u64;
    for (index, (item, page)) in items.into_iter().zip(&video.pages).enumerate() {
        let dirname = staging.join(format!("inputs-{index:04}"));
        root.create_dir(&dirname, 0o700)?
            .context("Join input directory already exists.")?;
        recipe.update(page.cid.to_le_bytes());
        recipe.update((page.title.len() as u64).to_le_bytes());
        recipe.update(page.title.as_bytes());
        let ext = Path::new(&item.relative_path)
            .extension()
            .and_then(OsStr::to_str)
            .context("Missing source file extension.")?
            .to_ascii_lowercase();
        let media = dirname.join(format!("source.{ext}"));
        recipe.update(b"media\0");
        let expected_media = item.physical_identity.context(
            "The selected Bilibili part has no current file identity. Refresh the library.",
        )?;
        let media_proof = stage_input(
            root,
            &item.relative_path,
            &media,
            Some(expected_media),
            &mut recipe,
        )?;
        bytes = bytes
            .checked_add(media_proof.source_stat.bytes)
            .context("Join output is too large.")?;
        proofs.push(media_proof);
        let source_nfo = item
            .authoritative_nfo_path
            .as_deref()
            .context("The verified part NFO is missing.")?;
        let staged_nfo = dirname.join("source.nfo");
        // The NFO authorizes the page mapping, but edits to non-identity metadata
        // should not create a new media variant or invalidate a prior join.
        let nfo_proof = stage_input(root, source_nfo, &staged_nfo, None, &mut Sha256::new())?;
        let nfo = read_nfo(root, &staged_nfo)?;
        ensure!(
            parse_nfo(&nfo)?.is_none()
                && part_identity(&crate::file_manager::nfo_source_ids(&nfo))
                    .is_some_and(|identity| identity.bvid == bvid && identity.cid == page.cid),
            "The source NFO changed during join preparation."
        );
        proofs.push(nfo_proof);
        let mut attachments: Vec<_> = item.attachments.iter().collect();
        attachments.sort_by(|a, b| a.relative_path.cmp(&b.relative_path));
        let mut subtitles = Vec::new();
        let mut danmaku = Vec::new();
        let mut raw_danmaku = Vec::new();
        let source_stem = Path::new(&item.relative_path)
            .file_stem()
            .and_then(OsStr::to_str)
            .context("Bilibili part has no media basename.")?
            .to_ascii_lowercase();
        for attachment in attachments {
            let path = Path::new(&attachment.relative_path);
            let Some(name) = path.file_name().and_then(OsStr::to_str) else {
                continue;
            };
            let lower = name.to_ascii_lowercase();
            if lower.ends_with(".xml")
                && (attachment.kind == "danmaku"
                    || lower == "danmaku.xml"
                    || lower.ends_with(".danmaku.xml")
                    || lower.strip_suffix(".xml") == Some(source_stem.as_str()))
            {
                raw_danmaku.push(attachment);
            }
            let is_danmaku = lower.ends_with(".ass")
                && (attachment.kind == "danmaku"
                    || lower == "danmaku.ass"
                    || lower.ends_with(".danmaku.ass")
                    || has_generated_danmaku_header(root, &attachment.relative_path)?);
            let is_subtitle = attachment.kind == "subtitle"
                && matches!(lower.rsplit('.').next(), Some("srt" | "vtt" | "ass"));
            if !is_subtitle && !is_danmaku {
                continue;
            }
            ensure!(
                subtitles.len() + danmaku.len() < MAX_ATTACHMENTS_PER_PART,
                "A part has too many subtitle attachments."
            );
            let destination = dirname.join(name);
            recipe.update(if is_danmaku {
                b"danmaku\0".as_slice()
            } else {
                b"subtitle\0".as_slice()
            });
            recipe.update((name.len() as u64).to_le_bytes());
            recipe.update(name.as_bytes());
            let proof = stage_input(
                root,
                &attachment.relative_path,
                &destination,
                None,
                &mut recipe,
            )?;
            subtitle_bytes = subtitle_bytes.saturating_add(proof.source_stat.bytes);
            ensure!(
                subtitle_bytes <= MAX_TOTAL_SUBTITLE_BYTES,
                "This join exceeds the total subtitle and danmaku size limit."
            );
            proofs.push(proof);
            if is_danmaku {
                danmaku.push(destination);
            } else {
                subtitles.push(destination);
            }
        }
        if danmaku.is_empty() && !raw_danmaku.is_empty() {
            ensure!(
                raw_danmaku.len() == 1,
                "P{:03} has multiple XML danmaku copies.",
                index + 1
            );
            let staged_xml = dirname.join("source-danmaku.xml");
            recipe.update(b"rendered-danmaku\0");
            proofs.push(stage_input(
                root,
                &raw_danmaku[0].relative_path,
                &staged_xml,
                None,
                &mut recipe,
            )?);
            let xml = root
                .open_bound_file(&staged_xml)?
                .context("Staged XML is missing.")?;
            let xml = String::from_utf8(xml.read_limited(16 * 1024 * 1024)?)
                .context("Danmaku XML is not UTF-8.")?;
            ensure!(
                !xml.contains("<!DOCTYPE") && !xml.contains("<!ENTITY"),
                "Danmaku XML declarations are unsupported."
            );
            let mut settings = danmaku_config.clone();
            settings.merge_window_ms = 0;
            let ass = crate::danmaku_rendering::render_grouped_ass(&xml, &settings).with_context(
                || format!("Could not render the XML danmaku for P{:03}.", index + 1),
            )?;
            subtitle_bytes = subtitle_bytes.saturating_add(ass.len() as u64);
            ensure!(
                subtitle_bytes <= MAX_TOTAL_SUBTITLE_BYTES,
                "This join exceeds the total subtitle and danmaku size limit."
            );
            recipe.update(Sha256::digest(ass.as_bytes()));
            let path = dirname.join("source-danmaku.ass");
            root.create_new_bound_file(&path, ass.as_bytes(), 0o600)?;
            danmaku.push(path);
        }
        parts.push(JoinMuxPart {
            media,
            title: page.title.clone(),
            subtitles,
            danmaku,
        });
    }
    Ok(Prepared {
        parts,
        proofs,
        recipe: format!("{:x}", recipe.finalize()),
        final_dir,
        bytes,
    })
}

fn existing_join(
    root: &RootedFs,
    preferred_directory: &Path,
    snapshot: &LibrarySnapshot,
    bvid: &str,
    recipe: &str,
    part_count: usize,
) -> Result<Option<Run>> {
    let indexed_directories = snapshot
        .items
        .iter()
        .filter(|item| {
            item.presence == Presence::Present
                && item.source_ids.iter().any(|id| id == bvid)
                && item.joined_parts.len() == part_count
        })
        .filter_map(|item| {
            Path::new(&item.relative_path)
                .parent()
                .map(|parent| root.logical_root_path().join(parent))
        });
    let mut checked = BTreeSet::new();
    let mut verification_error = None;
    for directory in std::iter::once(preferred_directory.to_owned()).chain(indexed_directories) {
        if !checked.insert(directory.clone()) {
            continue;
        }
        match downloader::existing_join_in_directory(root, &directory, bvid, recipe, part_count) {
            Ok(Some(path)) => {
                return Ok(Some(Run {
                    path,
                    part_count,
                    reused: true,
                    combined_warning: None,
                }));
            }
            Ok(None) => {}
            Err(error) => {
                verification_error.get_or_insert(error);
            }
        }
    }
    verification_error.map_or(Ok(None), Err)
}

fn library_snapshot(
    root: RootedFs,
    provider: Option<Arc<dyn crate::file_provider::QueueFileProvider>>,
) -> Result<LibrarySnapshot> {
    LibraryManager::open_with_bound_root(
        root,
        provider.unwrap_or_else(crate::file_provider::platform_queue_file_provider),
        None,
    )?
    .scan(&[])
}

async fn execute(
    context: &BotContext,
    root: RootedFs,
    snapshot: LibrarySnapshot,
    selection: Selection,
    progress: Option<mpsc::UnboundedSender<&'static str>>,
    publication_allowed: impl FnOnce() -> Result<()> + Send + 'static,
) -> Result<Run> {
    let report = |stage| {
        if let Some(sender) = &progress {
            let _ = sender.send(stage);
        }
    };
    let (bvid, preferred) = selected_items(&root, &snapshot, &selection)?;
    let video = resolve_pages(&context.config, &bvid).await?;
    report("Verifying the local parts…");
    let staging = BilibiliJoinStaging::open(&root).await?;
    let staging_path = staging.path().to_owned();
    let danmaku_config = context.config.bilibili.danmaku.clone();
    let (staging, prepared, video, existing) = {
        let (root, bvid) = (root.clone(), bvid.clone());
        tokio::task::spawn_blocking(move || {
            let prepared = prepare(
                &root,
                &staging_path,
                &selection,
                &snapshot,
                &preferred,
                &video,
                &danmaku_config,
            )?;
            let part_count = prepared.parts.len();
            let existing = existing_join(
                &root,
                &prepared.final_dir,
                &snapshot,
                &bvid,
                &prepared.recipe,
                part_count,
            )?;
            Ok::<_, anyhow::Error>((staging, prepared, video, existing))
        })
        .await??
    };
    if let Some(existing) = existing {
        return tokio::task::spawn_blocking(move || {
            for proof in &prepared.proofs {
                proof.validate(&root)?;
            }
            publication_allowed()?;
            staging.finish()?;
            Ok(existing)
        })
        .await?;
    }
    crate::disk_space::ensure_disk_space(&root, prepared.bytes, "Bilibili join")?;
    report("Copying media streams and aligning subtitles…");
    let result = mux_parts(&context.config, &prepared.parts, staging.path()).await?;
    report("Verifying and saving the joined video…");
    tokio::task::spawn_blocking(move || {
        ensure!(
            result.ranges.len() == video.pages.len(),
            "Missing joined chapter ranges."
        );
        for proof in &prepared.proofs {
            proof.validate(&root)?;
        }
        let file = root
            .open_bound_file(&result.output)?
            .context("Joined media is missing.")?;
        let (media_sha256, stat) = hash_file(&file)?;
        let title = if video.title.is_empty() {
            bvid.clone()
        } else {
            video.title.clone()
        };
        let mut metadata = JoinMetadata {
            bvid: bvid.clone(),
            title: title.clone(),
            inputs_sha256: prepared.recipe,
            media_bytes: stat.bytes,
            media_sha256,
            sidecars: Vec::new(),
            parts: video
                .pages
                .into_iter()
                .zip(result.ranges)
                .enumerate()
                .map(|(index, (page, (start_us, end_us)))| JoinPart {
                    cid: page.cid,
                    page: index as u32 + 1,
                    title: page.title,
                    start_us,
                    end_us,
                })
                .collect(),
        };
        let stem = crate::media_naming::standard_media_stem(
            &format!("{title} (Joined)"),
            None,
            // The paired NFO carries compound identity. A scalar filename
            // identity must never make this an ordinary overwrite target.
            None,
            None,
            None,
            186,
            "",
        )?;
        let staged_media = staging.path().join(format!("{stem}.mkv"));
        let staged_nfo = staged_media.with_extension("nfo");
        let origin = root.bind_entry(&result.output, false)?;
        let renamed = root.bind_entry(&staged_media, false)?;
        root.rename_via_bound_parents_noreplace_if_identity(&origin, &renamed, file.identity())?;
        let mut sidecars = Vec::new();
        let combined = result
            .combined_tracks
            .into_iter()
            .map(|track| (track, "subtitles-danmaku.", "ass"));
        let vtt = result
            .vtt_tracks
            .into_iter()
            .map(|track| (track, "", "vtt"));
        for (track, prefix, extension) in combined.chain(vtt) {
            ensure!(
                !track.key.is_empty()
                    && track.key.len() <= 32
                    && track
                        .key
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-'),
                "Invalid joined subtitle language."
            );
            let from = root.bind_entry(&track.path, false)?;
            let id = root
                .bound_entry_identity(&from)?
                .context("Joined subtitle sidecar was not generated.")?;
            let file = root.open_bound_file_if_identity(&from, id)?;
            let (sha256, stat) = hash_file(&file)?;
            let suffix = format!(".{prefix}{}.{extension}", track.key);
            let path = staging.path().join(format!("{stem}{suffix}"));
            let to = root.bind_entry(&path, false)?;
            root.rename_via_bound_parents_noreplace_if_identity(&from, &to, id)?;
            sidecars.push(path);
            metadata.sidecars.push(JoinSidecar {
                suffix,
                bytes: stat.bytes,
                sha256,
            });
        }
        root.create_new_bound_file(&staged_nfo, render_nfo(&metadata)?.as_bytes(), 0o600)?;
        publication_allowed()?;
        let path = staging.publish(
            &prepared.final_dir,
            &staged_media,
            &staged_nfo,
            &sidecars,
            &bvid,
        )?;
        Ok(Run {
            path,
            part_count: metadata.parts.len(),
            reused: false,
            combined_warning: result.combined_warning,
        })
    })
    .await?
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct CloudPayload {
    library_id: String,
    root_binding: String,
    item_ids: Vec<String>,
}

fn valid_selection(ids: &[String]) -> bool {
    !ids.is_empty()
        && ids.len() <= MAX_PARTS
        && ids.iter().collect::<HashSet<_>>().len() == ids.len()
        && ids.iter().all(|id| {
            !id.is_empty()
                && id.len() <= 256
                && id.trim() == id
                && !id.chars().any(char::is_control)
        })
}

pub(super) async fn dispatch_cloud(
    runtime: &CloudBotRuntime,
    request: &CloudRequest,
    library_id: &str,
    root_binding: &str,
) -> Result<CloudDispatchOutcome> {
    let payload: CloudPayload = serde_json::from_value(request.payload.clone())
        .context("Invalid Bilibili join request.")?;
    ensure!(
        payload.library_id == library_id
            && payload.root_binding == root_binding
            && valid_selection(&payload.item_ids),
        "Choose 1–{MAX_PARTS} unique items from the current library."
    );
    #[cfg(test)]
    let provider = runtime.test_file_provider.clone();
    #[cfg(not(test))]
    let provider = None;
    let epoch = Arc::clone(&runtime.epoch_fatal);
    let handle = tokio::runtime::Handle::current();
    let result = run_cloud_library_operation_with_snapshot_update_and_policy(
        runtime,
        "Bilibili join could not publish its library result",
        CloudLibraryFailurePolicy::PreserveAvailability,
        CloudLibraryAdmission::BilibiliJoin,
        Some((payload.library_id.clone(), payload.root_binding.clone())),
        move |context, inbox, root| {
            let root = root.context("Missing verified library root.")?;
            let manager = open_cloud_library_manager_with_bound_root(
                root.clone(),
                Arc::clone(&inbox),
                provider,
            )?;
            let snapshot = manager.scan(&queue_source_hints(&context)?)?;
            let queue = Arc::clone(&context.queue);
            let result = handle.block_on(execute(
                &context,
                root,
                snapshot,
                Selection::LibraryItems(payload.item_ids),
                None,
                move || {
                    ensure!(
                        !epoch.is_signaled(),
                        "Cloud library session changed during join."
                    );
                    queue.require_video_library_root_binding(
                        &payload.library_id,
                        &payload.root_binding,
                    )
                },
            ))?;
            let update = match queue_source_hints(&context).and_then(|hints| manager.scan(&hints)) {
                Ok(snapshot) => CloudLibrarySnapshotUpdate::Publish(snapshot),
                Err(error) => {
                    warn!(error = %redact_sensitive_text(&format!("{error:#}")),
                        "joined output was saved but the library rescan failed");
                    CloudLibrarySnapshotUpdate::PreserveWithWarning(
                        "Joined video was saved. Refresh the library to see it.".into(),
                    )
                }
            };
            Ok((result, update))
        },
    )
    .await?;
    Ok(CloudDispatchOutcome {
        status: InboxStatus::Completed,
        result: Some(serde_json::json!({
            "library_id": library_id,
            "root_binding": root_binding,
            "message": result.message(),
            "filename": result.filename(),
            "part_count": result.part_count,
        })),
        error: None,
        related_preview: None,
    })
}

pub(super) fn completed_bvid(record: &TaskRecord) -> Option<String> {
    let JobRequest::Bilibili {
        url,
        selection: Some(BilibiliSelection::All | BilibiliSelection::Missing),
    } = &record.job
    else {
        return None;
    };
    if record.status != TaskStatus::Completed {
        return None;
    }
    let plan = record.plan.as_ref()?;
    if !(2..=MAX_PARTS).contains(&plan.stable_media_ids.len()) {
        return None;
    }
    let mut ids = plan.stable_media_ids.iter().map(|id| {
        let (id, cid) = id.strip_prefix("bvid:")?.split_once(":cid:")?;
        let (cid, epid) = cid.split_once(":epid:")?;
        (is_bvid(id) && cid.parse::<u64>().is_ok_and(|cid| cid > 0) && epid == "none").then_some(id)
    });
    let bvid = ids.next()??;
    if !ids.all(|id| id == Some(bvid))
        || !matches!(Input::parse(url), Ok(Input::Bvid(_) | Input::Aid(_)))
    {
        return None;
    }
    Some(bvid.to_owned())
}

pub(super) fn button(task: &TaskRecord) -> InlineKeyboardMarkup {
    task_action_keyboard(&[(
        "Join all parts".into(),
        queue_callback_data("join", &task.id, task.generation),
    )])
}

pub(super) fn parse_callback(data: &str) -> Option<(String, u64)> {
    let (id, generation) = data.strip_prefix("q:j:")?.split_once(':')?;
    if id.is_empty()
        || data.len() > 64
        || !id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return None;
    }
    Some((id.to_owned(), u64::from_str_radix(generation, 16).ok()?))
}

fn task_matches_join(record: &TaskRecord, chat_id: i64, message_id: i64, user_id: i64) -> bool {
    record.chat_id == chat_id
        && record.status_message_id == Some(message_id)
        && record.submitter_user_id == Some(user_id)
        && completed_bvid(record).is_some()
}

static JOIN_MESSAGES: OnceLock<std::sync::Mutex<HashSet<(i64, i64)>>> = OnceLock::new();

struct ActiveMessage(i64, i64);

impl ActiveMessage {
    fn claim(chat_id: i64, message_id: i64) -> Option<Self> {
        let mut messages = JOIN_MESSAGES.get_or_init(Default::default).lock().ok()?;
        messages
            .insert((chat_id, message_id))
            .then(|| Self(chat_id, message_id))
    }
}

impl Drop for ActiveMessage {
    fn drop(&mut self) {
        if let Some(messages) = JOIN_MESSAGES.get()
            && let Ok(mut messages) = messages.lock()
        {
            messages.remove(&(self.0, self.1));
        }
    }
}

pub(super) async fn handle_callback(
    context: BotContext,
    callback_id: String,
    chat_id: i64,
    message_id: i64,
    user_id: i64,
    task_id: String,
    generation: u64,
) {
    let queue = Arc::clone(&context.queue);
    let outcome = {
        let id = task_id.clone();
        tokio::task::spawn_blocking(move || queue.get_if_generation(&id, generation)).await
    };
    let Ok(Ok(Some(task))) = outcome else {
        answer_callback_or_log(
            &context.telegram,
            callback_id,
            "Task is unavailable.".into(),
        )
        .await;
        return;
    };
    if !task_matches_join(&task, chat_id, message_id, user_id) {
        answer_callback_or_log(
            &context.telegram,
            callback_id,
            "This join button is no longer available.".into(),
        )
        .await;
        return;
    }
    let Some(active) = ActiveMessage::claim(chat_id, message_id) else {
        answer_callback_or_log(
            &context.telegram,
            callback_id,
            "This video is already being joined.".into(),
        )
        .await;
        return;
    };
    answer_callback_or_log(&context.telegram, callback_id, "Starting the join.".into()).await;
    tokio::spawn(async move {
        let _active = active;
        let telegram = &context.telegram;
        let bvid = completed_bvid(&task).expect("join eligibility checked");
        edit_task_message_with_keyboard_if_current(
            &context.queue,
            &task_id,
            generation,
            telegram,
            chat_id,
            message_id,
            format!("Download complete · {bvid}\nChecking and joining the parts…"),
            button(&task),
        )
        .await;
        let (progress, mut updates) = mpsc::unbounded_channel();
        let job = execute_for_task(&context, &task, bvid.clone(), progress);
        tokio::pin!(job);
        let result = loop {
            tokio::select! {
                result = &mut job => break result,
                Some(stage) = updates.recv() => {
                    edit_task_message_with_keyboard_if_current(
                        &context.queue, &task_id, generation, telegram, chat_id, message_id,
                        format!("Download complete · {bvid}\n{stage}"),
                        button(&task),
                    ).await;
                }
            }
        };
        let message = match result {
            Ok(result) => format!("{}\nSaved: {}", result.message(), result.filename()),
            Err(error) => format!(
                "Download complete · {bvid}\nCould not join: {}",
                truncate(&redact_sensitive_text(&format!("{error:#}"))),
            ),
        };
        edit_task_message_with_keyboard_if_current(
            &context.queue,
            &task_id,
            generation,
            telegram,
            chat_id,
            message_id,
            message,
            episode_group_terminal_keyboard(&task),
        )
        .await;
    });
}

async fn execute_for_task(
    context: &BotContext,
    task: &TaskRecord,
    bvid: String,
    progress: mpsc::UnboundedSender<&'static str>,
) -> Result<Run> {
    let queue = Arc::clone(&context.queue);
    let id = task.id.clone();
    let (root, snapshot, paths) = tokio::task::spawn_blocking(move || {
        let task = queue
            .get(&id)?
            .context("Download task is no longer available.")?;
        let destination = queue
            .task_destination(&id)?
            .context("The download library is missing.")?;
        let root = queue.verified_video_library_root(&destination.library_id)?;
        ensure!(
            media_library_bot::same_root(root.logical_root_path(), &destination.root),
            "The download's library has changed."
        );
        let paths = published_primary_relative_paths(&task, root.logical_root_path())
            .into_iter()
            .map(PathBuf::from)
            .collect();
        let snapshot = library_snapshot(root.clone(), None)?;
        Ok::<_, anyhow::Error>((root, snapshot, paths))
    })
    .await??;
    let queue = Arc::clone(&context.queue);
    let id = task.id.clone();
    let generation = task.generation;
    execute(
        context,
        root,
        snapshot,
        Selection::Download {
            bvid,
            published_paths: paths,
        },
        Some(progress),
        move || {
            ensure!(
                queue.generation_matches(&id, generation)?,
                "Download task changed during the join."
            );
            Ok(())
        },
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::{Confidence, IntegrityStatus, LibraryAttachment, MetadataStatus};
    use std::fs;

    const BV: &str = "BV1Ha411j7Fm";

    fn snapshot(items: Vec<LibraryItem>) -> LibrarySnapshot {
        LibrarySnapshot {
            revision: "test".into(),
            scanned_at: 0,
            root_label: "test".into(),
            items,
            categories: Vec::new(),
            warnings: Vec::new(),
        }
    }

    fn part(root: &Path, stem: &str, cid: u64, body: &[u8]) -> Result<LibraryItem> {
        let media = format!("{stem}.mp4");
        let nfo = format!("{stem}.nfo");
        fs::write(root.join(&media), body)?;
        fs::write(
            root.join(&nfo),
            format!(
                "<movie><title>{stem}</title><uniqueid type=\"bilibili\">{BV}</uniqueid><uniqueid type=\"bilibili-cid\">cid{cid}</uniqueid></movie>",
            ),
        )?;
        let physical_identity = RootedFs::new(root)?
            .open_bound_file(&root.join(&media))?
            .context("fixture media is missing")?
            .physical_identity()?;
        Ok(LibraryItem {
            id: stem.into(),
            title: stem.into(),
            relative_path: media,
            bytes: body.len() as u64,
            width: None,
            height: None,
            codec: None,
            source_ids: vec![BV.into(), format!("cid{cid}")],
            joined_parts: Vec::new(),
            collection: None,
            organization_status: None,
            attachments: vec![LibraryAttachment {
                relative_path: nfo.clone(),
                kind: "nfo".into(),
            }],
            authoritative_nfo_path: Some(nfo),
            confidence: Confidence::High,
            metadata_status: MetadataStatus::Complete,
            integrity_status: IntegrityStatus::Verified,
            physical_identity: Some(physical_identity),
            presence: Presence::Present,
        })
    }

    #[test]
    fn join_requires_exact_cids_and_uses_explicit_copy_choice() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = RootedFs::new(temp.path())?;
        let first = part(temp.path(), "First", 313, b"part 1")?;
        let second = part(temp.path(), "Second", 5, b"part 2")?;
        let alternate = part(temp.path(), "Alternate", 5, b"another part 2")?;
        let pages = [
            Page {
                cid: 313,
                title: "First".into(),
            },
            Page {
                cid: 5,
                title: "Second".into(),
            },
        ];
        let selection = Selection::LibraryItems(vec!["First".into()]);
        let missing = snapshot(vec![first.clone()]);
        assert!(
            locate_parts(&root, &missing, &selection, BV, &BTreeMap::new(), &pages)
                .unwrap_err()
                .to_string()
                .contains("P002")
        );

        let snapshot = snapshot(vec![alternate, second, first]);
        let (bvid, preferred) = selected_items(&root, &snapshot, &selection)?;
        assert!(
            locate_parts(&root, &snapshot, &selection, &bvid, &preferred, &pages)
                .unwrap_err()
                .to_string()
                .contains("Select one copy")
        );

        let selected = Selection::LibraryItems(vec!["Second".into()]);
        let (bvid, preferred) = selected_items(&root, &snapshot, &selected)?;
        let found = locate_parts(&root, &snapshot, &selected, &bvid, &preferred, &pages)?;
        assert_eq!(
            found
                .iter()
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>(),
            ["First", "Second"]
        );
        Ok(())
    }

    #[tokio::test]
    async fn join_publication_keeps_originals_and_recognizes_moved_output() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = RootedFs::new(temp.path())?;
        let first = part(temp.path(), "First", 313, b"part 1")?;
        let second = part(temp.path(), "Second", 5, b"part 2")?;
        let source_snapshot = snapshot(vec![second, first]);
        let video = SourceVideo {
            bvid: BV.into(),
            title: "Both parts".into(),
            pages: vec![
                Page {
                    cid: 313,
                    title: "First".into(),
                },
                Page {
                    cid: 5,
                    title: "Second".into(),
                },
            ],
        };
        let staging = BilibiliJoinStaging::open(&root).await?;
        let prepared = prepare(
            &root,
            staging.path(),
            &Selection::LibraryItems(vec!["First".into()]),
            &source_snapshot,
            &BTreeMap::new(),
            &video,
            &AppConfig::for_test().bilibili.danmaku,
        )?;
        let output = staging.path().join("Joined.mkv");
        let sidecar = output.with_extension("nfo");
        let content = b"verified mux result fixture";
        root.create_new_bound_file(&output, content, 0o600)?;
        root.create_new_bound_file(
            &sidecar,
            render_nfo(&JoinMetadata {
                bvid: BV.into(),
                title: video.title.clone(),
                media_bytes: content.len() as u64,
                media_sha256: format!("{:x}", Sha256::digest(content)),
                inputs_sha256: prepared.recipe.clone(),
                sidecars: Vec::new(),
                parts: vec![
                    JoinPart {
                        cid: 313,
                        page: 1,
                        title: "First".into(),
                        start_us: 0,
                        end_us: 1000,
                    },
                    JoinPart {
                        cid: 5,
                        page: 2,
                        title: "Second".into(),
                        start_us: 1000,
                        end_us: 2000,
                    },
                ],
            })?
            .as_bytes(),
            0o600,
        )?;
        for proof in &prepared.proofs {
            proof.validate(&root)?;
        }
        let published = staging.publish(temp.path(), &output, &sidecar, &[], BV)?;
        assert_eq!(fs::read(temp.path().join("First.mp4"))?, b"part 1");
        assert_eq!(fs::read(temp.path().join("Second.mp4"))?, b"part 2");

        let archived = temp.path().join("Moved");
        fs::create_dir(&archived)?;
        let moved = archived.join("Rename.mkv");
        fs::rename(published.with_extension("nfo"), moved.with_extension("nfo"))?;
        fs::rename(published, &moved)?;
        let mut joined = source_snapshot.items[0].clone();
        joined.relative_path = "Moved/Rename.mkv".into();
        joined.bytes = content.len() as u64;
        joined.joined_parts = [(313, 1, 0, 1000), (5, 2, 1000, 2000)]
            .into_iter()
            .map(
                |(cid, page, start_us, end_us)| crate::library::JoinedPartRange {
                    cid,
                    page,
                    start_us,
                    end_us,
                },
            )
            .collect();
        let moved_snapshot = snapshot(vec![joined]);
        assert_eq!(
            existing_join(&root, temp.path(), &moved_snapshot, BV, &prepared.recipe, 2)?
                .unwrap()
                .path,
            moved
        );
        fs::write(&moved, vec![b'x'; content.len()])?;
        assert!(
            existing_join(&root, temp.path(), &moved_snapshot, BV, &prepared.recipe, 2)?.is_none()
        );

        let old_part = temp.path().join("Second.mp4");
        fs::rename(&old_part, temp.path().join("displaced.part"))?;
        fs::write(old_part, b"new xx")?;
        let staging = BilibiliJoinStaging::open(&root).await?;
        let error = prepare(
            &root,
            staging.path(),
            &Selection::LibraryItems(vec!["First".into()]),
            &source_snapshot,
            &BTreeMap::new(),
            &video,
            &AppConfig::for_test().bilibili.danmaku,
        )
        .err()
        .context("a replacement file must not be joined for a stale selection")?;
        assert!(error.to_string().contains("changed since the library scan"));
        Ok(())
    }

    #[test]
    fn repeated_join_click_leaves_the_first_claim_active() {
        let first = ActiveMessage::claim(8_160_001, 1).expect("first click claims the message");
        assert!(ActiveMessage::claim(8_160_001, 1).is_none());
        assert!(ActiveMessage::claim(8_160_001, 1).is_none());
        drop(first);
        assert!(ActiveMessage::claim(8_160_001, 1).is_some());
    }

    #[test]
    fn join_callback_is_tied_to_completed_same_bv_task_and_message() {
        let mut task = TaskRecord::new(
            "u42-0".into(),
            42,
            50,
            60,
            Some(70),
            0,
            JobRequest::Bilibili {
                url: format!("https://www.bilibili.com/video/{BV}"),
                selection: Some(BilibiliSelection::All),
            },
        );
        task.generation = 5;
        task.status_message_id = Some(51);
        task.plan = Some(PlanValidationSnapshot {
            stable_media_ids: vec![
                format!("bvid:{BV}:cid:313:epid:none"),
                format!("bvid:{BV}:cid:5:epid:none"),
            ],
            ..Default::default()
        });
        assert!(completed_bvid(&task).is_none());
        task.status = TaskStatus::Completed;
        let keyboard = episode_group_terminal_keyboard(&task);
        let callback = &keyboard.inline_keyboard[0][0].callback_data;
        assert_eq!(parse_callback(callback), Some((task.id.clone(), 5)));
        assert!(task_matches_join(&task, 60, 51, 70));
        assert!(!task_matches_join(&task, 60, 50, 70));
        assert!(!task_matches_join(&task, 60, 51, 72));
        task.plan.as_mut().unwrap().stable_media_ids[1] =
            "bvid:BV12TRrBcEP8:cid:5:epid:none".into();
        assert!(completed_bvid(&task).is_none());
    }
}
