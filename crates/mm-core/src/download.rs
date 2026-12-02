use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;

use crate::cookies::{match_cookie, netscape_from_json, validate_domain};
use crate::error::{Error, Result};
use crate::events::{CoreEvent, DownloadState, NotificationLevel, SharedEventSink};
use crate::policy::{ArgTool, Policy};
use crate::runtime::{hide_console, Tool, ToolRuntime};
use crate::settings::{Settings, SiteArguments};

const MAX_CONCURRENT_DOWNLOADS: usize = 5;

// both backends have it flipped
#[doc(hidden)]
pub fn mtime_flag(backend: Backend, preserve: bool) -> Option<&'static str> {
    match (backend, preserve) {
        (Backend::YtDlp, true) => Some("--mtime"),
        (Backend::GalleryDl, false) => Some("--no-mtime"),
        _ => None,
    }
}
const DEFAULT_OUTPUT_TEMPLATE: &str = "%(title)s.%(ext)s";
const TRIM_LEN: u32 = 240;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Backend {
    #[serde(rename = "spotdl")]
    SpotDl,
    #[serde(rename = "yt-dlp")]
    YtDlp,
    #[serde(rename = "gallery-dl")]
    GalleryDl,
}

impl Backend {
    pub fn as_str(self) -> &'static str {
        match self {
            Backend::SpotDl => "spotdl",
            Backend::YtDlp => "yt-dlp",
            Backend::GalleryDl => "gallery-dl",
        }
    }

    fn tool(self) -> Tool {
        match self {
            Backend::SpotDl => Tool::SpotDl,
            Backend::YtDlp => Tool::YtDlp,
            Backend::GalleryDl => Tool::GalleryDl,
        }
    }

    fn arg_tool(self) -> ArgTool {
        match self {
            Backend::SpotDl => ArgTool::SpotDl,
            Backend::YtDlp => ArgTool::YtDlp,
            Backend::GalleryDl => ArgTool::GalleryDl,
        }
    }
}

/// Cookies supplied with a job, so a client can keep its own cookie store
/// without writing into the host's.
#[derive(Debug, Clone, Deserialize)]
pub struct JobCookie {
    pub domain: String,
    pub content: String,
}

#[derive(Debug, Clone)]
pub struct DownloadRequest {
    pub id: String,
    pub url: String,
    pub backend: Option<Backend>,
    /// Directory this job writes into. Chosen by the host (settings on desktop,
    /// account/job root on the server); core never reads a client path itself.
    pub base_dir: PathBuf,
    /// Client-supplied settings for this job; `None` uses the host's settings.
    pub settings: Option<Settings>,
    /// Client-supplied cookies for this job; `None` uses the host's cookie store.
    /// `Some` never falls back to the host's cookies.
    pub cookies: Option<Vec<JobCookie>>,
    /// Sparse settings patch applied over `settings` (or the host's settings)
    /// when the job runs, so a retry or resume keeps its per-task choices.
    pub overrides: Option<Value>,
}

/// Where a job's cookies come from: the host's cookie directory, or a file
/// materialised from the client's own store.
#[derive(Clone, Default)]
struct CookieSource {
    explicit: bool,
    file: Option<Arc<CookieFile>>,
}

struct CookieFile(PathBuf);

impl Drop for CookieFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Everything a job needs beyond the URL, shared by the probe, the download and
/// the cancellation cleanup.
#[derive(Clone)]
struct JobSpec {
    settings: Settings,
    cookies: CookieSource,
    with_cookies: bool,
    trim_filenames: Option<u32>,
    truncate_paths: bool,
}

struct ActiveDownload {
    child: tokio::process::Child,
    backend: Backend,
    base_dir: PathBuf,
    url: String,
    spec: JobSpec,
    outputs: Arc<Mutex<Vec<String>>>,
}

/// How a run ended. `Detached` means pause/cancel removed the job while the
/// process ran, so no completion event belongs to it.
enum DownloadOutcome {
    Finished(Vec<String>),
    Detached,
}

struct RetainedJob {
    backend: Backend,
    base_dir: PathBuf,
    url: String,
    spec: JobSpec,
    outputs: Arc<Mutex<Vec<String>>>,
}

struct CancelGuard {
    engine: Arc<Engine>,
    id: String,
}

impl Drop for CancelGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.engine.cancelling.lock() {
            guard.remove(&self.id);
        }
        if let Ok(mut guard) = self.engine.cancelled.lock() {
            guard.remove(&self.id);
        }
    }
}

pub struct Engine {
    runtime: Arc<ToolRuntime>,
    config_dir: PathBuf,
    app_data_dir: PathBuf,
    policy: Policy,
    sink: SharedEventSink,
    downloads: Mutex<HashMap<String, ActiveDownload>>,
    retained: Mutex<HashMap<String, RetainedJob>>,
    cancelling: Mutex<HashSet<String>>,
    cancelled: Mutex<HashSet<String>>,
    failed_lock: Mutex<()>,
    pending_lock: Mutex<()>,
    semaphore: tokio::sync::Semaphore,
}

impl Engine {
    pub fn new(
        runtime: Arc<ToolRuntime>,
        config_dir: PathBuf,
        app_data_dir: PathBuf,
        policy: Policy,
        sink: SharedEventSink,
    ) -> Arc<Self> {
        Arc::new(Self {
            runtime,
            config_dir,
            app_data_dir,
            policy,
            sink,
            downloads: Mutex::new(HashMap::new()),
            retained: Mutex::new(HashMap::new()),
            cancelling: Mutex::new(HashSet::new()),
            cancelled: Mutex::new(HashSet::new()),
            failed_lock: Mutex::new(()),
            pending_lock: Mutex::new(()),
            semaphore: tokio::sync::Semaphore::new(MAX_CONCURRENT_DOWNLOADS),
        })
    }

    pub fn policy(&self) -> Policy {
        self.policy
    }

    pub fn settings(&self) -> Settings {
        Settings::load_from(&self.config_dir)
    }

    pub fn save_settings(&self, settings: &Settings) -> Result<()> {
        settings.save_to(&self.config_dir).map_err(Error::Msg)
    }

    pub fn cookies_dir(&self) -> PathBuf {
        self.app_data_dir.join("cookies")
    }

    fn failed_downloads_path(&self) -> PathBuf {
        self.app_data_dir.join(crate::failed::FAILED_DOWNLOADS_FILE)
    }

    pub fn pending_failed_downloads(&self) -> Vec<String> {
        if !self.settings().resume_failed_downloads {
            return Vec::new();
        }
        crate::failed::read(&self.failed_downloads_path())
    }

    pub fn clear_failed_downloads(&self) -> Result<()> {
        crate::failed::clear(&self.failed_downloads_path())
    }

    fn record_failed_url(&self, url: &str) {
        if !self.settings().resume_failed_downloads {
            return;
        }
        let _guard = self.failed_lock.lock();
        if let Err(e) = crate::failed::append(&self.failed_downloads_path(), url) {
            eprintln!("[MediaMagnet] Could not save failed download {url}: {e}");
        }
    }

    fn pending_downloads_path(&self) -> PathBuf {
        self.app_data_dir
            .join(crate::pending::PENDING_DOWNLOADS_FILE)
    }

    pub fn pending_downloads(&self) -> Vec<crate::pending::PendingDownload> {
        crate::pending::read(&self.pending_downloads_path())
    }

    pub fn save_pending_downloads(&self, jobs: &[crate::pending::PendingDownload]) -> Result<()> {
        let _guard = self.pending_lock.lock();
        crate::pending::write(&self.pending_downloads_path(), jobs)
    }

    pub fn runtime(&self) -> &ToolRuntime {
        &self.runtime
    }

    pub async fn ensure_backend(&self, backend: Backend) -> Result<()> {
        self.runtime
            .resolve(backend.tool())
            .await
            .map(|_| ())
            .map_err(|e| Error::Msg(format!("{} backend unavailable: {}", backend.as_str(), e)))
    }

    /// Materialises the client's cookie for this URL into a temp file. The
    /// longest matching domain wins so `youtube.com` beats a `youtube` entry.
    fn write_job_cookies(
        &self,
        cookies: &[JobCookie],
        link: &str,
    ) -> Result<Option<Arc<CookieFile>>> {
        let Some(cookie) = matching_cookie(cookies, link) else {
            return Ok(None);
        };

        let domain = validate_domain(&cookie.domain)?;
        let content = cookie.content.trim_start();
        let body = if content.starts_with('{') || content.starts_with('[') {
            netscape_from_json(&cookie.content)?
        } else {
            cookie.content.clone()
        };

        let dir = self.app_data_dir.join("job-cookies");
        std::fs::create_dir_all(&dir)?;
        let path = dir.join(format!("{domain}-{}.txt", unique_suffix()));
        crate::cookies::write_private(&path, body.as_bytes())?;
        Ok(Some(Arc::new(CookieFile(path))))
    }

    fn emit(&self, event: CoreEvent) {
        self.sink.emit(event);
    }

    pub fn notify(&self, message: impl Into<String>) {
        self.emit(CoreEvent::Notification {
            level: NotificationLevel::Info,
            message: message.into(),
        });
    }

    fn status(&self, id: &str, value: impl Into<String>) {
        self.emit(CoreEvent::DownloadStatus {
            id: id.to_string(),
            value: value.into(),
        });
    }

    async fn base_command(&self, tool: Tool) -> Result<Command> {
        let resolved = self.runtime.resolve(tool).await?;
        let mut cmd = Command::new(resolved.program);
        // Don't leave the tool running if the command is dropped.
        cmd.kill_on_drop(true);
        hide_console(&mut cmd);
        cmd.args(resolved.args);
        for (key, value) in resolved.env {
            cmd.env(key, value);
        }
        Ok(cmd)
    }

    async fn identify(&self, url: &str, spec: &JobSpec) -> (Backend, Option<String>) {
        if url_host_is(url, "spotify.com") {
            return (Backend::SpotDl, None);
        }

        match self.probe_ytdlp(url, spec).await {
            Ok(()) => (Backend::YtDlp, None),
            Err(reason) if is_youtube(url) => {
                println!(
                    "[MediaMagnet] yt-dlp probe failed ({}); gallery-dl cannot handle YouTube, keeping yt-dlp",
                    reason
                );
                (Backend::YtDlp, None)
            }
            Err(reason) => {
                println!(
                    "[MediaMagnet] yt-dlp probe failed ({}), falling back to gallery-dl",
                    reason
                );
                (Backend::GalleryDl, Some(reason))
            }
        }
    }

    async fn apply_probe_args(&self, url: &str, spec: &JobSpec) -> Result<Command> {
        let settings = &spec.settings;
        let mut cmd = self
            .base_command(Tool::YtDlp)
            .await
            .map_err(|e| Error::Msg(format!("yt-dlp backend error: {}", e)))?;

        self.apply_args(
            &mut cmd,
            url,
            &settings.yt_global_args,
            &settings.yt_site_args,
            ArgTool::YtDlp,
        )?;
        self.apply_user_agent(&mut cmd, Backend::YtDlp, settings);
        if spec.with_cookies {
            self.apply_cookie(&mut cmd, url, Backend::YtDlp, &spec.cookies);
        }
        cmd.arg(url);
        Ok(cmd)
    }

    async fn probe_ytdlp(&self, url: &str, spec: &JobSpec) -> std::result::Result<(), String> {
        let mut cmd = self
            .apply_probe_args(url, spec)
            .await
            .map_err(|e| e.to_string())?;
        cmd.args(["--print", "title", "--no-download"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        // A hung network probe must not hold a download permit forever.
        let output =
            match tokio::time::timeout(std::time::Duration::from_secs(60), cmd.output()).await {
                Ok(Ok(output)) => output,
                Ok(Err(e)) => return Err(format!("could not run yt-dlp: {}", e)),
                Err(_) => return Err("yt-dlp probe timed out".into()),
            };
        let stderr = String::from_utf8_lossy(&output.stderr);

        if stderr.contains("Falling back on generic") {
            return Err("no dedicated extractor".into());
        }

        if output.status.success() {
            return Ok(());
        }

        let reason = stderr
            .lines()
            .rev()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .unwrap_or("unknown error")
            .to_string();
        Err(reason)
    }

    fn apply_cookie(
        &self,
        cmd: &mut Command,
        link: &str,
        backend: Backend,
        source: &CookieSource,
    ) -> bool {
        let path = if source.explicit {
            source.file.as_ref().map(|file| file.0.clone())
        } else if self.policy.cookie_store {
            match_cookie(&self.cookies_dir(), link)
        } else {
            // server: run without cookies
            None
        };
        let Some(path) = path else {
            if source.explicit || self.policy.cookie_store {
                println!("[MediaMagnet][Download] No cookies matched, ignoring...");
            }
            return false;
        };
        let Some(path_str) = path.to_str() else {
            return false;
        };
        if backend == Backend::SpotDl {
            cmd.args(["--cookie-file", path_str]);
        } else {
            cmd.args(["--cookies", path_str]);
        }
        println!("[MediaMagnet] Applied cookies from: {}", path_str);
        true
    }

    fn apply_args(
        &self,
        cmd: &mut Command,
        url: &str,
        global_args: &str,
        site_args: &[SiteArguments],
        tool: ArgTool,
    ) -> Result<()> {
        if !global_args.trim().is_empty() {
            let tokens = self
                .policy
                .filter_custom_args(tool, global_args)
                .map_err(|e| {
                    Error::Msg(format!("Configuration Error (global arguments): {}", e))
                })?;
            cmd.args(tokens);
        }

        for item in site_args {
            let applies = !item.domain.trim().is_empty()
                && url.to_lowercase().contains(&item.domain.to_lowercase());
            if applies && !item.args.trim().is_empty() {
                let tokens = self
                    .policy
                    .filter_custom_args(tool, &item.args)
                    .map_err(|e| {
                        Error::Msg(format!(
                            "Configuration Error (site [{}] arguments): {}",
                            item.domain, e
                        ))
                    })?;
                cmd.args(tokens);
                println!(
                    "[MediaMagnet] Applied custom arguments for domain [{}]: {}",
                    item.domain, item.args
                );
            }
        }

        Ok(())
    }

    fn apply_user_agent(&self, cmd: &mut Command, backend: Backend, settings: &Settings) {
        let agent = settings.user_agent.trim();
        match backend {
            Backend::SpotDl => {
                println!("[MediaMagnet][Download] User agent: not applied to spotdl")
            }
            Backend::YtDlp | Backend::GalleryDl if agent.is_empty() => {
                println!("[MediaMagnet][Download] User agent: tool default");
            }
            Backend::YtDlp => {
                println!("[MediaMagnet][Download] User agent: {}", agent);
                cmd.args(["--user-agent", agent]);
            }
            Backend::GalleryDl => {
                println!("[MediaMagnet][Download] User agent: {}", agent);
                cmd.args(["-a", agent]);
            }
        }
    }

    fn output_template(&self, settings: &Settings) -> String {
        let template = &settings.yt_output_template;
        if self.policy.allow_client_paths || !contains_separator(template) {
            template.clone()
        } else {
            DEFAULT_OUTPUT_TEMPLATE.to_string()
        }
    }

    async fn apply_download_args(
        &self,
        url: &str,
        backend: Backend,
        spec: &JobSpec,
    ) -> Result<(Command, bool)> {
        let settings = &spec.settings;
        let mut cmd = self
            .base_command(backend.tool())
            .await
            .map_err(|e| Error::Msg(format!("{} backend error: {}", backend.as_str(), e)))?;

        let youtube = is_youtube(url);

        match backend {
            Backend::SpotDl => {
                cmd.args([
                    "--simple-tui",
                    "--log-level",
                    "INFO",
                    "--output",
                    "{list-name}/",
                ]);

                if !settings.spotdl_format.is_empty() {
                    cmd.args(["--format", &settings.spotdl_format]);
                }

                if !settings.spotdl_bitrate.is_empty() {
                    cmd.args(["--bitrate", &settings.spotdl_bitrate]);
                }

                self.apply_args(
                    &mut cmd,
                    url,
                    &settings.spotdl_global_args,
                    &[],
                    backend.arg_tool(),
                )?;
            }
            Backend::YtDlp => {
                let template = self.output_template(settings);
                cmd.args([
                    "-o",
                    &template,
                    "--progress-template",
                    "%(progress)j",
                    "--newline",
                ]);
                if let Some(limit) = spec.trim_filenames {
                    cmd.args(["--trim-filenames", &limit.to_string()]);
                }

                if youtube {
                    if !settings.yt_format.is_empty() {
                        cmd.args(["-f", &settings.yt_format]);
                    }

                    if let Some(args) = recode_args(&settings.yt_recode_format) {
                        cmd.args(args);
                    }

                    if settings.yt_embed_thumbnail {
                        cmd.arg("--embed-thumbnail");
                    }

                    if settings.yt_embed_subs {
                        cmd.args(["--write-subs", "--write-auto-sub", "--embed-subs"]);
                    }

                    if settings.yt_restrict_filenames {
                        cmd.arg("--restrict-filenames");
                    }
                }

                self.apply_args(
                    &mut cmd,
                    url,
                    &settings.yt_global_args,
                    &settings.yt_site_args,
                    backend.arg_tool(),
                )?;

                cmd.args(["--print", "after_move:filepath", "--no-quiet"]);
                if let Some(flag) = mtime_flag(backend, settings.preserve_mtime) {
                    cmd.arg(flag);
                }
            }
            Backend::GalleryDl => {
                cmd.args(["-d", "."]);
                if spec.truncate_paths {
                    cmd.args([
                        "-o",
                        "directory=[\"{category}\", \"{gallery_id} {title[:120]}\"]",
                    ]);
                }
                if let Some(flag) = mtime_flag(backend, settings.preserve_mtime) {
                    cmd.arg(flag);
                }
                self.apply_args(
                    &mut cmd,
                    url,
                    &settings.gdl_global_args,
                    &settings.gdl_site_args,
                    backend.arg_tool(),
                )?;
            }
        }

        self.apply_user_agent(&mut cmd, backend, settings);

        let cookies_applied =
            spec.with_cookies && self.apply_cookie(&mut cmd, url, backend, &spec.cookies);
        cmd.arg(url);
        Ok((cmd, cookies_applied))
    }

    fn is_cancelled(&self, id: &str) -> bool {
        self.cancelled
            .lock()
            .map(|guard| guard.contains(id))
            .unwrap_or(false)
    }

    /// Runs a complete download job, emitting events as it goes. Never fails: failures
    /// are reported on the event stream, matching the desktop commands' contract.
    pub async fn run_job(self: &Arc<Self>, request: DownloadRequest) {
        let id = request.id.clone();
        if let Ok(mut guard) = self.retained.lock() {
            guard.remove(&id);
        }
        if let Ok(mut guard) = self.cancelled.lock() {
            guard.remove(&id);
        }
        if let Ok(mut guard) = self.cancelling.lock() {
            guard.insert(id.clone());
        }
        let _flight = CancelGuard {
            engine: self.clone(),
            id: id.clone(),
        };
        let lc = request.url.to_lowercase();

        if lc.contains("didg") && lc.contains("ls.i") && !lc.contains("original") {
            self.status(&id, "Skipped: Not original version");
            self.emit(CoreEvent::DownloadState {
                id,
                state: DownloadState::Finished,
            });
            return;
        }

        if !lc.starts_with("http://") && !lc.starts_with("https://") {
            self.emit(CoreEvent::DownloadError {
                id,
                value: "Invalid URL".into(),
            });
            return;
        }

        let _permit = match self.semaphore.acquire().await {
            Ok(permit) => permit,
            Err(_) => {
                self.emit(CoreEvent::DownloadError {
                    id,
                    value: "Failed to acquire download permit".into(),
                });
                return;
            }
        };
        if self.is_cancelled(&id) {
            return;
        }
        self.status(&id, "Starting...");

        let base = request.settings.clone().unwrap_or_else(|| self.settings());
        let settings = match request.overrides.as_ref() {
            Some(overrides) => match Settings::with_overrides(&base, overrides) {
                Ok(settings) => settings,
                Err(e) => {
                    self.emit(CoreEvent::DownloadError {
                        id,
                        value: format!("Invalid overrides: {e}"),
                    });
                    return;
                }
            },
            None => base,
        };
        let cookies = match request.cookies.as_deref() {
            Some(list) => match self.write_job_cookies(list, &request.url) {
                Ok(file) => CookieSource {
                    explicit: true,
                    file,
                },
                Err(e) => {
                    self.record_failed_url(&request.url);
                    self.emit(CoreEvent::DownloadError {
                        id,
                        value: format!("Cookie error: {e}"),
                    });
                    return;
                }
            },
            None => CookieSource::default(),
        };
        let spec = JobSpec {
            settings,
            cookies,
            with_cookies: true,
            trim_filenames: None,
            truncate_paths: false,
        };

        let (backend, probe_failure) = match request.backend {
            Some(backend) => (backend, None),
            None => self.identify(&request.url, &spec).await,
        };
        if self.is_cancelled(&id) {
            return;
        }

        // yt-dlp rejected the link; if gallery-dl cannot handle it either, the
        // yt-dlp reason is the one worth showing.
        let with_probe_reason = |e: String| match &probe_failure {
            Some(reason) => format!("{} (yt-dlp: {})", e, reason),
            None => e,
        };

        self.emit(CoreEvent::DownloadStarted { id: id.clone() });

        let prepared = match self.apply_download_args(&request.url, backend, &spec).await {
            Ok(prepared) => prepared,
            Err(e) => {
                if self.is_cancelled(&id) {
                    return;
                }
                self.record_failed_url(&request.url);
                self.emit(CoreEvent::DownloadError {
                    id,
                    value: e.to_string(),
                });
                return;
            }
        };
        if self.is_cancelled(&id) {
            return;
        }

        let mut succeeded = true;
        let mut detached = false;
        let mut finished_files = Vec::new();

        match self
            .download_url(
                prepared.0,
                &request.url,
                backend,
                &request.base_dir,
                &id,
                spec.clone(),
            )
            .await
        {
            Ok(DownloadOutcome::Finished(files)) => finished_files = files,
            Ok(DownloadOutcome::Detached) => detached = true,
            Err(e) if self.is_cancelled(&id) => {
                let _ = e;
                detached = true;
            }
            Err(e) => {
                let err = e.to_string();
                let gdl = backend == Backend::GalleryDl && long_dir(&err);
                if backend != Backend::SpotDl
                    && too_long(&err)
                    && (backend == Backend::YtDlp || gdl)
                {
                    println!(
                        "[MediaMagnet] Download failed ({}), retrying with shorter filenames...",
                        id
                    );
                    self.status(&id, "FAILED: Retrying with shorter filenames...");

                    let retry_spec = JobSpec {
                        trim_filenames: (backend == Backend::YtDlp).then_some(TRIM_LEN),
                        truncate_paths: backend == Backend::GalleryDl,
                        ..spec.clone()
                    };
                    match self
                        .apply_download_args(&request.url, backend, &retry_spec)
                        .await
                    {
                        Ok((trimmed_cmd, _)) => {
                            match self
                                .download_url(
                                    trimmed_cmd,
                                    &request.url,
                                    backend,
                                    &request.base_dir,
                                    &id,
                                    retry_spec,
                                )
                                .await
                            {
                                Ok(DownloadOutcome::Finished(files)) => finished_files = files,
                                Ok(DownloadOutcome::Detached) => detached = true,
                                Err(_) if self.is_cancelled(&id) => detached = true,
                                Err(e) => {
                                    println!(
                                        "[MediaMagnet] Download failed with shorter filenames ({}): {}",
                                        id, e
                                    );
                                    self.emit(CoreEvent::DownloadError {
                                        id: id.clone(),
                                        value: format!(
                                            "Download failed: {}",
                                            with_probe_reason(e.to_string())
                                        ),
                                    });
                                    succeeded = false;
                                }
                            }
                        }
                        Err(_) if self.is_cancelled(&id) => detached = true,
                        Err(e) => {
                            self.emit(CoreEvent::DownloadError {
                                id: id.clone(),
                                value: e.to_string(),
                            });
                            succeeded = false;
                        }
                    }
                } else if prepared.1 && ytdlp_cookie_retry(&err) {
                    println!(
                        "[MediaMagnet] Download failed ({}), retrying without cookies...",
                        id
                    );
                    self.status(&id, "FAILED: Retrying without cookies...");

                    let retry_spec = JobSpec {
                        with_cookies: false,
                        ..spec.clone()
                    };

                    match self
                        .apply_download_args(&request.url, backend, &retry_spec)
                        .await
                    {
                        Ok((retry_cmd, _)) => {
                            match self
                                .download_url(
                                    retry_cmd,
                                    &request.url,
                                    backend,
                                    &request.base_dir,
                                    &id,
                                    retry_spec,
                                )
                                .await
                            {
                                Ok(DownloadOutcome::Finished(files)) => finished_files = files,
                                Ok(DownloadOutcome::Detached) => detached = true,
                                Err(_) if self.is_cancelled(&id) => detached = true,
                                Err(e) => {
                                    println!(
                                        "[MediaMagnet] Download failed without cookies ({}): {}",
                                        id, e
                                    );
                                    self.emit(CoreEvent::DownloadError {
                                        id: id.clone(),
                                        value: format!(
                                            "Download failed: {}",
                                            with_probe_reason(e.to_string())
                                        ),
                                    });
                                    succeeded = false;
                                }
                            }
                        }
                        Err(_) if self.is_cancelled(&id) => detached = true,
                        Err(e) => {
                            self.emit(CoreEvent::DownloadError {
                                id: id.clone(),
                                value: e.to_string(),
                            });
                            succeeded = false;
                        }
                    }
                } else {
                    println!("[MediaMagnet] Download failed ({}): {}", id, e);
                    self.emit(CoreEvent::DownloadError {
                        id: id.clone(),
                        value: format!("Download failed: {}", with_probe_reason(e.to_string())),
                    });
                    succeeded = false;
                }
            }
        }

        if self.is_cancelled(&id) {
            return;
        }

        if succeeded && !detached {
            self.emit(CoreEvent::DownloadFinished {
                id,
                files: finished_files,
            });
        } else if !succeeded && !detached {
            self.record_failed_url(&request.url);
        }
    }

    async fn download_url(
        self: &Arc<Self>,
        mut cmd: Command,
        link: &str,
        backend: Backend,
        base_dir: &Path,
        id: &str,
        spec: JobSpec,
    ) -> Result<DownloadOutcome> {
        let id = id.to_string();
        std::fs::create_dir_all(base_dir)?;
        cmd.current_dir(base_dir);
        let started_at = SystemTime::now();
        let output_files = Arc::new(Mutex::new(Vec::<String>::new()));

        let total_urls = if backend == Backend::GalleryDl {
            println!("\n[MediaMagnet][gallery-dl] Counting total urls...");
            let mut count_cmd = self.base_command(Tool::GalleryDl).await?;
            if spec.with_cookies {
                self.apply_cookie(&mut count_cmd, link, backend, &spec.cookies);
            }
            if let Err(e) = self.apply_args(
                &mut count_cmd,
                link,
                &spec.settings.gdl_global_args,
                &spec.settings.gdl_site_args,
                ArgTool::GalleryDl,
            ) {
                println!("[MediaMagnet][gallery-dl] Count arguments failed: {}", e);
            }
            if !spec.settings.user_agent.is_empty() {
                count_cmd.args(["-a", &spec.settings.user_agent]);
            }
            count_cmd.current_dir(base_dir);
            count_cmd.arg("-g").arg(link);

            // Nothing to cancel yet; cap the listing and fall back to an unknown total.
            match tokio::time::timeout(std::time::Duration::from_secs(30), count_cmd.output()).await
            {
                Ok(Ok(out)) => String::from_utf8_lossy(&out.stdout)
                    .lines()
                    .filter(|l| !l.trim().is_empty() && !l.trim().starts_with('|'))
                    .count(),
                _ => 0,
            }
        } else {
            0
        };

        if self.is_cancelled(&id) {
            return Ok(DownloadOutcome::Detached);
        }

        let mut child = cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;

        let stdout = child.stdout.take().ok_or("missing stdout")?;
        let stderr = child.stderr.take().ok_or("missing stderr")?;

        let mut cancelled_child: Option<tokio::process::Child> = None;
        {
            let mut guard = self.downloads.lock().map_err(|_| Error::Lock)?;
            if self.is_cancelled(&id) {
                cancelled_child = Some(child);
            } else {
                guard.insert(
                    id.clone(),
                    ActiveDownload {
                        child,
                        backend,
                        base_dir: base_dir.to_path_buf(),
                        url: link.to_string(),
                        spec,
                        outputs: output_files.clone(),
                    },
                );
            }
        }
        if let Some(mut child) = cancelled_child {
            let _ = child.kill().await;
            let _ = child.wait().await;
            return Ok(DownloadOutcome::Detached);
        }

        let mut out_reader = BufReader::new(stdout).lines();
        let mut err_reader = BufReader::new(stderr).lines();

        if backend == Backend::GalleryDl {
            println!(
                "[MediaMagnet][Download] Found {} total items to download",
                total_urls
            );
        }

        let already_downloaded = Arc::new(AtomicBool::new(false));
        let ad_out = already_downloaded.clone();
        let sink_out = self.sink.clone();
        let id_out = id.clone();
        let base_out = base_dir.to_path_buf();
        let files_out = output_files.clone();
        let filename_error = Arc::new(Mutex::new(None::<String>));
        let filename_out = filename_error.clone();

        let out_handle = tokio::spawn(async move {
            match backend {
                Backend::SpotDl => {
                    let mut total_songs: i32 = 1;

                    while let Ok(Some(line)) = out_reader.next_line().await {
                        println!("[spotdl] {}", line);

                        if let Some(rest) = line.strip_prefix("Found ") {
                            if let Some(count_str) = rest.split_whitespace().next() {
                                if let Ok(n) = count_str.parse::<i32>() {
                                    total_songs = n;
                                }
                            }
                            continue;
                        }

                        if line.trim().ends_with("complete") {
                            if let Some((num, rest)) = line.trim().split_once('/') {
                                if let (Ok(done), Ok(total)) = (
                                    num.trim().parse::<i32>(),
                                    rest.split_whitespace().next().unwrap_or("0").parse::<i32>(),
                                ) {
                                    if total > 0 {
                                        total_songs = total;
                                    }
                                    let denom = if total_songs > 0 { total_songs } else { 1 };
                                    let pct = ((done as f64 / denom as f64) * 100.0).min(100.0);

                                    sink_out.emit(CoreEvent::DownloadProgress {
                                        id: id_out.clone(),
                                        value: pct,
                                    });
                                    sink_out.emit(CoreEvent::DownloadStatus {
                                        id: id_out.clone(),
                                        value: format!("{}/{} complete", done as u64, total as u64),
                                    });
                                    continue;
                                }
                            }
                        }

                        if !line.contains("other audio") || !line.contains("http") {
                            sink_out.emit(CoreEvent::DownloadStatus {
                                id: id_out.clone(),
                                value: line,
                            });
                        }
                    }

                    sink_out.emit(CoreEvent::DownloadProgress {
                        id: id_out,
                        value: 100.0,
                    });
                }

                Backend::YtDlp => {
                    while let Ok(Some(line)) = out_reader.next_line().await {
                        // `--print after_move:filepath` prints the final path as a
                        // plain line; keep it out of the status stream.
                        if !line.trim_start().starts_with('{')
                            && record_output_file(&files_out, &base_out, &line)
                        {
                            println!("{:#}", line);
                            continue;
                        }
                        if !line.contains('{') {
                            println!("{:#}", line);
                        }
                        if line.contains("has already been downloaded") {
                            ad_out.store(true, Ordering::Relaxed);
                        }
                        if let Ok(json) = serde_json::from_str::<serde_json::Value>(&line) {
                            if let (Some("downloading"), Some(percent)) = (
                                json.get("status").and_then(|s| s.as_str()),
                                json.get("_percent").and_then(|p| p.as_f64()),
                            ) {
                                sink_out.emit(CoreEvent::DownloadProgress {
                                    id: id_out.clone(),
                                    value: percent,
                                });

                                let mut msg = String::new();
                                if let Some(p) = json.get("_percent_str").and_then(|p| p.as_str()) {
                                    write!(msg, "Downloading: {}", strip_ansi_codes(p)).ok();
                                }
                                if let Some(s) = json.get("_speed_str").and_then(|s| s.as_str()) {
                                    write!(msg, " Speed: {}", strip_ansi_codes(s)).ok();
                                }
                                if let Some(e) = json.get("_eta_str").and_then(|e| e.as_str()) {
                                    write!(msg, " ETA: {}", strip_ansi_codes(e)).ok();
                                }

                                sink_out.emit(CoreEvent::DownloadStatus {
                                    id: id_out.clone(),
                                    value: msg,
                                });
                            } else if json.get("status").and_then(|s| s.as_str())
                                == Some("finished")
                            {
                                sink_out.emit(CoreEvent::DownloadProgress {
                                    id: id_out.clone(),
                                    value: 100.0,
                                });
                                sink_out.emit(CoreEvent::DownloadStatus {
                                    id: id_out.clone(),
                                    value: "Download finished".into(),
                                });
                            }
                        } else {
                            sink_out.emit(CoreEvent::DownloadStatus {
                                id: id_out.clone(),
                                value: line,
                            });
                        }
                    }
                }

                Backend::GalleryDl => {
                    let mut downloaded = 0usize;

                    while let Ok(Some(line)) = out_reader.next_line().await {
                        if too_long(&line) {
                            if let Ok(mut slot) = filename_out.lock() {
                                *slot = Some(line.clone());
                            }
                        }

                        // gallery-dl prints each finished file path on stdout.
                        record_output_file(&files_out, &base_out, &line);

                        sink_out.emit(CoreEvent::DownloadStatus {
                            id: id_out.clone(),
                            value: line.clone(),
                        });

                        if !line.trim_start().starts_with('#') && !line.trim().is_empty() {
                            downloaded += 1;
                            let pct = if total_urls > 0 {
                                (downloaded as f64 / total_urls as f64) * 100.0
                            } else {
                                0.0
                            };
                            sink_out.emit(CoreEvent::DownloadProgress {
                                id: id_out.clone(),
                                value: pct.min(100.0),
                            });
                        }
                    }
                }
            }
        });

        let sink_err = self.sink.clone();
        let id_err = id.clone();
        let filename_err = filename_error.clone();
        let engine_err = self.clone();
        let kill_id = id.clone();
        let err_handle = tokio::spawn(async move {
            let mut error = String::new();
            let mut challenge_failed = false;
            let mut warnings: Vec<String> = Vec::new();

            while let Ok(Some(line)) = err_reader.next_line().await {
                println!("{:#}", line);
                let line_l = line.to_lowercase();

                if line_l.contains("n challenge solving failed") {
                    challenge_failed = true;
                }

                let clean = strip_ansi_codes(&line);
                let warning = clean.trim();
                if warning.to_lowercase().starts_with("warning")
                    && !warnings.iter().any(|w| w == warning)
                {
                    warnings.push(warning.to_string());
                }

                if too_long(&line) {
                    if let Ok(mut slot) = filename_err.lock() {
                        *slot = Some(line.clone());
                    }
                    // A long directory affects every remaining item; stop now.
                    // A long individual filename should not abort the others.
                    if long_dir(&line) {
                        if let Ok(mut guard) = engine_err.downloads.lock() {
                            if let Some(entry) = guard.get_mut(&kill_id) {
                                let _ = entry.child.start_kill();
                            }
                        }
                    }
                }

                if line_l.contains("[error") || line_l.contains("error:") {
                    error = line.clone();
                }

                if backend != Backend::YtDlp
                    || line_l.contains("downloaded")
                    || line_l.contains("merged")
                {
                    sink_err.emit(CoreEvent::DownloadStatus {
                        id: id_err.clone(),
                        value: line,
                    });
                } else {
                    let level = if line_l.starts_with("error") {
                        NotificationLevel::Error
                    } else if line_l.starts_with("warning") {
                        NotificationLevel::Warning
                    } else {
                        NotificationLevel::Info
                    };
                    sink_err.emit(CoreEvent::Notification {
                        level,
                        message: line,
                    });
                }
            }
            let error = ytdlp_challenge(error, challenge_failed);
            with_warnings(error, &warnings)
        });

        let mut exit_status: Option<std::process::ExitStatus> = None;
        let mut detached = false;

        loop {
            tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
            let mut guard = self.downloads.lock().map_err(|_| Error::Lock)?;

            if !guard.contains_key(&id) {
                detached = true;
                break;
            }

            match guard.get_mut(&id).unwrap().child.try_wait() {
                Ok(Some(status)) => {
                    exit_status = Some(status);
                    guard.remove(&id);
                    break;
                }
                Err(_) => {
                    // Don't leave an orphan if reaping fails.
                    if let Some(mut entry) = guard.remove(&id) {
                        let _ = entry.child.start_kill();
                    }
                    break;
                }
                Ok(None) => {}
            }
        }

        let (_, err) = tokio::join!(out_handle, err_handle);
        if detached {
            return Ok(DownloadOutcome::Detached);
        }
        let error = err.unwrap_or_default();
        let filename_error = filename_error
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();

        if backend == Backend::GalleryDl {
            self.postprocess_directlink(base_dir)?;

            // gallery-dl moves direct links after downloading, so the paths the
            // reader saw are no longer where the file ended up.
            let mut files = output_files.lock().unwrap_or_else(|e| e.into_inner());
            for file in files.iter_mut() {
                if let Some(name) = file.strip_prefix("directlink/") {
                    let domain = name.split('_').next().unwrap_or("unknown");
                    *file = format!("{domain}/{name}");
                }
            }
        }

        if let Some(message) = filename_error {
            let keep_files = !long_dir(&message)
                && !output_files
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .is_empty();
            if !keep_files {
                return Err(message.into());
            }
            println!(
                "[MediaMagnet] Skipped a file with an overlong name, keeping the others: {}",
                message
            );
            return Ok(DownloadOutcome::Finished(collect_files(
                base_dir,
                &output_files,
                started_at,
            )?));
        }

        if let Some(status) = exit_status {
            if !status.success() && !already_downloaded.load(Ordering::Relaxed) {
                if !error.trim().is_empty() {
                    return Err(error.into());
                } else {
                    return Err(Error::Msg(format!(
                        "{} process exited with error ({})",
                        backend.as_str(),
                        status
                    )));
                }
            }
        }

        Ok(DownloadOutcome::Finished(collect_files(
            base_dir,
            &output_files,
            started_at,
        )?))
    }

    fn postprocess_directlink(&self, base_dir: &Path) -> Result<()> {
        let dl_path = base_dir.join("directlink");
        if dl_path.exists() && dl_path.is_dir() {
            for entry in std::fs::read_dir(&dl_path)? {
                let path = entry?.path();
                if path.is_file() {
                    if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                        if name.to_lowercase().contains("part") {
                            continue;
                        }
                        let domain = name.split('_').next().unwrap_or("unknown");
                        if domain.is_empty()
                            || domain == "."
                            || domain == ".."
                            || domain.contains(['/', '\\', '\0'])
                        {
                            continue;
                        }
                        let domain_dir = base_dir.join(domain);
                        // Idempotent: concurrent jobs can target the same host directory.
                        std::fs::create_dir_all(&domain_dir)?;
                        std::fs::rename(&path, domain_dir.join(name))?;
                    }
                }
            }
            if dl_path.read_dir()?.next().is_none() {
                std::fs::remove_dir(dl_path)?;
            }
        }
        Ok(())
    }

    async fn clean_tempfiles(
        &self,
        base: &Path,
        url: &str,
        backend: Backend,
        spec: &JobSpec,
    ) -> Result<()> {
        match backend {
            Backend::SpotDl => return Ok(()),
            Backend::YtDlp => {
                let mut cmd = self.base_command(Tool::YtDlp).await?;
                if spec.with_cookies {
                    self.apply_cookie(&mut cmd, url, backend, &spec.cookies);
                }
                let template = self.output_template(&spec.settings);
                cmd.args(["-o", &template, "--print", "filename", "--no-download", url]);
                if let Some(limit) = spec.trim_filenames {
                    cmd.args(["--trim-filenames", &limit.to_string()]);
                }
                cmd.current_dir(base);

                let out =
                    match tokio::time::timeout(std::time::Duration::from_secs(15), cmd.output())
                        .await
                    {
                        Ok(Ok(out)) => out,
                        // Cancellation must not wait on another network probe.
                        _ => return Ok(()),
                    };
                for line in String::from_utf8_lossy(&out.stdout)
                    .lines()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let target = base.join(Path::new(line).file_name().unwrap_or_default());
                    for suffix in ["part", "ytdl"] {
                        let path = match target.extension() {
                            Some(ext) => target.with_extension(format!(
                                "{}.{}",
                                ext.to_string_lossy(),
                                suffix
                            )),
                            None => target.with_extension(suffix),
                        };
                        if path.is_file() {
                            let _ = std::fs::remove_file(&path);
                        }
                    }
                }
            }
            Backend::GalleryDl => {
                let mut cmd = self.base_command(Tool::GalleryDl).await?;
                if spec.with_cookies {
                    self.apply_cookie(&mut cmd, url, backend, &spec.cookies);
                }
                if spec.truncate_paths {
                    cmd.args([
                        "-o",
                        "directory=[\"{category}\", \"{gallery_id} {title[:120]}\"]",
                    ]);
                }
                cmd.args(["-s", "-d", ".", "--print", "{_directory}", url])
                    .current_dir(base);

                let out =
                    match tokio::time::timeout(std::time::Duration::from_secs(15), cmd.output())
                        .await
                    {
                        Ok(Ok(out)) => out,
                        _ => return Ok(()),
                    };
                let mut deleted = HashSet::new();
                for line in String::from_utf8_lossy(&out.stdout)
                    .lines()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let mut parts = Path::new(line).components().filter_map(|c| {
                        if let Component::Normal(s) = c {
                            Some(s.to_owned())
                        } else {
                            None
                        }
                    });
                    if let (Some(a), Some(b)) = (parts.next(), parts.next()) {
                        let sub = base.join(a).join(b);
                        if deleted.insert(sub.clone()) && sub.starts_with(base) && sub.is_dir() {
                            let _ = std::fs::remove_dir_all(&sub);
                        }
                    }
                }
            }
        }

        Ok(())
    }

    pub async fn pause(&self, id: &str) -> Result<()> {
        let entry = self.downloads.lock().map_err(|_| Error::Lock)?.remove(id);

        match entry {
            Some(mut entry) => {
                entry
                    .child
                    .kill()
                    .await
                    .map_err(|e| Error::Msg(format!("Kill failed: {}", e)))?;
                entry
                    .child
                    .wait()
                    .await
                    .map_err(|e| Error::Msg(format!("Wait failed: {}", e)))?;
                if let Ok(mut guard) = self.retained.lock() {
                    guard.insert(
                        id.to_string(),
                        RetainedJob {
                            backend: entry.backend,
                            base_dir: entry.base_dir.clone(),
                            url: entry.url.clone(),
                            spec: entry.spec.clone(),
                            outputs: entry.outputs.clone(),
                        },
                    );
                }
                self.status(id, "Paused");
                self.emit(CoreEvent::DownloadState {
                    id: id.to_string(),
                    state: DownloadState::Paused,
                });
                Ok(())
            }
            None => Err(Error::Msg(format!("No active download with id: {}", id))),
        }
    }

    pub async fn cancel(&self, id: &str) -> Result<()> {
        let (entry, retained, should_emit) = {
            let mut downloads = self.downloads.lock().map_err(|_| Error::Lock)?;
            let mut retained_map = self.retained.lock().map_err(|_| Error::Lock)?;
            let cancelling = self.cancelling.lock().map_err(|_| Error::Lock)?;
            let mut cancelled = self.cancelled.lock().map_err(|_| Error::Lock)?;

            let entry = downloads.remove(id);
            let retained = retained_map.remove(id);
            let running = cancelling.contains(id);

            let should_emit = if entry.is_some() || retained.is_some() {
                if running {
                    cancelled.insert(id.to_string());
                }
                true
            } else if running {
                cancelled.insert(id.to_string())
            } else {
                false
            };

            (entry, retained, should_emit)
        };

        if !should_emit {
            return Ok(());
        }

        if let Some(mut entry) = entry {
            let _ = entry.child.kill().await;
            let _ = entry.child.wait().await;
            let outputs = entry
                .outputs
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            clean_output_dirs(&entry.base_dir, &outputs);
            let _ = self
                .clean_tempfiles(&entry.base_dir, &entry.url, entry.backend, &entry.spec)
                .await;
        } else if let Some(job) = retained {
            let outputs = job
                .outputs
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            clean_output_dirs(&job.base_dir, &outputs);
            let _ = self
                .clean_tempfiles(&job.base_dir, &job.url, job.backend, &job.spec)
                .await;
        }

        self.emit(CoreEvent::DownloadError {
            id: id.to_string(),
            value: "Download cancelled and files permanently deleted".into(),
        });
        self.emit(CoreEvent::DownloadState {
            id: id.to_string(),
            state: DownloadState::Cancelled,
        });
        Ok(())
    }

    pub fn is_retained(&self, id: &str) -> bool {
        self.retained
            .lock()
            .map(|guard| guard.contains_key(id))
            .unwrap_or(false)
    }

    pub async fn cancel_all(&self) -> Result<()> {
        let (children, paused, pending) = {
            let mut downloads = self.downloads.lock().map_err(|_| Error::Lock)?;
            let mut retained_map = self.retained.lock().map_err(|_| Error::Lock)?;
            let cancelling = self.cancelling.lock().map_err(|_| Error::Lock)?;
            let mut cancelled = self.cancelled.lock().map_err(|_| Error::Lock)?;

            let children: Vec<(String, ActiveDownload)> = downloads.drain().collect();
            let paused: Vec<(String, RetainedJob)> = retained_map.drain().collect();
            for (id, _) in &children {
                if cancelling.contains(id) {
                    cancelled.insert(id.clone());
                }
            }
            let pending: Vec<String> = cancelling
                .iter()
                .filter(|id| !children.iter().any(|(cid, _)| cid == *id))
                .filter(|id| cancelled.insert((*id).clone()))
                .cloned()
                .collect();
            (children, paused, pending)
        };

        for (id, mut entry) in children {
            if let Err(e) = entry.child.kill().await {
                eprintln!("[MediaMagnet] Failed to kill {}: {}", id, e);
            }
            let _ = entry.child.wait().await;
            let outputs = entry
                .outputs
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            clean_output_dirs(&entry.base_dir, &outputs);

            // Match `cancel`: leave no partial files behind.
            if let Err(e) = self
                .clean_tempfiles(&entry.base_dir, &entry.url, entry.backend, &entry.spec)
                .await
            {
                eprintln!("[MediaMagnet] Cleanup failed during cancel-all: {}", e);
            }

            self.emit(CoreEvent::DownloadError {
                id: id.clone(),
                value: "Download cancelled".into(),
            });
            self.emit(CoreEvent::DownloadState {
                id,
                state: DownloadState::Cancelled,
            });
        }

        for (id, job) in paused {
            let outputs = job
                .outputs
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            clean_output_dirs(&job.base_dir, &outputs);
            let _ = self
                .clean_tempfiles(&job.base_dir, &job.url, job.backend, &job.spec)
                .await;
            self.emit(CoreEvent::DownloadError {
                id: id.clone(),
                value: "Download cancelled".into(),
            });
            self.emit(CoreEvent::DownloadState {
                id,
                state: DownloadState::Cancelled,
            });
        }

        for id in pending {
            self.emit(CoreEvent::DownloadError {
                id: id.clone(),
                value: "Download cancelled".into(),
            });
            self.emit(CoreEvent::DownloadState {
                id,
                state: DownloadState::Cancelled,
            });
        }

        Ok(())
    }

    pub fn active_ids(&self) -> Vec<String> {
        let Ok(downloads) = self.downloads.lock() else {
            return Vec::new();
        };
        let Ok(cancelling) = self.cancelling.lock() else {
            return downloads.keys().cloned().collect();
        };
        let Ok(cancelled) = self.cancelled.lock() else {
            return downloads.keys().cloned().collect();
        };
        let mut ids: Vec<String> = downloads.keys().cloned().collect();
        for id in cancelling.iter() {
            if !cancelled.contains(id) && !ids.contains(id) {
                ids.push(id.clone());
            }
        }
        ids
    }
}

fn url_host(link: &str) -> Option<String> {
    let host = url::Url::parse(link).ok()?.host_str()?.to_ascii_lowercase();
    Some(host.trim_start_matches("www.").to_string())
}

#[doc(hidden)]
pub fn url_host_is(link: &str, domain: &str) -> bool {
    let Some(host) = url_host(link) else {
        return false;
    };
    host == domain || host.ends_with(&format!(".{domain}"))
}

#[doc(hidden)]
pub fn is_youtube(link: &str) -> bool {
    url_host_is(link, "youtube.com")
        || url_host_is(link, "youtu.be")
        || url_host_is(link, "yt.be")
        || url_host_is(link, "youtube-nocookie.com")
}

#[doc(hidden)]
pub fn matching_cookie<'a>(cookies: &'a [JobCookie], link: &str) -> Option<&'a JobCookie> {
    let host = url::Url::parse(link).ok()?.host_str()?.to_lowercase();
    let host = host.trim_end_matches('.').to_string();
    cookies
        .iter()
        .filter(|cookie| {
            let domain = cookie.domain.trim().to_lowercase();
            !domain.is_empty() && crate::cookies::host_matches(&host, &domain)
        })
        .max_by_key(|cookie| cookie.domain.trim().len())
}

fn unique_suffix() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{nanos:x}-{:x}", COUNTER.fetch_add(1, Ordering::Relaxed))
}

// Extra yt-dlp arguments for a post-processing conversion,
// or "None" to keep the downloaded streams as they are
#[doc(hidden)]
pub fn recode_args(format: &str) -> Option<&'static [&'static str]> {
    match format.trim().to_lowercase().as_str() {
        "mp4" => Some(&["--recode-video", "mp4"]),
        "mkv" => Some(&["--recode-video", "mkv"]),
        "webm" => Some(&["--recode-video", "webm"]),
        "mp3" => Some(&["-x", "--audio-format", "mp3", "--audio-quality", "0"]),
        "m4a" => Some(&["-x", "--audio-format", "m4a", "--audio-quality", "0"]),
        "opus" => Some(&["-x", "--audio-format", "opus", "--audio-quality", "0"]),
        "flac" => Some(&["-x", "--audio-format", "flac", "--audio-quality", "0"]),
        "wav" => Some(&["-x", "--audio-format", "wav"]),
        _ => None,
    }
}

#[doc(hidden)]
pub fn contains_separator(template: &str) -> bool {
    let bytes = template.as_bytes();
    template.contains('/')
        || template.contains('\\')
        || (bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
}

fn strip_ansi_codes(s: &str) -> std::borrow::Cow<'_, str> {
    static RE: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"\x1b\[[0-9;]*m").unwrap());
    RE.replace_all(s, "")
}

fn record_output_file(files: &Mutex<Vec<String>>, base_dir: &Path, line: &str) -> bool {
    let line = strip_ansi_codes(line);
    let line = line.trim();
    if line.is_empty()
        || line.starts_with('[')
        || line.starts_with('#')
        || line.starts_with('{')
        || line.contains("://")
    {
        return false;
    }

    let candidate = Path::new(line);
    let path = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        base_dir.join(candidate)
    };
    let (Ok(path), Ok(base)) = (path.canonicalize(), base_dir.canonicalize()) else {
        return false;
    };
    if !path.is_file() {
        return false;
    }
    let Ok(relative) = path.strip_prefix(&base) else {
        return false;
    };
    let relative = relative
        .components()
        .map(|part| part.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/");
    if relative.is_empty() {
        return false;
    }

    let mut files = files
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if !files.contains(&relative) {
        files.push(relative);
    }
    true
}

#[doc(hidden)]
pub fn ytdlp_challenge(error: String, challenge_failed: bool) -> String {
    if !challenge_failed {
        return error;
    }
    let hint =
        "hint: YouTube's JavaScript challenge could not be solved; update yt-dlp and yt-dlp-ejs";
    if error.trim().is_empty() {
        hint.to_string()
    } else {
        format!("{error} ({hint})")
    }
}

#[doc(hidden)]
pub fn with_warnings(mut error: String, warnings: &[String]) -> String {
    if warnings.is_empty() || error.trim().is_empty() {
        return error;
    }
    error.push_str("\nWarnings:");
    for warning in warnings {
        error.push('\n');
        error.push_str(warning);
    }
    error
}

#[doc(hidden)]
pub fn ytdlp_cookie_retry(error: &str) -> bool {
    // Only the error line decides; warnings smuggled into the message must not
    // trigger a pointless retry.
    let error = error.lines().next().unwrap_or_default().to_lowercase();
    [
        "cookie",
        "sign in",
        "log in",
        "login",
        "private video",
        "members-only",
        "http error 401",
        "http error 403",
    ]
    .iter()
    .any(|needle| error.contains(needle))
}

pub fn too_long(message: &str) -> bool {
    let message = message.to_ascii_lowercase();
    [
        "file name too long",
        "filename too long",
        "enametoolong",
        "errno 36",
        "os error 36",
        "error 36",
    ]
    .iter()
    .any(|needle| message.contains(needle))
}

/// Whether the overlong component is a directory shared by the job.
pub fn long_dir(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    let Some(index) = lower.find("file name too long:") else {
        return false;
    };
    let path = message[index + "file name too long:".len()..]
        .trim()
        .trim_matches(|c| c == '\'' || c == '"');
    if path.ends_with(['/', '\\']) {
        return true;
    }
    let parts: Vec<&str> = path
        .split(['/', '\\'])
        .filter(|part| !part.is_empty() && *part != ".")
        .collect();
    parts
        .iter()
        .max_by_key(|part| part.len())
        .is_some_and(|longest| parts.last() != Some(longest))
}

/// Fallback for backends that do not print paths (spotdl): every file written
/// after the job started, relative to `base_dir`.
fn collect_files(
    base_dir: &Path,
    output_files: &Arc<Mutex<Vec<String>>>,
    started_at: std::time::SystemTime,
) -> Result<Vec<String>> {
    let mut files = output_files
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    if files.is_empty() {
        files = scan_recent_files(base_dir, started_at);
    }
    files.sort();
    files.dedup();
    Ok(files)
}

fn clean_output_dirs(base: &Path, outputs: &[String]) {
    let base = base.canonicalize().unwrap_or_else(|_| base.to_path_buf());
    let mut removed = HashSet::new();
    for relative in outputs {
        let relative = relative.replace('\\', "/");
        if relative.split('/').any(|part| part == "..") {
            continue;
        }
        let file = base.join(relative.trim_start_matches("./"));
        if !file.starts_with(&base) {
            continue;
        }
        let _ = std::fs::remove_file(&file);
        let Some(parent) = file.parent() else {
            continue;
        };
        let depth = parent
            .strip_prefix(&base)
            .ok()
            .map(|path| {
                path.components()
                    .filter(|part| matches!(part, Component::Normal(_)))
                    .count()
            })
            .unwrap_or(0);
        if depth >= 2 && removed.insert(parent.to_path_buf()) {
            let _ = std::fs::remove_dir_all(parent);
            if let Some(grand) = parent.parent() {
                if grand != base {
                    let _ = std::fs::remove_dir(grand);
                }
            }
        }
    }
}

fn scan_recent_files(base_dir: &Path, since: std::time::SystemTime) -> Vec<String> {
    let Ok(base) = base_dir.canonicalize() else {
        return Vec::new();
    };

    let mut found = Vec::new();
    let mut stack = vec![(base.clone(), 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        if depth > 4 {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                continue;
            }
            let path = entry.path();
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            if metadata.is_dir() {
                stack.push((path, depth + 1));
                continue;
            }
            if !metadata.is_file() {
                continue;
            }

            let recent = metadata
                .modified()
                .ok()
                .and_then(|modified| modified.checked_add(std::time::Duration::from_secs(2)))
                .map(|modified| modified >= since)
                .unwrap_or(false);
            if !recent {
                continue;
            }

            let extension = path
                .extension()
                .and_then(|extension| extension.to_str())
                .unwrap_or("")
                .to_lowercase();
            if matches!(
                extension.as_str(),
                "part" | "ytdl" | "temp" | "tmp" | "m3u" | "m3u8"
            ) {
                continue;
            }

            if let Ok(relative) = path.strip_prefix(&base) {
                found.push(
                    relative
                        .components()
                        .map(|part| part.as_os_str().to_string_lossy())
                        .collect::<Vec<_>>()
                        .join("/"),
                );
            }
        }
    }
    found
}
