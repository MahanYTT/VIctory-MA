//! Hardware-clipped, exponentially damped smooth vertical scroll widget for iced 0.14.
//!
//! Avoids fighting `iced::widget::scrollable`'s discrete wheel steps by accumulating
//! mouse-wheel / touchpad deltas into `target_y` and damping `current_y` cleanly on
//! every `window::Event::RedrawRequested` tick. Also supports draggable thumb scrolling,
//! Page Up/Down and Home/End, bringing a keyboard-focused control into view, and
//! automatic scroll reset when `reset_key` changes (e.g. switching settings tabs).

use crate::anim::{Clock, damp};
use crate::theme::{c3, mix};
use deck_core::palette::Palette;
use iced::advanced::layout::{self, Layout};
use iced::advanced::renderer::{self, Quad};
use iced::advanced::widget::operation::Focusable;
use iced::advanced::widget::{Id, Operation, Tree, Widget, tree};
use iced::advanced::Renderer as _;
use iced::advanced::{Clipboard, Shell};
use iced::keyboard::{self, key};
use iced::mouse;
use iced::window;
use iced::{Background, Border, Element, Event, Length, Point, Rectangle, Size, Vector};
use std::time::{Duration, Instant};

const WHEEL_LINE_PX: f32 = 96.0;
const DAMP_RATE: f32 = 18.0;
const THUMB_WIDTH: f32 = 5.0;
const THUMB_MARGIN_RIGHT: f32 = 2.0;
const THUMB_MIN_HEIGHT: f32 = 28.0;
const THUMB_HIT_PAD: f32 = 6.0;
/// How long the thumb stays lit after the last scroll.
const THUMB_LINGER: Duration = Duration::from_millis(650);
/// Room kept around a control scrolled into view.
const FOCUS_MARGIN: f32 = 56.0;

pub fn smooth_scroll<'a, Message>(
    content: impl Into<Element<'a, Message>>,
    palette: Palette,
    reset_key: u64,
) -> SmoothScroll<'a, Message> {
    SmoothScroll {
        content: content.into(),
        palette,
        reset_key,
        width: Length::Fill,
        height: Length::Fill,
    }
}

pub struct SmoothScroll<'a, Message> {
    content: Element<'a, Message>,
    palette: Palette,
    reset_key: u64,
    width: Length,
    height: Length,
}

impl<'a, Message> SmoothScroll<'a, Message> {
    pub fn width(mut self, width: impl Into<Length>) -> Self {
        self.width = width.into();
        self
    }

    pub fn height(mut self, height: impl Into<Length>) -> Self {
        self.height = height.into();
        self
    }
}

#[derive(Default)]
struct State {
    current_y: f32,
    target_y: f32,
    last_max_scroll: f32,
    clock: Clock,
    last_scrolled: Option<Instant>,
    grabbed_at: Option<f32>,
    thumb_hover: bool,
    container_hover: bool,
    thumb_mix: f32,
    last_reset_key: Option<u64>,
}

impl State {
    fn sync_reset_key(&mut self, key: u64) {
        if let Some(prev) = self.last_reset_key {
            if prev != key {
                self.current_y = 0.0;
                self.target_y = 0.0;
                self.grabbed_at = None;
                self.last_scrolled = None;
                self.last_reset_key = Some(key);
            }
        } else {
            self.last_reset_key = Some(key);
        }
    }

    /// Glides so that `top..bottom` (content coordinates) is on screen.
    fn bring_into_view(&mut self, top: f32, bottom: f32, height: f32) {
        let (first, last) = (bottom + FOCUS_MARGIN - height, top - FOCUS_MARGIN);
        self.target_y = self.target_y.max(first).min(last.max(0.0)).clamp(0.0, self.last_max_scroll);
    }

    fn clamp_to(&mut self, max_scroll: f32) {
        self.last_max_scroll = max_scroll;
        self.target_y = self.target_y.clamp(0.0, max_scroll);
        self.current_y = self.current_y.clamp(0.0, max_scroll);
    }

    fn thumb_rect(
        &self,
        bounds: Rectangle,
        content_height: f32,
    ) -> Option<(Rectangle, Rectangle, f32)> {
        let max_scroll = (content_height - bounds.height).max(0.0);
        if max_scroll <= 0.5 || bounds.height <= 4.0 {
            return None;
        }
        let pad_v = 4.0;
        let track_h = (bounds.height - pad_v * 2.0).max(1.0);
        let track = Rectangle {
            x: bounds.x + bounds.width - THUMB_WIDTH - THUMB_MARGIN_RIGHT,
            y: bounds.y + pad_v,
            width: THUMB_WIDTH,
            height: track_h,
        };
        let ratio = (bounds.height / content_height).clamp(0.0, 1.0);
        let thumb_h = (track_h * ratio).clamp(THUMB_MIN_HEIGHT.min(track_h), track_h);
        let travel = (track_h - thumb_h).max(0.0);
        let frac = (self.current_y / max_scroll).clamp(0.0, 1.0);
        let thumb = Rectangle {
            x: track.x,
            y: track.y + travel * frac,
            width: THUMB_WIDTH,
            height: thumb_h,
        };
        Some((track, thumb, max_scroll))
    }

    fn hit_rect(track: Rectangle) -> Rectangle {
        Rectangle {
            x: track.x - THUMB_HIT_PAD,
            y: track.y,
            width: track.width + THUMB_HIT_PAD + THUMB_MARGIN_RIGHT,
            height: track.height,
        }
    }
}

/// Finds the focused control among the ones an operation has just visited.
struct FindFocused(Option<Rectangle>);

impl Operation for FindFocused {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        operate(self);
    }

    fn focusable(&mut self, _id: Option<&Id>, bounds: Rectangle, state: &mut dyn Focusable) {
        if state.is_focused() {
            self.0 = Some(bounds);
        }
    }
}

impl iced::advanced::widget::operation::Scrollable for State {
    fn snap_to(
        &mut self,
        offset: iced::advanced::widget::operation::scrollable::RelativeOffset<Option<f32>>,
    ) {
        if let Some(y) = offset.y {
            let next = (self.last_max_scroll * y.clamp(0.0, 1.0)).clamp(0.0, self.last_max_scroll);
            self.target_y = next;
            self.current_y = next;
        }
    }

    fn scroll_to(
        &mut self,
        offset: iced::advanced::widget::operation::scrollable::AbsoluteOffset<Option<f32>>,
    ) {
        if let Some(y) = offset.y {
            let next = y.clamp(0.0, self.last_max_scroll);
            self.target_y = next;
            self.current_y = next;
        }
    }

    fn scroll_by(
        &mut self,
        offset: iced::advanced::widget::operation::scrollable::AbsoluteOffset,
        bounds: Rectangle,
        content_bounds: Rectangle,
    ) {
        let max_scroll = (content_bounds.height - bounds.height).max(0.0);
        self.last_max_scroll = max_scroll;
        let next = (self.target_y + offset.y).clamp(0.0, max_scroll);
        self.target_y = next;
        self.current_y = next;
    }
}

impl<Message> Widget<Message, iced::Theme, iced::Renderer> for SmoothScroll<'_, Message> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<State>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(State::default())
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

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &iced::Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let state = tree.state.downcast_mut::<State>();
        state.sync_reset_key(self.reset_key);

        let max_size = limits.max();
        let min_size = limits.min();
        let child_limits = layout::Limits::new(
            Size::new(min_size.width, 0.0),
            Size::new(max_size.width, f32::INFINITY),
        );
        let child_node = self
            .content
            .as_widget_mut()
            .layout(&mut tree.children[0], renderer, &child_limits);
        let self_size = limits.resolve(self.width, self.height, child_node.size());
        let max_scroll = (child_node.size().height - self_size.height).max(0.0);
        state.clamp_to(max_scroll);

        layout::Node::with_children(self_size, vec![child_node])
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &iced::Renderer,
        operation: &mut dyn Operation,
    ) {
        let state = tree.state.downcast_mut::<State>();
        let bounds = layout.bounds();
        let content_layout = layout.children().next().unwrap();
        let content_bounds = content_layout.bounds();
        let max_scroll = (content_bounds.height - bounds.height).max(0.0);
        state.clamp_to(max_scroll);
        let translation = Vector::new(0.0, state.current_y);

        operation.scrollable(None, bounds, content_bounds, translation, state);

        operation.traverse(&mut |op| {
            self.content.as_widget_mut().operate(
                &mut tree.children[0],
                content_layout,
                renderer,
                op,
            );
        });

        // Tabbing may have moved the focus to a control outside the viewport.
        let mut focused = FindFocused(None);
        self.content.as_widget_mut().operate(&mut tree.children[0], content_layout, renderer, &mut focused);
        if let Some(at) = focused.0 {
            state.bring_into_view(at.y - bounds.y, at.y + at.height - bounds.y, bounds.height);
        }
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &iced::Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        _viewport: &Rectangle,
    ) {
        let state = tree.state.downcast_mut::<State>();
        state.sync_reset_key(self.reset_key);

        let bounds = layout.bounds();
        let content_layout = layout.children().next().unwrap();
        let content_bounds = content_layout.bounds();
        let max_scroll = (content_bounds.height - bounds.height).max(0.0);
        state.clamp_to(max_scroll);

        let cursor_pos = cursor.position_over(bounds);
        let was_hovered = (state.container_hover, state.thumb_hover);
        state.container_hover = cursor_pos.is_some();
        let thumb_info = state.thumb_rect(bounds, content_bounds.height);
        let hit_bar = thumb_info
            .map(|(track, _, _)| State::hit_rect(track))
            .is_some_and(|hr| cursor.position_over(hr).is_some());
        state.thumb_hover = hit_bar;
        if was_hovered != (state.container_hover, state.thumb_hover) {
            shell.request_redraw();
        }

        // Handle scrollbar drag & release before forwarding to children.
        match event {
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)) => {
                if let Some((track, thumb, max_s)) = thumb_info
                    && let Some(pos) = cursor.position_over(State::hit_rect(track))
                {
                    if pos.y >= thumb.y && pos.y <= thumb.y + thumb.height {
                        state.grabbed_at = Some(pos.y - thumb.y);
                    } else {
                        let travel = (track.height - thumb.height).max(1.0);
                        let frac = ((pos.y - track.y - thumb.height * 0.5) / travel).clamp(0.0, 1.0);
                        state.target_y = frac * max_s;
                        state.last_scrolled = Some(Instant::now());
                        state.grabbed_at = Some(thumb.height * 0.5);
                    }
                    shell.capture_event();
                    shell.request_redraw();
                    return;
                }
            }
            Event::Mouse(mouse::Event::CursorMoved { .. }) => {
                if let Some(grab_off) = state.grabbed_at
                    && let Some((track, thumb, max_s)) = thumb_info
                    && let Some(pos) = cursor.position()
                {
                    let travel = (track.height - thumb.height).max(1.0);
                    let frac = ((pos.y - grab_off - track.y) / travel).clamp(0.0, 1.0);
                    let next = frac * max_s;
                    state.target_y = next;
                    state.current_y = next;
                    state.last_scrolled = Some(Instant::now());
                    shell.capture_event();
                    shell.request_redraw();
                    return;
                }
            }
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left))
                if state.grabbed_at.take().is_some() =>
            {
                shell.capture_event();
                shell.request_redraw();
                return;
            }
            _ => {}
        }

        // Exponentially damp scroll offset and thumb glow on every redraw tick.
        if let Event::Window(window::Event::RedrawRequested(now)) = event {
            let dt = state.clock.tick(*now);
            let left = state.target_y - state.current_y;
            state.current_y = if left.abs() > 0.3 {
                (state.current_y + left * (1.0 - (-DAMP_RATE * dt).exp())).clamp(0.0, max_scroll)
            } else {
                state.target_y
            };

            let lit_until = state.last_scrolled.map(|t| t + THUMB_LINGER).filter(|t| t > now);
            let glow = if state.grabbed_at.is_some() || state.thumb_hover {
                1.0
            } else if lit_until.is_some() {
                0.55
            } else if state.container_hover {
                0.22
            } else {
                0.0
            };
            state.thumb_mix = damp(state.thumb_mix, glow, 12.0, dt);

            if state.current_y != state.target_y || state.thumb_mix != glow {
                shell.request_redraw();
            } else {
                state.clock.rest();
                // One more frame when the thumb is due to dim; none until then.
                if let Some(at) = lit_until {
                    shell.request_redraw_at(at);
                }
            }
        }

        // Forward events to child with offset cursor & viewport.
        let offset = Vector::new(0.0, state.current_y);
        let child_cursor = match cursor_pos {
            Some(pos) if !hit_bar => mouse::Cursor::Available(pos + offset),
            _ => cursor.levitate() + offset,
        };
        let child_viewport = Rectangle {
            x: bounds.x,
            y: bounds.y + state.current_y,
            width: bounds.width,
            height: bounds.height,
        };

        self.content.as_widget_mut().update(
            &mut tree.children[0],
            event,
            content_layout,
            child_cursor,
            renderer,
            clipboard,
            shell,
            &child_viewport,
        );

        if !shell.is_event_captured()
            && cursor_pos.is_some()
            && max_scroll > 0.5
            && let Event::Keyboard(keyboard::Event::KeyPressed { key: keyboard::Key::Named(named), .. }) = event
        {
            let page = bounds.height * 0.85;
            let target = match named {
                key::Named::PageDown => state.target_y + page,
                key::Named::PageUp => state.target_y - page,
                key::Named::Home => 0.0,
                key::Named::End => max_scroll,
                _ => state.target_y,
            }
            .clamp(0.0, max_scroll);
            if target != state.target_y {
                state.target_y = target;
                state.last_scrolled = Some(Instant::now());
                shell.capture_event();
                shell.request_redraw();
            }
        }

        // Handle smooth wheel scrolling if child didn't consume it.
        if !shell.is_event_captured()
            && let Event::Mouse(mouse::Event::WheelScrolled { delta }) = event
            && cursor_pos.is_some()
            && max_scroll > 0.5
        {
            let dy = match *delta {
                mouse::ScrollDelta::Lines { y, .. } => -y * WHEEL_LINE_PX,
                mouse::ScrollDelta::Pixels { y, .. } => -y,
            };
            if dy.abs() > 0.001 {
                let next = (state.target_y + dy).clamp(0.0, max_scroll);
                if (next - state.target_y).abs() > 0.01 || (state.target_y - state.current_y).abs() > 0.2 {
                    state.target_y = next;
                    state.last_scrolled = Some(Instant::now());
                    shell.capture_event();
                    shell.request_redraw();
                }
            }
        }
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut iced::Renderer,
        theme: &iced::Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        let state = tree.state.downcast_ref::<State>();
        let bounds = layout.bounds();
        let Some(visible_bounds) = bounds.intersection(viewport) else {
            return;
        };

        let content_layout = layout.children().next().unwrap();
        let content_bounds = content_layout.bounds();
        let offset = Vector::new(0.0, state.current_y);

        let hit_bar = state
            .thumb_rect(bounds, content_bounds.height)
            .map(|(track, _, _)| State::hit_rect(track))
            .is_some_and(|hr| cursor.position_over(hr).is_some());

        let child_cursor = match cursor.position_over(bounds) {
            Some(pos) if !hit_bar => mouse::Cursor::Available(pos + offset),
            _ => cursor.levitate() + offset,
        };
        let child_viewport = Rectangle {
            x: visible_bounds.x,
            y: visible_bounds.y + state.current_y,
            width: visible_bounds.width,
            height: visible_bounds.height,
        };

        renderer.with_layer(visible_bounds, |renderer| {
            renderer.with_translation(Vector::new(0.0, -state.current_y), |renderer| {
                self.content.as_widget().draw(
                    &tree.children[0],
                    renderer,
                    theme,
                    style,
                    content_layout,
                    child_cursor,
                    &child_viewport,
                );
            });
        });

        if let Some((_, thumb, _)) = state.thumb_rect(bounds, content_bounds.height) {
            let p = self.palette;
            let idle = mix(p.bg_canvas, p.ink_1, 0.18 + state.thumb_mix * 0.20);
            let thumb_col = c3(if state.grabbed_at.is_some() {
                p.accent
            } else {
                crate::anim::lerp_rgb(idle, p.accent, (state.thumb_mix - 0.35) * 0.9)
            });
            renderer.with_layer(visible_bounds, |renderer| {
                renderer.fill_quad(
                    Quad {
                        bounds: thumb,
                        border: Border {
                            radius: (THUMB_WIDTH * 0.5).into(),
                            ..Default::default()
                        },
                        ..Quad::default()
                    },
                    Background::Color(thumb_col),
                );
            });
        }
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &iced::Renderer,
    ) -> mouse::Interaction {
        let state = tree.state.downcast_ref::<State>();
        if state.grabbed_at.is_some() {
            return mouse::Interaction::Grabbing;
        }
        let bounds = layout.bounds();
        let content_layout = layout.children().next().unwrap();
        let content_bounds = content_layout.bounds();
        let hit_bar = state
            .thumb_rect(bounds, content_bounds.height)
            .map(|(track, _, _)| State::hit_rect(track))
            .is_some_and(|hr| cursor.position_over(hr).is_some());
        if hit_bar {
            return mouse::Interaction::Pointer;
        }
        let offset = Vector::new(0.0, state.current_y);
        let child_cursor = match cursor.position_over(bounds) {
            Some(pos) => mouse::Cursor::Available(pos + offset),
            None => cursor.levitate() + offset,
        };
        let child_viewport = Rectangle {
            x: viewport.x,
            y: viewport.y + state.current_y,
            width: viewport.width,
            height: viewport.height,
        };
        self.content.as_widget().mouse_interaction(
            &tree.children[0],
            content_layout,
            child_cursor,
            &child_viewport,
            renderer,
        )
    }

    fn overlay<'a>(
        &'a mut self,
        tree: &'a mut Tree,
        layout: Layout<'a>,
        renderer: &iced::Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<iced::advanced::overlay::Element<'a, Message, iced::Theme, iced::Renderer>> {
        let state = tree.state.downcast_ref::<State>();
        let content_layout = layout.children().next().unwrap();
        let offset = Point::new(0.0, state.current_y);
        let child_viewport = Rectangle {
            x: viewport.x,
            y: viewport.y + offset.y,
            width: viewport.width,
            height: viewport.height,
        };
        self.content.as_widget_mut().overlay(
            &mut tree.children[0],
            content_layout,
            renderer,
            &child_viewport,
            translation - Vector::new(0.0, offset.y),
        )
    }
}

impl<'a, Message: 'a> From<SmoothScroll<'a, Message>> for Element<'a, Message> {
    fn from(scroll: SmoothScroll<'a, Message>) -> Self {
        Element::new(scroll)
    }
}
