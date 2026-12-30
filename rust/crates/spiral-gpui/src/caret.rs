//! The caret's blink, for every window with a text field.

use std::time::Duration;

use gpui::{Context, Task, Window};

/// How long the caret stays lit, and then dark.
pub const BLINK: Duration = Duration::from_millis(530);

/// What the blink starts over for: any change to where the keyboard types,
/// so the caret stands lit while a person types.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Typing<F> {
    field: F,
    text: String,
    caret: usize,
    anchor: usize,
}

impl<F> Typing<F> {
    /// The keyboard types into `field`, which holds `text`, at `caret`: its
    /// place, and where the selection began.
    pub fn new(field: F, text: &str, caret: Option<(usize, usize)>) -> Self {
        Self {
            field,
            text: text.to_string(),
            caret: caret.map_or(0, |(caret, _)| caret),
            anchor: caret.map_or(0, |(_, anchor)| anchor),
        }
    }
}

/// What the caret blinks for, whether it is in its dark half, and the clock
/// that turns it (issue #3991).
pub struct Blink<F> {
    dark: bool,
    clock: Option<(Typing<F>, Task<()>)>,
}

impl<F> Default for Blink<F> {
    fn default() -> Self {
        Self {
            dark: false,
            clock: None,
        }
    }
}

impl<F: PartialEq + 'static> Blink<F> {
    /// The caret is in the dark half of its blink.
    pub fn dark(&self) -> bool {
        self.dark
    }

    /// Keep the caret blinking where the keyboard types. It stands still in a
    /// window behind others, with Reduce motion on and with blinking turned off. `of` finds this blink
    /// in its view.
    pub fn follow<V: 'static>(
        &mut self,
        typing: Option<Typing<F>>,
        of: fn(&mut V) -> &mut Self,
        window: &Window,
        cx: &mut Context<V>,
    ) {
        let blinks = crate::look::current().blink;
        let typing = typing.filter(|_| blinks && window.is_window_active() && !cx.reduce_motion());
        if self.clock.as_ref().map(|(typing, _)| typing) == typing.as_ref() {
            return;
        }
        self.dark = false;
        self.clock = typing.map(|typing| {
            let clock = cx.spawn(async move |this, cx| loop {
                cx.background_executor().timer(BLINK).await;
                let turned = this.update(cx, |this, cx| {
                    let blink = of(this);
                    blink.dark = !blink.dark;
                    cx.notify();
                });
                if turned.is_err() {
                    break;
                }
            });
            (typing, clock)
        });
    }
}
