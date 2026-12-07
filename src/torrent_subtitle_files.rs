use std::io::{Read, Seek, SeekFrom};
use std::path::{Component, Path};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result, bail, ensure};
use sha2::{Digest, Sha256};

use crate::safe_fs::{BoundEntry, BoundFile, EntryIdentity, RootedFs};
use crate::torrent_types::CompletedTorrentFile;

const OPEN_SUBTITLES_CHUNK_BYTES: usize = 64 * 1024;
const MAX_UPLOAD_NAME_BYTES: usize = 1024;
const SUBTITLE_TEMP_ATTEMPTS: usize = 16;
static TEMPORARY_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// A manual subtitle upload is small text, never a media payload.
pub(crate) const MAX_SUBTITLE_BYTES: usize = 2 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SubtitleFormat {
    Srt,
    Ass,
}

impl SubtitleFormat {
    pub(crate) fn extension(self) -> &'static str {
        match self {
            Self::Srt => "srt",
            Self::Ass => "ass",
        }
    }
}

/// A validated, bounded SRT or ASS upload ready to publish beside a video.
pub(crate) struct PreparedSubtitle {
    bytes: Vec<u8>,
    pub(crate) language: Option<String>,
    pub(crate) format: SubtitleFormat,
}

impl PreparedSubtitle {
    pub(crate) fn parse(file_name: &str, bytes: Vec<u8>) -> Result<Self> {
        ensure!(
            file_name.len() <= MAX_UPLOAD_NAME_BYTES,
            "subtitle filename is too long"
        );
        ensure!(
            !file_name.is_empty()
                && !file_name.contains('/')
                && !file_name.contains('\\')
                && !file_name.chars().any(char::is_control),
            "subtitle filename is invalid"
        );
        ensure!(!bytes.is_empty(), "subtitle file is empty");
        ensure!(
            bytes.len() <= MAX_SUBTITLE_BYTES,
            "subtitle exceeds the {MAX_SUBTITLE_BYTES}-byte upload limit"
        );
        ensure!(!bytes.contains(&0), "subtitle contains a NUL byte");

        let extension = Path::new(file_name)
            .extension()
            .and_then(|extension| extension.to_str())
            .context("subtitle filename has no supported extension")?;
        let format = match extension.to_ascii_lowercase().as_str() {
            "srt" => SubtitleFormat::Srt,
            "ass" => SubtitleFormat::Ass,
            _ => bail!("subtitle must use the .srt or .ass extension"),
        };
        let text = std::str::from_utf8(&bytes).context("subtitle must be UTF-8 text")?;
        let text = text.strip_prefix('\u{feff}').unwrap_or(text);
        ensure!(
            looks_like_format(text, format),
            "subtitle contents do not match the .{} format",
            format.extension()
        );

        let language =
            language_from_filename(file_name).or_else(|| language_from_content(text, format));
        Ok(Self {
            bytes,
            language,
            format,
        })
    }

    pub(crate) fn destination_name(
        &self,
        video_relative: &Path,
        language: Option<&str>,
    ) -> Result<String> {
        validate_relative_path(video_relative)?;
        ensure!(
            is_video(video_relative),
            "selected file is not a supported video"
        );
        let video_name = video_relative
            .file_name()
            .and_then(|name| name.to_str())
            .context("video filename is not valid UTF-8")?;
        let video_stem = Path::new(video_name)
            .file_stem()
            .and_then(|stem| stem.to_str())
            .context("video filename has no valid stem")?;
        ensure!(
            !video_stem.is_empty()
                && !video_stem.chars().any(char::is_control)
                && !video_stem.contains('/')
                && !video_stem.contains('\\'),
            "video filename stem is invalid"
        );

        let language = language.map(normalize_language_code).transpose()?;
        let destination = match language.as_deref() {
            Some(language) => format!("{video_stem}-{language}.{}", self.format.extension()),
            None => format!("{video_stem}.{}", self.format.extension()),
        };
        ensure!(
            destination.len() <= 255,
            "subtitle filename would exceed the filesystem component limit"
        );
        Ok(destination)
    }

    #[cfg(test)]
    pub(crate) fn save(
        &self,
        file: &CompletedTorrentFile,
        language: Option<&str>,
    ) -> Result<String> {
        self.save_internal(file, language, None)
    }

    /// Publish only if the video still matches the opaque stamp captured before any network call.
    pub(crate) fn save_checked(
        &self,
        file: &CompletedTorrentFile,
        language: Option<&str>,
        expected_stamp: &str,
    ) -> Result<String> {
        ensure!(!expected_stamp.is_empty(), "video target stamp is empty");
        self.save_internal(file, language, Some(expected_stamp))
    }

    fn save_internal(
        &self,
        file: &CompletedTorrentFile,
        language: Option<&str>,
        expected_stamp: Option<&str>,
    ) -> Result<String> {
        validate_relative_path(&file.relative_path)?;
        ensure!(
            is_video(&file.relative_path),
            "subtitle target is not a supported video"
        );
        let name = self.destination_name(&file.relative_path, language)?;
        let root = RootedFs::new(&file.source_root).context("failed to access video storage")?;
        let video = open_video(&root, file).context("failed to verify completed video")?;
        if let Some(expected_stamp) = expected_stamp {
            ensure!(
                video.stamp == expected_stamp,
                "video changed after subtitle review; reopen the subtitle action"
            );
        }

        let mut destination_relative = file
            .relative_path
            .parent()
            .unwrap_or_else(|| Path::new(""))
            .to_path_buf();
        destination_relative.push(&name);
        let destination_path = file.source_root.join(destination_relative);
        let destination_entry = root
            .bind_entry(&destination_path, false)
            .context("failed to prepare subtitle destination")?;

        if let Some(existing) = root
            .bound_entry_identity(&destination_entry)
            .context("failed to inspect subtitle destination")?
        {
            ensure!(
                same_existing_subtitle(&root, &destination_entry, existing, &self.bytes)
                    .context("failed to compare existing subtitle")?,
                "a different subtitle already exists at {name}"
            );
            revalidate_video(&root, file, &video).context("failed to recheck completed video")?;
            return Ok(name);
        }

        let mut last_collision = None;
        for _ in 0..SUBTITLE_TEMP_ATTEMPTS {
            let serial = TEMPORARY_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
            let temporary_name = format!(".tvd-subtitle-{}-{serial}.tmp", std::process::id());
            let temporary_path = destination_path.with_file_name(temporary_name);
            let (temporary_entry, temporary_identity) =
                match root.create_new_bound_file(&temporary_path, &self.bytes, 0o644) {
                    Ok(created) => created,
                    Err(error) if is_already_exists(&error) => {
                        last_collision = Some(error);
                        continue;
                    }
                    Err(error) => return Err(error).context("failed to stage subtitle file"),
                };

            let publish = root.rename_via_bound_parents_noreplace_if_identity(
                &temporary_entry,
                &destination_entry,
                temporary_identity,
            );
            match publish {
                Ok(()) => {
                    if let Err(error) = revalidate_video(&root, file, &video) {
                        let cleanup = root
                            .remove_bound_file_if_identity(&destination_entry, temporary_identity);
                        return Err(with_cleanup_context(
                            error.context("video changed while publishing subtitle"),
                            cleanup,
                        ));
                    }
                    return Ok(name);
                }
                Err(error) => {
                    let destination_now = root
                        .bound_entry_identity(&destination_entry)
                        .context("failed to inspect subtitle destination after publish race");
                    let cleanup =
                        root.remove_bound_file_if_identity(&temporary_entry, temporary_identity);
                    let destination_now = match destination_now {
                        Ok(identity) => identity,
                        Err(error) => {
                            return Err(with_cleanup_context(
                                error,
                                cleanup.context("failed to clean up unpublished subtitle"),
                            ));
                        }
                    };
                    if let Some(existing) = destination_now {
                        let matches = same_existing_subtitle(
                            &root,
                            &destination_entry,
                            existing,
                            &self.bytes,
                        )
                        .context("failed to compare existing subtitle");
                        cleanup.context("failed to clean up unpublished subtitle")?;
                        ensure!(matches?, "a different subtitle already exists at {name}");
                        revalidate_video(&root, file, &video)
                            .context("failed to recheck completed video")?;
                        return Ok(name);
                    }
                    cleanup.context("failed to clean up unpublished subtitle")?;
                    return Err(error).context("failed to publish subtitle without overwrite");
                }
            }
        }
        if let Some(error) = last_collision {
            return Err(error).context("could not allocate a unique subtitle staging filename");
        }
        bail!("could not allocate a unique subtitle staging filename")
    }
}

/// Recognize video paths by a conservative, case-insensitive extension list.
pub(crate) fn is_video(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            matches!(
                extension.to_ascii_lowercase().as_str(),
                "3gp"
                    | "avi"
                    | "flv"
                    | "m2ts"
                    | "m4v"
                    | "mkv"
                    | "mov"
                    | "mp4"
                    | "mpeg"
                    | "mpg"
                    | "mts"
                    | "ogv"
                    | "ts"
                    | "vob"
                    | "webm"
                    | "wmv"
            )
        })
}

/// Return the OpenSubtitles hash for a bound local video, reading at most 128 KiB.
pub(crate) fn movie_hash(file: &CompletedTorrentFile) -> Result<Option<String>> {
    if !is_video(&file.relative_path) {
        return Ok(None);
    }
    let root = RootedFs::new(&file.source_root).context("failed to access video storage")?;
    let video = open_video(&root, file).context("failed to verify completed video")?;
    let mut reader = video.file.duplicate_std_file()?;
    let window_len = usize::try_from(file.expected_size.min(OPEN_SUBTITLES_CHUNK_BYTES as u64))?;
    let mut first = vec![0_u8; window_len];
    reader
        .seek(SeekFrom::Start(0))
        .context("failed to seek to video start for OpenSubtitles hash")?;
    reader
        .read_exact(&mut first)
        .context("failed to read video start for OpenSubtitles hash")?;

    let mut last = vec![0_u8; window_len];
    reader
        .seek(SeekFrom::Start(file.expected_size - window_len as u64))
        .context("failed to seek to video end for OpenSubtitles hash")?;
    reader
        .read_exact(&mut last)
        .context("failed to read video end for OpenSubtitles hash")?;

    let mut hash = file.expected_size;
    add_open_subtitles_words(&mut hash, &first);
    add_open_subtitles_words(&mut hash, &last);
    revalidate_video(&root, file, &video).context("failed to recheck video after hashing")?;
    Ok(Some(format!("{hash:016x}")))
}

/// Capture the same rooted video object, size, and change timestamps used by save_checked.
/// The returned digest is opaque so callers can retain it across a review or network request.
pub(crate) fn target_stamp(file: &CompletedTorrentFile) -> Result<String> {
    validate_relative_path(&file.relative_path)?;
    ensure!(
        is_video(&file.relative_path),
        "selected file is not a supported video"
    );
    let root = RootedFs::new(&file.source_root).context("failed to access video storage")?;
    Ok(open_video(&root, file)
        .context("failed to verify completed video")?
        .stamp)
}

struct BoundVideo {
    entry: BoundEntry,
    file: BoundFile,
    stamp: String,
}

fn open_video(root: &RootedFs, completed: &CompletedTorrentFile) -> Result<BoundVideo> {
    validate_relative_path(&completed.relative_path)?;
    ensure!(
        is_video(&completed.relative_path),
        "selected file is not a supported video"
    );
    let video_path = completed.source_root.join(&completed.relative_path);
    let entry = root
        .bind_entry(&video_path, false)
        .context("failed to locate completed video")?;
    let identity = root
        .bound_entry_identity(&entry)
        .context("failed to inspect completed video")?
        .context("completed video is missing")?;
    ensure!(identity.is_file(), "completed video is not a regular file");
    let file = root
        .open_bound_file_if_identity(&entry, identity)
        .context("failed to open completed video")?;
    ensure!(completed.expected_size > 0, "completed video is empty");
    ensure!(
        file.byte_len()? == completed.expected_size,
        "completed video size no longer matches qBittorrent"
    );
    let stamp = bound_video_stamp(root, &entry, &file, completed.expected_size)
        .context("failed to capture completed video identity")?;
    Ok(BoundVideo { entry, file, stamp })
}

fn bound_video_stamp(
    root: &RootedFs,
    entry: &BoundEntry,
    file: &BoundFile,
    expected_size: u64,
) -> Result<String> {
    let identity = file.identity();
    file.validate_identity()?;
    ensure!(identity.is_file(), "bound video is not a regular file");
    let handle = file.duplicate_std_file()?;
    let metadata = handle
        .metadata()
        .context("failed to inspect bound video metadata")?;
    ensure!(
        metadata.is_file() && metadata.len() == expected_size && file.byte_len()? == expected_size,
        "bound video size or type changed"
    );
    // Bind the selected file itself. Its write times catch ordinary same-size
    // edits, without invalidating the review when unrelated siblings change.
    #[cfg(unix)]
    let change_stamp = {
        use std::os::unix::fs::MetadataExt;
        ensure!(
            metadata.dev() == identity.device() && metadata.ino() == identity.inode(),
            "bound video identity changed while reading metadata"
        );
        format!(
            "{}:{}:{}:{}:{}:{}:{}",
            identity.device(),
            identity.inode(),
            expected_size,
            metadata.mtime(),
            metadata.mtime_nsec(),
            metadata.ctime(),
            metadata.ctime_nsec()
        )
    };
    #[cfg(not(unix))]
    let change_stamp = {
        let modified = metadata
            .modified()
            .context("failed to inspect bound video modification time")?
            .duration_since(std::time::UNIX_EPOCH)
            .context("bound video modification time predates Unix epoch")?;
        format!(
            "{}:{}:{}:{}",
            identity.device(),
            identity.inode(),
            expected_size,
            modified.as_nanos()
        )
    };
    ensure!(
        root.bound_entry_identity(entry)
            .context("failed to recheck completed video path")?
            == Some(identity),
        "video path no longer refers to the bound file"
    );
    file.validate_identity()?;
    let digest = Sha256::digest(change_stamp.as_bytes());
    Ok(hex_digest(&digest))
}

fn revalidate_video(
    root: &RootedFs,
    completed: &CompletedTorrentFile,
    video: &BoundVideo,
) -> Result<()> {
    ensure!(
        root.bound_entry_identity(&video.entry)
            .context("failed to recheck completed video path")?
            == Some(video.file.identity()),
        "video path no longer refers to the bound file"
    );
    let current = bound_video_stamp(root, &video.entry, &video.file, completed.expected_size)
        .context("failed to recheck completed video identity")?;
    ensure!(
        current == video.stamp,
        "video changed during subtitle operation"
    );
    Ok(())
}

fn same_existing_subtitle(
    root: &RootedFs,
    entry: &BoundEntry,
    identity: EntryIdentity,
    expected: &[u8],
) -> Result<bool> {
    if !identity.is_file() {
        bail!("subtitle destination exists but is not a regular file");
    }
    let existing = root.open_bound_file_if_identity(entry, identity)?;
    if existing.byte_len()? != expected.len() as u64 {
        return Ok(false);
    }
    let bytes = existing.read_limited(MAX_SUBTITLE_BYTES)?;
    ensure!(
        root.bound_entry_identity(entry)? == Some(identity),
        "subtitle path changed while comparing existing content"
    );
    Ok(bytes == expected)
}

fn validate_relative_path(path: &Path) -> Result<()> {
    ensure!(!path.as_os_str().is_empty(), "video path is empty");
    ensure!(
        path.components()
            .all(|component| matches!(component, Component::Normal(_))),
        "video path must be a safe relative path"
    );
    ensure!(path.file_name().is_some(), "video path has no filename");
    Ok(())
}

fn add_open_subtitles_words(hash: &mut u64, bytes: &[u8]) {
    for word in bytes.chunks(8) {
        let mut padded = [0_u8; 8];
        padded[..word.len()].copy_from_slice(word);
        *hash = hash.wrapping_add(u64::from_le_bytes(padded));
    }
}

fn looks_like_format(text: &str, format: SubtitleFormat) -> bool {
    match format {
        SubtitleFormat::Srt => text.lines().any(|line| {
            let Some((start, end)) = line.split_once("-->") else {
                return false;
            };
            valid_srt_timestamp(start.trim())
                && valid_srt_timestamp(end.split_whitespace().next().unwrap_or_default())
        }),
        SubtitleFormat::Ass => {
            let lower = text.to_ascii_lowercase();
            lower.contains("[events]") && lower.lines().any(|line| line.starts_with("dialogue:"))
        }
    }
}

fn valid_srt_timestamp(value: &str) -> bool {
    let Some(separator) = value.find([',', '.']) else {
        return false;
    };
    let (clock, fraction_with_separator) = value.split_at(separator);
    let fraction = &fraction_with_separator[1..];
    let mut parts = clock.split(':');
    let (Some(hours), Some(minutes), Some(seconds), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    hours.len() >= 2
        && minutes.len() == 2
        && seconds.len() == 2
        && !fraction.is_empty()
        && fraction.len() <= 3
        && hours.bytes().all(|byte| byte.is_ascii_digit())
        && minutes.bytes().all(|byte| byte.is_ascii_digit())
        && seconds.bytes().all(|byte| byte.is_ascii_digit())
        && fraction.bytes().all(|byte| byte.is_ascii_digit())
}

fn language_from_filename(file_name: &str) -> Option<String> {
    let stem = Path::new(file_name).file_stem()?.to_str()?.to_lowercase();
    for (language, aliases) in [
        (
            "zh-cn",
            &[
                "zh-cn",
                "zh-hans",
                "chs",
                "sc",
                "simplified",
                "简体",
                "简体中文",
            ][..],
        ),
        (
            "zh-tw",
            &[
                "zh-tw",
                "zh-hant",
                "cht",
                "tc",
                "traditional",
                "繁體",
                "繁體中文",
                "繁体",
                "繁体中文",
            ][..],
        ),
    ] {
        if aliases
            .iter()
            .any(|alias| has_language_suffix(&stem, alias))
        {
            return Some(language.to_owned());
        }
    }
    for (language, aliases) in [
        ("zh", &["zh", "zho", "chi", "chinese", "中文"][..]),
        ("en", &["en", "eng", "english"][..]),
        ("ja", &["ja", "jpn", "japanese", "日本語"][..]),
        ("ko", &["ko", "kor", "korean", "한국어"][..]),
        ("es", &["es", "spa", "spanish", "español"][..]),
        ("fr", &["fr", "fra", "fre", "french", "français"][..]),
        ("de", &["de", "deu", "ger", "german", "deutsch"][..]),
        ("it", &["it", "ita", "italian"][..]),
        ("pt", &["pt", "por", "portuguese", "português"][..]),
        ("ru", &["ru", "rus", "russian"][..]),
        ("uk", &["uk", "ukr", "ukrainian"][..]),
        ("ar", &["ar", "ara", "arabic"][..]),
        ("hi", &["hi", "hin", "hindi"][..]),
        ("th", &["th", "tha", "thai"][..]),
        ("vi", &["vi", "vie", "vietnamese", "tiếngviệt"][..]),
        ("id", &["id", "ind", "indonesian"][..]),
        ("ms", &["ms", "msa", "may", "malay"][..]),
        ("tr", &["tr", "tur", "turkish"][..]),
        ("nl", &["nl", "nld", "dut", "dutch"][..]),
        ("pl", &["pl", "pol", "polish"][..]),
        ("cs", &["cs", "ces", "cze", "czech"][..]),
        ("sv", &["sv", "swe", "swedish"][..]),
        ("no", &["no", "nor", "norwegian"][..]),
        ("da", &["da", "dan", "danish"][..]),
        ("fi", &["fi", "fin", "finnish"][..]),
        ("el", &["el", "ell", "gre", "greek"][..]),
        ("he", &["he", "heb", "hebrew"][..]),
        ("ro", &["ro", "ron", "rum", "romanian"][..]),
        ("hu", &["hu", "hun", "hungarian"][..]),
        ("bg", &["bg", "bul", "bulgarian"][..]),
        ("hr", &["hr", "hrv", "croatian"][..]),
        ("sr", &["sr", "srp", "serbian"][..]),
        ("sk", &["sk", "slk", "slo", "slovak"][..]),
        ("sl", &["sl", "slv", "slovenian"][..]),
        ("et", &["et", "est", "estonian"][..]),
        ("lv", &["lv", "lav", "latvian"][..]),
        ("lt", &["lt", "lit", "lithuanian"][..]),
    ] {
        if aliases
            .iter()
            .any(|alias| has_language_suffix(&stem, alias))
        {
            return Some(language.to_owned());
        }
    }
    None
}

fn has_language_suffix(stem: &str, token: &str) -> bool {
    let stem = stem.trim_end_matches(|character: char| {
        character.is_whitespace() || matches!(character, ']' | ')' | '}' | '】')
    });
    let Some(prefix) = stem.strip_suffix(token) else {
        return false;
    };
    if !token.is_ascii() {
        return true;
    }
    if token.len() <= 3 {
        return prefix.ends_with(['.', '-', '_', '[', '(', '{', '【']);
    }
    prefix
        .chars()
        .next_back()
        .is_none_or(|character| !character.is_ascii_alphanumeric())
}

fn language_from_content(text: &str, format: SubtitleFormat) -> Option<String> {
    let visible = visible_subtitle_text(text, format);
    let letters = visible
        .chars()
        .filter(|character| character.is_alphabetic())
        .count();
    if letters < 3 {
        return None;
    }
    let count = |predicate: fn(char) -> bool| {
        visible
            .chars()
            .filter(|character| predicate(*character))
            .count()
    };
    let kana = count(is_kana);
    if kana >= 2 {
        return Some("ja".to_owned());
    }
    if count(is_hangul) >= 3 {
        return Some("ko".to_owned());
    }
    let cyrillic = count(is_cyrillic);
    if cyrillic >= 3
        && visible
            .chars()
            .any(|character| matches!(character, 'і' | 'ї' | 'є' | 'ґ' | 'І' | 'Ї' | 'Є' | 'Ґ'))
    {
        return Some("uk".to_owned());
    }
    if count(is_greek) >= 3 {
        return Some("el".to_owned());
    }
    if count(is_hebrew) >= 3 {
        return Some("he".to_owned());
    }
    if count(is_thai) >= 3 {
        return Some("th".to_owned());
    }

    let han = count(is_han);
    if han >= 4 {
        let simplified = "们这为发后里来时间对说过还将么难种现当没让开关动问风见给听车长场带头语东广门书爱写网边画号录历";
        let traditional = "們這為發後裡來時間對說過還將麼難種現當沒讓開關動問風見給聽車長場帶頭語東廣門書愛寫網邊畫號錄歷";
        let simple_count = visible
            .chars()
            .filter(|character| simplified.contains(*character))
            .count();
        let traditional_count = visible
            .chars()
            .filter(|character| traditional.contains(*character))
            .count();
        if simple_count >= 2 && traditional_count == 0 {
            return Some("zh-cn".to_owned());
        }
        if traditional_count >= 2 && simple_count == 0 {
            return Some("zh-tw".to_owned());
        }
    }

    let vietnamese_marks = visible
        .chars()
        .filter(|character| {
            matches!(
                character,
                'ă' | 'â'
                    | 'đ'
                    | 'ê'
                    | 'ô'
                    | 'ơ'
                    | 'ư'
                    | 'Ă'
                    | 'Â'
                    | 'Đ'
                    | 'Ê'
                    | 'Ô'
                    | 'Ơ'
                    | 'Ư'
            )
        })
        .count();
    if vietnamese_marks >= 3 {
        return Some("vi".to_owned());
    }
    let polish_marks = visible
        .chars()
        .filter(|character| {
            matches!(
                character,
                'ą' | 'ć'
                    | 'ę'
                    | 'ł'
                    | 'ń'
                    | 'ó'
                    | 'ś'
                    | 'ź'
                    | 'ż'
                    | 'Ą'
                    | 'Ć'
                    | 'Ę'
                    | 'Ł'
                    | 'Ń'
                    | 'Ó'
                    | 'Ś'
                    | 'Ź'
                    | 'Ż'
            )
        })
        .count();
    if polish_marks >= 3 {
        return Some("pl".to_owned());
    }
    None
}

fn visible_subtitle_text(text: &str, format: SubtitleFormat) -> String {
    let mut visible = String::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let line = match format {
            SubtitleFormat::Srt => {
                if trimmed.bytes().all(|byte| byte.is_ascii_digit()) || trimmed.contains("-->") {
                    continue;
                }
                trimmed
            }
            SubtitleFormat::Ass => {
                let lower = trimmed.to_ascii_lowercase();
                if !lower.starts_with("dialogue:") {
                    continue;
                }
                let Some(text) = trimmed.splitn(10, ',').nth(9) else {
                    continue;
                };
                text
            }
        };
        let mut in_markup = false;
        for character in line.chars() {
            if matches!(character, '<' | '{') {
                in_markup = true;
                continue;
            }
            if matches!(character, '>' | '}') {
                in_markup = false;
                continue;
            }
            if !in_markup {
                visible.push(character);
            }
        }
        visible.push('\n');
    }
    visible
}

pub(crate) fn valid_language_code(value: &str) -> bool {
    let (base, region) = value
        .split_once('-')
        .map_or((value, None), |(base, region)| (base, Some(region)));
    (2..=3).contains(&base.len())
        && base.bytes().all(|byte| byte.is_ascii_lowercase())
        && region.is_none_or(|part| {
            part.len() == 2 && part.bytes().all(|byte| byte.is_ascii_lowercase())
        })
}

fn normalize_language_code(value: &str) -> Result<String> {
    let normalized = value.trim().to_ascii_lowercase().replace('_', "-");
    let code = match normalized.as_str() {
        "zh-hans" | "zh-sg" => "zh-cn".to_owned(),
        "zh-hant" | "zh-hk" => "zh-tw".to_owned(),
        _ if valid_language_code(&normalized) => normalized,
        _ => bail!(
            "language must use a two- or three-letter code with an optional two-letter region"
        ),
    };
    Ok(code)
}

fn is_kana(character: char) -> bool {
    matches!(character as u32, 0x3040..=0x30ff | 0x31f0..=0x31ff)
}

fn is_hangul(character: char) -> bool {
    matches!(character as u32, 0xac00..=0xd7af | 0x1100..=0x11ff | 0x3130..=0x318f)
}

fn is_han(character: char) -> bool {
    matches!(character as u32, 0x3400..=0x4dbf | 0x4e00..=0x9fff | 0xf900..=0xfaff)
}

fn is_cyrillic(character: char) -> bool {
    matches!(character as u32, 0x0400..=0x052f)
}

fn is_greek(character: char) -> bool {
    matches!(character as u32, 0x0370..=0x03ff | 0x1f00..=0x1fff)
}

fn is_hebrew(character: char) -> bool {
    matches!(character as u32, 0x0590..=0x05ff)
}

fn is_thai(character: char) -> bool {
    matches!(character as u32, 0x0e00..=0x0e7f)
}

fn hex_digest(bytes: &[u8]) -> String {
    let mut result = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(result, "{byte:02x}");
    }
    result
}

fn is_already_exists(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|error| error.kind() == std::io::ErrorKind::AlreadyExists)
    })
}

fn with_cleanup_context(error: anyhow::Error, cleanup: Result<()>) -> anyhow::Error {
    match cleanup {
        Ok(()) => error,
        Err(cleanup_error) => {
            error.context(format!("subtitle cleanup also failed: {cleanup_error:#}"))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};

    use super::{PreparedSubtitle, is_video, language_from_filename, movie_hash, target_stamp};
    use crate::torrent_types::CompletedTorrentFile;

    const SRT_ENGLISH: &[u8] = b"1\n00:00:01,000 --> 00:00:02,000\nHello there.\n";

    fn completed(root: &Path, relative_path: &str, contents: &[u8]) -> CompletedTorrentFile {
        let path = root.join(relative_path);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&path, contents).unwrap();
        CompletedTorrentFile {
            source_key: "task".to_owned(),
            source_root: root.to_path_buf(),
            relative_path: PathBuf::from(relative_path),
            expected_size: contents.len() as u64,
        }
    }

    #[test]
    fn detected_filename_language_and_content_language_name_files() {
        let root = tempfile::tempdir().unwrap();
        let video = completed(root.path(), "Film.mkv", b"video");
        let named = PreparedSubtitle::parse("Film.eng.srt", SRT_ENGLISH.to_vec()).unwrap();
        assert_eq!(named.language.as_deref(), Some("en"));
        assert_eq!(
            named
                .destination_name(&video.relative_path, named.language.as_deref())
                .unwrap(),
            "Film-en.srt"
        );

        let japanese = "1\n00:00:01,000 --> 00:00:02,000\nこんにちは。\n";
        let inferred =
            PreparedSubtitle::parse("subtitle.srt", japanese.as_bytes().to_vec()).unwrap();
        assert_eq!(inferred.language.as_deref(), Some("ja"));
        assert_eq!(
            inferred
                .destination_name(&video.relative_path, inferred.language.as_deref())
                .unwrap(),
            "Film-ja.srt"
        );
    }

    #[test]
    fn unknown_language_uses_video_stem_and_manual_language_is_sanitized() {
        let subtitle = PreparedSubtitle::parse(
            "subtitle.srt",
            b"1\n00:00:01,000 --> 00:00:02,000\nA short line.\n".to_vec(),
        )
        .unwrap();
        assert_eq!(subtitle.language, None);
        assert_eq!(language_from_filename("It.srt"), None);
        assert_eq!(language_from_filename("Episode.no.commentary.srt"), None);
        assert_eq!(
            language_from_filename("Film [CHT].ass").as_deref(),
            Some("zh-tw")
        );
        assert_eq!(
            subtitle
                .destination_name(Path::new("Season 1/Episode 01.MKV"), None)
                .unwrap(),
            "Episode 01.srt"
        );
        assert_eq!(
            subtitle
                .destination_name(Path::new("Movie.mp4"), Some("zh_CN"))
                .unwrap(),
            "Movie-zh-cn.srt"
        );
        assert!(
            subtitle
                .destination_name(Path::new("Movie.mp4"), Some("../en"))
                .is_err()
        );
    }

    #[test]
    fn save_preserves_regional_languages_accepted_by_search() {
        let root = tempfile::tempdir().unwrap();
        let video = completed(root.path(), "Movie.mkv", b"video");
        let stamp = target_stamp(&video).unwrap();
        let subtitle = PreparedSubtitle::parse("upload.srt", SRT_ENGLISH.to_vec()).unwrap();
        for code in ["en-gb", "pt-br", "fil-ph"] {
            let name = subtitle.save_checked(&video, Some(code), &stamp).unwrap();
            assert_eq!(name, format!("Movie-{code}.srt"));
            assert_eq!(fs::read(root.path().join(name)).unwrap(), SRT_ENGLISH);
        }
    }

    #[test]
    fn save_is_no_overwrite_and_identical_uploads_resume() {
        let root = tempfile::tempdir().unwrap();
        let video_bytes = vec![b'v'; 128 * 1024];
        let video = completed(root.path(), "Movie.mkv", &video_bytes);
        let first = PreparedSubtitle::parse("upload.en.srt", SRT_ENGLISH.to_vec()).unwrap();
        let name = first.save(&video, first.language.as_deref()).unwrap();
        assert_eq!(name, "Movie-en.srt");
        assert_eq!(first.save(&video, first.language.as_deref()).unwrap(), name);
        assert_eq!(fs::read(root.path().join(&name)).unwrap(), SRT_ENGLISH);

        let different = PreparedSubtitle::parse(
            "upload.en.srt",
            b"1\n00:00:01,000 --> 00:00:02,000\nDifferent text.\n".to_vec(),
        )
        .unwrap();
        assert!(
            different
                .save(&video, different.language.as_deref())
                .is_err()
        );
        assert_eq!(fs::read(root.path().join(&name)).unwrap(), SRT_ENGLISH);
        assert_eq!(
            fs::read(root.path().join("Movie.mkv")).unwrap(),
            video_bytes
        );
    }

    #[test]
    fn checked_save_rejects_video_mutation_after_review() {
        let root = tempfile::tempdir().unwrap();
        let video = completed(root.path(), "Movie.mkv", b"original video");
        let stamp = target_stamp(&video).unwrap();
        fs::write(root.path().join("unrelated.txt"), b"new sibling").unwrap();
        assert_eq!(target_stamp(&video).unwrap(), stamp);
        fs::write(root.path().join("Movie.mkv"), b"changed video!").unwrap();
        let subtitle = PreparedSubtitle::parse("upload.en.srt", SRT_ENGLISH.to_vec()).unwrap();
        assert!(
            subtitle
                .save_checked(&video, subtitle.language.as_deref(), &stamp)
                .is_err()
        );
        assert!(!root.path().join("Movie-en.srt").exists());
    }

    #[test]
    fn rejects_traversal_and_symlinked_video_parents() {
        let root = tempfile::tempdir().unwrap();
        let subtitle = PreparedSubtitle::parse("upload.srt", SRT_ENGLISH.to_vec()).unwrap();
        let mut traversal = completed(root.path(), "Movie.mkv", b"video");
        traversal.relative_path = PathBuf::from("../outside.mkv");
        assert!(subtitle.save(&traversal, None).is_err());

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let outside = tempfile::tempdir().unwrap();
            fs::write(outside.path().join("Movie.mkv"), b"video").unwrap();
            symlink(outside.path(), root.path().join("linked")).unwrap();
            let linked = CompletedTorrentFile {
                source_key: "task".to_owned(),
                source_root: root.path().to_path_buf(),
                relative_path: PathBuf::from("linked/Movie.mkv"),
                expected_size: 5,
            };
            assert!(subtitle.save(&linked, None).is_err());
            assert!(!outside.path().join("Movie.srt").exists());
        }
    }

    #[test]
    fn movie_hash_reads_opensubtitles_head_and_tail_windows() {
        let root = tempfile::tempdir().unwrap();
        let mut video_bytes = vec![0_u8; 128 * 1024];
        video_bytes[..8].copy_from_slice(&1_u64.to_le_bytes());
        let last_word = video_bytes.len() - 8;
        video_bytes[last_word..].copy_from_slice(&2_u64.to_le_bytes());
        let video = completed(root.path(), "Movie.mkv", &video_bytes);
        assert_eq!(
            movie_hash(&video).unwrap().as_deref(),
            Some("0000000000020003")
        );
    }

    #[test]
    fn validates_formats_and_video_extensions() {
        assert!(is_video(Path::new("movie.MKV")));
        assert!(!is_video(Path::new("movie.srt")));
        assert!(PreparedSubtitle::parse("movie.srt", b"not subtitle text".to_vec()).is_err());
        let ass = b"[Script Info]\nTitle: Test\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Hello\n";
        assert!(PreparedSubtitle::parse("movie.ass", ass.to_vec()).is_ok());
    }
}
