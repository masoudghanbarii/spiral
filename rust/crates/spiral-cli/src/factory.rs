//! `spiral factory check` - validate the factory definition of a checkout
//! (ADR-0001 D9/D14, issue #15, F5): loads `factory/` under `--root`
//! (default: the current directory), and prints one JSON line -
//! `{"ok": true, "version": "…"}` with exit 0, or `{"ok": false,
//! "errors": [...]}` with every problem and exit 2. `scripts/ci.sh full`
//! runs this against the committed factory files. When the definition
//! carries a `[quality_budget]` (spiral #116), the check also enforces
//! it against the codebase: every metric above its limit joins the
//! errors and fails the step, so a PR that regresses a metric cannot
//! pass CI - the verification-pipeline gate.
//!
//! `spiral factory export` (issue #126) serialises the loaded definition
//! back to factory.toml text on stdout - the email-only round-trip an
//! export's consumers rely on (`parse(export(parse(text)))` equals the
//! first parse): a target's `owner` serialises as the email the factory
//! speaks, never an opaque account id, and an owner-less target carries
//! no owner line at all.
//!
//! `spiral factory config-diff` and `spiral factory config-merge` (issue
//! #163) compare the release's default configuration (the checkout's
//! `factory/factory.toml`) against the user's local configuration
//! (`$SPIRAL_HOME/local.toml`): `config-diff` classifies every dotted
//! key as added, removed or changed - the silent-misconfiguration
//! visibility an upgrade needs - and `config-merge` writes the local
//! values on top of the defaults, preserving every intentional
//! customization. The pure logic lives in [`crate::config_diff`].

use serde_json::{json, Value};
use spiral_core::owners::OwnerError;
use spiral_store::factory_files::{
    load_factory, load_factory_with_hints, load_skillset, LoadedFactory,
};
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::config_diff::{self, DiffEntry};
use crate::failure_log::{self, FailureMetadata};
use crate::quality::enforce_quality_budget;
use crate::serve;

/// Run one factory verb; returns the process exit code.
pub fn run(args: &[String]) -> i32 {
    match args.first().map(String::as_str) {
        Some("check") => check(&args[1..]),
        Some("secrets") => secrets(&args[1..]),
        Some("export") => export(&args[1..]),
        Some("validate") => validate(&args[1..]),
        Some("diff") => diff(&args[1..]),
        Some("merge") => merge(&args[1..]),
        Some("config-diff") => config_diff_verb(&args[1..]),
        Some("config-merge") => config_merge(&args[1..]),
        Some("sync") => sync(&args[1..]),
        Some("line") => crate::factory_line::run(&args[1..]),
        // The spec lifecycle verbs (issue #299): the JSON API's ops, the
        // same dispatcher the server routes run.
        Some("spec") => crate::factory_spec::cli(&args[1..]),
        // The hidden QA-only interface (issue #299): one verb, absent
        // from USAGE, running the whole lifecycle in an isolated store.
        Some("qa-spec") => crate::factory_spec::qa_cli(&args[1..]),
        Some(other) => {
            eprintln!(
                "spiral: unrecognized subcommand: factory {other}\n\n{}",
                serve::USAGE
            );
            2
        }
        None => {
            eprintln!(
                "spiral: expected `factory check` (or secrets, validate, diff, merge, sync)\n\n{}",
                serve::USAGE
            );
            2
        }
    }
}

/// `spiral factory secrets [--root <dir>] [--data-root <dir>] [--known a,b]`
/// (issue #470): print the effective secret scope per agent profile for
/// auditing — identifiers only, never values. Uses the same report
/// builder as `GET /api/factory/secrets`. `--known` overrides the store
/// listing with a comma-separated known-identifier set for offline audit.
fn secrets(flags: &[String]) -> i32 {
    let mut root = PathBuf::from(".");
    let mut data_root: Option<PathBuf> = None;
    let mut known: Option<std::collections::BTreeSet<String>> = None;
    let mut i = 0usize;
    while i < flags.len() {
        let flag = flags[i].as_str();
        let Some(value) = flags.get(i + 1) else {
            eprintln!("spiral factory secrets: {flag} requires a value");
            return 2;
        };
        match flag {
            "--root" => root = PathBuf::from(value),
            "--data-root" => data_root = Some(PathBuf::from(value)),
            "--known" => {
                known = Some(
                    value
                        .split(',')
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .collect(),
                );
            }
            other => {
                eprintln!("spiral factory secrets: unrecognized flag: {other}");
                return 2;
            }
        }
        i += 2;
    }
    let data_root = data_root.unwrap_or_else(|| {
        std::env::var_os("SPIRAL_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(spiral_store::trace::spiral_home)
    });
    match crate::factory_secrets::secret_scope_report_value(&root, &data_root, known) {
        Ok(value) => {
            match serde_json::to_string_pretty(&value) {
                Ok(text) => println!("{text}"),
                Err(e) => {
                    eprintln!("spiral factory secrets: serialize report: {e}");
                    return 2;
                }
            }
            0
        }
        Err(message) => {
            let line = json!({"ok": false, "error": "invalid_factory", "message": message});
            println!("{line}");
            2
        }
    }
}

/// One `factory check` over `--root <dir>` (default: the current
/// directory); prints the JSON verdict and returns its exit code.
fn check(flags: &[String]) -> i32 {
    let root = match check_root(flags) {
        Ok(root) => root,
        Err(code) => return code,
    };

    // The file-shape gate (issue #3914): the raw factory and invariants
    // documents check against the shared declarations - the shape rules
    // (one declaration per schema) sit in spiral_core::schema, the same
    // declarations the derived JSON Schema documents come from. The gate
    // runs on the raw documents BEFORE the load, so its field-named
    // verdict rides the report of both outcomes; a readable TOML that
    // breaks a declared shape reports with the field named, and a file
    // that cannot be read or parsed into JSON is the loader's error,
    // never this gate's.
    let shape_errors = file_shape_errors(&root);

    // The load keeps the simplified-loader's migration hints (issue
    // #185): the renames the definition still carries, the credentials
    // omitted, printed with the verdict when the load succeeded.
    match load_factory_with_hints(PathBuf::from(&root).as_path()) {
        Ok(loaded) => {
            let LoadedFactory {
                factory,
                invariants,
                version,
                hints,
            } = loaded;
            let mut errors = match enforce_quality_budget(Path::new(&root), &factory) {
                Ok(Some(errors)) => errors,
                Ok(None) => Vec::new(),
                Err(e) => vec![e],
            };
            // The shape gate's verdict (computed above, issue #3914).
            errors.extend(shape_errors);
            // The spec lifecycle's preflight (issue #299): the check
            // verb and the lifecycle API validate through the one
            // `spiral_core::factory_lifecycle` entry point, so a rule
            // added to the preflight governs both forever.
            errors.extend(spiral_core::factory_lifecycle::preflight_install(
                &factory,
                &invariants,
            ));
            // The skill and principle registries (issue #153): validated
            // with the definition they ship beside. Both directories are
            // optional; any parse, schema or registry problem fails the
            // check - one bad file loads nothing.
            if let Err(e) = load_skillset(Path::new(&root)) {
                errors.extend(e.errors);
            }
            // The directory-dependent half of the owner validation
            // (issue #126): the load's `validate` has already checked
            // email shape; here each declared owner must also resolve
            // against the account directory - active membership, a
            // human account, a connected subscription - every failure
            // collected, never first-fail. A factory without owners
            // never touches the directory, so this check stays
            // CI-safe on checkouts whose home carries no accounts
            // (e.g. the runner's).
            errors.extend(resolution_errors(&factory));
            // The image variants (issue #341): every declared variant's
            // required tools must be present on this build host and meet
            // their minimum versions, so a slim variant fails the check
            // here instead of at image build time.
            errors.extend(build_environment_errors(&factory));
            if errors.is_empty() && hints.is_empty() {
                println!("{}", json!({ "ok": true, "version": version }));
                0
            } else if errors.is_empty() {
                // The migration hints (issue #185): one key, only when
                // the definition still carries something to migrate -
                // the committed definition's JSON keys stay
                // {ok, version} exactly as before.
                println!(
                    "{}",
                    json!({ "ok": true, "version": version, "hints": hints })
                );
                0
            } else {
                println!("{}", json!({ "ok": false, "errors": errors }));
                2
            }
        }
        Err(e) => {
            // The shape gate's verdict (computed above, issue #3914)
            // rides the loader's errors too.
            let mut errors = e.errors;
            errors.extend(shape_errors);
            println!("{}", json!({ "ok": false, "errors": errors }));
            2
        }
    }
}

/// The factory definition serialised to factory.toml text on stdout
/// (issue #126): the round-trip an export's consumers rely on. Exit 0
/// with the TOML body, 2 when the definition does not load or cannot
/// be serialised (the error named, never a partial document).
fn export(flags: &[String]) -> i32 {
    let root = match check_root(flags) {
        Ok(root) => root,
        Err(code) => return code,
    };
    // The load keeps the simplified-loader's migration hints (issue
    // #185): they go to stderr, never into the stdout body the
    // export's consumers parse as pure TOML.
    match load_factory_with_hints(PathBuf::from(&root).as_path()) {
        Ok(LoadedFactory {
            factory,
            invariants: _,
            version: _,
            hints,
        }) => {
            for hint in &hints {
                eprintln!("spiral factory export: {hint}");
            }
            match factory.to_toml() {
                Ok(body) => {
                    println!("{body}");
                    0
                }
                Err(message) => {
                    println!("{}", json!({ "ok": false, "errors": vec![message] }));
                    2
                }
            }
        }
        Err(e) => {
            println!("{}", json!({ "ok": false, "errors": e.errors }));
            2
        }
    }
}

// -------------------------------------------------- issue #163: the
// release defaults versus the local configuration

/// `spiral factory config-diff` (issue #163): the release's default
/// configuration (`factory/factory.toml` under `--root`) against the
/// user's local configuration (`$SPIRAL_HOME/local.toml`) as one JSON
/// line - every dotted key classified added (the local file carries it,
/// the defaults do not), removed (the defaults carry it, the local file
/// does not) or changed (both carry it, different values). Exit 0 when
/// the two agree, 2 on disagreement or a load error: the
/// silent-misconfiguration visibility an upgrade needs.
fn config_diff_verb(flags: &[String]) -> i32 {
    let root = match config_root(flags) {
        Ok(root) => root,
        Err(code) => return code,
    };
    let defaults = match defaults_text(&root) {
        Ok(text) => text,
        Err(message) => return config_error(&message),
    };
    let local = match local_text() {
        Ok(Some(text)) => text,
        Ok(None) => String::new(),
        Err(message) => return config_error(&message),
    };
    let entries = match config_diff::diff_entries(&defaults, &local) {
        Ok(entries) => entries,
        Err(message) => return config_error(&message),
    };
    let summary = config_diff::DiffSummary::of(&entries);
    let ok = summary.clean;
    let diff: Vec<Value> = entries.iter().map(DiffEntry::to_json).collect();
    println!(
        "{}",
        json!({ "ok": ok, "summary": summary.to_json(), "diff": diff })
    );
    if ok {
        0
    } else {
        2
    }
}

/// `spiral factory config-merge` (issue #163): the release defaults
/// with the local configuration's values on top - one JSON verdict
/// line, then the merged TOML document on stdout: every local value
/// preserved, every default the local file does not carry filled in,
/// nothing clobbered. Exit 0 when the merge completed, 2 on a load or
/// parse error.
fn config_merge(flags: &[String]) -> i32 {
    let root = match config_root(flags) {
        Ok(root) => root,
        Err(code) => return code,
    };
    let defaults = match defaults_text(&root) {
        Ok(text) => text,
        Err(message) => return config_error(&message),
    };
    let local = match local_text() {
        Ok(Some(text)) => text,
        Ok(None) => String::new(),
        Err(message) => return config_error(&message),
    };
    let merged = match config_diff::merge_defaults(&defaults, &local) {
        Ok(merged) => merged,
        Err(message) => return config_error(&message),
    };
    let added = match config_diff::added_defaults(&defaults, &local) {
        Ok(added) => added,
        Err(message) => return config_error(&message),
    };
    println!(
        "{}",
        json!({ "ok": true, "merged": true, "added_defaults": added })
    );
    print!("{merged}");
    0
}

/// The defaults text: `factory/factory.toml` of the checkout (the
/// release's default configuration, loaded and re-serialised through
/// the schema so both sides of the diff speak the same field names).
fn defaults_text(root: &str) -> Result<String, String> {
    let (factory, _, _) = load_factory(Path::new(root)).map_err(|e| e.errors.join("; "))?;
    factory
        .to_toml()
        .map_err(|e| format!("factory.toml could not be read: {e}"))
}

/// The user's local configuration text: `local.toml` under the spiral
/// home when it exists, empty when it does not (a fresh home simply has
/// nothing to diverge from). `Err` is only an unreadable file.
fn local_text() -> Result<Option<String>, String> {
    let path = spiral_store::trace::spiral_home().join("local.toml");
    match std::fs::read_to_string(&path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("could not read local.toml: {e}")),
    }
}

/// The one-line config error shape: `{"ok": false, "errors": [message]}`
/// and exit 2.
fn config_error(message: &str) -> i32 {
    println!("{}", json!({ "ok": false, "errors": vec![message] }));
    2
}

/// The `--root` extraction of the config verbs: the shared flag parser
/// allowed only `--root` through (issue #163's verbs take no other
/// flag - a `--force` on a config-diff is no less a usage error than a
/// `--port`).
fn config_root(flags: &[String]) -> Result<String, i32> {
    verb_flags(flags, "config", &["root"]).map(|(root, ..)| root)
}

/// The parsed flags of one factory verb: `(--root, --against, --out,
/// --force, --strict)` - the value flags optional, the two switches
/// boolean.
pub(crate) type VerbFlags = (String, Option<String>, Option<String>, bool, bool);

/// The `--root` extraction shared by `check` and `export`: the one
/// shared flag parser allowed only `--root` through - a `--strict` or
/// `--force` on a check is no less a usage error than a `--port`.
/// The file-shape gate's verdict (issue #3914): the raw `factory.toml`
/// and `invariants.toml` documents go through the shared declarations in
/// [`spiral_core::schema`] - one declaration per schema, the same that
/// derives their JSON Schema documents. Every broken declared shape
/// reports with the field named (the check's own error idiom); a file
/// that cannot be read or parsed into JSON is the loader's business and
/// the gate stays quiet beside it.
fn file_shape_errors(root: &str) -> Vec<String> {
    let declarations = [
        ("factory.toml", spiral_core::schema::factory_file_shape()),
        (
            "invariants.toml",
            spiral_core::schema::invariants_file_shape(),
        ),
    ];
    let mut errors = Vec::new();
    for (file, declaration) in declarations {
        let path = Path::new(root).join("factory").join(file);
        let Ok(text) = std::fs::read_to_string(&path) else {
            // No file (or unreadable): the loader's verdict covers it.
            continue;
        };
        let document = toml::from_str::<toml::Value>(&text)
            .ok()
            .and_then(|document| serde_json::to_value(&document).ok());
        let Some(document) = document else {
            continue;
        };
        if let Err(verdict) = declaration.validate(&document) {
            match verdict {
                spiral_core::schema::SchemaError::Mismatch { field, reason, .. } => {
                    errors.push(format!("{file}: {field}, {reason}"));
                }
                other => errors.push(format!("{file}: {other}")),
            }
        }
    }
    errors
}

fn check_root(flags: &[String]) -> Result<String, i32> {
    verb_flags(flags, "check", &["root"]).map(|(root, ..)| root)
}

/// The flags the validate/diff/merge verbs speak, one shared parser:
/// every flag outside `allowed` is a usage error (nothing silent, the
/// contract `check`'s tests pin), and every repeated value flag refuses
/// the second value (one meaning per flag). Returns [`VerbFlags`].
fn verb_flags(flags: &[String], verb: &str, allowed: &[&str]) -> Result<VerbFlags, i32> {
    let mut root = String::from(".");
    let mut against: Option<String> = None;
    let mut out: Option<String> = None;
    let mut force = false;
    let mut strict = false;
    let mut i = 0usize;
    while i < flags.len() {
        let flag = flags[i].clone();
        i += 1;
        match flag.as_str() {
            "--force" => {
                if !allowed.contains(&"force") {
                    eprintln!("spiral factory {verb}: unrecognized flag: {flag}");
                    return Err(2);
                }
                force = true;
            }
            "--strict" => {
                if !allowed.contains(&"strict") {
                    eprintln!("spiral factory {verb}: unrecognized flag: {flag}");
                    return Err(2);
                }
                strict = true;
            }
            "--root" | "--against" | "--out" => {
                let name = flag.trim_start_matches('-').to_string();
                if !allowed.contains(&name.as_str()) {
                    eprintln!("spiral factory {verb}: unrecognized flag: {flag}");
                    return Err(2);
                }
                let value = match flags.get(i) {
                    Some(value) => {
                        i += 1;
                        value.clone()
                    }
                    None => {
                        eprintln!("spiral factory {verb}: {name} requires a value");
                        return Err(2);
                    }
                };
                let slot = match flag.as_str() {
                    "--root" => &mut root,
                    "--against" => against.get_or_insert_with(String::new),
                    _ => out.get_or_insert_with(String::new),
                };
                if flag != "--root" && !slot.is_empty() {
                    eprintln!("spiral factory {verb}: --{name} is given more than once");
                    return Err(2);
                }
                *slot = value;
            }
            other => match other.strip_prefix("--root=") {
                Some(value) if allowed.contains(&"root") => root = value.to_string(),
                Some(_) => {
                    eprintln!("spiral factory {verb}: unrecognized flag: {other}");
                    return Err(2);
                }
                None => match other.strip_prefix("--against=") {
                    Some(value) if allowed.contains(&"against") => {
                        against = Some(value.to_string())
                    }
                    Some(_) => {
                        eprintln!("spiral factory {verb}: unrecognized flag: {other}");
                        return Err(2);
                    }
                    None => match other.strip_prefix("--out=") {
                        Some(value) if allowed.contains(&"out") => out = Some(value.to_string()),
                        _ => {
                            eprintln!("spiral factory {verb}: unrecognized flag: {other}");
                            return Err(2);
                        }
                    },
                },
            },
        }
    }
    if root.is_empty() {
        eprintln!("spiral factory {verb}: --root requires a value");
        return Err(2);
    }
    Ok((root, against, out, force, strict))
}

/// The owner resolution errors of the factory's declared owners
/// (issue #126), from the spiral home's account directory: one message
/// per unresolved target - `owner directory: target "repo" …` - every
/// target walked, none short-circuiting. A home whose directory cannot
/// read at all joins as one error too: fail-closed, the shape of
/// never silently accepting an owner the directory says nothing about.
fn resolution_errors(factory: &spiral_core::factory::Factory) -> Vec<String> {
    if !factory.target.iter().any(|target| target.owner.is_some()) {
        return Vec::new();
    }
    let directory = match spiral_store::owner_directory::OwnerDirectory::default_store() {
        Ok(directory) => directory,
        Err(e) => {
            return vec![format!(
                "owner directory: cannot open the account directory: {e}"
            )];
        }
    };
    let accounts = match directory.accounts() {
        Ok(accounts) => accounts,
        Err(e) => {
            return vec![format!(
                "owner directory: cannot read the account directory: {e}"
            )];
        }
    };
    let resolutions = match spiral_core::owners::AccountDirectory::build(accounts) {
        Ok(built) => built.resolve_targets(factory),
        Err(message) => {
            return vec![message];
        }
    };
    resolutions
        .failures
        .into_iter()
        .map(|(target, error)| render_resolution_error(&target, &error))
        .collect()
}

/// The one-line spelling of one unresolved owner (issue #126).
fn render_resolution_error(target: &str, error: &OwnerError) -> String {
    format!("owner directory: target {target:?} owner: {error}")
}

// -------------------------------------------------- issue #215: the
// pipeline definition's validate / diff / merge verbs

/// `spiral factory validate [--root <dir>] [--strict]` (issue #215): the
/// schema-first definition check - the same load, budget enforcement and
/// owner resolution `check` runs, plus the cross-field warnings of the
/// parked sections (a section configured while its capability stands
/// off). Every error names its full field path and a concrete example of
/// a valid value; the JSON line carries both `errors` and `warnings`, so
/// a definition with only parked sections stays `ok: true` (exit 0) -
/// `--strict` turns the warnings into failures (exit 2) for the CI or
/// pre-restart gate that wants the parked half-configuration refused
/// too.
fn validate(flags: &[String]) -> i32 {
    let (root, _, _, _, strict) = match verb_flags(flags, "validate", &["root", "strict"]) {
        Ok(parsed) => parsed,
        Err(code) => return code,
    };

    match load_factory(PathBuf::from(&root).as_path()) {
        Ok((factory, _, version)) => {
            let mut errors = match enforce_quality_budget(Path::new(&root), &factory) {
                Ok(Some(errors)) => errors,
                Ok(None) => Vec::new(),
                Err(e) => vec![e],
            };
            errors.extend(resolution_errors(&factory));
            let warnings = spiral_core::factory::warnings(&factory);
            if errors.is_empty() && (warnings.is_empty() || !strict) {
                println!(
                    "{}",
                    json!({ "ok": true, "version": version, "errors": Vec::<String>::new(), "warnings": warnings })
                );
                0
            } else {
                println!(
                    "{}",
                    json!({ "ok": false, "errors": errors, "warnings": warnings })
                );
                2
            }
        }
        Err(e) => {
            println!(
                "{}",
                json!({ "ok": false, "errors": e.errors, "warnings": Vec::<String>::new() })
            );
            2
        }
    }
}

/// The definition texts of the two sides of a diff or a merge: the local
/// definition under `--root` (`factory/factory.toml`) and the reference
/// one at the `--against` path (a `factory.toml` file, a `factory/`
/// directory, or a checkout root holding `factory/`). Errors name the
/// path and the fact - the reader never guesses what was missing.
fn side_texts(root: &str, against: &str) -> Result<(String, String), String> {
    let local = PathBuf::from(root).join("factory").join("factory.toml");
    let local = std::fs::read_to_string(&local).map_err(|e| {
        format!(
            "the local factory.toml ({}, and it is required): {e}",
            local.display()
        )
    })?;
    let reference_path = PathBuf::from(against);
    let reference_path = if reference_path.is_dir() {
        let inner = reference_path.join("factory").join("factory.toml");
        if inner.is_file() {
            inner
        } else {
            reference_path.join("factory.toml")
        }
    } else {
        reference_path
    };
    let reference = std::fs::read_to_string(&reference_path).map_err(|e| {
        format!(
            "the reference factory.toml ({}, --against): {e}",
            reference_path.display()
        )
    })?;
    Ok((local, reference))
}

/// The side texts for `diff`/`merge`, with the parsed flags and the
/// `--against` requirement enforced (a diff without a reference is a
/// usage error, not an empty report). Returns the full flag tuple plus
/// the two definition texts, so each verb reads only the flags it
/// speaks (`diff`: none beyond `--root`/`--against`; `merge`: `--out`
/// and `--force` too) and the flags of the process are parsed once.
fn diff_merge_texts(flags: &[String], verb: &str) -> Result<(VerbFlags, (String, String)), i32> {
    let allowed: &[&str] = if verb == "merge" {
        &["root", "against", "out", "force"]
    } else {
        &["root", "against"]
    };
    let parsed = verb_flags(flags, verb, allowed)?;
    let (root, against, ..) = parsed.clone();
    match against {
        Some(against) => match side_texts(&root, &against) {
            Ok(pair) => Ok((parsed, pair)),
            Err(message) => {
                println!("{}", json!({ "ok": false, "errors": vec![message] }));
                Err(2)
            }
        },
        None => {
            eprintln!("spiral factory {verb}: --against <path> is required");
            Err(2)
        }
    }
}

/// `spiral factory diff --against <path> [--root <dir>]` (issue #215):
/// the leaf-path differences between the local pipeline definition and
/// the reference one - added, removed and changed, every entry with both
/// values named. The exit reflects diff(1)'s contract: 0 when the
/// definitions place no leaf differently, 1 when they do (the machine
/// gateable signal), 2 when either side cannot be read.
fn diff(flags: &[String]) -> i32 {
    let (_, (local, reference)) = match diff_merge_texts(flags, "diff") {
        Ok(parsed) => parsed,
        Err(code) => return code,
    };
    match spiral_core::factory_diff::diff(&local, &reference) {
        Ok(report) => {
            let same = report.is_empty();
            println!(
                "{}",
                json!({
                    "ok": true,
                    "same": same,
                    "added": added_removed_json(&report.added),
                    "removed": added_removed_json(&report.removed),
                    "changed": report.changed.iter().map(|(path, change)| json!({
                        "path": path,
                        "local": spiral_core::factory_diff::value_to_json(change.local.as_ref()),
                        "reference": spiral_core::factory_diff::value_to_json(change.reference.as_ref()),
                    })).collect::<Vec<_>>(),
                })
            );
            if same {
                0
            } else {
                1
            }
        }
        Err(message) => {
            println!("{}", json!({ "ok": false, "errors": vec![message] }));
            2
        }
    }
}

/// One `added`/`removed` entry as JSON: the path with the value at it.
fn added_removed_json(
    entries: &std::collections::BTreeMap<String, toml::Value>,
) -> Vec<serde_json::Value> {
    entries
        .iter()
        .map(|(path, value)| {
            json!({
                "path": path,
                "value": spiral_core::factory_diff::value_to_json(Some(value)),
            })
        })
        .collect()
}

/// The `preserved` entries as JSON: the path with both values (local and
/// reference) - the manual-review list the merge reports.
fn preserved_json(
    entries: &[(String, spiral_core::factory_diff::ValueChange)],
) -> Vec<serde_json::Value> {
    entries
        .iter()
        .map(|(path, change)| {
            json!({
                "path": path,
                "local": spiral_core::factory_diff::value_to_json(change.local.as_ref()),
                "reference": spiral_core::factory_diff::value_to_json(change.reference.as_ref()),
            })
        })
        .collect()
}

/// `spiral factory merge --against <path> [--root <dir>] [--out <file>]
/// [--force]` (issue #215): the reference's new defaults applied into
/// the local definition, every local customization preserved and
/// reported (`preserved` names the path with both values, the manual
/// review list), every local-only field carried through and flagged.
/// The merged definition goes to stdout as TOML text (`--out` writes it
/// to a file; an existing file needs `--force`, nothing is overwritten
/// silently). Exit 2 when either side cannot be read or the merge
/// cannot be serialised - never a partial document.
fn merge(flags: &[String]) -> i32 {
    let ((_, _, out, force, _), (local, reference)) = match diff_merge_texts(flags, "merge") {
        Ok(parsed) => parsed,
        Err(code) => return code,
    };
    let merged = match spiral_core::factory_diff::merge(&local, &reference) {
        Ok(merged) => merged,
        Err(message) => {
            println!("{}", json!({ "ok": false, "errors": vec![message] }));
            return 2;
        }
    };
    let text = match spiral_core::factory_diff::merged_toml(&merged.merged) {
        Ok(text) => text,
        Err(message) => {
            println!("{}", json!({ "ok": false, "errors": vec![message] }));
            return 2;
        }
    };
    if let Some(out) = out {
        let path = PathBuf::from(&out);
        if path.exists() && !force {
            println!(
                "{}",
                json!({ "ok": false, "errors": vec![format!(
                    "the merge target {out} exists - pass --force to overwrite it deliberately"
                )] })
            );
            return 2;
        }
        if let Err(e) = std::fs::write(&path, &text) {
            println!(
                "{}",
                json!({ "ok": false, "errors": vec![format!("cannot write {out}: {e}")] })
            );
            return 2;
        }
        println!(
            "{}",
            json!({
                "ok": true,
                "merged": out,
                "applied": merged.applied,
                "preserved": preserved_json(&merged.preserved),
                "local_only": merged.local_only,
            })
        );
    } else {
        println!(
            "{}",
            json!({
                "ok": true,
                "applied": merged.applied,
                "preserved": preserved_json(&merged.preserved),
                "local_only": merged.local_only,
                "merged_toml": text,
            })
        );
    }
    0
}

// -------------------------------------------------- issue #196: the
// live-settings sync verb

/// `spiral factory sync [--live <file>] [--write] [--seed] [--root <dir>]
/// [--out <file>]` (issue #196): the definition's reapplication against
/// the live workspace settings. The dry-run (default) prints the report
/// what apply WOULD write and what it WOULD preserve, one entry per
/// setting - and writes nothing. `--write` (which needs `--live`, the
/// file to apply onto) rewrites the live file in the canonical settings
/// text, and ONLY when the report moves something: a no-op plan writes
/// nothing, so a settings file without declared-threshold changes stays
/// byte-identical on disk. `--seed` is the first-load direction: the
/// live values materialize into fields the definition lacks, and the
/// seeded definition prints as factory.toml text on stdout (`--out`
/// writes it to a file an existing one needs `--force` to overwrite) -
/// nothing overwrites the configuration silently. Exits 0 on success,
/// 2 on usage, a definition that loads not, or an unreadable live file.
fn sync(flags: &[String]) -> i32 {
    let mut root = String::from(".");
    let mut live: Option<String> = None;
    let mut out: Option<String> = None;
    let mut write = false;
    let mut seed = false;
    let mut force = false;
    let mut i = 0usize;
    while i < flags.len() {
        let flag = flags[i].clone();
        i += 1;
        match flag.as_str() {
            "--root" | "--live" | "--out" => {
                let Some(value) = flags.get(i) else {
                    eprintln!("spiral factory sync: {flag} needs a value");
                    return 2;
                };
                match flag.as_str() {
                    "--root" => root = value.clone(),
                    "--live" => live = Some(value.clone()),
                    "--out" => out = Some(value.clone()),
                    _ => unreachable!(),
                }
                i += 1;
            }
            "--write" => write = true,
            "--seed" => seed = true,
            "--force" => force = true,
            other => {
                eprintln!("spiral factory sync: unrecognized flag: {other}");
                return 2;
            }
        }
    }
    if write && live.is_none() {
        eprintln!("spiral factory sync: --write needs --live <file> (nothing to apply onto)");
        return 2;
    }
    if out.is_some() && !seed {
        eprintln!("spiral factory sync: --out writes the seeded definition, needs --seed");
        return 2;
    }
    if seed && live.is_none() {
        eprintln!(
            "spiral factory sync: --seed needs --live <file> (no live snapshot to seed from)"
        );
        return 2;
    }

    let mut factory = match load_factory(PathBuf::from(&root).as_path()) {
        Ok((factory, _, _)) => factory,
        Err(e) => {
            println!("{}", json!({"ok": false, "errors": [e.to_string()]}));
            return 2;
        }
    };

    // The live snapshot: the named file's text, or the empty snapshot
    // when none is named (sync then reports the preserve posture with
    // nothing live to preserve).
    let live_settings = if let Some(path) = &live {
        match std::fs::read_to_string(path) {
            Ok(text) => match spiral_core::settings_sync::parse_settings_text(&text) {
                Ok(settings) => settings,
                Err(message) => {
                    println!("{}", json!({"ok": false, "errors": [message]}));
                    return 2;
                }
            },
            Err(e) => {
                println!(
                    "{}",
                    json!({"ok": false, "errors": [format!("live settings {path:?}: {e}")]})
                );
                return 2;
            }
        }
    } else {
        spiral_core::settings_sync::LiveSettings::default()
    };

    // The seed direction: live values into the fields the definition
    // lacks, reported as the fields it materialized, the definition as
    // TOML text (stdout, or --out).
    if seed {
        let seeded =
            spiral_core::settings_sync::seed_definition_from_live(&mut factory, &live_settings);
        let text = match factory.to_toml() {
            Ok(text) => text,
            Err(message) => {
                println!("{}", json!({"ok": false, "errors": [message]}));
                return 2;
            }
        };
        if let Some(path) = &out {
            if Path::new(path).exists() && !force {
                eprintln!("spiral factory sync: {path} exists - pass --force to overwrite");
                return 2;
            }
            if let Err(e) = std::fs::write(path, &text) {
                println!(
                    "{}",
                    json!({"ok": false, "errors": [format!("write {path:?}: {e}")]})
                );
                return 2;
            }
            println!(
                "{}",
                json!({"ok": true, "seeded": seeded, "wrote": path, "toml": text})
            );
        } else {
            println!("{}", json!({"ok": true, "seeded": seeded, "toml": text}));
        }
        return 0;
    }

    // The apply direction: the report of the one decision (declared →
    // written, undeclared → preserved), everything else derived from it.
    let result = spiral_core::settings_sync::sync(&factory, &live_settings);
    let live_toml = spiral_core::settings_sync::settings_toml(&result.live);

    // The write half: only a report that moves something touches the
    // file - nothing written, nothing bumped, bytes preserved (the
    // no-op discipline the apply path holds).
    let moved = result.report.actions.iter().any(|action| {
        matches!(
            action,
            spiral_core::settings_sync::SettingAction::Written { .. }
        )
    }) || !result.report.fleets_written.is_empty();
    let mut wrote: Option<String> = None;
    if write {
        // An unchanged report writes nothing: the file's bytes stay
        // exactly as they were.
        if let (true, Some(path)) = (moved, live.as_ref()) {
            if let Err(e) = std::fs::write(path, &live_toml) {
                println!(
                    "{}",
                    json!({"ok": false, "errors": [format!("write {path:?}: {e}")]})
                );
                return 2;
            }
            wrote = Some(path.clone());
        }
    }

    let actions = result
        .report
        .actions
        .iter()
        .map(|action| match action {
            spiral_core::settings_sync::SettingAction::Written {
                key,
                declared_to,
                from,
            } => json!({
                "action": "written",
                "key": key,
                "declared": declared_to,
                "from": from,
            }),
            spiral_core::settings_sync::SettingAction::Preserved { key, live } => json!({
                "action": "preserved",
                "key": key,
                "live": live,
            }),
        })
        .collect::<Vec<_>>();
    println!(
        "{}",
        json!({
            "ok": true,
            "dry_run": !write,
            "wrote": wrote,
            "moved": moved,
            "actions": actions,
            "fleets_written": result.report.fleets_written,
            "fleets_preserved": result.report.fleets_preserved,
            "live_toml": live_toml,
        })
    );
    0
}

fn build_environment_errors(factory: &spiral_core::factory::Factory) -> Vec<String> {
    if factory.image_variants.is_empty() {
        return Vec::new();
    }
    let errors = spiral_core::image_variant::validate_build_environment(
        factory,
        |tool: &spiral_core::factory::RequiredTool| probe_tool(tool),
    )
    .err()
    .unwrap_or_default();
    errors
        .into_iter()
        .map(|error| {
            format!(
                "image variant {:?}: {}",
                error.variant_name,
                error
                    .tool_name
                    .map(|tool| format!("{tool:?}: {}", error.message))
                    .unwrap_or_else(|| error.message)
            )
        })
        .collect()
}

fn probe_tool(tool: &spiral_core::factory::RequiredTool) -> Result<(), String> {
    let output = Command::new(&tool.name).arg("--version").output();
    let output = match output {
        Ok(output) => output,
        Err(e) => {
            // Log copy boundary: metadata only; user-facing JSON keeps `Err` below.
            failure_log::log_failure(&FailureMetadata::new("factory.check", -1, 0, 0));
            return Err(format!("not found (cannot run: {e})"));
        }
    };
    if !output.status.success() {
        failure_log::log_failure(&FailureMetadata::from_output("factory.check", &output));
        return Err(format!(
            "present but failed `--version` (exit {})",
            output
                .status
                .code()
                .map(|code| code.to_string())
                .unwrap_or_else(|| "signal".to_string())
        ));
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let version = first_version(&text).ok_or_else(|| {
        format!(
            "present but no version found in its --version output ({})",
            text.trim()
        )
    })?;
    match tool.min_version.as_deref() {
        Some(constraint)
            if !spiral_core::image_variant::meets_version_constraint(&version, constraint) =>
        {
            Err(format!(
                "version {version} is below the minimum {constraint}"
            ))
        }
        _ => Ok(()),
    }
}

fn first_version(text: &str) -> Option<String> {
    for token in text.split_whitespace() {
        let cleaned = token.trim_start_matches('v');
        if cleaned.contains('.') && cleaned.chars().all(|c| c.is_ascii_digit() || c == '.') {
            return Some(cleaned.to_string());
        }
    }
    None
}

#[cfg(test)]
mod sync_tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SERIAL: AtomicU64 = AtomicU64::new(0);

    /// A temporary repo root carrying a validating definition (the
    /// budgets under the invariants' ceilings, one target) that
    /// declares exactly the concurrency - no thresholds, no fleets.
    fn root(declared_max: u64) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "spiral-cli-sync-{}-{}",
            std::process::id(),
            SERIAL.fetch_add(1, Ordering::Relaxed),
        ));
        // An old run whose process had this id may have left its folder.
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("factory")).expect("the factory dir");
        fs::write(
            dir.join("factory/factory.toml"),
            format!(
                "schema = 1\ntrusted_authors = [\"a@spiral.dev\"]\n\
                 max_simultaneous_runs = {declared_max}\n\
                 [modes]\nverify = \"on\"\nrelease = \"shadow\"\nrollback = \"shadow\"\n\
                 improve = \"shadow\"\nintake = \"off\"\n\
                 [promotion]\nafter = 5\n\
                 [budgets]\nretries_per_item = 3\nrun_minutes = 60\nruns_per_hour = 10\n\
                 [models]\nchain = [\"m1\"]\n\
                 [release]\nquiet_minutes = 60\n[watch]\nminutes = 10\n\
                 [improve]\nmax_open = 3\ntrial_items = 10\n\
                 [frozen]\npaths = [\".github/workflows/**\", \"factory/invariants.toml\"]\n\
                 [[target]]\nrepo = \"octo/solo\"\ndefault_branch = \"main\"\n\
                 release = \"tag\"\ncd = false\n"
            ),
        )
        .expect("the factory.toml");
        fs::write(
            dir.join("factory/invariants.toml"),
            "schema = 1\n[ceilings]\nretries_per_item = 5\nrun_minutes = 60\nruns_per_hour = 10\n\
             improve_max_open = 5\n[frozen]\npaths = [\".github/workflows/**\", \
             \"factory/invariants.toml\"]\n",
        )
        .expect("the invariants.toml");
        dir
    }

    /// The live settings the tests apply onto: the canonical text with
    /// everything set - a concurrency, both thresholds and a fleet.
    fn live_text() -> String {
        use spiral_core::settings_sync::LiveSettings;
        spiral_core::settings_sync::settings_toml(&LiveSettings {
            max_simultaneous_runs: Some(2),
            review_merge_approvals: Some(1),
            review_park_rejections: Some(2),
            fleets: std::collections::BTreeMap::from([(
                "ops".to_string(),
                vec!["ops@spiral.dev".to_string()],
            )]),
        })
    }

    fn arg_list(root: &std::path::Path, rest: &[&str]) -> Vec<String> {
        let mut args = vec!["--root".to_string(), root.to_string_lossy().into()];
        args.extend(rest.iter().map(|s| s.to_string()));
        args
    }

    /// A fully-equal sync writes nothing: the live file stays
    /// byte-identical on disk (pitfall b, the file-level contract).
    #[test]
    fn a_no_op_write_touches_nothing() {
        let root = root(2);
        let live = root.join("live-settings.toml");
        let text = live_text();
        fs::write(&live, &text).expect("the live file");

        let code = sync(&arg_list(
            &root,
            &["--live", live.to_str().unwrap(), "--write"],
        ));
        assert_eq!(code, 0);
        assert_eq!(
            fs::read_to_string(&live).expect("the live file"),
            text,
            "the no-op write rewrites nothing - byte-identical"
        );
    }

    /// A moved sync writes exactly the declared values over the live
    /// file and PRESERVES what the definition does not declare - the
    /// thresholds and the fleet stay untouched.
    #[test]
    fn a_moved_write_applies_the_declared_and_preserves_the_rest() {
        let root = root(4);
        let live = root.join("live-settings.toml");
        fs::write(&live, live_text()).expect("the live file");

        let code = sync(&arg_list(
            &root,
            &["--live", live.to_str().unwrap(), "--write"],
        ));
        assert_eq!(code, 0);
        let after = fs::read_to_string(&live).expect("the live file after");
        let settings = spiral_core::settings_sync::parse_settings_text(&after)
            .expect("the rewritten file parses");
        assert_eq!(settings.max_simultaneous_runs, Some(4));
        assert_eq!(settings.review_merge_approvals, Some(1));
        assert_eq!(
            settings.fleets.get("ops"),
            Some(&vec!["ops@spiral.dev".to_string()])
        );
    }

    /// `--write` without `--live` refuses (exit 2, nothing touched).
    #[test]
    fn a_write_without_a_live_file_refuses() {
        let root = root(2);
        assert_eq!(sync(&arg_list(&root, &["--write"])), 2);
    }

    /// `--seed` materializes the live values into the fields the
    /// definition lacks; `--out` writes the seeded definition and an
    /// existing file needs `--force`.
    #[test]
    fn the_seed_materializes_the_live_values_and_out_needs_force() {
        use spiral_core::factory::Factory;
        let root = root(2);
        let live = root.join("live-settings.toml");
        fs::write(&live, live_text()).expect("the live file");
        let out = root.join("seeded-factory.toml");

        let code = sync(&arg_list(
            &root,
            &[
                "--seed",
                "--out",
                out.to_str().unwrap(),
                "--live",
                live.to_str().unwrap(),
            ],
        ));
        assert_eq!(code, 0);
        let seeded = fs::read_to_string(&out).expect("the seeded definition");
        let factory = Factory::parse(&seeded).expect("the seeded definition parses");
        assert_eq!(factory.max_simultaneous_runs, Some(2));
        assert_eq!(
            factory
                .review_thresholds
                .as_ref()
                .map(|t| t.merge_approvals),
            Some(Some(1))
        );

        // An existing --out file refuses without --force; with it, the
        // file is overwritten deliberately.
        assert_eq!(
            sync(&arg_list(
                &root,
                &[
                    "--seed",
                    "--out",
                    out.to_str().unwrap(),
                    "--live",
                    live.to_str().unwrap(),
                ]
            )),
            2
        );
        assert_eq!(
            sync(&arg_list(
                &root,
                &[
                    "--seed",
                    "--force",
                    "--out",
                    out.to_str().unwrap(),
                    "--live",
                    live.to_str().unwrap(),
                ]
            )),
            0
        );
    }
}
