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
    // No home folder: nothing to lock against, so start.
    let Some(dir) = dir() else { return File::open("/dev/null").ok() };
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

/// Ask the running copy a question and return its answer (`tabs <query>`).
pub fn ask(line: &str) -> Option<String> {
    let path = dir()?.join("instance.sock");
    let mut stream = UnixStream::connect(path).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(25))).ok()?;
    stream.write_all(format!("{}\n", line.replace('\n', " ")).as_bytes()).ok()?;
    stream.shutdown(std::net::Shutdown::Write).ok()?;
    let mut answer = String::new();
    stream.read_to_string(&mut answer).ok()?;
    Some(answer)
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
            let mut line = String::new();
            let _ = (&mut stream).take(4096).read_to_string(&mut line);
            let line = line.trim_end();
            if line == "show" {
                if tx.send(crate::Wake::Show).is_err() {
                    return;
                }
            } else if let Some(query) = line.strip_prefix("rows ").or((line == "rows").then_some("")) {
                let (reply, answer) = std::sync::mpsc::channel();
                if tx.send(crate::Wake::Rows(query.to_string(), reply)).is_err() {
                    return;
                }
                if let Ok(text) = answer.recv_timeout(Duration::from_secs(3)) {
                    let _ = stream.write_all(text.as_bytes());
                }
            } else if let Some(what) = line.strip_prefix("playback ") {
                use crate::browser::Playback;
                let what = match what.trim() {
                    "pause" => Playback::Pause,
                    "resume" | "play" => Playback::Resume,
                    _ => Playback::Toggle,
                };
                let answer = crate::browser::playback(what, None);
                // Up to a few seconds per profile: never in the way of "show".
                std::thread::spawn(move || {
                    let text = match answer.recv_timeout(Duration::from_secs(20)) {
                        Ok(Ok(said)) => said,
                        Ok(Err(e)) => format!("failed: {e}"),
                        Err(_) => "no answer".into(),
                    };
                    let _ = stream.write_all(format!("{text}\n").as_bytes());
                });
            } else if let Some(query) = line.strip_prefix("tabs ").or((line == "tabs").then_some("")) {
                let _ = stream.write_all(crate::browser::describe(query).as_bytes());
            }
        }
    });
}
