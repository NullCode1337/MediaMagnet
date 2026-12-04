use std::path::Path;

use mm_core::host::{disk_usage, resolve_download_path, Host};
use mm_core::{Tool, ToolStatus};
use tauri::ipc::Channel;
use tauri::State;

use crate::app::App;

#[tauri::command]
pub fn download_root(app: State<'_, App>) -> Result<String, String> {
    let settings = app.engine.settings();
    Ok(resolve_download_path(&settings, &app.host)
        .to_string_lossy()
        .into_owned())
}

#[tauri::command]
pub fn updater_supported() -> bool {
    tauri::utils::platform::bundle_type().is_some()
}

#[tauri::command]
pub async fn check_download_path(path: String) -> Result<(), String> {
    tokio::task::spawn_blocking(move || validate_download_path(&path))
        .await
        .map_err(|e| e.to_string())?
}

fn validate_download_path(path: &str) -> Result<(), String> {
    let trimmed = path.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("default") {
        return Ok(());
    }

    let dir = Path::new(trimmed);
    if dir.exists() && !dir.is_dir() {
        return Err("path is not a directory".to_string());
    }

    // Probe the nearest existing ancestor so validation never creates empty folders.
    let probe_dir = dir
        .ancestors()
        .find(|p| !p.as_os_str().is_empty() && p.exists())
        .ok_or_else(|| "cannot access path: parent directory does not exist".to_string())?;
    if !probe_dir.is_dir() {
        return Err("path is not a directory".to_string());
    }

    let test = probe_dir.join(format!(".mediamagnet-write-test-{}", std::process::id()));
    match std::fs::File::create(&test) {
        Ok(file) => {
            drop(file);
            let _ = std::fs::remove_file(&test);
            Ok(())
        }
        Err(e) => Err(format!("no write permission: {e}")),
    }
}

#[tauri::command]
pub async fn get_free_space(app: State<'_, App>) -> Result<f64, String> {
    let settings = app.engine.settings();
    let root = resolve_download_path(&settings, &app.host);

    tokio::task::spawn_blocking(move || disk_usage(&root).map(|usage| usage.used_percent))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

/// Native notification when enabled, otherwise an in-app toast, as before.
#[tauri::command]
pub async fn notify(app: State<'_, App>, body: String) -> Result<(), String> {
    if !app.host.notify(&body) {
        app.engine.notify(&body);
    }
    Ok(())
}

#[derive(serde::Serialize)]
pub struct ToolUpdateResult {
    ok: bool,
    output: String,
    error: Option<String>,
}

#[tauri::command]
pub async fn reinstall_python_deps(
    app: State<'_, App>,
    tools: Option<Vec<String>>,
    on_output: Channel<String>,
) -> Result<ToolUpdateResult, String> {
    let selected: Vec<Tool> = match tools {
        Some(names) => names
            .iter()
            .filter_map(|name| Tool::all().into_iter().find(|tool| tool.name() == name))
            .collect(),
        None => Tool::all().to_vec(),
    };

    if selected.is_empty() {
        return Ok(ToolUpdateResult {
            ok: false,
            output: String::new(),
            error: Some("no known tools requested".into()),
        });
    }

    let result = app
        .runtime
        .reinstall_python_deps_streaming(&selected, move |chunk| {
            let _ = on_output.send(chunk.to_string());
        })
        .await;

    Ok(match result {
        Ok(output) => ToolUpdateResult {
            ok: true,
            output,
            error: None,
        },
        Err(e) => {
            let message = e.to_string();
            ToolUpdateResult {
                ok: false,
                output: message.clone(),
                error: Some(message),
            }
        }
    })
}

#[tauri::command]
pub async fn list_tools(app: State<'_, App>) -> Result<Vec<ToolStatus>, String> {
    let mut statuses = Vec::with_capacity(Tool::all().len());
    for tool in Tool::all() {
        statuses.push(app.runtime.status(tool).await);
    }
    Ok(statuses)
}

#[tauri::command]
pub fn extract_urls(text: String) -> Vec<String> {
    mm_core::extract_urls(&text)
}

#[tauri::command]
pub fn reset_python_deps(app: State<'_, App>) -> Result<(), String> {
    app.runtime
        .reset_python_overlay()
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::validate_download_path;

    #[test]
    fn check_download_path_does_not_create_missing_dirs() {
        let root = std::env::temp_dir().join(format!("mm-path-check-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let nested = root.join("nested").join("MediaMagnet");
        validate_download_path(nested.to_str().unwrap()).unwrap();
        assert!(!root.join("nested").exists());

        let file = root.join("not-a-dir");
        std::fs::write(&file, b"x").unwrap();
        assert!(validate_download_path(file.to_str().unwrap()).is_err());

        let _ = std::fs::remove_dir_all(&root);
    }
}
