//! What makes a control work without a mouse and without sight (backlogv2 S4.1, S4.4).
//!
//! GPUI describes a window to VoiceOver, NVDA and Orca through AccessKit, but only the elements
//! that have an id and a role. Two pieces here give Snail's views theirs:
//!
//! - [`spoken`] is a run of text a screen reader can read. `style::text` uses it, so nearly all
//!   text in the app does. A button is announced by the text inside it.
//! - [`Press::on_press`] in place of `on_click` makes a control: Tab stops at it, Enter and Space
//!   press it, a ring shows where the keyboard is, and it is announced as a button. A control
//!   that shows only a picture or a symbol needs [`Press::named`] as well.

use std::cell::RefCell;
use std::collections::HashSet;
use std::hash::{DefaultHasher, Hash as _, Hasher as _};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use gpui_kit::base::{FocusTrapElement as _, active_focus_trap};
use gpui_kit::component::input::{Input, InputState, Textarea, TextareaState};
use gpui_kit::prelude::*;
use gpui_kit::*;

use crate::commands::RunCommand;

/// The keyboard is moving through the controls with Tab, and Enter and Space belong to the one
/// it is on. After a click they go back to what they do in the list or the calendar.
static TABBING: AtomicBool = AtomicBool::new(false);
/// The key being handled is Enter or Space on its own.
static PRESSING: AtomicBool = AtomicBool::new(false);
/// The ring's colour and the ground beside it, 0xRRGGBBAA. A focus style is built without
/// access to the theme. The line of ground keeps the ring apart from a button of its own colour.
static RING: AtomicU32 = AtomicU32::new(0);
static RING_GROUND: AtomicU32 = AtomicU32::new(0);

pub fn set_ring(colour: Hsla, ground: Hsla) {
    RING.store(u32::from(Rgba::from(colour)), Ordering::Relaxed);
    RING_GROUND.store(u32::from(Rgba::from(ground)), Ordering::Relaxed);
}

fn ring(colour: &AtomicU32, width: f32) -> BoxShadow {
    BoxShadow {
        color: rgba(colour.load(Ordering::Relaxed)).into(),
        offset: point(gpui_kit::px(0.), gpui_kit::px(0.)),
        blur_radius: gpui_kit::px(0.),
        spread_radius: gpui_kit::px(width),
        inset: true,
    }
}

/// Watch for Tab, Enter and Space before anything else handles them.
pub fn install(cx: &mut App) {
    cx.intercept_keystrokes(|event, window, cx| {
        let key = &event.keystroke;
        if key.key == "f6" && !key.modifiers.control && !key.modifiers.alt {
            // Tab indents in the body of a message and in a reminder. This always leaves.
            TABBING.store(true, Ordering::Relaxed);
            let dialog = active_focus_trap(window, cx);
            step(key.modifiers.shift, window, cx);
            stay_inside(dialog, key.modifiers.shift, window, cx);
            cx.stop_propagation();
            return;
        }
        if key.key == "tab" {
            TABBING.store(true, Ordering::Relaxed);
            // GPUI Component keeps Tab inside a dialog too, but gives up after 100 controls.
            let dialog = active_focus_trap(window, cx);
            let back = key.modifiers.shift;
            window.defer(cx, move |window, cx| stay_inside(dialog, back, window, cx));
        }
        let press = matches!(key.key.as_str(), "enter" | "space") && !key.modifiers.modified();
        PRESSING.store(press, Ordering::Relaxed);
    })
    .detach();
}

fn step(back: bool, window: &mut Window, cx: &mut App) {
    if back {
        window.focus_prev(cx);
    } else {
        window.focus_next(cx);
    }
}

/// Go on past the controls behind the dialog the keyboard was in, round to its own again.
fn stay_inside(dialog: Option<FocusHandle>, back: bool, window: &mut Window, cx: &mut App) {
    let Some(dialog) = dialog else { return };
    let start = window.focused(cx);
    while !dialog.contains_focused(window, cx) {
        step(back, window, cx);
        if window.focused(cx) == start {
            // It has nothing to stop at.
            window.focus(&dialog, cx);
            break;
        }
    }
}

/// The ground a dialog stands on: it covers the whole window, a screen reader announces it, and
/// Tab stays inside it until it closes. The card with the controls is its child.
pub fn dialog(id: &'static str, name: impl Into<SharedString>) -> Dialog {
    Dialog {
        id,
        base: div()
            .id(id)
            .role(Role::Dialog)
            .aria_label(name)
            .absolute()
            .inset_0(),
    }
}

#[derive(IntoElement)]
pub struct Dialog {
    id: &'static str,
    base: Stateful<Div>,
}

impl Styled for Dialog {
    fn style(&mut self) -> &mut StyleRefinement {
        self.base.style()
    }
}

impl InteractiveElement for Dialog {
    fn interactivity(&mut self) -> &mut Interactivity {
        self.base.interactivity()
    }
}

impl StatefulInteractiveElement for Dialog {}

impl ParentElement for Dialog {
    fn extend(&mut self, elements: impl IntoIterator<Item = AnyElement>) {
        self.base.extend(elements);
    }
}

impl RenderOnce for Dialog {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let focus = window.use_keyed_state(self.id, cx, |window, cx| {
            let focus = cx.focus_handle();
            let opened = focus.clone();
            // Most dialogs start in a field of theirs. The others take the keyboard themselves.
            window.defer(cx, move |window, cx| {
                if !opened.contains_focused(window, cx) {
                    window.focus(&opened, cx);
                }
            });
            focus
        });
        let focus = focus.read(cx).clone();
        div()
            .absolute()
            .inset_0()
            .focus_trap((self.id, 1usize), &focus)
            .child(self.base)
    }
}

pub trait Press: StatefulInteractiveElement + Sized {
    /// What a screen reader calls a control whose own text does not say it.
    fn named(self, name: impl Into<SharedString>) -> Self {
        self.aria_label(name)
    }

    /// A row of a list that has the keyboard itself and moves through its rows with the arrows.
    /// The selected row is announced as the list moves to it.
    fn in_list(self, name: impl Into<SharedString>, selected: bool) -> Self {
        let row = self
            .role(Role::ListBoxOption)
            .aria_label(name)
            .aria_selected(selected);
        if selected {
            row.aria_active_descendant()
        } else {
            row
        }
    }

    /// The picked one of a set of buttons, or a button that is held down.
    fn chosen(self, chosen: bool) -> Self {
        if chosen {
            self.aria_toggled(Toggled::True)
        } else {
            self
        }
    }

    /// `on_click` for a control the keyboard and screen readers can reach too.
    fn on_press(self, press: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static) -> Self {
        self.on_press_as(Role::Button, press)
    }

    /// [`Self::on_press`] for a row that is on or off, with `aria_toggled` to say which.
    fn on_toggle(self, press: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static) -> Self {
        self.on_press_as(Role::CheckBox, press)
    }

    fn on_press_as(
        self,
        role: Role,
        press: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        let press = Rc::new(press);
        let click = press.clone();
        self.role(role)
            .tab_index(0)
            .focus_visible(|style| style.shadow(vec![ring(&RING_GROUND, 3.5), ring(&RING, 2.)]))
            .on_mouse_down(MouseButton::Left, |_, _, _| {
                TABBING.store(false, Ordering::Relaxed);
            })
            .on_action(move |_: &RunCommand, window, cx| {
                let tabbing = TABBING.load(Ordering::Relaxed);
                if tabbing && PRESSING.load(Ordering::Relaxed) {
                    // Enter and Space are commands of the list and the calendar as well.
                    press(&ClickEvent::default(), window, cx);
                    return;
                }
                cx.propagate();
                // Any other command is about what the window shows, so the keyboard goes back
                // to that, unless the command moved it somewhere itself.
                let before = window.focused(cx);
                window.defer(cx, move |window, cx| {
                    if before.is_some() && window.focused(cx) == before {
                        window.blur(cx);
                    }
                });
            })
            .on_click(move |event, window, cx| click(event, window, cx))
    }
}

impl<E: StatefulInteractiveElement> Press for E {}

/// A line to type in. GPUI Component announces the frame around the text, but the keyboard is on
/// the text inside it, so a screen reader heard nothing when Tab reached a field. This puts the
/// description on the element that has the keyboard.
pub fn field(state: &Entity<InputState>) -> Field<Input> {
    Field::new(Input::new(state).role(None), state, Role::TextInput)
}

/// A box for text of several lines, described as [`field`] is.
pub fn text_area(state: &Entity<TextareaState>) -> Field<Textarea> {
    let input = Textarea::new(state).role(None);
    Field::new(input, state, Role::MultilineTextInput)
}

#[derive(IntoElement)]
pub struct Field<I: IntoElement + Styled + 'static> {
    input: I,
    state: Rc<dyn Typed>,
    role: Role,
    name: Option<SharedString>,
}

impl<I: IntoElement + Styled + 'static> Field<I> {
    fn new<S: Typed + Clone + 'static>(input: I, state: &S, role: Role) -> Self {
        Self {
            input,
            state: Rc::new(state.clone()),
            role,
            name: None,
        }
    }

    /// What the field is for, where its placeholder is only an example of what to type.
    pub fn named(mut self, name: impl Into<SharedString>) -> Self {
        self.name = Some(name.into());
        self
    }

    /// Settings of the input itself.
    pub fn with(mut self, change: impl FnOnce(I) -> I) -> Self {
        self.input = change(self.input);
        self
    }
}

impl<I: IntoElement + Styled + 'static> Styled for Field<I> {
    fn style(&mut self) -> &mut StyleRefinement {
        self.input.style()
    }
}

impl<I: IntoElement + Styled + 'static> RenderOnce for Field<I> {
    fn render(mut self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let shown = self.state.shown(cx);
        let role = if shown.masked {
            Role::PasswordInput
        } else {
            self.role
        };
        let state = self.state.clone();
        let height = self.input.style().size.height;
        // The text inside is where Tab stops. With this element a stop too, Shift+Tab would go
        // round between the two. A copy of a handle takes the setting as it is at that moment.
        let stop = shown.focus.tab_stop;
        let quiet = shown.focus.tab_stop(false);
        let field = div().id(("field", self.state.id())).track_focus(&quiet);
        quiet.tab_stop(stop);
        let mut field = field
            .role(role)
            .w_full()
            .aria_label(self.name.unwrap_or_else(|| shown.placeholder.clone()))
            .aria_placeholder(shown.placeholder)
            .on_a11y_action(AccessibleAction::SetValue, move |data, window, cx| {
                if let Some(accesskit::ActionData::Value(value)) = data {
                    state.replace(value.to_string(), window, cx);
                }
            })
            .child(self.input);
        if window.is_a11y_active() && !shown.masked {
            field = field.aria_value(self.state.text(cx));
        }
        field.style().size.height = height;
        field
    }
}

/// What a [`Field`] says of the state behind it.
struct Shown {
    focus: FocusHandle,
    placeholder: SharedString,
    masked: bool,
}

trait Typed {
    fn id(&self) -> EntityId;
    fn shown(&self, cx: &App) -> Shown;
    fn text(&self, cx: &App) -> SharedString;
    fn replace(&self, text: String, window: &mut Window, cx: &mut App);
}

macro_rules! typed {
    ($state:ty) => {
        impl Typed for Entity<$state> {
            fn id(&self) -> EntityId {
                self.entity_id()
            }
            fn shown(&self, cx: &App) -> Shown {
                let shown = self.read(cx).presentation();
                Shown {
                    focus: shown.focus_handle().clone(),
                    placeholder: shown.placeholder().clone(),
                    masked: shown.is_masked(),
                }
            }
            fn text(&self, cx: &App) -> SharedString {
                self.read(cx).value()
            }
            fn replace(&self, text: String, window: &mut Window, cx: &mut App) {
                self.update(cx, |state, cx| state.replace_all(text, window, cx));
            }
        }
    };
}
typed!(InputState);
typed!(TextareaState);

pub fn paragraphs(text: &str) -> Rc<[String]> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect()
}

/// What holds the text of a message or an article, for whichever view paints it. Those paint a
/// word or a line at a time, which nobody wants read out that way.
pub fn article(paragraphs: Rc<[String]>) -> Stateful<Div> {
    div()
        .id("message-text")
        .role(Role::Article)
        .a11y_synthetic_children(move |tree| {
            for (index, text) in paragraphs.iter().enumerate() {
                let mut node = accesskit::Node::new(Role::Label);
                node.set_value(text.as_str());
                tree.push_child(tree.synthetic_node_id(index), node);
            }
        })
}

/// A run of text a screen reader can read, laid out exactly as the bare string would be.
pub fn spoken(text: impl Into<SharedString>) -> Spoken {
    Spoken { text: text.into() }
}

#[derive(IntoElement)]
pub struct Spoken {
    text: SharedString,
}

impl RenderOnce for Spoken {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        Text::new(text_id(&self.text, window, cx), self.text)
    }
}

thread_local! {
    /// The ids given out while the current frame is built.
    static SEEN: RefCell<HashSet<GlobalElementId>> = RefCell::default();
}

/// An id for a run of text: the same from frame to frame while the text stays the same, and
/// different from every other id under the same element, since of two equal ones a screen reader
/// is only told about the first.
pub fn text_id(text: &str, window: &mut Window, cx: &mut App) -> ElementId {
    if SEEN.with_borrow(HashSet::is_empty) {
        // Once this frame is done, count from the start again.
        cx.defer(|_| SEEN.with_borrow_mut(HashSet::clear));
    }
    let mut nth = 0usize;
    loop {
        let mut hasher = DefaultHasher::new();
        (text, nth).hash(&mut hasher);
        let id = ElementId::Integer(hasher.finish());
        if window.with_global_id(id.clone(), |global, _| {
            SEEN.with_borrow_mut(|seen| seen.insert(global.clone()))
        }) {
            return id;
        }
        nth += 1;
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    /// The views and what each holds that only a mouse can press, on purpose.
    const MOUSE_ONLY: [(&str, usize, &str); 2] = [
        (
            "feeds_view.rs",
            2,
            "the ground behind a dialog, where Esc does the same",
        ),
        (
            "shell.rs",
            1,
            "a message row: the list has the keyboard and Enter opens it",
        ),
    ];

    /// A control made with `on_click` cannot be reached with Tab, and no screen reader knows of
    /// it. A field made with `Input::new` is silent when the keyboard is in it.
    #[test]
    fn controls_are_made_for_the_keyboard_and_screen_readers() {
        fn visit(dir: &Path, root: &Path, wrong: &mut Vec<String>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    visit(&path, root, wrong);
                    continue;
                }
                let name = path.strip_prefix(root).unwrap().to_string_lossy();
                let name = name.replace('\\', "/");
                if !name.ends_with(".rs") || name == "reach.rs" {
                    continue;
                }
                let source = std::fs::read_to_string(&path).unwrap();
                let allowed = MOUSE_ONLY
                    .iter()
                    .find(|(file, ..)| *file == name)
                    .map_or(0, |(_, count, _)| *count);
                let clicks = source.matches(".on_click(").count();
                if clicks != allowed {
                    wrong.push(format!("{name}: {clicks} of .on_click(, use .on_press("));
                }
                for silent in [
                    " Input::new(",
                    "(Input::new(",
                    " Textarea::new(",
                    "(Textarea::new(",
                ] {
                    if source.contains(silent) {
                        wrong.push(format!("{name}: {silent}, use reach::field or text_area"));
                    }
                }
            }
        }
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut wrong = Vec::new();
        visit(&root, &root, &mut wrong);
        assert!(wrong.is_empty(), "{wrong:#?}");
    }
}
