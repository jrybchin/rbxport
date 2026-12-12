//! Render locally. Only the guarded extension importer can commit a revision.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

use std::io::{BufRead, BufReader};
use std::process::Stdio;
use tauri::{ipc::Channel, Manager, State, WebviewUrl, WebviewWindowBuilder};

pub const WINDOW: &str = "track-editor";
use tauri_plugin_dialog::DialogExt;

use crate::commands::blocking;
use crate::error::{AppError, AppResult, ErrorKind};
use crate::state::AppState;

use std::sync::atomic::{AtomicBool, Ordering};
static QUITTING: AtomicBool = AtomicBool::new(false);
pub fn quitting() -> bool {
    QUITTING.load(Ordering::Acquire)
}
pub fn shutdown() {
    QUITTING.store(true, Ordering::Release);
    stop();
}

static RENDER: Mutex<()> = Mutex::new(());
static INPUT: Mutex<Option<std::process::ChildStdin>> = Mutex::new(None);

pub fn stop() {
    if let Ok(mut pipe) = INPUT.lock() {
        pipe.take();
    }
}

// Give the engine time to release media handles and remove scratch data.
// The Windows job still closes the entire process tree on abnormal exit.
pub fn drain() {
    stop();
    for _ in 0..150 {
        if RENDER.try_lock().is_ok() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

/// Accept an id from the webview. Only the library resolves a collection path.
#[tauri::command]
pub async fn extend_track(
    app: tauri::AppHandle,
    exports: Channel<String>,
    state: State<'_, Arc<AppState>>,
    track_id: String,
    replace: bool,
) -> AppResult<Option<String>> {
    let state = Arc::clone(&state);
    blocking("extend_track", move || {
        if state.device_assets(&track_id).is_some() {
            return Err(AppError::new(
                ErrorKind::Malformed,
                "Choose a track in the local collection.",
            ));
        }
        let source = state
            .library()?
            .audio_path_of(&track_id)
            .map(PathBuf::from)
            .ok_or_else(missing_source)?;
        render(&app, &source, &exports, replace, Some(track_id))
    })
    .await
}

fn missing_source() -> AppError {
    AppError::new(ErrorKind::NotFound, "Choose an available local audio file.")
}

/// The native picker also works before a track is in the collection.
#[tauri::command]
pub async fn extend_file(
    app: tauri::AppHandle,
    exports: Channel<String>,
    replace: bool,
) -> AppResult<Option<String>> {
    blocking("extend_file", move || {
        let picked = app
            .dialog()
            .file()
            .add_filter(
                "Audio",
                &[
                    "wav", "mp3", "aiff", "aif", "flac", "m4a", "aac", "ogg", "opus", "wma",
                ],
            )
            .blocking_pick_file();
        let Some(file) = picked else { return Ok(None) };
        let source = file.into_path().map_err(|_| missing_source())?;
        render(&app, &source, &exports, replace, None)
    })
    .await
}

fn configured_path(name: &str) -> AppResult<PathBuf> {
    // Support a double-click launch without a shell or global environment changes.
    let value = std::env::var_os(name).map(PathBuf::from).or_else(|| {
        let config = std::env::current_exe()
            .ok()?
            .with_file_name("track-extender.json");
        let paths: serde_json::Value = serde_json::from_slice(&std::fs::read(config).ok()?).ok()?;
        Some(PathBuf::from(paths.get(name)?.as_str()?))
    });
    value.filter(|p| p.is_absolute()).ok_or_else(|| {
        AppError::new(
            ErrorKind::NotFound,
            format!("Check {name} in track-extender.json next to rbxport.exe."),
        )
    })
}

#[cfg(windows)]
#[allow(unsafe_code)]
fn worker_job(child: &std::process::Child) -> std::io::Result<std::os::windows::io::OwnedHandle> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::System::JobObjects::*;
    // SAFETY: the new non-inherited handle has exactly one owner. Both handles
    // and the initialized limit structure remain alive throughout the calls.
    unsafe {
        let raw = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if raw.is_null() {
            return Err(std::io::Error::last_os_error());
        }
        let job = OwnedHandle::from_raw_handle(raw);
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        if SetInformationJobObject(
            raw,
            JobObjectExtendedLimitInformation,
            std::ptr::from_ref(&info).cast(),
            std::mem::size_of_val(&info) as u32,
        ) == 0
            || AssignProcessToJobObject(raw, child.as_raw_handle()) == 0
        {
            return Err(std::io::Error::last_os_error());
        }
        Ok(job)
    }
}

fn failed(e: impl std::fmt::Display) -> AppError {
    AppError::new(ErrorKind::Malformed, format!("Track Extender: {e}"))
}

fn render(
    app: &tauri::AppHandle,
    source: &Path,
    exports: &Channel<String>,
    replace: bool,
    track: Option<String>,
) -> AppResult<Option<String>> {
    let _guard = RENDER.try_lock().map_err(|_| {
        AppError::new(
            ErrorKind::Busy,
            "Another track is being extended. Wait for it to finish.",
        )
    })?;
    if !source.is_absolute() || !source.is_file() {
        return Err(missing_source());
    }
    let location = app.state::<Arc<AppState>>().location()?;
    let mut latest = None;
    let mut requested = false;
    let python = configured_path("TRACK_EXTENDER_GPU_PYTHON")?;
    let entry = configured_path("TRACK_EXTENDER_HOME")?.join("run.py");
    let workspace = configured_path("TRACK_EXTENDER_WORKSPACE")?;
    if !entry.is_file() || !python.is_file() || !workspace.is_dir() {
        return Err(AppError::new(
            ErrorKind::NotFound,
            "Check the Track Extender launcher paths.",
        ));
    }
    #[cfg(windows)]
    let _exclusive = {
        use std::os::windows::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .share_mode(0)
            .open(workspace.join(".rbx-editor.lock"))
            .map_err(|_| failed("Another editor is running or this workspace is unavailable."))?
    };
    // No shell or command interpreter: an audio filename is always just one argument.
    let mut command = Command::new(python);
    if let Ok(bin) = configured_path("TRACK_EXTENDER_FFMPEG_BIN") {
        if !bin.join("ffmpeg.exe").is_file() {
            return Err(failed(
                "Check TRACK_EXTENDER_FFMPEG_BIN in track-extender.json.",
            ));
        }
        let current = std::env::var_os("PATH").unwrap_or_default();
        let paths = std::iter::once(bin).chain(std::env::split_paths(&current));
        command.env("PATH", std::env::join_paths(paths).map_err(failed)?);
    }
    command
        .env("RBXPORT_REPLACE", if replace { "1" } else { "0" })
        .env_remove("PYTHONPATH")
        .env("PYTHONIOENCODING", "utf-8")
        .args(["-B", "-s"])
        .arg(entry)
        .args(["--offline-gpu", "--workspace"])
        .arg(&workspace)
        .arg("--rbxport-editor")
        .arg(source)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }

    let mut child = command.spawn().map_err(failed)?;
    #[cfg(windows)]
    let _job = worker_job(&child).map_err(|e| {
        let _ = child.kill();
        let _ = child.wait();
        failed(e)
    })?;
    *INPUT
        .lock()
        .map_err(|_| failed("Editor pipe unavailable"))? = child.stdin.take();
    let mut window = None;
    let session = (|| {
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| failed("No editor pipe"))?;
        for line in BufReader::new(stdout).lines() {
            let line = line.map_err(failed)?;
            let Ok(msg) = serde_json::from_str::<serde_json::Value>(&line) else {
                continue;
            };
            if let Some(reason) = msg["error"].as_str() {
                return Err(failed(reason));
            }
            if let Some(address) = msg["url"].as_str() {
                let url = tauri::Url::parse(address).map_err(failed)?;
                if window.is_some()
                    || url.scheme() != "http"
                    || url.host_str() != Some("127.0.0.1")
                    || url.port().is_none()
                    || url.path().len() < 16
                {
                    return Err(failed("Invalid editor address"));
                }
                if app.get_webview_window(crate::MAIN_WINDOW).is_none() {
                    return Err(failed("Application closed"));
                }
                let builder =
                    WebviewWindowBuilder::new(app, WINDOW, WebviewUrl::External(url.clone()));
                let builder = match crate::browser_args() {
                    Some(args) => builder.additional_browser_args(&args),
                    None => builder,
                };
                let editor = builder
                    .title("rbxport · Track Extender")
                    .inner_size(1340., 880.)
                    .center()
                    .disable_drag_drop_handler()
                    .on_navigation(move |next| {
                        next.origin() == url.origin() && next.path().starts_with(url.path())
                    })
                    .build()
                    .map_err(failed)?;
                let _ = editor.hide_menu();
                editor.on_window_event(move |event| {
                    if matches!(
                        event,
                        tauri::WindowEvent::Destroyed | tauri::WindowEvent::CloseRequested { .. }
                    ) {
                        stop();
                    }
                });
                window = Some(editor);
            } else if msg["replace_request"] == true && replace && window.is_some() {
                if latest.is_none() {
                    return Err(failed(
                        "No completed replacement. Reopen the editor and render again.",
                    ));
                }
                // Release the worker's audio handles before committing on Windows.
                requested = true;
                break;
            } else if msg["pending"] == true && replace {
                // Never fall back to an older revision after cancellation or failure.
                latest = None;
            } else if msg["path"].is_string() && window.is_some() {
                let output = checked_output(line.as_bytes(), &workspace, source)?;
                let ticket = crate::extension_import::Ticket::new(
                    &location,
                    source,
                    track.clone(),
                    output,
                    msg,
                    replace,
                )?;
                if replace {
                    // The editor needs its working file for playback until it closes.
                    latest = Some(ticket);
                } else {
                    exports.send(ticket.register()?).map_err(failed)?;
                }
            }
        }
        if window.is_none() {
            return Err(failed(
                "Editor exited before opening. Check GPU Python and workspace.",
            ));
        }
        Ok(())
    })();
    stop();
    if let Some(editor) = window {
        let _ = editor.destroy();
    }
    if session.is_err() {
        let _ = child.kill();
    }
    let status = child.wait().map_err(failed)?;
    session?;
    if !status.success() {
        return Err(failed("Editor stopped unexpectedly"));
    }
    if quitting() || !requested {
        return Ok(None);
    }
    latest
        .map(crate::extension_import::Ticket::register)
        .transpose()
}

#[derive(serde::Deserialize)]
struct Rendered {
    path: String,
}

fn checked_output(bytes: &[u8], workspace: &Path, source: &Path) -> AppResult<String> {
    let invalid = || {
        AppError::new(
            ErrorKind::Malformed,
            "Track Extender did not return a new local export.",
        )
    };
    let reply: Rendered = serde_json::from_slice(bytes).map_err(|_| invalid())?;
    let path = Path::new(&reply.path);
    let exports = workspace.join("exports");
    // Keep the original Windows spelling for rekordbox. Canonical paths may
    // contain a verbatim prefix that other DJ applications do not understand.
    let resolved = path.canonicalize().map_err(|_| invalid())?;
    if !path.is_absolute()
        || !path.is_file()
        || !matches!(
            path.extension().and_then(|s| s.to_str()),
            Some("wav" | "mp3")
        )
        || path.parent().and_then(Path::parent) != Some(exports.as_path())
        || resolved.parent().and_then(Path::parent)
            != Some(exports.canonicalize().map_err(|_| invalid())?.as_path())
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
        let output = root
            .join("exports")
            .join("unique")
            .join("café & beats (Extended).wav");
        std::fs::create_dir_all(root.join("exports").join("unique"))?;
        std::fs::write(&source, b"original")?;
        let message = serde_json::to_vec(&serde_json::json!({"path":output}))?;
        assert!(checked_output(&message, root, &source).is_err());
        std::fs::write(&output, b"extended")?;
        assert_eq!(
            PathBuf::from(checked_output(&message, root, &source)?),
            output
        );
        assert!(checked_output(&message, root, &output).is_err());
        let outside = serde_json::to_vec(&serde_json::json!({"path":source}))?;
        assert!(checked_output(&outside, root, &output).is_err());
        assert!(checked_output(b"invalid", root, &source).is_err());
        Ok(())
    }
}
