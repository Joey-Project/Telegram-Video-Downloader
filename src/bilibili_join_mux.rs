//! Stream-copy joining for verified local Bilibili page media.
//!
//! Inputs are treated as local, caller-verified files. This module still applies strict
//! container, stream, timing, protocol and sidecar bounds before invoking FFmpeg.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;
use sha2::{Digest, Sha256};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::time::timeout;

use crate::config::AppConfig;

const MAX_PARTS: usize = 500;
const MAX_STREAMS: usize = 64;
const MAX_SIDECARS_PER_PART: usize = 32;
const MAX_SUBTITLE_TRACKS: usize = 16;
const MAX_SIDECAR_BYTES: u64 = 16 * 1024 * 1024;
const MAX_PROBE_BYTES: usize = 2 * 1024 * 1024;
const MAX_PACKETS_PER_MEDIA: u64 = 5_000_000;
const MAX_PACKETS_PER_JOIN: u64 = 50_000_000;
const MAX_PACKET_LINE_BYTES: usize = 4 * 1024;
const MAX_STDERR_BYTES: usize = 256 * 1024;
const MAX_FFMETADATA_BYTES: usize = 2 * 1024 * 1024;
const MAX_CHAPTERS: usize = 20_000;
const MAX_MEDIA_DURATION_US: u64 = 7 * 24 * 60 * 60 * 1_000_000;
const MEDIA_PROBE_TIMEOUT: Duration = Duration::from_secs(90);
const MUX_TIMEOUT: Duration = Duration::from_secs(60 * 60);
const DECODE_TIMEOUT: Duration = Duration::from_secs(60 * 60);
const SIDECAR_TITLE_LIMIT: usize = 160;
const PLAIN_ASS_CONVERSION_WARNING: &str = "SRT/VTT markup, cue settings, metadata, or ASS-sensitive literal text cannot be represented safely in combined ASS.";
const DEFAULT_ASS_HEADER: &str = "[Script Info]\nScriptType: v4.00+\nTitle: Joined subtitles\nWrapStyle: 2\nScaledBorderAndShadow: yes\nPlayResX: 1920\nPlayResY: 1080\n\n[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\nStyle: Default,Arial,20,&H00FFFFFF,&H000000FF,&H00000000,&H64000000,-1,0,0,0,100,100,0,0,1,2,0,2,10,10,10,1\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n";

#[derive(Debug, Clone)]
pub(crate) struct JoinMuxPart {
    pub media: PathBuf,
    pub title: String,
    pub subtitles: Vec<PathBuf>,
    pub danmaku: Vec<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct JoinMuxTrack {
    pub key: String,
    pub path: PathBuf,
}

#[derive(Debug, Clone)]
pub(crate) struct JoinMuxResult {
    pub output: PathBuf,
    /// Segment boundaries in the output timeline, as half-open ranges in microseconds.
    pub ranges: Vec<(u64, u64)>,
    /// Per-language combined ASS sidecars; the same tracks are embedded in the MKV.
    pub combined_tracks: Vec<JoinMuxTrack>,
    /// Native VTT sidecars retained beside the MKV when Matroska loses VTT styling.
    pub vtt_tracks: Vec<JoinMuxTrack>,
    /// A bounded explanation when optional combined ASS coverage is partial.
    pub combined_warning: Option<String>,
}

#[derive(Debug, Clone)]
struct PartMedia {
    part: JoinMuxPart,
    path: PathBuf,
    duration_us: u64,
    streams: Vec<StreamInfo>,
    chapters: Vec<MediaChapter>,
    packet_bounds: PacketBounds,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct StreamSignature {
    codec_type: String,
    codec_name: String,
    profile: Option<String>,
    level: Option<i64>,
    width: Option<u64>,
    height: Option<u64>,
    coded_width: Option<u64>,
    coded_height: Option<u64>,
    pix_fmt: Option<String>,
    sample_fmt: Option<String>,
    sample_rate: Option<String>,
    channels: Option<u64>,
    channel_layout: Option<String>,
    bits_per_sample: Option<u64>,
    bits_per_raw_sample: Option<String>,
    field_order: Option<String>,
    color_range: Option<String>,
    color_space: Option<String>,
    color_transfer: Option<String>,
    color_primaries: Option<String>,
    time_base: String,
    extradata_size: Option<u64>,
    extradata_hash: Option<String>,
    dispositions: Vec<(String, bool)>,
    language: Option<String>,
    title: Option<String>,
}

#[derive(Debug, Clone)]
struct StreamInfo {
    index: usize,
    signature: StreamSignature,
    start_us: Option<i64>,
    duration_us: Option<u64>,
}

#[derive(Debug, Clone)]
struct PacketStreamMetrics {
    count: u64,
    min_pts_us: i64,
    max_end_us: i64,
    hasher: Sha256,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PacketStreamSummary {
    count: u64,
    start_us: i64,
    end_us: i64,
    digest: [u8; 32],
}

#[derive(Debug, Clone)]
struct PacketBounds {
    start_us: i64,
    end_us: i64,
    by_stream: BTreeMap<usize, PacketStreamSummary>,
    by_segment: Vec<BTreeMap<usize, PacketStreamSummary>>,
}

#[derive(Debug, Clone)]
struct MediaChapter {
    start_us: u64,
    end_us: u64,
    title: Option<String>,
}

#[derive(Debug)]
struct ProbeResult {
    format_name: String,
    format_duration_us: Option<u64>,
    streams: Vec<StreamInfo>,
    chapters: Vec<MediaChapter>,
    packet_bounds: Option<PacketBounds>,
}

#[derive(Debug)]
struct ProcessOutput {
    status: ExitStatus,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

#[derive(Debug)]
struct ParsedPart {
    media: PartMedia,
    subtitles: BTreeMap<String, SidecarDocument>,
    danmaku: Option<AssDocument>,
}

#[derive(Debug, Clone)]
struct SidecarDocument {
    format: SidecarFormat,
    original_text: String,
    /// Plain SRT/VTT can remain a native timed track even when optional ASS conversion fails.
    ass: Option<AssDocument>,
    ass_conversion_warning: Option<String>,
}

#[derive(Debug, Clone)]
struct AssDocument {
    sections: Vec<AssSection>,
    event_format: Vec<String>,
    events: Vec<AssEvent>,
    play_resolution: Option<(u32, u32)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AssSection {
    name: String,
    lines: Vec<String>,
}

#[derive(Debug, Clone)]
struct AssEvent {
    kind: String,
    fields: Vec<String>,
    start_us: u64,
    end_us: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SidecarFormat {
    Ass,
    Srt,
    Vtt,
}

#[derive(Debug, Clone, Copy)]
enum GeneratedTrackKind {
    Subtitle,
    Danmaku,
    Combined,
}

#[derive(Debug, Clone)]
struct GeneratedTrack {
    key: String,
    path: PathBuf,
    format: SidecarFormat,
    kind: GeneratedTrackKind,
}

impl GeneratedTrack {
    fn new(key: &str, path: PathBuf, format: SidecarFormat, kind: GeneratedTrackKind) -> Self {
        Self {
            key: key.to_string(),
            path,
            format,
            kind,
        }
    }
}

impl SidecarFormat {
    fn extension(self) -> &'static str {
        match self {
            Self::Ass => "ass",
            Self::Srt => "srt",
            Self::Vtt => "vtt",
        }
    }
}

/// Joins local pages with stream copy, and writes rebased ASS tracks under `staging`.
///
/// The caller owns source retention and publication. XML danmaku files are deliberately
/// ignored here: they remain untouched for the caller's separate raw-XML handling.
pub(crate) async fn mux_parts(
    config: &AppConfig,
    parts: &[JoinMuxPart],
    staging: &Path,
) -> Result<JoinMuxResult> {
    validate_staging_directory(staging)?;
    ensure!(
        (2..=MAX_PARTS).contains(&parts.len()),
        "Bilibili page join requires between 2 and {MAX_PARTS} parts"
    );

    let ffmpeg = config.tools.ffmpeg.clone();
    let ffprobe = ffprobe_program(&ffmpeg);
    let work_dir = JoinWorkDirectory::create(staging)?;
    let mut artifacts = PartialJoinArtifacts::new(staging.join("joined.mkv"));
    let mut parsed_parts = Vec::with_capacity(parts.len());
    for (index, part) in parts.iter().enumerate() {
        ensure!(
            part.subtitles.len().saturating_add(part.danmaku.len()) <= MAX_SIDECARS_PER_PART,
            "Bilibili page {} has too many subtitle or danmaku sidecars",
            index + 1
        );
        let path = verified_local_path(&part.media, "primary media")?;
        let mut probe = probe_media(&ffprobe, &path).await?;
        probe.packet_bounds =
            Some(scan_packet_timeline(&ffprobe, &path, &probe.streams, None).await?);
        let media = media_from_probe(part.clone(), path, probe)
            .with_context(|| format!("Bilibili page {} is not safe to join", index + 1))?;
        parsed_parts.push(parse_part_sidecars(media)?);
    }

    validate_stream_compatibility(&parsed_parts)?;
    let ranges = segment_ranges(&parsed_parts)?;
    let output = staging.join("joined.mkv");
    ensure_absent(&output)?;
    artifacts.track(output.clone());

    let mut generated_tracks = assemble_subtitle_documents(&parsed_parts, &ranges, &work_dir.path)?;
    let danmaku_document = assemble_danmaku_document(&parsed_parts, &ranges)?;
    let danmaku_track = match &danmaku_document {
        Some(document) => Some(write_ass_file(
            &work_dir.path,
            "joined.danmaku.ass",
            document,
        )?),
        None => None,
    };
    let (combined_documents, mut combined_warnings) = if let Some(danmaku) = &danmaku_document {
        assemble_combined_documents(&parsed_parts, &ranges, danmaku)
    } else {
        (Vec::new(), Vec::new())
    };
    if danmaku_document.is_some()
        && parsed_parts.iter().any(|part| {
            part.media
                .streams
                .iter()
                .any(|stream| stream.signature.codec_type == "subtitle")
        })
    {
        combined_warnings.push(
            "Select the original subtitle track in the MKV to display embedded subtitles."
                .to_string(),
        );
    }
    let combined_tracks = combined_documents
        .into_iter()
        .map(|(key, document)| {
            let filename = format!("joined.subtitles-and-danmaku.{}.ass", safe_track_key(&key));
            let path = write_ass_file(staging, &filename, &document)?;
            artifacts.track(path.clone());
            Ok(JoinMuxTrack { key, path })
        })
        .collect::<Result<Vec<_>>>()?;
    let combined_warning = (!combined_warnings.is_empty()).then(|| {
        combined_warnings
            .join(" ")
            .chars()
            .take(600)
            .collect::<String>()
    });

    if let Some(path) = danmaku_track {
        generated_tracks.push(GeneratedTrack::new(
            "danmaku",
            path,
            SidecarFormat::Ass,
            GeneratedTrackKind::Danmaku,
        ));
    }
    generated_tracks.extend(combined_tracks.iter().map(|track| {
        GeneratedTrack::new(
            &track.key,
            track.path.clone(),
            SidecarFormat::Ass,
            GeneratedTrackKind::Combined,
        )
    }));
    let vtt_tracks = publish_vtt_tracks(&generated_tracks, staging, &mut artifacts)?;
    let chapter_path = write_chapters_file(&work_dir.path, &parsed_parts, &ranges)?;
    let manifest = concat_manifest(&parsed_parts)?;
    let mux_result = run_mux(
        &ffmpeg,
        &output,
        &manifest,
        &chapter_path,
        &generated_tracks,
        &parsed_parts,
    )
    .await;
    mux_result?;

    let mut output_probe = probe_media(&ffprobe, &output).await?;
    let expected_counts = parsed_parts
        .iter()
        .map(|part| {
            part.media
                .streams
                .iter()
                .filter(|stream| {
                    matches!(
                        stream.signature.codec_type.as_str(),
                        "video" | "audio" | "subtitle"
                    )
                })
                .map(|stream| {
                    let count = part
                        .media
                        .packet_bounds
                        .by_stream
                        .get(&stream.index)
                        .map_or(0, |summary| summary.count);
                    Ok((stream.index, count))
                })
                .collect::<Result<BTreeMap<_, _>>>()
        })
        .collect::<Result<Vec<_>>>()?;
    output_probe.packet_bounds = Some(
        scan_packet_timeline(
            &ffprobe,
            &output,
            &output_probe.streams,
            Some(&expected_counts),
        )
        .await?,
    );
    let actual_ranges =
        validate_mux_output(&output_probe, &parsed_parts, &generated_tracks, &ranges)?;
    validate_full_decode(&ffmpeg, &output).await?;
    validate_file_path_unchanged(&output)?;

    artifacts.commit();
    drop(work_dir);
    Ok(JoinMuxResult {
        output,
        ranges: actual_ranges,
        combined_tracks,
        vtt_tracks,
        combined_warning,
    })
}

fn ffprobe_program(ffmpeg: &Path) -> PathBuf {
    let sibling = ffmpeg
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| {
            if name.eq_ignore_ascii_case("ffmpeg.exe") {
                Some(ffmpeg.with_file_name("ffprobe.exe"))
            } else if name.eq_ignore_ascii_case("ffmpeg") {
                Some(ffmpeg.with_file_name("ffprobe"))
            } else {
                None
            }
        });
    sibling
        .filter(|path| path.components().count() > 1 && path.is_file())
        .unwrap_or_else(|| PathBuf::from("ffprobe"))
}

/// Chooses the demuxer from the filename before FFmpeg opens the file, then checks
/// its container signature so a renamed playlist or concat manifest is rejected.
fn media_demuxer(path: &Path) -> Result<&'static str> {
    let extension = path
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let (demuxer, expected_signature) = match extension.as_str() {
        "mp4" | "m4v" => ("mov", b"ftyp".as_slice()),
        "mkv" => ("matroska", b"\x1a\x45\xdf\xa3".as_slice()),
        _ => bail!(
            "unsupported media extension {}; only local MP4, M4V, or MKV inputs can be joined",
            path.extension()
                .and_then(|extension| extension.to_str())
                .unwrap_or("(none)")
        ),
    };
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    options.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    let mut file = options
        .open(path)
        .with_context(|| format!("failed to open local media {}", path.display()))?;
    let mut header = [0_u8; 8];
    let count = file
        .read(&mut header)
        .with_context(|| format!("failed to read media signature {}", path.display()))?;
    let signature = if demuxer == "mov" {
        count >= 8 && &header[4..8] == expected_signature
    } else {
        count >= expected_signature.len() && &header[..4] == expected_signature
    };
    ensure!(
        signature,
        "media file signature does not match its supported container extension: {}",
        path.display()
    );
    Ok(demuxer)
}

async fn probe_media(ffprobe: &Path, path: &Path) -> Result<ProbeResult> {
    let demuxer = media_demuxer(path)?;
    let args = [
        "-v",
        "error",
        "-protocol_whitelist",
        "file",
        "-format_whitelist",
        demuxer,
        "-f",
        demuxer,
        "-analyzeduration",
        "10000000",
        "-probesize",
        "10000000",
        "-show_format",
        "-show_streams",
        "-show_chapters",
        "-show_data_hash",
        "sha256",
        "-of",
        "json",
    ];
    let output = run_bounded_command(
        ffprobe,
        &args,
        Some(path),
        None,
        MAX_PROBE_BYTES,
        MEDIA_PROBE_TIMEOUT,
    )
    .await
    .with_context(|| format!("failed to inspect local media {}", path.display()))?;
    ensure_success(&output, ffprobe, "media inspection")?;
    let value: Value = serde_json::from_slice(&output.stdout)
        .context("ffprobe returned invalid JSON while inspecting joined media")?;
    parse_probe_result(&value)
}

fn parse_probe_result(value: &Value) -> Result<ProbeResult> {
    let format = value
        .get("format")
        .and_then(Value::as_object)
        .context("ffprobe omitted format metadata")?;
    let format_name =
        string_field(format.get("format_name")).context("ffprobe omitted the container format")?;
    let format_duration_us = optional_seconds_us(format.get("duration"))?;
    let stream_values = value
        .get("streams")
        .and_then(Value::as_array)
        .context("ffprobe omitted its stream list")?;
    ensure!(
        !stream_values.is_empty() && stream_values.len() <= MAX_STREAMS,
        "media stream count is empty or exceeds the supported limit of {MAX_STREAMS}"
    );
    let streams = stream_values
        .iter()
        .map(parse_stream_info)
        .collect::<Result<Vec<_>>>()?;
    let chapter_values = value
        .get("chapters")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    ensure!(
        chapter_values.len() <= MAX_CHAPTERS,
        "media chapter count exceeds the supported limit"
    );
    let chapters = chapter_values
        .iter()
        .map(parse_chapter)
        .collect::<Result<Vec<_>>>()?;
    Ok(ProbeResult {
        format_name,
        format_duration_us,
        streams,
        chapters,
        packet_bounds: None,
    })
}

fn parse_stream_info(value: &Value) -> Result<StreamInfo> {
    let object = value
        .as_object()
        .context("ffprobe returned a malformed stream entry")?;
    let codec_type = string_field(object.get("codec_type"))
        .context("ffprobe returned a stream without a codec type")?;
    ensure!(
        matches!(codec_type.as_str(), "video" | "audio" | "subtitle"),
        "unsupported embedded stream type `{codec_type}`; join stopped to preserve every track"
    );
    let codec_name = string_field(object.get("codec_name"))
        .context("ffprobe returned a stream without a codec name")?;
    let time_base = string_field(object.get("time_base"))
        .context("ffprobe returned a stream without a time base")?;
    ensure!(
        valid_time_base(&time_base),
        "invalid stream time base `{time_base}`"
    );
    let disposition = object
        .get("disposition")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let disposition_names = [
        "default",
        "dub",
        "original",
        "comment",
        "lyrics",
        "karaoke",
        "forced",
        "hearing_impaired",
        "visual_impaired",
        "clean_effects",
        "attached_pic",
        "timed_thumbnails",
        "captions",
        "descriptions",
        "metadata",
        "dependent",
        "still_image",
    ];
    let index = object
        .get("index")
        .and_then(Value::as_u64)
        .and_then(|value| usize::try_from(value).ok())
        .context("ffprobe returned a stream without an index")?;
    let signature = StreamSignature {
        codec_type: codec_type.clone(),
        codec_name,
        profile: string_field(object.get("profile")),
        level: signed_integer_field(object.get("level")),
        width: integer_field(object.get("width")),
        height: integer_field(object.get("height")),
        coded_width: integer_field(object.get("coded_width")),
        coded_height: integer_field(object.get("coded_height")),
        pix_fmt: string_field(object.get("pix_fmt")),
        sample_fmt: string_field(object.get("sample_fmt")),
        sample_rate: string_field(object.get("sample_rate")),
        channels: integer_field(object.get("channels")),
        channel_layout: string_field(object.get("channel_layout")),
        bits_per_sample: integer_field(object.get("bits_per_sample")),
        bits_per_raw_sample: string_field(object.get("bits_per_raw_sample")),
        field_order: string_field(object.get("field_order")),
        color_range: string_field(object.get("color_range")),
        color_space: string_field(object.get("color_space")),
        color_transfer: string_field(object.get("color_transfer")),
        color_primaries: string_field(object.get("color_primaries")),
        time_base,
        extradata_size: integer_field(object.get("extradata_size")),
        extradata_hash: string_field(object.get("extradata_hash")),
        dispositions: disposition_names
            .into_iter()
            .map(|name| {
                let enabled = disposition
                    .get(name)
                    .and_then(Value::as_u64)
                    .is_some_and(|value| value != 0);
                (name.to_string(), enabled)
            })
            .collect(),
        language: value
            .get("tags")
            .and_then(Value::as_object)
            .and_then(|tags| tags.get("language"))
            .and_then(Value::as_str)
            .map(str::to_string),
        title: value
            .get("tags")
            .and_then(Value::as_object)
            .and_then(|tags| tags.get("title"))
            .and_then(Value::as_str)
            .map(str::to_string),
    };
    Ok(StreamInfo {
        index,
        signature,
        start_us: optional_seconds_signed_us(object.get("start_time"))?,
        duration_us: optional_seconds_us(object.get("duration"))?,
    })
}

fn parse_chapter(value: &Value) -> Result<MediaChapter> {
    let object = value
        .as_object()
        .context("ffprobe returned a malformed chapter entry")?;
    let start = chapter_timestamp_us(object, "start")?;
    let end = chapter_timestamp_us(object, "end")?;
    ensure!(end > start, "media contains an empty or negative chapter");
    let title = object
        .get("tags")
        .and_then(Value::as_object)
        .and_then(|tags| tags.get("title"))
        .and_then(Value::as_str)
        .map(str::to_string);
    Ok(MediaChapter {
        start_us: start,
        end_us: end,
        title,
    })
}

fn chapter_timestamp_us(object: &serde_json::Map<String, Value>, name: &str) -> Result<u64> {
    let ticks = object
        .get(name)
        .and_then(Value::as_i64)
        .with_context(|| format!("ffprobe chapter is missing `{name}`"))?;
    let time_base = string_field(object.get("time_base"))
        .context("ffprobe chapter is missing its time base")?;
    let (numerator, denominator) = parse_time_base(&time_base)
        .with_context(|| format!("invalid chapter time base `{time_base}`"))?;
    let value = (ticks as i128)
        .checked_mul(numerator as i128)
        .and_then(|value| value.checked_mul(1_000_000))
        .context("chapter timestamp overflow")?
        / denominator as i128;
    u64::try_from(value).context("chapter timestamp is negative or too large")
}

fn media_from_probe(part: JoinMuxPart, path: PathBuf, probe: ProbeResult) -> Result<PartMedia> {
    let format_names = probe.format_name.split(',').collect::<BTreeSet<_>>();
    ensure!(
        format_names
            .iter()
            .any(|format| matches!(*format, "mp4" | "mov" | "matroska")),
        "unsupported media container `{}`; only local MP4 or Matroska inputs can be joined",
        probe.format_name
    );
    ensure!(
        probe
            .streams
            .iter()
            .any(|stream| stream.signature.codec_type == "video"),
        "primary media must contain a video stream"
    );
    let packet_bounds = probe
        .packet_bounds
        .as_ref()
        .context("ffprobe did not measure the media packet timeline")?;
    let video_streams = probe
        .streams
        .iter()
        .filter(|stream| stream.signature.codec_type == "video")
        .collect::<Vec<_>>();
    let mut video_summaries = Vec::with_capacity(video_streams.len());
    for stream in &video_streams {
        let packets = packet_bounds
            .by_stream
            .get(&stream.index)
            .with_context(|| {
                format!("ffprobe did not measure video stream {}", stream.index + 1)
            })?;
        ensure!(packets.count > 0, "ffprobe found an empty video stream");
        video_summaries.push(packets);
    }
    let reference_video = video_summaries
        .first()
        .copied()
        .context("media has no video packet timeline")?;
    for summary in video_summaries.iter().skip(1) {
        ensure!(
            summary.start_us.abs_diff(reference_video.start_us) <= 50_000
                && summary.end_us.abs_diff(reference_video.end_us) <= 50_000,
            "embedded video tracks do not share one presentation timeline"
        );
    }
    for stream in &probe.streams {
        if !matches!(stream.signature.codec_type.as_str(), "video" | "audio") {
            continue;
        }
        let Some(packets) = packet_bounds.by_stream.get(&stream.index) else {
            bail!("ffprobe did not measure A/V stream {}", stream.index + 1);
        };
        ensure!(packets.count > 0, "ffprobe found an empty A/V stream");
        if let Some(header_start) = stream.start_us {
            ensure!(
                header_start.abs_diff(packets.start_us) <= 500_000,
                "A/V stream start header differs from its measured packet timeline by more than 500 ms"
            );
        }
        if let Some(header_duration) = stream.duration_us {
            let measured_duration = u64::try_from(packets.end_us - packets.start_us)
                .context("measured stream duration is negative")?;
            ensure!(
                header_duration.abs_diff(measured_duration) <= 500_000,
                "A/V stream duration header differs from its measured packet timeline by more than 500 ms"
            );
        }
    }
    let embedded_subtitles = probe
        .streams
        .iter()
        .filter(|stream| stream.signature.codec_type == "subtitle")
        .filter_map(|stream| {
            packet_bounds
                .by_stream
                .get(&stream.index)
                .map(|packets| (stream.index, packets))
        })
        .collect::<Vec<_>>();
    validate_embedded_subtitle_bounds(&embedded_subtitles, reference_video)?;
    ensure!(
        reference_video.start_us.unsigned_abs() <= 50_000,
        "video starts away from timestamp zero; join stopped rather than shifting the video timeline"
    );
    let measured_video_duration = reference_video
        .end_us
        .checked_sub(reference_video.start_us)
        .context("video presentation duration overflow")?;
    ensure!(
        measured_video_duration > 0,
        "video has no positive presentation duration"
    );
    let duration_us = u64::try_from(measured_video_duration)
        .context("video presentation duration is negative")?;
    if !probe
        .streams
        .iter()
        .any(|stream| stream.signature.codec_type == "subtitle")
        && let Some(format_duration) = probe.format_duration_us
    {
        ensure!(
            format_duration.abs_diff(duration_us) <= 500_000,
            "container duration differs from measured video packets by more than 500 ms"
        );
    }
    ensure!(
        duration_us <= MAX_MEDIA_DURATION_US,
        "media duration exceeds the supported seven-day limit"
    );
    ensure!(
        probe
            .chapters
            .iter()
            .all(|chapter| chapter.end_us <= duration_us.saturating_add(250_000)),
        "media contains a chapter beyond its presentation duration"
    );
    Ok(PartMedia {
        part,
        path,
        duration_us,
        streams: probe.streams,
        chapters: probe.chapters,
        packet_bounds: probe
            .packet_bounds
            .context("measured packet timeline disappeared during validation")?,
    })
}

fn validate_embedded_subtitle_bounds(
    subtitles: &[(usize, &PacketStreamSummary)],
    video: &PacketStreamSummary,
) -> Result<()> {
    for (stream_index, subtitle) in subtitles {
        ensure!(
            subtitle.start_us >= video.start_us && subtitle.end_us <= video.end_us,
            "embedded subtitle stream {} extends outside its page's measured video bounds; join stopped to prevent cross-page subtitle leakage",
            stream_index + 1
        );
    }
    Ok(())
}

fn validate_stream_compatibility(parts: &[ParsedPart]) -> Result<()> {
    let reference = &parts[0].media.streams;
    for (part_index, part) in parts.iter().enumerate().skip(1) {
        ensure!(
            part.media.streams.len() == reference.len(),
            "Bilibili page {} has a different embedded stream count; nothing was dropped",
            part_index + 1
        );
        for (stream_index, (expected, actual)) in
            reference.iter().zip(&part.media.streams).enumerate()
        {
            ensure!(
                expected.signature == actual.signature,
                "Bilibili page {} embedded stream {} is incompatible (codec, layout, time base, or codec configuration changed); join stopped",
                part_index + 1,
                stream_index + 1
            );
        }
    }
    Ok(())
}

fn segment_ranges(parts: &[ParsedPart]) -> Result<Vec<(u64, u64)>> {
    let first_start = parts
        .first()
        .context("joined media has no parts")?
        .media
        .packet_bounds
        .start_us;
    let mut offset = u64::try_from(first_start.saturating_neg()).unwrap_or(0);
    let mut ranges = Vec::with_capacity(parts.len());
    for part in parts {
        let video = primary_video_summary(&part.media)?;
        let relative_start = u64::try_from(video.start_us.max(0))
            .context("video presentation start is negative after normalization")?;
        let start = offset
            .checked_add(relative_start)
            .context("joined video presentation start overflow")?;
        let end = offset
            .checked_add(u64::try_from(video.end_us).context("video presentation end is negative")?)
            .context("joined video presentation end overflow")?;
        ensure!(end > start, "video segment has an empty presentation range");
        ranges.push((start, end));
        offset = offset
            .checked_add(part.media.duration_us)
            .context("joined presentation duration overflow")?;
    }
    Ok(ranges)
}

fn primary_video_summary(media: &PartMedia) -> Result<&PacketStreamSummary> {
    let stream = media
        .streams
        .iter()
        .find(|stream| stream.signature.codec_type == "video")
        .context("media has no video stream")?;
    media
        .packet_bounds
        .by_stream
        .get(&stream.index)
        .with_context(|| format!("video stream {} has no measured packets", stream.index + 1))
}

fn optional_seconds_us(value: Option<&Value>) -> Result<Option<u64>> {
    let Some(value) = value else {
        return Ok(None);
    };
    let seconds = if let Some(text) = value.as_str() {
        text.parse::<f64>().context("invalid ffprobe duration")?
    } else {
        value.as_f64().context("invalid ffprobe duration")?
    };
    ensure!(
        seconds.is_finite() && seconds > 0.0,
        "ffprobe duration is not positive"
    );
    let micros = seconds * 1_000_000.0;
    ensure!(micros <= u64::MAX as f64, "ffprobe duration is too large");
    Ok(Some(micros.round() as u64))
}

fn optional_seconds_signed_us(value: Option<&Value>) -> Result<Option<i64>> {
    let Some(value) = value else {
        return Ok(None);
    };
    let seconds = if let Some(text) = value.as_str() {
        text.parse::<f64>().context("invalid ffprobe timestamp")?
    } else {
        value.as_f64().context("invalid ffprobe timestamp")?
    };
    ensure!(seconds.is_finite(), "ffprobe timestamp is not finite");
    let micros = seconds * 1_000_000.0;
    ensure!(
        micros >= i64::MIN as f64 && micros <= i64::MAX as f64,
        "ffprobe timestamp is out of range"
    );
    Ok(Some(micros.round() as i64))
}

fn string_field(value: Option<&Value>) -> Option<String> {
    value.and_then(Value::as_str).map(str::to_string)
}

fn integer_field(value: Option<&Value>) -> Option<u64> {
    value.and_then(Value::as_u64)
}

fn signed_integer_field(value: Option<&Value>) -> Option<i64> {
    value.and_then(Value::as_i64)
}

fn valid_time_base(value: &str) -> bool {
    parse_time_base(value).is_ok()
}

fn parse_time_base(value: &str) -> Result<(u64, u64)> {
    let (numerator, denominator) = value
        .split_once('/')
        .context("time base must be a fraction")?;
    let numerator = numerator
        .parse::<u64>()
        .context("invalid time-base numerator")?;
    let denominator = denominator
        .parse::<u64>()
        .context("invalid time-base denominator")?;
    ensure!(
        numerator > 0 && denominator > 0,
        "time base must be positive"
    );
    Ok((numerator, denominator))
}

fn parse_part_sidecars(media: PartMedia) -> Result<ParsedPart> {
    let mut subtitles = BTreeMap::new();
    for path in &media.part.subtitles {
        let Some(format) = sidecar_format(path)? else {
            bail!(
                "unsupported subtitle sidecar format {}; join stopped to avoid dropping it",
                path.display()
            );
        };
        let key = subtitle_key(path);
        let text = read_limited_utf8(path, MAX_SIDECAR_BYTES)?;
        if matches!(format, SidecarFormat::Srt | SidecarFormat::Vtt) {
            validate_native_subtitle(&text, format)
                .with_context(|| format!("invalid subtitle sidecar {}", path.display()))?;
        }
        let (ass, ass_conversion_warning) = optional_combined_ass(&text, format)
            .with_context(|| format!("could not preserve subtitle sidecar {}", path.display()))?;
        let document = SidecarDocument {
            format,
            original_text: text,
            ass,
            ass_conversion_warning,
        };
        ensure!(
            subtitles.insert(key.clone(), document).is_none(),
            "Bilibili page contains more than one subtitle sidecar for language key `{key}`"
        );
    }

    let mut danmaku = None;
    for path in &media.part.danmaku {
        let extension = path
            .extension()
            .and_then(|extension| extension.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if extension == "xml" {
            // Raw XML is kept at its source path and handled by the caller.
            continue;
        }
        ensure!(
            extension == "ass",
            "unsupported danmaku sidecar format {}; only time-based ASS can be joined",
            path.display()
        );
        ensure!(
            danmaku.is_none(),
            "Bilibili page contains multiple ASS danmaku sidecars"
        );
        let text = read_limited_utf8(path, MAX_SIDECAR_BYTES)?;
        danmaku =
            Some(parse_ass(&text).with_context(|| {
                format!("could not preserve danmaku sidecar {}", path.display())
            })?);
    }

    ensure!(
        subtitles.len() <= MAX_SUBTITLE_TRACKS,
        "subtitle language count exceeds the supported limit of {MAX_SUBTITLE_TRACKS}"
    );
    Ok(ParsedPart {
        media,
        subtitles,
        danmaku,
    })
}

fn sidecar_format(path: &Path) -> Result<Option<SidecarFormat>> {
    let extension = path
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    Ok(match extension.as_str() {
        "ass" => Some(SidecarFormat::Ass),
        "srt" => Some(SidecarFormat::Srt),
        "vtt" => Some(SidecarFormat::Vtt),
        _ => None,
    })
}

fn subtitle_key(path: &Path) -> String {
    let stem = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("");
    let lower = stem.to_ascii_lowercase();
    for marker in [".subtitle-", "_subtitle-", "subtitle-", "subtitle_"] {
        if let Some(index) = lower.rfind(marker) {
            let key = stem[index + marker.len()..].trim();
            if !key.is_empty() {
                return normalize_language_key(key);
            }
        }
    }
    if let Some((_, suffix)) = stem.rsplit_once('.')
        && is_explicit_language_qualifier(suffix)
    {
        return normalize_language_key(suffix);
    }
    "und".to_string()
}

fn is_explicit_language_qualifier(value: &str) -> bool {
    let parts = value.split('-').collect::<Vec<_>>();
    (2..=3).contains(&parts.first().map_or(0, |part| part.len()))
        && parts.iter().all(|part| {
            !part.is_empty()
                && part.len() <= 8
                && part.bytes().all(|byte| byte.is_ascii_alphanumeric())
        })
        && parts[0].bytes().all(|byte| byte.is_ascii_alphabetic())
}

fn normalize_language_key(value: &str) -> String {
    let safe = safe_track_key(value);
    let mut output = String::with_capacity(safe.len().min(32));
    let mut previous_hyphen = true;
    for character in safe
        .chars()
        .take(32)
        .map(|character| character.to_ascii_lowercase())
    {
        if character == '-' {
            if !previous_hyphen && output.len() < 32 {
                output.push('-');
            }
            previous_hyphen = true;
        } else {
            output.push(character);
            previous_hyphen = false;
        }
    }
    while output.ends_with('-') {
        output.pop();
    }
    if output.is_empty() {
        "und".to_string()
    } else {
        output
    }
}

fn safe_track_key(key: &str) -> String {
    let mut output = String::with_capacity(key.len().min(32));
    let mut previous_hyphen = true;
    for character in key
        .chars()
        .take(32)
        .map(|character| character.to_ascii_lowercase())
    {
        if character.is_ascii_alphanumeric() {
            output.push(character);
            previous_hyphen = false;
        } else if !previous_hyphen && output.len() < 32 {
            output.push('-');
            previous_hyphen = true;
        }
    }
    while output.ends_with('-') {
        output.pop();
    }
    if output.is_empty() {
        "und".to_string()
    } else {
        output
    }
}

fn parse_sidecar(text: &str, format: SidecarFormat) -> Result<AssDocument> {
    match format {
        SidecarFormat::Ass => parse_ass(text),
        SidecarFormat::Srt => parse_srt(text),
        SidecarFormat::Vtt => parse_vtt(text),
    }
}

fn optional_combined_ass(
    text: &str,
    format: SidecarFormat,
) -> Result<(Option<AssDocument>, Option<String>)> {
    match parse_sidecar(text, format) {
        Ok(document) => Ok((Some(document), None)),
        Err(_error) if matches!(format, SidecarFormat::Srt | SidecarFormat::Vtt) => {
            Ok((None, Some(PLAIN_ASS_CONVERSION_WARNING.to_string())))
        }
        Err(error) => Err(error),
    }
}

fn parse_ass(text: &str) -> Result<AssDocument> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut sections = Vec::<AssSection>::new();
    let mut current: Option<AssSection> = None;
    let mut event_format = None;
    let mut events = Vec::new();
    for raw_line in text.lines() {
        let line = raw_line.trim_end_matches('\r');
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            if let Some(section) = current.take() {
                sections.push(section);
            }
            current = Some(AssSection {
                name: trimmed[1..trimmed.len() - 1].trim().to_string(),
                lines: Vec::new(),
            });
            continue;
        }
        let Some(section) = current.as_mut() else {
            if trimmed.is_empty() || trimmed.starts_with(';') {
                continue;
            }
            bail!("ASS text contains content before its first section");
        };
        if section.name.eq_ignore_ascii_case("Events") {
            if let Some(format) = value_after_key(line, "Format") {
                ensure!(
                    event_format.is_none(),
                    "ASS contains more than one Events Format line"
                );
                event_format = Some(parse_event_format(format)?);
                section.lines.push(line.to_string());
                continue;
            }
            if let Some((kind, body)) = line.split_once(':')
                && (kind.eq_ignore_ascii_case("Dialogue") || kind.eq_ignore_ascii_case("Comment"))
            {
                let format = event_format
                    .as_ref()
                    .context("ASS event appeared before the Events Format line")?;
                events.push(parse_ass_event(kind, body.trim_start(), format)?);
                continue;
            }
        }
        section.lines.push(line.to_string());
    }
    if let Some(section) = current {
        sections.push(section);
    }
    ensure!(
        sections
            .iter()
            .any(|section| section.name.eq_ignore_ascii_case("Script Info")),
        "ASS sidecar has no Script Info section"
    );
    ensure!(
        sections.iter().any(|section| {
            section.name.eq_ignore_ascii_case("V4+ Styles")
                || section.name.eq_ignore_ascii_case("V4 Styles")
        }),
        "ASS sidecar has no style section"
    );
    ensure!(
        sections
            .iter()
            .any(|section| section.name.eq_ignore_ascii_case("Events")),
        "ASS sidecar has no Events section"
    );
    let event_format = event_format.context("ASS sidecar has no Events Format line")?;
    let play_resolution = parse_play_resolution(&sections)?;
    Ok(AssDocument {
        sections,
        event_format,
        events,
        play_resolution,
    })
}

fn value_after_key<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let (name, value) = line.split_once(':')?;
    name.trim()
        .eq_ignore_ascii_case(key)
        .then_some(value.trim())
}

fn parse_event_format(value: &str) -> Result<Vec<String>> {
    let fields = value
        .split(',')
        .map(|field| field.trim().to_string())
        .collect::<Vec<_>>();
    ensure!(fields.len() >= 4, "ASS Events Format has too few fields");
    let normalized = fields
        .iter()
        .map(|field| field.to_ascii_lowercase())
        .collect::<Vec<_>>();
    for required in ["start", "end", "text"] {
        ensure!(
            normalized.iter().any(|field| field == required),
            "ASS Events Format is missing `{required}`"
        );
    }
    Ok(fields)
}

fn parse_ass_event(kind: &str, body: &str, format: &[String]) -> Result<AssEvent> {
    let fields = body
        .splitn(format.len(), ',')
        .map(str::to_string)
        .collect::<Vec<_>>();
    ensure!(
        fields.len() == format.len(),
        "ASS event field count does not match its Format line"
    );
    let start_index = format_index(format, "start")?;
    let end_index = format_index(format, "end")?;
    let start_us = parse_ass_time(&fields[start_index])?;
    let end_us = parse_ass_time(&fields[end_index])?;
    ensure!(end_us >= start_us, "ASS event ends before it starts");
    Ok(AssEvent {
        kind: if kind.eq_ignore_ascii_case("Comment") {
            "Comment".to_string()
        } else {
            "Dialogue".to_string()
        },
        fields,
        start_us,
        end_us,
    })
}

fn format_index(format: &[String], name: &str) -> Result<usize> {
    format
        .iter()
        .position(|field| field.trim().eq_ignore_ascii_case(name))
        .with_context(|| format!("ASS Events Format is missing `{name}`"))
}

fn parse_play_resolution(sections: &[AssSection]) -> Result<Option<(u32, u32)>> {
    let Some(info) = sections
        .iter()
        .find(|section| section.name.eq_ignore_ascii_case("Script Info"))
    else {
        return Ok(None);
    };
    let width = info
        .lines
        .iter()
        .find_map(|line| value_after_key(line, "PlayResX"))
        .map(str::parse::<u32>)
        .transpose()
        .context("invalid ASS PlayResX")?;
    let height = info
        .lines
        .iter()
        .find_map(|line| value_after_key(line, "PlayResY"))
        .map(str::parse::<u32>)
        .transpose()
        .context("invalid ASS PlayResY")?;
    match (width, height) {
        (Some(width), Some(height)) if width > 0 && height > 0 => Ok(Some((width, height))),
        (None, None) => Ok(None),
        _ => bail!("ASS sidecar has incomplete or zero PlayRes dimensions"),
    }
}

fn parse_ass_time(value: &str) -> Result<u64> {
    let fields = value.trim().split(':').collect::<Vec<_>>();
    ensure!(fields.len() == 3, "invalid ASS timestamp `{value}`");
    let hours = fields[0]
        .parse::<u64>()
        .with_context(|| format!("invalid ASS timestamp `{value}`"))?;
    let minutes = fields[1]
        .parse::<u64>()
        .with_context(|| format!("invalid ASS timestamp `{value}`"))?;
    let (seconds, fraction) = fields[2]
        .split_once('.')
        .with_context(|| format!("invalid ASS timestamp `{value}`"))?;
    let seconds = seconds
        .parse::<u64>()
        .with_context(|| format!("invalid ASS timestamp `{value}`"))?;
    ensure!(
        minutes < 60 && seconds < 60,
        "invalid ASS timestamp `{value}`"
    );
    let width = fraction.len();
    ensure!((1..=3).contains(&width), "invalid ASS timestamp `{value}`");
    let fraction = fraction
        .parse::<u64>()
        .with_context(|| format!("invalid ASS timestamp `{value}`"))?;
    let micros_fraction = match width {
        1 => fraction * 100_000,
        2 => fraction * 10_000,
        _ => fraction * 1_000,
    };
    hours
        .checked_mul(3_600_000_000)
        .and_then(|value| value.checked_add(minutes * 60_000_000))
        .and_then(|value| value.checked_add(seconds * 1_000_000))
        .and_then(|value| value.checked_add(micros_fraction))
        .context("ASS timestamp overflow")
}

fn format_ass_time(time_us: u64) -> String {
    let centiseconds = time_us.saturating_add(5_000) / 10_000;
    let hours = centiseconds / 360_000;
    let minutes = (centiseconds / 6_000) % 60;
    let seconds = (centiseconds / 100) % 60;
    let fractional = centiseconds % 100;
    format!("{hours}:{minutes:02}:{seconds:02}.{fractional:02}")
}

fn parse_srt(text: &str) -> Result<AssDocument> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut document = default_ass_document()?;
    let lines = normalized.lines().collect::<Vec<_>>();
    let mut cursor = 0;
    while cursor < lines.len() {
        while cursor < lines.len() && lines[cursor].trim().is_empty() {
            cursor += 1;
        }
        if cursor >= lines.len() {
            break;
        }
        let time_line_index = if lines[cursor].contains("-->") {
            cursor
        } else {
            cursor + 1
        };
        ensure!(
            time_line_index < lines.len() && lines[time_line_index].contains("-->"),
            "SRT cue is missing its timestamp line"
        );
        let (start_us, end_us) = parse_subtitle_timing_line(lines[time_line_index], false)?;
        cursor = time_line_index + 1;
        let mut text_lines = Vec::new();
        while cursor < lines.len() && !lines[cursor].trim().is_empty() {
            text_lines.push(convert_simple_markup(lines[cursor])?);
            cursor += 1;
        }
        ensure!(!text_lines.is_empty(), "SRT cue has empty text");
        document
            .events
            .push(default_ass_event(start_us, end_us, text_lines.join("\\N")));
    }
    Ok(document)
}

fn parse_vtt(text: &str) -> Result<AssDocument> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let lines = normalized.lines().collect::<Vec<_>>();
    ensure!(
        lines
            .first()
            .is_some_and(|line| line.trim_start().starts_with("WEBVTT")),
        "VTT sidecar has no WEBVTT header"
    );
    let mut document = default_ass_document()?;
    let mut cursor = 1;
    while cursor < lines.len() {
        while cursor < lines.len() && lines[cursor].trim().is_empty() {
            cursor += 1;
        }
        if cursor >= lines.len() {
            break;
        }
        let marker = lines[cursor].trim();
        let timing_index = if lines[cursor].contains("-->") {
            cursor
        } else if lines
            .get(cursor + 1)
            .is_some_and(|line| line.contains("-->"))
        {
            cursor + 1
        } else if is_vtt_note_marker(marker) {
            cursor += 1;
            while cursor < lines.len() && !lines[cursor].trim().is_empty() {
                cursor += 1;
            }
            continue;
        } else {
            ensure!(
                !marker.eq_ignore_ascii_case("STYLE") && !marker.eq_ignore_ascii_case("REGION"),
                "VTT style and region blocks cannot be represented without loss"
            );
            bail!("VTT cue is missing its timestamp line");
        };
        let (start_us, end_us) = parse_subtitle_timing_line(lines[timing_index], true)?;
        cursor = timing_index + 1;
        let mut text_lines = Vec::new();
        while cursor < lines.len() && !lines[cursor].trim().is_empty() {
            text_lines.push(convert_simple_markup(lines[cursor])?);
            cursor += 1;
        }
        ensure!(!text_lines.is_empty(), "VTT cue has empty text");
        document
            .events
            .push(default_ass_event(start_us, end_us, text_lines.join("\\N")));
    }
    Ok(document)
}

fn is_vtt_note_marker(line: &str) -> bool {
    let marker = line.trim();
    marker.eq_ignore_ascii_case("NOTE")
        || marker
            .get(..5)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("NOTE "))
        || marker
            .get(..5)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("NOTE\t"))
}

fn parse_subtitle_timing_line(line: &str, vtt: bool) -> Result<(u64, u64)> {
    let (start, end) = line
        .split_once("-->")
        .context("subtitle cue is missing its timestamp separator")?;
    ensure!(
        end.split_whitespace().count() == 1,
        "subtitle cue positioning options cannot be represented without loss"
    );
    let start_us = parse_clock_timestamp(start.trim(), vtt)?;
    let end_us = parse_clock_timestamp(end.trim(), vtt)?;
    ensure!(end_us > start_us, "subtitle cue ends before it starts");
    Ok((start_us, end_us))
}

fn parse_clock_timestamp(value: &str, vtt: bool) -> Result<u64> {
    let fields = value.split(':').collect::<Vec<_>>();
    ensure!(
        (2..=3).contains(&fields.len()),
        "invalid subtitle timestamp `{value}`"
    );
    let (whole, fraction) = fields
        .last()
        .context("empty subtitle timestamp")?
        .split_once(if vtt { '.' } else { ',' })
        .with_context(|| format!("invalid subtitle timestamp `{value}`"))?;
    ensure!(
        (1..=3).contains(&fraction.len()),
        "invalid subtitle timestamp `{value}`"
    );
    let seconds = whole
        .parse::<u64>()
        .with_context(|| format!("invalid subtitle timestamp `{value}`"))?;
    ensure!(seconds < 60, "invalid subtitle timestamp `{value}`");
    let fraction = fraction
        .parse::<u64>()
        .with_context(|| format!("invalid subtitle timestamp `{value}`"))?;
    let micros_fraction = match fields
        .last()
        .unwrap_or(&"")
        .split_once('.')
        .or_else(|| fields.last().unwrap_or(&"").split_once(','))
    {
        Some((_, fraction_text)) => match fraction_text.len() {
            1 => fraction * 100_000,
            2 => fraction * 10_000,
            _ => fraction * 1_000,
        },
        None => 0,
    };
    let total_seconds = if fields.len() == 3 {
        let hours = fields[0]
            .parse::<u64>()
            .with_context(|| format!("invalid subtitle timestamp `{value}`"))?;
        let minutes = fields[1]
            .parse::<u64>()
            .with_context(|| format!("invalid subtitle timestamp `{value}`"))?;
        ensure!(minutes < 60, "invalid subtitle timestamp `{value}`");
        hours
            .checked_mul(3_600)
            .and_then(|value| value.checked_add(minutes * 60))
            .and_then(|value| value.checked_add(seconds))
            .context("subtitle timestamp overflow")?
    } else {
        let minutes = fields[0]
            .parse::<u64>()
            .with_context(|| format!("invalid subtitle timestamp `{value}`"))?;
        ensure!(
            minutes < 60,
            "two-field subtitle timestamps require minutes below 60"
        );
        minutes
            .checked_mul(60)
            .and_then(|value| value.checked_add(seconds))
            .context("subtitle timestamp overflow")?
    };
    total_seconds
        .checked_mul(1_000_000)
        .and_then(|value| value.checked_add(micros_fraction))
        .context("subtitle timestamp overflow")
}

fn validate_native_subtitle(text: &str, format: SidecarFormat) -> Result<usize> {
    ensure!(
        matches!(format, SidecarFormat::Srt | SidecarFormat::Vtt),
        "only SRT and VTT use native cue validation"
    );
    let normalized = text
        .strip_prefix('\u{feff}')
        .unwrap_or(text)
        .replace("\r\n", "\n")
        .replace('\r', "\n");
    let lines = normalized.lines().map(str::to_string).collect::<Vec<_>>();
    let mut cursor = 0;
    if format == SidecarFormat::Vtt {
        ensure!(
            lines
                .first()
                .is_some_and(|line| line.trim_start().starts_with("WEBVTT")),
            "VTT sidecar has no WEBVTT header"
        );
        while cursor < lines.len() && !lines[cursor].trim().is_empty() {
            cursor += 1;
        }
        ensure!(
            cursor < lines.len(),
            "VTT header is not separated from its cues"
        );
        cursor += 1;
    }

    let blocks = subtitle_blocks(&lines[cursor..]);
    let mut cue_count = 0_usize;
    for block in blocks {
        let Some((_, start_us, end_us)) = native_cue_timing(&block, format)? else {
            continue;
        };
        ensure!(end_us > start_us, "subtitle cue ends before it starts");
        cue_count = cue_count
            .checked_add(1)
            .context("subtitle cue count overflow")?;
        ensure!(
            cue_count <= MAX_SUBTITLE_CUES,
            "subtitle cue count exceeds the supported limit"
        );
    }
    Ok(cue_count)
}

const MAX_SUBTITLE_CUES: usize = 2_000_000;

fn subtitle_blocks(lines: &[String]) -> Vec<Vec<String>> {
    let mut blocks = Vec::new();
    let mut current = Vec::new();
    for line in lines {
        if line.trim().is_empty() {
            if !current.is_empty() {
                blocks.push(std::mem::take(&mut current));
            }
        } else {
            current.push(line.clone());
        }
    }
    if !current.is_empty() {
        blocks.push(current);
    }
    blocks
}

fn native_cue_timing(block: &[String], format: SidecarFormat) -> Result<Option<(usize, u64, u64)>> {
    let vtt = format == SidecarFormat::Vtt;
    let cue_timing_on_first_or_second_line = block.first().is_some_and(|line| line.contains("-->"))
        || block.get(1).is_some_and(|line| line.contains("-->"));
    if vtt
        && !cue_timing_on_first_or_second_line
        && let Some(first) = block.first().map(|line| line.trim())
        && (is_vtt_note_marker(first)
            || first.eq_ignore_ascii_case("STYLE")
            || first.eq_ignore_ascii_case("REGION"))
    {
        return Ok(None);
    }
    let timing_index = if block.first().is_some_and(|line| line.contains("-->")) {
        0
    } else if block.get(1).is_some_and(|line| line.contains("-->")) {
        1
    } else {
        bail!("subtitle cue is missing its timestamp line");
    };
    let (start_us, end_us) = parse_native_timing_line(&block[timing_index], vtt)?;
    ensure!(end_us > start_us, "subtitle cue ends before it starts");
    Ok(Some((timing_index, start_us, end_us)))
}

fn parse_native_timing_line(line: &str, vtt: bool) -> Result<(u64, u64)> {
    let (start, end) = line
        .split_once("-->")
        .context("subtitle cue is missing its timestamp separator")?;
    let end_token = end
        .split_whitespace()
        .next()
        .context("subtitle cue has no end timestamp")?;
    let start_us = parse_clock_timestamp(start.trim(), vtt)?;
    let end_us = parse_clock_timestamp(end_token, vtt)?;
    ensure!(end_us > start_us, "subtitle cue ends before it starts");
    Ok((start_us, end_us))
}

fn convert_simple_markup(line: &str) -> Result<String> {
    ensure!(
        !line.contains('{') && !line.contains('}'),
        "subtitle text contains literal ASS override braces and cannot be represented safely in combined ASS"
    );
    ensure!(
        !line.contains('\\'),
        "subtitle text contains a literal backslash that could interact with generated ASS syntax"
    );
    let mut output = String::with_capacity(line.len());
    let mut cursor = 0;
    while let Some(relative_start) = line[cursor..].find('<') {
        let start = cursor + relative_start;
        output.push_str(&line[cursor..start]);
        let relative_end = line[start..]
            .find('>')
            .context("subtitle contains an unterminated markup tag")?;
        let end = start + relative_end;
        let tag = line[start + 1..end].trim().to_ascii_lowercase();
        let override_tag = match tag.as_str() {
            "i" => "{\\i1}",
            "/i" => "{\\i0}",
            "b" => "{\\b1}",
            "/b" => "{\\b0}",
            "u" => "{\\u1}",
            "/u" => "{\\u0}",
            "br" | "br/" => "\\N",
            _ => bail!("subtitle markup `<{tag}>` cannot be represented without loss"),
        };
        output.push_str(override_tag);
        cursor = end + 1;
    }
    output.push_str(&line[cursor..]);
    Ok(output
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&nbsp;", "\u{00a0}")
        .replace("&lrm;", "\u{200e}")
        .replace("&rlm;", "\u{200f}")
        .replace("&amp;", "&"))
}

fn rebase_plain_subtitle(
    text: &str,
    format: SidecarFormat,
    offset_us: u64,
    duration_us: u64,
) -> Result<String> {
    ensure!(
        matches!(format, SidecarFormat::Srt | SidecarFormat::Vtt),
        "only SRT and VTT use plain subtitle rebasing"
    );
    validate_native_subtitle(text, format)?;
    let normalized = text
        .strip_prefix('\u{feff}')
        .unwrap_or(text)
        .replace("\r\n", "\n")
        .replace('\r', "\n");
    let lines = normalized.lines().map(str::to_string).collect::<Vec<_>>();
    let mut prefix = Vec::new();
    let mut cursor = 0;
    if format == SidecarFormat::Vtt {
        while cursor < lines.len() && !lines[cursor].trim().is_empty() {
            prefix.push(lines[cursor].clone());
            cursor += 1;
        }
        ensure!(
            cursor < lines.len(),
            "VTT header is not separated from its cues"
        );
        cursor += 1;
    }
    let mut output_blocks = Vec::new();
    for mut block in subtitle_blocks(&lines[cursor..]) {
        if let Some((timing_index, _, _)) = native_cue_timing(&block, format)? {
            let Some(timing) =
                rebase_timing_line(&block[timing_index], format, offset_us, duration_us)?
            else {
                continue;
            };
            block[timing_index] = timing;
            if format == SidecarFormat::Vtt {
                let cue_range = parse_native_timing_line(&block[timing_index], true)?;
                for line in block.iter_mut().skip(timing_index + 1) {
                    *line = rebase_vtt_inline_timestamps(line, offset_us, duration_us, cue_range)?;
                }
            }
        }
        output_blocks.push(block.join("\n"));
    }
    let body = output_blocks.join("\n\n");
    if format == SidecarFormat::Vtt {
        if body.is_empty() {
            Ok(format!("{}\n\n", prefix.join("\n")))
        } else {
            Ok(format!("{}\n\n{body}\n", prefix.join("\n")))
        }
    } else if body.is_empty() {
        Ok(String::new())
    } else {
        Ok(format!("{body}\n"))
    }
}

fn rebase_timing_line(
    line: &str,
    format: SidecarFormat,
    offset_us: u64,
    duration_us: u64,
) -> Result<Option<String>> {
    let (left, right) = line
        .split_once("-->")
        .context("subtitle cue is missing its timestamp separator")?;
    let start_token = left.trim();
    let right_trimmed = right.trim_start();
    let end_token_length = right_trimmed
        .find(char::is_whitespace)
        .unwrap_or(right_trimmed.len());
    let end_token = &right_trimmed[..end_token_length];
    let vtt = format == SidecarFormat::Vtt;
    let start_local = parse_clock_timestamp(start_token, vtt)?;
    let end_local = parse_clock_timestamp(end_token, vtt)?;
    if start_local >= duration_us {
        return Ok(None);
    }
    let visible_end_local = end_local.min(duration_us);
    if visible_end_local <= start_local {
        return Ok(None);
    }
    let start = start_local
        .checked_add(offset_us)
        .context("subtitle timestamp overflow while joining pages")?;
    let max_visible_end = duration_us
        .checked_add(offset_us)
        .context("subtitle timestamp overflow while joining pages")?;
    let end = visible_end_local
        .checked_add(offset_us)
        .context("subtitle timestamp overflow while joining pages")?;
    let clipped = end_local >= duration_us;
    let mut start_text = format_clock_timestamp(start, start_token, vtt);
    let mut rounded_start = parse_clock_timestamp(&start_text, vtt)?;
    if rounded_start < offset_us {
        start_text = format_clock_timestamp_ceil(offset_us, start_token, vtt);
        rounded_start = parse_clock_timestamp(&start_text, vtt)?;
    }
    let mut end_text = if clipped {
        format_clock_timestamp_floor(end, end_token, vtt)
    } else {
        format_clock_timestamp(end, end_token, vtt)
    };
    if parse_clock_timestamp(&end_text, vtt)? > max_visible_end {
        end_text = format_clock_timestamp_floor(max_visible_end, end_token, vtt);
    }
    let rounded_end = parse_clock_timestamp(&end_text, vtt)?;
    if rounded_end <= rounded_start {
        return Ok(None);
    }
    let left = replace_trimmed_timestamp(left, start_text);
    let leading = right.len() - right.trim_start().len();
    let end_token_length = right
        .trim_start()
        .find(char::is_whitespace)
        .unwrap_or(right.trim_start().len());
    let mut output = String::with_capacity(line.len() + 24);
    output.push_str(left.as_str());
    output.push_str("-->");
    output.push_str(&right[..leading]);
    output.push_str(&end_text);
    output.push_str(&right[leading + end_token_length..]);
    Ok(Some(output))
}

fn rebase_vtt_inline_timestamps(
    line: &str,
    offset_us: u64,
    duration_us: u64,
    cue_range: (u64, u64),
) -> Result<String> {
    let mut output = String::with_capacity(line.len() + 24);
    let mut cursor = 0;
    while let Some(relative_start) = line[cursor..].find('<') {
        let start = cursor + relative_start;
        output.push_str(&line[cursor..start]);
        let Some(relative_end) = line[start..].find('>') else {
            output.push_str(&line[start..]);
            return Ok(output);
        };
        let end = start + relative_end;
        let tag = &line[start + 1..end];
        if looks_like_vtt_timestamp(tag) {
            let local_us = parse_clock_timestamp(tag, true)?;
            if local_us >= duration_us {
                bail!(
                    "VTT inline karaoke timestamp reaches beyond its page boundary; join stopped to avoid mis-timed subtitle text"
                );
            }
            let joined_us = local_us
                .checked_add(offset_us)
                .context("VTT karaoke timestamp overflow while joining pages")?;
            let mut shifted = format_clock_timestamp(joined_us, tag, true);
            if parse_clock_timestamp(&shifted, true)? < offset_us {
                shifted = format_clock_timestamp_ceil(offset_us, tag, true);
            }
            let timestamp = parse_clock_timestamp(&shifted, true)?;
            ensure!(
                cue_range.0 < timestamp && timestamp < cue_range.1,
                "VTT inline karaoke timestamp cannot fit inside its rebased cue."
            );
            output.push('<');
            output.push_str(&shifted);
            output.push('>');
        } else {
            output.push_str(&line[start..=end]);
        }
        cursor = end + 1;
    }
    output.push_str(&line[cursor..]);
    Ok(output)
}

fn looks_like_vtt_timestamp(value: &str) -> bool {
    let fields = value.split(':').collect::<Vec<_>>();
    (2..=3).contains(&fields.len())
        && fields[..fields.len() - 1]
            .iter()
            .all(|field| !field.is_empty() && field.bytes().all(|byte| byte.is_ascii_digit()))
        && fields.last().is_some_and(|seconds| {
            seconds.split_once('.').is_some_and(|(whole, fraction)| {
                !whole.is_empty()
                    && whole.bytes().all(|byte| byte.is_ascii_digit())
                    && (1..=3).contains(&fraction.len())
                    && fraction.bytes().all(|byte| byte.is_ascii_digit())
            })
        })
}

fn replace_trimmed_timestamp(value: &str, timestamp: String) -> String {
    let leading = value.len() - value.trim_start().len();
    let trimmed = value.trim();
    let trailing = value.len() - leading - trimmed.len();
    format!(
        "{}{}{}",
        &value[..leading],
        timestamp,
        &value[value.len() - trailing..]
    )
}

fn format_clock_timestamp(time_us: u64, template: &str, vtt: bool) -> String {
    format_clock_timestamp_with_rounding(time_us, template, vtt, ClockRounding::Nearest)
}

fn format_clock_timestamp_floor(time_us: u64, template: &str, vtt: bool) -> String {
    format_clock_timestamp_with_rounding(time_us, template, vtt, ClockRounding::Floor)
}

fn format_clock_timestamp_ceil(time_us: u64, template: &str, vtt: bool) -> String {
    format_clock_timestamp_with_rounding(time_us, template, vtt, ClockRounding::Ceil)
}

#[derive(Clone, Copy)]
enum ClockRounding {
    Nearest,
    Floor,
    Ceil,
}

fn format_clock_timestamp_with_rounding(
    time_us: u64,
    template: &str,
    vtt: bool,
    rounding: ClockRounding,
) -> String {
    let separator = if vtt { '.' } else { ',' };
    let quantum = 1_000;
    let rounded = match rounding {
        ClockRounding::Nearest => time_us.saturating_add(quantum / 2) / quantum * quantum,
        ClockRounding::Floor => time_us / quantum * quantum,
        ClockRounding::Ceil => time_us.saturating_add(quantum - 1) / quantum * quantum,
    };
    let total_seconds = rounded / 1_000_000;
    let hours = total_seconds / 3_600;
    let minutes = (total_seconds / 60) % 60;
    let seconds = total_seconds % 60;
    let fraction = (rounded % 1_000_000) / quantum;
    let two_fields = vtt && template.trim().matches(':').count() == 1 && hours == 0;
    let clock = if two_fields {
        format!("{minutes:02}:{seconds:02}")
    } else {
        format!("{hours:02}:{minutes:02}:{seconds:02}")
    };
    format!("{clock}{separator}{fraction:03}")
}

fn combine_plain_subtitle_chunks(chunks: &[String], format: SidecarFormat) -> Result<String> {
    match format {
        SidecarFormat::Srt => {
            let body = chunks
                .iter()
                .map(|chunk| chunk.trim())
                .filter(|chunk| !chunk.is_empty())
                .collect::<Vec<_>>()
                .join("\n\n");
            Ok(if body.is_empty() {
                String::new()
            } else {
                format!("{body}\n")
            })
        }
        SidecarFormat::Vtt => {
            let mut header = None;
            let mut definitions: Option<Vec<String>> = None;
            let mut bodies = Vec::new();
            for chunk in chunks {
                let (current_header, body) = split_vtt_header_body(chunk)?;
                if let Some(expected) = &header {
                    ensure!(
                        expected == &current_header,
                        "VTT headers differ between parts; joined track cannot be preserved safely"
                    );
                } else {
                    header = Some(current_header.clone());
                }
                ensure!(
                    !current_header.lines().any(|line| {
                        line.split_once('=').is_some_and(|(key, _)| {
                            key.trim().eq_ignore_ascii_case("X-TIMESTAMP-MAP")
                        })
                    }),
                    "VTT timestamp-map headers cannot be reconciled with joined page offsets"
                );
                let body_lines = body.lines().map(str::to_string).collect::<Vec<_>>();
                let mut current_definitions = Vec::new();
                let mut saw_cue = false;
                for block in subtitle_blocks(&body_lines) {
                    if is_vtt_definition_block(&block) {
                        ensure!(
                            !saw_cue,
                            "VTT style or region block appears after a cue; joined track cannot preserve its semantics safely"
                        );
                        current_definitions.push(block.join("\n"));
                    } else {
                        if native_cue_timing(&block, SidecarFormat::Vtt)?.is_some() {
                            saw_cue = true;
                        }
                        bodies.push(block.join("\n"));
                    }
                }
                if let Some(expected) = &definitions {
                    ensure!(
                        expected == &current_definitions,
                        "VTT style or region blocks differ between parts; joined track cannot be preserved safely"
                    );
                } else {
                    definitions = Some(current_definitions);
                }
            }
            let header = header.context("VTT subtitle track has no header")?;
            let mut blocks = definitions.unwrap_or_default();
            blocks.extend(bodies);
            Ok(if blocks.is_empty() {
                format!("{header}\n\n")
            } else {
                format!("{header}\n\n{}\n", blocks.join("\n\n"))
            })
        }
        SidecarFormat::Ass => bail!("ASS tracks use structured rebasing"),
    }
}

fn is_vtt_definition_block(block: &[String]) -> bool {
    !block.first().is_some_and(|line| line.contains("-->"))
        && !block.get(1).is_some_and(|line| line.contains("-->"))
        && block.first().is_some_and(|line| {
            line.trim().eq_ignore_ascii_case("STYLE") || line.trim().eq_ignore_ascii_case("REGION")
        })
}

fn split_vtt_header_body(text: &str) -> Result<(String, &str)> {
    let text = text.trim_start_matches('\u{feff}');
    let separator = text
        .find("\n\n")
        .context("VTT header is not separated from its cues")?;
    Ok((
        text[..separator].trim_end().to_string(),
        &text[separator + 2..],
    ))
}

fn default_ass_document() -> Result<AssDocument> {
    parse_ass(DEFAULT_ASS_HEADER)
}

fn default_ass_event(start_us: u64, end_us: u64, text: String) -> AssEvent {
    AssEvent {
        kind: "Dialogue".to_string(),
        fields: vec![
            "0".to_string(),
            format_ass_time(start_us),
            format_ass_time(end_us),
            "Default".to_string(),
            String::new(),
            "0000".to_string(),
            "0000".to_string(),
            "0000".to_string(),
            String::new(),
            text,
        ],
        start_us,
        end_us,
    }
}

fn assemble_subtitle_documents(
    parts: &[ParsedPart],
    ranges: &[(u64, u64)],
    work_dir: &Path,
) -> Result<Vec<GeneratedTrack>> {
    let keys = parts
        .iter()
        .flat_map(|part| part.subtitles.keys().cloned())
        .collect::<BTreeSet<_>>();
    let mut output = Vec::with_capacity(keys.len());
    let mut filenames = BTreeSet::new();
    for key in keys {
        let documents = parts
            .iter()
            .zip(ranges)
            .filter_map(|(part, (offset, end))| {
                part.subtitles
                    .get(&key)
                    .map(|document| (document, *offset, end.saturating_sub(*offset)))
            })
            .collect::<Vec<_>>();
        let Some((first, _, _)) = documents.first().copied() else {
            continue;
        };
        ensure!(
            documents
                .iter()
                .all(|(document, _, _)| document.format == first.format),
            "subtitle format changed between parts for language key `{key}`; join stopped to preserve the original track format"
        );
        let safe_key = safe_track_key(&key);
        ensure!(
            filenames.insert(safe_key.clone()),
            "subtitle language keys collide after filesystem-safe naming"
        );
        let extension = first.format.extension();
        let filename = format!("joined.subtitle.{safe_key}.{extension}");
        let path = work_dir.join(filename);
        let text = match first.format {
            SidecarFormat::Ass => {
                let ass = documents
                    .iter()
                    .map(|(document, offset, duration)| {
                        Ok((
                            document
                                .ass
                                .as_ref()
                                .context("ASS subtitle document could not be parsed")?,
                            *offset,
                            *duration,
                        ))
                    })
                    .collect::<Result<Vec<_>>>()?;
                let combined = assemble_track_document(&ass, &format!("Subtitle {key}"))?
                    .context("subtitle track unexpectedly has no ASS document")?;
                render_ass(&combined)?
            }
            SidecarFormat::Srt | SidecarFormat::Vtt => {
                let mut chunks = Vec::with_capacity(documents.len());
                for (document, offset, duration) in &documents {
                    chunks.push(rebase_plain_subtitle(
                        &document.original_text,
                        document.format,
                        *offset,
                        *duration,
                    )?);
                }
                combine_plain_subtitle_chunks(&chunks, first.format)?
            }
        };
        if matches!(first.format, SidecarFormat::Srt | SidecarFormat::Vtt)
            && validate_native_subtitle(&text, first.format)? == 0
        {
            continue;
        }
        write_private_text(&path, text.as_bytes())?;
        output.push(GeneratedTrack::new(
            &key,
            path,
            first.format,
            GeneratedTrackKind::Subtitle,
        ));
    }
    Ok(output)
}

fn assemble_danmaku_document(
    parts: &[ParsedPart],
    ranges: &[(u64, u64)],
) -> Result<Option<AssDocument>> {
    let documents = parts
        .iter()
        .zip(ranges)
        .filter_map(|(part, (offset, end))| {
            part.danmaku
                .as_ref()
                .map(|document| (document, *offset, end.saturating_sub(*offset)))
        })
        .collect::<Vec<_>>();
    assemble_track_document(&documents, "Danmaku")
}

fn assemble_track_document(
    documents: &[(&AssDocument, u64, u64)],
    title: &str,
) -> Result<Option<AssDocument>> {
    let Some((template, _, _)) = documents.first().copied() else {
        return Ok(None);
    };
    for (document, _, _) in documents.iter().skip(1) {
        ensure_ass_layout_compatible(template, document)?;
    }
    let mut combined = template.clone();
    combined.events.clear();
    for (document, offset, duration) in documents {
        for event in &document.events {
            if let Some(event) = clip_shift_ass_event(
                event,
                &document.event_format,
                &combined.event_format,
                *offset,
                *duration,
            )? {
                combined.events.push(event);
            }
        }
    }
    replace_ass_title(&mut combined, title);
    Ok(Some(combined))
}

fn ensure_ass_layout_compatible(expected: &AssDocument, actual: &AssDocument) -> Result<()> {
    ensure!(
        expected.event_format == actual.event_format,
        "ASS event layouts differ; joined subtitle or danmaku track cannot be preserved safely"
    );
    ensure!(
        expected.sections.len() == actual.sections.len(),
        "ASS section layouts differ; joined subtitle or danmaku track cannot be preserved safely"
    );
    for (expected_section, actual_section) in expected.sections.iter().zip(&actual.sections) {
        ensure!(
            expected_section
                .name
                .eq_ignore_ascii_case(&actual_section.name),
            "ASS section order differs; joined subtitle or danmaku track cannot be preserved safely"
        );
        if expected_section.name.eq_ignore_ascii_case("Script Info") {
            ensure!(
                script_info_signature(expected_section) == script_info_signature(actual_section),
                "ASS rendering settings differ between parts; joined track cannot be preserved safely"
            );
        } else {
            ensure!(
                expected_section.lines == actual_section.lines,
                "ASS style or metadata layouts differ between parts; joined track cannot be preserved safely"
            );
        }
    }
    ensure!(
        expected.play_resolution == actual.play_resolution,
        "ASS PlayRes differs between parts; joined track cannot be preserved safely"
    );
    Ok(())
}

fn script_info_signature(section: &AssSection) -> Vec<String> {
    section
        .lines
        .iter()
        .filter(|line| {
            value_after_key(line, "Title").is_none() && !line.trim_start().starts_with(';')
        })
        .map(|line| line.trim().to_string())
        .collect()
}

fn shift_ass_event(
    event: &AssEvent,
    source_format: &[String],
    target_format: &[String],
    offset_us: u64,
) -> Result<AssEvent> {
    ensure!(
        source_format
            .iter()
            .map(|field| field.to_ascii_lowercase())
            .eq(target_format.iter().map(|field| field.to_ascii_lowercase())),
        "ASS event fields cannot be merged without changing their layout"
    );
    let start_us = event
        .start_us
        .checked_add(offset_us)
        .context("ASS event start overflow while joining pages")?;
    let end_us = event
        .end_us
        .checked_add(offset_us)
        .context("ASS event end overflow while joining pages")?;
    let start_index = format_index(target_format, "start")?;
    let end_index = format_index(target_format, "end")?;
    let mut fields = event.fields.clone();
    fields[start_index] = format_ass_time(start_us);
    fields[end_index] = format_ass_time(end_us);
    Ok(AssEvent {
        kind: event.kind.clone(),
        fields,
        start_us,
        end_us,
    })
}

fn clip_shift_ass_event(
    event: &AssEvent,
    source_format: &[String],
    target_format: &[String],
    offset_us: u64,
    duration_us: u64,
) -> Result<Option<AssEvent>> {
    // A clipped event is no longer the same implicit duration. Pin Bilibili's
    // standard four-argument `\move` to its source duration; other effects such
    // as a time-less `\t` remain bounded by the newly clipped event interval.
    if event.start_us >= duration_us {
        return Ok(None);
    }
    let visible_end = event.end_us.min(duration_us);
    if visible_end <= event.start_us {
        return Ok(None);
    }

    let mut shifted = shift_ass_event(event, source_format, target_format, offset_us)?;
    let was_clipped = event.end_us >= duration_us;
    if was_clipped && event.kind.eq_ignore_ascii_case("Dialogue") {
        let text_index = format_index(target_format, "text")?;
        let original_duration_ms = event
            .end_us
            .saturating_sub(event.start_us)
            .saturating_add(500)
            / 1_000;
        let pinned_text =
            pin_four_argument_ass_moves(&shifted.fields[text_index], original_duration_ms);
        shifted.fields[text_index] = pinned_text;
    }
    let joined_page_end = offset_us
        .checked_add(duration_us)
        .context("ASS page boundary overflow while joining pages")?;
    let start_index = format_index(target_format, "start")?;
    let mut rendered_start = parse_ass_time(&shifted.fields[start_index])?;
    if rendered_start < offset_us {
        shifted.fields[start_index] = format_ass_time_ceil(offset_us);
        rendered_start = parse_ass_time(&shifted.fields[start_index])?;
    }
    let mut rendered_end = parse_ass_time(&shifted.fields[format_index(target_format, "end")?])?;
    if event.end_us >= duration_us || rendered_end > joined_page_end {
        let end_index = format_index(target_format, "end")?;
        shifted.fields[end_index] = format_ass_time_floor(joined_page_end);
        rendered_end = parse_ass_time(&shifted.fields[end_index])?;
    }
    if rendered_end <= rendered_start || rendered_start >= joined_page_end {
        return Ok(None);
    }
    shifted.start_us = rendered_start;
    shifted.end_us = rendered_end;
    Ok(Some(shifted))
}

fn format_ass_time_floor(time_us: u64) -> String {
    format_ass_time(time_us / 10_000 * 10_000)
}

fn format_ass_time_ceil(time_us: u64) -> String {
    format_ass_time(time_us.saturating_add(9_999) / 10_000 * 10_000)
}

fn pin_four_argument_ass_moves(text: &str, original_duration_ms: u64) -> String {
    let mut output = String::with_capacity(text.len() + 24);
    let mut cursor = 0;
    while let Some(relative_open) = text[cursor..].find('{') {
        let open = cursor + relative_open;
        output.push_str(&text[cursor..open]);
        let Some(relative_close) = text[open + 1..].find('}') else {
            output.push_str(&text[open..]);
            return output;
        };
        let close = open + 1 + relative_close;
        output.push('{');
        output.push_str(&pin_four_argument_moves_in_override(
            &text[open + 1..close],
            original_duration_ms,
        ));
        output.push('}');
        cursor = close + 1;
    }
    output.push_str(&text[cursor..]);
    output
}

fn pin_four_argument_moves_in_override(block: &str, original_duration_ms: u64) -> String {
    let mut output = String::with_capacity(block.len() + 24);
    let mut cursor = 0;
    while let Some(relative_tag) = block[cursor..].find("\\move(") {
        let tag_start = cursor + relative_tag;
        let args_start = tag_start + "\\move(".len();
        let Some(relative_close) = block[args_start..].find(')') else {
            output.push_str(&block[cursor..]);
            return output;
        };
        let close = args_start + relative_close;
        let arguments = &block[args_start..close];
        output.push_str(&block[cursor..args_start]);
        if arguments.split(',').count() == 4 {
            output.push_str(arguments);
            output.push_str(",0,");
            output.push_str(&original_duration_ms.to_string());
        } else {
            output.push_str(arguments);
        }
        output.push(')');
        cursor = close + 1;
    }
    output.push_str(&block[cursor..]);
    output
}

fn assemble_combined_documents(
    parts: &[ParsedPart],
    ranges: &[(u64, u64)],
    joined_danmaku: &AssDocument,
) -> (Vec<(String, AssDocument)>, Vec<String>) {
    let subtitle_keys = parts
        .iter()
        .flat_map(|part| part.subtitles.keys().cloned())
        .collect::<BTreeSet<_>>();
    let mut output = Vec::new();
    let mut warnings = Vec::new();
    for key in subtitle_keys {
        let sidecars = parts
            .iter()
            .zip(ranges)
            .filter_map(|(part, (offset, end))| {
                part.subtitles
                    .get(&key)
                    .map(|document| (document, *offset, end.saturating_sub(*offset)))
            })
            .collect::<Vec<_>>();
        let result = (|| -> Result<Option<AssDocument>> {
            if let Some(warning) = sidecars
                .iter()
                .find_map(|(document, _, _)| document.ass_conversion_warning.as_deref())
            {
                bail!("{warning}");
            }
            let documents = sidecars
                .iter()
                .map(|(document, offset, duration)| {
                    Ok((
                        document
                            .ass
                            .as_ref()
                            .context("subtitle track could not be represented as ASS")?,
                        *offset,
                        *duration,
                    ))
                })
                .collect::<Result<Vec<_>>>()?;
            let mut subtitle = assemble_track_document(&documents, &format!("Subtitle {key}"))?
                .context("subtitle track unexpectedly has no ASS document")?;
            if subtitle.events.is_empty() {
                return Ok(None);
            }
            if sidecars.iter().all(|(document, _, _)| {
                matches!(document.format, SidecarFormat::Srt | SidecarFormat::Vtt)
            }) {
                align_plain_text_ass_to_danmaku(&mut subtitle, joined_danmaku)?;
            }
            let mut combined = joined_danmaku.clone();
            ensure_combined_rendering_compatibility(&subtitle, &combined)?;
            merge_ass_styles(&mut combined, &subtitle)?;
            combined.events.extend(subtitle.events.clone());
            combined
                .events
                .sort_by_key(|event| (event.start_us, event.end_us));
            replace_ass_title(&mut combined, &format!("Subtitles + Danmaku ({key})"));
            // Combined tracks are optional; catch format or capacity issues here so the
            // standalone subtitle and danmaku tracks can still be published.
            render_ass(&combined)?;
            Ok(Some(combined))
        })();
        match result {
            Ok(Some(document)) => output.push((key, document)),
            Ok(None) => {}
            Err(error) => warnings.push(format!(
                "Combined ASS for `{key}` was omitted: {}.",
                error.to_string().chars().take(180).collect::<String>()
            )),
        }
    }
    (output, warnings)
}

fn align_plain_text_ass_to_danmaku(
    subtitle: &mut AssDocument,
    danmaku: &AssDocument,
) -> Result<()> {
    let subtitle_info = subtitle
        .sections
        .iter_mut()
        .find(|section| section.name.eq_ignore_ascii_case("Script Info"))
        .context("generated subtitle ASS has no Script Info section")?;
    let danmaku_info = danmaku
        .sections
        .iter()
        .find(|section| section.name.eq_ignore_ascii_case("Script Info"))
        .context("danmaku ASS has no Script Info section")?;
    let render_keys = [
        "ScriptType",
        "WrapStyle",
        "ScaledBorderAndShadow",
        "PlayResX",
        "PlayResY",
        "Collisions",
        "Timer",
        "YCbCr Matrix",
    ];
    subtitle_info.lines.retain(|line| {
        !render_keys
            .iter()
            .any(|key| value_after_key(line, key).is_some())
    });
    for key in render_keys {
        if let Some(value) = script_info_value(danmaku_info, key) {
            subtitle_info.lines.push(format!("{key}: {value}"));
        }
    }
    subtitle.play_resolution = danmaku.play_resolution;
    Ok(())
}

fn ensure_combined_rendering_compatibility(
    subtitles: &AssDocument,
    danmaku: &AssDocument,
) -> Result<()> {
    ensure!(
        subtitles.play_resolution == danmaku.play_resolution,
        "subtitle and danmaku ASS resolutions differ; combined ASS cannot preserve their positioning"
    );
    let subtitle_info = subtitles
        .sections
        .iter()
        .find(|section| section.name.eq_ignore_ascii_case("Script Info"))
        .context("subtitle ASS has no Script Info section")?;
    let danmaku_info = danmaku
        .sections
        .iter()
        .find(|section| section.name.eq_ignore_ascii_case("Script Info"))
        .context("danmaku ASS has no Script Info section")?;
    for (name, default) in [
        ("ScriptType", "v4.00+"),
        ("WrapStyle", "0"),
        ("ScaledBorderAndShadow", "no"),
        ("PlayResX", "384"),
        ("PlayResY", "288"),
        ("Collisions", "Normal"),
        ("Timer", "100.0000"),
        ("YCbCr Matrix", "None"),
    ] {
        let left = script_info_value(subtitle_info, name).unwrap_or_else(|| default.to_string());
        let right = script_info_value(danmaku_info, name).unwrap_or_else(|| default.to_string());
        ensure!(
            left.eq_ignore_ascii_case(&right),
            "subtitle and danmaku ASS rendering setting `{name}` differs; combined ASS cannot preserve positioning"
        );
    }
    ensure!(
        subtitles
            .event_format
            .iter()
            .map(|field| field.to_ascii_lowercase())
            .eq(danmaku
                .event_format
                .iter()
                .map(|field| field.to_ascii_lowercase())),
        "subtitle and danmaku ASS event layouts differ; combined ASS cannot preserve every field"
    );
    Ok(())
}

fn script_info_value(section: &AssSection, key: &str) -> Option<String> {
    section
        .lines
        .iter()
        .find_map(|line| value_after_key(line, key))
        .map(str::trim)
        .map(str::to_string)
}

fn merge_ass_styles(target: &mut AssDocument, source: &AssDocument) -> Result<()> {
    let target_index = target
        .sections
        .iter()
        .position(|section| {
            section.name.eq_ignore_ascii_case("V4+ Styles")
                || section.name.eq_ignore_ascii_case("V4 Styles")
        })
        .context("danmaku ASS has no styles section")?;
    let source_section = source
        .sections
        .iter()
        .find(|section| {
            section.name.eq_ignore_ascii_case("V4+ Styles")
                || section.name.eq_ignore_ascii_case("V4 Styles")
        })
        .context("subtitle ASS has no styles section")?;
    ensure!(
        target.sections[target_index]
            .name
            .eq_ignore_ascii_case(&source_section.name),
        "subtitle and danmaku ASS use different style versions"
    );
    let mut known_styles = BTreeMap::<String, String>::new();
    let target_format = style_format(&target.sections[target_index])?;
    let source_format = style_format(source_section)?;
    ensure!(
        target_format == source_format,
        "subtitle and danmaku ASS style field layouts differ"
    );
    for line in &target.sections[target_index].lines {
        if let Some(body) = value_after_key(line, "Style") {
            let name = body.split(',').next().unwrap_or("").trim().to_string();
            ensure!(!name.is_empty(), "danmaku ASS contains an unnamed style");
            known_styles.insert(name, line.clone());
        }
    }
    let mut additions = Vec::new();
    for line in &source_section.lines {
        if let Some(body) = value_after_key(line, "Style") {
            let name = body.split(',').next().unwrap_or("").trim().to_string();
            ensure!(!name.is_empty(), "subtitle ASS contains an unnamed style");
            if let Some(existing) = known_styles.get(&name) {
                ensure!(
                    existing == line,
                    "subtitle and danmaku ASS define conflicting `{name}` styles; combined ASS cannot preserve both"
                );
            } else {
                known_styles.insert(name, line.clone());
                additions.push(line.clone());
            }
        }
    }
    target.sections[target_index].lines.extend(additions);
    Ok(())
}

fn style_format(section: &AssSection) -> Result<String> {
    section
        .lines
        .iter()
        .find_map(|line| value_after_key(line, "Format"))
        .map(str::trim)
        .map(str::to_string)
        .context("ASS style section has no Format line")
}

fn replace_ass_title(document: &mut AssDocument, title: &str) {
    let title = sanitize_metadata_text(title, SIDECAR_TITLE_LIMIT);
    if let Some(section) = document
        .sections
        .iter_mut()
        .find(|section| section.name.eq_ignore_ascii_case("Script Info"))
    {
        section
            .lines
            .retain(|line| value_after_key(line, "Title").is_none());
        section.lines.insert(0, format!("Title: {title}"));
    }
}

fn render_ass(document: &AssDocument) -> Result<String> {
    let mut output = String::new();
    for (section_index, section) in document.sections.iter().enumerate() {
        if section_index > 0 {
            output.push('\n');
        }
        output.push('[');
        output.push_str(&section.name);
        output.push_str("]\n");
        if section.name.eq_ignore_ascii_case("Events") {
            let mut format_written = false;
            for line in &section.lines {
                if value_after_key(line, "Format").is_some() {
                    output.push_str("Format: ");
                    output.push_str(&document.event_format.join(", "));
                    output.push('\n');
                    format_written = true;
                } else {
                    output.push_str(line);
                    output.push('\n');
                }
            }
            ensure!(format_written, "ASS output has no Events Format line");
            for event in &document.events {
                output.push_str(&event.kind);
                output.push_str(": ");
                output.push_str(&event.fields.join(","));
                output.push('\n');
            }
        } else {
            for line in &section.lines {
                output.push_str(line);
                output.push('\n');
            }
        }
    }
    ensure!(
        output.len() <= MAX_SIDECAR_BYTES as usize,
        "joined ASS sidecar exceeds the supported size limit"
    );
    Ok(output)
}

const PACKET_SCAN_TIMEOUT: Duration = Duration::from_secs(60 * 60);

async fn scan_packet_timeline(
    ffprobe: &Path,
    path: &Path,
    streams: &[StreamInfo],
    expected_segments: Option<&[BTreeMap<usize, u64>]>,
) -> Result<PacketBounds> {
    let demuxer = media_demuxer(path)?;
    let mut command = Command::new(ffprobe);
    command
        .args([
            "-v",
            "error",
            "-protocol_whitelist",
            "file",
            "-format_whitelist",
            demuxer,
            "-f",
            demuxer,
            "-analyzeduration",
            "10000000",
            "-probesize",
            "10000000",
            "-show_packets",
            "-show_data_hash",
            "sha256",
            "-show_entries",
            "packet=stream_index,pts_time,dts_time,duration_time,data_hash",
            "-of",
            "compact=p=0:nk=0",
        ])
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = command
        .spawn()
        .with_context(|| format!("failed to start ffprobe packet scan for {}", path.display()))?;
    let stdout = child
        .stdout
        .take()
        .context("ffprobe packet scan stdout was unavailable")?;
    let stderr = child
        .stderr
        .take()
        .context("ffprobe packet scan stderr was unavailable")?;
    let stream_snapshot = streams.to_vec();
    let expected_snapshot = expected_segments.map(<[BTreeMap<usize, u64>]>::to_vec);
    let mut packet_task = tokio::spawn(read_packet_timeline(
        stdout,
        stream_snapshot,
        expected_snapshot,
    ));
    let mut packet_done = false;
    let mut stderr_task = tokio::spawn(read_limited_pipe(stderr, MAX_STDERR_BYTES));
    let mut stderr_done = false;
    let mut packet_bounds = None;
    let mut stderr_bytes = None;
    let mut status = None;
    timeout(PACKET_SCAN_TIMEOUT, async {
        while status.is_none() || !packet_done || !stderr_done {
            tokio::select! {
                result = child.wait(), if status.is_none() => {
                    status = Some(result.context("failed to wait for ffprobe packet scan")?);
                }
                result = &mut packet_task, if !packet_done => {
                    packet_bounds = Some(result.context("ffprobe packet scanner panicked")??);
                    packet_done = true;
                }
                result = &mut stderr_task, if !stderr_done => {
                    stderr_bytes = Some(result.context("ffprobe stderr reader panicked")??);
                    stderr_done = true;
                }
            }
        }
        let status = status.context("ffprobe packet scan did not exit")?;
        let stderr = stderr_bytes.unwrap_or_default();
        if !status.success() {
            bail!(
                "ffprobe packet scan exited with status {status}: {}",
                summarize_stderr(&stderr)
            );
        }
        packet_bounds.context("ffprobe packet scan returned no timeline")
    })
    .await
    .context("ffprobe packet scan exceeded its one-hour deadline")?
}

async fn read_packet_timeline<R>(
    mut reader: R,
    streams: Vec<StreamInfo>,
    expected_segments: Option<Vec<BTreeMap<usize, u64>>>,
) -> Result<PacketBounds>
where
    R: AsyncRead + Unpin,
{
    let by_index = streams
        .iter()
        .map(|stream| (stream.index, stream.clone()))
        .collect::<BTreeMap<_, _>>();
    let mut scan = PacketScanMetrics {
        by_stream: BTreeMap::new(),
        by_segment: vec![BTreeMap::new(); expected_segments.as_ref().map_or(0, Vec::len)],
        segment_cursor: BTreeMap::new(),
        packet_count: 0,
        packet_limit: if expected_segments.is_some() {
            MAX_PACKETS_PER_JOIN
        } else {
            MAX_PACKETS_PER_MEDIA
        },
    };
    let mut pending = Vec::with_capacity(1024);
    let mut buffer = [0_u8; 8192];
    loop {
        let count = reader
            .read(&mut buffer)
            .await
            .context("failed to read ffprobe packets")?;
        if count == 0 {
            if !pending.is_empty() {
                consume_packet_line(&pending, &by_index, expected_segments.as_deref(), &mut scan)?;
            }
            break;
        }
        for byte in &buffer[..count] {
            if *byte == b'\n' {
                consume_packet_line(&pending, &by_index, expected_segments.as_deref(), &mut scan)?;
                pending.clear();
            } else {
                ensure!(
                    pending.len() < MAX_PACKET_LINE_BYTES,
                    "ffprobe packet record exceeds the supported line limit"
                );
                pending.push(*byte);
            }
        }
    }
    let by_stream = finish_packet_metrics(scan.by_stream);
    ensure!(
        !by_stream.is_empty(),
        "ffprobe packet scan found no packets"
    );
    let mut av_starts = Vec::new();
    let mut av_ends = Vec::new();
    for stream in &streams {
        if !matches!(stream.signature.codec_type.as_str(), "video" | "audio") {
            continue;
        }
        let metrics = by_stream
            .get(&stream.index)
            .with_context(|| format!("ffprobe found no packets for A/V stream {}", stream.index))?;
        ensure!(metrics.count > 0, "ffprobe found an empty A/V stream");
        av_starts.push(metrics.start_us);
        av_ends.push(metrics.end_us);
    }
    let start_us = av_starts
        .into_iter()
        .min()
        .context("media has no A/V packets")?;
    let end_us = av_ends
        .into_iter()
        .max()
        .context("media has no A/V packets")?;
    ensure!(
        end_us > start_us,
        "measured A/V packet presentation duration is empty"
    );
    if let Some(expected) = &expected_segments {
        for (segment_index, counts) in expected.iter().enumerate() {
            for (stream_index, expected_count) in counts {
                let actual_count = scan
                    .by_segment
                    .get(segment_index)
                    .and_then(|streams| streams.get(stream_index))
                    .map_or(0, |metrics| metrics.count);
                ensure!(
                    actual_count == *expected_count,
                    "stream-copy packet count mismatch for page {} stream {}: expected {}, received {}",
                    segment_index + 1,
                    stream_index + 1,
                    expected_count,
                    actual_count
                );
            }
        }
    }
    Ok(PacketBounds {
        start_us,
        end_us,
        by_stream,
        by_segment: scan
            .by_segment
            .into_iter()
            .map(finish_packet_metrics)
            .collect(),
    })
}

struct PacketScanMetrics {
    by_stream: BTreeMap<usize, PacketStreamMetrics>,
    by_segment: Vec<BTreeMap<usize, PacketStreamMetrics>>,
    segment_cursor: BTreeMap<usize, (usize, u64)>,
    packet_count: u64,
    packet_limit: u64,
}

fn consume_packet_line(
    line: &[u8],
    streams: &BTreeMap<usize, StreamInfo>,
    expected_segments: Option<&[BTreeMap<usize, u64>]>,
    scan: &mut PacketScanMetrics,
) -> Result<()> {
    if line.is_empty() {
        return Ok(());
    }
    scan.packet_count = scan
        .packet_count
        .checked_add(1)
        .context("ffprobe packet count overflow")?;
    ensure!(
        scan.packet_count <= scan.packet_limit,
        "media exceeds the bounded packet-scan limit"
    );
    let text = std::str::from_utf8(line).context("ffprobe packet record is not UTF-8")?;
    let mut stream_index = None;
    let mut pts = None;
    let mut dts = None;
    let mut duration = None;
    let mut data_hash = None;
    for field in text.split('|') {
        let Some((key, value)) = field.split_once('=') else {
            continue;
        };
        match key {
            "stream_index" => stream_index = value.parse::<usize>().ok(),
            "pts_time" if value != "N/A" => pts = value.parse::<f64>().ok(),
            "dts_time" if value != "N/A" => dts = value.parse::<f64>().ok(),
            "duration_time" if value != "N/A" => duration = value.parse::<f64>().ok(),
            "data_hash" => data_hash = Some(value),
            _ => {}
        }
    }
    let stream_index = stream_index.context("ffprobe packet record omitted stream_index")?;
    let stream = streams
        .get(&stream_index)
        .with_context(|| format!("ffprobe packet refers to unknown stream {stream_index}"))?;
    let hash =
        parse_data_hash(data_hash.context("ffprobe packet record omitted its payload hash")?)?;
    let timestamp = pts
        .or(dts)
        .map(seconds_to_signed_us)
        .transpose()?
        .or(stream.start_us)
        .unwrap_or(0);
    if matches!(stream.signature.codec_type.as_str(), "video" | "audio") {
        ensure!(
            pts.is_some(),
            "ffprobe could not measure presentation timestamps for an A/V packet"
        );
    }
    let packet_duration = duration
        .map(seconds_to_unsigned_us)
        .transpose()?
        .filter(|duration| *duration > 0)
        .unwrap_or_else(|| time_base_tick_us(&stream.signature.time_base).unwrap_or(1));
    let packet_end = timestamp
        .checked_add(i64::try_from(packet_duration).context("packet duration is too large")?)
        .context("packet presentation end overflow")?;
    scan.by_stream
        .entry(stream_index)
        .or_insert_with(|| PacketStreamMetrics::new(timestamp, packet_end))
        .include(timestamp, packet_end, &hash);

    let Some(expected_segments) = expected_segments else {
        return Ok(());
    };
    if !expected_segments
        .iter()
        .any(|segment| segment.contains_key(&stream_index))
    {
        return Ok(());
    }
    let (segment_index, seen_count) = scan.segment_cursor.entry(stream_index).or_insert((0, 0));
    while *segment_index < expected_segments.len() {
        let expected_count = expected_segments[*segment_index]
            .get(&stream_index)
            .copied()
            .unwrap_or(0);
        if expected_count > 0 && *seen_count < expected_count {
            break;
        }
        *segment_index += 1;
        *seen_count = 0;
    }
    ensure!(
        *segment_index < expected_segments.len(),
        "stream-copy output contains extra packets for source stream {}",
        stream_index + 1
    );
    scan.by_segment[*segment_index]
        .entry(stream_index)
        .or_insert_with(|| PacketStreamMetrics::new(timestamp, packet_end))
        .include(timestamp, packet_end, &hash);
    *seen_count = seen_count
        .checked_add(1)
        .context("per-stream packet count overflow")?;
    Ok(())
}

impl PacketStreamMetrics {
    fn new(pts_us: i64, end_us: i64) -> Self {
        Self {
            count: 0,
            min_pts_us: pts_us,
            max_end_us: end_us,
            hasher: Sha256::new(),
        }
    }

    fn include(&mut self, pts_us: i64, end_us: i64, packet_hash: &[u8; 32]) {
        self.count = self.count.saturating_add(1);
        self.min_pts_us = self.min_pts_us.min(pts_us);
        self.max_end_us = self.max_end_us.max(end_us);
        self.hasher.update(packet_hash);
    }
}

fn finish_packet_metrics(
    metrics: BTreeMap<usize, PacketStreamMetrics>,
) -> BTreeMap<usize, PacketStreamSummary> {
    metrics
        .into_iter()
        .map(|(index, metrics)| {
            let digest = metrics.hasher.finalize().into();
            (
                index,
                PacketStreamSummary {
                    count: metrics.count,
                    start_us: metrics.min_pts_us,
                    end_us: metrics.max_end_us,
                    digest,
                },
            )
        })
        .collect()
}

fn seconds_to_signed_us(seconds: f64) -> Result<i64> {
    ensure!(
        seconds.is_finite(),
        "ffprobe packet timestamp is not finite"
    );
    let micros = seconds * 1_000_000.0;
    ensure!(
        micros >= i64::MIN as f64 && micros <= i64::MAX as f64,
        "ffprobe packet timestamp is out of range"
    );
    Ok(micros.round() as i64)
}

fn seconds_to_unsigned_us(seconds: f64) -> Result<u64> {
    ensure!(
        seconds.is_finite() && seconds >= 0.0,
        "invalid ffprobe packet duration"
    );
    let micros = seconds * 1_000_000.0;
    ensure!(
        micros <= u64::MAX as f64,
        "ffprobe packet duration is out of range"
    );
    Ok(micros.round() as u64)
}

fn time_base_tick_us(time_base: &str) -> Result<u64> {
    let (numerator, denominator) = parse_time_base(time_base)?;
    let numerator = numerator as u128 * 1_000_000;
    let value = numerator.div_ceil(denominator as u128);
    u64::try_from(value).context("stream time-base tick is too large")
}

fn parse_data_hash(value: &str) -> Result<[u8; 32]> {
    let (_, hexadecimal) = value
        .split_once(':')
        .with_context(|| format!("invalid ffprobe packet data hash `{value}`"))?;
    ensure!(
        hexadecimal.len() == 64,
        "ffprobe packet hash is not SHA-256"
    );
    let mut output = [0_u8; 32];
    for (index, byte) in output.iter_mut().enumerate() {
        let offset = index * 2;
        *byte = u8::from_str_radix(&hexadecimal[offset..offset + 2], 16)
            .context("ffprobe packet hash contains invalid hex")?;
    }
    Ok(output)
}

async fn run_bounded_command(
    program: &Path,
    args: &[&str],
    input_path: Option<&Path>,
    stdin_data: Option<&[u8]>,
    max_stdout: usize,
    deadline: Duration,
) -> Result<ProcessOutput> {
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(if stdin_data.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(path) = input_path {
        command.arg(path);
    }
    let mut child = command
        .spawn()
        .with_context(|| format!("failed to start {}", program.display()))?;
    let stdout = child
        .stdout
        .take()
        .context("command stdout was unavailable")?;
    let stderr = child
        .stderr
        .take()
        .context("command stderr was unavailable")?;
    let mut stdout_task = tokio::spawn(read_limited_pipe(stdout, max_stdout));
    let mut stdout_done = false;
    let mut stderr_task = tokio::spawn(read_limited_pipe(stderr, MAX_STDERR_BYTES));
    let mut stderr_done = false;
    let stdin_active = stdin_data.is_some();
    let mut stdin_task = if let Some(data) = stdin_data {
        let mut stdin = child
            .stdin
            .take()
            .context("command stdin was unavailable")?;
        let bytes = data.to_vec();
        tokio::spawn(async move {
            stdin
                .write_all(&bytes)
                .await
                .context("failed to write bounded command input")
        })
    } else {
        tokio::spawn(async { Ok(()) })
    };
    let mut stdin_done = !stdin_active;
    let mut stdout_bytes = None;
    let mut stderr_bytes = None;
    let mut status = None;
    timeout(deadline, async {
        while status.is_none() || !stdout_done || !stderr_done || !stdin_done {
            tokio::select! {
                result = child.wait(), if status.is_none() => {
                    status = Some(result.context("failed to wait for command")?);
                }
                result = &mut stdout_task, if !stdout_done => {
                    stdout_bytes = Some(result.context("command stdout reader panicked")??);
                    stdout_done = true;
                }
                result = &mut stderr_task, if !stderr_done => {
                    stderr_bytes = Some(result.context("command stderr reader panicked")??);
                    stderr_done = true;
                }
                result = &mut stdin_task, if !stdin_done => {
                    result.context("command stdin writer panicked")??;
                    stdin_done = true;
                }
            }
        }
        Ok(ProcessOutput {
            status: status.context("command did not exit")?,
            stdout: stdout_bytes.unwrap_or_default(),
            stderr: stderr_bytes.unwrap_or_default(),
        })
    })
    .await
    .with_context(|| format!("{} exceeded its bounded deadline", program.display()))?
}

async fn read_limited_pipe<R>(mut reader: R, limit: usize) -> Result<Vec<u8>>
where
    R: AsyncRead + Unpin,
{
    let mut output = Vec::with_capacity(limit.min(64 * 1024));
    let mut buffer = [0_u8; 8192];
    loop {
        let count = reader
            .read(&mut buffer)
            .await
            .context("failed to read command output")?;
        if count == 0 {
            return Ok(output);
        }
        ensure!(
            output.len().saturating_add(count) <= limit,
            "command output exceeded its {limit}-byte limit"
        );
        output.extend_from_slice(&buffer[..count]);
    }
}

fn summarize_stderr(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    let summary = text.trim();
    if summary.chars().count() > 4_096 {
        format!(
            "{}… (truncated)",
            summary.chars().take(4_096).collect::<String>()
        )
    } else {
        summary.to_string()
    }
}

fn ensure_success(output: &ProcessOutput, program: &Path, action: &str) -> Result<()> {
    ensure!(
        output.status.success(),
        "{} {action} exited with status {}: {}",
        program.display(),
        output.status,
        summarize_stderr(&output.stderr)
    );
    Ok(())
}

fn write_ass_file(directory: &Path, filename: &str, document: &AssDocument) -> Result<PathBuf> {
    let path = directory.join(filename);
    let text = render_ass(document)?;
    write_private_text(&path, text.as_bytes())?;
    Ok(path)
}

fn publish_vtt_tracks(
    tracks: &[GeneratedTrack],
    staging: &Path,
    artifacts: &mut PartialJoinArtifacts,
) -> Result<Vec<JoinMuxTrack>> {
    let mut output = Vec::new();
    for track in tracks.iter().filter(|track| {
        track.format == SidecarFormat::Vtt && matches!(track.kind, GeneratedTrackKind::Subtitle)
    }) {
        let key = safe_track_key(&track.key);
        let path = staging.join(format!("joined.{key}.vtt"));
        let text = read_limited_utf8(&track.path, MAX_SIDECAR_BYTES)
            .context("failed to copy the rebased VTT sidecar")?;
        write_private_text(&path, text.as_bytes())?;
        artifacts.track(path.clone());
        output.push(JoinMuxTrack {
            key: track.key.clone(),
            path,
        });
    }
    Ok(output)
}

fn write_private_text(path: &Path, text: &[u8]) -> Result<()> {
    ensure_absent(path)?;
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    let result = (|| -> Result<()> {
        let mut file = options.open(path).with_context(|| {
            format!("failed to create private join artifact {}", path.display())
        })?;
        file.write_all(text)
            .with_context(|| format!("failed to write join artifact {}", path.display()))?;
        file.sync_all()
            .with_context(|| format!("failed to persist join artifact {}", path.display()))?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(path);
    }
    result
}

fn write_chapters_file(
    work_dir: &Path,
    parts: &[ParsedPart],
    ranges: &[(u64, u64)],
) -> Result<PathBuf> {
    let path = work_dir.join("chapters.ffmeta");
    let mut output = String::from(";FFMETADATA1\n");
    for (index, (part, (offset, _))) in parts.iter().zip(ranges).enumerate() {
        if part.media.chapters.is_empty() {
            append_ffmetadata_chapter(
                &mut output,
                *offset,
                offset
                    .checked_add(part.media.duration_us)
                    .context("chapter timestamp overflow")?,
                &part.media.part.title,
            )?;
        } else {
            for chapter in &part.media.chapters {
                let start = offset
                    .checked_add(chapter.start_us)
                    .context("chapter timestamp overflow")?;
                let end = offset
                    .checked_add(chapter.end_us)
                    .context("chapter timestamp overflow")?;
                let title = chapter.title.as_deref().unwrap_or(&part.media.part.title);
                append_ffmetadata_chapter(
                    &mut output,
                    start,
                    end,
                    &format!("Part {} — {title}", index + 1),
                )?;
            }
        }
    }
    ensure!(
        output.len() <= MAX_FFMETADATA_BYTES,
        "joined chapter metadata exceeds its size limit"
    );
    write_private_text(&path, output.as_bytes())?;
    Ok(path)
}

fn append_ffmetadata_chapter(
    output: &mut String,
    start_us: u64,
    end_us: u64,
    title: &str,
) -> Result<()> {
    ensure!(
        end_us > start_us,
        "joined chapter has an empty timeline range"
    );
    output.push_str("[CHAPTER]\nTIMEBASE=1/1000000\nSTART=");
    output.push_str(&start_us.to_string());
    output.push_str("\nEND=");
    output.push_str(&end_us.to_string());
    output.push_str("\ntitle=");
    output.push_str(&escape_ffmetadata(&sanitize_metadata_text(
        title,
        SIDECAR_TITLE_LIMIT,
    )));
    output.push('\n');
    ensure!(
        output.len() <= MAX_FFMETADATA_BYTES,
        "joined chapter metadata exceeds its size limit"
    );
    Ok(())
}

fn escape_ffmetadata(value: &str) -> String {
    let mut output = String::with_capacity(value.len());
    for character in value.chars() {
        match character {
            '\\' | '=' | ';' | '#' => {
                output.push('\\');
                output.push(character);
            }
            '\n' => output.push_str("\\n"),
            '\r' => output.push_str("\\r"),
            _ => output.push(character),
        }
    }
    output
}

fn sanitize_metadata_text(value: &str, max_chars: usize) -> String {
    value
        .chars()
        .filter(|character| !character.is_control())
        .take(max_chars)
        .collect::<String>()
        .trim()
        .to_string()
}

fn concat_manifest(parts: &[ParsedPart]) -> Result<Vec<u8>> {
    let mut manifest = String::from("ffconcat version 1.0\n");
    for part in parts {
        let path = part
            .media
            .path
            .to_str()
            .context("media path is not UTF-8 and cannot be listed in an ffconcat manifest")?;
        let demuxer = media_demuxer(&part.media.path)?;
        ensure!(
            !path.chars().any(char::is_control),
            "media path contains control characters and cannot be represented in ffconcat"
        );
        manifest.push_str("file 'file:");
        manifest.push_str(&escape_ffconcat_path(path));
        manifest.push_str("'\noption format_whitelist ");
        manifest.push_str(demuxer);
        manifest.push_str("\noption protocol_whitelist file\nduration ");
        manifest.push_str(&format_seconds(part.media.duration_us));
        manifest.push('\n');
    }
    Ok(manifest.into_bytes())
}

fn escape_ffconcat_path(path: &str) -> String {
    let mut escaped = String::with_capacity(path.len());
    for character in path.chars() {
        match character {
            '\\' => escaped.push_str("\\\\"),
            '\'' => escaped.push_str("'\\''"),
            _ => escaped.push(character),
        }
    }
    escaped
}

fn format_seconds(microseconds: u64) -> String {
    format!(
        "{}.{:06}",
        microseconds / 1_000_000,
        microseconds % 1_000_000
    )
}

async fn run_mux(
    ffmpeg: &Path,
    output: &Path,
    manifest: &[u8],
    chapter_path: &Path,
    tracks: &[GeneratedTrack],
    parts: &[ParsedPart],
) -> Result<()> {
    let mut args = vec![
        "-hide_banner".to_string(),
        "-loglevel".to_string(),
        "error".to_string(),
        "-f".to_string(),
        "concat".to_string(),
        "-safe".to_string(),
        "0".to_string(),
        "-protocol_whitelist".to_string(),
        "file,pipe".to_string(),
        "-auto_convert".to_string(),
        "0".to_string(),
        "-i".to_string(),
        "pipe:0".to_string(),
    ];
    for track in tracks {
        let path = track
            .path
            .to_str()
            .context("generated subtitle path is not UTF-8")?;
        args.extend([
            "-protocol_whitelist".to_string(),
            "file".to_string(),
            "-i".to_string(),
            path.to_string(),
        ]);
    }
    let chapter_input_index = 1 + tracks.len();
    let chapter_path_text = chapter_path
        .to_str()
        .context("chapter metadata path is not UTF-8")?;
    args.extend([
        "-protocol_whitelist".to_string(),
        "file".to_string(),
        "-f".to_string(),
        "ffmetadata".to_string(),
        "-i".to_string(),
        chapter_path_text.to_string(),
        "-map".to_string(),
        "0".to_string(),
    ]);
    let original_subtitle_count = parts[0]
        .media
        .streams
        .iter()
        .filter(|stream| stream.signature.codec_type == "subtitle")
        .count();
    for (track_index, track) in tracks.iter().enumerate() {
        let input_index = track_index + 1;
        args.extend(["-map".to_string(), format!("{input_index}:s:0")]);
        let output_subtitle_index = original_subtitle_count + track_index;
        let title = track_title(track);
        args.extend([
            format!("-metadata:s:s:{output_subtitle_index}"),
            format!("title={title}"),
            format!("-disposition:s:{output_subtitle_index}"),
            "0".to_string(),
        ]);
    }
    args.extend([
        "-map_chapters".to_string(),
        chapter_input_index.to_string(),
        "-map_metadata".to_string(),
        "0".to_string(),
        "-metadata".to_string(),
        format!("title={}", joined_title(parts)),
        "-c".to_string(),
        "copy".to_string(),
        "-avoid_negative_ts".to_string(),
        "disabled".to_string(),
        "-n".to_string(),
        "-f".to_string(),
        "matroska".to_string(),
        output
            .to_str()
            .context("joined output path is not UTF-8")?
            .to_string(),
    ]);
    let arg_refs = args.iter().map(String::as_str).collect::<Vec<_>>();
    let process = run_bounded_command(
        ffmpeg,
        &arg_refs,
        None,
        Some(manifest),
        64 * 1024,
        MUX_TIMEOUT,
    )
    .await
    .context("stream-copy mux failed")?;
    ensure_success(&process, ffmpeg, "stream-copy mux")?;
    validate_file_path_unchanged(output)?;
    Ok(())
}

fn track_title(track: &GeneratedTrack) -> String {
    match track.kind {
        GeneratedTrackKind::Subtitle => format!("Subtitle {}", track.key),
        GeneratedTrackKind::Danmaku => "Danmaku".to_string(),
        GeneratedTrackKind::Combined => format!("Subtitles + Danmaku ({})", track.key),
    }
}

fn joined_title(parts: &[ParsedPart]) -> String {
    let first = parts
        .first()
        .map(|part| sanitize_metadata_text(&part.media.part.title, SIDECAR_TITLE_LIMIT))
        .filter(|title| !title.is_empty())
        .unwrap_or_else(|| "Bilibili video".to_string());
    format!("{first} (joined)")
}

async fn validate_full_decode(ffmpeg: &Path, output: &Path) -> Result<()> {
    let args = [
        "-hide_banner",
        "-nostdin",
        "-loglevel",
        "error",
        "-xerror",
        "-err_detect",
        "explode",
        "-protocol_whitelist",
        "file",
        "-format_whitelist",
        "matroska",
        "-f",
        "matroska",
        "-i",
        output.to_str().context("joined output path is not UTF-8")?,
        "-map",
        "0:v?",
        "-map",
        "0:a?",
        "-threads",
        "1",
        "-f",
        "null",
        "-",
    ];
    let process = run_bounded_command(ffmpeg, &args, None, None, 64 * 1024, DECODE_TIMEOUT)
        .await
        .context("full A/V decode validation failed")?;
    ensure_success(&process, ffmpeg, "full A/V decode validation")
}

struct JoinWorkDirectory {
    path: PathBuf,
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
}

impl JoinWorkDirectory {
    fn create(staging: &Path) -> Result<Self> {
        let path = staging.join(".join-work");
        ensure_absent(&path)?;
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(&path).with_context(|| {
            format!(
                "failed to create private join work directory {}",
                path.display()
            )
        })?;
        let metadata = fs::symlink_metadata(&path).with_context(|| {
            format!(
                "failed to inspect private join work directory {}",
                path.display()
            )
        })?;
        ensure!(
            metadata.is_dir() && !metadata.file_type().is_symlink(),
            "join work path is not a directory"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            ensure!(
                metadata.mode() & 0o077 == 0,
                "join work directory is not private"
            );
            Ok(Self {
                path,
                device: metadata.dev(),
                inode: metadata.ino(),
            })
        }
        #[cfg(not(unix))]
        {
            Ok(Self { path })
        }
    }
}

impl Drop for JoinWorkDirectory {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if fs::symlink_metadata(&self.path)
                .is_ok_and(|metadata| metadata.dev() == self.device && metadata.ino() == self.inode)
            {
                let _ = fs::remove_dir_all(&self.path);
            }
        }
        #[cfg(not(unix))]
        {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

struct PartialJoinArtifacts {
    paths: Vec<PathBuf>,
    committed: bool,
}

impl PartialJoinArtifacts {
    fn new(_output: PathBuf) -> Self {
        Self {
            paths: Vec::new(),
            committed: false,
        }
    }

    fn track(&mut self, path: PathBuf) {
        self.paths.push(path);
    }

    fn commit(&mut self) {
        self.committed = true;
    }
}

impl Drop for PartialJoinArtifacts {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        for path in &self.paths {
            if fs::symlink_metadata(path)
                .is_ok_and(|metadata| metadata.is_file() && !metadata.file_type().is_symlink())
            {
                let _ = fs::remove_file(path);
            }
        }
    }
}

fn validate_staging_directory(staging: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(staging).with_context(|| {
        format!(
            "join staging directory is unavailable: {}",
            staging.display()
        )
    })?;
    ensure!(
        metadata.is_dir() && !metadata.file_type().is_symlink(),
        "join staging path is not a local directory"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        ensure!(
            metadata.uid() == unsafe { libc::geteuid() },
            "join staging directory is not owned by the current user"
        );
        ensure!(
            metadata.mode() & 0o077 == 0,
            "join staging directory must have mode 0700"
        );
    }
    Ok(())
}

fn verified_local_path(path: &Path, label: &str) -> Result<PathBuf> {
    let metadata = fs::symlink_metadata(path)
        .with_context(|| format!("{label} is unavailable: {}", path.display()))?;
    ensure!(
        metadata.is_file() && !metadata.file_type().is_symlink(),
        "{label} is not a regular local file: {}",
        path.display()
    );
    ensure!(metadata.len() > 0, "{label} is empty: {}", path.display());
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    options.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    let file = options
        .open(path)
        .with_context(|| format!("failed to open {label} {}", path.display()))?;
    ensure!(
        file.metadata()?.is_file(),
        "{label} changed to a non-file while opening"
    );
    fs::canonicalize(path)
        .with_context(|| format!("failed to resolve local {label} {}", path.display()))
}

fn read_limited_utf8(path: &Path, limit: u64) -> Result<String> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    options.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    let file = options
        .open(path)
        .with_context(|| format!("failed to open subtitle sidecar {}", path.display()))?;
    let before = file.metadata()?;
    ensure!(
        before.is_file(),
        "subtitle sidecar is not a regular file: {}",
        path.display()
    );
    ensure!(
        before.len() <= limit,
        "subtitle sidecar exceeds its size limit: {}",
        path.display()
    );
    let mut bytes = Vec::with_capacity(before.len() as usize);
    file.take(limit.saturating_add(1)).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= limit,
        "subtitle sidecar grew past its size limit: {}",
        path.display()
    );
    ensure!(
        bytes.len() as u64 == before.len(),
        "subtitle sidecar changed while being read: {}",
        path.display()
    );
    String::from_utf8(bytes)
        .with_context(|| format!("subtitle sidecar is not UTF-8: {}", path.display()))
}

fn ensure_absent(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(_) => bail!("join output already exists: {}", path.display()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => {
            Err(error).with_context(|| format!("failed to inspect join output {}", path.display()))
        }
    }
}

fn validate_file_path_unchanged(path: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(path)
        .with_context(|| format!("joined media output is missing: {}", path.display()))?;
    ensure!(
        metadata.is_file() && !metadata.file_type().is_symlink() && metadata.len() > 0,
        "joined media output is not a non-empty regular file: {}",
        path.display()
    );
    Ok(())
}

fn validate_mux_output(
    output: &ProbeResult,
    parts: &[ParsedPart],
    tracks: &[GeneratedTrack],
    planned_ranges: &[(u64, u64)],
) -> Result<Vec<(u64, u64)>> {
    ensure!(
        output
            .format_name
            .split(',')
            .any(|format| format == "matroska"),
        "FFmpeg output is not Matroska"
    );
    let reference_streams = &parts[0].media.streams;
    ensure!(
        output.streams.len() == reference_streams.len() + tracks.len(),
        "joined output stream count differs from the preserved source and sidecar tracks"
    );
    for (index, (expected, actual)) in reference_streams.iter().zip(&output.streams).enumerate() {
        ensure!(
            output_codec_compatible(&expected.signature, &actual.signature),
            "joined output stream {} changed codec or media parameters",
            index + 1
        );
    }
    for (index, track) in tracks.iter().enumerate() {
        let stream = &output.streams[reference_streams.len() + index];
        ensure!(
            stream.signature.codec_type == "subtitle"
                && subtitle_codec_matches(track.format, &stream.signature.codec_name),
            "joined output omitted or changed subtitle track `{}`",
            track_title(track)
        );
    }

    let output_packets = output
        .packet_bounds
        .as_ref()
        .context("joined output packet timeline was not measured")?;
    ensure!(
        output_packets.by_segment.len() == parts.len(),
        "joined output packet timeline has the wrong number of segment partitions"
    );
    let mut actual_ranges = Vec::with_capacity(parts.len());
    for (segment_index, part) in parts.iter().enumerate() {
        let expected_segment = &part.media.packet_bounds.by_stream;
        let actual_segment = &output_packets.by_segment[segment_index];
        for stream in &part.media.streams {
            let expected = expected_segment.get(&stream.index);
            let actual = actual_segment.get(&stream.index);
            let expected_count = expected.map_or(0, |summary| summary.count);
            let actual_count = actual.map_or(0, |summary| summary.count);
            ensure!(
                expected_count == actual_count,
                "joined output packet count differs for page {} stream {}",
                segment_index + 1,
                stream.index + 1
            );
            if let (Some(expected), Some(actual)) = (expected, actual) {
                ensure!(
                    expected.digest == actual.digest,
                    "joined output compressed packet payload changed for page {} stream {}; stream copy was not preserved",
                    segment_index + 1,
                    stream.index + 1
                );
            }
        }
        let video = part
            .media
            .streams
            .iter()
            .find(|stream| stream.signature.codec_type == "video")
            .context("source media lost its video stream")?;
        let actual_video = actual_segment.get(&video.index).with_context(|| {
            format!(
                "joined output has no video packets for page {}",
                segment_index + 1
            )
        })?;
        let planned = planned_ranges[segment_index];
        ensure!(
            actual_video.start_us >= 0
                && u64::try_from(actual_video.start_us)
                    .context("joined video start is negative")?
                    .abs_diff(planned.0)
                    <= 2_000
                && u64::try_from(actual_video.end_us)
                    .context("joined video end is negative")?
                    .abs_diff(planned.1)
                    <= 2_000,
            "joined page {} video presentation range differs from its measured segment range; sidecar alignment is not safe",
            segment_index + 1
        );
        actual_ranges.push((
            u64::try_from(actual_video.start_us).context("joined video start is negative")?,
            u64::try_from(actual_video.end_us).context("joined video end is negative")?,
        ));
    }

    let expected_chapters = expected_chapters(parts, planned_ranges)?;
    ensure!(
        output.chapters.len() == expected_chapters.len(),
        "joined output chapter count differs from the measured source chapters"
    );
    for (index, (expected, actual)) in expected_chapters.iter().zip(&output.chapters).enumerate() {
        let actual_start = i64::try_from(actual.start_us)
            .context("joined chapter start is outside the measured A/V timeline")?;
        let actual_end = i64::try_from(actual.end_us)
            .context("joined chapter end is outside the measured A/V timeline")?;
        ensure!(
            expected.start_us.abs_diff(actual.start_us) <= 2_000
                && expected.end_us.abs_diff(actual.end_us) <= 2_000
                && expected.title == actual.title,
            "joined output chapter {} changed its title or measured presentation range",
            index + 1
        );
        ensure!(
            actual_start >= output_packets.start_us.saturating_sub(250_000)
                && actual_end <= output_packets.end_us.saturating_add(250_000),
            "joined output chapter {} extends outside measured A/V packet bounds",
            index + 1
        );
    }
    Ok(actual_ranges)
}

fn output_codec_compatible(expected: &StreamSignature, actual: &StreamSignature) -> bool {
    expected.codec_type == actual.codec_type
        && expected.codec_name == actual.codec_name
        && expected.profile == actual.profile
        && expected.level == actual.level
        && expected.width == actual.width
        && expected.height == actual.height
        && expected.coded_width == actual.coded_width
        && expected.coded_height == actual.coded_height
        && expected.pix_fmt == actual.pix_fmt
        && expected.sample_fmt == actual.sample_fmt
        && expected.sample_rate == actual.sample_rate
        && expected.channels == actual.channels
        && expected.channel_layout == actual.channel_layout
        && expected.bits_per_sample == actual.bits_per_sample
        && expected.bits_per_raw_sample == actual.bits_per_raw_sample
        && expected.field_order == actual.field_order
        && expected.color_range == actual.color_range
        && expected.color_space == actual.color_space
        && expected.color_transfer == actual.color_transfer
        && expected.color_primaries == actual.color_primaries
}

fn subtitle_codec_matches(format: SidecarFormat, codec: &str) -> bool {
    match format {
        SidecarFormat::Ass => matches!(codec, "ass" | "ssa"),
        SidecarFormat::Srt => codec == "subrip",
        SidecarFormat::Vtt => matches!(codec, "webvtt" | "subrip"),
    }
}

fn expected_chapters(parts: &[ParsedPart], ranges: &[(u64, u64)]) -> Result<Vec<MediaChapter>> {
    let mut output = Vec::new();
    for (index, (part, (offset, _))) in parts.iter().zip(ranges).enumerate() {
        if part.media.chapters.is_empty() {
            output.push(MediaChapter {
                start_us: *offset,
                end_us: offset
                    .checked_add(part.media.duration_us)
                    .context("chapter timestamp overflow")?,
                title: Some(sanitize_metadata_text(
                    &part.media.part.title,
                    SIDECAR_TITLE_LIMIT,
                )),
            });
        } else {
            for chapter in &part.media.chapters {
                let title = chapter.title.as_deref().unwrap_or(&part.media.part.title);
                output.push(MediaChapter {
                    start_us: offset
                        .checked_add(chapter.start_us)
                        .context("chapter timestamp overflow")?,
                    end_us: offset
                        .checked_add(chapter.end_us)
                        .context("chapter timestamp overflow")?,
                    title: Some(sanitize_metadata_text(
                        &format!("Part {} — {title}", index + 1),
                        SIDECAR_TITLE_LIMIT,
                    )),
                });
            }
        }
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::process::Command as StdCommand;

    use anyhow::{Context, Result};

    use super::{
        AppConfig, GeneratedTrack, GeneratedTrackKind, JoinMuxPart, PartialJoinArtifacts,
        SidecarFormat, clip_shift_ass_event, combine_plain_subtitle_chunks, format_ass_time,
        optional_combined_ass, parse_ass, parse_ass_time, parse_sidecar, publish_vtt_tracks,
        rebase_plain_subtitle, safe_track_key, shift_ass_event, subtitle_key,
        validate_native_subtitle,
    };

    #[test]
    fn plain_srt_keeps_cue_text_and_only_shifts_timing_lines() -> Result<()> {
        let input = "1\n00:00:00,100 --> 00:00:00,900\nHello, world.\n\n2\n00:00:01,000 --> 00:00:01,500\nSecond cue\n";
        let output = rebase_plain_subtitle(input, SidecarFormat::Srt, 1_521_000, 10_000_000)?;
        assert_eq!(
            output,
            "1\n00:00:01,621 --> 00:00:02,421\nHello, world.\n\n2\n00:00:02,521 --> 00:00:03,021\nSecond cue\n"
        );
        Ok(())
    }

    #[test]
    fn ass_centiseconds_keep_leading_zeroes() -> Result<()> {
        for (text, expected) in [
            ("0:00:00.01", 10_000),
            ("0:00:00.05", 50_000),
            ("0:00:00.09", 90_000),
            ("0:00:00.005", 5_000),
        ] {
            assert_eq!(parse_ass_time(text)?, expected);
        }
        Ok(())
    }

    #[test]
    fn srt_cues_are_clipped_at_page_end_and_later_cues_are_omitted() -> Result<()> {
        let input = "1\n00:00:00,100 --> 00:00:00,900\nInside page\n\n2\n00:00:01,000 --> 00:00:02,000\nCrosses page end\n\n3\n00:00:01,500 --> 00:00:02,000\nStarts after page\n";
        let output = rebase_plain_subtitle(input, SidecarFormat::Srt, 1_000_000, 1_500_000)?;
        assert_eq!(
            output,
            "1\n00:00:01,100 --> 00:00:01,900\nInside page\n\n2\n00:00:02,000 --> 00:00:02,500\nCrosses page end\n"
        );
        Ok(())
    }

    #[test]
    fn subtitle_starts_ceil_only_when_nearest_rounding_precedes_page_start() -> Result<()> {
        let srt = "1\n00:00:00,0 --> 00:00:00,5\nCue\n";
        let rebased_srt = rebase_plain_subtitle(srt, SidecarFormat::Srt, 1_004_400, 1_000_000)?;
        assert!(rebased_srt.contains("00:00:01,005 --> 00:00:01,504"));

        let vtt = "WEBVTT\n\n00:00.0 --> 00:00.5\nCue\n";
        let rebased_vtt = rebase_plain_subtitle(vtt, SidecarFormat::Vtt, 1_004_400, 1_000_000)?;
        assert!(rebased_vtt.contains("00:01.005 --> 00:01.504"));

        let short = "1\n00:00:00,00 --> 00:00:00,01\nShort cue\n";
        let visible = rebase_plain_subtitle(short, SidecarFormat::Srt, 1_004_400, 5_000)?;
        assert!(visible.contains("00:00:01,005 --> 00:00:01,009"));
        let two_fields = "1\n00:00,100 --> 00:00,900\nShort clock\n";
        let standard = rebase_plain_subtitle(two_fields, SidecarFormat::Srt, 1_004_000, 1_000_000)?;
        assert!(standard.contains("00:00:01,104 --> 00:00:01,904"));
        let no_visible_interval = rebase_plain_subtitle(short, SidecarFormat::Srt, 1_004_400, 300)?;
        assert!(no_visible_interval.is_empty());
        Ok(())
    }

    #[test]
    fn combined_ass_decodes_vtt_space_and_direction_entities() -> Result<()> {
        let entities = "WEBVTT\n\n00:00.100 --> 00:00.800\na&nbsp;b&lrm;c&rlm;d\n";
        let converted = parse_sidecar(entities, SidecarFormat::Vtt)?;
        assert_eq!(
            converted.events[0].fields[9],
            "a\u{00a0}b\u{200e}c\u{200f}d"
        );
        Ok(())
    }

    #[test]
    fn vtt_inline_timestamps_are_rebased_with_other_markup_preserved() -> Result<()> {
        let input = "WEBVTT\n\n00:00.000 --> 00:02.000\nA<c.red>bold</c><00:00.500> karaoke <00:01.400>ending <b>word</b>\n";
        let output = rebase_plain_subtitle(input, SidecarFormat::Vtt, 1_004_000, 1_500_000)?;
        assert!(output.contains("00:01.004 --> 00:02.504"));
        assert!(
            output.contains("A<c.red>bold</c><00:01.504> karaoke <00:02.404>ending <b>word</b>")
        );

        let beyond_page = "WEBVTT\n\n00:00.000 --> 00:02.000\nText <00:01.600> future text\n";
        let error = rebase_plain_subtitle(beyond_page, SidecarFormat::Vtt, 1_004_000, 1_500_000)
            .unwrap_err();
        assert!(error.to_string().contains("VTT inline karaoke timestamp"));

        let rounds_to_end = "WEBVTT\n\n00:00.100 --> 00:00.900\nText <00:00.500> end\n";
        let error = rebase_plain_subtitle(rounds_to_end, SidecarFormat::Vtt, 1_000_300, 500_400)
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("cannot fit inside its rebased cue")
        );
        Ok(())
    }

    #[test]
    fn styled_vtt_stays_native_when_optional_ass_conversion_fails() -> Result<()> {
        let input = "WEBVTT\nKind: captions\nLanguage: en\n\nSTYLE\n::cue(.loud) { color: lime; }\n\nREGION\nid:bottom\nwidth:80%\n\nNOTE this comment is retained\ncomment text\n\nNOTEworthy\n00:00:00.500 --> 00:00:02.000 align:start position:10%\n<c.loud><b>Styled text</b></c>\n";
        assert_eq!(validate_native_subtitle(input, SidecarFormat::Vtt)?, 1);
        assert!(parse_sidecar(input, SidecarFormat::Vtt).is_err());

        let output = rebase_plain_subtitle(input, SidecarFormat::Vtt, 200_000, 1_000_500)?;
        for preserved in [
            "WEBVTT\nKind: captions\nLanguage: en",
            "STYLE\n::cue(.loud) { color: lime; }",
            "REGION\nid:bottom\nwidth:80%",
            "NOTE this comment is retained\ncomment text",
            "NOTEworthy\n00:00:00.700 --> 00:00:01.200 align:start position:10%",
            "<c.loud><b>Styled text</b></c>",
        ] {
            assert!(
                output.contains(preserved),
                "missing preserved VTT data: {preserved}"
            );
        }
        assert_eq!(validate_native_subtitle(&output, SidecarFormat::Vtt)?, 1);
        let note_like_cue = "WEBVTT\n\nNOTEworthy\n00:00:00.100 --> 00:00:00.800\nCue text\n";
        assert_eq!(
            parse_sidecar(note_like_cue, SidecarFormat::Vtt)?
                .events
                .len(),
            1
        );
        Ok(())
    }

    #[test]
    fn literal_ass_syntax_warns_for_combined_but_keeps_srt_and_vtt_text() -> Result<()> {
        let srt =
            "1\n00:00:00,000 --> 00:00:01,000\n<i>literal {example}</i> one\\<b>bold</b> \\N\n";
        let (combined_srt, srt_warning) = optional_combined_ass(srt, SidecarFormat::Srt)?;
        assert!(combined_srt.is_none());
        assert!(
            srt_warning
                .as_deref()
                .is_some_and(|warning| warning.contains("ASS-sensitive literal text"))
        );
        let rebased_srt = rebase_plain_subtitle(srt, SidecarFormat::Srt, 500_000, 2_000_000)?;
        assert!(rebased_srt.contains("<i>literal {example}</i> one\\<b>bold</b> \\N"));

        let backslash_boundary = "1\n00:00:00,000 --> 00:00:01,000\none\\<b>bold</b> trailing\\\n";
        let (combined_boundary, boundary_warning) =
            optional_combined_ass(backslash_boundary, SidecarFormat::Srt)?;
        assert!(combined_boundary.is_none());
        assert!(boundary_warning.is_some());
        let rebased_boundary =
            rebase_plain_subtitle(backslash_boundary, SidecarFormat::Srt, 500_000, 2_000_000)?;
        assert!(rebased_boundary.contains("one\\<b>bold</b> trailing\\\n"));

        let vtt = "WEBVTT\n\n00:00.000 --> 00:01.000\n<b>literal {example}</b> \\N\n";
        let (combined_vtt, vtt_warning) = optional_combined_ass(vtt, SidecarFormat::Vtt)?;
        assert!(combined_vtt.is_none());
        assert!(
            vtt_warning
                .as_deref()
                .is_some_and(|warning| warning.contains("ASS-sensitive literal text"))
        );
        let rebased_vtt = rebase_plain_subtitle(vtt, SidecarFormat::Vtt, 500_000, 2_000_000)?;
        assert!(rebased_vtt.contains("<b>literal {example}</b> \\N"));
        Ok(())
    }

    #[test]
    fn vtt_join_keeps_matching_styles_once_and_rejects_incompatible_headers() -> Result<()> {
        let first = "WEBVTT\nLanguage: en\n\nSTYLE\n::cue(.a) { color: red; }\n\nREGION\nid:bottom\nwidth:80%\n\nfirst\n00:00:00.100 --> 00:00:00.500 line:90%\n<c.a>first</c>\n";
        let second = "WEBVTT\nLanguage: en\n\nSTYLE\n::cue(.a) { color: red; }\n\nREGION\nid:bottom\nwidth:80%\n\nsecond\n00:00:01.100 --> 00:00:01.500 line:90%\n<c.a>second</c>\n";
        let output = combine_plain_subtitle_chunks(
            &[first.to_string(), second.to_string()],
            SidecarFormat::Vtt,
        )?;
        assert_eq!(output.matches("::cue(.a)").count(), 1);
        assert_eq!(output.matches("id:bottom").count(), 1);
        assert!(output.contains("<c.a>first</c>"));
        assert!(output.contains("<c.a>second</c>"));
        assert_eq!(validate_native_subtitle(&output, SidecarFormat::Vtt)?, 2);

        let incompatible = second.replace("Language: en", "Language: fr");
        assert!(
            combine_plain_subtitle_chunks(&[first.to_string(), incompatible], SidecarFormat::Vtt)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn vtt_join_accepts_pages_with_no_visible_cues() -> Result<()> {
        let source = "WEBVTT\n\n00:00.500 --> 00:00.900\nCue\n";
        let empty = rebase_plain_subtitle(source, SidecarFormat::Vtt, 0, 500_000)?;
        assert_eq!(empty, "WEBVTT\n\n");
        let visible = rebase_plain_subtitle(source, SidecarFormat::Vtt, 500_000, 1_000_000)?;
        let both = combine_plain_subtitle_chunks(&[empty.clone(), visible], SidecarFormat::Vtt)?;
        assert_eq!(validate_native_subtitle(&both, SidecarFormat::Vtt)?, 1);
        assert!(both.contains("00:01.000 --> 00:01.400"));
        let headers_only =
            combine_plain_subtitle_chunks(&[empty.clone(), empty], SidecarFormat::Vtt)?;
        assert_eq!(
            validate_native_subtitle(&headers_only, SidecarFormat::Vtt)?,
            0
        );
        Ok(())
    }

    #[test]
    fn published_vtt_copy_keeps_style_and_region_blocks() -> Result<()> {
        let root = tempfile::tempdir()?;
        let work = root.path().join("work");
        let staging = root.path().join("staging");
        fs::create_dir(&work)?;
        fs::create_dir(&staging)?;
        let source = work.join("native.zh.vtt");
        let text = "WEBVTT\n\nSTYLE\n::cue(.a) { color: red; }\n\nREGION\nid:bottom\nwidth:80%\n\n00:00:00.000 --> 00:00:01.000\n<c.a>text</c>\n";
        fs::write(&source, text)?;
        let generated = GeneratedTrack::new(
            "zh",
            source,
            SidecarFormat::Vtt,
            GeneratedTrackKind::Subtitle,
        );
        let mut artifacts = PartialJoinArtifacts::new(staging.join("joined.mkv"));
        let copied = publish_vtt_tracks(&[generated], &staging, &mut artifacts)?;
        assert_eq!(copied.len(), 1);
        assert_eq!(copied[0].key, "zh");
        assert_eq!(fs::read_to_string(&copied[0].path)?, text);
        Ok(())
    }

    #[test]
    fn ass_rebasing_preserves_positions_transforms_and_comma_text() -> Result<()> {
        let input = "[Script Info]\nScriptType: v4.00+\nPlayResX: 1920\nPlayResY: 1080\n\n[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\nStyle: Danmaku,Arial,25,&H00FFFFFF,&H000000FF,&H00000000,&H64000000,-1,0,0,0,100,100,0,0,1,2,0,7,10,10,10,1\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:00.10,0:00:00.50,Danmaku,,0,0,0,,{\\move(1920,200,-400,200)\\t(0,500,\\fs30)}hello,world\n";
        let document = parse_ass(input)?;
        let shifted = shift_ass_event(
            &document.events[0],
            &document.event_format,
            &document.event_format,
            1_521_000,
        )?;
        assert_eq!(shifted.fields[1], "0:00:01.62");
        assert_eq!(shifted.fields[2], "0:00:02.02");
        assert_eq!(
            shifted.fields[9],
            "{\\move(1920,200,-400,200)\\t(0,500,\\fs30)}hello,world"
        );
        assert_eq!(format_ass_time(1_521_000), "0:00:01.52");
        Ok(())
    }

    #[test]
    fn ass_cues_are_clipped_without_changing_effect_tags() -> Result<()> {
        let mut input = make_test_ass("{\\move(1920,200,-400,200)\\t(0,500,\\fs30)}crossing")
            .replace("0:00:00.50", "0:00:02.00");
        input.push_str("Dialogue: 0,0:00:01.00,0:00:02.00,Danmaku,,0,0,0,,too late\n");
        let document = parse_ass(&input)?;
        let visible = clip_shift_ass_event(
            &document.events[0],
            &document.event_format,
            &document.event_format,
            200_000,
            1_000_000,
        )?
        .context("crossing ASS cue should remain visible")?;
        assert_eq!(visible.fields[1], "0:00:00.30");
        assert_eq!(visible.fields[2], "0:00:01.20");
        assert_eq!(
            visible.fields[9],
            "{\\move(1920,200,-400,200,0,1900)\\t(0,500,\\fs30)}crossing"
        );
        assert!(
            clip_shift_ass_event(
                &document.events[1],
                &document.event_format,
                &document.event_format,
                200_000,
                1_000_000,
            )?
            .is_none()
        );
        Ok(())
    }

    #[test]
    fn ass_start_ceil_prevents_rounding_before_page_start() -> Result<()> {
        let input = make_test_ass("at page start")
            .replace("0:00:00.10", "0:00:00.00")
            .replace("0:00:00.50", "0:00:01.00");
        let document = parse_ass(&input)?;
        let visible = clip_shift_ass_event(
            &document.events[0],
            &document.event_format,
            &document.event_format,
            1_004_000,
            1_500_000,
        )?
        .context("ASS cue should remain visible")?;
        assert_eq!(visible.fields[1], "0:00:01.01");
        assert_eq!(visible.fields[2], "0:00:02.00");
        Ok(())
    }

    #[test]
    fn embedded_subtitle_packets_must_stay_inside_video_page_bounds() {
        let video = super::PacketStreamSummary {
            count: 3,
            start_us: 0,
            end_us: 1_500_000,
            digest: [0; 32],
        };
        let inside = super::PacketStreamSummary {
            count: 1,
            start_us: 100_000,
            end_us: 1_400_000,
            digest: [0; 32],
        };
        let after_end = super::PacketStreamSummary {
            end_us: 1_600_000,
            ..inside.clone()
        };
        assert!(super::validate_embedded_subtitle_bounds(&[(2, &inside)], &video).is_ok());
        assert!(super::validate_embedded_subtitle_bounds(&[(2, &after_end)], &video).is_err());
    }

    #[test]
    fn explicit_filename_language_keys_are_normalized_for_publication() {
        assert_eq!(subtitle_key(PathBuf::from("P002.zh.srt").as_path()), "zh");
        assert_eq!(
            subtitle_key(PathBuf::from("Episode.subtitle-zh-Hans.srt").as_path()),
            "zh-hans"
        );
        assert_eq!(safe_track_key("zh-HANS"), "zh-hans");
        assert_eq!(subtitle_key(PathBuf::from("title.srt").as_path()), "und");
    }

    #[test]
    fn ffconcat_path_uses_local_file_protocol_and_escaped_apostrophe() {
        let path = "/tmp/John's clip.mp4";
        let escaped = super::escape_ffconcat_path(path);
        assert_eq!(escaped, "/tmp/John'\\''s clip.mp4");
        let manifest_line = format!("file 'file:{escaped}'");
        assert_eq!(manifest_line, "file 'file:/tmp/John'\\''s clip.mp4'");
    }

    fn make_test_ass(text: &str) -> String {
        format!(
            "[Script Info]\nScriptType: v4.00+\nPlayResX: 1920\nPlayResY: 1080\n\n[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\nStyle: Danmaku,Arial,25,&H00FFFFFF,&H000000FF,&H00000000,&H64000000,-1,0,0,0,100,100,0,0,1,2,0,7,10,10,10,1\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:00.10,0:00:00.50,Danmaku,,0,0,0,,{text}\n"
        )
    }

    #[tokio::test]
    async fn synthetic_h264_aac_join_preserves_packets_and_measured_offsets() -> Result<()> {
        let availability = StdCommand::new("ffmpeg")
            .args(["-hide_banner", "-encoders"])
            .output();
        let Ok(availability) = availability else {
            eprintln!(
                "SKIP: ffmpeg is unavailable; H.264/AAC stream-copy fixture was not generated"
            );
            return Ok(());
        };
        let encoders = format!(
            "{}{}",
            String::from_utf8_lossy(&availability.stdout),
            String::from_utf8_lossy(&availability.stderr)
        );
        if !encoders.contains("libx264") {
            eprintln!(
                "SKIP: libx264 is unavailable; H.264/AAC stream-copy fixture was not generated"
            );
            return Ok(());
        }

        let root = tempfile::tempdir()?;
        let source_dir = root.path().join("source's files");
        fs::create_dir(&source_dir)?;
        let staging = root.path().join("staging");
        fs::create_dir(&staging)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&staging, fs::Permissions::from_mode(0o700))?;
        }

        let mut media_paths = Vec::new();
        let mut subtitle_paths = Vec::new();
        let mut danmaku_paths = Vec::new();
        for index in 1..=2 {
            let media = source_dir.join(format!("part-{index}.mp4"));
            let generated = StdCommand::new("ffmpeg")
                .args([
                    "-hide_banner",
                    "-loglevel",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "testsrc2=size=128x72:rate=25:duration=1.5",
                    "-f",
                    "lavfi",
                    "-i",
                    "anullsrc=r=48000:cl=stereo",
                    "-t",
                    "1.5",
                    "-c:v",
                    "libx264",
                    "-preset",
                    "ultrafast",
                    "-bf",
                    "2",
                    "-g",
                    "25",
                    "-c:a",
                    "aac",
                    "-b:a",
                    "64k",
                    "-movflags",
                    "+faststart",
                ])
                .arg(&media)
                .output()?;
            if !generated.status.success() {
                eprintln!(
                    "SKIP: H.264/AAC fixture generation failed: {}",
                    String::from_utf8_lossy(&generated.stderr)
                        .chars()
                        .take(1000)
                        .collect::<String>()
                );
                return Ok(());
            }
            let subtitle = source_dir.join(format!("part-{index}.zh.srt"));
            fs::write(
                &subtitle,
                format!("1\n00:00:00,100 --> 00:00:00,800\nPart {index}\n"),
            )?;
            let danmaku = source_dir.join(format!("danmaku-{index}.ass"));
            fs::write(&danmaku, make_test_ass(&format!("Comment {index}")))?;
            media_paths.push(media);
            subtitle_paths.push(subtitle);
            danmaku_paths.push(danmaku);
        }

        let parts = (0..2)
            .map(|index| JoinMuxPart {
                media: media_paths[index].clone(),
                title: format!("Part {}", index + 1),
                subtitles: vec![subtitle_paths[index].clone()],
                danmaku: vec![danmaku_paths[index].clone()],
            })
            .collect::<Vec<_>>();
        let mut config = AppConfig::for_test();
        config.tools.ffmpeg = PathBuf::from("ffmpeg");
        let result = super::mux_parts(&config, &parts, &staging).await?;
        assert_eq!(result.combined_tracks.len(), 1);
        assert_eq!(result.combined_tracks[0].key, "zh");
        assert!(result.combined_tracks[0].path.is_file());
        assert!(
            result.ranges[0].0 > 0,
            "AAC priming should be reflected in the measured output video PTS"
        );
        assert!(result.ranges[1].0.abs_diff(result.ranges[0].1) <= 2_000);
        assert!(result.combined_warning.is_none());
        assert!(result.output.is_file());
        Ok(())
    }
}
