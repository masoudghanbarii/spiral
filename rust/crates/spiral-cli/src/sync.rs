//! spiral_cli::sync — the durable Git sync source's command (issue #182):
//!
//! ```text
//! spiral sync up|down [--home <dir>]
//! spiral sync binding <owner/name> --credential <key-id> [--actor <login>]...
//!                     [--drop-actor <login>] [--remove] [--home <dir>]
//! spiral sync status [<owner/name>] [--home <dir>]
//! spiral sync enqueue <owner/name> --delivery <id> [--event <type>]
//!                     [--action <name>] [--head <sha>] [--body-file <path>]
//! spiral sync coalesce <owner/name> [--home <dir>]
//! spiral sync reconcile [--repo <owner/name>] [--force] [--limit <n>]
//!                       [--home <dir>]
//! ```
//!
//! `up` creates (or refreshes) the `sync/` artifact of the store home and
//! scaffolds the factory targets' bindings; `down` removes the artifact
//! whole (the rollback contract). `binding` is the definition's one locked
//! write (the credential **reference** by key id, never a secret; the
//! service-actor registry is the filter everything reads).
//! `status` prints the binding's versioned record (generation, cursor,
//! claim, inbox) as one JSON line. `enqueue` is the batched enqueue of
//! one received event (the burst path the transport calls; the store's
//! one-commit batches are the same path). `coalesce` runs the boundary
//! coalescing once. `reconcile` runs one bounded reconciliation pass of
//! the open PR rows over the checkout's factory targets. All print one
//! JSON line and exit 0; a bad invocation prints usage and exits 2, an
//! I/O failure or a held lock (busy is retryable) exits 1.

use spiral_core::sync::{
    event_kind_of, InboxEventKind, ReconcileBounds, SourceRowInput, SyncBinding, SyncRowClass,
};
use spiral_store::factory_files::load_factory;
use spiral_store::sync::SyncStore;
use spiral_store::trace::{spiral_home, TraceStore};
use std::path::{Path, PathBuf};

pub fn run(argv: &[String]) -> i32 {
    let Some(command) = argv.first().map(String::as_str) else {
        eprint!("{}", USAGE_SYNC);
        return 2;
    };
    match command {
        "up" | "down" => run_migration(argv),
        "binding" => run_binding(argv, false),
        "binding-remove" => run_binding(argv, true),
        "status" => run_status(argv),
        "enqueue" => run_enqueue(argv),
        "actors" => run_actors(argv),
        "coalesce" => run_coalesce(argv),
        "reconcile" => run_reconcile(argv),
        "classes" => {
            // `spiral sync classes` — the named error classes, one line,
            // for operators and tests of the surfaced rows.
            for class in [
                SyncRowClass::RepoDeleted,
                SyncRowClass::PrDeleted,
                SyncRowClass::RateLimited,
                SyncRowClass::Unreachable,
            ] {
                println!("{}", class.as_str());
            }
            0
        }
        _ => {
            eprint!("{}", USAGE_SYNC);
            2
        }
    }
}

/// `--home <dir>` + positional reader (the triggers command's shape):
/// returns `(rest, home_override)`; a second `--home` or a dangling one
/// is a usage error (exit 2 through the caller).
fn flags(argv: &[String]) -> (Vec<String>, Option<PathBuf>, i32) {
    let mut rest = Vec::new();
    let mut home = None;
    let mut i = 0;
    while i < argv.len() {
        if argv[i] == "--home" {
            match argv.get(i + 1) {
                Some(value) if home.is_none() => {
                    home = Some(PathBuf::from(value));
                    i += 2;
                }
                _ => return (rest, home, 2),
            }
        } else {
            rest.push(argv[i].clone());
            i += 1;
        }
    }
    (rest, home, 0)
}

fn store_of(home: Option<PathBuf>) -> (PathBuf, SyncStore) {
    let home = home.unwrap_or_else(spiral_home);
    let sync = SyncStore::open(&home);
    (home, sync)
}

fn run_migration(argv: &[String]) -> i32 {
    let verb = argv[0].clone();
    let (rest, home, bad) = flags(&argv[1..]);
    if bad != 0 || !rest.is_empty() {
        eprint!("{}", USAGE_SYNC);
        return 2;
    }
    let home = home.unwrap_or_else(spiral_home);
    let sync = SyncStore::open(&home);
    match verb.as_str() {
        "up" => {
            // The artifact, then the factory targets' bindings (the
            // checkout under the current directory; a factory that does
            // not read scaffolds nothing and the artifact alone lands).
            let migrate = sync.migrate_up();
            let mut scaffolded = Vec::new();
            if migrate.is_ok() {
                if let Ok((factory, _invariants, _version)) = load_factory(Path::new(".")) {
                    for target in &factory.target {
                        if sync.binding(&target.repo).is_none() {
                            let binding = SyncBinding::new(target.repo.clone(), "", now_epoch());
                            if sync.put_binding(&binding).is_ok() {
                                scaffolded.push(target.repo.clone());
                            }
                        }
                    }
                }
            }
            match migrate {
                Ok(()) => {
                    println!(
                        "{}",
                        serde_json::json!({
                            "ok": true,
                            "sync": "up",
                            "present": sync.present(),
                            "lock_order": spiral_core::sync::LOCK_ORDER,
                            "scaffolded": scaffolded,
                        })
                    );
                    0
                }
                Err(e) => {
                    eprintln!("spiral sync: up failed: {e}");
                    1
                }
            }
        }
        _ => match sync.migrate_down() {
            Ok(existed) => {
                println!(
                    "{}",
                    serde_json::json!({"ok": true, "sync": "down", "existed": existed})
                );
                0
            }
            Err(e) => {
                eprintln!("spiral sync: down failed: {e}");
                1
            }
        },
    }
}

/// `spiral sync binding <owner/name> ...` — the definition's upsert under
/// the binding lock (the credential reference by key id; never a secret).
fn run_binding(argv: &[String], mut remove: bool) -> i32 {
    let (rest, home, bad) = flags(&argv[1..]);
    if bad != 0 {
        eprint!("{}", USAGE_SYNC);
        return 2;
    }
    let mut repo: Option<String> = None;
    let mut credential = String::new();
    let mut actors = Vec::new();
    let mut drop_actors = Vec::new();
    let mut i = 0;
    // The first positional names the repo.
    while i < rest.len() {
        match rest[i].as_str() {
            "--credential" => match rest.get(i + 1) {
                Some(value) => {
                    credential = value.clone();
                    i += 2;
                }
                None => {
                    eprint!("{}", USAGE_SYNC);
                    return 2;
                }
            },
            "--actor" => match rest.get(i + 1) {
                Some(value) => {
                    actors.push(value.clone());
                    i += 2;
                }
                None => {
                    eprint!("{}", USAGE_SYNC);
                    return 2;
                }
            },
            "--drop-actor" => match rest.get(i + 1) {
                Some(value) => {
                    drop_actors.push(value.clone());
                    i += 2;
                }
                None => {
                    eprint!("{}", USAGE_SYNC);
                    return 2;
                }
            },
            "--remove" => {
                remove = true;
                i += 1;
            }
            other if repo.is_none() => {
                repo = Some(other.to_string());
                i += 1;
            }
            _ => {
                eprint!("{}", USAGE_SYNC);
                return 2;
            }
        }
    }
    let Some(repo) = repo else {
        eprint!("{}", USAGE_SYNC);
        return 2;
    };
    let (_, sync) = store_of(home.clone());
    if !sync.present() {
        eprintln!("spiral sync: the sync artifact is absent; run `spiral sync up` first");
        return 1;
    }
    let _ = &remove;
    if !remove && credential.is_empty() && actors.is_empty() && drop_actors.is_empty() {
        eprint!("{}", USAGE_SYNC);
        return 2;
    }
    if remove {
        // The binding row's removal (under the binding lock): future
        // receipts stop; the record stays readable history until
        // `sync down` (a durable fact is never deleted by a config
        // change).
        match sync.remove_binding(&repo) {
            Ok(removed) => {
                println!(
                    "{}",
                    serde_json::json!({"ok": removed, "binding": repo, "removed": removed})
                );
                0
            }
            Err(e) => {
                eprintln!("spiral sync: binding write failed: {e}");
                1
            }
        }
    } else {
        // Upsert: the existing reference and actor set carry (a partial
        // update never resets what it does not name).
        let existing = sync.binding(&repo);
        let mut binding = existing.unwrap_or_else(|| SyncBinding::new(&repo, "", now_epoch()));
        if !credential.is_empty() {
            binding.credential = credential.clone();
        }
        for actor in &drop_actors {
            binding.actors.remove(actor);
        }
        for actor in &actors {
            binding.actors.insert(actor.clone());
        }
        binding.updated_at = now_epoch();
        binding.version += 1;
        match sync.put_binding(&binding) {
            Ok(()) => {
                println!(
                    "{}",
                    serde_json::json!({
                        "ok": true,
                        "binding": repo,
                        "credential": binding.credential,
                        "actors": binding.actors.iter().collect::<Vec<_>>(),
                        "version": binding.version,
                    })
                );
                0
            }
            Err(e) => {
                eprintln!("spiral sync: binding write failed: {e}");
                1
            }
        }
    }
}

/// `spiral sync status [<owner/name>]` — the binding definitions' and the
/// source records' projections, one JSON line. A repo name narrows to it.
fn run_status(argv: &[String]) -> i32 {
    let (rest, home, bad) = flags(&argv[1..]);
    if bad != 0 {
        eprint!("{}", USAGE_SYNC);
        return 2;
    }
    let repo = rest.first().cloned();
    let (_, sync) = store_of(home.clone());
    if !sync.present() {
        println!(
            "{}",
            serde_json::json!({"ok": true, "sync": "status", "present": false})
        );
        return 0;
    }
    let bindings = sync
        .bindings()
        .into_iter()
        .filter(|binding| repo.as_deref().is_none_or(|name| binding.repo == name))
        .collect::<Vec<_>>();
    let mut sources = Vec::new();
    for binding in &bindings {
        let record = sync.source(&binding.repo);
        sources.push(serde_json::json!({
            "repo": binding.repo,
            "generation": record.as_ref().map(|r| r.generation).unwrap_or(0),
            "cursor": record.as_ref().map(|r| r.cursor).unwrap_or(0),
            "version": record.as_ref().map(|r| r.version).unwrap_or(0),
            "depth": record.as_ref().map(|r| r.depth()).unwrap_or(0),
            "next_seq": record.as_ref().map(|r| r.next_seq).unwrap_or(0),
            "claim": record
                .as_ref()
                .and_then(|r| r.claim.as_ref())
                .map(|claim| claim.holder.clone())
                .unwrap_or_default(),
            "pending": record
                .as_ref()
                .map(|r| r.rows.iter().map(|row| {
                    serde_json::json!({
                        "seq": row.seq,
                        "delivery": row.delivery,
                        "event": row.event,
                        "attempt": row.attempt,
                    })
                })
                .collect::<Vec<_>>())
                .unwrap_or_default(),
            "reconcile": serde_json::to_value(sync.reconcile_state(&binding.repo))
                .unwrap_or_default(),
        }));
    }
    println!(
        "{}",
        serde_json::json!({
            "ok": true,
            "sync": "status",
            "present": true,
            "lock_order": spiral_core::sync::LOCK_ORDER,
            "bindings": bindings.iter().map(|binding| serde_json::json!({
                "repo": binding.repo,
                "credential": binding.credential,
                "actors": binding.actors.iter().collect::<Vec<_>>(),
                "version": binding.version,
            })).collect::<Vec<_>>(),
            "sources": sources,
        })
    );
    0
}

/// `spiral sync actors <owner/name> list|eligible --members <m1,m2,...>`
/// — the service-actor registry's projection: `list` prints the
/// registry; `eligible` prints the members the filter keeps (the count
/// and the credential/token resolutions read the same filter).
fn run_actors(argv: &[String]) -> i32 {
    let (rest, home, bad) = flags(&argv[1..]);
    if bad != 0 {
        eprint!("{}", USAGE_SYNC);
        return 2;
    }
    let Some(repo) = rest.first().cloned() else {
        eprint!("{}", USAGE_SYNC);
        return 2;
    };
    let verb = rest.get(1).map(String::as_str).unwrap_or("list");
    let mut members: Vec<String> = Vec::new();
    let mut i = 2;
    while i < rest.len() {
        if rest[i] == "--members" {
            if let Some(value) = rest.get(i + 1) {
                members = value.split(',').map(String::from).collect();
                i += 2;
                continue;
            }
            eprint!("{}", USAGE_SYNC);
            return 2;
        }
        eprint!("{}", USAGE_SYNC);
        return 2;
    }
    let (_, sync) = store_of(home.clone());
    let Some(binding) = sync.binding(&repo) else {
        eprintln!("spiral sync: no binding {repo}");
        return 1;
    };
    match verb {
        "list" => {
            println!(
                "{}",
                serde_json::json!({
                    "ok": true,
                    "repo": repo,
                    "actors": binding.actors.iter().collect::<Vec<_>>(),
                })
            );
            0
        }
        "eligible" => {
            let eligible = binding.eligible(members.iter().map(String::as_str));
            println!(
                "{}",
                serde_json::json!({
                    "ok": true,
                    "repo": repo,
                    "eligible": &eligible,
                    "count": eligible.len(),
                })
            );
            0
        }
        "credential" => {
            let Some(member) = members.first() else {
                eprint!("{}", USAGE_SYNC);
                return 2;
            };
            match binding.resolve_credential(member) {
                Ok(credential) => {
                    println!(
                        "{}",
                        serde_json::json!({
                            "ok": true, "repo": repo, "member": member,
                            "credential": credential,
                        })
                    );
                    0
                }
                Err(e) => {
                    println!(
                        "{}",
                        serde_json::json!({
                            "ok": false, "repo": repo, "member": member,
                            "refused": e.to_string(),
                        })
                    );
                    0 // a refusal is the answer, not a failure
                }
            }
        }
        _ => {
            eprint!("{}", USAGE_SYNC);
            2
        }
    }
}

/// `spiral sync enqueue <owner/name> --delivery <id> [...]` — the one
/// received event's batched enqueue (the burst path's shape: the store's
/// one-commit batch; a burst is the caller batching more rows).
fn run_enqueue(argv: &[String]) -> i32 {
    let (rest, home, bad) = flags(&argv[1..]);
    if bad != 0 {
        eprint!("{}", USAGE_SYNC);
        return 2;
    }
    let Some(repo) = rest.first().cloned() else {
        eprint!("{}", USAGE_SYNC);
        return 2;
    };
    let mut input = None::<SourceRowInput>;
    let mut i = 1;
    while i < rest.len() {
        match rest[i].as_str() {
            "--delivery" => match (input.as_mut(), rest.get(i + 1)) {
                (None, Some(value)) => {
                    input = Some(SourceRowInput::new(
                        value.clone(),
                        "push",
                        InboxEventKind::Push,
                    ));
                    i += 2;
                }
                (Some(_existing), Some(_value)) => {
                    eprint!("{}", USAGE_SYNC);
                    return 2;
                }
                _ => {
                    eprint!("{}", USAGE_SYNC);
                    return 2;
                }
            },
            "--event" => {
                let Some(value) = rest.get(i + 1) else {
                    eprint!("{}", USAGE_SYNC);
                    return 2;
                };
                let kind = event_kind_of(value);
                match input.as_mut() {
                    None => input = Some(SourceRowInput::new(String::new(), value.clone(), kind)),
                    Some(row) => {
                        row.event = value.clone();
                        row.kind = kind;
                    }
                }
                i += 2;
            }
            "--action" => match (input.as_mut(), rest.get(i + 1)) {
                (Some(row), Some(value)) => {
                    row.action = Some(value.clone());
                    i += 2;
                }
                _ => {
                    eprint!("{}", USAGE_SYNC);
                    return 2;
                }
            },
            "--head" => match (input.as_mut(), rest.get(i + 1)) {
                (Some(row), Some(value)) => {
                    row.head = Some(value.clone());
                    i += 2;
                }
                _ => {
                    eprint!("{}", USAGE_SYNC);
                    return 2;
                }
            },
            "--body-file" => match (input.as_mut(), rest.get(i + 1)) {
                (Some(row), Some(value)) => {
                    match std::fs::read_to_string(value) {
                        Ok(text) => row.body = Some(text),
                        Err(e) => {
                            eprintln!("spiral sync: the body file reads not: {e}");
                            return 1;
                        }
                    }
                    i += 2;
                }
                _ => {
                    eprint!("{}", USAGE_SYNC);
                    return 2;
                }
            },
            _ => {
                eprint!("{}", USAGE_SYNC);
                return 2;
            }
        }
    }
    let Some(input) = input.filter(|row| !row.delivery.is_empty()) else {
        eprint!("{}", USAGE_SYNC);
        return 2;
    };
    let (_, sync) = store_of(home.clone());
    match sync.enqueue_batch(&repo, &[input], now_epoch(), None) {
        Ok(rows) => {
            println!(
                "{}",
                serde_json::json!({
                    "ok": true,
                    "repo": repo,
                    "enqueued": rows.len(),
                    "first_seq": rows.first().map(|row| row.seq),
                    "last_seq": rows.last().map(|row| row.seq),
                })
            );
            0
        }
        Err(e) => {
            eprintln!("spiral sync: enqueue failed: {e}");
            1
        }
    }
}

/// `spiral sync coalesce <owner/name>` — one boundary coalescing under
/// the source lock; the dropped count rides the answer.
fn run_coalesce(argv: &[String]) -> i32 {
    let (rest, home, bad) = flags(&argv[1..]);
    if bad != 0 {
        eprint!("{}", USAGE_SYNC);
        return 2;
    }
    let Some(repo) = rest.first().cloned() else {
        eprint!("{}", USAGE_SYNC);
        return 2;
    };
    let (_, sync) = store_of(home.clone());
    match sync.coalesce(&repo) {
        Ok(dropped) => {
            println!(
                "{}",
                serde_json::json!({"ok": true, "repo": repo, "dropped": dropped})
            );
            0
        }
        Err(e) => {
            eprintln!("spiral sync: coalesce failed: {e}");
            1
        }
    }
}

/// `spiral sync reconcile [--repo <owner/name>] [--force] [--limit <n>]`
/// — one bounded pass over the checkout's factory targets.
fn run_reconcile(argv: &[String]) -> i32 {
    let (rest, home, bad) = flags(&argv[1..]);
    if bad != 0 {
        eprint!("{}", USAGE_SYNC);
        return 2;
    }
    let mut repo: Option<String> = None;
    let mut force = false;
    let mut bounds = ReconcileBounds::default();
    let mut i = 0;
    while i < rest.len() {
        match rest[i].as_str() {
            "--repo" => match rest.get(i + 1) {
                Some(value) => {
                    repo = Some(value.clone());
                    i += 2;
                }
                None => {
                    eprint!("{}", USAGE_SYNC);
                    return 2;
                }
            },
            "--force" => {
                force = true;
                i += 1;
            }
            "--limit" => match rest
                .get(i + 1)
                .and_then(|value| value.parse::<usize>().ok())
            {
                Some(limit) => {
                    bounds.cap = limit;
                    i += 2;
                }
                None => {
                    eprint!("{}", USAGE_SYNC);
                    return 2;
                }
            },
            _ => {
                eprint!("{}", USAGE_SYNC);
                return 2;
            }
        }
    }
    let home = home.unwrap_or_else(spiral_home);
    let sync = SyncStore::open(&home);
    if !sync.present() {
        eprintln!("spiral sync: the sync artifact is absent; run `spiral sync up` first");
        return 1;
    }

    // The factory's targets (the reconcile works over them the reactor
    // does; a factory that does not read stops here).
    let (factory, _invariants, version) = match load_factory(Path::new(".")) {
        Ok(bundle) => bundle,
        Err(e) => {
            eprintln!("spiral sync: {e}");
            return 2;
        }
    };
    let targets: Vec<_> = factory
        .target
        .iter()
        .filter(|target| repo.as_deref().is_none_or(|name| target.repo == name))
        .cloned()
        .collect();
    let store = match TraceStore::open(&home) {
        Ok(store) => store,
        Err(e) => {
            eprintln!("spiral sync: trace store open failed: {e}");
            return 1;
        }
    };
    let views = match spiral_exec::ingest_github::views_from_store(&store) {
        Ok(views) => views,
        Err(e) => {
            eprintln!("spiral sync: could not fold work items: {e}");
            return 1;
        }
    };
    let gh = spiral_exec::github::GhCli::new();
    let report = spiral_exec::sync_reconcile::run_reconcile_pass(
        spiral_exec::sync_reconcile::ReconcilePass {
            store: &store,
            sync_store: &sync,
            gh: &gh,
            targets: &targets,
            views: &views,
            bounds,
            force,
            now: now_epoch(),
            now_utc: &now_utc(),
            factory_version: &version,
        },
    );
    match report {
        Ok(report) => {
            if let Some(summary) = &report.summary {
                println!("{summary}");
            }
            if report.busy {
                // The coordination lock is held: retryable.
                return 1;
            }
            if report.has_errors() {
                // Surfaced error rows are the pass's answer, not a
                // failure — exit 0 says the pass ran; the rows are on
                // the record.
            }
            0
        }
        Err(e) => {
            eprintln!("spiral sync: reconcile failed: {e}");
            1
        }
    }
}

fn now_epoch() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|span| span.as_secs_f64())
        .unwrap_or(0.0)
}

/// The pass spans' RFC 3339 UTC spelling (the run command's own shape).
fn now_utc() -> String {
    spiral_core::lifecycle::iso(Some(now_epoch())).unwrap_or_default()
}

const USAGE_SYNC: &str = "usage: spiral sync up|down [--home <dir>]
       spiral sync binding <owner/name> --credential <key-id> [--actor <login>] [--drop-actor <login>] [--remove] [--home <dir>]
       spiral sync status [<owner/name>] [--home <dir>]
       spiral sync actors <owner/name> list|eligible|credential [--members <m1,m2,...>] [--home <dir>]
       spiral sync enqueue <owner/name> --delivery <id> [--event <type>] [--action <name>] [--head <sha>] [--body-file <path>]
       spiral sync coalesce <owner/name> [--home <dir>]
       spiral sync reconcile [--repo <owner/name>] [--force] [--limit <n>] [--home <dir>]

the durable Git sync source (issue #182): up creates or refreshes the
sync artifact (schema, bindings, sources, reconcile state, locks) and
scaffolds the factory targets' bindings, down removes it whole — no
orphans after a rollback; binding is the definition's write (the
credential reference by key id, never a secret; the service-actor
registry is the filter credential lookups, member counts and token
resolutions read); status prints the versioned records (generation,
cursor, claim, inbox) as one JSON line; enqueue is the batched receipt
of one webhook event; coalesce runs the push coalescing once; reconcile
runs one bounded reconciliation pass of the open PR rows (idempotent,
position-paged, rate-limit aware, serialized across replicas — deleted
repositories and removed PRs surface as named sync errors, never
closures). exits 0 on success, 1 on I/O or a held lock (busy is
retryable), 2 on usage
";
