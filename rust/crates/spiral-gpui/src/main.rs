//! The Spiral GPUI shell: title bar, Fleet / Work items / Inspector, the
//! command palette, and a read-only background ingest of the trace store.

use gpui::{
    div, prelude::*, px, rgb, size, App, Bounds, Context, FocusHandle, KeyDownEvent, MouseButton,
    Task, Window, WindowBounds, WindowOptions,
};
use gpui_platform::application;
use spiral_core::state::fold_batch;
use spiral_gpui::shell::{
    command_palette, fleet_agents, fleet_counts, fleet_sidebar, inspector, palette_entries,
    title_bar, work_items_panel, DrilldownToggle, PaletteAction, PaletteCommand, TitleBarStatus,
    WorkItemRow,
};
use std::time::{Duration, SystemTime};

use spiral_store::trace::spiral_home;

use spiral_gpui::theme::{
    ALPHA_GOLD_FOCUS_RING, BODY_SIZE, BORDER, FONT_MONO, FONT_UI, GOLD400, GROUND, ON_GOLD, TEXT,
};

struct Shell {
    healthy: Option<bool>,
    last_ingest: Option<String>,
    items: Vec<WorkItemRow>,
    /// Drill-down expanded state (issue #1545), keyed by the work
    /// item's issue number — the list re-orders between ingests, so
    /// indices are no key. A key with no row falls back to collapsed.
    expanded: std::collections::BTreeSet<u64>,
    _ingest_task: Option<Task<()>>,
    fleet_focus: FocusHandle,
    work_focus: FocusHandle,
    inspector_focus: FocusHandle,
    root_focus: FocusHandle,
    focused_once: bool,
    palette_open: bool,
    palette_query: String,
    palette_selected: usize,
}

impl Shell {
    fn new(cx: &mut Context<Self>) -> Self {
        // The trace store is read-only here: the engine is the only writer.
        let task = cx.spawn(async move |this, cx| loop {
            let read = cx
                .background_executor()
                .spawn(async { read_ingest() })
                .await;
            this.update(cx, |this, cx| {
                match read {
                    Some((views, last)) => {
                        this.healthy = Some(true);
                        this.last_ingest = last;
                        this.items = views
                            .into_iter()
                            .map(|view| {
                                let issue = view.item.as_ref().map(|item| item.issue);
                                let expanded =
                                    issue.is_some_and(|issue| this.expanded.contains(&issue));
                                let children = view.children.clone();
                                WorkItemRow {
                                    title: view
                                        .item
                                        .as_ref()
                                        .map(|item| format!("Work item #{}", item.issue))
                                        .unwrap_or_else(|| "Work item".into())
                                        .into(),
                                    view,
                                    elapsed: None,
                                    latest_block: None,
                                    children,
                                    expanded,
                                }
                            })
                            .collect();
                    }
                    None => this.healthy = Some(false),
                }
                cx.notify();
            })
            .ok();
            cx.background_executor().timer(Duration::from_secs(2)).await;
        });
        Self {
            healthy: None,
            last_ingest: None,
            items: Vec::new(),
            expanded: std::collections::BTreeSet::new(),
            _ingest_task: Some(task),
            fleet_focus: cx.focus_handle().tab_stop(true).tab_index(0),
            work_focus: cx.focus_handle().tab_stop(true).tab_index(1),
            inspector_focus: cx.focus_handle().tab_stop(true).tab_index(2),
            root_focus: cx.focus_handle(),
            focused_once: false,
            palette_open: false,
            palette_query: String::new(),
            palette_selected: 0,
        }
    }
}

fn palette_actions(query: &str, has_inspector: bool) -> Vec<PaletteAction> {
    let needle = query.to_lowercase();
    palette_entries(has_inspector)
        .into_iter()
        .filter(|(label, _, _)| label.to_lowercase().contains(&needle))
        .map(|(_, _, action)| action)
        .collect()
}

/// One read-only snapshot of the trace store, folded into item views.
/// The reader creates nothing; a missing store is offline, not an empty
/// healthy stream. The newest span timestamp is the last ingest time.
fn read_ingest_from(
    home: std::path::PathBuf,
) -> Option<(Vec<spiral_core::state::ItemView>, Option<String>)> {
    if !home.join("traces").is_dir() {
        return None;
    }
    let reader = spiral_store::trace::TraceStoreReader::open(home);
    let batch = reader.read_all_items().ok()?;
    let (spans, _) = batch.into_spans();
    let views: Vec<_> = fold_batch(&spans).into_values().collect();
    let last = views
        .iter()
        .filter_map(|view| view.last_ts.clone())
        .max_by_key(|ts| spiral_core::span::ts_key(ts));
    Some((views, last))
}

fn read_ingest() -> Option<(Vec<spiral_core::state::ItemView>, Option<String>)> {
    read_ingest_from(spiral_home())
}

/// Age in seconds of an RFC 3339 UTC timestamp, including fractional
/// seconds and numeric offsets.
fn ingest_age_secs(ts: &str, now: SystemTime) -> Option<u64> {
    let stamp = spiral_core::scorecard::rfc3339_utc_to_epoch(ts)?;
    let now = now.duration_since(SystemTime::UNIX_EPOCH).ok()?.as_secs() as f64;
    Some((now - stamp).max(0.0) as u64)
}

impl Render for Shell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.focused_once {
            window.focus(&self.root_focus, cx);
            self.focused_once = true;
        }
        let agents = fleet_agents(&self.items);
        let (building, verifying, queued) = fleet_counts(&self.items);
        let fleet_focused = self.fleet_focus.is_focused(window);
        let work_focused = self.work_focus.is_focused(window);
        let inspector_focused = self.inspector_focus.is_focused(window);
        // Drill-down toggle for the work items zone (issue #1545): keyed
        // by issue number so re-ordered ingests keep the expanded rows.
        // `cx.listener` downgrades the entity and re-acquires it inside the
        // click, so the closure is a plain `Fn` that can be shared across
        // every row (the same pattern the focus handlers above use).
        let toggle: Option<DrilldownToggle> = {
            let on_click = cx.listener(|this, index: &usize, _, cx| {
                if let Some(issue) = this
                    .items
                    .get(*index)
                    .and_then(|row| row.view.item.as_ref())
                    .map(|item| item.issue)
                {
                    if !this.expanded.insert(issue) {
                        this.expanded.remove(&issue);
                    }
                    cx.notify();
                }
            });
            Some(std::rc::Rc::new(move |index: usize, window, cx| {
                on_click(&index, window, cx)
            }))
        };
        div()
            .flex()
            .flex_col()
            .size_full()
            .bg(rgb(GROUND))
            .text_color(rgb(TEXT))
            .track_focus(&self.root_focus)
            .child(title_bar(self.healthy.map(|healthy| {
                TitleBarStatus::Stream {
                    healthy,
                    last_ingest: self
                        .last_ingest
                        .as_deref()
                        .and_then(|ts| ingest_age_secs(ts, SystemTime::now())),
                }
            })))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_1()
                    .min_h(px(0.0))
                    .child(
                        div()
                            .relative()
                            .h_full()
                            .track_focus(&self.fleet_focus)
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, window, cx| {
                                    window.focus(&this.fleet_focus, cx)
                                }),
                            )
                            .child(fleet_sidebar(
                                &agents,
                                0,
                                building,
                                verifying,
                                queued,
                                self.healthy,
                                self.last_ingest
                                    .as_deref()
                                    .and_then(|ts| ingest_age_secs(ts, SystemTime::now())),
                            ))
                            .when(fleet_focused, |zone| zone.child(focus_ring())),
                    )
                    .child(
                        div()
                            .relative()
                            .flex_1()
                            .min_w(px(0.0))
                            .h_full()
                            .track_focus(&self.work_focus)
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, window, cx| {
                                    window.focus(&this.work_focus, cx)
                                }),
                            )
                            .child(work_items_panel(&self.items, 0, toggle))
                            .when(work_focused, |zone| zone.child(focus_ring())),
                    )
                    .when_some(self.items.first(), |body, row| {
                        body.child(
                            div()
                                .relative()
                                .h_full()
                                .track_focus(&self.inspector_focus)
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, window, cx| {
                                        window.focus(&this.inspector_focus, cx)
                                    }),
                                )
                                .child(inspector(row))
                                .when(inspector_focused, |zone| zone.child(focus_ring())),
                        )
                    }),
            )
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                let key = event.keystroke.key.as_str();
                if this.palette_open {
                    match key {
                        "escape" => this.palette_open = false,
                        "up" => this.palette_selected = this.palette_selected.saturating_sub(1),
                        "down" => {
                            this.palette_selected = (this.palette_selected + 1).min(
                                palette_actions(&this.palette_query, !this.items.is_empty())
                                    .len()
                                    .saturating_sub(1),
                            )
                        }
                        "enter" => {
                            let action =
                                palette_actions(&this.palette_query, !this.items.is_empty())
                                    .get(this.palette_selected)
                                    .copied();
                            match action {
                                Some(PaletteAction::Fleet) => {
                                    window.focus(&this.fleet_focus, cx);
                                    this.palette_open = false;
                                }
                                Some(PaletteAction::Work) => {
                                    window.focus(&this.work_focus, cx);
                                    this.palette_open = false;
                                }
                                Some(PaletteAction::Inspector) => {
                                    window.focus(&this.inspector_focus, cx);
                                    this.palette_open = false;
                                }
                                Some(PaletteAction::Close) => this.palette_open = false,
                                None => {}
                            }
                        }
                        "backspace" => {
                            this.palette_query.pop();
                            this.palette_selected = 0;
                        }
                        "p" if event.keystroke.modifiers.platform
                            && !event.keystroke.modifiers.shift
                            && !event.keystroke.modifiers.alt
                            && !event.keystroke.modifiers.control =>
                        {
                            this.palette_open = false
                        }
                        _ => {
                            if event.keystroke.modifiers.platform {
                                return;
                            }
                            if let Some(text) = &event.keystroke.key_char {
                                if key != "space" {
                                    this.palette_query.push_str(text);
                                } else {
                                    this.palette_query.push(' ');
                                }
                                this.palette_selected = 0;
                            }
                        }
                    }
                    cx.stop_propagation();
                    return;
                }
                if !event.keystroke.modifiers.platform {
                    return;
                }
                if key == "p"
                    && !event.keystroke.modifiers.shift
                    && !event.keystroke.modifiers.alt
                    && !event.keystroke.modifiers.control
                {
                    this.palette_open = true;
                    this.palette_query.clear();
                    this.palette_selected = 0;
                    window.focus(&this.root_focus, cx);
                    cx.stop_propagation();
                    return;
                }
                let handle = match key {
                    "1" => &this.fleet_focus,
                    "2" => &this.work_focus,
                    // No Inspector node exists while no item is selected.
                    "3" if !this.items.is_empty() => &this.inspector_focus,
                    _ => return,
                };
                window.focus(handle, cx);
                cx.stop_propagation();
            }))
            .when(self.palette_open, |root| {
                let commands: Vec<PaletteCommand> = palette_entries(!self.items.is_empty())
                    .into_iter()
                    .map(|(label, shortcut, _)| PaletteCommand {
                        label: label.into(),
                        shortcut: shortcut.into(),
                    })
                    .collect();
                root.child(command_palette(
                    &self.palette_query,
                    self.palette_selected,
                    &commands,
                ))
            })
    }
}

fn focus_ring() -> impl IntoElement {
    div()
        .absolute()
        .inset_0()
        .border_3()
        .border_color(rgb(GOLD400).opacity(ALPHA_GOLD_FOCUS_RING))
}

fn main() {
    // Read the working tree before the window opens: the bar shows this
    // repository's real counts, and the UI thread never runs git.
    application().run(move |cx: &mut App| {
        spiral_gpui::fonts::load(cx);
        gpui_component::init(cx);
        {
            let t = gpui_component::Theme::global_mut(cx);
            t.font_family = FONT_UI.into();
            t.mono_font_family = FONT_MONO.into();
            t.font_size = px(BODY_SIZE);
            t.colors.background = rgb(GROUND).into();
            t.colors.foreground = rgb(TEXT).into();
            t.colors.border = rgb(BORDER).into();
            t.colors.accent = rgb(GOLD400).into();
            t.colors.accent_foreground = rgb(ON_GOLD).into();
        }
        let bounds = Bounds::centered(None, size(px(1440.0), px(900.0)), cx);
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                ..Default::default()
            },
            |_, cx| cx.new(Shell::new),
        )
        .detach_and_log_err(cx);
        cx.activate(true);
    });
}

#[cfg(test)]
mod tests {
    use super::read_ingest_from;
    use spiral_core::span::{span_id, ItemRef, Span, Stage};
    use spiral_store::trace::TraceStore;

    #[test]
    fn ingest_reads_the_store_and_folds_an_item() {
        let dir = std::env::temp_dir().join(format!("spiral-ingest-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = TraceStore::open(&dir);
        assert!(store.is_ok(), "store opens: {store:?}");
        let Ok(store) = store else { return };
        let item = ItemRef::parse("masoudghanbarii/spiral#1");
        assert!(item.is_ok(), "item parses: {item:?}");
        let Ok(item) = item else { return };
        let span = Span::new(
            span_id("test", "ingest"),
            "2026-12-23T00:00:00Z".to_string(),
            Some(item),
            Some(1),
            Stage::Run,
            "run_started".to_string(),
            "spiral".to_string(),
            "1e2f3a4b5c6d".to_string(),
            Default::default(),
        );
        assert!(store.append(&span).is_ok(), "span appends");
        let read = read_ingest_from(dir.clone());
        assert!(read.is_some(), "ingest reads");
        let Some((views, _)) = read else { return };
        assert_eq!(views.len(), 1);
        assert_eq!(views[0].item.as_ref().map(|item| item.issue), Some(1));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_missing_store_is_offline_not_empty_healthy() {
        let dir =
            std::env::temp_dir().join(format!("spiral-ingest-missing-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(read_ingest_from(dir).is_none());
    }

    #[test]
    fn ingest_age_reads_rfc3339_utc() {
        let now = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(20);
        assert_eq!(
            super::ingest_age_secs("1970-01-01T00:00:10Z", now),
            Some(10)
        );
        assert_eq!(super::ingest_age_secs("not a timestamp", now), None);
    }
}
