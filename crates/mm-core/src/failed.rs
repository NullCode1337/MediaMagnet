use std::io::Write;
use std::path::Path;

use crate::error::Result;

/// One URL per line, in the app data directory.
pub const FAILED_DOWNLOADS_FILE: &str = "failed-downloads.txt";

pub fn read(path: &Path) -> Vec<String> {
    let Ok(contents) = std::fs::read_to_string(path) else {
        return Vec::new();
    };

    let mut urls: Vec<String> = Vec::new();
    for line in contents.lines() {
        let line = line.trim();
        if crate::download::parse_http_url(line).is_none()
            || urls.iter().any(|known| known == line)
        {
            continue;
        }
        urls.push(line.to_string());
    }
    urls
}

pub fn append(path: &Path, url: &str) -> Result<()> {
    let url = url.trim();
    if crate::download::parse_http_url(url).is_none() {
        return Ok(());
    }
    if read(path).iter().any(|known| known == url) {
        return Ok(());
    }

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    writeln!(file, "{url}")?;
    Ok(())
}

pub fn clear(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}
