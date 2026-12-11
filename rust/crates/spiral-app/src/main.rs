//! The `spiral-app` binary (ADR-0001 A1): the Spiral window over the pure
//! app state. Run with `cargo run -p spiral-app`. `--gallery` opens the
//! component kit's gallery window instead (issue #48).

fn main() -> eframe::Result {
    if std::env::args().any(|argument| argument == "--gallery") {
        return spiral_app::components::gallery::run_gallery();
    }
    spiral_app::run()
}
