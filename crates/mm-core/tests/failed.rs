use std::sync::Arc;

use mm_core::events::{NullEventSink, SharedEventSink};
use mm_core::failed;
use mm_core::runtime::{RuntimeConfig, ToolRuntime};
use mm_core::{Engine, Policy, Settings};

fn temp_dir(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("mm-failed-{name}-{}", std::process::id()));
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
fn appends_deduplicates_and_reads_in_order() {
    let dir = temp_dir("append");
    let path = dir.join(failed::FAILED_DOWNLOADS_FILE);

    failed::append(&path, "https://a.example/1").unwrap();
    failed::append(&path, " https://b.example/2 \n").unwrap();
    failed::append(&path, "https://a.example/1").unwrap();

    assert_eq!(
        failed::read(&path),
        vec!["https://a.example/1", "https://b.example/2"]
    );

    failed::clear(&path).unwrap();
    assert!(failed::read(&path).is_empty());
    failed::clear(&path).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn missing_file_reads_empty_and_multiline_urls_are_ignored() {
    let dir = temp_dir("missing");
    let path = dir.join("nested").join(failed::FAILED_DOWNLOADS_FILE);
    assert!(failed::read(&path).is_empty());

    failed::append(&path, "https://a.example/\nhttps://b.example/").unwrap();
    failed::append(&path, "   ").unwrap();
    assert!(!path.exists());

    failed::append(&path, "https://c.example/3").unwrap();
    assert_eq!(failed::read(&path), vec!["https://c.example/3"]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn pending_urls_follow_the_setting_and_can_be_cleared() {
    let root = temp_dir("pending");
    let config = root.join("config");
    let data = root.join("data");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::create_dir_all(&data).unwrap();

    Settings {
        resume_failed_downloads: true,
        ..Settings::default()
    }
    .save_to(&config)
    .unwrap();

    let path = data.join(failed::FAILED_DOWNLOADS_FILE);
    failed::append(&path, "https://a.example/1").unwrap();
    failed::append(&path, "https://b.example/2").unwrap();

    let engine = engine(&config, &data);
    assert_eq!(
        engine.pending_failed_downloads(),
        vec!["https://a.example/1", "https://b.example/2"]
    );

    Settings::default().save_to(&config).unwrap();
    assert!(engine.pending_failed_downloads().is_empty());

    engine.clear_failed_downloads().unwrap();
    assert!(!path.exists());
    engine.clear_failed_downloads().unwrap();
    let _ = std::fs::remove_dir_all(&root);
}
