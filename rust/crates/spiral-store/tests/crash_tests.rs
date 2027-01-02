//! `spiral_store::crash`: a panic leaves one readable report, and old
//! reports do not pile up. One test, since the panic hook is process-wide.

use std::fs;

#[test]
fn a_panic_leaves_a_report_and_old_ones_are_pruned() -> std::io::Result<()> {
    let home = std::env::temp_dir().join(format!("spiral-crash-{}", std::process::id()));
    let dir = home.join("crashes");
    fs::create_dir_all(&dir)?;
    for n in 0..30 {
        fs::write(dir.join(format!("{n:015}-old-1.txt")), "old")?;
    }
    fs::write(dir.join("notes.md"), "mine")?;

    std::panic::set_hook(Box::new(|_| {}));
    spiral_store::crash::install("spiral-test", "1.2.3", home.clone());
    let _ = std::thread::Builder::new()
        .name("worker".into())
        .spawn(|| std::panic::panic_any("the reason"))?
        .join();
    let _ = std::panic::take_hook();

    let mut names: Vec<String> = fs::read_dir(&dir)?
        .filter_map(|entry| Some(entry.ok()?.file_name().to_string_lossy().into()))
        .collect();
    names.sort();
    assert!(names.contains(&"notes.md".to_string()), "other files stay");
    names.retain(|name| name.ends_with(".txt"));
    assert_eq!(names.len(), spiral_store::crash::KEEP);

    let newest = &names[names.len() - 1];
    assert!(newest.contains("spiral-test"), "newest: {newest}");
    let text = fs::read_to_string(dir.join(newest))?;
    assert!(text.starts_with("spiral-test 1.2.3 ("), "{text}");
    assert!(text.contains("thread: worker"), "{text}");
    assert!(text.contains("the reason"), "{text}");
    assert!(text.contains("crash_tests.rs"), "{text}");
    fs::remove_dir_all(&home)
}
