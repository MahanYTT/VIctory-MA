//! The launcher's interactive widgets: `Tactile` (every button and row),
//! `ToggleSwitch`, `PresetRail` (every pick-one-of-few control, from the dock to
//! a setting's options) and `Reveal` (page transitions).
//!
//! They keep hover, press and slide in their own widget state and ask for the
//! next frame only while something moves. Before, each hover travelled as a
//! message through `update`, rebuilt the whole view on every frame of a 100 ms
//! blend, and press feedback never ran at all: `button` captures the press, so
//! the `mouse_area` around it was never told.
//!
//! Shapes are plain quads. The renderer rounds and antialiases those in the
//! shader, so they stay crisp at any DPI and cost no tessellation.

use crate::anim::{Clock, Spring, damp, lerp_rgb};
use crate::theme::{c3, mix};
use deck_core::palette::Palette;
use iced::advanced::layout::{self, Layout};
use iced::advanced::renderer::{self, Quad};
use iced::advanced::widget::operation::Focusable;
use iced::advanced::widget::{Operation, Tree, Widget, tree};
use iced::advanced::{Clipboard, Renderer as _, Shell, overlay};
use iced::keyboard::{self, key};
use iced::{
    Alignment, Border, Color, Element, Event, Length, Padding, Point, Rectangle, Renderer, Shadow, Size, Theme,
    Vector, mouse, touch, window,
};

const HOVER_RATE: f32 = 24.0;
const PRESS_IN_RATE: f32 = 70.0;
const PRESS_OUT_RATE: f32 = 18.0;

fn is_press(event: &Event) -> bool {
    matches!(
        event,
        Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left))
            | Event::Touch(touch::Event::FingerPressed { .. })
    )
}

fn is_release(event: &Event) -> bool {
    matches!(
        event,
        Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left))
            | Event::Touch(touch::Event::FingerLifted { .. })
    )
}

fn pressed_key(event: &Event) -> Option<key::Named> {
    match event {
        Event::Keyboard(keyboard::Event::KeyPressed { key: keyboard::Key::Named(named), .. }) => Some(*named),
        _ => None,
    }
}

fn focus_ring(renderer: &mut Renderer, bounds: Rectangle, radius: f32, colour: Color) {
    renderer.fill_quad(
        Quad {
            bounds: bounds.expand(3.0),
            border: Border { color: colour, width: 2.0, radius: (radius + 3.0).into() },
            ..Quad::default()
        },
        Color::TRANSPARENT,
    );
}

/// Pointer and keyboard state shared by everything that can be pressed.
#[derive(Debug, Default)]
struct Touch {
    over: bool,
    down: bool,
    focused: bool,
    hover: f32,
    press: f32,
    clock: Clock,
}

impl Touch {
    /// Feeds one event; returns whether it completed a click.
    fn on_event<M>(&mut self, event: &Event, over: bool, enabled: bool, shell: &mut Shell<'_, M>) -> bool {
        if over != self.over {
            self.over = over;
            shell.request_redraw();
        }
        if is_press(event) {
            // Keyboard focus shows its ring; a click anywhere puts it away.
            if self.focused {
                self.focused = false;
                shell.request_redraw();
            }
            if over && enabled && !shell.is_event_captured() {
                self.down = true;
                shell.capture_event();
                shell.request_redraw();
            }
            return false;
        }
        if is_release(event) && self.down {
            self.down = false;
            shell.capture_event();
            shell.request_redraw();
            return over && enabled;
        }
        if matches!(event, Event::Touch(touch::Event::FingerLost { .. })) {
            self.down = false;
        }
        if self.focused
            && enabled
            && !shell.is_event_captured()
            && matches!(pressed_key(event), Some(key::Named::Enter | key::Named::Space))
        {
            self.press = 1.0;
            shell.capture_event();
            shell.request_redraw();
            return true;
        }
        false
    }

    /// Advances the blends; returns whether they are still moving.
    fn step(&mut self, dt: f32, enabled: bool) -> bool {
        let hover = if self.over && enabled { 1.0 } else { 0.0 };
        let press = if self.down && self.over && enabled { 1.0 } else { 0.0 };
        let rate = if press > self.press { PRESS_IN_RATE } else { PRESS_OUT_RATE };
        self.hover = damp(self.hover, hover, HOVER_RATE, dt);
        self.press = damp(self.press, press, rate, dt);
        self.hover != hover || self.press != press
    }

    fn on_frame<M>(&mut self, event: &Event, enabled: bool, shell: &mut Shell<'_, M>) {
        if let Event::Window(window::Event::RedrawRequested(now)) = event {
            let dt = self.clock.tick(*now);
            if self.step(dt, enabled) {
                shell.request_redraw();
            } else {
                self.clock.rest();
            }
        }
    }
}

impl Focusable for Touch {
    fn is_focused(&self) -> bool {
        self.focused
    }
    fn focus(&mut self) {
        self.focused = true;
    }
    fn unfocus(&mut self) {
        self.focused = false;
    }
}

/// How far a [`Tactile`] is hovered and pressed right now, each `0.0..=1.0`.
#[derive(Debug, Clone, Copy)]
pub struct Feel {
    pub hover: f32,
    pub press: f32,
    pub enabled: bool,
}

/// What a [`Tactile`] looks like at one [`Feel`]. `ink` colours any text or
/// icon inside that does not set its own colour.
#[derive(Debug, Clone, Copy, Default)]
pub struct Skin {
    pub fill: Option<Color>,
    pub ink: Option<Color>,
    pub border: Border,
    pub shadow: Shadow,
}

/// A pressable (or merely hoverable) surface around any content.
pub struct Tactile<'a, M> {
    content: Element<'a, M>,
    width: Length,
    height: Length,
    padding: Padding,
    align_x: Alignment,
    on_press: Option<M>,
    on_enter: Option<M>,
    button: bool,
    tab_stop: bool,
    hoverable: bool,
    inset: f32,
    travel: f32,
    ring: Color,
    skin: Box<dyn Fn(Feel) -> Skin + 'a>,
}

/// Wraps `content` in a surface painted by `skin`.
pub fn tactile<'a, M>(
    p: Palette,
    content: impl Into<Element<'a, M>>,
    skin: impl Fn(Feel) -> Skin + 'a,
) -> Tactile<'a, M> {
    Tactile {
        content: content.into(),
        width: Length::Shrink,
        height: Length::Shrink,
        padding: Padding::ZERO,
        align_x: Alignment::Center,
        on_press: None,
        on_enter: None,
        button: false,
        tab_stop: true,
        hoverable: false,
        inset: 0.0,
        travel: 0.0,
        ring: c3(p.accent),
        skin: Box::new(skin),
    }
}

impl<'a, M> Tactile<'a, M> {
    pub fn width(mut self, width: impl Into<Length>) -> Self {
        self.width = width.into();
        self
    }

    pub fn height(mut self, height: impl Into<Length>) -> Self {
        self.height = height.into();
        self
    }

    pub fn padding(mut self, padding: impl Into<Padding>) -> Self {
        self.padding = padding.into();
        self
    }

    /// Keeps the content at the left edge instead of centring it.
    pub fn align_left(mut self) -> Self {
        self.align_x = Alignment::Start;
        self
    }

    pub fn on_press(self, message: M) -> Self {
        self.on_press_maybe(Some(message))
    }

    /// `None` renders the surface disabled.
    pub fn on_press_maybe(mut self, message: Option<M>) -> Self {
        self.on_press = message;
        self.button = true;
        self
    }

    /// Published when the pointer *moves* onto the surface. Content scrolling
    /// past a still pointer does not count, so scrolling never rebuilds a view.
    pub fn on_enter(mut self, message: M) -> Self {
        self.on_enter = Some(message);
        self.hoverable = true;
        self
    }

    /// Paints smaller than the area that reacts, by this much on each side.
    pub fn inset(mut self, inset: f32) -> Self {
        self.inset = inset;
        self
    }

    /// How far the surface moves down when pressed, like a key.
    pub fn travel(mut self, travel: f32) -> Self {
        self.travel = travel;
        self
    }

    /// Leaves it out of keyboard navigation, as Windows does caption buttons.
    pub fn pointer_only(mut self) -> Self {
        self.tab_stop = false;
        self
    }

    /// Lights up under the pointer without being a button.
    pub fn hoverable(mut self) -> Self {
        self.hoverable = true;
        self
    }

    fn enabled(&self) -> bool {
        if self.button { self.on_press.is_some() } else { self.hoverable }
    }
}

impl<M: Clone> Widget<M, Theme, Renderer> for Tactile<'_, M> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<Touch>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(Touch::default())
    }

    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.content)]
    }

    fn diff(&self, tree: &mut Tree) {
        tree.diff_children(std::slice::from_ref(&self.content));
    }

    fn size(&self) -> Size<Length> {
        Size::new(self.width, self.height)
    }

    fn layout(&mut self, tree: &mut Tree, renderer: &Renderer, limits: &layout::Limits) -> layout::Node {
        let align_x = self.align_x;
        layout::positioned(
            limits,
            self.width,
            self.height,
            self.padding,
            |limits| self.content.as_widget_mut().layout(&mut tree.children[0], renderer, &limits.loose()),
            |content, size| content.align(align_x, Alignment::Center, size),
        )
    }

    fn operate(&mut self, tree: &mut Tree, layout: Layout<'_>, renderer: &Renderer, operation: &mut dyn Operation) {
        let touch = tree.state.downcast_mut::<Touch>();
        if self.on_press.is_some() && self.tab_stop {
            operation.focusable(None, layout.bounds(), touch);
        } else {
            touch.focused = false;
        }
        operation.traverse(&mut |op| {
            if let Some(inner) = layout.children().next() {
                self.content.as_widget_mut().operate(&mut tree.children[0], inner, renderer, op);
            }
        });
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, M>,
        viewport: &Rectangle,
    ) {
        if let Some(inner) = layout.children().next() {
            self.content.as_widget_mut().update(
                &mut tree.children[0],
                event,
                inner,
                cursor,
                renderer,
                clipboard,
                shell,
                viewport,
            );
        }
        let touch = tree.state.downcast_mut::<Touch>();
        let over = cursor.is_over(layout.bounds());
        if over
            && !touch.over
            && matches!(event, Event::Mouse(mouse::Event::CursorMoved { .. }))
            && let Some(message) = &self.on_enter
        {
            shell.publish(message.clone());
        }
        let pressable = self.on_press.is_some();
        if touch.on_event(event, over, pressable, shell)
            && let Some(message) = &self.on_press
        {
            shell.publish(message.clone());
        }
        touch.on_frame(event, self.enabled(), shell);
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        let touch = tree.state.downcast_ref::<Touch>();
        let skin = (self.skin)(Feel { hover: touch.hover, press: touch.press, enabled: self.enabled() });
        let bounds = layout.bounds().shrink(self.inset);
        let style = skin.ink.map_or(*style, |text_color| renderer::Style { text_color });
        let paint = |renderer: &mut Renderer| {
            if skin.fill.is_some() || skin.border.width > 0.0 || skin.shadow.color.a > 0.0 {
                renderer.fill_quad(
                    Quad { bounds, border: skin.border, shadow: skin.shadow, ..Quad::default() },
                    skin.fill.unwrap_or(Color::TRANSPARENT),
                );
            }
            if let Some(inner) = layout.children().next() {
                self.content.as_widget().draw(&tree.children[0], renderer, theme, &style, inner, cursor, viewport);
            }
        };
        if self.travel > 0.0 && touch.press > 0.0 {
            renderer.with_translation(Vector::new(0.0, self.travel * touch.press), paint);
        } else {
            paint(renderer);
        }
        if touch.focused {
            focus_ring(renderer, bounds, skin.border.radius.top_left, self.ring);
        }
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &Renderer,
    ) -> mouse::Interaction {
        if self.on_press.is_some() && cursor.is_over(layout.bounds()) {
            return mouse::Interaction::Pointer;
        }
        layout.children().next().map_or(mouse::Interaction::None, |inner| {
            self.content.as_widget().mouse_interaction(&tree.children[0], inner, cursor, viewport, renderer)
        })
    }

    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut Tree,
        layout: Layout<'b>,
        renderer: &Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'b, M, Theme, Renderer>> {
        let inner = layout.children().next()?;
        self.content.as_widget_mut().overlay(&mut tree.children[0], inner, renderer, viewport, translation)
    }
}

impl<'a, M: Clone + 'a> From<Tactile<'a, M>> for Element<'a, M> {
    fn from(widget: Tactile<'a, M>) -> Self {
        Element::new(widget)
    }
}

/// On/off switch with a sprung knob.
pub struct ToggleSwitch<M> {
    palette: Palette,
    on: bool,
    key: u64,
    on_toggle: M,
}

impl<M> ToggleSwitch<M> {
    pub const SIZE: Size = Size::new(44.0, 24.0);

    /// `key` names what is being switched. Lists reuse widget state by
    /// position, so without it filtering a list would make a switch slide from
    /// a neighbour's value.
    pub fn new(palette: Palette, on: bool, key: u64, on_toggle: M) -> Self {
        Self { palette, on, key, on_toggle }
    }
}

#[derive(Default)]
struct SwitchState {
    touch: Touch,
    knob: Spring,
    key: Option<u64>,
}

impl<M: Clone> Widget<M, Theme, Renderer> for ToggleSwitch<M> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<SwitchState>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(SwitchState::default())
    }

    fn size(&self) -> Size<Length> {
        Size::new(Length::Fixed(Self::SIZE.width), Length::Fixed(Self::SIZE.height))
    }

    fn layout(&mut self, _tree: &mut Tree, _renderer: &Renderer, _limits: &layout::Limits) -> layout::Node {
        layout::Node::new(Self::SIZE)
    }

    fn operate(&mut self, tree: &mut Tree, layout: Layout<'_>, _renderer: &Renderer, operation: &mut dyn Operation) {
        operation.focusable(None, layout.bounds(), &mut tree.state.downcast_mut::<SwitchState>().touch);
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        _renderer: &Renderer,
        _clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, M>,
        _viewport: &Rectangle,
    ) {
        let state = tree.state.downcast_mut::<SwitchState>();
        let target = if self.on { 1.0 } else { 0.0 };
        if state.key != Some(self.key) {
            state.key = Some(self.key);
            state.knob.snap(target);
        }
        // The whole row height around the switch counts as the switch.
        let reach = layout.bounds().expand(8.0);
        if state.touch.on_event(event, cursor.is_over(reach), true, shell) {
            shell.publish(self.on_toggle.clone());
        }
        if let Event::Window(window::Event::RedrawRequested(now)) = event {
            let dt = state.touch.clock.tick(*now);
            let blending = state.touch.step(dt, true);
            if state.knob.step(target, 34.0, 0.78, dt) || blending {
                shell.request_redraw();
            } else {
                state.touch.clock.rest();
            }
        }
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        _theme: &Theme,
        _style: &renderer::Style,
        layout: Layout<'_>,
        _cursor: mouse::Cursor,
        _viewport: &Rectangle,
    ) {
        let state = tree.state.downcast_ref::<SwitchState>();
        let p = self.palette;
        let track = layout.bounds();
        // Until its first frame a new switch has no knob position of its own.
        let pos = if state.key == Some(self.key) {
            state.knob.pos
        } else if self.on {
            1.0
        } else {
            0.0
        };
        let (t, hover, press) = (pos.clamp(0.0, 1.0), state.touch.hover, state.touch.press);
        let off = mix(p.bg_surface, p.ink_1, 0.10 + 0.05 * hover);
        let on = lerp_rgb(p.green, p.green_hover, hover);
        let edge = lerp_rgb(mix(p.bg_surface, p.ink_1, 0.26 + 0.12 * hover), on, t);
        renderer.fill_quad(
            Quad {
                bounds: track,
                border: Border { color: c3(edge), width: 1.0, radius: (track.height * 0.5).into() },
                ..Quad::default()
            },
            c3(lerp_rgb(off, on, t)),
        );
        let size = track.height - 8.0;
        let wide = size + 4.0 * press;
        let travel = track.width - 8.0 - wide;
        let knob = Rectangle {
            x: track.x + 4.0 + travel * pos.clamp(-0.06, 1.06),
            y: track.y + 4.0,
            width: wide,
            height: size,
        };
        renderer.fill_quad(
            Quad {
                bounds: knob,
                border: Border { radius: (size * 0.5).into(), ..Border::default() },
                snap: false,
                ..Quad::default()
            },
            c3(lerp_rgb(lerp_rgb(p.ink_3, p.ink_1, hover), p.green_ink, t)),
        );
        if state.touch.focused {
            focus_ring(renderer, track, track.height * 0.5, c3(p.accent));
        }
    }

    fn mouse_interaction(
        &self,
        _tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        _viewport: &Rectangle,
        _renderer: &Renderer,
    ) -> mouse::Interaction {
        if cursor.is_over(layout.bounds().expand(8.0)) {
            mouse::Interaction::Pointer
        } else {
            mouse::Interaction::None
        }
    }
}

impl<'a, M: Clone + 'a> From<ToggleSwitch<M>> for Element<'a, M> {
    fn from(widget: ToggleSwitch<M>) -> Self {
        Element::new(widget)
    }
}

/// How the marker of a [`PresetRail`] is drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RailLook {
    /// Filled brand-green pill (dock, setting options).
    Solid,
    /// Tinted, outlined pill (quality presets).
    Tint,
    /// Bar under the label (settings sections).
    Underline,
}

/// One stop of a [`PresetRail`].
pub struct Stop<'a, M> {
    label: Element<'a, M>,
    hint: Option<Element<'a, M>>,
    message: M,
    badge: bool,
}

impl<'a, M> Stop<'a, M> {
    pub fn new(label: impl Into<Element<'a, M>>, message: M) -> Self {
        Self { label: label.into(), hint: None, message, badge: false }
    }

    /// A second, quieter line under the label.
    pub fn hint(mut self, hint: impl Into<Element<'a, M>>) -> Self {
        self.hint = Some(hint.into());
        self
    }

    /// Marks the stop with a dot: something waits behind it.
    pub fn badge(mut self, badge: bool) -> Self {
        self.badge = badge;
        self
    }
}

/// Pick one of a few, with a marker that slides between the stops.
///
/// `selected: None` hides the marker instead of leaving it on a stale stop:
/// a customised setup matches no preset, and the rail says so.
pub struct PresetRail<'a, M> {
    palette: Palette,
    stops: Vec<Stop<'a, M>>,
    selected: Option<usize>,
    look: RailLook,
    key: u64,
    fill: bool,
    framed: bool,
    slot_height: f32,
    slot_pad: f32,
    pad: f32,
    gap: f32,
    radius: f32,
}

impl<'a, M> PresetRail<'a, M> {
    pub fn new(palette: Palette, look: RailLook, stops: Vec<Stop<'a, M>>, selected: Option<usize>) -> Self {
        let underline = look == RailLook::Underline;
        Self {
            palette,
            stops,
            selected,
            look,
            key: 0,
            fill: false,
            framed: !underline,
            slot_height: 28.0,
            slot_pad: 12.0,
            pad: if underline { 0.0 } else { 3.0 },
            gap: 2.0,
            radius: 8.0,
        }
    }

    /// Names what the rail picks; a new key puts the marker straight in place.
    pub fn key(mut self, key: u64) -> Self {
        self.key = key;
        self
    }

    /// Spreads equal stops over the whole width.
    pub fn fill(mut self) -> Self {
        self.fill = true;
        self
    }

    pub fn slot(mut self, height: f32, pad: f32) -> Self {
        self.slot_height = height;
        self.slot_pad = pad;
        self
    }

    /// Space around the stops and corner radius of the frame.
    pub fn frame(mut self, pad: f32, radius: f32) -> Self {
        self.pad = pad;
        self.radius = radius;
        self
    }

    fn elements(&self) -> Vec<&Element<'a, M>> {
        self.stops.iter().flat_map(|s| std::iter::once(&s.label).chain(s.hint.as_ref())).collect()
    }

    fn slot_at(&self, slots: &[Rectangle], bounds: Rectangle, cursor: mouse::Cursor) -> Option<usize> {
        let at = cursor.position_in(bounds)?;
        let half = self.gap * 0.5;
        slots.iter().position(|s| at.x >= s.x - half && at.x < s.x + s.width + half)
    }
}

#[derive(Default)]
struct RailState {
    slots: Vec<Rectangle>,
    /// Marker position in stops, so a resize moves it with the layout.
    at: Spring,
    shown: f32,
    hover: Vec<f32>,
    over: Option<usize>,
    down: Option<usize>,
    focused: bool,
    key: Option<u64>,
    clock: Clock,
}

impl RailState {
    fn marker(&self) -> Option<Rectangle> {
        let last = self.slots.len().checked_sub(1)?;
        let at = self.at.pos.clamp(0.0, last as f32);
        let (i, t) = (at.floor() as usize, at.fract());
        let (a, b) = (self.slots[i], self.slots[(i + 1).min(last)]);
        Some(Rectangle { x: a.x + (b.x - a.x) * t, width: a.width + (b.width - a.width) * t, ..a })
    }
}

impl Focusable for RailState {
    fn is_focused(&self) -> bool {
        self.focused
    }
    fn focus(&mut self) {
        self.focused = true;
    }
    fn unfocus(&mut self) {
        self.focused = false;
    }
}

impl<M: Clone> Widget<M, Theme, Renderer> for PresetRail<'_, M> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<RailState>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(RailState::default())
    }

    fn children(&self) -> Vec<Tree> {
        self.elements().into_iter().map(|e| Tree::new(e)).collect()
    }

    fn diff(&self, tree: &mut Tree) {
        tree.diff_children(&self.elements());
    }

    fn size(&self) -> Size<Length> {
        Size::new(if self.fill { Length::Fill } else { Length::Shrink }, Length::Shrink)
    }

    fn layout(&mut self, tree: &mut Tree, renderer: &Renderer, limits: &layout::Limits) -> layout::Node {
        let count = self.stops.len().max(1) as f32;
        let gaps = self.gap * (count - 1.0) + self.pad * 2.0;
        let equal = self.fill.then(|| ((limits.max().width - gaps) / count).max(0.0));
        let inner = layout::Limits::new(
            Size::ZERO,
            Size::new(equal.unwrap_or(f32::INFINITY), self.slot_height),
        );

        let state = tree.state.downcast_mut::<RailState>();
        state.slots.clear();
        state.hover.resize(self.stops.len(), 0.0);
        let mut nodes = Vec::with_capacity(tree.children.len());
        let mut trees = tree.children.iter_mut();
        let mut x = self.pad;
        for stop in &mut self.stops {
            let mut lay = |e: &mut Element<'_, M>| {
                let tree = trees.next().expect("one tree per element");
                e.as_widget_mut().layout(tree, renderer, &inner)
            };
            let label = lay(&mut stop.label);
            let hint = stop.hint.as_mut().map(lay);
            let hint_size = hint.as_ref().map_or(Size::ZERO, layout::Node::size);
            let width = equal.unwrap_or(label.size().width.max(hint_size.width) + self.slot_pad * 2.0);
            let mut y = self.pad + (self.slot_height - label.size().height - hint_size.height) * 0.5;
            for node in std::iter::once(label).chain(hint) {
                let size = node.size();
                nodes.push(node.move_to(Point::new(x + (width - size.width) * 0.5, y)));
                y += size.height;
            }
            state.slots.push(Rectangle { x, y: self.pad, width, height: self.slot_height });
            x += width + self.gap;
        }
        let size = Size::new(x - self.gap + self.pad, self.slot_height + self.pad * 2.0);
        layout::Node::with_children(size, nodes)
    }

    fn operate(&mut self, tree: &mut Tree, layout: Layout<'_>, renderer: &Renderer, operation: &mut dyn Operation) {
        operation.focusable(None, layout.bounds(), tree.state.downcast_mut::<RailState>());
        operation.traverse(&mut |op| {
            let elements = self.stops.iter_mut().flat_map(|s| std::iter::once(&mut s.label).chain(s.hint.as_mut()));
            for ((element, tree), layout) in elements.zip(&mut tree.children).zip(layout.children()) {
                element.as_widget_mut().operate(tree, layout, renderer, op);
            }
        });
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        _renderer: &Renderer,
        _clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, M>,
        _viewport: &Rectangle,
    ) {
        let state = tree.state.downcast_mut::<RailState>();
        let over = self.slot_at(&state.slots, layout.bounds(), cursor);
        if over != state.over {
            state.over = over;
            shell.request_redraw();
        }
        if is_press(event) {
            if state.focused {
                state.focused = false;
                shell.request_redraw();
            }
            if over.is_some() && !shell.is_event_captured() {
                state.down = over;
                shell.capture_event();
                shell.request_redraw();
            }
        } else if is_release(event)
            && let Some(down) = state.down.take()
        {
            shell.capture_event();
            shell.request_redraw();
            if over == Some(down) {
                shell.publish(self.stops[down].message.clone());
            }
        } else if state.focused && !shell.is_event_captured() {
            let last = self.stops.len().saturating_sub(1);
            let next = match (pressed_key(event), self.selected) {
                (Some(key::Named::ArrowRight), Some(i)) => Some((i + 1).min(last)),
                (Some(key::Named::ArrowLeft), Some(i)) => Some(i.saturating_sub(1)),
                (Some(key::Named::ArrowRight | key::Named::ArrowLeft), None) => Some(0),
                _ => None,
            };
            if let Some(next) = next {
                shell.capture_event();
                if Some(next) != self.selected {
                    shell.publish(self.stops[next].message.clone());
                }
            }
        }

        if let Event::Window(window::Event::RedrawRequested(now)) = event {
            let dt = state.clock.tick(*now);
            let shown = if self.selected.is_some() { 1.0 } else { 0.0 };
            if state.key != Some(self.key) {
                state.key = Some(self.key);
                state.shown = shown;
                state.at.snap(self.selected.unwrap_or(0) as f32);
            } else if state.shown == 0.0
                && let Some(i) = self.selected
            {
                // Coming back from "none", appear in place rather than slide
                // over from wherever the marker last was.
                state.at.snap(i as f32);
            }
            let mut moving = false;
            if let Some(i) = self.selected {
                moving |= state.at.step(i as f32, 30.0, 0.88, dt);
            }
            state.shown = damp(state.shown, shown, HOVER_RATE, dt);
            moving |= state.shown != shown;
            for (i, h) in state.hover.iter_mut().enumerate() {
                let target = if state.over == Some(i) { 1.0 } else { 0.0 };
                *h = damp(*h, target, HOVER_RATE, dt);
                moving |= *h != target;
            }
            if moving {
                shell.request_redraw();
            } else {
                state.clock.rest();
            }
        }
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        theme: &Theme,
        _style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        let state = tree.state.downcast_ref::<RailState>();
        let p = self.palette;
        let bounds = layout.bounds();
        let origin = Vector::new(bounds.x, bounds.y);
        let slot_radius = (self.radius - self.pad).max(4.0);
        let round = |radius: f32| Border { radius: radius.into(), ..Border::default() };

        if self.framed {
            renderer.fill_quad(
                Quad {
                    bounds,
                    border: Border {
                        color: c3(mix(p.bg_surface, p.ink_1, 0.14)),
                        width: 1.0,
                        radius: self.radius.into(),
                    },
                    ..Quad::default()
                },
                c3(p.bg_surface),
            );
        }

        for (i, slot) in state.slots.iter().enumerate() {
            let hover = state.hover[i];
            if hover > 0.0 && self.selected != Some(i) && self.look != RailLook::Underline {
                let held = if state.down == Some(i) { 0.05 } else { 0.0 };
                renderer.fill_quad(
                    Quad { bounds: *slot + origin, border: round(slot_radius), ..Quad::default() },
                    c3(mix(p.bg_surface, p.ink_1, (0.07 + held) * hover)),
                );
            }
        }

        let first = state.key.is_none();
        let shown = if first && self.selected.is_some() { 1.0 } else { state.shown };
        let at = if first { self.selected.unwrap_or(0) as f32 } else { state.at.pos };
        let marker = if first {
            self.selected.and_then(|i| state.slots.get(i).copied())
        } else {
            state.marker()
        };
        if let Some(marker) = marker.filter(|_| shown > 0.0) {
            let pill = marker + origin;
            let fade = |c: [f32; 3]| Color { a: shown, ..c3(c) };
            let hover = self.selected.map_or(0.0, |i| state.hover[i]);
            match self.look {
                RailLook::Solid => renderer.fill_quad(
                    Quad { bounds: pill, border: round(slot_radius), ..Quad::default() },
                    fade(lerp_rgb(p.green, p.green_hover, hover)),
                ),
                RailLook::Tint => renderer.fill_quad(
                    Quad {
                        bounds: pill,
                        border: Border {
                            color: fade(mix(p.bg_surface, p.accent, 0.62 + 0.2 * hover)),
                            width: 1.0,
                            radius: slot_radius.into(),
                        },
                        ..Quad::default()
                    },
                    fade(mix(p.bg_surface, p.accent, 0.13 + 0.03 * hover)),
                ),
                RailLook::Underline => renderer.fill_quad(
                    Quad {
                        bounds: Rectangle { y: pill.y + pill.height - 2.0, height: 2.0, ..pill },
                        border: round(1.0),
                        ..Quad::default()
                    },
                    fade(p.accent),
                ),
            }
        }

        let mut parts = tree.children.iter().zip(layout.children());
        for (i, stop) in self.stops.iter().enumerate() {
            let picked = (1.0 - (at - i as f32).abs()).clamp(0.0, 1.0) * shown;
            let hover = state.hover.get(i).copied().unwrap_or(0.0);
            let (on, on_hint) = match self.look {
                RailLook::Solid => (p.green_ink, p.green_ink),
                RailLook::Tint => (p.accent, mix(p.accent, p.ink_1, 0.35)),
                RailLook::Underline => (p.ink_1, p.ink_2),
            };
            let label = lerp_rgb(lerp_rgb(p.ink_2, p.ink_1, hover), on, picked);
            let hint = lerp_rgb(lerp_rgb(p.ink_3, p.ink_2, hover), on_hint, picked);
            for (element, ink) in std::iter::once((&stop.label, label)).chain(stop.hint.as_ref().map(|h| (h, hint))) {
                if let Some((tree, layout)) = parts.next() {
                    let style = renderer::Style { text_color: c3(ink) };
                    element.as_widget().draw(tree, renderer, theme, &style, layout, cursor, viewport);
                }
            }
            if stop.badge
                && let Some(slot) = state.slots.get(i)
            {
                let ground = lerp_rgb(p.bg_surface, p.green, picked);
                renderer.fill_quad(
                    Quad {
                        bounds: Rectangle { x: slot.x + slot.width - 13.0, y: slot.y + 6.0, width: 8.0, height: 8.0 }
                            + origin,
                        border: Border { color: c3(ground), width: 1.0, radius: 4.0.into() },
                        ..Quad::default()
                    },
                    c3(p.partner),
                );
            }
        }

        if state.focused {
            focus_ring(renderer, bounds, self.radius, c3(p.accent));
        }
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        _viewport: &Rectangle,
        _renderer: &Renderer,
    ) -> mouse::Interaction {
        let state = tree.state.downcast_ref::<RailState>();
        if self.slot_at(&state.slots, layout.bounds(), cursor).is_some() {
            mouse::Interaction::Pointer
        } else {
            mouse::Interaction::None
        }
    }
}

impl<'a, M: Clone + 'a> From<PresetRail<'a, M>> for Element<'a, M> {
    fn from(widget: PresetRail<'a, M>) -> Self {
        Element::new(widget)
    }
}

/// Lets a page rise into place and out of the background when `key` changes.
///
/// Drawn as a translation plus a veil, so the layout under it is final from the
/// first frame and nothing reflows while it plays.
pub struct Reveal<'a, M> {
    content: Element<'a, M>,
    key: u64,
    veil: Color,
}

const REVEAL_SECS: f32 = 0.18;
const REVEAL_LIFT: f32 = 10.0;

pub fn reveal<'a, M>(content: impl Into<Element<'a, M>>, key: u64, veil: Color) -> Reveal<'a, M> {
    Reveal { content: content.into(), key, veil }
}

#[derive(Default)]
struct RevealState {
    key: Option<u64>,
    t: f32,
    clock: Clock,
}

impl<M> Widget<M, Theme, Renderer> for Reveal<'_, M> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<RevealState>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(RevealState::default())
    }

    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.content)]
    }

    fn diff(&self, tree: &mut Tree) {
        tree.diff_children(std::slice::from_ref(&self.content));
    }

    fn size(&self) -> Size<Length> {
        Size::new(Length::Fill, Length::Fill)
    }

    fn layout(&mut self, tree: &mut Tree, renderer: &Renderer, limits: &layout::Limits) -> layout::Node {
        let child = self.content.as_widget_mut().layout(&mut tree.children[0], renderer, limits);
        layout::Node::with_children(limits.max(), vec![child])
    }

    fn operate(&mut self, tree: &mut Tree, layout: Layout<'_>, renderer: &Renderer, operation: &mut dyn Operation) {
        operation.traverse(&mut |op| {
            if let Some(inner) = layout.children().next() {
                self.content.as_widget_mut().operate(&mut tree.children[0], inner, renderer, op);
            }
        });
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, M>,
        viewport: &Rectangle,
    ) {
        if let Event::Window(window::Event::RedrawRequested(now)) = event {
            let state = tree.state.downcast_mut::<RevealState>();
            if state.key != Some(self.key) {
                *state = RevealState { key: Some(self.key), ..RevealState::default() };
            }
            if state.t < 1.0 {
                state.t = (state.t + state.clock.tick(*now) / REVEAL_SECS).min(1.0);
                shell.request_redraw();
            }
        }
        if let Some(inner) = layout.children().next() {
            self.content.as_widget_mut().update(
                &mut tree.children[0],
                event,
                inner,
                cursor,
                renderer,
                clipboard,
                shell,
                viewport,
            );
        }
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        let Some(inner) = layout.children().next() else {
            return;
        };
        let paint = |renderer: &mut Renderer| {
            self.content.as_widget().draw(&tree.children[0], renderer, theme, style, inner, cursor, viewport);
        };
        let state = tree.state.downcast_ref::<RevealState>();
        if state.t >= 1.0 {
            return paint(renderer);
        }
        let left = (1.0 - state.t).powi(3);
        let bounds = layout.bounds();
        renderer.with_layer(bounds, |renderer| {
            renderer.with_translation(Vector::new(0.0, REVEAL_LIFT * left), paint);
        });
        renderer.with_layer(bounds, |renderer| {
            renderer.fill_quad(Quad { bounds, ..Quad::default() }, Color { a: left, ..self.veil });
        });
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &Renderer,
    ) -> mouse::Interaction {
        layout.children().next().map_or(mouse::Interaction::None, |inner| {
            self.content.as_widget().mouse_interaction(&tree.children[0], inner, cursor, viewport, renderer)
        })
    }

    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut Tree,
        layout: Layout<'b>,
        renderer: &Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'b, M, Theme, Renderer>> {
        let inner = layout.children().next()?;
        self.content.as_widget_mut().overlay(&mut tree.children[0], inner, renderer, viewport, translation)
    }
}

impl<'a, M: 'a> From<Reveal<'a, M>> for Element<'a, M> {
    fn from(widget: Reveal<'a, M>) -> Self {
        Element::new(widget)
    }
}
