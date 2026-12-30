//! The two loaders, both the logo's evenly spaced spiral in motion (issues
//! #3988 and #3989). [`flow`] says a session is at work: its rings drift
//! outward without a visible restart. [`draw`] stands for all other loading:
//! the logo draws itself, then erases from the core.
//!
//! With reduced motion both are still marks and ask for no frames.

use std::f32::consts::TAU;
use std::time::Duration;

use gpui::prelude::*;
use gpui::{
    canvas, div, point, rgb, Animation, AnimationExt, App, Bounds, ElementId, LineCap, LineJoin,
    PathBuilder, PathStyle, Pixels, SharedString, StrokeOptions, Window,
};

use crate::look::px;
use crate::theme::{FONT_UI, LABEL_SIZE, MOTION_SPINNER_MS, SPACE_S4, TEXT, TEXT_MUTED};

/// A loader beside a line of text.
pub const INLINE: f32 = 16.0;
/// A loader that stands for a whole pane.
pub const LARGE: f32 = 56.0;

/// Draw's loop: the logo appears in the first half and leaves in the second.
const DRAW_MS: u64 = 2200;
/// Enough for a slow turn, at half the frames of the display.
const FRAMES_PER_SECOND: f32 = 30.0;

/// The logo's turns, and what is left of them beside text: more would close
/// up into a disc.
const TURNS: f32 = 2.72;
const TURNS_SMALL: f32 = 1.6;
/// Below this width the small form is drawn.
const SMALL_BELOW: f32 = 24.0;
/// Where the logo's stroke ends, clockwise from the right.
const TIP: f32 = 0.6 * TAU;
/// The spiral's radius at its tip, as a share of the width: the stroke's
/// round end stays inside the square.
const REACH: f32 = 0.465;
/// Flow's stroke changes shade this many times along its length; the small
/// form is shorter and needs fewer.
const SHADES: usize = 48;
const SHADES_SMALL: usize = 24;

#[derive(Debug, Clone, Copy, PartialEq)]
enum Motion {
    /// Fades into `ground`, the color it stands on.
    Flow {
        ground: u32,
    },
    Draw {
        ink: u32,
    },
}

/// A loader, ready to stand in a layout. See [`flow`] and [`draw`].
#[derive(IntoElement)]
pub struct Loader {
    id: ElementId,
    motion: Motion,
    size: f32,
    /// Held at this share of the loop instead of moving.
    held: Option<f32>,
}

/// A session at work, on `ground`. All of them turn together.
pub fn flow(id: impl Into<ElementId>, size: f32, ground: u32) -> Loader {
    Loader {
        id: id.into(),
        motion: Motion::Flow { ground },
        size,
        held: None,
    }
}

/// Anything else that loads, in `ink`.
pub fn draw(id: impl Into<ElementId>, size: f32, ink: u32) -> Loader {
    Loader {
        id: id.into(),
        motion: Motion::Draw { ink },
        size,
        held: None,
    }
}

impl Loader {
    /// One still frame, `share` of the way through the loop.
    pub fn held(mut self, share: f32) -> Self {
        self.held = Some(share);
        self
    }
}

impl RenderOnce for Loader {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let Self {
            id,
            motion,
            size,
            held,
        } = self;
        let frame = move |share: f32| {
            div().flex_shrink_0().size(px(size)).child(
                canvas(
                    |_, _, _| (),
                    move |bounds, (), window, _| paint(motion, share, bounds, window),
                )
                .size_full(),
            )
        };
        let still = cx.reduce_motion().then(|| motion.whole());
        if let Some(share) = held.or(still) {
            return frame(share).into_any_element();
        }
        let animation = match motion {
            Motion::Flow { .. } => {
                Animation::new(Duration::from_millis(MOTION_SPINNER_MS)).repeat_synced()
            }
            // Its own clock: it begins with an empty square, so a read that
            // is over at once hardly shows it.
            Motion::Draw { .. } => Animation::new(Duration::from_millis(DRAW_MS)).repeat(),
        };
        div()
            .flex_shrink_0()
            .with_animation(
                id,
                animation.with_max_fps(FRAMES_PER_SECOND),
                move |mark, share| mark.child(frame(share)),
            )
            .into_any_element()
    }
}

impl Motion {
    /// The share of the loop at which the whole mark shows.
    fn whole(self) -> f32 {
        match self {
            Self::Flow { .. } => 0.0,
            Self::Draw { .. } => 0.5,
        }
    }
}

/// The part of the spiral Draw shows, as shares of its length.
fn drawn(share: f32) -> (f32, f32) {
    let ease = |at: f32| {
        if at < 0.5 {
            4.0 * at.powi(3)
        } else {
            1.0 - (2.0 - 2.0 * at).powi(3) / 2.0
        }
    };
    (
        ease((2.0 * share - 1.0).clamp(0.0, 1.0)),
        ease((2.0 * share).clamp(0.0, 1.0)),
    )
}

/// How strongly Flow shows at `along`, a share of the spiral's length: it
/// comes out of the ground at the core and goes back into it at the tip.
fn strength(along: f32) -> f32 {
    let smooth = |from: f32, to: f32| {
        let at = ((along - from) / (to - from)).clamp(0.0, 1.0);
        at * at * (3.0 - 2.0 * at)
    };
    smooth(0.0, 0.25) * (1.0 - smooth(0.68, 1.0))
}

/// `share` of the way from one opaque color to another. Flow's pieces overlap
/// at their round ends, where see-through ones would show as beads.
fn blend(from: u32, to: u32, share: f32) -> u32 {
    [16, 8, 0].into_iter().fold(0, |color, shift| {
        let part = |color: u32| ((color >> shift) & 0xFF) as f32;
        let mixed = part(from) + (part(to) - part(from)) * share.clamp(0.0, 1.0);
        color | (mixed.round() as u32) << shift
    })
}

/// The spiral in a square: its stroke, and where it runs.
#[derive(Clone, Copy)]
struct Spiral {
    size: f32,
    from: f32,
    to: f32,
    stroke: f32,
    turned: f32,
}

impl Spiral {
    fn new(size: f32, turned: f32) -> Self {
        let to = TURNS * TAU;
        let (from, stroke) = if size < SMALL_BELOW {
            (to - TURNS_SMALL * TAU, size * 0.106)
        } else {
            (0.35, size * 0.05)
        };
        Self {
            size,
            from,
            to,
            stroke,
            turned,
        }
    }

    /// The point `along` the spiral's length, from the square's top left.
    fn at(&self, along: f32) -> (f32, f32) {
        let angle = self.from + (self.to - self.from) * along;
        let radius = REACH * self.size * angle / self.to;
        let (sine, cosine) = (angle - self.to + TIP + self.turned).sin_cos();
        let middle = self.size / 2.0;
        (middle + radius * cosine, middle + radius * sine)
    }

    fn stroke(&self, part: (f32, f32), color: u32, bounds: Bounds<Pixels>, window: &mut Window) {
        let (start, end) = part;
        let turn = (self.to - self.from) * (end - start);
        let steps = (turn / 0.12).ceil().max(1.0) as usize;
        let options = StrokeOptions {
            line_width: self.stroke,
            line_cap: LineCap::Round,
            line_join: LineJoin::Round,
            ..StrokeOptions::default()
        };
        let mut path =
            PathBuilder::stroke(gpui::px(self.stroke)).with_style(PathStyle::Stroke(options));
        for step in 0..=steps {
            let (x, y) = self.at(start + (end - start) * step as f32 / steps as f32);
            let to = point(bounds.origin.x + gpui::px(x), bounds.origin.y + gpui::px(y));
            if step == 0 {
                path.move_to(to);
            } else {
                path.line_to(to);
            }
        }
        if let Ok(path) = path.build() {
            window.paint_path(path, rgb(color));
        }
    }
}

fn paint(motion: Motion, share: f32, bounds: Bounds<Pixels>, window: &mut Window) {
    let size = f32::from(bounds.size.width);
    match motion {
        Motion::Flow { ground } => {
            // Turned back, the evenly spaced rings all move outward.
            let spiral = Spiral::new(size, -share * TAU);
            let shades = if size < SMALL_BELOW {
                SHADES_SMALL
            } else {
                SHADES
            };
            for shade in 0..shades {
                let at = |shade: usize| shade as f32 / shades as f32;
                let strength = strength((at(shade) + at(shade + 1)) / 2.0);
                if strength > 0.02 {
                    let color = blend(ground, TEXT, strength);
                    spiral.stroke((at(shade), at(shade + 1)), color, bounds, window);
                }
            }
        }
        Motion::Draw { ink } => {
            let (start, end) = drawn(share);
            if end - start > 0.002 {
                Spiral::new(size, 0.0).stroke((start, end), ink, bounds, window);
            }
        }
    }
}

/// A pane that is being read: the large loader over its words.
pub fn loading_panel(loader: Loader, words: impl Into<SharedString>) -> gpui::Div {
    div()
        .flex()
        .flex_col()
        .flex_1()
        .min_h(px(0.0))
        .items_center()
        .justify_center()
        .gap(px(SPACE_S4))
        .font_family(FONT_UI)
        .text_size(px(LABEL_SIZE))
        .text_color(rgb(TEXT_MUTED))
        .child(loader)
        .child(words.into())
}

/// Follow the Mac's "Reduce motion" setting.
pub fn follow_reduce_motion(cx: &mut App) {
    use objc2_foundation::{NSString, NSUserDefaults};

    let settings = NSUserDefaults::standardUserDefaults();
    settings.addSuiteNamed(&NSString::from_str("com.apple.universalaccess"));
    let reduced = settings.boolForKey(&NSString::from_str("reduceMotion"));
    cx.set_reduce_motion(reduced);
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use gpui::prelude::*;
    use gpui::{div, Context, Render, TestAppContext, Window};

    use super::{blend, draw, drawn, flow, strength, Motion, Spiral, INLINE, LARGE};
    use crate::theme::{GROUND, TEXT};

    #[test]
    fn draw_begins_empty_shows_the_whole_logo_and_ends_empty() {
        assert_eq!(drawn(0.0), (0.0, 0.0));
        assert_eq!(drawn(Motion::Draw { ink: TEXT }.whole()), (0.0, 1.0));
        assert_eq!(drawn(1.0), (1.0, 1.0));
    }

    #[test]
    fn flow_leaves_no_edge_where_its_turn_starts_over() {
        // Its ends turn with it, so they must not be seen.
        assert_eq!(strength(0.0), 0.0);
        assert_eq!(strength(1.0), 0.0);
        assert_eq!(strength(0.5), 1.0);
        // One whole turn is the same picture again.
        let (start, end) = (
            Spiral::new(LARGE, 0.0).at(0.4),
            Spiral::new(LARGE, -std::f32::consts::TAU).at(0.4),
        );
        assert!((start.0 - end.0).abs() < 0.01 && (start.1 - end.1).abs() < 0.01);
    }

    #[test]
    fn the_mark_stays_inside_its_square() {
        for size in [12.0, INLINE, LARGE, 96.0] {
            for turned in 0..16 {
                let spiral = Spiral::new(size, turned as f32 * 0.4);
                for step in 0..=100 {
                    let (x, y) = spiral.at(step as f32 / 100.0);
                    let edge = spiral.stroke / 2.0 - 0.02 * size;
                    assert!(x > edge && x < size - edge, "{size}: x {x}");
                    assert!(y > edge && y < size - edge, "{size}: y {y}");
                }
            }
        }
    }

    #[test]
    fn a_blend_ends_at_its_colors() {
        assert_eq!(blend(GROUND, TEXT, 0.0), GROUND);
        assert_eq!(blend(GROUND, TEXT, 1.0), TEXT);
    }

    /// Counts how often the loaders ask for a frame.
    struct Counted(usize);

    impl Render for Counted {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            self.0 += 1;
            div()
                .child(flow("flow", INLINE, GROUND))
                .child(draw("draw", LARGE, TEXT))
        }
    }

    #[gpui::test]
    fn reduced_motion_asks_for_no_frames(cx: &mut TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| Counted(0));
        let mut frames = |reduced: bool| {
            cx.update(|_, cx| cx.set_reduce_motion(reduced));
            cx.run_until_parked();
            let before = view.read_with(cx, |view, _| view.0);
            for _ in 0..10 {
                cx.executor().advance_clock(Duration::from_millis(40));
                cx.run_until_parked();
            }
            view.read_with(cx, |view, _| view.0) - before
        };
        assert!(frames(false) >= 5, "they move");
        // The frame that was already due may still come.
        assert!(frames(true) <= 1, "they are still");
    }
}
