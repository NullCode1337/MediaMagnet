//! Static SPA files from `MM_STATIC_DIR`, disk, or embedded build bytes.

use std::path::PathBuf;

use axum::body::Bytes;

include!(concat!(env!("OUT_DIR"), "/spa_assets.rs"));

#[derive(Clone)]
pub enum StaticAssets {
    Disk(PathBuf),
    Embedded,
}

impl StaticAssets {
    pub fn from_env() -> Self {
        if let Some(dir) = std::env::var_os("MM_STATIC_DIR").map(PathBuf::from) {
            return Self::Disk(dir);
        }
        if !FILES.is_empty() {
            return Self::Embedded;
        }
        let dir = std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(|parent| parent.join("public")))
            .unwrap_or_else(|| PathBuf::from("public"));
        Self::Disk(dir)
    }

    pub fn describe(&self) -> String {
        match self {
            Self::Disk(dir) => dir.display().to_string(),
            Self::Embedded => "embedded in the binary".to_string(),
        }
    }

    pub async fn read(&self, path: &str) -> Option<Bytes> {
        match self {
            Self::Disk(dir) => {
                let root = tokio::fs::canonicalize(dir).await.ok()?;
                let res = tokio::fs::canonicalize(dir.join(path)).await.ok()?;
                let meta = tokio::fs::metadata(&res).await.ok()?;
                if !res.starts_with(&root) || !meta.is_file() {
                    return None;
                }
                tokio::fs::read(res).await.ok().map(Bytes::from)
            }
            // Borrow the embedded bytes instead of copying them per request.
            Self::Embedded => FILES
                .iter()
                .find(|(name, _)| *name == path)
                .map(|(_, bytes)| Bytes::from_static(bytes)),
        }
    }
}
