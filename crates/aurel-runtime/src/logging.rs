//! File-backed tracing setup. Logs never go to stdout, so streaming output and
//! the full-screen TUI stay clean. `AUREL_LOG` accepts any tracing filter.

use aurel_config::AurelPaths;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::EnvFilter;

#[derive(Clone)]
struct SharedLogFile(Arc<Mutex<File>>);

impl Write for SharedLogFile {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self.0.lock() {
            Ok(mut file) => file.write(buf),
            Err(_) => Ok(buf.len()),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self.0.lock() {
            Ok(mut file) => file.flush(),
            Err(_) => Ok(()),
        }
    }
}

impl<'a> MakeWriter<'a> for SharedLogFile {
    type Writer = SharedLogFile;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

/// Initialize tracing to `<data_dir>/logs/aurel.log`. Returns the log path when
/// the subscriber was installed. The default filter is `info`; set `AUREL_LOG`
/// (for example `AUREL_LOG=debug`) to change it.
pub fn init_logging(paths: &AurelPaths) -> Option<PathBuf> {
    let log_path = paths.log_file();
    if let Some(parent) = log_path.parent() {
        fs::create_dir_all(parent).ok()?;
    }
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .ok()?;
    let filter = EnvFilter::try_from_env("AUREL_LOG").unwrap_or_else(|_| EnvFilter::new("info"));
    let writer = SharedLogFile(Arc::new(Mutex::new(file)));
    let installed = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(false)
        .with_writer(writer)
        .try_init()
        .is_ok();
    if installed {
        Some(log_path)
    } else {
        None
    }
}

/// Best-effort logging for early failures before the runtime starts.
pub fn log_early_failure(paths: &AurelPaths, message: &str) {
    let log_path = paths.log_file();
    if let Some(parent) = log_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(&log_path) {
        let _ = writeln!(file, "ERROR {message}");
    }
}
