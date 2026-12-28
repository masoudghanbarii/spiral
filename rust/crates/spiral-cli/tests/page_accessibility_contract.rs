//! The dashboard's accessibility contract (issue #236): the buttons the
//! dashboard renders are explicit non-submit buttons, the stage drawer
//! is a focus-trapped dialog, the dynamic error and state regions carry
//! the alert and live semantics a screen reader announces, and the
//! fleet list, the run tables and the stage history navigate on the
//! arrow keys. Static contract tests on the served page constant - the
//! suite's style - plus no page runtime here.

fn page() -> &'static str {
    spiral_cli::page::PAGE
}

/// The regression guard against accidental form submission: a `<button>`
/// with no type attribute defaults to type="submit"; every button the
/// dashboard renders carries the explicit, non-submit type="button".
#[test]
fn every_rendered_button_is_an_explicit_non_submit_button() {
    let text = page();
    let mut count = 0;
    let mut idx = 0;
    while let Some(offset) = text[idx..].find("<button") {
        let at = idx + offset;
        let close = text[at..].find('>').expect("the button tag closes") + at;
        let tag = &text[at..=close];
        assert!(
            tag.contains("type=\"button\""),
            "a button tag without type=\"button\" may default to submit: {tag}"
        );
        count += 1;
        idx = close;
    }
    assert!(count >= 4, "the dashboard renders {count} buttons");
}

/// The stage drawer is the dashboard's modal surface: it is a dialog
/// with the modal semantics, it traps Tab and Shift+Tab within itself,
/// Escape dismisses it, and focus returns to what opened it.
#[test]
fn the_stage_drawer_is_a_focus_trapped_dialog() {
    let text = page();
    for needle in [
        "role=\"dialog\"",
        "aria-modal=\"true\"",
        "aria-labelledby=\"stageTitle\"",
        "tabindex=\"-1\"",
        "function stageTrap(",
        "function stopStage(",
        "function focusablesIn(",
        "function issueFocus(",
        "ev.key==='Escape'",
        "ev.shiftKey&&document.activeElement===first",
        "!ev.shiftKey&&document.activeElement===last",
        "stageLastFocus",
    ] {
        assert!(text.contains(needle), "the page misses {needle}");
    }
    // The close affordance is a real button, keyboard-reachable.
    assert!(
        text.contains("<button id=\"stageClose\" type=\"button\""),
        "the drawer's close control is a type=\"button\""
    );
}

/// The dynamic regions announce themselves: the warnbars and the retry
/// refusals are role="alert" (assertive), the refreshed stamp is a
/// polite live region, and the stage filter's fetch failure marks the
/// input aria-invalid and links it to its error element.
#[test]
fn the_error_regions_carry_the_alert_semantics() {
    let text = page();
    for needle in [
        "role=\"alert\"",
        "aria-live=\"assertive\"",
        "aria-live=\"polite\"",
        "id=\"retryAlert\" role=\"alert\"",
        "function retryAlert(",
        "retryAlert('refused",
        "aria-invalid",
        "aria-describedby=\"stageError\"",
        "id=\"stageError\" role=\"alert\"",
        "setAttribute('aria-invalid','true')",
        "removeAttribute('aria-invalid')",
    ] {
        assert!(text.contains(needle), "the page misses {needle}");
    }
}

/// The lists navigate without a mouse: the fleet list (work items, the
/// in-flight and recent-run tables) and the stage history walk their
/// rows on ArrowUp/ArrowDown with a roving `aria-selected` highlight
/// and Home/End jumps.
#[test]
fn the_lists_navigate_on_the_arrow_keys() {
    let text = page();
    for needle in [
        "function makeListNavigable(",
        "NAV_KEYS",
        "'ArrowDown'",
        "'ArrowUp'",
        "'Home'",
        "'End'",
        "aria-selected",
        "makeListNavigable('workitems','tr[data-row]')",
        "makeListNavigable('stageRows','[data-row]')",
    ] {
        assert!(text.contains(needle), "the page misses {needle}");
    }
    // The rendered rows are the navigable lists' participants.
    for needle in [
        "<tr tabindex=\"0\" data-row=\"1\"",
        "class=\"card\" tabindex=\"0\" data-row=\"1\"",
    ] {
        assert!(text.contains(needle), "the page misses {needle}");
    }
}

/// The pipeline board's stage headers are real buttons (keyboard
/// reachable, delegated click) instead of the old clickable `th`.
#[test]
fn the_board_headers_are_real_buttons() {
    let text = page();
    assert!(text.contains("button type=\"button\" class=\"lens lbtn\" data-stage="));
    assert!(
        !text.contains("onclick=\"openStageDrawer("),
        "an inline onclick handler is not keyboard reachable"
    );
    assert!(
        text.contains("button.lbtn[data-stage]"),
        "the delegated click lives"
    );
}

/// The pipelines section (issue #206): the definitions and the live
/// loop folds read from the control-plane endpoints with their own
/// poller, one pinned `now` per read keeps the elapsed times honest,
/// and every empty state says what it is instead of a blank panel.
#[test]
fn the_pipelines_section_reads_the_control_plane() {
    let text = page();
    for needle in [
        "<h2>Pipelines</h2><div class=\"panel\" id=\"pipelines\"></div>",
        "async function pollPipelines(",
        "function renderPipelines(",
        "'/api/pipelines'",
        "'/status?now='+now",
        "no pipelines artifact yet - the first stored definition creates it",
        "no pipeline definitions yet",
        "no live loops in the trace store",
        "live loops (",
    ] {
        assert!(text.contains(needle), "the page misses {needle}");
    }
}

/// The in-page failure-log viewer (issue #193): a failed (or parked,
/// rolled back, interrupted, partial) card's `failure log` button opens
/// a focus-trapped dialog whose content is fetched through the item's
/// JSON route - never a filesystem path - with a page-back that
/// re-queries the same route at the shown window's start offset and an
/// alert line when the store no longer holds the log.
#[test]
fn the_failure_log_viewer_opens_as_a_trapped_dialog_on_the_route() {
    let text = page();
    // The card-level entry: a real, non-submit button carrying the
    // item key; the delegated click resolves it (no inline handler).
    for needle in [
        "data-faillog=",
        "closest('button[data-faillog]')",
        "openFailLogDrawer(btn.getAttribute('data-faillog'))",
    ] {
        assert!(text.contains(needle), "the page misses {needle}");
    }
    // The dialog semantics: labelled, modal, focus-restoring.
    for needle in [
        "id=\"failLogBox\"",
        "role=\"dialog\" aria-modal=\"true\"",
        "aria-labelledby=\"failLogTitle\"",
        "aria-describedby=\"failLogMeta\"",
        "function stopFailLog(",
        "failLogLastFocus.focus()",
    ] {
        assert!(text.contains(needle), "the page misses {needle}");
    }
    // The content comes from the route (the item key is encoded), and
    // the page-back re-asks it with the shown window's start offset:
    // the full log arrives one window at a time, never a file path.
    for needle in [
        "fetch('/api/items/'+encodeURIComponent(item)+'/failure-log'+endQ",
        "'?offset='+failLogState.end",
        "failLogLastWindow.offset",
        "loadFailLog()",
    ] {
        assert!(text.contains(needle), "the page misses {needle}");
    }
    // The keyboard contract mirrors the stage drawer: the trap on the
    // dialog, Escape to close, and the close button is a real button.
    for needle in ["function failLogTrap(", "'Escape'", "id=\"failLogClose\""] {
        assert!(text.contains(needle), "the page misses {needle}");
    }
    // A log the store has rotated away is announced, not swallowed:
    // the missing entry renders into the alert region.
    for needle in ["d.missing||[]", "is missing: ", "role=\"alert\""] {
        assert!(text.contains(needle), "the page misses {needle}");
    }
}

/// Stop, resume and continue (issue #4678) are drawn on every row and in
/// the item timeline whatever the run is doing - disabled with a reason,
/// never swapped out - and the follow-up composer keeps its own send.
#[test]
fn the_run_controls_stay_visible_beside_the_follow_up_composer() {
    let text = page();
    for needle in [
        "['stop','resume','continue'].forEach",
        "id=\"timelineStop\"",
        "id=\"timelineResume\"",
        "id=\"timelineContinue\"",
        "id=\"timelineFollowUp\"",
        "id=\"timelineSend\"",
        "if(controlBusy.has(item))return;",
        "idempotency_key:newIdempotencyKey()",
        "function timelineTrap(",
    ] {
        assert!(text.contains(needle), "the page misses {needle}");
    }
    for id in ["timelineStop", "timelineResume", "timelineSend"] {
        let tag = text
            .split("<button")
            .find(|part| part.contains(&format!("id=\"{id}\"")))
            .unwrap_or_default();
        let tag = tag.split('>').next().unwrap_or_default();
        assert!(!tag.contains("display:none"), "{id} is hidden: {tag}");
    }
}
