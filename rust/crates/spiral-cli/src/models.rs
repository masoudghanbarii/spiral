//! `spiral models plan` - the resolved dispatch plan of a factory's
//! model configuration (issue #254). The chain a run walks is not the
//! chain `factory.toml` declares but its resolution: portable refs,
//! priorities deduplicated, every entry stamped with the funding route
//! it dispatches through, an explicit selection standing alone. This
//! command prints that resolution as one JSON line - the operator's
//! read of what the fleet will dispatch - without touching any store:
//!
//!   {"ok": true, "explicit": null, "plan": [{"model":
//!    "ollama-cloud/glm-5.3-flash:cloud", "route": "subscription",
//!    "origin": "primary"}, ...]}
//!
//! `--model <text>` resolves as the explicit selection: the one
//! entry that stands, the chain not walked - a selection that
//! resolves to nothing is an error in the same line, never a silent
//! fallback. A definition that loads not, or a chain that does not
//! resolve, prints `{"ok": false, "errors": [...]}` and exits 2 (the
//! `factory check` shape), so tooling reads one shape everywhere.
//!
//! `spiral models providers` (issue #352) is the same shape over the
//! factory.toml provider list: each `[[providers]]` entry probed live
//! through the real HTTP transport, printed as one JSON line with its
//! reachability, model count, discovered ids and last probe time:
//!
//!   {"ok": true, "providers": [{"name": "local", "url": ...,
//!    "kind": "local", "reachable": true, "model_count": 3,
//!    "models": ["qwen3:8b", ...], "probed_at": 1765..., "error": null}]}
//!
//! A provider that fails probes still answers its row with
//! `reachable: false` and the error's words - the dead endpoint is
//! reported, never dropped. The exit code stays 0: a dead provider is
//! a fact the operator reads, not a failure of this command.

use serde_json::{json, Value};
use spiral_core::span::ItemRef;
use spiral_store::factory_files::load_factory;
use spiral_store::trace::{spiral_home, AppendStatus, TraceStore};
use std::path::{Path, PathBuf};

/// Run one `models` verb; returns the process exit code.
pub fn run(args: &[String]) -> i32 {
    match args.first().map(String::as_str) {
        Some("plan") => plan(&args[1..]),
        Some("providers") => providers(&args[1..]),
        Some("switch") => switch(&args[1..]),
        Some(other) => {
            eprintln!(
                "spiral: unrecognized subcommand: models {other}\n\n{}",
                crate::serve::USAGE
            );
            2
        }
        None => {
            eprintln!(
                "spiral: expected `models plan`, `models providers` or `models switch`\n\n{}",
                crate::serve::USAGE
            );
            2
        }
    }
}

/// One `models plan` over `--root <dir>` (default: the current
/// directory) and the optional `--model <text>` explicit selection; a
/// flag problem exits 2 before any load.
fn plan(flags: &[String]) -> i32 {
    let mut root = String::from(".");
    let mut explicit: Option<String> = None;
    let mut i = 0;
    while i < flags.len() {
        match flags[i].as_str() {
            "--root" => {
                i += 1;
                match flags.get(i) {
                    Some(value) => root = value.clone(),
                    None => {
                        eprintln!("spiral: --root requires a value");
                        return 2;
                    }
                }
            }
            "--model" => {
                i += 1;
                match flags.get(i) {
                    Some(value) => explicit = Some(value.clone()),
                    None => {
                        eprintln!("spiral: --model requires a value");
                        return 2;
                    }
                }
            }
            other => match other.strip_prefix("--root=") {
                Some(value) => root = value.to_string(),
                None => match other.strip_prefix("--model=") {
                    Some(value) => explicit = Some(value.to_string()),
                    None => {
                        eprintln!("spiral: unrecognized flag: {other}");
                        return 2;
                    }
                },
            },
        }
        i += 1;
    }
    plan_body(Path::new(&root), explicit.as_deref())
}

/// The real body, split for the tests: the resolved plan as one JSON
/// line, exit 0; a load or resolution problem as `{"ok": false,
/// "errors"}`, exit 2.
fn plan_body(root: &Path, explicit: Option<&str>) -> i32 {
    let json = |value: Value| println!("{value}");
    match load_factory(root) {
        Ok((factory, _, version)) => {
            let models = &factory.models;
            let active = spiral_core::model_fallback::active_chain(&models.chain, &models.paused);
            match spiral_core::model_fallback::plan(
                &active,
                explicit,
                &models.routes,
                &models.aliases,
            ) {
                Ok(plan) => {
                    let entries: Vec<Value> = plan
                        .iter()
                        .map(|entry| {
                            json!({
                                "model": entry.model,
                                "route": entry.route.as_str(),
                                "origin": entry.origin.as_str(),
                            })
                        })
                        .collect();
                    let mut body = json!({
                        "ok": true,
                        "version": version,
                        "explicit": explicit,
                        "plan": entries,
                    });
                    // Only a factory that pauses something carries these
                    // (issue #5115); every other keeps the four keys.
                    if !models.paused.is_empty() {
                        body["chain"] = json!(models.chain);
                        body["skipped"] = models
                            .paused
                            .iter()
                            .map(|model| json!({"model": model, "reason": "paused"}))
                            .collect();
                    }
                    json(body);
                    0
                }
                Err(e) => {
                    json(json!({"ok": false, "errors": vec![e.to_string()]}));
                    2
                }
            }
        }
        Err(e) => {
            json(json!({"ok": false, "errors": e.errors}));
            2
        }
    }
}

/// `models switch`: pin one idle or waiting work item to a model of the
/// active chain, or `--clear` the pin (issue #4984). A local command: no
/// served route reaches it.
fn switch(flags: &[String]) -> i32 {
    let (mut item, mut model, mut clear) = (None, None, false);
    let mut root = PathBuf::from(".");
    let mut store = None;
    let mut rest = flags.iter();
    while let Some(flag) = rest.next() {
        if flag == "--clear" {
            clear = true;
            continue;
        }
        let Some(value) = rest.next() else {
            eprintln!("spiral: {flag} requires a value");
            return 2;
        };
        match flag.as_str() {
            "--item" => item = Some(value),
            "--model" => model = Some(value.as_str()),
            "--root" => root = PathBuf::from(value),
            "--store" => store = Some(PathBuf::from(value)),
            other => {
                eprintln!("spiral: unrecognized flag: {other}");
                return 2;
            }
        }
    }
    let item = match item.map(|text| ItemRef::parse(text)) {
        Some(Ok(item)) => item,
        Some(Err(e)) => {
            eprintln!("spiral models: {e}");
            return 2;
        }
        None => {
            eprintln!("spiral models: --item owner/repo#issue is required");
            return 2;
        }
    };
    let model = match (model, clear) {
        (Some(model), false) if !model.is_empty() => model,
        (None, true) => "",
        _ => {
            eprintln!("spiral models: name exactly one of --model <text> or --clear");
            return 2;
        }
    };
    let store = store.unwrap_or_else(spiral_home);
    let (code, report) = switch_body(&root, &store, &item, model);
    println!("{report}");
    code
}

/// The switch itself: the model checked against the chain the runner
/// dispatches, the item's state checked, one span appended. The model the
/// item already has appends nothing.
fn switch_body(root: &Path, store: &Path, item: &ItemRef, model: &str) -> (i32, Value) {
    let refused = |code: i32, why: String| (code, json!({"ok": false, "errors": [why]}));
    let (factory, version) = match load_factory(root) {
        Ok((factory, _, version)) => (factory, version),
        Err(e) => return (2, json!({"ok": false, "errors": e.errors})),
    };
    if !model.is_empty() {
        let chain = match spiral_core::model_fallback::dispatch(&factory.models) {
            Ok(plan) => spiral_core::model_fallback::models_of_plan(&plan),
            Err(e) => return refused(2, e.to_string()),
        };
        if !chain.iter().any(|entry| entry == model) {
            return refused(
                2,
                format!(
                    "{model:?} is not in the active model chain: {}",
                    chain.join(", ")
                ),
            );
        }
    }
    let store = match TraceStore::open(store) {
        Ok(store) => store,
        Err(e) => return refused(1, e.to_string()),
    };
    let spans = match store.read_item_strict(item) {
        Ok(trace) => trace.spans,
        Err(e) => return refused(1, format!("could not read {item}: {e}")),
    };
    let state = spiral_core::state::fold(&spans).state;
    if let Err(why) = spiral_core::model_pin::switchable(state) {
        return refused(2, why);
    }
    let previous = spiral_core::model_pin::pinned(&spans);
    let changed = previous.unwrap_or_default() != model;
    if changed {
        let ts = crate::run::now_utc();
        let span = spiral_core::model_pin::switch_span(item, &spans, model, &version, &ts);
        match store.append(&span) {
            Ok(AppendStatus::Appended) => {}
            Ok(_) => return refused(1, "another switch landed first: run it again".into()),
            Err(e) => return refused(1, e.to_string()),
        }
    }
    (
        0,
        json!({
            "ok": true,
            "item": item.to_string(),
            "model": (!model.is_empty()).then_some(model),
            "previous": previous,
            "changed": changed,
        }),
    )
}

/// One `models providers` over `--root <dir>` (default: the current
/// directory); a flag problem exits 2 before any load.
fn providers(flags: &[String]) -> i32 {
    let mut root = String::from(".");
    let mut i = 0;
    while i < flags.len() {
        match flags[i].as_str() {
            "--root" => {
                i += 1;
                match flags.get(i) {
                    Some(value) => root = value.clone(),
                    None => {
                        eprintln!("spiral: --root requires a value");
                        return 2;
                    }
                }
            }
            other => match other.strip_prefix("--root=") {
                Some(value) => root = value.to_string(),
                None => {
                    eprintln!("spiral: unrecognized flag: {other}");
                    return 2;
                }
            },
        }
        i += 1;
    }
    providers_body(Path::new(&root))
}

/// The real body, split for the tests: the probed provider list as one
/// JSON line, exit 0 - a dead provider is a fact, not a failure of this
/// command. A definition that loads not prints `{"ok": false,
/// "errors"}`, exit 2 (the same shape `plan` answers).
fn providers_body(root: &Path) -> i32 {
    let json = |value: Value| println!("{value}");
    let (factory, _, _version) = match load_factory(root) {
        Ok((factory, _, version)) => (factory, (), version),
        Err(e) => {
            json(json!({"ok": false, "errors": e.errors}));
            return 2;
        }
    };
    if factory.providers.is_empty() {
        json(json!({"ok": true, "providers": []}));
        return 0;
    }
    let transport = spiral_exec::sandbox_http::CurlTransport;
    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let rows: Vec<Value> = factory
        .providers
        .iter()
        .map(|provider| {
            let outcome = spiral_exec::model_discovery::probe(provider, &transport, now_secs);
            let listing = outcome.listing.unwrap_or_else(|| {
                spiral_core::model_discovery::ProviderListing::failed(
                    provider.name.clone(),
                    outcome.error.unwrap_or_else(|| "probe failed".into()),
                    now_secs,
                )
            });
            json!({
                "name": provider.name,
                "url": provider.url,
                "kind": match provider.kind {
                    spiral_core::model_discovery::ProviderKind::Local => "local",
                    spiral_core::model_discovery::ProviderKind::Remote => "remote",
                },
                "reachable": listing.reachable,
                "model_count": listing.models.len(),
                "models": listing.ids(),
                "probed_at": listing.probed_at,
                "error": listing.error,
            })
        })
        .collect();
    json(json!({"ok": true, "providers": rows}));
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_factory(dir: &Path, body: &str) {
        let factory_dir = dir.join("factory");
        std::fs::create_dir_all(&factory_dir).unwrap();
        std::fs::write(factory_dir.join("factory.toml"), body).unwrap();
        std::fs::write(
            factory_dir.join("invariants.toml"),
            "schema = 1\n\n[ceilings]\nretries_per_item = 5\nrun_minutes = 60\nruns_per_hour = 10\nimprove_max_open = 5\n\n[frozen]\npaths = []\n",
        )
        .unwrap();
    }

    /// A definition without a `[[providers]]` table: the discovery read
    /// answers the empty list, exit 0 - nothing to probe.
    #[test]
    fn the_empty_provider_list_answers_the_empty_list() {
        let dir = tempfile::tempdir().unwrap();
        write_factory(
            dir.path(),
            "schema = 1\ntrusted_authors = [\"a@spiral.dev\"]\n\
             [modes]\nverify = \"on\"\nrelease = \"shadow\"\nrollback = \"shadow\"\n\
             improve = \"shadow\"\nintake = \"off\"\n\
             [promotion]\nafter = 5\n\
             [budgets]\nretries_per_item = 3\nrun_minutes = 60\nruns_per_hour = 10\n\
             [models]\nchain = [\"m1\"]\n\
             [release]\nquiet_minutes = 60\n[watch]\nminutes = 10\n\
             [improve]\nmax_open = 3\ntrial_items = 10\n\
             [frozen]\npaths = [\".github/workflows/**\", \"factory/invariants.toml\"]\n\
             [[target]]\nrepo = \"octo/solo\"\ndefault_branch = \"main\"\n\
             release = \"tag\"\ncd = false\n",
        );
        // providers_body prints to stdout; the exit code is the
        // contract the serve API mirrors - the line shape is asserted
        // through the JSON the caller prints, not captured here.
        assert_eq!(providers_body(dir.path()), 0);
    }

    /// A definition that loads not: the `{"ok": false, "errors"}` shape
    /// and exit 2, the same posture `plan` answers.
    #[test]
    fn a_definition_that_loads_not_exits_2() {
        let dir = tempfile::tempdir().unwrap();
        let factory_dir = dir.path().join("factory");
        std::fs::create_dir_all(&factory_dir).unwrap();
        std::fs::write(factory_dir.join("factory.toml"), "not = [valid").unwrap();
        std::fs::write(
            factory_dir.join("invariants.toml"),
            "schema = 1\n\n[ceilings]\nretries_per_item = 5\nrun_minutes = 60\nruns_per_hour = 10\nimprove_max_open = 5\n\n[frozen]\npaths = []\n",
        )
        .unwrap();
        assert_eq!(providers_body(dir.path()), 2);
    }

    /// The flag parser: `--root` without a value exits 2 before any
    /// load.
    #[test]
    fn a_root_without_a_value_exits_2() {
        assert_eq!(providers(&["--root".to_string()]), 2);
    }

    /// An unrecognized flag exits 2.
    #[test]
    fn an_unknown_flag_exits_2() {
        assert_eq!(providers(&["--nope".to_string()]), 2);
    }

    /// Issue #4984: a switch appends one span, a repeat appends none,
    /// and an unknown model or item appends nothing.
    #[test]
    fn switch_pins_an_idle_item_once() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        write_factory(
            dir.path(),
            "schema = 1\ntrusted_authors = [\"a\"]\n\
             [modes]\nverify = \"on\"\nrelease = \"shadow\"\nrollback = \"shadow\"\n\
             improve = \"shadow\"\nintake = \"off\"\n\
             [promotion]\nafter = 5\n\
             [budgets]\nretries_per_item = 3\nrun_minutes = 60\nruns_per_hour = 10\n\
             [models]\nchain = [\"m1\", \"m2\"]\n\
             [release]\nquiet_minutes = 60\n[watch]\nminutes = 10\n\
             [improve]\nmax_open = 3\ntrial_items = 10\n\
             [frozen]\npaths = []\n\
             [[target]]\nrepo = \"octo/solo\"\ndefault_branch = \"main\"\n\
             release = \"tag\"\ncd = false\n",
        );
        let store = dir.path().join("store");
        let item = ItemRef::parse("octo/solo#1")?;
        let trail = TraceStore::open(&store)?;
        let run = |model: &str| switch_body(dir.path(), &store, &item, model);

        assert_eq!(run("m2").0, 2, "no such item");
        let queued = spiral_core::span::Span::new(
            spiral_core::span::span_id("test", "queued"),
            "2026-12-30T00:00:00Z".into(),
            Some(item.clone()),
            None,
            spiral_core::span::Stage::Intake,
            "queued",
            "spiral",
            "v",
            Default::default(),
        );
        trail.append(&queued)?;
        assert_eq!(run("m9").0, 2, "not in the chain");
        let (code, report) = run("m2");
        assert_eq!((code, &report["changed"]), (0, &json!(true)), "{report}");
        assert_eq!(run("m2").1["changed"], false);
        assert_eq!(run("").1["previous"], "m2");
        let switches = trail
            .read_item(&item)
            .spans
            .iter()
            .filter(|span| span.kind == spiral_core::model_pin::KIND_MODEL_SWITCHED)
            .count();
        assert_eq!(switches, 2);
        Ok(())
    }
}
