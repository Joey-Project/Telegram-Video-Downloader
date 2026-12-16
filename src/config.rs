use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::{env, fmt, fs};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
#[cfg(any(target_os = "macos", target_os = "ios"))]
use unicode_normalization::UnicodeNormalization;

use crate::bilibili_auth::{
    auth_mutation_control_paths, ensure_auth_state_path_has_no_symlink_components,
};
use crate::file_provider::classify_deadlock_error;

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct AppConfig {
    pub telegram: TelegramConfig,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cloud: Option<CloudConfig>,
    #[serde(default)]
    pub downloads: DownloadsConfig,
    #[serde(default)]
    pub tools: ToolsConfig,
    #[serde(default)]
    pub pdf: PdfConfig,
    #[serde(default)]
    pub video: VideoConfig,
    #[serde(default)]
    pub bilibili: BilibiliConfig,
    #[serde(default)]
    pub bot: BotConfig,
    #[serde(default)]
    pub music: crate::music_types::MusicSettings,
    #[serde(default)]
    pub torrent: crate::torrent_types::TorrentSettings,
    #[serde(skip)]
    project_dir: PathBuf,
    #[serde(skip)]
    config_file: Option<PathBuf>,
    /// Runtime-only shared storage root for a selected video library. `video_dir` remains the
    /// final output directory (which may include a category); staging and publication locks
    /// stay rooted at the library root.
    #[serde(skip)]
    video_storage_root: Option<PathBuf>,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct CloudConfig {
    pub worker_url: String,
    #[serde(default, skip_serializing)]
    pub shared_secret: Option<String>,
    #[serde(default = "default_cloud_fallback_poll_seconds")]
    pub fallback_poll_seconds: u64,
}

impl fmt::Debug for CloudConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CloudConfig")
            .field("worker_url", &self.worker_url)
            .field(
                "shared_secret",
                &self.shared_secret.as_ref().map(|_| "<redacted>"),
            )
            .field("fallback_poll_seconds", &self.fallback_poll_seconds)
            .finish()
    }
}

impl CloudConfig {
    pub fn resolved_shared_secret(&self) -> Result<String> {
        let secret = env::var("TELEGRAM_VIDEO_DOWNLOADER_CLOUD_SHARED_SECRET")
            .ok()
            .or_else(|| self.shared_secret.clone())
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "cloud.shared_secret or TELEGRAM_VIDEO_DOWNLOADER_CLOUD_SHARED_SECRET must be configured"
                )
            })?;
        if secret.trim().is_empty() || secret.chars().any(char::is_whitespace) {
            bail!("cloud shared secret must be a non-empty bearer token without whitespace");
        }
        Ok(secret)
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct TelegramConfig {
    pub token: String,
    #[serde(default)]
    pub allowed_chat_ids: Vec<i64>,
    #[serde(default)]
    pub allow_all_chats: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct DownloadsConfig {
    #[serde(default = "default_video_dir")]
    pub video_dir: PathBuf,
    #[serde(default = "default_pdf_dir")]
    pub pdf_dir: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub social_archive_dir: Option<PathBuf>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ToolsConfig {
    #[serde(default = "default_bbdown")]
    pub bbdown: PathBuf,
    #[serde(default = "default_yt_dlp")]
    pub yt_dlp: PathBuf,
    #[serde(default = "default_uv")]
    pub uv: PathBuf,
    #[serde(default = "default_pdf_helper")]
    pub pdf_helper: PathBuf,
    #[serde(default = "default_single_file")]
    pub single_file: PathBuf,
    #[serde(default = "default_chrome")]
    pub chrome: PathBuf,
    #[serde(default = "default_ffmpeg")]
    pub ffmpeg: PathBuf,
    #[serde(default = "default_gallery_dl")]
    pub gallery_dl: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instagram_session_python: Option<PathBuf>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct PdfConfig {
    #[serde(default = "default_auto_pdf_domains")]
    pub auto_domains: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zhihu_local: Option<ZhihuLocalConfig>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ZhihuLocalConfig {
    #[serde(default)]
    pub socket_path: PathBuf,
    pub token_file: PathBuf,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct VideoConfig {
    #[serde(default = "default_subtitle_languages")]
    pub subtitle_languages: Vec<String>,
    #[serde(default = "default_true")]
    pub write_nfo: bool,
    #[serde(default = "default_true")]
    pub keep_sidecars: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct BilibiliConfig {
    #[serde(default)]
    pub extra_args: Vec<String>,
    #[serde(default)]
    pub global_args: Vec<String>,
    #[serde(default)]
    #[allow(dead_code)]
    pub plan_args: Vec<String>,
    #[serde(default)]
    pub download_args: Vec<String>,
    #[serde(default)]
    pub playurl_mode: Option<String>,
    #[serde(default)]
    pub restricted_area: Option<String>,
    #[serde(default)]
    pub restricted_area_proxies: Vec<String>,
    #[serde(default)]
    pub restricted_api_proxies: Vec<String>,
    #[serde(default = "default_bilibili_danmaku_formats")]
    pub danmaku_formats: Vec<String>,
    #[serde(default)]
    pub danmaku: BilibiliDanmakuConfig,
    #[serde(default)]
    pub auth: BilibiliAuthConfig,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct BilibiliDanmakuConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_bilibili_danmaku_merge_window_ms")]
    pub merge_window_ms: u64,
    #[serde(default = "default_bilibili_danmaku_font_scale")]
    pub font_scale: f64,
    #[serde(default = "default_bilibili_danmaku_opacity")]
    pub opacity: f64,
    #[serde(default = "default_bilibili_danmaku_display_area")]
    pub display_area: f64,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct BilibiliAuthConfig {
    #[serde(default = "default_bilibili_auth_state_path")]
    pub state_path: PathBuf,
    #[serde(default = "default_bilibili_credential_file")]
    pub credential_file: PathBuf,
    #[serde(default)]
    pub credential_profile: Option<String>,
    #[serde(default = "default_bilibili_login_timeout_seconds")]
    pub login_timeout_seconds: u64,
    #[serde(default = "default_bilibili_poll_interval_seconds")]
    pub poll_interval_seconds: u64,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct BotConfig {
    #[serde(default = "default_concurrency")]
    pub concurrency: usize,
    #[serde(default = "default_poll_timeout_seconds")]
    pub poll_timeout_seconds: u64,
    #[serde(default = "default_progress_update_seconds")]
    pub progress_update_seconds: u64,
    #[serde(default = "default_command_timeout_seconds")]
    pub command_timeout_seconds: u64,
    #[serde(default = "default_command_idle_timeout_seconds")]
    pub command_idle_timeout_seconds: u64,
}

impl AppConfig {
    #[cfg(test)]
    pub(crate) fn for_test() -> Self {
        Self {
            telegram: TelegramConfig {
                token: "test-token".to_string(),
                allowed_chat_ids: vec![123456789],
                allow_all_chats: false,
            },
            cloud: None,
            downloads: DownloadsConfig::default(),
            tools: ToolsConfig::default(),
            pdf: PdfConfig::default(),
            video: VideoConfig::default(),
            bilibili: BilibiliConfig::default(),
            bot: BotConfig::default(),
            music: crate::music_types::MusicSettings {
                enabled: false,
                ..Default::default()
            },
            torrent: crate::torrent_types::TorrentSettings::default(),
            project_dir: PathBuf::from("."),
            config_file: None,
            video_storage_root: None,
        }
    }

    pub fn load(path: &Path) -> Result<Self> {
        let content = fs::read_to_string(path)
            .with_context(|| format!("failed to read config file {}", path.display()))?;
        let config_path = fs::canonicalize(path)
            .with_context(|| format!("failed to resolve config file {}", path.display()))?;
        let project_dir = config_path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf();
        let mut config = Self::from_toml_str(&content, project_dir)?;
        config.config_file = Some(config_path);
        Ok(config)
    }

    pub fn ensure_runtime_dirs(&self) -> Result<()> {
        fs::create_dir_all(&self.downloads.video_dir)
            .with_context(|| {
                format!(
                    "failed to create video download directory {}",
                    self.downloads.video_dir.display()
                )
            })
            .map_err(|error| {
                classify_deadlock_error(
                    &self.downloads.video_dir,
                    "create video download directory",
                    error,
                )
            })?;
        fs::create_dir_all(&self.downloads.pdf_dir)
            .with_context(|| {
                format!(
                    "failed to create pdf download directory {}",
                    self.downloads.pdf_dir.display()
                )
            })
            .map_err(|error| {
                classify_deadlock_error(
                    &self.downloads.pdf_dir,
                    "create PDF download directory",
                    error,
                )
            })?;
        Ok(())
    }

    pub fn resolve_project_path(&self, path: &Path) -> PathBuf {
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.project_dir.join(path)
        }
    }

    pub(crate) fn config_file(&self) -> Option<&Path> {
        self.config_file.as_deref()
    }

    /// Root for shared staging and publication state. Task configs set this to the selected
    /// library root before narrowing `downloads.video_dir` to its category output directory.
    pub fn video_storage_root(&self) -> &Path {
        self.video_storage_root
            .as_deref()
            .unwrap_or(&self.downloads.video_dir)
    }

    pub fn set_video_storage_root(&mut self, root: PathBuf) {
        self.video_storage_root = Some(root);
    }

    fn from_toml_str(content: &str, project_dir: PathBuf) -> Result<Self> {
        let mut config: Self = toml::from_str(content).context("failed to parse config TOML")?;
        config.project_dir = project_dir;
        config.config_file = None;
        config.video_storage_root = None;
        config.expand_config_paths();
        config.validate()?;
        Ok(config)
    }

    fn expand_config_paths(&mut self) {
        let video_dir = expand_home_path(&self.downloads.video_dir);
        self.downloads.video_dir = self.resolve_project_path(&video_dir);
        let pdf_dir = expand_home_path(&self.downloads.pdf_dir);
        self.downloads.pdf_dir = self.resolve_project_path(&pdf_dir);
        if let Some(path) = self.downloads.social_archive_dir.take() {
            let expanded = expand_home_path(&path);
            self.downloads.social_archive_dir = Some(if expanded.as_os_str().is_empty() {
                expanded
            } else {
                self.resolve_project_path(&expanded)
            });
        }
        self.tools.bbdown = expand_home_path(&self.tools.bbdown);
        self.tools.yt_dlp = expand_home_path(&self.tools.yt_dlp);
        self.tools.uv = expand_home_path(&self.tools.uv);
        self.tools.pdf_helper = expand_home_path(&self.tools.pdf_helper);
        self.tools.single_file = expand_home_path(&self.tools.single_file);
        self.tools.chrome = expand_home_path(&self.tools.chrome);
        self.tools.ffmpeg = expand_home_path(&self.tools.ffmpeg);
        self.tools.gallery_dl = expand_home_path(&self.tools.gallery_dl);
        let project_dir = self.project_dir.clone();
        if let Some(zhihu_local) = &mut self.pdf.zhihu_local {
            zhihu_local.token_file = project_dir.join(expand_home_path(&zhihu_local.token_file));
            zhihu_local.socket_path = if zhihu_local.socket_path.as_os_str().is_empty() {
                zhihu_local.token_file.with_file_name("zhihu-local.sock")
            } else {
                project_dir.join(expand_home_path(&zhihu_local.socket_path))
            };
        }
        self.tools.instagram_session_python = self
            .tools
            .instagram_session_python
            .take()
            .map(|path| expand_home_path(&path))
            .or_else(default_instagram_session_python);
        let state_path = expand_home_path(&self.bilibili.auth.state_path);
        self.bilibili.auth.state_path = self.resolve_project_path(&state_path);
        let credential_file = expand_home_path(&self.bilibili.auth.credential_file);
        self.bilibili.auth.credential_file = self.resolve_project_path(&credential_file);
        self.expand_music_paths();
        let torrent_state = if self.torrent.state_dir.as_os_str().is_empty() {
            self.video_storage_root()
                .join(".telegram-video-downloader-torrents")
        } else {
            expand_home_path(&self.torrent.state_dir)
        };
        self.torrent.state_dir = self.resolve_project_path(&torrent_state);
        if let Some(directory) = self.torrent.metainfo_dir.take() {
            self.torrent.metainfo_dir =
                Some(self.resolve_project_path(&expand_home_path(&directory)));
        }
    }

    fn expand_music_paths(&mut self) {
        let search_path = env::var_os("PATH");
        let runtime_working_dir = env::current_dir().ok();
        self.expand_music_paths_with_environment(
            search_path.as_deref(),
            runtime_working_dir.as_deref(),
        );
    }

    fn expand_music_paths_with_environment(
        &mut self,
        search_path: Option<&OsStr>,
        runtime_working_dir: Option<&Path>,
    ) {
        let runtime_root = env::current_exe()
            .ok()
            .and_then(|path| path.parent().and_then(Path::parent).map(Path::to_path_buf))
            .unwrap_or_else(|| self.project_dir.clone());
        let defaults = [
            self.video_storage_root()
                .join(".telegram-video-downloader-music"),
            self.video_storage_root()
                .join(".telegram-video-downloader-staging/music"),
            PathBuf::from("~/Library/Mobile Documents/com~apple~CloudDocs/Collection/Music"),
            PathBuf::from("~/.config/telegram-video-downloader/mtproto.json"),
            runtime_root.join("music-runtime/bin/python3"),
            runtime_root.join("libexec/music_transfer.py"),
            runtime_root.join("libexec/flac-alac-converter"),
        ];
        let project = self.project_dir.clone();
        let paths = [
            &mut self.music.state_dir,
            &mut self.music.staging_dir,
            &mut self.music.archive_dir,
            &mut self.music.credentials_path,
            &mut self.music.helper_python,
            &mut self.music.transfer_helper,
            &mut self.music.converter,
        ];
        for (path, default) in paths.into_iter().zip(defaults) {
            let expanded = expand_home_path(if path.as_os_str().is_empty() {
                &default
            } else {
                path
            });
            *path = if expanded.is_absolute() {
                expanded
            } else {
                project.join(expanded)
            };
        }
        let ffmpeg = if self.music.ffmpeg.as_os_str().is_empty() {
            self.tools.ffmpeg.clone()
        } else {
            expand_home_path(&self.music.ffmpeg)
        };
        let ffprobe = (!self.music.ffprobe.as_os_str().is_empty())
            .then(|| expand_home_path(&self.music.ffprobe));
        let (ffmpeg, ffprobe) = resolve_music_codec_tools(
            &ffmpeg,
            ffprobe.as_deref(),
            &project,
            search_path,
            runtime_working_dir,
        );
        self.music.ffmpeg = ffmpeg;
        self.music.ffprobe = ffprobe;
    }

    fn validate(&self) -> Result<()> {
        if self.telegram.token.trim().is_empty() {
            bail!("telegram.token must not be empty");
        }
        if self.cloud.is_none()
            && !self.telegram.allow_all_chats
            && self.telegram.allowed_chat_ids.is_empty()
        {
            bail!("telegram.allowed_chat_ids must not be empty unless allow_all_chats is true");
        }
        if self.bot.concurrency == 0 {
            bail!("bot.concurrency must be at least 1");
        }
        if self.bot.poll_timeout_seconds == 0 {
            bail!("bot.poll_timeout_seconds must be at least 1");
        }
        if self.bot.progress_update_seconds == 0 {
            bail!("bot.progress_update_seconds must be at least 1");
        }
        if self.bot.command_timeout_seconds == 0 {
            bail!("bot.command_timeout_seconds must be at least 1");
        }
        if self.bot.command_idle_timeout_seconds == 0 {
            bail!("bot.command_idle_timeout_seconds must be at least 1");
        }
        if let Some(path) = self.downloads.social_archive_dir.as_deref() {
            validate_social_archive_dir(path)?;
        }
        if self
            .pdf
            .zhihu_local
            .as_ref()
            .is_some_and(|provider| provider.socket_path == provider.token_file)
        {
            bail!("pdf.zhihu_local.socket_path must differ from the token file");
        }
        if self.music.enabled {
            if !(1..=512 * 1024 * 1024).contains(&self.music.max_file_bytes) {
                bail!("music.max_file_bytes must be between 1 byte and 512 MiB");
            }
            if !(10..=3600).contains(&self.music.cloud_poll_seconds) {
                bail!("music.cloud_poll_seconds must be between 10 and 3600");
            }
            if !(1..=86_400).contains(&self.music.conversion_timeout_seconds) {
                bail!("music.conversion_timeout_seconds must be between 1 and 86400");
            }
            for (left, right) in [
                (&self.music.state_dir, &self.music.staging_dir),
                (&self.music.state_dir, &self.music.archive_dir),
                (&self.music.staging_dir, &self.music.archive_dir),
            ] {
                let left = normalize_path_for_comparison(left)?;
                let right = normalize_path_for_comparison(right)?;
                if left.starts_with(&right) || right.starts_with(&left) {
                    bail!("music state, staging and original archive directories must not overlap");
                }
            }
        }
        if self.torrent.enabled {
            self.torrent.validate()?;
            let torrent_state = normalize_path_for_comparison(&self.torrent.state_dir)?;
            for protected in [
                &self.music.state_dir,
                &self.music.staging_dir,
                &self.music.archive_dir,
            ] {
                let protected = normalize_path_for_comparison(protected)?;
                if torrent_state.starts_with(&protected) || protected.starts_with(&torrent_state) {
                    bail!(
                        "torrent state must not overlap Music state, staging or original archives"
                    );
                }
            }
        }
        if let Some(cloud) = &self.cloud {
            let worker_url = url::Url::parse(&cloud.worker_url)
                .context("cloud.worker_url must be a valid HTTPS URL")?;
            if worker_url.scheme() != "https"
                || worker_url.host_str().is_none()
                || worker_url.path() != "/"
                || !worker_url.username().is_empty()
                || worker_url.password().is_some()
                || worker_url.query().is_some()
                || worker_url.fragment().is_some()
            {
                bail!(
                    "cloud.worker_url must be an HTTPS origin without credentials, a base path, query, or fragment"
                );
            }
            if cloud.fallback_poll_seconds < 5 {
                bail!("cloud.fallback_poll_seconds must be at least 5");
            }
            if self.telegram.allow_all_chats
                || self.telegram.allowed_chat_ids.len() != 1
                || self.telegram.allowed_chat_ids[0] <= 0
            {
                bail!(
                    "cloud mode requires allow_all_chats = false and exactly one positive telegram.allowed_chat_ids entry for the private owner chat"
                );
            }
            cloud.resolved_shared_secret()?;
        }
        if self.bilibili.auth.login_timeout_seconds == 0 {
            bail!("bilibili.auth.login_timeout_seconds must be at least 1");
        }
        if self.bilibili.auth.poll_interval_seconds == 0 {
            bail!("bilibili.auth.poll_interval_seconds must be at least 1");
        }
        if self.bilibili.auth.poll_interval_seconds >= self.bilibili.auth.login_timeout_seconds {
            bail!(
                "bilibili.auth.poll_interval_seconds must be less than bilibili.auth.login_timeout_seconds"
            );
        }
        if let Some(profile) = &self.bilibili.auth.credential_profile
            && profile.trim().is_empty()
        {
            bail!("bilibili.auth.credential_profile must not be empty when set");
        }
        ensure_auth_state_path_is_not_symlink(&self.bilibili.auth.state_path)?;
        ensure_distinct_auth_paths(
            &self.bilibili.auth.state_path,
            &self.bilibili.auth.credential_file,
        )?;
        if let Some(playurl_mode) = &self.bilibili.playurl_mode
            && !matches!(playurl_mode.as_str(), "web" | "tv" | "app")
        {
            bail!("bilibili.playurl_mode must be one of web, tv, or app");
        }
        if let Some(area) = &self.bilibili.restricted_area
            && !matches!(area.as_str(), "cn" | "th" | "hk" | "tw")
        {
            bail!("bilibili.restricted_area must be one of cn, th, hk, or tw");
        }
        if self.bilibili.danmaku_formats.is_empty() {
            bail!("bilibili.danmaku_formats must not be empty");
        }
        self.bilibili.danmaku.validate()?;
        for format in &self.bilibili.danmaku_formats {
            if !matches!(format.as_str(), "xml" | "ass") {
                bail!("bilibili.danmaku_formats entries must be xml or ass");
            }
        }
        crate::bilibili_core::validate_structured_restricted_proxy_config(self)?;
        crate::bilibili_core::validate_legacy_direct_api_config(self)?;
        Ok(())
    }
}

fn validate_social_archive_dir(path: &Path) -> Result<()> {
    if path.as_os_str().is_empty() || !path.is_absolute() {
        bail!("downloads.social_archive_dir must resolve to a non-empty absolute path");
    }
    if path.file_name().is_none() {
        bail!("downloads.social_archive_dir must name a child directory, not a filesystem root");
    }
    if path
        .components()
        .any(|component| matches!(component, std::path::Component::ParentDir))
    {
        bail!("downloads.social_archive_dir must not contain '..' components");
    }
    Ok(())
}

fn ensure_auth_state_path_is_not_symlink(state_path: &Path) -> Result<()> {
    ensure_auth_state_path_has_no_symlink_components(state_path)
        .context("invalid bilibili.auth.state_path")
}

fn ensure_distinct_auth_paths(state_path: &Path, credential_file: &Path) -> Result<()> {
    let normalized_state = normalize_path_for_comparison(state_path)?;
    let normalized_credential = normalize_path_for_comparison(credential_file)?;
    let cleanup_files = legacy_auth_cleanup_files(state_path);
    let cleanup_dir = legacy_auth_cleanup_dir(state_path);
    let normalized_cleanup_dir = normalize_path_for_comparison(&cleanup_dir)?;
    let aliases_cleanup_file = cleanup_files.iter().try_fold(false, |aliased, path| {
        Ok::<_, anyhow::Error>(
            aliased
                || auth_paths_equal(
                    &normalize_path_for_comparison(path)?,
                    &normalized_credential,
                )
                || existing_paths_share_identity(path, credential_file)?,
        )
    })?;
    let inside_cleanup_dir = auth_path_starts_with(&normalized_credential, &normalized_cleanup_dir);
    let aliases_cleanup_dir_entry =
        existing_file_alias_in_directory(credential_file, &cleanup_dir)?;
    let conflicts_auth_control = auth_mutation_control_paths(credential_file)
        .iter()
        .try_fold(false, |conflict, control_path| {
            let normalized_control = normalize_path_for_comparison(control_path)?;
            Ok::<_, anyhow::Error>(
                conflict
                    || auth_paths_equal(&normalized_state, &normalized_control)
                    || auth_paths_equal(&normalized_credential, &normalized_control)
                    || existing_paths_share_identity(state_path, control_path)?
                    || existing_paths_share_identity(credential_file, control_path)?,
            )
        })?;
    if auth_paths_equal(&normalized_state, &normalized_credential)
        || aliases_cleanup_file
        || inside_cleanup_dir
        || aliases_cleanup_dir_entry
    {
        bail!(
            "bilibili.auth.state_path and bilibili.auth.credential_file must refer to distinct files, and credential_file must be outside legacy auth cleanup paths"
        );
    }
    if conflicts_auth_control {
        bail!(
            "bilibili.auth.state_path and bilibili.auth.credential_file must not conflict with BBDown auth lock control paths"
        );
    }
    Ok(())
}

fn legacy_auth_cleanup_files(state_path: &Path) -> [PathBuf; 3] {
    [
        state_path.to_path_buf(),
        path_with_suffix(state_path, ".bbdown.config"),
        path_with_suffix(state_path, ".bbdown.config.json"),
    ]
}

fn legacy_auth_cleanup_dir(state_path: &Path) -> PathBuf {
    path_with_suffix(state_path, ".bbdown.config.d")
}

fn path_with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut value = path.as_os_str().to_os_string();
    value.push(suffix);
    PathBuf::from(value)
}

fn existing_file_alias_in_directory(file: &Path, directory: &Path) -> Result<bool> {
    if metadata_if_present(file)?.is_none() {
        return Ok(false);
    }
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => {
            return Err(err).with_context(|| {
                format!(
                    "failed to inspect legacy auth cleanup directory {}",
                    directory.display()
                )
            });
        }
    };
    for entry in entries {
        let entry = entry?;
        if entry.file_type()?.is_file() && existing_paths_share_identity(file, &entry.path())? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn normalize_path_for_comparison(path: &Path) -> Result<PathBuf> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        env::current_dir()
            .context("failed to resolve the current directory for auth path validation")?
            .join(path)
    };
    let mut ancestor = absolute.clone();
    let mut missing = Vec::new();
    loop {
        match fs::canonicalize(&ancestor) {
            Ok(mut canonical) => {
                for component in missing.iter().rev() {
                    canonical.push(component);
                }
                return Ok(lexical_normalize(&canonical));
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                let name = ancestor.file_name().with_context(|| {
                    format!(
                        "failed to find an existing ancestor for auth path {}",
                        path.display()
                    )
                })?;
                missing.push(name.to_os_string());
                ancestor.pop();
            }
            Err(err) => {
                return Err(err).with_context(|| {
                    format!(
                        "failed to resolve auth path for comparison: {}",
                        path.display()
                    )
                });
            }
        }
    }
}

fn lexical_normalize(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::Prefix(_) | std::path::Component::RootDir => {
                normalized.push(component.as_os_str());
            }
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                normalized.pop();
            }
            std::path::Component::Normal(name) => normalized.push(name),
        }
    }
    normalized
}

fn auth_paths_equal(first: &Path, second: &Path) -> bool {
    let mut first = first.components();
    let mut second = second.components();
    loop {
        match (first.next(), second.next()) {
            (Some(first), Some(second)) if auth_path_components_equal(first, second) => {}
            (None, None) => return true,
            _ => return false,
        }
    }
}

fn auth_path_starts_with(path: &Path, prefix: &Path) -> bool {
    let mut path = path.components();
    prefix.components().all(|prefix_component| {
        path.next()
            .is_some_and(|component| auth_path_components_equal(component, prefix_component))
    })
}

fn auth_path_components_equal(
    first: std::path::Component<'_>,
    second: std::path::Component<'_>,
) -> bool {
    if first == second {
        return true;
    }

    match (first.as_os_str().to_str(), second.as_os_str().to_str()) {
        (Some(first), Some(second)) => {
            auth_path_component_comparison_key(first) == auth_path_component_comparison_key(second)
        }
        _ => false,
    }
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
fn auth_path_component_comparison_key(value: &str) -> String {
    value.nfd().flat_map(char::to_lowercase).collect()
}

#[cfg(not(any(target_os = "macos", target_os = "ios")))]
fn auth_path_component_comparison_key(value: &str) -> String {
    value.to_lowercase()
}

fn existing_paths_share_identity(first: &Path, second: &Path) -> Result<bool> {
    let first_metadata = metadata_if_present(first)?;
    let second_metadata = metadata_if_present(second)?;
    let (Some(first_metadata), Some(second_metadata)) = (first_metadata, second_metadata) else {
        return Ok(false);
    };

    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;

        Ok(first_metadata.dev() == second_metadata.dev()
            && first_metadata.ino() == second_metadata.ino())
    }
    #[cfg(not(unix))]
    {
        Ok(false)
    }
}

fn metadata_if_present(path: &Path) -> Result<Option<fs::Metadata>> {
    match fs::metadata(path) {
        Ok(metadata) => Ok(Some(metadata)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err)
            .with_context(|| format!("failed to inspect auth path identity: {}", path.display())),
    }
}

impl TelegramConfig {
    pub fn is_chat_allowed(&self, chat_id: i64) -> bool {
        self.allow_all_chats || self.allowed_chat_ids.contains(&chat_id)
    }
}

impl Default for DownloadsConfig {
    fn default() -> Self {
        Self {
            video_dir: default_video_dir(),
            pdf_dir: default_pdf_dir(),
            social_archive_dir: None,
        }
    }
}

impl Default for ToolsConfig {
    fn default() -> Self {
        Self {
            bbdown: default_bbdown(),
            yt_dlp: default_yt_dlp(),
            uv: default_uv(),
            pdf_helper: default_pdf_helper(),
            single_file: default_single_file(),
            chrome: default_chrome(),
            ffmpeg: default_ffmpeg(),
            gallery_dl: default_gallery_dl(),
            instagram_session_python: None,
        }
    }
}

impl Default for PdfConfig {
    fn default() -> Self {
        Self {
            auto_domains: default_auto_pdf_domains(),
            zhihu_local: None,
        }
    }
}

impl Default for VideoConfig {
    fn default() -> Self {
        Self {
            subtitle_languages: default_subtitle_languages(),
            write_nfo: true,
            keep_sidecars: true,
        }
    }
}

impl Default for BotConfig {
    fn default() -> Self {
        Self {
            concurrency: default_concurrency(),
            poll_timeout_seconds: default_poll_timeout_seconds(),
            progress_update_seconds: default_progress_update_seconds(),
            command_timeout_seconds: default_command_timeout_seconds(),
            command_idle_timeout_seconds: default_command_idle_timeout_seconds(),
        }
    }
}

impl Default for BilibiliConfig {
    fn default() -> Self {
        Self {
            extra_args: Vec::new(),
            global_args: Vec::new(),
            plan_args: Vec::new(),
            download_args: Vec::new(),
            playurl_mode: None,
            restricted_area: None,
            restricted_area_proxies: Vec::new(),
            restricted_api_proxies: Vec::new(),
            danmaku_formats: default_bilibili_danmaku_formats(),
            danmaku: BilibiliDanmakuConfig::default(),
            auth: BilibiliAuthConfig::default(),
        }
    }
}

impl Default for BilibiliDanmakuConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            merge_window_ms: default_bilibili_danmaku_merge_window_ms(),
            font_scale: default_bilibili_danmaku_font_scale(),
            opacity: default_bilibili_danmaku_opacity(),
            display_area: default_bilibili_danmaku_display_area(),
        }
    }
}

impl BilibiliDanmakuConfig {
    pub(crate) fn validate(&self) -> Result<()> {
        if self.merge_window_ms > 10_000 {
            bail!("bilibili.danmaku.merge_window_ms must be between 0 and 10000");
        }
        if !self.font_scale.is_finite() || self.font_scale <= 0.0 || self.font_scale > 10.0 {
            bail!("bilibili.danmaku.font_scale must be finite, greater than 0, and at most 10");
        }
        if !self.opacity.is_finite() || !(0.0..=1.0).contains(&self.opacity) {
            bail!("bilibili.danmaku.opacity must be finite and between 0 and 1");
        }
        if !self.display_area.is_finite() || self.display_area <= 0.0 || self.display_area > 1.0 {
            bail!("bilibili.danmaku.display_area must be finite, greater than 0, and at most 1");
        }
        Ok(())
    }
}

impl Default for BilibiliAuthConfig {
    fn default() -> Self {
        Self {
            state_path: default_bilibili_auth_state_path(),
            credential_file: default_bilibili_credential_file(),
            credential_profile: None,
            login_timeout_seconds: default_bilibili_login_timeout_seconds(),
            poll_interval_seconds: default_bilibili_poll_interval_seconds(),
        }
    }
}

fn default_video_dir() -> PathBuf {
    home_path(&["Movies", "Downloads"], "video-downloads")
}

fn default_pdf_dir() -> PathBuf {
    home_path(&["Documents", "Downloads"], "pdf-downloads")
}

fn default_bbdown() -> PathBuf {
    PathBuf::from("bbdown")
}

fn default_yt_dlp() -> PathBuf {
    PathBuf::from("yt-dlp")
}

fn default_uv() -> PathBuf {
    PathBuf::from("uv")
}

fn default_pdf_helper() -> PathBuf {
    PathBuf::from("scripts/pdf_helper.py")
}

fn default_single_file() -> PathBuf {
    home_path(
        &[
            ".local",
            "lib",
            "telegram-video-downloader",
            "libexec",
            "single-file-2.31.0",
        ],
        "single-file-2.31.0",
    )
}

fn default_chrome() -> PathBuf {
    PathBuf::from("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome")
}

fn default_ffmpeg() -> PathBuf {
    PathBuf::from("ffmpeg")
}

fn default_gallery_dl() -> PathBuf {
    PathBuf::from("gallery-dl")
}

fn default_instagram_session_python() -> Option<PathBuf> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    let python = home_dir()?.join(".local/share/uv/tools/gallery-dl/bin/python");
    python.is_file().then_some(python)
}

fn home_path(parts: &[&str], fallback: &str) -> PathBuf {
    let Some(mut path) = home_dir() else {
        return PathBuf::from(fallback);
    };

    for part in parts {
        path.push(part);
    }
    path
}

fn home_dir() -> Option<PathBuf> {
    env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
}

fn expand_home_path(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    let Some(home) = home_dir() else {
        return path.to_path_buf();
    };

    let value = text.as_ref();
    if matches!(value, "~" | "$HOME" | "${HOME}") {
        return home;
    }

    for prefix in ["~/", "$HOME/", "${HOME}/"] {
        if let Some(suffix) = value.strip_prefix(prefix) {
            return home.join(suffix);
        }
    }

    path.to_path_buf()
}

fn resolve_music_codec_tools(
    ffmpeg: &Path,
    ffprobe: Option<&Path>,
    project_dir: &Path,
    search_path: Option<&OsStr>,
    runtime_working_dir: Option<&Path>,
) -> (PathBuf, PathBuf) {
    let derived_ffprobe;
    let ffprobe = match ffprobe {
        Some(path) => path,
        None => {
            derived_ffprobe = ffmpeg.with_file_name("ffprobe");
            &derived_ffprobe
        }
    };
    (
        resolve_music_tool_path(ffmpeg, project_dir, search_path, runtime_working_dir),
        resolve_music_tool_path(ffprobe, project_dir, search_path, runtime_working_dir),
    )
}

fn resolve_music_tool_path(
    configured: &Path,
    project_dir: &Path,
    search_path: Option<&OsStr>,
    runtime_working_dir: Option<&Path>,
) -> PathBuf {
    if configured.is_absolute() {
        return configured.to_path_buf();
    }
    if !is_bare_command_name(configured) {
        return absolute_project_path(project_dir, configured, runtime_working_dir);
    }

    let current_dir = runtime_working_dir
        .filter(|path| path.is_absolute())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| absolute_project_path(project_dir, Path::new("."), runtime_working_dir));
    let mut first_candidate = None;
    if let Some(search_path) = search_path {
        for directory in env::split_paths(search_path) {
            let directory = if directory.as_os_str().is_empty() {
                current_dir.clone()
            } else if directory.is_absolute() {
                directory
            } else {
                current_dir.join(directory)
            };
            let candidate = directory.join(configured);
            if first_candidate.is_none() {
                first_candidate = Some(candidate.clone());
            }
            if is_executable_music_tool(&candidate) {
                return candidate;
            }
        }
    }

    // Do not make bot startup depend on optional media tools. Keep an absolute
    // candidate so the bounded Music worker reports a task-level error if missing.
    first_candidate
        .unwrap_or_else(|| absolute_project_path(project_dir, configured, runtime_working_dir))
}

fn is_bare_command_name(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|name| path.as_os_str() == name)
}

fn absolute_project_path(
    project_dir: &Path,
    path: &Path,
    runtime_working_dir: Option<&Path>,
) -> PathBuf {
    if path.is_absolute() {
        return path.to_path_buf();
    }
    let project_dir = if project_dir.is_absolute() {
        project_dir.to_path_buf()
    } else {
        runtime_working_dir
            .filter(|path| path.is_absolute())
            .map(Path::to_path_buf)
            .map(|current_dir| current_dir.join(project_dir))
            .unwrap_or_else(|| project_dir.to_path_buf())
    };
    project_dir.join(path)
}

fn is_executable_music_tool(path: &Path) -> bool {
    let Ok(metadata) = fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn default_concurrency() -> usize {
    2
}

fn default_poll_timeout_seconds() -> u64 {
    50
}

fn default_cloud_fallback_poll_seconds() -> u64 {
    3600
}

fn default_progress_update_seconds() -> u64 {
    5
}

fn default_command_timeout_seconds() -> u64 {
    7200
}

fn default_command_idle_timeout_seconds() -> u64 {
    300
}

fn default_auto_pdf_domains() -> Vec<String> {
    vec!["mp.weixin.qq.com".to_string(), "zhihu.com".to_string()]
}

fn default_subtitle_languages() -> Vec<String> {
    ["zh-Hans", "zh-Hant", "zh", "zh-CN", "zh-TW", "en", "ja"]
        .into_iter()
        .map(str::to_string)
        .collect()
}

fn default_true() -> bool {
    true
}

fn default_bilibili_danmaku_formats() -> Vec<String> {
    vec!["xml".to_string(), "ass".to_string()]
}

fn default_bilibili_auth_state_path() -> PathBuf {
    home_path(
        &[
            ".local",
            "state",
            "telegram-video-downloader",
            "bilibili-auth.json",
        ],
        "bilibili-auth.json",
    )
}

fn default_bilibili_credential_file() -> PathBuf {
    home_path(
        &[
            ".local",
            "state",
            "telegram-video-downloader",
            "bbdown-credentials.json",
        ],
        "bbdown-credentials.json",
    )
}

fn default_bilibili_login_timeout_seconds() -> u64 {
    180
}

fn default_bilibili_poll_interval_seconds() -> u64 {
    2
}

fn default_bilibili_danmaku_font_scale() -> f64 {
    3.0
}

fn default_bilibili_danmaku_merge_window_ms() -> u64 {
    1_500
}

fn default_bilibili_danmaku_opacity() -> f64 {
    0.7
}

fn default_bilibili_danmaku_display_area() -> f64 {
    0.5
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    use std::time::SystemTime;

    use super::*;

    struct CurrentDirGuard {
        original: PathBuf,
    }

    impl CurrentDirGuard {
        fn change_to(path: &Path) -> Self {
            let original = env::current_dir().expect("current dir should be available");
            env::set_current_dir(path).expect("current dir should change");
            Self { original }
        }
    }

    impl Drop for CurrentDirGuard {
        fn drop(&mut self) {
            let _ = env::set_current_dir(&self.original);
        }
    }

    fn temp_test_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system time should be after UNIX_EPOCH")
            .as_nanos();
        env::temp_dir().join(format!("telegram-video-downloader-config-{label}-{nanos}"))
    }

    #[test]
    fn loads_defaults() {
        let home = home_dir().expect("HOME should be set during tests");
        let config = AppConfig::from_toml_str(
            r#"
            [telegram]
            token = "token"
            allow_all_chats = true
            "#,
            PathBuf::from("/tmp/project"),
        )
        .expect("config should parse");

        assert_eq!(
            config.downloads.video_dir,
            home.join("Movies").join("Downloads")
        );
        assert_eq!(
            config.downloads.pdf_dir,
            home.join("Documents").join("Downloads")
        );
        assert!(config.downloads.social_archive_dir.is_none());
        assert_eq!(config.tools.bbdown, PathBuf::from("bbdown"));
        assert_eq!(config.tools.yt_dlp, PathBuf::from("yt-dlp"));
        assert_eq!(
            config.tools.pdf_helper,
            PathBuf::from("scripts/pdf_helper.py")
        );
        assert_eq!(
            config.tools.single_file,
            home.join(".local")
                .join("lib")
                .join("telegram-video-downloader")
                .join("libexec")
                .join("single-file-2.31.0")
        );
        assert_eq!(config.tools.ffmpeg, PathBuf::from("ffmpeg"));
        assert_eq!(config.tools.gallery_dl, PathBuf::from("gallery-dl"));
        assert!(config.music.ffmpeg.is_absolute());
        assert!(config.music.ffprobe.is_absolute());
        assert_eq!(config.bot.concurrency, 2);
        assert_eq!(config.bot.poll_timeout_seconds, 50);
        assert_eq!(config.bot.progress_update_seconds, 5);
        assert_eq!(config.bot.command_timeout_seconds, 7200);
        assert_eq!(config.bot.command_idle_timeout_seconds, 300);
        assert!(config.cloud.is_none());
        assert!(!config.torrent.enabled);
        assert_eq!(config.torrent.base_url, "http://127.0.0.1:8080");
        assert_eq!(config.torrent.max_torrent_bytes, 4 * 1024 * 1024);
        assert_eq!(
            config.torrent.state_dir,
            config
                .downloads
                .video_dir
                .join(".telegram-video-downloader-torrents")
        );
        assert_eq!(
            config.pdf.auto_domains,
            vec!["mp.weixin.qq.com", "zhihu.com"]
        );
        assert!(config.pdf.zhihu_local.is_none());
        assert_eq!(
            config.video.subtitle_languages,
            vec!["zh-Hans", "zh-Hant", "zh", "zh-CN", "zh-TW", "en", "ja"]
        );
        assert!(config.video.write_nfo);
        assert!(config.video.keep_sidecars);
        assert_eq!(config.music.enabled, cfg!(target_os = "macos"));
        assert_eq!(config.music.max_file_bytes, 512 * 1024 * 1024);
        assert_eq!(config.music.cloud_poll_seconds, 60);
        assert_eq!(config.music.conversion_timeout_seconds, 1800);
        assert!(
            config
                .music
                .converter
                .ends_with("libexec/flac-alac-converter")
        );
        assert_eq!(
            config.music.state_dir,
            config
                .downloads
                .video_dir
                .join(".telegram-video-downloader-music")
        );
        assert_eq!(
            config.music.staging_dir,
            config
                .downloads
                .video_dir
                .join(".telegram-video-downloader-staging/music")
        );
        assert_eq!(
            config.music.archive_dir,
            home.join("Library/Mobile Documents/com~apple~CloudDocs/Collection/Music")
        );
        assert!(config.bilibili.extra_args.is_empty());
        assert!(config.bilibili.global_args.is_empty());
        assert!(config.bilibili.plan_args.is_empty());
        assert!(config.bilibili.download_args.is_empty());
        assert_eq!(config.bilibili.playurl_mode, None);
        assert_eq!(config.bilibili.restricted_area, None);
        assert!(config.bilibili.restricted_area_proxies.is_empty());
        assert!(config.bilibili.restricted_api_proxies.is_empty());
        assert_eq!(config.bilibili.danmaku_formats, vec!["xml", "ass"]);
        assert!(config.bilibili.danmaku.enabled);
        assert_eq!(config.bilibili.danmaku.merge_window_ms, 1_500);
        assert_eq!(config.bilibili.danmaku.font_scale, 3.0);
        assert_eq!(config.bilibili.danmaku.opacity, 0.7);
        assert_eq!(config.bilibili.danmaku.display_area, 0.5);
        assert_eq!(
            config.bilibili.auth.state_path,
            home.join(".local")
                .join("state")
                .join("telegram-video-downloader")
                .join("bilibili-auth.json")
        );
        assert_eq!(
            config.bilibili.auth.credential_file,
            home.join(".local")
                .join("state")
                .join("telegram-video-downloader")
                .join("bbdown-credentials.json")
        );
        assert_eq!(config.bilibili.auth.credential_profile, None);
        assert_eq!(config.bilibili.auth.login_timeout_seconds, 180);
        assert_eq!(config.bilibili.auth.poll_interval_seconds, 2);
    }

    #[test]
    fn social_archive_dir_defaults_to_none_and_round_trips() {
        let config = AppConfig::from_toml_str(
            r#"
            [telegram]
            token = "token"
            allow_all_chats = true
            "#,
            PathBuf::from("/tmp/project"),
        )
        .expect("config should parse without the optional social archive directory");

        assert!(config.downloads.social_archive_dir.is_none());
        let serialized = toml::to_string(&config.downloads)
            .expect("downloads config should serialize with its defaults");
        assert!(!serialized.contains("social_archive_dir"));

        let round_tripped: DownloadsConfig =
            toml::from_str(&serialized).expect("downloads config should deserialize again");
        assert!(round_tripped.social_archive_dir.is_none());
    }

    #[test]
    fn resolves_relative_social_archive_dir_to_config_directory() {
        let project_dir = PathBuf::from("/tmp/social-archive-project");
        let config = AppConfig::from_toml_str(
            r#"
            [telegram]
            token = "token"
            allow_all_chats = true

            [downloads]
            social_archive_dir = "Instagram Archive"
            "#,
            project_dir.clone(),
        )
        .expect("config should parse");

        assert_eq!(
            config.downloads.social_archive_dir,
            Some(project_dir.join("Instagram Archive"))
        );
    }

    #[test]
    fn rejects_invalid_social_archive_directory_paths() {
        for (path, expected_error) in [
            ("\"\"", "non-empty absolute path"),
            ("\"/\"", "name a child directory"),
            ("\"../archive\"", "'..' components"),
            ("\"/tmp/archive/../pictures\"", "'..' components"),
        ] {
            let config_toml = format!(
                r#"
                [telegram]
                token = "token"
                allow_all_chats = true

                [downloads]
                social_archive_dir = {path}
                "#
            );
            let error = AppConfig::from_toml_str(&config_toml, PathBuf::from("/tmp/project"))
                .expect_err("invalid social archive path should fail validation");

            assert!(
                error.to_string().contains("downloads.social_archive_dir"),
                "unexpected error for {path}: {error}"
            );
            assert!(
                error.to_string().contains(expected_error),
                "unexpected error for {path}: {error}"
            );
        }
    }

    #[test]
    fn parses_opt_in_zhihu_local_provider_and_resolves_token_path() {
        let config = AppConfig::from_toml_str(
            r#"
            [telegram]
            token = "token"
            allow_all_chats = true

            [pdf.zhihu_local]
            port = 18765
            token_file = "secrets/zhihu-token"
            "#,
            PathBuf::from("/tmp/project"),
        )
        .expect("local provider config should parse");

        let provider = config.pdf.zhihu_local.expect("provider should be enabled");
        assert_eq!(
            provider.socket_path,
            PathBuf::from("/tmp/project/secrets/zhihu-local.sock")
        );
        assert_eq!(
            provider.token_file,
            PathBuf::from("/tmp/project/secrets/zhihu-token")
        );
    }

    #[test]
    fn rejects_a_shared_zhihu_socket_and_token_path_or_missing_token_path() {
        let base = r#"
            [telegram]
            token = "token"
            allow_all_chats = true

            [pdf.zhihu_local]
        "#;
        let missing_token = AppConfig::from_toml_str(base, PathBuf::from("/tmp/project"))
            .expect_err("enabled provider must name its token file");
        assert!(format!("{missing_token:#}").contains("token_file"));

        let shared_path = AppConfig::from_toml_str(
            &format!("{base}\nsocket_path = \"token\"\ntoken_file = \"token\"\n"),
            PathBuf::from("/tmp/project"),
        )
        .expect_err("the socket and token must have separate paths");
        assert!(
            shared_path
                .to_string()
                .contains("pdf.zhihu_local.socket_path")
        );
    }

    #[cfg(unix)]
    #[test]
    fn resolves_default_music_ffmpeg_and_derived_ffprobe_from_injected_path() {
        let root = temp_test_dir("music-codec-path");
        let project = root.join("project");
        let runtime_working_dir = root.join("runtime-cwd");
        let bin = runtime_working_dir.join("private-path");
        fs::create_dir_all(&project).expect("project directory should create");
        fs::create_dir_all(&runtime_working_dir).expect("runtime working directory should create");
        fs::create_dir_all(&bin).expect("private PATH directory should create");
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700))
            .expect("test root should be private");
        fs::set_permissions(&project, fs::Permissions::from_mode(0o700))
            .expect("project fixture should be private");
        fs::set_permissions(&runtime_working_dir, fs::Permissions::from_mode(0o700))
            .expect("runtime working directory should be private");
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o700))
            .expect("synthetic PATH should be private");
        let ffmpeg = bin.join("ffmpeg");
        let ffprobe = bin.join("ffprobe");
        for executable in [&ffmpeg, &ffprobe] {
            fs::write(executable, b"#!/bin/sh\nexit 0\n")
                .expect("synthetic executable should write");
            fs::set_permissions(executable, fs::Permissions::from_mode(0o700))
                .expect("synthetic executable should be private and executable");
        }
        let search_path = env::join_paths([OsStr::new("private-path")])
            .expect("relative synthetic PATH should encode");

        let mut config = AppConfig::for_test();
        config.project_dir = project;
        config.music.enabled = false;
        config.music.ffmpeg.clear();
        config.music.ffprobe.clear();
        config.tools.ffmpeg = default_ffmpeg();
        config.expand_music_paths_with_environment(
            Some(search_path.as_os_str()),
            Some(&runtime_working_dir),
        );

        assert_eq!(config.music.ffmpeg, ffmpeg);
        assert_eq!(config.music.ffprobe, ffprobe);
        assert!(config.music.ffmpeg.is_absolute());
        assert!(config.music.ffprobe.is_absolute());

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn explicit_relative_music_codec_paths_remain_config_relative() {
        let root = temp_test_dir("music-explicit-codec-path");
        let project = root.join("project");
        fs::create_dir_all(&project).expect("project directory should create");
        let search_path = env::join_paths([root.join("unrelated-bin").into_os_string()])
            .expect("synthetic PATH should encode");

        let mut config = AppConfig::for_test();
        config.project_dir = project.clone();
        config.music.enabled = false;
        config.music.ffmpeg = PathBuf::from("media-tools/ffmpeg");
        config.music.ffprobe.clear();
        config.expand_music_paths_with_environment(Some(search_path.as_os_str()), Some(&root));

        assert_eq!(config.music.ffmpeg, project.join("media-tools/ffmpeg"));
        assert_eq!(config.music.ffprobe, project.join("media-tools/ffprobe"));

        let mut inherited_config = AppConfig::for_test();
        inherited_config.project_dir = project.clone();
        inherited_config.music.enabled = false;
        inherited_config.music.ffmpeg.clear();
        inherited_config.music.ffprobe.clear();
        inherited_config.tools.ffmpeg = PathBuf::from("video-tools/ffmpeg");
        inherited_config
            .expand_music_paths_with_environment(Some(search_path.as_os_str()), Some(&root));

        assert_eq!(
            inherited_config.music.ffmpeg,
            project.join("video-tools/ffmpeg")
        );
        assert_eq!(
            inherited_config.music.ffprobe,
            project.join("video-tools/ffprobe")
        );

        let _ = fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[test]
    fn missing_music_tools_are_deferred_to_the_music_task() {
        let root = temp_test_dir("missing-music-codec-tool");
        let project = root.join("project");
        let bin = root.join("private-path");
        fs::create_dir_all(&project).expect("project directory should create");
        fs::create_dir_all(&bin).expect("PATH directory should create");
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700))
            .expect("test root should be private");
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o700))
            .expect("synthetic PATH should be private");
        let search_path = env::join_paths([bin.as_os_str()]).expect("synthetic PATH should encode");

        let mut config = AppConfig::for_test();
        config.project_dir = project;
        config.music.enabled = true;
        config.tools.ffmpeg = PathBuf::from("missing-music-ffmpeg");
        config.expand_music_paths_with_environment(Some(search_path.as_os_str()), Some(&root));

        assert!(config.music.ffmpeg.is_absolute());
        assert!(config.music.ffprobe.is_absolute());
        assert!(!config.music.ffmpeg.exists());
        assert!(!config.music.ffprobe.exists());
        config
            .validate()
            .expect("missing optional media tools should not fail bot startup");

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn torrent_config_resolves_private_state_without_enabling_music() {
        let config = AppConfig::from_toml_str(
            r#"
            [telegram]
            token = "token"
            allow_all_chats = true
            [music]
            enabled = false
            [torrent]
            enabled = true
            state_dir = "torrent-control"
            "#,
            PathBuf::from("/tmp/torrent-config-project"),
        )
        .expect("independent local torrent support should load");
        assert!(config.torrent.enabled);
        assert!(!config.music.enabled);
        assert_eq!(
            config.torrent.state_dir,
            PathBuf::from("/tmp/torrent-config-project/torrent-control")
        );
    }

    #[test]
    fn torrent_control_state_cannot_overlap_music_owned_paths() {
        let mut config = AppConfig::from_toml_str(
            r#"
            [telegram]
            token = "token"
            allow_all_chats = true
            [music]
            enabled = false
            state_dir = "/tmp/torrent-config-music/state"
            staging_dir = "/tmp/torrent-config-music/staging"
            archive_dir = "/tmp/torrent-config-music/archive"
            [torrent]
            enabled = true
            state_dir = "/tmp/torrent-config-control"
            "#,
            PathBuf::from("/tmp/torrent-config-project"),
        )
        .expect("initial paths should be independent");
        for protected in [
            config.music.state_dir.clone(),
            config.music.staging_dir.clone(),
            config.music.archive_dir.clone(),
        ] {
            config.torrent.state_dir = protected.join("torrent-control");
            assert!(
                config
                    .validate()
                    .unwrap_err()
                    .to_string()
                    .contains("must not overlap")
            );
        }
    }

    #[test]
    fn music_config_rejects_overlapping_storage_and_unbounded_work() {
        let mut config = AppConfig::for_test();
        config.music.enabled = true;
        config.music.state_dir = PathBuf::from("/tmp/music-config/state");
        config.music.staging_dir = PathBuf::from("/tmp/music-config/staging");
        config.music.archive_dir = PathBuf::from("/tmp/music-config/archive");
        config
            .validate()
            .expect("independent directories should pass");
        config.music.staging_dir = config.music.state_dir.join("nested");
        assert!(
            config
                .validate()
                .unwrap_err()
                .to_string()
                .contains("must not overlap")
        );
        config.music.staging_dir = PathBuf::from("/tmp/music-config/staging");
        config.music.max_file_bytes = 513 * 1024 * 1024;
        assert!(
            config
                .validate()
                .unwrap_err()
                .to_string()
                .contains("512 MiB")
        );
        config.music.max_file_bytes = 512 * 1024 * 1024;
        config.music.cloud_poll_seconds = 0;
        assert!(
            config
                .validate()
                .unwrap_err()
                .to_string()
                .contains("between 10 and 3600")
        );
        config.music.cloud_poll_seconds = 60;
        config.music.conversion_timeout_seconds = 0;
        assert!(
            config
                .validate()
                .unwrap_err()
                .to_string()
                .contains("between 1 and 86400")
        );
    }

    #[test]
    fn cloud_config_never_serializes_or_debug_prints_the_shared_secret() {
        // Synthetic catalog joey-private-v3: bearer-a (active bearer).
        let config = CloudConfig {
            worker_url: "https://worker.example.test".to_string(),
            shared_secret: Some("codex_synth_v1_bearer_a".to_string()),
            fallback_poll_seconds: 30,
        };
        let serialized = serde_json::to_string(&config).expect("cloud config should serialize");
        let debug = format!("{config:?}");
        assert!(!serialized.contains("shared_secret"));
        assert!(!serialized.contains("codex_synth_v1_bearer_a"));
        assert!(!debug.contains("codex_synth_v1_bearer_a"));
        assert!(debug.contains("<redacted>"));
    }

    #[test]
    fn cloud_fallback_default_is_hourly_and_legacy_values_still_deserialize() {
        let omitted: CloudConfig = toml::from_str(r#"worker_url = "https://worker.example.test""#)
            .expect("cloud config should deserialize with its default fallback value");
        assert_eq!(omitted.fallback_poll_seconds, 3600);

        let legacy: CloudConfig = toml::from_str(
            "worker_url = \"https://worker.example.test\"\nfallback_poll_seconds = 30",
        )
        .expect("legacy explicit fallback values should remain accepted");
        assert_eq!(legacy.fallback_poll_seconds, 30);
    }

    #[test]
    fn cloud_mode_rejects_ambiguous_or_group_owner_allowlists() {
        let mut config = AppConfig::for_test();
        config.cloud = Some(CloudConfig {
            worker_url: "https://worker.example.test".to_string(),
            shared_secret: Some("codex_synth_v1_bearer_a".to_string()),
            fallback_poll_seconds: 30,
        });
        config.telegram.allow_all_chats = true;
        let error = config
            .validate()
            .expect_err("cloud must reject allow-all mode");
        assert!(error.to_string().contains("exactly one positive"));

        config.telegram.allow_all_chats = false;
        config.telegram.allowed_chat_ids.clear();
        let error = config
            .validate()
            .expect_err("cloud must require an owner ID");
        assert!(error.to_string().contains("exactly one positive"));

        config.telegram.allowed_chat_ids = vec![-123_456_789];
        let error = config.validate().expect_err("cloud must reject group IDs");
        assert!(error.to_string().contains("exactly one positive"));
    }

    #[test]
    fn cloud_worker_url_must_be_an_origin_without_a_base_path() {
        let mut config = AppConfig::for_test();
        config.cloud = Some(CloudConfig {
            worker_url: "https://worker.example.test/".to_string(),
            shared_secret: Some("codex_synth_v1_bearer_a".to_string()),
            fallback_poll_seconds: 30,
        });
        config
            .validate()
            .expect("an HTTPS origin with its root slash should be accepted");

        config
            .cloud
            .as_mut()
            .expect("cloud config should exist")
            .worker_url = "https://worker.example.test/downloader".to_string();
        let error = config
            .validate()
            .expect_err("a Worker base path must not be accepted");
        assert!(error.to_string().contains("base path"));
    }

    #[test]
    fn rejects_unmapped_legacy_bilibili_options_before_startup() {
        let error = AppConfig::from_toml_str(
            r#"
            [telegram]
            token = "token"
            allow_all_chats = true

            [bilibili]
            extra_args = ["--video-ascending", "--skip-mux", "--multi-thread", "true"]
            "#,
            PathBuf::from("/tmp/project"),
        )
        .expect_err("unmapped BBDown options must fail before the bot starts");

        assert!(
            format!("{error:#}").contains("--video-ascending"),
            "error should identify the unsupported option without showing a following value"
        );
    }

    #[test]
    fn accepts_mapped_legacy_bilibili_options() {
        let root = temp_test_dir("mapped-legacy-bilibili-options");
        fs::create_dir_all(&root).expect("test root should create");
        let config_toml = format!(
            r#"
            [telegram]
            token = "token"
            allow_all_chats = true

            [downloads]
            video_dir = "{}"

            [bilibili]
            extra_args = ["--api-base", "https://api.example.test", "--audio-only"]
            global_args = ["--request-timeout-seconds=45"]
            download_args = ["--only", "subtitle"]
            "#,
            root.join("videos").display(),
        );
        let config = AppConfig::from_toml_str(&config_toml, root.clone())
            .expect("mapped BBDown options should remain supported");

        assert_eq!(
            config.bilibili.extra_args,
            vec!["--api-base", "https://api.example.test", "--audio-only"]
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn rejects_invalid_mapped_legacy_bilibili_values_before_startup() {
        let root = temp_test_dir("invalid-mapped-legacy-bilibili-values");
        fs::create_dir_all(&root).expect("test root should create");

        for (argument, expected) in [
            ("--api-base=not-a-url", "--api-base"),
            ("--playurl-mode=unsupported", "--playurl-mode"),
            ("--restricted-area=invalid", "--restricted-area"),
            (
                "--restricted-area-proxy=ftp://proxy.example.test",
                "must use http or https",
            ),
            (
                "--request-timeout-seconds=zero",
                "--request-timeout-seconds",
            ),
        ] {
            let config_toml = format!(
                r#"
                [telegram]
                token = "token"
                allow_all_chats = true

                [downloads]
                video_dir = "{}"

                [bilibili]
                extra_args = ["{argument}"]
                "#,
                root.join("videos").display(),
            );
            let error = AppConfig::from_toml_str(&config_toml, root.clone())
                .expect_err("invalid mapped BBDown values must fail before the bot starts");

            assert!(
                format!("{error:#}").contains(expected),
                "error for {argument} should mention {expected}: {error:#}"
            );
        }

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn rejects_invalid_structured_restricted_proxy_values_before_startup() {
        let root = temp_test_dir("invalid-structured-restricted-proxy-values");
        fs::create_dir_all(&root).expect("test root should create");

        for setting in ["restricted_area_proxies", "restricted_api_proxies"] {
            let config_toml = format!(
                r#"
                [telegram]
                token = "token"
                allow_all_chats = true

                [downloads]
                video_dir = "{}"

                [bilibili]
                {setting} = ["ftp://proxy.example.test"]
                "#,
                root.join("videos").display(),
            );
            let error = AppConfig::from_toml_str(&config_toml, root.clone())
                .expect_err("invalid structured proxy values must fail before the bot starts");

            let rendered = format!("{error:#}");
            assert!(
                rendered.contains(setting),
                "error for {setting} should identify the setting: {rendered}"
            );
            assert!(
                rendered.contains("must use http or https"),
                "error for {setting} should reject unsupported URL schemes: {rendered}"
            );
        }

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn rejects_ignored_legacy_download_args_before_startup() {
        let error = AppConfig::from_toml_str(
            r#"
            [telegram]
            token = "token"
            allow_all_chats = true

            [bilibili]
            download_args = ["--api-base", "https://api.example.test"]
            "#,
            PathBuf::from("/tmp/project"),
        )
        .expect_err("download_args must not silently accept ignored global options");

        assert!(format!("{error:#}").contains("--api-base"));
    }

    #[test]
    fn rejects_implicit_legacy_bbdown_config_before_startup() {
        let root = temp_test_dir("implicit-legacy-bbdown-config");
        let video_dir = root.join("videos");
        fs::create_dir_all(&video_dir).expect("video directory should create");
        fs::write(video_dir.join("BBDown.config"), "--multi-thread true\n")
            .expect("legacy BBDown config should write");
        let config = format!(
            r#"
            [telegram]
            token = "token"
            allow_all_chats = true

            [downloads]
            video_dir = "{}"
            "#,
            video_dir.display()
        );

        let error = AppConfig::from_toml_str(&config, root.clone())
            .expect_err("implicit BBDown config must not be silently ignored");

        assert!(format!("{error:#}").contains("legacy BBDown config"));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn rejects_zero_concurrency() {
        let err = AppConfig::from_toml_str(
            r#"
            [telegram]
            token = "token"
            allow_all_chats = true

            [bot]
            concurrency = 0
            "#,
            PathBuf::from("."),
        )
        .expect_err("zero concurrency should fail");

        assert!(err.to_string().contains("bot.concurrency"));
    }

    #[test]
    fn rejects_zero_command_timeout() {
        let err = AppConfig::from_toml_str(
            r#"
            [telegram]
            token = "token"
            allow_all_chats = true

            [bot]
            command_timeout_seconds = 0
            "#,
            PathBuf::from("."),
        )
        .expect_err("zero command timeout should fail");

        assert!(err.to_string().contains("bot.command_timeout_seconds"));
    }

    #[test]
    fn rejects_zero_bilibili_auth_timeout() {
        let err = AppConfig::from_toml_str(
            r#"
            [telegram]
            token = "token"
            allow_all_chats = true

            [bilibili.auth]
            login_timeout_seconds = 0
            "#,
            PathBuf::from("."),
        )
        .expect_err("zero auth timeout should fail");

        assert!(
            err.to_string()
                .contains("bilibili.auth.login_timeout_seconds")
        );
    }

    #[test]
    fn rejects_bilibili_auth_poll_interval_at_or_above_timeout() {
        let err = AppConfig::from_toml_str(
            r#"
            [telegram]
            token = "token"
            allow_all_chats = true

            [bilibili.auth]
            login_timeout_seconds = 5
            poll_interval_seconds = 5
            "#,
            PathBuf::from("."),
        )
        .expect_err("slow auth polling should fail");

        assert!(
            err.to_string()
                .contains("bilibili.auth.poll_interval_seconds")
        );
    }

    #[test]
    fn loads_disabled_bilibili_danmaku_config() {
        let config = AppConfig::from_toml_str(
            r#"
            [telegram]
            token = "token"
            allow_all_chats = true

            [bilibili.danmaku]
            enabled = false
            "#,
            PathBuf::from("."),
        )
        .expect("disabled danmaku config should parse");

        assert!(!config.bilibili.danmaku.enabled);
        assert_eq!(config.bilibili.danmaku.merge_window_ms, 1_500);
        assert_eq!(config.bilibili.danmaku.font_scale, 3.0);
        assert_eq!(config.bilibili.danmaku.opacity, 0.7);
        assert_eq!(config.bilibili.danmaku.display_area, 0.5);
    }

    #[test]
    fn loads_custom_bilibili_danmaku_settings() {
        let config = AppConfig::from_toml_str(
            r#"
            [telegram]
            token = "token"
            allow_all_chats = true

            [bilibili.danmaku]
            font_scale = 2.5
            merge_window_ms = 2500
            opacity = 0.4
            display_area = 0.75
            "#,
            PathBuf::from("."),
        )
        .expect("custom danmaku settings should parse");

        assert!(config.bilibili.danmaku.enabled);
        assert_eq!(config.bilibili.danmaku.merge_window_ms, 2_500);
        assert_eq!(config.bilibili.danmaku.font_scale, 2.5);
        assert_eq!(config.bilibili.danmaku.opacity, 0.4);
        assert_eq!(config.bilibili.danmaku.display_area, 0.75);
    }

    #[test]
    fn accepts_disabled_and_maximum_bilibili_danmaku_merge_windows() {
        for merge_window_ms in [0, 10_000] {
            let config = AppConfig::from_toml_str(
                &format!(
                    "[telegram]\ntoken = \"token\"\nallow_all_chats = true\n\n[bilibili.danmaku]\nmerge_window_ms = {merge_window_ms}\n"
                ),
                PathBuf::from("."),
            )
            .expect("merge-window boundary should parse");

            assert_eq!(config.bilibili.danmaku.merge_window_ms, merge_window_ms);
        }
    }

    #[test]
    fn rejects_invalid_bilibili_danmaku_settings() {
        for (key, value) in [
            ("font_scale", "nan"),
            ("font_scale", "inf"),
            ("font_scale", "0"),
            ("font_scale", "10.1"),
            ("opacity", "nan"),
            ("opacity", "-inf"),
            ("opacity", "-0.1"),
            ("opacity", "1.1"),
            ("display_area", "inf"),
            ("display_area", "0"),
            ("display_area", "1.1"),
            ("merge_window_ms", "10001"),
        ] {
            let toml = format!(
                "[telegram]\ntoken = \"token\"\nallow_all_chats = true\n\n[bilibili.danmaku]\n{key} = {value}\n"
            );
            let error = AppConfig::from_toml_str(&toml, PathBuf::from("."))
                .expect_err("invalid danmaku setting should fail validation");

            assert!(
                error
                    .to_string()
                    .contains(&format!("bilibili.danmaku.{key}")),
                "unexpected error for {key} = {value}: {error}"
            );
        }
    }

    #[test]
    fn resolves_relative_project_path() {
        let config = AppConfig::from_toml_str(
            r#"
            [telegram]
            token = "token"
            allow_all_chats = true
            "#,
            PathBuf::from("/tmp/project"),
        )
        .expect("config should parse");

        assert_eq!(
            config.resolve_project_path(Path::new("scripts/pdf_helper.py")),
            PathBuf::from("/tmp/project/scripts/pdf_helper.py")
        );
    }

    #[test]
    fn resolves_relative_bilibili_auth_state_path_to_project_dir() {
        let config = AppConfig::from_toml_str(
            r#"
            [telegram]
            token = "token"
            allow_all_chats = true

            [bilibili.auth]
            state_path = "state/bilibili-auth.json"
            "#,
            PathBuf::from("/tmp/project"),
        )
        .expect("config should parse");

        assert_eq!(
            config.bilibili.auth.state_path,
            PathBuf::from("/tmp/project/state/bilibili-auth.json")
        );
    }

    #[cfg(unix)]
    #[test]
    fn rejects_bilibili_auth_state_path_leaf_symlinks() {
        use std::os::unix::fs::symlink;

        let root = temp_test_dir("auth-state-leaf-symlink");
        fs::create_dir_all(&root).expect("auth root should create");
        let target = root.join("legacy-auth-target.json");
        let state = root.join("bilibili-auth.json");
        fs::write(&target, b"legacy-auth").expect("legacy auth target should write");
        symlink(&target, &state).expect("legacy auth symlink should create");
        let config = format!(
            r#"
            [telegram]
            token = "token"
            allow_all_chats = true

            [bilibili.auth]
            state_path = "{}"
            credential_file = "{}"
            "#,
            state.display(),
            root.join("credentials.json").display()
        );

        let error = AppConfig::from_toml_str(&config, root.clone())
            .expect_err("leaf symlink auth state should fail validation");

        assert!(format!("{error:#}").contains("must not resolve through a symbolic link"));
        assert!(target.is_file());
        let _ = fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[test]
    fn rejects_bilibili_auth_state_path_through_a_symlinked_parent() {
        use std::os::unix::fs::symlink;

        let root = temp_test_dir("auth-state-parent-symlink");
        let target = root.join("state-target");
        let state_parent = root.join("state-link");
        fs::create_dir_all(&target).expect("auth state target should create");
        symlink(&target, &state_parent).expect("auth state parent symlink should create");
        let state = state_parent.join("bilibili-auth.json");
        let config = format!(
            r#"
            [telegram]
            token = "token"
            allow_all_chats = true

            [bilibili.auth]
            state_path = "{}"
            credential_file = "{}"
            "#,
            state.display(),
            root.join("credentials.json").display()
        );

        let error = AppConfig::from_toml_str(&config, root.clone())
            .expect_err("symlinked auth state parent should fail validation");

        assert!(format!("{error:#}").contains("must not resolve through a symbolic link"));
        assert!(target.is_dir());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn rejects_relative_and_absolute_auth_path_aliases() {
        let root = temp_test_dir("auth-relative-absolute-alias");
        fs::create_dir_all(root.join("auth")).expect("auth dir should create");
        let credential = root.join("auth/shared.json");
        let config = format!(
            r#"
            [telegram]
            token = "token"
            allow_all_chats = true

            [bilibili.auth]
            state_path = "auth/shared.json"
            credential_file = "{}"
            "#,
            credential.display()
        );

        let error = AppConfig::from_toml_str(&config, root.clone())
            .expect_err("aliased auth paths should fail validation");

        assert!(error.to_string().contains("must refer to distinct files"));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn rejects_case_only_missing_auth_path_aliases() {
        let root = temp_test_dir("auth-case-only-alias");
        fs::create_dir_all(&root).expect("auth root should create");
        let state = root.join("Auth.json");
        let credential = root.join("auth.json");

        let error = ensure_distinct_auth_paths(&state, &credential)
            .expect_err("case-only auth paths should fail validation");

        assert!(error.to_string().contains("must refer to distinct files"));
        assert!(!state.exists());
        assert!(!credential.exists());
        let _ = fs::remove_dir_all(root);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn rejects_unicode_normalization_equivalent_missing_auth_paths() {
        let root = temp_test_dir("auth-unicode-normalization-alias");
        fs::create_dir_all(&root).expect("auth root should create");
        let state = root.join("caf\u{e9}.json");
        let credential = root.join("cafe\u{301}.json");

        let error = ensure_distinct_auth_paths(&state, &credential)
            .expect_err("normalization-equivalent auth paths should fail validation");

        assert!(error.to_string().contains("must refer to distinct files"));
        assert!(!state.exists());
        assert!(!credential.exists());
        let _ = fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[test]
    fn rejects_auth_paths_through_symlinked_parent_aliases() {
        use std::os::unix::fs::symlink;

        let root = temp_test_dir("auth-symlink-parent-alias");
        let real = root.join("real");
        fs::create_dir_all(&real).expect("real auth dir should create");
        symlink(&real, root.join("alias")).expect("auth dir alias should create");

        let error = ensure_distinct_auth_paths(
            &real.join("credentials.json"),
            &root.join("alias/credentials.json"),
        )
        .expect_err("symlinked parent aliases should fail validation");

        assert!(error.to_string().contains("must refer to distinct files"));
        let _ = fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[test]
    fn rejects_missing_auth_alias_after_symlink_and_parent_components() {
        use std::os::unix::fs::symlink;

        let root = temp_test_dir("auth-symlink-parent-components");
        let safe = root.join("safe");
        let alias = root.join("alias");
        fs::create_dir_all(safe.join("child")).expect("symlink target should create");
        fs::create_dir_all(&alias).expect("alias directory should create");
        symlink(safe.join("child"), alias.join("jump")).expect("path alias should create");
        let state = safe.join("auth.json");
        let credential = alias.join("jump/../auth.json");

        let error = ensure_distinct_auth_paths(&state, &credential)
            .expect_err("filesystem-resolved parent components should expose the alias");

        assert!(error.to_string().contains("must refer to distinct files"));
        assert!(!state.exists());
        assert!(!credential.exists());
        let _ = fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[test]
    fn rejects_existing_auth_paths_with_the_same_inode() {
        let root = temp_test_dir("auth-hardlink-alias");
        fs::create_dir_all(&root).expect("auth root should create");
        let state = root.join("state.json");
        let credential = root.join("credentials.json");
        fs::write(&state, "{}").expect("auth state should write");
        fs::hard_link(&state, &credential).expect("auth hard link should create");

        let error = ensure_distinct_auth_paths(&state, &credential)
            .expect_err("same-inode auth paths should fail validation");

        assert!(error.to_string().contains("must refer to distinct files"));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn rejects_credential_file_at_legacy_cleanup_paths() {
        let root = temp_test_dir("auth-legacy-cleanup-paths");
        fs::create_dir_all(&root).expect("auth root should create");
        let state = root.join("state.json");

        for credential in [
            path_with_suffix(&state, ".bbdown.config"),
            path_with_suffix(&state, ".bbdown.config.json"),
            path_with_suffix(&state, ".bbdown.config.d").join("credentials.json"),
        ] {
            let error = ensure_distinct_auth_paths(&state, &credential)
                .expect_err("legacy cleanup target must not hold credentials");
            assert!(error.to_string().contains("legacy auth cleanup paths"));
        }

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn rejects_auth_state_path_at_mutation_control_paths() {
        let root = temp_test_dir("auth-mutation-control-paths");
        let credential = root.join("credentials.json");

        for state in auth_mutation_control_paths(&credential) {
            let error = ensure_distinct_auth_paths(&state, &credential)
                .expect_err("auth state must not occupy a mutation control path");
            assert!(
                error
                    .to_string()
                    .contains("must not conflict with BBDown auth lock control paths")
            );
        }

        fs::create_dir_all(root.join("nested")).expect("nested parent should create");
        let owner_leaf = auth_mutation_control_paths(&credential)[2]
            .file_name()
            .expect("owner control path should have a leaf")
            .to_os_string();
        let state = root.join("nested").join("..").join(owner_leaf);
        let error = ensure_distinct_auth_paths(&state, &credential)
            .expect_err("parent components must not bypass auth control validation");
        assert!(
            error
                .to_string()
                .contains("must not conflict with BBDown auth lock control paths")
        );

        let _ = fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[test]
    fn rejects_auth_state_control_path_through_a_symlinked_parent() {
        use std::os::unix::fs::symlink;

        let root = temp_test_dir("auth-mutation-control-symlink-parent");
        let real = root.join("real");
        let alias = root.join("alias");
        fs::create_dir_all(&real).expect("real auth directory should create");
        symlink(&real, &alias).expect("auth directory alias should create");
        let credential = real.join("credentials.json");
        let owner_leaf = auth_mutation_control_paths(&credential)[2]
            .file_name()
            .expect("owner control path should have a leaf")
            .to_os_string();

        let error = ensure_distinct_auth_paths(&alias.join(owner_leaf), &credential)
            .expect_err("symlinked parent must not bypass auth control validation");

        assert!(
            error
                .to_string()
                .contains("must not conflict with BBDown auth lock control paths")
        );
        let _ = fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[test]
    fn rejects_credential_hardlink_to_legacy_cleanup_directory_entry() {
        let root = temp_test_dir("auth-legacy-cleanup-hardlink");
        let state = root.join("state.json");
        let cleanup_dir = path_with_suffix(&state, ".bbdown.config.d");
        fs::create_dir_all(&cleanup_dir).expect("cleanup directory should create");
        let stale = cleanup_dir.join("stale.config");
        let credential = root.join("credentials.json");
        fs::write(&stale, "secret").expect("stale file should write");
        fs::hard_link(&stale, &credential).expect("credential hard link should create");

        let error = ensure_distinct_auth_paths(&state, &credential)
            .expect_err("cleanup-directory hard link must be rejected");

        assert!(error.to_string().contains("legacy auth cleanup paths"));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn load_resolves_relative_config_and_auth_state_to_absolute_paths() {
        let root = temp_test_dir("relative-load");
        fs::create_dir_all(&root).expect("temp config dir should be created");
        fs::write(
            root.join("config.toml"),
            r#"
            [telegram]
            token = "token"
            allow_all_chats = true

            [downloads]
            video_dir = "relative-videos"
            pdf_dir = "relative-pdfs"

            [bilibili.auth]
            state_path = "state/bilibili-auth.json"
            "#,
        )
        .expect("config should be written");
        let expected_root = fs::canonicalize(&root).expect("temp config dir should canonicalize");
        let guard = CurrentDirGuard::change_to(&root);

        let config = AppConfig::load(Path::new("config.toml")).expect("config should load");

        assert!(config.bilibili.auth.state_path.is_absolute());
        assert_eq!(
            config.downloads.video_dir,
            expected_root.join("relative-videos")
        );
        assert_eq!(
            config.downloads.pdf_dir,
            expected_root.join("relative-pdfs")
        );
        assert_eq!(
            config.bilibili.auth.state_path,
            expected_root.join("state/bilibili-auth.json")
        );
        drop(guard);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn expands_home_paths() {
        let home = home_dir().expect("HOME should be set during tests");
        let config = AppConfig::from_toml_str(
            r#"
            [telegram]
            token = "token"
            allow_all_chats = true

            [downloads]
            video_dir = "~/Movies/Bot"
            pdf_dir = "$HOME/Documents/Bot"
            social_archive_dir = "~/Pictures/Instagram Archive"

            [tools]
            bbdown = "${HOME}/.dotnet/tools/BBDown"

            [bilibili.auth]
            state_path = "~/Library/Application Support/Bot/bilibili-auth.json"
            credential_file = "$HOME/Library/Application Support/Bot/bbdown-credentials.json"
            "#,
            PathBuf::from("."),
        )
        .expect("config should parse");

        assert_eq!(config.downloads.video_dir, home.join("Movies").join("Bot"));
        assert_eq!(config.downloads.pdf_dir, home.join("Documents").join("Bot"));
        assert_eq!(
            config.downloads.social_archive_dir,
            Some(home.join("Pictures").join("Instagram Archive"))
        );
        assert_eq!(
            config.tools.bbdown,
            home.join(".dotnet").join("tools").join("BBDown")
        );
        assert_eq!(
            config.bilibili.auth.state_path,
            home.join("Library")
                .join("Application Support")
                .join("Bot")
                .join("bilibili-auth.json")
        );
        assert_eq!(
            config.bilibili.auth.credential_file,
            home.join("Library")
                .join("Application Support")
                .join("Bot")
                .join("bbdown-credentials.json")
        );
    }

    #[test]
    fn requires_chat_allowlist_by_default() {
        let err = AppConfig::from_toml_str(
            r#"
            [telegram]
            token = "token"
            "#,
            PathBuf::from("."),
        )
        .expect_err("missing allowlist should fail");

        assert!(err.to_string().contains("telegram.allowed_chat_ids"));
    }

    #[test]
    fn checks_allowed_chat_ids() {
        let config = AppConfig::from_toml_str(
            r#"
            [telegram]
            token = "token"
            allowed_chat_ids = [10, 20]
            "#,
            PathBuf::from("."),
        )
        .expect("config should parse");

        assert!(config.telegram.is_chat_allowed(10));
        assert!(!config.telegram.is_chat_allowed(30));
    }
}
