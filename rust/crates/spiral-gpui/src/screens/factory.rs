//! The Kite frame "Project - Factory blueprint"
//! (`34203465-65f1-480f-ac0c-b216d8e52854`): a project's factory line as
//! cards, the blocks to drag onto it, and its file. The file is the truth;
//! what the cards say and where they stand comes from
//! `spiral_core::factory_line`.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use gpui::prelude::*;
use gpui::{
    div, relative, rgb, App, Div, FontWeight, ScrollHandle, SharedString, Stateful, Window,
};
use spiral_core::factory_line::canvas::{
    palette, Canvas, Card, Link, Mode, New, Place, Shelf, Track,
};
use spiral_core::factory_line::wiring::Out;

use crate::factory_panel;
use crate::kit::letters::Letters;
use crate::kit::press::{press, Feel};
use crate::kit::Tip;
use crate::layout::{Panel, FRAME_WIDTH};
use crate::screens::factory_controls::{self, Action, PanelDrag};
use crate::screens::factory_improve::{self, Facts};
use crate::screens::factory_start::{self, Start};

use crate::look::px;
use crate::shell::{
    acts, acts_clicked, acts_said, framed_screen, inert, rename_control, OnAction, Rename,
    SearchText, ShellAction,
};
use crate::theme::{
    BADGE_SIZE, BODY_SIZE, BORDER, BORDER_STRONG, CAPTION_LINE, CAPTION_SIZE, FONT_DISPLAY,
    FONT_MONO, FONT_UI, GOLD400, GOLD500, GOLD600, GROUND, HEADING_WEIGHT, LABEL_SIZE, ON_GOLD,
    RADIUS_CONTROL, RADIUS_MD, SECTION_TITLE_LINE, SECTION_TITLE_SIZE, SUCCESS, SURFACE1, SURFACE2,
    SURFACE3, TEXT, TEXT_MUTED, TEXT_SOFT, TITLE_WEIGHT, WARNING,
};

/// The frame's sizes that have no token.
const DONE_SIZE: f32 = 12.5;
const NOTE_SIZE: f32 = 11.5;
const NOTE_LINE: f32 = 15.0;
const SMALL_SIZE: f32 = 10.5;
const SMALL_LINE: f32 = 13.0;
const CARD: f32 = 205.0;
const ARROW: f32 = 28.0;
const CARD_RADIUS: f32 = 10.0;
const CARD_HEIGHT: f32 = 86.0;
const FLOW_SIDE: f32 = 24.0;
const FLOW_TOP: f32 = 20.0;
/// How far apart the rows stand once a card has been moved.
const ROW_PITCH: f32 = 170.0;
/// How far apart cards with no place of their own stand, below the rest, and
/// how many to a row: no window's size moves them.
const BELOW: f32 = 200.0;
const BELOW_COLUMNS: usize = 4;
/// Where a wire meets a card, below the card's top.
const PORT: f32 = CARD_HEIGHT / 2.0;
/// A port's square, and the ground around it that answers the mouse.
const PORT_SIDE: f32 = 7.0;
const PORT_REACH: f32 = 15.0;
/// Between two rows, and what every further way in it adds.
const SPACE: f32 = 28.0;
const TRACK: f32 = 20.0;
/// The most of the file the panel shows at once.
const PANEL_LINES: f32 = 211.0;
const SETTINGS_WIDTH: f32 = 300.0;

/// What a person can do on this screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Act {
    /// Drop a block of the palette, or a card, on a card or beside them all,
    /// at this point of the canvas.
    Drop(Dragged, Option<Place>, (i64, i64)),
    Pick(Place),
    /// A press on the canvas's empty ground lets the picked card go.
    Unpick,
    /// The pointer came onto a card, or onto one of its ports; `false` when
    /// it left.
    Hover(Pointed, bool),
    /// Take the wire of a port in hand: the next card clicked gets it.
    Arm(Place, Out),
    /// Remove the wire of the port in hand.
    Unwire,
    /// Let go of the port in hand.
    Disarm,
    /// Put a palette block at the end, without dragging it.
    Append(New),
    FollowTemplate,
    OwnLine,
    Save,
    FoldPanel,
    /// Open the file's editor, or go back to the canvas.
    ShowFile,
    ShowCanvas,
    /// Turn the file's list of steps to what each may touch, or back.
    Scopes,
    /// Save the newest run's proof where the person says.
    SaveProof,
    /// Open a card's settings.
    Inspect(Place),
    /// Type in this field of the open settings; the spot a click landed
    /// on its line, when a click took it (issue #6874).
    Field(usize, Option<crate::shell::Spot>),
    /// Give a field that takes set words one of them.
    Choose(usize, &'static str),
    /// Put the settings in the line.
    Apply,
    CloseSettings,
    ZoomIn,
    ZoomOut,
    ZoomReset,
    /// Put the caret at a place in the file; `true` stretches the selection.
    Point(usize, bool),
    /// A trigger chip: add what works that way, or open it in the file.
    Trigger(Mode),
    /// One of the open settings' buttons for the step's ways out.
    Output(usize),
    /// Show the Improve layer over the line, or the line alone.
    Improve(bool),
    /// The line's scorecard and versions, and back.
    Overview,
    CloseOverview,
    RefreshOverview,
    /// Put the file as this commit has it on the canvas.
    Restore(String),
    /// Approve or reject a proposed line.
    Decide(String, bool),
    ApplyProposal(String),
    ShowProposal(String),
    /// Make the YAML panel this wide, or as wide as drawn.
    PanelWidth(u32),
    ResetPanel,
    /// Select the word there; `true` takes the whole line.
    Take(usize, bool),
}

/// What lies over the cards, each to be drawn at its place: filled while the
/// cards are laid out, drawn once they all are.
#[derive(Clone, Default)]
pub struct Lifted(std::rc::Rc<std::cell::RefCell<Vec<Raised>>>);

type Raised = (gpui::Point<gpui::Pixels>, gpui::AnyElement);

impl std::fmt::Debug for Lifted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Lifted")
    }
}

/// What the pointer is on: a card, or one port of it.
pub type Pointed = (Place, Option<Out>);

/// What the mouse carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Dragged {
    New(New, SharedString),
    /// A card, and where on it the mouse took hold.
    Card(Place, SharedString, Grab),
    /// A wire, taken by its port.
    Wire(Place, Out, SharedString),
}

/// Set when the drag starts, read when it ends.
pub type Grab = Rc<Cell<(i64, i64)>>;

/// Where each card was drawn last, by its name in the file's `layout`.
pub type Spots = Rc<RefCell<BTreeMap<String, (i64, i64)>>>;

/// The sizes the canvas can be drawn at, in percent.
const ZOOMS: [u16; 9] = [50, 60, 75, 90, 100, 125, 150, 175, 200];

/// How large the canvas is drawn, in percent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Zoom(pub u16);

impl Default for Zoom {
    fn default() -> Self {
        Zoom(100)
    }
}

impl Zoom {
    pub fn scale(self) -> f32 {
        f32::from(self.0) / 100.0
    }

    /// The next size up; the same one at the largest.
    pub fn closer(self) -> Zoom {
        let next = ZOOMS.iter().find(|size| **size > self.0);
        Zoom(next.copied().unwrap_or(self.0))
    }

    /// The next size down; the same one at the smallest.
    pub fn farther(self) -> Zoom {
        let next = ZOOMS.iter().rev().find(|size| **size < self.0);
        Zoom(next.copied().unwrap_or(self.0))
    }
}

/// The open settings of a card.
#[derive(Debug, Clone)]
pub struct Settings {
    pub title: SharedString,
    pub about: SharedString,
    /// Why there is nothing to set.
    pub none: Option<SharedString>,
    pub fields: Vec<SettingField>,
    pub error: Option<SharedString>,
    /// Something typed is not in the line yet.
    pub changed: bool,
    /// The step's ways out and where each leads.
    pub outputs: Vec<(SharedString, SharedString)>,
    pub actions: Vec<Action>,
}

#[derive(Debug, Clone)]
pub struct SettingField {
    pub name: &'static str,
    pub required: bool,
    pub words: Option<&'static [&'static str]>,
    pub line: SearchText,
}

/// Where the pointer was last, while it pans.
pub type Pan = Rc<Cell<Option<gpui::Point<gpui::Pixels>>>>;

impl Render for Dragged {
    fn render(&mut self, _: &mut Window, _: &mut gpui::Context<Self>) -> impl IntoElement {
        let (Dragged::New(_, title) | Dragged::Card(_, title, _) | Dragged::Wire(_, _, title)) =
            &*self;
        div()
            .px(px(10.0))
            .py(px(4.0))
            .border_1()
            .border_color(rgb(TEXT_SOFT))
            .rounded(px(RADIUS_MD))
            .bg(rgb(SURFACE3))
            .font_family(FONT_UI)
            .text_size(px(LABEL_SIZE))
            .text_color(rgb(TEXT))
            .child(title.clone())
    }
}

/// What the screen shows.
#[derive(Debug, Clone, Default)]
pub struct View {
    pub project: SharedString,
    /// Filled as the cards are drawn.
    pub drawn: Spots,
    pub pan: Pan,
    pub zoom: Zoom,
    /// The space bar is down: a drag moves the view.
    pub hand: bool,
    pub settings: Option<Settings>,
    pub canvas: Canvas,
    /// How many cards stand side by side.
    pub columns: usize,
    /// The blocks' width, while they stand beside the canvas.
    pub palette: Option<f32>,
    /// The project follows its shared template.
    pub shared: bool,
    pub origin: SharedString,
    pub unsaved: bool,
    pub picked: Option<Place>,
    /// The card under the pointer, and the port.
    pub hovered: [Option<Pointed>; 2],
    /// Set by the press that lands on a card, for the ground under it.
    pub on_card: std::rc::Rc<std::cell::Cell<bool>>,
    /// The port names and the rename box of the cards being drawn.
    pub lifted: Lifted,
    /// The port whose wire is in hand.
    pub armed: Option<(Place, Out)>,
    /// The card the keyboard points that wire at.
    pub aim: Option<Place>,
    /// The picked step's id, to be renamed under its card.
    pub rename: Rename,
    /// The file's lines, and the first thing wrong with it.
    pub text: SharedString,
    pub problem: Option<SharedString>,
    pub problems: usize,
    pub folded: bool,
    /// What each running step is doing.
    pub live: BTreeMap<String, SharedString>,
    /// The steps that go no further by themselves, and why.
    pub held: BTreeMap<String, SharedString>,
    /// How each trigger does, and whether it works.
    pub heard: Vec<(bool, SharedString)>,
    /// The criteria a run has proven.
    pub proven: BTreeSet<String>,
    /// The newest run's record does not read.
    pub unread: bool,
    /// What the Improve layer says, while it is shown.
    pub improve: Option<Facts>,
    /// Commits of the file, and proposals that wait.
    pub tally: (usize, Option<usize>),
    /// The templates to choose from, while the project has no line.
    pub start: Option<Start>,
    /// The YAML panel's width; the frame's without one.
    pub panel_width: Option<f32>,
}

/// How many cards fit on a canvas `width` wide.
pub fn columns(width: f32) -> usize {
    // The last card needs no arrow after it.
    (((width - 2.0 * FLOW_SIDE + ARROW) / (CARD + ARROW)) as usize).max(1)
}

pub fn factory(
    view: &View,
    flow: &ScrollHandle,
    file: &ScrollHandle,
    on: &OnAction,
) -> impl IntoElement {
    let free = view.canvas.cards.iter().any(|card| card.at.is_some());
    let rows = view.canvas.rows(view.columns);
    let to_end = on.clone();
    let under = flow.clone();
    let zoom = view.zoom;
    let z = zoom.scale();
    // What the pointer drags the view by.
    let pan = |button: gpui::MouseButton| {
        let (panned, from) = (flow.clone(), view.pan.clone());
        move |event: &gpui::MouseMoveEvent, window: &mut Window, _: &mut App| {
            let held = event.pressed_button == Some(button);
            if let Some(from) = from.replace(held.then_some(event.position)) {
                if held {
                    let to = panned.offset() + (event.position - from);
                    panned.set_offset(gpui::point(to.x.min(px(0.0)), to.y.min(px(0.0))));
                    window.refresh();
                }
            }
        }
    };
    let area = div()
        .id("factory-flow")
        .size_full()
        .track_scroll(flow)
        // A card's own press comes first and says so: any other is on the
        // empty ground, which lets the picked card go.
        .on_mouse_down(gpui::MouseButton::Left, {
            let (on_card, on) = (view.on_card.clone(), on.clone());
            move |_, window, cx| {
                if !on_card.take() {
                    on(act(Act::Unpick), window, cx)
                }
            }
        })
        .map(|area| match free || zoom.0 > 100 {
            true => area.overflow_scroll(),
            false => area.overflow_y_scroll(),
        })
        // The middle button takes hold of the canvas and moves it.
        .on_mouse_move(pan(gpui::MouseButton::Middle))
        .on_drop(move |dragged: &Dragged, window, cx| {
            let at = point_of(&under, window, dragged, zoom);
            let act = Act::Drop(dragged.clone(), None, at);
            to_end(ShellAction::Factory(act), window, cx)
        })
        .child(match free {
            true => moved(view, flow, on).into_any_element(),
            false => div()
                .flex()
                .flex_col()
                .flex_shrink_0()
                .py(px(FLOW_TOP * z))
                .px(px(FLOW_SIDE * z))
                // Wider than the window once drawn larger: it scrolls to it.
                .when(zoom.0 > 100, |rows| {
                    let wide = view.columns as f32 * (CARD + ARROW) + 2.0 * FLOW_SIDE;
                    rows.w(px(wide * z))
                })
                .children(rows.into_iter().enumerate().map(|(at, row)| {
                    div()
                        .child(space(at, &row.above, view.columns, z))
                        .child(cards(view, row.cards, flow, on))
                }))
                .into_any_element(),
        })
        // The panel lies over the end of the line; this lets it scroll out.
        .child(div().h(px(if view.folded { 60.0 } else { 300.0 })))
        // Over every card, and still cut off and covered as they are.
        .child(layer(view.lifted.clone()));
    // While space is down the whole canvas is one thing to drag, its cards
    // too.
    let hand = view.hand.then(|| {
        div()
            .id("factory-hand")
            .debug_selector(|| "factory-hand".into())
            .absolute()
            .inset_0()
            .occlude()
            .cursor_grab()
            .on_mouse_move(pan(gpui::MouseButton::Left))
    });
    let empty = view.start.is_some();
    let area = div()
        .relative()
        .flex_1()
        .min_h(px(0.0))
        .overflow_hidden()
        .child(match &view.start {
            Some(start) => factory_start::start(start, on).into_any_element(),
            None => area.into_any_element(),
        })
        .children(hand)
        // The corner the file's panel leaves free.
        .child(
            div()
                .absolute()
                .left(px(12.0))
                .bottom(px(16.0))
                .children((!empty).then(|| zoom_control(view.zoom, on))),
        );
    div()
        .flex()
        .flex_row()
        .flex_1()
        .min_w(px(0.0))
        .h_full()
        .font_family(FONT_UI)
        .children(view.palette.map(|width| blocks(width, on)))
        .child(
            div()
                .relative()
                .flex()
                .flex_col()
                .flex_1()
                .min_w(px(0.0))
                .h_full()
                .bg(rgb(GROUND))
                .debug_selector(|| "primary".into())
                .on_drag_move({
                    let on = on.clone();
                    move |drag: &gpui::DragMoveEvent<PanelDrag>, window, cx| {
                        let right = drag.bounds.right() - px(factory_panel::RIGHT);
                        // The pointer is in painted pixels; the width is
                        // the design's, which the zoom paints.
                        let scale = crate::look::scale();
                        let width = f32::from(right - drag.event.position.x) / scale;
                        let canvas = f32::from(drag.bounds.size.width) / scale;
                        let width = factory_panel::fit(width, canvas);
                        let what = Act::PanelWidth(width as u32);
                        on(ShellAction::Factory(what), window, cx)
                    }
                })
                .child(header(view, on))
                .child(modes(view, on))
                .children(
                    view.improve
                        .as_ref()
                        .map(|facts| factory_improve::layer(facts, on)),
                )
                .children(wiring_bar(view, on))
                .child(area)
                .children((!empty).then(|| panel(view, file, on)))
                .children(view.settings.as_ref().map(|open| inspector(open, on))),
        )
}

/// Note where `of` puts an element by the box this stands in, for [`layer`].
fn lift(
    onto: &Lifted,
    element: gpui::AnyElement,
    of: impl FnOnce(gpui::Bounds<gpui::Pixels>) -> gpui::Point<gpui::Pixels> + 'static,
) -> impl IntoElement {
    let onto = onto.clone();
    gpui::canvas(
        move |bounds, _, _| onto.0.borrow_mut().push((of(bounds), element)),
        |_, _, _, _| {},
    )
    .absolute()
    .inset_0()
}

/// Draw what was lifted off the cards. It comes after them all, so it lies
/// over them; it is part of the canvas, so whatever covers or cuts off the
/// canvas does the same to it.
fn layer(lifted: Lifted) -> impl IntoElement {
    gpui::canvas(
        move |_, window, cx| {
            let lifted = std::mem::take(&mut *lifted.0.borrow_mut());
            let lifted = lifted.into_iter().map(|(at, mut element)| {
                let room = gpui::AvailableSpace::MinContent;
                element.prepaint_as_root(at, gpui::size(room, room), window, cx);
                element
            });
            lifted.collect::<Vec<_>>()
        },
        |_, lifted, window, cx| {
            for mut element in lifted {
                element.paint(window, cx);
            }
        },
    )
    .absolute()
}

fn act(act: Act) -> ShellAction {
    ShellAction::Factory(act)
}

fn header(view: &View, on: &OnAction) -> impl IntoElement {
    let choice = |id: &'static str, words: &'static str, chosen: bool, act: ShellAction| {
        let part = div()
            .px(px(12.0))
            .py(px(5.0))
            .rounded(px(RADIUS_CONTROL))
            .text_size(px(LABEL_SIZE))
            .line_height(px(15.0))
            .map(|part| match chosen {
                true => part
                    .bg(rgb(SURFACE3))
                    .font_weight(FontWeight(HEADING_WEIGHT as f32))
                    .text_color(rgb(TEXT)),
                false => part.text_color(rgb(TEXT_MUTED)),
            })
            .child(words);
        let tip = match id {
            "factory-template" => "Follow the shared line: this project keeps no file of its own",
            _ => "Give this project a line of its own",
        };
        acts_said(id, on, act, Feel::Fitted(RADIUS_CONTROL), tip, part)
    };
    let subtitle = format!(
        "{} · how this project ships software{}",
        view.project,
        if view.unsaved { " · not saved" } else { "" }
    );
    div()
        .flex()
        .flex_row()
        .flex_shrink_0()
        .items_center()
        .gap(px(14.0))
        .py(px(16.0))
        .px(px(20.0))
        .border_b_1()
        .border_color(rgb(BORDER))
        .child(
            div()
                .min_w(px(0.0))
                .child(
                    div()
                        .font_family(FONT_DISPLAY)
                        .font_weight(FontWeight(TITLE_WEIGHT as f32))
                        .text_size(px(SECTION_TITLE_SIZE))
                        .line_height(px(SECTION_TITLE_LINE))
                        .text_color(rgb(TEXT))
                        .child("Factory blueprint"),
                )
                .child(
                    div()
                        .mt(px(3.0))
                        .truncate()
                        .text_size(px(LABEL_SIZE))
                        .line_height(px(15.0))
                        .text_color(rgb(TEXT_MUTED))
                        .child(subtitle),
                ),
        )
        .children((view.start.is_none()).then(|| {
            let shown = view.improve.is_some();
            let part = |id: &'static str, words: &'static str, chosen: bool| {
                div()
                    .px(px(12.0))
                    .py(px(5.0))
                    .rounded(px(RADIUS_CONTROL))
                    .text_size(px(LABEL_SIZE))
                    .line_height(px(15.0))
                    .map(|part| match chosen {
                        true => part
                            .bg(rgb(SURFACE3))
                            .font_weight(FontWeight(HEADING_WEIGHT as f32))
                            .text_color(rgb(TEXT)),
                        false => part.text_color(rgb(TEXT_MUTED)),
                    })
                    .debug_selector(move || id.into())
                    .child(words)
            };
            let choice = |id, words, chosen, improve, tip| {
                let what = act(Act::Improve(improve));
                let face = part(id, words, chosen);
                acts_said(id, on, what, Feel::Fitted(RADIUS_CONTROL), tip, face)
            };
            div()
                .flex()
                .flex_row()
                .flex_shrink_0()
                .gap(px(3.0))
                .p(px(3.0))
                .border_1()
                .border_color(rgb(BORDER))
                .rounded(px(RADIUS_MD))
                .bg(rgb(SURFACE2))
                .child(choice(
                    "factory-line-only",
                    "Line",
                    !shown,
                    false,
                    "The line alone (M)",
                ))
                .child(choice(
                    "factory-improve",
                    "Improve",
                    shown,
                    true,
                    "The line and how it gets better (M)",
                ))
        }))
        .child(
            div()
                .id("factory-overview-tip")
                .flex_shrink_0()
                .tooltip(|_, cx| {
                    let words = "This line's runs and versions (O)";
                    cx.new(|_| Tip(words.into())).into()
                })
                .child(acts(
                    "factory-overview-open",
                    on,
                    act(Act::Overview),
                    Feel::Fitted(RADIUS_MD),
                    div()
                        .debug_selector(|| "factory-overview-open".into())
                        .px(px(10.0))
                        .py(px(6.0))
                        .border_1()
                        .border_color(rgb(BORDER))
                        .rounded(px(RADIUS_MD))
                        .text_size(px(LABEL_SIZE))
                        .line_height(px(15.0))
                        .text_color(rgb(TEXT_SOFT))
                        .child("Overview"),
                )),
        )
        .children((view.start.is_none()).then(|| {
            div()
                .flex()
                .flex_row()
                .flex_shrink_0()
                .ml_auto()
                .gap(px(3.0))
                .p(px(3.0))
                .border_1()
                .border_color(rgb(BORDER))
                .rounded(px(RADIUS_MD))
                .bg(rgb(SURFACE2))
                .child(choice(
                    "factory-template",
                    "Shared template",
                    view.shared,
                    act(Act::FollowTemplate),
                ))
                .child(choice(
                    "factory-own",
                    "Own line",
                    !view.shared,
                    act(Act::OwnLine),
                ))
        }))
        .children((view.start.is_none()).then(|| {
            acts_said(
                "factory-save",
                on,
                act(Act::Save),
                Feel::Gold(RADIUS_MD),
                "Write the line to spiral.factory.yaml (⌘S)",
                div()
                    .px(px(14.0))
                    .py(px(7.0))
                    .rounded(px(RADIUS_MD))
                    .bg(rgb(GOLD400))
                    .font_weight(FontWeight(HEADING_WEIGHT as f32))
                    .text_size(px(LABEL_SIZE))
                    .line_height(px(15.0))
                    .text_color(rgb(ON_GOLD))
                    .child("Save blueprint"),
            )
        }))
}

/// Where the line comes from, and the three ways a trigger can work.
fn modes(view: &View, on: &OnAction) -> impl IntoElement {
    div()
        .flex()
        .flex_row()
        .flex_shrink_0()
        .items_center()
        .h(px(42.0))
        .px(px(20.0))
        .border_b_1()
        .border_color(rgb(BORDER))
        .text_size(px(LABEL_SIZE))
        .text_color(rgb(TEXT_MUTED))
        .child(
            div()
                .flex_1()
                .min_w(px(0.0))
                .truncate()
                .child(view.origin.clone()),
        )
        .children(view.start.is_none().then(|| tally(view, on)))
        .children(
            view.start
                .is_none()
                .then(|| factory_controls::chips(view, on)),
        )
}

/// The frame's "Blueprint v12" and "2 proposals": both lead to the overview,
/// where the versions and the waiting proposals are. Neither shows at none.
fn tally(view: &View, on: &OnAction) -> impl IntoElement {
    let (versions, waiting) = view.tally;
    let chip = |id: &'static str, words: String, tip: &'static str, waits: bool| {
        let part = div()
            .debug_selector(move || id.into())
            .flex()
            .items_center()
            .h(px(19.0))
            .px(px(8.0))
            .border_1()
            .when(waits, |part| part.border_dashed())
            .border_color(rgb(BORDER_STRONG))
            .rounded(px(9.5))
            .text_color(rgb(TEXT))
            .child(words);
        div()
            .id((id, 1usize))
            .ml(px(8.0))
            .flex_shrink_0()
            .tooltip(move |_, cx| cx.new(|_| Tip(tip.into())).into())
            .child(acts(id, on, act(Act::Overview), Feel::Fitted(9.5), part))
    };
    let proposals = match waiting.unwrap_or_default() {
        _ if waiting.is_none() => "Proposals did not read".to_string(),
        1 => "1 proposal".to_string(),
        count => format!("{count} proposals"),
    };
    div()
        .flex()
        .flex_row()
        .flex_shrink_0()
        .children((versions > 0).then(|| {
            chip(
                "factory-version",
                format!("Blueprint v{versions}"),
                "The versions of this line, in the overview",
                false,
            )
        }))
        .children((waiting != Some(0)).then(|| {
            chip(
                "factory-proposals",
                proposals,
                "Proposals that wait for you, in the overview",
                true,
            )
        }))
}

/// Smaller, the size now (click for 100%), larger.
fn zoom_control(zoom: Zoom, on: &OnAction) -> impl IntoElement {
    let part = |id: &'static str, words: String, tip: &'static str, what: Act, live: bool| {
        let words = div()
            .debug_selector(move || id.into())
            .px(px(6.0))
            .text_color(rgb(if live { TEXT } else { TEXT_MUTED }))
            .child(words);
        div()
            .id((id, 0usize))
            .tooltip(move |_, cx| cx.new(|_| Tip(tip.into())).into())
            .child(acts(id, on, act(what), Feel::Words, words))
    };
    let (smallest, largest) = (zoom.farther() == zoom, zoom.closer() == zoom);
    div()
        .flex()
        .flex_row()
        .flex_shrink_0()
        .items_center()
        .gap(px(4.0))
        .px(px(6.0))
        .py(px(3.0))
        .border_1()
        .border_color(rgb(BORDER))
        .rounded(px(RADIUS_MD))
        .bg(rgb(SURFACE1))
        .font_family(FONT_UI)
        .text_size(px(LABEL_SIZE))
        .occlude()
        .child(part(
            "factory-zoom-out",
            "−".into(),
            match smallest {
                true => "This is the smallest size",
                false => "Zoom out (⌘−)",
            },
            Act::ZoomOut,
            !smallest,
        ))
        .child(part(
            "factory-zoom-reset",
            format!("{}%", zoom.0),
            "Back to 100% (⌘0)",
            Act::ZoomReset,
            true,
        ))
        .child(part(
            "factory-zoom-in",
            "+".into(),
            match largest {
                true => "This is the largest size",
                false => "Zoom in (⌘=)",
            },
            Act::ZoomIn,
            !largest,
        ))
}

const FIELD_TIP: &str = "Type the value; ⇥ moves on, ⏎ sets it";

/// A card's settings, over the right of the canvas.
fn inspector(open: &Settings, on: &OnAction) -> impl IntoElement {
    let small = || {
        div()
            .text_size(px(CAPTION_SIZE))
            .line_height(px(CAPTION_LINE))
            .text_color(rgb(TEXT_MUTED))
    };
    let button = |id: &'static str, words: &'static str, tip: &'static str, what: Act| {
        let words = div()
            .debug_selector(move || id.into())
            .px(px(10.0))
            .py(px(3.0))
            .border_1()
            .border_color(rgb(BORDER))
            .rounded(px(RADIUS_CONTROL))
            .text_color(rgb(TEXT))
            .child(words);
        div()
            .id((id, 0usize))
            .tooltip(move |_, cx| cx.new(|_| Tip(tip.into())).into())
            .child(acts(id, on, act(what), Feel::Fitted(RADIUS_CONTROL), words))
    };
    let field = |(at, field): (usize, &SettingField)| {
        let name = match field.required {
            true => format!("{} · needed", field.name),
            false => field.name.to_string(),
        };
        let value: gpui::AnyElement = match field.words {
            None => {
                let selector = format!("factory-setting-{}", field.name);
                let (line, measure) = field.line.measured("Not set", true);
                let field_box = acts_clicked(
                    ("factory-setting", at),
                    on,
                    measure,
                    move |spot| act(Act::Field(at, spot)),
                    div()
                        .debug_selector(move || selector.clone())
                        .w_full()
                        .px(px(8.0))
                        .py(px(5.0))
                        .rounded(px(RADIUS_CONTROL))
                        .border_1()
                        .border_color(rgb(match field.line.active {
                            true => BORDER_STRONG,
                            false => BORDER,
                        }))
                        .bg(rgb(GROUND))
                        .text_color(rgb(TEXT))
                        .child(line),
                );
                div()
                    .id(("factory-setting-tip", at))
                    .tooltip(|_, cx| cx.new(|_| Tip(FIELD_TIP.into())).into())
                    .child(field_box)
                    .into_any_element()
            }
            Some(words) => div()
                .flex()
                .flex_row()
                .flex_wrap()
                .gap(px(4.0))
                .children(words.iter().enumerate().map(|(choice, word)| {
                    let chosen = field.line.text == *word;
                    let part = div()
                        .px(px(8.0))
                        .py(px(3.0))
                        .border_1()
                        .border_color(rgb(if chosen { BORDER_STRONG } else { BORDER }))
                        .rounded(px(RADIUS_CONTROL))
                        .text_color(rgb(if chosen { TEXT } else { TEXT_MUTED }))
                        .child(match chosen {
                            true => format!("✓ {word}"),
                            false => word.to_string(),
                        });
                    acts(
                        ("factory-choice", at * 64 + choice),
                        on,
                        act(Act::Choose(at, word)),
                        Feel::Fitted(RADIUS_CONTROL),
                        part,
                    )
                }))
                .into_any_element(),
        };
        div()
            .flex()
            .flex_col()
            .gap(px(3.0))
            .mt(px(10.0))
            .child(small().child(name))
            .child(value)
    };
    div()
        .id("factory-settings")
        .debug_selector(|| "factory-settings".into())
        .absolute()
        .top_0()
        .bottom_0()
        .right_0()
        .w(px(SETTINGS_WIDTH))
        .overflow_y_scroll()
        .occlude()
        .p(px(16.0))
        .border_l_1()
        .border_color(rgb(BORDER))
        .bg(rgb(SURFACE1))
        .text_size(px(LABEL_SIZE))
        .line_height(px(16.0))
        .child(
            div()
                .font_weight(FontWeight(HEADING_WEIGHT as f32))
                .text_size(px(BODY_SIZE))
                .text_color(rgb(TEXT))
                .child(open.title.clone()),
        )
        .child(small().child(open.about.clone()))
        .children(
            open.none
                .clone()
                .map(|why| div().mt(px(10.0)).text_color(rgb(TEXT_SOFT)).child(why)),
        )
        .children(open.fields.iter().enumerate().map(field))
        .child(factory_controls::outputs(open, on))
        .children(open.error.clone().map(|error| {
            div()
                .mt(px(10.0))
                .text_color(rgb(WARNING))
                .child(format!("■ {error}"))
        }))
        .child(
            div()
                .flex()
                .flex_row()
                .gap(px(8.0))
                .mt(px(14.0))
                .when(!open.fields.is_empty(), |row| {
                    row.child(button(
                        "factory-apply",
                        "Apply ⏎",
                        "Put these in the line. Save blueprint keeps them.",
                        Act::Apply,
                    ))
                })
                .when(open.fields.is_empty(), |row| {
                    row.child(button(
                        "factory-settings-file",
                        "Open the file",
                        "Change this card in spiral.factory.yaml",
                        Act::ShowFile,
                    ))
                })
                .child(button(
                    "factory-settings-close",
                    "Close esc",
                    "Close the settings, and drop what is not applied",
                    Act::CloseSettings,
                )),
        )
        .when(open.changed, |panel| {
            panel.child(small().mt(px(8.0)).child("Not applied yet."))
        })
        .when(!open.fields.is_empty(), |panel| {
            panel.child(
                small()
                    .mt(px(8.0))
                    .child("Tab moves on. Save blueprint (⌘S) keeps the line."),
            )
        })
}

fn pill(words: SharedString, size: f32, height: f32) -> Div {
    div()
        .flex()
        .flex_row()
        .flex_shrink_0()
        .items_center()
        .h(px(height))
        .border_1()
        .border_color(rgb(BORDER))
        .rounded(px(height / 2.0))
        .text_size(px(size))
        .text_color(rgb(TEXT_SOFT))
        .child(words)
}

/// The palette. A block is dragged to its place, or clicked to stand last.
pub fn blocks(width: f32, on: &OnAction) -> impl IntoElement {
    div()
        .id("factory-blocks")
        .flex_shrink_0()
        .w(px(width))
        .h_full()
        .overflow_y_scroll()
        .py(px(12.0))
        .px(px(14.0))
        .border_r_1()
        .border_color(rgb(BORDER))
        .bg(rgb(SURFACE1))
        .child(
            div()
                .px(px(4.0))
                .font_family(FONT_DISPLAY)
                .font_weight(FontWeight(TITLE_WEIGHT as f32))
                .text_size(px(BODY_SIZE))
                .line_height(px(18.0))
                .text_color(rgb(TEXT))
                .child("Blocks"),
        )
        .child(
            div()
                .mt(px(3.0))
                .px(px(4.0))
                .text_size(px(CAPTION_SIZE))
                .line_height(px(CAPTION_LINE))
                .text_color(rgb(TEXT_MUTED))
                .child("Drag blocks onto the canvas. Any order, review points anywhere."),
        )
        .children(
            palette()
                .into_iter()
                .map(|shelf| shelf_of(shelf, width, on)),
        )
}

fn shelf_of(shelf: Shelf, width: f32, on: &OnAction) -> impl IntoElement {
    // Two flow blocks to a line, inside the palette's padding and border.
    let half = ((width - 2.0 * 14.0 - 1.0 - 3.0) / 2.0).floor();
    let flow = shelf.title == "FLOW";
    let title = shelf.title;
    let items = shelf
        .items
        .into_iter()
        .enumerate()
        .map(|(at, (new, name))| {
            let look = match (new, flow) {
                (New::Done, _) => done_block(),
                (_, true) => block_chip(name, SMALL_SIZE, SMALL_LINE, (6.0, 5.0))
                    .w(px(half))
                    .min_h(px(22.0))
                    .h_full(),
                (_, false) => block_chip(name, NOTE_SIZE, NOTE_LINE, (9.0, 7.0))
                    .w_full()
                    .mb(px(2.0)),
            };
            let part = div().id((title, at)).flex_shrink_0().child(look).on_drag(
                Dragged::New(new, name.into()),
                |dragged, _, _, cx: &mut App| cx.new(|_| dragged.clone()),
            );
            let tip = "Drag it onto the canvas, or click to add it at the end";
            let part = part
                .debug_selector(move || format!("block-{name}"))
                .tooltip(move |_, cx| cx.new(|_| Tip(tip.into())).into());
            pressed(part, RADIUS_CONTROL, act(Act::Append(new)), on)
        });
    // In a column the margins add up, as they do in the frame.
    div()
        .flex()
        .flex_col()
        .child(
            div().mt(px(6.0)).mb(px(2.0)).px(px(4.0)).child(
                Letters {
                    family: FONT_UI,
                    size: SMALL_SIZE,
                    weight: 400.0,
                    color: TEXT_MUTED,
                    line: SMALL_LINE,
                    spacing: 1.2,
                    centered: false,
                }
                .set(title),
            ),
        )
        .child(
            div()
                .when(flow, |shelf| {
                    shelf.flex().flex_row().flex_wrap().gap(px(3.0))
                })
                .children(items),
        )
}

fn pressed(part: Stateful<Div>, radius: f32, action: ShellAction, on: &OnAction) -> Stateful<Div> {
    let on = on.clone();
    press(part, Feel::Fitted(radius), move |_, window, cx| {
        on(action.clone(), window, cx)
    })
}

fn block_chip(name: &'static str, size: f32, line: f32, (side, gap): (f32, f32)) -> Div {
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(gap))
        .py(px(3.0))
        .px(px(side))
        .border_1()
        .border_color(rgb(BORDER))
        .rounded(px(7.0))
        .bg(rgb(SURFACE2))
        .text_size(px(size))
        .line_height(px(line))
        .text_color(rgb(TEXT_SOFT))
        .child(grip())
        .child(div().flex_1().min_w(px(0.0)).child(name))
}

fn grip() -> Div {
    div().flex_shrink_0().text_color(rgb(TEXT_MUTED)).child("⠿")
}

fn done_block() -> Div {
    div()
        .py(px(6.0))
        .px(px(10.0))
        .border_1()
        .border_color(rgb(BORDER_STRONG))
        .rounded(px(RADIUS_MD))
        .bg(rgb(SURFACE3))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(7.0))
                .font_weight(FontWeight(HEADING_WEIGHT as f32))
                .text_size(px(DONE_SIZE))
                .line_height(px(15.0))
                .text_color(rgb(TEXT))
                .child(div().text_color(rgb(SUCCESS)).child("✓"))
                .child("Done")
                .child(grip().ml_auto().text_size(px(CAPTION_SIZE))),
        )
        .child(
            div()
                .mt(px(2.0))
                .ml(px(19.0))
                .text_size(px(SMALL_SIZE))
                .line_height(px(SMALL_LINE))
                .text_color(rgb(TEXT_MUTED))
                .child("Definition of done, with evidence"),
        )
}

/// Where on the canvas what is dragged would be put.
fn point_of(flow: &ScrollHandle, window: &Window, dragged: &Dragged, zoom: Zoom) -> (i64, i64) {
    let origin = flow.bounds().origin + flow.offset();
    let at = window.mouse_position() - origin;
    // A new card has no hold yet: it lands with the mouse in its title.
    let (x, y) = match dragged {
        Dragged::Card(_, _, grab) => grab.get(),
        Dragged::New(..) | Dragged::Wire(..) => ((CARD / 2.0) as i64, (PORT / 2.0) as i64),
    };
    (
        (f32::from(at.x) / crate::look::scale() / zoom.scale() - FLOW_SIDE).round() as i64 - x,
        (f32::from(at.y) / crate::look::scale() / zoom.scale() - FLOW_TOP).round() as i64 - y,
    )
}

/// Where each card stands once one has been moved: where it was put, and a
/// card with no place of its own below them all.
pub fn spots(canvas: &Canvas) -> Vec<(f32, f32)> {
    let low = canvas
        .cards
        .iter()
        .filter_map(|card| card.at)
        .map(|at| at.1);
    let below = low.max().map_or(0.0, |low| low as f32 + BELOW);
    let mut loose = 0;
    let spot = |card: &Card| match card.at {
        Some((x, y)) => (x as f32, y as f32),
        None => {
            let (column, row) = (loose % BELOW_COLUMNS, loose / BELOW_COLUMNS);
            loose += 1;
            (
                column as f32 * (CARD + ARROW),
                below + row as f32 * ROW_PITCH,
            )
        }
    };
    canvas.cards.iter().map(spot).collect()
}

/// A wire's turns, and whether it is the failing way. It is named at its port
/// only, while that or its card is picked or pointed at.
type Drawn = (Vec<(f32, f32)>, bool);

/// The turns a wire takes from the right of one card to the left of another.
fn wire(from: (f32, f32), port: f32, to: (f32, f32)) -> Vec<(f32, f32)> {
    let start = (from.0 + CARD, from.1 + port);
    let end = (to.0, to.1 + PORT);
    let out = ARROW / 2.0;
    if end.0 >= start.0 + out {
        let middle = (start.0 + end.0) / 2.0;
        vec![start, (middle, start.1), (middle, end.1), end]
    } else {
        // Back again: out, under both cards, and in from the left.
        let under = from.1.max(to.1) + CARD_HEIGHT + SPACE;
        let (right, left) = (start.0 + out, end.0 - out);
        vec![
            start,
            (right, start.1),
            (right, under),
            (left, under),
            (left, end.1),
            end,
        ]
    }
}

/// The canvas once cards have been moved: each where it was put, and the
/// wires following them.
fn moved(view: &View, flow: &ScrollHandle, on: &OnAction) -> impl IntoElement {
    let spots = spots(&view.canvas);
    let far = |of: fn(&(f32, f32)) -> f32| spots.iter().map(of).fold(0.0, f32::max);
    let (wide, high) = (far(|spot| spot.0) + CARD, far(|spot| spot.1));
    let wires: Vec<Drawn> = view
        .canvas
        .links
        .iter()
        .filter_map(|link| {
            let card = view.canvas.cards.get(link.from)?;
            let port = card.ports.iter().position(|out| *out == link.out);
            let port = port.map_or(PORT, |at| port_top(&card.ports, at));
            let turns = wire(*spots.get(link.from)?, port, *spots.get(link.to)?);
            Some((turns, link.fails))
        })
        .collect();
    let color = |fails: bool| rgb(if fails { WARNING } else { TEXT_MUTED });
    let z = view.zoom.scale();
    let lines = gpui::canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            let origin = bounds.origin;
            let at = |(x, y): (f32, f32)| {
                origin + gpui::point(px((FLOW_SIDE + x) * z), px((FLOW_TOP + y) * z))
            };
            for (turns, fails) in &wires {
                let mut path = gpui::PathBuilder::stroke(px(1.0));
                for (step, turn) in turns.iter().enumerate() {
                    match step {
                        0 => path.move_to(at(*turn)),
                        _ => path.line_to(at(*turn)),
                    }
                }
                // The head, into the card's left side.
                if let Some(&(x, y)) = turns.last() {
                    path.move_to(at((x - 6.0, y - 4.0)));
                    path.line_to(at((x, y)));
                    path.line_to(at((x - 6.0, y + 4.0)));
                }
                if let Ok(path) = path.build() {
                    window.paint_path(path, color(*fails));
                }
            }
        },
    )
    .absolute()
    .size_full();
    div()
        .relative()
        .flex_shrink_0()
        .w(px((wide + 2.0 * FLOW_SIDE) * z))
        .h(px((high + ROW_PITCH + 2.0 * FLOW_TOP) * z))
        .child(lines)
        .children(spots.iter().enumerate().map(|(at, (x, y))| {
            div()
                .absolute()
                .left(px((FLOW_SIDE + x) * z))
                .top(px((FLOW_TOP + y) * z))
                .child(card(view, at, flow, on))
        }))
}

fn cards(
    view: &View,
    row: std::ops::Range<usize>,
    flow: &ScrollHandle,
    on: &OnAction,
) -> impl IntoElement {
    let last = row.end;
    div()
        .flex()
        .flex_row()
        .items_center()
        .children(row.map(|at| {
            div()
                .flex()
                .flex_row()
                .flex_shrink_0()
                .items_center()
                .child(card(view, at, flow, on))
                .when(at + 1 < last, |pair| {
                    pair.child(arrow(&view.canvas.next(at), view.zoom.scale()))
                })
        }))
}

/// The ways from a card to the one beside it; an empty place when none goes.
fn arrow(ways: &[&Link], z: f32) -> impl IntoElement {
    let names: Vec<&str> = ways
        .iter()
        .map(|way| way.name.as_str())
        .filter(|name| !name.is_empty())
        .collect();
    let fails = !ways.is_empty() && ways.iter().all(|way| way.fails);
    div()
        .flex_shrink_0()
        .w(px(ARROW * z))
        .text_center()
        .when(!names.is_empty(), |edge| {
            edge.child(
                div()
                    .truncate()
                    .font_weight(FontWeight(HEADING_WEIGHT as f32))
                    .text_size(px(BADGE_SIZE * z))
                    .line_height(px(12.0 * z))
                    .text_color(rgb(if fails { WARNING } else { TEXT_SOFT }))
                    .child(names.join(" / ")),
            )
        })
        .when(!ways.is_empty(), |edge| {
            edge.child(
                div()
                    .text_size(px(BODY_SIZE * z))
                    .line_height(px(17.0 * z))
                    .text_color(rgb(if fails { WARNING } else { TEXT_MUTED }))
                    .child("→"),
            )
        })
}

fn card(view: &View, at: usize, flow: &ScrollHandle, on: &OnAction) -> impl IntoElement {
    let card: &Card = &view.canvas.cards[at];
    let zoom = view.zoom;
    let z = zoom.scale();
    let live = card.place.step().and_then(|id| view.live.get(id));
    let live = live.filter(|_| matches!(card.place, Place::Step(_)));
    let held = card.place.step().and_then(|id| view.held.get(id));
    let held = held.filter(|_| matches!(card.place, Place::Step(_)));
    let strong = card.kind.starts_with("◆ FLOW · ") || card.place == Place::Done;
    let picked = view.picked.as_ref() == Some(&card.place)
        || (view.armed.is_some() && view.aim.as_ref() == Some(&card.place));
    let edge = match (live, picked, strong) {
        _ if held.is_some() => WARNING,
        (Some(_), _, _) => GOLD600,
        (None, true, _) => TEXT_SOFT,
        (None, false, true) => BORDER_STRONG,
        (None, false, false) => BORDER,
    };
    let look = div()
        .w(px(CARD * z))
        .min_h(px(CARD_HEIGHT * z))
        .py(px(12.0 * z))
        .px((px(14.0)) * z)
        .border_1()
        .border_color(rgb(edge))
        .rounded(px(CARD_RADIUS * z))
        .bg(rgb(if strong { SURFACE3 } else { SURFACE2 }))
        .child(kind_line(card, live, held.is_some(), z))
        .child(
            div()
                .mt(px(5.0 * z))
                .font_weight(FontWeight(HEADING_WEIGHT as f32))
                .text_size(px(BODY_SIZE * z))
                .line_height(px(17.0 * z))
                .text_color(rgb(TEXT))
                .child(card.title.clone()),
        )
        .when(!card.about.is_empty(), |look| {
            look.child(
                div()
                    .mt(px(3.0 * z))
                    .text_size(px(NOTE_SIZE * z))
                    .line_height(px(NOTE_LINE * z))
                    .text_color(rgb(TEXT_MUTED))
                    .child(card.about.clone()),
            )
        })
        .children(card.modes.iter().map(|(mode, words)| {
            let sign = match mode {
                Mode::Event => "⚡",
                Mode::Polling | Mode::Schedule => "◷",
            };
            let words = format!("{sign} {words}").into();
            let badge = pill(words, BADGE_SIZE * z, 23.0 * z)
                .px((px(7.0)) * z)
                .bg(rgb(SURFACE1));
            div().flex().flex_row().mt(px(8.0 * z)).child(badge)
        }))
        .when(card.place == Place::Trigger, |look| {
            look.children(
                view.heard
                    .iter()
                    .map(|(works, words)| note(if *works { "●" } else { "■" }, words, *works, z)),
            )
        })
        .when_some(held, |look, why| look.child(note("■", why, false, z)))
        .when(!card.criteria.is_empty(), |look| {
            look.child(div().h(px(6.0 * z)))
                .children(card.criteria.iter().map(|(name, words)| {
                    let proven = view.proven.contains(name);
                    criterion(words.clone().into(), proven, view.unread, z)
                }))
        });
    let place = card.place.clone();
    let dropped = on.clone();
    let under = flow.clone();
    let mut part = div()
        .id(("factory-card", at))
        .relative()
        .flex_shrink_0()
        .rounded(px(CARD_RADIUS))
        .child(look)
        .drag_over::<Dragged>(|style, _, _, _| style.bg(rgb(TEXT_SOFT)).pl(px(3.0)))
        .on_drop({
            let place = place.clone();
            move |dragged: &Dragged, window, cx| {
                let at = point_of(&under, window, dragged, zoom);
                let what = Act::Drop(dragged.clone(), Some(place.clone()), at);
                dropped(act(what), window, cx)
            }
        });
    // Note where it is drawn, to hold it there when another card moves.
    let (drawn, within, name) = (view.drawn.clone(), flow.clone(), place.key());
    let noted = gpui::canvas(
        move |bounds, _, _| {
            let at = bounds.origin - (within.bounds().origin + within.offset());
            let at = (
                (f32::from(at.x) / crate::look::scale() / z - FLOW_SIDE).round() as i64,
                (f32::from(at.y) / crate::look::scale() / z - FLOW_TOP).round() as i64,
            );
            drawn.borrow_mut().insert(name, at);
        },
        |_, _, _, _| {},
    );
    part = part.child(noted.absolute().top_0().left_0().size_full());
    let grab = Grab::default();
    let dragged = Dragged::Card(place.clone(), card.title.clone().into(), grab);
    part = part.on_drag(dragged, move |dragged, hold, _, cx: &mut App| {
        if let Dragged::Card(_, _, grab) = dragged {
            let z = z * crate::look::scale();
            let (x, y) = (f32::from(hold.x) / z, f32::from(hold.y) / z);
            grab.set((x.round() as i64, y.round() as i64));
        }
        cx.new(|_| dragged.clone())
    });
    // A second click opens its settings.
    let selector = format!("card-{}", place.key());
    let answer = on.clone();
    let part = part
        .debug_selector(move || selector.clone())
        .tooltip(|_, cx| {
            cx.new(|_| Tip("Drag or ⌥ arrows move it; double-click or I for settings".into()))
                .into()
        });
    let part = press(part, Feel::Fitted(CARD_RADIUS), move |click, window, cx| {
        let what = match click.click_count() {
            1 => Act::Pick(place.clone()),
            _ => Act::Inspect(place.clone()),
        };
        answer(act(what), window, cx)
    });
    // Beside the card, not in it: a click here is not a click on the card.
    let id = match &card.place {
        Place::Step(id) if view.picked.as_ref() == Some(&card.place) => Some(id),
        _ => None,
    };
    let control = id.and_then(|id| {
        let control = rename_control(
            &view.rename,
            "Rename this step's id (⏎)",
            "Every step that names it follows. Save blueprint keeps it.",
            on,
        )?;
        let name = div()
            .mt(px(4.0))
            .font_family(FONT_MONO)
            .text_size(px(NOTE_SIZE))
            .text_color(rgb(TEXT_MUTED))
            .child(format!("id: {id}"));
        // Laid over what is below, so that no card moves to make room.
        let popover = div()
            .font_family(FONT_UI)
            .w(px(CARD * z))
            .px(px(10.0))
            .pb(px(8.0))
            .border_1()
            .border_color(rgb(BORDER_STRONG))
            .rounded(px(RADIUS_MD))
            .bg(rgb(SURFACE1))
            .occlude()
            .child(name)
            .child(control);
        Some(lift(&view.lifted, popover.into_any_element(), |card| {
            card.bottom_left() + gpui::point(px(0.0), px(4.0))
        }))
    });
    let (on_card, pointed, onto) = (view.on_card.clone(), card.place.clone(), on.clone());
    div()
        .id(("factory-spot", at))
        .relative()
        .flex_shrink_0()
        .on_any_mouse_down(move |_, _, _| on_card.set(true))
        .on_hover(move |over, window, cx| {
            let what = Act::Hover((pointed.clone(), None), *over);
            onto(act(what), window, cx)
        })
        .child(part)
        .when(card.place != Place::Trigger, |look| {
            look.child(
                square(BORDER_STRONG)
                    .absolute()
                    .left(px(-PORT_SIDE / 2.0))
                    .top(px(PORT * z - PORT_SIDE / 2.0)),
            )
        })
        .children((0..card.ports.len()).map(|port_at| port(view, at, port_at, on)))
        .children(control)
}

/// How far apart the ports of a card's ways on stand.
fn apart(ports: &[Out]) -> f32 {
    let count = ports.iter().filter(|out| **out != Out::Error).count();
    14.0_f32.min(52.0 / count.saturating_sub(1).max(1) as f32)
}

/// How far below its card's top a port stands: the ways on around the
/// middle, the failing way at the foot.
fn port_top(ports: &[Out], at: usize) -> f32 {
    if ports.get(at) == Some(&Out::Error) {
        return CARD_HEIGHT - 10.0;
    }
    let count = ports.iter().filter(|out| **out != Out::Error).count();
    PORT + (at as f32 - count.saturating_sub(1) as f32 / 2.0) * apart(ports)
}

/// The height of a port's name, at every size of the canvas.
const NAME_LINE: f32 = 12.0;

/// How far from its port's middle a name stands, on a canvas drawn `z` times
/// as large. The names keep their size, so where the ports are closer than a
/// name is high they spread about the middle one, and the failing way's stays
/// under the lowest way on.
fn name_shift(ports: &[Out], at: usize, z: f32) -> f32 {
    let spread = z.max(NAME_LINE / apart(ports));
    let middle = |way: usize| PORT * z + (port_top(ports, way) - PORT) * spread;
    let top = port_top(ports, at) * z;
    if ports.get(at) != Some(&Out::Error) {
        return middle(at) - top;
    }
    let lowest = (0..ports.len())
        .filter(|way| ports[*way] != Out::Error)
        .map(middle)
        .reduce(f32::max);
    lowest.map_or(0.0, |low| (low + NAME_LINE - top).max(0.0))
}

fn square(color: u32) -> Div {
    div()
        .size(px(PORT_SIDE))
        .border_1()
        .border_color(rgb(color))
        .bg(rgb(GROUND))
}

/// One port on a card's right side. Dragged onto a card, or clicked and then
/// a card clicked, it draws its wire there.
fn port(view: &View, card_at: usize, at: usize, on: &OnAction) -> impl IntoElement {
    let card = &view.canvas.cards[card_at];
    let out = card.ports[at].clone();
    let armed = view.armed.as_ref() == Some(&(card.place.clone(), out.clone()));
    // Its name shows while its card is picked or pointed at, or while the
    // wire is in hand or pointed at.
    let pointed: Pointed = (card.place.clone(), Some(out.clone()));
    let named = armed
        || view.picked.as_ref() == Some(&card.place)
        || view.hovered.iter().flatten().any(|(place, port)| {
            *place == card.place && port.as_ref().is_none_or(|port| *port == out)
        });
    let shift = name_shift(&card.ports, at, view.zoom.scale());
    let name_selector = format!("port-label-{}-{}", card.place.key(), out.label());
    let color = match &out {
        _ if armed => GOLD400,
        Out::Error => WARNING,
        _ => TEXT_MUTED,
    };
    let label: SharedString = out.label().into();
    let tip = SharedString::from(format!(
        "{label}: drag to a card, or click then click a card"
    ));
    let dragged = Dragged::Wire(card.place.clone(), out.clone(), label.clone());
    let arm = Act::Arm(card.place.clone(), out);
    let (on, onto) = (on.clone(), on.clone());
    let selector = format!("port-{}-{label}", card.place.key());
    let part = div()
        .id(("factory-port", card_at * 64 + at))
        .debug_selector(move || selector.clone())
        .absolute()
        .left(px(CARD * view.zoom.scale() - PORT_REACH / 2.0))
        .top(px(
            port_top(&card.ports, at) * view.zoom.scale() - PORT_REACH / 2.0
        ))
        .size(px(PORT_REACH))
        .flex()
        .items_center()
        .justify_center()
        .occlude()
        .child(square(color))
        .tooltip(move |_, cx| cx.new(|_| Tip(tip.clone())).into())
        .on_drag(dragged, |dragged, _, _, cx: &mut App| {
            cx.new(|_| dragged.clone())
        })
        .on_hover(move |over, window, cx| {
            let what = Act::Hover(pointed.clone(), *over);
            onto(act(what), window, cx)
        })
        .when(named, |port| {
            let name = div()
                .debug_selector(move || name_selector.clone())
                .px(px(3.0))
                .bg(rgb(GROUND))
                .font_family(FONT_UI)
                .whitespace_nowrap()
                .text_size(px(BADGE_SIZE))
                .line_height(px(NAME_LINE))
                .text_color(rgb(TEXT_SOFT))
                .child(label);
            port.child(lift(&view.lifted, name.into_any_element(), move |port| {
                let top = px((PORT_REACH - NAME_LINE) / 2.0 + shift);
                port.origin + gpui::point(px(PORT_REACH), top)
            }))
        });
    press(part, Feel::Fitted(2.0), move |_, window, cx| {
        on(act(arm.clone()), window, cx)
    })
}

/// What can be done with the wire in hand.
fn wiring_bar(view: &View, on: &OnAction) -> Option<impl IntoElement> {
    let (from, out) = view.armed.as_ref()?;
    let card = view.canvas.cards.iter().find(|card| card.place == *from)?;
    let words = format!(
        "Wire from {} · {}: click a card, or choose one with ← → and press ↵. ⌫ removes it.",
        card.title,
        out.label()
    );
    let button = |id: &'static str, words: &'static str, tip: &'static str, what: Act| {
        let part = div()
            .debug_selector(move || id.into())
            .px(px(10.0))
            .py(px(3.0))
            .border_1()
            .border_color(rgb(BORDER))
            .rounded(px(RADIUS_CONTROL))
            .text_color(rgb(TEXT))
            .child(words);
        acts_said(id, on, act(what), Feel::Fitted(RADIUS_CONTROL), tip, part)
    };
    Some(
        div()
            .flex()
            .flex_row()
            .flex_shrink_0()
            .items_center()
            .gap(px(8.0))
            .py(px(6.0))
            .px(px(20.0))
            .border_b_1()
            .border_color(rgb(BORDER))
            .text_size(px(LABEL_SIZE))
            .text_color(rgb(TEXT_SOFT))
            .child(div().flex_1().min_w(px(0.0)).child(words))
            .child(button(
                "factory-unwire",
                "Remove wire",
                "Take the wire off this port (⌫)",
                Act::Unwire,
            ))
            .child(button(
                "factory-disarm",
                "Cancel · esc",
                "Let go of the port; nothing changes",
                Act::Disarm,
            )),
    )
}

/// What there is to say about a card now, below what it is.
fn note(sign: &str, words: &SharedString, well: bool, z: f32) -> impl IntoElement {
    div()
        .mt(px(5.0 * z))
        .text_size(px(NOTE_SIZE * z))
        .line_height(px(NOTE_LINE * z))
        .text_color(rgb(if well { TEXT_MUTED } else { WARNING }))
        .child(format!("{sign} {words}"))
}

fn kind_line(card: &Card, live: Option<&SharedString>, held: bool, z: f32) -> impl IntoElement {
    let set = |words: &'static str| {
        Letters {
            family: FONT_UI,
            size: BADGE_SIZE * z,
            weight: 400.0,
            color: TEXT_MUTED,
            line: 12.0 * z,
            spacing: 1.2 * z,
            centered: false,
        }
        .set(words)
    };
    // The one label that is wider than its card, broken where the frame has it.
    if card.place == Place::Done {
        return div()
            .child(set("✓ DONE · DEFINITION OF"))
            .child(set("DONE"));
    }
    div()
        .flex()
        .flex_row()
        .child(div().flex_1().min_w(px(0.0 * z)).child(set(card.kind)))
        .when(live.is_some() || held, |line| {
            let (words, color) = match live.filter(|_| !held) {
                Some(live) => (format!("● {live}"), GOLD500),
                None => ("■ blocked".to_string(), WARNING),
            };
            line.child(
                div()
                    .flex_shrink_0()
                    .text_size(px(BADGE_SIZE * z))
                    .line_height(px(12.0 * z))
                    .text_color(rgb(color))
                    .child(words),
            )
        })
}

fn criterion(words: SharedString, proven: bool, unread: bool, z: f32) -> impl IntoElement {
    let (sign, color, state) = match (proven, unread) {
        (true, _) => ("✓", SUCCESS, "evidence"),
        (false, true) => ("!", WARNING, "not read"),
        (false, false) => ("○", TEXT_MUTED, "waiting"),
    };
    let said = format!("criterion-{state}: {words}");
    div()
        .debug_selector(move || said)
        .flex()
        .flex_row()
        .items_center()
        .gap(px(7.0 * z))
        .h(px(18.0 * z))
        .text_size(px(NOTE_SIZE * z))
        .text_color(rgb(TEXT_SOFT))
        .child(
            div()
                .flex_shrink_0()
                .w(px(9.0 * z))
                .text_color(rgb(color))
                .child(sign),
        )
        .child(div().flex_1().min_w(px(0.0 * z)).truncate().child(words))
        .child(
            div()
                .flex_shrink_0()
                .text_size(px(BADGE_SIZE * z))
                .text_color(rgb(TEXT_MUTED))
                .child(state),
        )
}

/// The space above a row, with the ways that do not go to the next card.
fn space(row: usize, tracks: &[Track], columns: usize, z: f32) -> impl IntoElement {
    let height = match (row, tracks.len()) {
        (0, 0) => 0.0,
        (_, count) => SPACE + TRACK * count.saturating_sub(1) as f32,
    };
    let wide = columns as f32 * (CARD + ARROW) - ARROW;
    div()
        .relative()
        .h(px(height * z))
        .children(tracks.iter().enumerate().map(|(at, track)| {
            // Ways that share a column stand side by side.
            let middle =
                |column: usize| column as f32 * (CARD + ARROW) + CARD / 2.0 + (at % 5) as f32 * 8.0;
            let y = 17.0 + TRACK * at as f32;
            let from = middle(track.from);
            let (to, words) = match track.to {
                Some((column, _)) if column != track.from => {
                    let to = middle(column);
                    (to, from.min(to) + 50.0)
                }
                Some(_) => (from, from + 14.0),
                None => (from + 44.0, from + 50.0),
            };
            let line = |x: f32, top: f32, width: f32, tall: f32| {
                div()
                    .absolute()
                    .left(px(x * z))
                    .top(px(top * z))
                    .w(px((width.max(1.0)) * z))
                    .h(px((tall.max(1.0)) * z))
                    .border_color(rgb(BORDER_STRONG))
                    .border_dashed()
            };
            // Up to the row above, or down to the one below.
            let down = |x: f32, below: bool| match below {
                true => line(x, y, 1.0, height - y).border_l_1(),
                false => line(x, 0.0, 1.0, y).border_l_1(),
            };
            // At the last column the words stand left of the line.
            let label = div()
                .absolute()
                .top(px((y - 6.0) * z))
                .px((px(8.0)) * z)
                .py(px(1.0 * z))
                .bg(rgb(GROUND))
                .whitespace_nowrap()
                .font_weight(FontWeight(HEADING_WEIGHT as f32))
                .text_size(px(SMALL_SIZE * z))
                .line_height(px(SMALL_LINE * z))
                .text_color(rgb(TEXT_SOFT))
                .map(|label| match words + 180.0 > wide && wide > 400.0 {
                    true => label.right(px((wide - from + 14.0) * z)),
                    false => label.left(px(words * z)),
                })
                .child(track.words.clone());
            div()
                .child(down(from, track.from_below))
                .when(to != from, |way| {
                    way.child(line(from.min(to), y, (to - from).abs(), 1.0).border_t_1())
                })
                .when_some(track.to, |way, (_, below)| {
                    let (sign, top) = match below {
                        true => ("▼", height - 14.0),
                        false => ("▲", 3.0),
                    };
                    way.child(down(to, below)).child(
                        div()
                            .absolute()
                            .left(px((to - 10.0) * z))
                            .w(px(20.0 * z))
                            .top(px(top * z))
                            .text_center()
                            .text_size(px(CAPTION_SIZE * z))
                            .line_height(px(CAPTION_LINE * z))
                            .text_color(rgb(TEXT_MUTED))
                            .child(sign),
                    )
                })
                .child(label)
        }))
}

/// The file, over the end of the canvas. Its head folds it away.
fn panel(view: &View, file: &ScrollHandle, on: &OnAction) -> impl IntoElement {
    let state = match view.problems {
        0 => ("✓ schema valid · v1".to_string(), SUCCESS),
        1 => ("⚠ 1 problem".to_string(), WARNING),
        count => (format!("⚠ {count} problems"), WARNING),
    };
    let head = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(10.0))
        .h(px(33.0))
        .pl(px(14.0))
        .child(
            div()
                .text_color(rgb(TEXT))
                .child(spiral_core::factory_line::FILE_NAME),
        )
        .child(
            div()
                .when(view.problems > 0, |state| {
                    state.debug_selector(|| "factory-problems".into())
                })
                .text_color(rgb(state.1))
                .child(state.0),
        );
    let head = div()
        .flex()
        .flex_row()
        .items_center()
        .pr(px(14.0))
        .bg(rgb(SURFACE2))
        .font_family(FONT_MONO)
        .text_size(px(LABEL_SIZE))
        .line_height(px(16.0))
        .child(div().flex_1().child(acts_said(
            "factory-panel",
            on,
            act(Act::FoldPanel),
            Feel::Fitted(0.0),
            "Fold or open the file panel",
            head,
        )))
        .child(acts_said(
            "factory-open-file",
            on,
            act(Act::ShowFile),
            Feel::Words,
            "Edit the line as spiral.factory.yaml (⌘⇧Y)",
            div()
                .text_color(rgb(TEXT_MUTED))
                .child("Canvas ⇄ YAML round-trip"),
        ));
    let foot = match &view.problem {
        Some(problem) => (problem.clone(), WARNING),
        None => (
            "Drag blocks here, the file changes. Edit the file in Git, the canvas changes.".into(),
            TEXT_MUTED,
        ),
    };
    div()
        .debug_selector(|| "factory-yaml-panel".into())
        .absolute()
        .right(px(factory_panel::RIGHT))
        .bottom(px(16.0))
        .w(px(view.panel_width.unwrap_or(factory_panel::DRAWN)))
        .max_w(relative(0.9))
        .border_1()
        .border_color(rgb(BORDER))
        .rounded(px(CARD_RADIUS))
        .overflow_hidden()
        .bg(rgb(SURFACE1))
        // What lies under the panel takes no click through it.
        .occlude()
        .child(head)
        .when(!view.folded, |panel| {
            panel
                .child(
                    div()
                        .id("factory-file")
                        .track_scroll(file)
                        .overflow_y_scroll()
                        .max_h(px(PANEL_LINES))
                        .border_t_1()
                        .border_color(rgb(BORDER))
                        .py(px(8.0))
                        .px(px(16.0))
                        .font_family(FONT_MONO)
                        .text_size(px(CAPTION_SIZE))
                        .line_height(px(FILE_LINE))
                        .text_color(rgb(TEXT))
                        .children(view.text.lines().map(|line| {
                            div()
                                .h(px(FILE_LINE))
                                .whitespace_nowrap()
                                .child(line.to_string())
                        })),
                )
                .child(
                    div()
                        .py(px(8.0))
                        .px(px(14.0))
                        .border_t_1()
                        .border_color(rgb(BORDER))
                        .text_size(px(NOTE_SIZE))
                        .line_height(px(14.0))
                        .text_color(rgb(foot.1))
                        .child(foot.0),
                )
        })
        .child(factory_controls::handle(on))
}

/// One line of the file in the panel.
pub const FILE_LINE: f32 = 15.0;

/// The text the frame's panel shows.
const FRAME_FILE: &str = "template: shared/standard-ship  # or: own
steps:
  - id: build        ● running
    block: agent.coding
  - id: changes-requested
    block: flow.condition
    yes: build       # loop back
    no: mark-ready
  - id: announce
    block: notify.slack
done:
  criteria: [tests-green, review-approved,
    docs-updated, release-published, slack-notified]";

/// A line that does what the frame's does not: ways that cross rows, a
/// failure's own way, two triggers, and a file with something wrong in it.
const BUSY: &str = "version: 1
name: busy
trigger:
  - type: issue
    source: github
  - type: schedule
    cron: \"0 9 * * 1-5\"
limits:
  rounds: 3
steps:
  - id: build
    block: agent.coding
  - id: tests
    block: gate.ci
  - id: green
    block: flow.condition
    when: tests.tests == passed
    yes: size
    no: build
  - id: size
    block: flow.switch
    value: build.size
    cases: {small: merge, large: approve}
    otherwise: build
  - id: approve
    block: flow.approval
    who: lead
  - id: merge
    block: integration.merge
    requires: [tests]
  - id: rescue
    block: flow.error-handler
    catches: merge
    then: nowhere
done:
  criteria: [tests-green, review-approved]
";

/// Snapshot subject: a busier line than the frame's, on a narrow window.
pub struct BusyPreview;

impl Render for BusyPreview {
    fn render(&mut self, _: &mut Window, _: &mut gpui::Context<Self>) -> impl IntoElement {
        let draft = spiral_core::factory_line::draft::Draft::open(Some(BUSY.into()));
        let problem = draft.problems().first();
        let view = View {
            drawn: Default::default(),
            pan: Default::default(),
            project: "website".into(),
            canvas: spiral_core::factory_line::canvas::canvas(draft.line()),
            columns: 3,
            palette: Some(Panel::Blocks.width(FRAME_WIDTH)),
            origin: draft.origin().into(),
            unsaved: true,
            picked: Some(Place::Step("tests".into())),
            text: draft.text().to_string().into(),
            problem: problem.map(|problem| problem.message.clone().into()),
            problems: draft.problems().len(),
            folded: true,
            ..View::default()
        };
        let (flow, file) = (ScrollHandle::new(), ScrollHandle::new());
        framed_screen(None, factory(&view, &flow, &file, &inert()))
    }
}

/// Snapshot subject: a run that waits, and triggers that do well and badly.
pub struct LivePreview;

impl Render for LivePreview {
    fn render(&mut self, _: &mut Window, _: &mut gpui::Context<Self>) -> impl IntoElement {
        const LINE: &str = "version: 1
name: live
trigger:
  - {type: issue, source: jira, every: 2m}
  - {type: webhook, event: deployed}
steps:
  - {id: build, block: agent.coding, output: draft-pr}
  - {id: tests, block: gate.ci}
  - {id: tell, block: notify.slack, channel: \"#shipped\", message: hi}
done:
  criteria: [tests-green, slack-notified]
";
        let draft = spiral_core::factory_line::draft::Draft::open(Some(LINE.into()));
        let view = View {
            drawn: Default::default(),
            pan: Default::default(),
            project: "website".into(),
            canvas: spiral_core::factory_line::canvas::canvas(draft.line()),
            columns: 4,
            palette: Some(Panel::Blocks.width(FRAME_WIDTH)),
            origin: draft.origin().into(),
            text: draft.text().to_string().into(),
            folded: true,
            live: BTreeMap::from([("tests".into(), "checking".into())]),
            held: BTreeMap::from([("tell".into(), "Connect Slack: Messages · write".into())]),
            heard: vec![
                (true, "Looks every 2 min".into()),
                (false, "Not looked yet".into()),
            ],
            proven: ["tests-green".to_string()].into(),
            unread: false,
            improve: None,
            tally: (0, Some(0)),
            ..View::default()
        };
        let (flow, file) = (ScrollHandle::new(), ScrollHandle::new());
        framed_screen(None, factory(&view, &flow, &file, &inert()))
    }
}

/// Snapshot subject: the frame, drawn from the demo line itself.
pub struct Preview;

impl Render for Preview {
    fn render(&mut self, _: &mut Window, _: &mut gpui::Context<Self>) -> impl IntoElement {
        let draft = spiral_core::factory_line::draft::Draft::open(Some(
            spiral_core::factory_line::draft::TEMPLATES[0].1.into(),
        ));
        let line = draft.line();
        let view = View {
            drawn: Default::default(),
            pan: Default::default(),
            project: "spiral".into(),
            canvas: spiral_core::factory_line::canvas::canvas(line),
            columns: columns(
                FRAME_WIDTH - Panel::Projects.width(FRAME_WIDTH) - Panel::Blocks.width(FRAME_WIDTH),
            ),
            palette: Some(Panel::Blocks.width(FRAME_WIDTH)),
            origin: "Started from shared template “Standard ship”. Own line now.".into(),
            text: FRAME_FILE.into(),
            live: BTreeMap::from([("build".into(), "building".into())]),
            proven: line.criteria().into_iter().map(str::to_string).collect(),
            unread: false,
            improve: None,
            tally: (12, Some(2)),
            ..View::default()
        };
        let (flow, file) = (ScrollHandle::new(), ScrollHandle::new());
        framed_screen(None, factory(&view, &flow, &file, &inert()))
    }
}
