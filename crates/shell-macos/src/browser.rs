//! Chrome tabs and bookmark-bar links, kept in memory for the panel.
//!
//! - Each Chrome profile's extension connects to a WebSocket served here on
//!   127.0.0.1, so no other process is involved. It sends that profile's
//!   open tabs whenever they change.
//! - Bookmark-bar links and profile names come from Chrome's own files
//!   (`Local State`, `<profile>/Bookmarks`, `<profile>/AccountBookmarks`),
//!   so every profile is searchable, even with Chrome closed. Reading them
//!   needs Full Disk Access.
//! - A connection's profile is found by its account email, else by a token
//!   the extension keeps in its storage. A connection that matches neither,
//!   or matches more than one profile, contributes no tabs: never a guess.
//! - Searches read an immutable [`Snapshot`], rebuilt off the main thread
//!   whenever something changes, so typing never waits on Chrome.
//!
//! Privacy: titles and URLs never reach the log or the status file. The
//! status file holds counts, profile folders and names, and timestamps.

use std::collections::{BTreeMap, HashMap};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use launcher_core::browser::{Entry, EntryKind, Profile};
use serde::{Deserialize, Serialize};
use tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tungstenite::protocol::{Role, WebSocketConfig};
use tungstenite::{Message, WebSocket};

/// The spike extension's ID, fixed by the `key` in its manifest.
/// Where Chrome is installed; its icon marks tab rows.
pub const CHROME_APP: &str = "/Applications/Google Chrome.app";
pub const SPIKE_EXTENSION_ID: &str = "fdaphhjceobnkommiplkcehgfpdkamic";
pub const DEFAULT_PORT: u16 = 47321;
const PROTOCOL: u32 = 1;
/// The extension version this build expects. An older one is asked to reload
/// itself, which picks up its files from disk.
const EXTENSION_VERSION: &str = "0.0.3";
/// How long a command waits for Chrome before it is reported as failed.
pub const COMMAND_DEADLINE: Duration = Duration::from_secs(3);
const PING_EVERY: Duration = Duration::from_secs(20);
const TICK: Duration = Duration::from_secs(5);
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
#[derive(Clone, Debug)]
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

/// The profile whose extension storage holds `token`, if exactly one does.
/// The extension wrote it to `chrome.storage.local`, which Chrome keeps in
/// `<profile>/Local Extension Settings/<extension id>/` as LevelDB files.
pub fn dir_for_token(root: &Path, profiles: &[ChromeProfile], extension_id: &str, token: &str) -> Option<String> {
    if token.len() < 16 || !valid_dir(extension_id) {
        return None;
    }
    let needle = token.as_bytes();
    let holds = |dir: &str| -> bool {
        let folder = root.join(dir).join("Local Extension Settings").join(extension_id);
        let Ok(entries) = std::fs::read_dir(folder) else { return false };
        entries.flatten().any(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            (name.ends_with(".log") || name.ends_with(".ldb"))
                && std::fs::read(entry.path()).is_ok_and(|bytes| bytes.windows(needle.len()).any(|w| w == needle))
        })
    };
    let mut found = profiles.iter().filter(|p| holds(&p.dir));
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

struct Conn {
    extension_id: String,
    connected_at: f64,
    dir: Option<String>,
    identity: Option<Identity>,
    /// Why no profile was matched, when none was.
    unmatched: Option<String>,
    tabs: Vec<Entry>,
    last_snapshot_bytes: usize,
    /// What the hello said; commands go only to [`EXTENSION_VERSION`].
    extension_version: String,
    writer: Arc<Mutex<WebSocket<TcpStream>>>,
    last_ping: Instant,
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
}

fn state() -> &'static Mutex<State> {
    static STATE: OnceLock<Mutex<State>> = OnceLock::new();
    STATE.get_or_init(Mutex::default)
}

fn current() -> &'static Mutex<Arc<Snapshot>> {
    static SNAPSHOT: OnceLock<Mutex<Arc<Snapshot>>> = OnceLock::new();
    SNAPSHOT.get_or_init(Mutex::default)
}

/// The latest snapshot. Cheap: a shared pointer.
/// The snapshot's revision: it changes whenever tabs or bookmarks do.
pub fn revision() -> u64 {
    current().lock().map(|s| s.revision).unwrap_or(0)
}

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
    save_status(s, &snapshot);
    if let Ok(mut slot) = current().lock() {
        *slot = snapshot;
    }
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
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, text).is_ok() {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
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
                s.profiles = list;
                s.chrome_error = None;
                s.seen.insert(local_state, stamp);
            }
            Err(e) => {
                if s.chrome_error.as_deref() != Some(&e) {
                    eprintln!("[rs] chrome: {e}");
                }
                s.chrome_error = Some(e);
                s.profiles.clear();
            }
        }
        // A profile that disappeared takes its bookmarks and connection with it.
        let dirs: Vec<String> = s.profiles.iter().map(|p| p.dir.clone()).collect();
        s.bookmarks.retain(|dir, _| dirs.contains(dir));
        for conn in s.conns.values_mut() {
            if conn.dir.as_ref().is_some_and(|d| !dirs.contains(d)) {
                conn.dir = None;
                conn.identity = None;
                conn.unmatched = Some("profile no longer in Local State".into());
            }
        }
        changed = true;
    }
    for p in s.profiles.clone() {
        let folder = root.join(&p.dir);
        let stamps: Vec<(PathBuf, Option<SystemTime>)> = BOOKMARK_FILES.iter().map(|f| folder.join(f)).map(|f| { let m = mtime(&f); (f, m) }).collect();
        let stale = !s.bookmarks.contains_key(&p.dir) || stamps.iter().any(|(f, m)| s.seen.get(f) != Some(m));
        if stale {
            s.bookmarks.insert(p.dir.clone(), bar_links(&p.dir, &folder));
            for (f, m) in stamps {
                s.seen.insert(f, m);
            }
            changed = true;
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
        email: String,
        #[serde(default)]
        token: String,
        #[serde(default)]
        extension_version: String,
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

/// Start serving the extension on 127.0.0.1:`port` and watching Chrome's
/// files. Accepts only the given extension IDs as the WebSocket `Origin`.
pub fn start(port: u16, allowed: Vec<String>) {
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
            }
            return;
        }
    };
    if let Ok(mut s) = state().lock() {
        s.listening = true;
        LISTENING.store(true, std::sync::atomic::Ordering::Relaxed);
        publish(&mut s);
        eprintln!("[rs] chrome: listening on 127.0.0.1:{port}; {} Chrome profiles read", s.profiles.len());
    }
    std::thread::spawn(move || {
        let mut next = 0u64;
        for stream in listener.incoming().flatten() {
            next += 1;
            let (allowed, id) = (allowed.clone(), next);
            std::thread::spawn(move || serve(stream, id, &allowed));
        }
    });
    std::thread::spawn(tick);
}

/// Every few seconds: notice changed Chrome files, and keep each extension's
/// worker awake with a message once in a while.
fn tick() {
    loop {
        std::thread::sleep(TICK);
        let writers: Vec<Arc<Mutex<WebSocket<TcpStream>>>> = {
            let Ok(mut s) = state().lock() else { return };
            if refresh_files(&mut s) {
                publish(&mut s);
            }
            s.conns
                .values_mut()
                .filter(|c| c.last_ping.elapsed() >= PING_EVERY)
                .map(|c| {
                    c.last_ping = Instant::now();
                    c.writer.clone()
                })
                .collect()
        };
        // Outside the state lock: a slow socket must not hold up searches.
        for writer in writers {
            if let Ok(mut ws) = writer.lock() {
                // A failed write shows up on the reader, which cleans up.
                let _ = ws.send(Message::Text(r#"{"type":"ping"}"#.into()));
            }
        }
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
    // The reader thread only reads; every write goes through `writer`, a
    // second WebSocket over the same socket, so writes never interleave.
    let writer = match reader.get_ref().try_clone() {
        Ok(stream) => {
            let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
            Arc::new(Mutex::new(WebSocket::from_raw_socket(stream, Role::Server, Some(ws_config()))))
        }
        Err(_) => return,
    };
    eprintln!("[rs] chrome: connection {id} from extension {extension_id}");
    if let Ok(mut s) = state().lock() {
        let conn = Conn {
            extension_id: extension_id.clone(),
            connected_at: now(),
            dir: None,
            identity: None,
            unmatched: Some("waiting for hello".into()),
            tabs: Vec::new(),
            last_snapshot_bytes: 0,
            extension_version: String::new(),
            writer: writer.clone(),
            last_ping: Instant::now(),
        };
        s.conns.insert(id, conn);
        publish(&mut s);
    }
    let reason = read_loop(&mut reader, id, &extension_id, &writer);
    eprintln!("[rs] chrome: connection {id} closed: {reason}");
    // Commands still waiting on this connection will not be answered.
    if let Ok(mut waiting) = pending().lock() {
        let lost: Vec<u64> = waiting.iter().filter(|(_, (conn, _))| *conn == id).map(|(k, _)| *k).collect();
        for request in lost {
            if let Some((_, reply)) = waiting.remove(&request) {
                let _ = reply.send(Err("Chrome disconnected before answering".into()));
            }
        }
    }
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

fn read_loop(reader: &mut WebSocket<TcpStream>, id: u64, extension_id: &str, writer: &Mutex<WebSocket<TcpStream>>) -> String {
    loop {
        let text = match reader.read() {
            Ok(Message::Text(text)) => text,
            Ok(Message::Close(_)) => return "closed by Chrome".into(),
            Ok(_) => continue,
            Err(e) => return e.to_string(),
        };
        match serde_json::from_str::<Incoming>(&text) {
            Ok(Incoming::Hello { version, .. }) if version != PROTOCOL => {
                send(writer, format!(r#"{{"type":"error","message":"Rusty Spotlight speaks protocol {PROTOCOL}; reload the extension after updating both"}}"#));
                return format!("protocol {version} refused");
            }
            Ok(Incoming::Hello { email, token, extension_version, .. }) => {
                // Reload from disk, once per profile per run: a copy on disk
                // that is still old must not reload on every reconnect.
                static ASKED: OnceLock<Mutex<std::collections::HashSet<String>>> = OnceLock::new();
                let first = ASKED.get_or_init(Mutex::default).lock().is_ok_and(|mut asked| asked.insert(format!("{email}\0{token}")));
                if extension_version != EXTENSION_VERSION && first {
                    eprintln!("[rs] chrome: connection {id} runs extension {extension_version:?}; asking it to reload");
                    send(writer, r#"{"type":"reload"}"#.to_string());
                }
                if let Ok(mut s) = state().lock() {
                    if let Some(conn) = s.conns.get_mut(&id) {
                        conn.extension_version = extension_version;
                    }
                }
                identify(id, extension_id, &email, &token)
            }
            Ok(Incoming::Result { id: request, ok, error, data }) => {
                let waiting = pending().lock().ok().and_then(|mut p| p.remove(&request));
                if let Some((_, reply)) = waiting {
                    let _ = reply.send(if ok { Ok(data) } else { Err(if error.is_empty() { "Chrome refused".into() } else { error }) });
                }
            }
            Ok(Incoming::Tabs { tabs }) => {
                let bytes = text.len();
                if let Ok(mut s) = state().lock() {
                    if let Some(conn) = s.conns.get_mut(&id) {
                        let dir = conn.dir.clone().unwrap_or_default();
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
            Ok(Incoming::Pong) | Err(_) => {}
        }
    }
}

/// Match a connection to its profile. A unique email wins; otherwise a unique
/// token; otherwise none. A newer connection for a profile replaces an older one.
fn identify(id: u64, extension_id: &str, email: &str, token: &str) {
    let root = chrome_root();
    let Ok(mut s) = state().lock() else { return };
    refresh_files(&mut s);
    let by_email = dir_for_email(&s.profiles, email);
    let found = match by_email {
        Some(dir) => Some((dir, Identity::Email)),
        None => dir_for_token(&root, &s.profiles, extension_id, token).map(|dir| (dir, Identity::Token)),
    };
    let replaced: Vec<Arc<Mutex<WebSocket<TcpStream>>>> = match &found {
        Some((dir, _)) => s.conns.iter().filter(|(other, c)| **other != id && c.dir.as_deref() == Some(dir)).map(|(_, c)| c.writer.clone()).collect(),
        None => Vec::new(),
    };
    let why = if s.chrome_error.is_some() { "Chrome's files are unreadable (Full Disk Access?)" } else { "no unique profile for this email or token" };
    let found_dir = found.as_ref().map(|(dir, _)| dir.clone());
    if let Some(conn) = s.conns.get_mut(&id) {
        match found {
            Some((dir, how)) => {
                eprintln!("[rs] chrome: connection {id} is profile {dir} (by {how:?})");
                for tab in &mut conn.tabs {
                    tab.profile = dir.clone();
                }
                conn.dir = Some(dir);
                conn.identity = Some(how);
                conn.unmatched = None;
            }
            None => {
                eprintln!("[rs] chrome: connection {id}: {why}");
                conn.unmatched = Some(why.into());
            }
        }
    }
    // The older connection's tabs stop counting now; its reader ends when the socket closes.
    let ids: Vec<u64> = s.conns.iter().filter(|(other, c)| **other != id && found_dir.is_some() && c.dir == found_dir).map(|(k, _)| *k).collect();
    for other in ids {
        s.conns.remove(&other);
    }
    publish(&mut s);
    drop(s);
    for writer in replaced {
        if let Ok(mut ws) = writer.lock() {
            let _ = ws.close(None);
            let _ = ws.flush();
        }
    }
}

// ------------------------------------------------------------ commands

/// What the extension answered: its data on success, else why not.
pub type Answer = Result<serde_json::Value, String>;
type Reply = std::sync::mpsc::Sender<Answer>;

/// Commands sent to an extension and not yet answered: request id to
/// (connection id, where the answer goes).
fn pending() -> &'static Mutex<HashMap<u64, (u64, Reply)>> {
    static PENDING: OnceLock<Mutex<HashMap<u64, (u64, Reply)>>> = OnceLock::new();
    PENDING.get_or_init(Mutex::default)
}

/// Send `command` (a JSON object without `id`) to the extension connected in
/// profile `dir`. The answer arrives on the returned channel; the caller
/// applies [`COMMAND_DEADLINE`].
fn command(dir: &str, mut command: serde_json::Value) -> Result<std::sync::mpsc::Receiver<Answer>, String> {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let (conn_id, writer) = {
        let s = state().lock().map_err(|_| "Chrome state unavailable".to_string())?;
        let (conn_id, conn) = s.conns.iter().find(|(_, c)| c.dir.as_deref() == Some(dir)).ok_or("That Chrome profile is not connected")?;
        if conn.extension_version != EXTENSION_VERSION {
            // An old extension would never answer: say so now, not in 3 s.
            return Err("The Rusty Spotlight extension in Chrome is out of date: reload it in chrome://extensions".into());
        }
        (*conn_id, conn.writer.clone())
    };
    let request = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    command["id"] = request.into();
    let (tx, rx) = std::sync::mpsc::channel();
    if let Ok(mut waiting) = pending().lock() {
        waiting.insert(request, (conn_id, tx));
    }
    let sent = writer.lock().map_err(|_| "Chrome connection busy".to_string()).and_then(|mut ws| {
        ws.send(Message::Text(command.to_string().into())).map_err(|e| format!("Could not reach Chrome: {e}"))
    });
    if let Err(e) = sent {
        if let Ok(mut waiting) = pending().lock() {
            waiting.remove(&request);
        }
        return Err(e);
    }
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
    rx.recv_timeout(COMMAND_DEADLINE).unwrap_or_else(|_| Err("Chrome did not answer".into()))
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
/// answer, a sentence for the log or a row, arrives on the channel. One at a
/// time: a press while one runs is refused.
pub fn playback(what: Playback, tab: Option<(String, String)>) -> std::sync::mpsc::Receiver<Result<String, String>> {
    use std::sync::atomic::{AtomicBool, Ordering};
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
        let answer = (|| {
            // One tab, from its row's actions.
            if let Some((dir, id)) = &tab {
                let tab_id: i64 = id.parse().map_err(|_| "Invalid tab".to_string())?;
                let kind = if what == Playback::Resume { "resume" } else { "pause" };
                call(dir, serde_json::json!({"type": kind, "tabId": tab_id}))?;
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
            let mut failures = Vec::new();
            if what != Playback::Resume {
                let mut paused = 0;
                for dir in &dirs {
                    match call(dir, serde_json::json!({"type": "pause"})) {
                        Ok(data) => {
                            let n = data.get("paused").and_then(|v| v.as_u64()).unwrap_or(0);
                            if n > 0 {
                                paused += n;
                                *LAST.lock().unwrap_or_else(|e| e.into_inner()) = Some(dir.clone());
                            }
                        }
                        Err(e) => failures.push(format!("{}: {e}", name(dir))),
                    }
                }
                if paused > 0 {
                    return Ok(format!("Paused {paused} YouTube video{}", if paused == 1 { "" } else { "s" }));
                }
                if what == Playback::Pause {
                    return if failures.is_empty() { Ok("Nothing was playing".into()) } else { Err(failures.join("; ")) };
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
                        *LAST.lock().unwrap_or_else(|e| e.into_inner()) = Some(dir.clone());
                        return Ok(format!("Playing YouTube in {}", name(dir)));
                    }
                    Err(e) => reason = e,
                }
            }
            Err(reason)
        })();
        BUSY.store(false, Ordering::Release);
        match &answer {
            Ok(said) => eprintln!("[rs] chrome playback: {said}"),
            Err(e) => eprintln!("[rs] chrome playback failed: {e}"),
        }
        let _ = tx.send(answer);
    });
    rx
}

/// How an address is opened in a profile.
pub enum Opened {
    /// Through that profile's extension; the answer comes on the channel.
    Waiting(std::sync::mpsc::Receiver<Answer>),
    /// Chrome was started with the address; there is no answer to wait for.
    Launched,
}

/// Open `url` (http or https only) in a new tab of profile `dir`. Uses the
/// profile's extension when it is connected, else starts Chrome in that
/// profile with the address.
pub fn open_in_profile(dir: &str, url: &str) -> Result<Opened, String> {
    if launcher_core::browser::website_url(url).as_deref() != Some(url) {
        return Err("Only http and https addresses open in Chrome".into());
    }
    let known = state().lock().map(|s| s.profiles.iter().any(|p| p.dir == dir)).unwrap_or(false);
    if !known || !valid_dir(dir) {
        return Err(format!("Chrome profile {dir} is not available"));
    }
    if let Ok(rx) = command(dir, serde_json::json!({"type": "open", "url": url})) {
        return Ok(Opened::Waiting(rx));
    }
    // `-n` hands the arguments to the running Chrome, or starts it.
    std::process::Command::new("/usr/bin/open")
        .args(["-na", "Google Chrome", "--args"])
        .arg(format!("--profile-directory={dir}"))
        .arg(url)
        .spawn()
        .map_err(|e| format!("Could not start Chrome: {e}"))?;
    Ok(Opened::Launched)
}

/// The profile new addresses open in: `wanted` if Chrome has it, else
/// `Default`, else the first profile.
pub fn default_profile(wanted: &str) -> Option<String> {
    let s = state().lock().ok()?;
    let has = |dir: &str| s.profiles.iter().any(|p| p.dir == dir);
    if has(wanted) {
        return Some(wanted.to_string());
    }
    if has("Default") {
        return Some("Default".into());
    }
    s.profiles.first().map(|p| p.dir.clone())
}

static LISTENING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether the index is running (the plugin was on at start). Asked on
/// every keystroke, so it never waits on the state lock.
pub fn running() -> bool {
    LISTENING.load(std::sync::atomic::Ordering::Relaxed)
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
    fn token_names_the_profile_holding_it() {
        let root = std::env::temp_dir().join(format!("rs-token-test-{}", std::process::id()));
        let ext = "fdaphhjceobnkommiplkcehgfpdkamic";
        for dir in ["Default", "Profile 2"] {
            std::fs::create_dir_all(root.join(dir).join("Local Extension Settings").join(ext)).unwrap();
        }
        let token = "rstok-0123456789abcdef";
        std::fs::write(root.join("Profile 2/Local Extension Settings").join(ext).join("000003.log"), format!("..\"{token}\"..")).unwrap();
        let list = [profile("Default", ""), profile("Profile 2", "")];
        assert_eq!(dir_for_token(&root, &list, ext, token).as_deref(), Some("Profile 2"));
        assert_eq!(dir_for_token(&root, &list, ext, "short"), None);
        assert_eq!(dir_for_token(&root, &list, "../evil", token), None);
        let _ = std::fs::remove_dir_all(root);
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
