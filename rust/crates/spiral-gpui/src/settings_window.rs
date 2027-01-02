//! The Settings window: a window of its own beside the main one, as the Kite
//! frame "Settings - Pop-up window" draws it. It never blocks the main window.

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use gpui::prelude::*;
use gpui::{
    div, rgb, size, App, Bounds, ClipboardItem, Context, FocusHandle, KeyDownEvent,
    PathPromptOptions, Pixels, ScrollHandle, SharedString, Size, Subscription, Task, Window,
    WindowHandle, WindowOptions,
};
use spiral_core::connectors::sheet::{self, Does, Field, Sheet};
use spiral_core::connectors::{Connection, Flow, Reach};
use spiral_core::redact::redact;
use spiral_core::settings_tabs::friend_address;
use spiral_core::settings_tabs::{self, SettingsTab};
use spiral_core::shortcuts::{Chord, Id, Keymap, Refusal};
use spiral_exec::connect::{self, Connector, Wish};
use spiral_store::connections;

use crate::agent_prefs;
use crate::caret::{Blink, Typing};
use crate::fields::{Edit, Step};
use crate::look::px;
use crate::look::{self, Look};
use crate::menus::{Command, MenuCommand};
use crate::prefs::{self, Switch};
use crate::screens::settings::connectors::{self, Act};
use crate::screens::settings::listed;
use crate::screens::settings::looks;
use crate::screens::settings::prefs_controls;
use crate::screens::settings::provider_keys;
use crate::screens::settings::shortcuts;
use crate::screens::settings::{self, settings, View};
use crate::shell::{toast, window_options, Chrome, OnAction, SearchText, ShellAction};
use crate::shortcuts::{self as keys_in_force, Trouble};
use crate::theme::{GROUND, TEXT};

/// The app's version as the About tab prints it.
const VERSION: &str = concat!("v", env!("CARGO_PKG_VERSION"));

/// The stop after `on`, or before it; the first or last where it is on none.
fn step_to(stops: &[ShellAction], on: Option<&ShellAction>, back: bool) -> Option<ShellAction> {
    let len = stops.len().max(1);
    let next = match on.and_then(|on| stops.iter().position(|one| one == on)) {
        Some(at) if back => (at + len - 1) % len,
        Some(at) => (at + 1) % len,
        None if back => len - 1,
        None => 0,
    };
    stops.get(next).cloned()
}

/// As large as the frame draws it.
pub const SIZE: Size<Pixels> = Size {
    width: gpui::px(1000.0),
    height: gpui::px(788.0),
};

/// Whether closing the last window ends the app, as chosen.
pub fn quit_mode() -> gpui::QuitMode {
    match prefs::on(Switch::QuitOnClose) {
        true => gpui::QuitMode::LastWindowClosed,
        false => gpui::QuitMode::Explicit,
    }
}

/// Runs a command that is not this window's own, such as "Open Terminal".
pub type Forward = Rc<dyn Fn(Command, &mut App)>;

/// The folder the main window works in.
pub type Folder = Rc<dyn Fn(&mut App) -> Option<PathBuf>>;

/// What the window needs from outside it.
#[derive(Clone)]
pub struct Outside {
    pub edit: EditFile,
    pub pick: PickFolder,
    pub forward: Forward,
    pub folder: Folder,
    pub connector: Connector,
}

/// Shows a file in the text editor.
pub type EditFile = Rc<dyn Fn(&Path) -> Result<(), String>>;

/// Asks for a folder; `None` is the person saying no.
pub type PickFolder = Rc<dyn Fn(&mut App) -> Task<Result<Option<PathBuf>, String>>>;

/// The real [`EditFile`].
pub fn edit_file(path: &Path) -> Result<(), String> {
    let mut child = listed::editor(path)
        .spawn()
        .map_err(|why| why.to_string())?;
    std::thread::spawn(move || child.wait());
    Ok(())
}

/// The real [`PickFolder`]: the system's folder picker.
pub fn pick_folder(cx: &mut App) -> Task<Result<Option<PathBuf>, String>> {
    let asked = cx.prompt_for_paths(PathPromptOptions {
        files: false,
        directories: true,
        multiple: false,
        prompt: Some("Allow".into()),
    });
    cx.background_executor().spawn(async move {
        match asked.await {
            Ok(Ok(chosen)) => Ok(chosen.and_then(|all| all.into_iter().next())),
            Ok(Err(why)) => Err(why.to_string()),
            // The window went away with the question.
            Err(_) => Ok(None),
        }
    })
}

/// The connecting under way. Dropping it stops the wait.
struct Trip {
    stop: Arc<AtomicBool>,
    _task: Task<()>,
}

impl Drop for Trip {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// The window's search fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Search {
    Tabs,
    Connectors,
    Shortcuts,
    /// The friend's address, on the Referrals tab.
    Friend,
    /// The MCP servers' search.
    Servers,
    /// A provider's key.
    Key(provider_keys::Provider),
    /// A field of the connect sheet.
    Sheet(Field),
}

/// A `mailto:` draft to `address` that says where to get Spiral. Whatever
/// the address holds, it adds no header of its own.
fn invitation(address: &str) -> String {
    let mut to = String::new();
    for byte in address.bytes() {
        if byte.is_ascii_alphanumeric() || b"@._+-".contains(&byte) {
            to.push(char::from(byte));
        } else {
            to.push_str(&format!("%{byte:02X}"));
        }
    }
    format!("mailto:{to}?subject=Try%20Spiral&body={INVITATION}")
}

const INVITATION: &str = "I%20use%20Spiral%20to%20work%20with%20coding%20agents.%20Get%20it%20here%3A%20https%3A%2F%2Fgithub.com%2Fmasoudghanbarii%2Fspiral%2Freleases";

/// A search's words, with their caret.
#[derive(Default)]
struct Line {
    text: String,
    edit: Edit,
}

impl Line {
    fn shown(&self, active: bool, caret_dark: bool) -> SearchText {
        SearchText {
            text: self.text.clone(),
            active,
            caret: self.edit.caret,
            anchor: self.edit.anchor,
            caret_dark,
            marks: Vec::new(),
        }
    }
}

pub struct SettingsWindow {
    tab: SettingsTab,
    /// The side list's search.
    query: Line,
    /// The address being written on the Referrals tab.
    friend: Line,
    /// What the Knowledge, MCP servers and Profiles tabs list.
    listed: listed::View,
    /// The MCP servers' search.
    servers: Line,
    /// The keys being written; a key is wiped once it is kept.
    keys: [Line; 2],
    /// Whether each provider has a kept key, and why the keychain is silent.
    saved: ([bool; 2], Option<String>),
    /// The keychain is being asked; `true` while a key is being changed.
    asking: Option<bool>,
    /// The search the keyboard types into.
    typing: Option<Search>,
    blink: Blink<Search>,
    connectors: connectors::View,
    /// What is written on the connect sheet, by [`Field::at`]. It is dropped
    /// with the sheet, and the key is never drawn as it is.
    written: [Line; 3],
    /// The Connectors tab's search.
    wanted: Line,
    /// The Shortcuts tab's search.
    find: Line,
    /// The shortcut waiting for its new keys, and the watch on every press
    /// that brings them, the menu bar's included.
    recording: Option<(Id, Subscription)>,
    cursor: Option<shortcuts::Target>,
    /// Why the last change to the bindings was refused.
    warning: Option<(String, String)>,
    scroll: ScrollHandle,
    /// The keyboard's place among the Appearance controls.
    looks: looks::View,
    /// Where Tab stands on the page, and on the sheet over it.
    tab_at: settings::Cursor,
    sheet_cursor: Option<ShellAction>,
    toast: Option<(SharedString, SharedString)>,
    focus: FocusHandle,
    outside: Outside,
    trip: Option<Trip>,
}

/// Open the window, at the tab `tab` names once it is up.
pub fn open(
    tab: impl FnOnce(&mut App) -> SettingsTab + 'static,
    outside: Outside,
    cx: &mut App,
) -> Task<gpui::Result<WindowHandle<SettingsWindow>>> {
    let options = WindowOptions {
        window_min_size: Some(size(gpui::px(760.0), gpui::px(480.0))),
        ..window_options("Settings", Bounds::centered(None, SIZE, cx))
    };
    cx.open_window(options, move |window, cx| {
        let tab = tab(cx);
        let view = cx.new(|cx| SettingsWindow::new(tab, outside, cx));
        window.focus(&view.read(cx).focus.clone(), cx);
        view
    })
}

impl SettingsWindow {
    fn new(tab: SettingsTab, outside: Outside, cx: &mut Context<Self>) -> Self {
        let mut window = Self {
            tab,
            query: Line::default(),
            friend: Line::default(),
            listed: Default::default(),
            servers: Line::default(),
            keys: Default::default(),
            saved: Default::default(),
            asking: None,
            typing: None,
            blink: Blink::default(),
            connectors: Default::default(),
            written: Default::default(),
            wanted: Line::default(),
            find: Line::default(),
            recording: None,
            cursor: None,
            warning: None,
            scroll: ScrollHandle::new(),
            looks: Default::default(),
            tab_at: Default::default(),
            sheet_cursor: Default::default(),
            toast: None,
            focus: cx.focus_handle(),
            outside,
            trip: None,
        };
        window.read_connections();
        window.read_shortcuts(cx);
        if let Some(why) = agent_prefs::load(window.outside.connector.home()) {
            window.toast = Some(("The settings file does not read".into(), why.into()));
        }
        window.read_page(cx);
        window
    }

    /// Read what the open tab shows from this computer.
    fn read_page(&mut self, cx: &mut Context<Self>) {
        match self.tab {
            SettingsTab::SpiralAgent => {
                // A change under way reads them when it is done.
                if self.asking != Some(true) {
                    self.ask_keychain(None, cx);
                }
            }
            tab => {
                let folder = (self.outside.folder)(cx);
                let home = self.outside.connector.home();
                self.listed = listed::read(tab, home, folder.as_deref());
            }
        }
    }

    fn act_on_listed(&mut self, act: listed::Act, window: &mut Window, cx: &mut Context<Self>) {
        match act {
            listed::Act::Search => {
                self.typing = Some(Search::Servers);
                window.focus(&self.focus, cx);
            }
            listed::Act::Open(file) => {
                let folder = (self.outside.folder)(cx);
                let home = self.outside.connector.home();
                match listed::prepare(file, home, folder.as_deref()) {
                    Ok(path) => {
                        if let Err(why) = (self.outside.edit)(&path) {
                            self.say("The file did not open", why, cx);
                        }
                    }
                    Err(why) => self.say("The file did not open", why, cx),
                }
                self.read_page(cx);
            }
        }
    }

    fn act_on_keys(
        &mut self,
        act: provider_keys::Act,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match act {
            provider_keys::Act::Type(provider) => {
                self.typing = Some(Search::Key(provider));
                window.focus(&self.focus, cx);
            }
            provider_keys::Act::Save(provider) => self.save_key(provider, cx),
            provider_keys::Act::Remove(provider) => self.ask_keychain(Some((provider, None)), cx),
        }
    }

    /// Put the written key in the keychain and wipe the field. One that is
    /// not taken stays in it.
    fn save_key(&mut self, provider: provider_keys::Provider, cx: &mut Context<Self>) {
        let key = self.keys[provider.at()].text.clone();
        self.ask_keychain(Some((provider, Some(key))), cx);
    }

    /// Change a key, or none, then read which are kept. The keychain may wait
    /// on the person, so it is never asked on the UI thread.
    fn ask_keychain(
        &mut self,
        change: Option<(provider_keys::Provider, Option<String>)>,
        cx: &mut Context<Self>,
    ) {
        // One change at a time.
        if change.is_some() && self.asking == Some(true) {
            return;
        }
        self.asking = Some(change.is_some());
        let connector = self.outside.connector.clone();
        cx.spawn(async move |this, cx| {
            let (change, done, saved) = cx
                .background_executor()
                .spawn(async move {
                    let vault = connector.vault();
                    let done = change
                        .as_ref()
                        .map(|(provider, key)| provider.keep(vault, key.as_deref()));
                    let mut saved = ([false; 2], None);
                    for provider in provider_keys::Provider::ALL {
                        match provider.saved(vault) {
                            Ok(is) => saved.0[provider.at()] = is,
                            Err(why) => saved.1 = Some(why),
                        }
                    }
                    (change, done, saved)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                // A read that a change overtook says nothing.
                if change.is_none() && this.asking == Some(true) {
                    return;
                }
                this.asking = None;
                this.saved = saved;
                match (change, done) {
                    (Some((provider, Some(key))), Some(Ok(()))) => {
                        let at = provider.at();
                        if this.keys[at].text == key {
                            this.keys[at] = Line::default();
                            this.typing = None;
                        }
                        this.say("Saved", "The key is in the keychain.", cx);
                    }
                    (Some((_, Some(_))), Some(Err(why))) => {
                        this.say("The key was not saved", why, cx);
                    }
                    (Some((_, None)), Some(Err(why))) => {
                        this.say("The key is still kept", why, cx);
                    }
                    _ => {}
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Take the bindings as they are on disk.
    fn read_shortcuts(&mut self, cx: &mut Context<Self>) {
        if let Some(why) = keys_in_force::load(self.outside.connector.home(), cx) {
            self.toast = Some(("The shortcuts file does not read".into(), why.into()));
        }
    }

    /// Take the connections as they are on disk: a terminal can change them.
    fn read_connections(&mut self) {
        match connections::read(self.outside.connector.home()) {
            Ok(all) => self.connectors.connections = all,
            Err(error) => {
                let why = error.to_string().into();
                self.toast = Some(("The connections do not read".into(), why));
            }
        }
    }

    fn close_sheet(&mut self) {
        self.written = Default::default();
        if matches!(self.typing, Some(Search::Sheet(_))) {
            self.typing = None;
        }
        self.trip = None;
        self.connectors.sheet = None;
        self.sheet_cursor = None;
    }

    fn open_sheet(&mut self, name: &'static str, cx: &mut Context<Self>) {
        // Nothing written for one service goes to another.
        self.close_sheet();
        self.read_connections();
        // The page offers no name without a connector.
        let entry = spiral_core::connectors::entry(name);
        let Some(manifest) = entry.and_then(|entry| entry.manifest()) else {
            return;
        };
        let connection = self.connectors.connections.get(&manifest.id).cloned();
        let folder = (self.outside.folder)(cx);
        let host = connection.as_ref().and_then(|one| one.host.as_deref());
        let signs_in = self.outside.connector.signs_in(&manifest.id, host);
        let flow = manifest.auth().map(|auth| auth.flow);
        // Both ways are offered; a sign-in Spiral is not registered for says
        // so when it is picked.
        let offered = signs_in || matches!(flow, Some(Flow::Device | Flow::Pkce));
        self.connectors.sheet = Some(Sheet {
            manifest,
            reach: connection
                .as_ref()
                .map_or(Reach::Shared, |one| one.reach.clone()),
            was: connection.clone(),
            step: match connection {
                Some(connection) => sheet::Step::Connected(connection),
                None if offered => sheet::Step::Ready,
                None => sheet::Step::Key,
            },
            project: folder.and_then(|dir| connect::project_of(&dir).ok()),
        });
        // One that is connected opens on that, with its Disconnect.
        let fresh = |sheet: &Sheet| sheet.step == sheet::Step::Key;
        if self.connectors.sheet.as_ref().is_some_and(fresh) {
            self.write_key();
        }
    }

    /// Put up the key form, with what is known of an earlier connection, and
    /// the keyboard in its first empty field.
    fn write_key(&mut self) {
        let Some(sheet) = &mut self.connectors.sheet else {
            return;
        };
        sheet.step = sheet::Step::Key;
        let fields = sheet.fields();
        if let Some(was) = &sheet.was {
            for field in &fields {
                let known = match field {
                    Field::Host => was.host.clone().unwrap_or_default(),
                    Field::Account => was.account.clone(),
                    Field::Key => String::new(),
                };
                let line = &mut self.written[field.at()];
                line.edit = Edit::at_end(&known);
                line.text = known;
            }
        }
        let empty = fields
            .iter()
            .find(|field| self.written[field.at()].text.is_empty());
        self.typing = empty.or(fields.first()).map(|field| Search::Sheet(*field));
    }

    fn act_on_sheet(&mut self, does: Does, cx: &mut Context<Self>) {
        let Some(sheet) = &mut self.connectors.sheet else {
            return;
        };
        let id = sheet.manifest.id.clone();
        match does {
            Does::Close => self.close_sheet(),
            Does::Reach => {
                // A key on its way was begun with the reach it had.
                if matches!(
                    sheet.step,
                    sheet::Step::Waiting(_) | sheet::Step::Checking | sheet::Step::Removing
                ) {
                    return;
                }
                let reach = sheet.turned();
                if let sheet::Step::Connected(one) = &mut sheet.step {
                    if let Err(why) = self.outside.connector.grant(&id, reach.clone()) {
                        return self.say("Nothing was changed", why, cx);
                    }
                    one.reach = reach.clone();
                }
                sheet.reach = reach;
                self.read_connections();
            }
            Does::Disconnect => self.disconnect(cx),
            Does::MakeKey => {
                if let Err(why) = connect::open(&sheet.page().unwrap_or_default()) {
                    self.say("The page did not open", why, cx);
                }
            }
            Does::Authorize if id == connect::FOLDERS => self.choose_folder(cx),
            Does::Authorize if self.outside.connector.signs_in(&id, sheet.host()) => {
                self.sign_in(String::new(), cx)
            }
            Does::Authorize
                if sheet.has_sign_in() && !sheet.was.as_ref().is_some_and(|one| one.by_hand) =>
            {
                sheet.step = sheet::Step::Failed(format!(
                    "Signing in needs Spiral registered with {}, which is not done yet. Use a token.",
                    sheet.manifest.name
                ));
            }
            Does::Authorize | Does::UseToken => self.write_key(),
            Does::SaveToken => self.save_token(cx),
        }
    }

    /// Try what was written, and keep it. The service and the keychain are
    /// asked off this window's thread.
    fn save_token(&mut self, cx: &mut Context<Self>) {
        let Some(sheet) = &mut self.connectors.sheet else {
            return;
        };
        let fields = sheet.fields();
        if fields.is_empty() {
            return;
        }
        let written = |field: Field| {
            let shown = fields.contains(&field);
            shown.then(|| self.written[field.at()].text.trim().to_string())
        };
        let host = written(Field::Host).or_else(|| sheet.host().map(str::to_string));
        let account = written(Field::Account).unwrap_or_default();
        let key = written(Field::Key).unwrap_or_default();
        // The host and the account are written to a file; a key there is not.
        let stray = [host.as_deref().unwrap_or(""), account.as_str()]
            .iter()
            .any(|words| redact(words) != *words);
        if stray {
            sheet.step = sheet::Step::Refused("That looks like a key in the wrong field.".into());
            return;
        }
        let wish = Wish {
            id: sheet.manifest.id.clone(),
            scopes: sheet.scopes(),
            reach: sheet.reach.clone(),
            host,
            account,
        };
        sheet.step = sheet::Step::Checking;
        self.typing = None;
        let connector = self.outside.connector.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let task = cx.spawn(async move |this, cx| {
            let made = cx
                .background_executor()
                .spawn(async move {
                    connector.with_key_unless(&wish, &key, &|| stopped.load(Ordering::Relaxed))
                })
                .await;
            let _ = this.update(cx, |this, cx| this.key_tried(made, cx));
        });
        self.trip = Some(Trip { stop, _task: task });
    }

    fn key_tried(&mut self, made: Result<Connection, String>, cx: &mut Context<Self>) {
        let why = made.as_ref().err().cloned();
        self.signed_in(made, cx);
        match why {
            // What was written stays, to be put right.
            Some(why) => {
                self.write_again(why);
            }
            None => self.written = Default::default(),
        }
    }

    fn write_again(&mut self, why: String) {
        if let Some(sheet) = &mut self.connectors.sheet {
            sheet.step = sheet::Step::Refused(why);
            self.typing = Some(Search::Sheet(Field::Key));
        }
    }

    /// Take the key away, off this window's thread: the keychain may wait on
    /// the person. Closing the sheet does not stop it.
    fn disconnect(&mut self, cx: &mut Context<Self>) {
        let Some(sheet) = &mut self.connectors.sheet else {
            return;
        };
        let sheet::Step::Connected(was) = sheet.step.clone() else {
            return;
        };
        sheet.step = sheet::Step::Removing;
        let id = sheet.manifest.id.clone();
        let connector = self.outside.connector.clone();
        cx.spawn(async move |this, cx| {
            let gone = {
                let id = id.clone();
                cx.background_executor()
                    .spawn(async move { connector.disconnect(&id) })
                    .await
            };
            let _ = this.update(cx, |this, cx| {
                this.read_connections();
                let open = this.connectors.sheet.as_mut();
                let open = open.filter(|sheet| sheet.manifest.id == id);
                match (gone, open) {
                    (Ok(()), Some(sheet)) if sheet.step == sheet::Step::Removing => {
                        this.close_sheet();
                    }
                    (Err(why), open) => {
                        if let Some(sheet) = open {
                            sheet.step = sheet::Step::Connected(was);
                        }
                        this.say("Still connected", why, cx);
                    }
                    _ => {}
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Ask which folder a run may put files into, then allow it.
    fn choose_folder(&mut self, cx: &mut Context<Self>) {
        let chosen = (self.outside.pick)(cx);
        cx.spawn(async move |this, cx| {
            let folder = match chosen.await {
                Ok(Some(folder)) => folder,
                Ok(None) => return,
                Err(why) => {
                    let _ = this.update(cx, |this, cx| {
                        this.say("The folder picker did not open", why, cx)
                    });
                    return;
                }
            };
            let _ = this.update(cx, |this, cx| {
                // Another sheet may be open by now, and it was not asked.
                let sheet = this.connectors.sheet.as_ref();
                if sheet.is_some_and(|sheet| sheet.manifest.id == connect::FOLDERS) {
                    this.sign_in(folder.display().to_string(), cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Sign in through the browser, off this window's thread.
    fn sign_in(&mut self, account: String, cx: &mut Context<Self>) {
        let Some(sheet) = &mut self.connectors.sheet else {
            return;
        };
        let wish = Wish {
            id: sheet.manifest.id.clone(),
            scopes: sheet.scopes(),
            reach: sheet.reach.clone(),
            host: sheet.host().map(str::to_string),
            account,
        };
        sheet.step = sheet::Step::Waiting(None);
        let connector = self.outside.connector.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let task = cx.spawn(async move |this, cx| {
            let begun = {
                let (connector, wish) = (connector.clone(), wish.clone());
                let work = cx.background_executor();
                work.spawn(async move { connector.begin(&wish) }).await
            };
            let trip = match begun {
                Ok(trip) => trip,
                Err(why) => {
                    let _ = this.update(cx, |this, cx| this.signed_in(Err(why), cx));
                    return;
                }
            };
            let code = trip.code().map(str::to_string);
            let opened = match trip.page() {
                "" => Ok(()),
                page => connect::open(page),
            };
            let _ = this.update(cx, |this, cx| {
                if let Some(code) = &code {
                    cx.write_to_clipboard(ClipboardItem::new_string(code.clone()));
                }
                if let Some(sheet) = &mut this.connectors.sheet {
                    sheet.step = sheet::Step::Waiting(code);
                }
                if opened.is_err() {
                    this.say("The browser did not open", trip.page().to_string(), cx);
                }
                cx.notify();
            });
            let work = cx.background_executor();
            let made =
                work.spawn(async move {
                    connector.finish(&wish, trip, &|| stopped.load(Ordering::Relaxed))
                })
                .await;
            let _ = this.update(cx, |this, cx| this.signed_in(made, cx));
        });
        self.trip = Some(Trip { stop, _task: task });
    }

    fn signed_in(&mut self, made: Result<Connection, String>, cx: &mut Context<Self>) {
        self.read_connections();
        if let Some(sheet) = &mut self.connectors.sheet {
            sheet.step = match made {
                Ok(connection) => {
                    sheet.was = Some(connection.clone());
                    sheet::Step::Connected(connection)
                }
                Err(why) => sheet::Step::Failed(why),
            };
        }
        cx.notify();
    }

    pub fn tab(&self) -> SettingsTab {
        self.tab
    }

    /// Show `tab`, whatever the search left.
    pub fn show(&mut self, tab: SettingsTab, cx: &mut Context<Self>) {
        self.tab = tab;
        // The page's own search is gone with it.
        self.wanted = Line::default();
        self.friend = Line::default();
        self.servers = Line::default();
        self.keys = Default::default();
        self.stop_search();
        self.close_sheet();
        self.leave_shortcuts();
        self.looks = Default::default();
        self.tab_at.at = None;
        self.toast = None;
        self.read_connections();
        self.read_shortcuts(cx);
        self.read_page(cx);
        cx.notify();
    }

    /// Say something over the page.
    pub fn say(
        &mut self,
        title: impl Into<SharedString>,
        body: impl Into<SharedString>,
        cx: &mut Context<Self>,
    ) {
        self.toast = Some((title.into(), body.into()));
        cx.notify();
    }

    /// Open a draft of the invitation in the person's mail app: they send
    /// it. The address stays in the field.
    fn invite(&mut self, cx: &mut Context<Self>) {
        match friend_address(&self.friend.text) {
            Some(address) => {
                cx.open_url(&invitation(address));
                self.say(
                    "A draft is open in your mail app",
                    "Send it from there.",
                    cx,
                );
            }
            None => self.say("Enter one email address", "Like name@example.com.", cx),
        }
    }

    /// The Shortcuts tab is left as it was found.
    fn leave_shortcuts(&mut self) {
        self.recording = None;
        self.cursor = None;
        self.warning = None;
        self.find = Line::default();
    }

    fn shortcuts_view(&self, cx: &App) -> shortcuts::View {
        let active = self.typing == Some(Search::Shortcuts);
        shortcuts::View {
            keymap: keys_in_force::keymap(cx),
            search: self.find.shown(active, self.blink.dark()),
            recording: self.recording.as_ref().map(|one| one.0),
            cursor: self.cursor,
            warning: self.warning.clone(),
        }
    }

    /// Wait for the keys that are to run `id`.
    fn record(&mut self, id: Id, window: &mut Window, cx: &mut Context<Self>) {
        self.typing = None;
        self.warning = None;
        self.cursor = Some(shortcuts::Target::Row(id));
        let this = cx.weak_entity();
        let here = window.window_handle();
        // Before any menu or field sees the press.
        let watch = cx.intercept_keystrokes(move |event, window, cx| {
            if window.window_handle() != here {
                return;
            }
            cx.stop_propagation();
            let chord = keys_in_force::chord(&event.keystroke);
            let _ = this.update(cx, |this, cx| this.recorded(chord, cx));
        });
        self.recording = Some((id, watch));
        window.focus(&self.focus, cx);
        cx.notify();
    }

    /// The press that was waited for. A plain esc keeps the old keys.
    fn recorded(&mut self, chord: Chord, cx: &mut Context<Self>) {
        let Some((id, _)) = self.recording else {
            return;
        };
        cx.notify();
        if chord
            == (Chord {
                key: "escape".into(),
                ..Chord::default()
            })
        {
            self.recording = None;
            self.warning = None;
            return;
        }
        // A refusal keeps waiting: the next press may do.
        if self.apply(false, cx, |keys| keys.rebind(id, chord)) {
            self.recording = None;
        }
    }

    /// Change the bindings, or say why not.
    fn apply(
        &mut self,
        over_broken: bool,
        cx: &mut Context<Self>,
        change: impl FnOnce(&mut Keymap) -> Result<(), Refusal>,
    ) -> bool {
        let home = self.outside.connector.home().to_path_buf();
        cx.notify();
        match keys_in_force::change(&home, over_broken, cx, change) {
            Ok(()) => {
                self.warning = None;
                true
            }
            Err(Trouble::Refused(why)) => {
                self.warning = Some(why.said());
                false
            }
            Err(Trouble::File(why)) => {
                self.recording = None;
                self.warning = Some(("Not saved:".into(), why));
                false
            }
        }
    }

    fn act_on_shortcuts(
        &mut self,
        act: shortcuts::Act,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.recording = None;
        match act {
            shortcuts::Act::Search => {
                self.typing = Some(Search::Shortcuts);
                self.cursor = None;
                window.focus(&self.focus, cx);
            }
            shortcuts::Act::Record(id) => self.record(id, window, cx),
            shortcuts::Act::Reset(id) => {
                self.apply(false, cx, |keys| keys.reset(id));
            }
            shortcuts::Act::ResetAll => {
                // This may replace a file that does not read.
                self.apply(true, cx, |keys| {
                    keys.reset_all();
                    Ok(())
                });
            }
        }
    }

    /// Move the keyboard to the next row, or the one before.
    fn step_cursor(&mut self, by: isize, cx: &mut Context<Self>) {
        let view = self.shortcuts_view(cx);
        let targets = view.targets();
        let at = self
            .cursor
            .and_then(|cursor| targets.iter().position(|one| *one == cursor));
        let len = targets.len() as isize;
        let next = match at {
            Some(at) => (at as isize + by).rem_euclid(len),
            None if by < 0 => len - 1,
            None => 0,
        };
        self.typing = None;
        self.cursor = targets.get(next as usize).copied();
        // Keep the row in the window.
        let depth = match self.cursor {
            Some(shortcuts::Target::Row(id)) => view.depth(id),
            _ => 0.0,
        };
        let z = crate::look::scale();
        let seen = f32::from(self.scroll.bounds().size.height) / z;
        let top = -f32::from(self.scroll.offset().y) / z;
        let to = if depth < top + 40.0 {
            (depth - 60.0).max(0.0)
        } else if depth + 70.0 > top + seen {
            depth + 70.0 - seen
        } else {
            top
        };
        self.scroll.set_offset(gpui::point(px(0.0), px(-to)));
        cx.notify();
    }

    /// The Shortcuts tab's own keys.
    fn shortcuts_key(
        &mut self,
        key: &str,
        shift: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        use shortcuts::{Act, Target};
        match (key, self.cursor) {
            ("tab", _) => self.step_cursor(if shift { -1 } else { 1 }, cx),
            ("down", Some(_)) => self.step_cursor(1, cx),
            ("up", Some(_)) => self.step_cursor(-1, cx),
            ("escape", Some(_)) => self.cursor = None,
            ("enter", Some(Target::Row(id))) => self.act_on_shortcuts(Act::Record(id), window, cx),
            ("enter", Some(Target::ResetAll)) => self.act_on_shortcuts(Act::ResetAll, window, cx),
            ("backspace", Some(Target::Row(id))) => {
                self.act_on_shortcuts(Act::Reset(id), window, cx)
            }
            _ => return false,
        }
        true
    }

    fn stop_search(&mut self) {
        self.typing = None;
        self.query = Line::default();
    }

    /// The search the keyboard types into.
    fn line(&mut self) -> Option<&mut Line> {
        // The sheet lies over the page: nothing meant for it lands below.
        if self.connectors.sheet.is_some() && !matches!(self.typing, Some(Search::Sheet(_))) {
            return None;
        }
        match self.typing? {
            Search::Tabs => Some(&mut self.query),
            Search::Connectors => Some(&mut self.wanted),
            Search::Shortcuts => Some(&mut self.find),
            Search::Friend => Some(&mut self.friend),
            Search::Servers => Some(&mut self.servers),
            Search::Key(provider) => Some(&mut self.keys[provider.at()]),
            Search::Sheet(field) => Some(&mut self.written[field.at()]),
        }
    }

    fn act_on_connectors(&mut self, act: Act, window: &mut Window, cx: &mut Context<Self>) {
        match act {
            Act::Search => {
                self.typing = Some(Search::Connectors);
                window.focus(&self.focus, cx);
            }
            Act::Show(filter) => self.connectors.filter = filter,
            Act::Fold(title, fold) => {
                self.connectors.folds.insert(title, fold);
            }
            Act::Connect(name) => self.open_sheet(name, cx),
            Act::Sheet(does) => self.act_on_sheet(does, cx),
            Act::Type(field) => {
                self.typing = Some(Search::Sheet(field));
                window.focus(&self.focus, cx);
            }
        }
    }

    fn act(&mut self, action: ShellAction, window: &mut Window, cx: &mut Context<Self>) {
        self.toast = None;
        cx.notify();
        match action {
            ShellAction::Menu(command) => self.run(command, window, cx),
            ShellAction::SearchSettings if self.connectors.sheet.is_some() => {}
            ShellAction::SearchSettings => {
                self.typing = Some(Search::Tabs);
                window.focus(&self.focus, cx);
            }
            ShellAction::TypeFriend => {
                if self.tab != SettingsTab::Referrals {
                    self.show(SettingsTab::Referrals, cx);
                }
                self.typing = Some(Search::Friend);
                window.focus(&self.focus, cx);
            }
            ShellAction::InviteFriend => self.invite(cx),
            ShellAction::Listed(act) => self.act_on_listed(act, window, cx),
            ShellAction::Key(act) => self.act_on_keys(act, window, cx),
            ShellAction::Prefs(control) => self.press_pref(control, cx),
            ShellAction::Connectors(act) => self.act_on_connectors(act, window, cx),
            ShellAction::Shortcuts(act) => self.act_on_shortcuts(act, window, cx),
            ShellAction::Copy(words) => {
                cx.write_to_clipboard(ClipboardItem::new_string(words.to_string()));
                self.say("Copied", words, cx);
            }
            ShellAction::Look(act) => self.act_on_looks(act, cx),
            ShellAction::NotBuilt(what) => {
                let (title, body) = crate::shell::not_built(&what);
                self.say(title, body, cx);
            }
            // The page sends nothing else.
            _ => {}
        }
    }

    /// Change how the app looks and keep it; a file that does not take it
    /// leaves everything as it is, and says so.
    fn choose(&mut self, change: impl FnOnce(&mut Look), cx: &mut Context<Self>) {
        let saved = look::change(self.outside.connector.home(), change);
        // The main window is drawn by it too.
        self.saved(saved, cx);
    }

    /// Change how the app behaves and keep it; a file that does not take it
    /// leaves everything as it is, and says so.
    fn press_pref(&mut self, control: prefs_controls::Control, cx: &mut Context<Self>) {
        let home = self.outside.connector.home();
        if let Err(why) = agent_prefs::change(home, |prefs| control.press(prefs)) {
            self.toast = Some(("Not saved".into(), why.into()));
        }
        // The main window is drawn by it too.
        cx.refresh_windows();
        cx.notify();
    }

    fn act_on_looks(&mut self, act: looks::Act, cx: &mut Context<Self>) {
        use looks::{Act, Control};
        match act {
            Act::Press(control @ (Control::Zoom | Control::Choice(_))) => {
                let open = self.looks.open != Some(control);
                self.looks.open = open.then_some(control);
            }
            Act::Press(Control::Switch(switch)) => {
                let home = self.outside.connector.home();
                let saved = prefs::set(home, switch, !prefs::on(switch));
                self.saved(saved, cx);
                cx.set_quit_mode(quit_mode());
            }
            Act::Press(control) => self.choose(|look| control.toggle(look), cx),
            Act::Zoom(size) => {
                self.looks.open = None;
                self.choose(|look| look.zoom = size, cx);
            }
            Act::Pick(choice, at) => {
                self.looks.open = None;
                let saved = prefs::pick(self.outside.connector.home(), choice, at);
                self.saved(saved, cx);
            }
        }
    }

    /// Step the open list by one answer.
    fn step_list(&mut self, down: bool, cx: &mut Context<Self>) {
        match self.looks.open {
            Some(looks::Control::Zoom) => self.choose(
                |look| look.zoom = if down { look.closer() } else { look.farther() },
                cx,
            ),
            Some(looks::Control::Choice(choice)) => {
                let answers = choice.answers();
                let now = answers
                    .iter()
                    .position(|one| one.0 == prefs::picked(choice));
                let now = now.unwrap_or(0);
                let next = match down {
                    true => (now + 1).min(answers.len().saturating_sub(1)),
                    false => now.saturating_sub(1),
                };
                let saved = prefs::pick(self.outside.connector.home(), choice, next);
                self.saved(saved, cx);
            }
            _ => {}
        }
    }

    /// The keys of the Appearance and Features tabs: Tab walks the wired
    /// controls, Enter or Space presses one, and ↑ and ↓ step through an open
    /// list.
    fn looks_key(&mut self, key: &str, shift: bool, cx: &mut Context<Self>) -> bool {
        let pages = crate::screens::settings::pages_of(self.tab);
        let order = looks::order(pages);
        let at = self
            .looks
            .cursor
            .and_then(|cursor| order.iter().position(|one| *one == cursor));
        match key {
            "tab" => {
                let len = order.len().max(1);
                let next = match at {
                    Some(at) if shift => (at + len - 1) % len,
                    Some(at) => (at + 1) % len,
                    None if shift => len - 1,
                    None => 0,
                };
                self.typing = None;
                self.looks = looks::View {
                    cursor: order.get(next).copied(),
                    open: None,
                };
                let part = self
                    .looks
                    .cursor
                    .and_then(|control| looks::part_of(pages, control));
                if let Some(part) = part {
                    self.scroll.scroll_to_item(part);
                }
            }
            "enter" | "space" => match self.looks.cursor {
                Some(control) => self.act_on_looks(looks::Act::Press(control), cx),
                None => return false,
            },
            "up" | "down" if self.looks.open.is_some() => self.step_list(key == "down", cx),
            "escape" if self.looks.open.is_some() => self.looks.open = None,
            "escape" if self.looks.cursor.is_some() => self.looks.cursor = None,
            _ => return false,
        }
        true
    }

    /// Say when a choice was not saved, and draw both windows by what holds.
    fn saved(&mut self, saved: Result<(), String>, cx: &mut Context<Self>) {
        self.toast = saved.err().map(|why| ("Not saved".into(), why.into()));
        cx.refresh_windows();
        cx.notify();
    }

    fn run(&mut self, command: Command, window: &mut Window, cx: &mut Context<Self>) {
        match command {
            Command::ZoomIn => self.choose(|look| look.zoom = look.closer(), cx),
            Command::ZoomOut => self.choose(|look| look.zoom = look.farther(), cx),
            Command::ZoomReset => self.choose(|look| look.zoom = Look::DEFAULT.zoom, cx),
            Command::CompactMode => self.choose(|look| look.compact = !look.compact, cx),
            Command::Settings(tab) => self.show(tab, cx),
            Command::CloseWindow => window.remove_window(),
            Command::Minimize => window.minimize_window(),
            Command::Zoom => window.zoom_window(),
            Command::FullScreen => window.toggle_fullscreen(),
            Command::Undo
            | Command::Redo
            | Command::Cut
            | Command::Copy
            | Command::Paste
            | Command::SelectAll => {
                // A key does not go back out to the clipboard.
                if matches!(
                    self.typing,
                    Some(Search::Key(_) | Search::Sheet(Field::Key))
                ) && matches!(command, Command::Copy | Command::Cut)
                {
                    return;
                }
                if let Some(line) = self.line() {
                    if line.edit.run(command, &mut line.text, cx) {
                        cx.notify();
                    }
                } else {
                    self.say("Nothing to edit", "Click into a field first.", cx);
                }
            }
            Command::ClearField => {
                if let Some(line) = self.line() {
                    *line = Line::default();
                }
                cx.notify();
            }
            _ => {
                let forward = self.outside.forward.clone();
                // This window is at work until the command has left it.
                cx.defer(move |cx| forward(command, cx));
            }
        }
    }

    /// The sheet's keys: Tab walks its fields, or asks for them, and Enter
    /// presses its gold button.
    fn sheet_key(&mut self, keys: &gpui::Keystroke, cx: &mut Context<Self>) -> bool {
        let command = keys.modifiers.platform;
        let Some(sheet) = &self.connectors.sheet else {
            return false;
        };
        let fields = sheet.fields();
        let buttons = sheet.buttons();
        let at = fields
            .iter()
            .position(|field| self.typing == Some(Search::Sheet(*field)));
        match keys.key.as_str() {
            // Tab asks for the token field; Shift+Tab reaches the rest.
            "tab"
                if !keys.modifiers.shift
                    && self.sheet_cursor.is_none()
                    && buttons.iter().any(|one| one.1 == Does::UseToken) =>
            {
                self.act_on_sheet(Does::UseToken, cx)
            }
            "tab" => {
                let stops = settings::sheet_stops(sheet);
                let on = at
                    .and_then(|at| fields.get(at))
                    .map(|field| ShellAction::Connectors(Act::Type(*field)))
                    .or_else(|| self.sheet_cursor.clone());
                let stops: Vec<ShellAction> =
                    stops.into_iter().map(ShellAction::Connectors).collect();
                let next = step_to(&stops, on.as_ref(), keys.modifiers.shift);
                (self.typing, self.sheet_cursor) = match next {
                    Some(ShellAction::Connectors(Act::Type(field))) => {
                        (Some(Search::Sheet(field)), None)
                    }
                    other => (None, other),
                };
            }
            "enter" | "space" if self.typing.is_none() && self.sheet_cursor.is_some() => {
                if let Some(ShellAction::Connectors(Act::Sheet(does))) = self.sheet_cursor.take() {
                    self.act_on_sheet(does, cx)
                }
            }
            "enter" => {
                if let Some((_, does)) = buttons.last() {
                    self.act_on_sheet(*does, cx)
                }
            }
            _ => {
                let Some(Line { text, edit }) = self.line() else {
                    return false;
                };
                match Step::of(&keys.key, keys.modifiers.alt, command) {
                    Some(step) => edit.move_by(step, keys.modifiers.shift, text),
                    None => return edit.take(text, keys),
                }
            }
        }
        true
    }

    /// What Tab stops at on the open tab, top down.
    fn stops(&self) -> Vec<ShellAction> {
        use prefs_controls::Control;
        let mut stops: Vec<ShellAction> = match self.tab {
            SettingsTab::Account => vec![ShellAction::TypeFriend],
            SettingsTab::Referrals => vec![ShellAction::TypeFriend, ShellAction::InviteFriend],
            SettingsTab::About => vec![ShellAction::Copy(VERSION.into())],
            SettingsTab::Connectors => connectors::stops(&self.connectors)
                .into_iter()
                .map(ShellAction::Connectors)
                .collect(),
            SettingsTab::SpiralAgent => {
                let switches = [
                    Control::Hints,
                    Control::Tips,
                    Control::Submission,
                    Control::Changelog,
                ];
                let keys = provider_keys::Provider::SHOWN
                    .into_iter()
                    .flat_map(|provider| {
                        use provider_keys::Act;
                        let remove = self.saved.0[provider.at()].then_some(Act::Remove(provider));
                        [Act::Type(provider), Act::Save(provider)]
                            .into_iter()
                            .chain(remove)
                    });
                switches
                    .into_iter()
                    .map(ShellAction::Prefs)
                    .chain(keys.map(ShellAction::Key))
                    .collect()
            }
            tab => {
                let view = listed::View {
                    search: self.servers.shown(false, false),
                    ..self.listed.clone()
                };
                listed::stops(tab, &view)
                    .into_iter()
                    .map(ShellAction::Listed)
                    .collect()
            }
        };
        stops.push(ShellAction::SearchSettings);
        stops
    }

    /// Move the keyboard one stop on; a field there is typed into at once.
    fn step_cursor_to(&mut self, back: bool) {
        let next = step_to(&self.stops(), self.tab_at.at.as_ref(), back);
        self.typing = match &next {
            Some(ShellAction::Connectors(Act::Search)) => Some(Search::Connectors),
            Some(ShellAction::Listed(listed::Act::Search)) => Some(Search::Servers),
            Some(ShellAction::TypeFriend) if self.tab == SettingsTab::Referrals => {
                Some(Search::Friend)
            }
            Some(ShellAction::Key(provider_keys::Act::Type(provider))) => {
                Some(Search::Key(*provider))
            }
            _ => None,
        };
        self.tab_at.at = next;
        self.tab_at.follow.set(true);
    }

    /// `false` leaves the key to the bound commands.
    fn key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let keys = &event.keystroke;
        let command = keys.modifiers.platform;
        let had_toast = self.toast.take().is_some();
        cx.notify();
        match keys.key.as_str() {
            "escape" if had_toast => {}
            "escape" if self.connectors.sheet.is_some() => self.close_sheet(),
            // The sheet lies over the page and its searches.
            _ if self.connectors.sheet.is_some() => return self.sheet_key(keys, cx),
            "escape" if self.typing == Some(Search::Connectors) => {
                self.typing = None;
                self.wanted = Line::default();
            }
            "escape" if self.typing == Some(Search::Shortcuts) => {
                self.typing = None;
                self.find = Line::default();
            }
            "escape" if self.typing == Some(Search::Servers) => {
                self.typing = None;
                self.servers = Line::default();
            }
            "escape" if matches!(self.typing, Some(Search::Key(_))) => {
                self.typing = None;
                self.keys = Default::default();
            }
            "escape" if self.typing.is_some() => self.stop_search(),
            key if self.tab == SettingsTab::Shortcuts
                && !command
                && (self.typing.is_none() || key == "tab")
                && self.shortcuts_key(key, keys.modifiers.shift, window, cx) => {}
            key if matches!(self.tab, SettingsTab::Appearance | SettingsTab::Features)
                && !command
                && (self.typing.is_none() || key == "tab")
                && self.looks_key(key, keys.modifiers.shift, cx) => {}
            // Appearance, Features and Shortcuts have walked theirs above.
            "tab" if !command => self.step_cursor_to(keys.modifiers.shift),
            "enter" | "space" if self.typing.is_none() && self.tab_at.at.is_some() => {
                if let Some(action) = self.tab_at.at.clone() {
                    self.act(action, window, cx);
                }
            }
            "escape" if self.tab_at.at.is_some() => self.tab_at.at = None,
            "escape" => window.remove_window(),
            // The window is up: ⌘, has nothing left to open.
            "," if command => {}
            "f" if command => {
                self.typing = Some(match self.tab {
                    SettingsTab::Connectors => Search::Connectors,
                    SettingsTab::Shortcuts => Search::Shortcuts,
                    SettingsTab::McpServers => Search::Servers,
                    _ => Search::Tabs,
                });
            }
            "up" | "down" if matches!(self.typing, None | Some(Search::Tabs)) => {
                let step = if keys.key == "up" { -1 } else { 1 };
                if let Some(tab) = settings_tabs::step(&self.query.text, self.tab, step) {
                    self.tab = tab;
                    self.tab_at.at = None;
                    self.leave_shortcuts();
                    self.read_page(cx);
                }
            }
            "enter" if self.typing == Some(Search::Friend) => self.invite(cx),
            "enter" if matches!(self.typing, Some(Search::Key(_))) => {
                if let Some(Search::Key(provider)) = self.typing {
                    self.save_key(provider, cx);
                }
            }
            "enter" => self.typing = None,
            _ => {
                let Some(Line { text, edit }) = self.line() else {
                    return false;
                };
                match Step::of(&keys.key, keys.modifiers.alt, command) {
                    Some(step) => edit.move_by(step, keys.modifiers.shift, text),
                    None => return edit.take(text, keys),
                }
            }
        }
        true
    }
}

impl Render for SettingsWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let typing = self.typing;
        let typing = self.line().zip(typing).map(|(line, search)| {
            let caret = (line.edit.caret, line.edit.anchor);
            Typing::new(search, &line.text, Some(caret))
        });
        self.blink
            .follow(typing, |this: &mut Self| &mut this.blink, window, cx);
        window.set_rem_size(look::px(16.0));
        let weak = cx.weak_entity();
        let on: OnAction = Rc::new(move |action, window, cx| {
            // The window may close between the click and its run.
            let _ = weak.update(cx, |this, cx| this.act(action, window, cx));
        });
        div()
            .relative()
            .flex()
            .flex_col()
            .size_full()
            .bg(rgb(GROUND))
            .text_color(rgb(TEXT))
            .track_focus(&self.focus)
            .when(self.typing.is_some(), |root| root.key_context("TextField"))
            .on_action(
                cx.listener(|this, action: &MenuCommand, window, cx| {
                    this.run(action.0, window, cx)
                }),
            )
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if this.key(event, window, cx) {
                    cx.stop_propagation();
                }
            }))
            .child(settings(
                Chrome::Native,
                &View {
                    width: Some(f32::from(window.viewport_size().width) / crate::look::scale()),
                    version: Some(VERSION.into()),
                    tab: self.tab,
                    search: self
                        .query
                        .shown(self.typing == Some(Search::Tabs), self.blink.dark()),
                    connectors: connectors::View {
                        fields: Field::ALL.map(|field| {
                            let active = self.typing == Some(Search::Sheet(field));
                            let shown = self.written[field.at()].shown(active, self.blink.dark());
                            match field {
                                Field::Key => provider_keys::masked(shown),
                                _ => shown,
                            }
                        }),
                        search: self
                            .wanted
                            .shown(self.typing == Some(Search::Connectors), self.blink.dark()),
                        ..self.connectors.clone()
                    },
                    shortcuts: self.shortcuts_view(cx),
                    friend: self
                        .friend
                        .shown(self.typing == Some(Search::Friend), self.blink.dark()),
                    looks: self.looks,
                    listed: listed::View {
                        search: self
                            .servers
                            .shown(self.typing == Some(Search::Servers), self.blink.dark()),
                        ..self.listed.clone()
                    },
                    keys: provider_keys::View {
                        fields: provider_keys::Provider::ALL.map(|provider| {
                            let active = self.typing == Some(Search::Key(provider));
                            let line = &self.keys[provider.at()];
                            provider_keys::masked(line.shown(active, self.blink.dark()))
                        }),
                        saved: self.saved.0,
                        error: self.saved.1.clone(),
                        asking: self.asking.is_some(),
                    },
                    scroll: self.scroll.clone(),
                    cursor: settings::Cursor {
                        at: match self.connectors.sheet {
                            Some(_) => self.sheet_cursor.clone(),
                            None => self.tab_at.at.clone(),
                        },
                        follow: self.tab_at.follow.clone(),
                        scroll: self.scroll.clone(),
                    },
                },
                &on,
            ))
            .children(
                self.toast
                    .clone()
                    .map(|(title, body)| toast(title, body, &on)),
            )
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use gpui::{Modifiers, TestAppContext, VisualTestContext};

    use super::*;

    use spiral_exec::connect::http::{Http, Request, Response};
    use spiral_exec::connect::vault::Memory;

    struct Silent;

    impl Http for Silent {
        fn send(&self, _: &Request) -> Result<Response, String> {
            Err("nobody there".into())
        }
    }

    type Sent = Rc<RefCell<Vec<Command>>>;

    /// Takes the one token `good`, and says the same for Slack and the rest.
    struct Service;

    impl Http for Service {
        fn send(&self, request: &Request) -> Result<Response, String> {
            let good = request
                .headers
                .iter()
                .any(|(_, value)| value.ends_with("good"));
            Ok(Response {
                status: if good { 200 } else { 401 },
                headers: Vec::new(),
                body: if good {
                    r#"{"login":"ada"}"#.into()
                } else {
                    "{}".into()
                },
            })
        }
    }

    fn window(
        cx: &mut TestAppContext,
    ) -> (gpui::Entity<SettingsWindow>, Sent, &mut VisualTestContext) {
        window_of(cx, Arc::new(Silent), Arc::new(Memory::default()))
    }

    fn window_of(
        cx: &mut TestAppContext,
        http: Arc<dyn Http>,
        vault: Arc<Memory>,
    ) -> (gpui::Entity<SettingsWindow>, Sent, &mut VisualTestContext) {
        cx.update(gpui_component::init);
        cx.update(crate::menus::native::bind);
        let sent = Sent::default();
        let forward: Forward = {
            let sent = sent.clone();
            Rc::new(move |command, _| sent.borrow_mut().push(command))
        };
        // Each test has a home of its own: the bindings are written there.
        let home = std::env::temp_dir().join(format!(
            "spiral-no-home-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&home);
        let outside = Outside {
            edit: Rc::new(|_| Ok(())),
            pick: Rc::new(|_| Task::ready(Ok(None))),
            forward,
            folder: Rc::new(|_| None),
            connector: Connector::new(home, vault, http),
        };
        let (view, cx) = cx.add_window_view(|window, cx| {
            let view = SettingsWindow::new(SettingsTab::Account, outside, cx);
            window.focus(&view.focus, cx);
            view
        });
        cx.run_until_parked();
        (view, sent, cx)
    }

    fn tab(view: &gpui::Entity<SettingsWindow>, cx: &VisualTestContext) -> SettingsTab {
        view.read_with(cx, |view, _| view.tab())
    }

    fn warning(view: &gpui::Entity<SettingsWindow>, cx: &VisualTestContext) -> String {
        view.read_with(cx, |view, _| {
            let said = view.warning.clone().unwrap_or_default();
            format!("{} {}", said.0, said.1)
        })
    }

    #[gpui::test]
    fn a_binding_is_recorded_kept_and_reset(cx: &mut TestAppContext) {
        let (view, sent, cx) = window(cx);
        let home = view.read_with(cx, |view, _| view.outside.connector.home().to_path_buf());
        let bound = |cx: &mut VisualTestContext| {
            cx.update(|_, cx| crate::shortcuts::keymap(cx).chord(Id::Palette).spelled())
        };
        view.update_in(cx, |view, window, cx| {
            view.show(SettingsTab::Shortcuts, cx);
            view.act_on_shortcuts(shortcuts::Act::Record(Id::Palette), window, cx);
        });
        // A taken key warns, names who has it, and writes nothing.
        cx.simulate_keystrokes("cmd-,");
        assert!(warning(&view, cx).contains("Open Settings and Command palette"));
        assert_eq!(bound(cx), "cmd-p");
        // So does a menu bar key, which must not run while keys are waited for.
        cx.simulate_keystrokes("cmd-w");
        assert!(warning(&view, cx).contains("Close window"));
        assert!(sent.borrow().is_empty());
        cx.simulate_keystrokes("cmd-shift-k");
        assert_eq!(bound(cx), "cmd-shift-k");
        assert_eq!(warning(&view, cx), " ");
        assert_eq!(
            spiral_store::shortcuts::read(&home)
                .ok()
                .and_then(|all| all.get("palette").cloned()),
            Some("cmd-shift-k".to_string())
        );
        // It is still there after a restart.
        cx.update(|_, cx| {
            assert_eq!(crate::shortcuts::load(&home, cx), None);
        });
        assert_eq!(bound(cx), "cmd-shift-k");
        view.update_in(cx, |view, window, cx| {
            view.act_on_shortcuts(shortcuts::Act::Reset(Id::Palette), window, cx);
        });
        assert_eq!(bound(cx), "cmd-p");
        let _ = std::fs::remove_dir_all(home);
    }

    #[gpui::test]
    fn the_keyboard_reaches_every_row_and_searches(cx: &mut TestAppContext) {
        let (view, _, cx) = window(cx);
        view.update(cx, |view, cx| view.show(SettingsTab::Shortcuts, cx));
        cx.simulate_keystrokes("cmd-f");
        cx.simulate_keystrokes("s h i f t space u p");
        view.read_with(cx, |view, cx| {
            let shown = view.shortcuts_view(cx);
            assert_eq!(shown.targets().len(), 2);
        });
        // Tab takes the row, Enter waits for keys, esc keeps the old ones.
        cx.simulate_keystrokes("tab enter");
        view.read_with(cx, |view, _| assert!(view.recording.is_some()));
        cx.simulate_keystrokes("escape");
        view.read_with(cx, |view, _| assert!(view.recording.is_none()));
        cx.simulate_keystrokes("tab enter");
        view.read_with(cx, |view, _| {
            assert_eq!(view.cursor, Some(shortcuts::Target::ResetAll));
        });
        assert_eq!(tab(&view, cx), SettingsTab::Shortcuts);
    }

    #[gpui::test]
    fn a_file_that_does_not_read_is_not_written_over(cx: &mut TestAppContext) {
        let (view, _, cx) = window(cx);
        let home = view.read_with(cx, |view, _| view.outside.connector.home().to_path_buf());
        let file = home.join("shortcuts.json");
        assert!(std::fs::create_dir_all(&home).is_ok());
        assert!(std::fs::write(&file, "{").is_ok());
        view.update_in(cx, |view, window, cx| {
            view.show(SettingsTab::Shortcuts, cx);
            assert!(view.toast.is_some());
            view.act_on_shortcuts(shortcuts::Act::Record(Id::Palette), window, cx);
        });
        cx.simulate_keystrokes("cmd-shift-k");
        assert!(warning(&view, cx).starts_with("Not saved:"));
        assert_eq!(std::fs::read_to_string(&file).ok().as_deref(), Some("{"));
        // "Reset defaults" says to start over.
        view.update_in(cx, |view, window, cx| {
            view.act_on_shortcuts(shortcuts::Act::ResetAll, window, cx);
        });
        assert_eq!(std::fs::read_to_string(&file).ok().as_deref(), Some("{}"));
        let _ = std::fs::remove_dir_all(home);
    }

    #[test]
    fn every_menu_key_is_a_listed_shortcut_nobody_can_take() {
        for key in crate::menus::keys() {
            let stroke = &key.keystrokes()[0];
            let chord = Chord {
                cmd: stroke.modifiers().platform,
                shift: stroke.modifiers().shift,
                alt: stroke.modifiers().alt,
                ctrl: stroke.modifiers().control,
                key: stroke.key().to_string(),
            };
            let mut keys = Keymap::default();
            assert!(
                keys.rebind(Id::Palette, chord.clone()).is_err(),
                "{}",
                chord.spelled()
            );
        }
    }

    #[gpui::test]
    fn the_keys_step_through_the_tabs_and_search_them(cx: &mut TestAppContext) {
        let (view, _, cx) = window(cx);
        cx.simulate_keystrokes("down");
        assert_eq!(tab(&view, cx), SettingsTab::SpiralAgent);
        cx.simulate_keystrokes("cmd-f");
        cx.simulate_input("priv");
        cx.simulate_keystrokes("down");
        assert_eq!(tab(&view, cx), SettingsTab::Privacy);
        cx.simulate_keystrokes("cmd-a cmd-c");
        let held = cx.read_from_clipboard().and_then(|item| item.text());
        assert_eq!(held.as_deref(), Some("priv"));
        cx.simulate_keystrokes("backspace cmd-z escape");
        view.read_with(cx, |view, _| {
            assert!(view.query.text.is_empty() && view.typing.is_none());
        });
        assert_eq!(tab(&view, cx), SettingsTab::Privacy, "the tab stays");
    }

    #[gpui::test]
    fn escape_closes_what_was_said_and_then_the_window(cx: &mut TestAppContext) {
        let (view, _, cx) = window(cx);
        view.update_in(cx, |view, window, cx| {
            view.act(ShellAction::NotBuilt("Log out".into()), window, cx)
        });
        view.read_with(cx, |view, _| assert!(view.toast.is_some()));
        cx.simulate_keystrokes("escape");
        view.read_with(cx, |view, _| assert!(view.toast.is_none()));
        assert_eq!(cx.windows().len(), 1);
        cx.simulate_keystrokes("escape");
        assert!(cx.windows().is_empty());
    }

    #[gpui::test]
    fn a_command_of_the_main_window_goes_there(cx: &mut TestAppContext) {
        let (view, sent, cx) = window(cx);
        cx.dispatch_action(MenuCommand(Command::FocusTerminal));
        cx.dispatch_action(MenuCommand(Command::Settings(SettingsTab::About)));
        cx.run_until_parked();
        assert_eq!(*sent.borrow(), [Command::FocusTerminal]);
        assert_eq!(tab(&view, cx), SettingsTab::About);
    }

    #[gpui::test]
    fn the_version_on_the_about_page_can_be_copied(cx: &mut TestAppContext) {
        let (view, _, cx) = window(cx);
        view.update(cx, |view, cx| view.show(SettingsTab::About, cx));
        cx.run_until_parked();
        // Under the logo: 44 of title bar, 36 and 34 of space, 76 of logo, 18
        // of space and half a line.
        let width = cx.update(|window, _| f32::from(window.viewport_size().width));
        let at = gpui::point(px(230.0 + (width - 230.0) / 2.0), px(216.0));
        cx.simulate_click(at, Modifiers::default());
        let held = cx.read_from_clipboard().and_then(|item| item.text());
        assert_eq!(
            held.as_deref(),
            Some(concat!("v", env!("CARGO_PKG_VERSION")))
        );
    }

    #[gpui::test]
    fn the_connectors_are_searched_filtered_and_folded(cx: &mut TestAppContext) {
        use spiral_core::connectors::page::{Filter, Fold};
        let (view, _, cx) = window(cx);
        view.update(cx, |view, cx| view.show(SettingsTab::Connectors, cx));
        cx.simulate_keystrokes("cmd-f");
        cx.simulate_input("jira");
        view.read_with(cx, |view, _| {
            assert_eq!(view.wanted.text, "jira");
            assert!(
                view.query.text.is_empty(),
                "the tabs' search stays as it is"
            );
        });
        cx.simulate_keystrokes("down up");
        assert_eq!(tab(&view, cx), SettingsTab::Connectors, "the page stays");
        cx.simulate_keystrokes("escape");
        assert_eq!(tab(&view, cx), SettingsTab::Connectors);
        let act = |act| ShellAction::Connectors(act);
        view.update_in(cx, |view, window, cx| {
            assert!(view.wanted.text.is_empty() && view.typing.is_none());
            view.act(act(Act::Fold("CI/CD", Fold::Open)), window, cx);
            view.act(act(Act::Show(Filter::Connected)), window, cx);
            assert_eq!(view.connectors.filter, Filter::Connected);
            view.act(act(Act::Connect("GitHub")), window, cx);
            let step = |view: &SettingsWindow| {
                let sheet = view.connectors.sheet.as_ref();
                sheet.map(|sheet| sheet.step.clone())
            };
            // Nobody registered it here, so signing in says why it cannot.
            assert_eq!(step(view), Some(sheet::Step::Ready));
            view.act(act(Act::Sheet(Does::Authorize)), window, cx);
            assert!(matches!(step(view), Some(sheet::Step::Failed(_))));
        });
        cx.run_until_parked();
        // The sheet keeps the keys from the page below; the window stays.
        cx.simulate_keystrokes("x cmd-f y");
        view.read_with(cx, |view, _| {
            assert!(view.connectors.sheet.is_some() && view.wanted.text.is_empty());
        });
        cx.simulate_keystrokes("escape");
        view.read_with(cx, |view, _| assert!(view.connectors.sheet.is_none()));
        assert_eq!(cx.windows().len(), 1);
        // A click beside the sheet closes it, one on it does not.
        for (x, open) in [(300.0, true), (100.0, false)] {
            view.update_in(cx, |view, window, cx| {
                view.act(act(Act::Connect("GitHub")), window, cx)
            });
            cx.run_until_parked();
            cx.simulate_click(gpui::point(px(x), px(100.0)), Modifiers::default());
            view.read_with(cx, |view, _| {
                assert_eq!(view.connectors.sheet.is_some(), open)
            });
        }
        cx.run_until_parked();
    }

    #[gpui::test]
    fn the_appearance_controls_change_the_look_and_keep_it(cx: &mut TestAppContext) {
        let (view, sent, cx) = window(cx);
        let home = view.read_with(cx, |view, _| view.outside.connector.home().to_path_buf());
        assert_eq!(look::load(&home), None);
        view.update(cx, |view, cx| view.show(SettingsTab::Appearance, cx));
        cx.run_until_parked();
        // Tab walks the zoom and the switches; Enter presses.
        cx.simulate_keystrokes("tab enter down enter");
        assert_eq!(look::current().zoom, 110);
        view.read_with(cx, |view, _| assert!(view.looks.open.is_none()));
        cx.simulate_keystrokes("tab enter tab space tab enter tab enter tab enter");
        let chosen = Look {
            zoom: 110,
            compact: true,
            jump: false,
            dividers: false,
            blink: false,
        };
        assert_eq!(look::current(), chosen);
        assert!(!prefs::on(Switch::Ligatures));
        assert!(cx.debug_bounds("setting-blink-focused").is_some());
        // A click does the same, and a restart reads it all.
        view.update_in(cx, |view, window, cx| {
            let press = looks::Act::Press(looks::Control::Blink);
            view.act(ShellAction::Look(press), window, cx);
        });
        assert_eq!(look::load(&home), None);
        assert_eq!(
            look::current(),
            Look {
                blink: true,
                ..chosen
            }
        );
        // The View lines answer here too, and stay here.
        cx.dispatch_action(MenuCommand(Command::ZoomReset));
        cx.run_until_parked();
        assert_eq!(look::current().zoom, 100);
        assert!(sent.borrow().is_empty());
        // A file that does not read is left, and nothing changes.
        assert!(std::fs::write(home.join("settings.json"), "{").is_ok());
        view.update(cx, |view, cx| {
            view.act_on_looks(looks::Act::Zoom(150), cx);
            assert!(view.toast.is_some());
        });
        assert_eq!(look::current().zoom, 100);
        let _ = std::fs::remove_dir_all(home);
    }

    #[gpui::test]
    fn the_features_controls_keep_what_is_chosen(cx: &mut TestAppContext) {
        use crate::prefs::Choice;
        let (view, _, cx) = window(cx);
        let home = view.read_with(cx, |view, _| view.outside.connector.home().to_path_buf());
        assert_eq!(look::load(&home), None);
        view.update(cx, |view, cx| view.show(SettingsTab::Features, cx));
        cx.run_until_parked();
        let pages = crate::screens::settings::pages_of(SettingsTab::Features);
        assert_eq!(
            looks::order(pages).len(),
            17,
            "every switch and list is wired"
        );
        // The first is the default mode: open it, step down, close it.
        cx.simulate_keystrokes("tab enter");
        assert!(cx.debug_bounds("setting-mode-list").is_some());
        cx.simulate_keystrokes("down escape");
        assert_eq!(prefs::picked(Choice::Mode), "terminal");
        // The next is the restore switch.
        cx.simulate_keystrokes("tab space");
        assert!(!prefs::on(Switch::Restore));
        // A restart reads both.
        assert_eq!(look::load(&home), None);
        assert_eq!(prefs::picked(Choice::Mode), "terminal");
        assert!(!prefs::on(Switch::Restore));
        view.update(cx, |view, cx| {
            let press = looks::Act::Press(looks::Control::Switch(Switch::QuitOnClose));
            view.act_on_looks(press, cx);
        });
        assert_eq!(quit_mode(), gpui::QuitMode::Explicit);
        // A file that does not read is left, and nothing changes.
        assert!(std::fs::write(home.join("settings.json"), "{").is_ok());
        view.update(cx, |view, cx| {
            let press = looks::Act::Press(looks::Control::Switch(Switch::Bell));
            view.act_on_looks(press, cx);
            assert!(view.toast.is_some());
        });
        assert!(!prefs::on(Switch::Bell));
        let _ = std::fs::remove_dir_all(home);
    }

    #[gpui::test]
    fn refer_a_friend_takes_an_address_and_sends_nothing(cx: &mut TestAppContext) {
        let (view, _, cx) = window(cx);
        view.update_in(cx, |view, window, cx| {
            view.act(ShellAction::TypeFriend, window, cx)
        });
        assert_eq!(tab(&view, cx), SettingsTab::Referrals);
        cx.simulate_input("sam");
        cx.simulate_keystrokes("tab enter");
        let said = |view: &SettingsWindow| view.toast.as_ref().map(|toast| toast.0.clone());
        view.read_with(cx, |view, _| {
            assert_eq!(said(view).as_deref(), Some("Enter one email address"));
        });
        cx.simulate_input("@example.com");
        view.update_in(cx, |view, window, cx| {
            view.act(ShellAction::InviteFriend, window, cx)
        });
        view.read_with(cx, |view, _| {
            assert_eq!(
                said(view).as_deref(),
                Some("A draft is open in your mail app")
            );
            assert_eq!(view.friend.text, "sam@example.com");
        });
        let opened = cx.opened_url().unwrap_or_default();
        assert!(
            opened.starts_with("mailto:sam@example.com?subject="),
            "{opened}"
        );
        // An address adds no header of its own.
        assert!(invitation("a?bcc=x&y@b.co").starts_with("mailto:a%3Fbcc%3Dx%26y@b.co?subject="));
    }

    #[gpui::test]
    fn a_key_goes_to_the_keychain_and_never_back_out(cx: &mut TestAppContext) {
        use provider_keys::{Act, Provider};
        let (view, _, cx) = window(cx);
        let home = view.read_with(cx, |view, _| view.outside.connector.home().to_path_buf());
        view.update_in(cx, |view, window, cx| {
            view.show(SettingsTab::SpiralAgent, cx);
            view.act(ShellAction::Key(Act::Type(Provider::Anthropic)), window, cx);
        });
        cx.write_to_clipboard(ClipboardItem::new_string("sk-test".into()));
        cx.dispatch_action(MenuCommand(Command::Paste));
        cx.write_to_clipboard(ClipboardItem::new_string("other".into()));
        cx.simulate_keystrokes("cmd-a cmd-c cmd-x");
        let held = cx.read_from_clipboard().and_then(|item| item.text());
        assert_eq!(held.as_deref(), Some("other"), "a key is not copied out");
        cx.simulate_keystrokes("right enter");
        cx.run_until_parked();
        let kept = |view: &SettingsWindow| {
            spiral_exec::harness::key_of(view.outside.connector.vault(), "claude")
        };
        view.update(cx, |view, cx| {
            assert_eq!(kept(view), Ok(Some("sk-test".to_string())));
            assert!(view.keys[0].text.is_empty(), "the field is wiped");
            assert_eq!(view.saved.0, [true, false]);
            // It is still known to be there after the tab is opened again.
            view.show(SettingsTab::Account, cx);
            view.show(SettingsTab::SpiralAgent, cx);
            assert_eq!(view.asking, Some(false), "it is read again");
        });
        cx.run_until_parked();
        view.read_with(cx, |view, _| assert_eq!(view.saved.0, [true, false]));
        // Nothing wrote it to a file.
        let files = std::fs::read_dir(&home).into_iter().flatten().flatten();
        for file in files {
            let text = std::fs::read_to_string(file.path()).unwrap_or_default();
            assert!(!text.contains("sk-test"), "{:?}", file.path());
        }
        view.update_in(cx, |view, window, cx| {
            view.act(
                ShellAction::Key(Act::Remove(Provider::Anthropic)),
                window,
                cx,
            );
        });
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert_eq!(kept(view), Ok(None));
            assert_eq!(view.saved.0, [false, false]);
            assert_eq!(view.asking, None);
        });
        let _ = std::fs::remove_dir_all(home);
    }

    /// A keychain that answers nothing.
    struct Locked;

    impl spiral_exec::connect::vault::Vault for Locked {
        fn get(&self, _: &str) -> Result<Option<spiral_exec::connect::vault::Key>, String> {
            Err("The keychain is locked.".into())
        }

        fn set(&self, _: &str, _: &spiral_exec::connect::vault::Key) -> Result<(), String> {
            Err("The keychain is locked.".into())
        }

        fn remove(&self, _: &str) -> Result<(), String> {
            Err("The keychain is locked.".into())
        }
    }

    #[gpui::test]
    fn a_silent_keychain_is_said_on_the_page(cx: &mut TestAppContext) {
        let (view, _, cx) = window(cx);
        view.update(cx, |view, cx| {
            let home = view.outside.connector.home().to_path_buf();
            view.outside.connector = Connector::new(home, Arc::new(Locked), Arc::new(Silent));
            view.show(SettingsTab::SpiralAgent, cx);
            view.keys[0].text = "sk-test".into();
            view.save_key(provider_keys::Provider::Anthropic, cx);
            assert_eq!(view.asking, Some(true), "the keychain is not waited on");
        });
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert_eq!(view.saved.1.as_deref(), Some("The keychain is locked."));
            assert_eq!(view.keys[0].text, "sk-test", "what was not taken stays");
            assert_eq!(view.asking, None);
        });
    }

    #[gpui::test]
    fn the_agent_switches_are_kept_over_a_restart(cx: &mut TestAppContext) {
        use prefs_controls::Control;
        let (view, _, cx) = window(cx);
        let home = view.read_with(cx, |view, _| view.outside.connector.home().to_path_buf());
        view.update_in(cx, |view, window, cx| {
            view.show(SettingsTab::SpiralAgent, cx);
            for control in [
                Control::Hints,
                Control::Tips,
                Control::Changelog,
                Control::Submission,
            ] {
                view.act(ShellAction::Prefs(control), window, cx);
            }
        });
        let chosen = agent_prefs::Prefs {
            hints: false,
            tips: false,
            changelog: false,
            interrupt: true,
        };
        assert_eq!(agent_prefs::current(), chosen);
        assert_eq!(agent_prefs::load(&home), None);
        assert_eq!(agent_prefs::current(), chosen);
        let _ = std::fs::remove_dir_all(home);
    }

    #[gpui::test]
    fn the_listed_pages_read_the_files_and_search_the_servers(cx: &mut TestAppContext) {
        let (view, _, cx) = window(cx);
        let home = view.read_with(cx, |view, _| view.outside.connector.home().to_path_buf());
        assert!(std::fs::create_dir_all(&home).is_ok());
        let toml = "[servers.docs]\ncommand = [\"d\"]\n";
        assert!(std::fs::write(home.join("mcp.toml"), toml).is_ok());
        view.update(cx, |view, cx| view.show(SettingsTab::McpServers, cx));
        cx.simulate_keystrokes("cmd-f");
        cx.simulate_input("doc");
        view.read_with(cx, |view, _| {
            assert_eq!(view.servers.text, "doc");
            assert_eq!(view.listed.rows.len(), 1);
        });
        cx.simulate_keystrokes("escape");
        view.update(cx, |view, cx| {
            assert!(view.servers.text.is_empty() && view.typing.is_none());
            view.show(SettingsTab::Knowledge, cx);
            assert!(view.listed.no_project);
        });
        cx.run_until_parked();
        let _ = std::fs::remove_dir_all(home);
    }

    /// Matrix MI36 to MI41: an Edit line with no field says so here too.
    #[gpui::test]
    fn an_edit_line_with_no_field_is_said_in_settings(cx: &mut TestAppContext) {
        let (view, _, cx) = window(cx);
        view.update_in(cx, |view, window, cx| view.run(Command::Undo, window, cx));
        view.read_with(cx, |view, _| {
            let title = view.toast.as_ref().map(|toast| toast.0.to_string());
            assert_eq!(title.as_deref(), Some("Nothing to edit"));
        });
    }

    /// Matrix MI4, MI5, MI32 and MI33: the pages those lines open say when
    /// they have nothing, and when the file does not read.
    #[gpui::test]
    fn the_rules_and_servers_pages_say_what_they_lack(cx: &mut TestAppContext) {
        let (view, _, cx) = window(cx);
        let home = view.read_with(cx, |view, _| view.outside.connector.home().to_path_buf());
        assert!(std::fs::create_dir_all(&home).is_ok());
        let show = |cx: &mut VisualTestContext, tab| {
            view.update(cx, |view, cx| view.show(tab, cx));
            cx.run_until_parked();
        };
        show(cx, SettingsTab::Knowledge);
        assert!(cx
            .debug_bounds("listed: Open a project first: its rules live in its folder.")
            .is_some());
        show(cx, SettingsTab::McpServers);
        assert!(cx.debug_bounds("listed: No server is named yet.").is_some());
        assert!(std::fs::write(home.join("mcp.toml"), "not toml [").is_ok());
        show(cx, SettingsTab::Knowledge);
        show(cx, SettingsTab::McpServers);
        let why = view.read_with(cx, |view, _| view.listed.error.clone());
        let why: &'static str = format!("listed: {}", why.unwrap_or_default()).leak();
        assert!(cx.debug_bounds(why).is_some(), "{why}");
        assert!(cx.debug_bounds("listed: No server is named yet.").is_none());
        let _ = std::fs::remove_dir_all(home);
    }

    fn connect(
        view: &mut SettingsWindow,
        name: &'static str,
        window: &mut Window,
        cx: &mut Context<SettingsWindow>,
    ) {
        view.act(ShellAction::Connectors(Act::Connect(name)), window, cx);
    }

    fn step(view: &SettingsWindow) -> Option<sheet::Step> {
        let sheet = view.connectors.sheet.as_ref();
        sheet.map(|sheet| sheet.step.clone())
    }

    /// Matrix SI198 to SI212: paste, check, keep in the vault, stay
    /// connected after a restart, and disconnect.
    #[gpui::test]
    fn a_token_is_pasted_hidden_checked_kept_and_taken_away(cx: &mut TestAppContext) {
        use spiral_exec::connect::vault::Vault;
        let vault = Arc::new(Memory::default());
        let (view, _, cx) = window_of(cx, Arc::new(Service), vault.clone());
        let home = view.read_with(cx, |view, _| view.outside.connector.home().to_path_buf());
        view.update_in(cx, |view, window, cx| {
            view.show(SettingsTab::Connectors, cx);
            connect(view, "GitHub", window, cx);
        });
        // Tab asks for the token field, which then has the keyboard.
        cx.simulate_keystrokes("tab");
        cx.write_to_clipboard(ClipboardItem::new_string("bad".into()));
        cx.simulate_keystrokes("cmd-v cmd-a cmd-c cmd-x cmd-f");
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert_eq!(view.written[Field::Key.at()].text, "bad");
            assert!(view.wanted.text.is_empty() && view.query.text.is_empty());
        });
        let held = cx.read_from_clipboard().and_then(|item| item.text());
        assert_eq!(held.as_deref(), Some("bad"), "nothing was copied out");
        // A refused token leaves the form up for another try.
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert!(matches!(step(view), Some(sheet::Step::Refused(_))));
        });
        assert_eq!(vault.get("github").map(|key| key.is_some()), Ok(false));
        cx.write_to_clipboard(ClipboardItem::new_string("good".into()));
        cx.simulate_keystrokes("cmd-a cmd-v enter");
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert!(matches!(step(view), Some(sheet::Step::Connected(_))));
            assert!(view.written[Field::Key.at()].text.is_empty());
        });
        let kept = vault.get("github").ok().flatten().map(|key| key.key);
        assert_eq!(kept.as_deref(), Some("good"));
        let file = std::fs::read_to_string(home.join("connections.json")).unwrap_or_default();
        assert!(file.contains("ada") && !file.contains("good"), "{file}");
        // A restart reads the connection again.
        view.update_in(cx, |view, window, cx| {
            view.close_sheet();
            view.connectors.connections.clear();
            view.show(SettingsTab::Connectors, cx);
            connect(view, "GitHub", window, cx);
            assert!(matches!(step(view), Some(sheet::Step::Connected(_))));
            view.act(
                ShellAction::Connectors(Act::Sheet(Does::Disconnect)),
                window,
                cx,
            );
        });
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert!(view.connectors.sheet.is_none() && view.connectors.connections.is_empty());
        });
        assert_eq!(vault.get("github").map(|key| key.is_some()), Ok(false));
        let _ = std::fs::remove_dir_all(home);
    }

    /// Matrix SI213 to SI215: the services that also want a host or an email.
    #[gpui::test]
    fn a_host_and_an_email_stand_beside_the_token(cx: &mut TestAppContext) {
        use spiral_exec::connect::vault::Vault;
        let vault = Arc::new(Memory::default());
        let (view, _, cx) = window_of(cx, Arc::new(Silent), vault.clone());
        let home = view.read_with(cx, |view, _| view.outside.connector.home().to_path_buf());
        view.update_in(cx, |view, window, cx| {
            view.show(SettingsTab::Connectors, cx);
            connect(view, "Jira", window, cx);
            assert_eq!(view.typing, Some(Search::Sheet(Field::Host)));
        });
        cx.simulate_keystrokes("a tab b tab c enter");
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert_eq!(
                view.written.each_ref().map(|line| line.text.as_str()),
                ["a", "b", "c"]
            );
            // Nobody answers here: nothing is kept, and it is said.
            assert!(matches!(step(view), Some(sheet::Step::Refused(_))));
        });
        // What was written for one service does not reach the next.
        view.update_in(cx, |view, window, cx| {
            connect(view, "REST", window, cx);
            assert!(view.written.iter().all(|line| line.text.is_empty()));
        });
        // A key in the host field is refused before it reaches any file.
        let stray = format!("ghp_{}", "a1B2".repeat(9));
        view.update(cx, |view, cx| {
            view.written[Field::Host.at()].text = stray.clone();
            view.written[Field::Key.at()].text = "s3".into();
            view.act_on_sheet(Does::SaveToken, cx);
            assert!(matches!(step(view), Some(sheet::Step::Refused(_))));
            view.written[Field::Host.at()].text = "api.example.com".into();
            view.act_on_sheet(Does::SaveToken, cx);
        });
        cx.run_until_parked();
        for (name, id) in [("REST", "rest"), ("Webhook out", "webhook-out")] {
            view.update_in(cx, |view, window, cx| {
                if id == "webhook-out" {
                    connect(view, name, window, cx);
                    view.written[Field::Host.at()].text = "hooks.example.com".into();
                    view.written[Field::Key.at()].text = "s3".into();
                    view.act_on_sheet(Does::SaveToken, cx);
                }
            });
            cx.run_until_parked();
            view.read_with(cx, |view, _| {
                assert!(view.connectors.connections.contains_key(id), "{id}");
            });
            assert_eq!(vault.get(id).map(|key| key.is_some()), Ok(true));
        }
        let file = std::fs::read_to_string(home.join("connections.json")).unwrap_or_default();
        assert!(!file.contains("s3") && !file.contains(&stray), "{file}");
        // Reconnect puts the form up again with the host it had.
        view.update_in(cx, |view, window, cx| {
            connect(view, "REST", window, cx);
            view.act_on_sheet(Does::Authorize, cx);
            assert_eq!(view.written[Field::Host.at()].text, "api.example.com");
            assert_eq!(view.typing, Some(Search::Sheet(Field::Key)));
        });
        let _ = std::fs::remove_dir_all(home);
    }

    /// Rest the pointer on `part` and read what it says. The pointer leaves
    /// first: a tooltip that is up does not give way to another.
    fn hovers(cx: &mut VisualTestContext, part: &str, tip: &str) {
        let part: &'static str = part.to_string().leak();
        let found = cx.debug_bounds(part);
        assert!(found.is_some(), "{part} is not drawn");
        let at = found.map(|bounds| bounds.center()).unwrap_or_default();
        for to in [gpui::point(px(1.0), px(1.0)), at] {
            cx.simulate_mouse_move(to, None, Modifiers::default());
            cx.executor()
                .advance_clock(std::time::Duration::from_secs(1));
            cx.run_until_parked();
        }
        let shown: &'static str = format!("tip: {tip}").leak();
        assert!(cx.debug_bounds(shown).is_some(), "{part}: {shown}");
    }

    fn open_tab(view: &gpui::Entity<SettingsWindow>, tab: SettingsTab, cx: &mut VisualTestContext) {
        view.update(cx, |view, cx| view.show(tab, cx));
        cx.simulate_resize(gpui::size(gpui::px(1100.0), gpui::px(2400.0)));
        cx.run_until_parked();
    }

    /// Matrix SF1 to SF30 and SI1: every tab draws, and Tab walks each stop of
    /// it with a ring around the one that Enter would press.
    #[gpui::test]
    fn tab_walks_every_stop_of_every_page(cx: &mut TestAppContext) {
        let (view, _, cx) = window(cx);
        for tab in SettingsTab::ALL {
            if matches!(
                tab,
                SettingsTab::Appearance | SettingsTab::Features | SettingsTab::Shortcuts
            ) {
                continue;
            }
            open_tab(&view, tab, cx);
            let stops = view.read_with(cx, |view, _| view.stops());
            for stop in &stops {
                cx.simulate_keystrokes("tab");
                cx.run_until_parked();
                view.read_with(cx, |view, _| {
                    assert_eq!(view.tab_at.at.as_ref(), Some(stop), "{tab:?}");
                });
                assert!(
                    cx.debug_bounds("keyboard-ring").is_some(),
                    "{tab:?}: no ring on {stop:?}"
                );
            }
            // Back where it began, and escape puts the ring away.
            cx.simulate_keystrokes("tab");
            view.read_with(cx, |view, _| {
                assert_eq!(view.tab_at.at.as_ref(), stops.first(), "{tab:?}");
            });
            cx.simulate_keystrokes("shift-tab");
            view.read_with(cx, |view, _| {
                assert_eq!(view.tab_at.at.as_ref(), stops.last(), "{tab:?}");
            });
            cx.simulate_keystrokes("escape");
            view.read_with(cx, |view, _| {
                assert!(view.typing.is_none(), "{tab:?}");
            });
        }
    }

    /// Matrix SI2, SI4, SI18, SI147, SI179, SI181, SI184, SI155: Enter on a
    /// stop does what a click does.
    #[gpui::test]
    fn enter_presses_the_stop_the_keyboard_is_on(cx: &mut TestAppContext) {
        let (view, sent, cx) = window(cx);
        let home = view.read_with(cx, |view, _| view.outside.connector.home().to_path_buf());
        open_tab(&view, SettingsTab::Account, cx);
        cx.simulate_keystrokes("tab enter");
        cx.run_until_parked();
        assert_eq!(tab(&view, cx), SettingsTab::Referrals);
        open_tab(&view, SettingsTab::About, cx);
        cx.simulate_keystrokes("tab enter");
        let held = cx.read_from_clipboard().and_then(|item| item.text());
        assert_eq!(held.as_deref(), Some(VERSION));
        open_tab(&view, SettingsTab::SpiralAgent, cx);
        cx.simulate_keystrokes("tab enter tab space tab enter tab enter");
        let chosen = agent_prefs::Prefs {
            hints: false,
            tips: false,
            changelog: false,
            interrupt: true,
        };
        assert_eq!(agent_prefs::current(), chosen);
        assert_eq!(agent_prefs::load(&home), None);
        assert_eq!(agent_prefs::current(), chosen);
        // The last stop of a page is the side list's search.
        cx.simulate_keystrokes("shift-tab");
        view.read_with(cx, |view, _| assert!(view.tab_at.at.is_some()));
        open_tab(&view, SettingsTab::Account, cx);
        cx.simulate_keystrokes("shift-tab enter");
        cx.simulate_input("privacy");
        view.read_with(cx, |view, _| assert_eq!(view.query.text, "privacy"));
        // The command of the side list's last button goes to the main window.
        cx.dispatch_action(MenuCommand(Command::SettingsFile));
        cx.run_until_parked();
        assert_eq!(sent.borrow().as_slice(), [Command::SettingsFile]);
        // A settings file that does not read is left, and the press says so.
        assert!(std::fs::write(home.join("settings.json"), "{").is_ok());
        open_tab(&view, SettingsTab::SpiralAgent, cx);
        cx.simulate_keystrokes("tab enter");
        view.read_with(cx, |view, _| {
            assert_eq!(
                view.toast.as_ref().map(|toast| toast.0.as_ref()),
                Some("Not saved")
            );
        });
        let _ = std::fs::remove_dir_all(home);
    }

    /// Matrix SI1 to SI4, SI18, SI134, SI143, SI144, SI147, SI148, SI165,
    /// SI166, SI298: what each control says under the pointer.
    #[gpui::test]
    fn each_control_of_a_page_says_what_it_does(cx: &mut TestAppContext) {
        let (view, _, cx) = window(cx);
        let home = view.read_with(cx, |view, _| view.outside.connector.home().to_path_buf());
        assert!(std::fs::create_dir_all(&home).is_ok());
        let toml = "[servers.docs]\ncommand = [\"d\"]\n";
        assert!(std::fs::write(home.join("mcp.toml"), toml).is_ok());
        open_tab(&view, SettingsTab::Account, cx);
        hovers(
            cx,
            "settings-search-tip-0",
            "Search the settings (⌘F, then ↑ ↓)",
        );
        hovers(
            cx,
            "settings-file-tip-0",
            "Open settings.json, where each setting is explained",
        );
        let about = format!("settings-tab-tip-{}", SettingsTab::About as usize);
        hovers(cx, &about, "Open About (↑ ↓ step through the tabs)");
        hovers(cx, "settings-refer-tip-0", "Invite someone by email");
        open_tab(&view, SettingsTab::Referrals, cx);
        hovers(
            cx,
            "settings-friend-tip-0",
            "Your friend's email address; Enter opens a draft",
        );
        hovers(
            cx,
            "settings-invite-tip-0",
            "Open a draft in your mail app; you send it",
        );
        open_tab(&view, SettingsTab::About, cx);
        hovers(cx, "copy-version-tip-0", "Copy the version");
        open_tab(&view, SettingsTab::SpiralAgent, cx);
        hovers(cx, "key-tip-0", "Write or paste the key; Enter saves it");
        hovers(cx, "key-save-0", "Keep the key in the keychain");
        open_tab(&view, SettingsTab::McpServers, cx);
        hovers(
            cx,
            "listed-search-tip-0",
            "Narrow the servers by name or command (⌘F)",
        );
        hovers(cx, "listed-add-1", "Open mcp.toml to name a server");
        hovers(cx, "listed-edit-0", "Open mcp.toml in your editor");
        open_tab(&view, SettingsTab::Profiles, cx);
        hovers(cx, "listed-add-1", "Open agents.toml to add a profile");
        open_tab(&view, SettingsTab::Shortcuts, cx);
        hovers(
            cx,
            "shortcuts-search-tip-0",
            "Find a shortcut by action or keys (⌘F)",
        );
        hovers(
            cx,
            "shortcuts-reset-tip-0",
            "Put every shortcut back (Tab to it, then Enter)",
        );
        open_tab(&view, SettingsTab::Connectors, cx);
        hovers(
            cx,
            "connectors-search-tip-0",
            "Narrow the list by name or group (⌘F)",
        );
        hovers(cx, "connectors-filter-tip-1", "Show only what is connected");
        hovers(cx, "connect-tip-GitHub", "Connect GitHub");
        let _ = std::fs::remove_dir_all(home);
    }

    /// Matrix SI26 to SI37, SI55, SI88 to SI130: each control of Appearance
    /// and Features says what it does, and a switch is kept over a restart.
    #[gpui::test]
    fn each_look_and_feature_control_is_said_and_kept(cx: &mut TestAppContext) {
        use looks::Control;
        let (view, _, cx) = window(cx);
        let home = view.read_with(cx, |view, _| view.outside.connector.home().to_path_buf());
        for tab in [SettingsTab::Appearance, SettingsTab::Features] {
            open_tab(&view, tab, cx);
            let order = looks::order(crate::screens::settings::pages_of(tab));
            assert!(!order.is_empty());
            for control in order {
                cx.simulate_keystrokes("tab");
                cx.run_until_parked();
                view.read_with(cx, |view, _| {
                    assert_eq!(view.looks.cursor, Some(control));
                });
                let id = format!("tipped-{}", control.id());
                hovers(cx, &id, control.tip());
                if matches!(control, Control::Zoom | Control::Choice(_)) {
                    continue;
                }
                // A switch turned, then read from disk as a restart does.
                let now = |control: Control| control.on(look::current());
                let was = now(control);
                cx.simulate_keystrokes("enter");
                assert_eq!(now(control), !was, "{control:?}");
                assert_eq!(look::load(&home), None);
                assert_eq!(now(control), !was, "{control:?} is not kept");
                cx.simulate_keystrokes("enter");
                assert_eq!(now(control), was, "{control:?}");
            }
        }
        let _ = std::fs::remove_dir_all(home);
    }

    /// What a service says to a token that works, under every name a
    /// manifest reads the account from.
    struct Anyone;

    impl Http for Anyone {
        fn send(&self, _: &Request) -> Result<Response, String> {
            Ok(Response {
                status: 200,
                headers: Vec::new(),
                body: r#"{"ok":true,"login":"ada","username":"ada","user":"ada",
                    "displayName":"ada","emailAddress":"ada","name":"ada",
                    "data":{"viewer":{"email":"ada"}}}"#
                    .into(),
            })
        }
    }

    /// Matrix SI216 to SI289: every connector lists its scopes, is connected
    /// with only those, keeps no secret on disk, can be narrowed to this
    /// project and shared again, stays after a restart and is taken away.
    #[gpui::test]
    fn every_connector_connects_reconnects_and_disconnects(cx: &mut TestAppContext) {
        use spiral_exec::connect::vault::Vault;
        let vault = Arc::new(Memory::default());
        let (view, _, cx) = window_of(cx, Arc::new(Anyone), vault.clone());
        let home = view.read_with(cx, |view, _| view.outside.connector.home().to_path_buf());
        let project = home.join("project");
        assert!(std::fs::create_dir_all(&project).is_ok());
        let folder = project.clone();
        view.update(cx, |view, cx| {
            view.outside.folder = Rc::new(move |_| Some(folder.clone()));
            view.show(SettingsTab::Connectors, cx);
        });
        let names: Vec<&'static str> = view.read_with(cx, |view, _| {
            connectors::stops(&connectors::View {
                filter: view.connectors.filter,
                folds: spiral_core::connectors::page::Folds::from_iter(
                    spiral_core::connectors::page::sections(
                        &Default::default(),
                        Default::default(),
                        "",
                        &Default::default(),
                    )
                    .iter()
                    .map(|group| (group.title, spiral_core::connectors::page::Fold::Open)),
                ),
                ..Default::default()
            })
            .into_iter()
            .filter_map(|act| match act {
                Act::Connect(name) => Some(name),
                _ => None,
            })
            .collect()
        });
        assert_eq!(names.len(), spiral_core::connectors::manifests().len());
        for name in names {
            view.update_in(cx, |view, window, cx| {
                connect(view, name, window, cx);
                let sheet = view.connectors.sheet.as_ref();
                let manifest = sheet.map(|sheet| sheet.manifest);
                let Some(manifest) = manifest else {
                    panic!("{name} opens no sheet");
                };
                assert!(!manifest.scopes.is_empty(), "{name} lists no scope");
                let local = manifest.auth().is_some_and(|auth| auth.flow == Flow::Local);
                if manifest.id == connect::FOLDERS {
                    // The folder a picker would give.
                    let chosen = view.outside.connector.home().join("project");
                    view.sign_in(chosen.display().to_string(), cx);
                } else if local {
                    view.act_on_sheet(Does::Authorize, cx);
                } else {
                    if view
                        .connectors
                        .sheet
                        .as_ref()
                        .is_some_and(|sheet| sheet.step == sheet::Step::Ready)
                    {
                        view.act_on_sheet(Does::UseToken, cx);
                    }
                    let host = if manifest.id == "jira" {
                        "acme.atlassian.net"
                    } else {
                        "api.example.com"
                    };
                    view.written[Field::Host.at()].text = host.into();
                    view.written[Field::Account.at()].text = "ada@example.com".into();
                    view.written[Field::Key.at()].text = "s3cretkey".into();
                    view.act_on_sheet(Does::SaveToken, cx);
                }
            });
            cx.run_until_parked();
            let (id, local, scopes) = view.read_with(cx, |view, _| {
                let Some(sheet) = view.connectors.sheet.as_ref() else {
                    panic!("{name}: the sheet closed");
                };
                assert!(
                    matches!(sheet.step, sheet::Step::Connected(_)),
                    "{name}: {:?}",
                    sheet.step
                );
                let manifest = sheet.manifest;
                let local = manifest.auth().is_some_and(|auth| auth.flow == Flow::Local);
                (manifest.id.clone(), local, sheet.scopes())
            });
            let kept = |view: &SettingsWindow| view.connectors.connections.get(&id).cloned();
            view.read_with(cx, |view, _| {
                assert_eq!(kept(view).map(|one| one.scopes), Some(scopes), "{name}");
            });
            let held = vault.get(&id).map(|key| key.is_some());
            assert_eq!(held, Ok(!local), "{name}: the keychain");
            let file = std::fs::read_to_string(home.join("connections.json")).unwrap_or_default();
            assert!(!file.contains("s3cretkey"), "{name}: a secret on disk");
            // Narrowed to this project and shared again.
            view.update_in(cx, |view, _, cx| {
                view.act_on_sheet(Does::Reach, cx);
                assert!(
                    matches!(kept(view).map(|one| one.reach), Some(Reach::Projects(_))),
                    "{name}"
                );
                view.act_on_sheet(Does::Reach, cx);
                assert_eq!(
                    kept(view).map(|one| one.reach),
                    Some(Reach::Shared),
                    "{name}"
                );
            });
            // A restart reads it; reconnect offers it again.
            view.update_in(cx, |view, window, cx| {
                view.close_sheet();
                view.connectors.connections.clear();
                view.show(SettingsTab::Connectors, cx);
                connect(view, name, window, cx);
                assert!(
                    matches!(step(view), Some(sheet::Step::Connected(_))),
                    "{name}"
                );
                if local && id != connect::FOLDERS {
                    view.act_on_sheet(Does::Authorize, cx);
                }
            });
            cx.run_until_parked();
            view.update_in(cx, |view, _, cx| view.act_on_sheet(Does::Disconnect, cx));
            cx.run_until_parked();
            view.read_with(cx, |view, _| {
                assert!(view.connectors.sheet.is_none(), "{name}");
                assert_eq!(kept(view), None, "{name} is still connected");
            });
            assert_eq!(vault.get(&id).map(|key| key.is_some()), Ok(false), "{name}");
        }
        let _ = std::fs::remove_dir_all(home);
    }

    /// Matrix SI6 and SI224: the page and its sheet by the keyboard alone,
    /// and the words each says when there is nothing or something is wrong.
    #[gpui::test]
    fn the_connectors_answer_the_keyboard_alone(cx: &mut TestAppContext) {
        use spiral_core::connectors::page::Filter;
        use spiral_exec::connect::vault::Vault;
        let vault = Arc::new(Memory::default());
        let (view, _, cx) = window_of(cx, Arc::new(Anyone), vault.clone());
        let home = view.read_with(cx, |view, _| view.outside.connector.home().to_path_buf());
        open_tab(&view, SettingsTab::Connectors, cx);
        // Search, then the three filters.
        cx.simulate_keystrokes("tab tab tab enter");
        view.read_with(cx, |view, _| {
            assert_eq!(view.connectors.filter, Filter::Connected);
        });
        cx.simulate_keystrokes("shift-tab enter");
        view.read_with(cx, |view, _| {
            assert_eq!(view.connectors.filter, Filter::All)
        });
        let reach =
            |view: &gpui::Entity<SettingsWindow>, cx: &mut VisualTestContext, want: ShellAction| {
                for _ in 0..80 {
                    cx.simulate_keystrokes("tab");
                    let at = view.read_with(cx, |view, _| match view.connectors.sheet {
                        Some(_) => view.sheet_cursor.clone(),
                        None => view.tab_at.at.clone(),
                    });
                    if at.as_ref() == Some(&want) {
                        return;
                    }
                }
                panic!("Tab never reaches {want:?}");
            };
        let act = ShellAction::Connectors;
        reach(&view, cx, act(Act::Connect("GitHub")));
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        // Tab asks for the token; Enter connects.
        cx.simulate_keystrokes("tab");
        hovers(
            cx,
            "connect-sheet-tip-2",
            "Write or paste it; Enter connects",
        );
        cx.simulate_input("good");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert!(matches!(step(view), Some(sheet::Step::Connected(_))));
        });
        hovers(
            cx,
            "connect-sheet-button-0",
            "Take the key and the grant away",
        );
        reach(&view, cx, act(Act::Sheet(Does::Disconnect)));
        assert!(cx.debug_bounds("keyboard-ring").is_some());
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert!(view.connectors.sheet.is_none() && view.connectors.connections.is_empty());
        });
        assert_eq!(vault.get("github").map(|key| key.is_some()), Ok(false));
        // A list with nothing to show says so, and a file that does not read
        // is said, not passed over.
        assert!(std::fs::write(home.join("connections.json"), "{").is_ok());
        open_tab(&view, SettingsTab::Connectors, cx);
        view.read_with(cx, |view, _| {
            assert_eq!(
                view.toast.as_ref().map(|toast| toast.0.as_ref()),
                Some("The connections do not read")
            );
        });
        let _ = std::fs::remove_dir_all(home);
    }

    /// Matrix SI1, SI6, SI143, SI144 and SI224: what is said when a search
    /// finds nothing, a file does not open or a key cannot be taken away.
    #[gpui::test]
    fn nothing_found_and_nothing_done_are_said(cx: &mut TestAppContext) {
        use spiral_core::connectors::page::Filter;
        use spiral_exec::connect::vault::Vault;
        let vault = Arc::new(Memory::default());
        let (view, _, cx) = window_of(cx, Arc::new(Anyone), vault.clone());
        let home = view.read_with(cx, |view, _| view.outside.connector.home().to_path_buf());
        open_tab(&view, SettingsTab::Account, cx);
        cx.simulate_keystrokes("cmd-f");
        cx.simulate_input("zzzz");
        cx.run_until_parked();
        assert!(cx.debug_bounds("settings-none").is_some());
        cx.simulate_keystrokes("escape");
        open_tab(&view, SettingsTab::Connectors, cx);
        view.update_in(cx, |view, window, cx| {
            let show = Act::Show(Filter::Connected);
            view.act(ShellAction::Connectors(show), window, cx);
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("connectors-none").is_some());
        view.update_in(cx, |view, window, cx| {
            connect(view, "GitHub", window, cx);
            view.act_on_sheet(Does::UseToken, cx);
            view.written[Field::Key.at()].text = "t".into();
            view.act_on_sheet(Does::SaveToken, cx);
        });
        cx.run_until_parked();
        view.update(cx, |view, cx| {
            let home = view.outside.connector.home().to_path_buf();
            view.outside.connector = Connector::new(home, Arc::new(Locked), Arc::new(Silent));
            view.act_on_sheet(Does::Disconnect, cx);
        });
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert_eq!(
                view.toast.as_ref().map(|toast| toast.0.as_ref()),
                Some("Still connected")
            );
            assert!(matches!(step(view), Some(sheet::Step::Connected(_))));
        });
        assert_eq!(vault.get("github").map(|key| key.is_some()), Ok(true));
        // A folder where the file should be: nothing opens, and it is said.
        assert!(std::fs::create_dir_all(home.join("agents.toml")).is_ok());
        open_tab(&view, SettingsTab::Profiles, cx);
        view.update_in(cx, |view, window, cx| {
            let open = listed::Act::Open(listed::File::Profiles);
            view.act(ShellAction::Listed(open), window, cx);
            assert_eq!(
                view.toast.as_ref().map(|toast| toast.0.as_ref()),
                Some("The file did not open")
            );
        });
        let _ = std::fs::remove_dir_all(home);
    }

    /// Matrix SI5, SI6, SI134 and SI147: what an empty search or field says,
    /// and the controls of those rows under the pointer and the keys.
    #[gpui::test]
    fn an_empty_field_and_a_search_without_a_match_are_said(cx: &mut TestAppContext) {
        use spiral_core::connectors::page::Fold;
        let (view, _, cx) = window(cx);
        let home = view.read_with(cx, |view, _| view.outside.connector.home().to_path_buf());
        assert!(std::fs::create_dir_all(&home).is_ok());
        let toml = "[servers.docs]\ncommand = [\"d\"]\n";
        assert!(std::fs::write(home.join("mcp.toml"), toml).is_ok());
        open_tab(&view, SettingsTab::McpServers, cx);
        cx.simulate_keystrokes("cmd-f");
        cx.simulate_input("zzzz");
        cx.run_until_parked();
        assert!(cx.debug_bounds("listed-none").is_some());
        open_tab(&view, SettingsTab::Referrals, cx);
        view.update_in(cx, |view, window, cx| {
            view.act(ShellAction::TypeFriend, window, cx)
        });
        cx.simulate_keystrokes("enter");
        view.read_with(cx, |view, _| {
            assert_eq!(
                view.toast.as_ref().map(|toast| toast.0.as_ref()),
                Some("Enter one email address")
            );
        });
        assert_eq!(cx.opened_url(), None);
        open_tab(&view, SettingsTab::Shortcuts, cx);
        cx.simulate_keystrokes("cmd-f");
        cx.simulate_input("zzzz");
        cx.run_until_parked();
        assert!(cx.debug_bounds("shortcuts-none").is_some());
        // A row's pencil and arrow say what they do; ⌫ puts the keys back,
        // and Enter on "Reset defaults" puts back every one.
        cx.simulate_keystrokes("cmd-a backspace");
        open_tab(&view, SettingsTab::Shortcuts, cx);
        let bound = |cx: &mut VisualTestContext| {
            cx.update(|_, cx| crate::shortcuts::keymap(cx).chord(Id::Palette).spelled())
        };
        cx.simulate_keystrokes("cmd-f");
        cx.simulate_input("command palette");
        cx.simulate_keystrokes("tab enter");
        cx.simulate_keystrokes("cmd-shift-k");
        assert_eq!(bound(cx), "cmd-shift-k");
        cx.run_until_parked();
        hovers(
            cx,
            "shortcut-edit-tip-1",
            "Press new keys for it (Enter on the row)",
        );
        hovers(
            cx,
            "shortcut-reset-tip-1",
            "Put the default keys back (⌫ on the row)",
        );
        cx.simulate_keystrokes("backspace");
        assert_eq!(bound(cx), "cmd-p");
        cx.simulate_keystrokes("enter cmd-shift-k");
        assert_eq!(bound(cx), "cmd-shift-k");
        cx.simulate_keystrokes("tab enter");
        assert_eq!(bound(cx), "cmd-p");
        // A group of connectors folds and opens by the keys, and says so.
        open_tab(&view, SettingsTab::Connectors, cx);
        let folds = view.read_with(cx, |view, _| connectors::stops(&view.connectors));
        let first = folds.iter().find_map(|act| match act {
            Act::Fold(title, fold) => Some((*title, *fold)),
            _ => None,
        });
        let Some((title, fold)) = first else {
            panic!("no group folds");
        };
        let tip = format!("connectors-group-tip-{title}");
        let said = |fold| match fold {
            Fold::Closed => "Close the group",
            _ => "Open the group",
        };
        hovers(cx, &tip, said(fold));
        let stop = ShellAction::Connectors(Act::Fold(title, fold));
        for _ in 0..80 {
            cx.simulate_keystrokes("tab");
            if view.read_with(cx, |view, _| view.tab_at.at.as_ref() == Some(&stop)) {
                break;
            }
        }
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert_eq!(view.connectors.folds.get(title), Some(&fold));
        });
        hovers(
            cx,
            &tip,
            said(match fold {
                Fold::Closed => Fold::Open,
                _ => Fold::Closed,
            }),
        );
        let _ = std::fs::remove_dir_all(home);
    }

    /// Matrix SI216 to SI219 and SI221: each thing on this computer is allowed
    /// and taken back by the keys, says what it does, and says why a file that
    /// does not take it does not.
    #[gpui::test]
    fn what_is_on_this_computer_is_allowed_by_the_keys(cx: &mut TestAppContext) {
        let (view, _, cx) = window(cx);
        let home = view.read_with(cx, |view, _| view.outside.connector.home().to_path_buf());
        assert!(std::fs::create_dir_all(&home).is_ok());
        let act = ShellAction::Connectors;
        let reach =
            |view: &gpui::Entity<SettingsWindow>, cx: &mut VisualTestContext, want: ShellAction| {
                for _ in 0..80 {
                    cx.simulate_keystrokes("tab");
                    let at = view.read_with(cx, |view, _| match view.connectors.sheet {
                        Some(_) => view.sheet_cursor.clone(),
                        None => view.tab_at.at.clone(),
                    });
                    if at.as_ref() == Some(&want) {
                        return;
                    }
                }
                panic!("Tab never reaches {want:?}");
            };
        for (name, id) in [
            ("Local Git", "local-git"),
            ("Local tests", "local-tests"),
            ("Shell", "shell"),
            ("Docker", "docker"),
            ("MCP servers", "mcp"),
        ] {
            open_tab(&view, SettingsTab::Connectors, cx);
            view.update(cx, |view, cx| {
                for group in spiral_core::connectors::page::sections(
                    &Default::default(),
                    Default::default(),
                    "",
                    &Default::default(),
                ) {
                    let open = spiral_core::connectors::page::Fold::Open;
                    view.connectors.folds.insert(group.title, open);
                }
                cx.notify();
            });
            cx.run_until_parked();
            hovers(
                cx,
                &format!("connect-tip-{name}"),
                &format!("Connect {name}"),
            );
            reach(&view, cx, act(Act::Connect(name)));
            cx.simulate_keystrokes("enter");
            cx.run_until_parked();
            hovers(cx, "connect-sheet-button-1", "Sign in, or allow it");
            reach(&view, cx, act(Act::Sheet(Does::Authorize)));
            cx.simulate_keystrokes("enter");
            cx.run_until_parked();
            view.read_with(cx, |view, _| {
                assert!(
                    matches!(step(view), Some(sheet::Step::Connected(_))),
                    "{name}"
                );
                assert!(view.connectors.connections.contains_key(id), "{name}");
            });
            hovers(
                cx,
                "connect-sheet-button-0",
                "Take the key and the grant away",
            );
            reach(&view, cx, act(Act::Sheet(Does::Disconnect)));
            cx.simulate_keystrokes("enter");
            cx.run_until_parked();
            view.read_with(cx, |view, _| {
                assert!(view.connectors.connections.is_empty(), "{name}");
            });
            // A file that does not take it is said on the sheet.
            view.update_in(cx, |view, window, cx| connect(view, name, window, cx));
            assert!(std::fs::write(home.join("connections.json"), "{").is_ok());
            view.update_in(cx, |view, _, cx| view.act_on_sheet(Does::Authorize, cx));
            cx.run_until_parked();
            view.read_with(cx, |view, _| {
                assert!(matches!(step(view), Some(sheet::Step::Failed(_))), "{name}");
            });
            assert!(std::fs::remove_file(home.join("connections.json")).is_ok());
        }
        let _ = std::fs::remove_dir_all(home);
    }

    /// Tab until the keyboard is on `want`, on the sheet while one is open.
    fn tab_to(view: &gpui::Entity<SettingsWindow>, cx: &mut VisualTestContext, want: ShellAction) {
        for _ in 0..90 {
            cx.simulate_keystrokes("tab");
            let at = view.read_with(cx, |view, _| match view.connectors.sheet {
                Some(_) => view.sheet_cursor.clone(),
                None => view.tab_at.at.clone(),
            });
            if at.as_ref() == Some(&want) {
                return;
            }
        }
        panic!("Tab never reaches {want:?}");
    }

    fn said(view: &gpui::Entity<SettingsWindow>, cx: &VisualTestContext) -> Option<String> {
        view.read_with(cx, |view, _| {
            view.toast.as_ref().map(|toast| toast.0.to_string())
        })
    }

    /// Matrix SI143, SI144 and SI298: each button opens its file in the
    /// editor, by the keys, and says why when the editor does not.
    #[gpui::test]
    fn each_add_and_edit_button_opens_its_file_by_the_keys(cx: &mut TestAppContext) {
        let (view, _, cx) = window(cx);
        let home = view.read_with(cx, |view, _| view.outside.connector.home().to_path_buf());
        assert!(std::fs::create_dir_all(&home).is_ok());
        let toml = "[servers.docs]\ncommand = [\"d\"]\n";
        assert!(std::fs::write(home.join("mcp.toml"), toml).is_ok());
        let opened: Rc<RefCell<Vec<PathBuf>>> = Rc::default();
        let seen = opened.clone();
        view.update(cx, |view, _| {
            view.outside.edit = Rc::new(move |path| {
                seen.borrow_mut().push(path.to_path_buf());
                Ok(())
            });
        });
        for (tab, file) in [
            (SettingsTab::Profiles, "agents.toml"),
            (SettingsTab::McpServers, "mcp.toml"),
        ] {
            open_tab(&view, tab, cx);
            let buttons: Vec<ShellAction> = view.read_with(cx, |view, _| {
                let stops = view.stops().into_iter();
                stops
                    .filter(|stop| matches!(stop, ShellAction::Listed(listed::Act::Open(_))))
                    .collect()
            });
            assert!(!buttons.is_empty(), "{tab:?} has no button");
            for button in buttons {
                open_tab(&view, tab, cx);
                let before = opened.borrow().len();
                tab_to(&view, cx, button);
                cx.simulate_keystrokes("enter");
                cx.run_until_parked();
                assert_eq!(opened.borrow().len(), before + 1);
                assert!(opened
                    .borrow()
                    .last()
                    .is_some_and(|path| path.ends_with(file)));
                assert!(home.join(file).is_file(), "{file} is made first");
                assert_eq!(said(&view, cx), None);
            }
        }
        view.update(cx, |view, _| {
            view.outside.edit = Rc::new(|_| Err("no editor".into()));
        });
        open_tab(&view, SettingsTab::Profiles, cx);
        cx.simulate_keystrokes("tab enter");
        assert_eq!(said(&view, cx).as_deref(), Some("The file did not open"));
        let _ = std::fs::remove_dir_all(home);
    }

    /// Matrix SI220: the keys ask for a folder, which is then the one allowed;
    /// a picker that does not open says so and one turned down allows nothing.
    #[gpui::test]
    fn a_folder_is_picked_by_the_keys(cx: &mut TestAppContext) {
        let (view, _, cx) = window(cx);
        let home = view.read_with(cx, |view, _| view.outside.connector.home().to_path_buf());
        let folder = home.join("project");
        assert!(std::fs::create_dir_all(&folder).is_ok());
        let act = ShellAction::Connectors;
        let answer: Rc<RefCell<Result<Option<PathBuf>, String>>> = Rc::new(RefCell::new(Ok(None)));
        let given = answer.clone();
        view.update(cx, |view, cx| {
            view.outside.pick = Rc::new(move |_| Task::ready(given.borrow().clone()));
            for group in spiral_core::connectors::page::sections(
                &Default::default(),
                Default::default(),
                "",
                &Default::default(),
            ) {
                let open = spiral_core::connectors::page::Fold::Open;
                view.connectors.folds.insert(group.title, open);
            }
            cx.notify();
        });
        open_tab(&view, SettingsTab::Connectors, cx);
        view.update(cx, |view, cx| {
            for group in spiral_core::connectors::page::sections(
                &Default::default(),
                Default::default(),
                "",
                &Default::default(),
            ) {
                let open = spiral_core::connectors::page::Fold::Open;
                view.connectors.folds.insert(group.title, open);
            }
            cx.notify();
        });
        cx.run_until_parked();
        hovers(cx, "connect-tip-Folders", "Connect Folders");
        tab_to(&view, cx, act(Act::Connect("Folders")));
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        hovers(cx, "connect-sheet-button-1", "Sign in, or allow it");
        let allow = |view: &gpui::Entity<SettingsWindow>, cx: &mut VisualTestContext| {
            tab_to(view, cx, act(Act::Sheet(Does::Authorize)));
            cx.simulate_keystrokes("enter");
            cx.run_until_parked();
        };
        allow(&view, cx);
        assert_eq!(said(&view, cx), None);
        view.read_with(cx, |view, _| {
            assert!(view.connectors.connections.is_empty())
        });
        *answer.borrow_mut() = Err("no picker".into());
        allow(&view, cx);
        assert_eq!(
            said(&view, cx).as_deref(),
            Some("The folder picker did not open")
        );
        *answer.borrow_mut() = Ok(Some(folder.clone()));
        allow(&view, cx);
        view.read_with(cx, |view, _| {
            let kept = view.connectors.connections.get(connect::FOLDERS);
            let allowed = kept.and_then(|one| std::fs::canonicalize(&one.account).ok());
            assert_eq!(allowed, std::fs::canonicalize(&folder).ok());
            assert!(allowed.is_some());
        });
        let _ = std::fs::remove_dir_all(home);
    }

    /// Matrix SI222 to SI289: for every connector, the keys alone connect it,
    /// narrow it, take it away and connect it again, and each button says what
    /// it does. The service is a stand-in that takes any key: only a real
    /// token shows that the real one takes it.
    #[gpui::test]
    fn every_connector_answers_the_keys_and_says_what_it_does(cx: &mut TestAppContext) {
        use spiral_exec::connect::vault::Vault;
        let vault = Arc::new(Memory::default());
        let (view, _, cx) = window_of(cx, Arc::new(Anyone), vault.clone());
        let home = view.read_with(cx, |view, _| view.outside.connector.home().to_path_buf());
        let project = home.join("project");
        assert!(std::fs::create_dir_all(&project).is_ok());
        let folder = project.clone();
        let allowed = project.clone();
        view.update(cx, |view, _| {
            view.outside.folder = Rc::new(move |_| Some(folder.clone()));
            view.outside.pick = Rc::new(move |_| Task::ready(Ok(Some(allowed.clone()))));
        });
        let act = ShellAction::Connectors;
        for manifest in spiral_core::connectors::manifests() {
            let (name, id) = (manifest.name.as_str(), manifest.id.as_str());
            let name: &'static str = name.to_string().leak();
            open_tab(&view, SettingsTab::Connectors, cx);
            view.update(cx, |view, cx| {
                for group in spiral_core::connectors::page::sections(
                    &Default::default(),
                    Default::default(),
                    "",
                    &Default::default(),
                ) {
                    let open = spiral_core::connectors::page::Fold::Open;
                    view.connectors.folds.insert(group.title, open);
                }
                cx.notify();
            });
            cx.run_until_parked();
            hovers(
                cx,
                &format!("connect-tip-{name}"),
                &format!("Connect {name}"),
            );
            // Twice over: the second time is the reconnect.
            for _ in 0..2 {
                tab_to(&view, cx, act(Act::Connect(name)));
                cx.simulate_keystrokes("enter");
                cx.run_until_parked();
                let fields = view.read_with(cx, |view, _| {
                    let sheet = view.connectors.sheet.as_ref();
                    sheet.map(|sheet| (sheet.step == sheet::Step::Ready, sheet.fields()))
                });
                let Some((signs_in, mut fields)) = fields else {
                    panic!("{name} opens no sheet");
                };
                let local = manifest.auth().is_some_and(|auth| auth.flow == Flow::Local);
                if local {
                    tab_to(&view, cx, act(Act::Sheet(Does::Authorize)));
                } else if signs_in {
                    // Tab asks for a key in place of signing in.
                    cx.simulate_keystrokes("tab");
                    fields = view.read_with(cx, |view, _| {
                        view.connectors
                            .sheet
                            .as_ref()
                            .map_or_else(Vec::new, |s| s.fields())
                    });
                }
                for field in fields {
                    tab_to_field(&view, cx, field);
                    cx.simulate_input(match field {
                        Field::Host if id == "jira" => "acme.atlassian.net",
                        Field::Host => "api.example.com",
                        Field::Account => "ada@example.com",
                        Field::Key => "s3cretkey",
                    });
                }
                cx.simulate_keystrokes("enter");
                cx.run_until_parked();
                view.read_with(cx, |view, _| {
                    assert!(view.connectors.connections.contains_key(id), "{name}");
                });
                hovers(
                    cx,
                    "connect-sheet-reach-tip-0",
                    "Choose which projects may use it",
                );
                tab_to(&view, cx, act(Act::Sheet(Does::Reach)));
                cx.simulate_keystrokes("enter");
                view.read_with(cx, |view, _| {
                    let reach = view.connectors.connections.get(id).map(|one| &one.reach);
                    assert!(matches!(reach, Some(Reach::Projects(_))), "{name}");
                });
                hovers(
                    cx,
                    "connect-sheet-button-0",
                    "Take the key and the grant away",
                );
                tab_to(&view, cx, act(Act::Sheet(Does::Disconnect)));
                cx.simulate_keystrokes("enter");
                cx.run_until_parked();
                view.read_with(cx, |view, _| {
                    assert!(view.connectors.connections.is_empty(), "{name}");
                });
                assert_eq!(vault.get(id).map(|key| key.is_some()), Ok(false), "{name}");
            }
        }
        // With no project there is nothing to narrow to, and no link for it.
        view.update(cx, |view, _| view.outside.folder = Rc::new(|_| None));
        view.update_in(cx, |view, window, cx| {
            view.show(SettingsTab::Connectors, cx);
            connect(view, "GitHub", window, cx);
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("connect-sheet-reach-tip-0").is_none());
        let _ = std::fs::remove_dir_all(home);
    }

    /// Matrix SF3, SF5, SF7, SF26 and SF30: what the pages and the GitHub
    /// sheet say on hover, on a failure and with nothing to show.
    #[gpui::test]
    fn the_listed_pages_and_the_github_sheet_say_tips_errors_and_empties(cx: &mut TestAppContext) {
        let (view, _, cx) = window(cx);
        let home = view.read_with(cx, |view, _| view.outside.connector.home().to_path_buf());
        let project = home.join("project");
        assert!(std::fs::create_dir_all(project.join("AGENTS.md")).is_ok());
        let folder = project.clone();
        view.update(cx, |view, _| {
            view.outside.folder = Rc::new(move |_| Some(folder.clone()));
            view.outside.edit = Rc::new(|_| Ok(()));
        });
        // Knowledge: nothing yet, then a file that cannot be made, then one.
        open_tab(&view, SettingsTab::Knowledge, cx);
        assert!(cx.debug_bounds("listed-none").is_some());
        hovers(cx, "listed-add-1", "Make AGENTS.md in the project's folder");
        cx.simulate_keystrokes("tab enter");
        cx.run_until_parked();
        assert_eq!(said(&view, cx).as_deref(), Some("The file did not open"));
        assert!(std::fs::remove_dir(project.join("AGENTS.md")).is_ok());
        view.update(cx, |view, _| view.toast = None);
        open_tab(&view, SettingsTab::Knowledge, cx);
        cx.simulate_keystrokes("tab enter");
        cx.run_until_parked();
        assert_eq!(said(&view, cx), None);
        open_tab(&view, SettingsTab::Knowledge, cx);
        hovers(cx, "listed-edit-0", "Open this file in your editor");
        // Profiles: the Edit tip, a file that does not read, and no rows.
        open_tab(&view, SettingsTab::Profiles, cx);
        view.update(cx, |view, cx| {
            let claude = listed::drawn();
            view.listed = claude;
            cx.notify();
        });
        cx.run_until_parked();
        hovers(cx, "listed-edit-0", "Open agents.toml in your editor");
        view.update(cx, |view, cx| {
            view.listed = Default::default();
            cx.notify();
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("listed-none").is_some());
        assert!(std::fs::write(home.join("agents.toml"), "not toml [").is_ok());
        open_tab(&view, SettingsTab::Profiles, cx);
        let why = view.read_with(cx, |view, _| view.listed.error.clone());
        let why: &'static str = format!("listed: {}", why.unwrap_or_default()).leak();
        assert!(cx.debug_bounds(why).is_some(), "{why}");
        // Privacy is words alone: they are there.
        open_tab(&view, SettingsTab::Privacy, cx);
        assert!(cx
            .debug_bounds("listed: A crash writes a report to the crashes folder in Spiral's home, on this computer only.")
            .is_some());
        // The sheet: each button and the field say what they do, and Enter on
        // the empty field is refused with the reason.
        open_tab(&view, SettingsTab::Connectors, cx);
        view.update_in(cx, |view, window, cx| connect(view, "GitHub", window, cx));
        cx.run_until_parked();
        let said_of = |does| match does {
            Does::Close => "Close the sheet (esc)",
            Does::Authorize => "Sign in, or allow it",
            Does::MakeKey => "Open the page where a key is made",
            Does::UseToken => "Write a key in place of signing in (Tab)",
            Does::SaveToken => "Check the key and keep it (Enter)",
            Does::Disconnect => "Take the key and the grant away",
            Does::Reach => "Choose which projects may use it",
        };
        for round in 0..2 {
            let buttons = view.read_with(cx, |view, _| {
                let sheet = view.connectors.sheet.as_ref();
                sheet.map_or_else(Vec::new, |sheet| sheet.buttons())
            });
            assert!(!buttons.is_empty());
            for (at, (_, does)) in buttons.into_iter().enumerate() {
                hovers(cx, &format!("connect-sheet-button-{at}"), said_of(does));
            }
            if round == 0 {
                cx.simulate_keystrokes("tab");
                cx.run_until_parked();
            }
        }
        let key = format!("connect-sheet-tip-{}", Field::Key.at());
        hovers(cx, &key, "Write or paste it; Enter connects");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert!(matches!(step(view), Some(sheet::Step::Refused(_))));
            assert!(view.connectors.connections.is_empty());
        });
        let _ = std::fs::remove_dir_all(home);
    }

    /// Tab until the sheet is writing into `field`.
    fn tab_to_field(view: &gpui::Entity<SettingsWindow>, cx: &mut VisualTestContext, field: Field) {
        for _ in 0..12 {
            let on = view.read_with(cx, |view, _| view.typing);
            if on == Some(Search::Sheet(field)) {
                return;
            }
            cx.simulate_keystrokes("tab");
        }
        panic!("Tab never writes into {field:?}");
    }

    /// Matrix SI155, SI179, SI181, SI184, SI165 and SI166: what each switch and
    /// key field of the agent page says, and what an empty key field shows.
    #[gpui::test]
    fn the_agent_page_says_each_control_and_an_empty_key(cx: &mut TestAppContext) {
        let (view, _, cx) = window(cx);
        open_tab(&view, SettingsTab::SpiralAgent, cx);
        for (part, tip) in [
            ("hints", "The hints and the placeholder of the prompt bar"),
            ("tips", "The keys a new conversation tells about"),
            ("changelog", "The latest updates card of a new conversation"),
            (
                "submission",
                "Press to change what a prompt does during a reply",
            ),
        ] {
            hovers(cx, &format!("tipped-setting-{part}"), tip);
        }
        for at in 0..2 {
            let empty: &'static str = format!("key-empty-{at}").leak();
            assert!(cx.debug_bounds(empty).is_some(), "{empty}");
            hovers(
                cx,
                &format!("key-tip-{at}"),
                "Write or paste the key; Enter saves it",
            );
            hovers(
                cx,
                &format!("key-save-{at}"),
                "Keep the key in the keychain",
            );
        }
        // Enter on an empty field keeps nothing, and says why.
        tab_to(
            &view,
            cx,
            ShellAction::Key(provider_keys::Act::Save(provider_keys::Provider::Anthropic)),
        );
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert_eq!(view.saved.0, [false, false]);
            assert!(
                view.toast.is_some() || view.saved.1.is_some(),
                "nothing is said"
            );
        });
    }
}
