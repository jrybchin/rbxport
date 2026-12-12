//! Replace only in the explicitly selected replacement workflow. The source and
//! export stay intact until the guarded library write commits. A crash may leave
//! an extra copy, but never removes the only copy before the new one is durable.

use std::fs::File;
use std::io::{self, Seek};
use std::path::Path;

use rbl_db::{DbError, Result};
use sha2::{Digest, Sha256};

fn check(file: &mut File, expected: &str) -> Result<()> {
    if !file.metadata()?.is_file() || expected.len() != 64 {
        return Err(DbError::Conflict(
            "Invalid recording or export fingerprint.".into(),
        ));
    }
    file.rewind()?;
    let mut hash = Sha256::new();
    let bytes = io::copy(file, &mut hash)?;
    if bytes == 0 || format!("{:x}", hash.finalize()) != expected {
        return Err(DbError::Conflict(
            "The recording or export changed. Reopen Track Extender before continuing.".into(),
        ));
    }
    file.rewind()?;
    Ok(())
}

pub(crate) fn verify(path: &Path, hash: &str) -> Result<()> {
    check(&mut File::open(path)?, hash)
}

#[cfg(not(windows))]
pub(crate) fn replace<T>(
    _: &Path,
    _: &Path,
    _: &str,
    _: &str,
    _: bool,
    _: impl FnOnce(&Path) -> Result<T>,
) -> Result<T> {
    Err(DbError::Conflict(
        "File replacement requires the Windows desktop app.".into(),
    ))
}

#[cfg(windows)]
pub(crate) use windows::replace;

#[cfg(windows)]
mod windows {
    use super::*;
    use std::fs::{self, OpenOptions};
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use std::os::windows::io::AsRawHandle;
    use std::path::{Component, Prefix};
    use windows_sys::Win32::Storage::FileSystem::{
        FileDispositionInfo, GetDriveTypeW, GetFileInformationByHandle, SetFileInformationByHandle,
        BY_HANDLE_FILE_INFORMATION, DELETE, FILE_ATTRIBUTE_REPARSE_POINT, FILE_DISPOSITION_INFO,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_SHARE_READ,
    };

    #[allow(
        unsafe_code,
        reason = "Classify drive-letter paths including mapped network drives."
    )]
    fn local_drive(path: &Path) -> bool {
        let Some(Component::Prefix(prefix)) = path.components().next() else {
            return false;
        };
        let Prefix::Disk(letter) = prefix.kind() else {
            return false;
        };
        let root = [u16::from(letter), u16::from(b':'), u16::from(b'\\'), 0];
        // SAFETY: the drive root is a NUL-terminated UTF-16 buffer. Accept
        // DRIVE_REMOVABLE and DRIVE_FIXED only, excluding mapped network shares.
        matches!(unsafe { GetDriveTypeW(root.as_ptr()) }, 2 | 3)
    }

    fn local_path(path: &Path) -> Result<()> {
        // Avoid remote paths, alternate data streams, links and folder junctions.
        let invalid = || {
            DbError::Conflict(
                "Replace requires a local file without links. Choose Create new instead.".into(),
            )
        };
        if !path.is_absolute()
            || !local_drive(path)
            || path.components().skip(1).any(|c| match c {
                Component::RootDir => false,
                Component::Normal(s) => s.to_string_lossy().contains(':'),
                _ => true,
            })
        {
            return Err(invalid());
        }
        for ancestor in path.ancestors() {
            let meta = fs::symlink_metadata(ancestor)?;
            if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                return Err(invalid());
            }
        }
        Ok(())
    }

    // Deny competing writes and deletes until the library transaction is done.
    // DELETE is requested up front, so read-only or busy originals fail early.
    fn locked(path: &Path, create: bool) -> Result<File> {
        let mut opts = OpenOptions::new();
        opts.read(true)
            .write(create)
            .create_new(create)
            .access_mode(FILE_GENERIC_READ | DELETE | if create { FILE_GENERIC_WRITE } else { 0 })
            .share_mode(FILE_SHARE_READ)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
        // Deck unload is queued on the audio worker. Allow its decoder time
        // to close, without bypassing the exclusive lock on the source.
        let mut opened = opts.open(path);
        if !create {
            for _ in 0..40 {
                if !matches!(&opened, Err(e) if e.raw_os_error() == Some(32)) {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(25));
                opened = opts.open(path);
            }
        }
        let file = opened.map_err(|e| {
            if e.kind() == io::ErrorKind::AlreadyExists {
                DbError::Conflict(format!(
                    "{} already exists. Choose Create new or move that file first.",
                    path.display()
                ))
            } else {
                DbError::Conflict(format!(
                    "Cannot reserve {} for replacement. {e}",
                    path.display()
                ))
            }
        })?;
        if !create {
            single_file(&file)?;
            if file.metadata()?.permissions().readonly() {
                return Err(DbError::Conflict(format!(
                    "{} is read-only.",
                    path.display()
                )));
            }
        }
        Ok(file)
    }

    #[allow(
        unsafe_code,
        reason = "The link count is available through the Win32 handle."
    )]
    fn single_file(file: &File) -> Result<()> {
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: file owns a valid, live handle. The output buffer is a complete
        // BY_HANDLE_FILE_INFORMATION with the alignment required by Win32.
        if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &raw mut info) } == 0 {
            return Err(io::Error::last_os_error().into());
        }
        if info.nNumberOfLinks != 1 || info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(DbError::Conflict(
                "Linked recordings cannot be replaced.".into(),
            ));
        }
        Ok(())
    }

    #[allow(
        unsafe_code,
        reason = "Deletion must address the verified open file, never a path looked up again."
    )]
    fn remove(file: &File) -> Result<()> {
        single_file(file)?;
        let info = FILE_DISPOSITION_INFO { DeleteFile: true };
        // SAFETY: this file was opened with DELETE access. The structure and byte
        // count match FileDispositionInfo and remain valid for the entire call.
        if unsafe {
            SetFileInformationByHandle(
                file.as_raw_handle(),
                FileDispositionInfo,
                std::ptr::from_ref(&info).cast(),
                std::mem::size_of_val(&info) as u32,
            )
        } == 0
        {
            return Err(io::Error::last_os_error().into());
        }
        Ok(())
    }

    pub(crate) fn replace<T>(
        source: &Path,
        export: &Path,
        source_hash: &str,
        output_hash: &str,
        keep_export: bool,
        commit: impl FnOnce(&Path) -> Result<T>,
    ) -> Result<T> {
        local_path(source)?;
        local_path(export)?;
        let Some(format @ ("wav" | "mp3")) = export.extension().and_then(|s| s.to_str()) else {
            return Err(DbError::Conflict("Expected a WAV or MP3 export.".into()));
        };
        let mut name = source
            .file_stem()
            .ok_or_else(|| DbError::Conflict("Invalid source name.".into()))?
            .to_os_string();
        name.push(" (Extended).");
        name.push(format);
        let target = source.with_file_name(name);
        let mut original = locked(source, false)?;
        let mut rendered = locked(export, false)?;
        check(&mut original, source_hash)?;
        // A fresh file in the source directory works across volumes. Re-read
        // its flushed contents before allowing a single database change.
        let mut destination = locked(&target, true)?;
        let attempt = (|| {
            io::copy(&mut rendered, &mut destination)?;
            destination.sync_all()?;
            check(&mut destination, output_hash)?;
            single_file(&destination)?;
            commit(&target)
        })();
        let result = match attempt {
            Ok(result) => result,
            Err(reason) => {
                if let Err(e) = remove(&destination) {
                    return Err(DbError::Conflict(format!(
                        "{reason} The original is intact. Could not remove incomplete file {}: {e}",
                        target.display()
                    )));
                }
                return Err(reason);
            }
        };
        // From this point the database references the verified destination. Do
        // not roll it back or retry the import if Windows refuses cleanup.
        let original_cleanup = remove(&original);
        let export_cleanup = if keep_export {
            Ok(())
        } else {
            remove(&rendered)
        };
        if original_cleanup.is_err() || export_cleanup.is_err() {
            let mut message = format!(
                "Replaced with {}. Do not repeat the import.",
                target.display()
            );
            for (path, cleanup) in [(source, original_cleanup), (export, export_cleanup)] {
                if let Err(e) = cleanup {
                    message.push_str(&format!(" Could not remove {}: {e}", path.display()));
                }
            }
            return Err(DbError::Io(io::Error::other(message)));
        }
        Ok(result)
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::fs;

    fn hash(bytes: &[u8]) -> String {
        format!("{:x}", Sha256::digest(bytes))
    }

    #[test]
    fn successful_replace_keeps_only_the_committed_file() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("Track.mp3");
        let export = dir.path().join("render.wav");
        let target = dir.path().join("Track (Extended).wav");
        fs::write(&source, b"song")?;
        fs::write(&export, b"result")?;
        let id = replace(
            &source,
            &export,
            &hash(b"song"),
            &hash(b"result"),
            false,
            |path| {
                assert_eq!(path, target);
                assert_eq!(fs::read(path)?, b"result");
                assert_eq!(fs::read(&source)?, b"song");
                assert!(fs::write(path, b"race").is_err());
                Ok(42)
            },
        )?;
        assert_eq!(id, 42);
        assert_eq!(fs::read(target)?, b"result");
        assert!(!source.exists() && !export.exists());
        assert_eq!(fs::read_dir(dir.path())?.count(), 1);
        Ok(())
    }

    #[test]
    fn reuse_keeps_an_export_owned_by_another_entry() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("Track.wav");
        let export = dir.path().join("Previous.wav");
        fs::write(&source, b"song")?;
        fs::write(&export, b"result")?;
        let target = replace(
            &source,
            &export,
            &hash(b"song"),
            &hash(b"result"),
            true,
            |path| Ok(path.to_owned()),
        )?;
        assert!(!source.exists());
        assert_eq!(fs::read(export)?, b"result");
        assert_eq!(fs::read(target)?, b"result");
        Ok(())
    }

    #[test]
    fn declined_write_changes_neither_file() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("Track.wav");
        let export = dir.path().join("render.mp3");
        let target = dir.path().join("Track (Extended).mp3");
        fs::write(&source, b"song")?;
        fs::write(&export, b"result")?;
        let attempts = std::cell::Cell::new(0);
        let attempt = |before: &[u8], after: &[u8]| {
            replace(&source, &export, &hash(before), &hash(after), false, |_| {
                attempts.set(attempts.get() + 1);
                Err::<(), _>(DbError::Conflict("locked library".into()))
            })
        };
        assert!(attempt(b"song", b"result").is_err());
        assert!(attempt(b"changed", b"result").is_err());
        assert!(attempt(b"song", b"changed").is_err());
        assert!(!target.exists());
        fs::write(&target, b"unrelated")?;
        assert!(attempt(b"song", b"result").is_err());
        assert_eq!(fs::read(&target)?, b"unrelated");
        fs::remove_file(target)?;
        let alias = dir.path().join("alias.wav");
        fs::hard_link(&source, &alias)?;
        assert!(attempt(b"song", b"result").is_err());
        assert_eq!(attempts.get(), 1, "only the valid pair reached the writer");
        assert_eq!(fs::read(&alias)?, b"song");
        assert_eq!(fs::read(&source)?, b"song");
        assert_eq!(fs::read(&export)?, b"result");
        Ok(())
    }

    #[test]
    fn in_use_source_and_invalid_paths_fail_before_writing() -> Result<()> {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("Track.wav");
        let export = dir.path().join("render.mp3");
        fs::write(&source, b"song")?;
        fs::write(&export, b"result")?;
        verify(&source, &hash(b"song"))?;
        assert!(verify(&source, &hash(b"changed")).is_err());
        let _busy = std::fs::OpenOptions::new()
            .share_mode(1)
            .read(true)
            .open(&source)?;
        for path in [source.as_path(), Path::new("relative.wav")] {
            assert!(replace(
                path,
                &export,
                &hash(b"song"),
                &hash(b"result"),
                false,
                |_| Ok(())
            )
            .is_err());
        }
        assert_eq!(fs::read_dir(dir.path())?.count(), 2);
        Ok(())
    }
}
