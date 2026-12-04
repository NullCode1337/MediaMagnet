use std::sync::Arc;

use mm_core::events::{NullEventSink, SharedEventSink};
use mm_core::pending::{self, PendingDownload};
use mm_core::runtime::{RuntimeConfig, ToolRuntime};
use mm_core::{Backend, Engine, Policy};
use serde_json::json;

fn temp_dir(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("mm-pending-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn engine(config_dir: &std::path::Path, app_data_dir: &std::path::Path) -> Arc<Engine> {
    let sink: SharedEventSink = Arc::new(NullEventSink);
    Engine::new(
        Arc::new(ToolRuntime::new(RuntimeConfig::default())),
        config_dir.to_path_buf(),
        app_data_dir.to_path_buf(),
        Policy::desktop(),
        sink,
    )
}

#[test]
fn round_trips_jobs_and_dedupes_urls() {
    let dir = temp_dir("roundtrip");
    let path = dir.join(pending::PENDING_DOWNLOADS_FILE);

    let jobs = vec![
        PendingDownload {
            url: "https://a.example/1".into(),
            backend: Some(Backend::YtDlp),
            overrides: Some(json!({ "yt_format": "best" })),
            paused: true,
        },
        PendingDownload {
            url: " https://b.example/2 ".into(),
            backend: None,
            overrides: None,
            paused: false,
        },
        PendingDownload {
            url: "https://a.example/1".into(),
            backend: None,
            overrides: None,
            paused: false,
        },
    ];
    pending::write(&path, &jobs).unwrap();

    assert_eq!(
        pending::read(&path),
        vec![
            PendingDownload {
                url: "https://a.example/1".into(),
                backend: Some(Backend::YtDlp),
                overrides: Some(json!({ "yt_format": "best" })),
                paused: true,
            },
            PendingDownload {
                url: "https://b.example/2".into(),
                backend: None,
                overrides: None,
                paused: false,
            },
        ]
    );

    pending::write(&path, &[]).unwrap();
    assert!(!path.exists());
    assert!(pending::read(&path).is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn drops_corrupt_and_invalid_entries() {
    let dir = temp_dir("corrupt");
    let path = dir.join(pending::PENDING_DOWNLOADS_FILE);
    std::fs::write(
        &path,
        r#"[
            {"url": "https://a.example/1"},
            {"url": ""},
            {"url": "https://b.example/2", "backend": "nope"},
            {"url": 5},
            {"url": "https://c.example/3", "overrides": "x"}
        ]"#,
    )
    .unwrap();

    assert_eq!(
        pending::read(&path),
        vec![PendingDownload {
            url: "https://a.example/1".into(),
            backend: None,
            overrides: None,
            paused: false,
        }]
    );

    std::fs::write(&path, "not json").unwrap();
    assert!(pending::read(&path).is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn engine_round_trips_pending_jobs() {
    let root = temp_dir("engine");
    let config = root.join("config");
    let data = root.join("data");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::create_dir_all(&data).unwrap();

    let engine = engine(&config, &data);
    assert!(engine.pending_downloads().is_empty());

    let jobs = vec![PendingDownload {
        url: "https://a.example/1".into(),
        backend: Some(Backend::GalleryDl),
        overrides: None,
        paused: false,
    }];
    engine.save_pending_downloads(&jobs).unwrap();
    assert_eq!(engine.pending_downloads(), jobs);

    engine.save_pending_downloads(&[]).unwrap();
    assert!(engine.pending_downloads().is_empty());
    let _ = std::fs::remove_dir_all(&root);
}
