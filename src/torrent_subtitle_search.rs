use std::env;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use reqwest::header::{ACCEPT, CONTENT_TYPE, HeaderValue, LOCATION, USER_AGENT};
use reqwest::{Client, Method, Response, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use url::Url;

use crate::torrent_subtitle_files::MAX_SUBTITLE_BYTES;

const API_ROOT: &str = "https://api.opensubtitles.com/api/v1";
const API_HOSTS: [&str; 2] = ["api.opensubtitles.com", "vip-api.opensubtitles.com"];
const DOWNLOAD_HOSTS: [&str; 2] = ["dl.opensubtitles.com", "www.opensubtitles.com"];
const API_KEY_ENV: &str = "OPENSUBTITLES_API_KEY";
const USER_AGENT_VALUE: &str = concat!("Telegram-Video-Downloader/", env!("CARGO_PKG_VERSION"));
const MAX_CANDIDATES: usize = 20;
const MAX_QUERY_CHARS: usize = 256;
const MAX_REDIRECTS: usize = 4;
const MAX_API_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(25);
const MAX_CANDIDATE_TEXT_BYTES: usize = 512;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SubtitleCandidate {
    pub(crate) file_id: u64,
    pub(crate) name: String,
    pub(crate) language: String,
    pub(crate) release: String,
    pub(crate) exact_match: bool,
}

#[derive(Debug, Clone, Copy)]
enum SearchCriterion<'a> {
    MovieHash(&'a str),
    Query(&'a str),
}

/// The provider is opt-in: a non-empty API key must be supplied through the process environment.
pub(crate) fn configured() -> bool {
    env::var(API_KEY_ENV).is_ok_and(|key| !key.trim().is_empty())
}

/// Search by hash first; use text only when the caller supplied it explicitly.
/// A text query can include a year or an SxxExx episode marker, which are sent as filters too.
pub(crate) async fn search(
    movie_hash: Option<&str>,
    query: Option<&str>,
    language: &str,
) -> Result<Vec<SubtitleCandidate>> {
    let languages = normalize_languages(language)?;

    if let Some(movie_hash) = movie_hash {
        let movie_hash = normalize_movie_hash(movie_hash)?;
        let results = search_once(SearchCriterion::MovieHash(&movie_hash), &languages).await?;
        if !results.is_empty() || query.is_none_or(|query| query.trim().is_empty()) {
            return Ok(results);
        }
    }

    let Some(query) = query.map(str::trim).filter(|query| !query.is_empty()) else {
        return Ok(Vec::new());
    };
    let query = normalize_query(query)?;
    search_once(SearchCriterion::Query(&query), &languages).await
}

/// Request a selected subtitle file by its numeric OpenSubtitles `file_id`.
/// The API's optional `sub_format` is omitted so the selected original format is preserved.
pub(crate) async fn download(file_id: u64) -> Result<Vec<u8>> {
    if file_id == 0 || file_id > i32::MAX as u64 {
        bail!("OpenSubtitles file ID is outside the supported numeric range");
    }

    let api_key = api_key_header()?;
    let url = Url::parse(&format!("{API_ROOT}/download"))?;
    let response = send_api_request(
        Method::POST,
        url,
        Some(json!({ "file_id": file_id })),
        &api_key,
    )
    .await?;
    let body = read_limited(
        response,
        MAX_API_RESPONSE_BYTES,
        "OpenSubtitles download response",
    )
    .await?;
    let payload: Value = serde_json::from_slice(&body)
        .context("OpenSubtitles returned an invalid download response")?;
    let link = payload
        .get("link")
        .and_then(Value::as_str)
        .filter(|link| !link.trim().is_empty())
        .ok_or_else(|| anyhow::anyhow!("OpenSubtitles response did not include a download link"))?;
    if let Some(file_name) = payload.get("file_name").and_then(Value::as_str)
        && let Some(format) = format_from_name(file_name)
        && !matches!(format.as_str(), "srt" | "ass")
    {
        bail!("OpenSubtitles selected file is not in a supported subtitle format");
    }

    let download_url = checked_download_url(link)?;
    let response = send_download_request(download_url).await?;
    let bytes = read_limited(response, MAX_SUBTITLE_BYTES, "subtitle file").await?;
    if bytes.is_empty() {
        bail!("OpenSubtitles returned an empty subtitle file");
    }
    Ok(bytes)
}

async fn search_once(
    criterion: SearchCriterion<'_>,
    languages: &str,
) -> Result<Vec<SubtitleCandidate>> {
    let url = build_search_url(criterion, languages)?;
    let api_key = api_key_header()?;
    let response = send_api_request(Method::GET, url, None, &api_key).await?;
    let body = read_limited(
        response,
        MAX_API_RESPONSE_BYTES,
        "OpenSubtitles search response",
    )
    .await?;
    let payload: Value = serde_json::from_slice(&body)
        .context("OpenSubtitles returned an invalid search response")?;
    Ok(parse_candidates(&payload))
}

fn build_search_url(criterion: SearchCriterion<'_>, languages: &str) -> Result<Url> {
    let mut url = Url::parse(&format!("{API_ROOT}/subtitles"))?;
    {
        let mut pairs = url.query_pairs_mut();
        match criterion {
            SearchCriterion::MovieHash(movie_hash) => {
                pairs.append_pair("languages", languages);
                pairs.append_pair("moviehash", movie_hash);
                pairs.append_pair("moviehash_match", "only");
            }
            SearchCriterion::Query(query) => {
                if let Some((_season, episode)) = find_episode(query) {
                    pairs.append_pair("episode_number", &episode.to_string());
                }
                pairs.append_pair("languages", languages);
                pairs.append_pair("query", &query.to_lowercase());
                if let Some((season, _episode)) = find_episode(query) {
                    pairs.append_pair("season_number", &season.to_string());
                }
                if let Some(year) = find_year(query) {
                    pairs.append_pair("year", &year.to_string());
                }
            }
        }
    }
    Ok(url)
}

async fn send_api_request(
    method: Method,
    mut url: Url,
    body: Option<Value>,
    api_key: &HeaderValue,
) -> Result<Response> {
    let client = http_client()?;
    for redirect_count in 0..=MAX_REDIRECTS {
        validate_api_url(&url)?;
        let mut request = client
            .request(method.clone(), url.clone())
            .header(ACCEPT, "application/json")
            .header(USER_AGENT, USER_AGENT_VALUE)
            .header("Api-Key", api_key.clone());
        if let Some(body) = body.as_ref() {
            request = request.header(CONTENT_TYPE, "application/json").json(body);
        }
        let response = request.send().await.map_err(|error| {
            anyhow::anyhow!("OpenSubtitles API request failed: {}", error.without_url())
        })?;
        if !is_redirect(response.status()) {
            if !response.status().is_success() {
                bail!("OpenSubtitles API returned HTTP {}", response.status());
            }
            return Ok(response);
        }
        if method != Method::GET {
            bail!("OpenSubtitles API redirected a download request; refusing to repeat it");
        }
        if redirect_count == MAX_REDIRECTS {
            bail!("OpenSubtitles API exceeded the redirect limit");
        }
        let location = response
            .headers()
            .get(LOCATION)
            .and_then(|value| value.to_str().ok())
            .ok_or_else(|| {
                anyhow::anyhow!("OpenSubtitles API redirect did not include a valid location")
            })?;
        url = url
            .join(location)
            .context("OpenSubtitles API returned an invalid redirect location")?;
    }
    unreachable!("the redirect loop always returns or errors")
}

async fn send_download_request(mut url: Url) -> Result<Response> {
    let client = http_client()?;
    for redirect_count in 0..=MAX_REDIRECTS {
        validate_download_url(&url)?;
        let response = client
            .get(url.clone())
            .header(USER_AGENT, USER_AGENT_VALUE)
            .send()
            .await
            .map_err(|error| {
                anyhow::anyhow!("OpenSubtitles file request failed: {}", error.without_url())
            })?;
        if !is_redirect(response.status()) {
            if !response.status().is_success() {
                bail!(
                    "OpenSubtitles file server returned HTTP {}",
                    response.status()
                );
            }
            return Ok(response);
        }
        if redirect_count == MAX_REDIRECTS {
            bail!("OpenSubtitles file server exceeded the redirect limit");
        }
        let location = response
            .headers()
            .get(LOCATION)
            .and_then(|value| value.to_str().ok())
            .ok_or_else(|| {
                anyhow::anyhow!("OpenSubtitles file redirect did not include a valid location")
            })?;
        url = url
            .join(location)
            .context("OpenSubtitles file server returned an invalid redirect location")?;
    }
    unreachable!("the redirect loop always returns or errors")
}

fn http_client() -> Result<Client> {
    Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(REQUEST_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .context("failed to create OpenSubtitles HTTP client")
}

async fn read_limited(mut response: Response, limit: usize, description: &str) -> Result<Vec<u8>> {
    if response
        .content_length()
        .is_some_and(|length| length > limit as u64)
    {
        bail!("OpenSubtitles {description} exceeds the size limit");
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|error| {
        anyhow::anyhow!(
            "failed to read OpenSubtitles {description}: {}",
            error.without_url()
        )
    })? {
        if body.len().saturating_add(chunk.len()) > limit {
            bail!("OpenSubtitles {description} exceeds the size limit");
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

fn api_key_header() -> Result<HeaderValue> {
    let key = env::var(API_KEY_ENV)
        .map_err(|_| anyhow::anyhow!("{API_KEY_ENV} is required to use OpenSubtitles"))?;
    let key = key.trim();
    if key.is_empty() || key.chars().any(char::is_whitespace) {
        bail!("{API_KEY_ENV} must contain a non-empty API key without whitespace");
    }
    HeaderValue::try_from(key)
        .map_err(|_| anyhow::anyhow!("{API_KEY_ENV} is not a valid HTTP header value"))
}

fn normalize_movie_hash(movie_hash: &str) -> Result<String> {
    let movie_hash = movie_hash.trim();
    if movie_hash.len() != 16 || !movie_hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        bail!("OpenSubtitles movie hash must be exactly 16 hexadecimal characters");
    }
    Ok(movie_hash.to_ascii_lowercase())
}

fn normalize_query(query: &str) -> Result<String> {
    let query: String = query
        .chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect();
    let query = query.split_whitespace().collect::<Vec<_>>().join(" ");
    if query.is_empty() {
        bail!("OpenSubtitles text query must not be empty");
    }
    if query.chars().count() > MAX_QUERY_CHARS {
        bail!("OpenSubtitles text query exceeds {MAX_QUERY_CHARS} characters");
    }
    Ok(query)
}

fn normalize_languages(languages: &str) -> Result<String> {
    let mut languages: Vec<String> = languages
        .split(',')
        .map(normalize_language_code)
        .collect::<Result<_>>()?;
    languages.sort();
    languages.dedup();
    if languages.is_empty() {
        bail!("OpenSubtitles language filter must include at least one language");
    }
    Ok(languages.join(","))
}

fn normalize_language_code(language: &str) -> Result<String> {
    let language = language.trim().replace('_', "-").to_ascii_lowercase();
    if language.is_empty()
        || language.split('-').any(|part| {
            part.is_empty()
                || part.len() > 8
                || !part.bytes().all(|byte| byte.is_ascii_alphanumeric())
        })
    {
        bail!("OpenSubtitles language codes must contain only letters, numbers and hyphens");
    }
    Ok(language)
}

fn parse_candidates(payload: &Value) -> Vec<SubtitleCandidate> {
    let Some(entries) = payload.get("data").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut candidates = Vec::new();
    for entry in entries {
        let Some(attributes) = entry.get("attributes") else {
            continue;
        };
        let Some(language) = attributes
            .get("language")
            .and_then(Value::as_str)
            .and_then(|language| normalize_language_code(language).ok())
        else {
            continue;
        };
        let Some(files) = attributes.get("files").and_then(Value::as_array) else {
            continue;
        };
        let format = attributes
            .get("format")
            .and_then(Value::as_str)
            .map(|format| format.trim().to_ascii_lowercase())
            .unwrap_or_default();
        let supported_format = matches!(format.as_str(), "srt" | "ass");
        let release = attributes
            .get("release")
            .and_then(Value::as_str)
            .map(|text| normalize_display_text(text, MAX_CANDIDATE_TEXT_BYTES))
            .unwrap_or_default();
        let title = attributes
            .get("feature_details")
            .and_then(|feature| feature.get("title").or_else(|| feature.get("movie_name")))
            .and_then(Value::as_str)
            .map(|text| normalize_display_text(text, MAX_CANDIDATE_TEXT_BYTES))
            .unwrap_or_default();
        let exact_match = attributes
            .get("moviehash_match")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        for file in files {
            let Some(file_id) = file.get("file_id").and_then(parse_file_id) else {
                continue;
            };
            let file_name = file
                .get("file_name")
                .and_then(Value::as_str)
                .map(|text| normalize_display_text(text, MAX_CANDIDATE_TEXT_BYTES))
                .unwrap_or_default();
            let file_format = format_from_name(&file_name).unwrap_or_default();
            let filename_format_supported = matches!(file_format.as_str(), "srt" | "ass");
            if (!supported_format && !filename_format_supported)
                || (!file_format.is_empty() && !filename_format_supported)
            {
                continue;
            }
            if candidates
                .iter()
                .any(|candidate: &SubtitleCandidate| candidate.file_id == file_id)
            {
                continue;
            }
            let candidate_format = if filename_format_supported {
                file_format.as_str()
            } else {
                format.as_str()
            };
            let name =
                normalize_candidate_file_name(&file_name, &release, &title, candidate_format);
            let release = if release.is_empty() {
                file_name.clone()
            } else {
                release.clone()
            };
            candidates.push(SubtitleCandidate {
                file_id,
                name,
                language: language.clone(),
                release,
                exact_match,
            });
            if candidates.len() == MAX_CANDIDATES {
                return candidates;
            }
        }
    }
    candidates
}

fn parse_file_id(value: &Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| value.as_str().and_then(|value| value.parse::<u64>().ok()))
        .filter(|file_id| *file_id > 0 && *file_id <= i32::MAX as u64)
}

fn normalize_display_text(value: &str, max_bytes: usize) -> String {
    let mut normalized = String::new();
    let mut add_space = false;
    for character in value.chars() {
        if character.is_control() || character.is_whitespace() {
            add_space = !normalized.is_empty();
            continue;
        }
        if add_space {
            if normalized.len() + 1 > max_bytes {
                break;
            }
            normalized.push(' ');
            add_space = false;
        }
        if normalized.len() + character.len_utf8() > max_bytes {
            break;
        }
        normalized.push(character);
    }
    normalized
}

fn normalize_candidate_file_name(
    file_name: &str,
    release: &str,
    title: &str,
    format: &str,
) -> String {
    let fallback = if !release.is_empty() {
        release
    } else if !title.is_empty() {
        title
    } else {
        "subtitle"
    };
    let basename = if file_name.is_empty() {
        fallback
    } else {
        file_name
    }
    .rsplit(['/', '\\'])
    .find(|part| !part.is_empty())
    .unwrap_or("subtitle");
    let extension = if matches!(format, "srt" | "ass") {
        format
    } else {
        "srt"
    };
    let basename = normalize_display_text(basename, MAX_CANDIDATE_TEXT_BYTES - extension.len() - 1);
    let basename = if basename.is_empty() {
        "subtitle"
    } else {
        &basename
    };
    if format_from_name(basename).is_some_and(|format| matches!(format.as_str(), "srt" | "ass")) {
        basename.to_string()
    } else {
        format!("{basename}.{extension}")
    }
}

fn format_from_name(file_name: &str) -> Option<String> {
    file_name
        .rsplit_once('.')
        .map(|(_, extension)| extension.trim().to_ascii_lowercase())
}

fn find_year(query: &str) -> Option<u16> {
    query
        .split(|character: char| !character.is_ascii_digit())
        .find_map(|part| {
            if part.len() != 4 {
                return None;
            }
            part.parse::<u16>()
                .ok()
                .filter(|year| (1888..=2100).contains(year))
        })
}

fn find_episode(query: &str) -> Option<(u16, u16)> {
    let bytes = query.as_bytes();
    for (index, byte) in bytes.iter().enumerate() {
        if !matches!(byte.to_ascii_lowercase(), b's') {
            continue;
        }
        let mut cursor = index + 1;
        let season_start = cursor;
        while bytes.get(cursor).is_some_and(u8::is_ascii_digit) {
            cursor += 1;
        }
        if cursor == season_start
            || !bytes
                .get(cursor)
                .is_some_and(|byte| byte.eq_ignore_ascii_case(&b'e'))
        {
            continue;
        }
        let season = std::str::from_utf8(&bytes[season_start..cursor])
            .ok()?
            .parse::<u16>()
            .ok()?;
        cursor += 1;
        let episode_start = cursor;
        while bytes.get(cursor).is_some_and(u8::is_ascii_digit) {
            cursor += 1;
        }
        if cursor == episode_start {
            continue;
        }
        let episode = std::str::from_utf8(&bytes[episode_start..cursor])
            .ok()?
            .parse::<u16>()
            .ok()?;
        return Some((season, episode));
    }
    None
}

fn checked_download_url(link: &str) -> Result<Url> {
    let url = Url::parse(link).context("OpenSubtitles returned an invalid download URL")?;
    validate_download_url(&url)?;
    Ok(url)
}

fn validate_api_url(url: &Url) -> Result<()> {
    if url.scheme() != "https"
        || !url.port_or_known_default().is_some_and(|port| port == 443)
        || url.username() != ""
        || url.password().is_some()
        || url.host_str().is_none_or(|host| !API_HOSTS.contains(&host))
    {
        bail!("OpenSubtitles API redirect used a non-allowlisted URL");
    }
    Ok(())
}

fn validate_download_url(url: &Url) -> Result<()> {
    if url.scheme() != "https"
        || url
            .host_str()
            .is_none_or(|host| !DOWNLOAD_HOSTS.contains(&host))
        || !url.port_or_known_default().is_some_and(|port| port == 443)
        || url.username() != ""
        || url.password().is_some()
        || !url.path().starts_with("/download/")
        || url.fragment().is_some()
    {
        bail!("OpenSubtitles returned a non-allowlisted HTTPS download URL");
    }
    Ok(())
}

fn is_redirect(status: StatusCode) -> bool {
    matches!(
        status,
        StatusCode::MOVED_PERMANENTLY
            | StatusCode::FOUND
            | StatusCode::SEE_OTHER
            | StatusCode::TEMPORARY_REDIRECT
            | StatusCode::PERMANENT_REDIRECT
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_and_normalizes_supported_candidates_from_fixture() {
        let fixture = json!({
            "data": [
                {
                    "attributes": {
                        "language": "pt_BR",
                        "format": "ass",
                        "moviehash_match": true,
                        "release": "  Film   Release  ",
                        "feature_details": {"title": "Example Film"},
                        "files": [
                            {"file_id": 123, "file_name": "example.ass"},
                            {"file_id": "124", "file_name": "example.srt"},
                            {"file_id": 125, "file_name": "example.sub"}
                        ]
                    }
                },
                {
                    "attributes": {
                        "language": "en",
                        "format": "",
                        "release": "Unsupported extension",
                        "files": [{"file_id": 126, "file_name": "unrecognized"}]
                    }
                }
            ]
        });

        let candidates = parse_candidates(&fixture);
        assert_eq!(candidates.len(), 2);
        assert_eq!(candidates[0].file_id, 123);
        assert_eq!(candidates[0].name, "example.ass");
        assert_eq!(candidates[0].release, "Film Release");
        assert_eq!(candidates[0].language, "pt-br");
        assert!(candidates[0].exact_match);
        assert_eq!(candidates[1].file_id, 124);
        assert_eq!(candidates[1].name, "example.srt");
    }

    #[test]
    fn search_url_separates_hash_and_explicit_text_fallback() {
        let languages = normalize_languages("zh-Hans, en, zh_hans").unwrap();
        assert_eq!(languages, "en,zh-hans");

        let hash_url =
            build_search_url(SearchCriterion::MovieHash("0123456789abcdef"), &languages).unwrap();
        let hash_pairs: Vec<_> = hash_url.query_pairs().collect();
        assert!(
            hash_pairs
                .iter()
                .any(|(key, value)| key == "moviehash" && value == "0123456789abcdef")
        );
        assert!(
            hash_pairs
                .iter()
                .any(|(key, value)| key == "moviehash_match" && value == "only")
        );
        assert!(!hash_pairs.iter().any(|(key, _)| key == "query"));
        assert!(!hash_pairs.iter().any(|(key, _)| key == "limit"));

        let text_url =
            build_search_url(SearchCriterion::Query("The Office S02E03 2006"), &languages).unwrap();
        let text_pairs: Vec<_> = text_url.query_pairs().collect();
        assert!(
            text_pairs
                .iter()
                .any(|(key, value)| key == "query" && value == "the office s02e03 2006")
        );
        assert!(
            text_pairs
                .iter()
                .any(|(key, value)| key == "season_number" && value == "2")
        );
        assert!(
            text_pairs
                .iter()
                .any(|(key, value)| key == "episode_number" && value == "3")
        );
        assert!(
            text_pairs
                .iter()
                .any(|(key, value)| key == "year" && value == "2006")
        );
    }

    #[test]
    fn only_official_https_download_urls_are_allowed() {
        assert!(
            checked_download_url("https://dl.opensubtitles.com/download/token/subfile/movie.srt")
                .is_ok()
        );
        assert!(
            checked_download_url("https://www.opensubtitles.com/download/token/subfile/movie.srt")
                .is_ok()
        );
        assert!(
            checked_download_url("http://dl.opensubtitles.com/download/token/file.srt").is_err()
        );
        assert!(checked_download_url("https://example.com/download/token/file.srt").is_err());
        assert!(
            checked_download_url(
                "https://dl.opensubtitles.com.evil.example/download/token/file.srt"
            )
            .is_err()
        );
        assert!(
            checked_download_url("https://user@dl.opensubtitles.com/download/token/file.srt")
                .is_err()
        );
    }

    #[test]
    fn parses_common_episode_and_year_markers() {
        assert_eq!(find_episode("Example Show.S01E09.1080p"), Some((1, 9)));
        assert_eq!(find_episode("Example Show season 1 episode 9"), None);
        assert_eq!(find_year("Example Film (1999) 1080p"), Some(1999));
        assert_eq!(find_year("Season 02"), None);
    }
}
