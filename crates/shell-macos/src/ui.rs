//! The panel and its controller. Everything here runs on the main thread.
//!
//! Ranking is synchronous, so what is in `State::rows` is exactly what the
//! table shows after `present()` returns. File results fill in on a later
//! turn and keep the selected row where it was. Return, click and completion
//! all read that one presentation (FR-14).

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::time::{SystemTime, UNIX_EPOCH};

use launcher_core::rank::completion;
use launcher_core::text::fold;
use launcher_core::{Item, Ranker, Tier, Usage};
use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject, Sel};
use objc2::AnyThread;
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationOptions, NSApplicationActivationPolicy, NSApplicationDelegate, NSBackgroundStyle, NSBackingStoreType, NSBezierPath, NSBox, NSBoxType, NSColor, NSControl,
    NSControlTextEditingDelegate, NSEvent, NSEventModifierFlags, NSFloatingWindowLevel, NSFocusRingType, NSFont,
    NSFontWeightMedium, NSImage, NSImageScaling, NSImageView,
    NSModalPanelWindowLevel, NSPanel, NSPasteboard, NSPasteboardTypeString, NSPopUpMenuWindowLevel, NSScreen, NSScreenSaverWindowLevel,
    NSScrollView, NSStatusWindowLevel, NSTableColumn, NSTableRowView, NSTableView,
    NSTableViewDataSource, NSTableViewDelegate, NSTableViewSelectionHighlightStyle,
    NSTableViewStyle, NSTextField, NSTextFieldDelegate, NSTextInputClient, NSTextInputTraitType, NSTextView, NSView,
    NSWindowAnimationBehavior, NSWindowCollectionBehavior, NSWindowStyleMask, NSWorkspace,
    NSWorkspaceOpenConfiguration,
};
use objc2_foundation::{
    NSDate, NSIndexSet, NSInteger, NSNotification, NSNumber, NSObject, NSTimer, NSObjectProtocol, NSPoint, NSRect, NSSize,
    NSString, NSTimeZone, NSURL,
};

use crate::hotkey::Mode;
use crate::{apps, ask, brew, cards, cardview, clipboard, config, files, plugins, scripts, store, syssettings};

// Sizes in points, measured from Spotlight (docs/REQUIREMENTS.md, section 5.5).
const PANEL_W: f64 = 640.0;
const FIELD_H: f64 = 56.0;
const ROW_H: f64 = 56.0;
const RADIUS: f64 = 28.0;
const TEXT_X: f64 = 61.0;
const MAX_ROWS: usize = 7;
/// Most Chrome tabs and bookmarks listed for one query.
const CHROME_ROWS: usize = 20;
/// Most rows in Chrome mode (Control-Shift-Space).
const CHROME_MODE_ROWS: usize = 80;
const MAX_LIST_H: f64 = ROW_H * MAX_ROWS as f64;
const LIST_PAD_TOP: f64 = 6.0;
const LIST_PAD_BOTTOM: f64 = 8.0;
/// Transparent border of the window around the visible panel, so the panel
/// can be drawn larger than its resting size while it animates in.
const MARGIN: f64 = 48.0;
/// Height of the panel with the list viewport filled. The window is always this tall
/// (plus margins); only the visible surface inside it changes size.
const MAX_H: f64 = FIELD_H + LIST_PAD_TOP + MAX_LIST_H + LIST_PAD_BOTTOM;

fn env(name: &str, default: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| default.to_string())
}

/// One line per summon and per dismissal, with the app in front, so a report
/// of "it did not open" can be matched to what actually happened. Always on:
/// a few lines per use, written to the log file the login item points at.
pub fn event_log(what: &str) {
    let front = NSWorkspace::sharedWorkspace()
        .frontmostApplication()
        .and_then(|a| a.localizedName())
        .map(|n| n.to_string())
        .unwrap_or_default();
    let secs = now() as u64 % 86_400;
    eprintln!("[rs] {:02}:{:02}:{:02} UTC {what} | front={front}", secs / 3600, secs / 60 % 60, secs % 60);
}

fn debug() -> bool {
    std::env::var_os("RS_DEBUG").is_some()
}

fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

fn ns(s: &str) -> Retained<NSString> {
    NSString::from_str(s)
}

thread_local! {
    /// Until when a loss of key status is attributed to an app we just launched.
    static LAUNCH_GRACE: Cell<Option<std::time::Instant>> = const { Cell::new(None) };
    /// The app that was in front when the panel was summoned.
    static SHOWN_OVER: Cell<i32> = const { Cell::new(-1) };
    /// How many times the panel has taken the keyboard back since it was shown.
    static RETAKES: Cell<u32> = const { Cell::new(0) };
}

/// A window that keeps taking the keyboard is not fought forever.
const MAX_RETAKES: u32 = 4;

fn frontmost_pid() -> i32 {
    NSWorkspace::sharedWorkspace().frontmostApplication().map(|a| a.processIdentifier()).unwrap_or(-1)
}

fn front_name() -> String {
    NSWorkspace::sharedWorkspace()
        .frontmostApplication()
        .and_then(|a| a.localizedName())
        .map(|n| n.to_string())
        .unwrap_or_default()
}

// ---------------------------------------------------------------- panel

define_class!(
    #[unsafe(super(NSPanel))]
    #[thread_kind = MainThreadOnly]
    #[name = "RSLauncherPanel"]
    pub struct LauncherPanel;

    impl LauncherPanel {
        // A borderless panel refuses key status unless this says yes.
        #[unsafe(method(canBecomeKeyWindow))]
        fn can_become_key_window(&self) -> bool {
            true
        }

        #[unsafe(method(canBecomeMainWindow))]
        fn can_become_main_window(&self) -> bool {
            false
        }

        // An agent app has no Edit menu, so the standard editing shortcuts
        // would go nowhere. Route them to the field editor here.
        #[unsafe(method(performKeyEquivalent:))]
        fn perform_key_equivalent(&self, event: &NSEvent) -> bool {
            self.edit_shortcut(event) || unsafe { msg_send![super(self), performKeyEquivalent: event] }
        }

        // Losing key status usually means a click elsewhere, but an input-method
        // palette or a menu can take it for a moment. Decide on the next turn of
        // the run loop, and never order out from inside resignKey itself.
        #[unsafe(method(resignKeyWindow))]
        fn resign_key_window(&self) {
            let _: () = unsafe { msg_send![super(self), resignKeyWindow] };
            let _: () = unsafe {
                msg_send![
                    self,
                    performSelector: sel!(rsHideIfNotKey),
                    withObject: Option::<&AnyObject>::None,
                    afterDelay: 0.0f64,
                ]
            };
        }

        #[unsafe(method(rsHideIfNotKey))]
        fn hide_if_not_key(&self) {
            if !self.isVisible() || self.isKeyWindow() {
                return;
            }
            // A mouse button being down means a click elsewhere: the user left.
            if NSEvent::pressedMouseButtons() != 0 {
                event_log("hidden: clicked elsewhere");
                self.orderOut(None);
                crate::panel_hidden();
                return;
            }
            // No click. Either the user switched apps from the keyboard, or an
            // app grabbed the keyboard by itself (T3 Code refocusing its input,
            // an app this launcher just opened finishing its start). Wait a
            // moment so the frontmost app is current, then decide.
            let _: () = unsafe {
                msg_send![
                    self,
                    performSelector: sel!(rsRetakeOrHide),
                    withObject: Option::<&AnyObject>::None,
                    afterDelay: 0.12f64,
                ]
            };
        }

        #[unsafe(method(rsRetakeOrHide))]
        fn retake_or_hide(&self) {
            if !self.isVisible() || self.isKeyWindow() {
                return;
            }
            let in_grace = LAUNCH_GRACE.get().is_some_and(|until| std::time::Instant::now() < until);
            let same_app = frontmost_pid() == SHOWN_OVER.get();
            let clicked = NSEvent::pressedMouseButtons() != 0;
            if !clicked && (in_grace || same_app) && RETAKES.get() < MAX_RETAKES {
                RETAKES.set(RETAKES.get() + 1);
                event_log(&format!("kept: keyboard taken back from {}", front_name()));
                self.makeKeyWindow();
                return;
            }
            event_log("hidden: another app took the keyboard");
            self.orderOut(None);
            crate::panel_hidden();
        }
    }
);

impl LauncherPanel {
    fn edit_shortcut(&self, event: &NSEvent) -> bool {
        let flags = event.modifierFlags();
        let command_only = flags.contains(NSEventModifierFlags::Command)
            && !flags.contains(NSEventModifierFlags::Control)
            && !flags.contains(NSEventModifierFlags::Option);
        if !command_only {
            return false;
        }
        let key = event.charactersIgnoringModifiers().map(|c| c.to_string().to_lowercase());
        let shift = flags.contains(NSEventModifierFlags::Shift);
        let action = match (key.as_deref(), shift) {
            (Some("a"), false) => sel!(selectAll:),
            (Some("c"), false) => sel!(copy:),
            (Some("v"), false) => sel!(paste:),
            (Some("x"), false) => sel!(cut:),
            (Some("z"), false) => sel!(undo:),
            (Some("z"), true) => sel!(redo:),
            (Some("k"), false) => sel!(rsShowActions:),
            (Some("\r"), false) => sel!(rsCommandReturn:),
            _ => return false,
        };
        let app = objc2_app_kit::NSApplication::sharedApplication(self.mtm());
        unsafe { app.sendAction_to_from(action, None, Some(self)) }
    }
}

// ---------------------------------------------------------------- row view

#[derive(Default)]
struct RowIvars {
    card: Cell<bool>,
}

define_class!(
    #[unsafe(super(NSTableRowView))]
    #[thread_kind = MainThreadOnly]
    #[name = "RSRowView"]
    #[ivars = RowIvars]
    struct RowView;

    impl RowView {
        // Spotlight's selection: a neutral translucent fill, inset, rounded (DS-3b).
        #[unsafe(method(drawSelectionInRect:))]
        fn draw_selection(&self, _dirty: NSRect) {
            if self.ivars().card.get() {
                return;
            }
            let b = self.bounds();
            let rect = NSRect::new(
                NSPoint::new(b.origin.x + 9.0, b.origin.y + 0.5),
                NSSize::new(b.size.width - 18.0, b.size.height - 1.0),
            );
            NSColor::labelColor().colorWithAlphaComponent(0.16).setFill();
            NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(rect, 18.0, 18.0).fill();
        }

        // Keep label colours as they are on a selected row; the fill is neutral, not accent.
        #[unsafe(method(interiorBackgroundStyle))]
        fn interior_background_style(&self) -> NSBackgroundStyle {
            NSBackgroundStyle::Normal
        }

        #[unsafe(method(isEmphasized))]
        fn is_emphasized(&self) -> bool {
            false
        }
    }
);

// ---------------------------------------------------------------- controller

/// What Return does on a Homebrew package row.
#[derive(Clone)]
enum BrewIntent {
    /// Default search or `brew list`: installs when absent, opens Actions when installed.
    Default,
    Install(Vec<String>),
    Uninstall { zap: bool, force: bool },
    Reinstall,
    Upgrade { greedy: bool },
    Info,
    Pin,
    Unpin,
    Cleanup { dry_run: bool },
    Deps,
    Uses,
}

/// Extra context for `Kind::BrewRun` so Command-K can offer command-specific actions.
#[derive(Clone)]
enum BrewRunExtra {
    None,
    Cleanup,
    Autoremove,
    Service { name: String, running: bool, plist: Option<String> },
    Tap { url: String, path: String },
}

/// What Return does with a presented row.
#[derive(Clone)]
enum Kind {
    App { running: bool },
    /// Open a web address in the default browser.
    Link { url: String },
    /// A calculation or conversion: Return copies `copy`.
    Value { expression: String, copy: String, note: Option<String> },
    /// A question for an assistant tool: Return sends it (or retries).
    /// `tool` is empty for default/auto, or an explicit provider ID (`"claude"`, `"apple"`, …).
    Ask { tool: String, resolved_provider: String, question: String, pending: bool },
    /// Something the user should know (a broken configuration file): Return opens `path`.
    Notice { path: String },
    /// The tool's answer: Return copies it.
    Answer { tool: String, provider: String, text: String, height: f64, truncated: bool },
    /// The card under a script's row (see `cards`). Clicking it keeps the card open in a window.
    Card { saved: scripts::Saved },
    /// A clipboard item. Return puts it back on the clipboard.
    Clip { id: String, pinned: bool, image: bool, icon_path: Option<String> },
    /// A file or folder from Spotlight. Return opens it.
    File { path: String },
    /// A Homebrew formula or cask.
    Brew {
        token: String,
        cask: bool,
        installed: bool,
        pinned: bool,
        outdated: bool,
        homepage: String,
        install_path: Option<String>,
        intent: BrewIntent,
    },
    /// A Homebrew dashboard / subcommand navigation row: fills the query field.
    BrewNav { fill: String, symbol: &'static str },
    /// A direct runnable Homebrew command (upgrade all, update, service action, cleanup, doctor, tap, passthrough).
    BrewRun { spec: brew::JobSpec, action_label: &'static str, symbol: &'static str, extra: BrewRunExtra },
    /// Status row for a running Homebrew job.
    BrewJob,
    /// Status row for a finished Homebrew job.
    BrewDone { ok: bool, args: Vec<String>, output: String },
    /// Inline output card for `brew info`, `brew doctor`, `brew deps`, `brew uses`, `brew config`, etc.
    BrewOutput { title: String, command: String, args: Vec<String>, text: String, height: f64, truncated: bool },
    /// A System Settings pane or section. Return opens it.
    Setting { url: String, icon: String },
    /// A saved script. Return runs it, with `argument` (what was typed
    /// after its alias) if there is one.
    Script { saved: scripts::Saved, argument: String },
    /// An open app to quit, or every open app (`path` is `None`).
    Quit { path: Option<String>, force: bool },
    /// A line of explanation. Return does nothing.
    Hint,
    /// One of the selected row's actions, listed by Command-K (FR-40).
    Action { act: Act, symbol: &'static str },
    /// An open Chrome tab (`tab` is its id) or a bookmark-bar link (`tab` is
    /// `None`) in profile `profile`. `learn` is its hashed usage key and
    /// `asked` a hash of the folded query without `@profile`
    /// ([`launcher_core::browser::query_key`]), both for learning.
    Chrome { profile: String, tab: Option<String>, url: String, learn: String, asked: String },
}

/// A Chrome command sent from Return, waiting for the extension's answer.
struct ChromeWait {
    rx: std::sync::mpsc::Receiver<crate::browser::Answer>,
    deadline: std::time::Instant,
    /// The query it was asked under: typing something else drops it.
    query: String,
    /// Opening a web address: on failure it opens in the default browser.
    fallback_url: Option<String>,
    /// (folded query, usage key) to learn once Chrome confirms.
    learn: Option<(String, String)>,
    /// Keep the panel open on success (a tab was closed): list again.
    stay: bool,
}

/// What a Command-K action does.
#[derive(Clone)]
enum Act {
    /// What Return does on the row the actions are for.
    Primary,
    Reveal(String),
    Copy(String),
    Quit { path: String, force: bool },
    /// Ask the same question with another tool.
    AskWith { tool: String, question: String },
    PinClip(String),
    DeleteClip(String),
    ClearClips,
    OpenUrl(String),
    Brew(brew::JobSpec),
    BrewTerminal(Vec<String>),
    BrewCancel,
    BrewShowOutput,
    BrewDismissDone,
    DeleteScript(scripts::Saved),
    /// Open Settings directly on this script's editor.
    EditScript(String),
    /// Open the script's card in a window of its own, kept up to date.
    KeepCard(scripts::Saved),
    /// Run a script whose Return keeps its card open instead.
    RunScript(scripts::Saved, String),
    /// Close a Chrome tab; the list stays.
    CloseTab { profile: String, tab: String },
    /// Open an address in a new tab of this Chrome profile.
    OpenIn { profile: String, url: String },
    /// List the Chrome profiles to open this address in.
    ChooseProfile(String),
    /// Search again with this `@profile` word in front.
    Scope(String),
    /// Pause (or play) the video in one YouTube tab.
    Video { profile: String, tab: String, play: bool },
    /// Pause or resume YouTube across profiles.
    Playback(crate::browser::Playback),
}

/// One presented row. Return, click and the completion all act on this, never
/// on a fresh ranking or a newer rate (FR-14, FR-19).
#[derive(Clone)]
struct Row {
    id: String,
    title: String,
    subtitle: Option<String>,
    kind: Kind,
}

impl Row {
    fn action(&self) -> &'static str {
        match self.kind {
            Kind::App { running: true } => "Switch",
            Kind::App { running: false } | Kind::Link { .. } => "Open",
            Kind::Chrome { tab: Some(_), .. } => "Switch",
            Kind::Chrome { .. } => "Open",
            Kind::Value { .. } | Kind::Answer { .. } | Kind::Clip { .. } => "Copy",
            Kind::Ask { pending: true, .. } => "",
            Kind::Ask { .. } => "Ask",
            Kind::Notice { .. } | Kind::File { .. } | Kind::Setting { .. } => "Open",
            Kind::Brew { installed, ref intent, .. } => match intent {
                BrewIntent::Default => if installed { "Actions" } else { "Install" },
                BrewIntent::Install(_) => "Install",
                BrewIntent::Uninstall { zap: true, .. } => "Zap",
                BrewIntent::Uninstall { .. } => "Uninstall",
                BrewIntent::Reinstall => "Reinstall",
                BrewIntent::Upgrade { .. } => "Upgrade",
                BrewIntent::Info => "Info",
                BrewIntent::Pin => "Pin",
                BrewIntent::Unpin => "Unpin",
                BrewIntent::Cleanup { dry_run: true } => "Preview",
                BrewIntent::Cleanup { .. } => "Cleanup",
                BrewIntent::Deps => "Deps",
                BrewIntent::Uses => "Uses",
            },
            Kind::BrewNav { .. } => "Open",
            Kind::BrewRun { action_label, .. } => action_label,
            Kind::BrewJob => "Actions",
            Kind::BrewDone { ok: false, .. } => "Terminal",
            Kind::BrewDone { ref output, .. } if !output.is_empty() => "Output",
            Kind::BrewDone { .. } => "Dismiss",
            Kind::BrewOutput { .. } => "Copy",
            Kind::Hint => "",
            Kind::Card { .. } | Kind::Script { saved: scripts::Saved { keep: true, .. }, .. } => "Keep Open",
            Kind::Script { .. } | Kind::Action { .. } => "Run",
            Kind::Quit { force: true, .. } => "Force Quit",
            Kind::Quit { .. } => "Quit",
        }
    }

    fn height(&self) -> f64 {
        match &self.kind {
            Kind::Value { note: Some(_), .. } => 94.0,
            Kind::Value { note: None, .. } => 72.0,
            Kind::Answer { height, .. } | Kind::BrewOutput { height, .. } => *height,
            Kind::Card { saved, .. } => cardview::height(&saved.card.as_deref().and_then(cards::get).unwrap_or_default()),
            _ => ROW_H,
        }
    }
}

/// One question sent to an assistant tool, and what came back.
struct AskRun {
    /// The whole typed query it belongs to; a different query abandons it.
    query: String,
    /// Snapshotted label so Settings edits cannot relabel an in-flight answer.
    label: String,
    /// Snapshotted provider ID that answered (or failed).
    provider: String,
    request: Option<ask::Request>,
    outcome: Option<Result<String, String>>,
}

/// A file search the current query is waiting on.
#[derive(Clone)]
struct FileWant {
    key: String,
    term: String,
    folders_only: bool,
}

/// Outcome of the most recently finished Homebrew job.
struct BrewDone {
    ok: bool,
    title: String,
    detail: String,
    args: Vec<String>,
    output: String,
    show_output: bool,
}

#[derive(Default)]
enum AsyncBrew<T> {
    #[default]
    Idle,
    Loading(std::sync::mpsc::Receiver<Result<T, String>>),
    Ready(Result<T, String>),
}

#[derive(Default)]
struct BrewState {
    last_job_line: String,
    outdated: Option<(bool, AsyncBrew<Vec<brew::OutdatedItem>>)>,
    services: AsyncBrew<Vec<brew::ServiceItem>>,
    leaves: AsyncBrew<Vec<String>>,
}

impl BrewState {
    fn clear_queries(&mut self) {
        self.outdated = None;
        self.services = AsyncBrew::Idle;
        self.leaves = AsyncBrew::Idle;
    }

    fn has_pending_query(&self) -> bool {
        matches!(self.outdated.as_ref().map(|(_, s)| s), Some(AsyncBrew::Loading(_)))
            || matches!(self.services, AsyncBrew::Loading(_))
            || matches!(self.leaves, AsyncBrew::Loading(_))
    }

    /// Poll all in-flight async brew queries; returns true if any arrived.
    fn poll(&mut self) -> bool {
        let mut changed = false;
        if let Some((_, state)) = &mut self.outdated
            && let AsyncBrew::Loading(rx) = state
            && let Ok(res) = rx.try_recv()
        {
            *state = AsyncBrew::Ready(res);
            changed = true;
        }
        if let AsyncBrew::Loading(rx) = &mut self.services
            && let Ok(res) = rx.try_recv()
        {
            self.services = AsyncBrew::Ready(res);
            changed = true;
        }
        if let AsyncBrew::Loading(rx) = &mut self.leaves
            && let Ok(res) = rx.try_recv()
        {
            self.leaves = AsyncBrew::Ready(res);
            changed = true;
        }
        changed
    }
}

pub struct State {
    panel: Retained<LauncherPanel>,
    /// The visible rounded panel (glass or blur), inset by MARGIN in the window.
    surface: Retained<NSView>,
    /// Sits behind the surface and carries the panel's drop shadow.
    shadow: Retained<NSView>,
    #[allow(dead_code)] // kept alive here; laid out once at build
    content: Retained<NSView>,
    field: Retained<NSTextField>,
    glyph: Option<Retained<NSImageView>>,
    completion: Retained<NSTextField>,
    /// The selected result's icon at the trailing edge of the field, as Spotlight shows.
    field_icon: Retained<NSImageView>,
    measure: Retained<NSTextField>,
    separator: Retained<NSBox>,
    scroll: Retained<NSScrollView>,
    table: Retained<NSTableView>,
    items: RefCell<Vec<Item>>,
    config: RefCell<config::Config>,
    /// The features that are switched on.
    plugins: RefCell<plugins::Registry>,
    config_modified: Cell<Option<std::time::SystemTime>>,
    config_error: RefCell<Option<String>>,
    usage: RefCell<Usage>,
    ranker: RefCell<Ranker>,
    rows: RefCell<Vec<Row>>,
    /// While Command-K's actions are listed: the rows and selection they replaced.
    actions: RefCell<Option<(Vec<Row>, usize)>>,
    query: RefCell<String>,
    selected: Cell<usize>,
    running: RefCell<HashSet<String>>,
    icons: RefCell<HashMap<String, Retained<NSImage>>>,
    /// Colour on the glass (`theme` in config.toml).
    tint: Option<crate::theme::Tint>,
    /// Rows the surface is currently sized for.
    shown_height: Cell<f64>,
    ask: RefCell<Option<AskRun>>,
    ask_timer: RefCell<Option<Retained<NSTimer>>>,
    /// The saved scripts, read once per showing of the panel.
    script_list: RefCell<Option<Vec<scripts::Saved>>>,
    /// Clipboard history is what the field filters, instead of apps.
    /// Set when a plugin's own shortcut opened the panel: the field then
    /// searches that plugin alone, with no keyword.
    mode: Cell<Option<Mode>>,
    clip_timer: RefCell<Option<Retained<NSTimer>>>,
    file_want: RefCell<Option<FileWant>>,
    file_want_at: Cell<std::time::Instant>,
    file_run: RefCell<Option<files::Running>>,
    file_cache: RefCell<HashMap<String, Vec<files::Hit>>>,
    file_gen: Cell<u64>,
    file_timer: RefCell<Option<Retained<NSTimer>>>,
    /// Homebrew's catalogue, held only while the panel shows a brew search.
    brew_data: RefCell<Option<brew::Catalogue>>,
    /// A brew command in progress, how the last one ended, and cached live queries.
    brew_job: RefCell<Option<brew::Job>>,
    brew_done: RefCell<Option<BrewDone>>,
    brew_state: RefCell<BrewState>,
    brew_timer: RefCell<Option<Retained<NSTimer>>>,
    card_timer: RefCell<Option<Retained<NSTimer>>>,
    chrome_wait: RefCell<Option<ChromeWait>>,
    chrome_timer: RefCell<Option<Retained<NSTimer>>>,
    /// System Settings panes and sections, once read; and the read in progress.
    sys_settings: RefCell<Option<Vec<launcher_core::settings::Setting>>>,
    sys_settings_rx: RefCell<Option<std::sync::mpsc::Receiver<Vec<launcher_core::settings::Setting>>>>,
    thumbs: RefCell<HashMap<String, Retained<NSImage>>>,
    /// Height animation in flight: (from, to, start time), stepped by `spring_timer`.
    spring: Cell<Option<(f64, f64, std::time::Instant)>>,
    spring_timer: RefCell<Option<Retained<NSTimer>>>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "RSController"]
    #[ivars = State]
    pub struct Controller;

    unsafe impl NSObjectProtocol for Controller {}

    // Opening the app again from Finder while it runs (the only way back when
    // the menu bar icon is hidden) shows the settings.
    unsafe impl NSApplicationDelegate for Controller {
        #[unsafe(method(applicationShouldHandleReopen:hasVisibleWindows:))]
        fn should_handle_reopen(&self, _app: &NSApplication, _visible: bool) -> bool {
            crate::settings::show(self);
            false
        }
    }

    unsafe impl NSControlTextEditingDelegate for Controller {
        #[unsafe(method(controlTextDidChange:))]
        fn control_text_did_change(&self, _n: &NSNotification) {
            let t = std::time::Instant::now();
            let text = self.ivars().field.stringValue().to_string();
            *self.ivars().query.borrow_mut() = text;
            self.present();
            if debug() {
                eprintln!("[rs] keystroke to results laid out: {:.2} ms", t.elapsed().as_secs_f64() * 1000.0);
            }
        }

        // Keys the field editor did not consume as text. While an input method
        // is composing, the editor gets first refusal on everything (FR-7).
        #[unsafe(method(control:textView:doCommandBySelector:))]
        fn do_command(&self, _control: &NSControl, text_view: &NSTextView, command: Sel) -> bool {
            self.handle_command(text_view, command)
        }
    }

    unsafe impl NSTextFieldDelegate for Controller {}

    unsafe impl NSTableViewDataSource for Controller {
        #[unsafe(method(numberOfRowsInTableView:))]
        fn number_of_rows(&self, _table: &NSTableView) -> NSInteger {
            self.ivars().rows.borrow().len() as NSInteger
        }
    }

    unsafe impl NSTableViewDelegate for Controller {
        #[unsafe(method_id(tableView:viewForTableColumn:row:))]
        fn view_for_row(
            &self,
            _table: &NSTableView,
            _column: Option<&NSTableColumn>,
            row: NSInteger,
        ) -> Option<Retained<NSView>> {
            self.cell_for(row as usize)
        }

        #[unsafe(method_id(tableView:rowViewForRow:))]
        fn row_view(&self, _table: &NSTableView, row: NSInteger) -> Option<Retained<NSTableRowView>> {
            let view = RowView::alloc(self.mtm()).set_ivars(RowIvars::default());
            let view: Retained<RowView> = unsafe { msg_send![super(view), init] };
            // A result card is its own highlight; it gets no selection fill.
            let card = matches!(
                self.ivars().rows.borrow().get(row as usize).map(|r| &r.kind),
                Some(Kind::Value { .. } | Kind::Answer { .. } | Kind::Card { .. } | Kind::BrewOutput { .. })
            );
            view.ivars().card.set(card);
            Some(Retained::into_super(view))
        }

        #[unsafe(method(tableView:heightOfRow:))]
        fn height_of_row(&self, _table: &NSTableView, row: NSInteger) -> f64 {
            self.ivars().rows.borrow().get(row as usize).map_or(ROW_H, Row::height)
        }
    }

    impl Controller {
        #[unsafe(method(rowClicked:))]
        fn row_clicked(&self, _sender: Option<&AnyObject>) {
            let row = self.ivars().table.clickedRow();
            if row >= 0 && (row as usize) < self.ivars().rows.borrow().len() {
                self.ivars().selected.set(row as usize);
                self.activate();
            }
        }

        #[unsafe(method(askTick:))]
        fn ask_tick(&self, _timer: Option<&AnyObject>) {
            self.poll_ask();
        }

        #[unsafe(method(clipTick:))]
        fn clip_tick(&self, _timer: Option<&AnyObject>) {
            let s = self.ivars();
            // Not under an open action list: its rows would be replaced and
            // Return would land on a history item instead.
            if clipboard::poll() && s.mode.get() == Some(Mode::Clipboard) && s.panel.isVisible() && s.actions.borrow().is_none() {
                let visible = s.scroll.documentVisibleRect();
                let browsing = !s.table.rowsInRect(visible).contains(s.selected.get());
                self.present_inner(false);
                // A new copy should not pull a manually scrolled list back to the selection.
                if browsing {
                    s.table.scrollPoint(visible.origin);
                }
            }
        }

        #[unsafe(method(brewTick:))]
        fn brew_tick(&self, _timer: Option<&AnyObject>) {
            self.poll_brew();
        }

        #[unsafe(method(cardTick:))]
        fn card_tick(&self, _timer: Option<&AnyObject>) {
            self.poll_cards();
        }

        #[unsafe(method(chromeTick:))]
        fn chrome_tick(&self, _timer: Option<&AnyObject>) {
            self.poll_chrome();
        }

        #[unsafe(method(fileTick:))]
        fn file_tick(&self, _timer: Option<&AnyObject>) {
            self.poll_files();
        }

        #[unsafe(method(springTick:))]
        fn spring_tick(&self, _timer: Option<&AnyObject>) {
            self.step_spring();
        }

        #[unsafe(method(showPanel:))]
        fn show_panel(&self, _sender: Option<&AnyObject>) {
            self.show();
        }

        #[unsafe(method(showSettings:))]
        fn show_settings(&self, _sender: Option<&AnyObject>) {
            self.dismiss();
            crate::settings::show(self);
        }

        // Command-K, sent up the responder chain from the panel.
        #[unsafe(method(rsShowActions:))]
        fn show_actions(&self, _sender: Option<&AnyObject>) {
            self.toggle_actions();
        }

        #[unsafe(method(rsCommandReturn:))]
        fn rs_command_return(&self, _sender: Option<&AnyObject>) {
            self.command_return();
        }

        #[unsafe(method(rsAfterShow))]
        fn rs_after_show(&self) {
            self.after_show();
        }

        #[unsafe(method(rsCheckOnScreen))]
        fn rs_check_on_screen(&self) {
            self.check_on_screen();
        }

    }
);

impl Controller {
    // Keys the field editor did not consume as text. While an input method is
    // composing, the editor gets first refusal on everything (FR-7).
    fn handle_command(&self, text_view: &NSTextView, command: Sel) -> bool {
        if text_view.hasMarkedText() {
            return false;
        }
        if command == sel!(moveDown:) {
            self.move_selection(1);
        } else if command == sel!(moveUp:) {
            self.move_selection(-1);
        } else if command == sel!(insertNewline:) || command == sel!(insertLineBreak:) || command == sel!(insertNewlineIgnoringFieldEditor:) {
            let shift = objc2_app_kit::NSApplication::sharedApplication(self.mtm())
                .currentEvent()
                .is_some_and(|e| e.modifierFlags().contains(NSEventModifierFlags::Shift));
            if shift && self.shift_return() {
                return true;
            }
            if command != sel!(insertNewline:) {
                return false;
            }
            self.activate();
        } else if command == sel!(cancelOperation:) {
            if !self.leave_actions() {
                self.dismiss();
            }
        } else if command == sel!(moveRight:) || command == sel!(insertTab:) {
            return self.accept_completion(text_view);
        } else {
            return false;
        }
        true
    }

    fn cell_for(&self, row: usize) -> Option<Retained<NSView>> {
        let row_data = self.ivars().rows.borrow().get(row).cloned()?;
        Some(self.cell(&row_data, row == self.ivars().selected.get()))
    }

    pub fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let rect = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(PANEL_W, FIELD_H));
        let full = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(PANEL_W, MAX_H));
        let window_rect = NSRect::new(
            NSPoint::new(0.0, 0.0),
            NSSize::new(PANEL_W + 2.0 * MARGIN, MAX_H + 2.0 * MARGIN),
        );
        let style = NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel;
        let panel: Retained<LauncherPanel> = unsafe {
            msg_send![
                LauncherPanel::alloc(mtm),
                initWithContentRect: window_rect,
                styleMask: style,
                backing: NSBackingStoreType::Buffered,
                defer: false,
            ]
        };
        // The level and Space behaviour stay switchable until the fullscreen,
        // Stage Manager and second-display checks of spike S1 have been done by hand.
        let level = match env("RS_LEVEL", "popup").as_str() {
            "floating" => NSFloatingWindowLevel,
            "modal" => NSModalPanelWindowLevel,
            "status" => NSStatusWindowLevel,
            "screensaver" => NSScreenSaverWindowLevel,
            _ => NSPopUpMenuWindowLevel,
        };
        let behavior = match env("RS_BEHAVIOR", "a").as_str() {
            "b" => {
                NSWindowCollectionBehavior::CanJoinAllApplications
                    | NSWindowCollectionBehavior::FullScreenAuxiliary
                    | NSWindowCollectionBehavior::IgnoresCycle
            }
            "c" => {
                NSWindowCollectionBehavior::MoveToActiveSpace
                    | NSWindowCollectionBehavior::FullScreenAuxiliary
                    | NSWindowCollectionBehavior::IgnoresCycle
            }
            _ => {
                NSWindowCollectionBehavior::CanJoinAllSpaces
                    | NSWindowCollectionBehavior::FullScreenAuxiliary
                    | NSWindowCollectionBehavior::Stationary
                    | NSWindowCollectionBehavior::IgnoresCycle
            }
        };
        // Order matters: setFloatingPanel(true) forces the floating level, so the
        // level has to be set after it.
        panel.setFloatingPanel(true);
        panel.setLevel(level);
        panel.setCollectionBehavior(behavior);
        if debug() {
            eprintln!("[rs] panel level={} behavior={:#x}", panel.level(), behavior.0);
        }
        panel.setHidesOnDeactivate(false);
        panel.setBecomesKeyOnlyIfNeeded(false);
        panel.setOpaque(false);
        panel.setBackgroundColor(Some(&NSColor::clearColor()));
        // The window shadow is rectangular; the rounded glass draws its own edge.
        panel.setHasShadow(false);
        panel.setAnimationBehavior(NSWindowAnimationBehavior::None);
        unsafe { panel.setReleasedWhenClosed(false) };

        // `content` is always full height and pinned to the top of `clip`, which
        // is what the glass shows. Growing the panel only reveals more of it, so
        // nothing inside has to move while the surface animates.
        let content = NSView::initWithFrame(NSView::alloc(mtm), full);
        content.setFrameOrigin(NSPoint::new(0.0, FIELD_H - MAX_H));
        content.setAutoresizingMask(objc2_app_kit::NSAutoresizingMaskOptions::ViewMinYMargin);
        let clip = NSView::initWithFrame(NSView::alloc(mtm), rect);
        // The tint sits under everything else inside the glass, so it rides
        // the same springs as the surface.
        let tint = crate::theme::Tint::new(rect, mtm);
        if let Some(tint) = &tint {
            clip.addSubview(tint.view());
        }
        clip.addSubview(&content);

        let field = NSTextField::initWithFrame(
            NSTextField::alloc(mtm),
            NSRect::new(NSPoint::new(TEXT_X, MAX_H - FIELD_H + 11.0), NSSize::new(PANEL_W - TEXT_X - 60.0, 34.0)),
        );
        field.setBordered(false);
        field.setBezeled(false);
        field.setDrawsBackground(false);
        field.setFocusRingType(NSFocusRingType::None);
        // One line that scrolls sideways, never wraps.
        field.setUsesSingleLineMode(true);
        field.setLineBreakMode(objc2_app_kit::NSLineBreakMode::ByClipping);
        if let Some(cell) = field.cell() {
            cell.setScrollable(true);
            cell.setWraps(false);
        }
        field.setFont(Some(&NSFont::systemFontOfSize(25.0)));
        field.setPlaceholderString(Some(&ns("Search")));
        field.setTextColor(Some(&strong_label(mtm)));
        // No system suggestion popups under the field: this panel draws its own results.
        field.setAutomaticTextCompletionEnabled(false);
        if objc2::available!(macos = 15.2) {
            field.setAllowsWritingTools(false);
        }
        if objc2::available!(macos = 15.4) {
            field.setAllowsWritingToolsAffordance(false);
        }
        content.addSubview(&field);

        let glyph = NSImage::imageWithSystemSymbolName_accessibilityDescription(&ns("magnifyingglass"), None)
            .and_then(|g| {
                let config = objc2_app_kit::NSImageSymbolConfiguration::configurationWithPointSize_weight(
                    24.0,
                    unsafe { NSFontWeightMedium },
                );
                g.imageWithSymbolConfiguration(&config)
            })
            .map(|glyph| {
                let view = NSImageView::imageViewWithImage(&glyph, mtm);
                view.setImageScaling(NSImageScaling::ScaleNone);
                view.setFrame(NSRect::new(NSPoint::new(17.0, MAX_H - FIELD_H + (FIELD_H - 32.0) / 2.0), NSSize::new(32.0, 32.0)));
                content.addSubview(&view);
                view
            });

        // Inline completion (DS-3a): drawn after the typed text, not editable.
        let completion = NSTextField::labelWithString(&ns(""), mtm);
        completion.setFont(Some(&NSFont::systemFontOfSize(25.0)));
        completion.setDrawsBackground(true);
        completion.setWantsLayer(true);
        unsafe {
            let layer: Option<Retained<AnyObject>> = msg_send![&*completion, layer];
            if let Some(layer) = layer {
                let _: () = msg_send![&*layer, setCornerRadius: 8.0f64];
                let _: () = msg_send![&*layer, setMasksToBounds: true];
            }
        }
        completion.setHidden(true);
        content.addSubview(&completion);

        let field_icon = NSImageView::initWithFrame(
            NSImageView::alloc(mtm),
            NSRect::new(
                NSPoint::new(PANEL_W - 19.0 - 32.0, MAX_H - FIELD_H + (FIELD_H - 32.0) / 2.0),
                NSSize::new(32.0, 32.0),
            ),
        );
        field_icon.setImageScaling(NSImageScaling::ScaleProportionallyUpOrDown);
        field_icon.setHidden(true);
        content.addSubview(&field_icon);

        // Never shown: used to measure the width of the typed text in the field's font.
        let measure = NSTextField::labelWithString(&ns(""), mtm);
        measure.setFont(Some(&NSFont::systemFontOfSize(25.0)));

        let separator = NSBox::initWithFrame(
            NSBox::alloc(mtm),
            NSRect::new(NSPoint::new(19.0, MAX_H - FIELD_H - 1.0), NSSize::new(PANEL_W - 38.0, 1.0)),
        );
        separator.setBoxType(NSBoxType::Separator);
        content.addSubview(&separator);

        let table = NSTableView::initWithFrame(NSTableView::alloc(mtm), rect);
        let column = NSTableColumn::initWithIdentifier(NSTableColumn::alloc(mtm), &ns("main"));
        column.setWidth(PANEL_W);
        table.addTableColumn(&column);
        table.setHeaderView(None);
        table.setRowHeight(ROW_H);
        table.setIntercellSpacing(NSSize::new(0.0, 0.0));
        table.setBackgroundColor(&NSColor::clearColor());
        table.setStyle(NSTableViewStyle::FullWidth);
        table.setSelectionHighlightStyle(NSTableViewSelectionHighlightStyle::Regular);
        table.setRefusesFirstResponder(true);
        table.setAllowsEmptySelection(true);

        let scroll = NSScrollView::initWithFrame(
            NSScrollView::alloc(mtm),
            NSRect::new(NSPoint::new(0.0, LIST_PAD_BOTTOM), NSSize::new(PANEL_W, MAX_LIST_H)),
        );
        scroll.setDrawsBackground(false);
        scroll.setAutohidesScrollers(true);
        scroll.setDocumentView(Some(&table));
        content.addSubview(&scroll);

        let root = NSView::initWithFrame(NSView::alloc(mtm), window_rect);
        root.setWantsLayer(true);
        let surface = crate::surface::background(mtm, rect, RADIUS, &clip);
        surface.setWantsLayer(true);
        // The drop shadow is a rounded shadow path on a layer of its own; the
        // window's own shadow is rectangular and stays off.
        let shadow = NSView::initWithFrame(NSView::alloc(mtm), rect);
        shadow.setWantsLayer(true);
        unsafe {
            let layer: Option<Retained<AnyObject>> = msg_send![&*shadow, layer];
            if let Some(layer) = layer {
                let _: () = msg_send![&*layer, setMasksToBounds: false];
            }
        }
        // AppKit owns a layer-backed view's shadow settings, so they are given
        // to the view; only the path is set on the layer directly.
        let drop = objc2_app_kit::NSShadow::new();
        drop.setShadowColor(Some(&NSColor::blackColor().colorWithAlphaComponent(0.5)));
        drop.setShadowBlurRadius(26.0);
        drop.setShadowOffset(NSSize::new(0.0, -12.0));
        shadow.setShadow(Some(&drop));
        root.addSubview(&shadow);
        root.addSubview(&surface);
        panel.setContentView(Some(&root));

        let state = State {
            panel,
            surface,
            tint,
            shadow,
            content,
            field,
            glyph,
            completion,
            field_icon,
            measure,
            separator,
            scroll,
            table,
            items: RefCell::new(Vec::new()),
            config: RefCell::new(config::Config::default()),
            plugins: RefCell::new(plugins::Registry::default()),
            config_modified: Cell::new(None),
            config_error: RefCell::new(None),
            usage: RefCell::new(store::load()),
            ranker: RefCell::new(Ranker::default()),
            rows: RefCell::new(Vec::new()),
            actions: RefCell::new(None),
            query: RefCell::new(String::new()),
            selected: Cell::new(0),
            running: RefCell::new(HashSet::new()),
            icons: RefCell::new(HashMap::new()),
            shown_height: Cell::new(0.0),
            ask: RefCell::new(None),
            ask_timer: RefCell::new(None),
            script_list: RefCell::new(None),
            mode: Cell::new(None),
            clip_timer: RefCell::new(None),
            file_want: RefCell::new(None),
            file_want_at: Cell::new(std::time::Instant::now()),
            file_run: RefCell::new(None),
            file_cache: RefCell::new(HashMap::new()),
            file_gen: Cell::new(0),
            file_timer: RefCell::new(None),
            brew_data: RefCell::new(None),
            brew_job: RefCell::new(None),
            brew_done: RefCell::new(None),
            brew_state: RefCell::new(BrewState::default()),
            brew_timer: RefCell::new(None),
            card_timer: RefCell::new(None),
            chrome_wait: RefCell::new(None),
            chrome_timer: RefCell::new(None),
            sys_settings: RefCell::new(None),
            sys_settings_rx: RefCell::new(None),
            thumbs: RefCell::new(HashMap::new()),
            spring: Cell::new(None),
            spring_timer: RefCell::new(None),
        };
        let this = Self::alloc(mtm).set_ivars(state);
        let this: Retained<Self> = unsafe { msg_send![super(this), init] };

        let s = this.ivars();
        unsafe {
            let delegate: &AnyObject = &this;
            let _: () = msg_send![&*s.field, setDelegate: delegate];
            let _: () = msg_send![&*s.table, setDelegate: delegate];
            let _: () = msg_send![&*s.table, setDataSource: delegate];
            let _: () = msg_send![&*s.table, setTarget: delegate];
            s.table.setAction(Some(sel!(rowClicked:)));
        }
        this.sync_appearance();
        this.reload_config(true);
        this.layout(0.0, false);
        this
    }

    /// Re-apply colours on the persistent search bar views for the current
    /// Light / Dark appearance. `strong_label` and `colorWithAlphaComponent`
    /// resolve to static colours at call time, so views built at launch would
    /// otherwise stay frozen in whichever appearance macOS was using then.
    fn sync_appearance(&self) {
        let s = self.ivars();
        let ink = strong_label(self.mtm());
        s.field.setTextColor(Some(&ink));
        if let Some(editor) = s.field.currentEditor() {
            if let Ok(editor) = editor.downcast::<NSTextView>() {
                editor.setTextColor(Some(&ink));
            }
        }
        if let Some(glyph) = &s.glyph {
            glyph.setContentTintColor(Some(&ink.colorWithAlphaComponent(0.62)));
        }
        s.completion.setTextColor(Some(&ink.colorWithAlphaComponent(0.72)));
        s.completion.setBackgroundColor(Some(&ink.colorWithAlphaComponent(0.17)));
    }

    // ------------------------------------------------------------ show / hide

    pub fn toggle(&self) {
        if self.ivars().panel.isVisible() {
            self.dismiss();
        } else {
            self.show();
        }
    }

    pub fn show(&self) {
        self.open(None);
    }

    /// A plugin's own shortcut: the field searches that plugin alone. Pressed
    /// again it closes the panel; pressed over another mode it switches.
    pub fn show_mode(&self, mode: Mode) {
        let s = self.ivars();
        if !s.plugins.borrow().on(mode.id()) {
            return;
        }
        if s.panel.isVisible() && s.mode.get() == Some(mode) {
            self.dismiss();
            return;
        }
        self.open(Some(mode));
    }

    fn open(&self, mode: Option<Mode>) {
        let s = self.ivars();
        s.mode.set(mode);
        s.field.setPlaceholderString(Some(&ns(match mode {
            None => "Search",
            Some(Mode::Clipboard) => "Clipboard history",
            Some(Mode::Files) => "Files and folders",
            Some(Mode::Brew) => "Homebrew packages",
            Some(Mode::Chrome) => "Chrome tabs and bookmarks",
        })));
        let t = std::time::Instant::now();
        if config::changed_since(s.config_modified.get()) {
            self.reload_config(false);
        }
        SHOWN_OVER.set(frontmost_pid());
        RETAKES.set(0);
        s.field.setStringValue(&ns(""));
        s.query.borrow_mut().clear();
        self.sync_appearance();
        self.place();
        self.present();
        self.order_front_here();
        s.panel.makeKeyWindow();
        // The field keeps the keyboard between summons; only a first summon,
        // or one after another view took it, needs the (slow) hand-over.
        let editor = s.field.currentEditor();
        let has_focus = editor.as_ref().is_some_and(|e| {
            s.panel.firstResponder().is_some_and(|r| std::ptr::eq(Retained::as_ptr(&r).cast::<u8>(), Retained::as_ptr(e).cast::<u8>()))
        });
        let focused = has_focus || s.panel.makeFirstResponder(Some(&s.field));
        if !has_focus {
            // The shared field editor carries its own typing aids; turn them off too.
            if let Some(editor) = s.field.currentEditor() {
                if let Ok(editor) = editor.downcast::<NSTextView>() {
                    editor.setInlinePredictionType(NSTextInputTraitType::No);
                    if objc2::available!(macos = 15.0) {
                        editor.setMathExpressionCompletionType(NSTextInputTraitType::No);
                    }
                    editor.setAutomaticTextCompletionEnabled(false);
                    editor.setContinuousSpellCheckingEnabled(false);
                }
            }
        }
        self.animate_in();
        let shown_ms = t.elapsed().as_secs_f64() * 1000.0;
        event_log(&format!("shown in {shown_ms:.1} ms (key={} focus={focused})", s.panel.isKeyWindow()));
        // Which apps are running, and the app folders, are refreshed only
        // after this frame is on screen: together they took 20–25 ms, and the
        // empty panel needs neither.
        let _: () = unsafe {
            msg_send![self, performSelector: sel!(rsAfterShow), withObject: std::ptr::null::<AnyObject>(), afterDelay: 0.02f64]
        };
    }

    /// The part of a summon that can wait until the panel is on screen.
    fn after_show(&self) {
        let s = self.ivars();
        let t = std::time::Instant::now();
        *s.running.borrow_mut() = if s.plugins.borrow().on("apps") { running_bundle_paths() } else { HashSet::new() };
        let fresh = self.scan_apps();
        let changed = {
            let items = s.items.borrow();
            fresh.len() != items.len() || fresh.iter().zip(items.iter()).any(|(a, b)| a.id != b.id)
        };
        if changed {
            *s.items.borrow_mut() = fresh;
        }
        // Anything typed in the meantime was ranked without these; rank again.
        // A brew shortcut's list waited for the panel to be on screen.
        if !s.query.borrow().is_empty() || s.mode.get() == Some(Mode::Brew) {
            self.present();
        }
        if debug() {
            eprintln!("[rs] after show: {:.1} ms", t.elapsed().as_secs_f64() * 1000.0);
        }
    }

    /// Show the panel on the Space in use.
    ///
    /// A hidden panel belongs to no Space, and when shown the window server
    /// puts it in every Space ("all Spaces" + full-screen auxiliary). A
    /// long-running panel was found listed in the desktop Space only, and
    /// from then on it was shown only there: over a full-screen app it was
    /// ordered in but off screen. AppKit cannot see or undo that, so the
    /// window server is asked directly (see spaces.rs) and the Space in use
    /// is added when it is missing, before showing and again after.
    fn order_front_here(&self) {
        let panel = &self.ivars().panel;
        let window = panel.windowNumber();
        // Healthy, the panel is listed in no Space (never shown) or in all of
        // them. Listed in some but not the one in use, it would open off
        // screen: add the Space in use first.
        if let (Some(listed), Some(active)) = (crate::spaces::of_window(window), crate::spaces::active()) {
            if !listed.is_empty() && !listed.contains(&active) {
                crate::spaces::add(window, active);
                event_log(&format!("panel was held in Space {listed:?} only; added the Space in use ({active})"));
            }
        }
        panel.setLevel(panel.level());
        panel.setCollectionBehavior(panel.collectionBehavior());
        panel.orderFrontRegardless();
        // The window server applies the order a moment later, so whether the
        // panel landed in the Space in use is checked on a later turn.
        let _: () = unsafe {
            msg_send![self, performSelector: sel!(rsCheckOnScreen), withObject: std::ptr::null::<AnyObject>(), afterDelay: 0.15f64]
        };
    }

    /// 0.15 s after showing: if the panel is open but still not on screen,
    /// add it to the Space in use.
    fn check_on_screen(&self) {
        let panel = &self.ivars().panel;
        let window = panel.windowNumber();
        if !panel.isVisible() || on_screen(window) {
            return;
        }
        let spaces = crate::spaces::of_window(window).unwrap_or_default();
        let Some(active) = crate::spaces::active() else { return };
        crate::spaces::add(window, active);
        event_log(&format!(
            "panel was open but not on screen (in Space {spaces:?}, Space in use {active}); added it there: {}",
            if crate::spaces::of_window(window).unwrap_or_default().contains(&active) { "done" } else { "failed" }
        ));
    }

    /// Spotlight's opening animation, measured from a 60 fps recording over a
    /// black card on macOS 27.2: the field is first visible at about 110% of
    /// its width and 96% of its height, and reaches its resting shape in
    /// about 125 ms with almost no overshoot (0.2%), fading in over about
    /// 75 ms. Purely visual: the field already has focus.
    /// Skipped under Reduce Motion or with RS_ANIM=off.
    fn animate_in(&self) {
        if !self.animate() {
            return;
        }
        let s = self.ivars();
        let layer: Option<Retained<AnyObject>> = unsafe { msg_send![&*s.surface, layer] };
        let Some(layer) = layer else { return };
        let size = s.surface.frame().size;
        const FROM_X: f64 = 1.12;
        const FROM_Y: f64 = 0.95;

        // The layer's anchor is its bottom-left corner, so each scale is paired
        // with a translation on the same curve to keep the centre fixed.
        let spring = |key: &str, from: f64, to: f64| -> Option<Retained<AnyObject>> {
            let class = AnyClass::get(c"CASpringAnimation")?;
            unsafe {
                let a: Retained<AnyObject> = msg_send![class, animationWithKeyPath: &*ns(key)];
                // Damping ratio about 0.76 at about 45 rad/s.
                let _: () = msg_send![&*a, setMass: 1.0f64];
                let _: () = msg_send![&*a, setStiffness: 2000.0f64];
                let _: () = msg_send![&*a, setDamping: 68.0f64];
                let _: () = msg_send![&*a, setFromValue: &*NSNumber::new_f64(from)];
                let _: () = msg_send![&*a, setToValue: &*NSNumber::new_f64(to)];
                let settle: f64 = msg_send![&*a, settlingDuration];
                let _: () = msg_send![&*a, setDuration: settle];
                Some(a)
            }
        };
        let animations = [
            ("rs.sx", spring("transform.scale.x", FROM_X, 1.0)),
            ("rs.sy", spring("transform.scale.y", FROM_Y, 1.0)),
            ("rs.tx", spring("transform.translation.x", size.width * (1.0 - FROM_X) / 2.0, 0.0)),
            ("rs.ty", spring("transform.translation.y", size.height * (1.0 - FROM_Y) / 2.0, 0.0)),
        ];
        for (key, animation) in animations {
            if let Some(animation) = animation {
                let _: () = unsafe { msg_send![&*layer, addAnimation: &*animation, forKey: &*ns(key)] };
            }
        }
        if let Some(class) = AnyClass::get(c"CABasicAnimation") {
            unsafe {
                let fade: Retained<AnyObject> = msg_send![class, animationWithKeyPath: &*ns("opacity")];
                let _: () = msg_send![&*fade, setFromValue: &*NSNumber::new_f64(0.0)];
                let _: () = msg_send![&*fade, setToValue: &*NSNumber::new_f64(1.0)];
                let _: () = msg_send![&*fade, setDuration: 0.075f64];
                let _: () = msg_send![&*layer, addAnimation: &*fade, forKey: &*ns("rs.fade")];
            }
        }
    }

    /// A newer exchange rate arrived: redraw, if the panel is showing a conversion.
    pub fn rates_updated(&self) {
        let s = self.ivars();
        let showing = s.rows.borrow().iter().any(|r| r.id == "convert");
        if s.panel.isVisible() && showing {
            let selected = s.selected.get();
            self.present();
            let len = s.rows.borrow().len();
            if selected < len && selected != 0 {
                s.selected.set(selected);
                self.reload();
                self.update_completion();
            }
        }
    }

    pub fn dismiss(&self) {
        self.cancel_ask();
        let s = self.ivars();
        // Scripts are saved in Settings; the next showing reads them again.
        s.script_list.borrow_mut().take();
        if let Some(timer) = s.card_timer.borrow_mut().take() {
            timer.invalidate();
        }
        self.stop_chrome_wait();
        if s.rows.borrow().iter().any(|r| r.id == "notice:script") {
            scripts::clear_last_failure();
        }
        self.cancel_files();
        // How a brew job ended has been seen once it was on screen.
        if self.showing_brew() {
            s.brew_done.borrow_mut().take();
        }
        // The catalogue and live brew query caches are only held while open.
        s.brew_data.borrow_mut().take();
        s.brew_state.borrow_mut().clear_queries();
        // File results are for this showing only: files appear, move and go.
        s.file_cache.borrow_mut().clear();
        s.mode.set(None);
        let panel = s.panel.clone();
        if panel.isVisible() {
            event_log("hidden: dismissed");
            panel.orderOut(None);

        }
        if let Some(tint) = &self.ivars().tint {
            tint.stop();
        }
        // Icons of files and clipboard items pile up; apps alone never reach this.
        let mut icons = self.ivars().icons.borrow_mut();
        if icons.len() > 400 {
            icons.clear();
        }
    }

    /// Pick the screen under the pointer and fix the panel's top edge on it.
    fn place(&self) {
        let mtm = self.mtm();
        let mouse = NSEvent::mouseLocation();
        let mut chosen = None;
        for screen in NSScreen::screens(mtm).iter() {
            let f = screen.frame();
            if mouse.x >= f.origin.x
                && mouse.x < f.origin.x + f.size.width
                && mouse.y >= f.origin.y
                && mouse.y < f.origin.y + f.size.height
            {
                chosen = Some(screen);
                break;
            }
        }
        let Some(screen) = chosen.or_else(|| NSScreen::mainScreen(mtm)) else { return };
        let f = screen.frame();
        let v = screen.visibleFrame();
        // Spotlight: centred, top edge about 28% down the screen; kept inside the visible area.
        let top = (f.origin.y + f.size.height * (1.0 - 0.28)).min(v.origin.y + v.size.height - 8.0);
        let x = f.origin.x + (f.size.width - PANEL_W) / 2.0 - MARGIN;
        let s = self.ivars();
        let size = s.panel.frame().size;
        s.panel.setFrame_display(
            NSRect::new(NSPoint::new(x.round(), top.round() + MARGIN - size.height), size),
            false,
        );
    }

    /// Size the visible surface for `rows` result rows. Its top edge never
    /// moves; it grows downward inside the fixed window. With `animate`, the
    /// height follows Spotlight's own spring (see `spring_progress`).
    fn layout(&self, rows_height: f64, animate: bool) {
        let s = self.ivars();
        let rows = rows_height > 0.0;
        let list_h = if rows { LIST_PAD_TOP + rows_height + LIST_PAD_BOTTOM } else { 0.0 };
        let h = FIELD_H + list_h;
        s.separator.setHidden(!rows);
        s.scroll.setHidden(!rows);
        s.shown_height.set(rows_height);

        let animate = animate && self.animate();
        if !animate {
            self.stop_spring();
            self.set_height(h);
            return;
        }
        let from = s.surface.frame().size.height;
        s.spring.set(Some((from, h, std::time::Instant::now())));
        if s.spring_timer.borrow().is_none() {
            let timer = unsafe {
                NSTimer::scheduledTimerWithTimeInterval_target_selector_userInfo_repeats(
                    1.0 / 120.0,
                    self,
                    sel!(springTick:),
                    None,
                    true,
                )
            };
            *s.spring_timer.borrow_mut() = Some(timer);
        }
    }

    fn set_height(&self, h: f64) {
        let s = self.ivars();
        // The spring gives fractional heights. Unrounded, the glass and the
        // rows pinned to its top round to different pixels on alternate
        // frames, and the rows shiver by a pixel while the panel grows. Snap
        // to the display's pixel grid so every edge moves in whole pixels.
        let scale = s.panel.backingScaleFactor().max(1.0);
        let h = (h * scale).round() / scale;
        let frame = NSRect::new(NSPoint::new(MARGIN, MARGIN + MAX_H - h), NSSize::new(PANEL_W, h));
        s.shadow.setFrame(frame);
        update_shadow(&s.shadow, PANEL_W, h);
        s.surface.setFrame(frame);
    }

    fn stop_spring(&self) {
        let s = self.ivars();
        s.spring.set(None);
        if let Some(timer) = s.spring_timer.borrow_mut().take() {
            timer.invalidate();
        }
    }

    fn step_spring(&self) {
        let Some((from, to, start)) = self.ivars().spring.get() else {
            self.stop_spring();
            return;
        };
        let t = start.elapsed().as_secs_f64();
        if t >= SPRING_SETTLE {
            self.stop_spring();
            self.set_height(to);
            return;
        }
        let h = from + (to - from) * spring_progress(t);
        self.set_height(h.max(FIELD_H * 0.8));
    }

    // ------------------------------------------------------------ results

    /// Read the configuration and rebuild the catalog with its aliases.
    /// Settings saved a change: read the file now rather than on the next summon.
    pub fn apply_settings(&self) {
        self.reload_config(false);
    }

    /// The configuration in use, for Settings to show.
    pub fn config(&self) -> config::Config {
        self.ivars().config.borrow().clone()
    }

    /// Forget what was learned from use (FR-12).
    pub fn reset_learning(&self) -> std::io::Result<()> {
        let mut usage = self.ivars().usage.borrow_mut();
        *usage = Usage::default();
        store::save(&usage)
    }

    /// The opening and resizing springs: off with `animations = false`,
    /// RS_ANIM=off or Reduce Motion.
    fn animate(&self) -> bool {
        self.ivars().config.borrow().animations
            && env("RS_ANIM", "on") != "off"
            && !NSWorkspace::sharedWorkspace().accessibilityDisplayShouldReduceMotion()
    }

    fn reload_config(&self, first: bool) {
        let s = self.ivars();
        let previous = (!first).then(|| s.config.borrow().clone());
        let loaded = config::load(previous.as_ref());
        *s.config.borrow_mut() = loaded.config;
        s.config_modified.set(loaded.modified);
        if let Some(error) = &loaded.error {
            eprintln!("[rs] config.toml: {error}");
        }
        *s.config_error.borrow_mut() = loaded.error;
        s.plugins.borrow_mut().configure(&s.config.borrow());
        if !s.plugins.borrow().on("ask") {
            self.cancel_ask(); // a tool still answering is stopped with its plugin
        }
        crate::settings::config_changed(&s.config.borrow());
        if let Some(tint) = &s.tint {
            let config = s.config.borrow();
            tint.set_theme(crate::theme::parse(&config.theme), crate::theme::strength(&config.theme_strength));
        }
        let items = self.scan_apps();
        *s.items.borrow_mut() = items;
        self.sync_optional_plugins();
        if s.panel.isVisible() && s.actions.borrow().is_none() {
            self.present_inner(false);
        }
    }

    /// Clear the cached script list (called when Settings saves or deletes a script).
    pub fn invalidate_scripts(&self) {
        let s = self.ivars();
        s.script_list.borrow_mut().take();
        if s.panel.isVisible() && s.actions.borrow().is_none() {
            self.present_inner(false);
        }
    }

    /// The shortcut that opens straight into `mode`: none while its plugin is off.
    pub fn mode_hotkey(&self, mode: Mode) -> String {
        let s = self.ivars();
        if s.plugins.borrow().on(mode.id()) { s.config.borrow().plugin_hotkey(mode.id()) } else { String::new() }
    }

    /// Start or stop what the files and clipboard plugins keep running. Off
    /// leaves no timer, no search, no shortcut and nothing in memory.
    fn sync_optional_plugins(&self) {
        let s = self.ivars();
        let (files_on, clips_on) = {
            let plugins = s.plugins.borrow();
            (plugins.on("files"), plugins.on("clipboard"))
        };
        if !files_on {
            self.cancel_files();
            s.file_cache.borrow_mut().clear();
        }
        if s.plugins.borrow().on("settings") {
            if s.sys_settings.borrow().is_none() && s.sys_settings_rx.borrow().is_none() {
                *s.sys_settings_rx.borrow_mut() = Some(syssettings::build_in_background());
            }
        } else {
            s.sys_settings.borrow_mut().take();
            s.sys_settings_rx.borrow_mut().take();
        }
        if !s.plugins.borrow().on("brew") {
            // The catalogue and its fetch go; an install already running is
            // left to finish, since half an install is worse.
            s.brew_data.borrow_mut().take();
            s.brew_done.borrow_mut().take();
            s.brew_state.borrow_mut().clear_queries();
            brew::cancel_fetch();
        }
        if !s.plugins.borrow().on("scripts") {
            crate::cardwindow::close_all();
            if let Some(timer) = s.card_timer.borrow_mut().take() {
                timer.invalidate();
            }
            s.script_list.borrow_mut().take();
            cards::clear();
            scripts::clear_last_failure();
        }
        if clips_on {
            let config = s.config.borrow();
            clipboard::start(config.clipboard_keep_days(), config.clipboard_ignored_apps());
            if s.clip_timer.borrow().is_none() {
                let timer = unsafe {
                    NSTimer::scheduledTimerWithTimeInterval_target_selector_userInfo_repeats(0.8, self, sel!(clipTick:), None, true)
                };
                // Lets the system fire it together with other wake-ups.
                timer.setTolerance(0.3);
                *s.clip_timer.borrow_mut() = Some(timer);
                eprintln!("[rs] plugin clipboard: recording");
            }
        } else {
            if let Some(timer) = s.clip_timer.borrow_mut().take() {
                timer.invalidate();
                eprintln!("[rs] plugin clipboard: off");
            }
            clipboard::stop();
            s.thumbs.borrow_mut().clear();
        }
        // A mode whose plugin was just switched off falls back to plain search.
        if s.mode.get().is_some_and(|mode| !s.plugins.borrow().on(mode.id())) {
            s.mode.set(None);
        }
        for mode in Mode::ALL {
            if let Err(error) = crate::hotkey::set_mode(mode, &self.mode_hotkey(mode)) {
                eprintln!("[rs] {error}");
            }
        }
        crate::browser::sync(&s.config.borrow());
        let playback = if self.chrome_running() { s.config.borrow().playback_hotkey() } else { String::new() };
        if let Err(error) = crate::hotkey::set_playback(&playback) {
            eprintln!("[rs] {error}");
        }
    }

    fn scan_apps(&self) -> Vec<Item> {
        let s = self.ivars();
        let config = s.config.borrow();
        // With the apps plugin off no folder is read; only Settings is listed.
        let mut items = if s.plugins.borrow().on("apps") { apps::scan(&config.aliases) } else { Vec::new() };
        // This app's own entry opens its settings; launching it again would
        // only start a second copy. It is the host's, so it is always there.
        if let Some(own) = own_bundle() {
            let settings = Item::new(own.clone(), "Rusty Spotlight Settings", launcher_core::Kind::App, vec!["preferences".to_string()]);
            match items.iter_mut().find(|i| i.id == own) {
                Some(item) => *item = settings,
                None => items.push(settings),
            }
        }
        items
    }

    /// The calculation, conversion, question or web address the query asks
    /// for, if a plugin that is switched on wants it.
    fn special_row(&self, query: &str) -> Option<Row> {
        let trimmed = query.trim();
        let asked = plugins::Query { text: trimmed, now: now(), zone: &zone_offset };
        let answer = self.ivars().plugins.borrow_mut().special(&asked)?;
        let kind = match answer.effect {
            plugins::Effect::Ask { tool, question } => return Some(self.ask_row(trimmed, &tool, &question)),
            plugins::Effect::Copy { expression, copy, note } => Kind::Value { expression, copy, note },
            plugins::Effect::Open { url } => Kind::Link { url },
        };
        Some(Row { id: answer.id, title: answer.title, subtitle: answer.subtitle, kind })
    }

    /// [`Self::special_row`], with `@profile` honoured: "@work github.com"
    /// opens the address in that Chrome profile, not the default one.
    fn scoped_special_row(&self, query: &str) -> Option<Row> {
        if query.contains('@') && self.chrome_running() {
            let snap = crate::browser::snapshot();
            if let Ok((cleaned, Some(dir))) = launcher_core::browser::parse_scope(query, &snap.core_profiles()) {
                let Row { id, title, subtitle, kind } = self.special_row(&cleaned)?;
                let kind = match kind {
                    Kind::Link { url } if launcher_core::browser::website_url(&url).as_deref() == Some(url.as_str()) => {
                        Kind::Chrome { profile: dir.clone(), tab: None, url, learn: String::new(), asked: String::new() }
                    }
                    other => return Some(Row { id, title, subtitle, kind: other }),
                };
                let place = profile_label(&snap, &dir);
                let subtitle = Some(subtitle.map_or_else(|| format!("In {place}"), |sub| format!("{sub} · in {place}")));
                return Some(Row { id, title, subtitle, kind });
            }
        }
        self.special_row(query)
    }

    /// Rank for the current query and show the result. After this returns,
    /// `rows` and `selected` describe exactly what is on screen.
    fn present(&self) {
        self.present_inner(true);
    }

    /// `reset` puts the selection on the first row. A late file or clipboard
    /// update passes false and keeps the row that was selected.
    fn present_inner(&self, reset: bool) {
        let s = self.ivars();
        let query = s.query.borrow().clone();
        let abandoned = s.ask.borrow().as_ref().is_some_and(|run| run.query != query.trim());
        if abandoned {
            self.cancel_ask();
        }
        let (kept, kept_tab) = if reset {
            (None, false)
        } else {
            let selected = s.selected.get();
            let rows = s.rows.borrow();
            let row = rows.get(selected);
            let tab = row.is_some_and(|row| matches!(row.kind, Kind::Chrome { tab: Some(_), .. }) || row.id == CLOSED_TAB);
            (row.map(|row| (selected, row.id.clone())), tab)
        };
        let mut rows = self.rows_for(&query);
        let selected = match kept.as_ref() {
            None => 0,
            Some((_, id)) if let Some(index) = rows.iter().position(|row| row.id == *id) => index,
            // The selected tab closed: Return must not land on whatever
            // moved up into its place, so a marker holds it.
            Some((previous, _)) if kept_tab => {
                let at = (*previous).min(rows.len());
                rows.insert(at, hint(CLOSED_TAB, "That tab was closed"));
                at
            }
            Some((previous, _)) => (*previous).min(rows.len().saturating_sub(1)),
        };
        *s.rows.borrow_mut() = rows;
        s.selected.set(selected);
        self.after_rows(kept.as_ref());
    }

    /// The rows for `query` in the current mode, as the panel would list them.
    fn rows_for(&self, query: &str) -> Vec<Row> {
        let s = self.ivars();
        let query = query.to_string();
        let (search_files, clips) = {
            let plugins = s.plugins.borrow();
            (plugins.on("files"), plugins.on("clipboard"))
        };
        let mode = s.mode.get();
        let brew_term = if !s.plugins.borrow().on("brew") {
            None
        } else if mode == Some(Mode::Brew) {
            Some(query.trim().to_string())
        } else if mode.is_none() {
            brew::keyword(&query)
        } else {
            None
        };
        let script = if mode.is_none() && s.plugins.borrow().on("scripts") { scripts::keyword(&query) } else { None };
        let quit = if mode.is_none() && s.plugins.borrow().on("apps") { apps::quit_query(&query) } else { None };
        let rows = if mode == Some(Mode::Chrome) {
            self.cancel_files();
            self.chrome_mode_rows(&query)
        } else if let Some((force, filter)) = quit {
            self.cancel_files();
            quit_rows(force, &filter)
        } else if let Some(filter) = script {
            self.cancel_files();
            self.script_rows(filter)
        } else if let Some(term) = brew_term {
            self.cancel_files();
            if describing() { vec![hint("describe:brew", "Homebrew rows are not listed by --rows")] } else { self.brew_rows(&term) }
        } else if clips && (mode == Some(Mode::Clipboard) || (mode.is_none() && clipboard::keyword_filter(&query).is_some())) {
            self.cancel_files();
            if describing() { vec![hint("describe:clipboard", "Clipboard history is not listed by --rows")] } else { self.clipboard_rows(&query) }
        } else if search_files {
            if mode == Some(Mode::Files) {
                // Opened by the files shortcut: everything typed is the name.
                self.exclusive_files(query.trim(), false)
            } else if let Some((term, folders_only)) = files::keyword(&query) {
                self.exclusive_files(&term, folders_only)
            } else {
                self.app_rows(&query)
            }
        } else {
            self.cancel_files();
            self.app_rows(&query)
        };
        within_budget(self.with_card(rows))
    }

    /// Selection fix-ups once `rows` holds a fresh list.
    fn after_rows(&self, kept: Option<&(usize, String)>) {
        let s = self.ivars();
        // A line of explanation above results (a brew job's progress or banner)
        // is not what Return should land on by default, though the user can
        // arrow up to select it.
        let kept_status = kept.is_some_and(|(_, id)| id == "brew:job" || id == "brew:done");
        if !kept_status {
            let rows = s.rows.borrow();
            let is_banner = |r: &Row| r.id != CLOSED_TAB && matches!(r.kind, Kind::Hint | Kind::BrewJob | Kind::BrewDone { .. });
            if rows.get(s.selected.get()).is_some_and(is_banner) {
                if let Some(first) = rows.iter().position(|r| !is_banner(r)) {
                    s.selected.set(first);
                }
            }
        }
        // A Chrome change held back while the action list was open shows now.
        if s.actions.borrow_mut().take().is_some() {
            crate::wake::signal();
        }
        self.show_rows();
    }

    fn app_rows(&self, query: &str) -> Vec<Row> {
        let s = self.ivars();
        let special = if query.trim().is_empty() { None } else { self.scoped_special_row(query) };
        let mut rows: Vec<Row> = {
            let items = s.items.borrow();
            let usage = s.usage.borrow();
            let running = s.running.borrow();
            let ranked = s.ranker.borrow_mut().rank(query, &items, &usage, now(), MAX_ROWS);
            let apps = ranked.iter().map(|r| {
                let item = &items[r.index];
                // Where an app stands among System Settings results.
                let place = match r.tier {
                    Tier::Alias | Tier::Exact => 0,
                    Tier::Prefix => 20,
                    Tier::Fuzzy => 40,
                };
                let row = Row {
                    id: item.id.clone(),
                    title: item.title.clone(),
                    subtitle: None,
                    kind: Kind::App { running: running.contains(&item.id) },
                };
                (place, row)
            });
            // A script whose alias starts with what was typed stands with
            // the apps whose names do; one found by what it does, with the
            // loose matches.
            let scripts = if query.trim().chars().count() >= 2 && s.plugins.borrow().on("scripts") {
                let typed = query.trim().to_lowercase();
                self.saved_scripts()
                    .into_iter()
                    .filter_map(|saved| {
                        let place = if scripts::alias_starts(&saved.alias, &typed) {
                            20
                        } else if scripts::described_by(&saved, &typed) {
                            40
                        } else {
                            return None;
                        };
                        Some((place, script_row(saved, "")))
                    })
                    .collect()
            } else {
                Vec::new()
            };
            let mut placed: Vec<(u8, Row)> = apps.chain(self.setting_rows(query)).chain(scripts).chain(self.chrome_rows(query)).collect();
            // Stable: apps keep their order, settings theirs, tabs theirs.
            placed.sort_by_key(|(place, _)| *place);
            placed.into_iter().map(|(_, row)| row).collect()
        };
        // The launcher's own entry (Settings) never outranks a real app.
        if let Some(own) = own_bundle() {
            let (mut others, ours): (Vec<Row>, Vec<Row>) = rows.into_iter().partition(|r| r.id != own);
            others.extend(ours);
            rows = others;
        }
        // An empty query shows only the field, as Spotlight does (Q16), unless
        // the configuration file is broken: that is said once, up front (FR-50).
        if query.is_empty() {
            rows.clear();
            if let (Some(error), Some(path)) = (s.config_error.borrow().as_ref(), config::path()) {
                rows.push(Row {
                    id: "notice:config".into(),
                    title: "config.toml has an error; using the last good settings".into(),
                    subtitle: Some(error.lines().next().unwrap_or("").to_string()),
                    kind: Kind::Notice { path: path.to_string_lossy().into_owned() },
                });
            }
            if s.plugins.borrow().on("scripts") {
                if let Some((alias, reason)) = scripts::last_failure() {
                    let log = std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join("Library/Logs/rusty-spotlight/launcher.log"));
                    let kind = match log.filter(|p| p.exists()) {
                        Some(path) => Kind::Notice { path: path.to_string_lossy().into_owned() },
                        None => Kind::Hint,
                    };
                    rows.push(Row {
                        id: "notice:script".into(),
                        title: format!("Script “{alias}” could not run"),
                        subtitle: Some(reason),
                        kind,
                    });
                }
            }
        }
        // The special row leads unless an app is named exactly (FR-22).
        if let Some(special) = special {
            let exact = rows.first().is_some_and(|r| matches!(r.kind, Kind::App { .. }) && fold(&r.title) == fold(query));
            rows.insert(if exact { 1 } else { 0 }, special);
        }
        let trimmed = query.trim();
        // File names sit under the apps, and only when nothing else claimed the query.
        let ambient = s.plugins.borrow().on("files")
            && s.config.borrow().files_ambient()
            && trimmed.chars().count() >= 2
            && rows.iter().all(|row| matches!(row.kind, Kind::App { .. } | Kind::Chrome { .. }));
        if ambient {
            self.want_files(trimmed, false);
            let key = files::cache_key(trimmed, false);
            if let Some(hits) = s.file_cache.borrow().get(&key).filter(|hits| !hits.is_empty()).cloned() {
                let files: Vec<Row> = hits.iter().take(3).map(file_row).collect();
                let room = MAX_ROWS.saturating_sub(files.len());
                // Files never push out a Chrome row.
                let pinned = rows.iter().rposition(is_chrome).map_or(0, |i| i + 1);
                rows.truncate(room.max(pinned));
                rows.extend(files);
            }
        } else {
            self.cancel_files();
        }
        // A saved script's alias typed in full, alone or with words after
        // it, is that script: it leads, and is not listed a second time.
        if trimmed.chars().count() >= 2 && s.plugins.borrow().on("scripts") {
            for saved in self.saved_scripts() {
                if let Some(argument) = scripts::invocation(&saved.alias, trimmed) {
                    let row = script_row(saved, argument);
                    rows.retain(|other| other.id != row.id);
                    rows.insert(0, row);
                }
            }
        }
        // "pause" or "play" for YouTube comes first.
        for row in self.playback_rows(&fold(trimmed)).into_iter().rev() {
            rows.insert(0, row);
        }
        // Nothing at all matched: offer Google, in Chrome.
        if rows.is_empty() && trimmed.chars().count() >= 2 && self.chrome_running() {
            let snap = crate::browser::snapshot();
            if let Ok((cleaned, scope)) = launcher_core::browser::parse_scope(trimmed, &snap.core_profiles()) {
                rows.extend(self.google_row(&cleaned, scope.as_deref()));
            }
        }
        rows
    }

    // ------------------------------------------------------------ scripts

    /// When a script with a card leads the list, its card goes under it.
    /// The card is fetched now if it is not fresh, and the list is presented
    /// again when it arrives; an old one shows meanwhile.
    fn with_card(&self, mut rows: Vec<Row>) -> Vec<Row> {
        let Some(Kind::Script { saved, .. }) = rows.first().map(|row| row.kind.clone()) else { return rows };
        let Some(url) = saved.card.clone() else { return rows };
        if !describing() && cards::want(&url) {
            let s = self.ivars();
            if s.card_timer.borrow().is_none() {
                let timer = unsafe { NSTimer::scheduledTimerWithTimeInterval_target_selector_userInfo_repeats(0.15, self, sel!(cardTick:), None, true) };
                *s.card_timer.borrow_mut() = Some(timer);
            }
        }
        if cards::get(&url).is_some() {
            rows.insert(1, Row { id: format!("card:{}", saved.alias), title: saved.alias.clone(), subtitle: None, kind: Kind::Card { saved } });
        }
        rows
    }

    fn poll_cards(&self) {
        let s = self.ivars();
        // A card's window may have taken the change in first.
        thread_local!(static SEEN: std::cell::Cell<u64> = const { std::cell::Cell::new(0) });
        let (_, waiting) = cards::poll();
        let changed = SEEN.replace(cards::generation()) != cards::generation();
        if !waiting {
            if let Some(timer) = s.card_timer.borrow_mut().take() {
                timer.invalidate();
            }
        }
        if changed && s.panel.isVisible() && s.actions.borrow().is_none() {
            self.present_inner(false);
        }
    }

    fn saved_scripts(&self) -> Vec<scripts::Saved> {
        self.ivars().script_list.borrow_mut().get_or_insert_with(scripts::list).clone()
    }

    /// `script …`: the saved scripts whose alias starts with what follows.
    fn script_rows(&self, filter: &str) -> Vec<Row> {
        let saved = self.saved_scripts();
        let mut rows: Vec<Row> = saved.iter().filter(|s| filter.is_empty() || scripts::alias_starts(&s.alias, filter)).take(MAX_ROWS - 1).cloned().map(|saved| script_row(saved, "")).collect();
        if rows.is_empty() {
            let title = if saved.is_empty() { "No scripts yet" } else { "No script by that name" };
            rows.push(Row {
                id: "script:none".into(),
                title: title.into(),
                subtitle: Some("Write one in Settings › Plugins › Scripts".into()),
                kind: Kind::Hint,
            });
        }
        rows
    }

    // ------------------------------------------------------------ homebrew

    /// Fill the search field with a Homebrew subcommand (respecting Mode::Brew) and re-present.
    fn fill_brew_query(&self, fill: &str) {
        let s = self.ivars();
        let text = if s.mode.get() == Some(Mode::Brew) { fill.to_string() } else { format!("brew {fill}") };
        s.field.setStringValue(&ns(&text));
        if let Some(editor) = s.field.currentEditor() {
            editor.setSelectedRange(objc2_foundation::NSRange::new(ns(&text).length(), 0));
        }
        *s.query.borrow_mut() = text;
        self.present();
    }

    /// Build a row for a catalogue package.
    fn brew_pkg_row(
        p: &launcher_core::brew::Package,
        data: &brew::Catalogue,
        intent: BrewIntent,
        outdated_info: Option<&brew::OutdatedItem>,
    ) -> Row {
        let inst = data.installed_info(p.cask, &p.token);
        let installed = inst.is_some();
        let pinned = inst.is_some_and(|i| i.pinned);
        let install_path = inst.map(|i| i.path.to_string_lossy().into_owned());
        let mut facts = Vec::new();
        if let Some(out) = outdated_info {
            let from = out.installed_versions.last().map(String::as_str).unwrap_or("?");
            facts.push(format!("{from} → {}", out.current_version));
        } else if let Some(i) = inst {
            match i.latest_version() {
                Some(v) => facts.push(format!("Installed {v}")),
                None => facts.push("Installed".to_string()),
            }
        }
        if pinned {
            facts.push("Pinned".to_string());
        }
        if !p.name.is_empty() {
            facts.push(p.token.clone());
        }
        facts.push((if p.cask { "Cask" } else { "Formula" }).to_string());
        if p.installs > 0 && outdated_info.is_none() {
            facts.push(format!("{}/mo", launcher_core::brew::short_count(p.installs)));
        }
        let subtitle = if p.desc.is_empty() {
            facts.join(" · ")
        } else if installed || outdated_info.is_some() {
            format!("{} · {}", facts.join(" · "), p.desc)
        } else {
            format!("{} · {}", p.desc, facts.join(" · "))
        };
        Row {
            id: format!("brew:{}:{}", if p.cask { 'c' } else { 'f' }, p.token),
            title: p.title().to_string(),
            subtitle: Some(subtitle),
            kind: Kind::Brew {
                token: p.token.clone(),
                cask: p.cask,
                installed,
                pinned,
                outdated: outdated_info.is_some(),
                homepage: p.homepage.clone(),
                install_path,
                intent,
            },
        }
    }

    /// Build a row for an installed package (works for both official and third-party tap packages).
    fn brew_installed_row(
        inst: &brew::InstalledPkg,
        data: &brew::Catalogue,
        intent: BrewIntent,
        outdated_info: Option<&brew::OutdatedItem>,
    ) -> Row {
        if let Some(pkg) = data.catalogue_pkg(inst.cask, &inst.token) {
            return Self::brew_pkg_row(pkg, data, intent, outdated_info);
        }
        let mut facts = Vec::new();
        if let Some(out) = outdated_info {
            let from = out.installed_versions.last().map(String::as_str).unwrap_or("?");
            facts.push(format!("{from} → {}", out.current_version));
        } else if let Some(v) = inst.latest_version() {
            facts.push(format!("Installed {v}"));
        } else {
            facts.push("Installed".to_string());
        }
        if inst.pinned {
            facts.push("Pinned".to_string());
        }
        facts.push((if inst.cask { "Cask" } else { "Formula" }).to_string());
        facts.push("Tap".to_string());
        Row {
            id: format!("brew:{}:{}", if inst.cask { 'c' } else { 'f' }, inst.token),
            title: inst.token.clone(),
            subtitle: Some(facts.join(" · ")),
            kind: Kind::Brew {
                token: inst.token.clone(),
                cask: inst.cask,
                installed: true,
                pinned: inst.pinned,
                outdated: outdated_info.is_some(),
                homepage: String::new(),
                install_path: Some(inst.path.to_string_lossy().into_owned()),
                intent,
            },
        }
    }

    /// Convert a discoverable Homebrew subcommand hint into a runnable or navigable row.
    fn brew_hint_row(&self, h: &launcher_core::brew::CommandHint, data: &brew::Catalogue) -> Row {
        use launcher_core::brew::Filter;
        let id = format!("brew:cmd:{}", h.name);
        match h.name {
            "list" => {
                let (formulae, casks) = data.installed_counts();
                let sub = if formulae + casks > 0 {
                    format!("{formulae} formulae · {casks} casks installed — browse, upgrade, or uninstall")
                } else {
                    h.subtitle.to_string()
                };
                Row { id, title: h.title.into(), subtitle: Some(sub), kind: Kind::BrewNav { fill: h.fill.into(), symbol: h.symbol } }
            }
            "outdated" => {
                let sub = match self.ivars().brew_state.borrow().outdated.as_ref() {
                    Some((_, AsyncBrew::Ready(Ok(items)))) if items.is_empty() => "Everything is up to date".to_string(),
                    Some((_, AsyncBrew::Ready(Ok(items)))) => format!("{} updates available", items.len()),
                    _ => h.subtitle.to_string(),
                };
                Row { id, title: h.title.into(), subtitle: Some(sub), kind: Kind::BrewNav { fill: h.fill.into(), symbol: h.symbol } }
            }
            "tap" => {
                let sub = if data.taps.is_empty() {
                    h.subtitle.to_string()
                } else {
                    format!("{} third-party taps — list, add, or remove", data.taps.len())
                };
                Row { id, title: h.title.into(), subtitle: Some(sub), kind: Kind::BrewNav { fill: h.fill.into(), symbol: h.symbol } }
            }
            "upgrade" => Row {
                id,
                title: h.title.into(),
                subtitle: Some(h.subtitle.into()),
                kind: Kind::BrewRun {
                    spec: brew::JobSpec::upgrade_all(Filter::All, false),
                    action_label: "Upgrade",
                    symbol: h.symbol,
                    extra: BrewRunExtra::None,
                },
            },
            "update" => Row {
                id,
                title: h.title.into(),
                subtitle: Some(h.subtitle.into()),
                kind: Kind::BrewRun {
                    spec: brew::JobSpec::update(),
                    action_label: "Update",
                    symbol: h.symbol,
                    extra: BrewRunExtra::None,
                },
            },
            "cleanup" => Row {
                id,
                title: h.title.into(),
                subtitle: Some(h.subtitle.into()),
                kind: Kind::BrewRun {
                    spec: brew::JobSpec::cleanup(None, false),
                    action_label: "Cleanup",
                    symbol: h.symbol,
                    extra: BrewRunExtra::Cleanup,
                },
            },
            "autoremove" => Row {
                id,
                title: h.title.into(),
                subtitle: Some(h.subtitle.into()),
                kind: Kind::BrewRun {
                    spec: brew::JobSpec::autoremove(false),
                    action_label: "Remove",
                    symbol: h.symbol,
                    extra: BrewRunExtra::Autoremove,
                },
            },
            "doctor" => Row {
                id,
                title: h.title.into(),
                subtitle: Some(h.subtitle.into()),
                kind: Kind::BrewRun {
                    spec: brew::JobSpec::doctor(),
                    action_label: "Run",
                    symbol: h.symbol,
                    extra: BrewRunExtra::None,
                },
            },
            "config" => Row {
                id,
                title: h.title.into(),
                subtitle: Some(h.subtitle.into()),
                kind: Kind::BrewRun {
                    spec: brew::JobSpec::config(),
                    action_label: "Show",
                    symbol: h.symbol,
                    extra: BrewRunExtra::None,
                },
            },
            _ => Row {
                id,
                title: h.title.into(),
                subtitle: Some(h.subtitle.into()),
                kind: Kind::BrewNav { fill: h.fill.into(), symbol: h.symbol },
            },
        }
    }

    /// Filter and rank installed packages (including custom taps) for a query.
    fn brew_matching_installed<'a>(
        data: &'a brew::Catalogue,
        query: &str,
        filter: launcher_core::brew::Filter,
        only_pinned: Option<bool>,
    ) -> Vec<&'a brew::InstalledPkg> {
        let mut matches: Vec<(f64, &'a brew::InstalledPkg)> = data
            .installed
            .iter()
            .filter(|i| filter.matches(i.cask))
            .filter(|i| only_pinned.is_none_or(|want| i.pinned == want))
            .filter_map(|i| {
                if query.trim().is_empty() {
                    return Some((0.0, i));
                }
                let (name, desc) = data
                    .catalogue_pkg(i.cask, &i.token)
                    .map(|p| (p.name.as_str(), p.desc.as_str()))
                    .unwrap_or(("", ""));
                launcher_core::brew::score_text(query, &i.token, name, desc).map(|score| (score, i))
            })
            .collect();
        if !query.trim().is_empty() {
            matches.sort_by(|a, b| {
                b.0.partial_cmp(&a.0)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| a.1.token.len().cmp(&b.1.token.len()))
                    .then_with(|| a.1.token.cmp(&b.1.token))
            });
        }
        matches.into_iter().map(|(_, i)| i).collect()
    }

    fn brew_ensure_outdated(&self, greedy: bool) {
        let need_start = {
            let state = self.ivars().brew_state.borrow();
            !matches!(state.outdated.as_ref(), Some((g, _)) if *g == greedy)
        };
        if need_start {
            self.ivars().brew_state.borrow_mut().outdated = Some((greedy, AsyncBrew::Loading(brew::fetch_outdated(greedy))));
            self.arm_brew_timer();
        }
    }

    fn brew_ensure_services(&self) {
        let need_start = matches!(self.ivars().brew_state.borrow().services, AsyncBrew::Idle);
        if need_start {
            self.ivars().brew_state.borrow_mut().services = AsyncBrew::Loading(brew::fetch_services());
            self.arm_brew_timer();
        }
    }

    fn brew_ensure_leaves(&self) {
        let need_start = matches!(self.ivars().brew_state.borrow().leaves, AsyncBrew::Idle);
        if need_start {
            self.ivars().brew_state.borrow_mut().leaves = AsyncBrew::Loading(brew::fetch_leaves());
            self.arm_brew_timer();
        }
    }

    /// The rows of any `brew` query: live job status / output card, then
    /// command results or scrollable package matches.
    fn brew_rows(&self, term: &str) -> Vec<Row> {
        use launcher_core::brew::{COMMAND_HINTS, Command, Filter, ServiceAction, matching_commands, parse_command, search_filtered, valid_spec, valid_tap};
        const SEARCH_LIMIT: usize = 50;

        let s = self.ivars();
        if brew::program().is_none() {
            return vec![Row { id: "brew:none".into(), title: "Homebrew is not installed".into(), subtitle: Some("See brew.sh to install it".into()), kind: Kind::Hint }];
        }
        let mut rows = Vec::new();
        if let Some(job) = s.brew_job.borrow().as_ref() {
            let line = job.last_line();
            let sub = if line.is_empty() {
                format!("{} · Return or ⌘K to cancel", job.spec.display_command())
            } else {
                line
            };
            rows.push(Row { id: "brew:job".into(), title: job.spec.doing_title.clone(), subtitle: Some(sub), kind: Kind::BrewJob });
        } else if let Some(done) = s.brew_done.borrow().as_ref() {
            if done.show_output && !done.output.is_empty() {
                let (height, truncated) = self.brew_output_height(&done.output);
                rows.push(Row {
                    id: "brew:output".into(),
                    title: done.title.clone(),
                    subtitle: None,
                    kind: Kind::BrewOutput {
                        title: done.title.clone(),
                        command: brew::format_command(&done.args),
                        args: done.args.clone(),
                        text: done.output.clone(),
                        height,
                        truncated,
                    },
                });
            } else {
                rows.push(Row {
                    id: "brew:done".into(),
                    title: done.title.clone(),
                    subtitle: Some(done.detail.clone()).filter(|d| !d.is_empty()),
                    kind: Kind::BrewDone {
                        ok: done.ok,
                        args: done.args.clone(),
                        output: done.output.clone(),
                    },
                });
            }
        }

        // Reading the catalogue takes about 10 ms: never before the panel is
        // on screen. `after_show` presents again once it is.
        if s.brew_data.borrow().is_none() && !s.panel.isVisible() {
            return rows;
        }
        if s.brew_data.borrow().is_none() {
            *s.brew_data.borrow_mut() = brew::load();
        }
        let fetching = brew::refresh_if_stale();
        if fetching {
            self.arm_brew_timer();
        }

        let cmd = parse_command(term);
        let data_ref = s.brew_data.borrow();
        let fallback_local;
        let has_catalogue = data_ref.is_some();
        let data: &brew::Catalogue = match data_ref.as_ref() {
            Some(c) => c,
            None => {
                fallback_local = brew::load_local_only();
                &fallback_local
            }
        };

        // Snapshot any cached outdated map for enriching package rows.
        let outdated_map: HashMap<(bool, String), brew::OutdatedItem> = match s.brew_state.borrow().outdated.as_ref() {
            Some((_, AsyncBrew::Ready(Ok(items)))) => {
                items.iter().map(|i| ((i.cask, i.name.clone()), i.clone())).collect()
            }
            _ => HashMap::new(),
        };

        match cmd {
            Command::Home => {
                for h in COMMAND_HINTS.iter().filter(|h| h.on_home) {
                    rows.push(self.brew_hint_row(h, data));
                }
                if !has_catalogue {
                    let (title, detail) = if fetching {
                        ("Fetching the Homebrew catalogue…", "Once a week; local commands above work right away")
                    } else {
                        ("The Homebrew catalogue could not be fetched", "Check the connection; local commands above still work")
                    };
                    rows.push(Row { id: "brew:wait".into(), title: title.into(), subtitle: Some(detail.into()), kind: Kind::Hint });
                } else {
                    for &i in data.popular.iter().take(30) {
                        let p = &data.packages[i];
                        let out = outdated_map.get(&(p.cask, p.token.clone()));
                        rows.push(Self::brew_pkg_row(p, data, BrewIntent::Default, out));
                    }
                }
            }

            Command::Search { query, filter } => {
                // Offer matching brew subcommands at the top when typing a prefix like `unin`, `out`, `serv`.
                if filter == Filter::All && !query.is_empty() {
                    for h in matching_commands(&query, 3) {
                        rows.push(self.brew_hint_row(h, data));
                    }
                }
                // Tap-qualified package typed directly: `brew blackkspydo/tap/rusty-spotlight`
                if valid_spec(&query) && query.contains('/') {
                    let cask = filter == Filter::Cask;
                    let spec = brew::JobSpec::install(&query, &query, cask, &[]);
                    let sub = spec.display_command();
                    rows.push(Row {
                        id: format!("brew:tap-install:{query}"),
                        title: format!("Install {query}"),
                        subtitle: Some(sub),
                        kind: Kind::BrewRun { spec, action_label: "Install", symbol: "arrow.down.circle", extra: BrewRunExtra::None },
                    });
                }

                let mut seen: HashSet<(bool, String)> = HashSet::new();
                // Installed packages from third-party taps that aren't in the official JSON catalogue.
                if !query.is_empty() {
                    for inst in Self::brew_matching_installed(data, &query, filter, None) {
                        if data.catalogue_pkg(inst.cask, &inst.token).is_none() {
                            seen.insert((inst.cask, inst.token.clone()));
                            let out = outdated_map.get(&(inst.cask, inst.token.clone()));
                            rows.push(Self::brew_installed_row(inst, data, BrewIntent::Default, out));
                        }
                    }
                }

                if !has_catalogue {
                    let (title, detail) = if fetching {
                        ("Fetching the Homebrew catalogue…", "Once a week; it takes a few seconds")
                    } else {
                        ("The Homebrew catalogue could not be fetched", "Check the connection; it is tried again after a minute")
                    };
                    rows.push(Row { id: "brew:wait".into(), title: title.into(), subtitle: Some(detail.into()), kind: Kind::Hint });
                } else {
                    let found: Vec<usize> = if query.is_empty() {
                        data.popular.iter().copied().filter(|&i| filter.matches(data.packages[i].cask)).take(SEARCH_LIMIT).collect()
                    } else {
                        search_filtered(&query, &data.packages, filter, SEARCH_LIMIT)
                    };
                    for i in found {
                        let p = &data.packages[i];
                        if seen.insert((p.cask, p.token.clone())) {
                            let out = outdated_map.get(&(p.cask, p.token.clone()));
                            rows.push(Self::brew_pkg_row(p, data, BrewIntent::Default, out));
                        }
                    }
                    if rows.iter().all(|r| matches!(r.kind, Kind::Hint | Kind::BrewJob | Kind::BrewDone { .. } | Kind::BrewOutput { .. })) {
                        rows.push(hint("brew:nothing", "No matching packages"));
                    }
                }
            }

            Command::Install { query, filter, extra_flags } => {
                if valid_spec(&query) && query.contains('/') {
                    let cask = filter == Filter::Cask;
                    let spec = brew::JobSpec::install(&query, &query, cask, &extra_flags);
                    let sub = spec.display_command();
                    rows.push(Row {
                        id: format!("brew:install-spec:{query}"),
                        title: format!("Install {query}"),
                        subtitle: Some(sub),
                        kind: Kind::BrewRun { spec, action_label: "Install", symbol: "arrow.down.circle", extra: BrewRunExtra::None },
                    });
                }
                if !has_catalogue {
                    if rows.iter().all(|r| matches!(r.kind, Kind::Hint | Kind::BrewJob | Kind::BrewDone { .. } | Kind::BrewOutput { .. })) {
                        if valid_spec(&query) {
                            let spec = brew::JobSpec::install(&query, &query, filter == Filter::Cask, &extra_flags);
                            let sub = spec.display_command();
                            rows.push(Row {
                                id: format!("brew:install-direct:{query}"),
                                title: format!("Install {query}"),
                                subtitle: Some(sub),
                                kind: Kind::BrewRun { spec, action_label: "Install", symbol: "arrow.down.circle", extra: BrewRunExtra::None },
                            });
                        } else {
                            rows.push(Row { id: "brew:wait".into(), title: "Fetching the Homebrew catalogue…".into(), subtitle: Some("Type a package name or tap/package to install directly".into()), kind: Kind::Hint });
                        }
                    }
                } else {
                    let found: Vec<usize> = if query.is_empty() {
                        data.popular
                            .iter()
                            .copied()
                            .filter(|&i| filter.matches(data.packages[i].cask) && !data.installed(&data.packages[i]))
                            .take(SEARCH_LIMIT)
                            .collect()
                    } else {
                        search_filtered(&query, &data.packages, filter, SEARCH_LIMIT)
                    };
                    // Show uninstalled matches first, then already-installed matches.
                    for want_installed in [false, true] {
                        for &i in &found {
                            let p = &data.packages[i];
                            if data.installed(p) != want_installed {
                                continue;
                            }
                            let intent = if want_installed { BrewIntent::Default } else { BrewIntent::Install(extra_flags.clone()) };
                            let out = outdated_map.get(&(p.cask, p.token.clone()));
                            rows.push(Self::brew_pkg_row(p, data, intent, out));
                        }
                    }
                    if found.is_empty() {
                        if valid_spec(&query) && !query.contains('/') {
                            let spec = brew::JobSpec::install(&query, &query, filter == Filter::Cask, &extra_flags);
                            let sub = spec.display_command();
                            rows.push(Row {
                                id: format!("brew:install-direct:{query}"),
                                title: format!("Install {query}"),
                                subtitle: Some(format!("{sub} · not in official catalogue")),
                                kind: Kind::BrewRun { spec, action_label: "Install", symbol: "arrow.down.circle", extra: BrewRunExtra::None },
                            });
                        } else if !query.is_empty() && !query.contains('/') {
                            rows.push(hint("brew:nothing", "No matching packages to install"));
                        }
                    }
                }
            }

            Command::Uninstall { query, filter, zap, force } => {
                let matched = Self::brew_matching_installed(data, &query, filter, None);
                if matched.is_empty() {
                    let msg = if query.is_empty() { "No installed packages found" } else { "No matching installed packages" };
                    rows.push(hint("brew:nothing", msg));
                } else {
                    for inst in matched {
                        let out = outdated_map.get(&(inst.cask, inst.token.clone()));
                        rows.push(Self::brew_installed_row(inst, data, BrewIntent::Uninstall { zap, force }, out));
                    }
                }
            }

            Command::Reinstall { query, filter } => {
                let matched = Self::brew_matching_installed(data, &query, filter, None);
                if matched.is_empty() {
                    rows.push(hint("brew:nothing", "No matching installed packages"));
                } else {
                    for inst in matched {
                        let out = outdated_map.get(&(inst.cask, inst.token.clone()));
                        rows.push(Self::brew_installed_row(inst, data, BrewIntent::Reinstall, out));
                    }
                }
            }

            Command::List { query, filter } => {
                let matched = Self::brew_matching_installed(data, &query, filter, None);
                if matched.is_empty() {
                    let msg = if query.is_empty() { "No installed packages found" } else { "No matching installed packages" };
                    rows.push(hint("brew:nothing", msg));
                } else {
                    for inst in matched {
                        let out = outdated_map.get(&(inst.cask, inst.token.clone()));
                        rows.push(Self::brew_installed_row(inst, data, BrewIntent::Default, out));
                    }
                }
            }

            Command::Outdated { query, filter, greedy } => {
                self.brew_ensure_outdated(greedy);
                let state = s.brew_state.borrow();
                match state.outdated.as_ref().map(|(_, st)| st) {
                    Some(AsyncBrew::Ready(Ok(items))) => {
                        let filtered: Vec<&brew::OutdatedItem> = items
                            .iter()
                            .filter(|i| filter.matches(i.cask))
                            .filter(|i| {
                                if query.trim().is_empty() {
                                    true
                                } else {
                                    let (name, desc) = data
                                        .catalogue_pkg(i.cask, &i.name)
                                        .map(|p| (p.name.as_str(), p.desc.as_str()))
                                        .unwrap_or(("", ""));
                                    launcher_core::brew::score_text(&query, &i.name, name, desc).is_some()
                                }
                            })
                            .collect();
                        if filtered.is_empty() {
                            let msg = if query.is_empty() { "Everything is up to date" } else { "No matching outdated packages" };
                            rows.push(hint("brew:uptodate", msg));
                        } else {
                            if query.is_empty() {
                                let spec = brew::JobSpec::upgrade_all(filter, greedy);
                                let sub = format!("{} · {} outdated", spec.display_command(), filtered.len());
                                rows.push(Row {
                                    id: "brew:upgrade-all".into(),
                                    title: format!("Upgrade All Outdated ({})", filtered.len()),
                                    subtitle: Some(sub),
                                    kind: Kind::BrewRun { spec, action_label: "Upgrade All", symbol: "arrow.up.circle.fill", extra: BrewRunExtra::None },
                                });
                            }
                            for item in filtered {
                                let intent = BrewIntent::Upgrade { greedy };
                                if let Some(inst) = data.installed_info(item.cask, &item.name) {
                                    rows.push(Self::brew_installed_row(inst, data, intent, Some(item)));
                                } else {
                                    let from = item.installed_versions.last().map(String::as_str).unwrap_or("?");
                                    let kind_label = if item.cask { "Cask" } else { "Formula" };
                                    let pin_note = if item.pinned { " · Pinned" } else { "" };
                                    rows.push(Row {
                                        id: format!("brew:out:{}:{}", if item.cask { 'c' } else { 'f' }, item.name),
                                        title: item.name.clone(),
                                        subtitle: Some(format!("{from} → {} · {kind_label}{pin_note}", item.current_version)),
                                        kind: Kind::Brew {
                                            token: item.name.clone(),
                                            cask: item.cask,
                                            installed: true,
                                            pinned: item.pinned,
                                            outdated: true,
                                            homepage: data.catalogue_pkg(item.cask, &item.name).map(|p| p.homepage.clone()).unwrap_or_default(),
                                            install_path: None,
                                            intent,
                                        },
                                    });
                                }
                            }
                        }
                    }
                    Some(AsyncBrew::Ready(Err(err))) => {
                        rows.push(Row { id: "brew:err".into(), title: "Could not check outdated packages".into(), subtitle: Some(err.clone()), kind: Kind::Hint });
                    }
                    _ => {
                        rows.push(Row { id: "brew:wait".into(), title: "Checking outdated packages…".into(), subtitle: Some("Running brew outdated --json=v2".into()), kind: Kind::Hint });
                    }
                }
            }

            Command::Upgrade { query, filter, greedy } => {
                self.brew_ensure_outdated(greedy);
                if query.is_empty() {
                    let spec = brew::JobSpec::upgrade_all(filter, greedy);
                    let state = s.brew_state.borrow();
                    let sub = match state.outdated.as_ref().map(|(_, st)| st) {
                        Some(AsyncBrew::Ready(Ok(items))) => {
                            let n = items.iter().filter(|i| filter.matches(i.cask)).count();
                            if n == 0 {
                                format!("{} · everything looks up to date", spec.display_command())
                            } else {
                                format!("{} · {n} outdated", spec.display_command())
                            }
                        }
                        _ => format!("{} · checking outdated packages…", spec.display_command()),
                    };
                    rows.push(Row {
                        id: "brew:upgrade-all".into(),
                        title: "Upgrade All Packages".into(),
                        subtitle: Some(sub),
                        kind: Kind::BrewRun { spec, action_label: "Upgrade All", symbol: "arrow.up.circle.fill", extra: BrewRunExtra::None },
                    });
                    if let Some((_, AsyncBrew::Ready(Ok(items)))) = state.outdated.as_ref() {
                        for item in items.iter().filter(|i| filter.matches(i.cask)) {
                            let intent = BrewIntent::Upgrade { greedy };
                            if let Some(inst) = data.installed_info(item.cask, &item.name) {
                                rows.push(Self::brew_installed_row(inst, data, intent, Some(item)));
                            }
                        }
                    }
                } else {
                    let matched = Self::brew_matching_installed(data, &query, filter, None);
                    if matched.is_empty() {
                        rows.push(hint("brew:nothing", "No matching installed packages to upgrade"));
                    } else {
                        for inst in matched {
                            let out = outdated_map.get(&(inst.cask, inst.token.clone()));
                            rows.push(Self::brew_installed_row(inst, data, BrewIntent::Upgrade { greedy }, out));
                        }
                    }
                }
            }

            Command::Update => {
                let spec = brew::JobSpec::update();
                rows.push(Row {
                    id: "brew:cmd:update".into(),
                    title: "Update Homebrew".into(),
                    subtitle: Some("brew update · fetch latest formulae, casks, and refresh catalogue".into()),
                    kind: Kind::BrewRun { spec, action_label: "Update", symbol: "arrow.triangle.2.circlepath", extra: BrewRunExtra::None },
                });
                rows.push(Row {
                    id: "brew:cmd:outdated".into(),
                    title: "Check Outdated Packages".into(),
                    subtitle: Some("brew outdated · see what has updates available".into()),
                    kind: Kind::BrewNav { fill: "outdated".into(), symbol: "arrow.up.circle" },
                });
            }

            Command::Info { query, filter } => {
                let mut seen: HashSet<(bool, String)> = HashSet::new();
                for inst in Self::brew_matching_installed(data, &query, filter, None) {
                    if seen.insert((inst.cask, inst.token.clone())) {
                        let out = outdated_map.get(&(inst.cask, inst.token.clone()));
                        rows.push(Self::brew_installed_row(inst, data, BrewIntent::Info, out));
                    }
                }
                if !query.is_empty() && has_catalogue {
                    for i in search_filtered(&query, &data.packages, filter, SEARCH_LIMIT) {
                        let p = &data.packages[i];
                        if seen.insert((p.cask, p.token.clone())) {
                            let out = outdated_map.get(&(p.cask, p.token.clone()));
                            rows.push(Self::brew_pkg_row(p, data, BrewIntent::Info, out));
                        }
                    }
                }
                if seen.is_empty() {
                    if valid_spec(&query) {
                        let spec = brew::JobSpec::info(&query, &query, filter == Filter::Cask);
                        let sub = spec.display_command();
                        rows.push(Row {
                            id: format!("brew:info-direct:{query}"),
                            title: format!("Info for {query}"),
                            subtitle: Some(sub),
                            kind: Kind::BrewRun { spec, action_label: "Info", symbol: "info.circle", extra: BrewRunExtra::None },
                        });
                    } else {
                        rows.push(hint("brew:nothing", "Type a package name to inspect its info"));
                    }
                }
            }

            Command::Services { action, query } => {
                self.brew_ensure_services();
                if action == Some(ServiceAction::Cleanup) {
                    let spec = brew::JobSpec::service(ServiceAction::Cleanup, None);
                    rows.push(Row {
                        id: "brew:service:cleanup".into(),
                        title: "Clean up unused Homebrew services".into(),
                        subtitle: Some(spec.display_command()),
                        kind: Kind::BrewRun { spec, action_label: "Cleanup", symbol: "sparkles", extra: BrewRunExtra::None },
                    });
                }
                let state = s.brew_state.borrow();
                match &state.services {
                    AsyncBrew::Ready(Ok(items)) => {
                        let filtered: Vec<&brew::ServiceItem> = items
                            .iter()
                            .filter(|svc| {
                                query.trim().is_empty()
                                    || launcher_core::brew::score_text(&query, &svc.name, "", &svc.status).is_some()
                            })
                            .collect();
                        if filtered.is_empty() {
                            let msg = if items.is_empty() {
                                "No Homebrew services installed"
                            } else {
                                "No matching Homebrew services"
                            };
                            rows.push(Row {
                                id: "brew:services:none".into(),
                                title: msg.into(),
                                subtitle: items.is_empty().then(|| "Install a service formula such as postgresql or redis".into()),
                                kind: Kind::Hint,
                            });
                        } else {
                            for svc in filtered {
                                let running = svc.is_running();
                                let act = action.unwrap_or(if running { ServiceAction::Stop } else { ServiceAction::Start });
                                let spec = brew::JobSpec::service(act, Some(&svc.name));
                                let mut parts = vec![format!("Status: {}", if svc.status.is_empty() { "stopped" } else { &svc.status })];
                                if let Some(user) = &svc.user
                                    && !user.is_empty()
                                {
                                    parts.push(format!("user: {user}"));
                                }
                                parts.push(spec.display_command());
                                let symbol = if running {
                                    "play.circle.fill"
                                } else if svc.status == "error" {
                                    "exclamationmark.circle"
                                } else {
                                    "stop.circle"
                                };
                                rows.push(Row {
                                    id: format!("brew:svc:{}", svc.name),
                                    title: svc.name.clone(),
                                    subtitle: Some(parts.join(" · ")),
                                    kind: Kind::BrewRun {
                                        spec,
                                        action_label: act.label(),
                                        symbol,
                                        extra: BrewRunExtra::Service {
                                            name: svc.name.clone(),
                                            running,
                                            plist: svc.file.clone(),
                                        },
                                    },
                                });
                            }
                        }
                    }
                    AsyncBrew::Ready(Err(err)) => {
                        rows.push(Row { id: "brew:err".into(), title: "Could not list Homebrew services".into(), subtitle: Some(err.clone()), kind: Kind::Hint });
                    }
                    _ => {
                        rows.push(Row { id: "brew:wait".into(), title: "Loading Homebrew services…".into(), subtitle: Some("Running brew services list".into()), kind: Kind::Hint });
                    }
                }
            }

            Command::Tap { query } => {
                let q = query.trim();
                let already = data.taps.iter().any(|t| t.name.eq_ignore_ascii_case(q));
                if !q.is_empty() && valid_tap(q) && !already {
                    let spec = brew::JobSpec::tap(q, false);
                    let sub = spec.display_command();
                    rows.push(Row {
                        id: format!("brew:tap-add:{q}"),
                        title: format!("Tap {q}"),
                        subtitle: Some(sub),
                        kind: Kind::BrewRun { spec, action_label: "Tap", symbol: "plus.circle", extra: BrewRunExtra::None },
                    });
                }
                for tap in &data.taps {
                    if !q.is_empty() && !tap.name.to_ascii_lowercase().contains(&q.to_ascii_lowercase()) {
                        continue;
                    }
                    let spec = brew::JobSpec::tap(&tap.name, true);
                    rows.push(Row {
                        id: format!("brew:tap:{}", tap.name),
                        title: tap.name.clone(),
                        subtitle: Some(format!("Installed tap · {}", tap.url)),
                        kind: Kind::BrewRun {
                            spec,
                            action_label: "Untap",
                            symbol: "tray.and.arrow.down",
                            extra: BrewRunExtra::Tap {
                                url: tap.url.clone(),
                                path: tap.path.to_string_lossy().into_owned(),
                            },
                        },
                    });
                }
                if rows.iter().all(|r| matches!(r.kind, Kind::Hint | Kind::BrewJob | Kind::BrewDone { .. } | Kind::BrewOutput { .. })) {
                    rows.push(Row {
                        id: "brew:tap:none".into(),
                        title: "No third-party taps installed".into(),
                        subtitle: Some("Type “brew tap user/repo” to add one".into()),
                        kind: Kind::Hint,
                    });
                }
            }

            Command::Untap { query } => {
                let q = query.trim().to_ascii_lowercase();
                for tap in &data.taps {
                    if !q.is_empty() && !tap.name.to_ascii_lowercase().contains(&q) {
                        continue;
                    }
                    let spec = brew::JobSpec::tap(&tap.name, true);
                    rows.push(Row {
                        id: format!("brew:untap:{}", tap.name),
                        title: tap.name.clone(),
                        subtitle: Some(spec.display_command()),
                        kind: Kind::BrewRun {
                            spec,
                            action_label: "Untap",
                            symbol: "trash",
                            extra: BrewRunExtra::Tap {
                                url: tap.url.clone(),
                                path: tap.path.to_string_lossy().into_owned(),
                            },
                        },
                    });
                }
                if rows.iter().all(|r| matches!(r.kind, Kind::Hint | Kind::BrewJob | Kind::BrewDone { .. } | Kind::BrewOutput { .. })) {
                    rows.push(hint("brew:nothing", "No matching taps to remove"));
                }
            }

            Command::Pin { query } => {
                let matched = Self::brew_matching_installed(data, &query, Filter::Formula, Some(false));
                if matched.is_empty() {
                    rows.push(hint("brew:nothing", "No matching unpinned formulae"));
                } else {
                    for inst in matched {
                        let out = outdated_map.get(&(false, inst.token.clone()));
                        rows.push(Self::brew_installed_row(inst, data, BrewIntent::Pin, out));
                    }
                }
            }

            Command::Unpin { query } => {
                let matched = Self::brew_matching_installed(data, &query, Filter::Formula, Some(true));
                if matched.is_empty() {
                    rows.push(hint("brew:nothing", "No pinned formulae"));
                } else {
                    for inst in matched {
                        let out = outdated_map.get(&(false, inst.token.clone()));
                        rows.push(Self::brew_installed_row(inst, data, BrewIntent::Unpin, out));
                    }
                }
            }

            Command::Leaves { query } => {
                self.brew_ensure_leaves();
                let state = s.brew_state.borrow();
                match &state.leaves {
                    AsyncBrew::Ready(Ok(leaves)) => {
                        for leaf in leaves {
                            let short = leaf.rsplit('/').next().unwrap_or(leaf);
                            let (name, desc) = data
                                .catalogue_pkg(false, short)
                                .map(|p| (p.name.as_str(), p.desc.as_str()))
                                .unwrap_or(("", ""));
                            if !query.trim().is_empty() && launcher_core::brew::score_text(&query, leaf, name, desc).is_none() {
                                continue;
                            }
                            let out = outdated_map.get(&(false, short.to_string()));
                            if let Some(inst) = data.installed_info(false, short) {
                                rows.push(Self::brew_installed_row(inst, data, BrewIntent::Default, out));
                            } else {
                                rows.push(Row {
                                    id: format!("brew:leaf:{leaf}"),
                                    title: leaf.clone(),
                                    subtitle: Some("Top-level formula".into()),
                                    kind: Kind::Brew {
                                        token: leaf.clone(),
                                        cask: false,
                                        installed: true,
                                        pinned: data.is_pinned(short),
                                        outdated: out.is_some(),
                                        homepage: String::new(),
                                        install_path: None,
                                        intent: BrewIntent::Default,
                                    },
                                });
                            }
                        }
                        if rows.iter().all(|r| matches!(r.kind, Kind::Hint | Kind::BrewJob | Kind::BrewDone { .. } | Kind::BrewOutput { .. })) {
                            rows.push(hint("brew:nothing", "No matching top-level formulae"));
                        }
                    }
                    AsyncBrew::Ready(Err(err)) => {
                        rows.push(Row { id: "brew:err".into(), title: "Could not list leaves".into(), subtitle: Some(err.clone()), kind: Kind::Hint });
                    }
                    _ => {
                        rows.push(Row { id: "brew:wait".into(), title: "Loading top-level formulae…".into(), subtitle: Some("Running brew leaves".into()), kind: Kind::Hint });
                    }
                }
            }

            Command::Cleanup { query, dry_run } => {
                if query.is_empty() {
                    let spec = brew::JobSpec::cleanup(None, dry_run);
                    let title = if dry_run { "Preview Homebrew Cleanup (Dry Run)" } else { "Clean Up Homebrew Cache & Old Versions" };
                    let sub = format!("{} · press ⌘K for dry run or Terminal", spec.display_command());
                    rows.push(Row {
                        id: "brew:cleanup:all".into(),
                        title: title.into(),
                        subtitle: Some(sub),
                        kind: Kind::BrewRun {
                            spec,
                            action_label: if dry_run { "Preview" } else { "Cleanup" },
                            symbol: "sparkles",
                            extra: BrewRunExtra::Cleanup,
                        },
                    });
                } else {
                    for inst in Self::brew_matching_installed(data, &query, Filter::All, None) {
                        let out = outdated_map.get(&(inst.cask, inst.token.clone()));
                        rows.push(Self::brew_installed_row(inst, data, BrewIntent::Cleanup { dry_run }, out));
                    }
                    if rows.iter().all(|r| matches!(r.kind, Kind::Hint | Kind::BrewJob | Kind::BrewDone { .. } | Kind::BrewOutput { .. })) {
                        rows.push(hint("brew:nothing", "No matching installed packages"));
                    }
                }
            }

            Command::Autoremove { dry_run } => {
                let spec = brew::JobSpec::autoremove(dry_run);
                let title = if dry_run { "Preview Autoremove (Dry Run)" } else { "Autoremove Unused Dependencies" };
                let sub = format!("{} · press ⌘K for dry run or Terminal", spec.display_command());
                rows.push(Row {
                    id: "brew:autoremove".into(),
                    title: title.into(),
                    subtitle: Some(sub),
                    kind: Kind::BrewRun {
                        spec,
                        action_label: if dry_run { "Preview" } else { "Remove" },
                        symbol: "minus.circle",
                        extra: BrewRunExtra::Autoremove,
                    },
                });
            }

            Command::Doctor => {
                let spec = brew::JobSpec::doctor();
                rows.push(Row {
                    id: "brew:doctor".into(),
                    title: "Run Homebrew Doctor".into(),
                    subtitle: Some("brew doctor · diagnose potential issues with your setup".into()),
                    kind: Kind::BrewRun { spec, action_label: "Run", symbol: "stethoscope", extra: BrewRunExtra::None },
                });
            }

            Command::Deps { query } => {
                let mut seen: HashSet<(bool, String)> = HashSet::new();
                for inst in Self::brew_matching_installed(data, &query, Filter::All, None) {
                    if seen.insert((inst.cask, inst.token.clone())) {
                        let out = outdated_map.get(&(inst.cask, inst.token.clone()));
                        rows.push(Self::brew_installed_row(inst, data, BrewIntent::Deps, out));
                    }
                }
                if !query.is_empty() && has_catalogue {
                    for i in search_filtered(&query, &data.packages, Filter::All, SEARCH_LIMIT) {
                        let p = &data.packages[i];
                        if seen.insert((p.cask, p.token.clone())) {
                            let out = outdated_map.get(&(p.cask, p.token.clone()));
                            rows.push(Self::brew_pkg_row(p, data, BrewIntent::Deps, out));
                        }
                    }
                }
                if seen.is_empty() {
                    rows.push(hint("brew:nothing", "Type a package name to inspect its dependencies"));
                }
            }

            Command::Uses { query } => {
                let matched = Self::brew_matching_installed(data, &query, Filter::Formula, None);
                if matched.is_empty() {
                    rows.push(hint("brew:nothing", "No matching installed formulae"));
                } else {
                    for inst in matched {
                        let out = outdated_map.get(&(false, inst.token.clone()));
                        rows.push(Self::brew_installed_row(inst, data, BrewIntent::Uses, out));
                    }
                }
            }

            Command::Config => {
                let spec = brew::JobSpec::config();
                rows.push(Row {
                    id: "brew:config".into(),
                    title: "Show Homebrew Configuration".into(),
                    subtitle: Some("brew config · print system and Homebrew paths & versions".into()),
                    kind: Kind::BrewRun { spec, action_label: "Show", symbol: "wrench.and.screwdriver", extra: BrewRunExtra::None },
                });
            }

            Command::Passthrough { args } => {
                let spec = brew::JobSpec::passthrough(args);
                let cmd_str = spec.display_command();
                rows.push(Row {
                    id: format!("brew:run:{cmd_str}"),
                    title: format!("Run “{cmd_str}”"),
                    subtitle: Some("Return runs here and shows output · ⌘K to run in Terminal".into()),
                    kind: Kind::BrewRun { spec, action_label: "Run", symbol: "terminal", extra: BrewRunExtra::None },
                });
            }
        }
        rows
    }

    fn arm_brew_timer(&self) {
        let s = self.ivars();
        if s.brew_timer.borrow().is_none() {
            let timer = unsafe {
                NSTimer::scheduledTimerWithTimeInterval_target_selector_userInfo_repeats(0.25, self, sel!(brewTick:), None, true)
            };
            *s.brew_timer.borrow_mut() = Some(timer);
        }
    }

    /// Whether the panel is showing a brew search right now.
    fn showing_brew(&self) -> bool {
        let s = self.ivars();
        s.panel.isVisible() && s.actions.borrow().is_none() && s.rows.borrow().iter().any(|r| r.id.starts_with("brew:"))
    }

    /// Start any brew command. One job at a time.
    fn start_brew(&self, spec: brew::JobSpec) {
        let s = self.ivars();
        if s.brew_job.borrow().is_some() {
            // A job is already running: jump back to its progress row at the top so the user sees it.
            s.selected.set(0);
            self.reload();
            self.update_completion();
            return;
        }
        s.brew_done.borrow_mut().take();
        s.brew_state.borrow_mut().last_job_line.clear();
        let cmd_str = spec.display_command();
        let fail_title = spec.fail_title.clone();
        let args = spec.args.clone();
        match brew::start(spec) {
            Ok(job) => {
                event_log(&format!("brew: {cmd_str}"));
                *s.brew_job.borrow_mut() = Some(job);
                self.arm_brew_timer();
            }
            Err(e) => {
                *s.brew_done.borrow_mut() = Some(BrewDone {
                    ok: false,
                    title: fail_title,
                    detail: e,
                    args,
                    output: String::new(),
                    show_output: false,
                });
            }
        }
        // Always scroll to and highlight row 0 (`brew:job` or error `brew:done`)
        // so starting a command from further down the list gives immediate feedback.
        self.present_inner(true);
        if s.rows.borrow().first().is_some_and(|r| r.id == "brew:job" || r.id == "brew:done") {
            s.selected.set(0);
            self.reload();
            self.update_completion();
        }
    }

    /// Called by the brew timer: follow a job's output, finish async queries,
    /// and show the catalogue once it has been fetched.
    fn poll_brew(&self) {
        let s = self.ivars();
        let mut repaint = false;
        let mut focus_top = false;

        let ended = s.brew_job.borrow().as_ref().and_then(|job| {
            job.finished().map(|ok| {
                (
                    ok,
                    job.spec.clone(),
                    job.last_line(),
                    job.output(),
                    job.needs_sudo(),
                    job.was_cancelled(),
                )
            })
        });
        if let Some((ok, spec, last, output, needs_sudo, cancelled)) = ended {
            s.brew_job.borrow_mut().take();
            let cmd_str = spec.display_command();
            event_log(&format!("brew: {cmd_str}: {}", if cancelled { "cancelled" } else if ok { "done" } else { "failed" }));

            let outcome = if cancelled {
                BrewDone {
                    ok: false,
                    title: format!("Cancelled “{cmd_str}”"),
                    detail: "Stopped by user".into(),
                    args: spec.args.clone(),
                    output,
                    show_output: false,
                }
            } else if ok {
                let show_output = spec.show_output && !output.trim().is_empty();
                let detail = if !output.trim().is_empty() && !show_output {
                    "Done · Return to inspect output".into()
                } else {
                    "Done · Return to dismiss".into()
                };
                BrewDone {
                    ok: true,
                    title: spec.done_title.clone(),
                    detail,
                    args: spec.args.clone(),
                    output,
                    show_output,
                }
            } else {
                let detail = if needs_sudo {
                    format!("Password required — Return to run “{cmd_str}” in Terminal")
                } else if !last.is_empty() {
                    format!("{last} · Return for Terminal")
                } else {
                    format!("Return to run “{cmd_str}” in Terminal")
                };
                BrewDone {
                    ok: false,
                    title: spec.fail_title.clone(),
                    detail,
                    args: spec.args.clone(),
                    output,
                    show_output: spec.show_output && !needs_sudo,
                }
            };
            focus_top = outcome.show_output || !outcome.ok || s.selected.get() == 0;
            *s.brew_done.borrow_mut() = Some(outcome);

            if let Some(data) = s.brew_data.borrow_mut().as_mut() {
                data.rescan();
            }
            {
                let mut st = s.brew_state.borrow_mut();
                st.last_job_line.clear();
                if spec.invalidates_outdated {
                    st.outdated = None;
                }
                if spec.invalidates_services {
                    st.services = AsyncBrew::Idle;
                }
                st.leaves = AsyncBrew::Idle;
            }
            if ok && spec.refresh_catalogue {
                brew::force_refresh();
            }
            repaint = true;
        } else if let Some(job) = s.brew_job.borrow().as_ref() {
            let line = job.last_line();
            let mut st = s.brew_state.borrow_mut();
            if line != st.last_job_line {
                st.last_job_line = line;
                repaint = true;
            }
        }

        if s.brew_state.borrow_mut().poll() {
            repaint = true;
        }

        let waiting_for_index = s.brew_data.borrow().is_none();
        let building = brew::building();
        if waiting_for_index && !building {
            repaint = true; // fetched, or failed: either way the rows change
        }
        if !building
            && s.brew_job.borrow().is_none()
            && !s.brew_state.borrow().has_pending_query()
            && let Some(timer) = s.brew_timer.borrow_mut().take()
        {
            timer.invalidate();
        }
        if repaint && self.showing_brew() {
            if focus_top {
                self.present_inner(true);
                if s.rows.borrow().first().is_some_and(|r| matches!(r.id.as_str(), "brew:done" | "brew:output")) {
                    s.selected.set(0);
                    self.reload();
                    self.update_completion();
                }
            } else {
                let visible = s.scroll.documentVisibleRect();
                let browsing = !s.table.rowsInRect(visible).contains(s.selected.get());
                self.present_inner(false);
                // Don't yank a manually scrolled list back while a job prints progress.
                if browsing {
                    s.table.scrollPoint(visible.origin);
                }
            }
        }
    }

    /// System Settings matches, each with where it stands among apps: a pane
    /// named exactly comes after apps named exactly and before the rest.
    fn setting_rows(&self, query: &str) -> Vec<(u8, Row)> {
        use launcher_core::settings::{Strength, search};
        let s = self.ivars();
        if query.trim().is_empty() || !s.plugins.borrow().on("settings") {
            return Vec::new();
        }
        let arrived = s.sys_settings_rx.borrow().as_ref().and_then(|rx| rx.try_recv().ok());
        if let Some(list) = arrived {
            *s.sys_settings.borrow_mut() = Some(list);
            s.sys_settings_rx.borrow_mut().take();
        }
        let list = s.sys_settings.borrow();
        let Some(list) = list.as_ref() else { return Vec::new() };
        search(query, list, 4)
            .into_iter()
            .map(|(i, strength)| {
                let setting = &list[i];
                let place = match strength {
                    Strength::Exact => 10,
                    Strength::Prefix | Strength::Word => 30,
                    Strength::Keyword => 50,
                };
                let subtitle = if setting.is_pane() { "System Settings".to_string() } else { format!("System Settings › {}", setting.pane) };
                (place, Row { id: setting.url.clone(), title: setting.title.clone(), subtitle: Some(subtitle), kind: Kind::Setting { url: setting.url.clone(), icon: setting.icon.clone() } })
            })
            .collect()
    }

    /// Open Chrome tabs and bookmark-bar links for `query`, with where each
    /// stands among apps and settings: an exact match just under an app
    /// named exactly, a prefix under app prefixes, and so on. Up to
    /// [`CHROME_ROWS`]; the list scrolls to reach them all.
    fn chrome_rows(&self, query: &str) -> Vec<(u8, Row)> {
        use launcher_core::browser::{Band, SearchOptions, parse_scope, search};
        let s = self.ivars();
        if query.trim().chars().count() < 2 || !self.chrome_running() {
            return Vec::new();
        }
        let snap = crate::browser::snapshot();
        let profiles = snap.core_profiles();
        let Ok((cleaned, scope)) = parse_scope(query, &profiles) else { return Vec::new() };
        if cleaned.trim().chars().count() < 2 {
            return Vec::new();
        }
        let options = SearchOptions { scope: scope.as_deref(), hide_open_bookmarks: true, limit: CHROME_ROWS };
        let hits = search(&cleaned, &snap.entries, &profiles, &s.usage.borrow(), now(), &options);
        let asked = fold(&cleaned);
        // Two letters inside a long title are noise next to apps.
        let loose_ok = asked.chars().count() >= 3;
        hits.into_iter()
            .filter(|hit| loose_ok || matches!(hit.band, Band::Exact | Band::Prefix))
            .map(|hit| {
                let place = match hit.band {
                    // Two letters naming a page exactly still says little.
                    Band::Exact if loose_ok => 5,
                    Band::Exact | Band::Prefix => 25,
                    Band::Substring => 35,
                    Band::Typo => 55,
                };
                (place, chrome_row(&snap, &snap.entries[hit.index], &asked))
            })
            .collect()
    }

    fn chrome_running(&self) -> bool {
        self.ivars().plugins.borrow().on("chrome") && crate::browser::running()
    }

    /// Control-Shift-Space: tabs and bookmarks only. Nothing typed lists the
    /// open tabs, profile by profile; anything typed searches with no length
    /// minimum, and a Google row comes last.
    fn chrome_mode_rows(&self, query: &str) -> Vec<Row> {
        use launcher_core::browser::{EntryKind, ScopeError, SearchOptions, parse_scope, search};
        if !self.chrome_running() {
            return vec![hint("chrome:off", "Chrome tabs are off: turn on the Chrome plugin in Settings")];
        }
        let snap = crate::browser::snapshot();
        let profiles = snap.core_profiles();
        let (cleaned, scope) = match parse_scope(query, &profiles) {
            Ok(parsed) => parsed,
            Err(ScopeError::Unknown(word)) => return vec![hint("chrome:scope", &format!("No Chrome profile is called {word}"))],
            Err(ScopeError::Ambiguous(word)) => return vec![hint("chrome:scope", &format!("{word} names more than one profile: use its folder, such as @Profile-2"))],
        };
        let asked = fold(&cleaned);
        let mut rows: Vec<Row> = self.playback_rows(&asked);
        if asked.is_empty() {
            let name = |dir: &str| snap.profiles.iter().find(|p| p.dir == dir).map_or(dir.to_string(), |p| p.name.clone());
            let mut tabs: Vec<&launcher_core::browser::Entry> =
                snap.entries.iter().filter(|e| e.kind == EntryKind::Tab && scope.as_deref().is_none_or(|d| e.profile == d)).collect();
            tabs.sort_by_cached_key(|e| (name(&e.profile), e.profile.clone()));
            rows.extend(tabs.into_iter().take(CHROME_MODE_ROWS).map(|e| chrome_row(&snap, e, "")));
            if rows.is_empty() {
                rows.push(hint("chrome:none", "No open tabs: is the Rusty Spotlight extension on in Chrome?"));
            }
            return rows;
        }
        let options = SearchOptions { scope: scope.as_deref(), hide_open_bookmarks: true, limit: CHROME_MODE_ROWS };
        let hits = search(&cleaned, &snap.entries, &profiles, &self.ivars().usage.borrow(), now(), &options);
        rows.extend(hits.iter().map(|hit| chrome_row(&snap, &snap.entries[hit.index], &asked)));
        rows.extend(self.google_row(&cleaned, scope.as_deref()));
        rows
    }

    /// "Search Google for …", in the `@profile` named or the default one.
    fn google_row(&self, cleaned: &str, scope: Option<&str>) -> Option<Row> {
        let text = cleaned.trim();
        if text.is_empty() || !self.chrome_running() {
            return None;
        }
        let dir = match scope {
            Some(dir) => dir.to_string(),
            None => self.default_chrome_profile()?,
        };
        let profile = profile_label(&crate::browser::snapshot(), &dir);
        Some(Row {
            id: "chrome:google".into(),
            title: format!("Search Google for “{text}”"),
            subtitle: Some(format!("Google · {profile}")),
            kind: Kind::Chrome { profile: dir, tab: None, url: launcher_core::browser::google_url(text), learn: String::new(), asked: String::new() },
        })
    }

    /// "pause" and "play" (or "resume"), alone or with "youtube".
    fn playback_rows(&self, asked: &str) -> Vec<Row> {
        use crate::browser::Playback;
        if !self.chrome_running() {
            return Vec::new();
        }
        let word = asked.trim_start_matches("youtube ").trim_end_matches(" youtube");
        let (what, title, symbol) = match word {
            "pause" => (Playback::Pause, "Pause YouTube", "pause.fill"),
            "play" | "resume" => (Playback::Resume, "Resume YouTube", "play.fill"),
            _ => return Vec::new(),
        };
        let shortcut = crate::hotkey::playback_current().map(|s| format!("Every profile · {}", s.name)).unwrap_or_else(|| "Every profile".into());
        vec![Row { id: format!("chrome:{word}"), title: title.into(), subtitle: Some(shortcut), kind: Kind::Action { act: Act::Playback(what), symbol } }]
    }

    fn default_chrome_profile(&self) -> Option<String> {
        let config = self.ivars().config.borrow();
        let wanted = config.option("chrome", "default_profile").and_then(|v| v.as_str()).unwrap_or("Default");
        crate::browser::default_profile(wanted)
    }

    /// Shift-Return, or Command-K's New Tab In…: one row per Chrome profile.
    fn choose_profile(&self, url: &str) {
        let s = self.ivars();
        let snap = crate::browser::snapshot();
        let default = self.default_chrome_profile();
        let mut profiles: Vec<&crate::browser::ProfileInfo> = snap.profiles.iter().collect();
        profiles.sort_by(|a, b| a.name.cmp(&b.name).then(a.dir.cmp(&b.dir)));
        let list: Vec<Row> = profiles
            .iter()
            .enumerate()
            .map(|(n, p)| {
                let mut notes = vec![p.dir.clone()];
                if default.as_deref() == Some(p.dir.as_str()) {
                    notes.push("default".into());
                }
                if !p.connected {
                    notes.push("starts Chrome in it".into());
                }
                Row {
                    id: format!("action:{n}"),
                    title: format!("Open in {}", p.name),
                    subtitle: Some(notes.join(" · ")),
                    kind: Kind::Action { act: Act::OpenIn { profile: p.dir.clone(), url: url.to_string() }, symbol: "person.crop.circle" },
                }
            })
            .collect();
        if list.is_empty() {
            return;
        }
        // From Command-K the results it replaced stay saved; from Return, save them now.
        let previous = s.rows.replace(list);
        if s.actions.borrow().is_none() {
            let selected = s.selected.get();
            *s.actions.borrow_mut() = Some((previous, selected));
        }
        s.selected.set(0);
        self.show_rows();
    }

    /// Open `url` in profile `dir`, hiding once Chrome confirms.
    fn open_chrome_url(&self, dir: &str, url: &str, learn: Option<(String, String)>) {
        if self.ivars().chrome_wait.borrow().is_some() {
            return;
        }
        match crate::browser::open_in_profile(dir, url) {
            Ok(rx) => self.wait_for_chrome(rx, None, learn, false),
            Err(e) => self.show_chrome_error(&e),
        }
    }

    /// Shift-Return on a bookmark, tab or web address: pick the profile.
    fn shift_return(&self) -> bool {
        let s = self.ivars();
        let row = s.rows.borrow().get(s.selected.get()).cloned();
        let url = match row.map(|r| r.kind) {
            Some(Kind::Chrome { url, .. }) => url,
            Some(Kind::Link { url }) if launcher_core::browser::website_url(&url).as_deref() == Some(url.as_str()) => url,
            _ => return false,
        };
        if !self.chrome_running() {
            return false;
        }
        event_log("shift-return: choosing a Chrome profile");
        self.choose_profile(&url);
        true
    }

    /// Command-Return: search Google for what was typed.
    fn command_return(&self) {
        use launcher_core::browser::parse_scope;
        let query = self.ivars().query.borrow().clone();
        let snap = crate::browser::snapshot();
        let Ok((cleaned, scope)) = parse_scope(&query, &snap.core_profiles()) else { return };
        if let Some(Row { kind: Kind::Chrome { profile, url, .. }, .. }) = self.google_row(&cleaned, scope.as_deref()) {
            self.open_chrome_url(&profile, &url, None);
        }
    }

    /// Called often by the main thread: list again when Chrome's tabs
    /// changed and the panel shows Chrome rows.
    pub fn chrome_refresh(&self) {
        thread_local!(static SEEN: Cell<u64> = const { Cell::new(0) });
        let s = self.ivars();
        // An action list or a pending switch must not be replaced; the change
        // stays unseen, and ending them signals for another look.
        if s.actions.borrow().is_some() || s.chrome_wait.borrow().is_some() {
            return;
        }
        let revision = crate::browser::revision();
        if SEEN.replace(revision) == revision {
            return;
        }
        let showing = s.mode.get() == Some(Mode::Chrome) || s.rows.borrow().iter().any(is_chrome);
        if s.panel.isVisible() && showing {
            self.present_inner(false);
        }
    }

    /// `rusty-spotlight --rows [chrome:]<query>`: what the panel would list,
    /// without touching what it shows.
    pub fn describe_rows(&self, line: &str) -> String {
        let s = self.ivars();
        let (mode, query) = match line.strip_prefix("chrome:") {
            Some(rest) => (Some(Mode::Chrome), rest),
            None => (None, line),
        };
        let saved = s.mode.replace(mode);
        DESCRIBING.set(true);
        let started = std::time::Instant::now();
        let rows = self.rows_for(query);
        let micros = started.elapsed().as_secs_f64() * 1e6;
        DESCRIBING.set(false);
        s.mode.set(saved);
        let mut out = String::new();
        for row in &rows {
            let what = match &row.kind {
                Kind::App { .. } => "app",
                Kind::Chrome { tab: Some(_), .. } => "tab",
                Kind::Chrome { .. } if row.id == "chrome:google" => "google",
                Kind::Chrome { .. } => "bookmark",
                Kind::Setting { .. } => "setting",
                Kind::File { .. } => "file",
                Kind::Link { .. } => "link",
                Kind::Hint => "hint",
                Kind::Action { .. } => "action",
                _ => "other",
            };
            out.push_str(&format!("{what}\t{}\t{}\n", row.title, row.subtitle.as_deref().unwrap_or("")));
        }
        out.push_str(&format!("{} rows in {micros:.0} µs\n", rows.len()));
        out
    }

    /// The Chrome profile a web address opens in, when the Chrome plugin is
    /// running and `route_websites` is on (the default).
    fn website_profile(&self, url: &str) -> Option<String> {
        let s = self.ivars();
        if !s.plugins.borrow().on("chrome") || !crate::browser::running() {
            return None;
        }
        let config = s.config.borrow();
        if config.option("chrome", "route_websites").and_then(|v| v.as_bool()) == Some(false) {
            return None;
        }
        launcher_core::browser::website_url(url).filter(|u| u == url)?;
        let wanted = config.option("chrome", "default_profile").and_then(|v| v.as_str()).unwrap_or("Default");
        crate::browser::default_profile(wanted)
    }

    /// Hold the panel until Chrome answers: it hides on success, and says
    /// why on failure (the tab was closed, the profile went away).
    fn wait_for_chrome(&self, rx: std::sync::mpsc::Receiver<crate::browser::Answer>, fallback_url: Option<String>, learn: Option<(String, String)>, stay: bool) {
        let s = self.ivars();
        let query = s.query.borrow().clone();
        let deadline = std::time::Instant::now() + crate::browser::COMMAND_DEADLINE;
        *s.chrome_wait.borrow_mut() = Some(ChromeWait { rx, deadline, query, fallback_url, learn, stay });
        if s.chrome_timer.borrow().is_none() {
            let timer = unsafe { NSTimer::scheduledTimerWithTimeInterval_target_selector_userInfo_repeats(0.02, self, sel!(chromeTick:), None, true) };
            *s.chrome_timer.borrow_mut() = Some(timer);
        }
    }

    fn stop_chrome_wait(&self) {
        let s = self.ivars();
        // A Chrome change held back during the wait shows once it ends.
        if s.chrome_wait.borrow_mut().take().is_some() {
            crate::wake::signal();
        }
        if let Some(timer) = s.chrome_timer.borrow_mut().take() {
            timer.invalidate();
        }
    }

    fn poll_chrome(&self) {
        let s = self.ivars();
        let outcome = {
            let wait = s.chrome_wait.borrow();
            let Some(wait) = wait.as_ref() else {
                drop(wait);
                return self.stop_chrome_wait();
            };
            if *s.query.borrow() != wait.query || !s.panel.isVisible() {
                None // the user moved on: the answer no longer matters
            } else {
                match wait.rx.try_recv() {
                    Ok(answer) => Some(answer),
                    Err(std::sync::mpsc::TryRecvError::Empty) if std::time::Instant::now() < wait.deadline => return,
                    Err(std::sync::mpsc::TryRecvError::Empty) => Some(Err("No answer from Chrome in time".into())),
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => Some(Err("No answer from Chrome: the connection closed".into())),
                }
            }
        };
        let (fallback, learn, stay) = s.chrome_wait.borrow_mut().as_mut().map(|w| (w.fallback_url.take(), w.learn.take(), w.stay)).unwrap_or_default();
        self.stop_chrome_wait();
        match outcome {
            None => {}
            Some(Ok(_)) if stay => {
                self.leave_actions();
                self.present_inner(false);
            }
            Some(Ok(_)) => {
                self.learn_chrome(learn);
                self.dismiss();
                switch_to_running_app(crate::browser::CHROME_APP);
            }
            // Only a definite failure falls back: without an answer the tab
            // may have opened, and a second copy elsewhere would be worse.
            Some(Err(e)) => match fallback.filter(|_| !crate::browser::uncertain(&e)) {
                Some(url) => {
                    eprintln!("[rs] chrome: {}; opening in the default browser", crate::browser::loggable(&e));
                    self.dismiss();
                    open_in_default_browser(&url);
                }
                None => self.show_chrome_error(&e),
            },
        }
    }

    /// A tab or bookmark was opened: rank it higher for this query next time.
    fn learn_chrome(&self, learn: Option<(String, String)>) {
        let Some((asked, key)) = learn else { return };
        let mut usage = self.ivars().usage.borrow_mut();
        usage.record(&asked, &key, now());
        if let Err(e) = store::save(&usage) {
            eprintln!("[rs] could not save usage: {e}");
        }
    }

    /// Say at the top of the list why a tab or bookmark did not open. The
    /// query stays, so the next keystroke ranks afresh.
    fn show_chrome_error(&self, why: &str) {
        let s = self.ivars();
        let mut rows = s.rows.borrow().clone();
        rows.retain(|row| row.id != "chrome:error");
        rows.insert(0, Row { id: "chrome:error".into(), title: "Could not open that in Chrome".into(), subtitle: Some(why.to_string()), kind: Kind::Hint });
        *s.rows.borrow_mut() = rows;
        s.selected.set(1.min(s.rows.borrow().len() - 1));
        self.show_rows();
    }

    fn clipboard_rows(&self, query: &str) -> Vec<Row> {
        let filter = if self.ivars().mode.get() == Some(Mode::Clipboard) {
            query.trim().to_string()
        } else {
            clipboard::keyword_filter(query).unwrap_or_default()
        };
        let entries = clipboard::search(&filter);
        if entries.is_empty() {
            let title = if filter.is_empty() { "Clipboard history is empty" } else { "No matches" };
            return vec![hint("clip:none", title)];
        }
        entries.iter().map(clip_row).collect()
    }

    fn exclusive_files(&self, term: &str, folders_only: bool) -> Vec<Row> {
        if files::spotlight_query(term, folders_only).is_none() {
            self.cancel_files();
            return vec![hint("file:more", "Type a bit more to search files")];
        }
        self.want_files(term, folders_only);
        let key = files::cache_key(term, folders_only);
        match self.ivars().file_cache.borrow().get(&key) {
            None => vec![hint("file:wait", "Searching…")],
            Some(hits) if hits.is_empty() => {
                vec![hint("file:none", if folders_only { "No matching folders" } else { "No matching files" })]
            }
            Some(hits) => hits.iter().map(file_row).collect(),
        }
    }

    fn want_files(&self, term: &str, folders_only: bool) {
        if describing() {
            return;
        }
        let key = files::cache_key(term, folders_only);
        let s = self.ivars();
        let same = s.file_want.borrow().as_ref().is_some_and(|want| want.key == key);
        if !same {
            *s.file_want.borrow_mut() = Some(FileWant { key, term: term.to_string(), folders_only });
            s.file_want_at.set(std::time::Instant::now());
            s.file_run.borrow_mut().take();
        }
        self.arm_file_timer();
    }

    fn arm_file_timer(&self) {
        let s = self.ivars();
        if s.file_timer.borrow().is_some() {
            return;
        }
        let timer = unsafe {
            NSTimer::scheduledTimerWithTimeInterval_target_selector_userInfo_repeats(0.05, self, sel!(fileTick:), None, true)
        };
        *s.file_timer.borrow_mut() = Some(timer);
    }

    fn disarm_file_timer(&self) {
        if let Some(timer) = self.ivars().file_timer.borrow_mut().take() {
            timer.invalidate();
        }
    }

    fn cancel_files(&self) {
        if describing() {
            return;
        }
        let s = self.ivars();
        s.file_want.borrow_mut().take();
        s.file_run.borrow_mut().take();
        self.disarm_file_timer();
    }

    /// Called by the file timer. Starts a search after a short pause, then
    /// paints the rows when `mdfind` answers.
    fn poll_files(&self) {
        let s = self.ivars();
        let Some(want) = s.file_want.borrow().clone() else {
            self.disarm_file_timer();
            return;
        };
        if s.file_run.borrow().as_ref().is_some_and(|run| run.key != want.key) {
            s.file_run.borrow_mut().take();
        }
        let ready = s.file_run.borrow().as_ref().and_then(|run| run.poll().map(|hits| (run.generation, hits)));
        if let Some((generation, hits)) = ready {
            s.file_run.borrow_mut().take();
            if generation == s.file_gen.get() {
                self.remember_files(&want.key, hits);
                if s.panel.isVisible() && s.actions.borrow().is_none() {
                    self.present_inner(false);
                }
            }
            return;
        }
        if s.file_run.borrow().is_some() {
            return;
        }
        if s.file_cache.borrow().contains_key(&want.key) {
            self.disarm_file_timer();
            return;
        }
        if s.file_want_at.get().elapsed() < std::time::Duration::from_millis(120) {
            return;
        }
        let generation = s.file_gen.get().wrapping_add(1);
        s.file_gen.set(generation);
        match files::start(&want.term, want.folders_only, generation) {
            Some(run) => *s.file_run.borrow_mut() = Some(run),
            None => self.disarm_file_timer(),
        }
    }

    fn remember_files(&self, key: &str, hits: Vec<files::Hit>) {
        let mut cache = self.ivars().file_cache.borrow_mut();
        if cache.len() >= 8 && !cache.contains_key(key) {
            if let Some(old) = cache.keys().next().cloned() {
                cache.remove(&old);
            }
        }
        cache.insert(key.to_string(), hits);
    }

    /// Size the viewport for the rows and reload the table.
    fn show_rows(&self) {
        let s = self.ivars();
        let height: f64 = s.rows.borrow().iter().map(Row::height).sum();
        // No borrow is held past this point: the table calls back into the data source.
        s.scroll.setHasVerticalScroller(height > MAX_LIST_H);
        let height = height.min(MAX_LIST_H);
        let animate = s.panel.isVisible() && (height - s.shown_height.get()).abs() > 0.5;
        self.layout(height, animate);
        self.reload();
        self.update_completion();
    }

    // ------------------------------------------------------------ Command-K

    /// List the selected row's actions in place of the results, or go back.
    fn toggle_actions(&self) {
        if self.leave_actions() {
            return;
        }
        let s = self.ivars();
        let Some(row) = s.rows.borrow().get(s.selected.get()).cloned() else { return };
        let actions = self.actions_for(&row);
        if actions.len() < 2 {
            return; // nothing beyond what Return already does
        }
        let rows = s.rows.replace(actions);
        let selected = s.selected.replace(0);
        *s.actions.borrow_mut() = Some((rows, selected));
        self.show_rows();
    }

    /// Back from the action list to the results. False if it was not shown.
    fn leave_actions(&self) -> bool {
        let s = self.ivars();
        let saved = s.actions.borrow_mut().take();
        let Some((rows, selected)) = saved else { return false };
        *s.rows.borrow_mut() = rows;
        s.selected.set(selected);
        self.show_rows();
        // A Chrome change held back while the action list was open shows now.
        crate::wake::signal();
        true
    }

    fn actions_for(&self, row: &Row) -> Vec<Row> {
        let s = self.ivars();
        let action = |n: usize, title: String, act: Act, symbol: &'static str| Row {
            id: format!("action:{n}"),
            title,
            subtitle: None,
            kind: Kind::Action { act, symbol },
        };
        // Some Brew rows open their action menu directly on Return, so they
        // build their full action list without a recursive `Act::Primary`.
        match &row.kind {
            Kind::Brew { token, cask, installed: true, pinned, homepage, install_path, intent: BrewIntent::Default, .. } => {
                let mut list = Vec::new();
                let mut add = |title: String, act: Act, symbol: &'static str| {
                    let n = list.len();
                    list.push(action(n, title, act, symbol));
                };
                let upg = brew::JobSpec::upgrade(token, &row.title, *cask, false);
                let unin = brew::JobSpec::uninstall(token, &row.title, *cask, false, false);
                add(format!("Upgrade {}", row.title), Act::Brew(upg.clone()), "arrow.up.circle");
                add(format!("Uninstall {}", row.title), Act::Brew(unin.clone()), "trash");
                if *cask {
                    add(
                        format!("Uninstall & Zap {} (removes prefs)", row.title),
                        Act::Brew(brew::JobSpec::uninstall(token, &row.title, true, true, false)),
                        "trash.fill",
                    );
                }
                add(
                    format!("Reinstall {}", row.title),
                    Act::Brew(brew::JobSpec::reinstall(token, &row.title, *cask)),
                    "arrow.clockwise",
                );
                add(
                    format!("Show Info for {}", row.title),
                    Act::Brew(brew::JobSpec::info(token, &row.title, *cask)),
                    "info.circle",
                );
                if !*cask {
                    let label = if *pinned { format!("Unpin {}", row.title) } else { format!("Pin {} (skip upgrades)", row.title) };
                    let sym = if *pinned { "pin.slash" } else { "pin" };
                    add(label, Act::Brew(brew::JobSpec::pin(token, &row.title, *pinned)), sym);
                }
                add(
                    "Show Dependencies".into(),
                    Act::Brew(brew::JobSpec::deps(token, &row.title, *cask)),
                    "list.bullet.indent",
                );
                if !*cask {
                    add(
                        "Show Installed Dependents (Uses)".into(),
                        Act::Brew(brew::JobSpec::uses(token, &row.title)),
                        "arrow.turn.up.right",
                    );
                }
                if !homepage.is_empty() {
                    add("Open Home Page".into(), Act::OpenUrl(homepage.clone()), "globe");
                }
                if let Some(path) = install_path {
                    add("Show in Finder".into(), Act::Reveal(path.clone()), "folder");
                }
                add(format!("Run “{}” in Terminal", unin.display_command()), Act::BrewTerminal(unin.args.clone()), "terminal");
                add(format!("Copy “{}”", upg.display_command()), Act::Copy(upg.display_command()), "doc.on.doc");
                return list;
            }
            Kind::BrewJob => {
                let mut list = Vec::new();
                let mut add = |title: String, act: Act, symbol: &'static str| {
                    let n = list.len();
                    list.push(action(n, title, act, symbol));
                };
                add("Cancel Running Job".into(), Act::BrewCancel, "xmark.circle");
                if let Some(job) = s.brew_job.borrow().as_ref() {
                    let out = job.output();
                    if !out.trim().is_empty() {
                        add("Copy Live Output".into(), Act::Copy(out), "doc.on.doc");
                    }
                    let cmd = job.spec.display_command();
                    add(format!("Copy “{cmd}”"), Act::Copy(cmd), "terminal");
                }
                return list;
            }
            _ => {}
        }

        let primary = match &row.kind {
            Kind::App { .. } if own_bundle().as_deref() == Some(row.id.as_str()) => "Open Settings".to_string(),
            Kind::App { running: true } => format!("Switch to {}", row.title),
            Kind::App { running: false } => format!("Open {}", row.title),
            Kind::Link { .. } | Kind::Ask { .. } => row.title.clone(),
            Kind::Value { .. } => format!("Copy {}", row.title),
            Kind::Answer { .. } => "Copy Answer".to_string(),
            Kind::Notice { path } => format!("Open {}", path.rsplit('/').next().unwrap_or(path)),
            Kind::Clip { .. } => "Copy".to_string(),
            Kind::File { .. } => format!("Open {}", row.title),
            Kind::Setting { .. } => format!("Open {}", row.title),
            Kind::Chrome { tab: Some(_), .. } => "Switch to Tab".to_string(),
            Kind::Chrome { .. } => "Open Bookmark".to_string(),
            Kind::Brew { installed, intent, .. } => match intent {
                BrewIntent::Default if !*installed => format!("Install {}", row.title),
                BrewIntent::Default => format!("Manage {}", row.title),
                BrewIntent::Install(_) => format!("Install {}", row.title),
                BrewIntent::Uninstall { zap: true, .. } => format!("Uninstall & Zap {}", row.title),
                BrewIntent::Uninstall { .. } => format!("Uninstall {}", row.title),
                BrewIntent::Reinstall => format!("Reinstall {}", row.title),
                BrewIntent::Upgrade { .. } => format!("Upgrade {}", row.title),
                BrewIntent::Info => format!("Show Info for {}", row.title),
                BrewIntent::Pin => format!("Pin {}", row.title),
                BrewIntent::Unpin => format!("Unpin {}", row.title),
                BrewIntent::Cleanup { dry_run: true } => format!("Preview Cleanup for {}", row.title),
                BrewIntent::Cleanup { .. } => format!("Clean Up {}", row.title),
                BrewIntent::Deps => format!("Show Dependencies for {}", row.title),
                BrewIntent::Uses => format!("Show Dependents of {}", row.title),
            },
            Kind::BrewNav { .. } => row.title.clone(),
            Kind::BrewRun { .. } => row.title.clone(),
            Kind::BrewDone { ok: false, args, .. } => format!("Run “{}” in Terminal", brew::format_command(args)),
            Kind::BrewDone { output, .. } if !output.is_empty() => "View Output".to_string(),
            Kind::BrewDone { .. } => "Dismiss".to_string(),
            Kind::BrewOutput { .. } => "Copy Output".to_string(),
            Kind::BrewJob => "Cancel Running Job".to_string(),
            Kind::Script { saved, .. } if saved.keep => "Keep Card Open".to_string(),
            Kind::Script { saved, .. } => format!("Run {}", saved.alias),
            Kind::Card { .. } => "Keep Card Open".to_string(),
            Kind::Quit { .. } => row.title.clone(),
            Kind::Hint | Kind::Action { .. } => return Vec::new(),
        };
        let mut list = vec![action(0, primary, Act::Primary, "return")];
        let mut add = |title: String, act: Act, symbol: &'static str| {
            let n = list.len();
            list.push(action(n, title, act, symbol));
        };
        match &row.kind {
            Kind::App { running } if own_bundle().as_deref() != Some(row.id.as_str()) => {
                add("Show in Finder".into(), Act::Reveal(row.id.clone()), "folder");
                add("Copy Path".into(), Act::Copy(row.id.clone()), "doc.on.doc");
                if *running {
                    add(format!("Quit {}", row.title), Act::Quit { path: row.id.clone(), force: false }, "xmark.circle");
                    add(format!("Force Quit {}", row.title), Act::Quit { path: row.id.clone(), force: true }, "exclamationmark.octagon");
                }
            }
            Kind::Link { url } => {
                add("Copy Link".into(), Act::Copy(url.clone()), "link");
                if launcher_core::browser::website_url(url).as_deref() == Some(url.as_str()) && self.chrome_running() {
                    add("Open in Chrome Profile…".into(), Act::ChooseProfile(url.clone()), "person.crop.circle");
                }
            }
            Kind::Chrome { profile, tab, url, .. } => {
                add("Copy Link".into(), Act::Copy(url.clone()), "link");
                if let Some(tab) = tab {
                    add("Close Tab".into(), Act::CloseTab { profile: profile.clone(), tab: tab.clone() }, "xmark.square");
                    if launcher_core::browser::host_of(url).is_some_and(|h| h == "youtube.com" || h.ends_with(".youtube.com")) {
                        add("Pause Video".into(), Act::Video { profile: profile.clone(), tab: tab.clone(), play: false }, "pause.fill");
                        add("Play Video".into(), Act::Video { profile: profile.clone(), tab: tab.clone(), play: true }, "play.fill");
                    }
                }
                add("New Tab In…".into(), Act::ChooseProfile(url.clone()), "person.crop.circle");
                let snap = crate::browser::snapshot();
                let profiles = snap.core_profiles();
                if let Some(token) = launcher_core::browser::scope_token(profile, &profiles) {
                    let name = snap.profiles.iter().find(|p| p.dir == *profile).map_or(profile.clone(), |p| p.name.clone());
                    add(format!("Only {name}"), Act::Scope(token), "line.3.horizontal.decrease.circle");
                }
            }
            Kind::Value { copy, expression, .. } if !copy.is_empty() => {
                let joined = format!("{expression}{} {}", if row.id == "time" { ":" } else { " =" }, row.title);
                add(format!("Copy “{joined}”"), Act::Copy(joined), "doc.on.doc");
            }
            Kind::Ask { pending: false, resolved_provider, .. } | Kind::Answer { provider: resolved_provider, .. } => {
                let config = s.config.borrow();
                let query = s.query.borrow();
                if let Some((_, question)) = config::ask_query_explicit(&config, &query) {
                    let apple = crate::apple_ai::status();
                    for other in ask::effective_priority(&config.ask, &apple)
                        .into_iter()
                        .filter(|p| p != resolved_provider)
                    {
                        let act = Act::AskWith { tool: other.clone(), question: question.to_string() };
                        add(format!("Ask {} Instead", display_name(&other)), act, "sparkles");
                    }
                }
            }
            Kind::Notice { path } => add("Show in Finder".into(), Act::Reveal(path.clone()), "folder"),
            Kind::Clip { id, pinned, .. } => {
                add((if *pinned { "Unpin" } else { "Pin" }).into(), Act::PinClip(id.clone()), "pin");
                add("Delete".into(), Act::DeleteClip(id.clone()), "trash");
                add("Clear Unpinned".into(), Act::ClearClips, "trash");
            }
            Kind::Brew { token, cask, installed, pinned, homepage, install_path, intent, .. } => {
                if *installed {
                    if !matches!(intent, BrewIntent::Upgrade { .. }) {
                        add(format!("Upgrade {}", row.title), Act::Brew(brew::JobSpec::upgrade(token, &row.title, *cask, false)), "arrow.up.circle");
                    }
                    if !matches!(intent, BrewIntent::Uninstall { zap: false, .. }) {
                        add(format!("Uninstall {}", row.title), Act::Brew(brew::JobSpec::uninstall(token, &row.title, *cask, false, false)), "trash");
                    }
                    if *cask && !matches!(intent, BrewIntent::Uninstall { zap: true, .. }) {
                        add(format!("Uninstall & Zap {}", row.title), Act::Brew(brew::JobSpec::uninstall(token, &row.title, true, true, false)), "trash.fill");
                    }
                    if !matches!(intent, BrewIntent::Reinstall) {
                        add(format!("Reinstall {}", row.title), Act::Brew(brew::JobSpec::reinstall(token, &row.title, *cask)), "arrow.clockwise");
                    }
                    if !matches!(intent, BrewIntent::Info) {
                        add("Show Info".into(), Act::Brew(brew::JobSpec::info(token, &row.title, *cask)), "info.circle");
                    }
                    if !*cask {
                        let label = if *pinned { format!("Unpin {}", row.title) } else { format!("Pin {}", row.title) };
                        let sym = if *pinned { "pin.slash" } else { "pin" };
                        add(label, Act::Brew(brew::JobSpec::pin(token, &row.title, *pinned)), sym);
                    }
                    if let Some(path) = install_path {
                        add("Show in Finder".into(), Act::Reveal(path.clone()), "folder");
                    }
                } else {
                    if !matches!(intent, BrewIntent::Info) {
                        add("Show Info".into(), Act::Brew(brew::JobSpec::info(token, &row.title, *cask)), "info.circle");
                    }
                    if !matches!(intent, BrewIntent::Deps) {
                        add("Show Dependencies".into(), Act::Brew(brew::JobSpec::deps(token, &row.title, *cask)), "list.bullet.indent");
                    }
                }
                if !homepage.is_empty() {
                    add("Open Home Page".into(), Act::OpenUrl(homepage.clone()), "globe");
                }
                let primary_spec = self.brew_spec_for_intent(token, &row.title, *cask, intent);
                let line = primary_spec.display_command();
                add(format!("Run “{line}” in Terminal"), Act::BrewTerminal(primary_spec.args), "terminal");
                add(format!("Copy “{line}”"), Act::Copy(line), "doc.on.doc");
            }
            Kind::BrewRun { spec, extra, .. } => {
                use launcher_core::brew::ServiceAction;
                match extra {
                    BrewRunExtra::Cleanup => {
                        let dry = brew::JobSpec::cleanup(None, true);
                        add("Preview Cleanup (Dry Run)".into(), Act::Brew(dry), "eye");
                    }
                    BrewRunExtra::Autoremove => {
                        let dry = brew::JobSpec::autoremove(true);
                        add("Preview Autoremove (Dry Run)".into(), Act::Brew(dry), "eye");
                    }
                    BrewRunExtra::Service { name, running, plist } => {
                        if *running {
                            add(format!("Restart {name}"), Act::Brew(brew::JobSpec::service(ServiceAction::Restart, Some(name))), "arrow.clockwise");
                            add(format!("Stop {name}"), Act::Brew(brew::JobSpec::service(ServiceAction::Stop, Some(name))), "stop.circle");
                        } else {
                            add(format!("Start {name} (at login)"), Act::Brew(brew::JobSpec::service(ServiceAction::Start, Some(name))), "play.circle");
                            add(format!("Run {name} (once, no login)"), Act::Brew(brew::JobSpec::service(ServiceAction::Run, Some(name))), "play");
                            add(format!("Restart {name}"), Act::Brew(brew::JobSpec::service(ServiceAction::Restart, Some(name))), "arrow.clockwise");
                        }
                        add(format!("Show Info for {name}"), Act::Brew(brew::JobSpec::info(name, name, false)), "info.circle");
                        if let Some(path) = plist
                            && !path.is_empty()
                        {
                            add("Show Service Plist in Finder".into(), Act::Reveal(path.clone()), "folder");
                        }
                    }
                    BrewRunExtra::Tap { url, path } => {
                        if !url.is_empty() {
                            add("Open on GitHub".into(), Act::OpenUrl(url.clone()), "globe");
                        }
                        if !path.is_empty() {
                            add("Show in Finder".into(), Act::Reveal(path.clone()), "folder");
                        }
                    }
                    BrewRunExtra::None => {}
                }
                let line = spec.display_command();
                add(format!("Run “{line}” in Terminal"), Act::BrewTerminal(spec.args.clone()), "terminal");
                add(format!("Copy “{line}”"), Act::Copy(line), "doc.on.doc");
            }
            Kind::BrewDone { args, output, .. } => {
                if !output.trim().is_empty() {
                    add("View Output".into(), Act::BrewShowOutput, "doc.text");
                    add("Copy Output".into(), Act::Copy(output.clone()), "doc.on.doc");
                }
                let line = brew::format_command(args);
                add(format!("Run “{line}” in Terminal"), Act::BrewTerminal(args.clone()), "terminal");
                add(format!("Copy “{line}”"), Act::Copy(line), "doc.on.doc");
                add("Dismiss".into(), Act::BrewDismissDone, "xmark");
            }
            Kind::BrewOutput { command, args, .. } => {
                add(format!("Run “{command}” in Terminal"), Act::BrewTerminal(args.clone()), "terminal");
                add(format!("Copy “{command}”"), Act::Copy(command.clone()), "doc.on.doc");
                add("Dismiss Output".into(), Act::BrewDismissDone, "xmark");
            }
            Kind::Setting { url, .. } => add("Copy Link".into(), Act::Copy(url.clone()), "link"),
            Kind::Quit { path: Some(path), force: false } => {
                add(format!("Force {}", row.title), Act::Quit { path: path.clone(), force: true }, "exclamationmark.octagon");
            }
            Kind::Script { saved, .. } | Kind::Card { saved, .. } => {
                // Whichever of the two Return does not do.
                match &row.kind {
                    Kind::Script { argument, .. } if saved.keep => {
                        let label = if argument.is_empty() {
                            format!("Run {}", saved.alias)
                        } else {
                            format!("Run {} with “{argument}”", saved.alias)
                        };
                        add(label, Act::RunScript(saved.clone(), argument.clone()), "play");
                    }
                    Kind::Script { .. } if saved.card.is_some() => add("Keep Card Open".into(), Act::KeepCard(saved.clone()), "macwindow.on.rectangle"),
                    _ => {}
                }
                add("Edit in Settings".into(), Act::EditScript(saved.alias.clone()), "pencil");
                add("Show in Finder".into(), Act::Reveal(saved.path.to_string_lossy().into_owned()), "folder");
                add(format!("Delete {}", saved.alias), Act::DeleteScript(saved.clone()), "trash");
            }
            Kind::File { path, .. } => {
                add("Show in Finder".into(), Act::Reveal(path.clone()), "folder");
                add("Copy Path".into(), Act::Copy(path.clone()), "doc.on.doc");
            }
            _ => {}
        }
        list
    }

    fn run_action(&self, act: &Act) {
        let s = self.ivars();
        match act {
            Act::Primary => {
                self.leave_actions();
                self.activate();
            }
            Act::Reveal(path) => {
                self.dismiss();
                let urls = objc2_foundation::NSArray::from_retained_slice(&[NSURL::fileURLWithPath(&ns(path))]);
                NSWorkspace::sharedWorkspace().activateFileViewerSelectingURLs(&urls);
            }
            Act::Copy(text) => {
                copy_text(text);
                self.dismiss();
            }
            Act::Quit { path, force } => {
                self.dismiss();
                for app in NSWorkspace::sharedWorkspace().runningApplications().iter() {
                    if app.bundleURL().and_then(|u| u.path()).is_some_and(|p| p.to_string() == *path) {
                        event_log(&format!("{} {path}", if *force { "force quit" } else { "quit" }));
                        if *force { app.forceTerminate() } else { app.terminate() };
                    }
                }
            }
            Act::AskWith { tool, question } => {
                self.leave_actions();
                let text = format!("?{tool} {question}");
                s.field.setStringValue(&ns(&text));
                if let Some(editor) = s.field.currentEditor() {
                    editor.setSelectedRange(objc2_foundation::NSRange::new(ns(&text).length(), 0));
                }
                *s.query.borrow_mut() = text;
                self.start_ask(tool, question);
            }
            Act::OpenUrl(url) => {
                if !brew::web_address(url) {
                    return;
                }
                self.dismiss();
                if let Some(url) = NSURL::URLWithString(&ns(url)) {
                    NSWorkspace::sharedWorkspace().openURL(&url);
                }
            }
            Act::Brew(spec) => {
                self.leave_actions();
                self.start_brew(spec.clone());
            }
            Act::BrewTerminal(args) => {
                self.dismiss();
                if let Err(e) = brew::run_in_terminal(args) {
                    eprintln!("[rs] brew terminal: {e}");
                }
            }
            Act::BrewCancel => {
                self.leave_actions();
                if let Some(job) = s.brew_job.borrow().as_ref() {
                    job.cancel();
                }
                self.present_inner(false);
            }
            Act::BrewShowOutput => {
                self.leave_actions();
                if let Some(done) = s.brew_done.borrow_mut().as_mut() {
                    done.show_output = true;
                }
                self.present_inner(true);
            }
            Act::BrewDismissDone => {
                self.leave_actions();
                s.brew_done.borrow_mut().take();
                self.present_inner(false);
            }
            Act::PinClip(id) => {
                clipboard::pin(id);
                self.present_inner(false);
            }
            Act::DeleteClip(id) => {
                clipboard::delete(id);
                self.present_inner(false);
            }
            Act::ClearClips => {
                clipboard::clear_unpinned();
                self.present_inner(false);
            }
            Act::RunScript(saved, argument) => {
                self.dismiss();
                scripts::run(saved, argument, event_log);
            }
            Act::KeepCard(saved) => {
                self.dismiss();
                if let Some(named) = saved.card.as_deref() {
                    crate::cardwindow::open(&saved.alias, named, self.mtm());
                }
            }
            Act::EditScript(alias) => {
                self.dismiss();
                crate::settings::reveal_script(self, alias);
            }
            Act::CloseTab { profile, tab } => {
                if s.chrome_wait.borrow().is_some() {
                    return;
                }
                match crate::browser::close_tab(profile, tab) {
                    Ok(rx) => self.wait_for_chrome(rx, None, None, true),
                    Err(e) => {
                        self.leave_actions();
                        self.show_chrome_error(&e);
                    }
                }
            }
            Act::OpenIn { profile, url } => self.open_chrome_url(profile, url, None),
            Act::ChooseProfile(url) => self.choose_profile(url),
            Act::Scope(token) => {
                self.leave_actions();
                // The word goes in front of what was typed, without any other @word.
                let typed = s.query.borrow().split_whitespace().filter(|w| !w.starts_with('@')).collect::<Vec<_>>().join(" ");
                let text = format!("{token} {typed}");
                s.field.setStringValue(&ns(&text));
                if let Some(editor) = s.field.currentEditor() {
                    editor.setSelectedRange(objc2_foundation::NSRange::new(ns(&text).length(), 0));
                }
                *s.query.borrow_mut() = text;
                self.present();
            }
            Act::Video { profile, tab, play } => {
                self.dismiss();
                let what = if *play { crate::browser::Playback::Resume } else { crate::browser::Playback::Pause };
                let _ = crate::browser::playback(what, Some((profile.clone(), tab.clone())));
            }
            Act::Playback(what) => {
                self.dismiss();
                let _ = crate::browser::playback(*what, None);
            }
            Act::DeleteScript(saved) => {
                scripts::delete(saved);
                if let Some(named) = saved.card.as_deref() {
                    if !scripts::list().iter().any(|other| other.card.as_deref() == Some(named)) {
                        crate::cardwindow::close(named);
                        cards::invalidate(named);
                    }
                }
                event_log(&format!("script {}: deleted", saved.alias));
                s.script_list.borrow_mut().take();
                self.leave_actions();
                self.present();
            }
        }
    }

    fn reload(&self) {
        let s = self.ivars();
        s.table.reloadData();
        if !s.rows.borrow().is_empty() {
            let index = NSIndexSet::indexSetWithIndex(s.selected.get());
            s.table.selectRowIndexes_byExtendingSelection(&index, false);
            s.table.scrollRowToVisible(s.selected.get() as NSInteger);
        }
    }

    fn move_selection(&self, delta: isize) {
        let s = self.ivars();
        let len = s.rows.borrow().len();
        if len == 0 {
            return;
        }
        let mut next = (s.selected.get() as isize + delta).clamp(0, len as isize - 1) as usize;
        // A card is part of the row above it: the selection steps over it.
        if matches!(s.rows.borrow()[next].kind, Kind::Card { .. }) {
            let past = next as isize + delta.signum();
            next = if (0..len as isize).contains(&past) { past as usize } else { s.selected.get() };
        }
        if next != s.selected.get() {
            s.selected.set(next);
            self.reload();
            self.update_completion();
        }
    }

    /// The selected row's title continues what was typed: show the rest and the action.
    fn update_completion(&self) {
        let s = self.ivars();
        let query = s.query.borrow().clone();
        let row = s.rows.borrow().get(s.selected.get()).cloned();
        let text = match row {
            Some(row) if !query.is_empty() => Some(match &row.kind {
                Kind::Value { copy, .. } if copy.is_empty() => String::new(),
                Kind::Value { .. } => format!(" = {}", row.title),
                Kind::Link { .. } => format!(" — {}", row.title),
                Kind::Ask { pending: false, .. } => format!(" — {}", row.title),
                Kind::Ask { .. } | Kind::Answer { .. } | Kind::BrewOutput { .. } | Kind::Notice { .. } | Kind::Action { .. } | Kind::Hint => String::new(),
                Kind::Script { saved, .. } if saved.keep => " — Keep Card Open".to_string(),
                Kind::Card { .. } => " — Keep Card Open".to_string(),
                Kind::Script { .. } => " — Run Script".to_string(),
                Kind::Quit { .. } => String::new(),
                Kind::Clip { .. } | Kind::File { .. } => format!(" — {}", row.action()),
                Kind::Setting { .. } | Kind::Chrome { .. } => format!(" — {}", row.action()),
                Kind::Brew { .. } | Kind::BrewNav { .. } | Kind::BrewRun { .. } | Kind::BrewJob | Kind::BrewDone { .. } if row.action().is_empty() => String::new(),
                Kind::Brew { .. } | Kind::BrewNav { .. } | Kind::BrewRun { .. } | Kind::BrewJob | Kind::BrewDone { .. } => format!(" — {}", row.action()),
                Kind::App { .. } => match completion(&query, &row.title) {
                    Some(rest) => format!("{rest} — {}", row.action()),
                    None => format!(" — {}", row.title),
                },
            }),
            _ => None,
        }
        .filter(|t| !t.is_empty());
        let selected = s.rows.borrow().get(s.selected.get()).cloned();
        self.update_tint(selected.as_ref());
        match &selected {
            Some(row) if !query.is_empty() && matches!(row.kind, Kind::App { .. } | Kind::File { .. }) => {
                let path = match &row.kind {
                    Kind::File { path, .. } => path,
                    _ => &row.id,
                };
                s.field_icon.setImage(Some(&self.icon(path)));
                s.field_icon.setHidden(false);
            }
            _ => s.field_icon.setHidden(true),
        }
        let Some(text) = text else {
            s.completion.setHidden(true);
            return;
        };
        s.measure.setStringValue(&ns(&query));
        s.measure.sizeToFit();
        let typed_w = s.measure.frame().size.width;
        s.completion.setStringValue(&ns(&text));
        s.completion.sizeToFit();
        let field = s.field.frame();
        let size = s.completion.frame().size;
        let x = field.origin.x + typed_w - 2.0;
        let max_w = (field.origin.x + field.size.width - x).max(0.0);
        // Same origin and height as the field: both are single-line text cells
        // in the same font, so their baselines coincide.
        s.completion.setFrame(NSRect::new(
            NSPoint::new(x, field.origin.y),
            NSSize::new(size.width.min(max_w), field.size.height),
        ));
        s.completion.setHidden(max_w < 40.0);
    }

    /// Colour the glass for the selected row. An action list keeps the colour
    /// of the row it belongs to.
    fn update_tint(&self, row: Option<&Row>) {
        use crate::theme::Subject;
        let Some(tint) = &self.ivars().tint else { return };
        let icon;
        let subject = match row {
            None => Subject::Nothing,
            Some(row) => match &row.kind {
                Kind::Action { .. } => return,
                Kind::App { .. } => {
                    icon = self.icon(&row.id);
                    Subject::App(&icon, &row.id)
                }
                Kind::Value { .. } if row.id == "time" => Subject::Time,
                Kind::Value { .. } if row.id == "units" => Subject::Units,
                Kind::Value { .. } => Subject::Calc,
                Kind::Link { .. } => Subject::Link,
                Kind::Chrome { .. } => {
                    icon = self.icon(crate::browser::CHROME_APP);
                    Subject::App(&icon, crate::browser::CHROME_APP)
                }
                Kind::Ask { .. } | Kind::Answer { .. } | Kind::Script { .. } | Kind::Card { .. } => Subject::Ask,
                Kind::Quit { path: Some(path), .. } => {
                    icon = self.icon(path);
                    Subject::App(&icon, path)
                }
                Kind::Quit { path: None, .. } => Subject::Notice,
                Kind::Notice { .. } => Subject::Notice,
                Kind::Clip { .. } => Subject::Clip,
                Kind::File { .. } => Subject::File,
                Kind::Brew { .. } | Kind::BrewNav { .. } | Kind::BrewRun { .. } | Kind::BrewJob | Kind::BrewDone { .. } | Kind::BrewOutput { .. } => Subject::Brew,
                Kind::Setting { .. } => Subject::Setting,
                Kind::Hint => Subject::Nothing,
            },
        };
        tint.update(&subject);
    }

    /// Right arrow or Tab at the end of the text: take the completed title.
    fn accept_completion(&self, text_view: &NSTextView) -> bool {
        let s = self.ivars();
        let query = s.query.borrow().clone();
        let at_end = {
            let range = text_view.selectedRange();
            range.length == 0 && range.location == ns(&query).length()
        };
        let row = s.rows.borrow().get(s.selected.get()).cloned();
        let Some(row) = row else { return false };
        if let Kind::BrewNav { fill, .. } = &row.kind {
            if at_end {
                self.fill_brew_query(fill);
                return true;
            }
            return false;
        }
        if !matches!(row.kind, Kind::App { .. }) {
            return false;
        }
        if !at_end || query.is_empty() || fold(&query) == fold(&row.title) {
            return false;
        }
        if completion(&query, &row.title).is_none() {
            return false;
        }
        s.field.setStringValue(&ns(&row.title));
        if let Some(editor) = s.field.currentEditor() {
            let end = ns(&row.title).length();
            editor.setSelectedRange(objc2_foundation::NSRange::new(end, 0));
        }
        *s.query.borrow_mut() = row.title.clone();
        self.present();
        true
    }

    // ------------------------------------------------------------ action

    /// Return or click: run the presented, selected row (FR-14, FR-20a).
    fn activate(&self) {
        let s = self.ivars();
        let row = s.rows.borrow().get(s.selected.get()).cloned();
        let Some(row) = row else { return };
        let query = fold(&s.query.borrow());

        match &row.kind {
            Kind::App { .. } if own_bundle().as_deref() == Some(row.id.as_str()) => {
                self.dismiss();
                crate::settings::show(self);
            }
            Kind::App { .. } => {
                // Hide first, then switch to an already-running app with a live
                // window directly (avoiding LaunchServices' kAEReopenApplication
                // event, which causes some Electron apps to open a duplicate
                // window). Fall back to openApplicationAtURL to launch the app
                // or reopen a window when none are open.
                self.dismiss();
                if !switch_to_running_app(&row.id) {
                    let url = NSURL::fileURLWithPath(&ns(&row.id));
                    let config = NSWorkspaceOpenConfiguration::configuration();
                    NSWorkspace::sharedWorkspace()
                        .openApplicationAtURL_configuration_completionHandler(&url, &config, None);
                }
                LAUNCH_GRACE.set(Some(std::time::Instant::now() + std::time::Duration::from_secs(4)));
            }
            Kind::Link { url } => {
                // A web address opens in the chosen Chrome profile when the
                // Chrome plugin runs, else in the default browser.
                if let Some(dir) = self.website_profile(url) {
                    if s.chrome_wait.borrow().is_some() {
                        return;
                    }
                    match crate::browser::open_in_profile(&dir, url) {
                        Ok(rx) => return self.wait_for_chrome(rx, Some(url.clone()), None, false),
                        Err(e) => eprintln!("[rs] chrome: {}; opening in the default browser", crate::browser::loggable(&e)),
                    }
                }
                self.dismiss();
                open_in_default_browser(url);
                return; // a typed address is not something to learn a ranking from
            }
            Kind::Chrome { profile, tab, url, learn, asked, .. } => {
                if s.chrome_wait.borrow().is_some() {
                    return; // already sent; a second Return does nothing
                }
                let learned = (!learn.is_empty()).then(|| (asked.clone(), learn.clone()));
                let sent = match tab {
                    Some(tab) => crate::browser::activate_tab(profile, tab),
                    None => crate::browser::open_in_profile(profile, url),
                };
                match sent {
                    Ok(rx) => self.wait_for_chrome(rx, None, learned, false),
                    Err(e) => self.show_chrome_error(&e),
                }
                return;
            }
            Kind::Notice { path } => {
                self.dismiss();
                NSWorkspace::sharedWorkspace().openURL(&NSURL::fileURLWithPath(&ns(path)));
                return;
            }
            Kind::Action { act, .. } => {
                self.run_action(act);
                return;
            }
            Kind::Quit { path, force } => {
                self.dismiss();
                quit_apps(path.as_deref(), *force);
                return;
            }
            Kind::Card { saved, .. } | Kind::Script { saved: saved @ scripts::Saved { keep: true, .. }, .. } => {
                // The card stays, in a window of its own that keeps up to date.
                self.dismiss();
                if let Some(named) = saved.card.as_deref() {
                    crate::cardwindow::open(&saved.alias, named, self.mtm());
                }
                return;
            }
            Kind::Script { saved, argument } => {
                // Hide first; the script may bring another app forward.
                self.dismiss();
                scripts::run(saved, argument, event_log);
                return;
            }
            Kind::Ask { pending: true, .. } => return, // already asked; a second Return does nothing
            Kind::Ask { tool, question, .. } => {
                self.start_ask(tool, question);
                return;
            }
            Kind::Answer { text, .. } => {
                copy_text(text);
                self.dismiss();
                return;
            }
            Kind::Value { copy, .. } => {
                if copy.is_empty() {
                    return; // no rate yet: nothing was shown, so nothing is copied
                }
                copy_text(copy);
                self.dismiss();
                return;
            }
            Kind::Clip { id, .. } => {
                if let Err(error) = clipboard::copy_entry(id) {
                    eprintln!("[rs] clipboard: {error}");
                    return;
                }
                self.dismiss();
                return;
            }
            Kind::File { path, .. } => {
                self.dismiss();
                NSWorkspace::sharedWorkspace().openURL(&NSURL::fileURLWithPath(&ns(path)));
                return;
            }
            Kind::Setting { url, .. } => {
                // Only System Settings' own links are opened from here.
                if url.starts_with("x-apple.systempreferences:") {
                    self.dismiss();
                    if let Some(url) = NSURL::URLWithString(&ns(url)) {
                        NSWorkspace::sharedWorkspace().openURL(&url);
                    }
                }
                return;
            }
            Kind::Brew { token, cask, installed, intent, .. } => {
                if *installed && matches!(intent, BrewIntent::Default) {
                    self.toggle_actions();
                    return;
                }
                let spec = self.brew_spec_for_intent(token, &row.title, *cask, intent);
                self.start_brew(spec);
                return;
            }
            Kind::BrewNav { fill, .. } => {
                self.fill_brew_query(fill);
                return;
            }
            Kind::BrewRun { spec, .. } => {
                self.start_brew(spec.clone());
                return;
            }
            Kind::BrewJob => {
                self.toggle_actions();
                return;
            }
            Kind::BrewDone { ok: false, args, .. } => {
                self.dismiss();
                if let Err(e) = brew::run_in_terminal(args) {
                    eprintln!("[rs] brew terminal: {e}");
                }
                return;
            }
            Kind::BrewDone { output, .. } if !output.trim().is_empty() => {
                if let Some(done) = s.brew_done.borrow_mut().as_mut() {
                    done.show_output = true;
                }
                self.present_inner(true);
                return;
            }
            Kind::BrewDone { .. } => {
                s.brew_done.borrow_mut().take();
                self.present_inner(false);
                return;
            }
            Kind::BrewOutput { text, .. } => {
                copy_text(text);
                self.dismiss();
                return;
            }
            Kind::Hint => return,
        }

        let mut usage = s.usage.borrow_mut();
        usage.record(&query, &row.id, now());
        if let Err(e) = store::save(&usage) {
            eprintln!("[rs] could not save usage: {e}");
        }
    }

    fn brew_spec_for_intent(&self, token: &str, title: &str, cask: bool, intent: &BrewIntent) -> brew::JobSpec {
        match intent {
            BrewIntent::Default => brew::JobSpec::install(token, title, cask, &[]),
            BrewIntent::Install(flags) => brew::JobSpec::install(token, title, cask, flags),
            BrewIntent::Uninstall { zap, force } => brew::JobSpec::uninstall(token, title, cask, *zap, *force),
            BrewIntent::Reinstall => brew::JobSpec::reinstall(token, title, cask),
            BrewIntent::Upgrade { greedy } => brew::JobSpec::upgrade(token, title, cask, *greedy),
            BrewIntent::Info => brew::JobSpec::info(token, title, cask),
            BrewIntent::Pin => brew::JobSpec::pin(token, title, false),
            BrewIntent::Unpin => brew::JobSpec::pin(token, title, true),
            BrewIntent::Cleanup { dry_run } => brew::JobSpec::cleanup(Some(token), *dry_run),
            BrewIntent::Deps => brew::JobSpec::deps(token, title, cask),
            BrewIntent::Uses => brew::JobSpec::uses(token, title),
        }
    }

    // ------------------------------------------------------------ cells

    fn icon(&self, path: &str) -> Retained<NSImage> {
        if let Some(icon) = self.ivars().icons.borrow().get(path) {
            return icon.clone();
        }
        let icon = NSWorkspace::sharedWorkspace().iconForFile(&ns(path));
        self.ivars().icons.borrow_mut().insert(path.to_string(), icon.clone());
        icon
    }

    /// A script's own icon: the picture in a picture file, or what Finder
    /// shows for anything else (an app's icon).
    fn picture(&self, path: &str) -> Retained<NSImage> {
        if let Some(icon) = self.ivars().icons.borrow().get(path) {
            return icon.clone();
        }
        let lower = path.to_lowercase();
        let is_picture = ["png", "jpg", "jpeg", "icns", "tiff", "gif", "heic", "pdf", "svg"].iter().any(|e| lower.ends_with(&format!(".{e}")));
        match is_picture.then(|| NSImage::initWithContentsOfFile(NSImage::alloc(), &ns(path))).flatten() {
            Some(image) => {
                self.ivars().icons.borrow_mut().insert(path.to_string(), image.clone());
                image
            }
            None => self.icon(path),
        }
    }

    /// A System Settings pane's own icon, or System Settings' when it has none.
    fn pane_icon(&self, type_id: &str) -> Retained<NSImage> {
        if type_id.is_empty() {
            return self.icon("/System/Applications/System Settings.app");
        }
        let key = format!("type:{type_id}");
        if let Some(icon) = self.ivars().icons.borrow().get(&key) {
            return icon.clone();
        }
        #[allow(deprecated)]
        let icon = NSWorkspace::sharedWorkspace().iconForFileType(&ns(type_id));
        self.ivars().icons.borrow_mut().insert(key, icon.clone());
        icon
    }

    /// A clipboard image's thumbnail, decoded once. The full image stays on disk.
    fn thumb(&self, id: &str) -> Option<Retained<NSImage>> {
        if let Some(image) = self.ivars().thumbs.borrow().get(id) {
            return Some(image.clone());
        }
        let path = clipboard::thumb_path(id)?;
        let image = NSImage::initWithContentsOfFile(NSImage::alloc(), &ns(&path.to_string_lossy()))?;
        let mut thumbs = self.ivars().thumbs.borrow_mut();
        if thumbs.len() >= 48 {
            thumbs.clear();
        }
        thumbs.insert(id.to_string(), image.clone());
        Some(image)
    }

    /// The row's icon, and whether it is a picture that should fill its frame
    /// (an app, a file, or a clipboard image) rather than a symbol.
    fn row_image(&self, row: &Row) -> (Retained<NSImageView>, bool) {
        let mtm = self.mtm();
        let picture = |image: Retained<NSImage>| (NSImageView::imageViewWithImage(&image, mtm), true);
        match &row.kind {
            Kind::App { .. } => picture(self.icon(&row.id)),
            Kind::File { path, .. } => picture(self.icon(path)),
            Kind::Setting { icon, .. } => picture(self.pane_icon(icon)),
            Kind::Clip { icon_path: Some(path), .. } => picture(self.icon(path)),
            Kind::Quit { path: Some(path), .. } => picture(self.icon(path)),
            Kind::Chrome { tab: Some(_), .. } => picture(self.icon(crate::browser::CHROME_APP)),
            Kind::Script { saved, .. } if saved.icon.is_some() => match scripts::icon_named(saved.icon.as_deref().unwrap_or_default()) {
                scripts::Icon::File(path) => picture(self.picture(&path.to_string_lossy())),
                scripts::Icon::Symbol(name) => {
                    let known = NSImage::imageWithSystemSymbolName_accessibilityDescription(&ns(&name), None).is_some();
                    self.symbol_view(if known { &name } else { "applescript" })
                }
            },
            Kind::Clip { image: true, id, .. } => {
                if let Some(image) = self.thumb(id) {
                    picture(image)
                } else {
                    self.symbol_view("photo")
                }
            }
            kind => {
                let symbol = match kind {
                    Kind::Action { symbol, .. } => symbol,
                    Kind::Ask { .. } => "sparkles",
                    Kind::Script { .. } | Kind::Card { .. } => "applescript",
                    Kind::Quit { force: true, .. } => "exclamationmark.octagon",
                    Kind::Quit { .. } => "xmark.circle",
                    Kind::Hint if row.id == "quit:none" => "xmark.circle",
                    Kind::Hint if row.id == "script:none" => "applescript",
                    Kind::Notice { .. } => "exclamationmark.triangle",
                    Kind::Clip { .. } => "doc.on.clipboard",
                    Kind::Chrome { .. } if row.id == "chrome:google" => "magnifyingglass",
                    Kind::Chrome { .. } => "bookmark",
                    Kind::Brew { outdated: true, .. } => "arrow.up.circle.fill",
                    Kind::Brew { pinned: true, .. } => "pin.fill",
                    Kind::Brew { installed: true, .. } => "checkmark.circle.fill",
                    Kind::Brew { cask: true, .. } => "macwindow",
                    Kind::Brew { .. } => "shippingbox",
                    Kind::BrewNav { symbol, .. } | Kind::BrewRun { symbol, .. } => symbol,
                    Kind::BrewJob => "arrow.triangle.2.circlepath",
                    Kind::BrewDone { ok: true, .. } => "checkmark.seal",
                    Kind::BrewDone { ok: false, .. } => "exclamationmark.triangle",
                    Kind::Hint if row.id == "brew:job" || row.id == "brew:wait" => "arrow.triangle.2.circlepath",
                    Kind::Hint if row.id == "brew:done" || row.id == "brew:uptodate" => "checkmark.seal",
                    Kind::Hint if row.id == "brew:err" => "exclamationmark.triangle",
                    Kind::Hint if row.id == "chrome:error" => "exclamationmark.triangle",
                    Kind::Hint => "info.circle",
                    _ => "globe",
                };
                self.symbol_view(symbol)
            }
        }
    }

    fn symbol_view(&self, name: &str) -> (Retained<NSImageView>, bool) {
        let mtm = self.mtm();
        let view = NSImageView::initWithFrame(NSImageView::alloc(mtm), NSRect::ZERO);
        let symbol = NSImage::imageWithSystemSymbolName_accessibilityDescription(&ns(name), None).and_then(|image| {
            image.imageWithSymbolConfiguration(&objc2_app_kit::NSImageSymbolConfiguration::configurationWithPointSize_weight(
                24.0,
                unsafe { NSFontWeightMedium },
            ))
        });
        view.setImage(symbol.as_deref());
        view.setContentTintColor(Some(&NSColor::secondaryLabelColor()));
        (view, false)
    }

    // ------------------------------------------------------------ ask

    fn ask_row(&self, query: &str, tool: &str, question: &str) -> Row {
        let explicit = (!tool.is_empty()).then_some(tool);
        let resolved = ask::resolve(&self.ivars().config.borrow().ask, ask::Scope::Ask, explicit);
        let run = self.ivars().ask.borrow();
        let run = run.as_ref().filter(|run| run.query == query);
        let (resolved_provider, idle_title, idle_sub) = match &resolved {
            Ok(r) => {
                let heading = r.ask_heading();
                let label = r.display_label();
                let sub = if label != display_name(&r.provider) {
                    format!("{label} · {question}")
                } else {
                    question.to_string()
                };
                (r.provider.clone(), format!("Ask {heading}"), sub)
            }
            Err(why) => {
                let who = explicit.map(display_name).unwrap_or_else(|| "Assistant".to_string());
                (tool.to_string(), format!("{who} unavailable"), why.clone())
            }
        };
        let (title, subtitle, kind) = match run.map(|r| (&r.outcome, r.request.is_some(), &r.label, &r.provider)) {
            Some((Some(Ok(text)), _, label, provider)) => {
                let (height, truncated) = self.answer_height(text);
                return Row {
                    id: "answer".into(),
                    title: text.lines().next().unwrap_or("").to_string(),
                    subtitle: None,
                    kind: Kind::Answer {
                        tool: label.clone(),
                        provider: provider.clone(),
                        text: text.clone(),
                        height,
                        truncated,
                    },
                };
            }
            Some((Some(Err(error)), _, label, provider)) => (
                format!("{label} could not answer"),
                error.clone(),
                Kind::Ask {
                    tool: tool.to_string(),
                    resolved_provider: provider.clone(),
                    question: question.to_string(),
                    pending: false,
                },
            ),
            Some((None, true, label, provider)) => (
                format!("Asking {label}…"),
                question.to_string(),
                Kind::Ask {
                    tool: tool.to_string(),
                    resolved_provider: provider.clone(),
                    question: question.to_string(),
                    pending: true,
                },
            ),
            _ => (
                idle_title,
                idle_sub,
                Kind::Ask {
                    tool: tool.to_string(),
                    resolved_provider: resolved_provider.clone(),
                    question: question.to_string(),
                    pending: false,
                },
            ),
        };
        let row_id = if resolved_provider.is_empty() { "ask:auto".into() } else { format!("ask:{resolved_provider}") };
        Row { id: row_id, title, subtitle: Some(subtitle), kind }
    }

    fn start_ask(&self, tool: &str, question: &str) {
        let s = self.ivars();
        let query = s.query.borrow().trim().to_string();
        let explicit = (!tool.is_empty()).then_some(tool);
        let resolved = ask::resolve(&s.config.borrow().ask, ask::Scope::Ask, explicit);
        self.cancel_ask();
        let run = match resolved {
            Ok(res) => {
                let label = res.ask_heading();
                let provider = res.provider.clone();
                match ask::start_resolved_ask(&res, question) {
                    Ok(request) => AskRun { query, label, provider, request: Some(request), outcome: None },
                    Err(error) => AskRun { query, label, provider, request: None, outcome: Some(Err(error.message)) },
                }
            }
            Err(error) => {
                let label = explicit.map(display_name).unwrap_or_else(|| "Assistant".to_string());
                AskRun { query, label, provider: tool.to_string(), request: None, outcome: Some(Err(error)) }
            }
        };
        let pending = run.request.is_some();
        *s.ask.borrow_mut() = Some(run);
        if pending {
            let timer = unsafe {
                NSTimer::scheduledTimerWithTimeInterval_target_selector_userInfo_repeats(
                    0.1,
                    self,
                    sel!(askTick:),
                    None,
                    true,
                )
            };
            *s.ask_timer.borrow_mut() = Some(timer);
        }
        self.present();
    }

    fn poll_ask(&self) {
        let s = self.ivars();
        let finished = {
            let mut run = s.ask.borrow_mut();
            let Some(run) = run.as_mut() else { return };
            let Some(request) = run.request.as_ref() else { return };
            let outcome = request
                .poll()
                .map(|r| r.map_err(|e| e.message))
                .or_else(|| (request.started.elapsed() > ask::DEADLINE).then(|| Err("no answer in time".to_string())));
            match outcome {
                Some(outcome) => {
                    run.request = None; // dropping the request stops the tool if it is still running
                    run.outcome = Some(outcome);
                    true
                }
                None => false,
            }
        };
        if finished {
            if let Some(timer) = s.ask_timer.borrow_mut().take() {
                timer.invalidate();
            }
            if s.panel.isVisible() {
                self.present();
            }
        }
    }

    fn cancel_ask(&self) {
        let s = self.ivars();
        if let Some(timer) = s.ask_timer.borrow_mut().take() {
            timer.invalidate();
        }
        s.ask.borrow_mut().take(); // dropping a pending request kills the tool
    }

    const ANSWER_WIDTH: f64 = PANEL_W - 36.0 - 34.0;

    fn answer_label(&self, text: &str) -> Retained<NSTextField> {
        let label = NSTextField::wrappingLabelWithString(&ns(text), self.mtm());
        label.setFont(Some(&NSFont::systemFontOfSize(14.0)));
        label.setTextColor(Some(&strong_label(self.mtm())));
        label.setSelectable(false);
        label
    }

    /// Row height for an answer: its text, a heading line and padding, kept
    /// inside the panel. Longer answers are cut off on screen but copied whole.
    fn answer_height(&self, text: &str) -> (f64, bool) {
        let label = self.answer_label(text);
        let size = label
            .cell()
            .map(|c| c.cellSizeForBounds(NSRect::new(NSPoint::ZERO, NSSize::new(Self::ANSWER_WIDTH, 10_000.0))))
            .unwrap_or(NSSize::new(0.0, 20.0));
        let (wanted, limit) = (size.height + 54.0, ROW_H * MAX_ROWS as f64);
        (wanted.clamp(72.0, limit), wanted > limit)
    }

    fn brew_output_label(&self, text: &str) -> Retained<NSTextField> {
        let label = NSTextField::wrappingLabelWithString(&ns(text), self.mtm());
        let font = NSFont::userFixedPitchFontOfSize(12.0).unwrap_or_else(|| NSFont::systemFontOfSize(12.5));
        label.setFont(Some(&font));
        label.setTextColor(Some(&strong_label(self.mtm())));
        label.setSelectable(false);
        label
    }

    fn brew_output_height(&self, text: &str) -> (f64, bool) {
        let trimmed = text.trim();
        let label = self.brew_output_label(trimmed);
        let size = label
            .cell()
            .map(|c| c.cellSizeForBounds(NSRect::new(NSPoint::ZERO, NSSize::new(Self::ANSWER_WIDTH, 10_000.0))))
            .unwrap_or(NSSize::new(0.0, 20.0));
        let (wanted, limit) = (size.height + 54.0, ROW_H * MAX_ROWS as f64);
        (wanted.clamp(72.0, limit), wanted > limit)
    }

    fn brew_output_card(&self, row: &Row, title: &str, text: &str, truncated: bool) -> Retained<NSView> {
        let mtm = self.mtm();
        const CELL_INSET: f64 = 5.5;
        let h = row.height();
        let cell = NSView::initWithFrame(NSView::alloc(mtm), NSRect::new(NSPoint::ZERO, NSSize::new(PANEL_W, h)));
        let frame = NSRect::new(NSPoint::new(18.0 - CELL_INSET, 4.0), NSSize::new(PANEL_W - 36.0, h - 8.0));
        let card = NSBox::initWithFrame(NSBox::alloc(mtm), frame);
        card.setBoxType(NSBoxType::Custom);
        card.setTitlePosition(objc2_app_kit::NSTitlePosition::NoTitle);
        card.setCornerRadius(20.0);
        card.setBorderWidth(1.0);
        let ink = strong_label(mtm);
        card.setBorderColor(&ink.colorWithAlphaComponent(0.2));
        card.setFillColor(&ink.colorWithAlphaComponent(0.12));
        cell.addSubview(&card);

        let top = frame.origin.y + frame.size.height;
        let note = if truncated {
            "return copies all · ⌘K terminal or dismiss"
        } else {
            "return copies · ⌘K terminal or dismiss"
        };
        let heading = NSTextField::labelWithString(&ns(&format!("{title} · {note}")), mtm);
        heading.setFont(Some(&NSFont::systemFontOfSize(11.0)));
        heading.setTextColor(Some(&NSColor::secondaryLabelColor()));
        heading.setLineBreakMode(objc2_app_kit::NSLineBreakMode::ByTruncatingTail);
        heading.setFrame(NSRect::new(NSPoint::new(frame.origin.x + 17.0, top - 26.0), NSSize::new(Self::ANSWER_WIDTH, 15.0)));
        cell.addSubview(&heading);

        let body = self.brew_output_label(text.trim());
        let body_h = h - 8.0 - 46.0;
        if truncated {
            body.setMaximumNumberOfLines((body_h / 15.0).floor() as isize);
            body.setLineBreakMode(objc2_app_kit::NSLineBreakMode::ByTruncatingTail);
        }
        body.setFrame(NSRect::new(
            NSPoint::new(frame.origin.x + 17.0, frame.origin.y + 12.0),
            NSSize::new(Self::ANSWER_WIDTH, body_h),
        ));
        cell.addSubview(&body);
        cell
    }

    fn answer_card(&self, row: &Row, tool: &str, text: &str, truncated: bool) -> Retained<NSView> {
        let mtm = self.mtm();
        const CELL_INSET: f64 = 5.5;
        let h = row.height();
        let cell = NSView::initWithFrame(NSView::alloc(mtm), NSRect::new(NSPoint::ZERO, NSSize::new(PANEL_W, h)));
        let frame = NSRect::new(NSPoint::new(18.0 - CELL_INSET, 4.0), NSSize::new(PANEL_W - 36.0, h - 8.0));
        let card = NSBox::initWithFrame(NSBox::alloc(mtm), frame);
        card.setBoxType(NSBoxType::Custom);
        card.setTitlePosition(objc2_app_kit::NSTitlePosition::NoTitle);
        card.setCornerRadius(20.0);
        card.setBorderWidth(1.0);
        let ink = strong_label(mtm);
        card.setBorderColor(&ink.colorWithAlphaComponent(0.2));
        card.setFillColor(&ink.colorWithAlphaComponent(0.12));
        cell.addSubview(&card);

        let top = frame.origin.y + frame.size.height;
        let note = if truncated {
            "too long to show in full · return copies all of it"
        } else {
            "return copies the answer"
        };
        let heading = NSTextField::labelWithString(&ns(&format!("{tool} · {note}")), mtm);
        heading.setFont(Some(&NSFont::systemFontOfSize(11.0)));
        heading.setTextColor(Some(&NSColor::secondaryLabelColor()));
        heading.setFrame(NSRect::new(NSPoint::new(frame.origin.x + 17.0, top - 26.0), NSSize::new(Self::ANSWER_WIDTH, 15.0)));
        cell.addSubview(&heading);

        let body = self.answer_label(text);
        let body_h = h - 8.0 - 46.0;
        if truncated {
            body.setMaximumNumberOfLines((body_h / 17.0).floor() as isize);
            body.setLineBreakMode(objc2_app_kit::NSLineBreakMode::ByTruncatingTail);
        }
        body.setFrame(NSRect::new(
            NSPoint::new(frame.origin.x + 17.0, frame.origin.y + 12.0),
            NSSize::new(Self::ANSWER_WIDTH, body_h),
        ));
        cell.addSubview(&body);
        cell
    }

    /// Spotlight's result card (DS-6): the expression small, the result under
    /// it, a copy hint at the right, and for a conversion the rate and source.
    fn card(&self, row: &Row, expression: &str, note: Option<&str>) -> Retained<NSView> {
        let mtm = self.mtm();
        const CELL_INSET: f64 = 5.5;
        let h = row.height();
        let cell = NSView::initWithFrame(NSView::alloc(mtm), NSRect::new(NSPoint::ZERO, NSSize::new(PANEL_W, h)));

        let frame = NSRect::new(NSPoint::new(18.0 - CELL_INSET, 4.0), NSSize::new(PANEL_W - 36.0, h - 8.0));
        let card = NSBox::initWithFrame(NSBox::alloc(mtm), frame);
        card.setBoxType(NSBoxType::Custom);
        card.setTitlePosition(objc2_app_kit::NSTitlePosition::NoTitle);
        card.setCornerRadius(20.0);
        card.setBorderWidth(1.0);
        let ink = strong_label(mtm);
        card.setBorderColor(&ink.colorWithAlphaComponent(0.2));
        card.setFillColor(&ink.colorWithAlphaComponent(0.12));
        card.setContentViewMargins(NSSize::new(0.0, 0.0));
        cell.addSubview(&card);

        let width = frame.size.width - 34.0 - 70.0;
        let top = frame.origin.y + frame.size.height;
        let label = |text: &str, size: f64, color: &NSColor, y: f64, height: f64| {
            let l = NSTextField::labelWithString(&ns(text), mtm);
            l.setFont(Some(&NSFont::systemFontOfSize(size)));
            l.setTextColor(Some(color));
            l.setLineBreakMode(objc2_app_kit::NSLineBreakMode::ByTruncatingTail);
            l.setFrame(NSRect::new(NSPoint::new(frame.origin.x + 17.0, y), NSSize::new(width, height)));
            cell.addSubview(&l);
        };
        // A time reads as a place or a conversion, not a sum.
        let head = if row.id == "time" { expression.to_string() } else { format!("{expression} =") };
        label(&head, 13.0, &NSColor::secondaryLabelColor(), top - 30.0, 18.0);
        label(&row.title, 17.0, &strong_label(mtm), top - 54.0, 22.0);
        if let Some(note) = note {
            label(note, 11.0, &NSColor::secondaryLabelColor(), frame.origin.y + 9.0, 15.0);
        }

        let key = NSTextField::labelWithString(&ns("return"), mtm);
        key.setFont(Some(&NSFont::systemFontOfSize(12.0)));
        key.setTextColor(Some(&NSColor::labelColor()));
        key.setAlignment(objc2_app_kit::NSTextAlignment::Center);
        key.setDrawsBackground(true);
        key.setBackgroundColor(Some(&ink.colorWithAlphaComponent(0.2)));
        key.setWantsLayer(true);
        unsafe {
            let layer: Option<Retained<AnyObject>> = msg_send![&*key, layer];
            if let Some(layer) = layer {
                let _: () = msg_send![&*layer, setCornerRadius: 5.0f64];
                let _: () = msg_send![&*layer, setMasksToBounds: true];
            }
        }
        key.sizeToFit();
        let size = NSSize::new(key.frame().size.width + 8.0, 18.0);
        let x = frame.origin.x + frame.size.width - 14.0 - size.width;
        key.setFrame(NSRect::new(NSPoint::new(x, top - 38.0), size));
        cell.addSubview(&key);

        let hint = NSTextField::labelWithString(&ns("Copy"), mtm);
        hint.setFont(Some(&NSFont::systemFontOfSize(11.0)));
        hint.setTextColor(Some(&NSColor::secondaryLabelColor()));
        hint.sizeToFit();
        let hint_size = hint.frame().size;
        hint.setFrame(NSRect::new(NSPoint::new(x - 8.0 - hint_size.width, top - 36.0), hint_size));
        cell.addSubview(&hint);
        cell
    }

    fn cell(&self, row: &Row, selected: bool) -> Retained<NSView> {
        if let Kind::Value { expression, note, .. } = &row.kind {
            return self.card(row, expression, note.as_deref());
        }
        if let Kind::Answer { tool, text, truncated, .. } = &row.kind {
            return self.answer_card(row, tool, text, *truncated);
        }
        if let Kind::BrewOutput { title, text, truncated, .. } = &row.kind {
            return self.brew_output_card(row, title, text, *truncated);
        }
        if let Kind::Card { saved, .. } = &row.kind {
            let card = saved.card.as_deref().and_then(cards::get).unwrap_or_default();
            return cardview::build(&card, PANEL_W, self.mtm());
        }
        let mtm = self.mtm();
        let cell = NSView::initWithFrame(
            NSView::alloc(mtm),
            NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(PANEL_W, ROW_H)),
        );

        // The table insets its cells by CELL_INSET; positions below are from
        // the panel's edge as measured on Spotlight, so that inset is taken off.
        const CELL_INSET: f64 = 5.5;
        // App icon artwork fills about 80% of its canvas: a 44 pt view shows a 36 pt icon.
        let (image, picture) = self.row_image(row);
        image.setImageScaling(if picture { NSImageScaling::ScaleProportionallyUpOrDown } else { NSImageScaling::ScaleNone });
        image.setFrame(NSRect::new(NSPoint::new(13.0 - CELL_INSET, 6.0), NSSize::new(44.0, 44.0)));
        cell.addSubview(&image);

        // Trailing: the action and its key on the selected row; a dot for a running app.
        let mut trailing = PANEL_W - 17.0 - CELL_INSET;
        if selected && !row.action().is_empty() {
            let key = NSTextField::labelWithString(&ns("return"), mtm);
            key.setFont(Some(&NSFont::systemFontOfSize(12.0)));
            key.setTextColor(Some(&NSColor::labelColor()));
            key.setAlignment(objc2_app_kit::NSTextAlignment::Center);
            key.setDrawsBackground(true);
            key.setBackgroundColor(Some(&strong_label(mtm).colorWithAlphaComponent(0.2)));
            key.setWantsLayer(true);
            unsafe {
                let layer: Option<Retained<AnyObject>> = msg_send![&*key, layer];
                if let Some(layer) = layer {
                    let _: () = msg_send![&*layer, setCornerRadius: 5.0f64];
                    let _: () = msg_send![&*layer, setMasksToBounds: true];
                }
            }
            key.sizeToFit();
            let size = NSSize::new(key.frame().size.width + 8.0, 18.0);
            trailing -= size.width;
            key.setFrame(NSRect::new(NSPoint::new(trailing, (ROW_H - size.height) / 2.0), size));
            cell.addSubview(&key);
            trailing -= 8.0;

            let hint = NSTextField::labelWithString(&ns(row.action()), mtm);
            hint.setFont(Some(&NSFont::systemFontOfSize(11.0)));
            hint.setTextColor(Some(&NSColor::secondaryLabelColor()));
            hint.sizeToFit();
            let size = hint.frame().size;
            trailing -= size.width;
            hint.setFrame(NSRect::new(NSPoint::new(trailing, (ROW_H - size.height) / 2.0), size));
            cell.addSubview(&hint);
            trailing -= 10.0;
        }
        if matches!(row.kind, Kind::App { running: true }) {
            let dot = NSTextField::labelWithString(&ns("•"), mtm);
            dot.setFont(Some(&NSFont::systemFontOfSize(13.0)));
            dot.setTextColor(Some(&NSColor::tertiaryLabelColor()));
            dot.sizeToFit();
            let size = dot.frame().size;
            trailing -= size.width;
            dot.setFrame(NSRect::new(NSPoint::new(trailing, (ROW_H - size.height) / 2.0), size));
            cell.addSubview(&dot);
            trailing -= 10.0;
        }

        let title = NSTextField::labelWithString(&ns(&row.title), mtm);
        title.setFont(Some(&NSFont::systemFontOfSize(17.0)));
        title.setTextColor(Some(&strong_label(mtm)));
        title.setLineBreakMode(objc2_app_kit::NSLineBreakMode::ByTruncatingTail);
        let title_x = 68.5 - CELL_INSET;
        let title_y = if row.subtitle.is_some() { 27.0 } else { 17.0 };
        title.setFrame(NSRect::new(NSPoint::new(title_x, title_y), NSSize::new(trailing - title_x, 22.0)));
        if let Some(subtitle) = &row.subtitle {
            let sub = NSTextField::labelWithString(&ns(subtitle), mtm);
            sub.setFont(Some(&NSFont::systemFontOfSize(15.0)));
            sub.setTextColor(Some(&NSColor::secondaryLabelColor()));
            sub.setLineBreakMode(objc2_app_kit::NSLineBreakMode::ByTruncatingTail);
            sub.setFrame(NSRect::new(NSPoint::new(title_x, 7.0), NSSize::new(trailing - title_x, 20.0)));
            cell.addSubview(&sub);
        }
        cell.addSubview(&title);
        cell
    }
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGWindowListCopyWindowInfo(option: u32, relative_to: u32) -> *mut AnyObject;
}

/// Whether `pid` owns a live normal window (on screen or in another Space,
/// excluding hidden tray windows, overlays, and thin menu-bar strips).
fn has_live_window(pid: i32) -> bool {
    const OPTION_ALL: u32 = 0;
    unsafe {
        let list = CGWindowListCopyWindowInfo(OPTION_ALL, 0);
        if list.is_null() {
            return false;
        }
        let list = Retained::from_raw(list).expect("non-null");
        let list: &objc2_foundation::NSArray<objc2_foundation::NSDictionary<NSString, AnyObject>> =
            &*(Retained::as_ptr(&list) as *const _);
        let k_pid = ns("kCGWindowOwnerPID");
        let k_layer = ns("kCGWindowLayer");
        let k_alpha = ns("kCGWindowAlpha");
        let k_num = ns("kCGWindowNumber");
        let k_onscreen = ns("kCGWindowIsOnscreen");
        let k_bounds = ns("kCGWindowBounds");
        let k_w = ns("Width");
        let k_h = ns("Height");

        for info in list.iter() {
            let owner = info
                .objectForKey(&k_pid)
                .and_then(|n| n.downcast::<NSNumber>().ok())
                .map(|n| n.intValue());
            if owner != Some(pid) {
                continue;
            }
            let layer = info
                .objectForKey(&k_layer)
                .and_then(|n| n.downcast::<NSNumber>().ok())
                .map(|n| n.integerValue());
            if layer != Some(0) {
                continue;
            }
            let alpha = info
                .objectForKey(&k_alpha)
                .and_then(|n| n.downcast::<NSNumber>().ok())
                .map(|n| n.doubleValue())
                .unwrap_or(0.0);
            if alpha <= 0.0 {
                continue;
            }
            let (w, h) = info
                .objectForKey(&k_bounds)
                .and_then(|b| b.downcast::<objc2_foundation::NSDictionary>().ok())
                .map(|b| {
                    let dict: &objc2_foundation::NSDictionary<NSString, AnyObject> =
                        &*(Retained::as_ptr(&b) as *const _);
                    let w = dict.objectForKey(&k_w).and_then(|n| n.downcast::<NSNumber>().ok()).map(|n| n.doubleValue()).unwrap_or(0.0);
                    let h = dict.objectForKey(&k_h).and_then(|n| n.downcast::<NSNumber>().ok()).map(|n| n.doubleValue()).unwrap_or(0.0);
                    (w, h)
                })
                .unwrap_or((0.0, 0.0));
            if w <= 40.0 || h <= 40.0 {
                continue;
            }
            let onscreen = info
                .objectForKey(&k_onscreen)
                .and_then(|n| n.downcast::<NSNumber>().ok())
                .is_some_and(|n| n.boolValue());
            if onscreen {
                return true;
            }
            let wid = info
                .objectForKey(&k_num)
                .and_then(|n| n.downcast::<NSNumber>().ok())
                .map(|n| n.integerValue());
            if let Some(wid) = wid
                && crate::spaces::of_window(wid).is_some_and(|sp| !sp.is_empty())
            {
                return true;
            }
        }
        false
    }
}

/// Open `url` with the system's default browser.
fn open_in_default_browser(url: &str) {
    if let Some(url) = NSURL::URLWithString(&ns(url)) {
        NSWorkspace::sharedWorkspace().openURL(&url);
    }
}

/// Switch directly to an already-running app if it is hidden or has a live
/// window (including on another Space). Returns `false` when the app isn't
/// running or has no live windows so the caller can launch/reopen it.
fn switch_to_running_app(bundle_path: &str) -> bool {
    for app in NSWorkspace::sharedWorkspace().runningApplications().iter() {
        if app.activationPolicy() != NSApplicationActivationPolicy::Regular {
            continue;
        }
        let Some(path) = app.bundleURL().and_then(|u| u.path()) else { continue };
        if path.to_string() != bundle_path {
            continue;
        }
        let pid = app.processIdentifier();
        if app.isHidden() || has_live_window(pid) {
            if app.isHidden() {
                app.unhide();
            }
            #[allow(deprecated)]
            let ok = app.activateWithOptions(NSApplicationActivationOptions::ActivateIgnoringOtherApps);
            if ok {
                return true;
            }
        }
    }
    false
}

/// Whether the window server has this window on screen now, in the Space in use.
fn on_screen(window: NSInteger) -> bool {
    const ON_SCREEN_ONLY: u32 = 1;
    unsafe {
        let list = CGWindowListCopyWindowInfo(ON_SCREEN_ONLY, 0);
        if list.is_null() {
            return true; // cannot tell; do not move anything
        }
        let list = Retained::from_raw(list).expect("non-null");
        let list: &objc2_foundation::NSArray<objc2_foundation::NSDictionary<NSString, AnyObject>> = &*(Retained::as_ptr(&list) as *const _);
        let key = ns("kCGWindowNumber");
        list.iter().any(|info| {
            info.objectForKey(&key)
                .and_then(|n| n.downcast::<NSNumber>().ok())
                .is_some_and(|n| n.integerValue() == window)
        })
    }
}

fn hint(id: &str, title: &str) -> Row {
    Row { id: id.into(), title: title.into(), subtitle: None, kind: Kind::Hint }
}

fn clip_row(entry: &clipboard::Entry) -> Row {
    let subtitle = match (entry.detail.is_empty(), entry.pinned) {
        (true, false) => None,
        (true, true) => Some("Pinned".into()),
        (false, false) => Some(entry.detail.clone()),
        (false, true) => Some(format!("{} · Pinned", entry.detail)),
    };
    let icon_path = (entry.kind == clipboard::ClipKind::Files).then(|| entry.files.first().cloned()).flatten();
    Row {
        id: format!("clip:{}", entry.id),
        title: if entry.preview.is_empty() { "Clipboard item".into() } else { entry.preview.clone() },
        subtitle,
        kind: Kind::Clip { id: entry.id.clone(), pinned: entry.pinned, image: entry.kind == clipboard::ClipKind::Image, icon_path },
    }
}

fn file_row(hit: &files::Hit) -> Row {
    Row {
        id: format!("file:{}", hit.path),
        title: hit.name.clone(),
        subtitle: Some(clipboard::pretty_parent(&hit.path)),
        kind: Kind::File { path: hit.path.clone() },
    }
}

/// The apps that are open with a Dock icon, by name: path and name. This
/// app and Finder are left out; neither is something to quit from here.
fn open_apps() -> Vec<(String, String)> {
    let own = own_bundle();
    let mut found: Vec<(String, String)> = Vec::new();
    for app in NSWorkspace::sharedWorkspace().runningApplications().iter() {
        if app.activationPolicy() != NSApplicationActivationPolicy::Regular {
            continue;
        }
        if app.bundleIdentifier().is_some_and(|id| id.to_string() == "com.apple.finder") {
            continue;
        }
        let Some(path) = app.bundleURL().and_then(|u| u.path()).map(|p| p.to_string()) else { continue };
        let Some(name) = app.localizedName().map(|n| n.to_string()) else { continue };
        if own.as_deref() != Some(path.as_str()) && !found.iter().any(|(p, _)| *p == path) {
            found.push((path, name));
        }
    }
    found.sort_by_key(|(_, name)| name.to_lowercase());
    found
}

/// `quit …` and `force quit …`: the open apps the words pick, one row each,
/// then one row for all of them. `all` leaves only that row.
fn quit_rows(force: bool, filter: &str) -> Vec<Row> {
    let verb = if force { "Force Quit" } else { "Quit" };
    let open = open_apps();
    let all = |count: usize| Row {
        id: "quit:all".into(),
        title: format!("{verb} All Apps"),
        subtitle: Some(format!("{count} open, Finder stays{}", if force { " · unsaved changes are lost" } else { "" })),
        kind: Kind::Quit { path: None, force },
    };
    let mut rows: Vec<Row> = if filter == "all" {
        Vec::new()
    } else {
        open.iter()
            .filter(|(_, name)| apps::quit_matches(name, filter))
            .take(MAX_ROWS - 1)
            .map(|(path, name)| Row {
                id: format!("quit:{path}"),
                title: format!("{verb} {name}"),
                subtitle: force.then(|| "Unsaved changes are lost".to_string()),
                kind: Kind::Quit { path: Some(path.clone()), force },
            })
            .collect()
    };
    // All of them is offered with no words typed, with "all", or as it is typed.
    if !open.is_empty() && (filter.is_empty() || "all".starts_with(filter)) {
        rows.push(all(open.len()));
    }
    if rows.is_empty() {
        rows.push(Row {
            id: "quit:none".into(),
            title: if open.is_empty() { "No apps are open".into() } else { "No open app by that name".into() },
            subtitle: None,
            kind: Kind::Hint,
        });
    }
    rows
}

/// Ask the app at `path` to quit, or every open app; `force` does not ask.
fn quit_apps(path: Option<&str>, force: bool) {
    let wanted: Vec<String> = match path {
        Some(path) => vec![path.to_string()],
        None => open_apps().into_iter().map(|(path, _)| path).collect(),
    };
    for app in NSWorkspace::sharedWorkspace().runningApplications().iter() {
        let Some(at) = app.bundleURL().and_then(|u| u.path()).map(|p| p.to_string()) else { continue };
        if wanted.contains(&at) {
            event_log(&format!("{} {at}", if force { "force quit" } else { "quit" }));
            if force { app.forceTerminate() } else { app.terminate() };
        }
    }
}

/// Keep the list inside the fixed window.
/// A saved script as a row: its alias, and under it what it does, or what
/// it is about to be run with.
fn script_row(saved: scripts::Saved, argument: &str) -> Row {
    let does = if saved.description.is_empty() { "Script" } else { saved.description.as_str() };
    let subtitle = if argument.is_empty() { does.to_string() } else { format!("With “{argument}” · {does}") };
    Row {
        id: format!("script:{}", saved.alias),
        title: saved.alias.clone(),
        subtitle: Some(subtitle),
        kind: Kind::Script { saved, argument: argument.to_string() },
    }
}

fn within_budget(mut rows: Vec<Row>) -> Vec<Row> {
    // Clipboard history, Homebrew lists, and Command-K action lists can
    // overflow the viewport and scroll smoothly inside the panel.
    let scrollable = rows.first().is_some_and(|row| {
        matches!(row.kind, Kind::Clip { .. } | Kind::Action { .. }) || row.id.starts_with("brew:")
    });
    // With Chrome rows the list scrolls, so nothing ranked under them is lost.
    if scrollable || rows.iter().any(is_chrome) {
        return rows;
    }
    let mut height = 0.0;
    rows.retain(|row| {
        height += row.height();
        height <= MAX_LIST_H
    });
    rows
}

/// One Chrome tab or bookmark as a row. `asked` is the folded query it
/// matched, for learning.
fn chrome_row(snap: &crate::browser::Snapshot, e: &launcher_core::browser::Entry, asked: &str) -> Row {
    use launcher_core::browser::{EntryKind, host_of};
    let profile = profile_label(snap, &e.profile);
    let host = host_of(&e.url).unwrap_or_default();
    let (what, prefix, tab) = match e.kind {
        EntryKind::Tab => ("Tab", "tab", Some(e.id.clone())),
        EntryKind::Bookmark => ("Bookmark", "bm", None),
    };
    let title = if e.title.trim().is_empty() { host.clone() } else { e.title.clone() };
    Row {
        id: format!("{prefix}:{}:{}", e.profile, e.id),
        title,
        subtitle: Some(format!("{what} · {profile} · {host}")),
        kind: Kind::Chrome { profile: e.profile.clone(), tab, url: e.url.clone(), learn: e.learn_key(), asked: launcher_core::browser::query_key(asked) },
    }
}

/// A profile's name, with its folder when another profile has the same name.
fn profile_label(snap: &crate::browser::Snapshot, dir: &str) -> String {
    let Some(profile) = snap.profiles.iter().find(|p| p.dir == dir) else { return dir.to_string() };
    if snap.profiles.iter().filter(|p| p.name == profile.name).count() > 1 { format!("{} ({dir})", profile.name) } else { profile.name.clone() }
}

/// The id of the marker left where a selected tab was, once it closed.
const CLOSED_TAB: &str = "chrome:closed";

thread_local!(static DESCRIBING: Cell<bool> = const { Cell::new(false) });

/// Whether rows are being listed for `--rows`: nothing may start or stop.
fn describing() -> bool {
    DESCRIBING.get()
}

fn is_chrome(row: &Row) -> bool {
    matches!(row.kind, Kind::Chrome { .. })
}

fn copy_text(text: &str) {
    let pasteboard = NSPasteboard::generalPasteboard();
    pasteboard.clearContents();
    pasteboard.setString_forType(&ns(text), unsafe { NSPasteboardTypeString });
}

/// A zone's offset from UTC, in seconds, at `t` seconds since 1970. `local`
/// is this Mac's zone. Comes from the system's time zone database.
pub fn zone_offset(id: &str, t: i64) -> Option<i32> {
    let zone = if id == "local" { NSTimeZone::localTimeZone() } else { NSTimeZone::timeZoneWithName(&ns(id))? };
    let date = NSDate::dateWithTimeIntervalSince1970(t as f64);
    Some(zone.secondsFromGMTForDate(&date) as i32)
}

/// This app's bundle, when it runs from one.
fn own_bundle() -> Option<String> {
    let path = objc2_foundation::NSBundle::mainBundle().bundlePath().to_string();
    path.ends_with(".app").then_some(path)
}

/// `claude` → `Claude`, `apple` → `Apple Intelligence`.
pub fn display_name(tool: &str) -> String {
    ask::provider_display_name(tool)
}

/// Spotlight draws titles and typed text at full strength, where the system
/// label colour is slightly translucent. Follows the current appearance.
fn strong_label(mtm: MainThreadMarker) -> Retained<NSColor> {
    let dark = objc2_app_kit::NSApplication::sharedApplication(mtm)
        .effectiveAppearance()
        .name()
        .to_string()
        .contains("Dark");
    if dark { NSColor::whiteColor() } else { NSColor::blackColor() }
}

fn running_bundle_paths() -> HashSet<String> {
    let mut set = HashSet::new();
    for app in NSWorkspace::sharedWorkspace().runningApplications().iter() {
        if app.activationPolicy() != NSApplicationActivationPolicy::Regular {
            continue; // helpers and agents are not apps the user switches to
        }
        if let Some(path) = app.bundleURL().and_then(|u| u.path()) {
            set.insert(path.to_string());
        }
    }
    set
}

// ---------------------------------------------------------------- shadow

// The shadow is drawn by a layer behind the glass. Left alone it would also
// darken the glass from underneath, so a mask removes everything inside the
// panel's outline and only the part that spills outside remains.

type CGPath = *mut std::ffi::c_void;

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGPathCreateWithRoundedRect(rect: NSRect, cw: f64, ch: f64, transform: *const std::ffi::c_void) -> CGPath;
    fn CGPathCreateMutable() -> CGPath;
    fn CGPathAddRect(path: CGPath, transform: *const std::ffi::c_void, rect: NSRect);
    fn CGPathAddRoundedRect(path: CGPath, transform: *const std::ffi::c_void, rect: NSRect, cw: f64, ch: f64);
    fn CGPathRelease(path: CGPath);
}

/// How far outside the panel the shadow is allowed to reach.
const SHADOW_REACH: f64 = 90.0;

type PathSetter = unsafe extern "C-unwind" fn(&AnyObject, Sel, CGPath);

fn send_path(target: &AnyObject, selector: Sel, path: CGPath) {
    // CGPathRef arguments are sent directly: msg_send! has no type for them.
    unsafe {
        let send: PathSetter = std::mem::transmute(objc2::ffi::objc_msgSend as unsafe extern "C-unwind" fn());
        send(target, selector, path);
    }
}

/// The panel's outline, `dy` above the layer's origin.
fn outline(w: f64, h: f64, dy: f64) -> CGPath {
    let r = RADIUS.min(h / 2.0);
    unsafe {
        CGPathCreateWithRoundedRect(NSRect::new(NSPoint::new(0.0, dy), NSSize::new(w, h)), r, r, std::ptr::null())
    }
}

/// Everything within SHADOW_REACH of the outline except the outline's interior
/// (used with the even-odd fill rule).
fn ring(w: f64, h: f64, dy: f64) -> CGPath {
    let r = RADIUS.min(h / 2.0);
    unsafe {
        let path = CGPathCreateMutable();
        CGPathAddRect(
            path,
            std::ptr::null(),
            NSRect::new(
                NSPoint::new(-SHADOW_REACH, dy - SHADOW_REACH),
                NSSize::new(w + 2.0 * SHADOW_REACH, h + 2.0 * SHADOW_REACH),
            ),
        );
        CGPathAddRoundedRect(path, std::ptr::null(), NSRect::new(NSPoint::new(0.0, dy), NSSize::new(w, h)), r, r);
        path
    }
}

fn shadow_layers(view: &NSView) -> Option<(Retained<AnyObject>, Retained<AnyObject>)> {
    let layer: Option<Retained<AnyObject>> = unsafe { msg_send![view, layer] };
    let layer = layer?;
    let mask: Option<Retained<AnyObject>> = unsafe { msg_send![&*layer, mask] };
    let mask = match mask {
        Some(mask) => mask,
        None => {
            let class = AnyClass::get(c"CAShapeLayer")?;
            let mask: Retained<AnyObject> = unsafe { msg_send![class, layer] };
            unsafe {
                let _: () = msg_send![&*mask, setFillRule: &*ns("even-odd")];
                let _: () = msg_send![&*layer, setMask: &*mask];
            }
            mask
        }
    };
    Some((layer, mask))
}

/// Size the shadow and its mask for a `w` × `h` panel.
fn update_shadow(view: &NSView, w: f64, h: f64) {
    let Some((layer, mask)) = shadow_layers(view) else { return };
    let (shape, hole) = (outline(w, h, 0.0), ring(w, h, 0.0));
    // Set without implicit animation: the caller steps the size every frame.
    if let Some(class) = AnyClass::get(c"CATransaction") {
        unsafe {
            let _: () = msg_send![class, begin];
            let _: () = msg_send![class, setDisableActions: true];
        }
        send_path(&layer, sel!(setShadowPath:), shape);
        send_path(&mask, sel!(setPath:), hole);
        unsafe {
            let _: () = msg_send![class, commit];
        }
    }
    unsafe {
        CGPathRelease(shape);
        CGPathRelease(hole);
    }
}

// ---------------------------------------------------------------- spring

// Spotlight's resize spring, fitted to a 60 fps recording on macOS 27.2 of
// its field retracting to make room for its buttons: 499 px of travel, target
// first reached after about 165 ms, 8.6% overshoot at about 240 ms, a small
// rebound past the target at about 475 ms, at rest by about 650 ms.
// That is a damping ratio of about 0.62 at about 17 rad/s.
const SPRING_DAMPING_RATIO: f64 = 0.62;
const SPRING_FREQUENCY: f64 = 17.0;
const SPRING_SETTLE: f64 = 0.75;

/// Position of that spring at time `t`, from 0 towards 1, overshooting.
fn spring_progress(t: f64) -> f64 {
    let (z, w) = (SPRING_DAMPING_RATIO, SPRING_FREQUENCY);
    let wd = w * (1.0 - z * z).sqrt();
    1.0 - (-z * w * t).exp() * ((wd * t).cos() + (z * w / wd) * (wd * t).sin())
}

#[cfg(test)]
mod tests {
    use super::{Kind, Row, hint, within_budget, zone_offset};

    #[test]
    fn scrollable_lists_can_extend_past_the_panel_height() {
        let clip_rows = (0..9)
            .map(|index| {
                let id = index.to_string();
                Row {
                    id: id.clone(),
                    title: id.clone(),
                    subtitle: None,
                    kind: Kind::Clip { id, pinned: false, image: false, icon_path: None },
                }
            })
            .collect();
        let clip_rows = within_budget(clip_rows);
        assert_eq!(clip_rows.len(), 9);
        assert_eq!(clip_rows.last().map(|row| row.id.as_str()), Some("8"));

        let brew_rows: Vec<Row> = (0..20)
            .map(|index| Row {
                id: format!("brew:f:pkg-{index}"),
                title: format!("pkg-{index}"),
                subtitle: None,
                kind: Kind::Hint,
            })
            .collect();
        assert_eq!(within_budget(brew_rows).len(), 20);

        let other_rows = (0..9).map(|_| hint("other", "Other result")).collect();
        assert_eq!(within_budget(other_rows).len(), 7);

        // Ten Gmail tabs across profiles all stay, past the 7 rows on screen,
        // and so does a row ranked under them.
        let tab = |n: usize| Row {
            id: format!("tab:Default:{n}"),
            title: "Inbox".into(),
            subtitle: None,
            kind: Kind::Chrome { profile: "Default".into(), tab: Some(n.to_string()), url: "https://mail.google.com/".into(), learn: String::new(), asked: "gmail".into() },
        };
        let mut chrome_rows: Vec<Row> = (0..10).map(tab).collect();
        chrome_rows.push(hint("other", "A fuzzy app"));
        assert_eq!(within_budget(chrome_rows).len(), 11);
    }

    #[test]
    fn every_zone_is_in_the_system_database() {
        for zone in launcher_core::time::zones() {
            assert!(zone_offset(zone.id, 0).is_some(), "{}", zone.id);
        }
        assert_eq!(zone_offset("Asia/Kathmandu", 1_795_321_800), Some(20_700));
        // Sydney: summer time in January, not in July (2026).
        assert_eq!(zone_offset("Australia/Sydney", 1_768_000_000), Some(39_600));
        assert_eq!(zone_offset("Australia/Sydney", 1_783_000_000), Some(36_000));
    }
}
