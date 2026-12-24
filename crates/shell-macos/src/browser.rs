//! Chrome tabs and bookmark-bar links, kept in memory for the panel.
//!
//! - Each Chrome profile's extension connects to a WebSocket served here on
//!   127.0.0.1, so no other process is involved. It sends that profile's
//!   open tabs whenever they change.
//! - Bookmark-bar links and profile names come from Chrome's own files
//!   (`Local State`, `<profile>/Bookmarks`, `<profile>/AccountBookmarks`),
//!   so every profile is searchable, even with Chrome closed. Reading them
//!   needs Full Disk Access.
//! - Each side proves itself before anything flows: the extension keeps a
//!   random token in its storage, and both answer a challenge with it (HMAC),
//!   Rusty by reading it from Chrome's files. Where the token was found names
//!   the profile; a token found in two profiles (a copied profile) is settled
//!   by the account email, or contributes no tabs: never a guess.
//! - Searches read an immutable [`Snapshot`], rebuilt off the main thread
//!   whenever something changes, so typing never waits on Chrome.
//!
//! Privacy: titles and URLs never reach the log or the status file. The
//! status file holds counts, profile folders and names, and timestamps.

use std::collections::{BTreeMap, HashMap};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use launcher_core::browser::{Entry, EntryKind, Profile};
use serde::{Deserialize, Serialize};
use tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tungstenite::protocol::{Role, WebSocketConfig};
use tungstenite::{Message, WebSocket};

/// Where Chrome is installed; its icon marks tab rows.
pub const CHROME_APP: &str = "/Applications/Google Chrome.app";
/// The extension's ID, fixed by the `key` in its manifest.
pub const SPIKE_EXTENSION_ID: &str = "fdaphhjceobnkommiplkcehgfpdkamic";
pub const DEFAULT_PORT: u16 = 47321;
const PROTOCOL: u32 = 2;
/// The extension version this build expects. An older one is asked to reload
/// itself, which picks up its files from disk.
const EXTENSION_VERSION: &str = "0.0.6";
/// How long a command waits for Chrome before it is reported as failed.
pub const COMMAND_DEADLINE: Duration = Duration::from_secs(3);
const PING_EVERY: Duration = Duration::from_secs(20);
/// A connection that sent nothing for this long, pongs included, is closed.
const SILENT_AFTER: Duration = Duration::from_secs(70);
const TICK: Duration = Duration::from_secs(5);
/// The status file is written at most this often; the tick writes the rest.
const STATUS_EVERY: Duration = Duration::from_secs(2);
const MAX_MESSAGE: usize = 16 << 20;

fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default()
}

pub fn chrome_root() -> PathBuf {
    home().join("Library/Application Support/Google/Chrome")
}

fn status_path() -> PathBuf {
    home().join("Library/Application Support/rusty-spotlight/chrome/status.json")
}

// ------------------------------------------------------------ Chrome's files

/// One Chrome profile as `Local State` describes it.
#[derive(Clone, Debug, PartialEq)]
pub struct ChromeProfile {
    pub dir: String,
    pub name: String,
    pub email: String,
    /// The profile's colour as Chrome stores it (ARGB), if it has one.
    pub color: Option<i64>,
}

/// Every profile in `Local State`, sorted by folder.
pub fn read_profiles(root: &Path) -> Result<Vec<ChromeProfile>, String> {
    let text = std::fs::read_to_string(root.join("Local State")).map_err(|e| format!("Local State: {e}"))?;
    let state: serde_json::Value = serde_json::from_str(&text).map_err(|e| format!("Local State: {e}"))?;
    let Some(cache) = state.pointer("/profile/info_cache").and_then(|v| v.as_object()) else {
        return Err("Local State has no profile list".into());
    };
    let mut out: Vec<ChromeProfile> = cache
        .iter()
        .filter(|(dir, _)| valid_dir(dir))
        .map(|(dir, info)| ChromeProfile {
            dir: dir.clone(),
            name: info.get("name").and_then(|v| v.as_str()).unwrap_or(dir).to_string(),
            email: info.get("user_name").and_then(|v| v.as_str()).unwrap_or("").to_string(),
            color: info.get("profile_highlight_color").or_else(|| info.get("default_avatar_fill_color")).and_then(|v| v.as_i64()),
        })
        .collect();
    out.sort_by(|a, b| a.dir.cmp(&b.dir));
    Ok(out)
}

fn valid_dir(dir: &str) -> bool {
    !dir.is_empty() && dir != "." && dir != ".." && !dir.contains('/') && !dir.contains('\\')
}

const BOOKMARK_FILES: [&str; 2] = ["Bookmarks", "AccountBookmarks"];

/// The http(s) links under the bookmark bar of both bookmark files, nested
/// folders included, in file order.
fn bar_links(profile_dir: &str, folder: &Path) -> Vec<Entry> {
    fn visit(node: &serde_json::Value, account: bool, dir: &str, out: &mut Vec<Entry>) {
        let url = node.get("url").and_then(|u| u.as_str()).unwrap_or("");
        if node.get("type").and_then(|t| t.as_str()) == Some("url") && launcher_core::browser::website_url(url).as_deref() == Some(url) {
            let id = node.get("id").and_then(|v| v.as_str()).unwrap_or("");
            let id = if account { format!("a{id}") } else { id.to_string() };
            let title = node.get("name").and_then(|v| v.as_str()).filter(|t| !t.is_empty()).unwrap_or(url);
            out.push(Entry::new(EntryKind::Bookmark, dir, id, title, url));
        }
        for child in node.get("children").and_then(|c| c.as_array()).into_iter().flatten() {
            visit(child, account, dir, out);
        }
    }
    let mut out = Vec::new();
    for (i, file) in BOOKMARK_FILES.iter().enumerate() {
        let Some(doc) = std::fs::read_to_string(folder.join(file)).ok().and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok()) else {
            continue;
        };
        if let Some(bar) = doc.pointer("/roots/bookmark_bar") {
            visit(bar, i == 1, profile_dir, &mut out);
        }
    }
    out
}

/// The profile whose signed-in account is `email`, if exactly one matches.
pub fn dir_for_email(profiles: &[ChromeProfile], email: &str) -> Option<String> {
    if email.is_empty() {
        return None;
    }
    let mut found = profiles.iter().filter(|p| p.email.eq_ignore_ascii_case(email));
    let first = found.next()?;
    if found.next().is_some() { None } else { Some(first.dir.clone()) }
}

// ------------------------------------------------------------ the index

/// How a connection's profile was established.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Identity {
    Email,
    Token,
}

/// One profile as the panel sees it.
#[derive(Clone, Debug, Serialize)]
pub struct ProfileInfo {
    pub dir: String,
    pub name: String,
    pub has_email: bool,
    pub color: Option<i64>,
    /// An extension in this profile is connected and identified.
    pub connected: bool,
    pub identity: Option<Identity>,
    pub tabs: usize,
    pub bar_bookmarks: usize,
}

/// What a search reads: every entry in one list, built off the main thread.
#[derive(Default)]
pub struct Snapshot {
    pub revision: u64,
    pub profiles: Vec<ProfileInfo>,
    pub entries: Vec<Entry>,
}

impl Snapshot {
    /// The profiles as the matching core wants them.
    pub fn core_profiles(&self) -> Vec<Profile> {
        self.profiles.iter().map(|p| Profile { dir: p.dir.clone(), name: p.name.clone() }).collect()
    }
}

type Writer = Arc<Mutex<WebSocket<TcpStream>>>;

struct Conn {
    extension_id: String,
    connected_at: f64,
    /// The profile whose tabs this connection gives, while that profile is
    /// in `Local State`.
    dir: Option<String>,
    /// The profile the handshake proved, kept while `Local State` cannot be
    /// read so the connection comes back when it can.
    proven: Option<(String, Identity)>,
    identity: Option<Identity>,
    /// Why no profile was matched, when none was.
    unmatched: Option<String>,
    tabs: Vec<Entry>,
    last_snapshot_bytes: usize,
    /// A hash of the last tab list as sent: the same list again changes nothing.
    tabs_digest: Option<u64>,
    /// What the hello said; commands go only to [`EXTENSION_VERSION`].
    extension_version: String,
    writer: Writer,
    /// The same socket, to close it without waiting on a write.
    socket: Arc<TcpStream>,
    last_ping: Instant,
    /// When anything last arrived from it.
    heard: Instant,
}

#[derive(Default)]
struct State {
    port: u16,
    listening: bool,
    error: Option<String>,
    chrome_error: Option<String>,
    profiles: Vec<ChromeProfile>,
    bookmarks: BTreeMap<String, Vec<Entry>>,
    /// Modification times of the files read, to notice changes.
    seen: HashMap<PathBuf, Option<SystemTime>>,
    conns: BTreeMap<u64, Conn>,
    rejected: u64,
    revision: u64,
    /// The status file is behind the state.
    status_dirty: bool,
    status_written: Option<Instant>,
}

fn state() -> &'static Mutex<State> {
    static STATE: OnceLock<Mutex<State>> = OnceLock::new();
    STATE.get_or_init(Mutex::default)
}

fn current() -> &'static Mutex<Arc<Snapshot>> {
    static SNAPSHOT: OnceLock<Mutex<Arc<Snapshot>>> = OnceLock::new();
    SNAPSHOT.get_or_init(Mutex::default)
}

/// The snapshot's revision: it changes whenever tabs or bookmarks do.
pub fn revision() -> u64 {
    current().lock().map(|s| s.revision).unwrap_or(0)
}

/// The latest snapshot. Cheap: a shared pointer.
pub fn snapshot() -> Arc<Snapshot> {
    current().lock().map(|s| s.clone()).unwrap_or_default()
}

/// Rebuild the snapshot and the status file from `s`. Called with the lock held.
fn publish(s: &mut State) {
    s.revision += 1;
    let mut profiles: Vec<ProfileInfo> = s
        .profiles
        .iter()
        .map(|p| {
            let conn = s.conns.values().find(|c| c.dir.as_deref() == Some(p.dir.as_str()));
            ProfileInfo {
                dir: p.dir.clone(),
                name: p.name.clone(),
                has_email: !p.email.is_empty(),
                color: p.color,
                connected: conn.is_some(),
                identity: conn.and_then(|c| c.identity),
                tabs: conn.map_or(0, |c| c.tabs.len()),
                bar_bookmarks: s.bookmarks.get(&p.dir).map_or(0, Vec::len),
            }
        })
        .collect();
    profiles.sort_by(|a, b| a.name.cmp(&b.name).then(a.dir.cmp(&b.dir)));
    let mut entries: Vec<Entry> = Vec::new();
    for conn in s.conns.values().filter(|c| c.dir.is_some()) {
        entries.extend(conn.tabs.iter().cloned());
    }
    for (dir, links) in &s.bookmarks {
        if profiles.iter().any(|p| &p.dir == dir) {
            entries.extend(links.iter().cloned());
        }
    }
    let snapshot = Arc::new(Snapshot { revision: s.revision, profiles, entries });
    s.status_dirty = true;
    flush_status(s, &snapshot, false);
    if let Ok(mut links) = links().lock() {
        links.clear();
        for (id, conn) in &s.conns {
            if let Some(dir) = &conn.dir {
                links.insert(dir.clone(), Link { conn: *id, current: conn.extension_version == EXTENSION_VERSION, writer: conn.writer.clone() });
            }
        }
    }
    if let Ok(mut slot) = current().lock() {
        *slot = snapshot;
    }
    // The panel shows the change if it lists Chrome.
    crate::wake::signal();
}

/// Write the status file if it is behind: at once, unless it was written
/// moments ago (`force` aside), in which case the tick writes it.
fn flush_status(s: &mut State, snapshot: &Snapshot, force: bool) {
    if !s.status_dirty || (!force && s.status_written.is_some_and(|t| t.elapsed() < STATUS_EVERY)) {
        return;
    }
    s.status_dirty = false;
    s.status_written = Some(Instant::now());
    save_status(s, snapshot);
}

/// Whether two link lists say the same thing.
fn same_links(a: &[Entry], b: &[Entry]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.id == y.id && x.title == y.title && x.url == y.url)
}

/// Where commands for a profile go, kept apart from the state so the main
/// thread never waits on a file read. Rebuilt by [`publish`].
struct Link {
    conn: u64,
    current: bool,
    writer: Writer,
}

fn links() -> &'static Mutex<HashMap<String, Link>> {
    static LINKS: OnceLock<Mutex<HashMap<String, Link>>> = OnceLock::new();
    LINKS.get_or_init(Mutex::default)
}

#[derive(Serialize)]
struct StatusConn<'a> {
    id: u64,
    extension_id: &'a str,
    connected_at: f64,
    profile: Option<&'a str>,
    identity: Option<Identity>,
    unmatched: Option<&'a str>,
    tabs: usize,
    last_snapshot_bytes: usize,
}

#[derive(Serialize)]
struct StatusFile<'a> {
    written_at: f64,
    revision: u64,
    port: u16,
    listening: bool,
    error: Option<&'a str>,
    chrome_error: Option<&'a str>,
    rejected_origins: u64,
    entries: usize,
    profiles: &'a [ProfileInfo],
    connections: Vec<StatusConn<'a>>,
}

fn save_status(s: &State, snapshot: &Snapshot) {
    let file = StatusFile {
        written_at: now(),
        revision: s.revision,
        port: s.port,
        listening: s.listening,
        error: s.error.as_deref(),
        chrome_error: s.chrome_error.as_deref(),
        rejected_origins: s.rejected,
        entries: snapshot.entries.len(),
        profiles: &snapshot.profiles,
        connections: s
            .conns
            .iter()
            .map(|(id, c)| StatusConn {
                id: *id,
                extension_id: &c.extension_id,
                connected_at: c.connected_at,
                profile: c.dir.as_deref(),
                identity: c.identity,
                unmatched: c.unmatched.as_deref(),
                tabs: c.tabs.len(),
                last_snapshot_bytes: c.last_snapshot_bytes,
            })
            .collect(),
    };
    let path = status_path();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(text) = serde_json::to_string_pretty(&file) {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let tmp = path.with_extension("json.tmp");
        // Private from the first byte: created 0600, never widened.
        let _ = std::fs::remove_file(&tmp);
        let written = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp).and_then(|mut f| f.write_all(text.as_bytes()));
        if written.is_ok() {
            let _ = std::fs::rename(tmp, &path);
        }
    }
}

fn mtime(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

/// Re-read `Local State` and bookmark files whose modification time changed.
/// Returns whether anything changed.
fn refresh_files(s: &mut State) -> bool {
    let root = chrome_root();
    let mut changed = false;
    let local_state = root.join("Local State");
    let stamp = mtime(&local_state);
    if s.seen.get(&local_state) != Some(&stamp) || s.chrome_error.is_some() {
        match read_profiles(&root) {
            Ok(list) => {
                s.seen.insert(local_state, stamp);
                // Chrome rewrites the file often; the same profiles change nothing.
                let recovered = s.chrome_error.take().is_some();
                if list == s.profiles && !recovered {
                    return refresh_bookmarks(s, &root);
                }
                s.profiles = list;
                // A profile that disappeared takes its bookmarks and tabs with
                // it; one that is back brings its proven connection back.
                let dirs: Vec<String> = s.profiles.iter().map(|p| p.dir.clone()).collect();
                s.bookmarks.retain(|dir, _| dirs.contains(dir));
                for conn in s.conns.values_mut() {
                    let Some((dir, how)) = conn.proven.clone() else { continue };
                    if dirs.contains(&dir) {
                        conn.dir = Some(dir);
                        conn.identity = Some(how);
                        conn.unmatched = None;
                    } else {
                        conn.dir = None;
                        conn.identity = None;
                        conn.unmatched = Some("profile no longer in Local State".into());
                    }
                }
                changed = true;
            }
            Err(e) => {
                // Chrome may be rewriting the file: keep what was read last.
                if s.chrome_error.as_deref() != Some(&e) {
                    eprintln!("[rs] chrome: {e}");
                    s.chrome_error = Some(e);
                    changed = true;
                }
            }
        }
    }
    refresh_bookmarks(s, &root) || changed
}

/// Re-read the bookmark files whose modification time changed. Returns
/// whether any profile's bar links changed.
fn refresh_bookmarks(s: &mut State, root: &Path) -> bool {
    let mut changed = false;
    for p in s.profiles.clone() {
        let folder = root.join(&p.dir);
        let stamps: Vec<(PathBuf, Option<SystemTime>)> = BOOKMARK_FILES.iter().map(|f| folder.join(f)).map(|f| { let m = mtime(&f); (f, m) }).collect();
        let stale = !s.bookmarks.contains_key(&p.dir) || stamps.iter().any(|(f, m)| s.seen.get(f) != Some(m));
        if stale {
            let links = bar_links(&p.dir, &folder);
            if !s.bookmarks.get(&p.dir).is_some_and(|old| same_links(old, &links)) {
                s.bookmarks.insert(p.dir.clone(), links);
                changed = true;
            }
            for (f, m) in stamps {
                s.seen.insert(f, m);
            }
        }
    }
    changed
}

// ------------------------------------------------------------ server

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum Incoming {
    Hello {
        version: u32,
        #[serde(default)]
        extension_version: String,
        /// Protocol 2: the extension's challenge to Rusty.
        #[serde(default)]
        nonce: String,
        /// Protocol 1 only, from an extension that must reload.
        #[serde(default)]
        email: String,
        #[serde(default)]
        token: String,
    },
    /// Protocol 2: the extension's answer to Rusty's challenge.
    Identify {
        proof: String,
        #[serde(default)]
        email: String,
    },
    /// The answer to a command Rusty sent.
    Result {
        id: u64,
        ok: bool,
        #[serde(default)]
        error: String,
        #[serde(default)]
        data: serde_json::Value,
    },
    Tabs {
        tabs: Vec<Tab>,
    },
    Pong,
}

#[derive(Deserialize)]
struct Tab {
    id: i64,
    #[serde(default)]
    title: String,
    #[serde(default)]
    url: String,
}

fn ws_config() -> WebSocketConfig {
    let mut config = WebSocketConfig::default();
    config.max_message_size = Some(MAX_MESSAGE);
    config.max_frame_size = Some(MAX_MESSAGE);
    config
}

/// Whether the plugin is on. The listener, once bound, stays bound; while
/// the plugin is off it drops every connection.
static ENABLED: AtomicBool = AtomicBool::new(false);
static STARTED: AtomicBool = AtomicBool::new(false);
static LISTENING: AtomicBool = AtomicBool::new(false);

/// Whether the index is running: the plugin is on and the port was bound.
/// Asked on every keystroke, so it never waits on a lock.
pub fn running() -> bool {
    LISTENING.load(Ordering::Acquire)
}

/// Follow `[plugins.chrome]`: on, serve and watch; off, close every
/// connection and forget every tab and bookmark. Called at start and after
/// every config change; does nothing when nothing changed.
pub fn sync(config: &crate::config::Config) {
    let on = crate::plugins::is_on(config, "chrome");
    let was = ENABLED.swap(on, Ordering::AcqRel);
    if on && !STARTED.load(Ordering::Acquire) {
        if was {
            return; // the bind failed earlier; it is not retried
        }
        let port = config.option("chrome", "port").and_then(|v| v.as_integer()).and_then(|p| u16::try_from(p).ok()).unwrap_or(DEFAULT_PORT);
        let mut allowed: Vec<String> = config
            .option("chrome", "extension_ids")
            .and_then(|v| v.as_array())
            .map(|list| list.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
            .unwrap_or_default();
        if allowed.is_empty() {
            allowed.push(SPIKE_EXTENSION_ID.to_string());
        }
        start(port, allowed);
    } else if on && !was {
        LISTENING.store(true, Ordering::Release);
        eprintln!("[rs] chrome: on again");
        if let Some(ticker) = TICKER.get() {
            ticker.unpark();
        }
        std::thread::spawn(|| {
            // Switched off again meanwhile: that thread owns the state now.
            if let Ok(mut s) = state().lock()
                && ENABLED.load(Ordering::Acquire)
            {
                s.listening = true;
                refresh_files(&mut s);
                publish(&mut s);
            }
        });
    } else if !on && was {
        LISTENING.store(false, Ordering::Release);
        eprintln!("[rs] chrome: off; closing connections and forgetting tabs");
        // Off the main thread: the state lock may be held by a file read.
        std::thread::spawn(|| {
            let sockets: Vec<Arc<TcpStream>> = match state().lock() {
                // Switched on again meanwhile: nothing to forget.
                Ok(_) if ENABLED.load(Ordering::Acquire) => return,
                Ok(mut s) => {
                    let sockets = s.conns.values().map(|c| c.socket.clone()).collect();
                    s.conns.clear();
                    s.profiles.clear();
                    s.bookmarks.clear();
                    s.seen.clear();
                    s.listening = false;
                    publish(&mut s);
                    // The tick may already be asleep: write it now.
                    flush_status(&mut s, &snapshot(), true);
                    sockets
                }
                Err(_) => Vec::new(),
            };
            for socket in sockets {
                let _ = socket.shutdown(std::net::Shutdown::Both);
            }
            fail_where(|_| true, NO_ANSWER_CLOSED);
        });
    }
}

/// Bind 127.0.0.1:`port` and start watching Chrome's files. Accepts only the
/// given extension IDs as the WebSocket `Origin`.
fn start(port: u16, allowed: Vec<String>) {
    {
        let Ok(mut s) = state().lock() else { return };
        s.port = port;
        refresh_files(&mut s);
        publish(&mut s);
    }
    let listener = match TcpListener::bind(("127.0.0.1", port)) {
        Ok(listener) => listener,
        Err(e) => {
            eprintln!("[rs] chrome: cannot listen on 127.0.0.1:{port}: {e}");
            if let Ok(mut s) = state().lock() {
                s.error = Some(e.to_string());
                publish(&mut s);
                // No tick runs to write it later.
                flush_status(&mut s, &snapshot(), true);
            }
            return;
        }
    };
    STARTED.store(true, Ordering::Release);
    LISTENING.store(true, Ordering::Release);
    if let Ok(mut s) = state().lock() {
        s.listening = true;
        publish(&mut s);
        eprintln!("[rs] chrome: listening on 127.0.0.1:{port}; {} Chrome profiles read", s.profiles.len());
    }
    std::thread::spawn(move || {
        let mut next = 0u64;
        for stream in listener.incoming().flatten() {
            if !ENABLED.load(Ordering::Acquire) {
                continue; // dropped, so closed: the plugin is off
            }
            next += 1;
            let (allowed, id) = (allowed.clone(), next);
            std::thread::spawn(move || serve(stream, id, &allowed));
        }
    });
    let ticker = std::thread::spawn(tick);
    let _ = TICKER.set(ticker.thread().clone());
}

/// The tick's thread, woken when the plugin is switched on again.
static TICKER: OnceLock<std::thread::Thread> = OnceLock::new();

/// Every few seconds: notice changed Chrome files, keep each extension's
/// worker awake, close connections that went silent, fail commands that
/// were never answered, and write the status file if it is behind. While
/// the plugin is off it sleeps until switched on.
fn tick() {
    loop {
        std::thread::sleep(TICK);
        let on = ENABLED.load(Ordering::Acquire);
        let (pings, silent): (Vec<Writer>, Vec<(u64, Arc<TcpStream>)>) = {
            let Ok(mut s) = state().lock() else { return };
            if on && refresh_files(&mut s) {
                publish(&mut s);
            }
            flush_status(&mut s, &snapshot(), true);
            if !on {
                drop(s);
                // `sync` unparks it; a wake-up while still off parks again.
                while !ENABLED.load(Ordering::Acquire) {
                    std::thread::park();
                }
                continue;
            }
            let silent = s.conns.iter().filter(|(_, c)| c.heard.elapsed() > SILENT_AFTER).map(|(id, c)| (*id, c.socket.clone())).collect();
            let pings = s
                .conns
                .values_mut()
                .filter(|c| c.last_ping.elapsed() >= PING_EVERY)
                .map(|c| {
                    c.last_ping = Instant::now();
                    c.writer.clone()
                })
                .collect();
            (pings, silent)
        };
        // Outside the state lock: a slow socket must not hold up anything else.
        for (id, socket) in silent {
            eprintln!("[rs] chrome: connection {id} went silent; closing it");
            let _ = socket.shutdown(std::net::Shutdown::Both);
        }
        for writer in pings {
            if let Ok(mut ws) = writer.lock() {
                // A failed write shows up on the reader, which cleans up.
                let _ = ws.send(Message::Text(r#"{"type":"ping"}"#.into()));
            }
        }
        fail_where(|w| w.sent.elapsed() > COMMAND_DEADLINE + Duration::from_secs(2), NO_ANSWER_LATE);
    }
}

fn serve(stream: TcpStream, id: u64, allowed: &[String]) {
    let mut extension_id = String::new();
    let check = |request: &Request, response: Response| -> Result<Response, ErrorResponse> {
        let origin = request.headers().get("origin").and_then(|v| v.to_str().ok()).unwrap_or("");
        let ext = origin.strip_prefix("chrome-extension://").map(|s| s.trim_end_matches('/')).unwrap_or("");
        if ext.is_empty() || !allowed.iter().any(|a| a == ext) || request.uri().path() != "/chrome" {
            let mut refuse = ErrorResponse::new(Some("not allowed".into()));
            *refuse.status_mut() = tungstenite::http::StatusCode::FORBIDDEN;
            return Err(refuse);
        }
        extension_id = ext.to_string();
        Ok(response)
    };
    // A client that never finishes the upgrade must not hold a thread forever.
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let mut reader = match tungstenite::accept_hdr_with_config(stream, check, Some(ws_config())) {
        Ok(ws) => ws,
        Err(_) => {
            if let Ok(mut s) = state().lock() {
                s.rejected += 1;
                publish(&mut s);
            }
            return;
        }
    };
    // From here silence is caught by `tick`.
    let _ = reader.get_ref().set_read_timeout(None);
    // The reader thread only reads; every write goes through `writer`, a
    // second WebSocket over the same socket, so writes never interleave.
    // `socket` is a third handle, to close the connection without a lock.
    let (Ok(write_half), Ok(socket)) = (reader.get_ref().try_clone(), reader.get_ref().try_clone()) else { return };
    let _ = write_half.set_write_timeout(Some(Duration::from_secs(5)));
    let writer: Writer = Arc::new(Mutex::new(WebSocket::from_raw_socket(write_half, Role::Server, Some(ws_config()))));
    eprintln!("[rs] chrome: connection {id} from extension {extension_id}");
    if let Ok(mut s) = state().lock() {
        let conn = Conn {
            extension_id: extension_id.clone(),
            connected_at: now(),
            dir: None,
            proven: None,
            identity: None,
            unmatched: Some("waiting for the handshake".into()),
            tabs: Vec::new(),
            last_snapshot_bytes: 0,
            tabs_digest: None,
            extension_version: String::new(),
            writer: writer.clone(),
            socket: Arc::new(socket),
            last_ping: Instant::now(),
            heard: Instant::now(),
        };
        s.conns.insert(id, conn);
        publish(&mut s);
    }
    let reason = read_loop(&mut reader, id, &extension_id, &writer);
    eprintln!("[rs] chrome: connection {id} closed: {reason}");
    // Commands still waiting on this connection will not be answered.
    fail_where(|w| w.conn == id, NO_ANSWER_CLOSED);
    if let Ok(mut s) = state().lock() {
        s.conns.remove(&id);
        publish(&mut s);
    }
}

fn send(writer: &Mutex<WebSocket<TcpStream>>, text: String) {
    if let Ok(mut ws) = writer.lock() {
        let _ = ws.send(Message::Text(text.into()));
    }
}

/// Where a connection is in the handshake. Each side proves it can read the
/// token the extension keeps in its own storage: the extension because it
/// wrote it, Rusty because it reads Chrome's files. Until both have, tabs
/// and answers are ignored here and commands are ignored there.
enum Handshake {
    Waiting,
    /// Rusty answered; the extension must now answer `nonce`.
    Proved { nonce: String, candidates: Vec<(String, String)> },
    Trusted,
}

fn read_loop(reader: &mut WebSocket<TcpStream>, id: u64, extension_id: &str, writer: &Mutex<WebSocket<TcpStream>>) -> String {
    let mut handshake = Handshake::Waiting;
    loop {
        let text = match reader.read() {
            Ok(Message::Text(text)) => text,
            Ok(Message::Close(_)) => return "closed by Chrome".into(),
            Ok(_) => continue,
            Err(e) => return e.to_string(),
        };
        if let Ok(mut s) = state().lock()
            && let Some(conn) = s.conns.get_mut(&id)
        {
            conn.heard = Instant::now();
        }
        let trusted = matches!(handshake, Handshake::Trusted);
        match serde_json::from_str::<Incoming>(&text) {
            Ok(Incoming::Hello { version: 1, email, token, extension_version, .. }) => {
                // From before the handshake existed: all it can do is reload
                // and pick up the new files. Once per profile per run, so a
                // copy on disk that is still old does not reload forever.
                if !ask_reload(format!("1\0{email}\0{token}"), 1) {
                    return "old extension; reload it in chrome://extensions".into();
                }
                eprintln!("[rs] chrome: connection {id} runs extension {extension_version:?}; asking it to reload");
                send(writer, r#"{"type":"reload"}"#.to_string());
            }
            Ok(Incoming::Hello { version, .. }) if version != PROTOCOL => {
                send(writer, format!(r#"{{"type":"error","message":"Rusty Spotlight speaks protocol {PROTOCOL}; reload the extension after updating both"}}"#));
                return format!("protocol {version} refused");
            }
            Ok(Incoming::Hello { nonce, extension_version, .. }) => {
                if !matches!(handshake, Handshake::Waiting) || !(16..=128).contains(&nonce.len()) || !nonce.bytes().all(|b| b.is_ascii_alphanumeric()) {
                    return "bad hello".into();
                }
                let profiles: Vec<String> = match state().lock() {
                    Ok(mut s) => {
                        if let Some(conn) = s.conns.get_mut(&id) {
                            conn.extension_version = extension_version;
                        }
                        s.profiles.iter().map(|p| p.dir.clone()).collect()
                    }
                    Err(_) => Vec::new(),
                };
                // Read outside the lock: these are Chrome's database files.
                let root = chrome_root();
                let candidates: Vec<(String, String)> =
                    profiles.iter().flat_map(|dir| tokens_in(&root, dir, extension_id).into_iter().map(move |token| (dir.clone(), token))).collect();
                if candidates.is_empty() {
                    set_unmatched(id, "no profile holds this extension's token (Full Disk Access?)");
                }
                let proofs: Vec<String> = candidates.iter().map(|(_, token)| hmac_hex(token, &format!("rusty:{nonce}"))).collect();
                let ours = random_hex(16);
                send(writer, serde_json::json!({"type": "prove", "nonce": ours, "proofs": proofs}).to_string());
                handshake = Handshake::Proved { nonce: ours, candidates };
            }
            Ok(Incoming::Identify { proof, email }) => {
                let Handshake::Proved { nonce, candidates } = &handshake else { return "identify out of turn".into() };
                let mut dirs: Vec<String> =
                    candidates.iter().filter(|(_, token)| hmac_hex(token, &format!("ext:{nonce}")) == proof).map(|(dir, _)| dir.clone()).collect();
                dirs.dedup();
                if dirs.is_empty() {
                    return "the extension could not prove its profile".into();
                }
                handshake = Handshake::Trusted;
                let version = identify(id, &dirs, &email);
                if version != EXTENSION_VERSION && ask_reload(format!("2\0{version}"), 10) {
                    eprintln!("[rs] chrome: connection {id} runs extension {version:?}; asking it to reload");
                    send(writer, r#"{"type":"reload"}"#.to_string());
                }
            }
            Ok(Incoming::Result { id: request, ok, error, data }) if trusted => {
                // Only the connection the command went to may answer it.
                let waiting = pending().lock().ok().and_then(|mut p| if p.get(&request).is_some_and(|w| w.conn == id) { p.remove(&request) } else { None });
                if let Some(w) = waiting {
                    let _ = w.reply.send(if ok { Ok(data) } else { Err(if error.is_empty() { "Chrome refused".into() } else { error }) });
                }
            }
            Ok(Incoming::Tabs { tabs }) if trusted => {
                let bytes = text.len();
                let digest = {
                    use std::hash::{Hash, Hasher};
                    let mut h = std::collections::hash_map::DefaultHasher::new();
                    text.hash(&mut h);
                    h.finish()
                };
                if let Ok(mut s) = state().lock() {
                    // The same list again (a page that only finished loading) changes nothing.
                    if let Some(conn) = s.conns.get_mut(&id)
                        && conn.tabs_digest != Some(digest)
                    {
                        conn.tabs_digest = Some(digest);
                        let dir = conn.proven.as_ref().map(|(dir, _)| dir.clone()).unwrap_or_default();
                        conn.tabs = tabs
                            .into_iter()
                            .filter(|t| !t.url.is_empty())
                            .map(|t| {
                                let title = if t.title.is_empty() { t.url.clone() } else { t.title };
                                Entry::new(EntryKind::Tab, dir.clone(), t.id.to_string(), title, t.url)
                            })
                            .collect();
                        conn.last_snapshot_bytes = bytes;
                        publish(&mut s);
                    }
                }
            }
            Ok(Incoming::Result { .. } | Incoming::Tabs { .. } | Incoming::Pong) | Err(_) => {}
        }
    }
}

/// Whether to ask a connection described by `key` to reload: at most
/// `limit` times per run.
fn ask_reload(key: String, limit: u32) -> bool {
    static ASKED: OnceLock<Mutex<HashMap<String, u32>>> = OnceLock::new();
    let Ok(mut asked) = ASKED.get_or_init(Mutex::default).lock() else { return false };
    let count = asked.entry(key).or_insert(0);
    *count += 1;
    *count <= limit
}

fn set_unmatched(id: u64, why: &str) {
    if let Ok(mut s) = state().lock()
        && let Some(conn) = s.conns.get_mut(&id)
    {
        conn.unmatched = Some(why.into());
        publish(&mut s);
    }
}

/// Every `rstok-<uuid>` the extension `extension_id` stored in profile `dir`.
/// Chrome keeps `chrome.storage.local` in
/// `<profile>/Local Extension Settings/<extension id>/` as LevelDB files.
fn tokens_in(root: &Path, dir: &str, extension_id: &str) -> Vec<String> {
    const PREFIX: &[u8] = b"rstok-";
    const UUID: usize = 36;
    if !valid_dir(dir) || !valid_dir(extension_id) {
        return Vec::new();
    }
    let folder = root.join(dir).join("Local Extension Settings").join(extension_id);
    let Ok(files) = std::fs::read_dir(folder) else { return Vec::new() };
    let mut found: Vec<String> = Vec::new();
    for file in files.flatten() {
        let name = file.file_name();
        let name = name.to_string_lossy();
        if !(name.ends_with(".log") || name.ends_with(".ldb")) {
            continue;
        }
        let Ok(bytes) = std::fs::read(file.path()) else { continue };
        let mut from = 0;
        while let Some(at) = bytes[from..].windows(PREFIX.len()).position(|w| w == PREFIX) {
            let start = from + at;
            if let Some(token) = bytes.get(start..start + PREFIX.len() + UUID)
                && token[PREFIX.len()..].iter().all(|b| b.is_ascii_hexdigit() || *b == b'-')
            {
                let token = String::from_utf8_lossy(token).into_owned();
                if !found.contains(&token) {
                    found.push(token);
                }
            }
            from = start + PREFIX.len();
        }
    }
    found
}

fn hmac_hex(key: &str, message: &str) -> String {
    use hmac::{Hmac, Mac};
    let Ok(mut mac) = Hmac::<sha2::Sha256>::new_from_slice(key.as_bytes()) else { return String::new() };
    mac.update(message.as_bytes());
    mac.finalize().into_bytes().iter().map(|b| format!("{b:02x}")).collect()
}

fn random_hex(bytes: usize) -> String {
    use std::io::Read;
    let mut buf = vec![0u8; bytes];
    if std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut buf)).is_err() {
        // Not expected on macOS; still differs per connection.
        let t = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        buf = t.to_le_bytes().iter().cycle().take(bytes).copied().collect();
    }
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

/// Attach a proven connection to its profile and return its extension
/// version. `dirs` are the profiles holding its token: more than one only
/// for a copied profile, where the account email decides, or nothing does.
/// A newer connection for a profile replaces an older one.
fn identify(id: u64, dirs: &[String], email: &str) -> String {
    let Ok(mut s) = state().lock() else { return String::new() };
    let found = match dirs {
        [one] => Some((one.clone(), Identity::Token)),
        _ => {
            let among: Vec<ChromeProfile> = s.profiles.iter().filter(|p| dirs.contains(&p.dir)).cloned().collect();
            dir_for_email(&among, email).map(|dir| (dir, Identity::Email))
        }
    };
    let replaced: Vec<u64> = match &found {
        Some((dir, _)) => s.conns.iter().filter(|(other, c)| **other != id && c.proven.as_ref().is_some_and(|(d, _)| d == dir)).map(|(k, _)| *k).collect(),
        None => Vec::new(),
    };
    let mut version = String::new();
    if let Some(conn) = s.conns.get_mut(&id) {
        version = conn.extension_version.clone();
        match found {
            Some((dir, how)) => {
                eprintln!("[rs] chrome: connection {id} is profile {dir} (by {how:?})");
                for tab in &mut conn.tabs {
                    tab.profile = dir.clone();
                }
                conn.proven = Some((dir.clone(), how));
                conn.dir = Some(dir);
                conn.identity = Some(how);
                conn.unmatched = None;
            }
            None => {
                eprintln!("[rs] chrome: connection {id}: its token is in {} profiles and the email does not decide", dirs.len());
                conn.unmatched = Some("copied profile: the token is in more than one".into());
            }
        }
    }
    // The older connection's tabs stop counting now; its reader ends when the socket closes.
    let sockets: Vec<Arc<TcpStream>> = replaced.iter().filter_map(|k| s.conns.remove(k)).map(|c| c.socket).collect();
    publish(&mut s);
    drop(s);
    for socket in sockets {
        let _ = socket.shutdown(std::net::Shutdown::Both);
    }
    version
}

// ------------------------------------------------------------ commands

/// What the extension answered: its data on success, else why not.
pub type Answer = Result<serde_json::Value, String>;
type Reply = std::sync::mpsc::Sender<Answer>;

/// Errors that leave open whether Chrome acted: nothing is retried elsewhere.
const NO_ANSWER_CLOSED: &str = "No answer from Chrome: the connection closed";
const NO_ANSWER_LATE: &str = "No answer from Chrome in time";

/// Whether `error` leaves open whether Chrome acted.
pub fn uncertain(error: &str) -> bool {
    error.starts_with("No answer from Chrome")
}

struct Waiting {
    conn: u64,
    reply: Reply,
    sent: Instant,
}

/// Commands sent to an extension and not yet answered, by request id.
fn pending() -> &'static Mutex<HashMap<u64, Waiting>> {
    static PENDING: OnceLock<Mutex<HashMap<u64, Waiting>>> = OnceLock::new();
    PENDING.get_or_init(Mutex::default)
}

/// Answer every waiting command that `pick` chooses with `why`.
fn fail_where(pick: impl Fn(&Waiting) -> bool, why: &str) {
    let gone: Vec<Waiting> = match pending().lock() {
        Ok(mut waiting) => {
            let keys: Vec<u64> = waiting.iter().filter(|(_, w)| pick(w)).map(|(k, _)| *k).collect();
            keys.iter().filter_map(|k| waiting.remove(k)).collect()
        }
        Err(_) => Vec::new(),
    };
    for w in gone {
        let _ = w.reply.send(Err(why.into()));
    }
}

/// Send `command` (a JSON object without `id`) to the extension connected in
/// profile `dir`. The answer arrives on the returned channel; the caller
/// applies [`COMMAND_DEADLINE`]. Never waits on the state lock or the
/// socket: the write happens on a thread of its own.
fn command(dir: &str, mut command: serde_json::Value) -> Result<std::sync::mpsc::Receiver<Answer>, String> {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let (conn, writer) = {
        let links = links().lock().map_err(|_| "Chrome state unavailable".to_string())?;
        let link = links.get(dir).ok_or("That Chrome profile is not connected")?;
        if !link.current {
            // An old extension would never answer: say so now, not in 3 s.
            return Err("The Rusty Spotlight extension in Chrome is out of date: reload it in chrome://extensions".into());
        }
        (link.conn, link.writer.clone())
    };
    let request = NEXT.fetch_add(1, Ordering::Relaxed);
    command["id"] = request.into();
    let (tx, rx) = std::sync::mpsc::channel();
    if let Ok(mut waiting) = pending().lock() {
        waiting.insert(request, Waiting { conn, reply: tx, sent: Instant::now() });
    }
    std::thread::spawn(move || {
        let sent = writer.lock().map_err(|_| "Chrome connection busy".to_string()).and_then(|mut ws| {
            ws.send(Message::Text(command.to_string().into())).map_err(|e| format!("Could not reach Chrome: {e}"))
        });
        if let Err(e) = sent {
            // Nothing reached Chrome, so this failure is definite.
            let lost = pending().lock().ok().and_then(|mut p| p.remove(&request));
            if let Some(w) = lost {
                let _ = w.reply.send(Err(e));
            }
        }
    });
    Ok(rx)
}

/// Switch to tab `tab_id` in profile `dir` and focus its window.
pub fn activate_tab(dir: &str, tab_id: &str) -> Result<std::sync::mpsc::Receiver<Answer>, String> {
    let tab: i64 = tab_id.parse().map_err(|_| "Invalid tab".to_string())?;
    command(dir, serde_json::json!({"type": "activate", "tabId": tab}))
}

/// Close tab `tab_id` in profile `dir`.
pub fn close_tab(dir: &str, tab_id: &str) -> Result<std::sync::mpsc::Receiver<Answer>, String> {
    let tab: i64 = tab_id.parse().map_err(|_| "Invalid tab".to_string())?;
    command(dir, serde_json::json!({"type": "close", "tabId": tab}))
}

/// Send `command` and wait for the answer, at most [`COMMAND_DEADLINE`].
/// Only for background threads.
fn call(dir: &str, command_json: serde_json::Value) -> Answer {
    let rx = command(dir, command_json)?;
    rx.recv_timeout(COMMAND_DEADLINE).unwrap_or_else(|_| Err(NO_ANSWER_LATE.into()))
}

/// An error fit for the log: Chrome's own messages can quote a page address.
pub fn loggable(error: &str) -> &str {
    if error.contains("://") || error.contains('@') { "an error naming a page (hidden)" } else { error }
}

/// What the YouTube shortcut and rows ask for.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Playback {
    /// Pause whatever plays in any profile; if nothing did, resume.
    Toggle,
    Pause,
    Resume,
}

/// Pause or resume YouTube across profiles, on a thread of its own; the
/// answer, a sentence for a row, arrives on the channel. One at a time: a
/// press while one runs is refused. When a profile could not say whether it
/// plays, nothing is resumed, so two videos never play at once.
pub fn playback(what: Playback, tab: Option<(String, String)>) -> std::sync::mpsc::Receiver<Result<String, String>> {
    static BUSY: AtomicBool = AtomicBool::new(false);
    static LAST: Mutex<Option<String>> = Mutex::new(None);
    let (tx, rx) = std::sync::mpsc::channel();
    if BUSY.swap(true, Ordering::AcqRel) {
        let _ = tx.send(Err("Still pausing or resuming".into()));
        return rx;
    }
    std::thread::spawn(move || {
        let snap = snapshot();
        let name = |dir: &str| snap.profiles.iter().find(|p| p.dir == dir).map_or(dir.to_string(), |p| p.name.clone());
        // Profile folders and counts only: names and errors can be personal.
        let mut log: Vec<String> = Vec::new();
        let answer = (|| {
            // One tab, from its row's actions.
            if let Some((dir, id)) = &tab {
                let tab_id: i64 = id.parse().map_err(|_| "Invalid tab".to_string())?;
                let kind = if what == Playback::Resume { "resume" } else { "pause" };
                if let Err(e) = call(dir, serde_json::json!({"type": kind, "tabId": tab_id})) {
                    log.push(format!("{dir}: {}", loggable(&e)));
                    return Err(e);
                }
                log.push(format!("{dir}: {kind} one tab"));
                if kind == "pause" {
                    *LAST.lock().unwrap_or_else(|e| e.into_inner()) = Some(dir.clone());
                }
                return Ok(if kind == "pause" { "Paused".to_string() } else { "Playing".to_string() });
            }
            let mut dirs: Vec<String> = snap.profiles.iter().filter(|p| p.connected).map(|p| p.dir.clone()).collect();
            if dirs.is_empty() {
                return Err("No Chrome profile is connected".to_string());
            }
            dirs.sort();
            if what != Playback::Resume {
                let mut paused = 0;
                let mut failures = Vec::new();
                for dir in &dirs {
                    match call(dir, serde_json::json!({"type": "pause"})) {
                        Ok(data) => {
                            let n = data.get("paused").and_then(|v| v.as_u64()).unwrap_or(0);
                            if n > 0 {
                                paused += n;
                                log.push(format!("{dir}: paused {n}"));
                                *LAST.lock().unwrap_or_else(|e| e.into_inner()) = Some(dir.clone());
                            }
                            let unknown = data.get("failed").and_then(|v| v.as_u64()).unwrap_or(0);
                            if unknown > 0 {
                                log.push(format!("{dir}: {unknown} tabs not checked"));
                                failures.push(format!("{}: {unknown} YouTube tab{} did not answer", name(dir), if unknown == 1 { "" } else { "s" }));
                            }
                        }
                        Err(e) => {
                            log.push(format!("{dir}: {}", loggable(&e)));
                            failures.push(format!("{}: {e}", name(dir)));
                        }
                    }
                }
                if paused > 0 {
                    return Ok(format!("Paused {paused} YouTube video{}", if paused == 1 { "" } else { "s" }));
                }
                if !failures.is_empty() {
                    // Something may still play there: resuming could start a second video.
                    return Err(failures.join("; "));
                }
                if what == Playback::Pause {
                    return Ok("Nothing was playing".into());
                }
            }
            // Resume where it was paused last, then anywhere.
            let last = LAST.lock().unwrap_or_else(|e| e.into_inner()).clone();
            let mut order: Vec<String> = last.iter().filter(|d| dirs.contains(d)).cloned().collect();
            order.extend(dirs.iter().filter(|d| Some(*d) != last.as_ref()).cloned());
            let mut reason = String::from("No YouTube video to play");
            for dir in &order {
                match call(dir, serde_json::json!({"type": "resume"})) {
                    Ok(_) => {
                        log.push(format!("{dir}: resumed"));
                        *LAST.lock().unwrap_or_else(|e| e.into_inner()) = Some(dir.clone());
                        return Ok(format!("Playing YouTube in {}", name(dir)));
                    }
                    Err(e) => {
                        log.push(format!("{dir}: {}", loggable(&e)));
                        if uncertain(&e) {
                            // It may have started: trying the next profile could play two.
                            return Err(e);
                        }
                        reason = e;
                    }
                }
            }
            Err(reason)
        })();
        BUSY.store(false, Ordering::Release);
        let outcome = if answer.is_ok() { "done" } else { "failed" };
        eprintln!("[rs] chrome playback {outcome}: {}", if log.is_empty() { "nothing to do".to_string() } else { log.join("; ") });
        let _ = tx.send(answer);
    });
    rx
}

/// Open `url` (http or https only) in a new tab of profile `dir`. Uses the
/// profile's extension when it is connected and current, else starts Chrome
/// in that profile with the address. Either way the answer arrives on the
/// channel: the extension's, or whether `open` succeeded.
pub fn open_in_profile(dir: &str, url: &str) -> Result<std::sync::mpsc::Receiver<Answer>, String> {
    if launcher_core::browser::website_url(url).as_deref() != Some(url) {
        return Err("Only http and https addresses open in Chrome".into());
    }
    let known = snapshot().profiles.iter().any(|p| p.dir == dir);
    if !known || !valid_dir(dir) || !chrome_root().join(dir).is_dir() {
        return Err(format!("Chrome profile {dir} is not available"));
    }
    if let Ok(rx) = command(dir, serde_json::json!({"type": "open", "url": url})) {
        return Ok(rx);
    }
    // `-n` hands the arguments to the running Chrome, or starts it.
    let mut child = std::process::Command::new("/usr/bin/open")
        .args(["-na", "Google Chrome", "--args"])
        .arg(format!("--profile-directory={dir}"))
        .arg(url)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| format!("Could not start Chrome: {e}"))?;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let answer = match child.wait() {
            Ok(status) if status.success() => Ok(serde_json::Value::Null),
            Ok(_) => Err("Google Chrome could not be started".to_string()),
            Err(e) => Err(format!("Could not start Chrome: {e}")),
        };
        let _ = tx.send(answer);
    });
    Ok(rx)
}

/// The profile new addresses open in: `wanted` if Chrome has it, else
/// `Default`, else the first profile. Reads the snapshot, never the state.
pub fn default_profile(wanted: &str) -> Option<String> {
    let snap = snapshot();
    let has = |dir: &str| snap.profiles.iter().any(|p| p.dir == dir);
    if has(wanted) {
        return Some(wanted.to_string());
    }
    if has("Default") {
        return Some("Default".into());
    }
    snap.profiles.iter().map(|p| p.dir.clone()).min()
}

// ------------------------------------------------------------ diagnostics

/// The ranked entries for `query`, one per line, for `rusty-spotlight --tabs`.
/// Answered by the running app over its private instance socket.
pub fn describe(query: &str) -> String {
    use launcher_core::browser::{SearchOptions, parse_scope, search};
    let snap = snapshot();
    let profiles = snap.core_profiles();
    let mut out = String::new();
    let (cleaned, scope) = match parse_scope(query, &profiles) {
        Ok(parsed) => parsed,
        Err(e) => return format!("scope: {e:?}\n"),
    };
    let usage = crate::store::load();
    let options = SearchOptions { scope: scope.as_deref(), hide_open_bookmarks: true, limit: 20 };
    let started = Instant::now();
    let hits = search(&cleaned, &snap.entries, &profiles, &usage, now(), &options);
    let micros = started.elapsed().as_secs_f64() * 1e6;
    for hit in &hits {
        let e = &snap.entries[hit.index];
        let profile = snap.profiles.iter().find(|p| p.dir == e.profile).map_or(e.profile.as_str(), |p| p.name.as_str());
        let host = launcher_core::browser::host_of(&e.url).unwrap_or_default();
        out.push_str(&format!("{:?}\t{:.2}\t{:?}\t{}\t{}\t{}\n", hit.band, hit.weight, e.kind, profile, e.title, host));
    }
    out.push_str(&format!("{} hits in {micros:.0} µs over {} entries (revision {})\n", hits.len(), snap.entries.len(), snap.revision));
    out
}

/// `rusty-spotlight --chrome-status`: what the running app last wrote.
pub fn print_status() {
    match std::fs::read_to_string(status_path()) {
        Ok(text) => println!("{text}"),
        Err(e) => println!("no status from the app ({e}); is [plugins.chrome] enabled?"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile(dir: &str, email: &str) -> ChromeProfile {
        ChromeProfile { dir: dir.into(), name: dir.into(), email: email.into(), color: None }
    }

    #[test]
    fn email_must_match_exactly_one_profile() {
        let list = [profile("Default", "a@x.com"), profile("Profile 2", "b@x.com"), profile("Profile 3", "")];
        assert_eq!(dir_for_email(&list, "B@X.com").as_deref(), Some("Profile 2"));
        assert_eq!(dir_for_email(&list, ""), None);
        assert_eq!(dir_for_email(&list, "c@x.com"), None);
        let shared = [profile("Default", "a@x.com"), profile("Profile 2", "a@x.com")];
        assert_eq!(dir_for_email(&shared, "a@x.com"), None);
    }

    #[test]
    fn tokens_are_found_only_in_their_profile() {
        let root = std::env::temp_dir().join(format!("rs-token-test-{}", std::process::id()));
        let ext = "fdaphhjceobnkommiplkcehgfpdkamic";
        for dir in ["Default", "Profile 2"] {
            std::fs::create_dir_all(root.join(dir).join("Local Extension Settings").join(ext)).unwrap();
        }
        let token = "rstok-0f8fad5b-d9cb-469f-a165-70867728950e";
        let folder = root.join("Profile 2/Local Extension Settings").join(ext);
        std::fs::write(folder.join("000003.log"), format!("..\"{token}\"..{token}..rstok-short..")).unwrap();
        std::fs::write(folder.join("LOCK"), token).unwrap();
        assert_eq!(tokens_in(&root, "Profile 2", ext), vec![token.to_string()]);
        assert!(tokens_in(&root, "Default", ext).is_empty());
        assert!(tokens_in(&root, "Profile 2", "../evil").is_empty());
        assert!(tokens_in(&root, "..", ext).is_empty());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn hmac_matches_the_standard() {
        // RFC 4231 test case 2, as WebCrypto computes it in the extension.
        assert_eq!(hmac_hex("Jefe", "what do ya want for nothing?"), "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843");
        assert_eq!(random_hex(16).len(), 32);
        assert_ne!(random_hex(16), random_hex(16));
    }

    #[test]
    fn bar_links_reads_both_files_and_only_safe_bar_links() {
        let root = std::env::temp_dir().join(format!("rs-bar-test-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let doc = |n: usize| {
            let links: Vec<String> = (0..n).map(|i| format!(r#"{{"type":"url","id":"{i}","name":"L{i}","url":"https://e.com/{i}"}}"#)).collect();
            format!(
                r#"{{"roots":{{"bookmark_bar":{{"children":[{{"type":"folder","children":[{}]}},{{"type":"url","url":"chrome://x"}},{{"type":"url","url":"javascript:alert(1)"}}]}},"other":{{"children":[{{"type":"url","url":"https://o.com"}}]}}}}}}"#,
                links.join(",")
            )
        };
        std::fs::write(root.join("Bookmarks"), doc(3)).unwrap();
        std::fs::write(root.join("AccountBookmarks"), doc(2)).unwrap();
        let links = bar_links("Default", &root);
        assert_eq!(links.len(), 5);
        assert!(links.iter().all(|e| e.kind == EntryKind::Bookmark && e.profile == "Default"));
        assert_eq!(links[3].id, "a0", "account bookmarks get their own ids");
        assert_eq!(links[0].title, "L0");
        let _ = std::fs::remove_dir_all(root);
    }
}
