//! One copy at a time. The first copy holds an exclusive lock on
//! `instance.lock` for as long as it runs and listens on `instance.sock`.
//! A second copy finds the lock taken, asks the first to show its panel, and
//! exits. The lock is released by the kernel when the process ends, so a
//! crash never leaves a stale lock behind.

use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::mpsc::Sender;
use std::time::Duration;

fn dir() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    Some(PathBuf::from(home).join("Library/Application Support/rusty-spotlight"))
}

/// The lock, held until the returned file is dropped (the end of the process).
/// `None`: another copy is running.
pub fn acquire() -> Option<File> {
    let Some(dir) = dir() else { return Some(File::open("/dev/null").ok()?) };
    let _ = std::fs::create_dir_all(&dir);
    let file = OpenOptions::new().create(true).truncate(false).write(true).open(dir.join("instance.lock")).ok()?;
    match file.try_lock() {
        Ok(()) => Some(file),
        Err(std::fs::TryLockError::WouldBlock) => None,
        // A file system without locks: run rather than refuse to start.
        Err(std::fs::TryLockError::Error(e)) => {
            eprintln!("[rs] instance lock unavailable ({e}); starting anyway");
            Some(file)
        }
    }
}

/// Ask the running copy to show its panel. Best effort.
pub fn forward_show() {
    let Some(path) = dir().map(|d| d.join("instance.sock")) else { return };
    if let Ok(mut stream) = UnixStream::connect(path) {
        let _ = stream.set_write_timeout(Some(Duration::from_secs(1)));
        let _ = stream.write_all(b"show\n");
    }
}

/// Listen for other copies. Each request is sent on `tx` for the main thread.
/// Only the lock owner calls this, so removing a stale socket is safe.
pub fn listen(tx: Sender<crate::Wake>) {
    let Some(path) = dir().map(|d| d.join("instance.sock")) else { return };
    let _ = std::fs::remove_file(&path);
    let listener = match UnixListener::bind(&path) {
        Ok(listener) => listener,
        Err(e) => {
            eprintln!("[rs] instance socket: {e}");
            return;
        }
    };
    let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut stream = stream;
            let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
            let mut buf = [0u8; 16];
            let n = stream.read(&mut buf).unwrap_or(0);
            if buf[..n].starts_with(b"show") && tx.send(crate::Wake::Show).is_err() {
                return;
            }
        }
    });
}
