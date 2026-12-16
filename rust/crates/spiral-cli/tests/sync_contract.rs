//! The `spiral sync` command's contract (issue #182): the migration
//! round-trip against a live checkout (the factory targets' bindings
//! scaffolded), the binding definition's one locked write (the
//! credential reference by key id; the service-actor registry), the
//! status projection, and a received event's batched enqueue — the
//! binary is `spiral`, the home under an isolated temp dir.

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

const FACTORY_TOML: &str = r#"schema = 1
trusted_authors = ["masoudghanbarii"]

[modes]
verify = "off"
release = "off"
rollback = "off"
improve = "off"
intake = "on"

[promotion]
after = 5

[budgets]
retries_per_item = 3
run_minutes = 60
runs_per_hour = 10

[models]
chain = ["test/model"]

[release]
quiet_minutes = 5

[watch]
minutes = 10

[improve]
max_open = 5
trial_items = 2

[frozen]
paths = ["scripts/ci.sh"]

[[target]]
repo = "octo/checkout"
default_branch = "master"
release = "tag"
cd = false
"#;

const INVARIANTS_TOML: &str = r#"schema = 1

[ceilings]
retries_per_item = 5
run_minutes = 90
runs_per_hour = 20
improve_max_open = 10

[frozen]
paths = ["scripts/ci.sh"]
"#;

fn temp_dir(label: &str) -> std::path::PathBuf {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    std::env::temp_dir().join(format!(
        "spiral-sync-cli-{}-{}-{label}",
        std::process::id() as u64,
        SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ))
}

/// A factory checkout: `factory/factory.toml` + `invariants.toml`.
fn make_factory_dir(dir: &Path) {
    fs::create_dir_all(dir.join("factory")).expect("factory dir");
    fs::write(dir.join("factory/factory.toml"), FACTORY_TOML).expect("factory.toml");
    fs::write(dir.join("factory/invariants.toml"), INVARIANTS_TOML).expect("invariants.toml");
}

fn spiral(home: &Path, workdir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_spiral"))
        .args(std::iter::once(&"sync").chain(args.iter()).copied())
        .current_dir(workdir)
        .env("SPIRAL_HOME", home)
        .env("HOME", home)
        .env_remove("ISSUE_AGENT_DIR")
        .output()
        .expect("spiral binary runs")
}

fn stdout_json(out: &Output) -> serde_json::Value {
    assert!(out.status.success(), "the call failed: {:?}", out);
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    serde_json::from_str(&text).expect("one JSON line on stdout")
}

#[test]
fn the_sync_command_manages_the_artifact_end_to_end() {
    let checkout = temp_dir("checkout");
    make_factory_dir(&checkout);
    let home = temp_dir("home");

    // A usage error is not a crash.
    let out = spiral(&home, &checkout, &["no-such-verb"]);
    assert_eq!(out.status.code(), Some(2));

    // Up: the artifact, the lock-order annotation, the factory target's
    // binding scaffolded with an empty credential reference.
    let out = spiral(&home, &checkout, &["up"]);
    let doc = stdout_json(&out);
    assert_eq!(doc["ok"], serde_json::json!(true));
    assert_eq!(doc["present"], serde_json::json!(true));
    assert_eq!(doc["lock_order"], serde_json::json!("binding-then-source"));
    assert_eq!(doc["scaffolded"], serde_json::json!(["octo/checkout"]));
    // The binding table: `owner__checkout` never a nested directory, the
    // trace store's own convention.
    assert!(home.join("sync/bindings.jsonl").is_file());
    assert!(home.join("sync/schema.json").is_file());
    // The status projection.
    let out = spiral(&home, &checkout, &["status"]);
    let doc = stdout_json(&out);
    assert_eq!(
        doc["bindings"][0]["repo"],
        serde_json::json!("octo/checkout")
    );
    assert_eq!(doc["bindings"][0]["credential"], serde_json::json!(""));
    assert_eq!(doc["sources"][0]["generation"], serde_json::json!(0));
    assert_eq!(doc["sources"][0]["depth"], serde_json::json!(0));

    // The binding definition: the credential reference (a key id, never
    // materialized) and the service-actor registry.
    let out = spiral(
        &home,
        &checkout,
        &[
            "binding",
            "octo/checkout",
            "--credential",
            "spiral-cred-9",
            "--actor",
            "octoapp[bot]",
        ],
    );
    let doc = stdout_json(&out);
    assert_eq!(doc["credential"], serde_json::json!("spiral-cred-9"));
    assert_eq!(doc["actors"], serde_json::json!(["octoapp[bot]"]));

    // The actor registry's projections: the filter everything reads.
    let out = spiral(
        &home,
        &checkout,
        &[
            "actors",
            "octo/checkout",
            "eligible",
            "--members",
            "octoapp[bot],peer,lanius",
        ],
    );
    let doc = stdout_json(&out);
    assert_eq!(doc["eligible"], serde_json::json!(["peer", "lanius"]));
    assert_eq!(doc["count"], serde_json::json!(2), "the actors never count");
    let out = spiral(
        &home,
        &checkout,
        &[
            "actors",
            "octo/checkout",
            "credential",
            "--members",
            "octoapp[bot]",
        ],
    );
    let doc = stdout_json(&out);
    assert_eq!(doc["ok"], serde_json::json!(false), "the actor is refused");
    assert!(
        out.status.success(),
        "the refusal is the answer, not a failure"
    );

    // One received event's batched enqueue through the binary.
    let out = spiral(
        &home,
        &checkout,
        &[
            "enqueue",
            "octo/checkout",
            "--delivery",
            "d-401",
            "--event",
            "push",
            "--head",
            "f1ce",
            "--body-file",
            &write_body(&checkout),
        ],
    );
    let doc = stdout_json(&out);
    assert_eq!(doc["enqueued"], serde_json::json!(1));
    assert_eq!(doc["first_seq"], serde_json::json!(0));
    // The record: the row durable, the cursor unmoved, the generation 0.
    let out = spiral(&home, &checkout, &["status", "octo/checkout"]);
    let doc = stdout_json(&out);
    assert_eq!(doc["sources"][0]["depth"], serde_json::json!(1));
    assert_eq!(doc["sources"][0]["cursor"], serde_json::json!(0));
    assert_eq!(doc["sources"][0]["generation"], serde_json::json!(0));
    assert_eq!(doc["sources"][0]["claim"], serde_json::json!(""));

    // The coalescing through the binary.
    let out = spiral(&home, &checkout, &["coalesce", "octo/checkout"]);
    let doc = stdout_json(&out);
    assert_eq!(
        doc["dropped"],
        serde_json::json!(0),
        "one head: nothing collapses"
    );

    // Down removes the artifact whole.
    let out = spiral(&home, &checkout, &["down"]);
    let doc = stdout_json(&out);
    assert_eq!(doc["existed"], serde_json::json!(true));
    let out = spiral(&home, &checkout, &["status"]);
    let doc = stdout_json(&out);
    assert_eq!(doc["present"], serde_json::json!(false));
    fs::remove_dir_all(&checkout).ok();
    fs::remove_dir_all(&home).ok();
}

fn write_body(dir: &Path) -> String {
    let path = dir.join("body.json");
    fs::write(&path, r#"{"after":"f1ce23","commits":[]}"#).expect("body");
    path.to_string_lossy().into_owned()
}
