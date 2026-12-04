//! MediaMagnet HTTP server: serves `/api/v1` and the built SPA from one process.

pub mod assets;

mod auth;
mod events;
mod files;
mod jobs;
mod retention;
mod routes;
mod state;

#[doc(hidden)]
pub mod testing {
    pub use crate::auth::{
        query_token_allowed, require_token, same, token_is_weak, AuthGuard, AuthLimiter,
        AuthPolicy, Failure,
    };
    pub use crate::events::to_transport_event;
    pub use crate::files::{encode_path, is_active_content, serve, DeleteAfter, Disposition};
    pub use crate::jobs::{InsertOutcome, JobSummary, Jobs, RETAINED_JOBS};
    pub use crate::retention::{FileIdentity, Retention};
    pub use crate::routes::{archive_file_name, file_route, valid_job_id};
}

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use mm_core::{Engine, Policy, RuntimeConfig, ToolRuntime};

use crate::assets::StaticAssets;
use crate::auth::{token_is_weak, AuthGuard, AuthPolicy};
use crate::jobs::Jobs;
use crate::retention::Retention;
use crate::state::AppState;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CustomArgs {
    Off,          // Refuse every client-supplied argument.
    Filtered,     // Accept arguments, refusing the options that escape the job.
    Unrestricted, // Accept every option the backend supports. Trusted hosts only.
}

impl CustomArgs {
    fn parse(raw: Option<&str>) -> Self {
        match raw {
            Some(value) => match value.trim().to_ascii_lowercase().as_str() {
                "0" | "false" | "no" | "off" => Self::Off,
                "1" | "true" | "yes" | "on" | "unrestricted" => Self::Unrestricted,
                _ => Self::Filtered,
            },
            None => Self::Filtered,
        }
    }

    fn from_env() -> Self {
        Self::parse(std::env::var("MM_ALLOW_CUSTOM_ARGS").ok().as_deref())
    }

    fn describe(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Filtered => "on (deny-list filtered)",
            Self::Unrestricted => "on (unrestricted)",
        }
    }
}

pub struct Config {
    pub bind: SocketAddr,
    pub data_dir: PathBuf,
    pub download_root: PathBuf,
    pub static_assets: StaticAssets,
    pub token: Option<String>,
    pub custom_args: CustomArgs,
    pub file_ttl: Duration,
    /// Tools shipped beside the executable; `None` discovers them at startup.
    pub binaries_dir: Option<PathBuf>,
}

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name).map(PathBuf::from)
}

/// Checks `MM_BINARIES_DIR`, then `binaries/` beside the executable; otherwise uses `PATH`.
fn binaries_dir() -> Option<PathBuf> {
    if let Some(dir) = env_path("MM_BINARIES_DIR") {
        return Some(dir);
    }
    let dir = std::env::current_exe().ok()?.parent()?.join("binaries");
    dir.is_dir().then_some(dir)
}

impl Config {
    pub fn from_env() -> Result<Self, String> {
        Self::from_env_with_binaries(None)
    }

    /// Builds config from env, optionally overriding the bundled tools directory.
    pub fn from_env_with_binaries(bundled: Option<PathBuf>) -> Result<Self, String> {
        let bind = std::env::var("MM_BIND")
            .unwrap_or_else(|_| "0.0.0.0:8080".into())
            .parse()
            .map_err(|e| format!("MM_BIND is not a valid socket address: {e}"))?;

        let data_dir = env_path("MM_DATA_DIR")
            .or_else(|| Some(default_data_dir()))
            .ok_or("could not determine data directory; set MM_DATA_DIR")?;

        let download_root =
            env_path("MM_DOWNLOAD_ROOT").unwrap_or_else(|| data_dir.join("downloads"));

        let static_assets = StaticAssets::from_env();

        let token = std::env::var("MM_TOKEN")
            .ok()
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty());

        let custom_args = CustomArgs::from_env();

        // How long an undelivered output may stay in the download root. A
        // client that fetches it sooner removes it immediately.
        let file_ttl = std::env::var("MM_FILE_TTL_SECS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|secs| *secs > 0)
            .unwrap_or(3600);

        Ok(Self {
            bind,
            data_dir,
            download_root,
            static_assets,
            token,
            custom_args,
            file_ttl: Duration::from_secs(file_ttl),
            binaries_dir: bundled.or_else(binaries_dir),
        })
    }
}

fn default_data_dir() -> PathBuf {
    let base = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("mediamagnet")
}

fn clean_job_cookies(dir: &std::path::Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if entry.file_type().is_ok_and(|kind| kind.is_file()) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// SERVER ONLY: clean the download folder on startup
fn clean_download_root(root: &std::path::Path) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    let mut removed = 0usize;
    for entry in entries.flatten() {
        let path = entry.path();
        let result = match entry.file_type() {
            Ok(kind) if kind.is_dir() => std::fs::remove_dir_all(&path),
            Ok(_) => std::fs::remove_file(&path),
            Err(_) => continue,
        };
        match result {
            Ok(()) => removed += 1,
            Err(e) => eprintln!(
                "[MediaMagnet][Server] could not clear {}: {e}",
                path.display()
            ),
        }
    }
    if removed > 0 {
        println!("[MediaMagnet][Server] cleared {removed} leftover item(s) from the download root");
    }
}

fn remove_legacy_cookie_store(dir: &std::path::Path) {
    let Ok(meta) = std::fs::symlink_metadata(dir) else {
        return;
    };
    if !meta.is_dir() {
        return;
    }
    if std::fs::remove_dir_all(dir).is_ok() {
        println!(
            "[MediaMagnet][Server] removed legacy cookie store: {}",
            dir.display()
        );
    }
}

/// Runs the server on a fresh Tokio runtime, blocking until it shuts down.
pub fn run_blocking(config: Config) -> Result<(), String> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("tokio runtime: {e}"))?
        .block_on(serve(config))
}

async fn serve(config: Config) -> Result<(), String> {
    let config_dir = config.data_dir.join("config");
    let app_data_dir = config.data_dir.join("data");

    for dir in [
        config_dir.clone(),
        app_data_dir.clone(),
        config.download_root.clone(),
    ] {
        std::fs::create_dir_all(&dir)
            .map_err(|e| format!("could not create {}: {e}", dir.display()))?;
    }

    clean_job_cookies(&app_data_dir.join("job-cookies"));
    remove_legacy_cookie_store(&app_data_dir.join("cookies"));
    clean_download_root(&config.download_root);

    // Settings and job metadata live here; keep them private.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for dir in [config_dir.as_path(), app_data_dir.as_path()] {
            let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
        }
    }

    let settings = mm_core::Settings::load_from(&config_dir);
    settings
        .save_to(&config_dir)
        .map_err(|e| format!("could not write settings: {e}"))?;

    let runtime = Arc::new(ToolRuntime::new(RuntimeConfig {
        bundled_tools_dir: config.binaries_dir.clone(),
        overlay_dir: Some(app_data_dir.join("py-overlay")),
        python_path: env_path("MM_PYTHON"),
    }));

    // Completion is recorded by the hub before it broadcasts; this task only
    // mirrors the remaining state changes into the job list.
    let jobs = Arc::new(Jobs::default());
    let retention = Retention::open(
        config.download_root.clone(),
        config.file_ttl,
        app_data_dir.join("job-files.json"),
    );
    let events = crate::events::EventHub::new(jobs.clone(), retention.clone());
    let policy = match config.custom_args {
        CustomArgs::Off => Policy::server(),
        CustomArgs::Filtered => Policy::server_with_custom_args(),
        CustomArgs::Unrestricted => Policy::server_unrestricted(),
    };

    let engine = Engine::new(runtime, config_dir, app_data_dir, policy, events.sink());

    let auth_policy = AuthPolicy::from_env();
    let auth = AuthGuard::new(config.token.clone(), auth_policy);

    let state = Arc::new(AppState {
        engine,
        events,
        download_root: config.download_root.clone(),
        auth,
        static_assets: config.static_assets.clone(),
        jobs,
        retention,
    });

    let job_state = state.clone();
    let mut event_rx = state.events.subscribe();
    tokio::spawn(async move {
        loop {
            let value = match event_rx.recv().await {
                Ok(value) => value,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            };
            let Some(id) = value.get("id").and_then(serde_json::Value::as_str) else {
                continue;
            };
            let next = match value.get("type").and_then(serde_json::Value::as_str) {
                Some("download-started") => "running",
                Some("download-error") => "failed",
                Some("download-state") => value
                    .get("value")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default(),
                _ => continue,
            };
            job_state.jobs.set_state(id, next);
        }
    });

    println!(
        "[MediaMagnet][Server] v{} listening on http://{}",
        env!("CARGO_PKG_VERSION"),
        config.bind
    );
    println!(
        "[MediaMagnet][Server] download root: {}",
        config.download_root.display()
    );
    println!(
        "[MediaMagnet][Server] output files: deleted after delivery or {}s",
        config.file_ttl.as_secs()
    );
    println!(
        "[MediaMagnet][Server] static assets: {}",
        config.static_assets.describe()
    );
    println!(
        "[MediaMagnet][Server] auth: {}",
        match &config.token {
            Some(_) => "bearer token required",
            None => "open (set MM_TOKEN to require one)",
        }
    );
    println!(
        "[MediaMagnet][Server] custom args: {}",
        config.custom_args.describe()
    );
    println!(
        "[MediaMagnet][Server] auth throttling: {}",
        if auth_policy.max_failures == 0 {
            "off".to_string()
        } else {
            format!(
                "{} failed attempts per {}s -> {}s lockout{}",
                auth_policy.max_failures,
                auth_policy.window.as_secs(),
                auth_policy.lockout.as_secs(),
                if auth_policy.trust_proxy {
                    " (trusting X-Forwarded-For)"
                } else {
                    ""
                }
            )
        }
    );

    if config.custom_args == CustomArgs::Unrestricted && !config.bind.ip().is_loopback() {
        eprintln!(
            "[MediaMagnet][Server] WARNING: custom arguments are unrestricted, so clients \
             can pass options that run commands (for example --exec). Set \
             MM_ALLOW_CUSTOM_ARGS=filtered (or off) unless every client is trusted."
        );
    }

    if let Some(token) = &config.token {
        if token_is_weak(token) {
            eprintln!(
                "[MediaMagnet][Server] WARNING: MM_TOKEN is short or a well-known value. \
                 Generate one with `openssl rand -hex 32`; a guessable token defeats the \
                 bearer check even with brute-force throttling."
            );
        }
    }

    if config.token.is_none() && !config.bind.ip().is_loopback() {
        eprintln!(
            "[MediaMagnet][Server] WARNING: no MM_TOKEN is set and {} is not loopback. \
             Anyone who can reach this port can start downloads, read the download root \
             and change settings. Set MM_TOKEN or bind 127.0.0.1.",
            config.bind
        );
    }

    let app = routes::router(state);
    let listener = tokio::net::TcpListener::bind(config.bind)
        .await
        .map_err(|e| format!("could not bind {}: {e}", config.bind))?;

    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await
    .map_err(|e| format!("server error: {e}"))
}

async fn shutdown_signal() {
    let _ = tokio::signal::ctrl_c().await;
    println!("[MediaMagnet][Server] shutting down");
}

#[cfg(test)]
mod tests {
    use super::CustomArgs;

    #[test]
    fn custom_args_defaults_to_filtered() {
        assert_eq!(CustomArgs::parse(None), CustomArgs::Filtered);
        assert_eq!(CustomArgs::parse(Some("filtered")), CustomArgs::Filtered);
        assert_eq!(CustomArgs::parse(Some("off")), CustomArgs::Off);
        assert_eq!(CustomArgs::parse(Some("0")), CustomArgs::Off);
        assert_eq!(CustomArgs::parse(Some("1")), CustomArgs::Unrestricted);
        assert_eq!(CustomArgs::parse(Some("unrestricted")), CustomArgs::Unrestricted);
    }
}
