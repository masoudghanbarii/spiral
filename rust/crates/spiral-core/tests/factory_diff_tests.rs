//! spiral_core::factory_diff — the upgrade-diff tooling for the
//! pipeline definition (issue #215): pure tests over inline TOML, the
//! same shape the factory tests read. The committed `factory/` files
//! are read for the round-trip check (file reads are fine in tests —
//! the D2 purity gate covers `src/` only).

use spiral_core::factory::{warnings, Factory};
use spiral_core::factory_diff::{diff, flatten, merge, merged_toml, value_to_json};
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

/// The checkout root: three levels above this crate.
fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../..")
}

fn committed_factory_text() -> String {
    fs::read_to_string(repo_root().join("factory/factory.toml"))
        .expect("factory/factory.toml exists on the default branch")
}

/// The empty tree is the flatten of the empty document; a doc of one
/// scalar is one leaf that carries no path (a bare scalar is not a
/// definition).
#[test]
fn flatten_folds_tables_to_leaf_paths() {
    let doc: toml::Value = toml::from_str("[a]\nb = 1\n\n[a.c]\nd = \"x\"\n").expect("parses");
    let tree = flatten(&doc);
    let mut expected = BTreeMap::new();
    expected.insert(String::from("a.b"), toml::Value::Integer(1));
    expected.insert(
        String::from("a.c.d"),
        toml::Value::String(String::from("x")),
    );
    assert_eq!(tree, expected);
}

/// An array is one leaf at its own path (the elements are never walked
/// — an array moves as a unit in an upgrading definition); an empty
/// table is its own leaf.
#[test]
fn flatten_treats_arrays_and_empty_tables_as_leaves() {
    let doc: toml::Value =
        toml::from_str("models = [\"m1\", \"m2\"]\n\n[empty]\n").expect("parses");
    let tree = flatten(&doc);
    let paths: Vec<&str> = tree.keys().map(String::as_str).collect();
    assert_eq!(paths, vec!["empty", "models"], "sorted paths, both leaves");
    assert_eq!(
        tree.get("models")
            .and_then(toml::Value::as_array)
            .map(|array| array.len()),
        Some(2),
        "the array moves as one unit"
    );
}

/// The diff of a definition against itself is empty; every difference
/// lands in exactly one bucket with both values named.
#[test]
fn diff_buckets_every_disagreement_by_path() {
    let text = "schema = 1\n\n[modes]\nintake = \"off\"\n[intake_routing]\nroute = \"work\"\n";
    assert!(
        diff(text, text).expect("self diff parses").is_empty(),
        "a definition against itself places no leaf differently"
    );

    let reference =
        "schema = 1\n\n[modes]\nintake = \"on\"\nfresh = true\nnew_table = {x = 7}\n[intake_routing]\nroute = \"also\"\n";
    let report = diff(text, reference).expect("parses");
    assert_eq!(
        report.added.keys().map(String::as_str).collect::<Vec<_>>(),
        vec!["modes.fresh", "modes.new_table.x"],
        "added names leaf paths, tables folded"
    );
    assert!(
        report.removed.is_empty(),
        "no path only the local side carries"
    );
    assert_eq!(
        report
            .changed
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        vec!["intake_routing.route", "modes.intake"],
        "changed names the paths both carry with different values, sorted by path"
    );
    assert!(!report.is_empty());

    // A changed value carries both values named.
    let change = report
        .changed
        .get("intake_routing.route")
        .expect("the changed leaf");
    assert_eq!(
        change.local,
        Some(toml::Value::String(String::from("work")))
    );
    assert_eq!(
        change.reference,
        Some(toml::Value::String(String::from("also")))
    );
    assert_eq!(
        report.changed.get("modes.intake").map(|c| c.local.clone()),
        Some(Some(toml::Value::String(String::from("off"))))
    );

    // A table against a folded one reports the differing leaves, not
    // the table itself.
    let local_two = "[a]\nx = 1\ny = 2\n";
    let reference_two = "[a]\nx = 1\ny = 3\n";
    let report = diff(local_two, reference_two).expect("parses");
    assert_eq!(report.changed.len(), 1, "only the differing leaf");
    assert!(report.added.is_empty() && report.removed.is_empty());
}

/// A text the toml reader cannot parse fails naming the side — the
/// reader never guesses which of the two documents is broken.
#[test]
fn diff_names_the_side_of_a_broken_text() {
    let error = diff("good = 1", "bad = = 1").expect_err("a broken text is an error");
    assert!(error.contains("the reference factory.toml"), "{error}");
    let error = diff("= = bad", "good = 1").expect_err("a broken text is an error");
    assert!(error.contains("the local factory.toml"), "{error}");
}

/// The merge adopts the reference's new defaults where the local tree
/// did not customize (leaf-path accounting, the same shape `diff`
/// reports), preserves every local value over the reference's change
/// (the manual-review list, both values named), and carries local-only
/// paths through — the merge never loses a local field.
#[test]
fn merge_applies_defaults_and_preserves_customizations() {
    let local = "schema = 1\nshared = \"keep\"\nchanged = 5\n\n[extra]\nmine = true\n";
    let reference =
        "schema = 1\nshared = \"keep\"\nchanged = 9\nnew_default = \"new\"\n\n[new_table]\nx = 1\n";
    let result = merge(local, reference).expect("parses");

    // Every unchanged leaf is applied (the value came from the
    // reference); added defaults are applied leaf-path by leaf-path.
    assert!(result.applied.contains(&String::from("schema")));
    assert!(result.applied.contains(&String::from("shared")));
    assert!(result.applied.contains(&String::from("new_default")));
    assert!(result.applied.contains(&String::from("new_table.x")));

    // The local value kept over the reference's change: flagged with
    // both values, and the merged document carries the local value.
    assert_eq!(
        result.preserved,
        vec![(
            String::from("changed"),
            spiral_core::factory_diff::ValueChange {
                local: Some(toml::Value::Integer(5)),
                reference: Some(toml::Value::Integer(9)),
            }
        )]
    );

    // The local-only field went through unchanged and flagged — each
    // fact exactly once (its leaf when the value stands alone).
    assert_eq!(result.local_only, vec![String::from("extra.mine")]);

    // The merged document serialises back to text that parses to the
    // same leaf tree the merge decided: local wins where it changed,
    // the reference where it was adopted.
    let text = merged_toml(&result.merged).expect("serialises");
    let merged_tree =
        flatten(&toml::from_str::<toml::Value>(&text).expect("the merged text parses"));
    assert_eq!(merged_tree.get("changed"), Some(&toml::Value::Integer(5)));
    assert_eq!(merged_tree.get("schema"), Some(&toml::Value::Integer(1)));
}

/// The merge never loses a local field: the merged tree carries every
/// path the local document carried, whatever happened to it.
#[test]
fn merge_never_drops_a_local_path() {
    let local = "a = 1\n\n[b]\nc = 2\n\n[d]\n\n[[list]]\nx = 1\n[[list]]\nx = 2\n";
    let reference = "a = 9\n\n[b2]\nz = 3\n";
    let result = merge(local, reference).expect("parses");
    let text = merged_toml(&result.merged).expect("serialises");
    let merged_tree =
        flatten(&toml::from_str::<toml::Value>(&text).expect("the merged text parses"));
    for path in ["a", "b.c", "d", "list"] {
        assert!(
            merged_tree.contains_key(path),
            "the merged tree keeps {path}"
        );
    }
    // The reference's additions are in too.
    assert_eq!(merged_tree.get("b2.z"), Some(&toml::Value::Integer(3)));
    // And the report lists the local-only paths — each fact exactly
    // once: the leaf of a non-empty subtree, the bare path of an empty
    // table, the list's own path (an array moves as a unit).
    assert_eq!(
        result.local_only,
        vec![String::from("b.c"), String::from("d"), String::from("list"),]
    );
}

/// The committed pipeline definition diffs empty against itself, merges
/// to itself, and stays valid after the round-trip: the tooling does
/// not mangle the one definition it ships with.
#[test]
fn the_committed_factory_round_trips_through_diff_and_merge() {
    let text = committed_factory_text();
    let self_diff = diff(&text, &text).expect("self diff");
    assert!(
        self_diff.is_empty(),
        "the committed definition against itself is empty"
    );

    let result = merge(&text, &text).expect("self merge");
    assert!(result.preserved.is_empty() && result.local_only.is_empty());
    let merged_text = merged_toml(&result.merged).expect("serialises");
    let before = Factory::parse(&text).expect("committed parses");
    let after = Factory::parse(&merged_text).expect("the merged doc parses");
    assert_eq!(before, after, "merge-then-parse equals the original parse");

    // And the merged tree is the same tree as the original: the leaves
    // place identically (the round-trip through Value loses nothing).
    let before_tree =
        flatten(&toml::from_str::<toml::Value>(&text).expect("the committed text is toml"));
    let after_tree =
        flatten(&toml::from_str::<toml::Value>(&merged_text).expect("the merged text is toml"));
    assert_eq!(before_tree, after_tree);
}

/// The cross-field warnings the validate verb carries (issue #215): a
/// parked section's warning names the section and what lights it up —
/// read straight off the factory the committed files speak.
#[test]
fn the_parked_section_warning_names_the_section_and_the_light_up() {
    // The committed definition runs its [ci] table against a live
    // optimize mode (no parked warning there), but carries [scheduling]
    // while intake stands off — the #155 diagnostics the validate verb
    // surfaces.
    let factory = committed_factory_text();
    let factory = Factory::parse(&factory).expect("committed parses");
    let surfaced = spiral_core::factory::warnings(&factory);
    assert!(
        surfaced
            .iter()
            .any(|warning| warning.contains("[scheduling]") && warning.contains("intake")),
        "the surfaced warning names the section and its mode: {surfaced:?}"
    );

    // A parked [ci]: configured while optimize stands off — the
    // warning says so with the section named.
    let parked = Factory::parse(
        "schema = 1\ntrusted_authors = [\"a\"]\n\n[modes]\nverify = \"on\"\nrelease = \"shadow\"\nrollback = \"shadow\"\nimprove = \"shadow\"\nintake = \"off\"\n\n[promotion]\nafter = 5\n\n[budgets]\nretries_per_item = 3\nrun_minutes = 60\nruns_per_hour = 10\n\n[models]\nchain = [\"m\"]\n\n[release]\nquiet_minutes = 60\n\n[watch]\nminutes = 10\n\n[improve]\nmax_open = 3\ntrial_items = 10\n\n[frozen]\npaths = []\n\n[[target]]\nrepo = \"r\"\ndefault_branch = \"main\"\nrelease = \"tag\"\ncd = false\n\n[ci]\nsecurity_paths = [\"x\"]\n",
    )
    .expect("parses");
    let parked_warnings = warnings(&parked);
    assert!(
        parked_warnings
            .iter()
            .any(|warning| warning.contains("[ci]") && warning.contains("optimize")),
        "the parked [ci] names the section and its gating mode: {parked_warnings:?}"
    );
}

/// The JSON spelling of a definition value: the scalars map directly,
/// a datetime serialises as its RFC 3339 text, `None` is JSON null —
/// the one spelling a JSON consumer reads back.
#[test]
fn value_to_json_maps_every_leaf_shape() {
    use serde_json::json;
    let doc: toml::Value = toml::from_str(
        "s = \"x\"\ni = -2\nf = 1.5\nb = true\nd = 1979-05-27T07:32:00Z\narr = [1]\n",
    )
    .expect("parses");
    let tree = flatten(&doc);
    assert_eq!(value_to_json(Some(tree.get("s").unwrap())), json!("x"));
    assert_eq!(value_to_json(Some(tree.get("i").unwrap())), json!(-2));
    assert_eq!(value_to_json(Some(tree.get("f").unwrap())), json!(1.5));
    assert_eq!(value_to_json(Some(tree.get("b").unwrap())), json!(true));
    assert_eq!(
        value_to_json(Some(tree.get("d").unwrap())),
        json!("1979-05-27T07:32:00Z")
    );
    assert_eq!(value_to_json(Some(tree.get("arr").unwrap())), json!([1]));
    assert_eq!(value_to_json(None), serde_json::Value::Null);
}
