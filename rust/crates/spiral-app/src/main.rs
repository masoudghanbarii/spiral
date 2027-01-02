//! The `spiral-app` binary (ADR-0001 A1): the Spiral window over the pure
//! app state. Run with `cargo run -p spiral-app`. `--gallery` opens the
//! component kit's gallery window instead (issue #48). `--self-check`
//! paints one frame without a window and prints the version: the installer
//! and the release build run it before they trust a bundle.

fn main() -> eframe::Result {
    if std::env::args().any(|argument| argument == "--self-check") {
        match spiral_app::self_check() {
            Ok(()) => println!("{}", spiral_app::VERSION),
            Err(reason) => {
                eprintln!("spiral-app: self-check failed: {reason}");
                std::process::exit(1);
            }
        }
        return Ok(());
    }
    if let Err(why) = spiral_store::state_root::check_env() {
        eprintln!("spiral-app: {why}");
        std::process::exit(1);
    }
    spiral_store::crash::install(
        "spiral-app",
        spiral_app::VERSION,
        spiral_store::trace::spiral_home(),
    );
    if std::env::args().any(|argument| argument == "--gallery") {
        return spiral_app::components::gallery::run_gallery();
    }
    spiral_app::run()
}
