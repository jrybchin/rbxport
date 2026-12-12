#![allow(clippy::unwrap_used, clippy::panic, clippy::pedantic)]
use rbl_anlz::Beat;
use rbl_db::fixture::{self, track_id, Shape};
use rbl_db::write::{ImportOutcome, Writer};
use std::path::{Path, PathBuf};

/// A minimal but genuine WAV, so the tag reader has something real to open.
fn write_wav(path: &std::path::Path, seconds: u32) {
    let rate = 44_100_u32;
    let samples = rate * seconds;
    let data_len = samples * 2;
    let mut out = Vec::with_capacity(44 + data_len as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16_u32.to_le_bytes());
    out.extend_from_slice(&1_u16.to_le_bytes()); // PCM
    out.extend_from_slice(&1_u16.to_le_bytes()); // mono
    out.extend_from_slice(&rate.to_le_bytes());
    out.extend_from_slice(&(rate * 2).to_le_bytes());
    out.extend_from_slice(&2_u16.to_le_bytes());
    out.extend_from_slice(&16_u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    out.resize(44 + data_len as usize, 0);
    std::fs::write(path, out).unwrap();
}

fn setup(base: &Path) -> (Writer, PathBuf, PathBuf, PathBuf) {
    let source = base.join("Input.wav");
    let output = base.join("Input (Extended).wav");
    write_wav(&source, 4);
    write_wav(&output, 8);
    let loc = fixture::build(
        &base.join("db"),
        Shape {
            tracks: 1,
            playlists: 1,
            tracks_per_playlist: 1,
            history_sessions: 0,
            start_usn: 1000,
        },
    )
    .unwrap();
    fixture::point_at_audio(&loc, 0, source.to_str().unwrap(), 4).unwrap();
    let old = loc.share_root.join("old.DAT");
    let beats: Vec<_> = (0u32..8)
        .map(|i| Beat {
            beat_number: (i % 4 + 1) as u16,
            tempo_x100: 12000,
            time_ms: i * 500,
        })
        .collect();
    std::fs::write(
        &old,
        rbl_anlz::write::AnlzBuilder::new()
            .beat_grid(&beats)
            .finish(),
    )
    .unwrap();
    fixture::set_analysis_path(&loc, 0, "/old.DAT").unwrap();
    let mut writer = Writer::open(loc, base.join("backup")).unwrap();
    let id = track_id(0);
    writer
        .set_my_tags(&id, &[fixture::MY_TAG_PEAK.into()])
        .unwrap();
    let memory = writer.add_cue(&id, 0, 250).unwrap();
    writer.set_cue_comment(&memory, "entry").unwrap();
    writer.add_cue(&id, 5, 900).unwrap();
    writer
        .add_beat_loop(&id, 1, 1500, 3500, Some((4, 1)))
        .unwrap();
    (writer, source, output, old)
}

fn verify(writer: &Writer, id: &str) {
    let conn = writer.library().connection();
    let mut stmt=conn.prepare("SELECT Kind,InMsec,OutMsec,Comment FROM djmdCue WHERE ContentID=?1 AND rb_local_deleted=0 ORDER BY Kind").unwrap();
    let rows = stmt
        .query_map([id], |r| {
            Ok((
                r.get::<_, u8>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, Option<i64>>(2)?,
                r.get::<_, String>(3)?,
            ))
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(
        rows,
        vec![
            (0, 2250, None, "entry".into()),
            (1, 3500, Some(5500), "".into()),
            (5, 2900, None, "".into())
        ]
    );
    let dat = rbl_anlz::resolve(
        &writer.library().location().share_root,
        &writer.analysis_data_path_for(id).unwrap(),
    )
    .unwrap();
    let grid = rbl_anlz::Anlz::read(&dat).unwrap().beat_grid().unwrap();
    assert_eq!(grid.len(), 16);
    assert_eq!(
        grid[4],
        Beat {
            beat_number: 1,
            tempo_x100: 12000,
            time_ms: 2000
        }
    );
    assert!(dat.with_extension("EXT").is_file() && dat.with_extension("2EX").is_file());
}

#[test]
fn separate_import_and_retry_do_not_change_original() {
    let d = tempfile::tempdir().unwrap();
    let (mut w, source, out, old) = setup(d.path());
    let id = track_id(0);
    let before = w.cue_rows(&id).unwrap();
    let grid = std::fs::read(&old).unwrap();
    let ImportOutcome::Added(new) = w
        .import_extension(&id, &source, &out, 2000, 0, 4000, false)
        .unwrap()
    else {
        panic!()
    };
    assert_ne!(new, id);
    verify(&w, &new);
    assert_eq!(
        w.import_extension(&id, &source, &out, 2000, 0, 4000, false)
            .unwrap(),
        ImportOutcome::Existing(new)
    );
    assert!(w
        .import_extension(&id, &source, &out, 2000, 0, 4000, true)
        .is_err());
    assert_eq!(before, w.cue_rows(&id).unwrap());
    assert_eq!(grid, std::fs::read(old).unwrap());
}

#[test]
fn replace_keeps_identity_playlist_tags_and_old_assets() {
    let d = tempfile::tempdir().unwrap();
    let (mut w, source, out, old) = setup(d.path());
    let id = track_id(0);
    std::fs::rename(&source, d.path().join("staged.wav")).unwrap();
    assert_eq!(
        w.import_extension(&id, &source, &out, 2000, 0, 4000, true)
            .unwrap(),
        ImportOutcome::Added(id.clone())
    );
    verify(&w, &id);
    assert_eq!(
        w.library().extension_source_id(&out).unwrap(),
        Some(id.clone())
    );
    assert!(old.is_file());
    assert_eq!(
        rbl_db::details::my_tag_names(w.library().connection(), &id),
        vec!["Peak"]
    );
    let count: i64 = w
        .library()
        .connection()
        .query_row(
            "SELECT count(*) FROM djmdSongPlaylist WHERE ContentID=?1 AND rb_local_deleted=0",
            [&id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(count, 1);
    let count: i64 = w
        .library()
        .connection()
        .query_row(
            "SELECT count(*) FROM djmdContent WHERE Length=8 AND rb_local_deleted=0",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(count, 1);
}

#[test]
fn trims_skip_only_cut_markers_on_both_workflows() {
    for replace in [true, false] {
        for (start, end, expected) in [
            // Memory cue before start and a partial loop past end.
            (500, 3400, vec![(5, 2900, None)]),
            // Cue exactly at start, loop ending exactly at end.
            (900, 3500, vec![(1, 3500, Some(5500)), (5, 2900, None)]),
            // The point at the exclusive end is not retained.
            (0, 900, vec![(0, 2250, None)]),
            // A loop whose start was cut must not become a shorter loop.
            (1600, 4000, vec![]),
        ] {
            let d = tempfile::tempdir().unwrap();
            let (mut w, source, out, _) = setup(d.path());
            let id = track_id(0);
            let before = w.cue_rows(&id).unwrap();
            let ImportOutcome::Added(dest) = w
                .import_extension(&id, &source, &out, 2000, start, end, replace)
                .unwrap()
            else {
                panic!()
            };
            assert_eq!(id == dest, replace);
            if !replace {
                assert_eq!(before, w.cue_rows(&id).unwrap());
            }
            let mut q = w.library().connection().prepare(
                "SELECT Kind,InMsec,OutMsec FROM djmdCue WHERE ContentID=?1 AND rb_local_deleted=0 ORDER BY Kind"
            ).unwrap();
            let markers = q
                .query_map([&dest], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, Option<i64>>(2)?,
                    ))
                })
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            assert_eq!(markers, expected);
        }
    }
}

#[test]
fn failed_analysis_write_rolls_back_trimmed_markers() {
    let d = tempfile::tempdir().unwrap();
    let (mut w, source, out, _) = setup(d.path());
    let id = track_id(0);
    let before = w.cue_rows(&id).unwrap();
    w.library()
        .connection()
        .execute_batch(
            "CREATE TRIGGER reject_analysis BEFORE UPDATE OF AnalysisDataPath ON djmdContent
         BEGIN SELECT RAISE(ABORT,'analysis failed'); END;",
        )
        .unwrap();
    assert!(w
        .import_extension(&id, &source, &out, 2000, 500, 3400, true)
        .is_err());
    assert_eq!(before, w.cue_rows(&id).unwrap());
    assert_eq!(w.library().extension_source_id(&source).unwrap(), Some(id));
    assert_eq!(w.library().extension_source_id(&out).unwrap(), None);
}

#[test]
fn lock_and_wrong_source_roll_back() {
    let d = tempfile::tempdir().unwrap();
    let (mut w, source, out, _) = setup(d.path());
    let id = track_id(0);
    let before = w.cue_rows(&id).unwrap();
    for replace in [true, false] {
        assert!(w
            .import_extension(
                &id,
                &d.path().join("other.wav"),
                &out,
                2000,
                0,
                4000,
                replace
            )
            .is_err());
    }
    w.set_analysis_lock(&id, true).unwrap();
    assert!(w
        .import_extension(&id, &source, &out, 2000, 0, 4000, true)
        .is_err());
    assert_eq!(w.cue_rows(&id).unwrap(), before);
    assert_eq!(w.library().extension_source_id(&source).unwrap(), Some(id));
    assert_eq!(w.library().extension_source_id(&out).unwrap(), None);
}

#[test]
fn bank_loop_on_boundary_moves_and_partial_loop_is_retired() {
    let d = tempfile::tempdir().unwrap();
    let (mut w, source, out, _) = setup(d.path());
    let id = track_id(0);
    let schema = include_str!("../src/master_schema.sql")
        .lines()
        .find(|line| line.starts_with("CREATE TABLE `djmdSongHotCueBanklist`"))
        .unwrap();
    w.library().connection().execute_batch(schema).unwrap();
    w.library().connection().execute("INSERT INTO djmdSongHotCueBanklist (ID,ContentID,InMsec,OutMsec,created_at,updated_at) VALUES('slot',?1,1500,3900,'before','before')",[&id]).unwrap();
    let read = |w: &Writer| {
        w.library()
            .connection()
            .query_row(
                "SELECT InMsec,OutMsec FROM djmdSongHotCueBanklist WHERE ID='slot'",
                [],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
            )
            .unwrap()
    };
    w.library().connection().execute("INSERT INTO djmdSongHotCueBanklist (ID,ContentID,InMsec,OutMsec,created_at,updated_at) VALUES('cut',?1,1500,3950,'before','before')",[&id]).unwrap();
    w.import_extension(&id, &source, &out, 2000, 0, 3900, true)
        .unwrap();
    let deleted: i64 = w
        .library()
        .connection()
        .query_row(
            "SELECT rb_local_deleted FROM djmdSongHotCueBanklist WHERE ID='cut'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(deleted, 1);
    assert_eq!(read(&w), (3500, 5900));
}

#[test]
fn duplicate_source_owner_is_never_guessed() {
    let d = tempfile::tempdir().unwrap();
    let (mut w, source, out, _) = setup(d.path());
    let id = track_id(0);
    w.library().connection().execute("INSERT INTO djmdContent (ID,FolderPath,created_at,updated_at) SELECT 'other',FolderPath,created_at,updated_at FROM djmdContent WHERE ID=?1",[&id]).unwrap();
    assert!(w.library().extension_source_id(&source).is_err());
    assert!(w
        .import_extension(&id, &source, &out, 2000, 0, 4000, true)
        .is_err());
    assert_eq!(w.library().extension_source_id(&out).unwrap(), None);
}
