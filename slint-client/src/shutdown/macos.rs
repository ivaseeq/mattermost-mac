//! Route the app menu and Dock Quit through the window close check.
//! winit retains its application delegate and owns event loop termination.
use super::Postroom;
use objc2::{
    ClassType, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send,
    rc::{Allocated, Retained, autoreleasepool},
    runtime::AnyObject,
    sel,
};
use objc2_app_kit::{
    NSAlert, NSAlertSecondButtonReturn, NSApplication, NSMenuItem, NSResponder,
    NSRunningApplication,
};
use objc2_foundation::{
    NSAppleEventDescriptor, NSAppleEventManager, NSObject, NSObjectProtocol, NSString,
};
use slint::ComponentHandle;
use std::cell::RefCell;

define_class!(
    #[unsafe(super(NSApplication, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = RefCell<Option<slint::Weak<Postroom>>>]
    struct PostroomApplication;

    impl PostroomApplication {
        #[unsafe(method_id(init))]
        fn init(this: Allocated<Self>) -> Option<Retained<Self>> {
            let this = this.set_ivars(RefCell::new(None));
            // SAFETY: Complete initialization on the main thread.
            unsafe { msg_send![super(this), init] }
        }

        #[unsafe(method(terminate:))]
        fn terminate(&self, sender: Option<&AnyObject>) {
            if is_dock_quit() {
                let queued = self.ivars().borrow().as_ref().is_some_and(|window| {
                    window
                        .upgrade_in_event_loop(|ui| ui.invoke_request_quit())
                        .is_ok()
                });
                if !queued {
                    eprintln!("Couldn’t queue the draft check for Dock Quit. Postroom is still open.");
                }
                // A failed handoff cannot authorize AppKit to close the window.
                return;
            }
            // SAFETY: Forward all other termination requests to AppKit unchanged.
            unsafe { msg_send![super(self), terminate: sender] }
        }
    }
);

fn is_dock_quit() -> bool {
    let manager = NSAppleEventManager::sharedAppleEventManager();
    // SAFETY: AppKit owns the current event. Read it synchronously on this
    // thread and use a raw return type so objc2 does not retain the descriptor.
    let event: *const NSAppleEventDescriptor = unsafe { msg_send![&*manager, currentAppleEvent] };
    if event.is_null() {
        return false;
    }
    // SAFETY: These NSAppleEventDescriptor methods return four-byte codes
    // or an optional object. Reading the current event does not replace its handler.
    let (class, id, reason, sender): (
        u32,
        u32,
        Option<Retained<NSAppleEventDescriptor>>,
        Option<Retained<NSAppleEventDescriptor>>,
    ) = unsafe {
        (
            msg_send![event, eventClass],
            msg_send![event, eventID],
            msg_send![event, paramDescriptorForKeyword: u32::from_be_bytes(*b"why?")],
            msg_send![event, attributeDescriptorForKeyword: u32::from_be_bytes(*b"spid")],
        )
    };
    class == u32::from_be_bytes(*b"aevt")
        && id == u32::from_be_bytes(*b"quit")
        && reason.is_none()
        && sender
            .and_then(|sender| {
                NSRunningApplication::runningApplicationWithProcessIdentifier(sender.int32Value())
            })
            .and_then(|app| app.bundleIdentifier())
            .is_some_and(|id| id.isEqualToString(objc2_foundation::ns_string!("com.apple.dock")))
}

pub(crate) fn initialize_application() {
    let Some(_main) = MainThreadMarker::new() else {
        return;
    };
    // SAFETY: Ask AppKit for the shared instance on the main thread, before
    // Slint creates the event loop. AppKit may return an existing base instance.
    autoreleasepool(|_| {
        let _: Retained<NSApplication> =
            unsafe { msg_send![PostroomApplication::class(), sharedApplication] };
    });
}

pub(crate) fn bind_dock_quit(window: &Postroom) {
    let Some(main) = MainThreadMarker::new() else {
        return;
    };
    let app = NSApplication::sharedApplication(main);
    if let Ok(app) = app.downcast::<PostroomApplication>() {
        app.ivars().replace(Some(window.as_weak()));
    } else {
        eprintln!("The application was initialized before Dock Quit could be guarded.");
    }
}

define_class!(
    // NSObject has no additional subclassing requirements. Menu actions are
    // delivered on the main thread and the associated window is weak.
    #[unsafe(super = NSObject)]
    #[thread_kind = MainThreadOnly]
    #[ivars = slint::Weak<Postroom>]
    struct QuitTarget;

    unsafe impl NSObjectProtocol for QuitTarget {}

    impl QuitTarget {
        #[unsafe(method(postroomRequestQuit:))]
        fn request_quit(&self, _sender: Option<&AnyObject>) {
            if let Some(ui) = self.ivars().upgrade() {
                ui.invoke_request_quit();
            }
        }
    }
);

pub(super) struct QuitMenu {
    item: Retained<NSMenuItem>,
    target: Retained<QuitTarget>,
}

impl QuitMenu {
    pub fn install(window: slint::Weak<Postroom>) -> Option<Self> {
        let mtm = MainThreadMarker::new()?;
        let bar = NSApplication::sharedApplication(mtm).mainMenu()?;
        if bar.numberOfItems() == 0 {
            return None;
        }
        let menu = bar.itemAtIndex(0)?.submenu()?;
        let item = (0..menu.numberOfItems())
            .filter_map(|index| menu.itemAtIndex(index))
            .find(|item| item.action() == Some(sel!(terminate:)) && item.target().is_none())?;
        let allocated = QuitTarget::alloc(mtm).set_ivars(window);
        // SAFETY: NSObject's designated initializer takes no arguments.
        let target: Retained<QuitTarget> = unsafe { msg_send![super(allocated), init] };
        // SAFETY: QuitTarget implements this one-argument action and stays
        // alive for as long as the weak menu target is installed.
        unsafe {
            item.setAction(Some(sel!(postroomRequestQuit:)));
            item.setTarget(Some(&target));
        }
        Some(Self { item, target })
    }
}

impl Drop for QuitMenu {
    fn drop(&mut self) {
        if self.item.action() == Some(sel!(postroomRequestQuit:))
            && self.item.target().is_some_and(|target| {
                std::ptr::eq(
                    Retained::as_ptr(&target),
                    Retained::as_ptr(&self.target).cast(),
                )
            })
        {
            // SAFETY: Restore the original standard, untargeted AppKit action.
            unsafe {
                self.item.setTarget(None);
                self.item.setAction(Some(sel!(terminate:)));
            }
        }
    }
}

pub(super) fn retry(ui: &Postroom) -> bool {
    let Some(mtm) = MainThreadMarker::new() else {
        return false;
    };
    let alert = NSAlert::new(mtm);
    alert.setMessageText(&NSString::from_str(&ui.get_exit_failure()));
    alert.setInformativeText(&NSString::from_str(&ui.get_exit_resolution()));
    let _ = alert.addButtonWithTitle(&NSString::from_str(&ui.get_exit_retry()));
    let _ = alert.addButtonWithTitle(&NSString::from_str(&ui.get_exit_anyway()));
    alert.runModal() != NSAlertSecondButtonReturn
}
