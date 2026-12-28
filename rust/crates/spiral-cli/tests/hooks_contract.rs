//! Webhook lifecycle contract tests (issue #108) - the edge at work, in
//! process: `sync_flow`'s plan/apply discipline against the
//! [`FakeGitHub`], the blocked/force fallback, the missing-configuration
//! refusal, the intake's best-effort delivery recording, and the
//! `/api/hooks` readiness endpoint over live loopback HTTP on an
//! ephemeral port. No test spawns a process or reaches the network
//! (ADR-0001 D2); no test observes a secret - the assertions grep
//! *against* the secret material instead.

use spiral_cli::hooks::{sync_flow, Outcome};
use spiral_cli::intake::{stream_loop, LoopHooks};
use spiral_cli::serve::{hooks_payload, AgentDashboard, Options};
use spiral_core::hooks::{apply_hook_created, encrypt_secret, provision_plan, HooksConfig};
use spiral_exec::github::{FakeGitHub, HookCall, RepoHook};
use spiral_exec::stream::{FakeEventSource, FakeEventSourceFactory};
use spiral_store::hooks::HookStore;
use spiral_store::trace::TraceStore;
use std::cell::RefCell;
use std::collections::HashMap;
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

static N: AtomicU64 = AtomicU64::new(0);

/// A unique temp path; cleaned up by each test's own remove_dir_all.
fn temp_dir(label: &str) -> PathBuf {
    let id = N.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "spiral-hooks-cli-{}-{label}-{id}",
        std::process::id() as u64 + id * 1_000_000,
    ));
    // The system uses process ids again: an old run may have left this one.
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

/// One fixed reading moment; every test takes its `now` from here.
const NOW: f64 = 1_765_000_000.0;

/// The relay configuration of the hooks tests: the url every hook
/// points at, and the at-rest key under which its secrets live.
const WEBHOOK_URL: &str = "https://relay.example/spiral-hook";
const SECRET_KEY: &str = "hooks-tests-at-rest-key-42";

/// The fresh signing secret a create call would derive (the flow's own
/// recipe) - the material no observation of this suite may contain.
fn fresh_signing_secret(repo: &str, now: f64) -> String {
    spiral_core::hooks::new_signing_secret(&format!("{SECRET_KEY}:{repo}"), now)
}

/// The hooks configuration the sync flow reads, as local.toml would
/// hand it over.
fn config() -> HooksConfig {
    HooksConfig {
        webhook_url: WEBHOOK_URL.to_string(),
        secret_key: SECRET_KEY.to_string(),
    }
}

/// Seed one provisioned hook (state `active`, hook id `hook_id`, no
/// claim) the manual way - the plan/apply pair under one transaction.
fn seed_active(store: &HookStore, repo: &str, hook_id: u64) {
    let cipher = encrypt_secret(SECRET_KEY, "seeded-at-rest-secret", 1).unwrap();
    store
        .with_ledger(|ledger| {
            provision_plan(ledger, repo, WEBHOOK_URL, "seed-workspace", "seed", NOW);
            let _ = apply_hook_created(ledger, repo, "seed", hook_id, cipher, NOW);
        })
        .unwrap();
}

/// The hooks ledger text under a temp home, as `hooks.json` stores it.
fn ledger_text(home: &std::path::Path) -> String {
    std::fs::read_to_string(home.join("hooks/hooks.json")).unwrap()
}

// ---------------------------------------------------------------------------
// The sync flow: create, share, adopt
// ---------------------------------------------------------------------------

#[test]
fn sync_creates_a_fresh_hook_and_keeps_the_secret_out_of_everywhere() {
    let home = temp_dir("create");
    let store = HookStore::open(&home).unwrap();
    let gh = FakeGitHub::new();

    let outcome = sync_flow(&store, &gh, &config(), "octo/sp", "local", false, NOW);

    // The outcome: one fresh hook, created.
    assert_eq!(
        outcome,
        Outcome::Provisioned {
            hook_id: 9000,
            action: "created",
        }
    );
    // The repository call: exactly one, the create - the record carries
    // the repo, the url and the id, never a secret (the shape has no
    // field one could leak into).
    assert_eq!(
        gh.hook_calls(),
        vec![HookCall {
            repo: "octo/sp".into(),
            action: "created".into(),
            hook_id: 9000,
            url: WEBHOOK_URL.into(),
        }]
    );

    // The ledger: the hook id landed, the state is active, the secret
    // is at rest in the `enc.v1.` form, the workspace holds a
    // reference, the claim released.
    let ledger = store.read();
    let record = ledger.hooks.get("octo/sp").unwrap();
    assert_eq!(record.state, spiral_core::hooks::HookState::Active);
    assert_eq!(record.hook_id, Some(9000));
    assert_eq!(record.webhook_url, WEBHOOK_URL);
    let secret = record.secret.as_ref().unwrap();
    assert!(secret.ciphertext_form().starts_with("enc.v1."));
    assert!(record.workspaces.contains("local"));
    assert!(record.claim.is_none());

    // At rest: the fresh signing secret this flow derived exists only
    // inside the create call's arguments - the ledger file carries the
    // cipher, never the plaintext.
    let text = ledger_text(&home);
    assert!(text.contains("enc.v1."), "no at-rest form, no secret");
    assert!(
        !text.contains(&fresh_signing_secret("octo/sp", NOW)),
        "the plaintext secret reached the ledger file"
    );

    cleanup(&home);
}

#[test]
fn sync_shares_an_already_provisioned_hook_without_a_repository_call() {
    let home = temp_dir("share");
    let store = HookStore::open(&home).unwrap();
    seed_active(&store, "octo/sp", 7777);
    let gh = FakeGitHub::new().with_repo_hooks(
        "octo/sp",
        vec![RepoHook {
            id: 7777,
            active: true,
            url: WEBHOOK_URL.into(),
        }],
    );

    let outcome = sync_flow(&store, &gh, &config(), "octo/sp", "local", false, NOW);

    assert_eq!(
        outcome,
        Outcome::Provisioned {
            hook_id: 7777,
            action: "shared",
        }
    );
    // The hook already existed: no effect on the repository at all.
    assert!(gh.hook_calls().is_empty());
    // The ledger: no duplicate - the same hook, one more reference.
    let ledger = store.read();
    let record = ledger.hooks.get("octo/sp").unwrap();
    assert_eq!(record.hook_id, Some(7777));
    let mut workspaces: Vec<String> = record.workspaces.iter().cloned().collect();
    workspaces.sort();
    assert_eq!(
        workspaces,
        vec!["local".to_string(), "seed-workspace".to_string()]
    );

    cleanup(&home);
}

#[test]
fn sync_adopts_a_same_url_hook_and_updates_its_secret_instead_of_duplicating() {
    let home = temp_dir("adopt");
    let store = HookStore::open(&home).unwrap();
    // A hook GitHub already carries at the right url - outside the
    // ledger (the crash-between-repositories case).
    let gh = FakeGitHub::new().with_repo_hooks(
        "octo/sp",
        vec![RepoHook {
            id: 6001,
            active: true,
            url: WEBHOOK_URL.into(),
        }],
    );

    let outcome = sync_flow(&store, &gh, &config(), "octo/sp", "local", false, NOW);

    // The adoption: the existing id, updated in place.
    assert_eq!(
        outcome,
        Outcome::Provisioned {
            hook_id: 6001,
            action: "updated",
        }
    );
    assert_eq!(
        gh.hook_calls(),
        vec![HookCall {
            repo: "octo/sp".into(),
            action: "updated".into(),
            hook_id: 6001,
            url: String::new(),
        }]
    );
    let ledger = store.read();
    let record = ledger.hooks.get("octo/sp").unwrap();
    assert_eq!(record.hook_id, Some(6001));
    assert_eq!(record.state, spiral_core::hooks::HookState::Active);
    assert!(record.workspaces.contains("local"));

    cleanup(&home);
}

// ---------------------------------------------------------------------------
// The manual sync fallback: blocked without, displaced with --force
// ---------------------------------------------------------------------------

#[test]
fn sync_blocks_behind_a_live_claim_and_force_displaces_it() {
    let home = temp_dir("force");
    let store = HookStore::open(&home).unwrap();
    // A live foreign claim: a worker planned a create and never
    // finished (the stuck state the two-minute timeout guards).
    store
        .with_ledger(|ledger| {
            provision_plan(ledger, "octo/sp", WEBHOOK_URL, "w1", "worker-a", NOW);
        })
        .unwrap();
    let gh = FakeGitHub::new();

    // Without --force: the flow refuses; no repository call is made.
    let outcome = sync_flow(
        &store,
        &gh,
        &config(),
        "octo/sp",
        "local",
        false,
        NOW + 10.0,
    );
    assert_eq!(outcome, Outcome::Failed { kind: "blocked" });
    assert!(gh.hook_calls().is_empty(), "a blocked sync touches nothing");

    // With --force: the claim is taken, the flow re-plans, the hook is
    // created, the ledger ends active with the displaced holder gone.
    let outcome = sync_flow(&store, &gh, &config(), "octo/sp", "local", true, NOW + 20.0);
    assert_eq!(
        outcome,
        Outcome::Provisioned {
            hook_id: 9000,
            action: "created",
        }
    );
    let ledger = store.read();
    let record = ledger.hooks.get("octo/sp").unwrap();
    assert_eq!(record.state, spiral_core::hooks::HookState::Active);
    assert_eq!(record.hook_id, Some(9000));
    assert!(record.claim.is_none());

    // The displaced worker's finishing touch aborts: its claim is gone.
    let cipher = encrypt_secret(SECRET_KEY, "unused", 2).unwrap();
    let stale = store
        .with_ledger(|ledger| {
            apply_hook_created(ledger, "octo/sp", "worker-a", 1234, cipher, NOW + 30.0)
        })
        .unwrap();
    assert!(stale.is_err(), "a displaced apply must not land");

    cleanup(&home);
}

// ---------------------------------------------------------------------------
// The CLI surface: configuration, flag parsing, usage
// ---------------------------------------------------------------------------

#[test]
fn sync_refuses_to_run_without_the_hooks_configuration() {
    let home = temp_dir("no-config");
    std::fs::create_dir_all(&home).unwrap();

    // A plain sync, and a forced one - force never bypasses the
    // configuration.
    assert_eq!(spiral_cli::hooks::sync(&home, &["octo/sp".to_string()]), 2);
    assert_eq!(
        spiral_cli::hooks::sync(&home, &["octo/sp".to_string(), "--force".to_string()]),
        2
    );
    // With the configuration in place the same command gets past the
    // gate (it then fails on `gh`, unavailable in the sandbox - error
    // kind name, exit 1, never a stderr echo).
    std::fs::write(
        home.join("local.toml"),
        format!("[hooks]\nwebhook_url = \"{WEBHOOK_URL}\"\nsecret_key = \"{SECRET_KEY}\"\n"),
    )
    .unwrap();
    let code = spiral_cli::hooks::sync(&home, &["octo/sp".to_string()]);
    assert_eq!(code, 1, "a configured sync runs and fails on gh, exit 1");

    cleanup(&home);
}

#[test]
fn sync_rejects_malformed_flags_and_repositories() {
    let home = temp_dir("flags");
    std::fs::create_dir_all(&home).unwrap();
    // A repository without its owner is not an owner/repo pair.
    assert_eq!(spiral_cli::hooks::sync(&home, &["spiral".to_string()]), 2);
    // A traversal-shaped name is not a repository either (issue #225).
    assert_eq!(spiral_cli::hooks::sync(&home, &["octo/..".to_string()]), 2);
    assert_eq!(spiral_cli::hooks::sync(&home, &["octo/".to_string()]), 2);
    // --workspace needs its value.
    assert_eq!(
        spiral_cli::hooks::sync(&home, &["octo/sp".to_string(), "--workspace".to_string()]),
        2
    );
    // No repository at all.
    assert_eq!(spiral_cli::hooks::sync(&home, &[]), 2);

    cleanup(&home);
}

#[test]
fn the_hooks_command_answers_usage_and_rejects_unknown_verbs() {
    // No subcommand: usage, exit 0.
    assert_eq!(spiral_cli::hooks::run(&[]), 0);
    // Help under the verb: usage, exit 0.
    assert_eq!(spiral_cli::hooks::run(&["--help".to_string()]), 0);
    assert_eq!(
        spiral_cli::hooks::run(&["sync".to_string(), "-h".to_string()]),
        0
    );
    // Anything else: exit 2.
    assert_eq!(spiral_cli::hooks::run(&["restart".to_string()]), 2);
}

// ---------------------------------------------------------------------------
// The intake's delivery recording (the freshness input)
// ---------------------------------------------------------------------------

/// The signed envelope of the intake vectors, over the watched repo
/// (issue #40's offline-computed digests) - see `intake_tests.rs`.
fn envelope_line(delivery: &str, issue: u64, signature: &str) -> String {
    let body = format!(
        "{{\"action\":\"opened\",\"sender\":{{\"login\":\"masoudghanbarii\"}},\
         \"repository\":{{\"full_name\":\"masoudghanbarii/spiral\"}},\
         \"issue\":{{\"number\":{issue}}}}}"
    );
    format!(
        "data: {{\"headers\":{{\"x-github-event\":\"issues\",\
         \"x-github-delivery\":\"{delivery}\",\
         \"x-hub-signature-256\":\"sha256={signature}\"}},\"body\":{body}}}"
    )
}

const HOOK_SECRET: &str = "redaction-probe-secret-key-42";
/// `sha256(redaction-probe-secret-key-42, body(41))`, offline.
const D41: &str = "e3082fcc56aeb94f74d8dfb303dc085f5d9a7cfd08c4fa6706d4111dd0a1b548";
/// A well-formed header over the wrong bytes: rejected (fail-closed).
const ZERO_DIGEST: &str = "0000000000000000000000000000000000000000000000000000000000000000";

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
repo = "masoudghanbarii/spiral"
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

#[test]
fn the_intake_records_a_signed_delivery_on_its_hook_and_none_on_a_rejected_one() {
    let home = temp_dir("intake");
    let root = temp_dir("intake-root");
    std::fs::create_dir_all(root.join("factory")).unwrap();
    std::fs::write(root.join("factory/factory.toml"), FACTORY_TOML).unwrap();
    std::fs::write(root.join("factory/invariants.toml"), INVARIANTS_TOML).unwrap();
    let store = TraceStore::open(&home).unwrap();

    // The hook ledger manages the watched repository already.
    let hooks_store = HookStore::open(&home).unwrap();
    seed_active(&hooks_store, "masoudghanbarii/spiral", 7777);

    // One good-signed event and one bad-signed event, then the stream
    // breaks and the factory runs out: the loop ends after the break.
    let source = FakeEventSource::new_broken(
        vec![
            envelope_line("del-good", 41, D41),
            String::new(),
            envelope_line("del-bad", 41, ZERO_DIGEST),
            String::new(),
        ],
        "curl_exit_7",
    );
    let opener = FakeEventSourceFactory::new(vec![Some(source), None]);
    let stop_opener = opener.clone();

    let epochs: Vec<f64> = vec![
        10.0, // stream open
        11.0, // the good event judged
        12.0, // the bad event judged (skipped, recorded nowhere)
        60.0, // the break
        63.0, // the failed reopen
        66.0, // the script's end, one more failed open
    ];
    let epoch_queue = Rc::new(RefCell::new(VecDeque::from(epochs)));
    let mut now_fn = {
        let queue = Rc::clone(&epoch_queue);
        move || queue.borrow_mut().pop_front().expect("script exhausted")
    };
    let mut sleep_fn = |_: u64| {};
    let mut stop_fn = move || stop_opener.is_exhausted();
    let mut hooks = LoopHooks {
        now: &mut now_fn,
        sleep: &mut sleep_fn,
        stop: &mut stop_fn,
        factory_changed: None,
    };
    let claims = match spiral_store::intake_claims::IntakeClaimStore::open(&home) {
        Ok(claims) => claims,
        Err(e) => panic!("the intake claim registry opens not: {e}"),
    };
    let factory = spiral_store::factory_files::load_factory(&root).unwrap().0;
    let admissions = spiral_store::intake_admissions::IntakeAdmissionStore::open(&home).unwrap();
    let frame = spiral_cli::intake::LoopFrame {
        store: &store,
        claims: &claims,
        admissions: &admissions,
        factory: &factory,
        version: "hooks-contract",
        owners: &spiral_core::owners::TargetOwners::default(),
        definition: "hooks-checkout",
        sync: None,
        plugins: None,
    };
    let _state = stream_loop(&opener, HOOK_SECRET, &frame, &mut hooks, None);
    // The wiring: only the *signed* delivery was recorded, and by the
    // hook that delivered it - last_delivery_s is the event's judge
    // epoch, the bad-signed delivery's event is not there.
    let ledger = hooks_store.read();
    let record = ledger.hooks.get("masoudghanbarii/spiral").unwrap();
    assert_eq!(record.last_delivery_s, Some(11.0));
    assert_eq!(record.updated_at, 11.0, "the delivery touched the record");
    // A delivery never touches a claim (the seed claim released long
    // before; nothing re-materialised it).
    assert!(record.claim.is_none());

    cleanup(&home);
    cleanup(&root);
}

// ---------------------------------------------------------------------------
// The readiness edge: `hooks_payload` and the /api/hooks endpoint
// ---------------------------------------------------------------------------

#[test]
fn the_endpoint_serves_the_readiness_projection_fresh_window_and_all() {
    let home = temp_dir("endpoint");
    let store = HookStore::open(&home).unwrap();
    seed_active(&store, "octo/ready", 7777);
    // A second repo, claimed but unfinished: the mixed fleet.
    store
        .with_ledger(|ledger| {
            provision_plan(ledger, "octo/young", WEBHOOK_URL, "w1", "worker-a", NOW);
        })
        .unwrap();
    // A delivery three hundred seconds ago on the ready hook. The
    // endpoint reads the real wall clock (`system_now_f64`, the edge's
    // only clock), so the seed anchors on it too.
    let real_now = spiral_cli::serve::system_now_f64();
    assert!(spiral_store::hooks::record_delivery_for(
        &home,
        "octo/ready",
        real_now - 300.0
    ));

    let mut options = Options::empty();
    options.home = home.to_string_lossy().to_string();
    let httpd = AgentDashboard::new("127.0.0.1", 0, options).unwrap();
    let port = httpd.listener.local_addr().unwrap().port();
    std::thread::spawn(move || httpd.serve_forever());

    let (status, body, headers) = get(port, "/api/hooks");
    assert_eq!(status, 200);
    assert!(headers["content-type"].starts_with("application/json"));
    let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["hooks"]["schema"], serde_json::json!(1));
    assert_eq!(
        payload["hooks"]["fresh_window_s"],
        serde_json::json!(3600.0)
    );
    let rows = payload["hooks"]["repos"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    // Ledger order: the ready repo first.
    let ready = &rows[0];
    assert_eq!(ready["repo"], serde_json::json!("octo/ready"));
    assert_eq!(ready["state"], serde_json::json!("active"));
    assert_eq!(ready["hook_exists"], serde_json::json!(true));
    assert_eq!(ready["secret_configured"], serde_json::json!(true));
    assert_eq!(
        ready["workspaces"].as_array().unwrap(),
        &vec![serde_json::json!("seed-workspace")]
    );
    assert_eq!(
        ready["last_delivery_s"],
        serde_json::json!(real_now - 300.0)
    );
    let age = ready["delivery_age_s"].as_f64().unwrap();
    assert!(
        (age - 300.0).abs() < 30.0,
        "the delivery's age is three hundred seconds plus the test's own runtime, got {age}"
    );
    assert_eq!(ready["delivery_fresh"], serde_json::json!(true));
    assert_eq!(ready["ready"], serde_json::json!(true));
    let young = &rows[1];
    assert_eq!(young["repo"], serde_json::json!("octo/young"));
    assert_eq!(young["state"], serde_json::json!("provisioning"));
    assert_eq!(young["hook_exists"], serde_json::json!(false));
    assert_eq!(young["ready"], serde_json::json!(false));

    // The payload carries no secret material: no at-rest form, no
    // plaintext, nothing that names a secret's value.
    let text = String::from_utf8_lossy(&body).to_string();
    assert!(!text.contains("enc.v1."), "the cipher reached the endpoint");
    assert!(
        !text.contains("seeded-at-rest-secret"),
        "a seeded plaintext reached the endpoint"
    );
    assert!(!text.contains("enc\""), "no secret-typed field");
    // Only the boolean travels.
    assert!(text.contains("\"secret_configured\":true"));

    // The freshness window is a parameter: a sixty-second window turns
    // the three-hundred-second-old delivery stale, and the query
    // parameter's shape is what changes.
    let (status, body, _) = get(port, "/api/hooks?fresh_s=60");
    assert_eq!(status, 200);
    let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["hooks"]["fresh_window_s"], serde_json::json!(60.0));
    assert_eq!(
        payload["hooks"]["repos"][0]["delivery_fresh"],
        serde_json::json!(false)
    );

    // A nonsense window falls back to the default.
    let (status, body, _) = get(port, "/api/hooks?fresh_s=-5");
    assert_eq!(status, 200);
    let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        payload["hooks"]["fresh_window_s"],
        serde_json::json!(3600.0)
    );

    cleanup(&home);
}

#[test]
fn the_hooks_payload_is_the_endpoint_shape_for_any_home() {
    // No home configured: an empty projection, no crash (the shape
    // contract the `spiral hooks status` print and the endpoint share).
    let payload = hooks_payload("", 60.0);
    assert_eq!(payload["hooks"]["schema"], serde_json::json!(1));
    assert_eq!(payload["hooks"]["fresh_window_s"], serde_json::json!(60.0));
    assert!(payload["hooks"]["repos"].as_array().unwrap().is_empty());

    // A home with one seeded hook: one row.
    let home = temp_dir("payload-home");
    let store = HookStore::open(&home).unwrap();
    seed_active(&store, "octo/sp", 7777);
    let payload = hooks_payload(
        &home.to_string_lossy(),
        spiral_core::hooks::DEFAULT_DELIVERY_FRESH_S,
    );
    let rows = payload["hooks"]["repos"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["repo"], serde_json::json!("octo/sp"));
    assert_eq!(rows[0]["ready"], serde_json::json!(true));

    cleanup(&home);
}

// ---------------------------------------------------------------------------

/// Remove a temp home, tolerating absence.
fn cleanup(home: &std::path::Path) {
    let _ = std::fs::remove_dir_all(home);
}

/// One loopback GET; the response head parsed just enough to route on.
fn get(port: u16, path: &str) -> (u16, Vec<u8>, HashMap<String, String>) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    write!(stream, "GET {path} HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n").unwrap();
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).unwrap();
    let header_end = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("no header terminator");
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap();
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_lowercase(), v.trim().to_string());
        }
    }
    (status, buf[header_end + 4..].to_vec(), headers)
}

// ---------------------------------------------------------------------------
// The queue-time plugin gate (issue #293)
// ---------------------------------------------------------------------------

/// The hook factory carrying one `[[target.plugins]]` reference (the
/// schema-2 spelling).
const PLUGIN_FACTORY_TOML: &str = r#"schema = 2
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
repo = "masoudghanbarii/spiral"
default_branch = "master"
release = "tag"
cd = false

[[target.plugins]]
name = "lint"
source = "github:octo/lint-plugin"
"#;

/// The plugin-carrying factory under a fresh checkout root.
fn plugin_checkout() -> PathBuf {
    let root = temp_dir("plugin-queue-root");
    std::fs::create_dir_all(root.join("factory")).unwrap();
    std::fs::write(root.join("factory/factory.toml"), PLUGIN_FACTORY_TOML).unwrap();
    std::fs::write(
        root.join("factory/invariants.toml"),
        "schema = 1\n\n[ceilings]\nretries_per_item = 5\nrun_minutes = 90\nruns_per_hour = 20\nimprove_max_open = 10\n\n[frozen]\npaths = [\"scripts/ci.sh\"]\n",
    )
    .unwrap();
    root
}

/// One signed `issues/opened` delivery judged against a frame whose
/// plugin catalog is wired: the enqueue's verdict rides the catalog,
/// nothing else changed from the hooks contract's own stream.
fn judge_one_plugin_delivery(
    label: &str,
    catalog: Option<&spiral_store::plugin_catalog::PluginCatalog>,
) -> (PathBuf, PathBuf, TraceStore) {
    let home = temp_dir(label);
    let root = plugin_checkout();
    std::fs::create_dir_all(&home).unwrap();
    let store = TraceStore::open(&home).unwrap();
    let hooks_store = HookStore::open(&home).unwrap();
    seed_active(&hooks_store, "masoudghanbarii/spiral", 7777);

    let source = FakeEventSource::new_broken(
        vec![envelope_line("del-plug", 41, D41), String::new()],
        "curl_exit_7",
    );
    let opener = FakeEventSourceFactory::new(vec![Some(source), None]);
    let stop_opener = opener.clone();

    let epochs: Vec<f64> = vec![
        10.0, // stream open
        11.0, // the delivery judged
        60.0, // the break
        63.0, // the failed reopen
        66.0, // the script's end, one more failed open
    ];
    let epoch_queue = Rc::new(RefCell::new(VecDeque::from(epochs)));
    let mut now_fn = {
        let queue = Rc::clone(&epoch_queue);
        move || queue.borrow_mut().pop_front().expect("script exhausted")
    };
    let mut sleep_fn = |_: u64| {};
    let mut stop_fn = move || stop_opener.is_exhausted();
    let mut hooks = LoopHooks {
        now: &mut now_fn,
        sleep: &mut sleep_fn,
        stop: &mut stop_fn,
        factory_changed: None,
    };
    let claims = spiral_store::intake_claims::IntakeClaimStore::open(&home).unwrap();
    let factory = spiral_store::factory_files::load_factory(&root).unwrap().0;
    let admissions = spiral_store::intake_admissions::IntakeAdmissionStore::open(&home).unwrap();
    let frame = spiral_cli::intake::LoopFrame {
        store: &store,
        claims: &claims,
        admissions: &admissions,
        factory: &factory,
        version: "plugin-queue-contract",
        owners: &spiral_core::owners::TargetOwners::default(),
        definition: "plugin-queue-checkout",
        sync: None,
        plugins: catalog,
    };
    let _state = stream_loop(&opener, HOOK_SECRET, &frame, &mut hooks, None);
    (home, root, store)
}

#[test]
fn an_event_whose_reference_does_not_resolve_is_never_queued_and_says_why() {
    let home = temp_dir("plugin-queue-deny-home");
    // The catalog is wired but its document is absent: the first-run
    // state, where every declared reference fails closed.
    let catalog = spiral_store::plugin_catalog::PluginCatalog::open(&home).unwrap();
    std::fs::remove_dir_all(std::path::Path::new(&home).join("plugins")).unwrap();
    let (home, root, store) = judge_one_plugin_delivery("plugin-queue-deny", Some(&catalog));

    let item: spiral_core::span::ItemRef = "masoudghanbarii/spiral#41".parse().unwrap();
    let trail = store.read_item(&item);
    let kinds: Vec<_> = trail.spans.iter().map(|span| span.kind.as_str()).collect();
    assert!(
        !kinds.contains(&"queued"),
        "a reference that resolves not never queues: {kinds:?}"
    );
    assert_eq!(
        kinds
            .iter()
            .filter(|kind| **kind == "plugin_denied")
            .count(),
        1,
        "one span per failed reference: {kinds:?}"
    );
    let denied = trail
        .spans
        .iter()
        .find(|span| span.kind == "plugin_denied")
        .expect("the denial");
    assert_eq!(denied.kind, "plugin_denied");
    assert_eq!(
        denied.attrs["error_class"],
        serde_json::json!("source_not_found")
    );
    assert_eq!(denied.attrs["plugin"], serde_json::json!("lint"));
    assert_eq!(
        denied.attrs["source"],
        serde_json::json!("github:octo/lint-plugin")
    );
    let detail = denied.attrs["detail"].as_str().expect("the whole detail");
    assert!(
        detail.contains("source not found"),
        "the classified prose rides whole: {detail}"
    );

    // The delivery is still seen (a redelivery cannot re-judge), and
    // the hook ledger records the judgment exactly as before.
    let hooks_store = HookStore::open(&home).unwrap();
    let ledger = hooks_store.read();
    let record = ledger.hooks.get("masoudghanbarii/spiral").unwrap();
    assert_eq!(record.last_delivery_s, Some(11.0));

    cleanup(&home);
    cleanup(&root);
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn an_event_whose_reference_resolves_queues_exactly_as_before() {
    let home = temp_dir("plugin-queue-healthy-home");
    // The catalog carries the source the reference names: the gate
    // reads the snapshot, resolves, and the queue takes the job.
    let catalog = spiral_store::plugin_catalog::PluginCatalog::open(&home).unwrap();
    catalog
        .put(spiral_store::plugin_catalog::CatalogDocument {
            schema_version: 1,
            sources: vec![spiral_store::plugin_catalog::CatalogSource {
                source: "github:octo/lint-plugin".into(),
                ..Default::default()
            }],
            secrets: Default::default(),
        })
        .unwrap();
    let (home, root, store) = judge_one_plugin_delivery("plugin-queue-healthy", Some(&catalog));

    let item: spiral_core::span::ItemRef = "masoudghanbarii/spiral#41".parse().unwrap();
    let trail = store.read_item(&item);
    let kinds: Vec<_> = trail.spans.iter().map(|span| span.kind.as_str()).collect();
    assert!(
        kinds.contains(&"queued"),
        "a resolved reference queues exactly as before: {kinds:?}"
    );
    assert!(
        !kinds.contains(&"plugin_denied"),
        "a resolved reference denies nothing: {kinds:?}"
    );

    cleanup(&home);
    cleanup(&root);
    let _ = std::fs::remove_dir_all(&home);
}
