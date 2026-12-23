//! The menu bar item and the Settings window.
//!
//! Settings is a toolbar window in four tabs: General, Appearance, Search,
//! Advanced. Every control saves to config.toml at once (keeping the file's
//! comments) and the launcher reads it straight back, so a change applies
//! without a restart, the shortcut included.
//!
//! The menu bar icon can be hidden. Settings then stays reachable from the
//! launcher (type "settings") and by opening the app again in Finder.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::ptr::NonNull;

use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Sel};
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, Message, define_class, msg_send, sel};
use objc2_app_kit::{
    NSAlert, NSAlertFirstButtonReturn, NSAlertStyle, NSApplication, NSBackingStoreType, NSBezelStyle, NSBorderType, NSBox, NSBoxType, NSButton, NSColor, NSColorWell,
    NSControlStateValueOff, NSControlStateValueOn, NSEvent, NSEventMask, NSEventModifierFlags, NSFont,
    NSFontWeightMedium, NSImage, NSImageSymbolConfiguration, NSImageView,
    NSMenu, NSMenuItem, NSPopUpButton, NSScrollView, NSSegmentStyle, NSSegmentedControl, NSSlider, NSStatusBar, NSSwitch, NSStatusItem,
    NSTabViewController, NSTabViewControllerTabStyle, NSTabViewItem, NSTableColumn, NSTableView,
    NSTableViewDataSource, NSTextAlignment, NSTextField, NSTextView, NSVariableStatusItemLength, NSView, NSViewController,
    NSWindow, NSWindowCollectionBehavior, NSWindowStyleMask, NSWindowToolbarStyle, NSWorkspace,
};
use objc2_foundation::{NSInteger, NSObject, NSObjectProtocol, NSPoint, NSRect, NSRectEdge, NSSize, NSString, NSTimer, NSURL};

use crate::config;
use crate::{apple_ai, ask, picker, scripts};
use crate::hotkey::Mode;
use crate::theme;
use crate::ui::{Controller, event_log};

fn ns(s: &str) -> Retained<NSString> {
    NSString::from_str(s)
}

// ---------------------------------------------------------------- state

/// Controls that show configuration values, kept to refresh them.
#[derive(Default)]
struct Controls {
    menu_icon: Option<Retained<NSButton>>,
    login: Option<Retained<NSButton>>,
    login_note: Option<Retained<NSTextField>>,
    shortcut: Option<Retained<NSButton>>,
    shortcut_note: Option<Retained<NSTextField>>,
    tap_note: Option<Retained<NSTextField>>,
    tap_button: Option<Retained<NSButton>>,
    theme: Option<Retained<NSPopUpButton>>,
    colour: Option<Retained<NSColorWell>>,
    theme_note: Option<Retained<NSTextField>>,
    strength: Option<Retained<NSSlider>>,
    strength_value: Option<Retained<NSTextField>>,
    animations: Option<Retained<NSButton>>,
    preview_icon: Option<Retained<NSImage>>,
    currency: Option<Retained<NSPopUpButton>>,
    ask_picker: Option<Retained<NSButton>>,
    ask_status: Option<Retained<NSTextField>>,
    ask_priority_scroll: Option<Retained<NSScrollView>>,
    ask_priority_box: Option<Retained<NSView>>,
    /// One switch per plugin, in `plugins::all()`'s order.
    plugins: Vec<Retained<NSSwitch>>,
    learning_note: Option<Retained<NSTextField>>,
    clipboard: Option<Retained<NSButton>>,
    clipboard_note: Option<Retained<NSTextField>>,
    files_key: Option<Retained<NSButton>>,
    files_note: Option<Retained<NSTextField>>,
    brew_key: Option<Retained<NSButton>>,
    brew_note: Option<Retained<NSTextField>>,
    chrome_key: Option<Retained<NSButton>>,
    chrome_note: Option<Retained<NSTextField>>,
    /// The Chrome profile web addresses open in, and the folders its items stand for.
    chrome_profile: Option<Retained<NSPopUpButton>>,
    chrome_dirs: Vec<String>,
    chrome_status: Option<Retained<NSTextField>>,
    /// How long clipboard history keeps unpinned items.
    keep: Option<Retained<NSPopUpButton>>,
    search_files: Option<Retained<NSButton>>,
}

thread_local! {
    static CONTROLLER: RefCell<Option<Retained<Controller>>> = const { RefCell::new(None) };
    static TARGET: RefCell<Option<Retained<Target>>> = const { RefCell::new(None) };
    static STATUS: RefCell<Option<Retained<NSStatusItem>>> = const { RefCell::new(None) };
    static OPEN_ITEM: RefCell<Option<Retained<NSMenuItem>>> = const { RefCell::new(None) };
    static PROBLEM_ITEM: RefCell<Option<Retained<NSMenuItem>>> = const { RefCell::new(None) };
    static ICON_WANTED: Cell<bool> = const { Cell::new(true) };
    static WINDOW: RefCell<Option<Retained<SettingsWindow>>> = const { RefCell::new(None) };
    static TABS: RefCell<Option<Retained<NSTabViewController>>> = const { RefCell::new(None) };
    static CONTROLS: RefCell<Controls> = RefCell::new(Controls::default());
    static PREVIEW: RefCell<Option<theme::Tint>> = const { RefCell::new(None) };
    static LISTS: RefCell<Vec<Retained<PairList>>> = const { RefCell::new(Vec::new()) };
    /// The Plugins tab: its list rows, one page per plugin, and which is showing.
    static PLUGIN_ROWS: RefCell<Vec<PluginRow>> = const { RefCell::new(Vec::new()) };
    static PLUGIN_PANES: RefCell<Vec<Retained<NSView>>> = const { RefCell::new(Vec::new()) };
    static PLUGIN_SHOWN: Cell<NSInteger> = const { Cell::new(0) };
    /// The local key monitor while a shortcut is being recorded.
    static RECORDING: RefCell<Option<Retained<AnyObject>>> = const { RefCell::new(None) };
    /// The plugin whose shortcut is being recorded; `None` for the launcher's.
    static RECORD_MODE: Cell<Option<Mode>> = const { Cell::new(None) };
    /// The Scripts page's editor, what the assistant is doing for it, and the
    /// timer that waits for that.
    static SCRIPT_PANE: RefCell<Option<ScriptPane>> = const { RefCell::new(None) };
    static SCRIPT_WORK: RefCell<Option<ScriptWork>> = const { RefCell::new(None) };
    static SCRIPT_TIMER: RefCell<Option<Retained<NSTimer>>> = const { RefCell::new(None) };
    /// The saved scripts as the Scripts page lists them, and the one open in
    /// the editor (`None`: a new one).
    static SCRIPT_INDEX: RefCell<Vec<scripts::Saved>> = const { RefCell::new(Vec::new()) };
    static SCRIPT_OPEN: RefCell<Option<scripts::Saved>> = const { RefCell::new(None) };
    /// The open script's AppleScript text buffer (kept in sync with `pane.code` when tab 0 is active).
    static SCRIPT_CODE_BUF: RefCell<String> = const { RefCell::new(String::new()) };
    /// What was loaded from disk when opened, to detect unsaved edits.
    static SCRIPT_LOADED_ALIAS: RefCell<String> = const { RefCell::new(String::new()) };
    static SCRIPT_LOADED_CODE: RefCell<String> = const { RefCell::new(String::new()) };
    static SCRIPT_BACK_WARNED: Cell<bool> = const { Cell::new(false) };
    /// Active editor tab: 0 = AppleScript, 1 = Card program.
    static SCRIPT_TAB: Cell<usize> = const { Cell::new(0) };
    /// The open script's card program, as saved or written/edited in this session.
    static SCRIPT_PROGRAM: RefCell<Option<ScriptProgramState>> = const { RefCell::new(None) };
    /// The conversation on the Scripts page.
    static SCRIPT_CHAT: RefCell<Vec<ChatEntry>> = const { RefCell::new(Vec::new()) };
    /// Ordered installed/available provider IDs currently shown in Settings › Plugins › Ask.
    static ASK_PRIORITY_IDS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };

    /// Set while controls are being filled in, so their actions do not save.
    static SYNCING: Cell<bool> = const { Cell::new(false) };
}

fn controller() -> Option<Retained<Controller>> {
    CONTROLLER.with_borrow(|c| c.clone())
}

/// Save with `write`, then have the launcher read the file back.
fn save(what: &str, write: impl FnOnce() -> std::io::Result<()>) -> bool {
    if SYNCING.get() {
        return false;
    }
    match write() {
        Ok(()) => {
            if let Some(c) = controller() {
                c.apply_settings();
            }
            true
        }
        Err(e) => {
            event_log(&format!("could not save {what}: {e}"));
            false
        }
    }
}

// ---------------------------------------------------------------- menu bar

/// Build the menu bar item: Open (showing the shortcut), Settings…, Quit.
pub fn install(controller: &Controller, mtm: MainThreadMarker) {
    CONTROLLER.set(Some(controller.retain()));
    TARGET.set(Some(Target::new(mtm)));
    let status = NSStatusBar::systemStatusBar().statusItemWithLength(NSVariableStatusItemLength);
    if let Some(button) = status.button(mtm) {
        // The system magnifying glass, drawn as a template so it follows the
        // menu bar's appearance like the icons beside it.
        match symbol("magnifyingglass", 14.0) {
            Some(image) => {
                image.setTemplate(true);
                button.setImage(Some(&image));
                button.setTitle(&ns(""));
            }
            None => button.setTitle(&ns("⌕")),
        }
    }

    let menu = NSMenu::new(mtm);
    let item = |title: &str, action: Option<Sel>, key: &str| unsafe {
        NSMenuItem::initWithTitle_action_keyEquivalent(NSMenuItem::alloc(mtm), &ns(title), action, &ns(key))
    };
    let target: &AnyObject = controller;
    let open = item("Open Rusty Spotlight", Some(sel!(showPanel:)), "");
    unsafe { open.setTarget(Some(target)) };
    menu.addItem(&open);
    let problem = item("", None, "");
    problem.setEnabled(false);
    menu.addItem(&problem);
    let settings = item("Settings…", Some(sel!(showSettings:)), ",");
    unsafe { settings.setTarget(Some(target)) };
    menu.addItem(&settings);
    menu.addItem(&NSMenuItem::separatorItem(mtm));
    menu.addItem(&item("Quit Rusty Spotlight", Some(sel!(terminate:)), "q"));
    status.setMenu(Some(&menu));
    status.setVisible(ICON_WANTED.get());
    STATUS.set(Some(status));
    OPEN_ITEM.set(Some(open));
    PROBLEM_ITEM.set(Some(problem));
    shortcut_changed();
}

fn symbol(name: &str, size: f64) -> Option<Retained<NSImage>> {
    let image = NSImage::imageWithSystemSymbolName_accessibilityDescription(&ns(name), Some(&ns("Rusty Spotlight")))?;
    let config = NSImageSymbolConfiguration::configurationWithPointSize_weight(size, unsafe { NSFontWeightMedium });
    image.imageWithSymbolConfiguration(&config)
}

/// The shortcut changed or failed: update the menu and the General tab.
fn shortcut_changed() {
    let current = crate::hotkey::current();
    OPEN_ITEM.with_borrow(|i| {
        if let Some(open) = i {
            match &current {
                // Drawn only, as a reminder: the global shortcut does the work.
                Some(s) => {
                    open.setKeyEquivalent(&ns(&s.key));
                    open.setKeyEquivalentModifierMask(s.menu_mods());
                }
                None => open.setKeyEquivalent(&ns("")),
            }
        }
    });
    let problem = crate::hotkey::problem();
    PROBLEM_ITEM.with_borrow(|i| {
        if let Some(item) = i {
            item.setTitle(&ns(problem.as_deref().unwrap_or("")));
            item.setHidden(problem.is_none());
        }
    });
    CONTROLS.with_borrow(|c| {
        if let Some(button) = &c.shortcut {
            button.setTitle(&ns(&current.map(|s| s.name).unwrap_or_else(|| "None".into())));
        }
        for mode in Mode::ALL {
            if let Some(button) = mode_button(c, mode) {
                button.setTitle(&ns(&crate::hotkey::mode_current(mode).map(|s| s.name).unwrap_or_else(|| "None".into())));
            }
        }
    });
}

/// Show or hide the icon. Called whenever the configuration is read.
pub fn set_icon_visible(visible: bool) {
    if ICON_WANTED.replace(visible) != visible {
        event_log(if visible { "menu bar icon shown" } else { "menu bar icon hidden" });
    }
    STATUS.with_borrow(|s| {
        if let Some(s) = s {
            s.setVisible(visible);
        }
    });
}

// ---------------------------------------------------------------- window

define_class!(
    #[unsafe(super(NSWindow))]
    #[thread_kind = MainThreadOnly]
    #[name = "RSSettingsWindow"]
    pub struct SettingsWindow;

    impl SettingsWindow {
        // An agent app has no menu bar, so Command-W and Escape are handled here.
        #[unsafe(method(performKeyEquivalent:))]
        fn perform_key_equivalent(&self, event: &NSEvent) -> bool {
            self.close_shortcut(event) || self.edit_shortcut(event) || unsafe { msg_send![super(self), performKeyEquivalent: event] }
        }

        #[unsafe(method(cancelOperation:))]
        fn cancel_operation(&self, _sender: Option<&AnyObject>) {
            if RECORDING.with_borrow(Option::is_none) {
                self.close();
            }
        }

        #[unsafe(method(resignKeyWindow))]
        fn resign_key_window(&self) {
            let _: () = unsafe { msg_send![super(self), resignKeyWindow] };
            stop_recording(None);
        }
    }
);

impl SettingsWindow {
    fn close_shortcut(&self, event: &NSEvent) -> bool {
        let flags = event.modifierFlags() & NSEventModifierFlags::DeviceIndependentFlagsMask;
        let key = event.charactersIgnoringModifiers().map(|c| c.to_string());
        let close = flags == NSEventModifierFlags::Command && key.as_deref() == Some("w");
        if close {
            self.close();
        }
        close
    }

    /// Copy, paste and the rest come from the Edit menu in an ordinary app.
    /// There is none here, so the shortcuts are sent on to whatever is
    /// being edited.
    fn edit_shortcut(&self, event: &NSEvent) -> bool {
        let flags = event.modifierFlags() & NSEventModifierFlags::DeviceIndependentFlagsMask;
        let shifted = NSEventModifierFlags::Command | NSEventModifierFlags::Shift;
        let key = event.charactersIgnoringModifiers().map(|c| c.to_string().to_lowercase());
        let action = match (key.as_deref(), flags) {
            (Some("v"), f) if f == NSEventModifierFlags::Command => sel!(paste:),
            (Some("c"), f) if f == NSEventModifierFlags::Command => sel!(copy:),
            (Some("x"), f) if f == NSEventModifierFlags::Command => sel!(cut:),
            (Some("a"), f) if f == NSEventModifierFlags::Command => sel!(selectAll:),
            (Some("z"), f) if f == NSEventModifierFlags::Command => sel!(undo:),
            (Some("z"), f) if f == shifted => sel!(redo:),
            _ => return false,
        };
        let sender: &AnyObject = self;
        unsafe { NSApplication::sharedApplication(self.mtm()).sendAction_to_from(action, None, Some(sender)) }
    }
}

// ---------------------------------------------------------------- actions

define_class!(
    /// Target of every control in the Settings window.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "RSSettingsTarget"]
    struct Target;

    unsafe impl NSObjectProtocol for Target {}

    impl Target {
        #[unsafe(method(menuIconChanged:))]
        fn menu_icon_changed(&self, sender: &NSButton) {
            let on = sender.state() == NSControlStateValueOn;
            save("menu_bar_icon", || config::set_value("menu_bar_icon", if on { "true" } else { "false" }));
        }

        #[unsafe(method(loginChanged:))]
        fn login_changed(&self, sender: &NSButton) {
            set_login(sender.state() == NSControlStateValueOn);
            sync();
        }

        #[unsafe(method(recordShortcut:))]
        fn record_shortcut(&self, _sender: Option<&AnyObject>) {
            start_recording(None);
        }

        #[unsafe(method(recordClipboard:))]
        fn record_clipboard(&self, _sender: Option<&AnyObject>) {
            start_recording(Some(Mode::Clipboard));
        }

        #[unsafe(method(keepChanged:))]
        fn keep_changed(&self, sender: &NSPopUpButton) {
            if let Some((_, days)) = KEEP.get(sender.indexOfSelectedItem() as usize) {
                save("clipboard keep_days", || config::set_table_value("plugins.clipboard", "keep_days", &days.to_string()));
            }
        }

        #[unsafe(method(recordBrew:))]
        fn record_brew(&self, _sender: Option<&AnyObject>) {
            start_recording(Some(Mode::Brew));
        }

        #[unsafe(method(recordChrome:))]
        fn record_chrome(&self, _sender: Option<&AnyObject>) {
            start_recording(Some(Mode::Chrome));
        }

        #[unsafe(method(chromeProfileChanged:))]
        fn chrome_profile_changed(&self, sender: &NSPopUpButton) {
            let index = sender.indexOfSelectedItem();
            let dir = CONTROLS.with_borrow(|c| usize::try_from(index).ok().and_then(|i| c.chrome_dirs.get(i).cloned()));
            if let Some(dir) = dir {
                save("chrome default_profile", || config::set_table_value("plugins.chrome", "default_profile", &config::quote(&dir)));
            }
        }

        #[unsafe(method(recordFiles:))]
        fn record_files(&self, _sender: Option<&AnyObject>) {
            start_recording(Some(Mode::Files));
        }

        #[unsafe(method(filesChanged:))]
        fn files_changed(&self, sender: &NSButton) {
            let on = sender.state() == NSControlStateValueOn;
            save("files ambient", || config::set_table_value("plugins.files", "ambient", if on { "true" } else { "false" }));
        }

        #[unsafe(method(openInputMonitoring:))]
        fn open_input_monitoring(&self, _sender: Option<&AnyObject>) {
            crate::keytap::open_settings();
        }

        #[unsafe(method(themeChanged:))]
        fn theme_changed(&self, sender: &NSPopUpButton) {
            let index = sender.indexOfSelectedItem().max(0) as usize;
            let value = match THEMES.get(index) {
                Some((_, "custom")) => {
                    // Show the colour picker straight away: the choice is the colour.
                    CONTROLS.with_borrow(|c| {
                        if let Some(w) = &c.colour {
                            w.setHidden(false);
                            w.activate(true);
                        }
                    });
                    colour_hex()
                }
                Some((_, value)) => value.to_string(),
                None => return,
            };
            save("theme", || config::set_value("theme", &config::quote(&value)));
            sync();
        }

        #[unsafe(method(colourChanged:))]
        fn colour_changed(&self, _sender: Option<&AnyObject>) {
            let value = colour_hex();
            save("theme", || config::set_value("theme", &config::quote(&value)));
            sync();
        }

        #[unsafe(method(strengthChanged:))]
        fn strength_changed(&self, sender: &NSSlider) {
            let value = format!("{:.2}", sender.doubleValue());
            save("theme_strength", || config::set_value("theme_strength", &config::quote(&value)));
            sync();
        }

        #[unsafe(method(animationsChanged:))]
        fn animations_changed(&self, sender: &NSButton) {
            let on = sender.state() == NSControlStateValueOn;
            save("animations", || config::set_value("animations", if on { "true" } else { "false" }));
        }

        #[unsafe(method(currencyChanged:))]
        fn currency_changed(&self, sender: &NSPopUpButton) {
            if let Some(title) = sender.titleOfSelectedItem() {
                let code = title.to_string().split_whitespace().next().unwrap_or("INR").to_string();
                save("default_currency", || config::set_value("default_currency", &config::quote(&code)));
            }
        }

        #[unsafe(method(askPickerClicked:))]
        fn ask_picker_clicked(&self, sender: &NSButton) {
            open_ask_picker(sender, ask::Scope::Ask);
        }

        #[unsafe(method(askPriorityUp:))]
        fn ask_priority_up(&self, sender: &NSButton) {
            move_ask_priority(sender.tag() as usize, -1);
        }

        #[unsafe(method(askPriorityDown:))]
        fn ask_priority_down(&self, sender: &NSButton) {
            move_ask_priority(sender.tag() as usize, 1);
        }

        #[unsafe(method(scriptPickerClicked:))]
        fn script_picker_clicked(&self, sender: &NSButton) {
            open_ask_picker(sender, ask::Scope::Scripts);
        }

        #[unsafe(method(pluginChanged:))]
        fn plugin_changed(&self, sender: &NSSwitch) {
            let on = sender.state() == NSControlStateValueOn;
            if let Some(meta) = crate::plugins::all().nth(sender.tag() as usize) {
                let table = format!("plugins.{}", meta.id);
                save(meta.id, || config::set_table_value(&table, "enabled", if on { "true" } else { "false" }));
                event_log(&format!("plugin {}: {}", meta.id, if on { "on" } else { "off" }));
            }
        }

        #[unsafe(method(pluginRowClicked:))]
        fn plugin_row_clicked(&self, sender: &NSButton) {
            select_plugin(sender.tag());
        }

        #[unsafe(method(scriptOpen:))]
        fn script_open(&self, sender: &NSButton) {
            let saved = SCRIPT_INDEX.with_borrow(|list| list.get(sender.tag() as usize).cloned());
            if saved.is_some() {
                script_open(saved);
            }
        }

        #[unsafe(method(scriptNew:))]
        fn script_new(&self, _sender: Option<&AnyObject>) {
            script_open(None);
        }

        #[unsafe(method(scriptBack:))]
        fn script_back(&self, _sender: Option<&AnyObject>) {
            script_back();
        }

        #[unsafe(method(scriptTabChanged:))]
        fn script_tab_changed(&self, sender: &NSSegmentedControl) {
            let tab = sender.selectedSegment().max(0) as usize;
            script_switch_tab(tab);
        }

        #[unsafe(method(scriptSend:))]
        fn script_send(&self, _sender: Option<&AnyObject>) {
            if SCRIPT_WORK.with_borrow(|w| matches!(w, Some(ScriptWork::Answering { .. }))) {
                script_cancel();
            } else {
                script_send();
            }
        }

        // The Scripts page's message box: it grows with what is typed, and
        // Return sends (Shift-Return starts a new line).
        #[unsafe(method(textDidChange:))]
        fn text_did_change(&self, notification: Option<&AnyObject>) {
            let is_input = notification.and_then(|n| {
                let obj: Option<Retained<AnyObject>> = unsafe { msg_send![n, object] };
                obj
            }).is_some_and(|obj| {
                SCRIPT_PANE.with_borrow(|p| p.as_ref().is_some_and(|p| std::ptr::eq(Retained::as_ptr(&obj) as *const (), Retained::as_ptr(&p.input) as *const ())))
            });
            if is_input {
                script_input_layout();
            } else {
                // User edited the script or card program buffer directly.
                SCRIPT_BACK_WARNED.set(false);
                if SCRIPT_TAB.get() == 1 {
                    let text = SCRIPT_PANE.with_borrow(|p| p.as_ref().map(|p| p.code.string().to_string())).unwrap_or_default();
                    SCRIPT_PROGRAM.with_borrow_mut(|prog| {
                        if let Some(p) = prog {
                            if p.text != text {
                                p.text = text;
                                p.dirty = true;
                            }
                        }
                    });
                } else {
                    script_sync_tab_visibility();
                }
            }
        }

        #[unsafe(method(textView:doCommandBySelector:))]
        fn text_view_do_command(&self, view: &NSTextView, command: Sel) -> bool {
            let is_input = SCRIPT_PANE.with_borrow(|p| {
                p.as_ref().is_some_and(|p| std::ptr::eq(view as *const NSTextView, Retained::as_ptr(&p.input)))
            });
            let shift = NSApplication::sharedApplication(self.mtm())
                .currentEvent()
                .is_some_and(|e| e.modifierFlags().contains(NSEventModifierFlags::Shift));
            // Anything else, Shift-Return included, is the text view's to handle.
            let sends = is_input && command == sel!(insertNewline:) && !shift;
            if sends {
                script_send();
            }
            sends
        }

        #[unsafe(method(scriptSave:))]
        fn script_save(&self, _sender: Option<&AnyObject>) {
            script_save();
        }

        #[unsafe(method(scriptDelete:))]
        fn script_delete(&self, _sender: Option<&AnyObject>) {
            script_delete();
        }

        #[unsafe(method(scriptTick:))]
        fn script_tick(&self, _timer: Option<&AnyObject>) {
            script_tick();
        }

        #[unsafe(method(openConfigFile:))]
        fn open_config_file(&self, _sender: Option<&AnyObject>) {
            if let Some(path) = config::path() {
                NSWorkspace::sharedWorkspace().openURL(&NSURL::fileURLWithPath(&ns(&path.to_string_lossy())));
            }
        }

        #[unsafe(method(showLog:))]
        fn show_log(&self, _sender: Option<&AnyObject>) {
            let path = home().join("Library/Logs/rusty-spotlight/launcher.log");
            let urls = objc2_foundation::NSArray::from_retained_slice(&[NSURL::fileURLWithPath(&ns(&path.to_string_lossy()))]);
            NSWorkspace::sharedWorkspace().activateFileViewerSelectingURLs(&urls);
        }

        #[unsafe(method(resetLearning:))]
        fn reset_learning(&self, _sender: Option<&AnyObject>) {
            let done = controller().map(|c| c.reset_learning());
            let text = match done {
                Some(Ok(())) => "Cleared. Results are ranked by name until you use them again.".to_string(),
                Some(Err(e)) => format!("Could not clear: {e}"),
                None => String::new(),
            };
            CONTROLS.with_borrow(|c| {
                if let Some(note) = &c.learning_note {
                    note.setStringValue(&ns(&text));
                }
            });
        }
    }
);

impl Target {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        unsafe { msg_send![Self::alloc(mtm), init] }
    }
}

fn target() -> Retained<AnyObject> {
    TARGET.with_borrow(|t| Retained::into_super(Retained::into_super(t.clone().expect("installed"))))
}

fn home() -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
}

// ---------------------------------------------------------------- shortcut recording

fn mode_button(c: &Controls, mode: Mode) -> Option<&Retained<NSButton>> {
    match mode {
        Mode::Clipboard => c.clipboard.as_ref(),
        Mode::Files => c.files_key.as_ref(),
        Mode::Brew => c.brew_key.as_ref(),
        Mode::Chrome => c.chrome_key.as_ref(),
    }
}

fn mode_hint(mode: Mode) -> &'static str {
    match mode {
        Mode::Clipboard => CLIP_HINT,
        Mode::Files => FILES_HINT,
        Mode::Brew => BREW_HINT,
        Mode::Chrome => CHROME_HINT,
    }
}

fn start_recording(mode: Option<Mode>) {
    if RECORDING.with_borrow(Option::is_some) {
        return;
    }
    RECORD_MODE.set(mode);
    // Neither shortcut may open the panel while one is being replaced.
    crate::hotkey::pause(true);
    let hint = "Press the new shortcut, or Escape to keep the current one.";
    match mode {
        Some(mode) => note_mode(mode, hint, false),
        None => note_shortcut(hint, false),
    }
    CONTROLS.with_borrow(|c| {
        let button = match mode {
            Some(mode) => mode_button(c, mode),
            None => c.shortcut.as_ref(),
        };
        if let Some(button) = button {
            button.setTitle(&ns("Type shortcut…"));
        }
    });
    let block = block2::RcBlock::new(|event: NonNull<NSEvent>| -> *mut NSEvent {
        let event = unsafe { event.as_ref() };
        let keycode = event.keyCode();
        if keycode == 53 {
            stop_recording(None);
            return std::ptr::null_mut();
        }
        let flags = event.modifierFlags() & NSEventModifierFlags::DeviceIndependentFlagsMask;
        match crate::hotkey::from_event(flags, keycode) {
            Ok(shortcut) => stop_recording(Some(shortcut)),
            Err(why) => match RECORD_MODE.get() {
                Some(mode) => note_mode(mode, &why, true),
                None => note_shortcut(&why, true),
            },
        }
        std::ptr::null_mut()
    });
    let monitor = unsafe { NSEvent::addLocalMonitorForEventsMatchingMask_handler(NSEventMask::KeyDown, &block) };
    RECORDING.set(monitor);
}

/// End recording: apply `shortcut`, or with `None` keep the current one.
fn stop_recording(shortcut: Option<crate::hotkey::Shortcut>) {
    let Some(monitor) = RECORDING.take() else { return };
    unsafe { NSEvent::removeMonitor(&monitor) };
    let mode = RECORD_MODE.replace(None);
    crate::hotkey::pause(false);
    if let Some(mode) = mode {
        match shortcut {
            None => note_mode(mode, mode_hint(mode), false),
            Some(s) => match crate::hotkey::set_mode(mode, &s.text) {
                Ok(()) => {
                    let saved = config::set_table_value(&format!("plugins.{}", mode.id()), "hotkey", &config::quote(&s.text));
                    match saved {
                        Ok(()) => note_mode(mode, &format!("Saved. {} opens {}.", s.name, mode.opens()), false),
                        Err(e) => note_mode(mode, &format!("Working, but not saved: {e}"), true),
                    }
                }
                Err(e) => note_mode(mode, &format!("{e}. The previous shortcut is kept."), true),
            },
        }
    } else {
        match shortcut {
            None => note_shortcut(SHORTCUT_HINT, false),
            Some(s) => match crate::hotkey::change(&s) {
                Ok(()) => {
                    let saved = config::set_value("hotkey", &config::quote(&s.text));
                    match saved {
                        Ok(()) => note_shortcut(&format!("Saved. {} opens Rusty Spotlight now.", s.name), false),
                        Err(e) => note_shortcut(&format!("Working, but not saved: {e}"), true),
                    }
                }
                Err(e) => note_shortcut(&format!("{e}. The previous shortcut is kept."), true),
            },
        }
    }
    shortcut_changed();
}

const SHORTCUT_HINT: &str = "Click to record a new shortcut. For Command-Space, first turn off Spotlight’s own in System Settings › Keyboard › Keyboard Shortcuts.";

const CLIP_HINT: &str = "Click to record a shortcut that opens the panel straight into clipboard history; none is set until you do. For Shift-Command-Space, untick Ask Siri about active window under Keyboard Shortcuts › Screenshots.";

const FILES_HINT: &str = "Click to record a shortcut that opens the panel straight into file search, with no “file” to type first.";

const CHROME_HINT: &str = "Opens the panel on Chrome tabs and bookmarks only. Nothing typed lists every open tab; Shift-Return picks the profile; Command-Return searches Google.";

/// One line per Chrome profile: what Rusty Spotlight sees of it.
fn chrome_status_text() -> String {
    let snap = crate::browser::snapshot();
    if !crate::browser::running() {
        return "Chrome tabs start with the app: turn the plugin on, then quit and reopen Rusty Spotlight.".into();
    }
    let mut lines: Vec<String> = snap
        .profiles
        .iter()
        .map(|p| {
            let state = if p.connected { format!("connected, {} tabs", p.tabs) } else { "bookmarks only (extension not connected)".to_string() };
            format!("{} ({}): {state}, {} bookmarks", p.name, p.dir, p.bar_bookmarks)
        })
        .collect();
    lines.sort();
    lines.join("\n")
}

const BREW_HINT: &str = "Click to record a shortcut that opens the panel straight into Homebrew search, with no “brew” to type first.";

fn note_mode(mode: Mode, text: &str, warning: bool) {
    CONTROLS.with_borrow(|c| {
        let note = match mode {
            Mode::Clipboard => &c.clipboard_note,
            Mode::Files => &c.files_note,
            Mode::Brew => &c.brew_note,
            Mode::Chrome => &c.chrome_note,
        };
        if let Some(note) = note {
            note.setStringValue(&ns(text));
            let colour = if warning { NSColor::systemRedColor() } else { NSColor::secondaryLabelColor() };
            note.setTextColor(Some(&*colour));
        }
    });
}

fn note_shortcut(text: &str, warning: bool) {
    CONTROLS.with_borrow(|c| {
        if let Some(note) = &c.shortcut_note {
            note.setStringValue(&ns(text));
            let colour = if warning { NSColor::systemRedColor() } else { NSColor::secondaryLabelColor() };
            note.setTextColor(Some(&*colour));
        }
    });
}

// ---------------------------------------------------------------- start at login

const AGENT: &str = "local.rusty-spotlight";

unsafe extern "C" {
    fn getuid() -> u32;
}

fn agent_plist() -> PathBuf {
    home().join(format!("Library/LaunchAgents/{AGENT}.plist"))
}

#[link(name = "ServiceManagement", kind = "framework")]
unsafe extern "C" {}

/// The app's own login item (SMAppService.mainApp), for a copy installed as
/// an app without scripts/install.sh's LaunchAgent, e.g. from Homebrew.
/// `None` when running from a build folder, which can't be a login item.
fn login_service() -> Option<Retained<AnyObject>> {
    let exe = std::env::current_exe().ok()?;
    if !exe.to_string_lossy().contains(".app/Contents/MacOS/") {
        return None;
    }
    let class = objc2::runtime::AnyClass::get(c"SMAppService")?;
    unsafe { msg_send![class, mainAppService] }
}

/// Whether the app opens at login. `None` when it can't, e.g. when running
/// from a build folder.
fn login_enabled() -> Option<bool> {
    if !agent_plist().exists() {
        let service = login_service()?;
        // SMAppServiceStatus: 1 is enabled.
        let status: NSInteger = unsafe { msg_send![&*service, status] };
        return Some(status == 1);
    }
    let out = std::process::Command::new("/bin/launchctl")
        .args(["print-disabled", &format!("gui/{}", unsafe { getuid() })])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let line = text.lines().find(|l| l.contains(&format!("\"{AGENT}\"")));
    // Listed as "=> disabled" (or "=> true" on older systems) when switched off.
    Some(!line.is_some_and(|l| l.contains("disabled") || l.contains("true")))
}

fn set_login(on: bool) {
    let ok = if agent_plist().exists() {
        let verb = if on { "enable" } else { "disable" };
        std::process::Command::new("/bin/launchctl")
            .args([verb, &format!("gui/{}/{AGENT}", unsafe { getuid() })])
            .status()
            .is_ok_and(|s| s.success())
    } else if let Some(service) = login_service() {
        let no_error = std::ptr::null_mut::<*mut AnyObject>();
        unsafe {
            if on {
                msg_send![&*service, registerAndReturnError: no_error]
            } else {
                msg_send![&*service, unregisterAndReturnError: no_error]
            }
        }
    } else {
        false
    };
    event_log(&format!("open at login: {}", if !ok { "could not change" } else if on { "on" } else { "off" }));
}

/// Open at login starts on, as it does for scripts/install.sh. A copy
/// installed as an app has nothing to switch it on, so its first run does,
/// once; after that the switch in Settings decides.
pub fn first_run() {
    if agent_plist().exists() || login_service().is_none() {
        return;
    }
    let marker = home().join("Library/Application Support/rusty-spotlight/login-item-set");
    if marker.exists() {
        return;
    }
    if let Some(folder) = marker.parent() {
        let _ = std::fs::create_dir_all(folder);
    }
    if std::fs::write(&marker, "").is_ok() {
        set_login(true);
    }
}

// ---------------------------------------------------------------- appearance helpers

/// Choices in the Glass colour menu and their `theme` values.
const THEMES: [(&str, &str); 5] = [
    ("Follow selection", "selection"),
    ("Aurora", "aurora"),
    ("Accent colour", "accent"),
    ("Custom colour", "custom"),
    ("None", "none"),
];

/// What each choice in THEMES does, shown under the menu.
const THEME_NOTES: [&str; 5] = [
    "Takes the selected app’s colour, or one per kind of result, and fades as you move.",
    "Drifts slowly through blues, violets and pinks while the panel is open.",
    "Your accent colour from System Settings › Appearance.",
    "One colour of your choice. Click the swatch to change it.",
    "Plain glass, as Spotlight has it.",
];

const CURRENCIES: &[&str] = &[
    "INR  Indian rupee", "USD  US dollar", "AED  UAE dirham", "AUD  Australian dollar", "NPR  Nepalese rupee",
    "EUR  Euro", "GBP  British pound", "JPY  Japanese yen", "CAD  Canadian dollar", "SGD  Singapore dollar",
    "CHF  Swiss franc", "CNY  Chinese yuan", "SAR  Saudi riyal", "QAR  Qatari riyal", "MYR  Malaysian ringgit",
    "THB  Thai baht", "BDT  Bangladeshi taka", "PKR  Pakistani rupee", "LKR  Sri Lankan rupee",
];

fn colour_hex() -> String {
    CONTROLS.with_borrow(|c| {
        let colour = c.colour.as_ref().map(|w| w.color());
        let rgb = colour
            .and_then(|c| c.colorUsingColorSpace(&objc2_app_kit::NSColorSpace::sRGBColorSpace()))
            .map(|c| (c.redComponent(), c.greenComponent(), c.blueComponent()))
            .unwrap_or((0.49, 0.36, 1.0));
        let byte = |v: f64| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
        format!("#{:02x}{:02x}{:02x}", byte(rgb.0), byte(rgb.1), byte(rgb.2))
    })
}

fn strength_word(value: f64) -> &'static str {
    match value {
        v if v < 0.35 => "Subtle",
        v if v < 0.62 => "Mild",
        v if v < 0.87 => "Medium",
        _ => "Strong",
    }
}

// ---------------------------------------------------------------- refresh

/// The configuration was read: show it in every control.
pub fn config_changed(config: &config::Config) {
    set_icon_visible(config.menu_bar_icon);
    sync_from(config);
}

/// Show the Input Monitoring state. Called when the key tap starts.
pub fn refresh() {
    let on = crate::keytap::active();
    CONTROLS.with_borrow(|c| {
        if let Some(note) = &c.tap_note {
            note.setStringValue(&ns(if on {
                "On: caught ahead of other apps’ keyboard tools, so they can’t delay or swallow it."
            } else {
                "Allow Rusty Spotlight in Input Monitoring so other apps’ keyboard tools can’t delay or swallow the shortcut."
            }));
        }
        if let Some(b) = &c.tap_button {
            b.setHidden(on);
        }
    });
}

fn sync() {
    if let Some(c) = controller() {
        sync_from(&c.config());
    }
}

fn sync_from(config: &config::Config) {
    SYNCING.set(true);
    CONTROLS.with_borrow(|c| {
        let state = |on: bool| if on { NSControlStateValueOn } else { NSControlStateValueOff };
        if let Some(b) = &c.menu_icon {
            b.setState(state(config.menu_bar_icon));
        }
        if let Some(b) = &c.animations {
            b.setState(state(config.animations));
        }
        if let Some(b) = &c.search_files {
            b.setState(state(config.files_ambient()));
            b.setEnabled(crate::plugins::is_on(config, "files"));
        }
        for mode in Mode::ALL {
            if let Some(b) = mode_button(c, mode) {
                b.setEnabled(crate::plugins::is_on(config, mode.id()));
                let name = crate::hotkey::mode_current(mode).map(|s| s.name).unwrap_or_else(|| "None".into());
                b.setTitle(&ns(&name));
            }
        }
        let login = login_enabled();
        if let Some(b) = &c.login {
            b.setEnabled(login.is_some());
            b.setState(state(login.unwrap_or(false)));
        }
        if let Some(n) = &c.login_note {
            n.setHidden(login.is_some());
        }
        let parsed = theme::parse(&config.theme);
        let index = match &parsed {
            theme::Theme::Selection => 0,
            theme::Theme::Aurora => 1,
            theme::Theme::Accent => 2,
            theme::Theme::Fixed(_) => 3,
            theme::Theme::None => 4,
        };
        if let Some(p) = &c.theme {
            p.selectItemAtIndex(index);
        }
        if let (Some(w), theme::Theme::Fixed((r, g, b))) = (&c.colour, &parsed) {
            w.setColor(&NSColor::colorWithSRGBRed_green_blue_alpha(*r, *g, *b, 1.0));
        }
        if let Some(w) = &c.colour {
            w.setHidden(index != 3);
        }
        if let Some(n) = &c.theme_note {
            n.setStringValue(&ns(THEME_NOTES[index as usize]));
        }
        let strength = theme::strength(&config.theme_strength);
        if let Some(s) = &c.strength {
            s.setDoubleValue(strength);
            s.setEnabled(index != 4);
        }
        if let Some(v) = &c.strength_value {
            v.setStringValue(&ns(strength_word(strength)));
        }
        for (button, meta) in c.plugins.iter().zip(crate::plugins::all()) {
            button.setState(state(crate::plugins::is_on(config, meta.id)));
        }
        if let Some(p) = &c.keep {
            // The nearest choice at or above what the file says; 0 is "until full".
            let days = config.clipboard_keep_days();
            let index = if days == 0 { KEEP.len() - 1 } else { KEEP.iter().position(|k| k.1 >= days).unwrap_or(KEEP.len() - 2) };
            p.selectItemAtIndex(index as NSInteger);
            p.setEnabled(crate::plugins::is_on(config, "clipboard"));
        }
        // The list shows which plugins are off; painted once `c` is released.
        // A plugin's options stay visible but cannot be changed while it is off.
        if let Some(p) = &c.currency {
            p.setEnabled(crate::plugins::is_on(config, "currency"));
        }
        if let Some(b) = &c.ask_picker {
            b.setEnabled(crate::plugins::is_on(config, "ask"));
        }
        if let Some(p) = &c.currency {
            if let Some(i) = CURRENCIES.iter().position(|t| t.starts_with(&config.default_currency)) {
                p.selectItemAtIndex(i as NSInteger);
            }
        }
        if let Some(p) = &c.chrome_profile {
            let wanted = config.option("chrome", "default_profile").and_then(|v| v.as_str()).unwrap_or("Default");
            if let Some(i) = c.chrome_dirs.iter().position(|d| d == wanted) {
                p.selectItemAtIndex(i as NSInteger);
            }
            p.setEnabled(crate::plugins::is_on(config, "chrome"));
        }
        if let Some(status) = &c.chrome_status {
            status.setStringValue(&ns(&chrome_status_text()));
        }
        PREVIEW.with_borrow(|t| {
            if let Some(t) = t {
                t.set_theme(parsed.clone(), strength);
                match &c.preview_icon {
                    Some(icon) => t.update(&theme::Subject::App(icon, "/Applications/Safari.app")),
                    None => t.update(&theme::Subject::Link),
                }
            }
        });
    });
    LISTS.with_borrow(|lists| {
        for list in lists {
            list.load(config);
        }
    });
    sync_ask_ui(config);
    paint_plugin_rows();
    SYNCING.set(false);
    refresh();
    shortcut_changed();
}

/// Format the selector button title for Ask or Scripts.
fn ask_picker_title(ask_cfg: &config::Ask, scope: ask::Scope, apple: &apple_ai::Status) -> String {
    let resolved = ask::resolve_with(ask_cfg, scope, None, apple, |id| {
        ask::is_provider_installed(ask_cfg, id, apple)
    });
    let summary = match &resolved {
        Ok(r) => r.display_label(),
        Err(_) => "None installed".to_string(),
    };
    match scope {
        ask::Scope::Ask => {
            if ask_cfg.default.trim().is_empty() || ask_cfg.default.trim().eq_ignore_ascii_case("auto") {
                format!("Auto · {summary} ▾")
            } else {
                format!("{summary} ▾")
            }
        }
        ask::Scope::Scripts => {
            if ask_cfg.scripts.provider.trim().is_empty() {
                format!("Same as Ask · {summary} ▾")
            } else {
                format!("{summary} ▾")
            }
        }
    }
}

/// Refresh the Default AI button, Apple Intelligence status line, installed-provider
/// priority list, and Scripts composer chip.
fn sync_ask_ui(config: &config::Config) {
    let has_ui = CONTROLS.with_borrow(|c| c.ask_picker.is_some())
        || SCRIPT_PANE.with_borrow(Option::is_some);
    if !has_ui {
        return;
    }
    let Some(mtm) = MainThreadMarker::new() else { return };
    let apple = apple_ai::status();
    let ask_on = crate::plugins::is_on(config, "ask");
    let order = ask::effective_priority(&config.ask, &apple);
    ASK_PRIORITY_IDS.set(order.clone());

    let ask_title = ask_picker_title(&config.ask, ask::Scope::Ask, &apple);
    let scripts_title = ask_picker_title(&config.ask, ask::Scope::Scripts, &apple);

    CONTROLS.with_borrow(|c| {
        if let Some(btn) = &c.ask_picker {
            btn.setTitle(&ns(&ask_title));
            btn.setEnabled(ask_on);
        }
        if let Some(note) = &c.ask_status {
            if apple.is_available() {
                note.setStringValue(&ns("● Apple Intelligence ready on-device"));
                note.setTextColor(Some(&NSColor::systemGreenColor()));
            } else {
                note.setStringValue(&ns(&format!("Apple Intelligence: {}", apple.summary())));
                note.setTextColor(Some(&NSColor::secondaryLabelColor()));
            }
        }
        if let Some(container) = &c.ask_priority_box {
            for sub in container.subviews().iter() {
                sub.removeFromSuperview();
            }
            let view_size = c
                .ask_priority_scroll
                .as_ref()
                .map(|s| s.contentSize())
                .unwrap_or_else(|| container.bounds().size);
            let w = view_size.width;
            let row_h = 34.0;
            let h = if order.is_empty() {
                view_size.height
            } else {
                (8.0 + order.len() as f64 * (row_h + 4.0) + 4.0).max(view_size.height)
            };
            container.setFrame(NSRect::new(NSPoint::ZERO, NSSize::new(w, h)));
            if order.is_empty() {
                let empty = label("No installed providers detected. Install claude, codex, or grok, or turn on Apple Intelligence.", 11.5, true, mtm);
                empty.setFrame(NSRect::new(NSPoint::new(12.0, (h - 32.0) / 2.0), NSSize::new(w - 24.0, 32.0)));
                container.addSubview(&empty);
            } else {
                let t = target();
                for (i, id) in order.iter().enumerate() {
                    let y_top = 8.0 + i as f64 * (row_h + 4.0);
                    let y = h - y_top - row_h;
                    let card = rounded_box(6.0, mtm);
                    card.setFillColor(&NSColor::labelColor().colorWithAlphaComponent(0.055));
                    card.setFrame(NSRect::new(NSPoint::new(8.0, y), NSSize::new(w - 16.0, row_h)));
                    container.addSubview(&card);

                    let rank = label(&format!("{}.", i + 1), 12.0, true, mtm);
                    rank.setFont(Some(&NSFont::monospacedDigitSystemFontOfSize_weight(11.5, unsafe { NSFontWeightMedium })));
                    rank.setFrame(NSRect::new(NSPoint::new(16.0, y + 9.0), NSSize::new(22.0, 16.0)));
                    container.addSubview(&rank);

                    let name_text = if id.eq_ignore_ascii_case(apple_ai::PROVIDER_ID) {
                        format!("{}  (On-device)", ask::provider_display_name(id))
                    } else {
                        ask::provider_display_name(id)
                    };
                    let name = label(&name_text, 12.5, false, mtm);
                    name.setFrame(NSRect::new(NSPoint::new(38.0, y + 8.0), NSSize::new(w - 116.0, 18.0)));
                    container.addSubview(&name);

                    let up = NSButton::new(mtm);
                    up.setTitle(&ns("↑"));
                    up.setBezelStyle(NSBezelStyle::SmallSquare);
                    up.setTag(i as NSInteger);
                    up.setEnabled(ask_on && i > 0);
                    up.setToolTip(Some(&ns("Move up in priority")));
                    unsafe {
                        up.setTarget(Some(&t));
                        up.setAction(Some(sel!(askPriorityUp:)));
                    }
                    up.setFrame(NSRect::new(NSPoint::new(w - 64.0, y + 6.0), NSSize::new(24.0, 22.0)));
                    container.addSubview(&up);

                    let down = NSButton::new(mtm);
                    down.setTitle(&ns("↓"));
                    down.setBezelStyle(NSBezelStyle::SmallSquare);
                    down.setTag(i as NSInteger);
                    down.setEnabled(ask_on && i + 1 < order.len());
                    down.setToolTip(Some(&ns("Move down in priority")));
                    unsafe {
                        down.setTarget(Some(&t));
                        down.setAction(Some(sel!(askPriorityDown:)));
                    }
                    down.setFrame(NSRect::new(NSPoint::new(w - 37.0, y + 6.0), NSSize::new(24.0, 22.0)));
                    container.addSubview(&down);
                }
            }
            container.scrollPoint(NSPoint::new(0.0, h));
        }
    });

    SCRIPT_PANE.with_borrow(|pane| {
        if let Some(p) = pane {
            p.model_chip.setTitle(&ns(&scripts_title));
        }
    });
}

fn open_ask_picker(anchor: &NSButton, scope: ask::Scope) {
    let Some(mtm) = MainThreadMarker::new() else { return };
    let cfg = controller().map(|c| c.config()).unwrap_or_else(|| config::load(None).config);
    let current = match scope {
        ask::Scope::Ask => picker::Selection {
            provider: cfg.ask.default.clone(),
            model: cfg.ask.model.clone(),
            effort: cfg.ask.effort.clone(),
        },
        ask::Scope::Scripts => picker::Selection {
            provider: cfg.ask.scripts.provider.clone(),
            model: cfg.ask.scripts.model.clone(),
            effort: cfg.ask.scripts.effort.clone(),
        },
    };
    let edge = match scope {
        ask::Scope::Ask => NSRectEdge::MinY,
        ask::Scope::Scripts => NSRectEdge::MaxY,
    };
    picker::show(
        anchor,
        edge,
        scope,
        cfg.ask.clone(),
        current,
        move |sel| {
            match scope {
                ask::Scope::Ask => {
                    let pairs = [
                        ("default", config::quote(&sel.provider)),
                        ("model", config::quote(&sel.model)),
                        ("effort", config::quote(&sel.effort)),
                    ];
                    save("ask selection", || config::set_table_values("ask", &pairs));
                }
                ask::Scope::Scripts => {
                    let pairs = [
                        ("provider", config::quote(&sel.provider)),
                        ("model", config::quote(&sel.model)),
                        ("effort", config::quote(&sel.effort)),
                    ];
                    save("ask.scripts selection", || config::set_table_values("ask.scripts", &pairs));
                    // If the editor still only shows the initial greeting, refresh it for Apple Intelligence hints.
                    let only_greeting = SCRIPT_CHAT.with_borrow(|chat| chat.len() == 1 && !chat[0].user && !chat[0].in_history);
                    if only_greeting {
                        script_chat_reset();
                    }
                }
            }
        },
        mtm,
    );
}

fn move_ask_priority(index: usize, delta: isize) {
    let next_order = ASK_PRIORITY_IDS.with_borrow(|order| {
        let target_idx = index as isize + delta;
        if index >= order.len() || target_idx < 0 || target_idx as usize >= order.len() {
            return None;
        }
        let mut updated = order.clone();
        updated.swap(index, target_idx as usize);
        Some(updated)
    });
    if let Some(updated) = next_order {
        save("ask priority", || {
            config::set_table_value("ask", "priority", &config::quote_list(&updated))
        });
    }
}

// ---------------------------------------------------------------- layout

const WIDTH: f64 = 620.0;
/// Labels end here; controls start a little after.
const LABEL_W: f64 = 170.0;
const CONTROL_X: f64 = LABEL_W + 14.0;
const TOP: f64 = 26.0;

fn label(text: &str, size: f64, secondary: bool, mtm: MainThreadMarker) -> Retained<NSTextField> {
    let l = NSTextField::wrappingLabelWithString(&ns(text), mtm);
    l.setFont(Some(&NSFont::systemFontOfSize(size)));
    if secondary {
        l.setTextColor(Some(&NSColor::secondaryLabelColor()));
    }
    l.setSelectable(false);
    l
}

/// Lays a tab out top-down: a right-aligned label, its control, and a note.
struct Form {
    view: Retained<NSView>,
    height: f64,
    y: f64,
    /// The view's width, and the width of the right-aligned label column.
    width: f64,
    label_w: f64,
    mtm: MainThreadMarker,
}

impl Form {
    fn new(height: f64, mtm: MainThreadMarker) -> Form {
        Form::sized(WIDTH, LABEL_W, height, mtm)
    }

    fn sized(width: f64, label_w: f64, height: f64, mtm: MainThreadMarker) -> Form {
        let view = NSView::initWithFrame(NSView::alloc(mtm), NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(width, height)));
        Form { view, height, y: TOP, width, label_w, mtm }
    }

    /// Where controls start, right of the label column.
    fn control_x(&self) -> f64 {
        self.label_w + 14.0
    }

    fn place(&self, v: &NSView, x: f64, y: f64, w: f64, h: f64) {
        v.setFrame(NSRect::new(NSPoint::new(x, self.height - y - h), NSSize::new(w, h)));
        self.view.addSubview(v);
    }

    /// The row's label, baseline-aligned with a control `h` tall.
    fn caption(&self, text: &str, h: f64) {
        if text.is_empty() {
            return;
        }
        let l = label(text, 13.0, false, self.mtm);
        l.setAlignment(NSTextAlignment::Right);
        self.place(&l, 0.0, self.y + (h - 17.0) / 2.0, self.label_w, 17.0);
    }

    /// A control `w`×`h` beside `caption`; returns its x for neighbours.
    fn row(&mut self, caption: &str, control: &NSView, w: f64, h: f64) {
        self.caption(caption, h);
        self.place(control, self.control_x(), self.y, w, h);
        self.y += h;
    }

    fn note(&mut self, text: &str) -> Retained<NSTextField> {
        let n = label(text, 11.0, true, self.mtm);
        let w = self.width - self.control_x() - 28.0;
        let lines = (text.chars().count() as f64 * 6.2 / w).ceil().max(1.0);
        self.y += 3.0;
        self.place(&n, self.control_x() + 2.0, self.y, w, 15.0 * lines);
        self.y += 15.0 * lines;
        n
    }

    fn gap(&mut self, h: f64) {
        self.y += h;
    }

    fn separator(&mut self) {
        self.y += 14.0;
        let line = NSBox::new(self.mtm);
        line.setBoxType(NSBoxType::Separator);
        self.place(&line, 28.0, self.y, self.width - 56.0, 1.0);
        self.y += 15.0;
    }

    fn controller(self, title: &str) -> Retained<NSViewController> {
        let vc = NSViewController::new(self.mtm);
        vc.setView(&self.view);
        vc.setTitle(Some(&ns(title)));
        vc.setPreferredContentSize(NSSize::new(self.width, self.height));
        vc
    }
}

fn checkbox(title: &str, action: Sel, mtm: MainThreadMarker) -> Retained<NSButton> {
    let t = target();
    unsafe { NSButton::checkboxWithTitle_target_action(&ns(title), Some(&t), Some(action), mtm) }
}

fn button(title: &str, action: Sel, mtm: MainThreadMarker) -> Retained<NSButton> {
    let t = target();
    let b = unsafe { NSButton::buttonWithTitle_target_action(&ns(title), Some(&t), Some(action), mtm) };
    b.sizeToFit();
    b
}

fn popup(items: &[&str], action: Sel, mtm: MainThreadMarker) -> Retained<NSPopUpButton> {
    let p = NSPopUpButton::initWithFrame_pullsDown(NSPopUpButton::alloc(mtm), NSRect::ZERO, false);
    for item in items {
        p.addItemWithTitle(&ns(item));
    }
    let t = target();
    unsafe {
        p.setTarget(Some(&t));
        p.setAction(Some(action));
    }
    p
}

// ---------------------------------------------------------------- tabs

fn general(mtm: MainThreadMarker) -> Retained<NSViewController> {
    let mut f = Form::new(372.0, mtm);
    let shortcut = button("Command-Space", sel!(recordShortcut:), mtm);
    shortcut.setFont(Some(&NSFont::systemFontOfSize_weight(13.0, unsafe { NSFontWeightMedium })));
    f.row("Shortcut:", &shortcut, 190.0, 28.0);
    let shortcut_note = f.note(SHORTCUT_HINT);
    f.gap(10.0);
    let tap_note = label("", 11.0, true, mtm);
    f.caption("Reliability:", 17.0);
    f.place(&tap_note, CONTROL_X + 2.0, f.y + 1.0, WIDTH - CONTROL_X - 28.0, 30.0);
    f.y += 32.0;
    let tap_button = button("Open Input Monitoring…", sel!(openInputMonitoring:), mtm);
    let w = tap_button.frame().size.width;
    f.place(&tap_button, CONTROL_X - 6.0, f.y, w, 30.0);
    f.y += 30.0;
    f.separator();

    let login = checkbox("Open Rusty Spotlight when you log in", sel!(loginChanged:), mtm);
    f.row("Start:", &login, 330.0, 20.0);
    let login_note = f.note("Install the app to open at login.");
    f.gap(14.0);
    let menu_icon = checkbox("Show icon in menu bar", sel!(menuIconChanged:), mtm);
    f.row("Menu bar:", &menu_icon, 330.0, 20.0);
    f.note("When it is hidden, type “settings” in Rusty Spotlight, or open the app again in Finder, to come back here.");
    f.gap(14.0);

    CONTROLS.with_borrow_mut(|c| {
        c.shortcut = Some(shortcut);
        c.shortcut_note = Some(shortcut_note);
        c.tap_note = Some(tap_note);
        c.tap_button = Some(tap_button);
        c.login = Some(login);
        c.login_note = Some(login_note);
        c.menu_icon = Some(menu_icon);
    });
    f.controller("General")
}

fn appearance(mtm: MainThreadMarker) -> Retained<NSViewController> {
    let mut f = Form::new(372.0, mtm);

    let inside = NSView::initWithFrame(NSView::alloc(mtm), NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(400.0, 56.0)));
    if let Some(tint) = theme::Tint::new(inside.bounds(), mtm) {
        inside.addSubview(tint.view());
        PREVIEW.set(Some(tint));
    }
    if let Some(glyph) = symbol("magnifyingglass", 18.0) {
        let v = NSImageView::imageViewWithImage(&glyph, mtm);
        v.setContentTintColor(Some(&NSColor::secondaryLabelColor()));
        v.setFrame(NSRect::new(NSPoint::new(18.0, 16.0), NSSize::new(24.0, 24.0)));
        inside.addSubview(&v);
    }
    let text = label("Safari", 20.0, false, mtm);
    text.setFrame(NSRect::new(NSPoint::new(52.0, 15.0), NSSize::new(200.0, 26.0)));
    inside.addSubview(&text);
    let safari = NSWorkspace::sharedWorkspace().iconForFile(&ns("/Applications/Safari.app"));
    let icon = NSImageView::imageViewWithImage(&safari, mtm);
    icon.setFrame(NSRect::new(NSPoint::new(352.0, 12.0), NSSize::new(32.0, 32.0)));
    inside.addSubview(&icon);
    let preview = crate::surface::background(mtm, inside.frame(), 26.0, &inside);
    f.place(&preview, (WIDTH - 400.0) / 2.0, f.y, 400.0, 56.0);
    f.y += 56.0;
    let caption = label("Preview, with Safari selected", 11.0, true, mtm);
    caption.setAlignment(NSTextAlignment::Center);
    f.place(&caption, 0.0, f.y + 6.0, WIDTH, 15.0);
    f.y += 21.0;
    f.separator();

    let titles: Vec<&str> = THEMES.iter().map(|t| t.0).collect();
    let theme_menu = popup(&titles, sel!(themeChanged:), mtm);
    f.caption("Glass colour:", 26.0);
    f.place(&theme_menu, CONTROL_X, f.y, 190.0, 26.0);
    let colour = NSColorWell::initWithFrame(NSColorWell::alloc(mtm), NSRect::ZERO);
    let t = target();
    unsafe {
        colour.setTarget(Some(&t));
        colour.setAction(Some(sel!(colourChanged:)));
    }
    // A soft violet until one is picked, never the well's default white.
    colour.setColor(&NSColor::colorWithSRGBRed_green_blue_alpha(0.49, 0.36, 1.0, 1.0));
    f.place(&colour, CONTROL_X + 200.0, f.y + 1.0, 44.0, 24.0);
    f.y += 26.0;
    let theme_note = f.note(THEME_NOTES[0]);
    f.gap(12.0);

    let strength = unsafe { NSSlider::sliderWithValue_minValue_maxValue_target_action(0.5, 0.15, 1.0, Some(&t), Some(sel!(strengthChanged:)), mtm) };
    strength.setNumberOfTickMarks(4);
    f.caption("Strength:", 24.0);
    f.place(&strength, CONTROL_X, f.y, 240.0, 24.0);
    let value = label("Mild", 13.0, true, mtm);
    f.place(&value, CONTROL_X + 252.0, f.y + 3.0, 80.0, 18.0);
    f.y += 24.0;
    f.separator();

    let animations = checkbox("Animate opening and resizing", sel!(animationsChanged:), mtm);
    f.row("Motion:", &animations, 330.0, 20.0);
    f.note("Reduce Motion in System Settings › Accessibility also turns this off.");

    CONTROLS.with_borrow_mut(|c| {
        c.theme = Some(theme_menu);
        c.colour = Some(colour);
        c.theme_note = Some(theme_note);
        c.strength = Some(strength);
        c.strength_value = Some(value);
        c.animations = Some(animations);
        c.preview_icon = Some(safari);
    });
    f.controller("Appearance")
}

/// The Plugins tab: a list of plugins down the left, the selected one's page
/// on the right.
const SIDEBAR_W: f64 = 196.0;
const PANE_W: f64 = 780.0;
const PANE_LABEL_W: f64 = 104.0;
const PLUGINS_H: f64 = 660.0;
const ROW_H: f64 = 32.0;

/// How long clipboard history keeps unpinned items: (menu title, keep_days).
const KEEP: [(&str, u32); 6] = [("1 day", 1), ("1 week", 7), ("1 month", 30), ("3 months", 90), ("1 year", 365), ("Until the history is full", 0)];

/// The SF Symbol that stands for a plugin.
fn plugin_symbol(id: &str) -> &'static str {
    match id {
        "apps" => "square.grid.2x2.fill",
        "ask" => "sparkles",
        "websites" => "globe",
        "calculator" => "plus.forwardslash.minus",
        "currency" => "dollarsign.circle.fill",
        "units" => "ruler.fill",
        "time" => "clock.fill",
        "files" => "folder.fill",
        "clipboard" => "doc.on.clipboard.fill",
        "brew" => "shippingbox.fill",
        "chrome" => "rectangle.stack.fill",
        "scripts" => "applescript.fill",
        "settings" => "gearshape.fill",
        _ => "puzzlepiece.extension.fill",
    }
}

/// One plugin's row in the list.
struct PluginRow {
    highlight: Retained<NSBox>,
    icon: Retained<NSImageView>,
    name: Retained<NSTextField>,
    off: Retained<NSTextField>,
}

fn rounded_box(radius: f64, mtm: MainThreadMarker) -> Retained<NSBox> {
    let b = NSBox::new(mtm);
    b.setBoxType(NSBoxType::Custom);
    b.setTitlePosition(objc2_app_kit::NSTitlePosition::NoTitle);
    b.setBorderWidth(0.0);
    b.setCornerRadius(radius);
    b.setFillColor(&NSColor::clearColor());
    b
}

fn symbol_view(name: &str, size: f64, mtm: MainThreadMarker) -> Retained<NSImageView> {
    let view = NSImageView::new(mtm);
    view.setImage(symbol(name, size).as_deref());
    view
}

/// Show one plugin's page and mark its row.
fn select_plugin(row: NSInteger) {
    picker::close();
    let count = crate::plugins::all().count() as NSInteger;
    let row = if (0..count).contains(&row) { row } else { PLUGIN_SHOWN.get() };
    PLUGIN_SHOWN.set(row);
    PLUGIN_PANES.with_borrow(|panes| {
        for (i, pane) in panes.iter().enumerate() {
            pane.setHidden(i as NSInteger != row);
        }
    });
    paint_plugin_rows();
}

/// Colour the list for the selection and for which plugins are on.
fn paint_plugin_rows() {
    let config = controller().map(|c| c.config());
    let shown = PLUGIN_SHOWN.get();
    PLUGIN_ROWS.with_borrow(|rows| {
        for (i, (row, meta)) in rows.iter().zip(crate::plugins::all()).enumerate() {
            let selected = i as NSInteger == shown;
            let on = config.as_ref().is_none_or(|c| crate::plugins::is_on(c, meta.id));
            let fill = if selected { NSColor::controlAccentColor() } else { NSColor::clearColor() };
            row.highlight.setFillColor(&fill);
            let text = match (selected, on) {
                (true, _) => NSColor::whiteColor(),
                (false, true) => NSColor::labelColor(),
                (false, false) => NSColor::tertiaryLabelColor(),
            };
            row.name.setTextColor(Some(&text));
            let tint = match (selected, on) {
                (true, _) => NSColor::whiteColor(),
                (false, true) => NSColor::controlAccentColor(),
                (false, false) => NSColor::tertiaryLabelColor(),
            };
            row.icon.setContentTintColor(Some(&tint));
            row.off.setHidden(on);
            row.off.setTextColor(Some(&*if selected { NSColor::whiteColor() } else { NSColor::tertiaryLabelColor() }));
        }
    });
}

/// One plugin's page: what it is and its switch, then its own settings.
fn plugin_pane(index: usize, meta: &crate::plugins::Meta, mtm: MainThreadMarker) -> Form {
    let mut f = Form::sized(PANE_W, PANE_LABEL_W, PLUGINS_H, mtm);
    // Header: a tinted tile with the plugin's symbol, its name, what it does,
    // and the switch on the right.
    let tile = rounded_box(9.0, mtm);
    tile.setFillColor(&NSColor::controlAccentColor());
    f.place(&tile, 28.0, f.y, 38.0, 38.0);
    let icon = symbol_view(plugin_symbol(meta.id), 18.0, mtm);
    icon.setContentTintColor(Some(&NSColor::whiteColor()));
    f.place(&icon, 28.0, f.y, 38.0, 38.0);
    let name = label(meta.name, 17.0, false, mtm);
    name.setFont(Some(&NSFont::systemFontOfSize_weight(17.0, unsafe { objc2_app_kit::NSFontWeightSemibold })));
    f.place(&name, 78.0, f.y - 1.0, PANE_W - 78.0 - 90.0, 22.0);
    let blurb = label(meta.blurb, 11.0, true, mtm);
    f.place(&blurb, 78.0, f.y + 22.0, PANE_W - 78.0 - 90.0, 44.0);
    let switch = NSSwitch::new(mtm);
    switch.setTag(index as NSInteger);
    let t = target();
    unsafe {
        switch.setTarget(Some(&t));
        switch.setAction(Some(sel!(pluginChanged:)));
    }
    f.place(&switch, PANE_W - 28.0 - 44.0, f.y + 6.0, 44.0, 24.0);
    f.y += 62.0;
    f.separator();
    f.gap(4.0);
    CONTROLS.with_borrow_mut(|c| c.plugins.push(switch));

    let shortcut = |f: &mut Form, action: Sel, hint: &str| {
        let b = button("None", action, mtm);
        b.setFont(Some(&NSFont::systemFontOfSize_weight(13.0, unsafe { NSFontWeightMedium })));
        f.row("Shortcut:", &b, 190.0, 28.0);
        let note = f.note(hint);
        f.gap(14.0);
        (b, note)
    };
    match meta.id {
        "apps" => {
            let aliases = PairList::new("aliases", mtm);
            f.caption("Aliases:", 17.0);
            aliases.build(&f, ("Type", "To open"), 150.0);
            f.y += 150.0 + 28.0;
            f.note("Typing the alias puts that app first, e.g. “ff” for Firefox.");
            LISTS.with_borrow_mut(|l| l.push(aliases));
        }
        "websites" => {
            let links = PairList::new("links", mtm);
            f.caption("Keywords:", 17.0);
            links.build(&f, ("Keyword", "Address"), 150.0);
            f.y += 150.0 + 28.0;
            f.note("“{query}” is replaced by what you type after the keyword: “gh rust-lang/rust”.");
            LISTS.with_borrow_mut(|l| l.push(links));
        }
        "ask" => {
            let ask_picker = button("Auto ▾", sel!(askPickerClicked:), mtm);
            ask_picker.setFont(Some(&NSFont::systemFontOfSize_weight(12.5, unsafe { NSFontWeightMedium })));
            f.row("Default AI:", &ask_picker, 290.0, 28.0);
            let ask_status = f.note("Checking Apple Intelligence…");
            f.gap(12.0);

            f.caption("Priority:", 17.0);
            let prio_w = PANE_W - PANE_LABEL_W - 42.0;
            let prio_h = 168.0;
            let prio_frame = rounded_box(8.0, mtm);
            prio_frame.setFillColor(&NSColor::labelColor().colorWithAlphaComponent(0.035));
            prio_frame.setBorderWidth(1.0);
            prio_frame.setBorderColor(&NSColor::labelColor().colorWithAlphaComponent(0.12));
            f.place(&prio_frame, f.control_x(), f.y, prio_w, prio_h);
            let prio_scroll = NSScrollView::initWithFrame(NSScrollView::alloc(mtm), NSRect::ZERO);
            prio_scroll.setDrawsBackground(false);
            prio_scroll.setBorderType(NSBorderType::NoBorder);
            prio_scroll.setHasVerticalScroller(true);
            prio_scroll.setAutohidesScrollers(true);
            let prio_box = NSView::initWithFrame(NSView::alloc(mtm), NSRect::ZERO);
            prio_scroll.setDocumentView(Some(&prio_box));
            f.place(&prio_scroll, f.control_x(), f.y, prio_w, prio_h);
            f.y += prio_h;
            f.note("Fallback order among installed providers when Default AI is Auto or a saved CLI is missing. Use “?codex” or “?apple” per query.");
            CONTROLS.with_borrow_mut(|c| {
                c.ask_picker = Some(ask_picker);
                c.ask_status = Some(ask_status);
                c.ask_priority_scroll = Some(prio_scroll);
                c.ask_priority_box = Some(prio_box);
            });
        }
        "currency" => {
            let currency = popup(CURRENCIES, sel!(currencyChanged:), mtm);
            f.row("Convert to:", &currency, 230.0, 26.0);
            f.note("Used when you name one currency, e.g. “100 usd”.");
            CONTROLS.with_borrow_mut(|c| c.currency = Some(currency));
        }
        "files" => {
            let (files_key, files_note) = shortcut(&mut f, sel!(recordFiles:), FILES_HINT);
            let ambient = checkbox("List file names under apps as you type", sel!(filesChanged:), mtm);
            f.row("In search:", &ambient, 330.0, 20.0);
            f.note("“file notes” and “folder notes” always search. With this, names are also listed under apps after two letters.");
            CONTROLS.with_borrow_mut(|c| {
                c.files_key = Some(files_key);
                c.files_note = Some(files_note);
                c.search_files = Some(ambient);
            });
        }
        "clipboard" => {
            let (clipboard, clipboard_note) = shortcut(&mut f, sel!(recordClipboard:), CLIP_HINT);
            let titles: Vec<&str> = KEEP.iter().map(|k| k.0).collect();
            let keep = popup(&titles, sel!(keepChanged:), mtm);
            f.row("Keep for:", &keep, 210.0, 26.0);
            f.note("Pinned items are kept until you unpin or delete them. Copies from password managers are never kept.");
            CONTROLS.with_borrow_mut(|c| {
                c.clipboard = Some(clipboard);
                c.clipboard_note = Some(clipboard_note);
                c.keep = Some(keep);
            });
        }
        "brew" => {
            let (brew_key, brew_note) = shortcut(&mut f, sel!(recordBrew:), BREW_HINT);
            f.row("", &label("Type “brew” for quick actions, or run commands directly: list, outdated, install [--cask], uninstall [--zap], upgrade, update, services, tap, pin, info, cleanup, autoremove, doctor, deps, uses, config.", 12.0, true, mtm), PANE_W - PANE_LABEL_W - 42.0, 48.0);
            f.gap(8.0);
            f.note("Return installs uninstalled packages and opens management actions on installed ones; Command-K reveals all actions including Run in Terminal for commands that need your password. Results scroll past seven rows.");
            CONTROLS.with_borrow_mut(|c| {
                c.brew_key = Some(brew_key);
                c.brew_note = Some(brew_note);
            });
        }
        "chrome" => {
            let (chrome_key, chrome_note) = shortcut(&mut f, sel!(recordChrome:), CHROME_HINT);
            let snap = crate::browser::snapshot();
            let mut profiles: Vec<(String, String)> = snap.profiles.iter().map(|p| (format!("{} ({})", p.name, p.dir), p.dir.clone())).collect();
            profiles.sort();
            let titles: Vec<&str> = profiles.iter().map(|p| p.0.as_str()).collect();
            let chosen = popup(&titles, sel!(chromeProfileChanged:), mtm);
            f.row("Open sites in:", &chosen, 330.0, 26.0);
            f.note("Web addresses, website keywords such as “gh rust” and Google searches open in this profile. Shift-Return picks another.");
            let playback = crate::hotkey::playback_current().map_or("none".to_string(), |s| s.name);
            f.row("YouTube:", &label(&format!("{playback} pauses every playing video, or resumes the last one. Change it with playback_hotkey under [plugins.chrome] in config.toml."), 12.0, true, mtm), PANE_W - PANE_LABEL_W - 42.0, 32.0);
            f.gap(10.0);
            let status = label(&chrome_status_text(), 12.0, true, mtm);
            f.row("Profiles:", &status, PANE_W - PANE_LABEL_W - 42.0, 18.0 * snap.profiles.len().max(2) as f64);
            f.note("The extension connects over 127.0.0.1 only. Bookmarks come from each profile's bookmark bar on disk.");
            CONTROLS.with_borrow_mut(|c| {
                c.chrome_key = Some(chrome_key);
                c.chrome_note = Some(chrome_note);
                c.chrome_profile = Some(chosen);
                c.chrome_dirs = profiles.into_iter().map(|p| p.1).collect();
                c.chrome_status = Some(status);
            });
        }
        "scripts" => script_pane(&mut f, mtm),
        _ => {
            let none = label("This plugin has no settings.", 12.0, true, mtm);
            none.setAlignment(NSTextAlignment::Center);
            f.place(&none, 0.0, f.y + 60.0, PANE_W, 16.0);
        }
    }
    f
}

// ---------------------------------------------------------------- scripts page

#[derive(Clone, Default)]
struct ScriptProgramState {
    name: String,
    text: String,
    /// What was on disk when opened (`None` for a newly written card program).
    loaded: Option<String>,
    /// True only when written by the assistant or edited by hand in this session.
    dirty: bool,
}

#[derive(Clone)]
struct ChatEntry {
    user: bool,
    text: String,
    /// Included in `earlier` when messaging the assistant.
    in_history: bool,
}

/// The Scripts page. It opens on the list of saved scripts; opening one, or
/// New Script, shows the editor: a conversation with the assistant on the
/// left, and the script (and optional card program) on the right. Saving
/// returns to the list.
struct ScriptPane {
    /// The conversation, and the view its bubbles are laid out in.
    chat: Retained<NSScrollView>,
    bubbles: Retained<NSView>,
    /// The message box: a rounded box holding the text, a placeholder shown
    /// while it is empty, the model picker chip above it, and the send/cancel button.
    model_chip: Retained<NSButton>,
    input_box: Retained<NSBox>,
    input_scroll: Retained<NSScrollView>,
    input: Retained<NSTextView>,
    placeholder: Retained<NSTextField>,
    send: Retained<NSButton>,
    /// Where the left column starts and ends, measured from the top.
    top: f64,
    bottom: f64,
    /// The list of saved scripts, shown instead of the editor until one is
    /// opened: the view it is in, and the view its rows are laid out in.
    index: Retained<NSView>,
    index_scroll: Retained<NSScrollView>,
    index_rows: Retained<NSView>,
    /// Everything that makes up the editor, to show and hide together.
    editor: Vec<Retained<NSView>>,
    alias: Retained<NSTextField>,
    /// Switch between the AppleScript and its card program (hidden when there is none).
    tabs: Retained<NSSegmentedControl>,
    code_scroll: Retained<NSScrollView>,
    code: Retained<NSTextView>,
    code_rect_full: NSRect,
    code_rect_tabbed: NSRect,
    /// Back, Save, Delete — disabled whenever work is in flight.
    buttons: [Retained<NSButton>; 3],
}

/// What the page is waiting for. One thing at a time.
enum ScriptWork {
    /// The assistant is answering the last message.
    Answering {
        request: ask::Request,
        resolved: ask::Resolved,
        /// Precomputed history-free `(instructions, prompt)` for 1-shot retry
        /// when Apple Intelligence hits `exceededContextWindowSize`.
        retry_payload: Option<(String, String)>,
        retried_overflow: bool,
        repaired_compile: bool,
    },
    /// Compiling the script it wrote, to say whether it compiles; `said` is
    /// what it said along with the script, and `code` is the exact snapshot compiled.
    Checking {
        said: String,
        code: String,
        resolved: ask::Resolved,
        repaired_compile: bool,
        check: std::sync::mpsc::Receiver<Result<(), String>>,
    },
    /// Compiling before a save: only a script that compiles is kept.
    Saving {
        alias: String,
        code: String,
        program: Option<ScriptProgramState>,
        check: std::sync::mpsc::Receiver<Result<(), String>>,
    },
}

const CHAT_W: f64 = 272.0;
const CHAT_HELLO: &str = "Say what the script should do. After that, each message changes the script, or replaces it if you ask for something else. Ask for a review to hear what it does and what could go wrong.\n\nThe script’s first line, a comment, is what the launcher shows under its alias.";
const CHAT_HELLO_APPLE: &str = "Say what the script should do. After that, each message changes the script, or replaces it if you ask for something else.\n\nUsing **Apple Intelligence** on-device: short scripts work best; for card programs or long reviews, switch to Claude, Codex, or Grok in the picker below.";

/// A bordered, scrolling text area in plain text.
fn text_area(editable: bool, mono: bool, mtm: MainThreadMarker) -> (Retained<NSScrollView>, Retained<NSTextView>) {
    let scroll = NSTextView::scrollableTextView(mtm);
    scroll.setBorderType(NSBorderType::BezelBorder);
    let view = scroll.documentView().and_then(|v| v.downcast::<NSTextView>().ok()).expect("a text view");
    view.setEditable(editable);
    view.setAllowsUndo(true);
    view.setRichText(false);
    view.setTextContainerInset(NSSize::new(3.0, 5.0));
    let font = if mono {
        NSFont::monospacedSystemFontOfSize_weight(11.5, unsafe { objc2_app_kit::NSFontWeightRegular })
    } else {
        NSFont::systemFontOfSize(12.0)
    };
    view.setFont(Some(&font));
    // Curly quotes and long dashes would break a script.
    view.setAutomaticQuoteSubstitutionEnabled(false);
    view.setAutomaticDashSubstitutionEnabled(false);
    view.setAutomaticTextReplacementEnabled(false);
    view.setAutomaticSpellingCorrectionEnabled(false);
    (scroll, view)
}

fn script_pane(f: &mut Form, mtm: MainThreadMarker) {
    const GAP: f64 = 8.0;
    let (top, bottom) = (f.y, PLUGINS_H - 22.0);
    // ---- left: the conversation, and the message box under it. Their
    // frames are set by `script_input_layout`, as the box grows.
    let x = 28.0;
    let chat = NSScrollView::initWithFrame(NSScrollView::alloc(mtm), NSRect::ZERO);
    chat.setHasVerticalScroller(true);
    chat.setBorderType(NSBorderType::BezelBorder);
    chat.setDrawsBackground(false);
    let bubbles = NSView::initWithFrame(NSView::alloc(mtm), NSRect::ZERO);
    chat.setDocumentView(Some(&bubbles));
    f.view.addSubview(&chat);

    let t = target();
    let model_chip = NSButton::new(mtm);
    model_chip.setTitle(&ns("Same as Ask ▾"));
    model_chip.setBezelStyle(NSBezelStyle::Push);
    model_chip.setFont(Some(&NSFont::systemFontOfSize_weight(11.5, unsafe { NSFontWeightMedium })));
    model_chip.setToolTip(Some(&ns("Choose provider, model, and thinking level for Scripts chat")));
    unsafe {
        model_chip.setTarget(Some(&t));
        model_chip.setAction(Some(sel!(scriptPickerClicked:)));
    }
    f.view.addSubview(&model_chip);

    let input_box = rounded_box(15.0, mtm);
    input_box.setFillColor(&NSColor::labelColor().colorWithAlphaComponent(0.07));
    input_box.setBorderWidth(1.0);
    input_box.setBorderColor(&NSColor::labelColor().colorWithAlphaComponent(0.16));
    f.view.addSubview(&input_box);
    // Under the text, so a click on it lands in the text.
    let placeholder = label("Ask for a script or a change", 13.0, true, mtm);
    placeholder.setTextColor(Some(&NSColor::tertiaryLabelColor()));
    f.view.addSubview(&placeholder);
    let (input_scroll, input) = text_area(true, false, mtm);
    input_scroll.setBorderType(NSBorderType::NoBorder);
    input_scroll.setDrawsBackground(false);
    input_scroll.setAutohidesScrollers(true);
    input.setDrawsBackground(false);
    input.setFont(Some(&NSFont::systemFontOfSize(13.0)));
    input.setTextContainerInset(NSSize::new(4.0, 6.0));
    unsafe {
        let _: () = msg_send![&*input, setDelegate: &*t];
    }
    f.view.addSubview(&input_scroll);
    let send = NSButton::new(mtm);
    send.setTitle(&ns(""));
    send.setBordered(false);
    send.setImage(symbol("arrow.up.circle.fill", 22.0).as_deref());
    send.setContentTintColor(Some(&NSColor::controlAccentColor()));
    send.setToolTip(Some(&ns("Send (Return). Shift-Return starts a new line.")));
    unsafe {
        send.setTarget(Some(&t));
        send.setAction(Some(sel!(scriptSend:)));
    }
    f.view.addSubview(&send);

    // ---- right: which script, the word that runs it, and the script (or card program) itself.
    let rx = x + CHAT_W + 18.0;
    let rw = PANE_W - 28.0 - rx;
    let alias_caption = label("Alias: typing it in the launcher runs the script", 11.0, true, mtm);
    f.place(&alias_caption, rx + 133.0, top, rw - 132.0, 14.0);
    let back = button("‹ All Scripts", sel!(scriptBack:), mtm);
    let back_h = back.frame().size.height;
    f.place(&back, rx, top + 17.0 - (back_h - 26.0) / 2.0, 120.0, back_h);
    let alias = NSTextField::textFieldWithString(&ns(""), mtm);
    alias.setPlaceholderString(Some(&ns("one word, e.g. quitall")));
    f.place(&alias, rx + 132.0, top + 19.0, rw - 132.0, 22.0);

    let delete = button("Delete", sel!(scriptDelete:), mtm);
    let save = button("Save", sel!(scriptSave:), mtm);
    let button_h = save.frame().size.height;
    f.place(&delete, rx, bottom - button_h, 86.0, button_h);
    f.place(&save, rx + rw - 96.0, bottom - button_h, 96.0, button_h);

    let tabs = NSSegmentedControl::new(mtm);
    tabs.setSegmentCount(2);
    tabs.setLabel_forSegment(&ns("Script"), 0);
    tabs.setLabel_forSegment(&ns("Card program"), 1);
    tabs.setSegmentStyle(NSSegmentStyle::Rounded);
    tabs.setSelectedSegment(0);
    unsafe {
        tabs.setTarget(Some(&t));
        tabs.setAction(Some(sel!(scriptTabChanged:)));
    }
    let code_top = top + 17.0 + 26.0 + GAP + 2.0;
    f.place(&tabs, rx, code_top, 196.0, 22.0);
    tabs.setHidden(true);

    let (scroll, code) = text_area(true, true, mtm);
    unsafe {
        let _: () = msg_send![&*code, setDelegate: &*t];
    }
    let full_h = bottom - button_h - GAP - code_top;
    let code_rect_full = NSRect::new(NSPoint::new(rx, PLUGINS_H - code_top - full_h), NSSize::new(rw, full_h));
    let tabbed_top = code_top + 26.0;
    let tabbed_h = bottom - button_h - GAP - tabbed_top;
    let code_rect_tabbed = NSRect::new(NSPoint::new(rx, PLUGINS_H - tabbed_top - tabbed_h), NSSize::new(rw, tabbed_h));
    f.place(&scroll, rx, code_top, rw, full_h);
    f.y = bottom;

    // ---- the list of saved scripts, over the same area.
    let iw = PANE_W - 56.0;
    let index = NSView::initWithFrame(NSView::alloc(mtm), NSRect::ZERO);
    f.place(&index, x, top, iw, bottom - top);
    let ih = bottom - top;
    let heading = label("Your scripts", 13.0, false, mtm);
    heading.setFont(Some(&NSFont::systemFontOfSize_weight(13.0, unsafe { objc2_app_kit::NSFontWeightSemibold })));
    heading.setFrame(NSRect::new(NSPoint::new(2.0, ih - 22.0), NSSize::new(iw - 140.0, 18.0)));
    index.addSubview(&heading);
    let new = button("New Script", sel!(scriptNew:), mtm);
    let new_h = new.frame().size.height;
    new.setFrame(NSRect::new(NSPoint::new(iw - 116.0, ih - new_h + 2.0), NSSize::new(116.0, new_h)));
    index.addSubview(&new);
    let index_scroll = NSScrollView::initWithFrame(NSScrollView::alloc(mtm), NSRect::new(NSPoint::ZERO, NSSize::new(iw, ih - new_h - GAP)));
    index_scroll.setHasVerticalScroller(true);
    index_scroll.setBorderType(NSBorderType::BezelBorder);
    index_scroll.setDrawsBackground(false);
    let index_rows = NSView::initWithFrame(NSView::alloc(mtm), NSRect::ZERO);
    index_scroll.setDocumentView(Some(&index_rows));
    index.addSubview(&index_scroll);

    let as_view = |v: &NSView| v.retain();
    let editor = vec![
        as_view(&chat),
        as_view(&model_chip),
        as_view(&input_box),
        as_view(&placeholder),
        as_view(&input_scroll),
        as_view(&send),
        as_view(&alias_caption),
        as_view(&back),
        as_view(&alias),
        as_view(&delete),
        as_view(&save),
        as_view(&tabs),
        as_view(&scroll),
    ];

    SCRIPT_PANE.set(Some(ScriptPane {
        chat,
        bubbles,
        model_chip,
        input_box,
        input_scroll,
        input,
        placeholder,
        send,
        top,
        bottom,
        index,
        index_scroll,
        index_rows,
        editor,
        alias,
        tabs,
        code_scroll: scroll,
        code,
        code_rect_full,
        code_rect_tabbed,
        buttons: [back, save, delete],
    }));
    script_show_index();
}

/// Sync the active right-hand editor text view into its backing buffer.
fn script_sync_active_buffer() {
    let text = SCRIPT_PANE.with_borrow(|pane| pane.as_ref().map(|p| p.code.string().to_string())).unwrap_or_default();
    if SCRIPT_TAB.get() == 0 {
        SCRIPT_CODE_BUF.set(text);
    } else {
        SCRIPT_PROGRAM.with_borrow_mut(|prog| {
            if let Some(p) = prog {
                if p.text != text {
                    p.text = text;
                    p.dirty = true;
                }
            }
        });
    }
}

/// Show the `Script | Card program` switcher when a card program is present,
/// resizing the editor scroll view to make room for it.
fn script_sync_tab_visibility() {
    let has_program = SCRIPT_PROGRAM.with_borrow(Option::is_some);
    SCRIPT_PANE.with_borrow(|pane| {
        let Some(p) = pane else { return };
        let editor_open = p.index.isHidden();
        if !editor_open {
            p.tabs.setHidden(true);
            return;
        }
        p.tabs.setHidden(!has_program);
        p.code_scroll.setFrame(if has_program { p.code_rect_tabbed } else { p.code_rect_full });
        if let Some(name) = SCRIPT_PROGRAM.with_borrow(|prog| prog.as_ref().map(|p| p.name.clone())) {
            p.tabs.setLabel_forSegment(&ns(&name), 1);
        } else {
            p.tabs.setLabel_forSegment(&ns("Card program"), 1);
        }
    });
    if !has_program && SCRIPT_TAB.get() != 0 {
        script_switch_tab(0);
    }
}

fn script_switch_tab(tab: usize) {
    if SCRIPT_WORK.with_borrow(|w| w.is_some()) {
        return;
    }
    let tab = if tab == 1 && SCRIPT_PROGRAM.with_borrow(Option::is_some) { 1 } else { 0 };
    if SCRIPT_TAB.get() == tab {
        return;
    }
    script_sync_active_buffer();
    SCRIPT_TAB.set(tab);
    let shown = if tab == 0 {
        SCRIPT_CODE_BUF.with_borrow(|s| s.clone())
    } else {
        SCRIPT_PROGRAM.with_borrow(|p| p.as_ref().map(|p| p.text.clone()).unwrap_or_default())
    };
    SCRIPT_PANE.with_borrow(|pane| {
        if let Some(p) = pane {
            p.tabs.setSelectedSegment(tab as NSInteger);
            p.code.setString(&ns(&shown));
        }
    });
}

/// Size the message box to what is typed in it, between one line and about
/// seven, and give the conversation the room above it.
fn script_input_layout() {
    SCRIPT_PANE.with_borrow(|pane| {
        let Some(p) = pane else { return };
        let typed = (|| {
            let layout = unsafe { p.input.layoutManager() }?;
            let container = unsafe { p.input.textContainer() }?;
            layout.ensureLayoutForTextContainer(&container);
            Some(layout.usedRectForTextContainer(&container).size.height)
        })()
        .unwrap_or(16.0);
        let h = (typed + 16.0).clamp(34.0, 132.0);
        let place = |v: &NSView, x: f64, top: f64, w: f64, h: f64| {
            v.setFrame(NSRect::new(NSPoint::new(x, PLUGINS_H - top - h), NSSize::new(w, h)));
        };
        let (x, box_top) = (28.0, p.bottom - h);
        let chip_h = 24.0;
        let chip_top = box_top - 6.0 - chip_h;
        place(&p.model_chip, x, chip_top, CHAT_W, chip_h);
        place(&p.input_box, x, box_top, CHAT_W, h);
        place(&p.input_scroll, x + 6.0, box_top + 2.0, CHAT_W - 6.0 - 34.0, h - 4.0);
        place(&p.placeholder, x + 15.0, box_top + 8.0, CHAT_W - 54.0, 17.0);
        place(&p.send, x + CHAT_W - 31.0, p.bottom - 30.0, 26.0, 26.0);
        place(&p.chat, x, p.top, CHAT_W, chip_top - 6.0 - p.top);
        p.placeholder.setHidden(p.input.string().length() > 0 || p.chat.isHidden());
    });
    script_chat_draw();
}

/// Show the list of saved scripts, read afresh, in place of the editor.
fn script_show_index() {
    if SCRIPT_WORK.with_borrow(|w| w.is_some()) {
        return;
    }
    let saved = scripts::list();
    SCRIPT_PANE.with_borrow(|pane| {
        let Some(p) = pane else { return };
        let mtm = MainThreadMarker::new().expect("main thread");
        for view in &p.editor {
            view.setHidden(true);
        }
        p.index.setHidden(false);
        for old in p.index_rows.subviews().iter() {
            old.removeFromSuperview();
        }
        const ROW: f64 = 52.0;
        const EDGE: f64 = 8.0;
        let width = p.index_scroll.contentSize().width;
        let height = (EDGE + saved.len() as f64 * (ROW + 6.0)).max(p.index_scroll.contentSize().height);
        p.index_rows.setFrame(NSRect::new(NSPoint::ZERO, NSSize::new(width, height)));
        let t = target();
        // The view's origin is at the bottom; `top` runs down from the top.
        let put = |v: &NSView, x: f64, top: f64, w: f64, h: f64| {
            v.setFrame(NSRect::new(NSPoint::new(x, height - top - h), NSSize::new(w, h)));
            p.index_rows.addSubview(v);
        };
        if saved.is_empty() {
            let none = label("No scripts yet. New Script starts one: say what it should do, and save it under an alias.", 12.0, true, mtm);
            none.setAlignment(NSTextAlignment::Center);
            put(&none, 40.0, height / 2.0 - 16.0, width - 80.0, 32.0);
        }
        for (i, script) in saved.iter().enumerate() {
            let top = EDGE + i as f64 * (ROW + 6.0);
            let card = rounded_box(10.0, mtm);
            card.setFillColor(&NSColor::labelColor().colorWithAlphaComponent(0.06));
            put(&card, EDGE, top, width - 2.0 * EDGE, ROW);
            // Its own icon, as the launcher shows it, or the usual one.
            let own = script.icon.as_deref().map(scripts::icon_named);
            let file = match &own {
                Some(scripts::Icon::File(path)) => {
                    let path = path.to_string_lossy().to_string();
                    let app = path.ends_with(".app");
                    (!app).then(|| NSImage::initWithContentsOfFile(<NSImage as objc2::AnyThread>::alloc(), &ns(&path))).flatten().or_else(|| Some(NSWorkspace::sharedWorkspace().iconForFile(&ns(&path))))
                }
                _ => None,
            };
            if let Some(image) = file {
                let icon = NSImageView::imageViewWithImage(&image, mtm);
                icon.setImageScaling(objc2_app_kit::NSImageScaling::ScaleProportionallyUpOrDown);
                put(&icon, EDGE + 10.0, top + 12.0, 28.0, 28.0);
            } else {
                let named = match &own {
                    Some(scripts::Icon::Symbol(name)) if NSImage::imageWithSystemSymbolName_accessibilityDescription(&ns(name), None).is_some() => name.as_str(),
                    _ => "applescript.fill",
                };
                let icon = symbol_view(named, 16.0, mtm);
                icon.setContentTintColor(Some(&NSColor::controlAccentColor()));
                put(&icon, EDGE + 12.0, top + 14.0, 24.0, 24.0);
            }
            let name = label(&script.alias, 13.0, false, mtm);
            name.setFont(Some(&NSFont::systemFontOfSize_weight(13.0, unsafe { objc2_app_kit::NSFontWeightSemibold })));
            put(&name, EDGE + 46.0, top + 8.0, width - 2.0 * EDGE - 110.0, 18.0);
            // What it does, as the launcher shows it too.
            let summary = label(&script.description, 11.0, true, mtm);
            summary.setLineBreakMode(objc2_app_kit::NSLineBreakMode::ByTruncatingTail);
            summary.setMaximumNumberOfLines(1);
            put(&summary, EDGE + 46.0, top + 28.0, width - 2.0 * EDGE - 110.0, 15.0);
            let open = label("Open ›", 11.0, true, mtm);
            open.setAlignment(NSTextAlignment::Right);
            put(&open, width - EDGE - 62.0, top + 18.0, 50.0, 15.0);
            // A clear button over the whole row takes the click.
            let hit = NSButton::new(mtm);
            hit.setTitle(&ns(""));
            hit.setBordered(false);
            hit.setTransparent(true);
            hit.setTag(i as NSInteger);
            unsafe {
                hit.setTarget(Some(&t));
                hit.setAction(Some(sel!(scriptOpen:)));
            }
            put(&hit, EDGE, top, width - 2.0 * EDGE, ROW);
        }
        // The first is at the top, which is the far end of the view.
        p.index_rows.scrollPoint(NSPoint::new(0.0, height));
    });
    SCRIPT_INDEX.set(saved);
}

/// Open the editor on a saved script, or on a new one, with a fresh
/// conversation.
fn script_open(saved: Option<scripts::Saved>) {
    if SCRIPT_WORK.with_borrow(|w| w.is_some()) {
        return;
    }
    let code = saved.as_ref().and_then(scripts::read).unwrap_or_default();
    let alias_text = saved.as_ref().map(|s| s.alias.clone()).unwrap_or_default();
    SCRIPT_CODE_BUF.set(code.clone());
    SCRIPT_LOADED_CODE.set(code.clone());
    SCRIPT_LOADED_ALIAS.set(alias_text.clone());
    SCRIPT_BACK_WARNED.set(false);
    SCRIPT_TAB.set(0);
    let program = saved
        .as_ref()
        .and_then(|s| scripts::card_program(s.card.as_deref()))
        .and_then(|name| {
            crate::cards::read_program(&name).map(|text| ScriptProgramState {
                name,
                loaded: Some(text.clone()),
                text,
                dirty: false,
            })
        });
    SCRIPT_PROGRAM.set(program);
    SCRIPT_OPEN.set(saved);
    SCRIPT_PANE.with_borrow(|pane| {
        let Some(p) = pane else { return };
        p.alias.setStringValue(&ns(&alias_text));
        p.code.setString(&ns(&code));
        p.tabs.setSelectedSegment(0);
        p.input.setString(&ns(""));
        p.index.setHidden(true);
        for view in &p.editor {
            view.setHidden(false);
        }
        // Typing starts in the message box.
        if let Some(window) = p.input.window() {
            window.makeFirstResponder(Some(&p.input));
        }
    });
    script_sync_tab_visibility();
    script_chat_reset();
}

/// Refresh the saved-scripts list in place, only when the index is currently visible.
fn script_refresh_index_if_visible() {
    let visible = SCRIPT_PANE.with_borrow(|p| p.as_ref().is_some_and(|p| !p.index.isHidden()));
    if visible {
        script_show_index();
    }
}

// ---- the conversation

fn script_chat_reset() {
    let ask_cfg = controller().map(|c| c.config().ask).unwrap_or_else(|| config::load(None).config.ask);
    let apple_active = ask::resolve(&ask_cfg, ask::Scope::Scripts, None).is_ok_and(|r| r.is_apple());
    let intro = if apple_active { CHAT_HELLO_APPLE } else { CHAT_HELLO };
    SCRIPT_CHAT.set(vec![ChatEntry { user: false, text: intro.to_string(), in_history: false }]);
    script_input_layout();
}

/// The user said something (`user`), or the assistant or the page did.
fn script_chat_push(user: bool, text: &str, in_history: bool) {
    SCRIPT_CHAT.with_borrow_mut(|chat| chat.push(ChatEntry { user, text: text.to_string(), in_history }));
    script_chat_draw();
}

/// Replace the last thing said: "Thinking…" becomes what was written.
fn script_chat_settle(text: &str, in_history: bool) {
    SCRIPT_CHAT.with_borrow_mut(|chat| match chat.last_mut() {
        Some(last) if !last.user => {
            last.text = text.to_string();
            last.in_history = in_history;
        }
        _ => chat.push(ChatEntry { user: false, text: text.to_string(), in_history }),
    });
    script_chat_draw();
}

/// Lay the conversation out as bubbles, oldest at the top, and show the newest.
fn script_chat_draw() {
    SCRIPT_PANE.with_borrow(|pane| {
        let Some(pane) = pane else { return };
        let mtm = MainThreadMarker::new().expect("main thread");
        const PAD_X: f64 = 9.0;
        const PAD_Y: f64 = 6.0;
        const EDGE: f64 = 8.0;
        let width = CHAT_W - 18.0; // room for the scroller
        let widest = width - 2.0 * EDGE - 26.0;
        // Each bubble: whose, its label, and the label's size.
        let laid: Vec<(bool, Retained<NSTextField>, NSSize)> = SCRIPT_CHAT.with_borrow(|chat| {
            chat.iter()
                .map(|entry| {
                    let l = label("", 12.0, false, mtm);
                    l.setSelectable(true);
                    l.setAllowsEditingTextAttributes(true);
                    let attr = crate::markdown::attributed(&entry.text, 12.0, entry.user, mtm);
                    l.setAttributedStringValue(&attr);
                    let bounds = NSRect::new(NSPoint::ZERO, NSSize::new(widest - 2.0 * PAD_X, 10_000.0));
                    let size = l.cell().map(|c| c.cellSizeForBounds(bounds)).unwrap_or(NSSize::new(60.0, 16.0));
                    (entry.user, l, size)
                })
                .collect()
        });
        let total: f64 = EDGE + laid.iter().map(|(_, _, size)| size.height + 2.0 * PAD_Y + EDGE).sum::<f64>();
        let height = total.max(pane.chat.contentSize().height);
        for old in pane.bubbles.subviews().iter() {
            old.removeFromSuperview();
        }
        pane.bubbles.setFrame(NSRect::new(NSPoint::ZERO, NSSize::new(width, height)));
        // The view's origin is at the bottom; `y` runs down from the top.
        let mut y = EDGE;
        for (user, l, size) in laid {
            let (w, h) = (size.width.ceil() + 2.0 * PAD_X, size.height.ceil() + 2.0 * PAD_Y);
            let x = if user { width - EDGE - w } else { EDGE };
            let bubble = rounded_box(11.0, mtm);
            let fill = if user { NSColor::controlAccentColor() } else { NSColor::labelColor().colorWithAlphaComponent(0.09) };
            bubble.setFillColor(&fill);
            bubble.setFrame(NSRect::new(NSPoint::new(x, height - y - h), NSSize::new(w, h)));
            pane.bubbles.addSubview(&bubble);
            l.setFrame(NSRect::new(NSPoint::new(x + PAD_X, height - y - h + PAD_Y), NSSize::new(w - 2.0 * PAD_X, h - 2.0 * PAD_Y)));
            pane.bubbles.addSubview(&l);
            y += h + EDGE;
        }
        // The newest is at the bottom, which is the view's origin.
        pane.bubbles.scrollPoint(NSPoint::ZERO);
    });
}

// ---- sending, saving, deleting

/// The alias and the AppleScript as they are on the page now.
fn script_texts() -> Option<(String, String)> {
    script_sync_active_buffer();
    let alias = SCRIPT_PANE.with_borrow(|pane| pane.as_ref().map(|p| p.alias.stringValue().to_string()))?;
    let code = SCRIPT_CODE_BUF.with_borrow(|c| c.trim().to_string());
    Some((alias, code))
}

/// Whether the editor holds unsaved changes compared to what was loaded.
fn script_has_unsaved() -> bool {
    let Some((alias, code)) = script_texts() else { return false };
    let loaded_alias = SCRIPT_LOADED_ALIAS.with_borrow(|s| s.clone());
    let loaded_code = SCRIPT_LOADED_CODE.with_borrow(|s| s.trim().to_string());
    let prog_dirty = SCRIPT_PROGRAM.with_borrow(|p| p.as_ref().is_some_and(|p| p.dirty));
    alias.trim() != loaded_alias.trim() || code != loaded_code || prog_dirty
}

/// Resolve the assistant for Scripts chat from the live config.
fn script_resolved() -> Result<ask::Resolved, String> {
    let ask_cfg = controller().map(|c| c.config().ask).unwrap_or_else(|| config::load(None).config.ask);
    ask::resolve(&ask_cfg, ask::Scope::Scripts, None)
}

/// Toggle editor controls while background work is in flight.
/// During `Answering`, the send button becomes a Cancel button and stays enabled.
fn script_set_busy(busy: bool, cancellable: bool) {
    SCRIPT_PANE.with_borrow(|pane| {
        let Some(pane) = pane else { return };
        for button in &pane.buttons {
            button.setEnabled(!busy);
        }
        pane.model_chip.setEnabled(!busy);
        pane.tabs.setEnabled(!busy);
        pane.alias.setEditable(!busy);
        pane.code.setEditable(!busy);
        if busy && cancellable {
            pane.send.setEnabled(true);
            pane.send.setImage(symbol("stop.circle.fill", 22.0).as_deref());
            pane.send.setContentTintColor(Some(&NSColor::systemRedColor()));
            pane.send.setToolTip(Some(&ns("Cancel")));
        } else {
            pane.send.setEnabled(!busy);
            pane.send.setImage(symbol("arrow.up.circle.fill", 22.0).as_deref());
            pane.send.setContentTintColor(Some(&NSColor::controlAccentColor()));
            pane.send.setToolTip(Some(&ns("Send (Return). Shift-Return starts a new line.")));
        }
    });
}

/// Start waiting on `work`, saying what is going on: editor controls are locked
/// until it is done.
fn script_begin(work: ScriptWork, saying: &str) {
    let cancellable = matches!(work, ScriptWork::Answering { .. });
    SCRIPT_WORK.set(Some(work));
    SCRIPT_BACK_WARNED.set(false);
    script_chat_push(false, saying, false);
    script_set_busy(true, cancellable);
    if SCRIPT_TIMER.with_borrow(|t| t.is_none()) {
        let t = target();
        let timer = unsafe {
            NSTimer::scheduledTimerWithTimeInterval_target_selector_userInfo_repeats(0.15, &t, sel!(scriptTick:), None, true)
        };
        SCRIPT_TIMER.set(Some(timer));
    }
}

/// Cancel an in-flight assistant request and unlock the editor immediately.
fn script_cancel() {
    if !SCRIPT_WORK.with_borrow(|w| matches!(w, Some(ScriptWork::Answering { .. }))) {
        return;
    }
    // Dropping `ScriptWork::Answering` kills the child process.
    SCRIPT_WORK.set(None);
    if let Some(timer) = SCRIPT_TIMER.take() {
        timer.invalidate();
    }
    script_set_busy(false, false);
    script_chat_settle("Cancelled.", false);
}

/// Send what is in the message box to the assistant, with the script as it
/// stands and the conversation so far. It answers with a script or in words.
fn script_send() {
    if SCRIPT_WORK.with_borrow(|w| w.is_some()) {
        return;
    }
    let message = SCRIPT_PANE.with_borrow(|p| p.as_ref().map(|p| p.input.string().to_string())).unwrap_or_default();
    let message = message.trim().to_string();
    if message.is_empty() {
        return;
    }
    let resolved = match script_resolved() {
        Ok(r) => r,
        Err(err) => {
            script_remind(&err);
            return;
        }
    };
    let code = script_texts().map(|(_, code)| code).unwrap_or_default();
    // Only actual user/assistant turns, compile errors, and risk verdicts go along.
    let earlier: Vec<(bool, String)> = SCRIPT_CHAT.with_borrow(|chat| {
        chat.iter().filter(|e| e.in_history).map(|e| (e.user, e.text.clone())).collect()
    });
    // Its card program goes along while the script still names it.
    let named = scripts::card_program(scripts::card(&code).as_deref());
    let program = SCRIPT_PROGRAM
        .with_borrow(|p| p.clone())
        .filter(|p| named.as_deref() == Some(p.name.as_str()));
    let prog_ref = program.as_ref().map(|p| (p.name.as_str(), p.text.as_str()));

    let (instructions, prompt, retry_payload) = if resolved.is_apple() {
        match scripts::prompt_compact(&code, prog_ref, &earlier, &message, true) {
            Ok((inst, body)) => {
                let retry = if !earlier.is_empty() {
                    scripts::prompt_compact(&code, prog_ref, &[], &message, false)
                        .ok()
                        .filter(|(ri, rb)| ri != &inst || rb != &body)
                } else {
                    None
                };
                (inst, body, retry)
            }
            Err(why) => {
                script_remind(&why);
                return;
            }
        }
    } else {
        (String::new(), scripts::prompt(&code, prog_ref, &earlier, &message), None)
    };

    let name = resolved.ask_heading();
    SCRIPT_PANE.with_borrow(|pane| {
        if let Some(pane) = pane {
            pane.input.setString(&ns(""));
        }
    });
    script_chat_push(true, &message, true);
    script_input_layout();
    match ask::start_resolved_scripts(&resolved, &instructions, &prompt) {
        Ok(request) => script_begin(
            ScriptWork::Answering {
                request,
                resolved,
                retry_payload,
                retried_overflow: false,
                repaired_compile: false,
            },
            &format!("{name} is thinking…"),
        ),
        Err(error) => script_chat_push(false, &format!("{name} could not be started: {error}"), false),
    }
}

/// Something the page has to say: said once, not stacked up by repeated clicks.
fn script_remind(text: &str) {
    let repeated = SCRIPT_CHAT.with_borrow(|chat| chat.last().is_some_and(|last| !last.user && last.text == text));
    if !repeated {
        script_chat_push(false, text, false);
    }
}

/// Return to the scripts index; require a second click when there are unsaved changes.
fn script_back() {
    if SCRIPT_WORK.with_borrow(|w| w.is_some()) {
        return;
    }
    if script_has_unsaved() && !SCRIPT_BACK_WARNED.get() {
        SCRIPT_BACK_WARNED.set(true);
        script_remind("Unsaved changes. Save, or click ‹ All Scripts again to discard.");
        return;
    }
    SCRIPT_BACK_WARNED.set(false);
    script_show_index();
}

/// Show a non-blocking sheet attached to the Settings window (never `runModal`)
/// and invoke `on_confirm` only when the primary action button is chosen.
fn confirm_sheet(title: &str, message: &str, confirm_label: &str, on_confirm: impl Fn() + 'static) {
    let Some(mtm) = MainThreadMarker::new() else { return };
    let window = WINDOW.with_borrow(|w| w.clone());
    let Some(window) = window else {
        on_confirm();
        return;
    };
    let alert = NSAlert::new(mtm);
    alert.setAlertStyle(NSAlertStyle::Warning);
    alert.setMessageText(&ns(title));
    alert.setInformativeText(&ns(message));
    let confirm = alert.addButtonWithTitle(&ns(confirm_label));
    let cancel = alert.addButtonWithTitle(&ns("Cancel"));
    // Make Cancel the default key equivalent so Return does not accidentally overwrite.
    confirm.setKeyEquivalent(&ns(""));
    cancel.setKeyEquivalent(&ns("\r"));
    let block = block2::RcBlock::new(move |response: objc2_app_kit::NSModalResponse| {
        if response == NSAlertFirstButtonReturn {
            on_confirm();
        }
    });
    alert.beginSheetModalForWindow_completionHandler(&window, Some(&block));
}

/// Save: validate alias, card program, and conflicts, then compile before writing.
fn script_save() {
    if SCRIPT_WORK.with_borrow(|w| w.is_some()) {
        return;
    }
    let Some((alias, code)) = script_texts() else { return };
    let Some(alias) = scripts::tidy_alias(&alias) else {
        script_remind("Give it an alias first, top right: 2–32 chars of letters, digits, - and _, with at least one letter or digit (and not “script”).");
        return;
    };
    if code.is_empty() {
        script_remind("There is no script to save yet.");
        return;
    }
    let open_alias = SCRIPT_OPEN.with_borrow(|o| o.as_ref().map(|s| s.alias.clone()));
    let named_card = scripts::card_program(scripts::card(&code).as_deref());
    // Resolve card program state: if the user renamed `-- card: a.sh` to `b.sh`,
    // carry the editor's program text over to the new name and mark it dirty.
    let program = match named_card.as_deref() {
        Some(prog_name) => {
            let current = SCRIPT_PROGRAM.with_borrow(|p| p.clone());
            match current {
                Some(p) if p.name == prog_name => Some(p),
                Some(mut p) => {
                    p.name = prog_name.to_string();
                    p.loaded = crate::cards::read_program(prog_name);
                    p.dirty = true;
                    Some(p)
                }
                None if crate::cards::program_exists(prog_name) => None,
                None => {
                    script_remind(&format!("-- card: {prog_name} names a card program that has not been written yet. Ask the assistant to write it or remove the card line."));
                    return;
                }
            }
        }
        None => None,
    };

    // Check for alias collisions (exact or normalized via `plain()`), built-in keyword
    // shadowing, or shared/externally-modified card programs.
    let mut warnings: Vec<String> = Vec::new();
    let existing = scripts::list();
    if let Some(clash) = existing.iter().find(|s| {
        open_alias.as_deref() != Some(s.alias.as_str()) && (s.alias == alias || scripts::same_invocation(&s.alias, &alias))
    }) {
        if clash.alias == alias {
            warnings.push(format!("Another script named “{}” already exists and will be overwritten.", clash.alias));
        } else {
            warnings.push(format!("“{alias}” invokes the same word as existing script “{}”.", clash.alias));
        }
    }
    if let Some(kw) = scripts::shadows_keyword(&alias) {
        warnings.push(format!("“{alias}” matches the built-in “{kw}” command, so it may be shadowed in search."));
    }
    if let Some(ref p) = program {
        if p.dirty {
            let shared = scripts::other_scripts_using_card(&p.name, open_alias.as_deref());
            if !shared.is_empty() {
                warnings.push(format!("Card program “{}” is also used by: {}. Saving will update it for all of them.", p.name, shared.join(", ")));
            }
            if let Some(disk) = crate::cards::read_program(&p.name) {
                if p.loaded.as_deref() != Some(disk.as_str()) {
                    warnings.push(format!("Card program “{}” was modified on disk since you opened it. Saving will overwrite those changes.", p.name));
                }
            }
        }
    }

    let start_save = move || {
        let check = scripts::check_in_background(&code);
        script_begin(
            ScriptWork::Saving { alias: alias.clone(), code: code.clone(), program: program.clone(), check },
            "Checking that it compiles…",
        );
    };

    if warnings.is_empty() {
        start_save();
    } else {
        confirm_sheet("Save anyway?", &warnings.join("\n\n"), "Save", start_save);
    }
}

fn script_delete() {
    if SCRIPT_WORK.with_borrow(|w| w.is_some()) {
        return;
    }
    // A new one that was never saved is only put aside; a saved one goes to Trash.
    if let Some(saved) = SCRIPT_OPEN.take() {
        let old_card = saved.card.clone();
        scripts::delete(&saved);
        if let Some(named) = old_card.as_deref() {
            if !scripts::list().iter().any(|other| other.card.as_deref() == Some(named)) {
                crate::cardwindow::close(named);
                crate::cards::invalidate(named);
            }
        }
        event_log(&format!("script {}: moved to Trash", saved.alias));
        if let Some(c) = controller() {
            c.invalidate_scripts();
        }
    }
    SCRIPT_BACK_WARNED.set(false);
    script_show_index();
}

/// What is said about a script (and its card program) that compiles.
fn script_verdict(code: &str) -> String {
    let mut risks = scripts::risks(code);
    if let Some(named) = scripts::card_program(scripts::card(code).as_deref()) {
        if let Some(prog) = SCRIPT_PROGRAM.with_borrow(|p| p.clone()).filter(|p| p.name == named) {
            risks.extend(crate::cards::program_risks(&prog.text));
        }
    }
    if risks.is_empty() {
        "It compiles.".to_string()
    } else {
        format!("It compiles. Note: it {}.", risks.join(", "))
    }
}

fn script_tick() {
    // Set when a save went through: the page then goes back to the list.
    let mut saved_now = false;
    // What to say now that the work is done, and whether the assistant should see it in `earlier`.
    let done: Option<(String, bool)> = match SCRIPT_WORK.take() {
        None => Some((String::new(), false)),
        Some(ScriptWork::Answering {
            request,
            resolved,
            retry_payload,
            retried_overflow,
            repaired_compile,
        }) => {
            let late = (request.started.elapsed() > ask::DEADLINE)
                .then(|| Err(ask::AskError::other("no answer in time")));
            match request.poll().or(late) {
                None => {
                    SCRIPT_WORK.set(Some(ScriptWork::Answering {
                        request,
                        resolved,
                        retry_payload,
                        retried_overflow,
                        repaired_compile,
                    }));
                    None
                }
                Some(Err(error)) => {
                    if error.kind == ask::ErrorKind::ContextOverflow && !retried_overflow {
                        if let Some((inst, body)) = retry_payload {
                            if let Ok(retry_req) = ask::start_resolved_scripts(&resolved, &inst, &body) {
                                SCRIPT_WORK.set(Some(ScriptWork::Answering {
                                    request: retry_req,
                                    resolved,
                                    retry_payload: None,
                                    retried_overflow: true,
                                    repaired_compile,
                                }));
                                script_chat_settle("Shortening context and retrying on Apple Intelligence…", false);
                                script_set_busy(true, true);
                                return;
                            }
                        }
                    }
                    if error.kind == ask::ErrorKind::ModelNotReady {
                        std::thread::spawn(|| {
                            let _ = crate::apple_ai::refresh_status();
                        });
                    }
                    Some((format!("No answer: {}", error.message), false))
                }
                Some(Ok(output)) => {
                    let scripts::Reply { script, program, mut said } = scripts::split(&output);
                    if let Some((name, text)) = program {
                        let loaded = crate::cards::read_program(&name);
                        SCRIPT_PROGRAM.set(Some(ScriptProgramState { name: name.clone(), text: text.clone(), loaded, dirty: true }));
                        // If the user is currently viewing the card program tab, update it live.
                        if SCRIPT_TAB.get() == 1 {
                            SCRIPT_PANE.with_borrow(|pane| {
                                if let Some(pane) = pane {
                                    pane.code.setString(&ns(&text));
                                }
                            });
                        }
                        script_sync_tab_visibility();
                        let syntax_note = match crate::cards::check_program(&text) {
                            Ok(None) => String::new(),
                            Ok(Some(note)) => format!(" ({note})"),
                            Err(err) => format!(" — syntax error: {err}"),
                        };
                        let note = format!("Card program {name} is on the {name} tab{syntax_note}. It runs whenever the row is shown.");
                        said = if said.is_empty() { note } else { format!("{said}\n{note}") };
                    }
                    match script {
                        None if said.is_empty() => Some(("The assistant said nothing. Try again.".to_string(), false)),
                        // Words only: an answer, a review, or card-program-only update.
                        None => Some((said, true)),
                        Some(code) => {
                            SCRIPT_CODE_BUF.set(code.clone());
                            if SCRIPT_TAB.get() == 0 {
                                SCRIPT_PANE.with_borrow(|pane| {
                                    if let Some(pane) = pane {
                                        pane.code.setString(&ns(&code));
                                    }
                                });
                            }
                            let check = scripts::check_in_background(&code);
                            SCRIPT_WORK.set(Some(ScriptWork::Checking {
                                said,
                                code,
                                resolved,
                                repaired_compile,
                                check,
                            }));
                            script_chat_settle("Written. Checking that it compiles…", false);
                            script_set_busy(true, false);
                            None
                        }
                    }
                }
            }
        }
        Some(ScriptWork::Checking { said, code, resolved, repaired_compile, check }) => {
            let said = if said.is_empty() { "The script is on the right.".to_string() } else { said };
            match check.try_recv() {
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    SCRIPT_WORK.set(Some(ScriptWork::Checking { said, code, resolved, repaired_compile, check }));
                    None
                }
                Err(_) => Some((format!("{said}\nIt could not be checked."), true)),
                Ok(Err(error)) => {
                    // 1-shot automatic compile repair for on-device Apple Intelligence.
                    if resolved.is_apple() && !repaired_compile {
                        let fix_msg = format!("Fix this osacompile error and return the complete fixed AppleScript: {error}");
                        if let Ok((inst, body)) = scripts::prompt_compact(&code, None, &[], &fix_msg, false) {
                            if let Ok(req) = ask::start_resolved_scripts(&resolved, &inst, &body) {
                                SCRIPT_WORK.set(Some(ScriptWork::Answering {
                                    request: req,
                                    resolved,
                                    retry_payload: None,
                                    retried_overflow: true,
                                    repaired_compile: true,
                                }));
                                if !said.is_empty() && said != "The script is on the right." {
                                    script_chat_settle(&said, true);
                                    script_chat_push(false, &format!("Compile error ({error}). Fixing once with Apple Intelligence…"), false);
                                } else {
                                    script_chat_settle(&format!("Compile error ({error}). Fixing once with Apple Intelligence…"), false);
                                }
                                script_set_busy(true, true);
                                return;
                            }
                        }
                    }
                    Some((format!("{said}\nIt does not compile yet ({error}). Tell me what to fix."), true))
                }
                Ok(Ok(())) => Some((format!("{said}\n{}", script_verdict(&code)), true)),
            }
        }
        Some(ScriptWork::Saving { alias, code, program, check }) => match check.try_recv() {
            Err(std::sync::mpsc::TryRecvError::Empty) => {
                SCRIPT_WORK.set(Some(ScriptWork::Saving { alias, code, program, check }));
                None
            }
            Err(_) => Some(("It could not be checked, so it was not saved.".to_string(), false)),
            Ok(Err(error)) => Some((format!("Not saved: it does not compile ({error})."), true)),
            Ok(Ok(())) => {
                // Stage & validate card program first so we never commit a half-broken save.
                let mut prog_err: Option<String> = None;
                if let Some(ref p) = program {
                    if p.dirty {
                        if let Err(err) = crate::cards::check_program(&p.text) {
                            prog_err = Some(format!("Not saved: card program {} has a syntax error ({err}).", p.name));
                        } else if let Err(err) = crate::cards::save_program(&p.name, &p.text) {
                            prog_err = Some(format!("Not saved: card program {} could not be saved ({err}).", p.name));
                        }
                    }
                }
                if let Some(err) = prog_err {
                    Some((err, true))
                } else {
                    match scripts::save(&alias, &code) {
                        Ok(path) => {
                            event_log(&format!("script {alias}: saved"));
                            let old = SCRIPT_OPEN.take();
                            let (description, icon, card) = (scripts::description(&code), scripts::icon(&code), scripts::card(&code));
                            // Clean up old alias file (on rename) and any now-unreferenced card program.
                            if let Some(old) = old {
                                if old.alias != alias {
                                    crate::cards::move_to_trash(&old.path);
                                }
                                if old.card != card {
                                    scripts::trash_card_if_unreferenced(old.card.as_deref());
                                    if let Some(old_card) = old.card.as_deref() {
                                        if !scripts::list().iter().any(|s| s.card.as_deref() == Some(old_card)) {
                                            crate::cardwindow::close(old_card);
                                            crate::cards::invalidate(old_card);
                                        }
                                    }
                                }
                            }
                            if let Some(ref p) = program {
                                SCRIPT_PROGRAM.set(Some(ScriptProgramState {
                                    name: p.name.clone(),
                                    text: p.text.clone(),
                                    loaded: Some(p.text.clone()),
                                    dirty: false,
                                }));
                            }
                            SCRIPT_OPEN.set(Some(scripts::Saved { alias: alias.clone(), path, description, icon, card, keep: scripts::keeps(&code) }));
                            SCRIPT_LOADED_ALIAS.set(alias);
                            SCRIPT_LOADED_CODE.set(code);
                            SCRIPT_BACK_WARNED.set(false);
                            if let Some(c) = controller() {
                                c.invalidate_scripts();
                            }
                            saved_now = true;
                            Some((String::new(), false))
                        }
                        Err(error) => Some((format!("Not saved: {error}"), false)),
                    }
                }
            }
        },
    };
    let Some((text, in_history)) = done else { return };
    if let Some(timer) = SCRIPT_TIMER.take() {
        timer.invalidate();
    }
    script_set_busy(false, false);
    if saved_now {
        script_show_index();
    } else if !text.is_empty() {
        script_chat_settle(&text, in_history);
    }
}

/// The plugins down the left; the selected one's page beside them.
fn plugins(mtm: MainThreadMarker) -> Retained<NSViewController> {
    let width = SIDEBAR_W + PANE_W;
    let root = NSView::initWithFrame(NSView::alloc(mtm), NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(width, PLUGINS_H)));
    CONTROLS.with_borrow_mut(|c| c.plugins.clear());
    LISTS.with_borrow_mut(Vec::clear);
    // `top` is measured from the top edge, as in `Form`.
    let place = |v: &NSView, x: f64, top: f64, w: f64, h: f64| {
        v.setFrame(NSRect::new(NSPoint::new(x, PLUGINS_H - top - h), NSSize::new(w, h)));
        root.addSubview(v);
    };

    // A quiet panel behind the list, and a hairline between it and the page.
    let panel = rounded_box(0.0, mtm);
    panel.setFillColor(&NSColor::labelColor().colorWithAlphaComponent(0.035));
    place(&panel, 0.0, 0.0, SIDEBAR_W, PLUGINS_H);
    let line = NSBox::new(mtm);
    line.setBoxType(NSBoxType::Separator);
    place(&line, SIDEBAR_W, 0.0, 1.0, PLUGINS_H);

    let mut rows = Vec::new();
    let t = target();
    for (i, meta) in crate::plugins::all().enumerate() {
        let top = 14.0 + i as f64 * (ROW_H + 2.0);
        let highlight = rounded_box(7.0, mtm);
        place(&highlight, 10.0, top, SIDEBAR_W - 20.0, ROW_H);
        let icon = symbol_view(plugin_symbol(meta.id), 13.0, mtm);
        place(&icon, 18.0, top + 6.0, 22.0, 20.0);
        let name = label(meta.name, 13.0, false, mtm);
        name.setLineBreakMode(objc2_app_kit::NSLineBreakMode::ByTruncatingTail);
        place(&name, 46.0, top + 7.0, SIDEBAR_W - 46.0 - 44.0, 18.0);
        let off = label("Off", 11.0, true, mtm);
        off.setAlignment(NSTextAlignment::Right);
        place(&off, SIDEBAR_W - 50.0, top + 9.0, 30.0, 14.0);
        // A clear button over the whole row takes the click.
        let hit = NSButton::new(mtm);
        hit.setTitle(&ns(""));
        hit.setBordered(false);
        hit.setTransparent(true);
        hit.setTag(i as NSInteger);
        unsafe {
            hit.setTarget(Some(&t));
            hit.setAction(Some(sel!(pluginRowClicked:)));
        }
        place(&hit, 10.0, top, SIDEBAR_W - 20.0, ROW_H);
        rows.push(PluginRow { highlight, icon, name, off });
    }

    let mut panes = Vec::new();
    for (i, meta) in crate::plugins::all().enumerate() {
        let pane = plugin_pane(i, meta, mtm);
        pane.view.setFrameOrigin(NSPoint::new(SIDEBAR_W + 1.0, 0.0));
        pane.view.setHidden(true);
        root.addSubview(&pane.view);
        panes.push(pane.view);
    }
    PLUGIN_PANES.set(panes);
    PLUGIN_ROWS.set(rows);
    select_plugin(PLUGIN_SHOWN.get());

    let vc = NSViewController::new(mtm);
    vc.setView(&root);
    vc.setTitle(Some(&ns("Plugins")));
    vc.setPreferredContentSize(NSSize::new(width, PLUGINS_H));
    vc
}

fn advanced(mtm: MainThreadMarker) -> Retained<NSViewController> {
    let mut f = Form::new(300.0, mtm);
    let open = button("Open Configuration File", sel!(openConfigFile:), mtm);
    let w = open.frame().size.width;
    f.row("Configuration:", &open, w, 30.0);
    let shown = config::path().map(|p| p.to_string_lossy().replace(&home().to_string_lossy().to_string(), "~")).unwrap_or_default();
    f.note(&format!("{shown}. Everything here is saved there; hand edits apply the next time the panel opens."));
    f.gap(12.0);
    let log = button("Show Log in Finder", sel!(showLog:), mtm);
    let w = log.frame().size.width;
    f.row("Log:", &log, w, 30.0);
    f.note("Shortcut presses, shows and hides, and anything that went wrong.");
    f.gap(12.0);
    let reset = button("Reset Learned Ranking", sel!(resetLearning:), mtm);
    let w = reset.frame().size.width;
    f.row("Learning:", &reset, w, 30.0);
    let learning_note = f.note("Results you choose often rise to the top. This forgets that.");
    f.separator();
    let version = label(&format!("Rusty Spotlight {}", env!("CARGO_PKG_VERSION")), 13.0, true, mtm);
    f.row("Version:", &version, 300.0, 17.0);
    CONTROLS.with_borrow_mut(|c| c.learning_note = Some(learning_note));
    f.controller("Advanced")
}

fn build(mtm: MainThreadMarker) -> Retained<SettingsWindow> {
    let window: Retained<SettingsWindow> = unsafe {
        msg_send![
            SettingsWindow::alloc(mtm),
            initWithContentRect: NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(WIDTH, 372.0)),
            styleMask: NSWindowStyleMask::Titled | NSWindowStyleMask::Closable,
            backing: NSBackingStoreType::Buffered,
            defer: false,
        ]
    };
    unsafe { window.setReleasedWhenClosed(false) };
    // Open on the Space in use, even over a full-screen app.
    window.setCollectionBehavior(NSWindowCollectionBehavior::MoveToActiveSpace | NSWindowCollectionBehavior::FullScreenAuxiliary);
    window.setToolbarStyle(NSWindowToolbarStyle::Preference);

    let tabs = NSTabViewController::new(mtm);
    tabs.setTabStyle(NSTabViewControllerTabStyle::Toolbar);
    for (vc, image) in [
        (general(mtm), "gearshape"),
        (appearance(mtm), "paintpalette"),
        (plugins(mtm), "puzzlepiece.extension"),
        (advanced(mtm), "wrench.and.screwdriver"),
    ] {
        let item = NSTabViewItem::tabViewItemWithViewController(&vc);
        item.setImage(NSImage::imageWithSystemSymbolName_accessibilityDescription(&ns(image), None).as_deref());
        tabs.addTabViewItem(&item);
    }
    window.setContentViewController(Some(&tabs));
    TABS.set(Some(tabs));
    window.center();
    window
}

/// Bring the Settings window forward, building it on first use.
pub fn show(controller: &Controller) {
    let mtm = controller.mtm();
    let window = WINDOW.with_borrow(|w| w.clone()).unwrap_or_else(|| {
        let w = build(mtm);
        WINDOW.set(Some(w.clone()));
        w
    });
    let _ = apple_ai::refresh_status();
    ask::refresh_model_catalogs();
    sync_from(&controller.config());
    script_refresh_index_if_visible();
    // An agent app has to be made active for its window to take the keyboard.
    NSApplication::sharedApplication(mtm).activate();
    window.makeKeyAndOrderFront(None);
}

/// Open Settings directly on the Scripts plugin and open `alias` in its editor.
pub fn reveal_script(controller: &Controller, alias: &str) {
    show(controller);
    TABS.with_borrow(|tabs| {
        if let Some(tabs) = tabs {
            tabs.setSelectedTabViewItemIndex(2);
        }
    });
    if let Some(idx) = crate::plugins::all().position(|m| m.id == "scripts") {
        select_plugin(idx as NSInteger);
    }
    if let Some(saved) = scripts::list().into_iter().find(|s| s.alias == alias) {
        script_open(Some(saved));
    }
}

// ---------------------------------------------------------------- key/value lists

#[derive(Default)]
struct PairIvars {
    /// `aliases` or `links`.
    table: RefCell<String>,
    rows: RefCell<Vec<(String, String)>>,
    view: RefCell<Option<Retained<NSTableView>>>,
    note: RefCell<Option<Retained<NSTextField>>>,
}

define_class!(
    /// An editable two-column list saved as one table of config.toml.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "RSPairList"]
    #[ivars = PairIvars]
    struct PairList;

    unsafe impl NSObjectProtocol for PairList {}

    unsafe impl NSTableViewDataSource for PairList {
        #[unsafe(method(numberOfRowsInTableView:))]
        fn number_of_rows(&self, _table: &NSTableView) -> NSInteger {
            self.ivars().rows.borrow().len() as NSInteger
        }

        #[unsafe(method_id(tableView:objectValueForTableColumn:row:))]
        fn value(&self, _table: &NSTableView, column: Option<&NSTableColumn>, row: NSInteger) -> Option<Retained<AnyObject>> {
            self.value_at(column, row)
        }

        #[unsafe(method(tableView:setObjectValue:forTableColumn:row:))]
        fn set_value(&self, _table: &NSTableView, value: Option<&AnyObject>, column: Option<&NSTableColumn>, row: NSInteger) {
            self.edited(value, column, row);
        }
    }

    impl PairList {
        #[unsafe(method(addRow:))]
        fn add_row(&self, _sender: Option<&AnyObject>) {
            self.add();
        }

        #[unsafe(method(removeRow:))]
        fn remove_row(&self, _sender: Option<&AnyObject>) {
            self.remove();
        }
    }
);

impl PairList {
    fn new(table: &str, mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(PairIvars::default());
        let this: Retained<Self> = unsafe { msg_send![super(this), init] };
        *this.ivars().table.borrow_mut() = table.to_string();
        this
    }

    fn build(&self, f: &Form, titles: (&str, &str), height: f64) {
        let mtm = f.mtm;
        let w = f.width - f.control_x() - 28.0;
        let table = NSTableView::new(mtm);
        for (id, title, width) in [("key", titles.0, 110.0), ("value", titles.1, w - 130.0)] {
            let column = NSTableColumn::initWithIdentifier(NSTableColumn::alloc(mtm), &ns(id));
            column.setTitle(&ns(title));
            column.setWidth(width);
            column.setEditable(true);
            table.addTableColumn(&column);
        }
        table.setUsesAlternatingRowBackgroundColors(true);
        table.setColumnAutoresizingStyle(objc2_app_kit::NSTableViewColumnAutoresizingStyle::LastColumnOnlyAutoresizingStyle);
        unsafe {
            let _: () = msg_send![&*table, setDataSource: self];
        }
        let scroll = NSScrollView::initWithFrame(NSScrollView::alloc(mtm), NSRect::ZERO);
        scroll.setDocumentView(Some(&table));
        scroll.setHasVerticalScroller(true);
        scroll.setBorderType(NSBorderType::BezelBorder);
        f.place(&scroll, f.control_x(), f.y, w, height);

        // + and − under the list, as macOS lists have them.
        let me: &AnyObject = self;
        for (i, (image, action)) in [("plus", sel!(addRow:)), ("minus", sel!(removeRow:))].into_iter().enumerate() {
            let b = NSButton::new(mtm);
            b.setBezelStyle(NSBezelStyle::SmallSquare);
            b.setImage(NSImage::imageWithSystemSymbolName_accessibilityDescription(&ns(image), None).as_deref());
            unsafe {
                b.setTarget(Some(me));
                b.setAction(Some(action));
            }
            f.place(&b, f.control_x() + i as f64 * 25.0, f.y + height + 2.0, 24.0, 22.0);
        }
        let note = label("", 11.0, false, mtm);
        note.setTextColor(Some(&NSColor::systemRedColor()));
        f.place(&note, f.control_x() + 60.0, f.y + height + 5.0, w - 60.0, 15.0);
        *self.ivars().view.borrow_mut() = Some(table);
        *self.ivars().note.borrow_mut() = Some(note);
    }

    /// Fill from the configuration, unless a half-typed row is being edited.
    fn load(&self, config: &config::Config) {
        let table = self.ivars().table.borrow().clone();
        let source = if table == "aliases" { &config.aliases } else { &config.links };
        let fresh: Vec<(String, String)> = source.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        let pending = self.ivars().rows.borrow().iter().any(|(k, v)| k.is_empty() || v.is_empty());
        if pending {
            return;
        }
        *self.ivars().rows.borrow_mut() = fresh;
        if let Some(view) = self.ivars().view.borrow().as_ref() {
            view.reloadData();
        }
    }

    fn value_at(&self, column: Option<&NSTableColumn>, row: NSInteger) -> Option<Retained<AnyObject>> {
        let rows = self.ivars().rows.borrow();
        let (k, v) = rows.get(row as usize)?;
        let text = if column.is_some_and(|c| c.identifier().to_string() == "key") { k } else { v };
        Some(Retained::into_super(Retained::into_super(ns(text))))
    }

    fn edited(&self, value: Option<&AnyObject>, column: Option<&NSTableColumn>, row: NSInteger) {
        let text = value.map(|v| unsafe { msg_send![v, description] }).map(|d: Retained<NSString>| d.to_string()).unwrap_or_default();
        let text = text.trim().to_string();
        let key = column.is_some_and(|c| c.identifier().to_string() == "key");
        if let Some(r) = self.ivars().rows.borrow_mut().get_mut(row as usize) {
            if key { r.0 = text } else { r.1 = text }
        }
        self.store();
    }

    fn add(&self) {
        let n = {
            let mut rows = self.ivars().rows.borrow_mut();
            rows.push((String::new(), String::new()));
            rows.len() as NSInteger
        };
        if let Some(view) = self.ivars().view.borrow().as_ref() {
            view.reloadData();
            view.selectRowIndexes_byExtendingSelection(&objc2_foundation::NSIndexSet::indexSetWithIndex((n - 1) as usize), false);
            view.editColumn_row_withEvent_select(0, n - 1, None, true);
        }
    }

    fn remove(&self) {
        let selected = self.ivars().view.borrow().as_ref().map(|v| v.selectedRow()).unwrap_or(-1);
        if selected < 0 {
            return;
        }
        {
            let mut rows = self.ivars().rows.borrow_mut();
            if (selected as usize) < rows.len() {
                rows.remove(selected as usize);
            }
        }
        if let Some(view) = self.ivars().view.borrow().as_ref() {
            view.reloadData();
        }
        self.store();
    }

    /// Save the complete rows; a half-filled one waits for its other half.
    fn store(&self) {
        let table = self.ivars().table.borrow().clone();
        let rows: Vec<(String, String)> = self.ivars().rows.borrow().iter().filter(|(k, v)| !k.is_empty() && !v.is_empty()).cloned().collect();
        let mut problem = None;
        let mut keys = std::collections::HashSet::new();
        for (k, v) in &rows {
            if !keys.insert(k.to_lowercase()) {
                problem = Some(format!("“{k}” is listed twice; only one is kept."));
            } else if table == "links" && !(v.starts_with("https://") || v.starts_with("http://")) {
                problem = Some(format!("“{k}” needs an address starting with https://"));
            }
        }
        let unique: Vec<(String, String)> = {
            let mut seen = std::collections::HashSet::new();
            rows.into_iter().filter(|(k, _)| seen.insert(k.to_lowercase())).collect()
        };
        if !save(&table, || config::set_table(&table, &unique)) && problem.is_none() && !SYNCING.get() {
            problem = Some("Could not save; see the log.".into());
        }
        if let Some(note) = self.ivars().note.borrow().as_ref() {
            note.setStringValue(&ns(problem.as_deref().unwrap_or("")));
        }
    }
}

// ---------------------------------------------------------------- snapshot

/// `rusty-spotlight --snapshot-settings DIR`: draw each Settings tab and the
/// menu bar icon to PNG files without showing anything, so the layout can be
/// checked from a script.
pub fn snapshot(controller: &Controller, dir: &str) {
    use objc2_app_kit::NSBitmapImageFileType;
    use objc2_foundation::NSDictionary;
    let mtm = controller.mtm();
    CONTROLLER.set(Some(controller.retain()));
    TARGET.set(Some(Target::new(mtm)));
    let save_png = |view: &NSView, name: &str| {
        let bounds = view.bounds();
        if let Some(rep) = view.bitmapImageRepForCachingDisplayInRect(bounds) {
            view.cacheDisplayInRect_toBitmapImageRep(bounds, &rep);
            let data = unsafe { rep.representationUsingType_properties(NSBitmapImageFileType::PNG, &NSDictionary::new()) };
            if let Some(data) = data {
                let _ = std::fs::write(format!("{dir}/{name}"), data.to_vec());
            }
        }
    };
    let tabs = [general(mtm), appearance(mtm), plugins(mtm), advanced(mtm)];
    sync_from(&controller.config());
    // Each tab on the window's background, in a window that is never shown:
    // buttons and menus only draw inside one.
    let hosts: Vec<(Retained<NSBox>, Retained<NSWindow>)> = tabs
        .iter()
        .map(|vc| {
            let view = vc.view();
            let frame = NSRect::new(NSPoint::ZERO, view.frame().size);
            let host = rounded_box(0.0, mtm);
            host.setFillColor(&NSColor::windowBackgroundColor());
            host.setFrame(frame);
            view.setFrameOrigin(NSPoint::ZERO);
            host.addSubview(&view);
            let window = unsafe {
                NSWindow::initWithContentRect_styleMask_backing_defer(
                    NSWindow::alloc(mtm),
                    frame,
                    NSWindowStyleMask::Titled,
                    NSBackingStoreType::Buffered,
                    true,
                )
            };
            unsafe { window.setReleasedWhenClosed(false) };
            window.setContentView(Some(&host));
            (host, window)
        })
        .collect();
    // RS_SAMPLE_SCRIPT=1 fills the Scripts page with an example, to see it in use.
    if std::env::var_os("RS_SAMPLE_SCRIPT").is_some() {
        script_open(None);
        SCRIPT_PANE.with_borrow(|pane| {
            let Some(pane) = pane else { return };
            pane.alias.setStringValue(&ns("quitall"));
            pane.code.setString(&ns("tell application \"System Events\"\n\tset openApps to name of every application process whose background only is false\nend tell\nrepeat with appName in openApps\n\tif appName is not in {\"Finder\", \"Terminal\"} then\n\t\ttell application appName to quit\n\tend if\nend repeat"));
        });
        script_chat_push(true, "quit every app except Finder", true);
        script_chat_push(false, "Asks every app with a window to quit, except **Finder**.\n*It compiles.*", true);
        script_chat_push(true, "also leave Terminal open", true);
        script_chat_push(false, "`Terminal` now stays open as well.\n*It compiles.*", true);
        script_chat_push(true, "review it", true);
        script_chat_push(false, "### Review\n- Lists every windowed app via **System Events**\n- Quits each except `Finder` and `Terminal`\n- Apps with unsaved documents ask first; nothing is deleted\n\n**SAFE TO RUN**", true);
        if let Some(text) = std::env::var_os("RS_SAMPLE_MESSAGE") {
            SCRIPT_PANE.with_borrow(|pane| {
                if let Some(pane) = pane {
                    pane.input.setString(&ns(&text.to_string_lossy()));
                }
            });
            script_input_layout();
        }
    }
    for ((host, _), name) in hosts.iter().zip(["general", "appearance", "plugins", "advanced"]) {
        save_png(host, &format!("settings-{name}.png"));
    }
    // The Plugins tab once per plugin, each with its own settings showing.
    for (i, meta) in crate::plugins::all().enumerate() {
        select_plugin(i as NSInteger);
        save_png(&hosts[2].0, &format!("settings-plugin-{}.png", meta.id));
    }
    // RS_SAMPLE_CARD=<a card's JSON file> draws that card as the launcher would.
    if let Some(card) = std::env::var_os("RS_SAMPLE_CARD").and_then(|path| std::fs::read(path).ok()).and_then(|bytes| crate::cards::parse(&bytes)) {
        let view = crate::cardview::build(&card, 640.0, mtm);
        let frame = NSRect::new(NSPoint::ZERO, view.frame().size);
        let host = rounded_box(0.0, mtm);
        host.setFillColor(&NSColor::windowBackgroundColor());
        host.setFrame(frame);
        host.addSubview(&view);
        let window = unsafe { NSWindow::initWithContentRect_styleMask_backing_defer(NSWindow::alloc(mtm), frame, NSWindowStyleMask::Titled, NSBackingStoreType::Buffered, true) };
        unsafe { window.setReleasedWhenClosed(false) };
        window.setContentView(Some(&host));
        save_png(&host, "card.png");
    }
    if let Some(image) = symbol("magnifyingglass", 14.0) {
        image.setTemplate(true);
        let host = NSView::initWithFrame(NSView::alloc(mtm), NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(40.0, 24.0)));
        let view = NSImageView::imageViewWithImage(&image, mtm);
        view.setContentTintColor(Some(&NSColor::labelColor()));
        view.setFrame(host.bounds());
        host.addSubview(&view);
        save_png(&host, "icon.png");
    }
}
