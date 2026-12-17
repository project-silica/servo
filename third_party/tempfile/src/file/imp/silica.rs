use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::silica::fs::MetadataExt;
use std::path::Path;

use crate::util;

pub fn create_named(
    path: &Path,
    open_options: &mut OpenOptions,
    permissions: Option<&fs::Permissions>,
) -> io::Result<File> {
    // Who may use a file is who was given its directory: nothing is kept
    // with the file that says so.
    if permissions.is_some_and(|p| p.readonly()) {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "a file cannot be made read-only",
        ));
    }
    open_options.read(true).write(true).create_new(true).open(path)
}

/// A removed file is there for whoever has it open, and its space is freed
/// with the last of them.
fn create_unlinked(path: &Path) -> io::Result<File> {
    let f = create_named(path, &mut OpenOptions::new(), None)?;
    fs::remove_file(path)?;
    Ok(f)
}

pub fn create(dir: &Path) -> io::Result<File> {
    util::create_helper(
        dir,
        OsStr::new(".tmp"),
        OsStr::new(""),
        crate::NUM_RAND_CHARS,
        |path| create_unlinked(&path),
    )
}

pub fn reopen(file: &File, path: &Path) -> io::Result<File> {
    let new_file = OpenOptions::new().read(true).write(true).open(path)?;
    let (old, new) = (file.metadata()?, new_file.metadata()?);
    if (old.volume(), old.ino()) != (new.volume(), new.ino()) {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "original tempfile has been replaced",
        ));
    }
    Ok(new_file)
}

pub fn persist(old_path: &Path, new_path: &Path, overwrite: bool) -> io::Result<()> {
    if overwrite {
        fs::rename(old_path, new_path)
    } else {
        fs::rename_noreplace(old_path, new_path)
    }
}

pub fn keep(_: &Path) -> io::Result<()> {
    Ok(())
}
