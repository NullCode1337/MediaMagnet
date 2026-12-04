use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::download::Backend;
use crate::error::{Error, Result};

/// Jobs that had not finished when the app last shut down, so they can be
/// started again on the next launch.
pub const PENDING_DOWNLOADS_FILE: &str = "pending-downloads.json";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PendingDownload {
    pub url: String,
    #[serde(default)]
    pub backend: Option<Backend>,
    #[serde(default)]
    pub overrides: Option<Value>,
    #[serde(default)]
    pub paused: bool,
}

pub fn read(path: &Path) -> Vec<PendingDownload> {
    let Ok(contents) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let Ok(entries) = serde_json::from_str::<Vec<Value>>(&contents) else {
        eprintln!(
            "[MediaMagnet][Resume] Ignoring unreadable {:?}",
            path.display()
        );
        return Vec::new();
    };

    let mut jobs: Vec<PendingDownload> = Vec::new();
    for entry in entries {
        let Ok(job) = serde_json::from_value::<PendingDownload>(entry) else {
            continue;
        };
        let url = job.url.trim();
        if url.is_empty()
            || url.contains(['\n', '\r'])
            || job
                .overrides
                .as_ref()
                .is_some_and(|value| !value.is_object())
            || jobs.iter().any(|known| known.url == url)
        {
            continue;
        }
        jobs.push(PendingDownload {
            url: url.to_string(),
            backend: job.backend,
            overrides: job.overrides,
            paused: job.paused,
        });
    }
    jobs
}

pub fn write(path: &Path, jobs: &[PendingDownload]) -> Result<()> {
    let mut unique: Vec<PendingDownload> = Vec::new();
    for job in jobs {
        let url = job.url.trim();
        if url.is_empty() || url.contains(['\n', '\r']) {
            continue;
        }
        if job
            .overrides
            .as_ref()
            .is_some_and(|value| !value.is_object())
        {
            continue;
        }
        if unique.iter().any(|known| known.url == url) {
            continue;
        }
        unique.push(PendingDownload {
            url: url.to_string(),
            backend: job.backend,
            overrides: job.overrides.clone(),
            paused: job.paused,
        });
    }

    if unique.is_empty() {
        return clear(path);
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let json = serde_json::to_string_pretty(&unique)
        .map_err(|e| Error::Msg(format!("could not serialize pending downloads: {e}")))?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, json)?;
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.into());
    }
    Ok(())
}

pub fn clear(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}
