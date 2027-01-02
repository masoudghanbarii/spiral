use std::collections::BTreeSet;

use super::page::{counts, sections, standing, Filter, Fold, Folds, State};
use super::*;

fn connected() -> Connections {
    let one = |scopes: &[&str], expired| Connection {
        reach: Reach::Shared,
        scopes: scopes.iter().map(|scope| scope.to_string()).collect(),
        expired,
        ..Connection::default()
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
fn the_page_offers_only_what_can_be_connected() {
    let offered = catalog().iter().flat_map(|group| &group.entries);
    for entry in offered {
        let auth = entry.manifest().and_then(|manifest| manifest.auth());
        assert!(auth.is_some(), "{} cannot be connected", entry.name);
    }
    assert_eq!(counts(), (manifests().len(), manifests().len()));
    let page = sections(&connected(), Filter::All, "", &Folds::new());
    assert_eq!(page.len(), 5);
    assert_eq!(page[0].rows.len(), 4);
    assert_eq!(page[0].hint, "");
    assert_eq!(page[0].rows[1].state, State::Expired);
    assert_eq!(page[0].rows[1].scope, "Shared · token expired");
    assert_eq!(page[1].rows[0].scope, "Shared · repos read · PR write");
    assert_eq!(page[3].hint, "GitHub Actions ✓ · GitLab CI · Local tests");
    assert!(page[3].rows.is_empty());
    let total: usize = page.iter().map(|section| section.count).sum();
    assert_eq!((total, 17), counts());
    assert_eq!(standing(&connected()), (2, 1));
    let folds = Folds::from([("CI/CD", Fold::Open), ("SOURCE CONTROL", Fold::Closed)]);
    let page = sections(&connected(), Filter::All, "", &folds);
    assert_eq!((page[1].rows.len(), page[3].rows.len()), (0, 3));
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
    assert_eq!(find(Filter::All, " tMUX "), ["Shell"]);
    assert_eq!(find(Filter::All, "atlassian"), ["Jira"]);
    assert_eq!(find(Filter::All, "source cont").len(), 3);
    assert!(find(Filter::Connected, "jira").is_empty());
}

#[test]
fn a_manifests_blocks_are_in_the_palette_the_checks_and_the_schema() {
    use crate::factory_line::{blocks, canvas, check, is_name, json_schema};
    let ids: Vec<&str> = blocks::blocks().iter().map(|block| block.id).collect();
    let once: BTreeSet<&&str> = ids.iter().collect();
    assert_eq!(once.len(), ids.len(), "a block stands twice");
    let schema = json_schema::text();
    let palette = canvas::palette();
    let offered: Vec<&str> = palette
        .iter()
        .flat_map(|shelf| shelf.items.iter().map(|(_, title)| *title))
        .collect();
    let specs: Vec<&BlockSpec> = manifests().iter().flat_map(|one| &one.blocks).collect();
    assert_eq!(specs.len(), 12);
    for spec in specs {
        let (kind, name) = spec.id.split_once('.').unwrap_or_default();
        assert!(is_name(kind) && is_name(name), "{}", spec.id);
        assert!(blocks::allowed(spec), "{}", spec.id);
        let words = spec.palette.as_ref().unwrap_or(&spec.title);
        assert!(offered.contains(&words.as_str()), "{}", spec.id);
        assert!(schema.contains(&format!("\"const\": \"{}\"", spec.id)));
        for field in &spec.fields {
            assert!(is_name(&field.name), "{}", field.name);
            assert!(field.words.as_ref().is_none_or(|words| !words.is_empty()));
        }
    }
    let line = |fields: &str| {
        let head = "version: 1\nname: x\ntrigger: {type: issue, source: linear}\nsteps:\n";
        check::read(&format!(
            "{head}  - id: tell\n    block: integration.jira\n    {fields}\n"
        ))
    };
    assert!(line("action: comment").is_ok());
    assert!(line("action: delete").is_err());
    assert!(line("text: no action").is_err());
}

#[test]
fn the_words_for_code_and_issues_come_from_the_manifests() {
    use crate::factory_line::blocks::Role;
    assert_eq!(Role::Code.words(), ["github", "gitlab"]);
    let issues = ["github", "gitlab", "jira", "linear"];
    assert_eq!(Role::Issues.words(), issues);
}

#[test]
fn a_manifests_block_cannot_send_the_run_anywhere() {
    use crate::factory_line::blocks;
    let block = "id = \"x.y\"\ntitle = \"Y\"\nabout = \"Y\"\ngroup = \"more\"\n";
    let read = |fields: &str| toml::from_str::<BlockSpec>(&format!("{block}fields = [{fields}]"));
    assert!(read("{ name = \"text\" }").is_ok());
    assert!(read("{ name = \"then\", goes = true }").is_err());
    let allowed = |name: &str| {
        read(&format!("{{ name = \"{name}\" }}")).is_ok_and(|spec| blocks::allowed(&spec))
    };
    assert!(allowed("text") && allowed("channel"));
    for name in [
        "catches", "then", "output", "who", "on-error", "token", "api-key", "secrets",
    ] {
        assert!(!allowed(name), "{name}");
    }
}

#[test]
fn a_block_needs_its_scopes_at_its_code_home() {
    use crate::factory_line::parse;
    use grants::{blocked, needs, Lack};
    let text = "steps:\n  - {id: a, block: artifact.draft-pr}\n  - {id: b, block: artifact.draft-pr, integration: gitlab}\n  - {id: c, block: notify.slack, channel: x, message: y}\n  - {id: d, block: integration.code, action: label}\n  - {id: e, block: agent.coding, secrets: [scope:github-pr]}\n  - {id: f, block: integration.release}\n";
    let steps = parse(text).map(|line| line.steps).unwrap_or_default();
    let said: Vec<String> = steps
        .iter()
        .map(|step| {
            let needs = needs(step, "github").into_iter();
            let needs = needs.map(|need| format!("{}/{}", need.connector, need.scope));
            needs.collect::<Vec<_>>().join(" ")
        })
        .collect();
    assert_eq!(
        said,
        [
            "github/github-code github/github-pr",
            "gitlab/gitlab-code gitlab/gitlab-mr",
            "slack/slack-post",
            "github/github-issues",
            "github/github-pr",
            "github-actions/github-release",
        ]
    );
    let lacks = |step: usize, connections: &Connections| -> Vec<Lack> {
        let found = blocked(&steps[step], "github", "/p", connections);
        found.into_iter().map(|one| one.lack).collect()
    };
    let mut all = connected();
    assert_eq!(lacks(0, &all), [Lack::NotGranted]);
    assert_eq!(lacks(2, &all), [Lack::NotConnected]);
    assert_eq!(lacks(4, &all), []);
    if let Some(github) = all.get_mut("github") {
        github.reach = Reach::Projects(vec!["/other".into()]);
    }
    assert_eq!(lacks(4, &all), [Lack::NotHere]);
    if let Some(github) = all.get_mut("github") {
        github.expired = true;
    }
    let found = blocked(&steps[4], "github", "/p", &all);
    assert_eq!(found[0].to_string(), "Reconnect GitHub");
}

#[test]
fn every_manifest_can_be_signed_in_to_and_names_its_own_scopes() {
    use crate::factory_line::blocks;
    for one in manifests() {
        let Some(auth) = one.auth() else {
            assert_eq!(one.id, "a way to sign in");
            continue;
        };
        for address in [&auth.start, &auth.token, &auth.api, &auth.page] {
            assert!(address.is_empty() || address.starts_with("https://"));
        }
        for (block, scopes) in &one.needs {
            assert!(blocks::block(block).is_some(), "{block}");
            for scope in scopes {
                // The code home and its trackers share their scopes.
                let known = manifests().iter().any(|one| one.scope(scope).is_some());
                assert!(known, "{scope}");
            }
        }
    }
    assert!(grants::intake("linear")
        .iter()
        .all(|need| need.scope == "linear-intake"));
}

#[test]
fn a_misspelled_scope_blocks_and_an_open_draft_needs_its_scopes() -> Result<(), String> {
    let text = "version: 1\nname: x\ntrigger: {type: prompt}\nsteps:\n  - {id: a, block: agent.coding, output: draft-pr}\n  - {id: b, block: agent.docs, secrets: [scope:github-prr]}\n";
    let line = crate::factory_line::parse(text).map_err(|_| "unsound")?;
    let own: Vec<String> = grants::needs(&line.steps[0], "github")
        .into_iter()
        .map(|need| need.scope)
        .collect();
    assert_eq!(own, ["github-code", "github-pr"]);
    let lacks = grants::blocked(&line.steps[1], "github", "/p", &Connections::new());
    let lacks: Vec<String> = lacks.iter().map(ToString::to_string).collect();
    assert_eq!(lacks, ["No connector has the scope `github-prr`"]);
    Ok(())
}
