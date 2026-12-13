//! macOS main-window placement. AppKit work stays on the UI thread.

mod geometry;

use local_state::{WindowFrame, WindowStateStore};
use objc2::{
    MainThreadMarker, class, msg_send,
    rc::Retained,
    runtime::{AnyObject, Bool},
};
use objc2_app_kit::{NSView, NSWindow, NSWindowStyleMask};
use objc2_foundation::{NSArray, NSPoint, NSRect, NSSize};
use slint::winit_030::WinitWindowAccessor;
use slint::winit_030::winit::{
    event::WindowEvent,
    raw_window_handle::{HasWindowHandle, RawWindowHandle},
    window::Window,
};
use std::cell::Cell;
use tokio::runtime::Runtime;

pub(super) struct WindowState {
    saved: Option<WindowFrame>,
    ready: Cell<bool>,
    last_regular: Cell<Option<WindowFrame>>,
}

impl WindowState {
    pub(super) fn load(runtime: &Runtime) -> Self {
        let saved = runtime
            .block_on(runtime.spawn_blocking(|| WindowStateStore::profile()?.load().ok().flatten()))
            .ok()
            .flatten();
        Self {
            saved,
            ready: Cell::new(false),
            last_regular: Cell::new(None),
        }
    }

    pub(super) fn observe(&self, window: &slint::Window, event: &WindowEvent) {
        let placement_event = if self.ready.get() {
            matches!(
                event,
                WindowEvent::Moved(_)
                    | WindowEvent::Resized(_)
                    | WindowEvent::ScaleFactorChanged { .. }
                    | WindowEvent::Focused(true)
                    | WindowEvent::Occluded(false)
                    | WindowEvent::CloseRequested
            )
        } else {
            matches!(
                event,
                WindowEvent::RedrawRequested
                    | WindowEvent::Focused(true)
                    | WindowEvent::Occluded(false)
            )
        };
        if !placement_event {
            return;
        }
        let _ = window.with_winit_window(|window| self.observe_frame(window));
    }

    fn observe_frame(&self, window: &Window) {
        let Some(native) = native_window(window) else {
            return;
        };
        if window.fullscreen().is_some()
            || native.styleMask().contains(NSWindowStyleMask::FullScreen)
            || native.isMiniaturized()
            || native.isZoomed()
            || !native.isVisible()
        {
            return;
        }
        if !self.ready.replace(true) {
            // Restore once, as soon as the surfaced native window is available.
            // Later move and resize notifications only observe placement.
            if let Some(saved) = self.saved {
                restore(&native, saved);
            }
        }
        let frame = to_frame(native.frame());
        let minimum = minimum_frame(&native);
        if frame.is_valid()
            && frame.width >= minimum.width
            && frame.height >= minimum.height
            && current_work_area(&native).is_some_and(|area| geometry::overlap(frame, area) > 0.0)
        {
            self.last_regular.set(Some(frame));
        }
    }

    pub(super) fn save(&self, runtime: &tokio::runtime::Handle) {
        let Some(frame) = self
            .last_regular
            .get()
            .filter(|frame| Some(*frame) != self.saved)
        else {
            return;
        };
        let _ = runtime.block_on(runtime.spawn_blocking(move || {
            if let Some(store) = WindowStateStore::profile() {
                let _ = store.save(frame);
            }
        }));
    }
}

fn native_window(window: &Window) -> Option<Retained<NSWindow>> {
    MainThreadMarker::new()?;
    let handle = window.window_handle().ok()?;
    let RawWindowHandle::AppKit(handle) = handle.as_raw() else {
        return None;
    };
    // The view is owned by winit for the duration of the raw handle borrow.
    unsafe { handle.ns_view.cast::<NSView>().as_ref().window() }
}

fn to_frame(rect: NSRect) -> WindowFrame {
    WindowFrame {
        x: rect.origin.x,
        y: rect.origin.y,
        width: rect.size.width,
        height: rect.size.height,
    }
}

fn minimum_frame(window: &NSWindow) -> NSSize {
    let size = window.contentMinSize();
    // Include the title bar, and keep the Slint minimum even if winit has
    // yet to apply the content size constraints at the first draw.
    let content = NSRect::new(
        NSPoint::new(0.0, 0.0),
        NSSize::new(size.width.max(640.0), size.height.max(500.0)),
    );
    window.frameRectForContentRect(content).size
}

fn work_area(screen: &AnyObject) -> WindowFrame {
    // NSScreen is kept opaque to avoid changing the AppKit feature set.
    let rect: NSRect = unsafe { msg_send![screen, visibleFrame] };
    to_frame(rect)
}

fn current_work_area(window: &NSWindow) -> Option<WindowFrame> {
    let screen: Option<Retained<AnyObject>> = unsafe { msg_send![window, screen] };
    let screen = screen?;
    Some(work_area(&screen)).filter(|area| area.is_valid())
}

fn restore(window: &NSWindow, saved: WindowFrame) {
    // +screens returns the primary display first. Keep coordinates in points
    // from NSScreen through NSWindow; applying a backing scale here is wrong.
    let screens: Retained<NSArray<AnyObject>> = unsafe { msg_send![class!(NSScreen), screens] };
    let areas: Vec<_> = (0..screens.count())
        .map(|index| work_area(&screens.objectAtIndex(index)))
        .collect();
    let minimum = minimum_frame(window);
    if let Some(frame) = geometry::fit(saved, &areas, minimum.width, minimum.height) {
        let rect = NSRect::new(
            NSPoint::new(frame.x, frame.y),
            NSSize::new(frame.width, frame.height),
        );
        // Apply a single native frame change without animation.
        let _: () = unsafe { msg_send![window, setFrame: rect, display: Bool::NO] };
    }
}
