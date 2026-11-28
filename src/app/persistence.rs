use std::ffi::{OsStr, OsString};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Component, Path as FsPath, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use winit::event_loop::EventLoopProxy;

use crate::app::document::Document;

// Autosave is armed by the first persistent document edit, not polled every
// minute. Further edits do not move the deadline, so continuous writing cannot
// postpone an autosave indefinitely.
pub const AUTOSAVE_INTERVAL: Duration = Duration::from_secs(60);
// Relative Save As names are stored beneath ~/uni/mathcanvas. Command-line
// arguments use their actual filesystem paths and do not use this root.
const DOCUMENT_STORAGE_DIR: &str = "uni/mathcanvas";
const DOCUMENT_EXTENSION: &str = "mathcanvas";
static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

// --- Background autosave worker ---
pub enum AutosaveCommand {
    Write {
        request_id: u64,
        path: PathBuf,
        bytes: Vec<u8>,
        replace_existing: bool,
    },
    Shutdown,
}

pub struct AutosaveCompletion {
    pub request_id: u64,
    pub result: Result<(), String>,
}

pub struct AutosaveWorker {
    pub command_sender: Sender<AutosaveCommand>,
    pub completion_receiver: Receiver<AutosaveCompletion>,
    join_handle: Option<JoinHandle<()>>,
}

impl AutosaveWorker {
    pub fn spawn(proxy: EventLoopProxy) -> std::io::Result<Self> {
        let (command_sender, command_receiver) = mpsc::channel();
        let (completion_sender, completion_receiver) = mpsc::channel();

        let join_handle = thread::Builder::new()
            .name("mathcanvas-autosave".to_owned())
            .spawn(move || {
                while let Ok(command) = command_receiver.recv() {
                    match command {
                        AutosaveCommand::Write {
                            request_id,
                            path,
                            bytes,
                            replace_existing,
                        } => {
                            let result = write_file_atomically(&path, &bytes, replace_existing)
                                .map_err(|error| error.to_string());
                            let _ =
                                completion_sender.send(AutosaveCompletion { request_id, result });
                            // Winit 0.31 coalesces proxy wake-ups. The app drains
                            // all queued completion messages in proxy_wake_up().
                            proxy.wake_up();
                        }
                        AutosaveCommand::Shutdown => break,
                    }
                }
            })?;

        Ok(Self {
            command_sender,
            completion_receiver,
            join_handle: Some(join_handle),
        })
    }

    pub fn shutdown_and_join(&mut self) -> Result<(), String> {
        let send_result = self
            .command_sender
            .send(AutosaveCommand::Shutdown)
            .map_err(|_| "autosave worker stopped before shutdown".to_owned());
        let join_result = if let Some(join_handle) = self.join_handle.take() {
            join_handle
                .join()
                .map_err(|_| "autosave worker thread panicked".to_owned())
        } else {
            Ok(())
        };

        send_result.and(join_result)
    }
}

impl Drop for AutosaveWorker {
    fn drop(&mut self) {
        // Also join on unexpected event-loop exit so the worker never outlives
        // the application object. Normal window close has already joined it.
        if let Some(join_handle) = self.join_handle.take() {
            let _ = self.command_sender.send(AutosaveCommand::Shutdown);
            let _ = join_handle.join();
        }
    }
}

fn write_file_atomically(
    destination: &FsPath,
    bytes: &[u8],
    replace_existing: bool,
) -> std::io::Result<()> {
    let parent = destination
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| FsPath::new("."));
    let file_name = destination.file_name().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "document path has no filename",
        )
    })?;

    // Create a unique temporary file beside the destination. Keeping it in the
    // same directory ensures the final rename stays on the same filesystem.
    let (temporary_path, mut temporary_file) = loop {
        let counter = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let mut temporary_name = OsString::from(file_name);
        temporary_name.push(format!(".{}.{}.tmp", std::process::id(), counter));
        let candidate = parent.join(temporary_name);

        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => break (candidate, file),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    };

    let write_result = temporary_file
        .write_all(bytes)
        .and_then(|()| temporary_file.sync_all());
    drop(temporary_file);

    if let Err(error) = write_result {
        let _ = fs::remove_file(&temporary_path);
        return Err(error);
    }

    if replace_existing {
        if let Err(error) = fs::rename(&temporary_path, destination) {
            let _ = fs::remove_file(&temporary_path);
            return Err(error);
        }
    } else {
        // Save As must never replace a file which appeared after path
        // validation. A same-directory hard link installs the fully-written
        // temporary inode atomically and fails when the destination exists.
        if let Err(error) = fs::hard_link(&temporary_path, destination) {
            let _ = fs::remove_file(&temporary_path);
            return Err(error);
        }
        // The destination now owns the complete file. Failure to remove this
        // extra temporary name is harmless to the document itself.
        let _ = fs::remove_file(&temporary_path);
    }

    Ok(())
}

#[derive(Default)]
pub struct AutosaveState {
    pub path: Option<PathBuf>,
    pub dirty: bool,
    pub deadline: Option<Instant>,
    pub save_in_progress: bool,
    pub in_flight_id: Option<u64>,
    pub initial_save_request: Option<u64>,
    pub next_request_id: u64,
}

impl AutosaveState {
    pub fn mark_dirty(&mut self) {
        if self.dirty {
            return;
        }
        self.dirty = true;
        if self.path.is_some() {
            self.deadline = Some(Instant::now() + AUTOSAVE_INTERVAL);
        }
    }
}

pub fn resolve_save_as_document_path(argument: &OsStr) -> Result<(PathBuf, bool), String> {
    let relative_path = FsPath::new(argument);
    if relative_path.as_os_str().is_empty() || relative_path.is_absolute() {
        return Err("document path must be a non-empty relative path".to_owned());
    }
    if relative_path
        .components()
        .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err("document path cannot contain '.', '..', or root components".to_owned());
    }

    let mut relative_path = relative_path.to_path_buf();
    match relative_path.extension() {
        None => {
            relative_path.set_extension(DOCUMENT_EXTENSION);
        }
        Some(extension) if extension == OsStr::new(DOCUMENT_EXTENSION) => {}
        Some(_) => {
            return Err(format!(
                "document extension must be .{DOCUMENT_EXTENSION} (or omitted)"
            ));
        }
    }

    let file_name = relative_path
        .file_name()
        .ok_or_else(|| "document path must include a filename".to_owned())?;
    let home = std::env::var_os("HOME").ok_or_else(|| {
        "HOME is not set; cannot determine the document storage directory".to_owned()
    })?;
    let storage_root = PathBuf::from(home).join(DOCUMENT_STORAGE_DIR);
    fs::create_dir_all(&storage_root)
        .map_err(|error| format!("could not create {}: {error}", storage_root.display()))?;
    let canonical_root = fs::canonicalize(&storage_root)
        .map_err(|error| format!("could not resolve {}: {error}", storage_root.display()))?;

    let relative_parent = relative_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| FsPath::new(""));
    let requested_parent = canonical_root.join(relative_parent);
    fs::create_dir_all(&requested_parent)
        .map_err(|error| format!("could not create document directory: {error}"))?;
    let canonical_parent = fs::canonicalize(&requested_parent)
        .map_err(|error| format!("could not resolve document directory: {error}"))?;

    // Reject directory symlinks which would otherwise let a relative name
    // escape the dedicated storage root.
    if !canonical_parent.starts_with(&canonical_root) {
        return Err(format!(
            "document path resolves outside ~/{}",
            DOCUMENT_STORAGE_DIR
        ));
    }

    let destination = canonical_parent.join(file_name);
    match fs::symlink_metadata(&destination) {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(format!(
            "{} is a symbolic link; document symlinks are not supported",
            destination.display()
        )),
        Ok(metadata) if !metadata.is_file() => Err(format!(
            "{} exists but is not a regular file",
            destination.display()
        )),
        Ok(_) => Ok((destination, true)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok((destination, false)),
        Err(error) => Err(format!("could not inspect document path: {error}")),
    }
}

// Resolve a command-line argument as a real filesystem path. Unlike :saveas,
// command-line paths are not rooted under DOCUMENT_STORAGE_DIR: absolute paths
// remain absolute, relative paths are relative to the process working directory,
// and a leading ~/ is expanded using the current user's home directory.
pub fn resolve_command_line_document_path(argument: &OsStr) -> Result<(PathBuf, bool), String> {
    let requested = FsPath::new(argument);
    if requested.as_os_str().is_empty() {
        return Err("document path must not be empty".to_owned());
    }

    let starts_with_home_marker = requested
        .components()
        .next()
        .is_some_and(|component| component == Component::Normal(OsStr::new("~")));
    let expanded = if starts_with_home_marker {
        let remainder = requested
            .strip_prefix("~")
            .map_err(|error| format!("could not expand home-relative path: {error}"))?;
        if remainder.as_os_str().is_empty() {
            return Err(
                "a home directory is not a document path; include a filename after ~/".to_owned(),
            );
        }
        let home = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .ok_or_else(|| "HOME is not set; cannot expand ~/ in document path".to_owned())?;
        PathBuf::from(home).join(remainder)
    } else if requested.is_absolute() {
        requested.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|error| format!("could not determine current directory: {error}"))?
            .join(requested)
    };

    let mut expanded = expanded;
    match expanded.extension() {
        None => {
            expanded.set_extension(DOCUMENT_EXTENSION);
        }
        Some(extension) if extension == OsStr::new(DOCUMENT_EXTENSION) => {}
        Some(_) => {
            return Err(format!(
                "document extension must be .{DOCUMENT_EXTENSION} (or omitted)"
            ));
        }
    }

    let file_name = expanded
        .file_name()
        .ok_or_else(|| "document path must include a filename".to_owned())?;
    let parent = expanded
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| FsPath::new("."));

    // Create missing parent directories, matching :saveas behaviour, but do
    // not constrain the resulting path to the application's default save root.
    fs::create_dir_all(parent).map_err(|error| {
        format!(
            "could not create document directory {}: {error}",
            parent.display()
        )
    })?;
    let canonical_parent = fs::canonicalize(parent).map_err(|error| {
        format!(
            "could not resolve document directory {}: {error}",
            parent.display()
        )
    })?;
    let destination = canonical_parent.join(file_name);

    match fs::symlink_metadata(&destination) {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(format!(
            "{} is a symbolic link; document symlinks are not supported",
            destination.display()
        )),
        Ok(metadata) if !metadata.is_file() => Err(format!(
            "{} exists but is not a regular file",
            destination.display()
        )),
        Ok(_) => Ok((destination, true)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok((destination, false)),
        Err(error) => Err(format!("could not inspect document path: {error}")),
    }
}

pub fn load_document(path: &FsPath) -> Result<(Document, Option<[f32; 2]>), String> {
    let bytes =
        fs::read(path).map_err(|error| format!("could not read {}: {error}", path.display()))?;
    Document::deserialize_from_bytes(&bytes)
        .map_err(|error| format!("could not load {}: {error}", path.display()))
}
