use std::collections::BTreeSet;

use super::page::{counts, sections, standing, Filter, Fold, Folds, State};
use super::*;

fn connected() -> Connections {
    let one = |scopes: &[&str], expired| Connection {
        reach: Reach::Shared,
        scopes: scopes.iter().map(|scope| scope.to_string()).collect(),
        expired,
    };
    Connections::from([
        ("github".into(), one(&["github-repo", "github-pr"], false)),
        ("github-actions".into(), one(&["github-checks"], false)),
        ("linear".into(), one(&["linear-issues"], true)),
    ])
}

#[test]
fn every_manifest_reads_and_stands_in_the_catalog() {
    assert_eq!(manifests().len(), MANIFESTS.len());
    let names: Vec<&str> = catalog()
        .iter()
        .flat_map(|group| group.entries.iter().map(|entry| entry.name))
        .collect();
    let once: BTreeSet<&&str> = names.iter().collect();
    assert_eq!(once.len(), names.len(), "a name stands twice");
    let mut words = BTreeMap::new();
    for manifest in manifests() {
        assert!(names.contains(&manifest.name.as_str()), "{}", manifest.name);
        assert!(!manifest.scopes.is_empty(), "{}", manifest.id);
        for scope in &manifest.scopes {
            assert!(crate::factory_line::is_name(&scope.id), "{}", scope.id);
            // Two connectors may share a scope; then it means one thing.
            let known = words.entry(scope.id.clone()).or_insert(scope);
            assert_eq!(*known, scope);
        }
    }
}

#[test]
fn a_secret_has_no_place_in_a_manifest() {
    let text = "id = \"x\"\nname = \"X\"\ntoken = \"abc\"\nscopes = []\n";
    assert!(toml::from_str::<Manifest>(text).is_err());
}

#[test]
fn the_page_opens_on_the_first_rows_and_tells_the_rest() {
    let page = sections(&connected(), Filter::All, "", &Folds::new());
    assert_eq!(page.len(), 8);
    assert_eq!(page[0].rows.len(), 4);
    assert_eq!(page[0].hint, "15 more in group");
    assert_eq!(page[0].rows[1].state, State::Expired);
    assert_eq!(page[0].rows[1].scope, "Shared · token expired");
    assert_eq!(page[1].rows[0].scope, "Shared · repos read · PR write");
    assert_eq!(page[1].rows[2].state, State::Planned);
    assert_eq!(page[3].hint, "GitHub Actions ✓ · GitLab CI · Jenkins");
    assert!(page[3].rows.is_empty());
    let total: usize = page.iter().map(|section| section.count).sum();
    assert_eq!((total, 9), counts());
    assert_eq!(standing(&connected()), (2, 1));
    let folds = Folds::from([("CI/CD", Fold::Open), ("SOURCE CONTROL", Fold::Closed)]);
    let page = sections(&connected(), Filter::All, "", &folds);
    assert_eq!((page[1].rows.len(), page[3].rows.len()), (0, 14));
}

#[test]
fn a_search_opens_what_it_finds() {
    let find = |filter, query| {
        let page = sections(&connected(), filter, query, &Folds::new());
        let rows = page.into_iter().flat_map(|section| section.rows);
        rows.map(|row| row.entry.name).collect::<Vec<_>>()
    };
    assert_eq!(find(Filter::Connected, ""), ["GitHub", "GitHub Actions"]);
    assert_eq!(find(Filter::Attention, ""), ["Linear"]);
    assert_eq!(find(Filter::All, " kUBER "), ["Kubernetes"]);
    assert_eq!(find(Filter::All, "microsoft teams"), ["Teams"]);
    assert_eq!(find(Filter::All, "docs & know").len(), 10);
    assert!(find(Filter::Connected, "jira").is_empty());
}
