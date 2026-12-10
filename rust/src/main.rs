//! spiral-dashboard binary — Rust port of `scripts/agent_dashboard.py` main().
//!
//! CLI flags > env overrides > defaults (same flags and env names); foreign
//! binds refuse with exit 2; bind OSErrors exit 1 like the Python traceback.

use spiral_dashboard::server::{self, Options, StartError};

fn main() {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let options: Options = match server::load_options_from_env(&argv) {
        Ok(o) => o,
        Err(e) if e == "__usage__" => {
            print!("{}", server::USAGE);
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
    let httpd = match server::AgentDashboard::new(&bind, port, options) {
        Ok(h) => h,
        Err(StartError::ForeignBind(host)) => {
            eprint!("{}", server::refusal_message(&host));
            std::process::exit(2);
        }
        Err(StartError::OSError(msg)) => {
            eprintln!("agent_dashboard: OSError: {}", msg);
            std::process::exit(1);
        }
    };

    let port = httpd.local_port();
    println!(
        "agent_dashboard: http://127.0.0.1:{}/  (loopback only)",
        port
    );
    // SIGINT terminates the process (Python caught KeyboardInterrupt to close
    // the socket politely); the ephemeral listener needs no cleanup here.
    httpd.serve_forever();
}
