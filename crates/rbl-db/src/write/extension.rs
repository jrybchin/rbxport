//! Guarded import of a separately rendered extension. Never alter an existing
//! recording or analysis file. Only publish references to complete new files.
use super::*;
use rbl_anlz::{Beat, RekordboxWaves};

fn refused(message: impl ToString) -> DbError {
    DbError::WriteRefused(message.to_string())
}

fn same_path(a: &Path, b: &Path) -> bool {
    a == b
        || (cfg!(windows)
            && a.to_string_lossy().replace('\\', "/").to_lowercase()
                == b.to_string_lossy().replace('\\', "/").to_lowercase())
}

// Resolve using the same substitutions as the browser, including explicit
// mappings. A picker must never silently select one of several owners.
fn owner(conn: &Connection, paths: &crate::TrackPaths, path: &Path) -> Result<Option<String>> {
    if !path.is_absolute() {
        return Err(refused("Choose an absolute local path."));
    }
    // Skip unrelated rows before allocating or probing a cloud path. Drive
    // substitutions preserve the file name. A custom mapping might not.
    let suffix = path
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| n.is_ascii() && crate::path_map::active().is_empty())
        .map(|name| format!("%{name}"));
    let mut stmt = conn.prepare(&format!(
        "SELECT {}, ID FROM djmdContent WHERE rb_local_deleted=0
           AND (?1 IS NULL OR FolderPath LIKE ?1 OR OrgFolderPath LIKE ?1)",
        crate::StoredPath::COLUMNS
    ))?;
    let mut rows = stmt.query([suffix])?;
    let mut found = None;
    while let Some(row) = rows.next()? {
        let stored = crate::StoredPath::from_row(row)?;
        if same_path(Path::new(&paths.resolve(&stored)), path) {
            if found.is_some() {
                return Err(refused(
                    "Multiple collection entries refer to this recording.",
                ));
            }
            found = Some(row.get(5)?);
        }
    }
    Ok(found)
}

impl Library {
    pub fn extension_source_id(&self, path: &Path) -> Result<Option<String>> {
        owner(self.connection(), &self.track_paths(), path)
    }
}

#[derive(Clone, Copy)]
struct Body {
    start: i64,
    end: i64,
    offset: i64,
}

impl Body {
    // Source audio is [start, end). A loop can stop exactly at the cut,
    // but it must start in retained audio. Never shorten a partial loop.
    fn marker(self, start: i64, end: Option<i64>) -> Result<Option<(i64, Option<i64>)>> {
        if !(self.start..self.end).contains(&start) || end.is_some_and(|t| t > self.end) {
            return Ok(None);
        }
        let shifted_end = match end {
            Some(t) if t > 0 => Some(self.shift(t)?),
            other => other,
        };
        Ok(Some((self.shift(start)?, shifted_end)))
    }

    fn shift(self, ms: i64) -> Result<i64> {
        ms.checked_add(self.offset)
            .filter(|v| (0..=i64::from(u32::MAX)).contains(v))
            .ok_or_else(|| refused("Cue time out of range."))
    }

    fn grid(self, source: &[Beat], duration: i64) -> Result<Vec<Beat>> {
        let mut beats = Vec::new();
        for beat in source
            .iter()
            .filter(|b| (self.start..self.end).contains(&i64::from(b.time_ms)))
        {
            let time_ms = u32::try_from(self.shift(i64::from(beat.time_ms))?).map_err(refused)?;
            if beat.tempo_x100 == 0
                || !(1..=4).contains(&beat.beat_number)
                || beats.last().is_some_and(|b: &Beat| b.time_ms >= time_ms)
            {
                return Err(refused("Invalid source beatgrid."));
            }
            beats.push(Beat { time_ms, ..*beat });
        }
        let Some(first) = beats.first().copied() else {
            return Ok(beats);
        };
        let last = beats[beats.len() - 1];
        // Count from the original edge, never from a previously rounded beat.
        let mut result = Vec::new();
        for (anchor, dir) in [(first, -1_i64), (last, 1_i64)] {
            let tempo = i64::from(anchor.tempo_x100);
            for n in 1_i64.. {
                let time = i64::from(anchor.time_ms) + dir * ((6_000_000 * n + tempo / 2) / tempo);
                if !(0..duration).contains(&time) {
                    break;
                }
                let number = (i64::from(anchor.beat_number) - 1 + n * dir).rem_euclid(4) + 1;
                result.push(Beat {
                    time_ms: u32::try_from(time).map_err(refused)?,
                    beat_number: u16::try_from(number).map_err(refused)?,
                    ..anchor
                });
            }
            if dir < 0 {
                result.reverse();
                result.append(&mut beats);
            }
        }
        Ok(result)
    }
}

fn render_analysis(
    path: &Path,
    body: Body,
    source: &[Beat],
) -> Result<(rbl_anlz::encode::AnalysisFiles, u32)> {
    let mut stream = rbl_audio::MonoStream::open(path).map_err(refused)?;
    let rate = stream.sample_rate();
    if rate == 0 {
        return Err(refused("Invalid export sample rate."));
    }
    let mut creator = rbl_analysis::wave_creator::WaveCreator::new(rate);
    let mut frames = 0_i64;
    let mut head = Vec::new();
    while let Some((mono, stereo)) = stream.next_frames() {
        creator.push(stereo);
        frames += i64::try_from(mono.len()).map_err(refused)?;
        if source.is_empty() && head.len() < rate as usize * 120 {
            head.extend_from_slice(mono);
        }
    }
    let duration = (frames * 1000 + i64::from(rate) / 2) / i64::from(rate);
    if frames == 0 || body.end + body.offset > duration + 2 {
        return Err(refused("Export is shorter than the cue mapping."));
    }
    let mut beats = body.grid(source, duration)?;
    if beats.is_empty() {
        if head.is_empty() {
            return Err(refused("No source beats remain in the chosen body."));
        }
        let mut tempo = rbl_analysis::analyse_grid_with(&head, rate, Default::default());
        tempo.extend_to(f64::from(u32::try_from(duration).map_err(refused)?) / 1000.);
        beats = tempo
            .beats
            .into_iter()
            .map(|b| Beat {
                time_ms: b.time_ms,
                beat_number: b.beat_number,
                tempo_x100: b.tempo_x100,
            })
            .collect();
    }
    let w = creator.finish();
    let waves = RekordboxWaves {
        pwav: w.pwav,
        pwv2: w.pwv2,
        pwvc: w.pwvc,
        pwv3: w.pwv3,
        pwv4: w.pwv4,
        pwv5: w.pwv5,
        pwv6: w.pwv6,
        pwv7: w.pwv7,
    };
    let pvbr = rbl_anlz::pvbr::from_path(path);
    let files = rbl_anlz::encode::author_with_rekordbox_waves_and_pvbr(
        &rbl_anlz::share_tree_ppth(&path.to_string_lossy()),
        &beats,
        &waves,
        Default::default(),
        pvbr.as_ref(),
    );
    Ok((files, beats.first().map_or(0, |b| u32::from(b.tempo_x100))))
}

// A bank slot is a separate reference to the original content ID. It stays
// there on Create New. On Replace its positions must move with that ID.
fn shift_bank_slots(tx: &Connection, id: &str, body: Body, usn: i64, stamp: &str) -> Result<()> {
    let exists:bool=tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='djmdSongHotCueBanklist' COLLATE NOCASE)",
        [], |row|row.get(0))?;
    if !exists {
        return Ok(());
    }
    let mut stmt=tx.prepare("SELECT ID,InMsec,OutMsec FROM djmdSongHotCueBanklist WHERE ContentID=?1 AND rb_local_deleted=0 AND InMsec IS NOT NULL")?;
    let slots = stmt
        .query_map([id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, Option<i64>>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (slot, start, end) in slots {
        let Some((new_start, new_end)) = body.marker(start, end)? else {
            let changed = tx.execute(
                "UPDATE djmdSongHotCueBanklist SET rb_local_deleted=1, rb_local_usn=?2, updated_at=?3
                 WHERE ID=?1 AND rb_local_deleted=0",
                params![slot, usn, stamp],
            )?;
            if changed != 1 {
                return Err(refused("Hot cue bank changed."));
            }
            continue;
        };
        let changed = tx.execute(
            "UPDATE djmdSongHotCueBanklist SET InMsec=?2, OutMsec=?3,
          InFrame=0,InMpegFrame=0,InMpegAbs=0,OutFrame=NULL,OutMpegFrame=NULL,OutMpegAbs=NULL,
          InPointSeekInfo=NULL,OutPointSeekInfo=NULL,CueMicrosec=NULL,rb_local_usn=?4,updated_at=?5
          WHERE ID=?1 AND rb_local_deleted=0",
            params![slot, new_start, new_end, usn, stamp],
        )?;
        if changed != 1 {
            return Err(refused("Hot cue bank changed."));
        }
    }
    Ok(())
}

fn transfer_cues(
    tx: &Connection,
    rng: &mut Rng,
    source: &str,
    dest: &str,
    body: Body,
    usn: i64,
    stamp: &str,
) -> Result<()> {
    if source == dest {
        shift_bank_slots(tx, source, body, usn, stamp)?;
    }
    let cues = cue_rows_where(tx, "ContentID=?1 AND rb_local_deleted=0", source)?;
    for cue in cues {
        let number = |name| match cue.column(name) {
            Some(Value::Integer(v)) => Ok(*v),
            _ => Err(refused("Invalid cue position.")),
        };
        let out = match cue.column("OutMsec") {
            Some(Value::Null) => None,
            _ => Some(number("OutMsec")?),
        };
        let Some((start, end)) = body.marker(number("InMsec")?, out)? else {
            // A separate import simply omits this marker. Replacement retires
            // it in the same transaction as the track and analysis changes.
            if source == dest {
                let changed = tx.execute(
                    "UPDATE djmdCue SET rb_local_deleted=1, rb_local_usn=?2, updated_at=?3
                     WHERE ID=?1 AND rb_local_deleted=0",
                    params![cue.id, usn, stamp],
                )?;
                if changed != 1 {
                    return Err(refused("The source cues changed."));
                }
            }
            continue;
        };
        // Old frame indexes and compressed seek offsets belong to the old
        // encoding. Use the desktop writer's unindexed cue representation.
        let changed = if source == dest {
            tx.execute("UPDATE djmdCue SET InMsec=?2, OutMsec=?3, InFrame=0, InMpegFrame=0, InMpegAbs=0,
              OutFrame=NULL, OutMpegFrame=NULL, OutMpegAbs=NULL, CueMicrosec=NULL, InPointSeekInfo=NULL, OutPointSeekInfo=NULL,
              rb_local_usn=?4, updated_at=?5 WHERE ID=?1 AND rb_local_deleted=0",params![cue.id,start,end,usn,stamp])?
        } else {
            let id = unused_id_in(tx, rng, "djmdCue", MAX_CUE_ID)?;
            tx.execute("INSERT INTO djmdCue (ID,ContentID,InMsec,OutMsec,InFrame,InMpegFrame,InMpegAbs,Kind,Color,ColorTableIndex,
                 ActiveLoop,Comment,BeatLoopSize,ContentUUID,UUID,rb_data_status,rb_local_data_status,rb_local_deleted,rb_local_synced,rb_local_usn,created_at,updated_at)
              SELECT ?1,?2,?3,?4,0,0,0,Kind,Color,ColorTableIndex,ActiveLoop,Comment,BeatLoopSize,
                (SELECT UUID FROM djmdContent WHERE ID=?2),?5,0,0,0,0,?6,?7,?7 FROM djmdCue WHERE ID=?8",
                params![id,dest,start,end,rng.uuid4(),usn,stamp,cue.id])?
        };
        if changed != 1 {
            return Err(refused("The source cues changed."));
        }
    }
    Ok(())
}

fn source_grid(
    conn: &Connection,
    source: &str,
    share: &Path,
    replace: bool,
) -> Result<(String, Vec<Beat>)> {
    let (relative, locked, special): (String, bool, bool) = conn.query_row(
        "SELECT COALESCE(AnalysisDataPath,''), (COALESCE(Analysed,0) & 128) != 0,
        (COALESCE(ContentLink,0) & ?2) != 0 OR COALESCE(ServiceID,0) != 0
        FROM djmdContent WHERE ID=?1 AND rb_local_deleted=0",
        params![source, SPECIAL_PATH_LINKS],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    if replace && (locked || special) {
        return Err(refused(
            "Cannot replace a locked, synced or streaming track.",
        ));
    }
    if relative.is_empty() {
        return Ok((relative, Vec::new()));
    }
    let dat = rbl_anlz::resolve(share, &relative).map_err(refused)?;
    if !dat.try_exists()? {
        return Ok((relative, Vec::new()));
    }
    if !dat.canonicalize()?.starts_with(share.canonicalize()?) {
        return Err(refused("Analysis outside the library."));
    }
    let beats = rbl_anlz::Anlz::read(&dat)
        .map_err(refused)?
        .beat_grid()
        .unwrap_or_default();
    Ok((relative, beats))
}

impl Writer {
    /// The offset is output body start minus retained source start, in ms.
    /// The caller holds the app's edit and analysis gates. The recording
    /// may already have been staged for replacement by the caller.
    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    pub fn import_extension(
        &mut self,
        source_id: &str,
        expected_source: &Path,
        output: &Path,
        offset_ms: i64,
        start_ms: i64,
        end_ms: i64,
        replace: bool,
    ) -> Result<ImportOutcome> {
        use rbl_core::durable;
        if start_ms < 0
            || end_ms <= start_ms
            || end_ms > i64::from(u32::MAX)
            || !(-start_ms..=i64::from(u32::MAX)).contains(&offset_ms)
            || !output.is_absolute()
            || !output.is_file()
            || same_path(expected_source, output)
        {
            return Err(refused("Invalid extension source, output or timing."));
        }
        let paths = self.library.track_paths();
        let db = self.library.connection();
        if owner(db, &paths, expected_source)?.as_deref() != Some(source_id) {
            return Err(refused(
                "The original recording's collection entry changed.",
            ));
        }
        if let Some(id) = owner(db, &paths, output)? {
            if replace {
                return Err(refused(
                    "The replacement file already belongs to another collection entry.",
                ));
            }
            return Ok(ImportOutcome::Existing(id));
        }
        let body = Body {
            start: start_ms,
            end: end_ms,
            offset: offset_ms,
        };
        let share = self.library.location().share_root.clone();
        let grid = source_grid(db, source_id, &share, replace)?;
        let revision = CoverMediaRevision::at(output)?;
        let tags = crate::import::read_tags(output).map_err(refused)?;
        let stored = ImportPath::new(output, self.library.drive_mapping().as_ref())?;
        if !same_path(Path::new(&paths.stored_to_local(&stored.folder)), output) {
            return Err(refused(
                "A library path mapping would redirect the extension.",
            ));
        }
        let (files, bpm) = render_analysis(output, body, &grid.1)?;
        self.prepare()?;
        let stamp = time::now();
        let tx = self
            .library
            .connection_mut()
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if owner(&tx, &paths, expected_source)?.as_deref() != Some(source_id)
            || grid != source_grid(&tx, source_id, &share, replace)?
            || revision != CoverMediaRevision::at(output)?
        {
            return Err(refused("The source, grid or export changed. Try again."));
        }
        if owner(&tx, &paths, output)?.is_some() || stored.existing_id(&tx)?.is_some() {
            return Err(refused("The export is already in this collection."));
        }
        let (id, usn) = if replace {
            let usn = next_usn(&tx)?;
            let changed = tx.execute("UPDATE djmdContent SET FolderPath=?2,FileNameL=?3,FileNameS='',OrgFolderPath='',Title=?4,
                Length=?5,BitRate=?6,BitDepth=?7,SampleRate=?8,FileSize=?9,FileType=?10,rb_file_id=?11
                WHERE ID=?1 AND rb_local_deleted=0",
                params![source_id,stored.folder,stored.file_name(output),tags.title,tags.duration_sec,tags.bitrate,tags.bit_depth,tags.sample_rate,
                    i64::try_from(tags.file_size).map_err(refused)?,tags.mp4_file_type.or_else(||crate::import::file_type(output)),crate::file_id::column(output)])?;
            if changed != 1 {
                return Err(refused("Original track disappeared."));
            }
            (source_id.to_owned(), usn)
        } else {
            let (mut outcomes, usn) = insert_files(
                &tx,
                &mut self.rng,
                &[output.to_owned()],
                &[Ok(stored)],
                vec![Ok(tags)],
                &stamp,
            )?;
            match (outcomes.pop(), usn) {
                (Some(ImportOutcome::Added(id)), Some(usn)) => (id, usn),
                _ => return Err(refused("The extension could not be added.")),
            }
        };
        transfer_cues(&tx, &mut self.rng, source_id, &id, body, usn, &stamp)?;
        // An exclusive new directory means the old track's grid and waveforms
        // survive unchanged, even on replacement or a failed SQL commit.
        let uuid = self.rng.uuid4();
        let (head, tail) = uuid.split_at(3);
        let mut parent = share.clone();
        for part in ["PIONEER", "USBANLZ", head] {
            parent.push(part);
            durable::create_dir_all(&parent)?;
            if !parent.canonicalize()?.starts_with(share.canonicalize()?) {
                return Err(refused("Analysis location outside library."));
            }
        }
        let folder = tempfile::Builder::new()
            .prefix(tail)
            .rand_bytes(0)
            .tempdir_in(&parent)?;
        for (name, data) in [
            ("ANLZ0000.DAT", files.dat),
            ("ANLZ0000.EXT", files.ext),
            ("ANLZ0000.2EX", files.two_ex),
        ] {
            durable::write(&folder.path().join(name), &data)?;
        }
        durable::sync_dir(&parent)?;
        let relative = format!("/PIONEER/USBANLZ/{head}/{tail}/ANLZ0000.DAT");
        let changed = tx.execute("UPDATE djmdContent SET AnalysisDataPath=?2, Analysed=?3,
            ContentLink=COALESCE(ContentLink,?4)|0xc0600, AnalysisUpdated=CAST(COALESCE(AnalysisUpdated,'0') AS INTEGER)+1,
            BPM=CASE WHEN ?5>0 THEN ?5 ELSE BPM END,rb_local_usn=?6,updated_at=?7 WHERE ID=?1 AND rb_local_deleted=0",
            params![id,relative,ANALYSED_FULL,CONTENT_LINK_LOCAL,bpm,usn,stamp])?;
        if changed != 1 {
            return Err(refused("Cannot register analysis."));
        }
        set_counter(&tx, usn)?;
        tx.commit()?;
        let _ = folder.keep();
        self.import_covers(std::iter::once(id.as_str()));
        Ok(ImportOutcome::Added(id))
    }
}
