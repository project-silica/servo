//! Silica: the session shows the dialog (`silica.session.Picker`) and gives the
//! program the files the user chose, and nothing else. Each is given a path in
//! the program's own file tree.
//!
//! The session decides where the dialog starts and what it says, so the
//! directory, title and other hints are not used.

use std::path::PathBuf;

use silica_native::{grant_slot, inspect_slot, name_file, CapHandle, NativeChannel};
use silica_protocols::session::picker::Client;
use silica_sdk::{idl::Array, pkg::app::SLOT_PICKER};

use super::{
    AsyncFilePickerDialogImpl, AsyncFileSaveDialogImpl, AsyncFolderPickerDialogImpl,
    DialogFutureType, FilePickerDialogImpl, FileSaveDialogImpl, FolderPickerDialogImpl,
};
use crate::file_dialog::FileDialog;
use crate::{oneshot, FileHandle};

/// The session's picker, if the program's manifest asks for it.
fn picker() -> Option<Client<NativeChannel, CapHandle>> {
    let slot = grant_slot(SLOT_PICKER);
    if inspect_slot(slot).is_none() {
        log::error!("no file picker: the manifest does not ask for it");
        return None;
    }
    Some(Client::from(NativeChannel::new(slot)))
}

fn path(cap: CapHandle, name: &str, is_dir: bool) -> Option<PathBuf> {
    name_file(cap, name, is_dir)
        .inspect_err(|e| log::error!("picked file {name:?} could not be given a path: error {e}"))
        .ok()
        .map(PathBuf::from)
}

/// The filters as the picker takes them: extensions with their dot. One that
/// allows everything makes the whole list allow everything.
fn extensions(dialog: &FileDialog) -> Vec<String> {
    let all = dialog.filters.iter().flat_map(|f| &f.extensions);
    if all.clone().any(|e| e.is_empty() || e == "*") {
        return Vec::new();
    }
    all.map(|e| format!(".{}", e.trim_start_matches('.')))
        .collect()
}

/// Run a dialog on a thread of its own: the call to the session returns when
/// the user is done.
fn in_background<T: Send + 'static>(
    run: impl FnOnce() -> Option<T> + Send + 'static,
) -> DialogFutureType<Option<T>> {
    let (tx, rx) = oneshot::channel();
    let thread = std::thread::Builder::new()
        .name("rfd_picker".into())
        .spawn(move || {
            let _ = tx.send(run());
        });
    if let Err(e) = thread {
        log::error!("no thread for the file picker: {e}");
    }
    Box::pin(async move { rx.await.ok().flatten() })
}

impl FilePickerDialogImpl for FileDialog {
    fn pick_file(self) -> Option<PathBuf> {
        let extensions = extensions(&self);
        let extensions: Vec<&str> = extensions.iter().map(String::as_str).collect();
        let mut picker = picker()?;
        let picked = picker.open_file(Array::new(&extensions)).ok()?;
        path(picked.file, picked.name, false)
    }

    fn pick_files(self) -> Option<Vec<PathBuf>> {
        let extensions = extensions(&self);
        let extensions: Vec<&str> = extensions.iter().map(String::as_str).collect();
        let mut picker = picker()?;
        let chosen = picker.open_files_session(Array::new(&extensions)).ok()?;
        let (session, count) = (chosen.session, chosen.count);
        (0..count)
            .map(|_| {
                let picked = picker.next_picked_file(session).ok()?;
                path(picked.file, picked.name, false)
            })
            .collect()
    }
}

impl FolderPickerDialogImpl for FileDialog {
    fn pick_folder(self) -> Option<PathBuf> {
        let mut picker = picker()?;
        let picked = picker.open_directory().ok()?;
        path(picked.dir, picked.name, true)
    }

    /// The session's dialog chooses one folder.
    fn pick_folders(self) -> Option<Vec<PathBuf>> {
        Some(vec![self.pick_folder()?])
    }
}

impl FileSaveDialogImpl for FileDialog {
    fn save_file(self) -> Option<PathBuf> {
        let mut name = self.file_name.clone().unwrap_or_default();
        let extension = self.filters.first().and_then(|f| f.extensions.first());
        if let Some(e) = extension.filter(|e| !name.is_empty() && !e.is_empty() && *e != "*") {
            if !name.contains('.') {
                name = format!("{name}.{}", e.trim_start_matches('.'));
            }
        }
        let mut picker = picker()?;
        let picked = picker.save_file(&name, "").ok()?;
        path(picked.file, picked.name, false)
    }
}

impl AsyncFilePickerDialogImpl for FileDialog {
    fn pick_file_async(self) -> DialogFutureType<Option<FileHandle>> {
        in_background(|| self.pick_file().map(FileHandle::wrap))
    }

    fn pick_files_async(self) -> DialogFutureType<Option<Vec<FileHandle>>> {
        in_background(|| {
            let paths = FilePickerDialogImpl::pick_files(self)?;
            Some(paths.into_iter().map(FileHandle::wrap).collect())
        })
    }
}

impl AsyncFolderPickerDialogImpl for FileDialog {
    fn pick_folder_async(self) -> DialogFutureType<Option<FileHandle>> {
        in_background(|| self.pick_folder().map(FileHandle::wrap))
    }

    fn pick_folders_async(self) -> DialogFutureType<Option<Vec<FileHandle>>> {
        in_background(|| {
            let paths = FolderPickerDialogImpl::pick_folders(self)?;
            Some(paths.into_iter().map(FileHandle::wrap).collect())
        })
    }
}

impl AsyncFileSaveDialogImpl for FileDialog {
    fn save_file_async(self) -> DialogFutureType<Option<FileHandle>> {
        in_background(|| self.save_file().map(FileHandle::wrap))
    }
}
