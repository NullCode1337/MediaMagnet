use std::path::{Path, PathBuf};

use mm_core::runtime::ToolVersion;
use mm_core::{RuntimeConfig, Tool, ToolRuntime, ToolSource};

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "mm-runtime-{tag}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn fake_python(dir: &Path) -> PathBuf {
    let python = if cfg!(windows) {
        dir.join("python").join("python.exe")
    } else {
        dir.join("python").join("bin").join("python3")
    };
    std::fs::create_dir_all(python.parent().unwrap()).unwrap();
    std::fs::write(&python, b"").unwrap();
    python
}

#[test]
fn newest_version_wins_and_dev_breaks_ties() {
    assert!(ToolVersion::parse("2026.10.21.123456") > ToolVersion::parse("2026.10.21"));
    assert!(ToolVersion::parse("1.32.17-dev") > ToolVersion::parse("1.32.17"));
    assert!(ToolVersion::parse("1.33.0") > ToolVersion::parse("1.32.17-dev"));
    assert_eq!(ToolVersion::parse("spotdl 4.5.2").to_string(), "4.5.2");
    assert_eq!(ToolVersion::parse("no version here").to_string(), "");
}

#[tokio::test]
async fn preinstalled_tool_is_found_before_bundled() {
    let runtime = ToolRuntime::new(RuntimeConfig::default());
    let tool = Tool::GalleryDl;
    let expected = which::which(tool.name()).unwrap();
    let resolved = runtime.resolve(tool).await.unwrap();
    assert_eq!(resolved.source, ToolSource::Preinstalled);
    assert_eq!(resolved.program, expected);
    assert!(resolved.args.is_empty());
}

#[tokio::test]
async fn preinstalled_resolution_is_cached() {
    let runtime = ToolRuntime::new(RuntimeConfig::default());
    let first = runtime.resolve(Tool::YtDlp).await.unwrap();
    let second = runtime.resolve(Tool::YtDlp).await.unwrap();
    assert_eq!(first.program, second.program);
}

#[tokio::test]
async fn bundled_python_is_used_when_nothing_is_on_path() {
    let dir = temp_dir("bundled");
    let python = fake_python(&dir);
    let runtime = ToolRuntime::new(RuntimeConfig::with_bundled_tools_dir(&dir));
    let resolved = runtime.resolve(Tool::SpotDl).await.unwrap();
    assert_eq!(resolved.source, ToolSource::Bundled);
    assert_eq!(resolved.program, python);
    assert_eq!(resolved.args, ["-m", "spotdl"]);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn overlay_wins_over_path() {
    let dir = temp_dir("overlay");
    let python = fake_python(&dir);
    let overlay = dir.join("py-overlay");
    std::fs::create_dir_all(overlay.join("yt_dlp")).unwrap();
    let runtime = ToolRuntime::new(RuntimeConfig {
        bundled_tools_dir: Some(dir.clone()),
        overlay_dir: Some(overlay.clone()),
        python_path: None,
    });
    let resolved = runtime.resolve(Tool::YtDlp).await.unwrap();
    assert_eq!(resolved.source, ToolSource::Overlay);
    assert_eq!(resolved.program, python);
    let pythonpath = resolved
        .env
        .iter()
        .find(|(key, _)| key == "PYTHONPATH")
        .map(|(_, value)| value.clone())
        .unwrap();
    assert!(pythonpath.starts_with(overlay.to_string_lossy().as_ref()));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn system_python_runs_the_module() {
    let dir = temp_dir("system");
    let python = fake_python(&dir);
    let runtime = ToolRuntime::new(RuntimeConfig::with_python_path(&python));
    let resolved = runtime.resolve(Tool::SpotDl).await.unwrap();
    assert_eq!(resolved.source, ToolSource::System);
    assert_eq!(resolved.program, python);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn reset_removes_the_overlay() {
    let dir = temp_dir("reset");
    let overlay = dir.join("py-overlay");
    std::fs::create_dir_all(overlay.join("spotdl")).unwrap();
    let runtime = ToolRuntime::new(RuntimeConfig::with_overlay_dir(&overlay));
    runtime.reset_python_overlay().unwrap();
    assert!(!overlay.exists());
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn missing_tool_reports_its_own_name() {
    let runtime = ToolRuntime::new(RuntimeConfig::default());
    let err = runtime.resolve(Tool::SpotDl).await.unwrap_err();
    assert!(err.to_string().starts_with("spotdl is not installed"));
}

#[cfg(unix)]
#[tokio::test]
async fn reinstall_streams_output_as_it_arrives() {
    use std::os::unix::fs::PermissionsExt;

    let dir = temp_dir("stream");
    let python = dir.join("python");
    std::fs::write(
        &python,
        "#!/bin/sh\nprev=\nfor arg in \"$@\"; do\n  if [ \"$prev\" = \"--target\" ]; then\n    mkdir -p \"$arg/yt_dlp\" \"$arg/gallery_dl\" \"$arg/spotdl\"\n  fi\n  prev=\"$arg\"\ndone\necho collecting\necho installed\n",
    )
    .unwrap();
    std::fs::set_permissions(&python, std::fs::Permissions::from_mode(0o755)).unwrap();
    // Let the write handle settle; Linux can report ETXTBSY immediately after create.
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    let overlay = dir.join("overlay");
    let runtime = ToolRuntime::new(RuntimeConfig {
        bundled_tools_dir: None,
        overlay_dir: Some(overlay),
        python_path: Some(python),
    });

    let mut streamed = String::new();
    let log = runtime
        .reinstall_python_deps_streaming(&Tool::all(), |chunk| streamed.push_str(chunk))
        .await
        .unwrap();

    assert!(log.contains("collecting"));
    assert!(log.contains("installed"));
    assert_eq!(streamed.trim(), log);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn failed_pip_install_preserves_existing_overlay() {
    use std::os::unix::fs::PermissionsExt;

    let dir = temp_dir("rollback");
    let python = dir.join("python");
    std::fs::write(
        &python,
        [
            "#!/bin/sh",
            "prev=",
            "for arg in \"$@\"; do",
            "  if [ \"$prev\" = \"--target\" ]; then",
            "    mkdir -p \"$arg/yt_dlp\"",
            "    touch \"$arg/yt_dlp/broken.py\"",
            "  fi",
            "  prev=\"$arg\"",
            "done",
            "echo boom >&2",
            "exit 1",
        ]
        .join("\n")
            + "\n",
    )
    .unwrap();
    std::fs::set_permissions(&python, std::fs::Permissions::from_mode(0o755)).unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    let overlay = dir.join("overlay");
    std::fs::create_dir_all(overlay.join("yt_dlp")).unwrap();
    std::fs::write(overlay.join("yt_dlp/good.py"), b"ok").unwrap();

    let runtime = ToolRuntime::new(RuntimeConfig {
        bundled_tools_dir: None,
        overlay_dir: Some(overlay.clone()),
        python_path: Some(python),
    });

    let err = runtime.reinstall_python_deps(&[Tool::YtDlp]).await.unwrap_err();
    assert!(err.to_string().contains("boom"));
    assert!(overlay.join("yt_dlp/good.py").is_file());
    assert!(!overlay.join("yt_dlp/broken.py").exists());

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn managed_path_excludes_only_configured_dirs() {
    let dir = temp_dir("managed-path");
    let bundled = dir.join("bundle");
    let overlay = dir.join("overlay");
    let external = dir.join("mediamagnet-user/bin");
    std::fs::create_dir_all(&bundled).unwrap();
    std::fs::create_dir_all(&overlay).unwrap();
    std::fs::create_dir_all(&external).unwrap();

    let runtime = ToolRuntime::new(RuntimeConfig {
        bundled_tools_dir: Some(bundled.clone()),
        overlay_dir: Some(overlay.clone()),
        python_path: None,
    });
    assert!(runtime.is_managed_path(&bundled.join("yt-dlp")));
    assert!(runtime.is_managed_path(&overlay.join("yt_dlp")));
    assert!(!runtime.is_managed_path(&external.join("yt-dlp")));

    std::fs::remove_dir_all(&dir).unwrap();
}
