//! Chrome tabs (phase 0 spike). The Chrome extension connects to a WebSocket
//! served here on 127.0.0.1, so no other process is involved. This phase only
//! proves the connection, identifies each profile and reads Chrome's own
//! files; nothing reaches the panel yet.
//!
//! Privacy: titles and URLs never reach the log or the status file. The
//! status file holds counts, profile folder names and timestamps.

use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tungstenite::{Message, WebSocket};

/// The spike extension's ID, fixed by the `key` in its manifest.
pub const SPIKE_EXTENSION_ID: &str = "fdaphhjceobnkommiplkcehgfpdkamic";
pub const DEFAULT_PORT: u16 = 47321;
const PING_EVERY: Duration = Duration::from_secs(20);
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
#[derive(Clone, Debug, Serialize)]
pub struct ChromeProfile {
    pub dir: String,
    pub name: String,
    #[serde(skip)]
    pub email: String,
    pub has_email: bool,
    /// Links on the bookmark bar, from `Bookmarks` and `AccountBookmarks`.
    pub bar_bookmarks: usize,
}

/// Every profile in `Local State`, sorted by folder. An unreadable file is an error string.
pub fn read_profiles(root: &Path) -> Result<Vec<ChromeProfile>, String> {
    let text = std::fs::read_to_string(root.join("Local State")).map_err(|e| format!("Local State: {e}"))?;
    let state: serde_json::Value = serde_json::from_str(&text).map_err(|e| format!("Local State: {e}"))?;
    let Some(cache) = state.pointer("/profile/info_cache").and_then(|v| v.as_object()) else {
        return Err("Local State has no profile list".into());
    };
    let mut out: Vec<ChromeProfile> = cache
        .iter()
        .filter(|(dir, _)| valid_dir(dir))
        .map(|(dir, info)| {
            let email = info.get("user_name").and_then(|v| v.as_str()).unwrap_or("").to_string();
            ChromeProfile {
                dir: dir.clone(),
                name: info.get("name").and_then(|v| v.as_str()).unwrap_or(dir).to_string(),
                has_email: !email.is_empty(),
                email,
                bar_bookmarks: bar_links(&root.join(dir)),
            }
        })
        .collect();
    out.sort_by(|a, b| a.dir.cmp(&b.dir));
    Ok(out)
}

fn valid_dir(dir: &str) -> bool {
    !dir.is_empty() && dir != "." && dir != ".." && !dir.contains('/') && !dir.contains('\\')
}

/// Count http(s) links under the bookmark bar of both bookmark files.
fn bar_links(profile: &Path) -> usize {
    fn count(node: &serde_json::Value) -> usize {
        let own = (node.get("type").and_then(|t| t.as_str()) == Some("url")
            && node.get("url").and_then(|u| u.as_str()).is_some_and(|u| u.starts_with("http://") || u.starts_with("https://")))
            as usize;
        own + node.get("children").and_then(|c| c.as_array()).map_or(0, |c| c.iter().map(count).sum())
    }
    ["Bookmarks", "AccountBookmarks"]
        .iter()
        .filter_map(|file| std::fs::read_to_string(profile.join(file)).ok())
        .filter_map(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .filter_map(|doc| doc.pointer("/roots/bookmark_bar").map(count))
        .sum()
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

// ------------------------------------------------------------ status

#[derive(Clone, Debug, Default, Serialize)]
struct Connection {
    id: u64,
    extension_id: String,
    connected_at: f64,
    last_message_at: f64,
    messages: u64,
    pongs: u64,
    hello: bool,
    email_dir: Option<String>,
    token_dir: Option<String>,
    tabs: usize,
    last_snapshot_bytes: usize,
    /// A tab whose address contains `rusty-phase0` was seen (gate 5 check).
    marker_seen: bool,
    closed_at: Option<f64>,
    close_reason: Option<String>,
}

#[derive(Debug, Default, Serialize)]
struct Status {
    started_at: f64,
    port: u16,
    listening: bool,
    error: Option<String>,
    chrome_error: Option<String>,
    chrome_profiles: Vec<ChromeProfile>,
    rejected_origins: u64,
    connections: BTreeMap<u64, Connection>,
}

type Shared = Arc<Mutex<Status>>;

fn save(status: &Status) {
    let path = status_path();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(text) = serde_json::to_string_pretty(status) {
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, text).is_ok() {
            let _ = std::fs::rename(tmp, &path);
        }
    }
}

fn update(shared: &Shared, f: impl FnOnce(&mut Status)) {
    if let Ok(mut status) = shared.lock() {
        f(&mut status);
        save(&status);
    }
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
    },
    Tabs {
        tabs: Vec<Tab>,
    },
    Pong,
}

#[derive(Deserialize)]
struct Tab {
    #[allow(dead_code)]
    id: i64,
    #[serde(default)]
    url: String,
}

/// Start serving the extension on 127.0.0.1:`port`. Accepts only the given
/// extension IDs as the WebSocket `Origin`.
pub fn start(port: u16, allowed: Vec<String>) {
    let shared: Shared = Arc::new(Mutex::new(Status { started_at: now(), port, ..Default::default() }));
    let root = chrome_root();
    let profiles = read_profiles(&root);
    update(&shared, |s| match &profiles {
        Ok(list) => s.chrome_profiles = list.clone(),
        Err(e) => s.chrome_error = Some(e.clone()),
    });
    let listener = match TcpListener::bind(("127.0.0.1", port)) {
        Ok(listener) => listener,
        Err(e) => {
            eprintln!("[rs] chrome: cannot listen on 127.0.0.1:{port}: {e}");
            update(&shared, |s| s.error = Some(e.to_string()));
            return;
        }
    };
    update(&shared, |s| s.listening = true);
    let count = profiles.as_ref().map_or(0, Vec::len);
    eprintln!("[rs] chrome: listening on 127.0.0.1:{port}; {count} Chrome profiles read");
    std::thread::spawn(move || {
        let mut next = 0u64;
        for stream in listener.incoming().flatten() {
            next += 1;
            let (shared, allowed, id) = (shared.clone(), allowed.clone(), next);
            std::thread::spawn(move || serve(stream, id, &shared, &allowed));
        }
    });
}

fn serve(stream: TcpStream, id: u64, shared: &Shared, allowed: &[String]) {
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
    let mut config = tungstenite::protocol::WebSocketConfig::default();
    config.max_message_size = Some(MAX_MESSAGE);
    config.max_frame_size = Some(MAX_MESSAGE);
    let mut ws = match tungstenite::accept_hdr_with_config(stream, check, Some(config)) {
        Ok(ws) => ws,
        Err(_) => {
            update(shared, |s| s.rejected_origins += 1);
            return;
        }
    };
    eprintln!("[rs] chrome: connection {id} from extension {extension_id}");
    update(shared, |s| {
        s.connections.insert(id, Connection { id, extension_id: extension_id.clone(), connected_at: now(), ..Default::default() });
    });
    let _ = ws.get_ref().set_read_timeout(Some(PING_EVERY));
    let reason = run(&mut ws, id, shared, &extension_id);
    eprintln!("[rs] chrome: connection {id} closed: {reason}");
    update(shared, |s| {
        if let Some(c) = s.connections.get_mut(&id) {
            c.closed_at = Some(now());
            c.close_reason = Some(reason);
        }
    });
}

fn run(ws: &mut WebSocket<TcpStream>, id: u64, shared: &Shared, extension_id: &str) -> String {
    let root = chrome_root();
    loop {
        let message = match ws.read() {
            Ok(message) => message,
            Err(tungstenite::Error::Io(e)) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                // Quiet for PING_EVERY: a message keeps the extension's worker awake.
                if let Err(e) = ws.send(Message::Text(r#"{"type":"ping"}"#.into())) {
                    return format!("ping failed: {e}");
                }
                continue;
            }
            Err(e) => return e.to_string(),
        };
        let text = match message {
            Message::Text(text) => text,
            Message::Close(_) => return "closed by Chrome".into(),
            _ => continue,
        };
        let bytes = text.len();
        let parsed: Result<Incoming, _> = serde_json::from_str(&text);
        let mut wanted_identity: Option<(String, String)> = None;
        update(shared, |s| {
            let Some(c) = s.connections.get_mut(&id) else { return };
            c.messages += 1;
            c.last_message_at = now();
            match parsed {
                Ok(Incoming::Hello { version, email, token }) => {
                    c.hello = version == 1;
                    wanted_identity = Some((email, token));
                }
                Ok(Incoming::Tabs { tabs }) => {
                    c.tabs = tabs.len();
                    c.last_snapshot_bytes = bytes;
                    c.marker_seen = tabs.iter().any(|t| t.url.contains("rusty-phase0"));
                }
                Ok(Incoming::Pong) => c.pongs += 1,
                Err(_) => {}
            }
        });
        if let Some((email, token)) = wanted_identity {
            // Re-read Local State: a profile may have been added since start.
            let profiles = read_profiles(&root).unwrap_or_default();
            let email_dir = dir_for_email(&profiles, &email);
            let token_dir = dir_for_token(&root, &profiles, extension_id, &token);
            eprintln!(
                "[rs] chrome: connection {id} is profile {} by email, {} by token",
                email_dir.as_deref().unwrap_or("?"),
                token_dir.as_deref().unwrap_or("?")
            );
            update(shared, |s| {
                s.chrome_profiles = profiles;
                if let Some(c) = s.connections.get_mut(&id) {
                    c.email_dir = email_dir;
                    c.token_dir = token_dir;
                }
            });
        }
    }
}

/// `rusty-spotlight --chrome-status`: what the running app last wrote, plus a
/// fresh read of Chrome's files from this process.
pub fn print_status() {
    match std::fs::read_to_string(status_path()) {
        Ok(text) => println!("{text}"),
        Err(e) => println!("no status from the app ({e}); is [plugins.chrome] enabled?"),
    }
    match read_profiles(&chrome_root()) {
        Ok(list) => {
            for p in list {
                eprintln!("{}\temail={}\tbar={}", p.dir, p.has_email, p.bar_bookmarks);
            }
        }
        Err(e) => eprintln!("{e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile(dir: &str, email: &str) -> ChromeProfile {
        ChromeProfile { dir: dir.into(), name: dir.into(), email: email.into(), has_email: !email.is_empty(), bar_bookmarks: 0 }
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
    fn bar_links_reads_both_files_and_only_the_bar() {
        let root = std::env::temp_dir().join(format!("rs-bar-test-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let doc = |n: usize| {
            let links: Vec<String> = (0..n).map(|i| format!(r#"{{"type":"url","url":"https://e.com/{i}"}}"#)).collect();
            format!(
                r#"{{"roots":{{"bookmark_bar":{{"children":[{{"type":"folder","children":[{}]}},{{"type":"url","url":"chrome://x"}}]}},"other":{{"children":[{{"type":"url","url":"https://o.com"}}]}}}}}}"#,
                links.join(",")
            )
        };
        std::fs::write(root.join("Bookmarks"), doc(3)).unwrap();
        std::fs::write(root.join("AccountBookmarks"), doc(2)).unwrap();
        assert_eq!(bar_links(&root), 5);
        let _ = std::fs::remove_dir_all(root);
    }
}
