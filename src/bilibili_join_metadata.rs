use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct JoinMetadata {
    pub bvid: String,
    pub title: String,
    pub inputs_sha256: String,
    pub media_sha256: String,
    pub media_bytes: u64,
    pub parts: Vec<JoinPart>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sidecars: Vec<JoinSidecar>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct JoinSidecar {
    /// Filename suffix including its leading dot, such as `.zh.vtt`.
    pub suffix: String,
    pub bytes: u64,
    pub sha256: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct JoinIdentity {
    pub bvid: String,
    pub inputs_sha256: String,
    pub parts: Vec<JoinPartIdentity>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct JoinPartIdentity {
    pub cid: u64,
    pub page: u32,
    pub start_us: u64,
    pub end_us: u64,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct JoinPart {
    pub cid: u64,
    pub page: u32,
    pub title: String,
    /// Inclusive start of the selected source range, in microseconds.
    pub start_us: u64,
    /// Exclusive end of the selected source range, in microseconds.
    pub end_us: u64,
}

const JOIN_NFO_VERSION: &str = "1";
const JOIN_ELEMENT: &str = "<bilibili_join version=\"1\">";
const JOIN_ELEMENT_CLOSE: &str = "</bilibili_join>";
const MIN_JOIN_PARTS: usize = 2;
const MAX_JOIN_PARTS: usize = 500;
const MAX_JOIN_DURATION_US: u64 = 7 * 24 * 60 * 60 * 1_000_000;
const MAX_JOIN_LEADING_OFFSET_US: u64 = 50_000;
const MAX_JOIN_BOUNDARY_DELTA_US: u64 = 2_000;
const MAX_JOIN_SIDECARS: usize = 32;
const MAX_JOIN_SIDECAR_BYTES: u64 = 16 * 1024 * 1024;
const MAX_JOIN_TOTAL_SIDECAR_BYTES: u64 = MAX_JOIN_SIDECARS as u64 * MAX_JOIN_SIDECAR_BYTES;

pub(crate) fn render_nfo(metadata: &JoinMetadata) -> Result<String> {
    validate_metadata(metadata)?;
    let payload =
        serde_json::to_string(metadata).context("failed to serialize Bilibili join metadata")?;
    Ok(format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<movie>\n  <title>{}</title>\n  <uniqueid type=\"bilibili-joined\">{}</uniqueid>\n  <bilibili_join version=\"{JOIN_NFO_VERSION}\">{}</bilibili_join>\n</movie>\n",
        escape_xml_text(&metadata.title),
        metadata.bvid,
        escape_xml_text(&payload),
    ))
}

pub(crate) fn parse_nfo(content: &str) -> Result<Option<JoinMetadata>> {
    let marker_count = content.matches("<bilibili_join").count();
    if marker_count == 0 {
        return Ok(None);
    }
    if content.len() > 1024 * 1024 {
        bail!("Bilibili join NFO exceeds the 1 MiB metadata limit");
    }
    if marker_count != 1 {
        bail!("NFO contains multiple Bilibili join metadata elements");
    }

    let Some((prefix, after_open)) = content.split_once(JOIN_ELEMENT) else {
        bail!("NFO contains an unsupported or malformed Bilibili join metadata element");
    };
    let Some((payload_xml, suffix)) = after_open.split_once(JOIN_ELEMENT_CLOSE) else {
        bail!("NFO contains an unterminated Bilibili join metadata element");
    };
    if suffix.contains("<bilibili_join") || !suffix.contains("</movie>") {
        bail!("NFO contains malformed Bilibili joined-media structure");
    }

    let payload = unescape_xml_text(payload_xml)?;
    let metadata: JoinMetadata = serde_json::from_str(&payload)
        .context("failed to parse Bilibili join metadata from NFO")?;
    let mut metadata = metadata;

    if !prefix.contains("<movie>") || !suffix.contains("</movie>") {
        bail!("NFO is missing its movie root element");
    }
    let title = unique_element_text(content, "<title>", "</title>")?;
    validate_title(&title, "joined title")?;
    metadata.title = title.trim().to_string();
    let bvid = unique_element_text(
        content,
        "<uniqueid type=\"bilibili-joined\">",
        "</uniqueid>",
    )?;
    if bvid.trim() != metadata.bvid {
        bail!("NFO BVID does not match its Bilibili join metadata");
    }
    validate_metadata(&metadata)?;

    Ok(Some(metadata))
}

fn unique_element_text(content: &str, open: &str, close: &str) -> Result<String> {
    if content.matches(open).count() != 1 {
        bail!("NFO contains a missing or repeated metadata element");
    }
    let Some((_, rest)) = content.split_once(open) else {
        bail!("NFO metadata element is missing");
    };
    let Some((text, _)) = rest.split_once(close) else {
        bail!("NFO metadata element is unterminated");
    };
    unescape_xml_text(text)
}

fn validate_metadata(metadata: &JoinMetadata) -> Result<()> {
    metadata.identity().validate()?;
    validate_title(&metadata.title, "joined title")?;
    for part in &metadata.parts {
        validate_title(&part.title, "part title")?;
    }
    validate_sha256(&metadata.media_sha256, "joined media")?;
    if metadata.media_bytes == 0 {
        bail!("Bilibili join metadata has an empty joined media file");
    }
    if metadata.sidecars.len() > MAX_JOIN_SIDECARS {
        bail!("Bilibili join metadata exceeds the {MAX_JOIN_SIDECARS} companion limit");
    }
    let mut suffixes = BTreeSet::new();
    let mut total_sidecar_bytes = 0_u64;
    for sidecar in &metadata.sidecars {
        validate_join_sidecar_suffix(&sidecar.suffix)?;
        if !suffixes.insert(sidecar.suffix.to_ascii_lowercase()) {
            bail!("Bilibili join metadata contains a repeated companion suffix");
        }
        if sidecar.bytes == 0 || sidecar.bytes > MAX_JOIN_SIDECAR_BYTES {
            bail!("Bilibili join metadata contains an empty or oversized companion");
        }
        validate_sha256(&sidecar.sha256, "joined companion")?;
        total_sidecar_bytes = total_sidecar_bytes
            .checked_add(sidecar.bytes)
            .context("Bilibili join companion size overflowed")?;
        if total_sidecar_bytes > MAX_JOIN_TOTAL_SIDECAR_BYTES {
            bail!("Bilibili join metadata exceeds the companion size limit");
        }
    }
    Ok(())
}

fn validate_join_sidecar_suffix(suffix: &str) -> Result<()> {
    let key = suffix
        .strip_prefix(".subtitles-danmaku.")
        .and_then(|suffix| suffix.strip_suffix(".ass"))
        .or_else(|| {
            suffix
                .strip_prefix('.')
                .and_then(|suffix| suffix.strip_suffix(".vtt"))
        })
        .context("Bilibili join companion suffix must be a VTT or joined ASS filename suffix")?;
    if !(1..=32).contains(&key.len())
        || !key
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    {
        bail!("Bilibili join companion suffix contains an invalid track key");
    }
    Ok(())
}

impl JoinMetadata {
    pub(crate) fn identity(&self) -> JoinIdentity {
        JoinIdentity {
            bvid: self.bvid.clone(),
            inputs_sha256: self.inputs_sha256.clone(),
            parts: self
                .parts
                .iter()
                .map(|part| JoinPartIdentity {
                    cid: part.cid,
                    page: part.page,
                    start_us: part.start_us,
                    end_us: part.end_us,
                })
                .collect(),
        }
        .canonicalized()
    }
}

impl JoinIdentity {
    pub(crate) fn canonicalized(&self) -> Self {
        let mut identity = self.clone();
        identity.inputs_sha256.make_ascii_lowercase();
        identity
    }

    pub(crate) fn validate(&self) -> Result<()> {
        if !is_bvid(&self.bvid) {
            bail!("Bilibili join metadata contains an invalid BVID");
        }
        validate_sha256(&self.inputs_sha256, "input recipe")?;
        if !(MIN_JOIN_PARTS..=MAX_JOIN_PARTS).contains(&self.parts.len()) {
            bail!(
                "Bilibili join metadata must contain between {MIN_JOIN_PARTS} and {MAX_JOIN_PARTS} source parts"
            );
        }
        let mut cids = BTreeSet::new();
        let mut previous_end_us = None;
        for (offset, part) in self.parts.iter().enumerate() {
            let expected_page = u32::try_from(offset + 1)
                .context("Bilibili join page count exceeds the supported range")?;
            if part.cid == 0
                || !cids.insert(part.cid)
                || part.page != expected_page
                || previous_end_us.is_some_and(|end_us| {
                    part.start_us.abs_diff(end_us) > MAX_JOIN_BOUNDARY_DELTA_US
                })
                || (offset == 0 && part.start_us > MAX_JOIN_LEADING_OFFSET_US)
                || part.end_us <= part.start_us
                || part.end_us > MAX_JOIN_DURATION_US
            {
                bail!(
                    "Bilibili join metadata contains a duplicate CID, invalid page order, or non-contiguous half-open time range"
                );
            }
            previous_end_us = Some(part.end_us);
        }
        Ok(())
    }
}

fn is_bvid(value: &str) -> bool {
    value.strip_prefix("BV").is_some_and(|suffix| {
        suffix.len() == 10 && suffix.bytes().all(|byte| byte.is_ascii_alphanumeric())
    })
}

fn validate_sha256(value: &str, name: &str) -> Result<()> {
    if value.len() != 64 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        bail!("Bilibili join metadata contains an invalid {name} SHA-256 digest");
    }
    Ok(())
}

fn validate_title(value: &str, name: &str) -> Result<()> {
    if value.trim().is_empty() {
        bail!("Bilibili join metadata contains an empty {name}");
    }
    if !value.chars().all(is_xml_character) {
        bail!(
            "Bilibili join metadata contains a character that XML cannot represent in the {name}"
        );
    }
    Ok(())
}

fn is_xml_character(character: char) -> bool {
    matches!(character, '\u{9}' | '\u{a}' | '\u{d}')
        || ('\u{20}'..='\u{d7ff}').contains(&character)
        || ('\u{e000}'..='\u{fffd}').contains(&character)
        || ('\u{10000}'..='\u{10ffff}').contains(&character)
}

fn escape_xml_text(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for character in value.chars() {
        match character {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&apos;"),
            _ => escaped.push(character),
        }
    }
    escaped
}

fn unescape_xml_text(value: &str) -> Result<String> {
    let mut unescaped = String::with_capacity(value.len());
    let mut rest = value;
    while let Some((plain, entity_or_rest)) = rest.split_once('&') {
        unescaped.push_str(plain);
        let Some((entity, remaining)) = entity_or_rest.split_once(';') else {
            bail!("NFO contains an unterminated XML entity");
        };
        let character = match entity {
            "amp" => '&',
            "lt" => '<',
            "gt" => '>',
            "quot" => '"',
            "apos" => '\'',
            value if value.starts_with("#x") => {
                let codepoint = u32::from_str_radix(&value[2..], 16)
                    .context("NFO contains an invalid hexadecimal XML character reference")?;
                char::from_u32(codepoint)
                    .filter(|character| is_xml_character(*character))
                    .context("NFO contains an unsupported XML character reference")?
            }
            value if value.starts_with('#') => {
                let codepoint = value[1..]
                    .parse::<u32>()
                    .context("NFO contains an invalid decimal XML character reference")?;
                char::from_u32(codepoint)
                    .filter(|character| is_xml_character(*character))
                    .context("NFO contains an unsupported XML character reference")?
            }
            _ => bail!("NFO contains an unsupported XML entity"),
        };
        unescaped.push(character);
        rest = remaining;
    }
    unescaped.push_str(rest);
    Ok(unescaped)
}

#[cfg(test)]
mod tests {
    use super::{
        JoinMetadata, JoinPart, JoinSidecar, MAX_JOIN_BOUNDARY_DELTA_US, MAX_JOIN_DURATION_US,
        MAX_JOIN_LEADING_OFFSET_US, MAX_JOIN_SIDECAR_BYTES, MAX_JOIN_SIDECARS, parse_nfo,
        render_nfo,
    };

    fn fixture() -> JoinMetadata {
        JoinMetadata {
            bvid: "BV1abCDefG12".to_string(),
            title: "A <joined> & \"quoted\" video".to_string(),
            inputs_sha256: "a".repeat(64),
            media_sha256: "b".repeat(64),
            media_bytes: 987_654,
            sidecars: Vec::new(),
            parts: vec![
                JoinPart {
                    cid: 123,
                    page: 1,
                    title: "Opening & setup".to_string(),
                    start_us: 0,
                    end_us: 75_999_998,
                },
                JoinPart {
                    cid: 456,
                    page: 2,
                    title: "Closing <credits>".to_string(),
                    start_us: 75_999_998,
                    end_us: 88_345_675,
                },
            ],
        }
    }

    #[test]
    fn nfo_round_trip_preserves_recipe_and_half_open_ranges() {
        let metadata = fixture();
        let nfo = render_nfo(&metadata).expect("render join NFO");

        assert!(nfo.contains("<uniqueid type=\"bilibili-joined\">BV1abCDefG12</uniqueid>"));
        assert!(nfo.contains("&quot;start_us&quot;:0"));
        assert!(nfo.contains("&quot;end_us&quot;:88345675"));
        assert_eq!(parse_nfo(&nfo).expect("parse join NFO"), Some(metadata));
    }

    #[test]
    fn companion_manifest_round_trips_and_legacy_nfo_defaults_empty() {
        let legacy = fixture();
        let legacy_nfo = render_nfo(&legacy).expect("render legacy joined NFO");
        assert!(!legacy_nfo.contains("\"sidecars\""));
        assert_eq!(
            parse_nfo(&legacy_nfo)
                .expect("parse legacy joined NFO")
                .expect("legacy joined marker should parse")
                .sidecars,
            Vec::new()
        );

        let mut with_sidecars = fixture();
        with_sidecars.sidecars = vec![
            JoinSidecar {
                suffix: ".zh.vtt".to_string(),
                bytes: 128,
                sha256: "c".repeat(64),
            },
            JoinSidecar {
                suffix: ".subtitles-danmaku.zh-ass.ass".to_string(),
                bytes: 256,
                sha256: "d".repeat(64),
            },
        ];
        let nfo = render_nfo(&with_sidecars).expect("render companion manifest");
        assert_eq!(
            parse_nfo(&nfo).expect("parse companion manifest"),
            Some(with_sidecars)
        );
    }

    #[test]
    fn companion_manifest_rejects_unsafe_suffixes_duplicates_and_oversized_entries() {
        for suffix in [
            "zh.vtt",
            ".zh.ass",
            ".zh/subtitle.vtt",
            ".subtitles-danmaku.zh.vtt",
            ".a.b.vtt",
        ] {
            let mut invalid = fixture();
            invalid.sidecars.push(JoinSidecar {
                suffix: suffix.to_string(),
                bytes: 1,
                sha256: "a".repeat(64),
            });
            assert!(
                render_nfo(&invalid).is_err(),
                "accepted invalid suffix {suffix}"
            );
        }

        let mut duplicate = fixture();
        let sidecar = JoinSidecar {
            suffix: ".zh.vtt".to_string(),
            bytes: 1,
            sha256: "a".repeat(64),
        };
        duplicate.sidecars = vec![sidecar.clone(), sidecar];
        assert!(render_nfo(&duplicate).is_err());

        let mut oversized = fixture();
        oversized.sidecars.push(JoinSidecar {
            suffix: ".zh.vtt".to_string(),
            bytes: MAX_JOIN_SIDECAR_BYTES + 1,
            sha256: "a".repeat(64),
        });
        assert!(render_nfo(&oversized).is_err());

        let mut excessive_count = fixture();
        excessive_count.sidecars = (0..=MAX_JOIN_SIDECARS)
            .map(|index| JoinSidecar {
                suffix: format!(".key-{index}.vtt"),
                bytes: 1,
                sha256: "b".repeat(64),
            })
            .collect();
        assert!(render_nfo(&excessive_count).is_err());
    }

    #[test]
    fn unrelated_nfo_has_no_join_metadata() {
        assert_eq!(
            parse_nfo("<movie><title>ordinary</title></movie>").expect("parse ordinary NFO"),
            None
        );
    }

    #[test]
    fn parse_rejects_unsupported_join_schema_versions() {
        let nfo = render_nfo(&fixture()).expect("render join NFO").replace(
            "<bilibili_join version=\"1\">",
            "<bilibili_join version=\"2\">",
        );
        assert!(parse_nfo(&nfo).is_err());
    }

    #[test]
    fn edited_outer_title_does_not_change_join_identity_or_ranges() {
        let metadata = fixture();
        let nfo = render_nfo(&metadata).expect("render join NFO").replace(
            "<title>A &lt;joined&gt; &amp; &quot;quoted&quot; video</title>",
            "<title>Renamed by File Manager</title>",
        );

        let parsed = parse_nfo(&nfo)
            .expect("parse renamed joined NFO")
            .expect("joined NFO marker should remain recognized");
        assert_eq!(parsed.title, "Renamed by File Manager");
        assert_eq!(parsed.identity(), metadata.identity());
        assert_eq!(parsed.parts, metadata.parts);
    }

    #[test]
    fn render_rejects_invalid_half_open_ranges_and_digests() {
        let mut invalid_range = fixture();
        invalid_range.parts[0].end_us = invalid_range.parts[0].start_us;
        assert!(render_nfo(&invalid_range).is_err());

        let mut invalid_boundary = fixture();
        invalid_boundary.parts[1].start_us += MAX_JOIN_BOUNDARY_DELTA_US + 1;
        assert!(render_nfo(&invalid_boundary).is_err());

        let mut invalid_digest = fixture();
        invalid_digest.inputs_sha256 = "not-a-sha256".to_string();
        assert!(render_nfo(&invalid_digest).is_err());
    }

    #[test]
    fn join_identity_requires_ordered_unique_pages_and_cids_with_bounded_ranges() {
        let mut duplicate_cid = fixture();
        duplicate_cid.parts[1].cid = duplicate_cid.parts[0].cid;
        assert!(render_nfo(&duplicate_cid).is_err());

        let mut reordered_pages = fixture();
        reordered_pages.parts[1].page = 3;
        assert!(render_nfo(&reordered_pages).is_err());

        let mut too_many_parts = fixture();
        let part = too_many_parts.parts[1].clone();
        let mut next_start_us = too_many_parts.parts[1].end_us;
        for page in 3..=501 {
            let end_us = next_start_us + 1_000_000;
            too_many_parts.parts.push(JoinPart {
                cid: u64::from(page) + 1000,
                page,
                title: part.title.clone(),
                start_us: next_start_us,
                end_us,
            });
            next_start_us = end_us;
        }
        assert!(render_nfo(&too_many_parts).is_err());

        let mut excessive_time = fixture();
        excessive_time.parts[1].end_us = MAX_JOIN_DURATION_US + 1;
        assert!(render_nfo(&excessive_time).is_err());

        let mut mux_measured_leading_offset = fixture();
        for part in &mut mux_measured_leading_offset.parts {
            part.start_us += 21_000;
            part.end_us += 21_000;
        }
        assert!(render_nfo(&mux_measured_leading_offset).is_ok());

        let mut excessive_leading_offset = fixture();
        excessive_leading_offset.parts[0].start_us = MAX_JOIN_LEADING_OFFSET_US + 1;
        assert!(render_nfo(&excessive_leading_offset).is_err());
    }
}
