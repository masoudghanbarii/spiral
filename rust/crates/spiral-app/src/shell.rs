//! spiral-app::shell — the eframe `App` that couples the pure
//! `spiral_core::app` state to the world. `eframe::App::logic` runs once
//! per pass (and while the window is hidden): it sends one `Msg::Tick`
//! with the wall clock, applies the reader thread's answers and forwards
//! the effects those responses release to the reader thread. The paint
//! pass applies the selection messages `ui::paint` produces. The window
//! thread never touches the trace store itself (ADR-0001 D15).

use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use egui::{OpenUrl, ViewportBuilder};

use spiral_core::app::{update, AppState, Effect, Msg};

use crate::theme;
use crate::ui;
use crate::worker;

/// How often the shell asks for another pass, so ticks keep flowing and
/// the loads they release reach the reader thread at most every
/// [`spiral_core::app::LOAD_INTERVAL_SECONDS`].
const REPAINT_AFTER: Duration = Duration::from_millis(500);

/// The window the app opens with: title and size, and — when it decodes —
/// the design-system app icon as the viewport icon (issue #228). eframe
/// stamps that icon on the running process's macOS Dock tile; without it
/// the dock logo "weirdly changes" to eframe's default egui icon the
/// moment the window opens, away from the bundled spiral the app shows
/// while it is closed.
fn window() -> ViewportBuilder {
    let viewport = ViewportBuilder::default()
        .with_title("Spiral")
        .with_inner_size(egui::vec2(1280.0, 800.0));
    match crate::app_icon::icon() {
        Some(icon) => viewport.with_icon(icon),
        None => viewport,
    }
}

/// The running app: the pure state plus the two channel ends to the
/// reader thread. There is exactly one per process.
struct Shell {
    /// The pure state; only this thread mutates it.
    state: AppState,
    /// The effects the core asks for, sent to the reader thread.
    effects: Sender<Effect>,
    /// The reader thread's answers.
    msgs: Receiver<Msg>,
    /// The app's home ($SPIRAL_HOME, on macOS the default
    /// `~/Library/Application Support/spiral`, elsewhere `~/.spiral`):
    /// the settings file lives here (issue #50) — the one file
    /// onboarding ever writes, written on this thread so the reader
    /// stays read-only (ADR-0001 D15).
    home: PathBuf,
    /// The IPC token for this session (issue #362). Every message sent to
    /// the backend must carry this; messages without it are rejected.
    ipc_token: u64,
}

/// Open the window: run the [`Shell`] until it is closed.
pub fn run() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: window(),
        ..Default::default()
    };
    eframe::run_native(
        "Spiral",
        options,
        Box::new(|cc| {
            // Dark theme, whatever the operating system's taste.
            cc.egui_ctx.set_theme(egui::ThemePreference::Dark);
            // The design-system theme (issue #47): fonts, surfaces,
            // tokens — applied once, right here, at startup.
            theme::apply(&cc.egui_ctx);
            Ok(Box::new(Shell::new()))
        }),
    )
}

impl Shell {
    /// The initial state plus the reader thread holding the other ends of
    /// both channels. The thread reads the store home (`$SPIRAL_HOME`, on
    /// macOS the default `~/Library/Application Support/spiral`,
    /// elsewhere `~/.spiral`); when it dies — it should not — the app
    /// keeps running, it just stops refreshing. The settings file is read
    /// here, once, before anything paints: `Msg::SettingsLoaded` decides
    /// through the fold whether a first launch opens on onboarding
    /// (issue #50) and asks for the shells read right away.
    fn new() -> Shell {
        let (effects, effects_rx) = mpsc::channel();
        let (msgs_tx, msgs) = mpsc::channel();
        let home = spiral_store::trace::spiral_home();

        // The guarded store initialization (issue #290): where a store
        // home already stands, open it and run the schema migrations
        // under startup recovery — a stale schema (a home an older
        // build wrote) is classified, backed up and rebuilt exactly
        // once, so the window opens where the bare open would leave a
        // crash. A first launch with no home yet skips the guard
        // entirely: the app must not create anything in `$SPIRAL_HOME`
        // as a side effect of merely starting, and the reader thread's
        // `open_if_present` below reads an absent traces/ as an empty
        // fleet. A failure here is logged, never a crash: the reader
        // thread answers an unreadable store with what it can read.
        if home.join("traces").exists() {
            match spiral_store::startup_recovery::guarded_open(&home) {
                Ok(startup) => {
                    if let Some(report) = startup.recovered {
                        eprintln!(
                            "spiral: store schema recovered; the old home is at {}; salvaged {} items",
                            report.backup.display(),
                            report.salvaged.len()
                        );
                    }
                }
                Err(e) => eprintln!("spiral: store unavailable at startup: {e}"),
            }
        }

        // Initialize the IPC token for this session (issue #362).
        crate::ipc_validator::init_token();
        let ipc_token = crate::ipc_validator::token();

        let reader_home = home.clone();
        std::thread::Builder::new()
            .name("spiral-app:store-reader".into())
            .spawn(move || worker::run(reader_home, effects_rx, msgs_tx))
            .expect("could not spawn the trace-store reader thread");

        // The boot message goes through the same fold every reader answer
        // takes: the state starts decided, not defaulted-then-fixed.
        let mut state = AppState::default();
        let boot_effects = update(
            &mut state,
            Msg::SettingsLoaded(crate::settings::load(&home)),
        );
        // The fold's asks (LoadShells and ScanProjects on a first launch)
        // go to the reader thread as if the paint had asked.
        for effect in boot_effects {
            let _ = effects.send(effect);
        }

        Shell {
            state,
            effects,
            msgs,
            home,
            ipc_token,
        }
    }

    /// Send one effect to the reader thread. A closed channel (thread
    /// gone) is not an error for the UI; it just has nothing to run.
    /// Every effect is sent with the IPC token (issue #362); the receiver
    /// must validate it before executing.
    fn request(&self, effect: Effect) {
        // The session token is checked against the live one before the
        // effect goes out (issue #362): an effect carrying a stale or
        // missing token never reaches the reader thread.
        if !crate::ipc_validator::validate(self.ipc_token) {
            eprintln!("spiral: dropping an effect with a stale IPC token");
            return;
        }
        let _ = self.effects.send(effect);
    }

    /// Carry one effect out ([A5], issue #31): opening a URL belongs to
    /// the window — the context hands it to the operating system's
    /// browser, no thread and no gh call; writing the settings file
    /// belongs here too (issue #50) — one small write on the window
    /// thread, the reader never touching a file it opens; while
    /// everything else goes to the reader thread (load reads on it,
    /// human actions through its gh client).
    fn carry(&mut self, effect: Effect, ctx: &egui::Context) {
        match effect {
            Effect::OpenUrl(url) => ctx.open_url(OpenUrl::new_tab(url)),
            Effect::SaveSettings(settings) => {
                // A failed write (a full disk, a read-only home) is not a
                // crash: the flow stays gone and the operator's choices
                // ride again on the next completion.
                let _ = crate::settings::save(&self.home, &settings);
            }
            effect => self.request(effect),
        }
    }

    /// Apply every answer the reader thread has queued so far, in arrival
    /// order, and return the effects those answers released.
    fn drain_msgs(&mut self) -> Vec<Effect> {
        let mut released = Vec::new();
        while let Ok(msg) = self.msgs.try_recv() {
            for effect in update(&mut self.state, msg) {
                released.push(effect);
            }
        }
        released
    }
}

impl eframe::App for Shell {
    /// The bookkeeping pass: one tick, the reader thread's answers, the
    /// new effects they release to the reader thread. No painting here.
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        for effect in update(&mut self.state, Msg::Tick(now_secs())) {
            self.carry(effect, ctx);
        }
        for effect in self.drain_msgs() {
            self.carry(effect, ctx);
        }
        ctx.request_repaint_after(REPAINT_AFTER);
    }

    /// The paint pass: paint the state, forward the messages the paint
    /// produced (a row click selects an item; the inspector's Close
    /// button clears the selection) and run the effects they returned.
    /// Before anything paints, the theme draws the keyboard-focus glow
    /// ([`theme::paint_focus_ring`], issue #47), the one paint the shell
    /// does outside the screens.
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        theme::paint_focus_ring(ui.ctx());
        for msg in ui::paint(&self.state, ui) {
            for effect in update(&mut self.state, msg) {
                self.carry(effect, ui.ctx());
            }
        }
    }
}

/// The current unix time in whole seconds — the one clock read in this
/// crate, and the only time the core ever receives. A clock before the
/// epoch reads as `0` instead of panicking.
fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A shell wired to a channel pair the test owns, holding the given
    /// IPC token. The home path is never touched by [`Shell::request`].
    fn shell_with_token(token: u64) -> (Shell, Receiver<Effect>) {
        let (effects, effects_rx) = mpsc::channel();
        let (_msgs_tx, msgs) = mpsc::channel();
        let shell = Shell {
            state: AppState::default(),
            effects,
            msgs,
            home: PathBuf::from("/nonexistent"),
            ipc_token: token,
        };
        (shell, effects_rx)
    }

    #[test]
    fn an_effect_from_an_unvalidated_sender_never_reaches_the_reader() {
        // The live token is per-process and never 0 (issue #362); a
        // shell holding 0 is exactly the unvalidated sender the gate
        // exists for. init_token is first-call-wins, so calling it here
        // only guarantees the live token is already set — the token 0
        // can never match it.
        crate::ipc_validator::init_token();
        let (shell, effects_rx) = shell_with_token(0);
        shell.request(Effect::LoadItems(1));
        assert!(
            effects_rx.try_recv().is_err(),
            "an effect without the session token must be dropped"
        );
    }

    #[test]
    fn the_session_token_carries_the_effect_through_the_gate() {
        crate::ipc_validator::init_token();
        let (shell, effects_rx) = shell_with_token(crate::ipc_validator::token());
        shell.request(Effect::LoadItems(7));
        assert_eq!(
            effects_rx.try_recv(),
            Ok(Effect::LoadItems(7)),
            "the gate lets a validated sender through"
        );
    }
}
