//! spiral-app::shell — the eframe `App` that couples the pure
//! `spiral_core::app` state to the world. `eframe::App::logic` runs once
//! per pass (and while the window is hidden): it sends one `Msg::Tick`
//! with the wall clock, applies the reader thread's answers and forwards
//! the effects those responses release to the reader thread. The paint
//! pass applies the selection messages `ui::paint` produces. The window
//! thread never touches the trace store itself (ADR-0001 D15).

use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use egui::{OpenUrl, ViewportBuilder};

use spiral_core::app::{update, AppState, Effect, Msg};

use crate::startup;
use crate::theme;
use crate::ui;
use crate::worker;

/// How often the shell asks for another pass, so ticks keep flowing and
/// the loads they release reach the reader thread at most every
/// [`spiral_core::app::LOAD_INTERVAL_SECONDS`].
const REPAINT_AFTER: Duration = Duration::from_millis(500);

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
    /// Startup sequence and secret-store probe state (issue #5165). The
    /// window and fleet view never wait on it; probes run on workers.
    startup: startup::StartupController,
    window_marked: bool,
    first_paint_marked: bool,
}

/// Open the window: run the [`Shell`] until it is closed.
pub fn run() -> eframe::Result {
    let process_started = Instant::now();
    let options = eframe::NativeOptions {
        viewport: ViewportBuilder::default()
            .with_title("Spiral")
            .with_inner_size(egui::vec2(1280.0, 800.0)),
        ..Default::default()
    };
    eframe::run_native(
        "Spiral",
        options,
        Box::new(move |cc| {
            // Dark theme, whatever the operating system's taste.
            cc.egui_ctx.set_theme(egui::ThemePreference::Dark);
            // The design-system theme (issue #47): fonts, surfaces,
            // tokens — applied once, right here, at startup.
            theme::apply(&cc.egui_ctx);
            Ok(Box::new(Shell::new(process_started)))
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
    fn new(process_started: Instant) -> Shell {
        let (effects, effects_rx) = mpsc::channel();
        let (msgs_tx, msgs) = mpsc::channel();
        let home = spiral_store::trace::spiral_home();

        // Startup cleanup and the launch-loop check are local file ops;
        // NO secret access happens here — before window creation and
        // first paint (issue #5165). The probe starts from `ui` after
        // the first paint has completed, on background workers.
        let startup = startup::StartupController::boot(
            &home,
            process_started,
            startup::StartupConfig::from_env(),
            Arc::new(startup::SystemSecretBackend::default()),
            startup::DEFAULT_SECRET_KEYS
                .iter()
                .map(|k| (*k).to_owned())
                .collect(),
            Arc::new(startup::TraceSpanSink::new(&home)),
        );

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
            startup,
            window_marked: false,
            first_paint_marked: false,
        }
    }

    /// Send one effect to the reader thread. A closed channel (thread
    /// gone) is not an error for the UI; it just has nothing to run.
    fn request(&self, effect: Effect) {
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
        if !self.window_marked {
            self.window_marked = true;
            self.startup.on_window_created();
        }
        self.startup.poll();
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
        if let Some(diagnostic) = self.startup.diagnostic() {
            if startup::paint_diagnostic(ui, &diagnostic) {
                self.startup.retry_probe();
            }
        }
        for msg in ui::paint(&self.state, ui) {
            for effect in update(&mut self.state, msg) {
                self.carry(effect, ui.ctx());
            }
        }
        // ORDERING INVARIANT (#5165): window creation and first paint
        // complete before any secret-store access. The probe is kicked
        // off only here, after the fleet view has painted; the window
        // thread never awaits a secret worker.
        if !self.first_paint_marked {
            self.first_paint_marked = true;
            self.startup.on_first_paint();
        }
    }
}

impl Drop for Shell {
    fn drop(&mut self) {
        self.startup.mark_clean_exit();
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
