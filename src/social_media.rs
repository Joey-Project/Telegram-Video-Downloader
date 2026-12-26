//! Download media from supported social URLs without exposing browser session data.

use crate::config::AppConfig;
use anyhow::{Context, Result, bail, ensure};
use base64::Engine as _;
use serde::Deserialize;
use std::error::Error as _;
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::time::Duration;
use tokio::io::AsyncReadExt;
use url::Url;

pub(crate) const MAX_FILES: usize = 64;
pub(crate) const MAX_STORY_FILES: usize = 100;
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const PREVIEW_RENDER_TIMEOUT: Duration = Duration::from_secs(120);
const SESSION_STATUS_TIMEOUT: Duration = Duration::from_secs(4);
const INSTAGRAM_SHARE_RESOLUTION_TIMEOUT: Duration = Duration::from_secs(12);
const INSTAGRAM_SHARE_REQUEST_TIMEOUT: Duration = Duration::from_secs(4);
const INSTAGRAM_SHARE_RETRY_DELAYS: [Duration; 2] =
    [Duration::from_millis(200), Duration::from_millis(400)];
const MAX_INSTAGRAM_SHARE_REDIRECTS: usize = 5;
const MAX_INSTAGRAM_SHARE_RETRIES: usize = INSTAGRAM_SHARE_RETRY_DELAYS.len();
const INSTAGRAM_MAX_ORDINARY_RETRIES: u8 = 2;
const INSTAGRAM_RETRY_WINDOW: Duration = Duration::from_secs(30);
const GALLERY_VERSION_OUTPUT_LIMIT: u64 = 64;
const DIAGNOSTIC_LIMIT: u64 = 128 * 1024;
const INSTAGRAM_SHARE_USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
const INSTAGRAM_SESSION_HELPER: &str = include_str!("../scripts/instagram_session.py");
const INSTAGRAM_POST_PREVIEW: &str = include_str!("../scripts/instagram_post_preview.py");
const INSTAGRAM_CAROUSEL_CAPTIONS: &str = include_str!("../scripts/instagram_carousel_captions.py");

const INSTAGRAM_HIGHLIGHT_PREFIX: &str = "https://www.instagram.com/stories/highlights/";
const INSTAGRAM_SHARE_UNAVAILABLE: &str =
    "Instagram could not resolve this share link. It may be stale, unavailable, or require login.";

const INSTAGRAM_PREVIEW_DIAGNOSTIC_CODES: &[&str] = &[
    "media_timeout",
    "media_spawn_error",
    "media_decode_error",
    "media_no_frame",
    "avatar_timeout",
    "avatar_spawn_error",
    "avatar_decode_error",
    "avatar_no_frame",
    "avatar_input_invalid",
    "render_failed",
];

#[derive(Default)]
pub(crate) struct InstagramPreviewOptions<'a> {
    pub(crate) avatar: Option<&'a Path>,
    pub(crate) story: bool,
    pub(crate) story_username: Option<&'a str>,
    pub(crate) metadata_dir: Option<&'a Path>,
}

pub(crate) struct InstagramPreviewRender {
    pub(crate) success: bool,
    pub(crate) diagnostics: Vec<&'static str>,
}

pub(crate) fn canonicalize_story_homepage(raw: &str) -> Option<String> {
    let url = Url::parse(raw).ok()?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some()
        || !matches!(
            url.host_str()?,
            "instagram.com" | "www.instagram.com" | "m.instagram.com"
        )
    {
        return None;
    }
    let path = url.path().strip_prefix('/')?;
    let owner = path.strip_suffix('/').unwrap_or(path);
    if !valid_instagram_homepage_owner(owner) {
        return None;
    }
    Some(format!("https://www.instagram.com/stories/{owner}/"))
}

pub(crate) fn canonicalize_story_username(raw: &str) -> Option<String> {
    if matches!(raw, "." | "..") || !valid_instagram_homepage_owner(raw) {
        return None;
    }
    Some(format!("https://www.instagram.com/stories/{raw}/"))
}

pub(crate) fn canonicalize_story_target(raw: &str) -> Option<String> {
    canonicalize_story_username(raw).or_else(|| canonicalize_story_homepage(raw))
}

fn canonical_story_collection_url(raw: &str) -> Option<&str> {
    if let Some(path) = raw.strip_prefix(INSTAGRAM_HIGHLIGHT_PREFIX) {
        let id = path.strip_suffix('/')?;
        return numeric_id(id).then_some(raw);
    }
    let owner = raw
        .strip_prefix("https://www.instagram.com/stories/")?
        .strip_suffix('/')?;
    valid_instagram_homepage_owner(owner).then_some(raw)
}

fn valid_instagram_homepage_owner(owner: &str) -> bool {
    valid_user(owner)
        && ![
            "about", "accounts", "api", "direct", "explore", "p", "reel", "s", "share", "stories",
            "tv",
        ]
        .contains(&owner)
}

pub(crate) fn max_files_for_url(url: &str) -> usize {
    if canonical_story_collection_url(url).is_some() {
        MAX_STORY_FILES
    } else {
        MAX_FILES
    }
}

pub(crate) fn canonicalize_url(raw: &str) -> Option<String> {
    let url = Url::parse(raw).ok()?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some()
    {
        return None;
    }
    let path = url.path().trim_matches('/').split('/').collect::<Vec<_>>();
    match url.host_str()? {
        "x.com" | "www.x.com" | "twitter.com" | "www.twitter.com" | "mobile.twitter.com" => {
            let [owner, "status", id, suffix @ ..] = path.as_slice() else {
                return None;
            };
            if !valid_user(owner)
                || !numeric_id(id)
                || !matches!(suffix, [] | ["video", "1"] | ["photo", "1"])
            {
                return None;
            }
            Some(format!("https://x.com/{owner}/status/{id}"))
        }
        "instagram.com" | "www.instagram.com" | "m.instagram.com" => {
            let base = "https://www.instagram.com";
            if let Some(share_path) = instagram_share_path(&path.join("/")) {
                return Some(format!("{base}/{share_path}/"));
            }
            match path.as_slice() {
                [kind @ ("p" | "reel" | "tv"), id] if media_code(id) => {
                    Some(format!("{base}/{kind}/{id}/"))
                }
                ["stories", owner, id] if valid_user(owner) && numeric_id(id) => {
                    Some(format!("{base}/stories/{owner}/{id}/"))
                }
                ["s", link] if media_code(link) && link.starts_with("aGlnaGxpZ2h0") => {
                    let mut ids = url.query_pairs().filter(|(key, _)| key == "story_media_id");
                    match ids.next() {
                        Some((_, id)) => (numeric_id(&id) && ids.next().is_none())
                            .then(|| format!("{base}/s/{link}?story_media_id={id}")),
                        None => decode_instagram_highlight_id(link)
                            .map(|id| format!("{INSTAGRAM_HIGHLIGHT_PREFIX}{id}/")),
                    }
                }
                [owner] | [owner, "avatar"] if valid_instagram_homepage_owner(owner) => {
                    Some(format!("{base}/{owner}/avatar/"))
                }
                _ => None,
            }
        }
        _ => None,
    }
}

pub(crate) fn is_instagram_share_url(url: &str) -> bool {
    url.strip_prefix("https://www.instagram.com/")
        .and_then(|path| path.strip_suffix('/'))
        .is_some_and(|path| instagram_share_path(path).is_some())
}

pub(crate) async fn resolve_instagram_share_url(raw: &str) -> Result<String> {
    let deadline = tokio::time::Instant::now() + INSTAGRAM_SHARE_RESOLUTION_TIMEOUT;
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .timeout(INSTAGRAM_SHARE_RESOLUTION_TIMEOUT)
        .user_agent(INSTAGRAM_SHARE_USER_AGENT)
        .build()
        .map_err(|_| instagram_share_resolution_error("request", "request client setup failed"))?;

    let client = &client;
    resolve_instagram_share_url_with(raw, deadline, |current, timeout| async move {
        let response = client
            .get(current)
            .timeout(timeout)
            .header(reqwest::header::ACCEPT, "text/html,application/xhtml+xml")
            .header(
                reqwest::header::HeaderName::from_static("sec-fetch-dest"),
                "empty",
            )
            .header(
                reqwest::header::HeaderName::from_static("sec-fetch-mode"),
                "navigate",
            )
            .header(
                reqwest::header::HeaderName::from_static("sec-fetch-site"),
                "same-origin",
            )
            .send()
            .await
            .map_err(instagram_share_request_error)?;
        let headers = response.headers();
        let location = single_instagram_share_header(headers, reqwest::header::LOCATION)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let retry_after = instagram_share_retry_after(single_instagram_share_header(
            headers,
            reqwest::header::RETRY_AFTER,
        ));
        Ok(InstagramShareHttpResponse {
            status: response.status(),
            location,
            retry_after,
        })
    })
    .await
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InstagramShareRequestError {
    Connection,
    ConnectionUnverified,
    Timeout,
    Other,
}

struct InstagramShareAttemptFailure {
    phase: &'static str,
    reason: String,
    retry_delay: Option<Duration>,
}

fn instagram_share_request_error(error: reqwest::Error) -> InstagramShareRequestError {
    if error.is_timeout() {
        return InstagramShareRequestError::Timeout;
    }
    let mut source = error.source();
    while let Some(cause) = source {
        if let Some(io_error) = cause.downcast_ref::<std::io::Error>()
            && matches!(
                io_error.kind(),
                std::io::ErrorKind::ConnectionRefused
                    | std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::ConnectionAborted
                    | std::io::ErrorKind::NotConnected
                    | std::io::ErrorKind::BrokenPipe
                    | std::io::ErrorKind::WouldBlock
                    | std::io::ErrorKind::Interrupted
            )
        {
            return InstagramShareRequestError::Connection;
        }
        source = cause.source();
    }
    if error.is_connect() {
        InstagramShareRequestError::ConnectionUnverified
    } else {
        InstagramShareRequestError::Other
    }
}

#[derive(Debug, PartialEq, Eq)]
struct InstagramShareHttpResponse {
    status: reqwest::StatusCode,
    location: Option<String>,
    retry_after: Option<Duration>,
}

fn single_instagram_share_header(
    headers: &reqwest::header::HeaderMap,
    name: reqwest::header::HeaderName,
) -> Option<&reqwest::header::HeaderValue> {
    let mut values = headers.get_all(name).iter();
    let value = values.next()?;
    values.next().is_none().then_some(value)
}

fn instagram_share_retry_after(value: Option<&reqwest::header::HeaderValue>) -> Option<Duration> {
    value
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok())
        .map(Duration::from_secs)
}

async fn resolve_instagram_share_url_with<F, Fut>(
    raw: &str,
    deadline: tokio::time::Instant,
    mut request: F,
) -> Result<String>
where
    F: FnMut(Url, Duration) -> Fut,
    Fut: std::future::Future<
            Output = std::result::Result<InstagramShareHttpResponse, InstagramShareRequestError>,
        >,
{
    let Some(mut current) = canonical_instagram_share_url(raw) else {
        return Err(instagram_share_resolution_error(
            "validation",
            "invalid share URL",
        ));
    };
    let mut retries_used = 0;
    let mut redirects_followed = 0;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(instagram_share_resolution_error(
                "deadline",
                "resolution deadline exceeded",
            ));
        }
        let request_timeout = remaining.min(INSTAGRAM_SHARE_REQUEST_TIMEOUT);
        let request_result =
            tokio::time::timeout(request_timeout, request(current.clone(), request_timeout))
                .await
                .unwrap_or(Err(InstagramShareRequestError::Timeout));
        let attempt_result = match request_result {
            Err(failure) => Err(instagram_share_request_failure(failure, retries_used)),
            Ok(response) if is_instagram_redirect(response.status) => Ok(response),
            Ok(response) => Err(instagram_share_response_failure(&response, retries_used)),
        };
        let response = match attempt_result {
            Ok(response) => response,
            Err(failure) => {
                let Some(delay) = failure.retry_delay else {
                    return Err(instagram_share_resolution_error(
                        failure.phase,
                        &failure.reason,
                    ));
                };
                if let Some(stop_reason) =
                    schedule_instagram_share_retry(delay, &mut retries_used, deadline).await
                {
                    return Err(instagram_share_resolution_error(
                        failure.phase,
                        &format!("{} ({stop_reason})", failure.reason),
                    ));
                }
                tracing::info!(
                    phase = failure.phase,
                    reason = failure.reason.as_str(),
                    retry = retries_used,
                    "Retrying Instagram share resolution"
                );
                continue;
            }
        };

        let Some(location) = response.location else {
            return Err(instagram_share_resolution_error(
                "redirect",
                "redirect has a missing or invalid Location value",
            ));
        };
        match instagram_share_redirect_target(&current, &location) {
            Some(InstagramShareRedirect::Share(next))
                if redirects_followed < MAX_INSTAGRAM_SHARE_REDIRECTS =>
            {
                redirects_followed += 1;
                current = next;
            }
            Some(InstagramShareRedirect::Share(_)) => {
                return Err(instagram_share_resolution_error(
                    "redirect",
                    "redirect limit reached",
                ));
            }
            Some(InstagramShareRedirect::Content(canonical)) => return Ok(canonical),
            None => {
                return Err(instagram_share_resolution_error(
                    "redirect",
                    "redirect target is not allowed",
                ));
            }
        }
    }
}

fn instagram_share_request_failure(
    failure: InstagramShareRequestError,
    retries_used: usize,
) -> InstagramShareAttemptFailure {
    let (reason, retry_delay) = match failure {
        InstagramShareRequestError::Connection => (
            "connection failed".to_owned(),
            Some(instagram_share_retry_backoff(retries_used)),
        ),
        InstagramShareRequestError::ConnectionUnverified => (
            "connection failed (cause could not be verified)".to_owned(),
            None,
        ),
        InstagramShareRequestError::Timeout => (
            "request timed out".to_owned(),
            Some(instagram_share_retry_backoff(retries_used)),
        ),
        InstagramShareRequestError::Other => ("request failed".to_owned(), None),
    };
    InstagramShareAttemptFailure {
        phase: "request",
        reason,
        retry_delay,
    }
}

fn instagram_share_response_failure(
    response: &InstagramShareHttpResponse,
    retries_used: usize,
) -> InstagramShareAttemptFailure {
    let status = response.status.as_u16();
    let (reason, retry_delay) = if is_instagram_share_retryable_status(response.status) {
        (
            format!("HTTP {status}"),
            Some(instagram_share_retry_backoff(retries_used)),
        )
    } else if response.status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        match response.retry_after {
            Some(delay) => ("HTTP 429 with Retry-After".to_owned(), Some(delay)),
            None => ("HTTP 429 has no valid Retry-After".to_owned(), None),
        }
    } else {
        (format!("HTTP {status}"), None)
    };
    InstagramShareAttemptFailure {
        phase: "response",
        reason,
        retry_delay,
    }
}

fn instagram_share_retry_backoff(retries_used: usize) -> Duration {
    INSTAGRAM_SHARE_RETRY_DELAYS[retries_used.min(MAX_INSTAGRAM_SHARE_RETRIES - 1)]
}

async fn schedule_instagram_share_retry(
    delay: Duration,
    retries_used: &mut usize,
    deadline: tokio::time::Instant,
) -> Option<&'static str> {
    if *retries_used >= MAX_INSTAGRAM_SHARE_RETRIES {
        return Some("retry limit reached");
    }
    if delay >= deadline.saturating_duration_since(tokio::time::Instant::now()) {
        return Some("retry window exceeds deadline");
    }
    *retries_used += 1;
    tokio::time::sleep(delay).await;
    if tokio::time::Instant::now() >= deadline {
        Some("retry window exceeds deadline")
    } else {
        None
    }
}

fn is_instagram_share_retryable_status(status: reqwest::StatusCode) -> bool {
    matches!(
        status,
        reqwest::StatusCode::INTERNAL_SERVER_ERROR
            | reqwest::StatusCode::BAD_GATEWAY
            | reqwest::StatusCode::SERVICE_UNAVAILABLE
            | reqwest::StatusCode::GATEWAY_TIMEOUT
    )
}

fn instagram_share_resolution_error(phase: &str, reason: &str) -> anyhow::Error {
    tracing::warn!(
        phase = phase,
        reason = reason,
        "Instagram share resolution failed"
    );
    anyhow::anyhow!("[Share resolution: {reason}] {INSTAGRAM_SHARE_UNAVAILABLE}")
}

#[derive(Debug, PartialEq, Eq)]
enum InstagramShareRedirect {
    Share(Url),
    Content(String),
}

fn canonical_instagram_share_url(raw: &str) -> Option<Url> {
    let url = Url::parse(raw).ok()?;
    if !trusted_instagram_https_url(&url) {
        return None;
    }
    let share_path = instagram_share_path(url.path().trim_matches('/'))?;
    Url::parse(&format!("https://www.instagram.com/{share_path}/")).ok()
}

fn instagram_share_path(path: &str) -> Option<String> {
    let segments = path.split('/').collect::<Vec<_>>();
    match segments.as_slice() {
        ["share", code] if media_code(code) && !is_instagram_share_kind(code) => {
            Some(format!("share/{code}"))
        }
        ["share", kind @ ("p" | "reel" | "reels" | "tv"), code] if media_code(code) => {
            Some(format!("share/{kind}/{code}"))
        }
        _ => None,
    }
}

fn is_instagram_share_kind(value: &str) -> bool {
    matches!(value, "p" | "reel" | "reels" | "tv")
}

fn trusted_instagram_https_url(url: &Url) -> bool {
    url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && url.port().is_none()
        && matches!(
            url.host_str(),
            Some("instagram.com" | "www.instagram.com" | "m.instagram.com")
        )
}

fn is_instagram_redirect(status: reqwest::StatusCode) -> bool {
    matches!(
        status,
        reqwest::StatusCode::MOVED_PERMANENTLY
            | reqwest::StatusCode::FOUND
            | reqwest::StatusCode::SEE_OTHER
            | reqwest::StatusCode::TEMPORARY_REDIRECT
            | reqwest::StatusCode::PERMANENT_REDIRECT
    )
}

fn instagram_share_redirect_target(
    current: &Url,
    location: &str,
) -> Option<InstagramShareRedirect> {
    if !trusted_instagram_https_url(current)
        || instagram_share_path(current.path().trim_matches('/')).is_none()
    {
        return None;
    }
    let mut target = current.join(location).ok()?;
    if !trusted_instagram_https_url(&target) {
        return None;
    }
    if let Some(content) = canonical_instagram_content_url(&target) {
        return Some(InstagramShareRedirect::Content(content));
    }
    instagram_share_path(target.path().trim_matches('/'))?;
    target.set_fragment(None);
    Some(InstagramShareRedirect::Share(target))
}

fn canonical_instagram_content_url(url: &Url) -> Option<String> {
    let segments = url.path().trim_matches('/').split('/').collect::<Vec<_>>();
    let (kind, code) = match segments.as_slice() {
        [kind @ ("p" | "reel" | "reels" | "tv"), code] => (*kind, *code),
        [owner, kind @ ("p" | "reel" | "reels" | "tv"), code]
            if valid_instagram_homepage_owner(owner) =>
        {
            (*kind, *code)
        }
        _ => return None,
    };
    if !media_code(code) {
        return None;
    }
    let kind = if kind == "reels" { "reel" } else { kind };
    Some(format!("https://www.instagram.com/{kind}/{code}/"))
}

fn numeric_id(value: &str) -> bool {
    !value.is_empty() && value.len() <= 24 && value.bytes().all(|byte| byte.is_ascii_digit())
}

fn media_code(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 90
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

fn decode_instagram_highlight_id(token: &str) -> Option<String> {
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;

    let decoded = URL_SAFE_NO_PAD.decode(token).ok()?;
    if URL_SAFE_NO_PAD.encode(&decoded) != token {
        return None;
    }
    let decoded = std::str::from_utf8(&decoded).ok()?;
    let id = decoded.strip_prefix("highlight:")?;
    numeric_id(id).then(|| id.to_owned())
}

pub(crate) fn is_instagram_post(url: &str) -> bool {
    let Some(shortcode) = url
        .strip_prefix("https://www.instagram.com/p/")
        .and_then(|path| path.strip_suffix('/'))
    else {
        return false;
    };
    media_code(shortcode)
}

pub(crate) fn instagram_video_post_shortcode(url: &str) -> Option<&str> {
    let shortcode = url
        .strip_prefix("https://www.instagram.com/reel/")
        .or_else(|| url.strip_prefix("https://www.instagram.com/tv/"))?
        .strip_suffix('/')?;
    media_code(shortcode).then_some(shortcode)
}

pub(crate) fn is_instagram_story(url: &str) -> bool {
    if canonical_story_collection_url(url).is_some() {
        return true;
    }
    if let Some(story) = url
        .strip_prefix("https://www.instagram.com/stories/")
        .and_then(|path| path.strip_suffix('/'))
    {
        let mut parts = story.split('/');
        return parts.next().is_some_and(valid_user)
            && parts.next().is_some_and(numeric_id)
            && parts.next().is_none();
    }
    let Some((highlight, story_id)) = url
        .strip_prefix("https://www.instagram.com/s/")
        .and_then(|path| path.split_once("?story_media_id="))
    else {
        return false;
    };
    highlight.starts_with("aGlnaGxpZ2h0") && media_code(highlight) && numeric_id(story_id)
}

fn is_instagram_metadata_url(url: &str) -> bool {
    is_instagram_post(url)
        || instagram_video_post_shortcode(url).is_some()
        || is_instagram_story(url)
}

fn valid_user(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 30
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_'))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InstagramProfiles {
    primary: BrowserProfile,
    fallback: Option<BrowserProfile>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BrowserProfile {
    cookies_from_browser: String,
}

impl BrowserProfile {
    fn chrome_path(&self) -> Result<&Path> {
        let raw = self
            .cookies_from_browser
            .strip_prefix("chrome:")
            .context("Instagram profile must use Chrome")?;
        let profile = Path::new(raw);
        ensure!(
            valid_chrome_profile_path(profile),
            "Instagram browser profile path is invalid"
        );
        Ok(profile)
    }
}

fn valid_chrome_profile_path(profile: &Path) -> bool {
    profile.is_absolute()
        && profile
            .to_str()
            .is_some_and(|raw| !raw.chars().any(char::is_control) && !raw.contains("::"))
        && !profile
            .components()
            .any(|part| matches!(part, std::path::Component::ParentDir))
}

fn selected_chrome_profile(path: &Path) -> PathBuf {
    if let Ok(canonical) = std::fs::canonicalize(path) {
        return canonical;
    }
    // A removed profile can still have a backup under its original canonical path.
    path.ancestors()
        .skip(1)
        .find_map(|ancestor| {
            let canonical = std::fs::canonicalize(ancestor).ok()?;
            Some(canonical.join(path.strip_prefix(ancestor).ok()?))
        })
        .unwrap_or_else(|| path.to_path_buf())
}

fn instagram_profiles() -> Result<InstagramProfiles> {
    let home =
        std::env::var_os("HOME").context("Instagram local browser profiles are unavailable")?;
    let directory = PathBuf::from(home).join(".config/telegram-video-downloader");
    let owner = unsafe { libc::geteuid() };
    let parent = std::fs::symlink_metadata(&directory)
        .context("Instagram profiles directory is unavailable")?;
    ensure!(
        parent.is_dir() && parent.uid() == owner && parent.mode() & 0o7777 == 0o700,
        "Instagram profiles directory must be private"
    );
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(directory.join("instagram-profiles.json"))
        .context("Instagram profiles are unavailable")?;
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file()
            && metadata.uid() == owner
            && metadata.nlink() == 1
            && metadata.mode() & 0o7777 == 0o600,
        "Instagram profiles must be an owner-private regular file"
    );
    let mut bytes = Vec::new();
    file.take(4097).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= 4096,
        "Instagram profiles file exceeds its size limit"
    );
    serde_json::from_slice(&bytes)
        .map_err(|_| anyhow::anyhow!("Instagram profiles file is invalid"))
}

pub(crate) async fn download(
    config: &AppConfig,
    raw: &str,
    staging: &Path,
) -> Result<Vec<PathBuf>> {
    let (url, story_collection) = if let Some(story_url) = canonical_story_collection_url(raw) {
        (story_url.to_owned(), true)
    } else {
        let url = canonicalize_url(raw).context("Unsupported Instagram or X link")?;
        let story_collection = canonical_story_collection_url(&url).is_some();
        (url, story_collection)
    };
    ensure!(
        std::fs::read_dir(staging)?.next().is_none(),
        "Original media download needs empty staging"
    );

    if url.starts_with("https://x.com/") {
        let mut command = tokio::process::Command::new(&config.tools.yt_dlp);
        command.args([
            "--ignore-config",
            "--no-plugin-dirs",
            "--no-playlist",
            "--no-progress",
            "--retries",
            "0",
            "--extractor-retries",
            "0",
            "--fragment-retries",
            "0",
            "--socket-timeout",
            "30",
            "--paths",
            ".",
            "--output",
            "%(id)s.%(ext)s",
        ]);
        if config.tools.ffmpeg != Path::new("ffmpeg") {
            command.arg("--ffmpeg-location").arg(&config.tools.ffmpeg);
        }
        command.arg("--").arg(&url);
        let outcome = run_worker(command, staging).await?;
        if !outcome.status.success() {
            bail!(
                "{} — Could not download this X video",
                worker_failure_detail("yt-dlp", &outcome, None)
            );
        }
        return media_files(staging, false, false);
    }

    let profiles = tokio::task::spawn_blocking(instagram_profiles).await??;
    download_instagram(config, &url, staging, &profiles, story_collection).await
}

async fn download_instagram(
    config: &AppConfig,
    url: &str,
    staging: &Path,
    profiles: &InstagramProfiles,
    story_collection: bool,
) -> Result<Vec<PathBuf>> {
    let mut retry_budget = InstagramRetryBudget::default();
    let primary = run_instagram_with_recovery(
        config,
        url,
        staging,
        &profiles.primary,
        story_collection,
        InstagramProfileRole::Primary,
        &mut retry_budget,
    )
    .await?;
    let staging_is_empty = std::fs::read_dir(staging)?.next().is_none();
    if primary.status.success() && !staging_is_empty {
        return media_files(staging, story_collection, is_instagram_metadata_url(url));
    }
    if primary.diagnostics.failure == InstagramFailure::Account
        && let Some(fallback) = &profiles.fallback
        && staging_is_empty
    {
        let fallback_outcome = run_instagram_with_recovery(
            config,
            url,
            staging,
            fallback,
            story_collection,
            InstagramProfileRole::Fallback,
            &mut retry_budget,
        )
        .await?;
        let staging_is_empty = std::fs::read_dir(staging)?.next().is_none();
        if fallback_outcome.status.success() && !staging_is_empty {
            return media_files(staging, story_collection, is_instagram_metadata_url(url));
        }
        let primary_logout = primary.auth_summary.filter(|summary| {
            !matches!(summary.diagnosis, InstagramAuthDiagnosis::CheckUnavailable)
        });
        bail!(
            "{}",
            instagram_failure_message(
                fallback_outcome.diagnostics.failure,
                story_collection.then_some(url),
                &fallback_outcome,
                staging_is_empty,
                InstagramProfileRole::Fallback,
                primary_logout
                    .or(fallback_outcome.auth_summary)
                    .or(primary.auth_summary),
                primary_logout.is_some(),
            )
        );
    }
    bail!(
        "{}",
        instagram_failure_message(
            primary.diagnostics.failure,
            story_collection.then_some(url),
            &primary,
            staging_is_empty,
            InstagramProfileRole::Primary,
            primary.auth_summary,
            false,
        )
    );
}

async fn run_instagram_with_recovery(
    config: &AppConfig,
    url: &str,
    staging: &Path,
    profile: &BrowserProfile,
    story_collection: bool,
    role: InstagramProfileRole,
    retry_budget: &mut InstagramRetryBudget,
) -> Result<WorkerOutcome> {
    let configured_path = profile.chrome_path()?;
    // Use the same selected path for both the download and any later recovery.
    let selected_path = selected_chrome_profile(configured_path);
    ensure!(
        valid_chrome_profile_path(&selected_path),
        "Resolved Instagram browser profile path is invalid"
    );
    // Keep the private extractor directory alive for both the normal download
    // and its optional authenticated backup restore.
    let carousel_extractors = if is_instagram_post(url) {
        match create_instagram_carousel_extractors(staging) {
            Ok(extractors) => Some(extractors),
            Err(_) => {
                tracing::warn!(
                    "Instagram carousel caption extractor setup failed; using the built-in extractor"
                );
                None
            }
        }
    } else {
        None
    };
    let direct_extractors = match &carousel_extractors {
        Some(extractors)
            if gallery_dl_supports_carousel_extractors(&config.tools.gallery_dl, staging).await =>
        {
            Some(extractors.path.as_path())
        }
        _ => None,
    };
    let mut outcome = loop {
        let outcome = run_instagram(
            config,
            url,
            staging,
            &selected_path,
            story_collection,
            direct_extractors,
        )
        .await?;
        if outcome.status.success()
            || std::fs::read_dir(staging)?.next().is_some()
            || outcome.diagnostics.failure != InstagramFailure::Download
            || outcome.diagnostics.retry_reason.is_none()
        {
            break outcome;
        }
        let Some((retry_number, delay)) = retry_budget.next_retry() else {
            break outcome;
        };
        tokio::time::sleep(delay).await;
        if std::fs::read_dir(staging)?.next().is_some() || !retry_budget.start_retry() {
            break outcome;
        }
        let Some(retry_reason) = outcome.diagnostics.retry_reason else {
            break outcome;
        };
        tracing::warn!(
            profile = role.label(),
            stage = outcome.diagnostics.stage.label(),
            status = worker_status_label(&outcome.status),
            reason = retry_reason.label(),
            retry = retry_number,
            retry_limit = INSTAGRAM_MAX_ORDINARY_RETRIES,
            "Retrying transient Instagram gallery-dl failure"
        );
    };
    let staging_is_empty = std::fs::read_dir(staging)?.next().is_none();
    let provider_login_rejected = outcome.diagnostics.provider_login_rejected;

    if outcome.status.success() && (!staging_is_empty || !provider_login_rejected) {
        return Ok(outcome);
    }
    if outcome.diagnostics.failure == InstagramFailure::Rate {
        return Ok(outcome);
    }

    let session_status = match config.tools.instagram_session_python.as_deref() {
        Some(python) => Some(instagram_session_status(python, role, staging, &selected_path).await),
        None => None,
    };
    outcome.auth_summary = if session_status == Some(InstagramSessionStatus::MissingOrExpired) {
        Some(InstagramAuthSummary::local_logout())
    } else if provider_login_rejected {
        Some(InstagramAuthSummary::provider_rejected())
    } else if session_status == Some(InstagramSessionStatus::Unavailable) {
        Some(InstagramAuthSummary::check_unavailable())
    } else {
        None
    };

    let known_logout =
        provider_login_rejected || session_status == Some(InstagramSessionStatus::MissingOrExpired);
    if known_logout {
        // A local logout or tagged Instagram login rejection is account-specific.
        // This also preserves fallback behavior for a generic extractor KeyError
        // when the independent status check confirms that local cookies expired.
        outcome.diagnostics.failure = InstagramFailure::Account;
    }

    let recovery_is_safe = staging_is_empty
        && !retry_budget.recovery_attempted
        && known_logout
        && outcome.diagnostics.failure != InstagramFailure::Rate;
    let Some(python) = config.tools.instagram_session_python.as_deref() else {
        return Ok(outcome);
    };
    if !recovery_is_safe {
        return Ok(outcome);
    }

    retry_budget.recovery_attempted = true;
    let (range, filename) = instagram_download_limits(story_collection);
    let mut command = tokio::process::Command::new(python);
    command.args([
        "-I",
        "-c",
        INSTAGRAM_SESSION_HELPER,
        "restore",
        role.argument(),
    ]);
    command.arg(url).arg("--directory").arg(staging);
    command.args(["--range", &range, "--filename", filename]);
    if is_instagram_metadata_url(url) {
        command.arg("--write-metadata");
    }
    command.arg("--profile-path").arg(&selected_path);
    if let Some(extractors) = &carousel_extractors {
        command.arg("--extractors").arg(&extractors.path);
    }

    // The bot owns this directory so cancellation also removes the cookie copy.
    let restored = match tempfile::tempdir() {
        Ok(scratch) => {
            command.env("TMPDIR", scratch.path());
            run_worker_with_diagnostics(command, staging, WorkerDiagnosticKind::Instagram)
                .await
                .context("gallery-dl session recovery worker failed")
        }
        Err(error) => Err(error.into()),
    };
    match restored {
        Ok(mut recovered) => {
            recovered.auth_summary = outcome.auth_summary.map(|mut summary| {
                summary.recovery_issue = recovered.diagnostics.recovery_issue;
                summary
            });
            if outcome.diagnostics.failure == InstagramFailure::Account
                && recovered.diagnostics.failure != InstagramFailure::Rate
            {
                recovered.diagnostics.failure = InstagramFailure::Account;
            }
            if recovered.status.success() {
                tracing::info!(
                    profile = role.label(),
                    "Instagram session backup recovery attempt completed"
                );
            } else {
                tracing::warn!(
                    profile = role.label(),
                    "Instagram session backup recovery failed"
                );
            }
            Ok(recovered)
        }
        Err(_) => {
            tracing::warn!(
                profile = role.label(),
                "Instagram session backup recovery could not run"
            );
            outcome.diagnostics.recovery_issue = Some(InstagramRecoveryIssue::Unavailable);
            if let Some(summary) = &mut outcome.auth_summary {
                summary.recovery_issue = outcome.diagnostics.recovery_issue;
            }
            Ok(outcome)
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InstagramSessionStatus {
    Readable,
    MissingOrExpired,
    Unavailable,
}

async fn instagram_session_status(
    python: &Path,
    role: InstagramProfileRole,
    staging: &Path,
    profile: &Path,
) -> InstagramSessionStatus {
    let Ok(scratch) = tempfile::tempdir() else {
        return InstagramSessionStatus::Unavailable;
    };
    let mut command = tokio::process::Command::new(python);
    command
        .args([
            "-I",
            "-c",
            INSTAGRAM_SESSION_HELPER,
            "status",
            role.argument(),
        ])
        .arg("--profile-path")
        .arg(profile)
        .env("TMPDIR", scratch.path())
        .current_dir(staging)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .kill_on_drop(true);
    let Ok(mut child) = command.spawn() else {
        return InstagramSessionStatus::Unavailable;
    };
    let mut group = ProcessGroup(child.id().and_then(|id| i32::try_from(id).ok()));
    let Ok(Ok(status)) = tokio::time::timeout(SESSION_STATUS_TIMEOUT, child.wait()).await else {
        return InstagramSessionStatus::Unavailable;
    };
    group.0 = None;
    // Exit 0 means a readable, unexpired local cookie exists; it does not prove
    // that Instagram will accept the session.
    match status.code() {
        Some(0) => InstagramSessionStatus::Readable,
        Some(20) => InstagramSessionStatus::MissingOrExpired,
        Some(21) => InstagramSessionStatus::Unavailable,
        _ => InstagramSessionStatus::Unavailable,
    }
}

async fn run_instagram(
    config: &AppConfig,
    url: &str,
    staging: &Path,
    profile: &Path,
    story_collection: bool,
    extractors: Option<&Path>,
) -> Result<WorkerOutcome> {
    let mut command = tokio::process::Command::new(&config.tools.gallery_dl);
    let (range, filename) = instagram_download_limits(story_collection);
    command.args([
        "--config-ignore",
        "--no-input",
        "--retries",
        "0",
        "--range",
        &range,
    ]);
    command.arg("--directory").arg(staging);
    command.args(["--filename", filename]);
    if is_instagram_metadata_url(url) {
        command.arg("--write-metadata");
    }
    if let Some(extractors) = extractors {
        command.arg("--extractors").arg(extractors);
    }
    command.arg("--cookies-from-browser");
    command.arg(format!("chrome/instagram.com:{}", profile.display()));
    command.arg("--").arg(url);
    run_worker_with_diagnostics(command, staging, WorkerDiagnosticKind::Instagram)
        .await
        .context("gallery-dl worker failed")
}

async fn gallery_dl_supports_carousel_extractors(executable: &Path, staging: &Path) -> bool {
    let mut command = tokio::process::Command::new(executable);
    command
        .arg("--version")
        .current_dir(staging)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .kill_on_drop(true);
    let Ok(mut child) = command.spawn() else {
        return false;
    };
    let mut group = ProcessGroup(child.id().and_then(|id| i32::try_from(id).ok()));
    let Some(stdout) = child.stdout.take() else {
        return false;
    };

    let mut version_output = Vec::new();
    let mut limited_stdout = stdout.take(GALLERY_VERSION_OUTPUT_LIMIT + 1);
    let result = tokio::time::timeout(SESSION_STATUS_TIMEOUT, async {
        limited_stdout.read_to_end(&mut version_output).await?;
        if version_output.len() as u64 > GALLERY_VERSION_OUTPUT_LIMIT {
            return Ok::<_, std::io::Error>(None);
        }
        child.wait().await.map(Some)
    })
    .await;
    let Ok(Ok(Some(status))) = result else {
        return false;
    };
    group.0 = None;

    status.success() && version_output == b"1.32.21\n"
}

struct InstagramCarouselExtractors {
    _directory: tempfile::TempDir,
    path: PathBuf,
}

fn create_instagram_carousel_extractors(staging: &Path) -> Result<InstagramCarouselExtractors> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().canonicalize()?;
    let staging = staging.canonicalize()?;
    ensure!(
        !path.starts_with(staging),
        "Instagram extractor directory overlaps media staging"
    );

    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))?;
    let directory_metadata = std::fs::symlink_metadata(&path)?;
    ensure!(
        directory_metadata.is_dir() && directory_metadata.mode() & 0o7777 == 0o700,
        "Instagram extractor directory is not private"
    );

    let script_path = path.join("instagram_carousel_captions.py");
    let mut script = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&script_path)?;
    script.write_all(INSTAGRAM_CAROUSEL_CAPTIONS.as_bytes())?;
    script.sync_all()?;

    let script_metadata = std::fs::symlink_metadata(&script_path)?;
    ensure!(
        script_metadata.is_file()
            && script_metadata.uid() == directory_metadata.uid()
            && script_metadata.nlink() == 1
            && script_metadata.mode() & 0o7777 == 0o600,
        "Instagram carousel caption extractor is not private"
    );

    Ok(InstagramCarouselExtractors {
        _directory: directory,
        path,
    })
}

pub(crate) async fn render_instagram_preview(
    config: &AppConfig,
    staging: &Path,
    output_dir: &Path,
    files: &[PathBuf],
    options: InstagramPreviewOptions<'_>,
) -> InstagramPreviewRender {
    if files.is_empty() {
        return failed_instagram_preview(Vec::new());
    }
    let project = config.resolve_project_path(Path::new("."));
    let chrome = config.resolve_project_path(&config.tools.chrome);
    let configured_ffmpeg = &config.tools.ffmpeg;
    let ffmpeg = if configured_ffmpeg.components().count() > 1 {
        config.resolve_project_path(configured_ffmpeg)
    } else {
        configured_ffmpeg.clone()
    };
    let mut command = tokio::process::Command::new(&config.tools.uv);
    command
        .args([
            "run",
            "--offline",
            "--no-sync",
            "--no-python-downloads",
            "--project",
        ])
        .arg(project)
        .args(["python", "-I", "-c", INSTAGRAM_POST_PREVIEW, "--chrome"])
        .arg(chrome)
        .arg("--ffmpeg")
        .arg(ffmpeg)
        .arg("--input-dir")
        .arg(staging)
        .arg("--output-dir")
        .arg(output_dir);
    if let Some(metadata_dir) = options.metadata_dir {
        command.arg("--metadata-dir").arg(metadata_dir);
    }
    if let Some(avatar) = options.avatar {
        command.arg("--avatar").arg(avatar);
    }
    if options.story {
        command.arg("--story");
        if let Some(username) = options.story_username {
            command.arg("--username").arg(username);
        }
    }
    command.arg("--files");
    for file in files {
        if file.parent() != Some(staging) {
            return failed_instagram_preview(Vec::new());
        }
        let Some(name) = file.file_name().and_then(|name| name.to_str()) else {
            return failed_instagram_preview(Vec::new());
        };
        if name.is_empty() || name.starts_with('.') || name.chars().any(char::is_control) {
            return failed_instagram_preview(Vec::new());
        }
        command.arg(name);
    }
    let timeout = if options.story {
        // A Story collection renders one card per item in the same browser.
        PREVIEW_RENDER_TIMEOUT + Duration::from_secs(15 * files.len() as u64)
    } else {
        PREVIEW_RENDER_TIMEOUT
    };
    let result = tokio::time::timeout(timeout, run_worker(command, staging)).await;
    match result {
        Ok(Ok(outcome)) => {
            let diagnostics = outcome.preview_diagnostics;
            if outcome.status.success() && !diagnostics.contains(&"render_failed") {
                InstagramPreviewRender {
                    success: true,
                    diagnostics,
                }
            } else {
                failed_instagram_preview(diagnostics)
            }
        }
        Ok(Err(_)) => failed_instagram_preview(Vec::new()),
        Err(_) => failed_instagram_preview(vec!["render_timeout"]),
    }
}

fn failed_instagram_preview(mut diagnostics: Vec<&'static str>) -> InstagramPreviewRender {
    if !diagnostics.contains(&"render_failed") {
        diagnostics.push("render_failed");
    }
    InstagramPreviewRender {
        success: false,
        diagnostics,
    }
}

fn parse_instagram_preview_diagnostics(stderr: &str) -> Vec<&'static str> {
    let mut diagnostics = Vec::new();
    for line in stderr.lines() {
        let Some(code) = line.strip_prefix("instagram-preview: ") else {
            continue;
        };
        let Some(code) = INSTAGRAM_PREVIEW_DIAGNOSTIC_CODES
            .iter()
            .copied()
            .find(|candidate| *candidate == code)
        else {
            continue;
        };
        if !diagnostics.contains(&code) {
            diagnostics.push(code);
        }
    }
    diagnostics
}

fn instagram_download_limits(story_collection: bool) -> (String, &'static str) {
    let maximum = if story_collection {
        MAX_STORY_FILES
    } else {
        MAX_FILES
    };
    let filename = if story_collection {
        "{num:0>3}-{media_id}.{extension}"
    } else {
        "{num:0>3}.{extension}"
    };
    (format!("1-{}", maximum + 1), filename)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum InstagramFailure {
    Account,
    Rate,
    Download,
}

impl InstagramFailure {
    fn message(self) -> &'static str {
        match self {
            Self::Account => "The saved Instagram account could not access this media",
            Self::Rate => "Instagram has temporarily limited downloads",
            Self::Download => "Could not download the Instagram media",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WorkerIssue {
    HttpStatus(u16),
    InstagramRedirect(&'static str),
    ExtractorKeyError,
    ExtractorError,
    CookieError,
    ConnectionError,
    RateLimit,
    AccountAccess,
    Unclassified,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InstagramWorkerStage {
    InstagramApi,
    GalleryDlRuntime,
    MediaTransfer,
    Unknown,
}

impl InstagramWorkerStage {
    fn label(self) -> &'static str {
        match self {
            Self::InstagramApi => "Instagram API",
            Self::GalleryDlRuntime => "gallery-dl local error",
            Self::MediaTransfer => "Instagram media transfer",
            Self::Unknown => "origin unknown",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InstagramRetryReason {
    ConnectionReset,
    Timeout,
    Http5xx(u16),
}

impl InstagramRetryReason {
    fn label(self) -> String {
        match self {
            Self::ConnectionReset => "connection reset".into(),
            Self::Timeout => "timeout".into(),
            Self::Http5xx(status) => format!("HTTP {status}"),
        }
    }
}

#[derive(Default)]
struct InstagramRetryBudget {
    retries_used: u8,
    window_started: Option<tokio::time::Instant>,
    recovery_attempted: bool,
}

impl InstagramRetryBudget {
    fn next_retry(&mut self) -> Option<(u8, Duration)> {
        if self.retries_used >= INSTAGRAM_MAX_ORDINARY_RETRIES {
            return None;
        }
        let now = tokio::time::Instant::now();
        let window_started = *self.window_started.get_or_insert(now);
        if now.saturating_duration_since(window_started) >= INSTAGRAM_RETRY_WINDOW {
            return None;
        }
        let retry_number = self.retries_used + 1;
        let delay = Duration::from_millis(250 * u64::from(retry_number));
        (now + delay <= window_started + INSTAGRAM_RETRY_WINDOW).then_some((retry_number, delay))
    }

    fn start_retry(&mut self) -> bool {
        let Some(window_started) = self.window_started else {
            return false;
        };
        if self.retries_used >= INSTAGRAM_MAX_ORDINARY_RETRIES
            || tokio::time::Instant::now().saturating_duration_since(window_started)
                >= INSTAGRAM_RETRY_WINDOW
        {
            return false;
        }
        self.retries_used += 1;
        true
    }
}

impl WorkerIssue {
    fn label(self) -> String {
        match self {
            Self::HttpStatus(status) => format!("HTTP {status}"),
            Self::InstagramRedirect(page) => format!("redirected to {page} page"),
            Self::ExtractorKeyError => "extractor KeyError".into(),
            Self::ExtractorError => "extractor error".into(),
            Self::CookieError => "cookie error".into(),
            Self::ConnectionError => "connection error".into(),
            Self::RateLimit => "rate limit".into(),
            Self::AccountAccess => "account access error".into(),
            Self::Unclassified => "no recognized stderr category".into(),
        }
    }
}

#[derive(Clone, Copy)]
struct WorkerDiagnostics {
    failure: InstagramFailure,
    issue: WorkerIssue,
    stage: InstagramWorkerStage,
    retry_reason: Option<InstagramRetryReason>,
    provider_login_rejected: bool,
    recovery_issue: Option<InstagramRecoveryIssue>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WorkerDiagnosticKind {
    General,
    Instagram,
}

impl WorkerDiagnostics {
    fn parse(stderr: &str, kind: WorkerDiagnosticKind) -> Self {
        let mut failure = instagram_failure(stderr);
        let provider_login_rejected = provider_login_rejection(stderr);
        let mut issue = worker_issue(stderr, failure);
        let mut stage = InstagramWorkerStage::Unknown;
        let mut retry_reason = None;
        if kind == WorkerDiagnosticKind::Instagram {
            let text = stderr.to_ascii_lowercase();
            let (reported_stage, payload) = instagram_worker_error(&text);
            stage = reported_stage;
            let status = payload.and_then(|payload| match stage {
                InstagramWorkerStage::InstagramApi => error_payload_http_status(payload),
                InstagramWorkerStage::MediaTransfer => {
                    parse_status_digits(trim_status_quotes(payload))
                }
                InstagramWorkerStage::GalleryDlRuntime | InstagramWorkerStage::Unknown => None,
            });
            if let Some(status) = failed_media_terminal_status(&text)
                .filter(|&media_status| media_status == 429 || status != Some(429))
            {
                stage = InstagramWorkerStage::MediaTransfer;
                issue = WorkerIssue::HttpStatus(status);
            } else if let Some(status) = status {
                issue = WorkerIssue::HttpStatus(status);
                retry_reason = matches!(status, 500 | 502 | 503 | 504)
                    .then_some(InstagramRetryReason::Http5xx(status));
            } else if let Some(payload) = payload {
                retry_reason = transient_transport_reason(payload);
            }
            if issue == WorkerIssue::HttpStatus(429) {
                failure = InstagramFailure::Rate;
            }
            if stage == InstagramWorkerStage::InstagramApi
                && let Some(redirect) = payload.and_then(instagram_api_redirect)
            {
                issue = redirect;
            } else if stage == InstagramWorkerStage::GalleryDlRuntime
                || (stage == InstagramWorkerStage::Unknown && retry_reason.is_none())
            {
                let runtime_stderr = text
                    .lines()
                    .filter(|line| gallery_dl_runtime_error_line(line))
                    .collect::<Vec<_>>()
                    .join("\n");
                if !runtime_stderr.is_empty() {
                    stage = InstagramWorkerStage::GalleryDlRuntime;
                    issue = gallery_dl_runtime_issue(&runtime_stderr, failure);
                }
            }
        }
        let retry_reason = if failure == InstagramFailure::Download && !provider_login_rejected {
            retry_reason
        } else {
            None
        };
        Self {
            failure,
            issue,
            stage,
            retry_reason,
            provider_login_rejected,
            recovery_issue: instagram_recovery_issue(stderr),
        }
    }
}

struct WorkerOutcome {
    status: ExitStatus,
    diagnostics: WorkerDiagnostics,
    preview_diagnostics: Vec<&'static str>,
    auth_summary: Option<InstagramAuthSummary>,
}

#[derive(Clone, Copy)]
enum InstagramProfileRole {
    Primary,
    Fallback,
}

impl InstagramProfileRole {
    fn label(self) -> &'static str {
        match self {
            Self::Primary => "primary profile",
            Self::Fallback => "fallback profile",
        }
    }

    fn argument(self) -> &'static str {
        match self {
            Self::Primary => "primary",
            Self::Fallback => "fallback",
        }
    }
}

#[derive(Clone, Copy)]
enum InstagramAuthDiagnosis {
    LocalLogout,
    ProviderRejected,
    CheckUnavailable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InstagramRecoveryIssue {
    NoBackup,
    BackupUnavailable,
    NoUsableLogin,
    Unavailable,
}

#[derive(Clone, Copy)]
struct InstagramAuthSummary {
    diagnosis: InstagramAuthDiagnosis,
    recovery_issue: Option<InstagramRecoveryIssue>,
}

impl InstagramAuthSummary {
    fn local_logout() -> Self {
        Self {
            diagnosis: InstagramAuthDiagnosis::LocalLogout,
            recovery_issue: None,
        }
    }

    fn provider_rejected() -> Self {
        Self {
            diagnosis: InstagramAuthDiagnosis::ProviderRejected,
            recovery_issue: None,
        }
    }

    fn check_unavailable() -> Self {
        Self {
            diagnosis: InstagramAuthDiagnosis::CheckUnavailable,
            recovery_issue: None,
        }
    }

    fn short_message(self) -> String {
        let diagnosis = match self.diagnosis {
            InstagramAuthDiagnosis::LocalLogout => "Instagram login is missing or expired",
            InstagramAuthDiagnosis::ProviderRejected => "Instagram rejected the saved login",
            InstagramAuthDiagnosis::CheckUnavailable => "Instagram login check unavailable",
        };
        let recovery = match self.recovery_issue {
            Some(InstagramRecoveryIssue::NoBackup) => Some("no backup"),
            Some(InstagramRecoveryIssue::BackupUnavailable) => Some("backup unavailable"),
            Some(InstagramRecoveryIssue::NoUsableLogin) => Some("backup has no usable login"),
            Some(InstagramRecoveryIssue::Unavailable) => Some("backup recovery unavailable"),
            None => None,
        };
        recovery.map_or_else(
            || diagnosis.to_owned(),
            |recovery| format!("{diagnosis}; {recovery}"),
        )
    }
}

impl InstagramRecoveryIssue {
    fn message(self) -> &'static str {
        match self {
            Self::NoBackup => "no saved Instagram session backup",
            Self::BackupUnavailable => "saved Instagram session backup is unavailable",
            Self::NoUsableLogin => "saved Instagram session backup has no usable login",
            Self::Unavailable => "Instagram session backup recovery is unavailable",
        }
    }
}

fn instagram_recovery_issue(stderr: &str) -> Option<InstagramRecoveryIssue> {
    for line in stderr.lines() {
        match line.trim() {
            "Instagram session recovery: no backup" => {
                return Some(InstagramRecoveryIssue::NoBackup);
            }
            "Instagram session recovery: backup unavailable" => {
                return Some(InstagramRecoveryIssue::BackupUnavailable);
            }
            "Instagram session recovery: backup has no usable login" => {
                return Some(InstagramRecoveryIssue::NoUsableLogin);
            }
            _ => {}
        }
    }
    None
}

fn provider_login_rejection(stderr: &str) -> bool {
    const REJECTIONS: &[&str] = &["login required", "login_required", "authenticationerror"];
    stderr.lines().any(|line| {
        let line = line.to_ascii_lowercase();
        let Some(payload) = line.strip_prefix("[instagram][error] ") else {
            return false;
        };
        let before_url = payload
            .split_once("https://")
            .or_else(|| payload.split_once("http://"))
            .map_or(payload, |(before, _)| before);
        let error = before_url.trim_start();
        REJECTIONS
            .iter()
            .any(|rejection| error.starts_with(rejection))
            || (error.starts_with("unauthorized") && error.contains("logged out"))
            || (error.starts_with("authrequired:") && error.contains("authenticated cookies"))
    })
}

fn instagram_failure(stderr: &str) -> InstagramFailure {
    let text = stderr.to_ascii_lowercase();
    if [
        "http 429",
        "429 client error",
        "status code 429",
        "too many requests",
        "rate limit",
        "please wait a few minutes",
    ]
    .iter()
    .any(|needle| text.contains(needle))
    {
        return InstagramFailure::Rate;
    }
    // CDN/downloader errors may use the same status codes as Instagram's API.
    // Only the provider extractor can classify those as account access problems.
    if text.lines().any(|line| {
        (line.starts_with("[instagram]") || line.starts_with("[cookies]"))
            && [
                "login required",
                "login_required",
                "unauthorized",
                "authorizationerror",
                "authentication",
                "private account",
                "requested story could not be found",
                "notfounderror",
                "no results for",
                "challenge_required",
                "checkpoint_required",
                "could not load cookies",
                "failed to load cookies",
                "login with browser cookies",
                "403 forbidden",
            ]
            .iter()
            .any(|needle| line.contains(needle))
    }) {
        return InstagramFailure::Account;
    }
    InstagramFailure::Download
}

fn instagram_worker_error(stderr: &str) -> (InstagramWorkerStage, Option<&str>) {
    let media_failed = stderr.lines().any(is_failed_download_line);
    for line in stderr.lines().rev() {
        if let Some(payload) = line.strip_prefix("[instagram][error] ") {
            let stage = if error_payload_http_status(payload).is_some()
                || provider_login_rejection(line)
                || instagram_api_redirect(payload).is_some()
            {
                InstagramWorkerStage::InstagramApi
            } else if instagram_extractor_runtime_error(payload) {
                InstagramWorkerStage::GalleryDlRuntime
            } else {
                InstagramWorkerStage::Unknown
            };
            return (stage, Some(payload));
        }
        if media_failed && let Some(payload) = http_warning_payload(line) {
            return (InstagramWorkerStage::MediaTransfer, Some(payload));
        }
    }
    if media_failed {
        return (InstagramWorkerStage::MediaTransfer, None);
    }
    if stderr.lines().any(gallery_dl_runtime_error_line) {
        return (InstagramWorkerStage::GalleryDlRuntime, None);
    }
    (InstagramWorkerStage::Unknown, None)
}

fn instagram_api_redirect(payload: &str) -> Option<WorkerIssue> {
    let (page, _) = payload
        .strip_prefix("http redirect to ")?
        .split_once(" page (")?;
    let page = match page {
        "login" => "login",
        "challenge" => "challenge",
        "home" => "home",
        _ => return None,
    };
    Some(WorkerIssue::InstagramRedirect(page))
}

fn instagram_extractor_runtime_error(payload: &str) -> bool {
    let payload = payload.trim_start();
    payload.starts_with("an unexpected error occurred")
        || payload.starts_with("unexpected parser failure")
        || payload.starts_with("keyerror:")
}

fn gallery_dl_runtime_error_line(line: &str) -> bool {
    if let Some(payload) = line.strip_prefix("[instagram][error] ") {
        return instagram_extractor_runtime_error(payload);
    }
    if line.starts_with("[cookies][error] ") {
        return true;
    }
    let Some(payload) = downloader_error_payload(line) else {
        return false;
    };
    ["extractorerror:", "extractor error:"]
        .iter()
        .any(|prefix| payload.starts_with(prefix))
}

fn gallery_dl_runtime_issue(stderr: &str, failure: InstagramFailure) -> WorkerIssue {
    let text = stderr.to_ascii_lowercase();
    for line in text.lines() {
        if line.starts_with("[cookies][error] ") {
            return WorkerIssue::CookieError;
        }
        if line.starts_with("[instagram][error] unexpected parser failure")
            || downloader_error_payload(line).is_some_and(|payload| {
                ["extractorerror:", "extractor error:"]
                    .iter()
                    .any(|prefix| payload.starts_with(prefix))
            })
        {
            return WorkerIssue::ExtractorError;
        }
    }
    worker_issue(stderr, failure)
}

fn is_failed_download_line(line: &str) -> bool {
    downloader_error_payload(line).is_some_and(|payload| payload.starts_with("failed to download "))
}

fn http_warning_payload(line: &str) -> Option<&str> {
    line.strip_prefix("[downloader.http][warning] ")
        .or_else(|| line.strip_prefix("[http][warning] "))
}

fn failed_media_terminal_status(stderr: &str) -> Option<u16> {
    let mut transfer_status = None;
    let mut failed_status = None;
    for line in stderr.lines() {
        let terminal_status = http_warning_payload(line)
            .and_then(|payload| parse_status_digits(trim_status_quotes(payload)))
            .filter(|status| !matches!(status, 500 | 502 | 503 | 504));
        if let Some(status) = terminal_status {
            if transfer_status != Some(429) {
                transfer_status = Some(status);
            }
        } else if is_failed_download_line(line)
            && let Some(status) = transfer_status.take()
        {
            if status == 429 {
                return Some(429);
            }
            failed_status = Some(status);
        }
    }
    failed_status
}

fn transient_transport_reason(payload: &str) -> Option<InstagramRetryReason> {
    let payload = payload.strip_prefix("httperror:").unwrap_or(payload);
    let mut payload = payload
        .split_once(" for '")
        .map_or(payload, |(reason, _)| reason);
    if let Some(index) = payload
        .find(" https://")
        .or_else(|| payload.find(" http://"))
    {
        payload = &payload[..index];
    }
    let payload = payload.trim_start();
    if payload.starts_with("connection reset")
        || payload.starts_with("connectionreseterror:")
        || payload.starts_with("('connection aborted.', connectionreseterror(")
        || ((payload.starts_with("connectionerror:") || payload.starts_with("protocolerror:"))
            && payload.contains("connection reset"))
    {
        return Some(InstagramRetryReason::ConnectionReset);
    }
    if [
        "timeout:",
        "timeouterror:",
        "readtimeout:",
        "readtimeouterror:",
        "connecttimeout:",
        "connecttimeouterror:",
        "socket.timeout",
        "read timed out",
        "connect timed out",
    ]
    .iter()
    .any(|prefix| payload.starts_with(prefix))
        || ((payload.starts_with("httpsconnectionpool(")
            || payload.starts_with("httpconnectionpool("))
            && payload.contains("read timed out"))
        || (payload.starts_with("connectionerror:") && payload.contains("timed out"))
    {
        return Some(InstagramRetryReason::Timeout);
    }
    None
}

fn worker_issue(stderr: &str, failure: InstagramFailure) -> WorkerIssue {
    let text = stderr.to_ascii_lowercase();
    if text.lines().any(|line| {
        line.starts_with("[instagram][error] an unexpected error occurred: keyerror - ")
            || line.starts_with("[instagram][error] keyerror:")
    }) {
        return WorkerIssue::ExtractorKeyError;
    }
    if let Some(status) = http_status(&text) {
        return WorkerIssue::HttpStatus(status);
    }
    for line in text.lines() {
        if line.starts_with("[cookies][error] ") {
            return WorkerIssue::CookieError;
        }
        let Some(payload) = downloader_error_payload(line) else {
            continue;
        };
        if ["extractorerror:", "extractor error:"]
            .iter()
            .any(|prefix| payload.starts_with(prefix))
        {
            return WorkerIssue::ExtractorError;
        }
        if [
            "could not load cookies",
            "failed to load cookies",
            "could not copy chrome cookie database",
            "failed to decrypt cookies",
            "could not find chrome cookies database",
        ]
        .iter()
        .any(|prefix| payload.starts_with(prefix))
        {
            return WorkerIssue::CookieError;
        }
        if [
            "connectionerror:",
            "connection error",
            "connection refused",
            "connection reset",
            "could not resolve",
            "network is unreachable",
            "temporary failure in name resolution",
            "timed out",
            "timeouterror:",
            "urlopen error",
            "sslerror:",
            "[ssl: certificate_verify_failed]",
            "certificate verify failed",
        ]
        .iter()
        .any(|prefix| payload.starts_with(prefix))
        {
            return WorkerIssue::ConnectionError;
        }
    }
    match failure {
        InstagramFailure::Rate => WorkerIssue::RateLimit,
        InstagramFailure::Account => WorkerIssue::AccountAccess,
        InstagramFailure::Download => WorkerIssue::Unclassified,
    }
}

fn http_status(stderr: &str) -> Option<u16> {
    for line in stderr.lines().rev() {
        let Some(payload) = downloader_error_payload(line) else {
            continue;
        };
        if let Some(status) = error_payload_http_status(payload) {
            return Some(status);
        }
    }
    None
}

fn error_payload_http_status(payload: &str) -> Option<u16> {
    for marker in [
        "httperror:",
        "http error ",
        "http status code ",
        "http status ",
        "status code ",
        "http ",
    ] {
        if let Some(value) = payload.strip_prefix(marker) {
            return parse_status_digits(trim_status_quotes(value));
        }
    }
    let (code, _) = payload.split_once(' ')?;
    if code.len() != 3 {
        return None;
    }
    parse_status_digits(code)
}

fn downloader_error_payload(line: &str) -> Option<&str> {
    let payload = if let Some(payload) = line.strip_prefix("error: ") {
        if let Some((extractor, message)) = payload
            .strip_prefix('[')
            .and_then(|tagged| tagged.split_once("] "))
        {
            message
                .split_once(": ")
                .filter(|(id, _)| {
                    matches!(extractor, "twitter" | "twitter:card")
                        && !id.is_empty()
                        && id.bytes().all(|byte| byte.is_ascii_digit())
                })
                .map_or(message, |(_, error)| error)
        } else {
            payload
        }
    } else {
        let (_, tagged_error) = line.strip_prefix('[')?.split_once(']')?;
        tagged_error.strip_prefix("[error] ")?
    };
    let payload = payload.trim_start();
    Some(
        [
            "unable to download video data: ",
            "unable to download webpage: ",
            "unable to download json metadata: ",
        ]
        .iter()
        .find_map(|prefix| payload.strip_prefix(prefix))
        .unwrap_or(payload),
    )
}

fn trim_status_quotes(value: &str) -> &str {
    value.trim_start_matches(|character: char| {
        character.is_ascii_whitespace() || matches!(character, '\'' | '"')
    })
}

fn parse_status_digits(value: &str) -> Option<u16> {
    let digits = value.bytes().take_while(u8::is_ascii_digit).take(4).count();
    if digits != 3
        || value
            .as_bytes()
            .get(digits)
            .is_some_and(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_'))
    {
        return None;
    }
    let status = value[..digits].parse::<u16>().ok()?;
    (100..=599).contains(&status).then_some(status)
}

fn worker_status_label(status: &ExitStatus) -> String {
    status.code().map_or_else(
        || {
            status.signal().map_or_else(
                || "unknown process status".into(),
                |signal| format!("signal {signal}"),
            )
        },
        |code| format!("exit status {code}"),
    )
}

fn worker_failure_detail(
    tool: &str,
    outcome: &WorkerOutcome,
    profile: Option<InstagramProfileRole>,
) -> String {
    let status = worker_status_label(&outcome.status);
    let issue = outcome
        .diagnostics
        .retry_reason
        .map(InstagramRetryReason::label)
        .or_else(|| {
            outcome
                .diagnostics
                .recovery_issue
                .map(|issue| issue.message().to_owned())
        })
        .unwrap_or_else(|| outcome.diagnostics.issue.label());
    match profile {
        Some(role) if outcome.diagnostics.stage == InstagramWorkerStage::GalleryDlRuntime => {
            format!(
                "{}, {status}, {}, {issue}",
                outcome.diagnostics.stage.label(),
                role.label()
            )
        }
        Some(role) => format!(
            "{}, {tool} {status}, {}, {issue}",
            outcome.diagnostics.stage.label(),
            role.label()
        ),
        None => format!("{tool} {status}, {issue}"),
    }
}

fn instagram_failure_message(
    failure: InstagramFailure,
    story_collection_url: Option<&str>,
    outcome: &WorkerOutcome,
    staging_is_empty: bool,
    profile: InstagramProfileRole,
    auth_summary: Option<InstagramAuthSummary>,
    primary_login_failed: bool,
) -> String {
    if let Some(url) = story_collection_url
        && outcome.status.success()
        && staging_is_empty
        && !outcome.diagnostics.provider_login_rejected
    {
        return if url.starts_with(INSTAGRAM_HIGHLIGHT_PREFIX) {
            "No Instagram Stories were returned for this Highlight"
        } else {
            "No active Instagram Stories were found for this account"
        }
        .into();
    }
    let detail = worker_failure_detail("gallery-dl", outcome, Some(profile));
    let Some(auth_summary) = auth_summary else {
        return format!("{detail} — {}", failure.message());
    };
    let mut diagnosis = auth_summary.short_message();
    if primary_login_failed {
        diagnosis.push_str("; fallback also failed");
    }
    format!("{diagnosis} — {detail} — {}", failure.message())
}

struct ProcessGroup(Option<i32>);

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        if let Some(id) = self.0 {
            unsafe { libc::kill(-id, libc::SIGKILL) };
        }
    }
}

async fn run_worker(command: tokio::process::Command, staging: &Path) -> Result<WorkerOutcome> {
    run_worker_with_diagnostics(command, staging, WorkerDiagnosticKind::General).await
}

async fn run_worker_with_diagnostics(
    mut command: tokio::process::Command,
    staging: &Path,
    kind: WorkerDiagnosticKind,
) -> Result<WorkerOutcome> {
    command
        .current_dir(staging)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .process_group(0)
        .kill_on_drop(true);
    let mut child = command
        .spawn()
        .context("Could not start the local social media downloader")?;
    let mut group = ProcessGroup(child.id().and_then(|id| i32::try_from(id).ok()));
    let stderr = child
        .stderr
        .take()
        .context("Downloader diagnostics are unavailable")?;
    let mut diagnostic = Vec::new();
    let mut limited = stderr.take(DIAGNOSTIC_LIMIT + 1);
    let status = tokio::time::timeout(DOWNLOAD_TIMEOUT, async {
        limited.read_to_end(&mut diagnostic).await?;
        ensure!(
            diagnostic.len() as u64 <= DIAGNOSTIC_LIMIT,
            "Downloader diagnostics exceeded their size limit"
        );
        child
            .wait()
            .await
            .context("Could not collect the downloader exit status")
    })
    .await
    .context("Social media download timed out")??;
    group.0 = None;
    let stderr = String::from_utf8_lossy(&diagnostic);
    Ok(WorkerOutcome {
        status,
        diagnostics: WorkerDiagnostics::parse(&stderr, kind),
        preview_diagnostics: parse_instagram_preview_diagnostics(&stderr),
        auth_summary: None,
    })
}

fn media_files(
    directory: &Path,
    story_collection: bool,
    collect_metadata: bool,
) -> Result<Vec<PathBuf>> {
    let maximum = if story_collection {
        MAX_STORY_FILES
    } else {
        MAX_FILES
    };
    let mut files = Vec::new();
    let mut metadata_sidecars = Vec::new();
    for entry in std::fs::read_dir(directory)? {
        let entry = entry?;
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_str().unwrap_or_default();
        ensure!(
            entry.file_type()?.is_file(),
            "A social media download left an unsupported or incomplete file"
        );
        if collect_metadata
            && let Some(original_name) = name.strip_suffix(".json")
            && supported_media_name(original_name)
        {
            if metadata_sidecars.len() == maximum {
                bail!("Instagram metadata sidecars exceed the attachment count limit");
            }
            metadata_sidecars.push(original_name.to_owned());
            continue;
        }
        let extension = path
            .extension()
            .and_then(|ext| ext.to_str())
            .unwrap_or_default();
        ensure!(
            !name.starts_with('.') && supported_media_extension(extension),
            "A social media download left an unsupported or incomplete file"
        );
        if files.len() == maximum {
            bail!(
                "{}",
                if story_collection {
                    "Instagram Story collection exceeds the 100-item limit"
                } else {
                    "Social media download exceeds the attachment count limit"
                }
            );
        }
        files.push(path);
    }
    if collect_metadata {
        for original_name in metadata_sidecars {
            ensure!(
                files.iter().any(|path| {
                    path.file_name()
                        .is_some_and(|name| name == std::ffi::OsStr::new(&original_name))
                }),
                "Instagram metadata sidecar has no matching original media file"
            );
        }
    }
    ensure!(
        !files.is_empty(),
        if story_collection {
            "No active Instagram Stories were found for this account"
        } else {
            "No original media files were downloaded"
        }
    );
    files.sort();
    Ok(files)
}

fn supported_media_name(name: &str) -> bool {
    !name.starts_with('.')
        && Path::new(name)
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(supported_media_extension)
}

fn supported_media_extension(extension: &str) -> bool {
    matches!(
        extension.to_ascii_lowercase().as_str(),
        "mp4" | "webm" | "mov" | "mkv" | "jpg" | "jpeg" | "png" | "webp" | "avif" | "gif"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instagram_preview_diagnostics_are_whitelisted_and_deduplicated() {
        let stderr = "noise\ninstagram-preview: media_timeout\ninstagram-preview: media_timeout\ninstagram-preview: avatar_no_frame\ninstagram-preview: unknown\n instagram-preview: media_decode_error\ninstagram-preview: render_failed extra\ninstagram-preview: render_failed\n";
        assert_eq!(
            parse_instagram_preview_diagnostics(stderr),
            ["media_timeout", "avatar_no_frame", "render_failed"]
        );
    }

    fn mock_instagram_session_python(
        directory: &Path,
        name: &str,
        status_code: u8,
        restore_body: &str,
    ) -> (PathBuf, PathBuf) {
        use std::os::unix::fs::PermissionsExt;

        fn shell_quote(value: &Path) -> String {
            format!("'{}'", value.to_string_lossy().replace('\'', "'\\''"))
        }

        let executable = directory.join(name);
        let log = directory.join(format!("{name}.log"));
        let script = format!(
            r#"#!/bin/sh
printf '%s:%s\n' "$4" "$5" >> {log}
case "$4" in
    status)
        [ "$6" = --profile-path ] && [ -d "$TMPDIR" ] || exit 38
        exit {status_code}
        ;;
    restore)
        [ "$7" = --directory ] || exit 32
        [ -d "$8" ] || exit 33
        [ "$9" = --range ] || exit 34
        [ "${{11}}" = --filename ] || exit 36
        case "$6" in
            'https://www.instagram.com/p/Example/')
                [ "${{10}}" = 1-65 ] && [ "${{12}}" = '{{num:0>3}}.{{extension}}' ] || exit 35
                [ "${{13}}" = --write-metadata ] && [ "${{14}}" = --profile-path ] || exit 38
                [ -d "$TMPDIR" ] && [ "${{16}}" = --extractors ] || exit 38
                [ -d "${{17}}" ] && [ -f "${{17}}/instagram_carousel_captions.py" ] || exit 38 ;;
            'https://www.instagram.com/reel/Example/' | 'https://www.instagram.com/tv/Example/')
                [ "${{10}}" = 1-65 ] && [ "${{12}}" = '{{num:0>3}}.{{extension}}' ] || exit 35
                [ "${{13}}" = --write-metadata ] && [ "${{14}}" = --profile-path ] || exit 38
                [ -d "$TMPDIR" ] && [ -z "${{16}}" ] || exit 38 ;;
            'https://www.instagram.com/stories/creator/123/' | 'https://www.instagram.com/s/aGlnaGxpZ2h0OjEy?story_media_id=456')
                [ "${{10}}" = 1-65 ] && [ "${{12}}" = '{{num:0>3}}.{{extension}}' ] || exit 35
                [ "${{13}}" = --write-metadata ] && [ "${{14}}" = --profile-path ] || exit 38
                [ -d "$TMPDIR" ] && [ -z "${{16}}" ] || exit 38 ;;
            'https://www.instagram.com/stories/creator/')
                [ "${{10}}" = 1-101 ] && [ "${{12}}" = '{{num:0>3}}-{{media_id}}.{{extension}}' ] || exit 35
                [ "${{13}}" = --write-metadata ] && [ "${{14}}" = --profile-path ] && [ -d "$TMPDIR" ] && [ -z "${{16}}" ] || exit 38 ;;
            *) exit 31 ;;
        esac
        {restore_body}
        ;;
esac
exit 39
"#,
            log = shell_quote(&log),
        );
        std::fs::write(&executable, script).unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
        (executable, log)
    }

    #[test]
    fn only_supported_instagram_and_x_links_are_routed() {
        assert_eq!(
            canonicalize_url("https://instagram.com/creator/"),
            Some("https://www.instagram.com/creator/avatar/".into())
        );
        assert_eq!(
            canonicalize_url(
                "https://www.instagram.com/s/aGlnaGxpZ2h0OjEy?story_media_id=456&igsh=tracking"
            ),
            Some("https://www.instagram.com/s/aGlnaGxpZ2h0OjEy?story_media_id=456".into())
        );
        for unsupported in [
            "https://www.instagram.com/stories/creator/",
            "https://www.instagram.com/s/aGlnaGxpZ2h0MTIz",
            "https://www.instagram.com/s/aGlnaGxpZ2h0OjEy?story_media_id=1&story_media_id=2",
            "https://www.instagram.com.example.com/reel/ABC/",
            "https://twitter.com/creator/",
        ] {
            assert_eq!(canonicalize_url(unsupported), None, "{unsupported}");
        }
        assert_eq!(
            canonicalize_url("http://twitter.com/creator/status/12345?unused=1"),
            Some("https://x.com/creator/status/12345".into())
        );
        assert!(is_instagram_post("https://www.instagram.com/p/Example/"));
        assert_eq!(
            canonicalize_url("https://instagram.com/reel/Example/?igsh=tracking"),
            Some("https://www.instagram.com/reel/Example/".into())
        );
        assert_eq!(
            canonicalize_url("https://instagram.com/tv/Example/?igsh=tracking"),
            Some("https://www.instagram.com/tv/Example/".into())
        );
        for story in [
            "https://www.instagram.com/stories/creator/",
            "https://www.instagram.com/stories/creator/123/",
            "https://www.instagram.com/s/aGlnaGxpZ2h0OjEy?story_media_id=456",
        ] {
            assert!(is_instagram_story(story), "{story}");
        }
        for non_story in [
            "https://www.instagram.com/p/Example/",
            "https://www.instagram.com/stories/creator/123/extra/",
            "https://www.instagram.com/stories/creator/abc/",
            "https://www.instagram.com/s/aGlnaGxpZ2h0OjEy",
            "https://www.instagram.com/s/aGlnaGxpZ2h0OjEy?story_media_id=456&tracking=1",
        ] {
            assert!(!is_instagram_story(non_story), "{non_story}");
        }
        for non_post in [
            "https://www.instagram.com/reel/Example/",
            "https://www.instagram.com/tv/Example/",
            "https://www.instagram.com/stories/creator/123/",
            "https://www.instagram.com/s/aGlnaGxpZ2h0OjEy?story_media_id=456",
            "https://www.instagram.com/creator/avatar/",
            "https://www.instagram.com/p/Example/?tracking=1",
            "https://instagram.com/p/Example/",
        ] {
            assert!(!is_instagram_post(non_post), "{non_post}");
        }
    }

    #[test]
    fn instagram_video_shortcode_matches_only_canonical_reel_and_tv_urls() {
        for (url, shortcode) in [
            (
                "https://www.instagram.com/reel/ReelSynthetic_1/",
                "ReelSynthetic_1",
            ),
            (
                "https://www.instagram.com/tv/LegacySynthetic-2/",
                "LegacySynthetic-2",
            ),
        ] {
            assert_eq!(instagram_video_post_shortcode(url), Some(shortcode));
            assert!(
                !is_instagram_post(url),
                "video routes stay outside p-only checks"
            );
        }

        for unsupported in [
            "https://instagram.com/reel/ReelSynthetic_1/",
            "https://www.instagram.com/reel/ReelSynthetic_1",
            "https://www.instagram.com/reel/ReelSynthetic_1/?igsh=tracking",
            "https://www.instagram.com/reel/ReelSynthetic_1/extra/",
            "https://www.instagram.com/reels/ReelSynthetic_1/",
            "https://www.instagram.com/p/ReelSynthetic_1/",
            "https://www.instagram.com/tv/Bad%2FCode/",
            "https://www.instagram.com/tv//",
        ] {
            assert_eq!(
                instagram_video_post_shortcode(unsupported),
                None,
                "{unsupported}"
            );
        }
    }

    #[test]
    fn instagram_share_links_canonicalize_tracking_and_reserve_share() {
        for (input, expected) in [
            (
                "https://instagram.com/share/ShareSyntheticCode?igsh=tracking&utm_source=private#fragment",
                "https://www.instagram.com/share/ShareSyntheticCode/",
            ),
            (
                "http://m.instagram.com/share/p/TypedShareSynthetic?fbclid=tracking",
                "https://www.instagram.com/share/p/TypedShareSynthetic/",
            ),
            (
                "https://www.instagram.com/share/reels/ReelsShareSynthetic/?igsh=tracking",
                "https://www.instagram.com/share/reels/ReelsShareSynthetic/",
            ),
        ] {
            assert_eq!(
                canonicalize_url(input).as_deref(),
                Some(expected),
                "{input}"
            );
            assert!(is_instagram_share_url(expected), "{expected}");
        }

        for unsupported in [
            "https://www.instagram.com/share/",
            "https://www.instagram.com/share",
            "https://www.instagram.com/share/p/",
            "https://www.instagram.com/share/Bad%2FCode/",
            "https://www.instagram.com:8443/share/ShareSyntheticCode/",
            "https://user@www.instagram.com/share/ShareSyntheticCode/",
            "https://www.instagram.com.example.com/share/ShareSyntheticCode/",
        ] {
            assert_eq!(canonicalize_url(unsupported), None, "{unsupported}");
            assert!(!is_instagram_share_url(unsupported), "{unsupported}");
        }
        let tracked = "https://instagram.com/share/ShareSyntheticCode/?igsh=tracking";
        assert_eq!(
            canonicalize_url(tracked).as_deref(),
            Some("https://www.instagram.com/share/ShareSyntheticCode/")
        );
        assert!(!is_instagram_share_url(tracked));
        assert_eq!(
            canonicalize_url("https://www.instagram.com/share/"),
            None,
            "share must not be treated as a profile homepage"
        );
        assert_eq!(
            canonicalize_story_homepage("https://www.instagram.com/share/"),
            None,
            "share must not be treated as a Story homepage"
        );
    }

    #[test]
    fn instagram_share_redirects_accept_only_bounded_trusted_destinations() {
        let typed = Url::parse("https://www.instagram.com/share/p/TypedShareSynthetic/").unwrap();
        assert_eq!(
            instagram_share_redirect_target(&typed, "/p/ResolvedPostSynthetic/"),
            Some(InstagramShareRedirect::Content(
                "https://www.instagram.com/p/ResolvedPostSynthetic/".into()
            ))
        );

        let bare = Url::parse("https://www.instagram.com/share/BareShareSynthetic/").unwrap();
        let resolved_reel =
            instagram_share_redirect_target(&bare, "../../reel/ResolvedReelSynthetic/");
        assert_eq!(
            resolved_reel,
            Some(InstagramShareRedirect::Content(
                "https://www.instagram.com/reel/ResolvedReelSynthetic/".into()
            ))
        );
        let Some(InstagramShareRedirect::Content(resolved_reel_url)) = resolved_reel else {
            panic!("share link did not resolve to a Reel");
        };
        assert_eq!(
            instagram_video_post_shortcode(&resolved_reel_url),
            Some("ResolvedReelSynthetic")
        );
        assert_eq!(
            instagram_share_redirect_target(
                &bare,
                "https://m.instagram.com/creator/reels/ResolvedUserReelSynthetic/?igsh=tracking"
            ),
            Some(InstagramShareRedirect::Content(
                "https://www.instagram.com/reel/ResolvedUserReelSynthetic/".into()
            ))
        );

        assert_eq!(
            instagram_share_redirect_target(&bare, "/share/p/NextShareSynthetic/"),
            Some(InstagramShareRedirect::Share(
                Url::parse("https://www.instagram.com/share/p/NextShareSynthetic/").unwrap()
            ))
        );
        assert_eq!(
            instagram_share_redirect_target(
                &bare,
                "https://m.instagram.com/share/p/NextShareSynthetic?step=2#fragment"
            ),
            Some(InstagramShareRedirect::Share(
                Url::parse("https://m.instagram.com/share/p/NextShareSynthetic?step=2").unwrap()
            ))
        );

        for location in [
            "/accounts",
            "/accounts/login/",
            "/accounts/p/ResolvedPostSynthetic/",
            "/explore/",
            "/share/p/",
            "/p/Bad%2FCode/",
            "http://www.instagram.com/p/ResolvedPostSynthetic/",
            "https://www.instagram.com:8443/p/ResolvedPostSynthetic/",
            "https://user@www.instagram.com/p/ResolvedPostSynthetic/",
            "https://instagram.example/p/ResolvedPostSynthetic/",
        ] {
            assert_eq!(
                instagram_share_redirect_target(&bare, location),
                None,
                "{location}"
            );
        }

        let not_share = Url::parse("https://www.instagram.com/accounts/").unwrap();
        assert_eq!(
            instagram_share_redirect_target(&not_share, "/share/NextShareSynthetic/"),
            None,
            "only an intermediate share route may be followed"
        );
    }

    fn fake_share_response(
        status: reqwest::StatusCode,
        location: Option<&str>,
        retry_after: Option<Duration>,
    ) -> InstagramShareHttpResponse {
        InstagramShareHttpResponse {
            status,
            location: location.map(str::to_owned),
            retry_after,
        }
    }

    #[tokio::test]
    async fn instagram_share_resolution_retries_transient_connection_and_timeout() {
        let mut responses = std::collections::VecDeque::from([
            Err(InstagramShareRequestError::Connection),
            Err(InstagramShareRequestError::Timeout),
            Ok(fake_share_response(
                reqwest::StatusCode::FOUND,
                Some("/reel/RecoveredShareSynthetic/"),
                None,
            )),
        ]);
        let mut requests = Vec::new();
        let resolved = resolve_instagram_share_url_with(
            "https://www.instagram.com/share/TransientShareSynthetic/?igsh=source-tracking",
            tokio::time::Instant::now() + Duration::from_secs(3),
            |url, timeout| {
                requests.push((url, timeout));
                std::future::ready(responses.pop_front().expect("fake response is available"))
            },
        )
        .await
        .unwrap();

        assert_eq!(
            resolved,
            "https://www.instagram.com/reel/RecoveredShareSynthetic/"
        );
        assert_eq!(requests.len(), 3);
        assert!(requests.iter().all(|(_, timeout)| {
            !timeout.is_zero() && *timeout <= INSTAGRAM_SHARE_REQUEST_TIMEOUT
        }));
        assert!(
            requests.iter().all(|(url, _)| url.as_str()
                == "https://www.instagram.com/share/TransientShareSynthetic/")
        );
    }

    #[tokio::test]
    async fn instagram_share_resolution_retries_reset_after_http_request_was_sent() {
        use std::os::fd::AsRawFd;
        use tokio::net::TcpListener;

        async fn read_request_headers(stream: &mut tokio::net::TcpStream) -> Vec<u8> {
            let mut request = Vec::new();
            tokio::time::timeout(Duration::from_secs(2), async {
                let mut buffer = [0_u8; 256];
                while request.len() < 16 * 1024 && !request.ends_with(b"\r\n\r\n") {
                    let count = stream
                        .read(&mut buffer)
                        .await
                        .expect("read request headers");
                    if count == 0 {
                        break;
                    }
                    request.extend_from_slice(&buffer[..count]);
                }
            })
            .await
            .expect("request headers arrive within the bound");
            assert!(request.ends_with(b"\r\n\r\n"), "complete request headers");
            request
        }

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback listener");
        let address = listener.local_addr().expect("listener address");
        let server = tokio::spawn(async move {
            let (mut first, _) = tokio::time::timeout(Duration::from_secs(2), listener.accept())
                .await
                .expect("first request is accepted within the bound")
                .expect("accept first request");
            let first_request = read_request_headers(&mut first).await;
            assert!(first_request.starts_with(b"GET /share/ResetShareSynthetic/ HTTP/1.1\r\n"));

            let linger = libc::linger {
                l_onoff: 1,
                l_linger: 0,
            };
            // SAFETY: `first` is a live TCP socket and `linger` points to a valid
            // value for the duration of this setsockopt call.
            let result = unsafe {
                libc::setsockopt(
                    first.as_raw_fd(),
                    libc::SOL_SOCKET,
                    libc::SO_LINGER,
                    (&linger as *const libc::linger).cast(),
                    std::mem::size_of::<libc::linger>() as libc::socklen_t,
                )
            };
            assert_eq!(result, 0, "configure reset on close");
            drop(first);

            let (mut second, _) = tokio::time::timeout(Duration::from_secs(3), listener.accept())
                .await
                .expect("retry request is accepted within the bound")
                .expect("accept retry request");
            let second_request = read_request_headers(&mut second).await;
            assert!(second_request.starts_with(b"GET /share/ResetShareSynthetic/ HTTP/1.1\r\n"));
            tokio::time::timeout(
                Duration::from_secs(2),
                tokio::io::AsyncWriteExt::write_all(
                    &mut second,
                    b"HTTP/1.1 302 Found\r\nLocation: /reel/ResolvedAfterResetSynthetic/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                ),
            )
            .await
            .expect("response write completes within the bound")
            .expect("write redirect response");
        });

        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .timeout(Duration::from_secs(2))
            .build()
            .expect("build local-only test client");
        let resolved = resolve_instagram_share_url_with(
            "https://www.instagram.com/share/ResetShareSynthetic/?igsh=ignored",
            tokio::time::Instant::now() + Duration::from_secs(5),
            |mut url, timeout| {
                let client = client.clone();
                async move {
                    url.set_scheme("http").expect("use plain HTTP on loopback");
                    url.set_host(Some("127.0.0.1"))
                        .expect("replace request host");
                    url.set_port(Some(address.port()))
                        .expect("replace request port");
                    client
                        .get(url)
                        .timeout(timeout)
                        .send()
                        .await
                        .map(|response| InstagramShareHttpResponse {
                            status: response.status(),
                            location: response
                                .headers()
                                .get(reqwest::header::LOCATION)
                                .and_then(|value| value.to_str().ok())
                                .map(str::to_owned),
                            retry_after: None,
                        })
                        .map_err(|error| {
                            assert!(
                                !error.is_connect(),
                                "request reached the server before reset"
                            );
                            instagram_share_request_error(error)
                        })
                }
            },
        )
        .await
        .expect("reset request is retried and redirect is resolved");

        tokio::time::timeout(Duration::from_secs(2), server)
            .await
            .expect("loopback server completes within the bound")
            .expect("loopback server task succeeds");
        assert_eq!(
            resolved,
            "https://www.instagram.com/reel/ResolvedAfterResetSynthetic/"
        );
    }

    #[tokio::test]
    async fn instagram_share_resolution_keeps_http_400_terminal_and_sanitized() {
        let tracked =
            "https://www.instagram.com/share/SafeShareSynthetic/?igsh=private-source-marker";
        let mut requests = 0;
        let error = resolve_instagram_share_url_with(
            tracked,
            tokio::time::Instant::now() + Duration::from_secs(1),
            |url, _| {
                requests += 1;
                assert_eq!(
                    url.as_str(),
                    "https://www.instagram.com/share/SafeShareSynthetic/"
                );
                std::future::ready(Ok(fake_share_response(
                    reqwest::StatusCode::BAD_REQUEST,
                    None,
                    None,
                )))
            },
        )
        .await
        .unwrap_err()
        .to_string();

        assert_eq!(requests, 1, "ordinary 4xx responses are terminal");
        assert!(error.starts_with("[Share resolution: HTTP 400]"));
        assert!(error.ends_with(INSTAGRAM_SHARE_UNAVAILABLE));
        assert!(!error.contains("instagram.com"));
        assert!(!error.contains("SafeShareSynthetic"));
        assert!(!error.contains("private-source-marker"));
    }

    #[tokio::test]
    async fn instagram_share_retry_budget_is_shared_across_redirect_hops() {
        let mut responses = std::collections::VecDeque::from([
            Ok(fake_share_response(
                reqwest::StatusCode::INTERNAL_SERVER_ERROR,
                None,
                None,
            )),
            Ok(fake_share_response(
                reqwest::StatusCode::FOUND,
                Some("/share/NextShareSynthetic/"),
                None,
            )),
            Ok(fake_share_response(
                reqwest::StatusCode::SERVICE_UNAVAILABLE,
                None,
                None,
            )),
            Ok(fake_share_response(
                reqwest::StatusCode::GATEWAY_TIMEOUT,
                None,
                None,
            )),
        ]);
        let mut requested_urls = Vec::new();
        let error = resolve_instagram_share_url_with(
            "https://www.instagram.com/share/FirstShareSynthetic/",
            tokio::time::Instant::now() + Duration::from_secs(3),
            |url, _| {
                requested_urls.push(url);
                std::future::ready(responses.pop_front().expect("fake response is available"))
            },
        )
        .await
        .unwrap_err()
        .to_string();

        assert_eq!(requested_urls.len(), MAX_INSTAGRAM_SHARE_RETRIES + 2);
        assert_eq!(
            requested_urls[0].as_str(),
            "https://www.instagram.com/share/FirstShareSynthetic/"
        );
        assert_eq!(requested_urls[1], requested_urls[0]);
        assert_eq!(
            requested_urls[2].as_str(),
            "https://www.instagram.com/share/NextShareSynthetic/"
        );
        assert_eq!(requested_urls[3], requested_urls[2]);
        assert!(
            error.contains("[Share resolution: HTTP 504 (retry limit reached)]"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn instagram_share_request_timeout_and_retry_after_obey_deadline() {
        let calls = std::cell::Cell::new(0);
        let error = resolve_instagram_share_url_with(
            "https://www.instagram.com/share/TimeoutShareSynthetic/",
            tokio::time::Instant::now() + Duration::from_millis(100),
            |_, timeout| {
                calls.set(calls.get() + 1);
                assert!(timeout <= INSTAGRAM_SHARE_REQUEST_TIMEOUT);
                std::future::pending()
            },
        )
        .await
        .unwrap_err()
        .to_string();
        assert_eq!(calls.get(), 1);
        assert!(
            error.contains("[Share resolution: request timed out (retry window exceeds deadline)]"),
            "{error}"
        );

        let raw_retry_after = reqwest::header::HeaderValue::from_static("2");
        assert_eq!(
            instagram_share_retry_after(Some(&raw_retry_after)),
            Some(Duration::from_secs(2))
        );
        let invalid_retry_after = reqwest::header::HeaderValue::from_static("tomorrow");
        assert_eq!(
            instagram_share_retry_after(Some(&invalid_retry_after)),
            None
        );
        let mut headers = reqwest::header::HeaderMap::new();
        headers.append(reqwest::header::RETRY_AFTER, raw_retry_after);
        headers.append(
            reqwest::header::RETRY_AFTER,
            reqwest::header::HeaderValue::from_static("7"),
        );
        assert!(single_instagram_share_header(&headers, reqwest::header::RETRY_AFTER).is_none());

        let mut retry_then_redirect = std::collections::VecDeque::from([
            Ok(fake_share_response(
                reqwest::StatusCode::TOO_MANY_REQUESTS,
                None,
                Some(Duration::ZERO),
            )),
            Ok(fake_share_response(
                reqwest::StatusCode::FOUND,
                Some("/p/AfterRateLimitSynthetic/"),
                None,
            )),
        ]);
        let mut retry_requests = 0;
        let resolved = resolve_instagram_share_url_with(
            "https://www.instagram.com/share/RateLimitRecoverySynthetic/",
            tokio::time::Instant::now() + Duration::from_secs(1),
            |_, _| {
                retry_requests += 1;
                std::future::ready(
                    retry_then_redirect
                        .pop_front()
                        .expect("fake response is available"),
                )
            },
        )
        .await
        .unwrap();
        assert_eq!(retry_requests, 2);
        assert_eq!(
            resolved,
            "https://www.instagram.com/p/AfterRateLimitSynthetic/"
        );

        let mut responses = std::collections::VecDeque::from([Ok(fake_share_response(
            reqwest::StatusCode::TOO_MANY_REQUESTS,
            None,
            Some(Duration::from_secs(1)),
        ))]);
        let mut requests = 0;
        let error = resolve_instagram_share_url_with(
            "https://www.instagram.com/share/RateLimitedSynthetic/",
            tokio::time::Instant::now() + Duration::from_millis(30),
            |_, _| {
                requests += 1;
                std::future::ready(responses.pop_front().expect("fake response is available"))
            },
        )
        .await
        .unwrap_err()
        .to_string();
        assert_eq!(requests, 1);
        assert!(
            error.contains(
                "[Share resolution: HTTP 429 with Retry-After (retry window exceeds deadline)]"
            ),
            "{error}"
        );
    }

    #[test]
    fn instagram_profile_selection_resolves_parent_of_missing_profile() {
        let scratch = tempfile::tempdir().unwrap();
        let profiles = scratch.path().join("profiles");
        std::fs::create_dir(&profiles).unwrap();
        let alias = scratch.path().join("alias");
        std::os::unix::fs::symlink(&profiles, &alias).unwrap();
        let expected = profiles.canonicalize().unwrap();
        assert_eq!(
            selected_chrome_profile(&alias.join("Default")),
            expected.join("Default")
        );
        std::fs::create_dir(profiles.join("has::delimiter")).unwrap();
        assert!(!valid_chrome_profile_path(&selected_chrome_profile(
            &alias.join("has::delimiter")
        )));
    }

    #[test]
    fn story_command_canonicalizes_only_instagram_homepages() {
        let canonical = "https://www.instagram.com/stories/creator/";
        assert_eq!(
            canonicalize_story_homepage("https://instagram.com/creator/?igsh=tracking"),
            Some(canonical.into())
        );
        assert_eq!(
            canonicalize_story_homepage("http://m.instagram.com/creator"),
            Some(canonical.into())
        );
        assert_eq!(canonical_story_collection_url(canonical), Some(canonical));
        assert_eq!(max_files_for_url(canonical), MAX_STORY_FILES);
        assert_eq!(
            max_files_for_url("https://www.instagram.com/p/Example/"),
            MAX_FILES
        );
        assert_eq!(
            canonicalize_url("https://instagram.com/creator/"),
            Some("https://www.instagram.com/creator/avatar/".into()),
            "generic homepage routing must still request the avatar"
        );
        assert_eq!(
            canonicalize_url(canonical),
            None,
            "generic URL routing must continue rejecting a Story collection"
        );

        for unsupported in [
            "https://www.instagram.com/stories/creator/",
            "https://www.instagram.com/creator/reels/",
            "https://www.instagram.com/explore/",
            "https://www.instagram.com.evil.example/creator/",
            "https://user@www.instagram.com/creator/",
            "https://www.instagram.com:8443/creator/",
        ] {
            assert_eq!(
                canonicalize_story_homepage(unsupported),
                None,
                "{unsupported}"
            );
        }
        for unsupported_internal in [
            "http://www.instagram.com/stories/creator/",
            "https://instagram.com/stories/creator/",
            "https://www.instagram.com/stories/creator/?tracking=1",
            "https://www.instagram.com/stories/creator/1/",
            "https://www.instagram.com/stories/explore/",
        ] {
            assert_eq!(
                canonical_story_collection_url(unsupported_internal),
                None,
                "{unsupported_internal}"
            );
        }
    }

    #[test]
    fn instagram_highlight_shares_canonicalize_to_bounded_collections() {
        let token = "aGlnaGxpZ2h0OjEyMzQ1";
        let direct = format!("https://www.instagram.com/s/{token}?hvrq=tracking");
        let canonical = "https://www.instagram.com/stories/highlights/12345/";
        assert_eq!(canonicalize_url(&direct), Some(canonical.into()));
        assert_eq!(canonical_story_collection_url(canonical), Some(canonical));
        assert_eq!(max_files_for_url(canonical), MAX_STORY_FILES);
        assert_eq!(
            instagram_download_limits(true),
            ("1-101".into(), "{num:0>3}-{media_id}.{extension}")
        );
        assert!(is_instagram_story(canonical));

        assert_eq!(
            canonicalize_url(&format!(
                "https://www.instagram.com/s/{token}?hvrq=tracking&story_media_id=67890"
            )),
            Some(format!(
                "https://www.instagram.com/s/{token}?story_media_id=67890"
            )),
            "individual Story links retain their exact story_media_id"
        );
        let legacy = "https://www.instagram.com/s/aGlnaGxpZ2h0MTIz?story_media_id=456";
        assert_eq!(canonicalize_url(legacy), Some(legacy.into()));
        assert!(is_instagram_story(legacy));

        for malformed in [
            "aGlnaGxpZ2h0Og",     // empty ID
            "aGlnaGxpZ2h0OmFiYw", // nonnumeric ID
            "aGlnaGxpZ2h0OjEy=",  // padding is not part of the compact token
            "aGlnaGxpZ2h0OjEy!",  // invalid URL-safe alphabet
            "aGlnaGxpZ2h0OjEyYQ", // extra decoded bytes
        ] {
            assert_eq!(
                canonicalize_url(&format!(
                    "https://www.instagram.com/s/{malformed}?hvrq=tracking"
                )),
                None,
                "{malformed}"
            );
        }
        for malformed in [
            "https://www.instagram.com/s/aGlnaGxpZ2h0OjEy?story_media_id=",
            "https://www.instagram.com/s/aGlnaGxpZ2h0OjEy?story_media_id=1&story_media_id=2",
            "https://www.instagram.com/s/aGlnaGxpZ2h0OjEy?story_media_id=abc",
            "https://www.instagram.com.evil.example/s/aGlnaGxpZ2h0OjEy?hvrq=tracking",
        ] {
            assert_eq!(canonicalize_url(malformed), None, "{malformed}");
        }
        assert_eq!(
            canonicalize_url("http://www.instagram.com/s/aGlnaGxpZ2h0OjEy"),
            Some("https://www.instagram.com/stories/highlights/12/".into())
        );
    }

    #[test]
    fn story_username_canonicalizes_only_valid_instagram_owners() {
        assert_eq!(
            canonicalize_story_username("creator.example"),
            canonicalize_story_homepage("https://www.instagram.com/creator.example/"),
        );
        assert_eq!(
            canonicalize_story_target("creator.example"),
            canonicalize_story_target("https://www.instagram.com/creator.example/"),
        );

        for unsupported in [
            "",
            ".",
            "..",
            "creator/avatar",
            "@creator",
            "accounts",
            "https://instagram.com/creator/",
            "ftp://instagram.com/creator/",
            "测试",
        ] {
            assert_eq!(
                canonicalize_story_username(unsupported),
                None,
                "{unsupported}"
            );
        }
    }

    #[test]
    fn media_file_order_uses_story_ordinal_and_story_limit_is_one_hundred() {
        let fixture = tempfile::tempdir().unwrap();
        for name in ["002-story-c.mp4", "001-story-b.mp4", "001-story-a.jpg"] {
            std::fs::write(fixture.path().join(name), b"story").unwrap();
        }
        let files = media_files(fixture.path(), true, false).unwrap();
        assert_eq!(
            files
                .iter()
                .map(|path| path.file_name().unwrap().to_str().unwrap())
                .collect::<Vec<_>>(),
            vec!["001-story-a.jpg", "001-story-b.mp4", "002-story-c.mp4"]
        );

        let over_limit = tempfile::tempdir().unwrap();
        for index in 1..=MAX_STORY_FILES + 1 {
            std::fs::write(
                over_limit
                    .path()
                    .join(format!("{index:03}-story-{index:03}.jpg")),
                b"story",
            )
            .unwrap();
        }
        let error = media_files(over_limit.path(), true, false).unwrap_err();
        assert!(error.to_string().contains("100-item limit"));

        let generic_over_limit = tempfile::tempdir().unwrap();
        for index in 1..=MAX_FILES + 1 {
            std::fs::write(
                generic_over_limit.path().join(format!("{index:03}.jpg")),
                b"media",
            )
            .unwrap();
        }
        assert!(
            media_files(generic_over_limit.path(), false, false)
                .unwrap_err()
                .to_string()
                .contains("attachment count limit")
        );
    }

    #[test]
    fn only_paired_regular_post_metadata_sidecars_are_ignored() {
        use std::os::unix::fs::symlink;

        let fixture = tempfile::tempdir().unwrap();
        for name in ["002.mp4", "001.jpg"] {
            std::fs::write(fixture.path().join(name), b"media").unwrap();
            std::fs::write(fixture.path().join(format!("{name}.json")), b"{}").unwrap();
        }
        assert_eq!(
            media_files(fixture.path(), false, true).unwrap(),
            [
                fixture.path().join("001.jpg"),
                fixture.path().join("002.mp4")
            ]
        );
        assert!(
            media_files(fixture.path(), false, false)
                .unwrap_err()
                .to_string()
                .contains("unsupported or incomplete file")
        );

        let orphan = tempfile::tempdir().unwrap();
        std::fs::write(orphan.path().join("001.jpg.json"), b"{}").unwrap();
        assert!(
            media_files(orphan.path(), false, true)
                .unwrap_err()
                .to_string()
                .contains("no matching original")
        );

        let unrecognized = tempfile::tempdir().unwrap();
        std::fs::write(unrecognized.path().join("001.jpg"), b"media").unwrap();
        std::fs::write(unrecognized.path().join("notes.json"), b"{}").unwrap();
        assert!(
            media_files(unrecognized.path(), false, true)
                .unwrap_err()
                .to_string()
                .contains("unsupported or incomplete file")
        );

        let symlinked = tempfile::tempdir().unwrap();
        std::fs::write(symlinked.path().join("001.jpg"), b"media").unwrap();
        let target = fixture.path().join("002.mp4.json");
        symlink(target, symlinked.path().join("001.jpg.json")).unwrap();
        assert!(
            media_files(symlinked.path(), false, true)
                .unwrap_err()
                .to_string()
                .contains("unsupported or incomplete file")
        );
    }

    #[tokio::test]
    async fn gallery_metadata_is_enabled_for_posts_videos_and_supported_stories() {
        use std::os::unix::fs::PermissionsExt;

        let fixture = tempfile::tempdir().unwrap();
        let log = fixture.path().join("gallery-args.log");
        let log = format!("'{}'", log.to_string_lossy().replace('\'', "'\\''"));
        let version_log = fixture.path().join("gallery-version.log");
        let version_log = format!("'{}'", version_log.to_string_lossy().replace('\'', "'\\''"));
        let worker = fixture.path().join("gallery-fixture");
        let script = r#"#!/bin/sh
if [ "$#" -eq 1 ] && [ "$1" = --version ]; then
    printf 'probe\n' >> @VERSION_LOG@
    printf '1.32.21\n'
    exit 0
fi
metadata=0
after_delimiter=0
expect_extractors=0
extractors=
url=
for arg do
    if [ "$expect_extractors" = 1 ]; then
        extractors="$arg"
        expect_extractors=0
        continue
    fi
    if [ "$arg" = --extractors ]; then
        expect_extractors=1
        continue
    fi
    [ "$arg" = --write-metadata ] && metadata=1
    if [ "$after_delimiter" = 1 ]; then url="$arg"; break; fi
    [ "$arg" = -- ] && after_delimiter=1
done
case "$url" in
    https://www.instagram.com/p/*)
        [ -n "$extractors" ] && [ "${extractors#/}" != "$extractors" ] || exit 41
        [ -f "$extractors/instagram_carousel_captions.py" ] || exit 42
        ;;
    *) [ -z "$extractors" ] || exit 43 ;;
esac
printf '%s\t%s\t%s\n' "$metadata" "$([ -n "$extractors" ] && echo 1 || echo 0)" "$url" >> @LOG@
printf 'synthetic media' >001.jpg
if [ "$metadata" = 1 ]; then printf '%s\n' '{}' >001.jpg.json; fi
"#
        .replace("@LOG@", &log)
        .replace("@VERSION_LOG@", &version_log);
        std::fs::write(&worker, script).unwrap();
        std::fs::set_permissions(&worker, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut config = AppConfig::for_test();
        config.tools.gallery_dl = worker;
        let profiles = InstagramProfiles {
            primary: BrowserProfile {
                cookies_from_browser: format!("chrome:{}", fixture.path().join("Chrome").display()),
            },
            fallback: None,
        };
        let urls = [
            ("https://www.instagram.com/p/Example/", false, true),
            ("https://www.instagram.com/reel/Example/", false, true),
            ("https://www.instagram.com/tv/Example/", false, true),
            (
                "https://www.instagram.com/stories/creator/123/",
                false,
                true,
            ),
            (
                "https://www.instagram.com/s/aGlnaGxpZ2h0OjEy?story_media_id=456",
                false,
                true,
            ),
            ("https://www.instagram.com/stories/creator/", true, true),
            ("https://www.instagram.com/creator/avatar/", false, false),
        ];
        for (index, (url, story_collection, expected_metadata)) in urls.iter().enumerate() {
            let staging = fixture.path().join(format!("staging-{index}"));
            std::fs::create_dir(&staging).unwrap();
            assert_eq!(
                download_instagram(&config, url, &staging, &profiles, *story_collection)
                    .await
                    .unwrap(),
                [staging.join("001.jpg")]
            );
            assert_eq!(
                staging.join("001.jpg.json").exists(),
                *expected_metadata,
                "{url}"
            );
        }
        let observed = std::fs::read_to_string(fixture.path().join("gallery-args.log")).unwrap();
        let version_probes =
            std::fs::read_to_string(fixture.path().join("gallery-version.log")).unwrap();
        assert_eq!(version_probes, "probe\n");
        assert_eq!(
            observed.lines().collect::<Vec<_>>(),
            urls.iter()
                .map(|(url, _, metadata)| {
                    format!(
                        "{}\t{}\t{}",
                        u8::from(*metadata),
                        u8::from(is_instagram_post(url)),
                        url
                    )
                })
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn instagram_carousel_extractors_are_private_and_outside_staging() {
        let fixture = tempfile::tempdir().unwrap();
        let staging = fixture.path().join("staging");
        std::fs::create_dir(&staging).unwrap();
        let extractors = create_instagram_carousel_extractors(&staging).unwrap();

        assert!(extractors.path.is_absolute());
        assert!(!extractors.path.starts_with(&staging));
        let directory_metadata = std::fs::symlink_metadata(&extractors.path).unwrap();
        assert_eq!(directory_metadata.mode() & 0o7777, 0o700);
        let script = extractors.path.join("instagram_carousel_captions.py");
        let script_metadata = std::fs::symlink_metadata(&script).unwrap();
        assert!(script_metadata.is_file());
        assert_eq!(script_metadata.mode() & 0o7777, 0o600);
        assert_eq!(
            std::fs::read_to_string(script).unwrap(),
            INSTAGRAM_CAROUSEL_CAPTIONS
        );
    }

    #[tokio::test]
    async fn unsupported_gallery_version_downloads_without_carousel_extractor_or_recovery() {
        use std::os::unix::fs::PermissionsExt;

        let fixture = tempfile::tempdir().unwrap();
        let worker = fixture.path().join("gallery-old-version");
        let log = fixture.path().join("gallery-old-version.log");
        let log_arg = format!("'{}'", log.to_string_lossy().replace('\'', "'\\''"));
        let script = format!(
            r#"#!/bin/sh
if [ "$#" -eq 1 ] && [ "$1" = --version ]; then
    printf 'version\n' >> {log}
    printf '1.32.20\n'
    exit 0
fi
extractors=0
for arg do
    [ "$arg" = --extractors ] && extractors=1
done
[ "$extractors" = 0 ] || exit 42
printf 'download\n' >> {log}
printf 'synthetic media' >001.jpg
printf '{{}}\n' >001.jpg.json
"#,
            log = log_arg,
        );
        std::fs::write(&worker, script).unwrap();
        std::fs::set_permissions(&worker, std::fs::Permissions::from_mode(0o700)).unwrap();

        let (python, python_log) =
            mock_instagram_session_python(fixture.path(), "python-must-not-run", 20, "exit 39");
        let mut config = AppConfig::for_test();
        config.tools.gallery_dl = worker;
        config.tools.instagram_session_python = Some(python);
        let staging = fixture.path().join("staging");
        std::fs::create_dir(&staging).unwrap();
        let profiles = InstagramProfiles {
            primary: BrowserProfile {
                cookies_from_browser: "chrome:/test/primary".into(),
            },
            fallback: None,
        };

        assert_eq!(
            download_instagram(
                &config,
                "https://www.instagram.com/p/Example/",
                &staging,
                &profiles,
                false,
            )
            .await
            .unwrap(),
            [staging.join("001.jpg")]
        );
        assert_eq!(std::fs::read_to_string(log).unwrap(), "version\ndownload\n");
        assert!(
            !python_log.exists(),
            "successful direct download must not probe or restore"
        );
    }

    #[tokio::test]
    async fn instagram_preview_wrapper_passes_paths_and_hides_renderer_diagnostics() {
        use std::os::unix::fs::PermissionsExt;

        fn shell_quote(value: &Path) -> String {
            format!("'{}'", value.to_string_lossy().replace('\'', "'\\''"))
        }

        let fixture = tempfile::tempdir().unwrap();
        let staging = fixture.path().join("staging");
        let output = fixture.path().join("previews");
        let avatar = fixture.path().join("avatar.png");
        std::fs::create_dir(&staging).unwrap();
        std::fs::create_dir(&output).unwrap();
        std::fs::write(staging.join("001.jpg"), b"first").unwrap();
        std::fs::write(staging.join("002.mp4"), b"second").unwrap();
        std::fs::write(&avatar, b"avatar").unwrap();

        let log = fixture.path().join("uv-args.log");
        let logger = fixture.path().join("fake-uv");
        let logger_script = format!(
            r#"#!/bin/sh
skip_script=0
for arg do
    if [ "$skip_script" = 1 ]; then
        printf '%s\n' '<embedded>' >> {log}
        skip_script=0
        continue
    fi
    printf '%s\n' "$arg" >> {log}
    [ "$arg" = -c ] && skip_script=1
done
exit 0
"#,
            log = shell_quote(&log),
        );
        std::fs::write(&logger, logger_script).unwrap();
        std::fs::set_permissions(&logger, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut config = AppConfig::for_test();
        config.tools.uv = logger;
        config.tools.chrome = fixture.path().join("Chrome.app");
        config.tools.ffmpeg = fixture.path().join("ffmpeg");
        let files = [staging.join("001.jpg"), staging.join("002.mp4")];
        let metadata = fixture.path().join("metadata");
        let rendered = render_instagram_preview(
            &config,
            &staging,
            &output,
            &files,
            InstagramPreviewOptions {
                avatar: Some(&avatar),
                story: true,
                story_username: Some("creator"),
                metadata_dir: Some(&metadata),
            },
        )
        .await;
        assert!(rendered.success);
        assert!(rendered.diagnostics.is_empty());
        let args = std::fs::read_to_string(&log)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect::<Vec<_>>();
        assert_eq!(
            &args[..4],
            ["run", "--offline", "--no-sync", "--no-python-downloads"]
        );
        assert_eq!(args[4], "--project");
        assert_eq!(
            args[5],
            config
                .resolve_project_path(Path::new("."))
                .to_string_lossy()
                .to_string()
        );
        assert_eq!(
            args[6..10].iter().map(String::as_str).collect::<Vec<_>>(),
            ["python", "-I", "-c", "<embedded>"]
        );
        assert_eq!(args[10], "--chrome");
        assert_eq!(args[11], config.tools.chrome.to_string_lossy().to_string());
        assert_eq!(args[12], "--ffmpeg");
        assert_eq!(args[13], config.tools.ffmpeg.to_string_lossy().to_string());
        assert_eq!(args[14], "--input-dir");
        assert_eq!(args[15], staging.to_string_lossy().to_string());
        assert_eq!(args[16], "--output-dir");
        assert_eq!(args[17], output.to_string_lossy().to_string());
        assert_eq!(args[18], "--metadata-dir");
        assert_eq!(args[19], metadata.to_string_lossy().to_string());
        assert_eq!(args[20], "--avatar");
        assert_eq!(args[21], avatar.to_string_lossy().to_string());
        assert_eq!(
            args[22..].iter().map(String::as_str).collect::<Vec<_>>(),
            [
                "--story",
                "--username",
                "creator",
                "--files",
                "001.jpg",
                "002.mp4"
            ]
        );

        let failure = fixture.path().join("failing-uv");
        std::fs::write(
            &failure,
            "#!/bin/sh\nprintf '%s\\n' 'instagram-preview: media_timeout' 'instagram-preview: media_timeout' 'private caption token' >&2\nexit 5\n",
        )
        .unwrap();
        std::fs::set_permissions(&failure, std::fs::Permissions::from_mode(0o700)).unwrap();
        config.tools.uv = failure;
        let failure_render = render_instagram_preview(
            &config,
            &staging,
            &output,
            &files,
            InstagramPreviewOptions::default(),
        )
        .await;
        assert!(!failure_render.success);
        assert_eq!(
            failure_render.diagnostics,
            ["media_timeout", "render_failed"]
        );
        assert!(!format!("{:?}", failure_render.diagnostics).contains("private caption token"));

        let empty_render = render_instagram_preview(
            &config,
            &staging,
            &output,
            &[],
            InstagramPreviewOptions::default(),
        )
        .await;
        assert!(!empty_render.success);
        assert_eq!(empty_render.diagnostics, ["render_failed"]);
    }

    #[tokio::test]
    async fn instagram_uses_fallback_only_for_account_access_with_empty_staging() {
        use std::os::unix::fs::PermissionsExt;

        let fixture = tempfile::tempdir().unwrap();
        let temp = fixture.path();
        let worker = temp.join("gallery-fixture");
        std::fs::write(
            &worker,
            r#"#!/bin/sh
if [ "$#" -eq 1 ] && [ "$1" = --version ]; then printf '1.32.21\n'; exit 0; fi
for arg do
    case "$arg" in
        'chrome/instagram.com:/test/primary-access') echo '[instagram][error] Login required' >&2; exit 1 ;;
        'chrome/instagram.com:/test/primary-fallback-error') echo '[instagram][error] Login required' >&2; exit 1 ;;
        'chrome/instagram.com:/test/primary-empty') echo '[instagram][info] No results for this exact link' >&2; exit 0 ;;
        'chrome/instagram.com:/test/primary-rate') echo '[instagram][error] HTTP 429: Too Many Requests' >&2; exit 1 ;;
        'chrome/instagram.com:/test/primary-recovered')
            printf 'complete' >003.mp4; echo '[ytdl][error] Cannot import yt-dlp or youtube-dl' >&2; echo '[download][info] Trying fallback URL #1' >&2; exit 0 ;;
        'chrome/instagram.com:/test/primary-story')
            range_ok=0; filename_ok=0; url_ok=0
            for arg do
                case "$arg" in
                    '1-101') range_ok=1 ;;
                    '{num:0>3}-{media_id}.{extension}') filename_ok=1 ;;
                    'https://www.instagram.com/stories/creator/') url_ok=1 ;;
                esac
            done
            if [ "$range_ok" = 1 ] && [ "$filename_ok" = 1 ] && [ "$url_ok" = 1 ]; then
                printf 'third' >002-story-c.mp4; printf 'second' >001-story-b.mp4; printf 'first' >001-story-a.jpg; exit 0
            fi
            exit 3 ;;
        'chrome/instagram.com:/test/primary-no-active')
            echo '[instagram][info] No results for this exact link' >&2; exit 0 ;;
        'chrome/instagram.com:/test/primary-partial')
            printf 'partial' >002.mp4.part; echo '[instagram][error] Login required' >&2; exit 1 ;;
        'chrome/instagram.com:/test/primary-generic')
            echo '[cookies][info] Extracted cookies' >&2; echo '[download][error] 403 Forbidden (file not found)' >&2; exit 1 ;;
        'chrome/instagram.com:/test/primary-http-error')
            echo '[download][error] HttpError: '\''403 Forbidden'\'' https://private.example/private/path?token=secret_token_123 account=@private_account' >&2; exit 22 ;;
        'chrome/instagram.com:/test/primary-http-503')
            echo '[instagram][error] HttpError: '\''503 Service Unavailable'\''' >&2; exit 25 ;;
        'chrome/instagram.com:/test/primary-query-status')
            echo '[download][error] could not fetch https://private.example/archive/timeout/extractorerror?cookie=private_session&pin=427 not found' >&2; exit 24 ;;
        'chrome/instagram.com:/test/primary-key-error')
            echo '[cookies][info] Extracted cookies' >&2; echo '[instagram][error] An unexpected error occurred: KeyError - '\''query'\''. /private/worker/path https://private.example/private/path?token=secret_token_123 account=@private_account' >&2; exit 7 ;;
        'chrome/instagram.com:/test/primary-extractor-error')
            echo '[download][error] HttpError: '\''503 Service Unavailable'\'' https://private.example/stale?token=secret_token_123' >&2
            echo '[instagram][error] Unexpected parser failure for query /private/worker/path' >&2; exit 8 ;;
        'chrome/instagram.com:/test/fallback-error')
            echo '[download][error] HTTP Error 503: Service Unavailable' >&2; exit 17 ;;
        'chrome/instagram.com:/test/fallback')
            printf 'second' >002.mp4; printf 'first' >001.jpg; exit 0 ;;
    esac
done
exit 2
"#,
        )
        .unwrap();
        std::fs::set_permissions(&worker, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut config = AppConfig::for_test();
        config.tools.gallery_dl = worker;
        let url = "https://www.instagram.com/p/Example/";
        for case in [
            "access",
            "empty",
            "recovered",
            "rate",
            "partial",
            "generic",
            "http-error",
            "http-503",
            "query-status",
            "key-error",
            "extractor-error",
            "fallback-error",
        ] {
            let staging = temp.join(case);
            std::fs::create_dir(&staging).unwrap();
            let profiles = InstagramProfiles {
                primary: BrowserProfile {
                    cookies_from_browser: format!("chrome:/test/primary-{case}"),
                },
                fallback: Some(BrowserProfile {
                    cookies_from_browser: if case == "fallback-error" {
                        "chrome:/test/fallback-error".into()
                    } else {
                        "chrome:/test/fallback".into()
                    },
                }),
            };
            let result = download_instagram(&config, url, &staging, &profiles, false).await;
            if matches!(case, "access" | "empty") {
                assert_eq!(
                    result.unwrap(),
                    [staging.join("001.jpg"), staging.join("002.mp4")]
                );
            } else if case == "recovered" {
                assert_eq!(result.unwrap(), [staging.join("003.mp4")]);
            } else {
                let detail = result.unwrap_err().to_string();
                assert!(detail.contains("exit status"));
                let expected_role = if case == "fallback-error" {
                    "fallback profile"
                } else {
                    "primary profile"
                };
                assert!(detail.contains(expected_role));
                assert!(
                    !staging.join("001.jpg").exists(),
                    "{case} must not use fallback"
                );
                if case == "http-error" {
                    assert!(detail.contains("Could not download the Instagram media"));
                    assert!(detail.starts_with(
                        "origin unknown, gallery-dl exit status 22, primary profile, HTTP 403 — "
                    ));
                    for secret in [
                        "secret_token_123",
                        "private.example",
                        "/private/worker/path",
                        "@private_account",
                    ] {
                        assert!(!detail.contains(secret));
                    }
                } else if case == "key-error" {
                    assert!(detail.starts_with(
                        "gallery-dl local error, exit status 7, primary profile, extractor KeyError — "
                    ));
                    assert!(detail.contains("extractor KeyError"));
                    assert!(!detail.contains("query"));
                    for secret in [
                        "secret_token_123",
                        "private.example",
                        "/private/worker/path",
                        "@private_account",
                    ] {
                        assert!(!detail.contains(secret));
                    }
                } else if case == "extractor-error" {
                    assert!(detail.starts_with(
                        "gallery-dl local error, exit status 8, primary profile, extractor error — "
                    ));
                    assert!(!detail.contains("HTTP 503"));
                    assert!(!detail.contains("cookie error"));
                    assert!(!detail.contains("query"));
                    assert!(!detail.contains("/private/worker/path"));
                } else if case == "rate" {
                    assert!(detail.starts_with(
                        "Instagram API, gallery-dl exit status 1, primary profile, HTTP 429 — "
                    ));
                } else if case == "fallback-error" {
                    assert!(detail.starts_with(
                        "Instagram rejected the saved login; fallback also failed — "
                    ));
                    assert!(detail.contains(
                        "origin unknown, gallery-dl exit status 17, fallback profile, HTTP 503 — "
                    ));
                } else if case == "http-503" {
                    assert!(detail.starts_with(
                        "Instagram API, gallery-dl exit status 25, primary profile, HTTP 503 — "
                    ));
                } else if case == "query-status" {
                    assert!(detail.starts_with(
                        "origin unknown, gallery-dl exit status 24, primary profile, no recognized stderr category — "
                    ));
                    assert!(!detail.contains("HTTP 427"));
                    assert!(!detail.contains("private.example"));
                    assert!(!detail.contains("pin=427"));
                }
            }
        }
        assert_eq!(
            std::fs::read(temp.join("partial/002.mp4.part")).unwrap(),
            b"partial"
        );

        let story_url = "https://www.instagram.com/stories/creator/";
        let story_staging = temp.join("story");
        std::fs::create_dir(&story_staging).unwrap();
        let story_profile = InstagramProfiles {
            primary: BrowserProfile {
                cookies_from_browser: "chrome:/test/primary-story".into(),
            },
            fallback: None,
        };
        assert_eq!(
            download_instagram(&config, story_url, &story_staging, &story_profile, true)
                .await
                .unwrap(),
            vec![
                story_staging.join("001-story-a.jpg"),
                story_staging.join("001-story-b.mp4"),
                story_staging.join("002-story-c.mp4")
            ]
        );

        let no_active_staging = temp.join("no-active-story");
        std::fs::create_dir(&no_active_staging).unwrap();
        let no_active_profile = InstagramProfiles {
            primary: BrowserProfile {
                cookies_from_browser: "chrome:/test/primary-no-active".into(),
            },
            fallback: None,
        };
        let error = download_instagram(
            &config,
            story_url,
            &no_active_staging,
            &no_active_profile,
            true,
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("No active Instagram Stories"));

        let error = download_instagram(
            &config,
            "https://www.instagram.com/stories/highlights/123/",
            &no_active_staging,
            &no_active_profile,
            true,
        )
        .await
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "No Instagram Stories were returned for this Highlight"
        );
    }

    #[tokio::test]
    async fn instagram_gallery_retries_only_bounded_empty_transient_failures() {
        use std::os::unix::fs::PermissionsExt;

        assert_eq!(
            transient_transport_reason("httperror: readtimeout: request timed out"),
            Some(InstagramRetryReason::Timeout)
        );
        assert_eq!(
            transient_transport_reason("httperror: protocolerror: connection reset by peer"),
            Some(InstagramRetryReason::ConnectionReset)
        );

        let fixture = tempfile::tempdir().unwrap();
        let temp = fixture.path();
        let counter_root = temp.join("counters");
        std::fs::create_dir(&counter_root).unwrap();
        let quoted_counter_root = format!(
            "'{}'",
            counter_root.to_string_lossy().replace('\'', "'\\''")
        );
        let worker = temp.join("gallery-retry-fixture");
        let script = format!(
            r#"#!/bin/sh
counter_root={counter_root}
profile=""
for arg do
    case "$arg" in
        'chrome/instagram.com:/test/'*) profile="$arg" ;;
    esac
done
url_ok=0
for arg do
    case "$arg" in
        'https://www.instagram.com/reel/Example/'|'https://www.instagram.com/stories/creator/') url_ok=1 ;;
    esac
done
[ "$url_ok" = 1 ] || exit 91
case "$profile" in
    'chrome/instagram.com:/test/transient-success') key=transient-success ;;
    'chrome/instagram.com:/test/exhausted') key=exhausted ;;
    'chrome/instagram.com:/test/bad-request') key=bad-request ;;
    'chrome/instagram.com:/test/mixed-status') key=mixed-status ;;
    'chrome/instagram.com:/test/rate-limit') key=rate-limit ;;
    'chrome/instagram.com:/test/aborted-instagram') key=aborted-instagram ;;
    'chrome/instagram.com:/test/aborted-downloader') key=aborted-downloader ;;
    'chrome/instagram.com:/test/collection-terminal') key=collection-terminal ;;
    'chrome/instagram.com:/test/collection-rate') key=collection-rate ;;
    'chrome/instagram.com:/test/partial') key=partial ;;
    'chrome/instagram.com:/test/primary-shared') key=primary-shared ;;
    'chrome/instagram.com:/test/fallback-shared') key=fallback-shared ;;
    *) exit 92 ;;
esac
counter="$counter_root/$key"
attempt=0
[ ! -f "$counter" ] || attempt=$(cat "$counter")
attempt=$((attempt + 1))
printf '%s' "$attempt" >"$counter"
warn_503() {{
    printf '%s\n' "[downloader.http][warning] '503 Service Unavailable' for 'https://private.example/media?token=secret_token_123' (1/1)" >&2
    printf '%s\n' '[download][error] Failed to download fake-media.mp4' >&2
}}
case "$key" in
    transient-success)
        if [ "$attempt" -eq 1 ]; then warn_503; exit 1; fi
        printf 'complete' >001.mp4; exit 0 ;;
    exhausted) warn_503; exit 1 ;;
    bad-request)
        printf '%s\n' "[downloader.http][warning] '400 Bad Request' for 'https://private.example/media?timeout=secret_token_123' (1/1)" >&2
        printf '%s\n' '[download][error] Failed to download fake-media.mp4' >&2
        exit 1 ;;
    mixed-status)
        printf '%s\n' "[downloader.http][warning] '503 Service Unavailable' for 'https://private.example/media?token=secret_token_123' (1/1)" >&2
        printf '%s\n' "[downloader.http][warning] '400 Bad Request' for 'https://private.example/media?timeout=secret_token_123' (1/1)" >&2
        printf '%s\n' '[download][error] Failed to download fake-media.mp4' >&2
        exit 1 ;;
    rate-limit)
        printf '%s\n' '[instagram][error] HTTP 429: Too Many Requests' >&2
        exit 1 ;;
    aborted-instagram|aborted-downloader)
        if [ "$attempt" -eq 1 ]; then
            if [ "$key" = aborted-instagram ]; then
                printf '%s\n' "[instagram][error] HttpError: ('Connection aborted.', ConnectionResetError(54, 'Connection reset by peer'))" >&2
            else
                printf '%s\n' "[downloader.http][warning] ('Connection aborted.', ConnectionResetError(54, 'Connection reset by peer'))" '[download][error] Failed to download fake-media.mp4' >&2
            fi
            exit 1
        fi
        printf 'complete' >001.mp4; exit 0 ;;
    collection-terminal)
        if [ "$attempt" -eq 1 ]; then
            printf '%s\n' "[downloader.http][warning] '400 Bad Request' for 'https://private.example/media' (1/1)" '[download][error] Failed to download first-item.jpg' >&2
            printf '%s\n' "[downloader.http][warning] '503 Service Unavailable' for 'https://private.example/media' (1/1)" '[download][error] Failed to download second-item.jpg' >&2
        fi
        exit 1 ;;
    collection-rate)
        if [ "$attempt" -eq 1 ]; then
            printf '%s\n' "[downloader.http][warning] '429 ' for 'https://private.example/media' (1/1)" '[download][error] Failed to download first-item.jpg' >&2
            printf '%s\n' "[downloader.http][warning] '503 Service Unavailable' for 'https://private.example/media' (1/1)" '[download][error] Failed to download second-item.jpg' >&2
        fi
        exit 1 ;;
    partial)
        printf 'partial' >002.mp4.part; warn_503; exit 1 ;;
    primary-shared)
        if [ "$attempt" -eq 1 ]; then
            printf '%s\n' "[instagram][error] HttpError: ConnectTimeoutError: Connection to private.example timed out." >&2
        else
            printf '%s\n' '[instagram][error] Login required' >&2
        fi
        exit 1 ;;
    fallback-shared)
        if [ "$attempt" -eq 1 ]; then
            printf '%s\n' '[downloader.http][warning] ConnectTimeoutError: Connection to private.example timed out.' '[download][error] Failed to download fake-media.mp4' >&2
            exit 1
        fi
        printf 'complete' >001.mp4; exit 0 ;;
esac
exit 2
"#,
            counter_root = quoted_counter_root
        );
        std::fs::write(&worker, script).unwrap();
        std::fs::set_permissions(&worker, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut config = AppConfig::for_test();
        config.tools.gallery_dl = worker;
        let url = "https://www.instagram.com/reel/Example/";
        let profiles_for = |primary: &str, fallback: Option<&str>| InstagramProfiles {
            primary: BrowserProfile {
                cookies_from_browser: format!("chrome:/test/{primary}"),
            },
            fallback: fallback.map(|profile| BrowserProfile {
                cookies_from_browser: format!("chrome:/test/{profile}"),
            }),
        };
        let staging_for = |name: &str| {
            let staging = temp.join(name);
            std::fs::create_dir(&staging).unwrap();
            staging
        };

        let staging = staging_for("transient-success");
        assert_eq!(
            download_instagram(
                &config,
                url,
                &staging,
                &profiles_for("transient-success", None),
                false,
            )
            .await
            .unwrap(),
            [staging.join("001.mp4")]
        );
        assert_eq!(
            std::fs::read_to_string(counter_root.join("transient-success")).unwrap(),
            "2"
        );

        let staging = staging_for("exhausted");
        let detail = download_instagram(
            &config,
            url,
            &staging,
            &profiles_for("exhausted", None),
            false,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(detail.starts_with(
            "Instagram media transfer, gallery-dl exit status 1, primary profile, HTTP 503 — "
        ));
        assert_eq!(
            std::fs::read_to_string(counter_root.join("exhausted")).unwrap(),
            "3"
        );
        for secret in ["private.example", "secret_token_123", "fake-media.mp4"] {
            assert!(!detail.contains(secret));
        }

        let staging = staging_for("bad-request");
        let detail = download_instagram(
            &config,
            url,
            &staging,
            &profiles_for("bad-request", None),
            false,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(detail.starts_with(
            "Instagram media transfer, gallery-dl exit status 1, primary profile, HTTP 400 — "
        ));
        assert_eq!(
            std::fs::read_to_string(counter_root.join("bad-request")).unwrap(),
            "1"
        );
        assert!(!detail.contains("secret_token_123"));
        assert!(!detail.contains("timeout"));

        let staging = staging_for("mixed-status");
        let detail = download_instagram(
            &config,
            url,
            &staging,
            &profiles_for("mixed-status", None),
            false,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(detail.starts_with(
            "Instagram media transfer, gallery-dl exit status 1, primary profile, HTTP 400 — "
        ));
        assert_eq!(
            std::fs::read_to_string(counter_root.join("mixed-status")).unwrap(),
            "1"
        );
        assert!(!detail.contains("timeout"));

        let staging = staging_for("rate-limit");
        let detail = download_instagram(
            &config,
            url,
            &staging,
            &profiles_for("rate-limit", None),
            false,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(
            detail.starts_with(
                "Instagram API, gallery-dl exit status 1, primary profile, HTTP 429 — "
            )
        );
        assert_eq!(
            std::fs::read_to_string(counter_root.join("rate-limit")).unwrap(),
            "1"
        );

        for profile in ["aborted-instagram", "aborted-downloader"] {
            let staging = staging_for(profile);
            assert_eq!(
                download_instagram(&config, url, &staging, &profiles_for(profile, None), false,)
                    .await
                    .unwrap(),
                [staging.join("001.mp4")]
            );
            assert_eq!(
                std::fs::read_to_string(counter_root.join(profile)).unwrap(),
                "2"
            );
        }

        for (profile, expected) in [
            ("collection-terminal", "HTTP 400"),
            ("collection-rate", "HTTP 429"),
        ] {
            let staging = staging_for(profile);
            let detail = download_instagram(
                &config,
                "https://www.instagram.com/stories/creator/",
                &staging,
                &profiles_for(profile, None),
                true,
            )
            .await
            .unwrap_err()
            .to_string();
            assert!(detail.contains(expected), "{detail}");
            if profile == "collection-rate" {
                assert!(detail.contains("temporarily limited"), "{detail}");
            }
            assert_eq!(
                std::fs::read_to_string(counter_root.join(profile)).unwrap(),
                "1"
            );
            for secret in ["private.example", "first-item.jpg", "second-item.jpg"] {
                assert!(!detail.contains(secret), "{detail}");
            }
        }

        let staging = staging_for("partial");
        let detail = download_instagram(
            &config,
            url,
            &staging,
            &profiles_for("partial", None),
            false,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(detail.starts_with(
            "Instagram media transfer, gallery-dl exit status 1, primary profile, HTTP 503 — "
        ));
        assert_eq!(
            std::fs::read_to_string(counter_root.join("partial")).unwrap(),
            "1"
        );
        assert_eq!(
            std::fs::read(staging.join("002.mp4.part")).unwrap(),
            b"partial"
        );

        let staging = staging_for("shared-budget");
        assert_eq!(
            download_instagram(
                &config,
                url,
                &staging,
                &profiles_for("primary-shared", Some("fallback-shared")),
                false,
            )
            .await
            .unwrap(),
            [staging.join("001.mp4")]
        );
        assert_eq!(
            std::fs::read_to_string(counter_root.join("primary-shared")).unwrap(),
            "2"
        );
        assert_eq!(
            std::fs::read_to_string(counter_root.join("fallback-shared")).unwrap(),
            "2"
        );
    }

    #[tokio::test]
    async fn instagram_session_recovery_uses_mock_python_and_stops_after_one_attempt() {
        use std::os::unix::fs::PermissionsExt;

        let fixture = tempfile::tempdir().unwrap();
        let temp = fixture.path();
        let worker = temp.join("gallery-session-fixture");
        std::fs::write(
            &worker,
            r#"#!/bin/sh
# The direct CLI is older. The separately configured recovery command can
# still receive the extractor directory and decide if its version supports it.
if [ "$#" -eq 1 ] && [ "$1" = --version ]; then printf '1.32.20\n'; exit 0; fi
for arg do
    [ "$arg" != --extractors ] || exit 43
done
for arg do
    case "$arg" in
        'chrome/instagram.com:/test/keyerror') echo "[instagram][error] An unexpected error occurred: KeyError - 'query'" >&2; exit 7 ;;
        'chrome/instagram.com:/test/authorization') echo '[instagram][error] AuthorizationError: insufficient privileges for private content' >&2; exit 1 ;;
        'chrome/instagram.com:/test/rate') echo '[instagram][error] HTTP 429: Too Many Requests' >&2; exit 1 ;;
        'chrome/instagram.com:/test/cdn-rate') printf '%s\n' "[downloader.http][warning] '429 ' for 'https://private.example/media' (1/1)" '[download][error] Failed to download synthetic.jpg' >&2; exit 4 ;;
        'chrome/instagram.com:/test/empty') exit 0 ;;
        'chrome/instagram.com:/test/story-login') echo '[instagram][error] Login required' >&2; exit 0 ;;
        'chrome/instagram.com:/test/login-rejected') echo '[instagram][error] Login required' >&2; exit 1 ;;
        'chrome/instagram.com:/test/fallback-login') echo '[instagram][error] Login required' >&2; exit 1 ;;
        'chrome/instagram.com:/test/fallback-ok') printf 'fallback' >001.jpg; exit 0 ;;
    esac
done
exit 2
"#,
        )
        .unwrap();
        std::fs::set_permissions(&worker, std::fs::Permissions::from_mode(0o700)).unwrap();
        let url = "https://www.instagram.com/p/Example/";

        let recovered_python = mock_instagram_session_python(
            temp,
            "python-recovered",
            20,
            "printf 'recovered' >\"$8/001.jpg\"; printf '{}\\n' >\"$8/001.jpg.json\"; exit 0",
        );
        let recovered_python_path = recovered_python.0.clone();
        let config_with = |python| {
            let mut config = AppConfig::for_test();
            config.tools.gallery_dl = worker.clone();
            config.tools.instagram_session_python = Some(python);
            config
        };
        let primary = |name: &str| BrowserProfile {
            cookies_from_browser: format!("chrome:/test/{name}"),
        };

        let recovered_staging = temp.join("recovered");
        std::fs::create_dir(&recovered_staging).unwrap();
        let recovered_profiles = InstagramProfiles {
            primary: primary("keyerror"),
            fallback: None,
        };
        assert_eq!(
            download_instagram(
                &config_with(recovered_python_path.clone()),
                url,
                &recovered_staging,
                &recovered_profiles,
                false,
            )
            .await
            .unwrap(),
            [recovered_staging.join("001.jpg")]
        );
        for (index, (url, story_collection)) in [
            ("https://www.instagram.com/reel/Example/", false),
            ("https://www.instagram.com/tv/Example/", false),
            ("https://www.instagram.com/stories/creator/123/", false),
            (
                "https://www.instagram.com/s/aGlnaGxpZ2h0OjEy?story_media_id=456",
                false,
            ),
            ("https://www.instagram.com/stories/creator/", true),
        ]
        .into_iter()
        .enumerate()
        {
            let staging = temp.join(format!("recovered-url-{index}"));
            std::fs::create_dir(&staging).unwrap();
            assert_eq!(
                download_instagram(
                    &config_with(recovered_python_path.clone()),
                    url,
                    &staging,
                    &recovered_profiles,
                    story_collection,
                )
                .await
                .unwrap(),
                [staging.join("001.jpg")],
                "{url}"
            );
        }
        assert_eq!(
            std::fs::read_to_string(recovered_python.1).unwrap(),
            "status:primary\nrestore:primary\n".repeat(6)
        );

        let readable_python = mock_instagram_session_python(
            temp,
            "python-readable",
            0,
            "printf 'unexpected restore' >\"$8/001.jpg\"; exit 0",
        );
        let keyerror_staging = temp.join("keyerror-readable");
        std::fs::create_dir(&keyerror_staging).unwrap();
        let error = download_instagram(
            &config_with(readable_python.0.clone()),
            url,
            &keyerror_staging,
            &InstagramProfiles {
                primary: primary("keyerror"),
                fallback: None,
            },
            false,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(error.contains("extractor KeyError"), "{error}");
        assert!(!error.contains("login check unavailable"), "{error}");
        assert_eq!(
            std::fs::read_to_string(&readable_python.1).unwrap(),
            "status:primary\n"
        );

        let authorization_staging = temp.join("authorization");
        std::fs::create_dir(&authorization_staging).unwrap();
        let error = download_instagram(
            &config_with(readable_python.0.clone()),
            url,
            &authorization_staging,
            &InstagramProfiles {
                primary: primary("authorization"),
                fallback: None,
            },
            false,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(
            !error.contains("Instagram rejected the saved login"),
            "{error}"
        );
        assert_eq!(
            std::fs::read_to_string(&readable_python.1).unwrap(),
            "status:primary\nstatus:primary\n"
        );

        let rate_python = mock_instagram_session_python(
            temp,
            "python-rate",
            20,
            "printf 'unexpected restore' >\"$8/001.jpg\"; exit 0",
        );
        for profile in ["rate", "cdn-rate"] {
            let rate_staging = temp.join(profile);
            std::fs::create_dir(&rate_staging).unwrap();
            let error = download_instagram(
                &config_with(rate_python.0.clone()),
                url,
                &rate_staging,
                &InstagramProfiles {
                    primary: primary(profile),
                    fallback: Some(primary("fallback-ok")),
                },
                false,
            )
            .await
            .unwrap_err()
            .to_string();
            assert!(error.contains("HTTP 429"), "{error}");
            assert!(error.contains("temporarily limited"), "{error}");
        }
        assert!(
            !rate_python.1.exists(),
            "rate limiting must not probe or restore"
        );

        let cdn_python = mock_instagram_session_python(
            temp,
            "python-cdn-failure",
            20,
            r#"printf '%s\n' "[downloader.http][warning] '503 Service Unavailable' for 'https://private.example/media?token=synthetic-secret' (1/1)" '[download][error] Failed to download synthetic.jpg' >&2; exit 4"#,
        );
        let cdn_staging = temp.join("cdn-recovery-failure");
        std::fs::create_dir(&cdn_staging).unwrap();
        let error = download_instagram(
            &config_with(cdn_python.0),
            url,
            &cdn_staging,
            &recovered_profiles,
            false,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(error.contains("Instagram media transfer"), "{error}");
        assert!(error.contains("HTTP 503"), "{error}");
        assert!(!error.contains("private.example"), "{error}");
        assert!(!error.contains("synthetic-secret"), "{error}");
        assert_eq!(
            std::fs::read_to_string(cdn_python.1).unwrap(),
            "status:primary\nrestore:primary\n"
        );

        let story_python = mock_instagram_session_python(
            temp,
            "python-story",
            20,
            "printf '%s\n' 'Instagram session recovery: no backup' >&2; exit 21",
        );
        let empty_staging = temp.join("empty-success");
        std::fs::create_dir(&empty_staging).unwrap();
        let error = download_instagram(
            &config_with(story_python.0.clone()),
            url,
            &empty_staging,
            &InstagramProfiles {
                primary: primary("empty"),
                fallback: None,
            },
            false,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(error.contains("exit status 0"), "{error}");
        assert!(
            !story_python.1.exists(),
            "generic empty success must not probe"
        );

        let story_url = "https://www.instagram.com/stories/creator/";
        let no_story_staging = temp.join("story-empty");
        std::fs::create_dir(&no_story_staging).unwrap();
        let error = download_instagram(
            &config_with(story_python.0.clone()),
            story_url,
            &no_story_staging,
            &InstagramProfiles {
                primary: primary("empty"),
                fallback: Some(primary("fallback-ok")),
            },
            true,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(error.contains("No active Instagram Stories"), "{error}");
        assert!(
            !story_python.1.exists(),
            "clean empty Stories must not probe or restore"
        );

        let story_staging = temp.join("story-empty-with-login-error");
        std::fs::create_dir(&story_staging).unwrap();
        assert_eq!(
            download_instagram(
                &config_with(story_python.0),
                story_url,
                &story_staging,
                &InstagramProfiles {
                    primary: primary("story-login"),
                    fallback: Some(primary("fallback-ok")),
                },
                true,
            )
            .await
            .unwrap(),
            [story_staging.join("001.jpg")]
        );
        assert_eq!(
            std::fs::read_to_string(story_python.1).unwrap(),
            "status:primary\nrestore:primary\n"
        );

        let failed_python = mock_instagram_session_python(
            temp,
            "python-overflow",
            20,
            "printf '%s' \"$TMPDIR\" >\"$8/../recovery-scratch-path\"; touch \"$TMPDIR/fixture-cookie-copy\"; head -c 131073 /dev/zero >&2; sleep 60",
        );
        let failed_staging = temp.join("failed-recovery");
        std::fs::create_dir(&failed_staging).unwrap();
        let error = download_instagram(
            &config_with(failed_python.0),
            url,
            &failed_staging,
            &recovered_profiles,
            false,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(error.contains("backup recovery unavailable"), "{error}");
        let scratch = std::fs::read_to_string(temp.join("recovery-scratch-path")).unwrap();
        assert!(!Path::new(&scratch).exists());

        let once_python = mock_instagram_session_python(
            temp,
            "python-once",
            20,
            "if [ \"$5\" = primary ]; then printf '%s\\n' 'Instagram session recovery: no backup' >&2; exit 20; fi; printf 'unexpected fallback restore' >\"$8/001.jpg\"; exit 0",
        );
        let once_staging = temp.join("one-recovery");
        std::fs::create_dir(&once_staging).unwrap();
        let error = download_instagram(
            &config_with(once_python.0),
            url,
            &once_staging,
            &InstagramProfiles {
                primary: primary("keyerror"),
                fallback: Some(primary("fallback-login")),
            },
            false,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(
            error.starts_with(
                "Instagram login is missing or expired; no backup; fallback also failed — "
            ),
            "{error}"
        );
        assert!(!error.contains("Instagram session recovery:"), "{error}");
        assert_eq!(
            std::fs::read_to_string(once_python.1).unwrap(),
            "status:primary\nrestore:primary\nstatus:fallback\n"
        );
        assert!(std::fs::read_dir(&once_staging).unwrap().next().is_none());
    }

    #[test]
    fn only_tagged_explicit_login_rejections_trigger_session_recovery() {
        assert!(provider_login_rejection(
            "[instagram][error] Login required to access this Story"
        ));
        assert!(provider_login_rejection(
            "[instagram][error] AuthRequired: authenticated cookies needed for private content"
        ));
        assert!(provider_login_rejection(
            "[instagram][error] Unauthorized logged out query: user session is missing"
        ));
        assert!(!provider_login_rejection(
            "[instagram][error] AuthorizationError: insufficient privileges for private content"
        ));
        assert!(!provider_login_rejection(
            "[download][error] login required: https://private.example/login_required"
        ));
        assert!(!provider_login_rejection(
            "[instagram][error] Permission denied: https://private.example/login_required"
        ));
        assert_eq!(
            instagram_recovery_issue("Instagram session recovery: backup has no usable login"),
            Some(InstagramRecoveryIssue::NoUsableLogin)
        );
        assert!(
            InstagramAuthSummary {
                diagnosis: InstagramAuthDiagnosis::LocalLogout,
                recovery_issue: Some(InstagramRecoveryIssue::NoUsableLogin),
            }
            .short_message()
            .encode_utf16()
            .count()
                < 96
        );
    }

    #[test]
    fn instagram_diagnostics_keep_provider_redirects_and_local_cookie_errors_distinct() {
        let logs = [
            (
                "[cookies][error] Failed to decrypt cookies\n[instagram][error] HTTP redirect to login page (https://private.example/secret)",
                InstagramWorkerStage::InstagramApi,
                WorkerIssue::InstagramRedirect("login"),
            ),
            (
                "[instagram][error] HTTP redirect to challenge page (https://private.example/secret)",
                InstagramWorkerStage::InstagramApi,
                WorkerIssue::InstagramRedirect("challenge"),
            ),
            (
                "[cookies][error] Failed to decrypt cookies\n[instagram][error] Operation failed",
                InstagramWorkerStage::GalleryDlRuntime,
                WorkerIssue::CookieError,
            ),
        ];
        for (stderr, stage, issue) in logs {
            let diagnostics = WorkerDiagnostics::parse(stderr, WorkerDiagnosticKind::Instagram);
            assert_eq!(diagnostics.stage, stage);
            assert_eq!(diagnostics.issue, issue);
            assert!(!diagnostics.provider_login_rejected);
            assert!(diagnostics.retry_reason.is_none());
        }
    }

    #[test]
    fn x_worker_http_diagnostics_distinguish_status_from_tweet_id() {
        let metadata_error = "error: [twitter] 123456789: unable to download json metadata: http error 503: service unavailable";
        assert_eq!(http_status(metadata_error), Some(503));
        assert_eq!(
            http_status("error: [twitter] 503: no video could be found"),
            None
        );
        let bad_certificate = "ERROR: [twitter] 123456789: Unable to download JSON metadata: [SSL: CERTIFICATE_VERIFY_FAILED] certificate verify failed";
        assert_eq!(
            WorkerDiagnostics::parse(bad_certificate, WorkerDiagnosticKind::General).issue,
            WorkerIssue::ConnectionError
        );
    }

    #[tokio::test]
    async fn x_worker_failure_includes_safe_http_context_only() {
        use std::os::unix::fs::PermissionsExt;

        let fixture = tempfile::tempdir().unwrap();
        let worker = fixture.path().join("yt-dlp-fixture");
        std::fs::write(
            &worker,
            r#"#!/bin/sh
echo 'ERROR: unable to download video data: HTTP Error 403: Forbidden https://private.example/raw?token=secret_token_123 account=@private_account' >&2
exit 23
"#,
        )
        .unwrap();
        std::fs::set_permissions(&worker, std::fs::Permissions::from_mode(0o700)).unwrap();

        let mut config = AppConfig::for_test();
        config.tools.yt_dlp = worker;
        let staging = fixture.path().join("staging");
        std::fs::create_dir(&staging).unwrap();
        let error = download(&config, "https://x.com/creator/status/123", &staging)
            .await
            .unwrap_err()
            .to_string();

        assert!(error.contains("Could not download this X video"));
        assert!(error.starts_with("yt-dlp exit status 23, HTTP 403 — "));
        for secret in ["secret_token_123", "private.example", "@private_account"] {
            assert!(!error.contains(secret));
        }
    }
}
