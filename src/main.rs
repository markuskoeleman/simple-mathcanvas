mod persistence;
mod tile_renderer;
mod presenter;
pub use presenter::Presenter;
mod interaction;
pub use interaction::InteractionMode;
mod damage;
pub use damage::PixelRect;

mod camera;
mod geometry;
mod command_bar;
mod document;

use document::Document;
use persistence::{load_document, resolve_command_line_document_path};

use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, IsTerminal, Write};
use std::path::PathBuf;
#[cfg(unix)]
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use winit::event_loop::EventLoop;

// A detached GUI process has no terminal to report errors to. Keep errors in
// the user's state directory, while allowing --foreground to mirror them to
// the terminal during development and troubleshooting.
const INTERNAL_DETACHED_ENV: &str = "MATHCANVAS_INTERNAL_DETACHED";
static SHOW_ERRORS_ON_STDERR: AtomicBool = AtomicBool::new(false);

#[cfg(unix)]
unsafe extern "C" {
    fn setsid() -> i32;
}

macro_rules! debug_log {
    ($($arg:tt)*) => {{
        #[cfg(debug_assertions)]
        eprintln!($($arg)*);
    }};
}

macro_rules! error_log {
    ($($arg:tt)*) => {{
        log_error(format_args!($($arg)*));
    }};
}

// The app module is declared after the logging macros so they remain in scope
// for the application implementation, just as they were in the original file.
mod app;
pub use app::MathCanvasApp;

fn application_log_path() -> Option<PathBuf> {
    let state_home = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| {
            std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local").join("state"))
        })?;

    Some(state_home.join("mathcanvas").join("mathcanvas.log"))
}

fn open_application_log() -> io::Result<std::fs::File> {
    let path = application_log_path().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "neither an absolute XDG_STATE_HOME nor HOME is available",
        )
    })?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    OpenOptions::new().create(true).append(true).open(path)
}

fn log_error(arguments: fmt::Arguments<'_>) {
    let message = format!("[math-canvas] ERROR: {arguments}");
    if SHOW_ERRORS_ON_STDERR.load(Ordering::Relaxed) {
        eprintln!("{message}");
    }

    match open_application_log() {
        Ok(mut file) => {
            let _ = writeln!(file, "{message}");
        }
        Err(error) => {
            // In a detached launch stderr is the already-open log file, so it
            // remains a useful fallback if the path is later unavailable.
            eprintln!("[math-canvas] could not write the application log: {error}");
        }
    }
}

fn standard_streams_are_terminal() -> bool {
    std::io::stdin().is_terminal()
        || std::io::stdout().is_terminal()
        || std::io::stderr().is_terminal()
}

#[cfg(unix)]
fn spawn_detached(arguments: &[OsString]) -> io::Result<()> {
    use std::os::unix::process::CommandExt;

    let executable = std::env::current_exe()?;
    // Refuse to detach without a place to record diagnostics. This avoids
    // starting a GUI process whose startup or save errors would be invisible.
    let child_stderr = Stdio::from(open_application_log()?);

    let mut command = Command::new(executable);
    command
        .args(arguments)
        .env(INTERNAL_DETACHED_ENV, "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(child_stderr);

    // `pre_exec` runs in the child after fork and before exec. The only
    // operation performed here is setsid(), which detaches the child from the
    // launching terminal session. Keep this closure free of Rust allocation,
    // locks, or environment access.
    unsafe {
        command.pre_exec(|| {
            // SAFETY: setsid() is a POSIX process/session operation and does
            // not access Rust-managed state in the post-fork child.
            if setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }

    // Dropping Child does not wait for or terminate the new process.
    drop(command.spawn()?);
    Ok(())
}

// The writing canvas uses a fixed 1:1 physical-pixel zoom. Overview is a
// separate temporary fit-to-document view and never changes this working scale.
const WRITING_ZOOM: f32 = 1.0;

// World-aligned CPU raster tiles for the fixed 1.0x writing scale. The
// read-only overview bypasses this cache and renders directly into the frame.
// Exact integer-aligned copying means tiles need no resampling gutters.
const TILE_SIZE_PX: u32 = 512;

fn main() {
    let mut arguments: Vec<OsString> = std::env::args_os().skip(1).collect();
    let force_foreground = arguments
        .first()
        .is_some_and(|argument| argument == OsStr::new("--foreground"));
    if force_foreground {
        arguments.remove(0);
    }

    if arguments.len() > 1 {
        SHOW_ERRORS_ON_STDERR.store(true, Ordering::Relaxed);
        error_log!(
            "usage: mathcanvas [--foreground] [document-path] (absolute or relative to the current directory)"
        );
        std::process::exit(2);
    }

    let already_detached =
        std::env::var_os(INTERNAL_DETACHED_ENV).is_some_and(|value| value == OsStr::new("1"));
    let terminal_attached = standard_streams_are_terminal();
    let show_errors_on_stderr = force_foreground || (terminal_attached && !already_detached);
    SHOW_ERRORS_ON_STDERR.store(show_errors_on_stderr, Ordering::Relaxed);

    // A terminal launch becomes a short-lived parent process. The independent
    // child inherits the working directory, environment, and document args,
    // but gets a new session and disconnected standard streams. Desktop
    // launches have no terminal and run directly; --foreground opts out.
    #[cfg(unix)]
    if terminal_attached && !force_foreground && !already_detached {
        if let Err(error) = spawn_detached(&arguments) {
            error_log!("could not launch detached MathCanvas process: {error}");
            std::process::exit(1);
        }
        return;
    }

    std::panic::set_hook(Box::new(|panic_info| {
        error_log!("panic: {panic_info}");
    }));

    let document_argument = arguments.into_iter().next();
    let (document_path, document, initial_view_center, loaded_existing_document) =
        match document_argument {
            Some(argument) => {
                let (path, exists) = match resolve_command_line_document_path(&argument) {
                    Ok(result) => result,
                    Err(error) => {
                        error_log!("{error}");
                        std::process::exit(1);
                    }
                };

                let (document, initial_view_center) = if exists {
                    match load_document(&path) {
                        Ok(loaded) => loaded,
                        Err(error) => {
                            // Never fall back to an empty document here: doing so
                            // could later autosave over a damaged or newer file.
                            error_log!("{error}");
                            std::process::exit(1);
                        }
                    }
                } else {
                    (Document::default(), None)
                };

                (Some(path), document, initial_view_center, exists)
            }
            None => (None, Document::default(), None, false),
        };

    let event_loop = EventLoop::new().unwrap();
    let proxy = event_loop.create_proxy();
    let app = match MathCanvasApp::new(document, document_path.clone(), initial_view_center, proxy)
    {
        Ok(app) => app,
        Err(error) => {
            error_log!("could not start autosave worker: {error}");
            std::process::exit(1);
        }
    };

    if let Some(_path) = document_path {
        if loaded_existing_document {
            debug_log!(
                "[math-canvas] loaded {}; autosaving enabled",
                _path.display()
            );
        } else {
            debug_log!(
                "[math-canvas] new document; autosaving to {} after the first edit",
                _path.display()
            );
        }
    } else {
        debug_log!("[math-canvas] temporary canvas; autosaving is disabled");
    }

    event_loop.run_app(app).unwrap();
}
