use std::time::{Duration, Instant};

use glam::Vec2;
use iced::keyboard::{self, Modifiers};
use iced::mouse;
use iced::widget::canvas::{self, Canvas, Event, Frame, Geometry, Path};
use iced::widget::image::{FilterMethod, Handle};
use iced::{Color, Element, Length, Point, Rectangle, Renderer, Theme};

use crate::canvas::widget::{classify_wheel_gesture, WheelGesture};
use crate::io::settings::CanvasInputMode;
use crate::viewer::viewport::{Viewport, ZoomMode, MAX_ZOOM, MIN_ZOOM};

const DOUBLE_CLICK_MAX_GAP: Duration = Duration::from_millis(300);
const DOUBLE_CLICK_MAX_DIST: f32 = 6.0;

/// События интерактивного GPU-вьюпорта для родительского `RefLoupeApp`.
#[derive(Debug, Clone)]
pub enum ViewerQuadEvent {
    WheelZoom {
        cursor_local: Vec2,
        steps: f32,
        viewport_size: Vec2,
    },
    Pan {
        delta: Vec2,
        viewport_size: Vec2,
    },
    DoubleClick {
        viewport_size: Vec2,
    },
}

/// Внутреннее состояние мыши/тачпада вьюпорта (перетаскивание, модификаторы и двойной клик).
#[derive(Debug, Default)]
pub struct QuadInteraction {
    dragging: bool,
    last_cursor: Point,
    modifiers: Modifiers,
    last_left_click: Option<(Instant, Point)>,
}

/// Виджет аппаратной отрисовки текущего кадра с зумом в точку курсора, поддержкой тачпада и режима «Рука».
pub struct GpuImageQuad<'a, Message> {
    handle: &'a Handle,
    image_size: Vec2,
    viewport: &'a Viewport,
    input_mode: CanvasInputMode,
    hand_pan_active: bool,
    on_event_map: fn(ViewerQuadEvent) -> Message,
}

impl<'a, Message: 'a> GpuImageQuad<'a, Message> {
    pub fn view(
        handle: &'a Handle,
        image_size: Vec2,
        viewport: &'a Viewport,
        input_mode: CanvasInputMode,
        hand_pan_active: bool,
        on_event_map: fn(ViewerQuadEvent) -> Message,
    ) -> Element<'a, Message> {
        Canvas::new(Self {
            handle,
            image_size,
            viewport,
            input_mode,
            hand_pan_active,
            on_event_map,
        })
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
    }

    fn effective_dest_rect(&self, bounds: Rectangle) -> Rectangle {
        if self.viewport.mode == ZoomMode::FitToWindow {
            let vp = Vec2::new(bounds.width.max(1.0), bounds.height.max(1.0));
            let img = self.image_size.max(Vec2::ONE);
            let scale = (vp.x / img.x).min(vp.y / img.y).clamp(MIN_ZOOM, MAX_ZOOM);
            let size = img * scale;
            let offset = (vp - size) * 0.5;
            Rectangle {
                x: offset.x,
                y: offset.y,
                width: size.x,
                height: size.y,
            }
        } else {
            let (x, y, width, height) = self.viewport.destination_rect(Vec2::ZERO);
            Rectangle {
                x,
                y,
                width,
                height,
            }
        }
    }

    fn can_pan_with_left_button(&self, bounds: Rectangle) -> bool {
        if self.hand_pan_active || self.viewport.mode == ZoomMode::Manual {
            return true;
        }
        let rect = self.effective_dest_rect(bounds);
        rect.width > bounds.width + 1.0 || rect.height > bounds.height + 1.0
    }
}

impl<'a, Message> canvas::Program<Message> for GpuImageQuad<'a, Message> {
    type State = QuadInteraction;

    fn update(
        &self,
        state: &mut Self::State,
        event: Event,
        bounds: Rectangle,
        cursor: mouse::Cursor,
    ) -> (canvas::event::Status, Option<Message>) {
        let vp_size = Vec2::new(bounds.width, bounds.height);

        match event {
            Event::Keyboard(keyboard::Event::ModifiersChanged(mods)) => {
                state.modifiers = mods;
                (canvas::event::Status::Ignored, None)
            }

            Event::Mouse(mouse_event) => match mouse_event {
                mouse::Event::WheelScrolled { delta } => {
                    let Some(pos) = cursor.position_in(bounds) else {
                        return (canvas::event::Status::Ignored, None);
                    };
                    match classify_wheel_gesture(delta, state.modifiers, self.input_mode) {
                        WheelGesture::Ignore => (canvas::event::Status::Ignored, None),
                        WheelGesture::Zoom { steps } => {
                            let msg = (self.on_event_map)(ViewerQuadEvent::WheelZoom {
                                cursor_local: Vec2::new(pos.x, pos.y),
                                steps,
                                viewport_size: vp_size,
                            });
                            (canvas::event::Status::Captured, Some(msg))
                        }
                        WheelGesture::Pan { delta_screen } => {
                            let msg = (self.on_event_map)(ViewerQuadEvent::Pan {
                                delta: delta_screen,
                                viewport_size: vp_size,
                            });
                            (canvas::event::Status::Captured, Some(msg))
                        }
                    }
                }

                mouse::Event::ButtonPressed(mouse::Button::Middle | mouse::Button::Right) => {
                    if let Some(pos) = cursor.position_in(bounds) {
                        state.dragging = true;
                        state.last_cursor = pos;
                        return (canvas::event::Status::Captured, None);
                    }
                    (canvas::event::Status::Ignored, None)
                }

                mouse::Event::ButtonPressed(mouse::Button::Left) => {
                    let Some(pos) = cursor.position_in(bounds) else {
                        return (canvas::event::Status::Ignored, None);
                    };

                    if self.hand_pan_active {
                        state.dragging = true;
                        state.last_cursor = pos;
                        return (canvas::event::Status::Captured, None);
                    }

                    let now = Instant::now();
                    if let Some((prev_time, prev_pos)) = state.last_left_click.take() {
                        let dist = Vec2::new(pos.x - prev_pos.x, pos.y - prev_pos.y).length();
                        if now.saturating_duration_since(prev_time) <= DOUBLE_CLICK_MAX_GAP
                            && dist <= DOUBLE_CLICK_MAX_DIST
                        {
                            state.dragging = false;
                            let msg = (self.on_event_map)(ViewerQuadEvent::DoubleClick {
                                viewport_size: vp_size,
                            });
                            return (canvas::event::Status::Captured, Some(msg));
                        }
                    }

                    state.last_left_click = Some((now, pos));

                    if self.can_pan_with_left_button(bounds) {
                        state.dragging = true;
                        state.last_cursor = pos;
                        return (canvas::event::Status::Captured, None);
                    }

                    (canvas::event::Status::Ignored, None)
                }

                mouse::Event::ButtonReleased(
                    mouse::Button::Left | mouse::Button::Middle | mouse::Button::Right,
                ) => {
                    if state.dragging {
                        state.dragging = false;
                        return (canvas::event::Status::Captured, None);
                    }
                    (canvas::event::Status::Ignored, None)
                }

                mouse::Event::CursorMoved { .. } => {
                    if !state.dragging {
                        return (canvas::event::Status::Ignored, None);
                    }
                    let Some(pos) = cursor.position_in(bounds) else {
                        return (canvas::event::Status::Ignored, None);
                    };
                    let delta = Vec2::new(pos.x - state.last_cursor.x, pos.y - state.last_cursor.y);
                    state.last_cursor = pos;

                    if delta.length_squared() < 0.01 {
                        return (canvas::event::Status::Captured, None);
                    }

                    let msg = (self.on_event_map)(ViewerQuadEvent::Pan {
                        delta,
                        viewport_size: vp_size,
                    });
                    (canvas::event::Status::Captured, Some(msg))
                }

                _ => (canvas::event::Status::Ignored, None),
            },
            _ => (canvas::event::Status::Ignored, None),
        }
    }

    fn draw(
        &self,
        _state: &Self::State,
        renderer: &Renderer,
        theme: &Theme,
        bounds: Rectangle,
        _cursor: mouse::Cursor,
    ) -> Vec<Geometry> {
        let mut frame = Frame::new(renderer, bounds.size());
        let dest = self.effective_dest_rect(bounds);

        let backdrop = Path::rectangle(
            Point::new(dest.x, dest.y),
            iced::Size::new(dest.width, dest.height),
        );
        let bg_tint = if crate::ui::theme::is_light_theme(theme) {
            Color::from_rgba8(0xE4, 0xE7, 0xEE, 0.72)
        } else {
            Color::from_rgba8(0x1E, 0x1E, 0x22, 0.65)
        };
        frame.fill(&backdrop, bg_tint);

        let filter = if self.viewport.prefers_nearest_sampling() {
            FilterMethod::Nearest
        } else {
            FilterMethod::Linear
        };

        let gpu_image = canvas::Image::new(self.handle.clone()).filter_method(filter);
        frame.draw_image(dest, gpu_image);

        vec![frame.into_geometry()]
    }

    fn mouse_interaction(
        &self,
        state: &Self::State,
        bounds: Rectangle,
        cursor: mouse::Cursor,
    ) -> mouse::Interaction {
        if state.dragging {
            mouse::Interaction::Grabbing
        } else if cursor.is_over(bounds) && self.can_pan_with_left_button(bounds) {
            mouse::Interaction::Grab
        } else {
            mouse::Interaction::Idle
        }
    }
}
