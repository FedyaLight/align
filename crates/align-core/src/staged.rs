//! Atomic file replacement.
//!
//! Generated files (cache entries, rendered audio, timelines, remuxed media,
//! settings) are written to a temporary sibling and moved over their
//! destination only once complete. A failed or cancelled write leaves any
//! previous destination untouched. See [`StagedFile::commit_new`] for the
//! visibility exception on volumes without exclusive rename or hard links.
//!
//! That is the guarantee every writer gets. Files a user keeps and cannot
//! regenerate, such as fixed timelines and saved media copies, also call
//! [`StagedFile::sync`] so their contents reach storage before they replace
//! the destination. Project documents add their own ownership and locking
//! rules in the desktop application.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

/// A temporary sibling of `destination` for publishing a completed file.
///
/// The staged file exists (empty) on creation and is removed when dropped
/// without committing. No handle is held open, so writers, external
/// processes, and in-place rewrites can all use [`path`] on every platform.
///
/// [`commit`]: StagedFile::commit
/// [`path`]: StagedFile::path
pub struct StagedFile {
    temporary: tempfile::TempPath,
    destination: PathBuf,
}

impl StagedFile {
    /// Creates the staged file in the destination's folder. Its name keeps the
    /// destination's extension, which tools such as FFmpeg use to pick the
    /// output format.
    pub fn new(destination: &Path) -> io::Result<Self> {
        let parent = destination
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let stem = destination
            .file_stem()
            .map_or_else(|| "file".into(), |stem| stem.to_string_lossy());
        let suffix = destination.extension().map_or_else(
            || ".partial".into(),
            |ext| format!(".partial.{}", ext.to_string_lossy()),
        );
        let temporary = tempfile::Builder::new()
            .prefix(&format!(".{stem}-"))
            .suffix(&suffix)
            .tempfile_in(parent)?
            .into_temp_path();
        Ok(Self {
            temporary,
            destination: destination.to_path_buf(),
        })
    }

    /// Where to write the new contents.
    pub fn path(&self) -> &Path {
        &self.temporary
    }

    /// The file this one replaces on commit.
    pub fn destination(&self) -> &Path {
        &self.destination
    }

    /// Flushes the written contents to storage, so a crash after the commit
    /// cannot leave the destination empty or partial.
    pub fn sync(&self) -> io::Result<()> {
        std::fs::OpenOptions::new()
            .write(true)
            .open(self.path())?
            .sync_all()
    }

    /// Atomically replaces the destination. On Windows an existing file is
    /// replaced in the same operation, so the destination never disappears.
    pub fn commit(self) -> io::Result<()> {
        self.temporary
            .persist(&self.destination)
            .map_err(|error| error.error)
    }

    /// Publishes the completed file only if the destination is still free.
    /// Small files on Unix volumes without exclusive rename or hard links use
    /// an exclusive copy (visible while copying); large files verify the
    /// destination is absent and publish via atomic rename to avoid doubling
    /// disk space and I/O.
    pub fn commit_new(self) -> io::Result<()> {
        self.commit_new_cancellable(&AtomicBool::new(false))
    }

    /// As [`Self::commit_new`], checking cancellation between copy blocks.
    pub fn commit_new_cancellable(self, cancel: &AtomicBool) -> io::Result<()> {
        if cancel.load(Ordering::Relaxed) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        match self.temporary.persist_noclobber(&self.destination) {
            Ok(()) => Ok(()),
            #[cfg(unix)]
            Err(error) if is_noclobber_unsupported(&error.error) => {
                commit_new_fallback(error.path, &self.destination, cancel, EXCLUSIVE_COPY_LIMIT)
            }
            Err(error) => Err(error.error),
        }
    }
}

/// Files up to this size use an exclusive copy when the volume lacks both
/// exclusive rename and hard links; larger files check destination absence
/// and publish with an atomic rename instead of duplicating gigabytes.
#[cfg(unix)]
const EXCLUSIVE_COPY_LIMIT: u64 = 16 * 1024 * 1024;

#[cfg(unix)]
fn is_noclobber_unsupported(error: &io::Error) -> bool {
    if matches!(
        error.kind(),
        io::ErrorKind::Unsupported | io::ErrorKind::InvalidInput
    ) {
        return true;
    }
    // On Linux, tempfile falls back from renameat2(RENAME_NOREPLACE) to
    // hard_link, which returns EPERM (1) on FAT/exFAT/CIFS volumes.
    #[cfg(target_os = "linux")]
    if error.kind() == io::ErrorKind::PermissionDenied && error.raw_os_error() == Some(1) {
        return true;
    }
    false
}

#[cfg(unix)]
fn commit_new_fallback(
    temporary: tempfile::TempPath,
    destination: &Path,
    cancel: &AtomicBool,
    copy_limit: u64,
) -> io::Result<()> {
    // On macOS tempfile propagates ENOTSUP from RENAME_EXCL without trying
    // hard_link. Try hard_link first: SMB/NAS shares that support links
    // publish atomically in O(1) without copying. Keep TempPath alive so it
    // unlinks the staged name on drop.
    #[cfg(target_os = "macos")]
    match std::fs::hard_link(&temporary, destination) {
        Ok(()) => return Ok(()),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::Unsupported
                    | io::ErrorKind::PermissionDenied
                    | io::ErrorKind::InvalidInput
            ) => {}
        Err(error) => return Err(error),
    }

    let size = std::fs::metadata(&temporary)?.len();
    if size <= copy_limit {
        return copy_new(&temporary, destination, || cancel.load(Ordering::Relaxed));
    }

    if cancel.load(Ordering::Relaxed) {
        return Err(io::ErrorKind::Interrupted.into());
    }
    match destination.symlink_metadata() {
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "destination already exists",
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            temporary.persist(destination).map_err(|error| error.error)
        }
        Err(error) => Err(error),
    }
}

#[cfg(unix)]
fn copy_new(source: &Path, destination: &Path, cancelled: impl Fn() -> bool) -> io::Result<()> {
    use std::fs::File;
    use std::io::{Read, Write};
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

    let mut input = File::open(source)?;
    let metadata = input.metadata()?;
    let mut output = File::options()
        .write(true)
        .create_new(true)
        .mode(metadata.mode() & 0o777)
        .open(destination)?;
    let result = (|| {
        let mut remaining = metadata.len();
        let mut buffer = vec![0; remaining.min(1024 * 1024) as usize];
        while remaining > 0 {
            if cancelled() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            let count = remaining.min(buffer.len() as u64) as usize;
            input.read_exact(&mut buffer[..count])?;
            output.write_all(&buffer[..count])?;
            remaining -= count as u64;
        }
        output.sync_all()
    })();
    // The volume may have disconnected, or the user may have moved our
    // partial file and put another one at the same path.
    if result.is_err()
        && let Ok(ours) = output.metadata()
        && let Ok(current) = destination.symlink_metadata()
        && (ours.dev(), ours.ino()) == (current.dev(), current.ino())
    {
        let _ = std::fs::remove_file(destination);
    }
    result
}

/// Writes `bytes` to `destination` atomically.
pub fn write(destination: &Path, bytes: &[u8]) -> io::Result<()> {
    let staged = StagedFile::new(destination)?;
    std::fs::write(staged.path(), bytes)?;
    staged.commit()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entries(dir: &Path) -> Vec<String> {
        let mut names: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            // macOS stores metadata in paired AppleDouble files on exFAT.
            .filter(|name| {
                !cfg!(target_os = "macos")
                    || !name
                        .strip_prefix("._")
                        .is_some_and(|file| dir.join(file).exists())
            })
            .collect();
        names.sort();
        names
    }

    #[test]
    fn commit_replaces_and_drop_discards() {
        let dir = tempfile::tempdir().unwrap();
        let destination = dir.path().join("take.wav");
        std::fs::write(&destination, b"previous").unwrap();

        let staged = StagedFile::new(&destination).unwrap();
        assert!(staged.path().is_file());
        assert_eq!(staged.path().parent(), Some(dir.path()));
        assert!(staged.path().to_string_lossy().ends_with(".partial.wav"));
        std::fs::write(staged.path(), b"abandoned").unwrap();
        drop(staged);
        assert_eq!(std::fs::read(&destination).unwrap(), b"previous");
        assert_eq!(entries(dir.path()), ["take.wav"]);

        write(&destination, b"replacement").unwrap();
        assert_eq!(std::fs::read(&destination).unwrap(), b"replacement");
        assert_eq!(entries(dir.path()), ["take.wav"]);
    }

    #[test]
    fn commit_new_publishes_only_the_finished_file() {
        let dir = tempfile::tempdir().unwrap();
        let destination = dir.path().join("timeline.otio");
        let staged = StagedFile::new(&destination).unwrap();
        std::fs::write(staged.path(), b"complete timeline").unwrap();
        staged.commit_new().unwrap();
        assert_eq!(std::fs::read(destination).unwrap(), b"complete timeline");
        assert_eq!(entries(dir.path()), ["timeline.otio"]);
    }

    #[test]
    fn commit_new_preserves_a_destination_created_during_render() {
        let dir = tempfile::tempdir().unwrap();
        let destination = dir.path().join("timeline.xml");
        let staged = StagedFile::new(&destination).unwrap();
        std::fs::write(staged.path(), b"finished render").unwrap();
        std::fs::write(&destination, b"already published").unwrap();

        assert_eq!(
            staged.commit_new().unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(std::fs::read(destination).unwrap(), b"already published");
        assert_eq!(entries(dir.path()), ["timeline.xml"]);
    }

    #[test]
    #[cfg(unix)]
    fn exclusive_copy_removes_cancelled_output_and_preserves_a_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("render");
        let dst = dir.path().join("take.wav");
        std::fs::write(&src, vec![7; 2 * 1024 * 1024]).unwrap();
        for replace in [false, true] {
            let result = copy_new(&src, &dst, || {
                if dst.metadata().unwrap().len() == 0 {
                    return false;
                }
                if replace {
                    std::fs::rename(&dst, dir.path().join("moved")).unwrap();
                    std::fs::write(&dst, b"another writer").unwrap();
                }
                true
            });
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Interrupted);
            assert_eq!(dst.exists(), replace);
        }
        assert_eq!(std::fs::read(dst).unwrap(), b"another writer");
    }

    #[test]
    #[cfg(unix)]
    fn exclusive_copy_has_one_winner_and_never_follows_a_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let dst = dir.path().join("timeline.otio");
        let copy = |byte: u8| {
            let src = dir.path().join(byte.to_string());
            std::fs::write(&src, vec![byte; 131_072]).unwrap();
            copy_new(&src, &dst, || false)
        };
        std::thread::scope(|scope| {
            let first = scope.spawn(|| copy(1));
            let second = copy(2);
            let (winner, error) = match (first.join().unwrap(), second) {
                (Ok(()), Err(e)) => (1, e),
                (Err(e), Ok(())) => (2, e),
                other => panic!("expected exactly one successful copy: {other:?}"),
            };
            assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
            assert_eq!(std::fs::read(&dst).unwrap(), vec![winner; 131_072]);
        });
        std::fs::remove_file(&dst).unwrap();
        let target = dir.path().join("missing");
        std::os::unix::fs::symlink(&target, &dst).unwrap();
        assert_eq!(copy(3).unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        assert!(!target.exists());
    }

    #[test]
    #[cfg(unix)]
    fn large_fallback_renames_atomically_and_never_clobbers() {
        use std::os::unix::fs::MetadataExt;

        let dir = tempfile::tempdir().unwrap();
        let dst = dir.path().join("camera.mov");
        let staged = StagedFile::new(&dst).unwrap();
        std::fs::write(staged.path(), b"large payload").unwrap();
        let staged_ino = staged.path().metadata().unwrap().ino();
        let cancel = AtomicBool::new(false);

        commit_new_fallback(staged.temporary, &dst, &cancel, 4).unwrap();
        assert_eq!(std::fs::read(&dst).unwrap(), b"large payload");
        assert_eq!(dst.metadata().unwrap().ino(), staged_ino);

        // Existing regular file is preserved.
        let staged = StagedFile::new(&dst).unwrap();
        std::fs::write(staged.path(), b"replacement payload").unwrap();
        let error = commit_new_fallback(staged.temporary, &dst, &cancel, 4).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&dst).unwrap(), b"large payload");

        // Dangling symlink is never followed or replaced.
        std::fs::remove_file(&dst).unwrap();
        let target = dir.path().join("missing");
        std::os::unix::fs::symlink(&target, &dst).unwrap();
        let staged = StagedFile::new(&dst).unwrap();
        std::fs::write(staged.path(), b"replacement payload").unwrap();
        let error = commit_new_fallback(staged.temporary, &dst, &cancel, 4).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert!(!target.exists());
    }

    #[test]
    fn relative_destination_without_folder_is_staged_in_the_working_folder() {
        let staged = StagedFile::new(Path::new("align-staged-test")).unwrap();
        assert_eq!(
            staged.path().parent(),
            Some(std::env::current_dir().unwrap().as_path())
        );
        assert!(staged.path().to_string_lossy().ends_with(".partial"));
    }
}
