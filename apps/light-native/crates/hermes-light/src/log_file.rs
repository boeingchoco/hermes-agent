//! A small log in the data folder. It never holds messages, addresses with secrets, or tokens.

use log::{LevelFilter, Log, Metadata, Record};
use parking_lot::Mutex;
use std::fs::{self, File, OpenOptions};
use std::io::Write as _;
use std::path::Path;

const LIMIT: u64 = 2 * 1024 * 1024;

struct FileLog(Mutex<File>);

impl Log for FileLog {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        let ours = metadata.target().starts_with("hermes");
        metadata.level() <= if ours { LevelFilter::Info } else { LevelFilter::Warn }
    }

    fn log(&self, record: &Record<'_>) {
        if self.enabled(record.metadata()) {
            let at = chrono::Local::now().format("%Y-%m-%d %H:%M:%S%.3f");
            let line = format!("{at} {} {}: {}\n", record.level(), record.target(), record.args());
            let _ = self.0.lock().write_all(line.as_bytes());
            if cfg!(debug_assertions) {
                eprint!("{line}");
            }
        }
    }

    fn flush(&self) {}
}

/// Starts logging to `logs/app.log`. The previous file is kept once it is large.
pub fn start(dir: &Path) {
    let folder = dir.join("logs");
    let path = folder.join("app.log");
    let _ = fs::create_dir_all(&folder);
    if fs::metadata(&path).is_ok_and(|meta| meta.len() > LIMIT) {
        let _ = fs::rename(&path, folder.join("app.old.log"));
    }
    if let Ok(file) = OpenOptions::new().create(true).append(true).open(&path)
        && log::set_boxed_logger(Box::new(FileLog(Mutex::new(file)))).is_ok()
    {
        log::set_max_level(LevelFilter::Info);
        std::panic::set_hook(Box::new(|info| {
            log::error!("panic: {info}\n{}", std::backtrace::Backtrace::force_capture())
        }));
        log::info!("Hermes Light Native {} starts", env!("CARGO_PKG_VERSION"));
    }
}
