use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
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
    stop_tx: tokio::sync::oneshot::Sender<tokio::sync::oneshot::Sender<()>>,
    backend: Backend,
    base: PathBuf,
    url: String,
    spec: JobSpec,
    files: Arc<Mutex<Vec<String>>>,
}

struct CachedSettings {
    modified: Option<SystemTime>,
    len: Option<u64>,
    settings: Settings,
}

/// Detached means pause/cancel removed the job while it ran.
enum Outcome {
    Finished(Vec<String>),
    Detached,
}

struct RetainedJob {
    backend: Backend,
    base: PathBuf,
    url: String,
    spec: JobSpec,
    files: Arc<Mutex<Vec<String>>>,
}

struct LiveGuard {
    eng: Arc<Engine>,
    id: String,
    generation: u64,
}

impl Drop for LiveGuard {
    fn drop(&mut self) {
        if let Ok(mut g) = self.eng.live.lock() {
            if g.get(&self.id) == Some(&self.generation) {
                g.remove(&self.id);
                if let Ok(mut can) = self.eng.cancelled.lock() {
                    can.remove(&self.id);
                }
            }
        }
    }
}

pub struct Engine {
    runtime: Arc<ToolRuntime>,
    config_dir: PathBuf,
    app_data_dir: PathBuf,
    policy: Policy,
    sink: SharedEventSink,
    settings_cache: Mutex<Option<CachedSettings>>,
    downloads: Mutex<HashMap<String, ActiveDownload>>,
    retained: Mutex<HashMap<String, RetainedJob>>,
    live: Mutex<HashMap<String, u64>>,
    live_seq: AtomicU64,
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
            settings_cache: Mutex::new(None),
            downloads: Mutex::new(HashMap::new()),
            retained: Mutex::new(HashMap::new()),
            live: Mutex::new(HashMap::new()),
            live_seq: AtomicU64::new(1),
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
        let mut cache = self.settings_cache.lock().unwrap_or_else(|e| e.into_inner());
        let (modified, len) = settings_stamp(&self.config_dir);
        if let Some(cached) = cache.as_ref() {
            if cached.modified == modified && cached.len == len {
                return cached.settings.clone();
            }
        }
        let loaded = Settings::load_from(&self.config_dir);
        *cache = Some(CachedSettings {
            modified,
            len,
            settings: loaded.clone(),
        });
        loaded
    }

    pub fn save_settings(&self, settings: &Settings) -> Result<()> {
        let mut cache = self.settings_cache.lock().unwrap_or_else(|e| e.into_inner());
        settings.save_to(&self.config_dir).map_err(Error::Msg)?;
        let (modified, len) = settings_stamp(&self.config_dir);
        *cache = Some(CachedSettings {
            modified,
            len,
            settings: settings.clone(),
        });
        Ok(())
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
        if is_youtube(url) {
            return (Backend::YtDlp, None);
        }

        match self.probe_ytdlp(url, spec).await {
            Ok(()) => (Backend::YtDlp, None),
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
            let applies = site_arg_matches(url, &item.domain);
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
        self.cancelled.lock().map(|g| g.contains(id)).unwrap_or(false)
    }

    /// Runs a complete download job, reporting outcomes via the event stream.
    pub async fn run_job(self: &Arc<Self>, req: DownloadRequest) {
        let id = req.id.clone();
        if let Ok(mut g) = self.retained.lock() {
            g.remove(&id);
        }
        if let Ok(mut g) = self.cancelled.lock() {
            g.remove(&id);
        }
        let generation = self.live_seq.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut g) = self.live.lock() {
            g.insert(id.clone(), generation);
        }
        let _flight = LiveGuard {
            eng: self.clone(),
            id: id.clone(),
            generation,
        };
        let lc = req.url.to_lowercase();

        if lc.contains("didg") && lc.contains("ls.i") && !lc.contains("original") {
            self.status(&id, "Skipped: Not original version");
            self.emit(CoreEvent::DownloadState {
                id,
                state: DownloadState::Finished,
            });
            return;
        }

        if parse_http_url(&req.url).is_none() {
            self.emit(CoreEvent::DownloadError {
                id,
                value: "Invalid URL".into(),
            });
            return;
        }

        let _permit = match self.semaphore.acquire().await {
            Ok(p) => p,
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

        let base = req.settings.clone().unwrap_or_else(|| self.settings());
        let settings = match req.overrides.as_ref() {
            Some(ov) => match Settings::with_overrides(&base, ov) {
                Ok(s) => s,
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
        let cookies = match req.cookies.as_deref() {
            Some(list) => match self.write_job_cookies(list, &req.url) {
                Ok(file) => CookieSource {
                    explicit: true,
                    file,
                },
                Err(e) => {
                    self.record_failed_url(&req.url);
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

        let (backend, probe_err) = match req.backend {
            Some(b) => (b, None),
            None => self.identify(&req.url, &spec).await,
        };
        if self.is_cancelled(&id) {
            return;
        }

        self.emit(CoreEvent::DownloadStarted { id: id.clone() });

        let (cmd, cookies_used) = match self.apply_download_args(&req.url, backend, &spec).await {
            Ok(res) => res,
            Err(e) => {
                if !self.is_cancelled(&id) {
                    self.record_failed_url(&req.url);
                    self.emit(CoreEvent::DownloadError {
                        id,
                        value: e.to_string(),
                    });
                }
                return;
            }
        };
        if self.is_cancelled(&id) {
            return;
        }

        let res = self
            .download_url(cmd, &req.url, backend, &req.base_dir, &id, spec.clone())
            .await;

        let probe = probe_err.as_deref();
        let outcome = match res {
            Ok(out) => Ok(out),
            Err(_) if self.is_cancelled(&id) => Ok(Outcome::Detached),
            Err(e) => {
                let msg = e.to_string();
                let gdl = backend == Backend::GalleryDl && long_dir(&msg);
                if backend != Backend::SpotDl && too_long(&msg) && (backend == Backend::YtDlp || gdl)
                {
                    println!("[MediaMagnet] Download failed ({id}), retrying with shorter filenames...");
                    self.status(&id, "FAILED: Retrying with shorter filenames...");
                    let next = JobSpec {
                        trim_filenames: (backend == Backend::YtDlp).then_some(TRIM_LEN),
                        truncate_paths: backend == Backend::GalleryDl,
                        ..spec
                    };
                    self.retry_download(&req, backend, next, "with shorter filenames", probe)
                        .await
                } else if cookies_used && ytdlp_cookie_retry(&msg) {
                    println!("[MediaMagnet] Download failed ({id}), retrying without cookies...");
                    self.status(&id, "FAILED: Retrying without cookies...");
                    let next = JobSpec {
                        with_cookies: false,
                        ..spec
                    };
                    self.retry_download(&req, backend, next, "without cookies", probe)
                        .await
                } else {
                    println!("[MediaMagnet] Download failed ({id}): {e}");
                    Err(format!("Download failed: {}", with_probe(msg, probe)))
                }
            }
        };

        if self.is_cancelled(&id) {
            return;
        }

        match outcome {
            Ok(Outcome::Finished(files)) => {
                self.emit(CoreEvent::DownloadFinished { id, files });
            }
            Ok(Outcome::Detached) => {}
            Err(msg) => {
                self.emit(CoreEvent::DownloadError { id, value: msg });
                self.record_failed_url(&req.url);
            }
        }
    }

    async fn retry_download(
        self: &Arc<Self>,
        req: &DownloadRequest,
        backend: Backend,
        spec: JobSpec,
        label: &str,
        probe: Option<&str>,
    ) -> std::result::Result<Outcome, String> {
        let (cmd, _) = match self.apply_download_args(&req.url, backend, &spec).await {
            Ok(res) => res,
            Err(_) if self.is_cancelled(&req.id) => return Ok(Outcome::Detached),
            Err(e) => return Err(e.to_string()),
        };

        match self
            .download_url(cmd, &req.url, backend, &req.base_dir, &req.id, spec)
            .await
        {
            Ok(out) => Ok(out),
            Err(_) if self.is_cancelled(&req.id) => Ok(Outcome::Detached),
            Err(e) => {
                println!("[MediaMagnet] Download failed {label} ({}): {e}", req.id);
                Err(format!("Download failed: {}", with_probe(e.to_string(), probe)))
            }
        }
    }

    async fn count_gdl_urls(&self, link: &str, base: &Path, spec: &JobSpec) -> usize {
        println!("\n[MediaMagnet][gallery-dl] Counting total urls...");
        let Ok(mut cmd) = self.base_command(Tool::GalleryDl).await else {
            return 0;
        };
        if spec.with_cookies {
            self.apply_cookie(&mut cmd, link, Backend::GalleryDl, &spec.cookies);
        }
        if let Err(e) = self.apply_args(
            &mut cmd,
            link,
            &spec.settings.gdl_global_args,
            &spec.settings.gdl_site_args,
            ArgTool::GalleryDl,
        ) {
            println!("[MediaMagnet][gallery-dl] Count arguments failed: {e}");
        }
        if !spec.settings.user_agent.is_empty() {
            cmd.args(["-a", &spec.settings.user_agent]);
        }
        cmd.current_dir(base).arg("-g").arg(link);

        match tokio::time::timeout(std::time::Duration::from_secs(30), cmd.output()).await {
            Ok(Ok(out)) => String::from_utf8_lossy(&out.stdout)
                .lines()
                .filter(|l| !l.trim().is_empty() && !l.trim().starts_with('|'))
                .count(),
            _ => 0,
        }
    }

    async fn download_url(
        self: &Arc<Self>,
        mut cmd: Command,
        link: &str,
        backend: Backend,
        base: &Path,
        id: &str,
        spec: JobSpec,
    ) -> Result<Outcome> {
        let id = id.to_string();
        std::fs::create_dir_all(base)?;
        let dl_before = (backend == Backend::GalleryDl).then(|| dir_entries(&base.join("directlink")));
        // Run spotdl in an isolated stage dir so shared folders never mix files.
        let stage = (backend == Backend::SpotDl).then(|| base.join(format!(".mm-spotdl-{}", unique_suffix())));
        let _stage_guard = stage.as_deref().map(|dir| {
            let _ = std::fs::create_dir_all(dir);
            StageGuard(dir.to_path_buf())
        });
        cmd.current_dir(stage.as_deref().unwrap_or(base));
        let files = Arc::new(Mutex::new(Vec::<String>::new()));

        let total = if backend == Backend::GalleryDl {
            self.count_gdl_urls(link, base, &spec).await
        } else {
            0
        };
        if self.is_cancelled(&id) {
            return Ok(Outcome::Detached);
        }

        let mut child = cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
        let stdout = child.stdout.take().ok_or("missing stdout")?;
        let stderr = child.stderr.take().ok_or("missing stderr")?;

        let (stop_tx, mut stop_rx) =
            tokio::sync::oneshot::channel::<tokio::sync::oneshot::Sender<()>>();
        let abort = Arc::new(tokio::sync::Notify::new());

        let mut stale = false;
        {
            let mut g = self.downloads.lock().map_err(|_| Error::Lock)?;
            if self.is_cancelled(&id) {
                stale = true;
            } else {
                g.insert(
                    id.clone(),
                    ActiveDownload {
                        stop_tx,
                        backend,
                        base: base.to_path_buf(),
                        url: link.to_string(),
                        spec,
                        files: files.clone(),
                    },
                );
            }
        }
        if stale {
            let _ = child.kill().await;
            let _ = child.wait().await;
            return Ok(Outcome::Detached);
        }

        if backend == Backend::GalleryDl {
            println!("[MediaMagnet][Download] Found {total} total items to download");
        }

        let done = Arc::new(AtomicBool::new(false));
        let name_err = Arc::new(Mutex::new(None::<String>));
        let out_h = self.spawn_out(
            BufReader::new(stdout).lines(),
            backend,
            id.clone(),
            base.to_path_buf(),
            total,
            done.clone(),
            files.clone(),
            name_err.clone(),
        );
        let err_h = self.spawn_err(
            BufReader::new(stderr).lines(),
            backend,
            id.clone(),
            name_err.clone(),
            abort.clone(),
        );

        let mut status: Option<std::process::ExitStatus> = None;
        let mut wait_err: Option<std::io::Error> = None;
        let mut detached = false;
        let mut abort_killed = false;

        loop {
            tokio::select! {
                res = child.wait() => {
                    match res {
                        Ok(s) => status = Some(s),
                        Err(e) => wait_err = Some(e),
                    }
                    let mut g = self.downloads.lock().map_err(|_| Error::Lock)?;
                    if g.remove(&id).is_none() {
                        detached = true;
                        if let Ok(ack) = stop_rx.try_recv() {
                            let _ = ack.send(());
                        }
                    }
                    break;
                }
                msg = &mut stop_rx => {
                    let _ = child.kill().await;
                    let _ = child.wait().await;
                    if let Ok(ack) = msg {
                        let _ = ack.send(());
                    }
                    detached = true;
                    break;
                }
                _ = abort.notified(), if !abort_killed => {
                    abort_killed = true;
                    let _ = child.start_kill();
                }
            }
        }

        let (_, err) = tokio::join!(out_h, err_h);
        if detached {
            return Ok(Outcome::Detached);
        }
        let err = err.unwrap_or_default();
        let name_err = name_err.lock().unwrap_or_else(|e| e.into_inner()).clone();

        if backend == Backend::SpotDl {
            if let Some(dir) = stage.as_deref() {
                let moved = collect_staged_files(dir, base)?;
                let mut list = files.lock().unwrap_or_else(|e| e.into_inner());
                list.extend(moved);
            }
        }

        if backend == Backend::GalleryDl {
            let moved = {
                let seen = files.lock().unwrap_or_else(|e| e.into_inner());
                self.postprocess_directlink(base, &seen, dl_before.as_ref())?
            };
            let mut list = files.lock().unwrap_or_else(|e| e.into_inner());
            if !moved.is_empty() && list.is_empty() {
                list.extend(moved);
            } else {
                for f in list.iter_mut() {
                    if let Some(name) = f.strip_prefix("directlink/") {
                        let dom = name.split('_').next().unwrap_or("unknown");
                        *f = format!("{dom}/{name}");
                    }
                }
            }
        }

        if let Some(msg) = name_err {
            let keep = !long_dir(&msg) && !files.lock().unwrap_or_else(|e| e.into_inner()).is_empty();
            if !keep {
                return Err(msg.into());
            }
            println!("[MediaMagnet] Skipped a file with an overlong name, keeping the others: {msg}");
            return Ok(Outcome::Finished(collect_files(&files)));
        }

        if let Some(e) = wait_err {
            if !err.trim().is_empty() {
                return Err(err.into());
            }
            return Err(e.into());
        }

        if let Some(s) = status {
            if !s.success() && !done.load(Ordering::Relaxed) {
                if !err.trim().is_empty() {
                    return Err(err.into());
                }
                return Err(Error::Msg(format!(
                    "{} process exited with error ({s})",
                    backend.as_str()
                )));
            }
        }

        Ok(Outcome::Finished(collect_files(&files)))
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_out(
        &self,
        mut rdr: tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
        backend: Backend,
        id: String,
        base: PathBuf,
        total: usize,
        done: Arc<AtomicBool>,
        files: Arc<Mutex<Vec<String>>>,
        name_err: Arc<Mutex<Option<String>>>,
    ) -> tokio::task::JoinHandle<()> {
        let sink = self.sink.clone();
        tokio::spawn(async move {
            match backend {
                Backend::SpotDl => {
                    let mut songs: i32 = 1;
                    while let Ok(Some(line)) = rdr.next_line().await {
                        println!("[spotdl] {line}");
                        if let Some(rest) = line.strip_prefix("Found ") {
                            if let Some(n) = rest.split_whitespace().next().and_then(|s| s.parse().ok()) {
                                songs = n;
                            }
                            continue;
                        }
                        let t = line.trim();
                        if t.ends_with("complete") {
                            if let Some((num, rest)) = t.split_once('/') {
                                let d = num.trim().parse::<i32>();
                                let tot = rest.split_whitespace().next().unwrap_or("0").parse::<i32>();
                                if let (Ok(d), Ok(tot)) = (d, tot) {
                                    if tot > 0 {
                                        songs = tot;
                                    }
                                    let pct = ((d as f64 / songs.max(1) as f64) * 100.0).min(100.0);
                                    sink.emit(CoreEvent::DownloadProgress { id: id.clone(), value: pct });
                                    sink.emit(CoreEvent::DownloadStatus {
                                        id: id.clone(),
                                        value: format!("{}/{} complete", d as u64, tot as u64),
                                    });
                                    continue;
                                }
                            }
                        }
                        if !line.contains("other audio") || !line.contains("http") {
                            sink.emit(CoreEvent::DownloadStatus { id: id.clone(), value: line });
                        }
                    }
                    sink.emit(CoreEvent::DownloadProgress { id, value: 100.0 });
                }
                Backend::YtDlp => {
                    while let Ok(Some(line)) = rdr.next_line().await {
                        if !line.trim_start().starts_with('{') && record_output_file(&files, &base, &line) {
                            println!("{line:#}");
                            continue;
                        }
                        if !line.contains('{') {
                            println!("{line:#}");
                        }
                        if line.contains("has already been downloaded") {
                            done.store(true, Ordering::Relaxed);
                        }
                        handle_ytdlp_line(&sink, &id, line);
                    }
                }
                Backend::GalleryDl => {
                    let mut count = 0usize;
                    while let Ok(Some(line)) = rdr.next_line().await {
                        if too_long(&line) {
                            if let Ok(mut slot) = name_err.lock() {
                                *slot = Some(line.clone());
                            }
                        }
                        record_output_file(&files, &base, &line);
                        sink.emit(CoreEvent::DownloadStatus { id: id.clone(), value: line.clone() });
                        if !line.trim_start().starts_with('#') && !line.trim().is_empty() {
                            count += 1;
                            let pct = if total > 0 { (count as f64 / total as f64) * 100.0 } else { 0.0 };
                            sink.emit(CoreEvent::DownloadProgress { id: id.clone(), value: pct.min(100.0) });
                        }
                    }
                }
            }
        })
    }

    fn spawn_err(
        &self,
        mut rdr: tokio::io::Lines<BufReader<tokio::process::ChildStderr>>,
        backend: Backend,
        id: String,
        name_err: Arc<Mutex<Option<String>>>,
        abort: Arc<tokio::sync::Notify>,
    ) -> tokio::task::JoinHandle<String> {
        let sink = self.sink.clone();
        tokio::spawn(async move {
            let mut err = String::new();
            let mut ch_err = false;
            let mut warns: Vec<String> = Vec::new();

            while let Ok(Some(line)) = rdr.next_line().await {
                println!("{line:#}");
                let lc = line.to_lowercase();
                if lc.contains("n challenge solving failed") {
                    ch_err = true;
                }
                let clean = strip_ansi_codes(&line);
                let w = clean.trim();
                if w.to_lowercase().starts_with("warning") && !warns.iter().any(|x| x == w) {
                    warns.push(w.to_string());
                }
                if too_long(&line) {
                    if let Ok(mut slot) = name_err.lock() {
                        *slot = Some(line.clone());
                    }
                    // Long directories fail every remaining file, so stop early.
                    if long_dir(&line) {
                        abort.notify_one();
                    }
                }
                if lc.contains("[error") || lc.contains("error:") {
                    err = line.clone();
                }
                if backend != Backend::YtDlp || lc.contains("downloaded") || lc.contains("merged") {
                    sink.emit(CoreEvent::DownloadStatus { id: id.clone(), value: line });
                } else {
                    let level = if lc.starts_with("error") {
                        NotificationLevel::Error
                    } else if lc.starts_with("warning") {
                        NotificationLevel::Warning
                    } else {
                        NotificationLevel::Info
                    };
                    sink.emit(CoreEvent::Notification { level, message: line });
                }
            }
            with_warnings(ytdlp_challenge(err, ch_err), &warns)
        })
    }

    fn postprocess_directlink(
        &self,
        base_dir: &Path,
        recorded: &[String],
        before: Option<&HashSet<String>>,
    ) -> Result<Vec<String>> {
        let dl_path = base_dir.join("directlink");
        if !dl_path.is_dir() {
            return Ok(Vec::new());
        }

        let mut names: Vec<String> = recorded
            .iter()
            .filter_map(|f| f.strip_prefix("directlink/").map(str::to_string))
            .collect();
        if names.is_empty() && recorded.is_empty() {
            for entry in std::fs::read_dir(&dl_path)? {
                let path = entry?.path();
                if !path.is_file() {
                    continue;
                }
                let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                if before.is_some_and(|prev| prev.contains(name))
                    || name.to_lowercase().contains("part")
                {
                    continue;
                }
                names.push(name.to_string());
            }
        }

        let mut moved = Vec::new();
        for name in names {
            if name.to_lowercase().contains("part") {
                continue;
            }
            let src = dl_path.join(&name);
            if !src.is_file() {
                continue;
            }
            let dom = name.split('_').next().unwrap_or("unknown");
            if dom.is_empty() || dom == "." || dom == ".." || dom.contains(['/', '\\', '\0']) {
                continue;
            }
            let dom_dir = base_dir.join(dom);
            std::fs::create_dir_all(&dom_dir)?;
            std::fs::rename(&src, dom_dir.join(&name))?;
            moved.push(format!("{dom}/{name}"));
        }
        let _ = std::fs::remove_dir(&dl_path);
        Ok(moved)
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
                    let Some(target) = temp_target(base, line) else {
                        continue;
                    };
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

    async fn cleanup_job(
        &self,
        base: &Path,
        url: &str,
        backend: Backend,
        spec: &JobSpec,
        files: &Arc<Mutex<Vec<String>>>,
    ) {
        let list = files.lock().unwrap_or_else(|e| e.into_inner()).clone();
        clean_output_dirs(base, &list);
        if let Err(e) = self.clean_tempfiles(base, url, backend, spec).await {
            eprintln!("[MediaMagnet] Cleanup failed: {e}");
        }
    }

    fn emit_cancelled(&self, id: &str, msg: &str) {
        self.emit(CoreEvent::DownloadError {
            id: id.to_string(),
            value: msg.into(),
        });
        self.emit(CoreEvent::DownloadState {
            id: id.to_string(),
            state: DownloadState::Cancelled,
        });
    }

    pub async fn pause(&self, id: &str) -> Result<()> {
        let Some(entry) = self.downloads.lock().map_err(|_| Error::Lock)?.remove(id) else {
            return Err(Error::Msg(format!("No active download with id: {id}")));
        };
        let retained = stop_active(entry).await;
        if let Ok(mut g) = self.retained.lock() {
            g.insert(id.to_string(), retained);
        }
        self.status(id, "Paused");
        self.emit(CoreEvent::DownloadState {
            id: id.to_string(),
            state: DownloadState::Paused,
        });
        Ok(())
    }

    pub async fn cancel(&self, id: &str) -> Result<()> {
        let (entry, retained, emit) = {
            let mut dl = self.downloads.lock().map_err(|_| Error::Lock)?;
            let mut ret = self.retained.lock().map_err(|_| Error::Lock)?;
            let live = self.live.lock().map_err(|_| Error::Lock)?;
            let mut can = self.cancelled.lock().map_err(|_| Error::Lock)?;

            let entry = dl.remove(id);
            let retained = ret.remove(id);
            let running = live.contains_key(id);
            let emit = if entry.is_some() || retained.is_some() {
                if running {
                    can.insert(id.to_string());
                }
                true
            } else {
                running && can.insert(id.to_string())
            };
            (entry, retained, emit)
        };

        if !emit {
            return Ok(());
        }
        if let Some(e) = entry {
            let j = stop_active(e).await;
            self.cleanup_job(&j.base, &j.url, j.backend, &j.spec, &j.files).await;
        } else if let Some(j) = retained {
            self.cleanup_job(&j.base, &j.url, j.backend, &j.spec, &j.files).await;
        }
        self.emit_cancelled(id, "Download cancelled and files permanently deleted");
        Ok(())
    }

    pub fn is_retained(&self, id: &str) -> bool {
        self.retained.lock().map(|g| g.contains_key(id)).unwrap_or(false)
    }

    pub async fn cancel_all(&self) -> Result<()> {
        let (children, paused, pending) = {
            let mut dl = self.downloads.lock().map_err(|_| Error::Lock)?;
            let mut ret = self.retained.lock().map_err(|_| Error::Lock)?;
            let live = self.live.lock().map_err(|_| Error::Lock)?;
            let mut can = self.cancelled.lock().map_err(|_| Error::Lock)?;

            let children: Vec<(String, ActiveDownload)> = dl.drain().collect();
            let paused: Vec<(String, RetainedJob)> = ret.drain().collect();
            for (id, _) in &children {
                if live.contains_key(id) {
                    can.insert(id.clone());
                }
            }
            let pending: Vec<String> = live
                .keys()
                .filter(|id| !children.iter().any(|(cid, _)| cid == *id))
                .filter(|id| can.insert((*id).clone()))
                .cloned()
                .collect();
            (children, paused, pending)
        };

        for (id, e) in children {
            let j = stop_active(e).await;
            self.cleanup_job(&j.base, &j.url, j.backend, &j.spec, &j.files).await;
            self.emit_cancelled(&id, "Download cancelled");
        }
        for (id, j) in paused {
            self.cleanup_job(&j.base, &j.url, j.backend, &j.spec, &j.files).await;
            self.emit_cancelled(&id, "Download cancelled");
        }
        for id in pending {
            self.emit_cancelled(&id, "Download cancelled");
        }
        Ok(())
    }

    pub fn active_ids(&self) -> Vec<String> {
        let Ok(dl) = self.downloads.lock() else {
            return Vec::new();
        };
        let mut ids: Vec<String> = dl.keys().cloned().collect();
        if let (Ok(live), Ok(can)) = (self.live.lock(), self.cancelled.lock()) {
            for id in live.keys() {
                if !can.contains(id) && !ids.contains(id) {
                    ids.push(id.clone());
                }
            }
        }
        ids
    }
}

fn with_probe(err: String, probe: Option<&str>) -> String {
    match probe {
        Some(r) => format!("{err} (yt-dlp: {r})"),
        None => err,
    }
}

fn settings_stamp(config_dir: &Path) -> (Option<SystemTime>, Option<u64>) {
    match std::fs::metadata(config_dir.join("settings.json")) {
        Ok(m) => (m.modified().ok(), Some(m.len())),
        Err(_) => (None, None),
    }
}

async fn stop_active(entry: ActiveDownload) -> RetainedJob {
    let (ack_tx, ack_rx) = tokio::sync::oneshot::channel();
    if entry.stop_tx.send(ack_tx).is_ok() {
        let _ = ack_rx.await;
    }
    RetainedJob {
        backend: entry.backend,
        base: entry.base,
        url: entry.url,
        spec: entry.spec,
        files: entry.files,
    }
}

#[derive(Deserialize)]
struct YtDlpProgress<'a> {
    #[serde(borrow)]
    status: Option<std::borrow::Cow<'a, str>>,
    #[serde(rename = "_percent")]
    percent: Option<f64>,
    #[serde(borrow, rename = "_percent_str")]
    percent_str: Option<std::borrow::Cow<'a, str>>,
    #[serde(borrow, rename = "_speed_str")]
    speed_str: Option<std::borrow::Cow<'a, str>>,
    #[serde(borrow, rename = "_eta_str")]
    eta_str: Option<std::borrow::Cow<'a, str>>,
}

fn handle_ytdlp_line(sink: &SharedEventSink, id: &str, line: String) {
    let Ok(progress) = serde_json::from_str::<YtDlpProgress<'_>>(&line) else {
        sink.emit(CoreEvent::DownloadStatus {
            id: id.to_string(),
            value: line,
        });
        return;
    };
    match progress.status.as_deref() {
        Some("downloading") => {
            if let Some(pct) = progress.percent {
                sink.emit(CoreEvent::DownloadProgress {
                    id: id.to_string(),
                    value: pct,
                });
                let mut msg = String::new();
                if let Some(p) = progress.percent_str.as_deref() {
                    write!(msg, "Downloading: {}", strip_ansi_codes(p)).ok();
                }
                if let Some(s) = progress.speed_str.as_deref() {
                    write!(msg, " Speed: {}", strip_ansi_codes(s)).ok();
                }
                if let Some(e) = progress.eta_str.as_deref() {
                    write!(msg, " ETA: {}", strip_ansi_codes(e)).ok();
                }
                sink.emit(CoreEvent::DownloadStatus {
                    id: id.to_string(),
                    value: msg,
                });
            }
        }
        Some("finished") => {
            sink.emit(CoreEvent::DownloadProgress {
                id: id.to_string(),
                value: 100.0,
            });
            sink.emit(CoreEvent::DownloadStatus {
                id: id.to_string(),
                value: "Download finished".into(),
            });
        }
        _ => {}
    }
}

fn is_http_url(u: &url::Url) -> bool {
    if !matches!(u.scheme(), "http" | "https") {
        return false;
    }
    match u.host() {
        Some(url::Host::Domain(d)) => !d.is_empty(),
        Some(url::Host::Ipv4(_) | url::Host::Ipv6(_)) => true,
        _ => false,
    }
}

/// Parses and validates an `http` or `https` URL with a domain or IP host.
pub fn parse_http_url(raw: &str) -> Option<url::Url> {
    let trimmed = raw.trim();
    if trimmed.chars().any(char::is_control) {
        return None;
    }
    url::Url::parse(trimmed).ok().filter(is_http_url)
}

/// Extracts and normalizes unique `http`/`https` URLs from text using `linkify`.
pub fn extract_urls(text: &str) -> Vec<String> {
    let mut finder = linkify::LinkFinder::new();
    finder.url_must_have_scheme(false);
    finder.kinds(&[linkify::LinkKind::Url]);

    let mut seen = HashSet::new();
    let mut urls = Vec::new();
    for link in finder.links(text) {
        let raw = link.as_str();
        let parsed = match url::Url::parse(raw) {
            Ok(u) if is_http_url(&u) => Some(u),
            Err(url::ParseError::RelativeUrlWithoutBase) => {
                url::Url::parse(&format!("https://{raw}"))
                    .ok()
                    .filter(|u| is_http_url(u) && u.domain().is_none_or(|d| d.contains('.')))
            }
            _ => None,
        };
        if let Some(u) = parsed {
            let href = u.to_string();
            if seen.insert(href.clone()) {
                urls.push(href);
            }
        }
    }
    urls
}

#[doc(hidden)]
pub fn site_arg_matches(link: &str, domain: &str) -> bool {
    parse_http_url(link)
        .and_then(|u| u.host().map(|h| crate::cookies::parsed_host_matches(&h, domain)))
        .unwrap_or(false)
}

#[doc(hidden)]
pub fn url_host_is(link: &str, domain: &str) -> bool {
    let Some(parsed) = parse_http_url(link) else {
        return false;
    };
    let Ok(target) = url::Host::parse(domain.trim()) else {
        return false;
    };
    match (parsed.host(), target) {
        (Some(url::Host::Domain(h)), url::Host::Domain(d)) => {
            h == d || (d.contains('.') && h.ends_with(&format!(".{d}")))
        }
        (Some(url::Host::Ipv4(a)), url::Host::Ipv4(b)) => a == b,
        (Some(url::Host::Ipv6(a)), url::Host::Ipv6(b)) => a == b,
        _ => false,
    }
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
    let parsed = parse_http_url(link)?;
    let host = parsed.host()?;
    cookies
        .iter()
        .filter(|c| !c.domain.trim().is_empty() && crate::cookies::parsed_host_matches(&host, &c.domain))
        .max_by_key(|c| c.domain.trim().len())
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
    if !s.contains('\x1b') {
        return std::borrow::Cow::Borrowed(s);
    }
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

fn collect_files(output_files: &Arc<Mutex<Vec<String>>>) -> Vec<String> {
    let mut files = output_files
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    files.sort();
    files.dedup();
    files
}

struct StageGuard(PathBuf);

impl Drop for StageGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn dir_entries(dir: &Path) -> HashSet<String> {
    std::fs::read_dir(dir)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .collect()
}

fn collect_staged_files(stage: &Path, base: &Path) -> Result<Vec<String>> {
    let mut moved = Vec::new();
    let mut stack = vec![stage.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                continue;
            }
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            if !path.is_file() {
                continue;
            }
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_lowercase();
            if matches!(ext.as_str(), "part" | "ytdl" | "temp" | "tmp" | "m3u" | "m3u8") {
                continue;
            }
            let Ok(rel) = path.strip_prefix(stage) else {
                continue;
            };
            let dst = base.join(rel);
            if let Some(parent) = dst.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::rename(&path, &dst)?;
            moved.push(
                rel.components()
                    .map(|p| p.as_os_str().to_string_lossy())
                    .collect::<Vec<_>>()
                    .join("/"),
            );
        }
    }
    Ok(moved)
}

fn temp_target(base: &Path, line: &str) -> Option<PathBuf> {
    let candidate = Path::new(line);
    if candidate.is_absolute() {
        return Some(candidate.to_path_buf());
    }
    let has_parent = candidate
        .components()
        .any(|c| matches!(c, Component::ParentDir));
    if has_parent {
        candidate.file_name().map(|name| base.join(name))
    } else {
        Some(base.join(candidate))
    }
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
