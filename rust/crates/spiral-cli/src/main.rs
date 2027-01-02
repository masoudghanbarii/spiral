//! `spiral` - the CLI binary of the spiral cargo workspace (ADR-0001 D2).
//!
//! `spiral serve` runs the loopback lifecycle dashboard (same flags and
//! env overrides as the former `spiral-dashboard` binary). `spiral
//! factory check` validates the factory definition of a checkout. `spiral
//! score` prints the run scorecards (ADR-0001 F7). `spiral metrics`
//! prints the fleet metrics (ADR-0001 D8.2). `spiral run` is the
//! reactor loop (ADR-0001 D5, issue #26). `spiral analyze` is the engine
//! analysis command (ADR-0001 D8, issue #37). `spiral ci` is the CI
//! pipeline optimizer's plan and post-merge manifest validation
//! (issue #118). `spiral experiment list`
//! prints the experiment ledger (ADR-0001 D8 H3, issue #38). `spiral
//! automation` is the declarative automation lifecycle (issue #101).
//! `spiral verify quality` is the ratcheting code-quality budget
//! (issue #116). `spiral template` / `spiral workspace init` are the
//! workspace template registry and initialization (issue #128).
//! `spiral help` prints the grouped command listing (issue #236); a
//! dispatcher-level failure (unknown or missing subcommand) prints one
//! structured JSON error line on stderr and exits 2 - never the help text.

use spiral_cli::agents;
use spiral_cli::analyze;
use spiral_cli::assignment;
use spiral_cli::automation;
use spiral_cli::batch;
use spiral_cli::canon;
use spiral_cli::ci;
use spiral_cli::connect;
use spiral_cli::credproxy;
use spiral_cli::dora;
use spiral_cli::experiment;
use spiral_cli::factory;
use spiral_cli::gate;
use spiral_cli::governance;
use spiral_cli::help;
use spiral_cli::holds;
use spiral_cli::hooks;
use spiral_cli::ingest;
use spiral_cli::intake;
use spiral_cli::maintain;
use spiral_cli::metrics;
use spiral_cli::migrate;
use spiral_cli::models;
use spiral_cli::observe;
use spiral_cli::outbox;
use spiral_cli::owner;
use spiral_cli::pr;
use spiral_cli::release_check;
use spiral_cli::report;
use spiral_cli::retry as retry_mod;
use spiral_cli::run;
use spiral_cli::scanner;
use spiral_cli::score;
use spiral_cli::serve::{self, Options};
use spiral_cli::stage;
use spiral_cli::stage_index;
use spiral_cli::sync;
use spiral_cli::template;
use spiral_cli::triggers;
use spiral_cli::update;
use spiral_cli::verify;
use spiral_cli::worktree;

fn main() {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let var = |key| std::env::var(key).ok();
    if let Err(why) =
        spiral_store::trace::check_home(var("SPIRAL_HOME").as_deref(), var("HOME").as_deref())
    {
        eprintln!("spiral: {why}");
        std::process::exit(1);
    }
    // Before any command opens or locks the state root (issue #5254).
    if let Err(why) = spiral_store::state_root::check_env() {
        eprintln!("spiral: {why}");
        std::process::exit(1);
    }
    match argv.first().map(String::as_str) {
        Some("serve") => serve_cmd(&argv[1..]),
        Some("canon") => std::process::exit(canon::run(&argv[1..])),
        Some("ci") => std::process::exit(ci::run(&argv[1..])),
        Some("mcp") => std::process::exit(spiral_cli::mcp_server::run(&argv[1..])),
        Some("assignment") => std::process::exit(assignment::run(&argv[1..])),
        Some("batch") => std::process::exit(batch::run(&argv[1..])),
        Some("automation") => std::process::exit(automation::run(&argv[1..])),
        Some("agents") => std::process::exit(agents::run(&argv[1..])),
        Some("connect") => std::process::exit(connect::run(&argv[1..])),
        Some("credproxy") => std::process::exit(credproxy::run(&argv[1..])),
        Some("ingest") => std::process::exit(ingest::run(&argv[1..])),
        Some("maintain") => std::process::exit(maintain::run(&argv[1..])),
        Some("intake") => std::process::exit(intake::run(&argv[1..])),
        Some("report") => std::process::exit(report::run(&argv[1..])),
        Some("factory") => std::process::exit(factory::run(&argv[1..])),
        Some("gate") => std::process::exit(gate::run(&argv[1..])),
        Some("governance") => std::process::exit(governance::run(&argv[1..])),
        Some("holds") => std::process::exit(holds::run(&argv[1..])),
        Some("hooks") => std::process::exit(hooks::run(&argv[1..])),
        Some("run") => std::process::exit(run::run(&argv[1..])),
        Some("needs-you") => std::process::exit(spiral_cli::needs_you::run(&argv[1..])),
        Some("retry") => {
            std::process::exit(retry_mod::run_with(std::path::Path::new("."), &argv[1..]))
        }
        Some("analyze") => std::process::exit(analyze::run(&argv[1..])),
        Some("experiment") => std::process::exit(experiment::run(&argv[1..])),
        Some("release-check") => std::process::exit(release_check::run(&argv[1..])),
        Some("score") => std::process::exit(score::run(&argv[1..])),
        Some("classify") => std::process::exit(spiral_cli::classify::run(&argv[1..])),
        Some("stage") => std::process::exit(stage::run(&argv[1..])),
        Some("stage-index") => std::process::exit(stage_index::run(&argv[1..])),
        Some("sync") => std::process::exit(sync::run(&argv[1..])),
        Some("triggers") => std::process::exit(triggers::run(&argv[1..])),
        Some("metrics") => std::process::exit(metrics::run(&argv[1..])),
        Some("dora") => std::process::exit(dora::run(&argv[1..])),
        Some("models") => std::process::exit(models::run(&argv[1..])),
        Some("migrate") => std::process::exit(migrate::run(&argv[1..])),
        Some("owner") => std::process::exit(owner::run(&argv[1..])),
        Some("outbox") => std::process::exit(outbox::run(&argv[1..])),
        Some("pr") => std::process::exit(pr::run(&argv[1..])),
        Some("template") => std::process::exit(template::run(&argv[1..])),
        Some("workspace") => std::process::exit(template::run_workspace(&argv[1..])),
        Some("worktree") => std::process::exit(worktree::run(&argv[1..])),
        Some("verify") => std::process::exit(verify::run(&argv[1..])),
        Some("scanner") => std::process::exit(scanner::run(&argv[1..])),
        Some("update") => std::process::exit(update::run(&argv[1..])),
        Some("--version") | Some("-V") => println!("{}", update::version_string()),
        // Grouped help (issue #236): the listing renders under category
        // headings; `help <subcommand>` prints one command's entry.
        Some("--help") | Some("-h") => print!("{}", help::render()),
        Some("help") => match argv.get(1).map(String::as_str) {
            None => print!("{}", help::render()),
            Some(name) => match help::render_command(name) {
                Some(text) => print!("{}", text),
                None => help::fail(
                    help::UNKNOWN_SUBCOMMAND,
                    &format!("spiral: no such subcommand: {}", name),
                    &[("subcommand", name)],
                ),
            },
        },
        Some(other) => {
            // Structured error edge (issue #236): one JSON line on stderr
            // - code, message, context - and exit 2. Never the help text.
            help::fail(
                help::UNKNOWN_SUBCOMMAND,
                &format!("spiral: unrecognized subcommand: {}", other),
                &[("subcommand", other)],
            )
        }
        None => help::fail(
            help::MISSING_SUBCOMMAND,
            "spiral: expected a subcommand",
            &[],
        ),
    }
}

fn serve_cmd(flags: &[String]) {
    let options: Options = match serve::load_options_from_env(flags) {
        Ok(o) => o,
        Err(e) if e == "__usage__" => {
            print!("{}", serve::USAGE);
            std::process::exit(0);
        }
        Err(e) => {
            // argparse error parity (unrecognized flags / bad --port): exit 2
            eprint!("{}", e);
            std::process::exit(2);
        }
    };

    // bind/port copied first: `new` takes ownership of the options (Python
    // mutates its own copy too)
    let bind = options.bind.clone();
    let port = options.port;
    let observability = options.observability.clone();
    let home = serve::resolve_home(&options).to_path_buf();
    let factory_root = options.factory_root_path();
    // One dashboard per data folder (issue #5304), held until the process
    // ends: a second one would take work the first one already has.
    let _owner = match spiral_store::owner_lock::claim(&home, "serve") {
        Ok(owner) => owner,
        Err(why) => {
            eprintln!("spiral serve: {why}");
            std::process::exit(1);
        }
    };
    // The trace store's initialization (issue #3913): pending schema
    // migrations run once, before the dashboard's first read. Fail-open:
    // the reads tolerate legacy shapes (the serde defaults), so a store
    // problem here is a loud line, never a hard stop - the next start
    // retries.
    match spiral_store::migrate::initialize(&home) {
        Ok(report) => {
            for step in &report.applied {
                eprintln!(
                    "spiral serve: trace store migrated {} -> {} ({}): {} span(s), \
                     {} line(s) changed",
                    step.from, step.to, step.name, step.report.spans, step.report.changed
                );
            }
        }
        Err(e) => {
            eprintln!("spiral serve: trace store initialization failed (continuing): {e}");
        }
    }
    let httpd = match serve::AgentDashboard::new(&bind, port, options) {
        Ok(h) => h,
        Err(e) => {
            // User-facing failure copy (issue #5246), not the agent failure log
            // stream. Log copy goes through e.failure_log_metadata().
            eprintln!("{}", e.message());
            std::process::exit(e.exit_code());
        }
    };

    let port = httpd.local_port();
    println!("spiral serve: http://127.0.0.1:{}/  (loopback only)", port);
    // The client state warning (issue #1644): a legacy or unavailable
    // client is loud at startup, never silent.
    if let Some(warning) = spiral_cli::client_bundle::startup_warning(&httpd.client) {
        eprintln!("{}", warning);
    }
    // The routable LAN advertisement (issue #1839): the host other
    // devices could reach this dashboard at, selected by the
    // lan_endpoint rules (routable-first, link-local filtered, explicit
    // binds verbatim). Purely informational - the server still binds
    // loopback only and refuses foreign binds.
    let enumerator = spiral_cli::lan_endpoint::SystemEnumerator;
    if let Some(endpoint) = spiral_cli::lan_endpoint::advertised_endpoint(&bind, &enumerator) {
        let label = spiral_cli::lan_endpoint::endpoint_label(&endpoint);
        println!("spiral serve: LAN advertisement: {label}");
        if endpoint.kind == spiral_cli::lan_endpoint::EndpointKind::LinkLocalFallback {
            eprintln!(
                "spiral serve: warning: no routable address found; advertising link-local \
                 {label} - other devices may not be able to reach it"
            );
        }
    }
    // The observability fan-out (issue #209): off without a catalog,
    // loud about a broken one, the sampler detached behind the
    // serve_forever loop below.
    println!(
        "spiral serve: {}",
        observe::boot_observability(
            &home,
            (!observability.is_empty()).then_some(observability.as_str())
        )
    );
    // SIGINT terminates the process (Python caught KeyboardInterrupt to close
    // the socket politely); the ephemeral listener needs no cleanup here.
    // The attention-event watcher (issue #298) rides beside the serve
    // loop: one thread that poll-walks the trace store, keeps the
    // notifications log warm and, opt-in only, sends the desktop
    // popups. Its errors answer as empty ticks; the loop never stops
    // the server.
    let watcher_home = home.clone();
    std::thread::Builder::new()
        .name("notifications".into())
        .spawn(move || spiral_cli::notify::watch(watcher_home, factory_root))
        .expect("the notifications watcher thread spawns");
    httpd.serve_forever();
}
