//! Chrome tabs and bookmarks: matching, `@profile` scopes, safe addresses and
//! de-duplication. Pure: no OS types and no I/O. The shell owns the live
//! index and turns hits into rows.
//!
//! A profile is identified by its Chrome folder (`Default`, `Profile 3`),
//! never by its name, which two profiles may share.

use crate::text::{fold, words};
use crate::usage::Usage;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum EntryKind {
    Tab,
    Bookmark,
}

/// A Chrome profile as the shell knows it.
#[derive(Clone, Debug, PartialEq)]
pub struct Profile {
    /// The profile folder: the identity.
    pub dir: String,
    /// What Chrome calls it; shown to the user.
    pub name: String,
}

/// One open tab or bookmark-bar link.
#[derive(Clone, Debug)]
pub struct Entry {
    pub kind: EntryKind,
    /// The owning profile's folder.
    pub profile: String,
    /// The tab ID (as text) or the bookmark ID.
    pub id: String,
    pub title: String,
    pub url: String,
    // Derived once, when the entry is built.
    folded_title: String,
    title_words: Vec<String>,
    /// Folded host without `www.`, e.g. `mail.google.com`.
    host: String,
    /// The host's main label, e.g. `github` for `github.com`, `google` for `mail.google.com`.
    label: String,
    /// The host is just the label and a suffix (`github.com`), so the label names this site.
    label_is_site: bool,
    /// Folded title, address and site aliases, for all-term matching.
    haystack: String,
    /// Site aliases for this address (`gmail`, `inbox`, …).
    aliases: Vec<String>,
}

impl Entry {
    pub fn new(kind: EntryKind, profile: impl Into<String>, id: impl Into<String>, title: impl Into<String>, url: impl Into<String>) -> Self {
        let (title, url) = (title.into(), url.into());
        let host = host_of(&url).unwrap_or_default();
        let label = main_label(&host);
        let aliases: Vec<String> = site_for_host(&host).map(|s| s.aliases.iter().map(|a| a.to_string()).collect()).unwrap_or_default();
        let folded_title = fold(&title);
        let haystack = format!("{folded_title} {} {}", fold(&url), aliases.join(" "));
        Self {
            kind,
            profile: profile.into(),
            id: id.into(),
            title_words: words(&title),
            folded_title,
            label_is_site: host.split('.').count() == 2,
            host,
            label,
            haystack,
            aliases,
            title,
            url,
        }
    }

    /// The key learned preference is stored under. A hash, so no address is
    /// written to disk, and the same page keeps its weight when its tab is
    /// closed and opened again.
    pub fn learn_key(&self) -> String {
        learn_key(&self.profile, &self.url)
    }
}

/// See [`Entry::learn_key`].
pub fn learn_key(profile: &str, url: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325; // FNV-1a 64
    for byte in profile.bytes().chain([0u8]).chain(normalize(url).bytes()) {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("chrome:{hash:016x}")
}

/// The key a folded Chrome query is learned under: a hash, so what was typed
/// is not written to disk either. Empty below two characters, which say too
/// little to learn from.
pub fn query_key(folded: &str) -> String {
    if folded.chars().count() < 2 {
        return String::new();
    }
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325; // FNV-1a 64
    for byte in folded.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("chq:{hash:016x}")
}

// ------------------------------------------------------------ addresses

/// The address to open for typed text, or `None` if it is not a safe
/// http(s) address. A bare domain or `localhost` gets `https://`. The path,
/// query and fragment keep their case.
pub fn website_url(input: &str) -> Option<String> {
    let input = input.trim();
    if input.is_empty() || input.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return None;
    }
    let url = if input.contains("://") {
        input.to_string()
    } else if input.contains('.') || input.starts_with("localhost") {
        format!("https://{input}")
    } else {
        return None;
    };
    let (scheme, rest) = url.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return None;
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.contains('@') {
        return None;
    }
    let host = authority.rsplit_once(':').map_or(authority, |(h, port)| if port.chars().all(|c| c.is_ascii_digit()) { h } else { authority });
    if host.is_empty() || !host.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '[' | ']' | ':')) {
        return None;
    }
    Some(url)
}

/// The folded host of an http(s) address, without a leading `www.`.
pub fn host_of(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return None;
    }
    let authority = rest.split(['/', '?', '#']).next()?;
    let host = authority.rsplit('@').next()?.split(':').next()?.to_ascii_lowercase();
    if host.is_empty() {
        return None;
    }
    Some(host.strip_prefix("www.").unwrap_or(&host).to_string())
}

fn main_label(host: &str) -> String {
    let parts: Vec<&str> = host.split('.').collect();
    match parts.len() {
        0 | 1 => host.to_string(),
        n => parts[n - 2].to_string(),
    }
}

/// An address compared for equality: scheme and host lowercased, fragment
/// dropped, an empty path written as `/`.
pub fn normalize(url: &str) -> String {
    let url = url.split('#').next().unwrap_or(url);
    let Some((scheme, rest)) = url.split_once("://") else { return url.to_string() };
    let split = rest.find(['/', '?']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(split);
    let tail = if tail.is_empty() || tail.starts_with('?') { format!("/{tail}") } else { tail.to_string() };
    format!("{}://{}{}", scheme.to_ascii_lowercase(), authority.to_ascii_lowercase(), tail)
}

/// A Google search for `text`, encoded once.
pub fn google_url(text: &str) -> String {
    let mut out = String::from("https://www.google.com/search?q=");
    for byte in text.trim().bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(byte as char),
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

// ------------------------------------------------------------ sites

/// A well-known site with words that name it.
#[derive(Debug, PartialEq)]
pub struct Site {
    pub name: &'static str,
    pub url: &'static str,
    pub aliases: &'static [&'static str],
}

pub static SITES: &[Site] = &[
    Site { name: "Gmail", url: "https://mail.google.com/", aliases: &["gmail", "google mail", "inbox"] },
    Site { name: "Yahoo Mail", url: "https://mail.yahoo.com/", aliases: &["yahoo", "yahoo mail", "ymail"] },
    Site { name: "YouTube", url: "https://www.youtube.com/", aliases: &["youtube", "yt"] },
    Site { name: "GitHub", url: "https://github.com/", aliases: &["github", "gh"] },
    Site { name: "Google Docs", url: "https://docs.google.com/", aliases: &["docs", "google docs"] },
];

fn site_for_host(host: &str) -> Option<&'static Site> {
    SITES.iter().find(|s| host_of(s.url).as_deref() == Some(host))
}

/// The site a whole query names, e.g. `gmail` or `google mail`.
pub fn site_for_alias(query: &str) -> Option<&'static Site> {
    let q = fold(query);
    SITES.iter().find(|s| s.aliases.iter().any(|a| *a == q))
}

// ------------------------------------------------------------ scopes

#[derive(Clone, Debug, PartialEq)]
pub enum ScopeError {
    /// `@word` names no profile.
    Unknown(String),
    /// `@word` names more than one profile.
    Ambiguous(String),
}

/// Take standalone `@profile` words out of `query`. A profile is named by its
/// folder or by its name with spaces written as hyphens (`@my-work`),
/// case-insensitively. Words that merely contain `@` (an email address, a URL
/// path) stay in the query. Returns the cleaned query and the chosen folder.
pub fn parse_scope(query: &str, profiles: &[Profile]) -> Result<(String, Option<String>), ScopeError> {
    let mut kept: Vec<&str> = Vec::new();
    let mut scope: Option<String> = None;
    for word in query.split_whitespace() {
        let Some(token) = word.strip_prefix('@').filter(|t| !t.is_empty() && !t.contains(['@', '/', ':'])) else {
            kept.push(word);
            continue;
        };
        let named = |p: &&Profile| p.dir.replace(' ', "-").eq_ignore_ascii_case(token) || p.name.replace(' ', "-").eq_ignore_ascii_case(token);
        let matches: Vec<&Profile> = profiles.iter().filter(named).collect();
        match matches.as_slice() {
            [] => return Err(ScopeError::Unknown(word.to_string())),
            [one] => scope = Some(one.dir.clone()),
            _ => return Err(ScopeError::Ambiguous(word.to_string())),
        }
    }
    Ok((kept.join(" "), scope))
}

/// The `@word` that [`parse_scope`] reads as profile `dir`: its name when no
/// other profile shares it, else its folder. `None` if neither is unique.
pub fn scope_token(dir: &str, profiles: &[Profile]) -> Option<String> {
    let profile = profiles.iter().find(|p| p.dir == dir)?;
    [profile.name.replace(' ', "-"), profile.dir.replace(' ', "-")]
        .into_iter()
        .map(|word| format!("@{word}"))
        .find(|token| matches!(parse_scope(token, profiles), Ok((_, Some(found))) if found == dir))
}

// ------------------------------------------------------------ search

/// How a browser entry matched. The order is the ranking order; the shell
/// places each band among the apps and settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Band {
    /// The whole query is the title, the host, the host's main label or a site alias.
    Exact,
    /// The title, a title word, the host or its main label starts with the query.
    Prefix,
    /// Every term appears somewhere in the title, address or aliases.
    Substring,
    /// Nothing matched literally; every term is within one edit of a word.
    Typo,
}

#[derive(Clone, Debug)]
pub struct Hit {
    /// Index into the entries passed to [`search`].
    pub index: usize,
    pub band: Band,
    pub weight: f64,
}

pub struct SearchOptions<'a> {
    /// Only this profile's entries.
    pub scope: Option<&'a str>,
    /// Hide a bookmark whose address is open as a tab in the same profile.
    pub hide_open_bookmarks: bool,
    pub limit: usize,
}

fn classify(q: &str, entry: &Entry) -> Option<Band> {
    if entry.folded_title == q || entry.host == q || (entry.label_is_site && entry.label == q) || entry.aliases.iter().any(|a| a == q) {
        return Some(Band::Exact);
    }
    if entry.folded_title.starts_with(q)
        || entry.title_words.iter().any(|w| w.starts_with(q))
        || (!entry.host.is_empty() && entry.host.starts_with(q))
        || (!entry.label.is_empty() && entry.label.starts_with(q))
        || entry.aliases.iter().any(|a| a.starts_with(q))
    {
        return Some(Band::Prefix);
    }
    if q.split(' ').all(|term| entry.haystack.contains(term)) {
        return Some(Band::Substring);
    }
    None
}

fn tokens(haystack: &str) -> impl Iterator<Item = &str> {
    haystack.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty())
}

/// At most one insertion, deletion or substitution between two words of at
/// least three letters each.
pub fn one_edit(a: &str, b: &str) -> bool {
    let (x, y): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    if x.len() < 3 || y.len() < 3 || x.len().abs_diff(y.len()) > 1 {
        return false;
    }
    let (mut i, mut j, mut edits) = (0, 0, 0);
    while i < x.len() && j < y.len() {
        if x[i] == y[j] {
            i += 1;
            j += 1;
            continue;
        }
        edits += 1;
        if edits > 1 {
            return false;
        }
        if x.len() >= y.len() {
            i += 1;
        }
        if y.len() >= x.len() {
            j += 1;
        }
    }
    edits + (x.len() - i) + (y.len() - j) <= 1
}

fn typo_match(q: &str, entry: &Entry) -> bool {
    q.split(' ').all(|term| entry.haystack.contains(term) || tokens(&entry.haystack).any(|word| one_edit(term, word)))
}

/// Rank `entries` for `query` (already cleaned of `@profile` words).
/// An empty query lists every entry in scope, tabs first.
pub fn search(query: &str, entries: &[Entry], profiles: &[Profile], usage: &Usage, now: f64, options: &SearchOptions) -> Vec<Hit> {
    let q = fold(query);
    let in_scope = |e: &Entry| options.scope.is_none_or(|dir| e.profile == dir);
    let asked = query_key(&q);
    let weight = |e: &Entry| usage.weight(&asked, &e.learn_key(), now);
    let mut hits: Vec<Hit> = Vec::new();
    for (index, entry) in entries.iter().enumerate().filter(|(_, e)| in_scope(e)) {
        let band = if q.is_empty() { Some(Band::Exact) } else { classify(&q, entry) };
        if let Some(band) = band {
            hits.push(Hit { index, band, weight: weight(entry) });
        }
    }
    if hits.is_empty() && !q.is_empty() {
        for (index, entry) in entries.iter().enumerate().filter(|(_, e)| in_scope(e)) {
            if typo_match(&q, entry) {
                hits.push(Hit { index, band: Band::Typo, weight: weight(entry) });
            }
        }
    }
    if options.hide_open_bookmarks {
        let open: std::collections::HashSet<(&str, String)> =
            entries.iter().filter(|e| e.kind == EntryKind::Tab).map(|e| (e.profile.as_str(), normalize(&e.url))).collect();
        hits.retain(|h| {
            let e = &entries[h.index];
            e.kind == EntryKind::Tab || !open.contains(&(e.profile.as_str(), normalize(&e.url)))
        });
    }
    let name = |dir: &str| profiles.iter().find(|p| p.dir == dir).map_or(dir, |p| p.name.as_str()).to_string();
    hits.sort_by(|a, b| {
        let (x, y) = (&entries[a.index], &entries[b.index]);
        a.band
            .cmp(&b.band)
            .then(b.weight.total_cmp(&a.weight))
            .then(x.kind.cmp(&y.kind))
            .then_with(|| name(&x.profile).cmp(&name(&y.profile)))
            .then_with(|| x.profile.cmp(&y.profile))
            .then_with(|| x.title.cmp(&y.title))
            .then_with(|| x.id.cmp(&y.id))
    });
    hits.truncate(options.limit);
    hits
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profiles() -> Vec<Profile> {
        vec![Profile { dir: "work".into(), name: "Work".into() }, Profile { dir: "home".into(), name: "Home".into() }]
    }

    /// TabMaster's fixture: each profile has a Gmail tab and a Gmail bookmark.
    fn entries() -> Vec<Entry> {
        let mut out = Vec::new();
        for dir in ["work", "home"] {
            out.push(Entry::new(EntryKind::Tab, dir, "7", "Inbox", "https://mail.google.com/mail/"));
            out.push(Entry::new(EntryKind::Bookmark, dir, "b1", "Gmail", "https://mail.google.com/"));
        }
        out.push(Entry::new(EntryKind::Tab, "work", "8", "rust-lang/rust: Empowering everyone", "https://github.com/rust-lang/rust"));
        out
    }

    fn all(limit: usize) -> SearchOptions<'static> {
        SearchOptions { scope: None, hide_open_bookmarks: false, limit }
    }

    fn found(query: &str, options: &SearchOptions) -> Vec<(EntryKind, String, Band)> {
        let list = entries();
        search(query, &list, &profiles(), &Usage::default(), 0.0, options)
            .iter()
            .map(|h| (list[h.index].kind, list[h.index].profile.clone(), h.band))
            .collect()
    }

    #[test]
    fn tabs_come_before_bookmarks_and_both_profiles_stay_visible() {
        let hits = found("gmail", &all(10));
        assert_eq!(hits.len(), 4);
        assert_eq!(hits[0].0, EntryKind::Tab);
        assert_eq!(hits[1].0, EntryKind::Tab);
        assert_ne!(hits[0].1, hits[1].1, "the same inbox in two profiles shows twice");
        assert!(hits.iter().all(|h| h.2 == Band::Exact), "gmail is the site alias of mail.google.com");
    }

    #[test]
    fn a_close_spelling_matches_only_when_nothing_matches_literally() {
        let hits = found("gmal", &all(10));
        assert_eq!(hits.len(), 4);
        assert!(hits.iter().all(|h| h.2 == Band::Typo));
        assert_eq!(hits[0].0, EntryKind::Tab);
        // "inbo" matches literally, so the typo pass does not run.
        assert!(found("inbo", &all(10)).iter().all(|h| h.2 != Band::Typo));
        assert!(!one_edit("ab", "abc"), "short words never match by typo");
        assert!(one_edit("gmal", "gmail") && !one_edit("gmial", "gmail"));
    }

    #[test]
    fn bands_follow_how_the_query_matched() {
        let band = |q: &str| found(q, &all(10)).first().map(|h| h.2);
        assert_eq!(band("github"), Some(Band::Exact), "the host's main label");
        assert_eq!(band("github.com"), Some(Band::Exact), "the host");
        assert_eq!(band("gh"), Some(Band::Exact), "a site alias");
        assert_eq!(band("empow"), Some(Band::Prefix), "a title word");
        assert_eq!(band("git"), Some(Band::Prefix), "the host");
        assert_eq!(band("rust everyone"), Some(Band::Substring), "all terms, anywhere");
        assert_eq!(band("nothing here"), None);
        // A project page on github.io is not GitHub itself.
        let page = [Entry::new(EntryKind::Bookmark, "work", "p", "A paper", "https://lab.github.io/paper/")];
        let hits = search("github", &page, &profiles(), &Usage::default(), 0.0, &all(10));
        assert_eq!(hits[0].band, Band::Prefix);
    }

    #[test]
    fn scope_limits_results_to_one_profile() {
        let hits = found("gmail", &SearchOptions { scope: Some("home"), hide_open_bookmarks: false, limit: 10 });
        assert_eq!(hits.len(), 2);
        assert!(hits.iter().all(|h| h.1 == "home"));
    }

    #[test]
    fn an_open_bookmark_hides_behind_its_tab_in_the_same_profile_only() {
        let mut list = entries();
        list.push(Entry::new(EntryKind::Tab, "home", "9", "Gmail", "https://Mail.Google.com/#inbox"));
        let options = SearchOptions { scope: None, hide_open_bookmarks: true, limit: 10 };
        let hits = search("gmail", &list, &profiles(), &Usage::default(), 0.0, &options);
        let bookmarks: Vec<&str> = hits.iter().filter(|h| list[h.index].kind == EntryKind::Bookmark).map(|h| list[h.index].profile.as_str()).collect();
        assert_eq!(bookmarks, ["work"], "home's bookmark is open as a tab; work's is not");
    }

    #[test]
    fn learning_reorders_inside_a_band_only() {
        let list = entries();
        let mut usage = Usage::default();
        let home_bookmark = list.iter().find(|e| e.profile == "home" && e.kind == EntryKind::Bookmark).unwrap();
        for _ in 0..20 {
            usage.record(&query_key("gmail"), &home_bookmark.learn_key(), 0.0);
        }
        let hits = search("gmail", &list, &profiles(), &usage, 0.0, &all(10));
        assert_eq!(list[hits[0].index].learn_key(), home_bookmark.learn_key(), "an often-picked bookmark leads its band");
        // A heavily used substring match cannot climb over a prefix match.
        let list = vec![
            Entry::new(EntryKind::Tab, "work", "1", "Rust documentation", "https://doc.rust-lang.org/"),
            Entry::new(EntryKind::Bookmark, "work", "b2", "Crates index", "https://crates.io/search?q=rust"),
        ];
        let mut usage = Usage::default();
        for _ in 0..50 {
            usage.record(&query_key("rust"), &list[1].learn_key(), 0.0);
        }
        let hits = search("rust", &list, &profiles(), &usage, 0.0, &all(10));
        assert_eq!((hits[0].band, hits[1].band), (Band::Prefix, Band::Substring));
        assert_eq!(hits[0].index, 0);
    }

    #[test]
    fn query_keys_hide_what_was_typed() {
        let key = query_key("admin@ecourts");
        assert!(key.starts_with("chq:") && !key.contains("admin"));
        assert_eq!(key, query_key("admin@ecourts"));
        assert_ne!(key, query_key("admin@ecourtz"));
        assert_eq!(query_key("g"), "", "one letter is not learned");
    }

    #[test]
    fn learn_keys_hide_the_address_and_ignore_fragments() {
        let key = learn_key("work", "https://mail.google.com/mail/#inbox");
        assert!(key.starts_with("chrome:") && !key.contains("google"));
        assert_eq!(key, learn_key("work", "https://MAIL.google.com/mail/"));
        assert_ne!(key, learn_key("home", "https://mail.google.com/mail/"));
    }

    #[test]
    fn website_url_accepts_only_safe_http_addresses() {
        for bad in ["javascript:alert(1)", "file:///tmp/a", "chrome://settings", "https://", "https://user:pass@example.com", "<script>alert(1)</script>", "two words.com", ""] {
            assert_eq!(website_url(bad), None, "{bad}");
        }
        assert_eq!(website_url("example.com").as_deref(), Some("https://example.com"));
        assert_eq!(website_url("example.com/Case?Q=Hi").as_deref(), Some("https://example.com/Case?Q=Hi"), "case and query kept");
        assert_eq!(website_url("localhost:3000/x").as_deref(), Some("https://localhost:3000/x"));
        assert_eq!(website_url("http://127.0.0.1:8080").as_deref(), Some("http://127.0.0.1:8080"));
        assert_eq!(website_url("gmail"), None, "a bare word is not an address");
    }

    #[test]
    fn scope_words_are_taken_out_but_emails_and_paths_stay() {
        let list = vec![
            Profile { dir: "Default".into(), name: "Your Chrome".into() },
            Profile { dir: "Profile 2".into(), name: "facetouchup.com".into() },
            Profile { dir: "Profile 7".into(), name: "facetouchup.com".into() },
            Profile { dir: "Profile 3".into(), name: "Work".into() },
        ];
        assert_eq!(parse_scope("@work Gmail", &list), Ok(("Gmail".into(), Some("Profile 3".into()))));
        assert_eq!(parse_scope("gmail @your-chrome", &list), Ok(("gmail".into(), Some("Default".into()))));
        assert_eq!(parse_scope("@default x", &list), Ok(("x".into(), Some("Default".into()))), "the folder works too");
        assert_eq!(parse_scope("hello@work.com", &list), Ok(("hello@work.com".into(), None)));
        assert_eq!(parse_scope("https://example.com/@work @work", &list), Ok(("https://example.com/@work".into(), Some("Profile 3".into()))));
        assert_eq!(parse_scope("@missing gmail", &list), Err(ScopeError::Unknown("@missing".into())));
        assert_eq!(parse_scope("@facetouchup.com gmail", &list), Err(ScopeError::Ambiguous("@facetouchup.com".into())));
        // Two profiles share a name: the folder, hyphenated, tells them apart.
        assert_eq!(parse_scope("@Profile-7 gmail", &list), Ok(("gmail".into(), Some("Profile 7".into()))));
    }

    #[test]
    fn google_urls_encode_once() {
        assert_eq!(google_url("C++ café & tea"), "https://www.google.com/search?q=C%2B%2B+caf%C3%A9+%26+tea");
        assert_eq!(google_url("  rust  "), "https://www.google.com/search?q=rust");
    }

    #[test]
    fn site_aliases_name_whole_queries() {
        assert_eq!(site_for_alias("Google Mail").map(|s| s.name), Some("Gmail"));
        assert_eq!(site_for_alias("gh").map(|s| s.url), Some("https://github.com/"));
        assert_eq!(site_for_alias("gmai"), None);
    }

    #[test]
    fn empty_query_lists_tabs_first() {
        let hits = found("", &all(10));
        assert_eq!(hits.len(), 5);
        assert!(hits[..3].iter().all(|h| h.0 == EntryKind::Tab));
    }

    #[test]
    fn many_entries_rank_quickly() {
        let mut list = Vec::new();
        for i in 0..1_000 {
            list.push(Entry::new(EntryKind::Tab, format!("p{}", i % 5), i.to_string(), format!("Page {i} about topic {}", i % 37), format!("https://site{}.example.com/path/{i}", i % 50)));
        }
        for i in 0..10_000 {
            list.push(Entry::new(EntryKind::Bookmark, format!("p{}", i % 5), format!("b{i}"), format!("Bookmark {i} notes"), format!("https://docs{}.example.org/{i}", i % 200)));
        }
        let options = SearchOptions { scope: None, hide_open_bookmarks: true, limit: 3 };
        let start = std::time::Instant::now();
        for q in ["page 12", "site4", "zzzz", "bookmark 99", "topc"] {
            search(q, &list, &[], &Usage::default(), 0.0, &options);
        }
        // Not the release budget (measured on the real index later): a guard against a slow regression.
        assert!(start.elapsed().as_millis() < 500, "{:?}", start.elapsed());
    }

    #[test]
    fn scope_tokens_round_trip_for_every_profile() {
        // Two profiles share a name, one folder has a space: as in Chrome.
        let profiles = vec![
            Profile { dir: "Default".into(), name: "Your Chrome".into() },
            Profile { dir: "Profile 2".into(), name: "facetouchup.com".into() },
            Profile { dir: "Profile 5".into(), name: "facetouchup.com".into() },
            Profile { dir: "Profile 3".into(), name: "ecourtsindia.com".into() },
        ];
        for p in &profiles {
            let token = scope_token(&p.dir, &profiles).expect("a token");
            let (rest, scope) = parse_scope(&format!("{token} gmail"), &profiles).unwrap();
            assert_eq!((rest.as_str(), scope.as_deref()), ("gmail", Some(p.dir.as_str())), "{token}");
        }
        assert_eq!(scope_token("Profile 3", &profiles).as_deref(), Some("@ecourtsindia.com"));
        assert_eq!(scope_token("Profile 2", &profiles).as_deref(), Some("@Profile-2"));
    }
}
