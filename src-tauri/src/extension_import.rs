//! Session-local export receipts. The webview can redeem a ticket, never
//! supply a filesystem path, timing offset or deletion target.
use crate::commands::{announce_history, blocking, reload, write_error};
use crate::dto::{ImportReportDto, ImportedTrackDto, RowDto};
use crate::error::{AppError, AppResult, ErrorKind};
use crate::state::AppState;
use rbl_core::durable::{file_identity_at, FileIdentity};
use rbl_db::write::{ImportOutcome, Writer};
use rbl_db::DbError;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tauri::{Manager, State};

#[derive(Clone, serde::Deserialize)]
struct Mapping {
    sample_rate: i64,
    source_frames: i64,
    output_frames: i64,
    source_start_frame: i64,
    source_end_frame: i64,
    output_start_frame: i64,
}

impl Mapping {
    fn milliseconds(&self) -> rbl_db::Result<(i64, i64, i64)> {
        let start = self.source_start_frame;
        let end = self.source_end_frame;
        let first = self.output_start_frame;
        let rate = self.sample_rate;
        if !(8000..=768000).contains(&rate)
            || start < 0
            || end <= start
            || end > self.source_frames
            || first < 0
            || self.source_frames > rate * 86400
            || self.output_frames > rate * 86400
            || first > self.output_frames
            || end - start > self.output_frames - first
        {
            return Err(DbError::Conflict(
                "Invalid retained audio range. Re-render the extension.".into(),
            ));
        }
        let ms = |frames: i64| (frames * 1000 + frames.signum() * (rate / 2)) / rate;
        Ok((ms(first - start), ms(start), ms(end)))
    }
}

#[derive(Clone, serde::Deserialize)]
struct Render {
    mapping: Mapping,
    source_sha256: String,
    output_sha256: String,
}

#[derive(Clone)]
pub(crate) struct Ticket {
    database: PathBuf,
    identity: FileIdentity,
    source: PathBuf,
    track: Option<String>,
    output: PathBuf,
    render: Render,
    replace: bool,
}

static PENDING: Mutex<VecDeque<(String, Ticket)>> = Mutex::new(VecDeque::new());
static COMMIT: Mutex<()> = Mutex::new(());
fn expired() -> AppError {
    AppError::new(
        ErrorKind::Conflict,
        "This export session expired. Reopen the recording.",
    )
}
impl Ticket {
    pub(crate) fn new(
        location: &rbl_db::LibraryLocation,
        source: &Path,
        track: Option<String>,
        output: String,
        msg: serde_json::Value,
        replace: bool,
    ) -> AppResult<Self> {
        let render: Render = serde_json::from_value(msg).map_err(|_| {
            AppError::new(
                ErrorKind::Malformed,
                "Missing cue timing. Update the Track Extender engine.",
            )
        })?;
        render.mapping.milliseconds().map_err(write_error)?;
        Ok(Self {
            database: location.master_db.clone(),
            identity: file_identity_at(&location.master_db).map_err(|_| expired())?,
            source: source.to_owned(),
            track,
            output: output.into(),
            render,
            replace,
        })
    }

    pub(crate) fn register(self) -> AppResult<String> {
        let key = uuid::Uuid::new_v4().to_string();
        let mut pending = PENDING.lock().map_err(|_| expired())?;
        if pending.len() >= 128 {
            pending.pop_front();
        }
        pending.push_back((key.clone(), self));
        Ok(key)
    }

    fn apply(&self, writer: &mut Writer, owner: Option<&str>) -> rbl_db::Result<ImportReportDto> {
        let (offset, start, end) = self.render.mapping.milliseconds()?;
        if writer.library().location().master_db != self.database
            || file_identity_at(&self.database)? != self.identity
            || writer
                .library()
                .extension_source_id(&self.source)?
                .as_deref()
                != owner
        {
            return Err(DbError::Conflict(
                "Library or recording changed. Reopen the editor.".into(),
            ));
        }
        // Restored previews may be in use by an earlier Create New import.
        // Never remove that file when replacing the original collection row.
        let keep_export = self.replace
            && writer
                .library()
                .extension_source_id(&self.output)?
                .is_some();
        let mut commit = |file: &Path| {
            let outcome = if let Some(id) = owner {
                writer.import_extension(id, &self.source, file, offset, start, end, self.replace)?
            } else {
                writer
                    .import_files(&[file.to_owned()])?
                    .pop()
                    .ok_or_else(|| DbError::Conflict("Import produced no track.".into()))?
            };
            let (id, added) = match outcome {
                ImportOutcome::Added(id) => (id, true),
                ImportOutcome::Existing(id) if !self.replace => (id, false),
                ImportOutcome::Existing(_) => {
                    return Err(DbError::Conflict(
                        "The replacement already belongs to another track.".into(),
                    ))
                }
                ImportOutcome::Refused(reason) => {
                    return Err(DbError::Conflict(reason.to_string()))
                }
            };
            let track = ImportedTrackDto {
                id,
                title: file
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned(),
            };
            let mut report = ImportReportDto {
                imported: u32::from(added),
                tracks: vec![],
                existing: vec![],
                skipped: vec![],
            };
            // Existing collection sources already have retimed analysis. Do
            // not let the automatic analysis queue overwrite their beatgrid.
            if added && owner.is_none() {
                report.tracks.push(track);
            } else {
                report.existing.push(track);
            }
            Ok(report)
        };
        let r = &self.render;
        if self.replace {
            crate::extension_disk::replace(
                &self.source,
                &self.output,
                &r.source_sha256,
                &r.output_sha256,
                keep_export,
                commit,
            )
        } else {
            crate::extension_disk::verify(&self.source, &r.source_sha256)?;
            crate::extension_disk::verify(&self.output, &r.output_sha256)?;
            commit(&self.output)
        }
    }
}

#[tauri::command]
pub async fn commit_extension(
    app: tauri::AppHandle,
    state: State<'_, Arc<AppState>>,
    ticket: String,
    reloaded: tauri::ipc::Channel<RowDto>,
) -> AppResult<Option<ImportReportDto>> {
    let current = Arc::clone(&state);
    let handle = app.clone();
    let (result, released) = blocking("commit_extension", move || {
        let mut released = None;
        let result = commit(&handle, &current, ticket, &mut released);
        Ok((result, released))
    })
    .await?;
    let refresh = if matches!(&result, Ok(Some(r)) if r.imported > 0) {
        let loaded = reload(app.clone(), Arc::clone(&state)).await;
        if loaded.is_ok() {
            announce_history(&app, &state);
            // Replacements retain their ID. Publish the new analysis only
            // after the index points to its DAT, EXT and 2EX files.
            if let Ok(Some(report)) = &result {
                for track in &report.existing {
                    let _ = tauri::Emitter::emit(&app, "analysis:changed", &track.id);
                }
            }
        }
        loaded.map(|_| ())
    } else {
        Ok(())
    };
    // Reopen the committed row, or the unchanged original on a failed write.
    if let Some((database, id)) = released {
        if state.location().is_ok_and(|loc| loc.master_db == database) {
            if let Ok(library) = state.library() {
                if let Some(index) = library.row_of(&id) {
                    if let Some(row) = crate::state::rows_to_dto(&library, &[index], 0).pop() {
                        let _ = reloaded.send(row);
                    }
                }
            }
        }
    }
    refresh?;
    result
}

fn commit(
    handle: &tauri::AppHandle,
    current: &AppState,
    ticket: String,
    released: &mut Option<(PathBuf, String)>,
) -> AppResult<Option<ImportReportDto>> {
    let _single = COMMIT
        .try_lock()
        .map_err(|_| AppError::new(ErrorKind::Busy, "Another extension is being imported."))?;
    let task = PENDING
        .lock()
        .map_err(|_| expired())?
        .iter()
        .find(|(k, _)| k == &ticket)
        .map(|(_, t)| t.clone())
        .ok_or_else(expired)?;
    let forget = || {
        if let Ok(mut list) = PENDING.lock() {
            list.retain(|(k, _)| k != &ticket);
        }
    };
    let location = current.location()?;
    if location.master_db != task.database
        || file_identity_at(&location.master_db).ok() != Some(task.identity)
    {
        return Err(expired());
    }
    let owner = current
        .open_read_only()
        .map_err(write_error)?
        .extension_source_id(&task.source)
        .map_err(write_error)?;
    if task.track.is_some() && task.track != owner {
        return Err(expired());
    }
    if task.replace {
        let root = task.source.ancestors().last().ok_or_else(expired)?;
        if task.source.starts_with(&location.share_root)
            || ["PIONEER", ".PIONEER"].iter().any(|folder| {
                let db = root.join(folder).join("rekordbox");
                db.join("export.pdb").is_file() || db.join("exportLibrary.db").is_file()
            })
        {
            return Err(AppError::new(ErrorKind::ReadOnly,
                "Cannot replace managed library files or DJ export media. Choose Extend Track instead."));
        }
        // A failed permanent operation is never queued as a normal import retry.
        forget();
        if crate::track_extender::quitting() {
            return Ok(None);
        }
    }
    let _gate = current.edit_gate.lock();
    let _files = current.analysis_write.lock();
    if handle.get_webview_window("main").is_none() || current.location()?.master_db != task.database
    {
        return Err(expired());
    }
    if let Some(ref id) = owner {
        if task.replace
            && (handle.state::<Arc<crate::grid::GridEditor>>().is_locked(id)
                || crate::grid::database_locked(&location, id)?)
        {
            return Err(AppError::new(
                ErrorKind::ReadOnly,
                "This track has an analysis lock. Choose Extend Track to keep it unchanged.",
            ));
        }
    }
    crate::file_journal::recover(current.backup_dir(), &location)?;
    if let Some(id) = owner.as_ref().filter(|_| task.replace) {
        let player = handle.state::<Arc<crate::player::Player>>();
        let mut sources = player.loaded_sources.lock();
        let mut tracks = player.loaded_tracks.lock();
        for deck in [rbl_deck::Deck::A, rbl_deck::Deck::B] {
            if tracks.get(&deck) != Some(id)
                || sources.get(&deck).is_some_and(|(_, track, _)| track != id)
            {
                continue;
            }
            *released = Some((task.database.clone(), id.clone()));
            tracks.remove(&deck);
            sources.remove(&deck);
            if let Some(engine) = player.opened() {
                engine.unload(deck);
            }
        }
        drop(tracks);
        drop(sources);
        handle
            .state::<Arc<crate::preview::Preview>>()
            .release_track(id);
    }
    let report = current
        .write(|writer| task.apply(writer, owner.as_deref()))
        .map_err(write_error)?;
    forget();
    Ok(Some(report))
}
