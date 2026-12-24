//! Compares a rendered snapshot with the approved baseline.
//! Usage: snapshot_diff <actual.png> <baseline.png> [max-percent]
//! Exits 1 when the differing-pixel percentage exceeds the threshold (default 0.5).

use std::error::Error;

fn main() -> Result<(), Box<dyn Error>> {
    let mut args = std::env::args().skip(1);
    let actual_path = args
        .next()
        .ok_or_else(|| std::io::Error::other("actual png"))?;
    let baseline_path = args
        .next()
        .ok_or_else(|| std::io::Error::other("baseline png"))?;
    let max: f64 = match args.next() {
        Some(value) => value.parse()?,
        None => 0.5,
    };

    let actual = image::open(&actual_path)?.to_rgba8();
    let baseline = image::open(&baseline_path)?.to_rgba8();
    if actual.dimensions() != baseline.dimensions() {
        eprintln!(
            "size differs: actual {:?} vs baseline {:?}",
            actual.dimensions(),
            baseline.dimensions()
        );
        std::process::exit(1);
    }

    let total = (actual.width() * actual.height()) as f64;
    let mut differing = 0u64;
    for (a, b) in actual.pixels().zip(baseline.pixels()) {
        if a.0 != b.0 {
            differing += 1;
        }
    }
    let pct = differing as f64 * 100.0 / total;
    println!("{differing} differing pixels ({pct:.3}%), max {max:.3}%");
    if pct > max {
        eprintln!("snapshot diff above threshold");
        std::process::exit(1);
    }
    Ok(())
}
