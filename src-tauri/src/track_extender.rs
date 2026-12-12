//! Render locally. The normal import command is the only collection writer.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

use tauri::State;
use tauri_plugin_dialog::DialogExt;

use crate::commands::blocking;
use crate::error::{AppError, AppResult, ErrorKind};
use crate::state::AppState;

static RENDER: Mutex<()> = Mutex::new(());

/// Accept an id from the webview. Only the library resolves a collection path.
#[tauri::command]
pub async fn extend_track(state: State<'_, Arc<AppState>>, track_id: String) -> AppResult<String> {
    let state = Arc::clone(&state);
    blocking("extend_track", move || {
        if state.device_assets(&track_id).is_some() {
            return Err(AppError::new(ErrorKind::Malformed, "Choose a track in the local collection."));
        }
        let source = state.library()?.audio_path_of(&track_id).map(PathBuf::from)
            .ok_or_else(missing_source)?;
        render(&source)
    }).await
}

fn missing_source() -> AppError {
    AppError::new(ErrorKind::NotFound, "Choose an available local audio file.")
}

/// The native picker also works before a track is in the collection.
#[tauri::command]
pub async fn extend_file<R: tauri::Runtime>(app: tauri::AppHandle<R>) -> AppResult<Option<String>> {
    blocking("extend_file", move || {
        let picked = app.dialog().file()
            .add_filter("Audio", &["wav", "mp3", "aiff", "aif", "flac", "m4a", "aac", "ogg", "opus", "wma"])
            .blocking_pick_file();
        let Some(file) = picked else { return Ok(None) };
        let source = file.into_path().map_err(|_| missing_source())?;
        render(&source).map(Some)
    }).await
}

fn configured_path(name: &str) -> AppResult<PathBuf> {
    std::env::var_os(name).map(PathBuf::from).filter(|path| path.is_absolute()).ok_or_else(|| {
        AppError::new(ErrorKind::NotFound, "Open rbxport with the Track Extender launcher.")
            .with_detail(format!("Missing {name}"))
    })
}

fn render(source: &Path) -> AppResult<String> {
    let _guard = RENDER.try_lock().map_err(|_| AppError::new(
        ErrorKind::Busy, "Another track is being extended. Wait for it to finish."
    ))?;
    if !source.is_absolute() || !source.is_file() {
        return Err(missing_source());
    }
    let python = configured_path("TRACK_EXTENDER_GPU_PYTHON")?;
    let entry = configured_path("TRACK_EXTENDER_HOME")?.join("run.py");
    let workspace = configured_path("TRACK_EXTENDER_WORKSPACE")?;
    if !entry.is_file() || !python.is_file() || !workspace.is_dir() {
        return Err(AppError::new(ErrorKind::NotFound, "Check the Track Extender launcher paths."));
    }
    // No shell or command interpreter: an audio filename is always just one argument.
    let mut command = Command::new(python);
    command.env_remove("PYTHONPATH").env("PYTHONIOENCODING", "utf-8")
        .args(["-B", "-s"]).arg(entry).args(["--offline-gpu", "--workspace"])
        .arg(&workspace).arg("--rbxport").arg(source);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let output = command.output().map_err(|e| {
        AppError::new(ErrorKind::Internal, "Could not start Track Extender.").with_detail(e.to_string())
    })?;
    if !output.status.success() {
        let reason = serde_json::from_slice::<serde_json::Value>(&output.stdout).ok()
            .and_then(|v| v.get("error")?.as_str().map(str::to_owned))
            .unwrap_or_else(|| String::from_utf8_lossy(&output.stderr).into_owned());
        return Err(AppError::new(ErrorKind::Malformed, "Track Extender could not finish the edit.")
            .with_detail(reason.trim().chars().take(500).collect::<String>()));
    }
    checked_output(&output.stdout, &workspace, source)
}

#[derive(serde::Deserialize)]
struct Rendered {
    path: String,
}

fn checked_output(bytes: &[u8], workspace: &Path, source: &Path) -> AppResult<String> {
    let invalid = || AppError::new(ErrorKind::Malformed, "Track Extender did not return a new local WAV.");
    let reply: Rendered = serde_json::from_slice(bytes).map_err(|_| invalid())?;
    let path = Path::new(&reply.path);
    let exports = workspace.join("exports");
    // Keep the original Windows spelling for rekordbox. Canonical paths may
    // contain a verbatim prefix that other DJ applications do not understand.
    let resolved = path.canonicalize().map_err(|_| invalid())?;
    if !path.is_absolute() || !path.is_file() || path.extension().and_then(|s| s.to_str()) != Some("wav")
        || path.parent().and_then(Path::parent) != Some(exports.as_path())
        || resolved.parent().and_then(Path::parent) != Some(exports.canonicalize().map_err(|_| invalid())?.as_path())
        || resolved == source.canonicalize().map_err(|_| invalid())?
    {
        return Err(invalid());
    }
    Ok(reply.path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_new_export_can_be_imported() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let source = root.join("source.wav");
        let output = root.join("exports").join("unique").join("café & beats (Extended).wav");
        std::fs::create_dir_all(root.join("exports").join("unique"))?;
        std::fs::write(&source, b"original")?;
        let message = serde_json::to_vec(&serde_json::json!({"path":output}))?;
        assert!(checked_output(&message, root, &source).is_err());
        std::fs::write(&output, b"extended")?;
        assert_eq!(PathBuf::from(checked_output(&message, root, &source)?), output);
        assert!(checked_output(&message, root, &output).is_err());
        let outside = serde_json::to_vec(&serde_json::json!({"path":source}))?;
        assert!(checked_output(&outside, root, &output).is_err());
        assert!(checked_output(b"invalid", root, &source).is_err());
        Ok(())
    }
}
