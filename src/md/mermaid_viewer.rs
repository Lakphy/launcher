//! A native fullscreen window for an already-rendered Mermaid diagram.

use std::sync::Arc;

use gpui::{
    App, Bounds, Context, CursorStyle, FocusHandle, IntoElement, KeyDownEvent, MouseButton, Pixels,
    Point, Render, RenderImage, Task, TitlebarOptions, Window, WindowBounds, WindowOptions, canvas,
    div, prelude::*, px, size,
};

use super::mermaid::Rendered;
use crate::theme::Theme;
use crate::ui::button::{ButtonSize, ButtonVariant, button};
use crate::ui::tokens;

pub(super) fn open(diagram: Arc<Rendered>, parent: &mut Window, cx: &mut App) {
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Fullscreen(parent.bounds())),
        display_id: parent.display(cx).map(|display| display.id()),
        app_id: Some(crate::identity::APP_ID.to_owned()),
        titlebar: Some(TitlebarOptions {
            title: Some("Mermaid".into()),
            ..Default::default()
        }),
        ..Default::default()
    };
    let opened = cx.open_window(options, move |window, cx| {
        cx.new(|cx| DiagramViewer::new(diagram, window, cx))
    });
    cx.spawn(async move |_| {
        if let Err(error) = opened.await {
            launcher_diagnostics::failed("mermaid.open_window_failed", error.root_cause());
        }
    })
    .detach();
}

struct DiagramViewer {
    diagram: Arc<Rendered>,
    detail: Option<Arc<RenderImage>>,
    _refine: Task<()>,
    focus: FocusHandle,
    transform: ViewTransform,
    drag: Option<Point<Pixels>>,
}

#[derive(Clone, Copy)]
struct ViewTransform {
    /// Magnification relative to fitting the entire diagram in the window.
    zoom: f32,
    offset: Point<Pixels>,
}

impl Default for ViewTransform {
    fn default() -> Self {
        Self {
            zoom: 1.0,
            offset: Point::default(),
        }
    }
}

impl ViewTransform {
    fn image_bounds(self, viewport: Bounds<Pixels>, diagram: &Rendered) -> Bounds<Pixels> {
        let fit = ((f32::from(viewport.size.width) - 48.0).max(1.0) / diagram.width)
            .min((f32::from(viewport.size.height) - 80.0).max(1.0) / diagram.height);
        let image_size = size(
            px(diagram.width * fit * self.zoom),
            px(diagram.height * fit * self.zoom),
        );
        Bounds::centered_at(viewport.center() + self.offset, image_size)
    }

    /// Keep the point under the fingers or cursor fixed as the scale changes.
    fn zoom_at(&mut self, factor: f32, anchor_from_center: Point<Pixels>) {
        let next = (self.zoom * factor).clamp(0.125, 16.0);
        self.offset += (anchor_from_center - self.offset) * (1.0 - next / self.zoom);
        self.zoom = next;
    }
}

impl DiagramViewer {
    fn new(diagram: Arc<Rendered>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        let source = diagram.clone();
        let refine = cx
            .background_executor()
            .spawn(async move { source.preview_image() });
        let refine = cx.spawn(async move |viewer, cx| {
            if let Some(image) = refine.await {
                let _ = viewer.update(cx, |viewer, cx| {
                    viewer.detail = Some(image);
                    cx.notify();
                });
            }
        });
        cx.on_release(|viewer, cx| {
            if let Some(image) = viewer.detail.take() {
                cx.defer(move |cx| cx.drop_image(image, None));
            }
        })
        .detach();
        Self {
            diagram,
            detail: None,
            _refine: refine,
            focus,
            transform: ViewTransform::default(),
            drag: None,
        }
    }

    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let modifiers = event.keystroke.modifiers;
        if modifiers.platform || modifiers.control || modifiers.alt {
            return;
        }
        match event.keystroke.key.as_str() {
            "escape" => window.remove_window(),
            "tab" if modifiers.shift => window.focus_prev(cx),
            "tab" => window.focus_next(cx),
            "+" | "=" => self.transform.zoom_at(1.25, Point::default()),
            "-" => self.transform.zoom_at(0.8, Point::default()),
            "0" | "home" => self.transform = ViewTransform::default(),
            "left" => self.transform.offset.x += px(48.0),
            "right" => self.transform.offset.x -= px(48.0),
            "up" => self.transform.offset.y += px(48.0),
            "down" => self.transform.offset.y -= px(48.0),
            _ => return,
        }
        cx.stop_propagation();
        cx.notify();
    }

    fn zoom_at_pointer(&mut self, factor: f32, position: Point<Pixels>, window: &Window) {
        let viewport = Bounds::new(Point::default(), window.viewport_size());
        self.transform.zoom_at(factor, position - viewport.center());
    }
}

impl Render for DiagramViewer {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::current(cx);
        let diagram = self.diagram.clone();
        let image = self.detail.clone().unwrap_or_else(|| diagram.image.clone());
        let transform = self.transform;
        let surface = div()
            .id("mermaid-viewport")
            .absolute()
            .inset_0()
            .overflow_hidden()
            .cursor(if self.drag.is_some() {
                CursorStyle::ClosedHand
            } else {
                CursorStyle::OpenHand
            })
            .on_pinch(cx.listener(|viewer, event: &gpui::PinchEvent, window, cx| {
                viewer.zoom_at_pointer(1.0 + event.delta, event.position, window);
                cx.notify();
            }))
            .on_scroll(
                cx.listener(|viewer, event: &gpui::ScrollEvent, window, cx| {
                    let delta = event.delta.pixel_delta(px(16.0));
                    if !event.delta.precise() || event.modifiers.platform || event.modifiers.control
                    {
                        viewer.zoom_at_pointer(
                            (f32::from(delta.y) * 0.01).exp(),
                            event.position,
                            window,
                        );
                    } else {
                        viewer.transform.offset += delta;
                    }
                    cx.notify();
                }),
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|viewer, event: &gpui::MouseDownEvent, window, cx| {
                    window.focus(&viewer.focus, cx);
                    if event.click_count == 2 {
                        viewer.transform = ViewTransform::default();
                    }
                    viewer.drag = Some(event.position);
                    cx.notify();
                }),
            )
            .on_mouse_move(cx.listener(|viewer, event: &gpui::MouseMoveEvent, _, cx| {
                if let Some(last) = viewer.drag {
                    if event.pressed_button == Some(MouseButton::Left) {
                        viewer.transform.offset += event.position - last;
                        viewer.drag = Some(event.position);
                    } else {
                        viewer.drag = None;
                    }
                    cx.notify();
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|viewer, _, _, cx| {
                    viewer.drag = None;
                    cx.notify();
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|viewer, _, _, cx| {
                    if viewer.drag.take().is_some() {
                        cx.notify();
                    }
                }),
            )
            .child(
                canvas(
                    |_, _, _| (),
                    move |bounds, _, window, _| {
                        let destination = transform.image_bounds(bounds, &diagram);
                        let _ = window.paint_image(
                            bounds,
                            destination,
                            Default::default(),
                            image,
                            0,
                            false,
                        );
                    },
                )
                .size_full(),
            );

        let control = |id, label: gpui::SharedString| {
            button(id, ButtonVariant::Ghost, ButtonSize::Md, false, &theme)
                .role(gpui::Role::Button)
                .accessibility_label(label)
        };
        let toolbar = div()
            .absolute()
            .top(px(10.0))
            .right(px(12.0))
            .occlude()
            .flex()
            .items_center()
            .bg(theme.raised)
            .rounded(tokens::radius::md())
            .child(
                control("mermaid-zoom-out", tr!("mermaid.zoom_out").into())
                    .child("−")
                    .on_click(cx.listener(|viewer, _, _, cx| {
                        viewer.transform.zoom_at(0.8, Point::default());
                        cx.notify();
                    })),
            )
            .child(
                control("mermaid-fit", tr!("mermaid.fit").into())
                    .child(tr!("mermaid.fit"))
                    .on_click(cx.listener(|viewer, _, _, cx| {
                        viewer.transform = ViewTransform::default();
                        cx.notify();
                    })),
            )
            .child(
                control("mermaid-zoom-in", tr!("mermaid.zoom_in").into())
                    .child("+")
                    .on_click(cx.listener(|viewer, _, _, cx| {
                        viewer.transform.zoom_at(1.25, Point::default());
                        cx.notify();
                    })),
            )
            .child(
                control("mermaid-close", tr!("common.close").into())
                    .child(tr!("common.close"))
                    .on_click(|_, window, _| window.remove_window()),
            );
        div()
            .id("mermaid-viewer")
            .font(crate::assets::sans_font())
            .relative()
            .size_full()
            .bg(theme.canvas)
            .track_focus(&self.focus)
            .tab_group()
            .tab_stop(false)
            .on_action(|_: &crate::CloseWindow, window, _| window.remove_window())
            .on_key_down(cx.listener(Self::key_down))
            .child(surface)
            .child(toolbar)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::md::render::{Ctx, MarkdownView, Metrics, Palette, TranscriptSelection, markdown};
    use gpui::{
        Modifiers, PinchEvent, ScrollDelta, ScrollEvent, TestAppContext, VisualTestContext, point,
    };

    #[gpui::test]
    fn open_from_transcript_zoom_pan_and_close(cx: &mut TestAppContext) {
        struct Transcript(MarkdownView);

        impl Render for Transcript {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let palette = Palette::from_theme(&Theme::dark());
                let ctx = Ctx::new(
                    "diagram-test",
                    &palette,
                    Metrics::BODY,
                    TranscriptSelection::default(),
                );
                div().w(px(600.0)).children(markdown(&self.0, &ctx))
            }
        }

        cx.update(gpui_component::init);
        let (_, transcript) = cx.add_window_view(|_, _| {
            let mut markdown = MarkdownView::new();
            markdown.set_text("```mermaid\nflowchart LR\n A --> B\n```", false);
            Transcript(markdown)
        });
        let diagram = transcript
            .debug_bounds("mermaid-diagram")
            .expect("rendered diagram");
        assert!(diagram.size.height > px(10.0));
        transcript.simulate_click(diagram.center(), Modifiers::none());
        let handle = transcript
            .windows()
            .into_iter()
            .find(|w| w.downcast::<DiagramViewer>().is_some())
            .expect("click opens the viewer");
        let mut preview = VisualTestContext::from_window(handle, transcript);
        assert!(preview.update(|window, _| window.is_fullscreen()));
        let viewer = handle
            .downcast::<DiagramViewer>()
            .unwrap()
            .root(&mut preview)
            .unwrap();
        let center = preview
            .update(|window, _| Bounds::new(Point::default(), window.viewport_size()).center());
        let anchor = center + point(px(30.0), px(10.0));
        preview.simulate_event(PinchEvent {
            position: anchor,
            delta: 0.5,
            ..Default::default()
        });
        viewer.read_with(&preview, |viewer, _| {
            assert_eq!(viewer.transform.zoom, 1.5);
            assert_eq!(viewer.transform.offset, point(px(-15.0), px(-5.0)));
        });
        preview.simulate_event(ScrollEvent {
            position: center,
            delta: ScrollDelta::Pixels(point(px(25.0), px(-40.0))),
            ..Default::default()
        });
        preview.simulate_mouse_down(center, MouseButton::Left, Modifiers::none());
        preview.simulate_mouse_move(
            center + point(px(10.0), px(15.0)),
            MouseButton::Left,
            Modifiers::none(),
        );
        preview.simulate_mouse_up(center, MouseButton::Left, Modifiers::none());
        viewer.read_with(&preview, |viewer, _| {
            assert_eq!(viewer.transform.zoom, 1.5);
            assert_eq!(viewer.transform.offset, point(px(20.0), px(-30.0)));
            assert!(viewer.drag.is_none());
        });
        preview.simulate_event(ScrollEvent {
            position: center,
            delta: ScrollDelta::Lines(point(0.0, -1.0)),
            ..Default::default()
        });
        assert!(viewer.read_with(&preview, |viewer, _| viewer.transform.zoom < 1.5));
        preview.simulate_keystrokes("0");
        viewer.read_with(&preview, |viewer, _| {
            assert_eq!(viewer.transform.zoom, 1.0);
            assert_eq!(viewer.transform.offset, Point::default());
        });
        preview.simulate_keystrokes("escape");
        assert_eq!(transcript.windows().len(), 1);
        assert!(transcript.debug_bounds("mermaid-diagram").is_some());
        transcript.simulate_keystrokes("enter");
        transcript.simulate_event(gpui::KeyUpEvent {
            keystroke: gpui::Keystroke::parse("enter").unwrap(),
        });
        assert_eq!(
            transcript.windows().len(),
            2,
            "keyboard reopens the focused diagram"
        );
    }
}
