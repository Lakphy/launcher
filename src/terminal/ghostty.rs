//! Main-thread NSView owner and a separate, thread-safe PTY byte sink.
//! See resources/terminal/LauncherTerminal.swift for the matching C ABI.
use std::{
    cell::Cell,
    ffi::c_void,
    ptr::NonNull,
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

use anyhow::{Result, anyhow, ensure};
use futures::channel::mpsc::UnboundedSender;
use gpui::{Bounds, Pixels, Window};
use objc2::MainThreadMarker;
use objc2_app_kit::NSView;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

use crate::ui::tokens::radius;

type Handle = *mut c_void;
type EventCallback = unsafe extern "C" fn(*const c_void, u8, *const u8, usize, u16, u16);
unsafe extern "C" {
    fn launcher_ghostty_new(
        parent: Handle,
        context: *const c_void,
        event: EventCallback,
        release: unsafe extern "C" fn(*const c_void),
        dark: bool,
        radius: f64,
    ) -> Handle;
    fn launcher_ghostty_view(host: Handle) -> *const NSView;
    fn launcher_ghostty_resize(host: Handle, x: f64, y: f64, width: f64, height: f64);
    fn launcher_ghostty_visible(host: Handle, visible: bool);
    fn launcher_ghostty_focus(host: Handle, focused: bool);
    fn launcher_ghostty_edit(host: Handle, action: u8);
    fn launcher_ghostty_dark(host: Handle, dark: bool);
    fn launcher_ghostty_corners(host: Handle, mask: u8);
    fn launcher_ghostty_free(host: Handle);
    fn launcher_ghostty_writer(host: Handle) -> Handle;
    fn launcher_ghostty_receive(writer: Handle, data: *const u8, len: usize);
    fn launcher_ghostty_drain(writer: Handle);
    fn launcher_ghostty_writer_free(writer: Handle);
}

pub(super) enum GhosttyEvent {
    Ready { cols: u16, rows: u16 },
    Resize { cols: u16, rows: u16 },
    Input(Vec<u8>, usize),
    Title(String),
    Focus(bool),
    Error(String),
    OpenUrl(String),
}

/// Even generations accept input. Pausing retires every outstanding byte,
/// including callbacks that are still waiting on the GPUI event queue.
#[derive(Default)]
pub(super) struct InputGate(AtomicUsize);

impl InputGate {
    pub(super) fn generation(&self) -> Option<usize> {
        let value = self.0.load(Ordering::Acquire);
        (value & 1 == 0).then_some(value)
    }

    pub(super) fn pause(&self) {
        self.0.fetch_or(1, Ordering::AcqRel);
    }

    pub(super) fn resume(&self) {
        let _ = self
            .0
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |value| {
                (value & 1 != 0).then_some(value.wrapping_add(1))
            });
    }
}

struct Callbacks {
    input_gate: Arc<InputGate>,
    events: UnboundedSender<GhosttyEvent>,
    read_only: AtomicBool,
    replaying: AtomicBool,
}

impl Callbacks {
    fn send(&self, tag: u8, bytes: &[u8], cols: u16, rows: u16) {
        let text = || String::from_utf8_lossy(bytes).into_owned();
        let event = match tag {
            0 => GhosttyEvent::Ready { cols, rows },
            1 => GhosttyEvent::Resize { cols, rows },
            2 if !self.read_only.load(Ordering::Acquire)
                && !self.replaying.load(Ordering::Acquire) =>
            {
                let Some(generation) = self.input_gate.generation() else {
                    return;
                };
                GhosttyEvent::Input(bytes.to_vec(), generation)
            }
            3 => GhosttyEvent::Title(text()),
            4 => GhosttyEvent::Focus(cols != 0),
            5 => GhosttyEvent::Error(text()),
            6 => GhosttyEvent::OpenUrl(text()),
            _ => return,
        };
        let _ = self.events.unbounded_send(event);
    }
}

unsafe extern "C" fn receive_event(
    context: *const c_void,
    tag: u8,
    data: *const u8,
    len: usize,
    a: u16,
    b: u16,
) {
    // Swift holds the weak count during every callback, including any
    // callbacks racing with teardown. Its data pointer is borrowed for
    // this call only, and can be null for zero-length events.
    let callbacks = unsafe { &*context.cast::<Weak<Callbacks>>() };
    if let Some(callbacks) = callbacks.upgrade() {
        let bytes = if len == 0 {
            &[]
        } else {
            unsafe { std::slice::from_raw_parts(data, len) }
        };
        callbacks.send(tag, bytes, a, b);
    }
}

unsafe extern "C" fn release_context(context: *const c_void) {
    // Balances the Box transferred to Swift in GhosttyHost::new.
    drop(unsafe { Box::from_raw(context.cast_mut().cast::<Weak<Callbacks>>()) });
}

pub(super) struct GhosttyHost {
    host: NonNull<c_void>,
    callbacks: Arc<Callbacks>,
    last_frame: Cell<Option<[f64; 4]>>,
    visible: Cell<bool>,
    dark: Cell<bool>,
    top_corners: Cell<u8>,
}

impl GhosttyHost {
    pub(super) fn new(
        window: &mut Window,
        dark: bool,
        events: UnboundedSender<GhosttyEvent>,
    ) -> Result<Self> {
        ensure!(
            MainThreadMarker::new().is_some(),
            "Ghostty needs the AppKit thread"
        );
        let RawWindowHandle::AppKit(handle) = HasWindowHandle::window_handle(window)?.as_raw()
        else {
            return Err(anyhow!("Missing AppKit parent view"));
        };
        let callbacks = Arc::new(Callbacks {
            events,
            input_gate: Arc::default(),
            read_only: AtomicBool::new(true),
            replaying: AtomicBool::new(false),
        });
        let context = Box::into_raw(Box::new(Arc::downgrade(&callbacks)));
        // The host owns one retained Swift object and is !Send + !Sync.
        // The parent NSView is borrowed only while installing the child.
        let host = unsafe {
            launcher_ghostty_new(
                handle.ns_view.as_ptr(),
                context.cast(),
                receive_event,
                release_context,
                dark,
                radius::concentric(radius::LG, 1.0) as f64,
            )
        };
        Ok(Self {
            host: NonNull::new(host).ok_or_else(|| anyhow!("Ghostty initialization failed"))?,
            callbacks,
            last_frame: Cell::new(None),
            visible: Cell::new(false),
            dark: Cell::new(dark),
            top_corners: Cell::new(3),
        })
    }

    fn view(&self) -> &NSView {
        // The retained host owns this child until launcher_ghostty_free.
        unsafe { &*launcher_ghostty_view(self.host.as_ptr()) }
    }

    pub(super) fn sync_bounds(&self, bounds: Bounds<Pixels>, scale: f32) {
        let [x, y, w, h] = frame(bounds, scale);
        if w <= 0. || h <= 0. || self.last_frame.replace(Some([x, y, w, h])) == Some([x, y, w, h]) {
            return;
        }
        unsafe { launcher_ghostty_resize(self.host.as_ptr(), x, y, w, h) };
        crate::platform::invalidate_scene_overlay_cursor_rects_for_sibling(self.view());
    }

    pub(super) fn set_visible(&self, visible: bool) {
        if self.visible.replace(visible) != visible {
            unsafe { launcher_ghostty_visible(self.host.as_ptr(), visible) };
            crate::platform::invalidate_scene_overlay_cursor_rects_for_sibling(self.view());
        }
    }

    pub(super) fn set_dark(&self, dark: bool) {
        if self.dark.replace(dark) != dark {
            unsafe { launcher_ghostty_dark(self.host.as_ptr(), dark) };
        }
    }

    pub(super) fn set_top_corners(&self, top_left: bool, top_right: bool) {
        let mask = u8::from(top_left) | (u8::from(top_right) << 1);
        if self.top_corners.replace(mask) != mask {
            unsafe { launcher_ghostty_corners(self.host.as_ptr(), mask) };
        }
    }

    pub(super) fn set_read_only(&self, read_only: bool) {
        self.callbacks.read_only.store(read_only, Ordering::Release);
    }

    pub(super) fn focus(&self) {
        unsafe { launcher_ghostty_focus(self.host.as_ptr(), true) };
    }

    pub(super) fn blur(&self) {
        unsafe { launcher_ghostty_focus(self.host.as_ptr(), false) };
    }

    pub(super) fn copy(&self) {
        unsafe { launcher_ghostty_edit(self.host.as_ptr(), 0) };
    }

    pub(super) fn paste(&self) {
        if !self.callbacks.read_only.load(Ordering::Acquire) {
            unsafe { launcher_ghostty_edit(self.host.as_ptr(), 1) };
        }
    }

    pub(super) fn select_all(&self) {
        unsafe { launcher_ghostty_edit(self.host.as_ptr(), 2) };
    }

    pub(super) fn clear_screen(&self) {
        unsafe { launcher_ghostty_edit(self.host.as_ptr(), 3) };
    }

    pub(super) fn zoom_in(&self) {
        unsafe { launcher_ghostty_edit(self.host.as_ptr(), 4) };
    }

    pub(super) fn zoom_out(&self) {
        unsafe { launcher_ghostty_edit(self.host.as_ptr(), 5) };
    }

    pub(super) fn zoom_reset(&self) {
        unsafe { launcher_ghostty_edit(self.host.as_ptr(), 6) };
    }

    pub(super) fn native_focus_within(&self) -> bool {
        let view = self.view();
        view.window()
            .and_then(|window| window.firstResponder())
            .is_some_and(|responder| {
                responder
                    .downcast_ref::<NSView>()
                    .is_some_and(|responder| responder.isDescendantOf(view))
            })
    }

    pub(super) fn input_gate(&self) -> &Arc<InputGate> {
        &self.callbacks.input_gate
    }

    pub(super) fn writer(&self) -> GhosttyWriter {
        // This separately retained handle references *only* the thread-safe
        // InMemoryTerminalSession. It may outlive the native rendering host.
        let session = unsafe { launcher_ghostty_writer(self.host.as_ptr()) };
        GhosttyWriter(Arc::new(Writer {
            session,
            callbacks: Arc::downgrade(&self.callbacks),
        }))
    }
}

fn frame(bounds: Bounds<Pixels>, scale: f32) -> [f64; 4] {
    let align = |v: Pixels| ((f32::from(v) * scale).round() / scale) as f64;
    let x = align(bounds.origin.x);
    let y = align(bounds.origin.y);
    [x, y, align(bounds.right()) - x, align(bounds.bottom()) - y]
}

impl Drop for GhosttyHost {
    fn drop(&mut self) {
        self.set_read_only(true);
        self.set_visible(false);
        unsafe { launcher_ghostty_free(self.host.as_ptr()) };
    }
}

struct Writer {
    session: Handle,
    callbacks: Weak<Callbacks>,
}

// SAFETY: Swift's InMemoryTerminalSession is Sendable. Its serial output
// queue pins the current surface for each write and cancels stale writes
// when the NSView detaches. This handle has no AppKit entry points.
unsafe impl Send for Writer {}
unsafe impl Sync for Writer {}

impl Drop for Writer {
    fn drop(&mut self) {
        unsafe { launcher_ghostty_writer_free(self.session) };
    }
}

#[derive(Clone)]
pub(super) struct GhosttyWriter(Arc<Writer>);

impl GhosttyWriter {
    pub(super) fn set_read_only(&self, read_only: bool) {
        if let Some(callbacks) = self.0.callbacks.upgrade() {
            callbacks.read_only.store(read_only, Ordering::Release);
        }
    }

    pub(super) fn receive(&self, data: &[u8]) {
        if self.0.callbacks.strong_count() == 0 {
            return;
        }
        // Swift copies the buffer before returning to this transport worker.
        unsafe { launcher_ghostty_receive(self.0.session, data.as_ptr(), data.len()) };
    }

    pub(super) fn receive_replay(&self, data: &[u8]) {
        if let Some(callbacks) = self.0.callbacks.upgrade() {
            callbacks.replaying.store(true, Ordering::Release);
            self.receive(data);
        }
    }

    pub(super) fn reset(&self) {
        // CAN cancels a partial escape sequence before RIS resets the grid.
        self.receive_replay(b"\x18\x1bc");
    }

    /// Only the background transport worker may wait for the parser.
    pub(super) fn drain(&self) {
        unsafe { launcher_ghostty_drain(self.0.session) };
        if let Some(callbacks) = self.0.callbacks.upgrade() {
            callbacks.replaying.store(false, Ordering::Release);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{point, px, size};

    #[test]
    fn bounds_align_both_edges_to_retina_pixels() {
        let bounds = Bounds::new(point(px(3.26), px(6.24)), size(px(372.25), px(200.5)));
        assert_eq!(frame(bounds, 2.), [3.5, 6., 372., 200.5]);
    }

    #[test]
    fn read_only_and_replay_suppress_input_but_keep_metadata() {
        let (events, mut receiver) = futures::channel::mpsc::unbounded();
        let state = Callbacks {
            events,
            input_gate: Arc::default(),
            read_only: AtomicBool::new(true),
            replaying: AtomicBool::new(false),
        };
        state.send(2, b"ignore", 0, 0);
        state.read_only.store(false, Ordering::Release);
        state.replaying.store(true, Ordering::Release);
        state.send(2, b"ignore", 0, 0);
        state.send(3, "终端".as_bytes(), 0, 0);
        state.replaying.store(false, Ordering::Release);
        state.input_gate.pause();
        state.send(2, b"\r", 0, 0);
        state.input_gate.resume();
        state.send(2, &[0xff, 0], 0, 0);
        assert!(matches!(receiver.try_recv(), Ok(GhosttyEvent::Title(s)) if s == "终端"));
        assert!(matches!(receiver.try_recv(), Ok(GhosttyEvent::Input(d, 2)) if d == [0xff, 0]));
        assert!(receiver.try_recv().is_err());
    }
}
