use bbdown_core::Input;
use serde::{Deserialize, Serialize};
use url::Url;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "provider", rename_all = "snake_case")]
pub enum JobRequest {
    Bilibili {
        url: String,
        selection: Option<BilibiliSelection>,
    },
    Youtube {
        url: String,
    },
    Social {
        url: String,
    },
    Pdf {
        url: String,
    },
    Html {
        url: String,
    },
    WeChatHtml {
        url: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
pub enum BilibiliSelection {
    Current,
    Latest,
    All,
    /// Download all season episodes without exact existing media matches.
    Missing,
    Page(u32),
    CurrentPage(u32),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RouteResult {
    Jobs(Vec<JobRequest>),
    Help,
    PdfUsage,
    HtmlUsage,
    StoryUsage,
    BilibiliAuth(BilibiliAuthCommand),
    BilibiliAuthUsage,
    UnsupportedLinks,
    Empty,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BilibiliAuthCommand {
    Login(BilibiliAuthLoginMode),
    Status,
    Logout,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BilibiliAuthLoginMode {
    Web,
    Tv,
    AccessKey,
}

impl JobRequest {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Bilibili { .. } => "Bilibili download",
            Self::Youtube { .. } => "YouTube download",
            Self::Social { .. } => "Social media download",
            Self::Pdf { .. } => "PDF capture",
            Self::Html { .. } => "HTML archive",
            Self::WeChatHtml { .. } => "WeChat HTML archive",
        }
    }

    pub fn is_document(&self) -> bool {
        matches!(
            self,
            Self::Pdf { .. } | Self::Html { .. } | Self::WeChatHtml { .. }
        )
    }

    pub fn is_pdf(&self) -> bool {
        matches!(self, Self::Pdf { .. })
    }

    pub fn is_wechat_html(&self) -> bool {
        matches!(self, Self::WeChatHtml { .. })
    }

    pub fn is_html_document(&self) -> bool {
        matches!(self, Self::Html { .. } | Self::WeChatHtml { .. })
    }

    pub fn requires_bilibili_selection(&self) -> bool {
        match self {
            Self::Bilibili { url, selection } => {
                selection.is_none() && bilibili_url_requires_selection(url)
            }
            Self::Youtube { .. }
            | Self::Social { .. }
            | Self::Pdf { .. }
            | Self::Html { .. }
            | Self::WeChatHtml { .. } => false,
        }
    }
}

pub fn route_message(text: &str, auto_pdf_domains: &[String]) -> RouteResult {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return RouteResult::Empty;
    }

    if is_help_command(trimmed) {
        return RouteResult::Help;
    }

    if let Some(args) = bbdown_command_args(trimmed) {
        let mut parts = args.split_whitespace();
        return match (parts.next(), parts.next()) {
            (Some("login"), mode) => match parse_bilibili_auth_login_mode(mode) {
                Some(mode) if parts.next().is_none() => {
                    RouteResult::BilibiliAuth(BilibiliAuthCommand::Login(mode))
                }
                _ => RouteResult::BilibiliAuthUsage,
            },
            (Some("status"), None) => RouteResult::BilibiliAuth(BilibiliAuthCommand::Status),
            (Some("logout"), None) => RouteResult::BilibiliAuth(BilibiliAuthCommand::Logout),
            _ => RouteResult::BilibiliAuthUsage,
        };
    }

    if let Some(args) = story_command_args(trimmed) {
        let mut parts = args.split_whitespace();
        return match (parts.next(), parts.next()) {
            (Some(target), None) => crate::social_media::canonicalize_story_target(target)
                .map(|url| RouteResult::Jobs(vec![JobRequest::Social { url }]))
                .unwrap_or(RouteResult::StoryUsage),
            _ => RouteResult::StoryUsage,
        };
    }

    if let Some(html_args) = html_command_args(trimmed) {
        return parse_single_http_url(html_args)
            .map(|url| RouteResult::Jobs(vec![JobRequest::Html { url }]))
            .unwrap_or(RouteResult::HtmlUsage);
    }

    if let Some(pdf_args) = pdf_command_args(trimmed) {
        let jobs: Vec<_> = extract_http_urls(pdf_args)
            .into_iter()
            .map(|url| JobRequest::Pdf { url })
            .collect();
        return if jobs.is_empty() {
            RouteResult::PdfUsage
        } else {
            RouteResult::Jobs(jobs)
        };
    }

    let urls = extract_http_urls(trimmed);
    let jobs: Vec<_> = urls
        .iter()
        .filter_map(|url| classify_url(url, auto_pdf_domains))
        .collect();

    if !jobs.is_empty() {
        RouteResult::Jobs(jobs)
    } else if urls.is_empty() {
        RouteResult::Empty
    } else {
        RouteResult::UnsupportedLinks
    }
}

fn parse_single_http_url(raw_url: &str) -> Option<String> {
    let raw_url = raw_url.trim();
    if raw_url
        .chars()
        .any(|character| character.is_whitespace() || character.is_control() || character == '\\')
    {
        return None;
    }
    let url = Url::parse(raw_url).ok()?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    Some(url.to_string())
}

pub fn extract_http_urls(text: &str) -> Vec<String> {
    let mut urls = Vec::new();
    let mut search_start = 0;

    while let Some(relative_start) = find_next_scheme(&text[search_start..]) {
        let start = search_start + relative_start;
        let end = find_url_end(text, start);
        let candidate = clean_url_candidate(&text[start..end]);

        if let Ok(parsed) = Url::parse(candidate)
            && matches!(parsed.scheme(), "http" | "https")
        {
            urls.push(parsed.to_string());
        }

        search_start = end;
    }

    urls
}

fn classify_url(raw_url: &str, auto_pdf_domains: &[String]) -> Option<JobRequest> {
    classify_bilibili_opus_url(raw_url)
        .or_else(|| classify_video_url(raw_url))
        .or_else(|| {
            crate::social_media::canonicalize_url(raw_url).map(|url| JobRequest::Social { url })
        })
        .or_else(|| classify_wechat_html_url(raw_url))
        .or_else(|| classify_auto_pdf_url(raw_url, auto_pdf_domains))
}

fn classify_wechat_html_url(raw_url: &str) -> Option<JobRequest> {
    let url = Url::parse(raw_url).ok()?;
    if url.scheme() != "https"
        || url.host_str() != Some("mp.weixin.qq.com")
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
        || !(url.path() == "/s"
            || url
                .path()
                .strip_prefix("/s/")
                .is_some_and(|article_id| !article_id.is_empty()))
    {
        return None;
    }

    Some(JobRequest::WeChatHtml {
        url: url.to_string(),
    })
}

fn parse_bilibili_auth_login_mode(mode: Option<&str>) -> Option<BilibiliAuthLoginMode> {
    match mode {
        None | Some("web") | Some("cookie") => Some(BilibiliAuthLoginMode::Web),
        Some("tv") => Some(BilibiliAuthLoginMode::Tv),
        Some("access-key" | "access_key" | "accesskey" | "intl" | "bstar") => {
            Some(BilibiliAuthLoginMode::AccessKey)
        }
        Some(_) => None,
    }
}

fn classify_bilibili_opus_url(raw_url: &str) -> Option<JobRequest> {
    let url = Url::parse(raw_url).ok()?;
    let host = url.host_str()?.to_ascii_lowercase();
    if !domain_or_subdomain(&host, "bilibili.com") {
        return None;
    }

    let mut segments = url.path_segments()?;
    if !is_bilibili_opus_path(&mut segments) {
        return None;
    }

    let opus_id = segments.next()?;
    if opus_id.is_empty() || !opus_id.chars().all(|ch| ch.is_ascii_digit()) {
        return None;
    }

    Some(JobRequest::Pdf {
        url: format!("https://www.bilibili.com/opus/{opus_id}"),
    })
}

fn classify_video_url(raw_url: &str) -> Option<JobRequest> {
    let url = Url::parse(raw_url).ok()?;
    let host = url.host_str()?.to_ascii_lowercase();

    if is_bilibili_short_link_url(&url)
        || is_bilibili_video_url(&host, &url)
        || is_bilibili_ugc_collection_url(raw_url)
    {
        Some(JobRequest::Bilibili {
            url: raw_url.to_string(),
            selection: bilibili_selection_from_url(raw_url),
        })
    } else if is_youtube_host(&host) {
        Some(JobRequest::Youtube {
            url: raw_url.to_string(),
        })
    } else {
        None
    }
}

pub(crate) fn is_bilibili_ugc_collection_url(raw_url: &str) -> bool {
    let Ok(url) = Url::parse(raw_url) else {
        return false;
    };
    let Some(host) = url.host_str().map(str::to_ascii_lowercase) else {
        return false;
    };
    if !domain_or_subdomain(&host, "bilibili.com") {
        return false;
    }

    matches!(
        Input::parse(raw_url),
        Ok(Input::CollectionList(_)
            | Input::SeriesList(_)
            | Input::SpaceCollectionList { .. }
            | Input::SpaceSeriesList { .. })
    )
}

pub(crate) fn bilibili_bvid_from_url(raw_url: &str) -> Option<String> {
    match Input::parse(raw_url).ok()? {
        Input::Bvid(bvid) => Some(bvid),
        _ => None,
    }
}

fn has_bilibili_opus_path(url: &Url) -> bool {
    url.path_segments()
        .is_some_and(|mut segments| is_bilibili_opus_path(&mut segments))
}

fn is_bilibili_video_url(host: &str, url: &Url) -> bool {
    if domain_or_subdomain(host, "bilibili.tv") {
        return is_bilibili_intl_video_url(url);
    }

    if !domain_or_subdomain(host, "bilibili.com") || has_bilibili_opus_path(url) {
        return false;
    }

    is_bilibili_standard_video_url(url)
        || url.path_segments().is_some_and(|mut segments| {
            matches!(
                (segments.next(), segments.next()),
                (Some("bangumi"), Some("play" | "media"))
            )
        })
}

fn is_bilibili_standard_video_url(url: &Url) -> bool {
    let Some(mut segments) = url.path_segments() else {
        return false;
    };
    matches!(
        (segments.next(), segments.next()),
        (Some("video"), Some(id)) if id.starts_with("BV") || id.starts_with("av")
    )
}

fn is_bilibili_intl_video_url(url: &Url) -> bool {
    let Some(mut segments) = url.path_segments() else {
        return false;
    };
    matches!(
        (segments.next(), segments.next(), segments.next(), segments.next()),
        (Some(_locale), Some("play"), Some(_season_id), Some(episode_id))
            if !episode_id.is_empty() && episode_id.chars().all(|ch| ch.is_ascii_digit())
    )
}

pub(crate) fn bilibili_selection_from_url(raw_url: &str) -> Option<BilibiliSelection> {
    let url = Url::parse(raw_url).ok()?;
    let host = url.host_str()?.to_ascii_lowercase();
    let is_short_link = is_bilibili_short_link_url(&url);
    if !is_short_link
        && (!domain_or_subdomain(&host, "bilibili.com") || !is_bilibili_standard_video_url(&url))
    {
        return None;
    }
    if !is_short_link && has_positive_episode_id(&url) {
        return None;
    }

    url.query_pairs()
        .find(|(name, _)| name == "p")
        .and_then(|(_, value)| value.parse::<u32>().ok())
        .filter(|page| *page > 0)
        .map(BilibiliSelection::Page)
}

pub(crate) fn is_bilibili_short_link(raw_url: &str) -> bool {
    Url::parse(raw_url).is_ok_and(|url| is_bilibili_short_link_url(&url))
}

pub(crate) fn is_bilibili_short_link_url(url: &Url) -> bool {
    matches!(url.scheme(), "http" | "https")
        && matches!(url.host_str(), Some("b23.tv" | "bili2233.cn"))
        && url.username().is_empty()
        && url.password().is_none()
}

fn has_positive_episode_id(url: &Url) -> bool {
    url.query_pairs().any(|(name, value)| {
        name == "ep_id" && value.parse::<u64>().is_ok_and(|episode_id| episode_id > 0)
    })
}

pub(crate) fn bilibili_url_ep_id_selects_episode(raw_url: &str) -> bool {
    let Ok(url) = Url::parse(raw_url) else {
        return false;
    };
    has_positive_episode_id(&url) && matches!(Input::parse(raw_url), Ok(Input::Episode(_)))
}

fn bilibili_url_requires_selection(raw_url: &str) -> bool {
    let Ok(url) = Url::parse(raw_url) else {
        return false;
    };
    let Some(host) = url.host_str().map(str::to_ascii_lowercase) else {
        return false;
    };
    if !domain_or_subdomain(&host, "bilibili.com") {
        return false;
    }
    if has_positive_episode_id(&url) {
        return false;
    }
    let Some(mut segments) = url.path_segments() else {
        return false;
    };
    match (segments.next(), segments.next(), segments.next()) {
        (Some("bangumi"), Some("play"), Some(id)) => id.starts_with("ss"),
        (Some("bangumi"), Some("media"), Some(id)) => id.starts_with("md"),
        _ => false,
    }
}

fn is_bilibili_opus_path<'a, I>(segments: &mut I) -> bool
where
    I: Iterator<Item = &'a str>,
{
    segments.next().is_some_and(|segment| segment == "opus")
}

fn classify_auto_pdf_url(raw_url: &str, auto_pdf_domains: &[String]) -> Option<JobRequest> {
    let url = Url::parse(raw_url).ok()?;
    let host = url.host_str()?.to_ascii_lowercase();
    let zhihu_related = domain_or_subdomain(&host, "zhihu.com");
    if zhihu_related && !is_recognized_zhihu_article_url(&url) {
        return None;
    }

    if auto_pdf_domains
        .iter()
        .any(|domain| domain_or_subdomain(&host, &domain.to_ascii_lowercase()))
    {
        Some(JobRequest::Pdf {
            // Keep the Python worker's URL classification aligned with the parsed
            // path and port used for the Zhihu auto-route decision.
            url: if zhihu_related {
                url.to_string()
            } else {
                raw_url.to_string()
            },
        })
    } else {
        None
    }
}

pub(crate) fn normalized_zhihu_pdf_url(url: &str) -> Option<Url> {
    Url::parse(url).ok().filter(is_recognized_zhihu_article_url)
}

pub(crate) fn canonical_zhihu_pdf_url(url: &str) -> Option<String> {
    let normalized = normalized_zhihu_pdf_url(url)?;
    let segments: Vec<_> = normalized
        .path_segments()?
        .filter(|segment| !segment.is_empty())
        .collect();
    match segments.as_slice() {
        ["p", post_id] => Some(format!(
            "https://zhuanlan.zhihu.com/p/{}",
            canonical_positive_id(post_id)?
        )),
        ["question", question_id, "answer", answer_id] => Some(format!(
            "https://www.zhihu.com/question/{}/answer/{}",
            canonical_positive_id(question_id)?,
            canonical_positive_id(answer_id)?
        )),
        _ => None,
    }
}

fn canonical_positive_id(value: &str) -> Option<String> {
    let parsed = value.parse::<i64>().ok()?;
    (parsed > 0).then(|| parsed.to_string())
}

fn is_recognized_zhihu_article_url(url: &Url) -> bool {
    if url.scheme() != "https"
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
        || !matches!(
            url.host_str(),
            Some("zhihu.com" | "www.zhihu.com" | "zhuanlan.zhihu.com")
        )
    {
        return false;
    }

    let Some(path) = url.path().strip_prefix('/') else {
        return false;
    };
    let mut segments: Vec<_> = path.split('/').collect();
    if segments.last() == Some(&"") {
        segments.pop();
    }

    match segments.as_slice() {
        ["p", id] | ["question", id] => is_positive_decimal_id(id),
        ["question", question_id, "answer", answer_id] => {
            is_positive_decimal_id(question_id) && is_positive_decimal_id(answer_id)
        }
        _ => false,
    }
}

fn is_positive_decimal_id(value: &str) -> bool {
    !value.is_empty()
        && value.bytes().all(|byte| byte.is_ascii_digit())
        && value.bytes().any(|byte| byte != b'0')
}

fn is_help_command(text: &str) -> bool {
    let first = text.split_whitespace().next();
    first == Some("/help") || first.is_some_and(|command| command.starts_with("/help@"))
}

fn pdf_command_args(text: &str) -> Option<&str> {
    let first = text.split_whitespace().next()?;
    if first == "/pdf" || first.starts_with("/pdf@") {
        Some(text[first.len()..].trim())
    } else {
        None
    }
}

fn html_command_args(text: &str) -> Option<&str> {
    let first = text.split_whitespace().next()?;
    if first == "/html" || first.starts_with("/html@") {
        Some(text[first.len()..].trim())
    } else {
        None
    }
}

fn story_command_args(text: &str) -> Option<&str> {
    let first = text.split_whitespace().next()?;
    if first == "/story" || first.starts_with("/story@") {
        Some(text[first.len()..].trim())
    } else {
        None
    }
}

fn bbdown_command_args(text: &str) -> Option<&str> {
    let first = text.split_whitespace().next()?;
    if first == "/bbdown" || first.starts_with("/bbdown@") {
        Some(text[first.len()..].trim())
    } else {
        None
    }
}

fn find_next_scheme(text: &str) -> Option<usize> {
    for (offset, _) in text.char_indices() {
        let rest = &text[offset..];
        if rest
            .get(..8)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("https://"))
            || rest
                .get(..7)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("http://"))
        {
            return Some(offset);
        }
    }
    None
}

fn find_url_end(text: &str, start: usize) -> usize {
    let mut ascii_bracket_stack = Vec::new();
    for (offset, ch) in text[start..].char_indices() {
        if is_url_boundary(ch) {
            return start + offset;
        }
        if let Some(closer) = matching_ascii_closer(ch) {
            ascii_bracket_stack.push(closer);
            continue;
        }
        if is_ascii_closer(ch) {
            if ascii_bracket_stack
                .last()
                .is_some_and(|closer| *closer == ch)
            {
                ascii_bracket_stack.pop();
            } else {
                return start + offset;
            }
        }
    }

    text.len()
}

fn is_url_boundary(ch: char) -> bool {
    ch.is_whitespace() || ch.is_control() || is_cjk_punctuation(ch) || is_quote_boundary(ch)
}

fn matching_ascii_closer(ch: char) -> Option<char> {
    match ch {
        '(' => Some(')'),
        '[' => Some(']'),
        '{' => Some('}'),
        '<' => Some('>'),
        _ => None,
    }
}

fn is_ascii_closer(ch: char) -> bool {
    matches!(ch, ')' | ']' | '}' | '>')
}

fn is_quote_boundary(ch: char) -> bool {
    matches!(
        ch,
        '"' | '\'' | '\u{2018}' | '\u{2019}' | '\u{201c}' | '\u{201d}'
    )
}

fn clean_url_candidate(candidate: &str) -> &str {
    candidate.trim_end_matches(is_trailing_punctuation)
}

fn is_trailing_punctuation(ch: char) -> bool {
    matches!(ch, '.' | ',' | '!' | '?' | ';' | ':') || is_cjk_punctuation(ch)
}

fn is_cjk_punctuation(ch: char) -> bool {
    matches!(
        ch,
        '\u{3002}'
            | '\u{ff0c}'
            | '\u{ff01}'
            | '\u{ff1f}'
            | '\u{ff1b}'
            | '\u{ff1a}'
            | '\u{3001}'
            | '\u{ff08}'
            | '\u{ff09}'
            | '\u{ff3b}'
            | '\u{ff3d}'
            | '\u{ff5b}'
            | '\u{ff5d}'
            | '\u{3008}'
            | '\u{3009}'
            | '\u{300a}'
            | '\u{300b}'
            | '\u{300c}'
            | '\u{300d}'
            | '\u{300e}'
            | '\u{300f}'
            | '\u{3010}'
            | '\u{3011}'
            | '\u{3014}'
            | '\u{3015}'
    )
}

fn domain_or_subdomain(host: &str, domain: &str) -> bool {
    host == domain
        || host
            .strip_suffix(domain)
            .is_some_and(|prefix| prefix.ends_with('.'))
}

fn is_youtube_host(host: &str) -> bool {
    host == "youtu.be"
        || domain_or_subdomain(host, "youtube.com")
        || domain_or_subdomain(host, "youtube-nocookie.com")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn auto_pdf_domains() -> Vec<String> {
        vec!["mp.weixin.qq.com".to_string(), "zhihu.com".to_string()]
    }

    #[test]
    fn routes_canonical_social_urls_before_auto_pdf() {
        let input = "https://x.com/testcreator/status/12345?utm_source=tracking";
        let mut auto_pdf = auto_pdf_domains();
        auto_pdf.push("x.com".to_string());
        let canonical = crate::social_media::canonicalize_url(input)
            .expect("synthetic X status URL should be supported");

        assert_eq!(
            route_message(input, &auto_pdf),
            RouteResult::Jobs(vec![JobRequest::Social { url: canonical }])
        );
    }

    #[test]
    fn routes_bilibili_domains() {
        assert_eq!(
            route_message("https://www.bilibili.com/video/BV123", &auto_pdf_domains()),
            RouteResult::Jobs(vec![JobRequest::Bilibili {
                url: "https://www.bilibili.com/video/BV123".to_string(),
                selection: None
            }])
        );
        assert_eq!(
            route_message("https://b23.tv/abc", &auto_pdf_domains()),
            RouteResult::Jobs(vec![JobRequest::Bilibili {
                url: "https://b23.tv/abc".to_string(),
                selection: None
            }])
        );
        assert_eq!(
            route_message(
                "https://www.bilibili.com/bangumi/play/ep123456",
                &auto_pdf_domains()
            ),
            RouteResult::Jobs(vec![JobRequest::Bilibili {
                url: "https://www.bilibili.com/bangumi/play/ep123456".to_string(),
                selection: None
            }])
        );
    }

    #[test]
    fn routes_direct_bilibili_ugc_collection_links() {
        for input in [
            "https://space.bilibili.com/210798/channel/collectiondetail?sid=167822",
            "https://space.bilibili.com/210798/lists/167822?type=series",
            "https://www.bilibili.com/list/210798?sid=167822",
            "https://www.bilibili.com/list/210798?sid=167822&type=series",
            "https://www.bilibili.com/medialist/play?business=space_collection&business_id=167822",
        ] {
            assert!(matches!(
                route_message(input, &auto_pdf_domains()),
                RouteResult::Jobs(jobs)
                    if matches!(jobs.as_slice(), [JobRequest::Bilibili { url, selection: None }] if url == input)
            ));
            assert!(is_bilibili_ugc_collection_url(input));
        }
        assert!(!is_bilibili_ugc_collection_url(
            "https://www.bilibili.com/video/BV12TRrBcEP8"
        ));
        assert!(!is_bilibili_ugc_collection_url(
            "https://www.example.com/list/210798?sid=167822"
        ));
    }

    #[test]
    fn extracts_bvid_only_from_bilibili_video_inputs() {
        assert_eq!(
            bilibili_bvid_from_url("https://www.bilibili.com/video/BV12TRrBcEP8/?p=2"),
            Some("BV12TRrBcEP8".to_string())
        );
        assert_eq!(
            bilibili_bvid_from_url(
                "https://space.bilibili.com/210798/channel/collectiondetail?sid=167822"
            ),
            None
        );
    }

    #[test]
    fn preserves_bilibili_video_page_selection() {
        assert_eq!(
            route_message(
                "https://www.bilibili.com/video/BV12TRrBcEP8/?p=2&share_source=copy_web",
                &auto_pdf_domains()
            ),
            RouteResult::Jobs(vec![JobRequest::Bilibili {
                url: "https://www.bilibili.com/video/BV12TRrBcEP8/?p=2&share_source=copy_web"
                    .to_string(),
                selection: Some(BilibiliSelection::Page(2)),
            }])
        );
        assert_eq!(
            route_message("https://b23.tv/abc?p=3", &auto_pdf_domains()),
            RouteResult::Jobs(vec![JobRequest::Bilibili {
                url: "https://b23.tv/abc?p=3".to_string(),
                selection: Some(BilibiliSelection::Page(3)),
            }])
        );
        assert_eq!(
            bilibili_selection_from_url("https://www.bilibili.com/video/BV12TRrBcEP8/?p=0"),
            None
        );
        assert_eq!(
            bilibili_selection_from_url("https://www.bilibili.com/video/BV12TRrBcEP8/?p=invalid"),
            None
        );
        assert_eq!(
            bilibili_selection_from_url(
                "https://www.bilibili.com/video/BV12TRrBcEP8/?ep_id=456&p=2"
            ),
            None
        );
        assert_eq!(
            bilibili_selection_from_url("https://b23.tv/abc?ep_id=456&p=3"),
            Some(BilibiliSelection::Page(3))
        );
        assert_eq!(
            bilibili_selection_from_url(
                "https://www.bilibili.com/video/BV12TRrBcEP8/?ep_id=invalid&p=2"
            ),
            Some(BilibiliSelection::Page(2))
        );
        assert!(bilibili_url_ep_id_selects_episode(
            "https://www.bilibili.com/video/BV12TRrBcEP8/?ep_id=456&p=2"
        ));
        assert!(!bilibili_url_ep_id_selects_episode(
            "https://space.bilibili.com/123?ep_id=456"
        ));
        assert!(!bilibili_url_ep_id_selects_episode(
            "https://www.bilibili.com/account/dynamic?ep_id=456"
        ));
        assert!(!bilibili_url_ep_id_selects_episode(
            "https://b23.tv/abc?ep_id=456"
        ));
        assert!(!is_bilibili_short_link("https://user:pass@b23.tv/abc"));
    }

    #[test]
    fn routes_bilibili_alternate_short_domain_with_page_selection() {
        let link = "https://bili2233.cn/abc?p=3";
        assert_eq!(
            route_message(link, &auto_pdf_domains()),
            RouteResult::Jobs(vec![JobRequest::Bilibili {
                url: link.to_string(),
                selection: Some(BilibiliSelection::Page(3)),
            }])
        );

        for link in [
            "https://bili2233.cn.example.com/abc",
            "https://sub.bili2233.cn/abc",
            "https://user:pass@bili2233.cn/abc",
            "https://bili2233.cn@example.com/abc",
        ] {
            assert_eq!(
                route_message(link, &auto_pdf_domains()),
                RouteResult::UnsupportedLinks
            );
        }
    }

    #[test]
    fn routes_bilibili_season_media_and_intl() {
        assert_eq!(
            route_message(
                "https://www.bilibili.com/bangumi/play/ss12345",
                &auto_pdf_domains()
            ),
            RouteResult::Jobs(vec![JobRequest::Bilibili {
                url: "https://www.bilibili.com/bangumi/play/ss12345".to_string(),
                selection: None
            }])
        );
        assert_eq!(
            route_message(
                "https://www.bilibili.com/bangumi/media/md12345",
                &auto_pdf_domains()
            ),
            RouteResult::Jobs(vec![JobRequest::Bilibili {
                url: "https://www.bilibili.com/bangumi/media/md12345".to_string(),
                selection: None
            }])
        );
        assert_eq!(
            route_message(
                "https://www.bilibili.tv/en/play/123/456",
                &auto_pdf_domains()
            ),
            RouteResult::Jobs(vec![JobRequest::Bilibili {
                url: "https://www.bilibili.tv/en/play/123/456".to_string(),
                selection: None
            }])
        );
    }

    #[test]
    fn requires_selection_for_bilibili_season_and_media_links() {
        assert!(
            JobRequest::Bilibili {
                url: "https://www.bilibili.com/bangumi/play/ss12345".to_string(),
                selection: None
            }
            .requires_bilibili_selection()
        );
        assert!(
            JobRequest::Bilibili {
                url: "https://www.bilibili.com/bangumi/media/md12345".to_string(),
                selection: None
            }
            .requires_bilibili_selection()
        );
        assert!(
            !JobRequest::Bilibili {
                url: "https://www.bilibili.com/bangumi/play/ep12345".to_string(),
                selection: None
            }
            .requires_bilibili_selection()
        );
        assert!(
            !JobRequest::Bilibili {
                url: "https://www.bilibili.com/bangumi/play/ss12345".to_string(),
                selection: Some(BilibiliSelection::Latest)
            }
            .requires_bilibili_selection()
        );
        assert!(
            !JobRequest::Bilibili {
                url: "https://www.bilibili.com/bangumi/play/ss12345?ep_id=456".to_string(),
                selection: None,
            }
            .requires_bilibili_selection()
        );
        assert!(
            !JobRequest::Bilibili {
                url: "https://www.bilibili.com/bangumi/media/md12345?ep_id=456".to_string(),
                selection: None,
            }
            .requires_bilibili_selection()
        );
        assert!(
            JobRequest::Bilibili {
                url: "https://www.bilibili.com/bangumi/play/ss12345?ep_id=invalid".to_string(),
                selection: None,
            }
            .requires_bilibili_selection()
        );
    }

    #[test]
    fn routes_non_video_bilibili_to_auto_pdf_or_unsupported() {
        assert_eq!(
            route_message(
                "https://www.bilibili.com/read/cv123",
                &["bilibili.com".to_string()]
            ),
            RouteResult::Jobs(vec![JobRequest::Pdf {
                url: "https://www.bilibili.com/read/cv123".to_string()
            }])
        );
        assert_eq!(
            route_message("https://space.bilibili.com/123", &auto_pdf_domains()),
            RouteResult::UnsupportedLinks
        );
    }

    #[test]
    fn routes_bilibili_with_non_url_prefix() {
        assert_eq!(
            route_message(
                "Title https://www.bilibili.com/video/BV12TRrBcEP8/?share_source=copy_web&vd_source=abc",
                &auto_pdf_domains()
            ),
            RouteResult::Jobs(vec![JobRequest::Bilibili {
                url: "https://www.bilibili.com/video/BV12TRrBcEP8/?share_source=copy_web&vd_source=abc".to_string(),
                selection: None
            }])
        );
    }

    #[test]
    fn routes_bilibili_opus_as_canonical_pdf() {
        assert_eq!(
            route_message(
                "https://m.bilibili.com/opus/1206098216310800386?from_spmid=united.player-video-detail.0.0&share_source=COPY",
                &auto_pdf_domains()
            ),
            RouteResult::Jobs(vec![JobRequest::Pdf {
                url: "https://www.bilibili.com/opus/1206098216310800386".to_string()
            }])
        );
        assert_eq!(
            route_message(
                "https://www.bilibili.com/opus/1206098216310800386?spmid=dt.opus-detail.0.0#reply",
                &auto_pdf_domains()
            ),
            RouteResult::Jobs(vec![JobRequest::Pdf {
                url: "https://www.bilibili.com/opus/1206098216310800386".to_string()
            }])
        );
    }

    #[test]
    fn leaves_malformed_bilibili_opus_unsupported() {
        assert_eq!(
            route_message(
                "https://www.bilibili.com/opus/not-a-number",
                &auto_pdf_domains()
            ),
            RouteResult::UnsupportedLinks
        );
    }

    #[test]
    fn routes_youtube_domains() {
        for input in [
            "https://youtube.com/watch?v=abc",
            "https://www.youtube.com/watch?v=abc",
            "https://m.youtube.com/watch?v=abc",
            "https://music.youtube.com/watch?v=abc",
            "https://youtu.be/abc",
            "https://www.youtube-nocookie.com/embed/abc",
        ] {
            assert!(matches!(
                route_message(input, &auto_pdf_domains()),
                RouteResult::Jobs(jobs) if matches!(jobs.as_slice(), [JobRequest::Youtube { .. }])
            ));
        }
    }

    #[test]
    fn keeps_youtube_timestamp_query() {
        assert_eq!(
            route_message(
                "Watch https://www.youtube.com/watch?v=PHH1wTDF-1M&t=47s",
                &auto_pdf_domains()
            ),
            RouteResult::Jobs(vec![JobRequest::Youtube {
                url: "https://www.youtube.com/watch?v=PHH1wTDF-1M&t=47s".to_string()
            }])
        );
    }

    #[test]
    fn story_command_routes_the_account_story_list_without_changing_avatar_links() {
        let profile = "https://www.instagram.com/creator.example/?igsh=tracking";
        let stories = "https://www.instagram.com/stories/creator.example/";
        for command in ["/story", "/story@DownloaderBot"] {
            assert_eq!(
                route_message(&format!("{command} {profile}"), &auto_pdf_domains()),
                RouteResult::Jobs(vec![JobRequest::Social {
                    url: stories.into()
                }])
            );
        }
        for command in ["/story", "/story@DownloaderBot"] {
            assert_eq!(
                route_message(&format!("{command} creator.example"), &auto_pdf_domains()),
                RouteResult::Jobs(vec![JobRequest::Social {
                    url: stories.into()
                }])
            );
        }
        assert_eq!(
            route_message(profile, &auto_pdf_domains()),
            RouteResult::Jobs(vec![JobRequest::Social {
                url: "https://www.instagram.com/creator.example/avatar/".into(),
            }])
        );
        assert_eq!(
            route_message(stories, &auto_pdf_domains()),
            RouteResult::UnsupportedLinks
        );
    }

    #[test]
    fn story_command_requires_one_instagram_homepage() {
        for input in [
            "/story",
            "/story @creator",
            "/story .",
            "/story ..",
            "/story creator/avatar",
            "/story creator\\avatar",
            "/story accounts",
            "/story https://instagram.com/creator/ extra",
            "/story creator.example extra",
            "/story ftp://instagram.com/creator/",
            "/story 测试",
            "/story https://instagram.com/creator/ https://instagram.com/other/",
            "/story https://notinstagram.com/creator/",
            "/story https://instagram.com/accounts/",
            "/story https://instagram.com/p/ABC/",
            "/story https://instagram.com/creator/avatar/",
            "/story https://instagram.com/stories/creator/123/",
            "/story https://example.com/creator",
        ] {
            assert_eq!(
                route_message(input, &["example.com".into()]),
                RouteResult::StoryUsage,
                "{input}"
            );
        }
    }

    #[test]
    fn routes_pdf_command_and_auto_domain() {
        assert_eq!(
            route_message("/pdf https://example.com/article", &auto_pdf_domains()),
            RouteResult::Jobs(vec![JobRequest::Pdf {
                url: "https://example.com/article".to_string()
            }])
        );
        assert_eq!(
            route_message("/pdf", &auto_pdf_domains()),
            RouteResult::PdfUsage
        );
        assert_eq!(
            route_message(
                "https://mp.weixin.qq.com/s?__biz=abc&mid=1&idx=1#rd",
                &auto_pdf_domains()
            ),
            RouteResult::Jobs(vec![JobRequest::WeChatHtml {
                url: "https://mp.weixin.qq.com/s?__biz=abc&mid=1&idx=1#rd".to_string()
            }])
        );
    }

    #[test]
    fn routes_explicit_html_command_to_one_http_url() {
        for command in ["/html", "/html@DownloaderBot"] {
            assert_eq!(
                route_message(
                    &format!("{command} https://example.com/article?ref=chat"),
                    &auto_pdf_domains()
                ),
                RouteResult::Jobs(vec![JobRequest::Html {
                    url: "https://example.com/article?ref=chat".to_string(),
                }])
            );
        }

        assert_eq!(
            route_message("/html http://example.com/article", &auto_pdf_domains()),
            RouteResult::Jobs(vec![JobRequest::Html {
                url: "http://example.com/article".to_string(),
            }])
        );
    }

    #[test]
    fn explicit_html_command_requires_one_http_url_without_credentials() {
        for input in [
            "/html",
            "/html example.com/article",
            "/html ftp://example.com/article",
            "/html https://example.com/article https://example.org/other",
            "/html https://example.test/a https://another.test/b",
            "/html https://user:secret@example.com/article",
        ] {
            assert_eq!(
                route_message(input, &auto_pdf_domains()),
                RouteResult::HtmlUsage,
                "{input}"
            );
        }
    }

    #[test]
    fn routes_only_https_wechat_articles_to_html_and_keeps_pdf_override() {
        for input in [
            "https://mp.weixin.qq.com/s?__biz=abc&mid=1&idx=1#rd",
            "https://mp.weixin.qq.com/s/article-id?__biz=abc&mid=1",
        ] {
            assert_eq!(
                route_message(input, &auto_pdf_domains()),
                RouteResult::Jobs(vec![JobRequest::WeChatHtml {
                    url: Url::parse(input).unwrap().to_string(),
                }]),
                "{input}"
            );
        }

        assert_eq!(
            route_message(
                "/pdf https://mp.weixin.qq.com/s?__biz=abc&mid=1&idx=1#rd",
                &auto_pdf_domains()
            ),
            RouteResult::Jobs(vec![JobRequest::Pdf {
                url: "https://mp.weixin.qq.com/s?__biz=abc&mid=1&idx=1#rd".to_string(),
            }])
        );

        for input in [
            "https://mp.weixin.qq.com/profile",
            "https://mp.weixin.qq.com/s2/article-id",
            "https://mp.weixin.qq.com/s/",
            "https://mp.weixin.qq.com.evil.example/s/article-id",
            "https://sub.mp.weixin.qq.com/s/article-id",
            "http://mp.weixin.qq.com/s/article-id",
            "https://user@mp.weixin.qq.com/s/article-id",
            "https://mp.weixin.qq.com:444/s/article-id",
        ] {
            assert!(
                !matches!(
                    route_message(input, &[]),
                    RouteResult::Jobs(jobs) if jobs.iter().any(JobRequest::is_wechat_html)
                ),
                "{input}"
            );
        }
    }

    #[test]
    fn routes_only_recognized_zhihu_articles_to_auto_pdf() {
        let eligible = [
            "https://zhihu.com/p/123",
            "https://zhihu.com:443/p/123",
            "https://www.zhihu.com/question/123/",
            "https://zhuanlan.zhihu.com/p/456?utm_source=chat",
            "https://www.zhihu.com/question/123/answer/456?share=1",
            "https://www.zhihu.com/old/../question/123",
        ];
        for input in eligible {
            assert_eq!(
                route_message(input, &auto_pdf_domains()),
                RouteResult::Jobs(vec![JobRequest::Pdf {
                    url: Url::parse(input).unwrap().to_string()
                }]),
                "{input}"
            );
        }

        assert_eq!(
            route_message(
                "https://www.zhihu.com/question/123",
                &["mp.weixin.qq.com".into()]
            ),
            RouteResult::UnsupportedLinks,
            "removing zhihu.com from auto_domains disables its automatic PDF route"
        );
    }

    #[test]
    fn canonicalizes_zhihu_local_resolution_urls_without_tracking_parameters() {
        for (input, expected) in [
            (
                "https://zhihu.com/p/000123?utm_source=chat#section",
                "https://zhuanlan.zhihu.com/p/123",
            ),
            (
                "https://www.zhihu.com/question/00123/answer/000456?share=1",
                "https://www.zhihu.com/question/123/answer/456",
            ),
        ] {
            assert_eq!(canonical_zhihu_pdf_url(input).as_deref(), Some(expected));
        }
        assert_eq!(
            canonical_zhihu_pdf_url("https://www.zhihu.com/question/123"),
            None,
            "question-only URLs remain on the existing capture path"
        );
        assert_eq!(
            canonical_zhihu_pdf_url("https://zhuanlan.zhihu.com/p/9223372036854775808"),
            None,
            "bridge identifiers must fit a positive signed 64-bit integer"
        );
        assert_eq!(
            canonical_zhihu_pdf_url("https://www.zhihu.com/signin"),
            None
        );
    }

    #[test]
    fn rejects_unrecognized_zhihu_auto_pdf_urls_but_keeps_explicit_pdf() {
        let invalid = [
            "http://www.zhihu.com/question/123",
            "https://foo.zhihu.com/p/123",
            "https://zhihu.com.evil.example/p/123",
            "https://www.zhihu.com:444/question/123",
            "https://user@www.zhihu.com/question/123",
            "https://www.zhihu.com/signin",
            "https://www.zhihu.com/people/alice",
            "https://www.zhihu.com/account/unhuman",
            "https://www.zhihu.com/question/0",
            "https://www.zhihu.com/question/123/answer/0",
            "https://www.zhihu.com/question/123/answer/456/extra",
            "https://zhuanlan.zhihu.com/p/not-a-number",
        ];

        for input in invalid {
            assert_eq!(
                route_message(input, &auto_pdf_domains()),
                RouteResult::UnsupportedLinks,
                "{input}"
            );
        }

        assert_eq!(
            route_message("/pdf https://www.zhihu.com/signin", &auto_pdf_domains()),
            RouteResult::Jobs(vec![JobRequest::Pdf {
                url: "https://www.zhihu.com/signin".to_string()
            }])
        );
    }

    #[test]
    fn routes_help_command() {
        assert_eq!(
            route_message("/help", &auto_pdf_domains()),
            RouteResult::Help
        );
        assert_eq!(
            route_message("/help@DownloaderBot", &auto_pdf_domains()),
            RouteResult::Help
        );
        assert_eq!(
            route_message("/help anything", &auto_pdf_domains()),
            RouteResult::Help
        );
    }

    #[test]
    fn routes_bbdown_auth_commands() {
        assert_eq!(
            route_message("/bbdown login", &auto_pdf_domains()),
            RouteResult::BilibiliAuth(BilibiliAuthCommand::Login(BilibiliAuthLoginMode::Web))
        );
        assert_eq!(
            route_message("/bbdown login web", &auto_pdf_domains()),
            RouteResult::BilibiliAuth(BilibiliAuthCommand::Login(BilibiliAuthLoginMode::Web))
        );
        assert_eq!(
            route_message("/bbdown login tv", &auto_pdf_domains()),
            RouteResult::BilibiliAuth(BilibiliAuthCommand::Login(BilibiliAuthLoginMode::Tv))
        );
        assert_eq!(
            route_message("/bbdown login access-key", &auto_pdf_domains()),
            RouteResult::BilibiliAuth(BilibiliAuthCommand::Login(BilibiliAuthLoginMode::AccessKey))
        );
        assert_eq!(
            route_message("/bbdown login intl", &auto_pdf_domains()),
            RouteResult::BilibiliAuth(BilibiliAuthCommand::Login(BilibiliAuthLoginMode::AccessKey))
        );
        assert_eq!(
            route_message("/bbdown status", &auto_pdf_domains()),
            RouteResult::BilibiliAuth(BilibiliAuthCommand::Status)
        );
        assert_eq!(
            route_message("/bbdown logout", &auto_pdf_domains()),
            RouteResult::BilibiliAuth(BilibiliAuthCommand::Logout)
        );
        assert_eq!(
            route_message("/bbdown@DownloaderBot status", &auto_pdf_domains()),
            RouteResult::BilibiliAuth(BilibiliAuthCommand::Status)
        );
    }

    #[test]
    fn routes_bbdown_auth_usage() {
        assert_eq!(
            route_message("/bbdown", &auto_pdf_domains()),
            RouteResult::BilibiliAuthUsage
        );
        assert_eq!(
            route_message("/bbdown status extra", &auto_pdf_domains()),
            RouteResult::BilibiliAuthUsage
        );
        assert_eq!(
            route_message("/bbdown login unknown", &auto_pdf_domains()),
            RouteResult::BilibiliAuthUsage
        );
        assert_eq!(
            route_message("/bbdown login web extra", &auto_pdf_domains()),
            RouteResult::BilibiliAuthUsage
        );
        assert_eq!(
            route_message("/bbdown unknown", &auto_pdf_domains()),
            RouteResult::BilibiliAuthUsage
        );
    }

    #[test]
    fn leaves_non_whitelisted_web_urls_unsupported() {
        assert_eq!(
            route_message("https://example.com/article", &auto_pdf_domains()),
            RouteResult::UnsupportedLinks
        );
    }

    #[test]
    fn extracts_urls_with_common_wrapping_punctuation() {
        assert_eq!(
            extract_http_urls("read this: <https://example.com/a?b=1>."),
            vec!["https://example.com/a?b=1".to_string()]
        );
    }

    #[test]
    fn extracts_multiple_urls_from_free_text() {
        assert_eq!(
            extract_http_urls(
                "A: https://example.com/a, B: (https://www.youtube.com/watch?v=abc)."
            ),
            vec![
                "https://example.com/a".to_string(),
                "https://www.youtube.com/watch?v=abc".to_string()
            ]
        );
    }

    #[test]
    fn stops_urls_at_cjk_punctuation_without_spaces() {
        assert_eq!(
            extract_http_urls(
                "https://youtu.be/abc\u{ff0c}caption https://example.com/a\u{3002}title"
            ),
            vec![
                "https://youtu.be/abc".to_string(),
                "https://example.com/a".to_string()
            ]
        );
    }

    #[test]
    fn keeps_ascii_punctuation_inside_urls() {
        assert_eq!(
            extract_http_urls("/pdf https://example.com/a(b)/c"),
            vec!["https://example.com/a(b)/c".to_string()]
        );
    }

    #[test]
    fn stops_at_unmatched_ascii_closing_wrapper() {
        assert_eq!(
            extract_http_urls(
                "(https://mp.weixin.qq.com/s?x=1)title (https://youtu.be/abc)caption"
            ),
            vec![
                "https://mp.weixin.qq.com/s?x=1".to_string(),
                "https://youtu.be/abc".to_string()
            ]
        );
    }

    #[test]
    fn keeps_balanced_ascii_parentheses_inside_wrapped_urls() {
        assert_eq!(
            extract_http_urls("(https://example.com/a(b)/c)title"),
            vec!["https://example.com/a(b)/c".to_string()]
        );
    }

    #[test]
    fn keeps_balanced_ascii_parentheses_at_url_end() {
        assert_eq!(
            extract_http_urls("https://en.wikipedia.org/wiki/Foo_(bar),"),
            vec!["https://en.wikipedia.org/wiki/Foo_(bar)".to_string()]
        );
    }

    #[test]
    fn handles_fullwidth_wrapped_urls_without_spaces() {
        assert_eq!(
            extract_http_urls(
                "\u{ff08}https://mp.weixin.qq.com/s?x=1\u{ff09}title https://youtu.be/abc\u{ff09}"
            ),
            vec![
                "https://mp.weixin.qq.com/s?x=1".to_string(),
                "https://youtu.be/abc".to_string()
            ]
        );
    }

    #[test]
    fn extracts_urls_with_case_insensitive_schemes() {
        assert_eq!(
            extract_http_urls("/pdf HTTPS://example.com HTTP://youtu.be/abc"),
            vec![
                "https://example.com/".to_string(),
                "http://youtu.be/abc".to_string()
            ]
        );
    }

    #[test]
    fn stops_quoted_urls_before_caption_without_spaces() {
        assert_eq!(
            extract_http_urls(
                "\u{201c}https://youtu.be/abc\u{201d}caption \"https://mp.weixin.qq.com/s?x=1\"title"
            ),
            vec![
                "https://youtu.be/abc".to_string(),
                "https://mp.weixin.qq.com/s?x=1".to_string()
            ]
        );
    }
}
