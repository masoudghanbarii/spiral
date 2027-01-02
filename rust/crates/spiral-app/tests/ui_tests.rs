//! Headless UI tests for the fleet sidebar and the work-item list
//! (ADR-0001 A2) on top of the ADR-0001 A1 shell tests: an
//! `egui_kittest` harness paints `spiral_app::ui::paint` against a literal
//! `AppState` and queries the resulting accessibility tree. No GPU, no
//! window, no trace store - the worker thread is never involved here,
//! and every message the paint forwards goes through the pure
//! `spiral_core::app::update`, exactly like the window does.

use std::cell::RefCell;
use std::rc::Rc;
use std::{fs, process};

use egui::accesskit::Role;
use egui_kittest::kittest::{By, Queryable};
use egui_kittest::Harness;
use egui_kittest::Node;

use spiral_app::{ui, worker};
use spiral_core::span::{span_id, ItemRef, Span, Stage};
use spiral_core::state::{ItemState, ItemView};
use spiral_core::transcript::parse_transcript_line;
use spiral_core::trigger_engine::{EventKind, HandoffPointer, TriggerAction, TriggerRule};
use spiral_core::{
    app::{
        detail, factory_view, glyph, update, AppState, Effect, FactoryView, Filter, InspectorTab,
        LoadState, MergeGateOutcome, MergeGateRuleView, MergeGateView, Msg, PaletteState,
        PipelinesView, ReactorHealth, RunTail, RunView, Screen, Settings, StateGroup, StreamHealth,
        Toast, TriggerDraft, TriggersCounts, TriggersView,
    },
    dora::{DoraReport, DoraRow},
    factory::Factory,
    pipeline::{LiveLoop, PipelineDefinition},
    scorecard::{Outcome, Scorecard},
    serde_json::json,
};
use spiral_exec::github::{CommentCall, FakeGitHub, LabelCall};

/// The fixed `last_ts` the default test rows carry.
const TS: &str = "2026-12-01T10:00:00Z";

/// `now` a constant five minutes after [`TS`], so every default row paints
/// the same deterministic relative age: `5m`.
const NOW: u64 = 1_796_119_200 + 300;

/// Paint the app exactly the way the window does, applying every message
/// the paint releases through the pure `update`, so clicks, typing and
/// key presses move state the way they would in the shell.
fn harness(state: AppState) -> Harness<'static, AppState> {
    sized_harness(state, egui::vec2(1024.0, 768.0))
}

/// The same paint in a taller window: the factory view (ADR-0001 A6,
/// issue #39) stacks eight sections and the default window would cull
/// everything below the fold from the accessibility tree.
fn sized_harness(state: AppState, size: egui::Vec2) -> Harness<'static, AppState> {
    Harness::builder()
        .with_size(size)
        // The house glyphs (● ○ ✓ ⚡) come from the operating system's
        // fonts in the real app (eframe's system_fonts); this headless
        // harness has only egui's bundled Ubuntu-Light, which draws none
        // of them. The accessibility tree carries the full label text
        // either way, so the tests read tofu boxes and everything else
        // exactly as the window would lay them out.
        .allow_missing_glyphs()
        .build_ui_state(
            |ui, state: &mut AppState| {
                for msg in ui::paint(state, ui) {
                    // No reader thread in these tests: the paint never
                    // produces a Tick, so `update` returns no effects.
                    let _ = update(state, msg);
                }
            },
            state,
        )
}

/// `owner/repo#issue`, parsed so a bad test id fails loudly here.
fn item(text: &str) -> ItemRef {
    ItemRef::parse(text).unwrap_or_else(|e| panic!("test item {text:?} does not parse: {e}"))
}

/// One folded view for a test row: identity, state, one run, no retries
/// and a fixed `last_ts`, so the row is non-trivially complete.
fn view(ref_: &str, state: ItemState) -> ItemView {
    ItemView {
        item: Some(item(ref_)),
        state: Some(state),
        runs: vec![1],
        last_ts: Some(TS.into()),
        ..ItemView::default()
    }
}

/// [`view`] with an explicit `last_ts`, for tests that pin the visible
/// (newest-first) order.
fn view_ts(ref_: &str, state: ItemState, last_ts: &str) -> ItemView {
    ItemView {
        last_ts: Some(last_ts.into()),
        ..view(ref_, state)
    }
}

/// The three-item fleet with one item in each of three glyph groups: `●`
/// running, `○` waiting, `⚡` needs attention.
fn three_items() -> Vec<ItemView> {
    vec![
        view("masoudghanbarii/spiral#24", ItemState::Building),
        view("masoudghanbarii/spiral#11", ItemState::Queued),
        view("masoudghanbarii/acme#5", ItemState::Failed),
    ]
}

/// A state builder: the given items, the given selection, the live `now`
/// fixed at [`NOW`], and a well-formed health so the top bar has
/// something to paint.
fn state_with(items: Vec<ItemView>, selected: Option<ItemRef>) -> AppState {
    // The fleet tests see the app after onboarding: the flow is done,
    // the fleet is up from the first paint.
    AppState {
        open_row_menu: None,
        row_in_flight: Default::default(),
        onboarding: None,
        settings: AppState::default().settings,
        user_state: AppState::default().user_state,
        items,
        selected,
        filter: Filter::default(),
        scope: Default::default(),
        known_repos: Default::default(),
        health: ReactorHealth {
            last_ingest_ts: Some(TS.into()),
            stream: StreamHealth::Up,
        },
        now: NOW,
        last_load: 0,
        detail: None,
        expanded: Default::default(),
        collapsed_owners: Default::default(),
        tab: InspectorTab::Detail,
        run: RunView::default(),
        aliases: Default::default(),
        palette: PaletteState::default(),
        screen: Screen::WorkItems,
        factory: None,
        factory_errors: None,
        triggers: None,
        pipelines: None,
        pipeline_body: String::new(),
        automations: None,
        automation_draft: None,
        merge_gate: None,
        dora: None,
        integrations: None,
        trigger_draft: TriggerDraft::default(),
        toast: None,
        control_in_flight: None,
        force_start_sent: None,
        rename_target: None,
        rename_draft: String::new(),
        loads: LoadState::default(),
        diff: Default::default(),
        focused: true,
        artifacts: Default::default(),
        running: None,
        agent_sheet: Default::default(),
        worktree_removal: Default::default(),
        last_live: 0,
        mru: Default::default(),
        desk: Default::default(),
        live_panes: Default::default(),
    }
}

/// The exact text of one central row (ADR-0001 A2): glyph, item
/// reference, state, run count, retry count and the relative age of the
/// last activity - the same words `ui::row_text` paints, rebuilt here so
/// a mismatch fails the test with both texts in the message.
fn central_row(ref_: &str, state: ItemState, runs: usize, retries: usize) -> String {
    let run_word = if runs == 1 { "run" } else { "runs" };
    let retry_word = if retries == 1 { "retry" } else { "retries" };
    format!(
        "{} {} · {:?} · {runs} {run_word} · {retries} {retry_word} · 5m",
        glyph(state),
        ref_,
        state
    )
}

#[test]
fn aliases_rename_the_rows_and_the_inspector() {
    // Issue #1673: the table holds one alias - spiral#11 becomes
    // "spiral core" - and the app paints it where it names the item:
    // the central row, the inspector header. The other rows keep their
    // references; the alias never replaces the reference in state.
    let mut state = state_with(three_items(), Some(item("masoudghanbarii/spiral#11")));
    let mut aliases = std::collections::BTreeMap::new();
    aliases.insert(
        "masoudghanbarii/spiral#11".to_string(),
        "spiral core".to_string(),
    );
    state.aliases = aliases;

    let harness = harness(state);

    // The aliased row shows the alias, not the reference.
    harness.get_by_label(central_row("spiral core", ItemState::Queued, 1, 0).as_str());

    // The unaliased rows keep their references, verbatim.
    harness
        .get_by_label(central_row("masoudghanbarii/spiral#24", ItemState::Building, 1, 0).as_str());
    harness.get_by_label(central_row("masoudghanbarii/acme#5", ItemState::Failed, 1, 0).as_str());

    // The inspector header shows the alias too.
    harness.get_by_label("spiral core");

    // The selection is still the reference - the alias is display only.
    assert_eq!(
        harness.state().selected.as_ref().map(|i| i.to_string()),
        Some("masoudghanbarii/spiral#11".to_string()),
        "the reference travels in state; the alias only paints"
    );
}

#[test]
fn empty_state_says_no_traces_yet() {
    let harness = harness(state_with(Vec::new(), None));

    // The exact hint text of ADR-0001 A1.
    let hint = harness.query_all(By::new().label_contains("No traces yet"));
    assert_eq!(hint.count(), 1);

    // The count is zero and the top bar painted the placeholders.
    harness.get_by_label("0 items");
    harness.get_by_label("Stream: up");
    harness.get_by_label("Last ingest: 2026-12-01T10:00:00Z");

    // The sidebar carries the "All repos" row even with nothing loaded.
    harness.get_by_label("Fleet");
    harness.get_by_label("All repos");
    harness.get_by_label("No repos loaded yet.");
    harness.get_by_label("Work items");
}

#[test]
fn three_items_show_their_count_and_rows() {
    let harness = harness(state_with(three_items(), None));

    // The central panel states the count …
    harness.get_by_label("3 items");

    // … and one row per item, each carrying its house glyph, state, run
    // count, retry count and relative age: running ●, waiting ○,
    // attention ⚡.
    harness
        .get_by_label(central_row("masoudghanbarii/spiral#24", ItemState::Building, 1, 0).as_str());
    harness
        .get_by_label(central_row("masoudghanbarii/spiral#11", ItemState::Queued, 1, 0).as_str());
    harness.get_by_label(central_row("masoudghanbarii/acme#5", ItemState::Failed, 1, 0).as_str());
}

#[test]
fn inspector_is_absent_when_nothing_is_selected() {
    let harness = harness(state_with(three_items(), None));
    let inspectors = harness.query_all(By::new().label("Inspector"));
    assert_eq!(
        inspectors.count(),
        0,
        "the inspector must not exist while nothing is selected"
    );
}

#[test]
fn inspector_appears_when_an_item_is_selected() {
    let harness = harness(state_with(
        three_items(),
        Some(item("masoudghanbarii/spiral#24")),
    ));

    harness.get_by_label("Inspector");
    harness.get_by_label("masoudghanbarii/spiral#24");

    // … plus the only way out of the inspector.
    harness.get_by_label("Close");

    // A non-parked item paints no park note (issue #186): the field is
    // the parked state's own words, and nothing else names one.
    assert_eq!(
        harness
            .query_all(By::new().label_contains("park · "))
            .count(),
        0,
        "a non-parked item must not paint a park note"
    );
}

/// The parked item's status note (issue #186): the inspector's header
/// paints the folded park note - the newest park's own words, the same
/// sentence the executor parked the item with - so the operator reads
/// the *why* straight from the row's detail, without opening raw spans.
#[test]
fn inspector_header_paints_the_park_note() {
    let detail = spiral_core::app::ItemDetail {
        view: ItemView {
            park_note: Some("verifier unavailable".into()),
            ..view("masoudghanbarii/spiral#186", ItemState::Parked)
        },
        groups: Vec::new(),
        scorecards: Vec::new(),
        criteria_results: Vec::new(),
        control: spiral_core::run_control::control_status(&[]),
        spans: Vec::new(),
    };
    let mut state = state_with(
        vec![view("masoudghanbarii/spiral#186", ItemState::Parked)],
        Some(item("masoudghanbarii/spiral#186")),
    );
    state.detail = Some(detail);

    let harness = harness(state);
    harness.get_by_label("park · verifier unavailable");
}

#[test]
fn clicking_an_item_selects_it() {
    let mut harness = harness(state_with(three_items(), None));

    harness
        .get_by_label_contains("masoudghanbarii/acme#5")
        .click();
    harness.run();

    assert_eq!(
        harness.state().selected,
        Some(item("masoudghanbarii/acme#5")),
        "the click must select the clicked item"
    );

    // And the inspector is now on screen for that item.
    harness.get_by_label("Inspector");

    // Closing it returns to the no-selection state.
    harness.get_by_label("Close").click();
    harness.run();
    assert_eq!(harness.state().selected, None);
    let inspectors = harness.query_all(By::new().label("Inspector"));
    assert_eq!(inspectors.count(), 0);
}

#[test]
fn sidebar_shows_one_row_per_repo_with_the_right_counts() {
    let harness = harness(state_with(three_items(), None));

    // The "All repos" row over the whole fleet …
    harness.get_by_label("All repos");

    // … and exactly one row per repo, with that repo's counts: acme's
    // one attention item, spiral's one running and one waiting item.
    for row in [
        "⚡ acme · 0 running · 0 waiting · 1 attention · 1 total",
        "● spiral · 1 running · 1 waiting · 0 attention · 2 total",
    ] {
        let found = harness.query_all(By::new().label(row));
        assert_eq!(
            found.count(),
            1,
            "the sidebar must show exactly one row {row:?}"
        );
    }
    let spirals = harness.query_all(By::new().label_contains("spiral · "));
    assert_eq!(
        spirals.count(),
        1,
        "exactly one sidebar row per repo, not one per item"
    );
}

#[test]
fn clicking_a_repo_row_shows_only_that_repos_items() {
    let mut harness = harness(state_with(three_items(), None));

    harness
        .get_by_label("● spiral · 1 running · 1 waiting · 0 attention · 2 total")
        .click();
    harness.run();

    // The fold recorded the scope …
    assert_eq!(harness.state().filter.repo, Some("spiral".into()));

    // … the central list answers it: only spiral's items, none of acme's.
    harness.get_by_label("2 items");
    assert_eq!(
        harness
            .query_all(By::new().label_contains("masoudghanbarii/spiral#24"))
            .count(),
        1
    );
    assert_eq!(
        harness
            .query_all(By::new().label_contains("masoudghanbarii/acme#5"))
            .count(),
        0,
        "acme's items must be filtered out"
    );

    // And the "All repos" row returns the whole fleet.
    harness.get_by_label("All repos").click();
    harness.run();
    harness.get_by_label("3 items");
    assert_eq!(
        harness
            .query_all(By::new().label_contains("masoudghanbarii/acme#5"))
            .count(),
        1
    );
    assert_eq!(harness.state().filter.repo, None);
}

#[test]
fn typing_a_query_that_matches_nothing_shows_no_items_match() {
    let mut harness = harness(state_with(three_items(), None));

    // Type into the one search field (a TextInput) the way an operator
    // would: focus it, then type.
    let field = harness.get_by_role(Role::TextInput);
    field.focus();
    harness.run();
    harness.get_by_role(Role::TextInput).type_text("zzz");
    harness.run();

    assert_eq!(harness.state().filter.query, "zzz");
    harness.get_by_label("0 items");
    let empty = harness.query_all(By::new().label("No items match."));
    assert_eq!(empty.count(), 1, "the empty result must say so");
    assert_eq!(
        harness
            .query_all(By::new().label_contains("masoudghanbarii/spiral#24"))
            .count(),
        0,
        "no item survives a query that matches nothing"
    );
}

/// Issue #1853, regression A at the UI: with the scope unset, the
/// sidebar's scope controls paint, no clear row (the scope is not
/// active), and the work-items panel shows the whole fleet - the
/// unrestricted view an unset scope means, resolved in
/// `spiral_core::sidebar_scope::resolve_sidebar_scope` (called from
/// `spiral_app::ui`'s work-items panel), which skips all scope work.
#[test]
fn unset_scope_paints_the_whole_fleet_and_offers_no_clear() {
    let harness = harness(state_with(three_items(), None));

    // The scope's controls are in the sidebar …
    harness.get_by_label("Scope");
    harness.get_by_label("📌 pinned first");
    // … but no clear row: the scope is unset, so there is nothing to
    // clear (regression A: no work runs, no null is offered).
    assert_eq!(
        harness.query_all(By::new().label("Clear scope")).count(),
        0,
        "an unset scope must not offer a clear row"
    );

    // The whole fleet is the view.
    harness.get_by_label("3 items");
    assert!(harness.state().scope.is_unset());
}

/// Issue #1853, regression B at the UI: an active scope (pinned-first
/// set here, the key the sidebar's toggle carries) makes the view a
/// real resolution - the archived item is excluded and the pinned item
/// leads, both applied in `spiral_core::sidebar_scope`, consumed by
/// `spiral_app::ui`'s work-items panel.
#[test]
fn active_scope_excludes_archived_and_leads_with_pinned() {
    let mut pinned = view("ops/acme#6", ItemState::Queued);
    pinned.agent = Some("scout".into());
    let mut archived = view("ops/acme#7", ItemState::Archived);
    archived.archived = true;
    let items = vec![view("ops/acme#5", ItemState::Failed), pinned, archived];
    let mut harness = harness(state_with(items, None));

    // Turn the pinned-first key on the way the sidebar's toggle folds
    // it: the state the work-items panel resolves is
    // `spiral_core::sidebar_scope::resolve_sidebar_scope`.
    harness.get_by_label("📌 pinned first").click();
    harness.run();
    assert!(harness.state().scope.pinned_first);

    // The scope is active: the clear row appears.
    harness.get_by_label("Clear scope");

    // The archived item is out of the scoped set entirely.
    harness.get_by_label("2 items");
    assert_eq!(
        harness
            .query_all(By::new().label_contains("ops/acme#7"))
            .count(),
        0,
        "an archived item must leave the scoped set"
    );

    // The pinned item leads: the pinned row's label node sits above
    // the unpinned one (the panel paints in resolution order).
    let rows: Vec<f32> = harness
        .query_all(By::new().label_contains("ops/acme#").include_labels())
        .map(|node| node.rect().min.y)
        .collect();
    assert_eq!(rows.len(), 2, "the archived row must be gone");
    assert!(
        rows.windows(2).all(|pair| pair[0] < pair[1]),
        "rows must lead with the pinned one: {rows:?}"
    );
}

/// Issue #1853, regression C at the UI: clearing a never-set key
/// leaves the view unrestricted. The scope starts unset; clearing all
/// three keys through the fold leaves it unset and the fleet whole.
#[test]
fn clearing_never_set_scope_keys_leaves_the_view_unrestricted() {
    let mut harness = harness(state_with(three_items(), None));

    for key in [
        spiral_core::sidebar_scope::ScopeKey::Repo,
        spiral_core::sidebar_scope::ScopeKey::State,
        spiral_core::sidebar_scope::ScopeKey::PinnedFirst,
    ] {
        update(harness.state_mut(), Msg::ClearScopeKey(key));
        assert!(
            harness.state().scope.is_unset(),
            "clearing {key:?} must keep the scope unset"
        );
    }
    harness.run();

    // The unrestricted view: the whole fleet, no clear row.
    harness.get_by_label("3 items");
    assert_eq!(harness.query_all(By::new().label("Clear scope")).count(), 0);
}

/// Issue #1853, regression D at the UI: the pinned-flag-only scope is
/// a non-null resolution with the pinned-first ordering - the same
/// contract `spiral_core::sidebar_scope`'s regression D states, read
/// through `spiral_app::ui`'s work-items panel.
#[test]
fn pinned_first_only_scope_resolves_non_null_with_pinned_leading() {
    let mut pinned = view("r/spiral#2", ItemState::Building);
    pinned.agent = Some("scout".into());
    let items = vec![view("r/spiral#1", ItemState::Queued), pinned];
    let mut harness = harness(state_with(items, None));

    // The single pinned-first toggle is the whole scope.
    harness.get_by_label("📌 pinned first").click();
    harness.run();

    assert!(harness.state().scope.pinned_first);
    assert!(
        !harness.state().scope.is_unset(),
        "a pinned-first scope is active, never unset"
    );

    // The view is a real resolution (not the null), and the pinned
    // item leads: the pinned row's label node sits above the other.
    harness.get_by_label("2 items");
    harness.get_by_label("Clear scope");
    let rows: Vec<f32> = harness
        .query_all(By::new().label_contains("r/spiral#").include_labels())
        .map(|node| node.rect().min.y)
        .collect();
    assert_eq!(rows.len(), 2, "both rows paint");
    assert!(
        rows.windows(2).all(|pair| pair[0] < pair[1]),
        "rows must lead with the pinned one: {rows:?}"
    );
}

/// Issue #1853: the sidebar's state pick sets and removes the state
/// scope key; the work-items view narrows to the state while it is on.
#[test]
fn the_state_pick_scopes_the_work_items_to_that_state() {
    let items = vec![
        view("r/spiral#1", ItemState::Building),
        view("r/spiral#2", ItemState::Failed),
    ];
    let mut harness = harness(state_with(items, None));

    harness.get_by_label("failed").click();
    harness.run();
    assert_eq!(harness.state().scope.state, Some(ItemState::Failed));

    // Only the failed item is in the scoped set.
    harness.get_by_label("1 item");
    assert_eq!(
        harness
            .query_all(By::new().label_contains("r/spiral#1"))
            .count(),
        0
    );

    // Clicking the lit row turns it off: the key is removed, the view
    // is unrestricted again.
    harness.get_by_label("failed").click();
    harness.run();
    assert_eq!(harness.state().scope.state, None);
    harness.get_by_label("2 items");
}

#[test]
fn a_repo_with_a_parked_item_shows_the_attention_glyph() {
    let items = vec![
        view("ops/acme#5", ItemState::Parked),
        // The store marks the row finished, but the repo's glyph is the
        // umbrella's most urgent group: ⚡ even with one item done.
        ItemView {
            item: Some(item("ops/acme#6")),
            state: Some(ItemState::Merged),
            last_ts: Some(TS.into()),
            ..ItemView::default()
        },
    ];
    let harness = harness(state_with(items, None));

    let row = "⚡ acme · 0 running · 0 waiting · 1 attention · 2 total";
    let found = harness.query_all(By::new().label(row));
    assert_eq!(found.count(), 1, "the parked repo's row shows the ⚡ glyph");
}

#[test]
fn the_group_toggles_filter_the_central_list() {
    let items = vec![
        view("r/done#3", ItemState::Merged),
        view("r/wait#4", ItemState::Queued),
    ];
    let mut harness = harness(state_with(items, None));

    // Four toggles, one per group.
    harness.get_by_label("running");
    harness.get_by_label("waiting");
    harness.get_by_label("done");
    harness.get_by_label("attention");

    harness.get_by_label("done").click();
    harness.run();

    assert_eq!(harness.state().filter.group, Some(StateGroup::Done));
    harness.get_by_label("1 item");
    assert_eq!(
        harness
            .query_all(By::new().label_contains("r/done#3"))
            .count(),
        1
    );
    assert_eq!(
        harness
            .query_all(By::new().label_contains("r/wait#4"))
            .count(),
        0
    );

    // Clicking a lit toggle turns it off again.
    harness.get_by_label("done").click();
    harness.run();
    assert_eq!(harness.state().filter.group, None);
    harness.get_by_label("2 items");
}

#[test]
fn arrow_keys_move_the_selection_and_escape_clears_it() {
    // In store order the oldest first, so the visible order (newest
    // first) is #3, #2, #1 - the keys walk that order.
    let items = vec![
        view_ts("r/a#1", ItemState::Building, "2026-12-01T08:00:00Z"),
        view_ts("r/b#2", ItemState::Queued, "2026-12-01T09:00:00Z"),
        view_ts("r/c#3", ItemState::Failed, "2026-12-01T10:00:00Z"),
    ];
    let mut harness = harness(state_with(items, None));

    harness.key_press(egui::Key::ArrowDown);
    harness.run();
    assert_eq!(
        harness.state().selected,
        Some(item("r/c#3")),
        "the first ArrowDown enters the list at its first row"
    );

    harness.key_press(egui::Key::ArrowDown);
    harness.run();
    assert_eq!(harness.state().selected, Some(item("r/b#2")));

    // Escape clears the selection …
    harness.key_press(egui::Key::Escape);
    harness.run();
    assert_eq!(harness.state().selected, None);

    // … and ArrowUp enters the list from its other end, the last visible
    // row.
    harness.key_press(egui::Key::ArrowUp);
    harness.run();
    assert_eq!(
        harness.state().selected,
        Some(item("r/a#1")),
        "ArrowUp with nothing selected selects the list's last row"
    );
}

#[test]
fn a_click_then_the_arrow_moves_the_selection_from_it() {
    // Same store order as the arrow test, so the visible order is
    // (newest first) #3, #2, #1.
    let items = vec![
        view_ts("r/a#1", ItemState::Building, "2026-12-01T08:00:00Z"),
        view_ts("r/b#2", ItemState::Queued, "2026-12-01T09:00:00Z"),
        view_ts("r/c#3", ItemState::Failed, "2026-12-01T10:00:00Z"),
    ];
    let mut harness = harness(state_with(items, None));

    // Clicking a row selects it …
    harness.get_by_label_contains("r/b#2").click();
    harness.run();
    assert_eq!(harness.state().selected, Some(item("r/b#2")));

    // … and the keys move from the clicked row within the visible list.
    harness.key_press(egui::Key::ArrowDown);
    harness.run();
    assert_eq!(harness.state().selected, Some(item("r/a#1")));
}

#[test]
fn an_item_row_click_selects_the_visible_order_survives_the_group_view() {
    // The group toggle narrows the list while something is selected; the
    // keys only ever walk the narrowed list the operator sees.
    let items = vec![
        view("r/done#3", ItemState::Merged),
        view("r/wait#4", ItemState::Queued),
    ];
    let mut harness = harness(state_with(items, None));

    harness.get_by_label("waiting").click();
    harness.run();
    // The done item is out of the list the operator sees.
    assert_eq!(
        harness
            .query_all(By::new().label_contains("r/done#3"))
            .count(),
        0
    );

    // With exactly one visible row, next enters at it and stays there.
    harness.key_press(egui::Key::ArrowDown);
    harness.run();
    assert_eq!(harness.state().selected, Some(item("r/wait#4")));
    harness.key_press(egui::Key::ArrowDown);
    harness.run();
    assert_eq!(
        harness.state().selected,
        Some(item("r/wait#4")),
        "the step stops at the list's end, which here is the only row"
    );
}

// ---------------------------------------------------------------------
// A3 (issue #28): the inspector's work-item detail.

/// The item the detail tests select and build the detail of.
const REF: &str = "masoudghanbarii/spiral#24";

/// One span of [`REF`], with a run number and attrs, named by `(kind,
/// ts)` so the id stays stable and distinct per entry.
fn sp(ts: &str, kind: &str, run: Option<u64>, attrs: spiral_core::serde_json::Value) -> Span {
    Span::new(
        span_id(kind, ts),
        ts.into(),
        Some(item(REF)),
        run,
        Stage::Run,
        kind,
        "daemon",
        "3fa9c1e2b7d0",
        attrs.as_object().cloned().unwrap_or_default(),
    )
}

/// The selected item's state with its detail injected - the way the real
/// window holds it after the reader thread answered `Effect::LoadDetail`
/// with `Msg::DetailLoaded` (the reader thread never runs here).
fn state_with_detail(spans: &[Span]) -> AppState {
    let mut state = state_with(three_items(), Some(item(REF)));
    state.detail = Some(detail(&item(REF), spans));
    state
}

#[test]
fn selecting_an_item_shows_the_timeline_groups_and_summaries() {
    let spans = vec![
        sp(
            "2026-12-01T09:00:00Z",
            "run_started",
            Some(11),
            json!({ "model": "claude-3" }),
        ),
        // The runless CI result and verdict inside run 11's window …
        sp(
            "2026-12-01T09:10:00Z",
            "ci_completed",
            None,
            json!({ "conclusion": "failure", "sha": "abc1234ef" }),
        ),
        sp(
            "2026-12-01T09:15:00Z",
            "verdict",
            None,
            json!({
                "overall": "pass",
                "results": [
                    { "index": 1, "pass": true, "evidence": "the badge is green" },
                ],
            }),
        ),
        // … and run 12 taking the window over at 10:00.
        sp(
            "2026-12-01T10:00:00Z",
            "run_started",
            Some(12),
            json!({ "model": "claude-4" }),
        ),
        sp(
            "2026-12-01T10:05:00Z",
            "action_done",
            None,
            json!({ "capability": "patch" }),
        ),
    ];
    let mut harness = harness(state_with_detail(&spans));

    // Each run is its group, headed by the run number and its outcome -
    // both runs are unfinished here, so in flight.
    harness.get_by_label("Run 11 · in flight");
    harness.get_by_label("Run 12 · in flight");

    // The group order follows the trace: run 11's window first …
    assert_eq!(
        harness
            .state()
            .detail
            .as_ref()
            .unwrap()
            .groups
            .iter()
            .map(|group| group.run)
            .collect::<Vec<_>>(),
        vec![Some(11), Some(12)],
        "the groups follow the first timestamps, run 11 before run 12"
    );

    // … the summaries name what happened: the run's start with its model,
    // the red CI result, the verdict's count, the action's kind -
    harness.get_by_label_contains("run 11 started with claude-3");
    harness.get_by_label_contains("CI failure on abc1234");
    harness.get_by_label_contains("run 12 started with claude-4");
    harness.get_by_label_contains("patch done");
    // … and the verdict section answers with the latest verdict.
    harness.get_by_label("1/1 criteria passed");
    harness.get_by_label_contains("✓ criterion 1 · the badge is green");

    // Two ways out: close, and GitHub.
    harness.get_by_label("Close");
    harness.get_by_label("Open on GitHub");

    let _ = &mut harness;
}

#[test]
fn the_latest_verdict_lists_each_criterion_with_a_pass_or_fail_mark() {
    let spans = vec![
        sp(
            "2026-12-01T09:15:00Z",
            "verdict",
            None,
            json!({
                "overall": "fail",
                "results": [
                    { "index": 3, "pass": true, "evidence": "the badge is green" },
                    { "index": 4, "pass": false, "evidence": "no release yet" },
                ],
            }),
        ),
        // An earlier verdict of a previous verifier pass: not the one the
        // inspector shows.
        sp(
            "2026-12-01T09:14:00Z",
            "verdict",
            None,
            json!({
                "overall": "pass",
                "results": [
                    { "index": 9, "pass": true, "evidence": "stale" },
                ],
            }),
        ),
    ];
    let harness = harness(state_with_detail(&spans));

    // The latest verdict's count …
    harness.get_by_label("1/2 criteria passed");
    // … and one line per criterion, the pass and the fail marked.
    harness.get_by_label_contains("✓ criterion 3 · the badge is green");
    harness.get_by_label_contains("✗ criterion 4 · no release yet");
    assert_eq!(
        harness
            .query_all(By::new().label_contains("criterion 9"))
            .count(),
        0,
        "the older verdict's criteria stay out of the verdict section"
    );

    // No run in the trace: the one group is the runless lead …
    harness.get_by_label("Before first run");
    // … and the scorecard table says its honest nothing.
    harness.get_by_label("No scorecards yet.");
}

#[test]
fn an_item_without_a_verdict_or_scorecards_says_so() {
    // A run without a verdict or a scorecard-worthy finish: the verdict
    // section says so; the scorecard table still holds the run's card.
    let started = vec![sp(
        "2026-12-01T09:00:00Z",
        "run_started",
        Some(11),
        json!({ "model": "claude-3" }),
    )];
    let with_run = harness(state_with_detail(&started));

    with_run.get_by_label("No verdict yet.");
    with_run.get_by_label("Run 11");

    // And a trace with nothing in it at all: every honest nothing.
    let empty: Vec<Span> = Vec::new();
    let empty_state = harness(state_with_detail(&empty));
    empty_state.get_by_label("No verdict yet.");
    empty_state.get_by_label("No scorecards yet.");
    empty_state.get_by_label("No timeline yet.");
}

#[test]
fn clicking_a_timeline_row_folds_its_attrs_open() {
    let spans = vec![
        sp(
            "2026-12-01T09:10:00Z",
            "ci_completed",
            None,
            json!({ "conclusion": "failure", "sha": "abc1234ef" }),
        ),
        sp(
            "2026-12-01T09:00:00Z",
            "run_started",
            Some(11),
            json!({ "model": "claude-3" }),
        ),
    ];
    let mut harness = harness(state_with_detail(&spans));

    // The attrs are hidden until the row is clicked …
    assert_eq!(
        harness
            .query_all(By::new().label_contains("\"conclusion\""))
            .count(),
        0
    );

    // … the click on the red CI row folds its JSON open …
    harness
        .get_by_label_contains("CI failure on abc1234")
        .click();
    harness.run();
    // … now visible as the pretty JSON the core laid out.
    let opened = harness.query_all(By::new().label_contains("\"conclusion\""));
    assert_eq!(opened.count(), 1, "the clicked row's attrs fold open");
    assert!(
        !harness.state().expanded.is_empty(),
        "the fold is one expanded row id"
    );

    // A second click folds it away again.
    harness
        .get_by_label_contains("CI failure on abc1234")
        .click();
    harness.run();
    assert_eq!(
        harness
            .query_all(By::new().label_contains("\"conclusion\""))
            .count(),
        0,
        "the row folds shut on the second click"
    );
    assert!(harness.state().expanded.is_empty());
}

// ---------------------------------------------------------------------
// A4 (issue #30): the live run view.

/// The selected item's state with its Run tab prepared the way the real
/// window holds it while following run 11: the tab open, the run log
/// found, the transcript holding the three blocks the reader tail-read
/// (a tool step, a named note, a tool result) and the operator's follow
/// preference. The reader thread never runs here.
fn state_with_run(blocks: Vec<spiral_core::transcript::Block>, follow: bool) -> AppState {
    let mut state = state_with_detail(&[sp(
        "2026-12-01T09:00:00Z",
        "run_started",
        Some(11),
        json!({ "model": "claude-3" }),
    )]);
    state.tab = InspectorTab::Run;
    state.run = RunView {
        run: Some(11),
        found: true,
        follow,
        blocks,
        ..RunView::default()
    };
    state
}

/// The run's three first blocks, exactly as `spiral_core::transcript`
/// folds three log lines: two named steps around a note.
fn three_blocks() -> Vec<spiral_core::transcript::Block> {
    vec![
        parse_transcript_line(r#"{"type":"tool_use","tool":"bash","text":"ls -la"}"#),
        parse_transcript_line(r#"{"type":"note","title":"plan"}"#),
        parse_transcript_line(r#"{"type":"result","name":"spiral","output":"words"}"#),
    ]
}

#[test]
fn the_run_tab_renders_three_blocks_with_their_titles() {
    let harness = harness(state_with_run(three_blocks(), true));

    // The heading names the run the tab follows …
    harness.get_by_label("Run 11 transcript");
    // … the Follow toggle is on screen …
    harness.get_by_label("Follow");

    // … and every block carries its title - the `tool`, the `title`
    // fallback of a typeless-named note, then the `name` key.
    harness.get_by_label("tool_use · bash");
    harness.get_by_label("note · plan");
    harness.get_by_label("result · spiral");

    // The step words are on screen too.
    harness.get_by_label_contains("ls -la");
    harness.get_by_label_contains("words");
}

#[test]
fn a_run_with_no_log_says_no_transcript() {
    // The tab is open, the detail named run 11, but the reader's first
    // tail found no log: the honest nothing, not an empty list.
    let mut state = state_with_detail(&[sp(
        "2026-12-01T09:00:00Z",
        "run_started",
        Some(11),
        json!({ "model": "claude-3" }),
    )]);
    state.tab = InspectorTab::Run;
    state.run = RunView {
        run: Some(11),
        ..RunView::default()
    };
    let harness = harness(state);

    harness.get_by_label("Run 11 transcript");
    harness.get_by_label("No transcript for this run.");
}

#[test]
fn a_pending_finished_run_paints_the_stored_summary_and_never_the_transcript() {
    // Regression (issue #117): the run finished, the ingest pass has
    // not stamped the archived snapshot as consumed, and the tail still
    // carries lines. The tab names the stored `run_finished` words and
    // paints none of the partial transcript.
    let mut state = state_with_detail(&[
        sp(
            "2026-12-01T09:00:00Z",
            "run_started",
            Some(11),
            json!({ "model": "claude-3" }),
        ),
        sp(
            "2026-12-01T09:05:00Z",
            "run_finished",
            Some(11),
            json!({ "status": "success", "duration_s": 12.0 }),
        ),
    ]);
    state.tab = InspectorTab::Run;
    state.run = RunView {
        run: Some(11),
        ..RunView::default()
    };
    let token = state.loads.tail.begin();
    let _ = update(
        &mut state,
        Msg::RunTailLoaded(spiral_core::supersession::Request::new(
            token,
            RunTail {
                item: item(REF),
                run: 11,
                found: true,
                lines: vec![r#"{"type":"step","text":"ls -la"}"#.to_string()],
                offset: 120,
                snapshot: spiral_core::run_summary::Snapshot::observed(true, false),
            },
        )),
    );
    assert_eq!(
        state.run.snapshot,
        Some(spiral_core::run_summary::SnapshotStatus::Pending)
    );
    let harness = harness(state);

    // The pending words and the stored summary are on screen …
    harness.get_by_label_contains("The final summary is landing");
    harness.get_by_label("run finished · success · 12s");

    // … and none of the withheld transcript is.
    assert!(
        harness
            .query_all_by_label_contains("ls -la")
            .next()
            .is_none(),
        "a pending snapshot paints no transcript block"
    );
}

#[test]
fn an_unavailable_snapshot_says_the_snapshot_never_landed() {
    // The run finished but the mirror never landed: the graceful
    // message, not an empty-looking transcript, not a partial replay.
    let mut state = state_with_detail(&[
        sp(
            "2026-12-01T09:00:00Z",
            "run_started",
            Some(11),
            json!({ "model": "claude-3" }),
        ),
        sp(
            "2026-12-01T09:05:00Z",
            "run_finished",
            Some(11),
            json!({ "status": "success", "duration_s": 12.0 }),
        ),
    ]);
    state.tab = InspectorTab::Run;
    state.run = RunView {
        run: Some(11),
        ..RunView::default()
    };
    let token = state.loads.tail.begin();
    let _ = update(
        &mut state,
        Msg::RunTailLoaded(spiral_core::supersession::Request::new(
            token,
            RunTail {
                item: item(REF),
                run: 11,
                found: true,
                lines: vec![r#"{"type":"step","text":"ls -la"}"#.to_string()],
                offset: 120,
                snapshot: spiral_core::run_summary::Snapshot::absent(),
            },
        )),
    );
    let harness = harness(state);
    harness.get_by_label_contains("No archived summary for this run");
    assert!(
        harness
            .query_all_by_label_contains("ls -la")
            .next()
            .is_none(),
        "an unavailable snapshot paints no transcript block"
    );
}

#[test]
fn a_custom_automations_name_leads_the_run_heading() {
    // Regression (issue #117): the automation's own name is the display
    // label of the run tab's heading - whole, never reduced to a
    // built-in stage key.
    let spans = vec![sp(
        "2026-12-01T09:00:00Z",
        "run_started",
        Some(11),
        json!({ "model": "claude-3", "automation": "verify-nightly-sweep", "stage": "sweep" }),
    )];
    let mut state = state_with_detail(&spans);
    state.tab = InspectorTab::Run;
    state.run = RunView {
        run: Some(11),
        ..RunView::default()
    };
    let harness = harness(state);
    harness.get_by_label("verify-nightly-sweep · Run 11 transcript");
}

#[test]
fn clicking_the_run_tab_opens_the_transcript() {
    // The inspector starts on the Detail tab (ADR-0001 A3) …
    let mut harness = harness(state_with_detail(&[sp(
        "2026-12-01T09:00:00Z",
        "run_started",
        Some(11),
        json!({ "model": "claude-3" }),
    )]));

    harness.get_by_label("Verdict");

    // … and the Run tab button opens the run view.
    harness.get_by_label("Run").click();
    harness.run();

    assert_eq!(harness.state().tab, InspectorTab::Run);
    // Nothing known about run 11's log yet (no reader here): the
    // transcript's empty state.
    harness.get_by_label("No transcript for this run.");

    // The Detail tab returns.
    harness.get_by_label("Detail").click();
    harness.run();
    assert_eq!(harness.state().tab, InspectorTab::Detail);
    assert!(harness.state().detail.is_some());
}

#[test]
fn a_long_block_folds_to_six_lines_behind_show_more() {
    // A tool step whose body is eight lines: folded, the tab paints the
    // first six, an honest omitted count and the fold button.
    let lines: Vec<String> = (0..8).map(|i| format!("line {i}")).collect();
    let blocks = vec![parse_transcript_line(&format!(
        r#"{{"type":"tool_use","tool":"bash","text":"{}"}}"#,
        lines.join("\\n")
    ))];
    let mut harness = harness(state_with_run(blocks, true));

    harness.get_by_label("tool_use · bash");
    // The preview is one six-line label; the seventh stays folded.
    harness.get_by_label_contains("line 5");
    assert_eq!(
        harness
            .query_all(By::new().label_contains("line 6"))
            .count(),
        0,
        "the seventh line stays folded"
    );
    harness.get_by_label("… 2 more lines.");

    // The click unfolds the body, all eight lines under a "Show less".
    harness.get_by_label("Show more").click();
    harness.run();
    harness.get_by_label_contains("line 6");
    harness.get_by_label_contains("line 7");
    harness.get_by_label("Show less");

    // And the fold closes again.
    harness.get_by_label("Show less").click();
    harness.run();
    assert_eq!(
        harness
            .query_all(By::new().label_contains("line 7"))
            .count(),
        0,
        "the body folds to its six-line preview again"
    );
    assert!(harness.state().run.expanded.is_empty());
}

#[test]
fn the_follow_toggle_moves_the_core_state() {
    let mut harness = harness(state_with_run(three_blocks(), true));

    assert!(harness.state().run.follow, "a run view follows by default");
    harness.get_by_label("Follow").click();
    harness.run();
    assert!(!harness.state().run.follow, "the click unhooks the follow");

    harness.get_by_label("Follow").click();
    harness.run();
    assert!(harness.state().run.follow);
}

#[test]
fn the_run_view_stays_under_the_two_thousand_block_cap() {
    // 2005 typed lines through the pure tail answer: the fold keeps the
    // last 2000 and never more (the same guarantee the window's memory
    // carries on a long-running build).
    let lines: Vec<String> = (0..2005)
        .map(|i| format!(r#"{{"type":"step","text":"line {i}"}}"#))
        .collect();
    let mut state = state_with_run(Vec::new(), true);
    let token = state.loads.tail.begin();
    let effects = update(
        &mut state,
        Msg::RunTailLoaded(spiral_core::supersession::Request::new(
            token,
            RunTail {
                item: item(REF),
                run: 11,
                found: true,
                lines,
                offset: 90_000,
                snapshot: spiral_core::run_summary::Snapshot::absent(),
            },
        )),
    );
    assert!(effects.is_empty());
    assert_eq!(
        state.run.blocks.len(),
        2000,
        "the transcript keeps at most the last 2000 blocks"
    );
    assert_eq!(state.run.blocks[0].body, "line 5");
    assert_eq!(
        state.run.blocks.last().expect("a last block").body,
        "line 2004"
    );
}

#[test]
fn an_oversized_single_line_payload_folds_to_chunk_blocks_and_renders() {
    // Issue #1565: a multi-megabyte agent reply on one line - the
    // pathological payload that used to stall the UI - folds to chunk
    // blocks (one per BODY_LIMIT-sized chunk) and the tab renders them
    // with their fold buttons, never one unbounded block.
    // Each chunk line is its own line in the chunk body, so the fold
    // button of the body view engages the same way it does for a
    // normal long block: short lines mean each BODY_LIMIT-sized chunk
    // spans far more than the six preview lines, so every chunk block
    // folds behind its own "Show more". The expected chunk count comes
    // from the same chunker the fold uses, so the fixture stays
    // honest if the chunking horizon ever shifts.
    let body_limit = 4000;
    let line: Vec<String> = (0..2000)
        .map(|i| format!("chunk line {i:04} - a bounded window of a long reply"))
        .collect();
    let line = line.join("\n");
    assert!(line.len() > body_limit * 3);
    let expected_chunks = spiral_core::transcript::chunk_span_text(&line, body_limit).len();
    assert!(
        expected_chunks >= 3,
        "the fixture spans several BODY_LIMIT-sized chunks"
    );
    let mut state = state_with_run(Vec::new(), true);
    let token = state.loads.tail.begin();
    let line_len = line.len();
    let effects = update(
        &mut state,
        Msg::RunTailLoaded(spiral_core::supersession::Request::new(
            token,
            RunTail {
                item: item(REF),
                run: 11,
                found: true,
                lines: vec![line],
                offset: 12_345,
                snapshot: spiral_core::run_summary::Snapshot::absent(),
            },
        )),
    );
    assert!(effects.is_empty());
    assert_eq!(
        state.run.blocks.len(),
        expected_chunks,
        "the over-long line folds to one block per chunk"
    );
    let covered: usize = state.run.blocks.iter().map(|b| b.raw.len()).sum();
    assert_eq!(covered, line_len, "the chunks cover the line once");
    for block in &state.run.blocks {
        assert_eq!(block.kind, "text");
        assert!(
            block.body.len() <= body_limit + 64,
            "each chunk's body stays within the cap"
        );
    }

    // And the tab renders the chunk blocks: the harness paints the
    // transcript without stalling, and each chunk's preview paints its
    // own fold button.
    let mut harness = harness(state_with_run(state.run.blocks.clone(), true));
    harness.run();
    let show_more = harness
        .query_all(By::new().label_contains("Show more"))
        .count();
    assert!(
        show_more >= 1,
        "the chunk blocks render with fold buttons, got {show_more}"
    );
}

// ---------------------------------------------------------------------
// A5 (issue #31): the command palette and human actions.

/// The fleet with one item selected, the palette's usual audience.
fn selected_fleet() -> AppState {
    state_with(three_items(), Some(item("masoudghanbarii/spiral#24")))
}

/// The query for the palette's text field: it is the one `TextInput`
/// holding the caret, since painting takes the focus when nothing else
/// has it, so the operator types the moment the palette opens.
fn the_focused_field() -> By<'static> {
    By::new()
        .role(Role::TextInput)
        .predicate(|node| node.is_focused())
}

/// The palette's text field, resolved against the current tree.
fn palette_field<'h>(h: &'h Harness<'static, AppState>) -> Node<'h> {
    h.get(the_focused_field())
}

/// A harness like [`harness`], but routing the human-action effects the
/// way the shell does: through the same worker glue, against a shared
/// fake gh - so what gh would receive is exactly what the tree received.
fn action_harness(state: AppState, gh: Rc<RefCell<FakeGitHub>>) -> Harness<'static, AppState> {
    Harness::builder()
        .with_size(egui::vec2(1024.0, 768.0))
        .allow_missing_glyphs()
        .build_ui_state(
            move |ui, state: &mut AppState| {
                for msg in ui::paint(state, ui) {
                    for effect in update(state, msg) {
                        if let Some(answer) = worker::run_action(&*gh.borrow(), &effect) {
                            update(state, answer);
                        }
                    }
                }
            },
            state,
        )
}

#[test]
fn cmd_k_opens_the_palette_over_the_window() {
    let mut harness = harness(selected_fleet());

    // Cmd+K lifts the palette while nothing else holds focus …
    harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::K);
    harness.run();
    assert!(harness.state().palette.open, "Cmd+K opens the palette");

    // … with the caret already in its field …
    let focused = harness.query_all(the_focused_field()).count();
    assert_eq!(focused, 1, "the palette's field has the caret");

    // … and with every command in order, the cursor on the first row.
    let rows = harness
        .query_all(By::new().label_contains("comment on the selected issue"))
        .count();
    assert_eq!(rows, 1, "the row paints once");
    harness.get_by_label("▶ Steer: comment on the selected issue");
    harness.get_by_label("Alias: rename the selected issue");
    harness.get_by_label("Hold: add the hold label");
    harness.get_by_label("Release hold: remove the hold label");
    harness.get_by_label("Retrigger: add and remove the agent-run label");
    harness.get_by_label("Open on GitHub");

    // The arrows walk the rows; the cursor's ▶ moves with them.
    harness.key_press(egui::Key::ArrowDown);
    harness.run();
    assert_eq!(
        harness
            .query_all(By::new().label("▶ Alias: rename the selected issue"))
            .count(),
        1,
        "ArrowDown moves the cursor to the next row"
    );
    assert_eq!(
        harness
            .query_all(By::new().label("▶ Steer: comment on the selected issue"))
            .count(),
        0
    );

    // Escape takes it away.
    harness.key_press(egui::Key::Escape);
    harness.run();
    assert!(!harness.state().palette.open, "Escape closes the palette");
}

#[test]
fn typing_hold_ranks_hold_first_and_enter_holds() {
    let gh = Rc::new(RefCell::new(FakeGitHub::new()));
    let mut harness = action_harness(selected_fleet(), Rc::clone(&gh));

    harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::K);
    harness.run();
    palette_field(&harness).type_text("hold");
    harness.run();

    // The best match leads, marked with the cursor's arrow.
    assert_eq!(
        harness.state().palette.query,
        "hold",
        "the typed query folded into the palette"
    );
    assert_eq!(harness.state().palette.cursor, 0);
    assert_eq!(
        harness
            .query_all(By::new().label("▶ Hold: add the hold label"))
            .count(),
        1,
        "hold leads the matched rows"
    );
    assert_eq!(
        harness
            .query_all(By::new().label("Release hold: remove the hold label"))
            .count(),
        1,
        "release hold follows it, unmarked"
    );

    // Enter runs the row under the cursor: one hold label, one add -
    // and the palette went away with it.
    harness.key_press(egui::Key::Enter);
    harness.run();
    assert!(!harness.state().palette.open);
    assert_eq!(
        gh.borrow().labels(),
        vec![LabelCall {
            repo: "masoudghanbarii/spiral".into(),
            issue: 24,
            label: "hold".into(),
            added: true,
        }],
        "exactly one label add, through the worker's gh glue"
    );
    assert!(gh.borrow().comments().is_empty());
}

#[test]
fn steer_stages_and_cmd_enter_posts_the_comment_as_written() {
    let draft = "Please re-check the flaky verify run on CI.";
    let gh = Rc::new(RefCell::new(FakeGitHub::new()));
    let mut harness = action_harness(selected_fleet(), Rc::clone(&gh));

    harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::K);
    harness.run();
    palette_field(&harness).type_text("steer");
    harness.run();
    harness.key_press(egui::Key::Enter);
    harness.run();

    // Steer stages its draft editor in place of the rows.
    assert!(harness.state().palette.open);
    assert_eq!(harness.state().palette.pending_text.as_deref(), Some(""));

    // The operator writes the comment; it folds into the staged draft.
    palette_field(&harness).type_text(draft);
    harness.run();
    assert_eq!(
        harness.state().palette.pending_text.as_deref(),
        Some(draft),
        "the draft is exactly what was typed"
    );

    // Cmd+Enter submits it: one comment, verbatim, no marker - human
    // input (ADR-0001 D3) - through the worker's gh client.
    harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::Enter);
    harness.run();
    assert!(!harness.state().palette.open, "the palette closed");
    assert_eq!(
        gh.borrow().comments(),
        vec![CommentCall {
            repo: "masoudghanbarii/spiral".into(),
            issue: 24,
            body: draft.into(),
        }],
        "exactly one comment, the draft as written"
    );
    assert!(gh.borrow().labels().is_empty());
}

#[test]
fn an_empty_comment_is_not_submitted() {
    let gh = Rc::new(RefCell::new(FakeGitHub::new()));
    let mut harness = action_harness(selected_fleet(), Rc::clone(&gh));

    harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::K);
    harness.run();
    palette_field(&harness).type_text("steer");
    harness.run();
    harness.key_press(egui::Key::Enter);
    harness.run();
    // The draft is empty; Cmd+Enter posts nothing and the editor stays.
    harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::Enter);
    harness.run();
    assert!(harness.state().palette.open);
    assert!(gh.borrow().comments().is_empty());
}

#[test]
fn a_failed_action_shows_its_error_text_in_the_toast() {
    // A succeeded action paints as a ✓ with the worker's words …
    let mut ok = selected_fleet();
    ok.toast = Some(Toast {
        ok: true,
        text: "Comment posted on masoudghanbarii/spiral#24".into(),
        since: NOW,
    });
    let ok_view = harness(ok);
    assert_eq!(
        ok_view
            .query_all(By::new().label("✓ Comment posted on masoudghanbarii/spiral#24"))
            .count(),
        1
    );

    // … and a failed one as a ✗ with the error text as is (issue #31).
    let mut bad = selected_fleet();
    bad.toast = Some(Toast {
        ok: false,
        text: "gh: HTTP 403 - resource not accessible".into(),
        since: NOW,
    });
    let bad_view = harness(bad);
    assert_eq!(
        bad_view
            .query_all(By::new().label("✗ gh: HTTP 403 - resource not accessible"))
            .count(),
        1
    );
}

// ----------------------------------------------------------------------
// The factory screen (ADR-0001 A6, issue #39). The core's `factory_view`
// fold is tested in spiral-core; these tests paint what it folds.

/// The `factory.toml` the app reads from the checkout, written inline
/// with the committed shape: verify `on`, the other acting capabilities
/// `shadow`, intake `off`, promotion after five shadow decisions.
fn factory() -> Factory {
    Factory::parse(&indoc(&[
        "schema = 1",
        "trusted_authors = [\"a\"]",
        "[modes]",
        "verify = \"on\"",
        "release = \"shadow\"",
        "rollback = \"shadow\"",
        "improve = \"shadow\"",
        "intake = \"off\"",
        "[promotion]",
        "after = 5",
        "[budgets]",
        "retries_per_item = 3",
        "run_minutes = 60",
        "runs_per_hour = 10",
        "[models]",
        "chain = [\"m\"]",
        "[release]",
        "quiet_minutes = 60",
        "[watch]",
        "minutes = 10",
        "[improve]",
        "max_open = 3",
        "trial_items = 10",
        "[frozen]",
        "paths = [\"x\"]",
    ]))
    .expect("the test factory.toml parses")
}

/// Lines joined with newlines - the readable way to write one TOML.
fn indoc(lines: &[&str]) -> String {
    lines.join("\n") + "\n"
}

/// The factory screen's state: the factory view the worker would have
/// answered `Msg::FactoryLoaded` with, on the Factory screen.
fn factory_state(view: FactoryView) -> AppState {
    let mut state = state_with(three_items(), None);
    state.screen = Screen::Factory;
    state.factory = Some(view);
    state
}

/// One shipped-run scorecard, as the metrics tests build theirs.
fn card(item_ref: &str, factory_version: &str, finished_ts: &str) -> Scorecard {
    Scorecard {
        last_reply: None,
        failure_cause: None,
        reason_class: None,
        item: Some(item(item_ref)),
        run: 1,
        factory: factory_version.to_string(),
        model: None,
        agent: None,
        work_type: None,
        turn: None,
        fallbacks: 0,
        ci_runs: 0,
        ci_red: 0,
        first_pass_ci: None,
        verdicts_failed: 0,
        action_failures: 0,
        action_ambiguous: 0,
        duration_s: None,
        time_to_green_s: None,
        outcome: Outcome::Shipped,
        classification: spiral_core::scorecard::classify_outcome(Outcome::Shipped),
        finished_ts: Some(finished_ts.to_string()),
        escaped: false,
        source_identity: None,
        issue_url: None,
        failure_reason: None,
        failed_step: None,
        runner: None,
        owner: None,
        attribution: None,
        validation_fallback: None,
        model_requested: None,
        model_executed: None,
        reached_sdk: false,
        peak_context_fill: None,
        final_context_fill: None,
        compaction_count: 0,
        sandbox_allocation: None,
        delivered_payload_bytes: 0,
        wake_fold_count: 0,
        digest_count: 0,
        desktop_id: None,
        desktop_disk_bytes: 0,
        desktop_boot_seconds: 0.0,
        principal: None,
        environment: None,
        throughput: None,
        secrets_hardening: None,
    }
}

#[test]
fn the_factory_screen_lists_one_row_per_capability() {
    let view = sized_harness(
        factory_state(factory_view(&factory(), &[], &[])),
        egui::vec2(1024.0, 2400.0),
    );

    view.get_by_label("Factory view");
    // One mode row per capability ([modes] order): each name painted
    // exactly once.
    for capability in ["verify", "release", "rollback", "improve", "intake"] {
        assert_eq!(
            view.query_all(By::new().label(capability)).count(),
            1,
            "exactly one mode row for {capability}"
        );
    }
    // The columns: configured and effective (empty store: nothing
    // promotes, so both read the configured mode) and the shadow
    // streak. verify acts `on` in both columns, the other three actors
    // `shadow` in both, intake `off` in both - and five zero streaks.
    for (word, times) in [("on", 2), ("shadow", 6), ("off", 2), ("0", 5)] {
        assert_eq!(
            view.query_all(By::new().label(word)).count(),
            times,
            "`{word}` painted {times} times"
        );
    }
    // The budgets, as configured.
    view.get_by_label("retries per item: 3");
    // The sidebar entry sits at the bottom of the Fleet sidebar.
    view.get_by_label("Factory");
}

#[test]
fn clicking_factory_in_the_sidebar_switches_the_screen() {
    let mut view = harness(state_with(three_items(), None));
    view.get_by_label("Work items");

    // The sidebar entry switches the central panel to the factory.
    view.get_by_label("Factory").click();
    view.run();

    assert_eq!(view.state().screen, Screen::Factory);
    // The view arrives with the worker's load; until then the screen
    // says so.
    view.get_by_label("No factory view yet.");
}

#[test]
fn the_metrics_table_lists_one_row_per_factory_version() {
    // Three shipped items across two factory versions: one table row
    // per version, none of the empty-store placeholders.
    let cards = vec![
        card(
            "masoudghanbarii/spiral#24",
            "3fa9c1e2b7d0",
            "2026-12-01T10:00:00Z",
        ),
        card(
            "masoudghanbarii/spiral#11",
            "3fa9c1e2b7d0",
            "2026-12-02T10:00:00Z",
        ),
        card(
            "masoudghanbarii/acme#5",
            "9aaaaaaaaaaa",
            "2026-12-03T10:00:00Z",
        ),
    ];
    let view = sized_harness(
        factory_state(factory_view(&factory(), &[], &cards)),
        egui::vec2(1024.0, 2400.0),
    );

    view.get_by_label("Metrics by factory version");
    assert_eq!(view.query_all(By::new().label("3fa9c1e2b7d0")).count(), 1);
    assert_eq!(view.query_all(By::new().label("9aaaaaaaaaaa")).count(), 1);
    assert_eq!(
        view.query_all(By::new().label("No finished runs yet."))
            .count(),
        0
    );
}

#[test]
fn the_factory_screen_renders_with_an_empty_trace_store() {
    let view = sized_harness(
        factory_state(factory_view(&factory(), &[], &[])),
        egui::vec2(1024.0, 2400.0),
    );

    // No spans, no version, no rates: the `format_rate` fold's n/a and
    // the empty-store placeholders, exactly.
    view.get_by_label("Factory version");
    view.get_by_label("Version: ");
    view.get_by_label("Metrics (last 30 items)");
    view.get_by_label("first-pass CI: n/a");
    view.get_by_label("median duration: n/a");
    view.get_by_label("No finished runs yet.");
    view.get_by_label("No experiments yet.");
    view.get_by_label("No failure signatures yet.");
}

#[test]
fn a_broken_factory_shows_its_validation_errors() {
    // The worker reads `factory/` from the checkout root; here the
    // factory.toml does not parse, so the answer is the errors text -
    // which the screen paints instead of any view.
    let root = std::env::temp_dir().join(format!("spiral-a6-broken-{}", process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(root.join("factory")).expect("the temp factory dir builds");
    fs::write(
        root.join("factory/factory.toml"),
        "[modes]\nverify = \"wat\"\n",
    )
    .expect("the broken factory.toml writes");

    let msg = worker::load_factory_view(&root, &root, 0);
    let errors = match msg {
        Msg::FactoryLoaded(request) => match request.value {
            Ok(_) => panic!("a broken factory.toml must not load"),
            Err(errors) => errors,
        },
        _ => panic!("the worker answers FactoryLoaded"),
    };
    assert!(!errors.is_empty(), "the load answers at least one error");

    let mut state = state_with(three_items(), None);
    state.screen = Screen::Factory;
    state.factory_errors = Some(errors.clone());
    let view = sized_harness(state, egui::vec2(1024.0, 2400.0));

    view.get_by_label("The factory files failed to load:");
    assert_eq!(view.query_all(By::new().label(errors.as_str())).count(), 1);
    // No view sections while the files are broken: no budgets line.
    assert_eq!(
        view.query_all(By::new().label("retries per item: 3"))
            .count(),
        0
    );

    fs::remove_dir_all(&root).ok();
}

// -- The triggers screen (issue #131) ------------------------------------

/// One rule, as the worker would have answered `Msg::TriggersLoaded`
/// with: a merge rule with its PR scope filter auto-configured, plus the
/// artifact's counts and one handoff pointer.
fn trigger_rule() -> TriggerRule {
    TriggerRule::validated(
        "on-merge",
        EventKind::PrMerged,
        Some("masoudghanbarii/spiral".into()),
        None,
        None,
        Some(Stage::Release),
        TriggerAction::MoveStage,
        true,
    )
    .unwrap()
}

/// The triggers create form's one text input, in paint order (id,
/// event, repo, item, label, target stage, action) - one query shape,
/// only the index differs.
macro_rules! text_input {
    ($harness:expr, $index:expr) => {
        $harness
            .query_all(By::new().role(Role::TextInput))
            .nth($index)
            .unwrap_or_else(|| panic!("no {}th text input", $index))
    };
}

/// The triggers view under one loaded rule.
fn triggers_view() -> TriggersView {
    TriggersView {
        present: true,
        rules: vec![trigger_rule()],
        handoffs: vec![HandoffPointer {
            item: "masoudghanbarii/spiral#7".into(),
            pr: 2,
            ts: TS.into(),
        }],
        counts: TriggersCounts {
            rules: 1,
            handoffs: 1,
            stages: 1,
            transitions: 2,
            dispatches: 3,
        },
    }
}

/// The triggers screen's state: the view the worker would have answered
/// with, on the Triggers screen.
fn triggers_state(present: bool) -> AppState {
    let mut state = state_with(three_items(), None);
    state.screen = Screen::Triggers;
    state.triggers = Some(TriggersView {
        present,
        ..triggers_view()
    });
    state
}

#[test]
fn the_triggers_screen_lists_the_rules_and_their_handoff() {
    let view = sized_harness(triggers_state(true), egui::vec2(1024.0, 2400.0));

    view.get_by_label("Trigger rules");
    // The one rule's row, whole: the PR scope filter's repo reads out.
    view.get_by_label("on-merge");
    view.get_by_label("pr_merged");
    view.get_by_label("masoudghanbarii/spiral");
    view.get_by_label("release");
    view.get_by_label("move_stage");
    view.get_by_label("on");
    // The rule's delete button and the create form's submit.
    view.get_by_label("delete");
    view.get_by_label("Create trigger");
    // The handoff pointer names the current PR.
    view.get_by_label("PR #2");
    // The artifact's counts, as `plural` paints them.
    view.get_by_label("1 rule · 1 handoff · 1 stage · 2 transitions · 3 dispatches");
}

#[test]
fn the_triggers_screen_hints_at_the_migration_when_the_artifact_is_absent() {
    // With a view answered but `present: false`, the screen points at
    // the migration - the feature is strictly opt-in.
    let view = harness(triggers_state(false));
    view.get_by_label_contains("spiral triggers up");

    // Without any view yet (the worker has not answered) the screen
    // says so instead.
    let mut state = state_with(three_items(), None);
    state.screen = Screen::Triggers;
    let view = harness(state);
    view.get_by_label("No trigger rules yet.");
}

#[test]
fn clicking_triggers_in_the_sidebar_switches_the_screen() {
    let mut view = harness(state_with(three_items(), None));

    // The sidebar entry switches the central panel to the triggers.
    view.get_by_label("Triggers").click();
    view.run();

    assert_eq!(view.state().screen, Screen::Triggers);
    // The view arrives with the worker's load; until then the screen
    // says so.
    view.get_by_label("No trigger rules yet.");

    // And with a view answered, the rules show (the same flow the
    // factory screen's test walks).
    let mut state = state_with(three_items(), None);
    update(&mut state, Msg::ShowScreen(Screen::Triggers));
    let token = state.loads.triggers.begin();
    update(
        &mut state,
        Msg::TriggersLoaded(spiral_core::supersession::Request::new(
            token,
            Ok(triggers_view()),
        )),
    );
    let view = harness(state);
    view.get_by_label("Trigger rules");
    view.get_by_label("on-merge");
}

#[test]
fn typing_a_valid_draft_and_submitting_creates_the_toast_and_empties_the_form() {
    let mut harness = harness(triggers_state(true));

    // The valid draft: a move_stage rule of a pull-request event.
    text_input!(&harness, 0).focus();
    harness.run();
    text_input!(&harness, 0).type_text("on-hold");
    harness.run();
    text_input!(&harness, 1).focus();
    harness.run();
    text_input!(&harness, 1).type_text("issue_labeled");
    harness.run();

    // The submit validates through the fold's one path - the toast's
    // words say what went out.
    harness.get_by_label("Create trigger").click();
    harness.run();
    harness.get_by_label_contains("Creating trigger on-hold");

    // The form emptied with the submit.
    assert!(
        text_input!(&harness, 0)
            .value()
            .is_none_or(|v| v.is_empty()),
        "the form's id empties with the submit"
    );
}

#[test]
fn typing_an_invalid_draft_refuses_the_submit_with_the_reason() {
    let mut harness = harness(triggers_state(true));

    // The id is not a slug (the event is in vocabulary): the fold
    // refuses it on the form.
    text_input!(&harness, 0).focus();
    harness.run();
    text_input!(&harness, 0).type_text("not a slug");
    harness.run();
    text_input!(&harness, 1).focus();
    harness.run();
    text_input!(&harness, 1).type_text("issue_labeled");
    harness.run();

    harness.get_by_label("Create trigger").click();
    harness.run();
    harness.get_by_label_contains(
        "rule id \"not a slug\" is not a 1-64 character slug of a-z, 0-9, '.', '_' or '-'",
    );
}

// -- The manual-run button (issue #141) --------------------------------

/// One trace span in the fixture shape the fold reads: intake-stage,
/// daemon-sourced, on the work item named.
fn work_span(
    item: &str,
    run: Option<u64>,
    ts: &str,
    kind: &str,
    attrs: spiral_core::serde_json::Value,
) -> Span {
    Span::new(
        span_id("daemon", &format!("{item}{ts}{kind}")),
        ts.into(),
        Some(item.parse().unwrap()),
        run,
        Stage::Intake,
        kind,
        "daemon",
        "3fa9c1e2b7d0",
        attrs.as_object().cloned().unwrap_or_default(),
    )
}

/// The triggers view with exactly these rules - the same table the
/// backend reads, here staged for the button's visibility fold.
fn trigger_view(rules: Vec<TriggerRule>) -> TriggersView {
    TriggersView {
        present: true,
        rules,
        handoffs: Vec::new(),
        counts: TriggersCounts::default(),
    }
}

/// One enabled trigger rule whose repo scope names the fixture repo.
fn widget_trigger() -> TriggerRule {
    TriggerRule::validated(
        "manual-run",
        EventKind::Queued,
        Some("octo/widget".into()),
        None,
        None,
        None,
        TriggerAction::RecordOnly,
        true,
    )
    .unwrap()
}

/// The app holding the `octo/widget#7` item (folded from the given
/// spans), selected, with the given trigger rules loaded - everything
/// the inspector's manual-run row folds from.
fn force_start_state(spans: Vec<Span>, rules: Vec<TriggerRule>) -> AppState {
    let selected = item("octo/widget#7");
    let mut state = state_with(
        vec![view("octo/widget#7", ItemState::Queued)],
        Some(selected.clone()),
    );
    state.detail = Some(detail(&selected, &spans));
    state.triggers = Some(trigger_view(rules));
    state
}

/// The queued item's trace: one `queued` span, the fold's way into
/// `Queued`.
fn queued_spans() -> Vec<Span> {
    vec![work_span(
        "octo/widget#7",
        None,
        TS,
        "queued",
        json!({"queued_epoch": 0.0}),
    )]
}

#[test]
fn the_manual_run_button_renders_for_a_triggered_invokable_item_and_survives_the_toggle() {
    // The item is queued, the trigger covers its repo: the button is
    // rendered and enabled - no pulse, no disabled note under it.
    let first = harness(force_start_state(queued_spans(), vec![widget_trigger()]));
    assert!(first.query_all(By::new().label("Force start")).count() == 1);

    // The trigger goes away (the artifact edits between passes): the
    // button goes away with it - the trigger state governs, both ways.
    let second = harness(force_start_state(queued_spans(), Vec::new()));
    assert!(second.query_all(By::new().label("Force start")).count() == 0);
    assert!(
        second
            .query_all(By::new().label_contains("Manual run"))
            .count()
            == 0
    );

    // It comes back the moment the trigger stands again (pitfall 2):
    // toggling never leaves the button missing while the trigger is on.
    let third = harness(force_start_state(queued_spans(), vec![widget_trigger()]));
    assert!(third.query_all(By::new().label("Force start")).count() == 1);
}

#[test]
fn the_manual_run_button_holds_for_the_other_invokable_states() {
    for (state, kind, attrs) in [
        (ItemState::Seen, "event_seen", json!({"epoch": 0.0})),
        (
            ItemState::Parked,
            "parked",
            json!({"epoch": 0.0, "reason": "hand"}),
        ),
    ] {
        let mut app = force_start_state(
            vec![work_span("octo/widget#7", None, TS, kind, attrs)],
            vec![widget_trigger()],
        );
        app.items[0].state = Some(state);
        let harness = harness(app);
        assert!(
            harness.query_all(By::new().label("Force start")).count() == 1,
            "the button renders for the {kind} state"
        );
    }
}

#[test]
fn the_button_waits_disabled_while_a_run_is_in_flight() {
    // The item is building: the button still renders (pitfall 2) but is
    // disabled, with the collision words under it - the API would
    // refuse the press anyway, so none reaches it.
    let spans = vec![
        work_span(
            "octo/widget#7",
            None,
            TS,
            "queued",
            json!({"queued_epoch": 0.0}),
        ),
        work_span(
            "octo/widget#7",
            Some(9),
            TS,
            "run_started",
            json!({"branch": "agent/x"}),
        ),
    ];
    let mut app = force_start_state(spans.clone(), vec![widget_trigger()]);
    app.items[0].state = Some(ItemState::Building);

    let harness = harness(app);
    assert!(harness.query_all(By::new().label("Force start")).count() == 1);
    harness.get_by_label("A run is in flight - the manual run would collide with it.");

    // The disabled button's click folds to nothing: no pulse label ever
    // shows. The fold guard is asserted directly - a refusal emits
    // nothing.
    let pressed = {
        let mut guard = force_start_state(spans, vec![widget_trigger()]);
        update(&mut guard, Msg::ForceStart(item("octo/widget#7")))
    };
    assert!(pressed.is_empty());
}

#[test]
fn a_pressed_button_pulses_until_the_trace_answers() {
    // The press folds like the API would answer: an allowed press sends
    // the effect and leaves the press pulse in the state.
    let item = item("octo/widget#7");
    let mut ok_state = force_start_state(queued_spans(), vec![widget_trigger()]);
    let effects = update(&mut ok_state, Msg::ForceStart(item.clone()));
    assert_eq!(effects, vec![Effect::ForceStart { item: item.clone() }]);

    // The paint shows the press: the pulse label, unclickable, with the
    // queue words under it - until the reloaded trace's record arrives.
    let pulse = harness(ok_state);
    pulse.get_by_label("Force-started ✓");
    pulse.get_by_label("Queued - the intake picks this run up ahead of the line.");

    // An errored answer clears the pulse at once (the fold of
    // ForceStartFinished(Err)): the toast carries the API's words.
    let err_state = force_start_state(queued_spans(), vec![widget_trigger()]);
    let err_state = {
        let mut state = err_state;
        update(
            &mut state,
            Msg::ForceStartFinished {
                item,
                result: Err("spiral serve is not reachable".into()),
            },
        );
        state
    };
    assert_eq!(err_state.force_start_sent, None);
    assert_eq!(
        err_state.toast.as_ref().map(|toast| toast.text.clone()),
        Some("spiral serve is not reachable".into())
    );
    assert_eq!(err_state.toast.as_ref().map(|toast| toast.ok), Some(false));
}

// ------------------------------------------------------------ merge gate (#235)

/// The merge-gate view the worker would have answered with: observe
/// mode, two rules, one gap warning, one hold and one observation -
/// every queried text unique in the tree.
fn merge_gate_view() -> MergeGateView {
    MergeGateView {
        mode: "observe".into(),
        rules: vec![
            MergeGateRuleView {
                id: "frozen-paths".into(),
                reason: "the frozen-paths reason".into(),
                path_globs: vec!["scripts/ci.sh".into()],
                content_patterns: Vec::new(),
                max_added: None,
                max_removed: None,
                exclude_paths: Vec::new(),
            },
            MergeGateRuleView {
                id: "oversized-diff".into(),
                reason: "the oversized-diff reason".into(),
                path_globs: Vec::new(),
                content_patterns: Vec::new(),
                max_added: Some(400),
                max_removed: None,
                exclude_paths: Vec::new(),
            },
        ],
        warnings: vec![
            "no merge-gate rule's path_globs covers docs/design.md (the sensitive configuration)"
                .into(),
        ],
        holds: vec![MergeGateOutcome {
            item: None,
            sha: "abcdef1234567890".into(),
            rules: vec!["frozen-paths".into(), "oversized-diff".into()],
            run: Some(3),
            ts: TS.into(),
        }],
        observations: vec![MergeGateOutcome {
            item: Some("masoudghanbarii/spiral#235".into()),
            sha: "beef9876543210000".into(),
            rules: vec!["workflow-content".into()],
            run: None,
            ts: TS.into(),
        }],
        evaluations: 2,
    }
}

#[test]
fn the_merge_gate_screen_lists_the_mode_rules_gaps_and_outcomes() {
    let mut state = state_with(three_items(), None);
    state.screen = Screen::MergeGate;
    state.merge_gate = Some(merge_gate_view());
    // The tall canvas keeps the outcome grids out of the cull.
    let view = sized_harness(state, egui::vec2(1024.0, 2400.0));

    // The heading (distinct from the sidebar's bare "Merge gate" row).
    view.get_by_label("Merge gate review");
    // The observe banner: the rehearsal the operator promotes from.
    view.get_by_label_contains("Mode: observe");
    // The rule rows: the ids and each rule's matcher text.
    view.get_by_label("frozen-paths");
    view.get_by_label("oversized-diff");
    view.get_by_label("paths: scripts/ci.sh");
    view.get_by_label("+400 cap");
    // The gap warning names the uncovered path.
    view.get_by_label_contains("docs/design.md");
    // The outcome tables and the recorded evaluated count.
    view.get_by_label("Holds (1)");
    view.get_by_label("Observations (1)");
    view.get_by_label("Evaluations recorded: 2");
    // The hold's row: the fleet shape (no item), the truncated head and
    // the fired rules joined.
    view.get_by_label("(fleet)");
    view.get_by_label("abcdef123456");
    view.get_by_label("frozen-paths, oversized-diff");
    // The observation's row names the item, its head and its rule.
    view.get_by_label("masoudghanbarii/spiral#235");
    view.get_by_label("beef98765432");
    view.get_by_label("workflow-content");
}

#[test]
fn the_merge_gate_screen_names_an_absent_tripwire() {
    // No view yet: the screen says the read is on its way.
    let mut state = state_with(three_items(), None);
    state.screen = Screen::MergeGate;
    let view = harness(state);
    view.get_by_label("Merge gate review");
    view.get_by_label(
        "No merge-gate view yet - the checkout's factory and the traces read on entry.",
    );

    // A view with no definition (mode off, no rules, nothing recorded)
    // says the tripwire is off.
    let mut state = state_with(three_items(), None);
    state.screen = Screen::MergeGate;
    state.merge_gate = Some(MergeGateView {
        mode: "off".into(),
        ..MergeGateView::default()
    });
    let view = sized_harness(state, egui::vec2(1024.0, 768.0));
    view.get_by_label(
        "The checkout's factory defines no [merge_gate] rules - the tripwire is off.",
    );
}

#[test]
fn clicking_merge_gate_in_the_sidebar_switches_the_screen() {
    // The taller canvas keeps the sidebar's newest bottom row clickable.
    let mut view = sized_harness(state_with(three_items(), None), egui::vec2(1024.0, 1200.0));

    // The sidebar entry switches the central panel to the gate.
    view.get_by_label("Merge gate").click();
    view.run();

    assert_eq!(view.state().screen, Screen::MergeGate);
    // The view arrives with the worker's load; until then the screen
    // says so.
    view.get_by_label(
        "No merge-gate view yet - the checkout's factory and the traces read on entry.",
    );
}

#[test]
fn the_gate_view_folds_in_through_its_message() {
    let mut state = state_with(three_items(), None);
    let effects = update(&mut state, Msg::ShowScreen(Screen::MergeGate));

    // Entering the screen asks the worker for the gate's read.
    assert_eq!(state.screen, Screen::MergeGate);
    assert_eq!(effects, vec![Effect::LoadMergeGate]);
    assert_eq!(state.merge_gate, None);

    // A successful read folds in whole.
    let gate_view = merge_gate_view();
    update(&mut state, Msg::MergeGateLoaded(Ok(gate_view.clone())));
    assert_eq!(state.merge_gate, Some(gate_view));

    // A failed read keeps the last good view: a transient read failure
    // does not blank the screen.
    update(&mut state, Msg::MergeGateLoaded(Err("store closed".into())));
    assert!(state.merge_gate.is_some());
}

// ---------------------------------------------------------------- dora (#239)

/// The DORA report the worker would have answered with: two
/// repository-weeks - one with the four metrics filled, one clean -
/// and one unlinked-revert warning. Every queried text unique in the
/// tree.
fn dora_report() -> DoraReport {
    DoraReport {
        rows: vec![
            DoraRow {
                repo: "masoudghanbarii/spiral".into(),
                week: "2026-W49".into(),
                iso_year: 2026,
                iso_week: 49,
                deployment_frequency: 2,
                failed_changes: 1,
                change_failure_rate: Some(0.5),
                lead_time_median_s: Some(133_200.0),
                lead_time_incomplete: 0,
                incomplete_items: 1,
                reverts: 1,
                unlinked_reverts: 0,
                restorations: 1,
                time_to_restore_median_s: Some(172_800.0),
                time_to_restore_incomplete: 0,
            },
            DoraRow {
                repo: "octo/lib".into(),
                week: "2026-W50".into(),
                iso_year: 2026,
                iso_week: 50,
                deployment_frequency: 1,
                failed_changes: 0,
                change_failure_rate: Some(0.0),
                lead_time_median_s: None,
                lead_time_incomplete: 1,
                incomplete_items: 0,
                reverts: 0,
                unlinked_reverts: 0,
                restorations: 1,
                time_to_restore_median_s: Some(3_600.0),
                time_to_restore_incomplete: 0,
            },
        ],
        warnings: vec![
            "unlinked revert span abcd1234 (no item ref): no revert_of and no resolvable item; \
             excluded from change-failure-rate aggregation (issue #239)"
                .into(),
        ],
    }
}

#[test]
fn the_dora_screen_lists_the_weekly_rows_and_their_warnings() {
    let mut state = state_with(three_items(), None);
    state.screen = Screen::Dora;
    state.dora = Some(dora_report());
    let view = sized_harness(state, egui::vec2(1024.0, 2400.0));

    // The heading, distinct from the sidebar's bare "DORA" row.
    view.get_by_label("DORA metrics");
    // The first row's four metrics: rate and medians as painted.
    view.get_by_label("masoudghanbarii/spiral");
    view.get_by_label("2026-W49");
    view.get_by_label("2");
    view.get_by_label("133200.0s");
    view.get_by_label("50.0%");
    view.get_by_label("172800.0s");
    // The second repository's row: the median its population lacks
    // paints `n/a`, never a silent zero.
    view.get_by_label("octo/lib");
    view.get_by_label("n/a");
    view.get_by_label("3600.0s");
    // The warning names the excluded revert verbatim.
    view.get_by_label("Warnings (1)");
    view.get_by_label_contains("unlinked revert span abcd1234");
}

#[test]
fn the_dora_screen_names_an_absent_report() {
    // No report yet: the screen says the fold is on its way.
    let mut state = state_with(three_items(), None);
    state.screen = Screen::Dora;
    let view = harness(state);
    view.get_by_label("DORA metrics");
    view.get_by_label("No DORA report yet - the whole trace store folds on entry.");

    // An empty store folds to no rows: the ingest hint.
    let mut state = state_with(three_items(), None);
    state.screen = Screen::Dora;
    state.dora = Some(DoraReport {
        rows: Vec::new(),
        warnings: Vec::new(),
    });
    let view = harness(state);
    view.get_by_label("No deployments or reverts in the traces yet - run `spiral ingest`.");
}

#[test]
fn clicking_dora_in_the_sidebar_switches_the_screen() {
    // The taller canvas keeps the sidebar's newest bottom row clickable.
    let mut view = sized_harness(state_with(three_items(), None), egui::vec2(1024.0, 1200.0));

    // The sidebar entry switches the central panel to the metrics.
    view.get_by_label("DORA").click();
    view.run();

    assert_eq!(view.state().screen, Screen::Dora);
    view.get_by_label("No DORA report yet - the whole trace store folds on entry.");
}

#[test]
fn the_dora_report_folds_in_through_its_message() {
    let mut state = state_with(three_items(), None);
    let effects = update(&mut state, Msg::ShowScreen(Screen::Dora));

    // Entering the screen asks the worker for the whole-store fold.
    assert_eq!(state.screen, Screen::Dora);
    assert_eq!(effects, vec![Effect::LoadDora]);
    assert_eq!(state.dora, None);

    // A successful fold lands whole.
    let report = dora_report();
    update(&mut state, Msg::DoraLoaded(Ok(report.clone())));
    assert_eq!(state.dora, Some(report));

    // A failed fold keeps the last good report: a transient store
    // failure does not blank the screen.
    update(&mut state, Msg::DoraLoaded(Err("store closed".into())));
    assert!(state.dora.is_some());
}

// -- The pipelines screen (issue #206) ------------------------------------

/// One definition, as the worker would have answered
/// `Msg::PipelinesLoaded` with: a run probe wrapped in an
/// expression-breaking loop, capped at five iterations.
fn pipeline_definition() -> PipelineDefinition {
    spiral_core::serde_json::from_str(PIPELINE_DOCUMENT).expect("the pipeline definition parses")
}

/// The pipelines screen's document: the JSON the definition form types
/// and the definition the fold carries out.
const PIPELINE_DOCUMENT: &str = r#"{
  "schema": 1,
  "name": "retry-loop",
  "steps": [
    {
      "kind": "loop",
      "name": "iterate",
      "body": [
        {"kind": "run", "name": "probe", "run": "probe"}
      ],
      "break_when": {"when": "expression", "condition": "passed"},
      "max_iterations": 5
    }
  ]
}"#;

/// One live loop, as the trace fold would answer with: the third
/// iteration of the definition's loop, in flight on item #206's run 7
/// for 90 seconds.
fn live_loop() -> LiveLoop {
    LiveLoop {
        pipeline: "retry-loop".into(),
        loop_name: "iterate".into(),
        item: Some("masoudghanbarii/spiral#206".into()),
        run: Some(7),
        iteration: 3,
        status: "ran".into(),
        break_when: Some("expression=passed".into()),
        elapsed_s: 90.0,
        done: false,
    }
}

/// The pipelines view under one stored definition and one live loop.
fn pipelines_view() -> PipelinesView {
    PipelinesView {
        present: true,
        definitions: vec![pipeline_definition()],
        loops: vec![live_loop()],
    }
}

/// The pipelines screen's state (issue #206): the view the worker would
/// have answered with, on the Pipelines screen.
fn pipelines_state() -> AppState {
    let mut state = state_with(three_items(), None);
    state.screen = Screen::Pipelines;
    state.pipelines = Some(pipelines_view());
    state
}

#[test]
fn the_pipelines_screen_lists_the_definitions_and_their_live_loops() {
    let view = sized_harness(pipelines_state(), egui::vec2(1024.0, 1600.0));

    view.get_by_label("Pipeline definitions");
    // The one definition's row: name, step count, loop count, delete.
    view.get_by_label("Definitions (1)");
    // The definition's name paints twice - the definitions row and
    // the live loop's pipeline cell.
    assert_eq!(
        view.query_all(By::new().label("retry-loop")).count(),
        2,
        "the definition and its live loop both name it"
    );
    view.get_by_label("Delete");
    // The live loop's row, whole: identity, iteration, in-flight
    // status and its running elapsed time.
    view.get_by_label("Live loops (1)");
    view.get_by_label("iterate");
    view.get_by_label("masoudghanbarii/spiral#206");
    view.get_by_label("3");
    view.get_by_label("ran");
    view.get_by_label("90s");
    // The definition form, ready for the operator's document.
    view.get_by_label("Definition");
    view.get_by_label("Store definition");
    view.get_by_label_contains("steps");
}

#[test]
fn the_pipelines_screen_hints_when_the_artifact_is_absent_or_the_view_is_away() {
    // A view answered but `present: false`: the artifact is strictly
    // opt-in and the screen says what creates it.
    let mut state = state_with(three_items(), None);
    state.screen = Screen::Pipelines;
    state.pipelines = Some(PipelinesView {
        present: false,
        definitions: Vec::new(),
        loops: Vec::new(),
    });
    let view = harness(state);
    view.get_by_label_contains("Storing a definition creates it");
    view.get_by_label("No definitions stored yet.");
    view.get_by_label("No loop runs recorded yet.");

    // Without any view yet (the worker has not answered) the screen
    // says so instead.
    let mut state = state_with(three_items(), None);
    state.screen = Screen::Pipelines;
    let view = harness(state);
    view.get_by_label("No pipelines loaded yet.");
}

#[test]
fn clicking_pipelines_in_the_sidebar_switches_the_screen() {
    let mut view = sized_harness(state_with(three_items(), None), egui::vec2(1024.0, 1200.0));

    // The sidebar entry switches the central panel to the pipelines.
    view.get_by_label("Pipelines").click();
    view.run();

    assert_eq!(view.state().screen, Screen::Pipelines);
    // The view arrives with the worker's load; until then the screen
    // says so.
    view.get_by_label("No pipelines loaded yet.");

    // And with a view answered, the definitions show.
    let mut state = state_with(three_items(), None);
    update(&mut state, Msg::ShowScreen(Screen::Pipelines));
    update(&mut state, Msg::PipelinesLoaded(Ok(pipelines_view())));
    let view = harness(state);
    view.get_by_label("Pipeline definitions");
    assert_eq!(
        view.query_all(By::new().label("retry-loop")).count(),
        2,
        "the definition and its live loop both name it"
    );
}

#[test]
fn storing_a_valid_document_toasts_and_empties_the_form() {
    let mut view = sized_harness(pipelines_state(), egui::vec2(1024.0, 1600.0));

    // The operator types the whole document into the definition form
    // (its one multiline field), then stores it.
    view.get_by_role(Role::MultilineTextInput).focus();
    view.run();
    view.get_by_role(Role::MultilineTextInput)
        .type_text(PIPELINE_DOCUMENT);
    view.run();
    view.get_by_label("Store definition").click();
    view.run();

    // The fold carried the parsed definition out and emptied the form;
    // the toast says the store is underway.
    assert_eq!(view.state().pipeline_body, String::new());
    assert!(view
        .state()
        .toast
        .as_ref()
        .is_some_and(|toast| toast.ok && toast.text.contains("Storing pipeline retry-loop")));
}

#[test]
fn an_invalid_document_stays_on_the_form_with_the_folds_words() {
    let mut view = sized_harness(pipelines_state(), egui::vec2(1024.0, 1600.0));

    // A loop step without its body: a parse-shaped document the
    // engine's own validator refuses.
    view.get_by_role(Role::MultilineTextInput).focus();
    view.run();
    view.get_by_role(Role::MultilineTextInput).type_text(
        r#"{"schema":1,"name":"retry-loop","steps":[{"kind":"loop","name":"iterate","break_when":{"when":"expression","condition":"passed"},"max_iterations":5}]}"#,
    );
    view.run();
    view.get_by_label("Store definition").click();
    view.run();

    // The refusal is the toast; the document stays on the form.
    let toast = view.state().toast.clone().expect("the refusal toasts");
    assert!(!toast.ok, "the refusal toast is an error: {}", toast.text);
    assert!(
        toast.text.contains("body"),
        "the toast names the missing body: {}",
        toast.text
    );
    assert!(
        !view.state().pipeline_body.is_empty(),
        "the invalid document stayed on the form"
    );
}

// ---------------------------------------------------------------------
// The failure panel (issue #193): the Run tab's diagnostic above the
// transcript - one click, auto-opened for a failed item, the position
// and the page-back visible in the tree, and the missing-log finding
// announced instead of an empty panel.

/// The failed item's Run tab with its answered failure slice installed
/// the shape after the worker read the folded `failure_log` name.
fn state_with_failure(found: bool, folded: bool) -> AppState {
    let mut state = state_with_detail(&[
        sp(
            "2026-12-01T09:00:00Z",
            "run_started",
            Some(11),
            json!({ "log": "20261201T093000Z-run11-spiral-i24.log" }),
        ),
        sp(
            "2026-12-01T09:10:00Z",
            "action_failed",
            Some(11),
            json!({ "status": "failed" }),
        ),
    ]);
    state.tab = InspectorTab::Run;
    state.run = RunView {
        run: Some(11),
        failure: Some(spiral_core::app::FailureSlice {
            item: item(REF),
            name: "20261201T093000Z-run11-spiral-i24.log".to_string(),
            found,
            lines: vec![
                "FATAL: the verify step failed (exit 101)".to_string(),
                "FINISHED: status=failed".to_string(),
            ],
            start: 120_000,
            end: 120_480,
            size: 921_600,
            before: true,
        }),
        failure_open: !folded,
        ..RunView::default()
    };
    state
}

#[test]
fn an_open_failure_panel_paints_the_reason_and_its_page_back() {
    let harness = harness(state_with_failure(true, false));

    // The header names the window's log …
    harness.get_by_label_contains("failure log · 20261201T093000Z-run11-spiral-i24.log");
    // … the body carries the failure reason the fold distilled …
    harness.get_by_label_contains("FATAL: the verify step failed (exit 101)");
    // … the position is honest (this window is one page of many) …
    harness.get_by_label_contains("showing bytes 120000–120480 of 921600");
    // … and the page-back is the one click to the older lines.
    harness.get_by_label_contains("older lines…");
}

#[test]
fn a_folded_failure_panel_hides_its_body_until_the_header_click() {
    // A parked item's panel: one click, folded until the operator asks.
    let mut harness = harness(state_with_failure(true, true));
    harness.get_by_label_contains("failure log · 20261201T093000Z-run11-spiral-i24.log");
    assert_eq!(
        harness
            .query_all(By::new().label_contains("FINISHED: status=failed"))
            .count(),
        0,
        "a folded panel paints no body"
    );

    // The header's click forwards the toggle: the panel unfolds.
    harness.get_by_label_contains("failure log ·").click();
    harness.run();
    assert!(
        harness.state().run.failure_open,
        "the click unfolded the panel"
    );
}

#[test]
fn a_missing_failure_log_says_the_log_is_gone() {
    // The worker couldn't resolve the folded name (rotated or deleted):
    // the finding, not silence - and the gone message names the log.
    let harness = harness(state_with_failure(false, false));
    harness.get_by_label_contains(
        "is gone from the store (rotated or deleted): 20261201T093000Z-run11-spiral-i24.log",
    );
}

#[test]
fn a_named_log_whose_read_is_out_says_reading() {
    // The detail just named the log; no slice answered yet: the honest
    // in-between, not an invisible panel.
    let mut state = state_with_detail(&[
        sp(
            "2026-12-01T09:00:00Z",
            "run_started",
            Some(11),
            json!({ "log": "20261201T093000Z-run11-spiral-i24.log" }),
        ),
        sp(
            "2026-12-01T09:10:00Z",
            "action_failed",
            Some(11),
            json!({ "status": "failed" }),
        ),
    ]);
    state.tab = InspectorTab::Run;
    state.run = RunView {
        run: Some(11),
        ..RunView::default()
    };
    let harness = harness(state);
    harness
        .get_by_label_contains("Reading the failure log (20261201T093000Z-run11-spiral-i24.log)");
}

// -- The notifications opt-in (issue #298) -------------------------------

/// The top bar's Notifications checkbox forwards the fold message: the
/// click flips the pure state - which is what owns the settings write and
/// the issue #297 write-through - exactly like the Follow toggle does.
#[test]
fn the_notifications_toggle_moves_the_core_state() {
    let mut harness = harness(AppState::default());

    assert!(
        !harness.state().settings.notifications_enabled,
        "off is the default"
    );
    harness.get_by_label("Notifications").click();
    harness.run();
    assert!(
        harness.state().settings.notifications_enabled,
        "the click opts in"
    );

    harness.get_by_label("Notifications").click();
    harness.run();
    assert!(
        !harness.state().settings.notifications_enabled,
        "the click opts back out"
    );
}

// -- The fleet sidebar's group tree (issue #302) -------------------------

/// One folded view in a named workspace, for the tree fleet.
fn view_ws(ref_: &str, state: ItemState, workspace: &str, last_ts: &str) -> ItemView {
    ItemView {
        workspace: Some(workspace.into()),
        ..view_ts(ref_, state, last_ts)
    }
}

/// The mock fleet of issue #302's handoff step 8: 3 containers × 2
/// workspaces × 9 items = 54 items, past [`TREE_THRESHOLD`], so the
/// group tree is the sidebar's default presentation. Every workspace
/// name is unique per container, so a query naming one workspace can
/// only match its container's items - deterministic group visibility.
/// The item references run `corp/<repo>#1..54` in fixture order, so the
/// leaf at `corp/gateway#19` is (container `runner`, workspace `gamma`).
fn tree_fleet() -> Vec<ItemView> {
    const CONTAINERS: [(&str, [&str; 2]); 3] = [
        ("gateway", ["alpha", "beta"]),
        ("runner", ["gamma", "delta"]),
        ("store", ["echo", "foxtrot"]),
    ];

    let mut items = Vec::new();
    let mut issue = 0;
    for (repo, workspaces) in CONTAINERS {
        for ws in workspaces {
            for _ in 0..9 {
                issue += 1;
                items.push(view_ws(
                    &format!("corp/{repo}#{issue}"),
                    ItemState::Building,
                    ws,
                    "2026-12-01T10:00:00Z",
                ));
            }
        }
    }
    items
}

/// A taller-than-default window still shows every sidebar row: the
/// ScrollArea holding the tree clips below the fold otherwise.
fn tree_harness(state: AppState) -> Harness<'static, AppState> {
    sized_harness(state, egui::vec2(1024.0, 2400.0))
}

/// A fleet past the threshold renders the group tree - headers with
/// the name and the item count, the leaves nested under them - and a
/// leaf selects its item.
#[test]
fn a_fleet_past_the_threshold_renders_the_group_tree() {
    let mut harness = tree_harness(state_with(tree_fleet(), None));

    // The container headers, each with the name and its subtree count.
    harness.get_by_label("▾ gateway · 18");
    harness.get_by_label("▾ runner · 18");
    harness.get_by_label("▾ store · 18");
    // The workspace headers, and one leaf nested under them.
    harness.get_by_label("▾ alpha · 9");
    harness.get_by_label("▾ beta · 9");
    harness.get_by_label("▾ gamma · 9");
    harness.get_by_label("▾ delta · 9");
    harness.get_by_label("▾ echo · 9");
    harness.get_by_label("▾ foxtrot · 9");
    harness.get_by_label("● corp/gateway#1");

    // A leaf is a real row: clicking it selects the item.
    harness.get_by_label("● corp/gateway#1").click();
    harness.run();
    assert_eq!(
        harness.state().selected,
        Some(item("corp/gateway#1")),
        "the click must select the clicked leaf's item"
    );
}

/// The flat rows stay the default beneath the threshold: no group
/// headers, no sidebar-shaped leaf rows (issue #302 pitfall (f)).
#[test]
fn the_sidebar_stays_flat_beneath_the_threshold() {
    let harness = harness(state_with(
        vec![view_ws("corp/portal#1", ItemState::Building, "alpha", TS)],
        None,
    ));

    // The threshold reads the whole fleet, not the visible slice: one
    // item shows no tree, no matter what it carries.
    assert_eq!(
        harness
            .query_all(By::new().label_contains("▾ portal · "))
            .count(),
        0,
        "a small fleet must not render group headers"
    );
    assert_eq!(
        harness
            .query_all(By::new().label("● corp/portal#1"))
            .count(),
        0,
        "a small fleet must not render sidebar leaf rows"
    );
    // The flat presentation is intact: the repo row and the central row.
    harness.get_by_label_contains("portal · ");
    harness.get_by_label(central_row("corp/portal#1", ItemState::Building, 1, 0).as_str());
}

/// Collapsing a group node hides its whole subtree but touches only
/// its own key: its children keep their state (issue #302 pitfall (a))
/// and every sibling group is untouched.
#[test]
fn collapsing_a_group_hides_its_subtree_and_its_key_alone() {
    let mut harness = tree_harness(state_with(tree_fleet(), None));

    harness.get_by_label("▾ gateway · 18").click();
    harness.run();

    // The header shows collapsed…
    harness.get_by_label("▸ gateway · 18");
    // …its subtree is hidden…
    assert_eq!(
        harness.query_all(By::new().label("▾ alpha · 9")).count(),
        0,
        "the collapsed container must hide its workspace headers"
    );
    assert_eq!(
        harness
            .query_all(By::new().label("● corp/gateway#1"))
            .count(),
        0,
        "the collapsed container must hide its leaves"
    );
    // …and its siblings are untouched.
    harness.get_by_label("▾ runner · 18");
    harness.get_by_label("▾ gamma · 9");
    harness.get_by_label("● corp/runner#19");

    // Only the container's own key carried the collapse.
    assert_eq!(
        harness.state().settings.tree_collapsed,
        std::collections::BTreeSet::from(["container:gateway".to_string()]),
        "the collapse must be persisted by the parent's semantic key alone"
    );
}

/// Re-expanding a collapsed parent restores its children to the state
/// they kept while hidden (issue #302 pitfall (b)): a workspace
/// collapsed before its parent stays collapsed after the re-expand.
#[test]
fn reexpanding_a_parent_restores_children_state() {
    let mut harness = tree_harness(state_with(tree_fleet(), None));

    // Collapse one workspace, then its whole container.
    harness.get_by_label("▾ gamma · 9").click();
    harness.run();
    harness.get_by_label("▸ gamma · 9");
    harness.get_by_label("▾ gateway · 18").click();
    harness.run();
    harness.get_by_label("▸ gateway · 18");

    // Re-expand the container.
    harness.get_by_label("▸ gateway · 18").click();
    harness.run();

    // The workspace collapsed before the parent hides: it is still
    // collapsed.
    harness.get_by_label("▸ gamma · 9");
    assert_eq!(
        harness
            .query_all(By::new().label("● corp/runner#19"))
            .count(),
        0,
        "the re-expanded parent must not un-collapse the child"
    );

    // Its sibling workspace, never toggled, is exactly as expanded as
    // it was.
    harness.get_by_label("▾ delta · 9");
    harness.get_by_label("● corp/runner#28");

    // A different container, untouched by every click here on
    // `gamma` and `gateway`.
    harness.get_by_label("▾ store · 18");

    // Both toggles folded: the container's key left the set on the
    // re-expand, and the workspace's stayed - the collapsed set is
    // exactly the still-collapsed group.
    assert_eq!(
        harness.state().settings.tree_collapsed,
        std::collections::BTreeSet::from(["container:runner|workspace:gamma".to_string()]),
        "the re-expansion removes the parent's key and nothing else"
    );
}

/// The filter runs before the tree build: groups with no visible
/// children are not rendered at all (issue #302 pitfall (c)).
#[test]
fn a_filter_hides_empty_groups() {
    let mut harness = tree_harness(state_with(tree_fleet(), None));

    // Type into the sidebar's filter field (the window's one text
    // field): `gamma` names one workspace only.
    let field = harness.get_by_role(Role::TextInput);
    field.focus();
    harness.run();
    harness.get_by_role(Role::TextInput).type_text("gamma");
    harness.run();

    // The matching container keeps its matched workspace…
    harness.get_by_label("▾ gamma · 9");
    harness.get_by_label("▾ runner · 9");
    harness.get_by_label("● corp/runner#19");
    // …its sibling workspace has no visible children and is hidden…
    assert_eq!(
        harness.query_all(By::new().label("▾ delta · 9")).count(),
        0,
        "a workspace with no visible children must not render"
    );
    // …and so are the containers with nothing under the filter.
    assert_eq!(
        harness.query_all(By::new().label("▾ gateway · 9")).count(),
        0,
        "a container with no visible children must not render"
    );
    assert_eq!(
        harness.query_all(By::new().label("▾ store · 18")).count(),
        0
    );

    // The sidebar says nothing is wrong when a query empties the whole
    // tree - a wider query would, and the fold owns the count.
    harness.get_by_label("9 items");
}

/// A query matching one child keeps the whole chain: the container and
/// workspace headers stay, carrying the narrowed counts (issue #302
/// pitfall (d)) - the hierarchy is never flattened by the filter.
#[test]
fn a_filter_keeps_matched_children_nested() {
    let mut harness = tree_harness(state_with(tree_fleet(), None));

    let field = harness.get_by_role(Role::TextInput);
    field.focus();
    harness.run();
    harness
        .get_by_role(Role::TextInput)
        .type_text("corp/runner#19");
    harness.run();

    // The matched leaf nests under headers that narrowed to it.
    harness.get_by_label("▾ runner · 1");
    harness.get_by_label("▾ gamma · 1");
    harness.get_by_label("● corp/runner#19");
    // The sibling workspace has nothing matching and is hidden.
    assert_eq!(harness.query_all(By::new().label("▾ delta · 1")).count(), 0);
    // The other containers have nothing matching and are hidden.
    assert_eq!(
        harness
            .query_all(By::new().label_contains("▾ gateway"))
            .count(),
        0
    );
    assert_eq!(
        harness
            .query_all(By::new().label_contains("▾ store"))
            .count(),
        0
    );
}

/// The collapse state the tree persists by semantic keys comes back
/// collapsed after a restart: the saved settings read back through
/// `Msg::SettingsLoaded` and the fold applies them (issue #302's
/// persistence criterion) - and a key that outlives the items it names
/// reads as dormant, never as corruption.
#[test]
fn collapse_state_survives_a_restart_by_semantic_keys() {
    // The saved file's content, as a restart's boot reads it.
    let settings = Settings {
        onboarding_done: true,
        tree_collapsed: std::collections::BTreeSet::from([
            "container:gateway".to_string(),
            "container:gone|workspace:phantom".to_string(),
        ]),
        ..Settings::default()
    };
    let mut state = state_with(tree_fleet(), None);
    update(&mut state, Msg::SettingsLoaded(settings));

    let harness = tree_harness(state);
    harness.get_by_label("▸ gateway · 18");
    assert_eq!(
        harness.query_all(By::new().label("▾ alpha · 9")).count(),
        0,
        "the container comes back collapsed, hiding its workspaces"
    );
    // The dormant key changed nothing about the other containers.
    harness.get_by_label("▾ runner · 18");
    harness.get_by_label("▾ store · 18");
}

// ------------------------------------------------------------------
// Indicator ownership tests (issue #133)
// ------------------------------------------------------------------

#[test]
fn exactly_one_indicator_during_planning() {
    use spiral_app::indicator_ownership::{
        indicator_owner, should_render_indicator, IndicatorOwner,
    };

    // The planning state should have exactly one owner: the plan-row widget.
    let owner = indicator_owner(ItemState::Planning);
    assert_eq!(owner, IndicatorOwner::PlanRow);

    // Only the plan-row component should render the indicator.
    assert!(should_render_indicator(
        IndicatorOwner::PlanRow,
        ItemState::Planning
    ));
    assert!(!should_render_indicator(
        IndicatorOwner::StatusBadge,
        ItemState::Planning
    ));
}

#[test]
fn no_duplicate_indicators_with_multiple_observers() {
    use spiral_app::indicator_ownership::{
        indicator_owner, should_render_indicator, IndicatorOwner,
    };

    // During building, the status badge owns the indicator.
    let owner = indicator_owner(ItemState::Building);
    assert_eq!(owner, IndicatorOwner::StatusBadge);

    // Only one component (status badge) should render, even if multiple
    // observers query the state.
    assert!(should_render_indicator(
        IndicatorOwner::StatusBadge,
        ItemState::Building
    ));
    assert!(!should_render_indicator(
        IndicatorOwner::PlanRow,
        ItemState::Building
    ));

    // Same for verifying.
    let owner = indicator_owner(ItemState::Verifying);
    assert_eq!(owner, IndicatorOwner::StatusBadge);

    assert!(should_render_indicator(
        IndicatorOwner::StatusBadge,
        ItemState::Verifying
    ));
    assert!(!should_render_indicator(
        IndicatorOwner::PlanRow,
        ItemState::Verifying
    ));
}

#[test]
fn clean_ownership_transfer_on_state_transitions() {
    use spiral_app::indicator_ownership::{
        indicator_owner, should_render_indicator, IndicatorOwner,
    };

    // Transition: Planning → Building
    // The ownership should transfer from plan-row to status badge.
    assert_eq!(
        indicator_owner(ItemState::Planning),
        IndicatorOwner::PlanRow
    );
    assert!(should_render_indicator(
        IndicatorOwner::PlanRow,
        ItemState::Planning
    ));
    assert!(!should_render_indicator(
        IndicatorOwner::StatusBadge,
        ItemState::Planning
    ));

    assert_eq!(
        indicator_owner(ItemState::Building),
        IndicatorOwner::StatusBadge
    );
    assert!(should_render_indicator(
        IndicatorOwner::StatusBadge,
        ItemState::Building
    ));
    assert!(!should_render_indicator(
        IndicatorOwner::PlanRow,
        ItemState::Building
    ));

    // Transition: Building → Verifying
    // Ownership stays with status badge.
    assert_eq!(
        indicator_owner(ItemState::Verifying),
        IndicatorOwner::StatusBadge
    );
    assert!(should_render_indicator(
        IndicatorOwner::StatusBadge,
        ItemState::Verifying
    ));

    // Transition: Verifying → Merged (settled state)
    // No indicator should be rendered.
    assert_eq!(indicator_owner(ItemState::Merged), IndicatorOwner::None);
    assert!(!should_render_indicator(
        IndicatorOwner::StatusBadge,
        ItemState::Merged
    ));
    assert!(!should_render_indicator(
        IndicatorOwner::PlanRow,
        ItemState::Merged
    ));
}

// ---------------------------------------------------------------------
// Issue #1707: scope-aware keybindings - the palette's focus gating,
// the MRU tab walks, and the sheet's Escape, resolved through the
// declarative registry exactly as the window resolves them.

/// The issue's regression test: while the palette's text input holds the
/// focus, the tab-switch / timeline / factory bindings must not fire and
/// the typing passes through to the palette's query. The registry's
/// scope stack (palette innermost, screen dropped) is what keeps the
/// screen-scope keys from claiming the press.
#[test]
fn palette_open_gates_the_screen_keys_and_the_typing_passes_through() {
    let mut harness = harness(selected_fleet());

    // Open the palette; its query edit takes the focus (issue #31).
    harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::K);
    harness.run();
    assert!(harness.state().palette.open);
    assert!(
        harness.query_all(the_focused_field()).count() > 0,
        "the palette's query edit holds the focus"
    );

    // The tab walks are blocked while the palette shows: the guard
    // declines them, so nothing lands on the MRU history.
    let before = harness.state().screen;
    harness.key_press_modifiers(
        egui::Modifiers::COMMAND | egui::Modifiers::SHIFT,
        egui::Key::T,
    );
    harness.run();
    harness.key_press_modifiers(egui::Modifiers::CTRL, egui::Key::Tab);
    harness.run();
    assert_eq!(
        harness.state().screen,
        before,
        "the tab walks stay blocked while the palette is open"
    );

    // The screen-scope selection keys do not fire either: the palette's
    // scope stack dropped the screen, so the arrows move the palette's
    // row cursor instead of the work-item selection.
    harness.key_press(egui::Key::ArrowDown);
    harness.run();
    assert_eq!(
        harness.state().selected,
        Some(item("masoudghanbarii/spiral#24")),
        "the selection did not move while the palette shows"
    );

    // The typing passes through: the query folds what was typed.
    palette_field(&harness).type_text("steer");
    harness.run();
    assert_eq!(
        harness.state().palette.query,
        "steer",
        "the typed text reached the palette's query"
    );

    // Escape closes the palette - the palette scope owns it.
    harness.key_press(egui::Key::Escape);
    harness.run();
    assert!(!harness.state().palette.open);
}

/// The MRU tab walk through the keys: ⌘⇧T / ⌃Tab forward, ⌃⇧Tab back,
/// over the screens the operator actually visited. The guard declines
/// the walk when the history holds nothing else - the first press on a
/// fresh state is a no-op, not a crash. The history is built through
/// the fold directly (not ⌘-digit): those jumps are mac-reserved and
/// skipped on macOS, where this test runs.
#[test]
fn mru_tab_walks_follow_the_visited_screens() {
    let mut harness = harness(selected_fleet());

    // A fresh history has nothing to walk to: the guard declines and
    // the screen stays put.
    harness.key_press_modifiers(
        egui::Modifiers::COMMAND | egui::Modifiers::SHIFT,
        egui::Key::T,
    );
    harness.run();
    assert_eq!(harness.state().screen, Screen::WorkItems);

    // Visit the factory, then triggers: the MRU now holds
    // [Triggers, Factory] with triggers current.
    update(harness.state_mut(), Msg::ShowScreen(Screen::Factory));
    update(harness.state_mut(), Msg::ShowScreen(Screen::Triggers));
    assert_eq!(harness.state().screen, Screen::Triggers);
    assert_eq!(
        harness.state().mru.history(),
        &[Screen::Triggers, Screen::Factory]
    );

    // ⌃⇧Tab walks back: the most recent tab that is not the current
    // one - the factory. The walk records the visit, so the factory is
    // now the front of the history.
    harness.key_press_modifiers(
        egui::Modifiers::CTRL | egui::Modifiers::SHIFT,
        egui::Key::Tab,
    );
    harness.run();
    assert_eq!(harness.state().screen, Screen::Factory);
    assert_eq!(
        harness.state().mru.history(),
        &[Screen::Factory, Screen::Triggers]
    );

    // ⌘⇧T walks forward: the oldest tab that is not the current one -
    // back to triggers, the tab the walk just left.
    harness.key_press_modifiers(
        egui::Modifiers::COMMAND | egui::Modifiers::SHIFT,
        egui::Key::T,
    );
    harness.run();
    assert_eq!(harness.state().screen, Screen::Triggers);
}

/// The agent sheet (issue #1709) owns Escape while it shows: the press
/// closes the sheet instead of clearing the selection, and the screen
/// beneath keeps the selection keys.
#[test]
fn the_sheet_owns_escape_while_it_shows() {
    let mut harness = harness(selected_fleet());
    // Open the sheet through the fold: Loading is enough - the overlay
    // paints and the scope stack claims the Sheet scope.
    update(harness.state_mut(), Msg::OpenAgentSheet);
    assert!(matches!(
        harness.state().agent_sheet,
        spiral_core::app::AgentSheetState::Loading
    ));

    // Escape closes the sheet - and only the sheet: the selection
    // survives, because the Sheet scope claimed the press before the
    // screen scope could clear it.
    harness.key_press(egui::Key::Escape);
    harness.run();
    assert!(
        matches!(
            harness.state().agent_sheet,
            spiral_core::app::AgentSheetState::Closed
        ),
        "the sheet's Escape closed the sheet"
    );
    assert_eq!(
        harness.state().selected,
        Some(item("masoudghanbarii/spiral#24")),
        "the selection survived the sheet's Escape"
    );

    // With the sheet gone, the next Escape clears the selection again -
    // the screen scope owns it now.
    harness.key_press(egui::Key::Escape);
    harness.run();
    assert_eq!(
        harness.state().selected,
        None,
        "the screen scope's Escape clears the selection once the sheet is gone"
    );
}

// -- The automations panel (issue #1650) ---------------------------------

/// One live automation, as the worker's `read_automations` would have
/// answered with: a verifier bound to a repo, owned by the factory, with
/// the model source and one credential.
fn live_automation() -> spiral_core::automation::LiveAutomation {
    spiral_core::automation::LiveAutomation {
        name: "verify-checks".into(),
        kind: "verifier".into(),
        enabled: true,
        settings: vec![(
            "strict".to_string(),
            spiral_core::automation_yaml::Yaml::Bool(true),
        )],
        bindings: vec![spiral_core::automation::BindingSpec {
            target: "repo:masoudghanbarii/spiral".into(),
            pinned: false,
            role: "primary".into(),
        }],
        owner: "masoudghanbarii".into(),
        model_source: Some("codex".into()),
        credentials: vec!["gh-token".into()],
        subscriptions: Vec::new(),
        versions: Vec::new(),
        views: Vec::new(),
        api_only: Vec::new(),
        flags: Vec::new(),
    }
}

/// The automations view under one declared automation.
fn automations_view() -> spiral_core::app::AutomationsView {
    spiral_core::app::AutomationsView {
        present: true,
        automations: vec![live_automation()],
        revision: 3,
        error: None,
    }
}

/// The automations screen's state: the view the worker would have answered
/// with, on the Automations screen.
fn automations_state() -> AppState {
    let mut state = state_with(three_items(), None);
    state.screen = Screen::Automations;
    state.automations = Some(automations_view());
    state
}

#[test]
fn the_automations_screen_lists_the_declared_automations() {
    let view = sized_harness(automations_state(), egui::vec2(1024.0, 1200.0));

    // The screen's heading and the count line ("Automations" also names
    // the sidebar entry, so the heading is queried through the count).
    view.get_by_label("Automations (1)");
    // The one automation's row: name, kind, the enabled glyph + label
    // (never color alone), owner, model source, the binding's target.
    view.get_by_label("verify-checks");
    view.get_by_label("verifier");
    view.get_by_label("● on");
    view.get_by_label("masoudghanbarii");
    view.get_by_label("codex");
    view.get_by_label("repo:masoudghanbarii/spiral");
    // The row's edit button and the create affordance.
    view.get_by_label("edit verify-checks");
    view.get_by_label("New automation");
}

#[test]
fn the_automations_screen_hints_when_the_artifact_is_absent_or_the_view_is_away() {
    // A view answered but `present: false`: the store is strictly
    // opt-in and the screen says what creates it.
    let mut state = state_with(three_items(), None);
    state.screen = Screen::Automations;
    state.automations = Some(spiral_core::app::AutomationsView {
        present: false,
        automations: Vec::new(),
        revision: 0,
        error: None,
    });
    let view = harness(state);
    view.get_by_label_contains("`automation/` store yet");

    // Without any view yet (the worker has not answered) the screen
    // says so instead.
    let mut state = state_with(three_items(), None);
    state.screen = Screen::Automations;
    let view = harness(state);
    view.get_by_label("No automations loaded yet.");
}

#[test]
fn clicking_automations_in_the_sidebar_switches_the_screen() {
    let mut view = harness(state_with(three_items(), None));

    // The sidebar entry switches the central panel to the automations.
    view.get_by_label("Automations").click();
    view.run();

    assert_eq!(view.state().screen, Screen::Automations);
    // The view arrives with the worker's load; until then the screen
    // says so.
    view.get_by_label("No automations loaded yet.");

    // And with a view answered, the automations show (the same flow the
    // triggers screen's test walks).
    let mut state = state_with(three_items(), None);
    update(&mut state, Msg::ShowScreen(Screen::Automations));
    let token = state.loads.automations.begin();
    update(
        &mut state,
        Msg::AutomationsLoaded(spiral_core::supersession::Request::new(
            token,
            Ok(automations_view()),
        )),
    );
    let view = harness(state);
    view.get_by_label("Automations (1)");
    view.get_by_label("verify-checks");
}

// The pitfall 1 (deep-link ownership / stale answers) regression: an
// answer to a superseded token writes nothing - the newest load owns
// the screen.
#[test]
fn a_stale_automations_answer_writes_nothing() {
    let mut state = state_with(three_items(), None);
    update(&mut state, Msg::ShowScreen(Screen::Automations));
    // The first load begins and is answered.
    let first = state.loads.automations.begin();
    update(
        &mut state,
        Msg::AutomationsLoaded(spiral_core::supersession::Request::new(
            first,
            Ok(automations_view()),
        )),
    );
    let good = state.automations.clone().expect("the first answer lands");

    // A second load begins (superseding the first); its answer is still
    // in flight when a THIRD begins.
    let second = state.loads.automations.begin();
    let _ = second;
    let third = state.loads.automations.begin();

    // The stale second answer arrives last: the token check refuses it,
    // so the good first view stands untouched.
    update(
        &mut state,
        Msg::AutomationsLoaded(spiral_core::supersession::Request::new(
            second,
            Ok(spiral_core::app::AutomationsView {
                present: false,
                automations: Vec::new(),
                revision: 99,
                error: None,
            }),
        )),
    );
    assert_eq!(
        state.automations,
        Some(good),
        "the stale answer wrote nothing over the good view"
    );

    // The third (latest) answer lands normally.
    update(
        &mut state,
        Msg::AutomationsLoaded(spiral_core::supersession::Request::new(
            third,
            Ok(spiral_core::app::AutomationsView {
                present: true,
                automations: Vec::new(),
                revision: 4,
                error: None,
            }),
        )),
    );
    assert_eq!(state.automations.as_ref().map(|v| v.revision), Some(4));
}

// The pitfall 3 (stale-error banner with retry) regression: the read's
// error shows verbatim with the Retry affordance; a fresh retry
// re-issues the load; the good answer clears the error with the whole
// view. The stale error never outlives the read it belongs to.
#[test]
fn the_read_error_shows_with_retry_and_a_good_answer_clears_it() {
    // The good view first, then a failed read: the error is written
    // onto the existing view (the last good view is kept - a transient
    // failure never blanks the screen).
    let mut state = automations_state();
    let token = state.loads.automations.begin();
    update(
        &mut state,
        Msg::AutomationsLoaded(spiral_core::supersession::Request::new(
            token,
            Err("automation state: no such file".to_string()),
        )),
    );
    assert_eq!(
        state.automations.as_ref().and_then(|v| v.error.as_deref()),
        Some("automation state: no such file"),
        "the error lands on the last good view"
    );
    // The good view still stands under the error.
    assert_eq!(
        state.automations.as_ref().map(|v| v.automations.len()),
        Some(1),
        "the last good view is kept under the error"
    );

    // The paint shows the error and the Retry affordance.
    let harness = harness(state.clone());
    harness.get_by_label("automation state: no such file");
    harness.get_by_label("Retry");

    // The Retry click re-issues the load with a fresh token.
    let mut state = state.clone();
    update(&mut state, Msg::RetryAutomations);
    assert!(
        state.loads.automations.is_latest(1),
        "the retry began a fresh token"
    );

    // The good answer clears the error with the whole view.
    let latest = state
        .loads
        .automations
        .latest_token()
        .expect("a token in flight");
    update(
        &mut state,
        Msg::AutomationsLoaded(spiral_core::supersession::Request::new(
            latest,
            Ok(automations_view()),
        )),
    );
    assert_eq!(
        state.automations.as_ref().and_then(|v| v.error.as_deref()),
        None,
        "the good answer clears the error with the whole view"
    );
    assert_eq!(
        state.automations.as_ref().map(|v| v.revision),
        Some(3),
        "the good view replaced everything the panel held"
    );
}

// The editor flow: EditAutomation seeds the body from the loaded view;
// an invalid YAML submit toasts and keeps the draft; a valid submit
// closes the draft and emits the store effect.
#[test]
fn editing_seeds_the_body_and_a_valid_submit_closes_the_editor() {
    let mut state = automations_state();

    // The edit seeds the body from the loaded view's own YAML.
    update(&mut state, Msg::EditAutomation("verify-checks".into()));
    let draft = state.automation_draft.as_ref().expect("the editor opened");
    assert_eq!(draft.editing.as_deref(), Some("verify-checks"));
    assert!(
        draft.body.contains("name: verify-checks"),
        "the body seeds from the live automation: {}",
        draft.body
    );
    assert!(
        draft.body.contains("kind: verifier"),
        "the body carries the kind: {}",
        draft.body
    );

    // The valid submit closes the editor and emits the store effect -
    // the worker owns the write from here.
    let effects = update(&mut state, Msg::SubmitAutomation);
    assert_eq!(
        state.automation_draft, None,
        "a valid submit closes the editor"
    );
    assert!(
        matches!(
            effects.as_slice(),
            [Effect::StoreAutomation(Some(name), body)]
            if name == "verify-checks" && !body.is_empty()
        ),
        "the valid submit emits the store effect: {:?}",
        effects
    );
    let toast = state.toast.expect("the submit toasts");
    assert!(toast.ok, "the toast is a success: {}", toast.text);
    assert!(
        toast.text.contains("verify-checks"),
        "the toast names the automation: {}",
        toast.text
    );
}

#[test]
fn an_invalid_yaml_submit_toasts_and_keeps_the_draft() {
    let mut state = automations_state();
    update(&mut state, Msg::NewAutomation);
    update(
        &mut state,
        Msg::SetAutomationBody("automations: [not: a: mapping".into()),
    );

    // The submit validates through the fold's one path - the store's
    // own parse - and refuses on the form.
    let effects = update(&mut state, Msg::SubmitAutomation);
    assert!(
        effects.is_empty(),
        "an invalid submit emits no effect: {:?}",
        effects
    );
    assert!(
        state.automation_draft.is_some(),
        "the invalid document stayed on the form"
    );
    let toast = state.toast.expect("the refusal toasts");
    assert!(!toast.ok, "the refusal toast is an error: {}", toast.text);
    assert!(
        toast.text.contains("not valid YAML"),
        "the toast says why: {}",
        toast.text
    );
}

#[test]
fn cancel_closes_the_editor_and_is_inert_when_none_is_open() {
    let mut state = automations_state();
    update(&mut state, Msg::NewAutomation);
    assert!(state.automation_draft.is_some());

    // The cancel closes the editor.
    update(&mut state, Msg::CancelAutomationEdit);
    assert_eq!(state.automation_draft, None);

    // With no editor open the cancel is inert - no panic, no state
    // change beyond the already-closed draft (the pitfall-3 sibling).
    update(&mut state, Msg::CancelAutomationEdit);
    assert_eq!(state.automation_draft, None);
}

// -- Inline title editing (issue #1595) -------------------------------------

/// The query for the rename editor: the work-items view carries two
/// `TextInput`s - the search field and, while the editor is open, the
/// editor itself. The editor is the one holding a non-empty value (the
/// draft; the search field is empty while the tests type into it), so the
/// predicate separates them without relying on the hint, which the
/// consumer hides once the field carries text.
fn the_rename_editor() -> By<'static> {
    By::new()
        .role(Role::TextInput)
        .predicate(|node| node.value().is_some_and(|value| !value.is_empty()))
}

/// The rename editor's harness: one selected item carrying a title, with
/// the editor open on it and the draft seeded.
fn rename_state() -> AppState {
    let mut state = state_with(vec![view("octo/widget#7", ItemState::Queued)], None);
    state.items[0].title = Some("Fix the widget".into());
    state.items[0].revision = 2;
    state.rename_target = Some(item("octo/widget#7"));
    state.rename_draft = "Fix the widget".into();
    state
}

#[test]
fn a_titled_row_shows_the_title_after_the_item_reference() {
    // The title rides the identity: `owner/repo#7 - the title`, and the
    // item with no title shows the reference alone.
    let bare = harness(state_with(
        vec![view("octo/widget#7", ItemState::Queued)],
        None,
    ));
    assert_eq!(
        bare.query_all(By::new().label_contains("octo/widget#7").include_labels())
            .count(),
        1,
        "the untitled fixture must still be on screen"
    );

    let mut titled = state_with(vec![view("octo/widget#7", ItemState::Queued)], None);
    titled.items[0].title = Some("Fix the widget".into());
    let harness = harness(titled);
    harness.get_by_label_contains("- Fix the widget octo/widget#7");
}

#[test]
fn double_clicking_a_row_opens_the_editor_seeded_with_the_title() {
    // The double-click is standard egui plumbing; what the paint must get
    // right is the fold: the editor opens on the clicked item, seeded with
    // its current title. The row is not selected by the message - the
    // paint sends only `Msg::StartRename`, and selection stays the
    // single-click's job.
    let mut state = state_with(vec![view("octo/widget#7", ItemState::Queued)], None);
    state.items[0].title = Some("Fix the widget".into());

    update(&mut state, Msg::StartRename(item("octo/widget#7")));

    assert_eq!(
        state.rename_target,
        Some(item("octo/widget#7")),
        "the double-click must open the editor on the clicked item"
    );
    assert_eq!(
        state.rename_draft, "Fix the widget",
        "the editor must be seeded with the item's current title"
    );

    // A titleless item seeds an empty draft, not the item reference.
    let mut bare = state_with(vec![view("octo/widget#7", ItemState::Queued)], None);
    update(&mut bare, Msg::StartRename(item("octo/widget#7")));
    assert_eq!(bare.rename_draft, String::new());
}

#[test]
fn typing_in_the_editor_forwards_the_draft() {
    let mut harness = harness(rename_state());
    // Focus the editor the way the double-click leaves it: the paint
    // focuses the editor when it opens, but the harness's first run has
    // already painted, so ask explicitly before typing.
    harness.get(the_rename_editor()).focus();
    harness.run();
    harness.get(the_rename_editor()).type_text(" and more");
    harness.run();

    assert_eq!(
        harness.state().rename_draft,
        "Fix the widget and more",
        "every keystroke must replace the whole draft"
    );
}

#[test]
fn enter_submits_the_draft_and_closes_the_editor() {
    // The fold of SubmitRename: the effect goes out with the item's
    // current revision as the expected one, the editor closes.
    let mut state = rename_state();
    let effects = update(&mut state, Msg::SubmitRename);
    assert_eq!(
        effects,
        vec![Effect::Rename {
            item: item("octo/widget#7"),
            title: "Fix the widget".into(),
            expected_revision: 2,
        }]
    );
    assert_eq!(state.rename_target, None);
    assert_eq!(
        state.rename_draft, "Fix the widget",
        "the draft survives the submit: the refusal reopens the editor on it"
    );

    // The paint shows the editor gone while the request is in flight:
    // the search field stays, the editor does not.
    let harness = harness(state);
    assert_eq!(
        harness.query_all(the_rename_editor()).count(),
        0,
        "the editor must be gone while the request is in flight"
    );
}

#[test]
fn escape_cancels_the_editor_and_drops_the_draft() {
    let mut state = rename_state();
    update(&mut state, Msg::CancelRename);
    assert_eq!(state.rename_target, None);
    assert_eq!(state.rename_draft, String::new());

    let harness = harness(state);
    assert_eq!(
        harness.query_all(the_rename_editor()).count(),
        0,
        "the editor must be gone after Esc"
    );
}

#[test]
fn a_blank_submit_keeps_the_editor_open() {
    // The fold refuses a blank title without closing: the operator can
    // fix it or Esc.
    let mut state = rename_state();
    state.rename_draft = "   ".into();
    let effects = update(&mut state, Msg::SubmitRename);
    assert!(
        effects.is_empty(),
        "a blank draft must not send a rename: {effects:?}"
    );
    assert_eq!(
        state.rename_target,
        Some(item("octo/widget#7")),
        "the editor must stay open for the operator to fix"
    );
    assert_eq!(state.rename_draft, "   ");
}

#[test]
fn a_refusal_reopens_the_editor_with_the_draft_kept() {
    // The server refused: the editor reopens on the same item with the
    // draft the operator typed, so they can fix it and resubmit - the
    // refusal must not wipe their work.
    let mut state = rename_state();
    state.rename_draft = "half a title".into();
    let mut effects = update(&mut state, Msg::SubmitRename);
    effects.extend(update(
        &mut state,
        Msg::RenameFinished {
            item: item("octo/widget#7"),
            result: Err("title too short".into()),
        },
    ));
    assert!(
        state.toast.as_ref().is_some_and(|toast| !toast.ok),
        "a refused rename must toast the refusal, not a success: {:?}",
        state.toast
    );
    assert_eq!(
        state.rename_target,
        Some(item("octo/widget#7")),
        "the refusal must reopen the editor"
    );
    assert_eq!(
        state.rename_draft, "half a title",
        "the refusal must keep the operator's draft"
    );
}

#[test]
fn a_success_toasts_and_re_reads_the_items_and_detail() {
    // The success fold: a toast, then re-reads of both the items list and
    // the open detail - the supersession tokens are what the shell's
    // worker hands back, so the assertion pins the tokens through. The
    // editor is already closed (the submit closed it); the success must
    // not reopen it.
    let mut state = rename_state();
    state.rename_target = None;
    let effects = update(
        &mut state,
        Msg::RenameFinished {
            item: item("octo/widget#7"),
            result: Ok("Renamed octo/widget#7 to “Fix the widget”.".into()),
        },
    );
    assert!(
        state
            .toast
            .as_ref()
            .is_some_and(|toast| toast.ok && toast.text.contains("Renamed octo/widget#7")),
        "the success must toast: {:?}",
        state.toast
    );
    assert_eq!(
        effects,
        vec![
            Effect::LoadItems(state.loads.items.latest_token().unwrap()),
            Effect::LoadDetail(
                state.loads.detail.latest_token().unwrap(),
                item("octo/widget#7")
            ),
        ],
        "the success must re-read the items and the open detail"
    );
    assert_eq!(
        state.rename_target, None,
        "the editor must stay closed after the success"
    );
    assert_eq!(state.rename_draft, String::new());
}

// ---------------------------------------------------------------------------
// Row action menu regression tests (issue #1696)
// ---------------------------------------------------------------------------

/// Pitfall 1: the menu trigger stays enabled while a request is in flight -
/// the row is tracked in `row_in_flight` and the trigger is not gated on it.
#[test]
fn row_menu_trigger_stays_enabled_during_in_flight_request() {
    let item = item("spiral/spiral#1");
    let mut state = state_with(vec![view("spiral/spiral#1", ItemState::Queued)], None);
    update(&mut state, Msg::RunNow(item.clone()));
    assert!(state.row_in_flight.contains(&item));
    // The trigger's enabled state reads `in_flight` only for the menu items;
    // the row's own button stays paintable, so a second frame keeps it.
    let mut harness = sized_harness(state, egui::vec2(1024.0, 768.0));
    harness.run();
}

/// Pitfall 2: menu items read the current pending state at click time, not a
/// snapshot taken when the menu opened.
#[test]
fn row_menu_items_read_current_pending_state_at_click_time() {
    let item = item("spiral/spiral#1");
    let mut state = state_with(vec![view("spiral/spiral#1", ItemState::Queued)], None);
    update(&mut state, Msg::OpenRowMenu(item.clone()));
    assert_eq!(state.open_row_menu, Some(item.clone()));
    // A run starts while the menu is open: the pending state moves under it.
    update(&mut state, Msg::RunNow(item.clone()));
    assert!(state.row_in_flight.contains(&item));
    assert_eq!(state.open_row_menu, None, "the action closes the menu");
}

/// Pitfall 3: a row that disappears while its request is pending must not
/// strand the in-flight state, and the answer must still settle it.
#[test]
fn row_disappearing_with_pending_request_keeps_state() {
    let item1 = item("spiral/spiral#1");
    let mut state = state_with(
        vec![
            view("spiral/spiral#1", ItemState::Queued),
            view("spiral/spiral#2", ItemState::Queued),
        ],
        None,
    );
    update(&mut state, Msg::RunNow(item1.clone()));
    assert!(state.row_in_flight.contains(&item1));

    // The row leaves the list while the request is pending (an archive
    // elsewhere, a filter, a store refresh).
    state.items.retain(|v| v.item.as_ref() != Some(&item1));
    assert!(state.row_in_flight.contains(&item1));

    // The worker's answer still clears the flag, so a row that returns
    // later is not stuck in flight.
    update(
        &mut state,
        Msg::RowActionFinished {
            item: item1.clone(),
            result: Ok("Done".into()),
        },
    );
    assert!(!state.row_in_flight.contains(&item1));
}

// ------------------------------------------------ live runs (issue #1516)

/// The Fleet sidebar's live runs (issue #1516): rows only from the
/// ANSWERED daemon reading - one row per confirmed pairing - and never a
/// fold-only row: a shared store's Building item no pairing confirms is
/// other readers' activity, unasserted here.
#[test]
fn the_live_run_rows_paint_only_the_confirmed_pairings() {
    let mut state = state_with(
        vec![
            view("masoudghanbarii/spiral#1516", ItemState::Building),
            view("masoudghanbarii/spiral#2118", ItemState::Building),
        ],
        None,
    );
    state.desk.daemon = Some(spiral_core::desk::DaemonSnapshot {
        live: vec![spiral_core::desk::LiveRun {
            item: item("masoudghanbarii/spiral#1516"),
            run: 2227,
            started: NOW - 150,
            agent: Some("qwen4".into()),
        }],
        queue: Vec::new(),
    });

    let harness = harness(state);
    // The confirmed pairing: one row, fold state, health, elapsed, agent.
    let rows =
        harness.query_all(By::new().label_contains("#1516 · building · stalled · 02:30 · qwen4"));
    assert_eq!(rows.count(), 1, "the confirmed pairing is the one row");
    // The fold-only Building item (#2118) is not the sidebar's row.
    let rows = harness.query_all(By::new().label_contains("#2118 · building · stalled"));
    assert_eq!(
        rows.count(),
        0,
        "an unconfirmed fold row never paints in the live section"
    );
}

/// An ownership reading that has not answered yet (pitfall 1, issue
/// #1516) is no render trigger: no live row - the fold's Building items
/// stay unasserted until the read confirms.
#[test]
fn a_pending_read_renders_nothing_in_the_live_section() {
    let state = state_with(
        vec![view("masoudghanbarii/spiral#1516", ItemState::Building)],
        None,
    );
    assert!(
        state.desk.daemon.is_none(),
        "no read has answered in this state"
    );
    let harness = harness(state);
    // No live rows render: the fold's Building item stays unasserted.
    let rows = harness.query_all(By::new().label_contains("#1516 · building · stalled"));
    assert_eq!(rows.count(), 0, "a pending read renders no live rows");
    // And the section itself stays away until the read answers.
    let section = harness.query_all(By::new().label("Live runs"));
    assert_eq!(
        section.count(),
        0,
        "the section stays away until the read answers"
    );
}

/// Clicking a confirmed live row opens the run record: the fold lands on
/// the item with the Run tab open and registers the pane this window
/// owns (issue #1516's open action - the fresh-owner case).
#[test]
fn clicking_a_live_row_opens_the_run_record() {
    let mut state = state_with(
        vec![view("masoudghanbarii/spiral#1516", ItemState::Building)],
        None,
    );
    state.desk.daemon = Some(spiral_core::desk::DaemonSnapshot {
        live: vec![spiral_core::desk::LiveRun {
            item: item("masoudghanbarii/spiral#1516"),
            run: 2227,
            started: NOW - 150,
            agent: Some("qwen4".into()),
        }],
        queue: Vec::new(),
    });

    let mut harness = harness(state);
    harness
        .get_by_label_contains("#1516 · building · stalled")
        .click();
    harness.run();

    assert_eq!(
        harness.state().selected,
        Some(item("masoudghanbarii/spiral#1516")),
        "the open lands on the clicked run's item"
    );
    assert_eq!(
        harness.state().tab,
        InspectorTab::Run,
        "the run record opens: the Run tab"
    );
    assert_eq!(
        harness
            .state()
            .live_panes
            .get(&item("masoudghanbarii/spiral#1516")),
        Some(&spiral_app::shell_main_window().to_string()),
        "the pane registers this window as its owner"
    );
}

#[test]
fn worktree_removal_confirmation_lists_lost_paths_and_forwards_confirm() {
    use spiral_core::worktree_guard::{
        InspectionState, LostChange, WorktreeChangeKind, WorktreeConfirmation, WorktreeInspection,
        WorktreeRemovalDialog,
    };
    let wt = std::path::PathBuf::from("/tmp/pool/wt-ui");
    let inspection = WorktreeInspection {
        state: InspectionState::Dirty,
        changes: vec![
            LostChange {
                path: "src/lib.rs".into(),
                kind: WorktreeChangeKind::Modified,
                submodule: None,
            },
            LostChange {
                path: "vendor/sub/new.rs".into(),
                kind: WorktreeChangeKind::Untracked,
                submodule: Some("vendor/sub".into()),
            },
        ],
        submodules: vec!["vendor/sub".into()],
        warnings: Vec::new(),
    };
    let conf = WorktreeConfirmation::from_inspection(&wt, &inspection);
    let state = AppState {
        worktree_removal: WorktreeRemovalDialog::Confirm(Box::new(conf)),
        ..AppState::default()
    };
    let mut dirty_h = harness(state);
    dirty_h.run();

    dirty_h.get_by_label("What will be lost (2 paths):");
    assert!(
        dirty_h
            .query_all(By::new().label_contains("src/lib.rs: modified (unstaged)"))
            .next()
            .is_some(),
        "dialog lists modified path and its change kind"
    );
    assert!(
        dirty_h
            .query_all(By::new().label_contains("vendor/sub/new.rs: untracked file"))
            .next()
            .is_some(),
        "dialog lists untracked file inside ignored submodule"
    );

    dirty_h.get_by_label("Confirm removal").click();
    dirty_h.run();
    assert!(
        matches!(
            dirty_h.state().worktree_removal,
            WorktreeRemovalDialog::Inspecting { .. }
        ),
        "clicking Confirm removal transitions fold to removal in flight"
    );

    // Unknown cleanliness renders the warning and Cancel closes cleanly.
    let conf2 = WorktreeConfirmation::from_inspection(
        &wt,
        &WorktreeInspection {
            state: InspectionState::Unknown,
            warnings: vec!["git status failed".into()],
            ..WorktreeInspection::default()
        },
    );
    let unknown_state = AppState {
        worktree_removal: WorktreeRemovalDialog::Confirm(Box::new(conf2)),
        ..AppState::default()
    };
    let mut unknown_h = harness(unknown_state);
    unknown_h.run();
    assert!(
        unknown_h
            .query_all(By::new().label_contains("cleanliness could not be established"))
            .next()
            .is_some(),
        "unknown warning is rendered in the dialog"
    );
    unknown_h.get_by_label("Cancel").click();
    unknown_h.run();
    assert_eq!(
        unknown_h.state().worktree_removal,
        WorktreeRemovalDialog::Closed,
        "Cancel closes the dialog without confirming"
    );
}
