//! Send the standard app menu's Quit action through the window close check.
//! winit retains its application delegate and owns event loop termination.
use super::Postroom;
use objc2::{
    DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, rc::Retained,
    runtime::AnyObject, sel,
};
use objc2_app_kit::{NSAlert, NSAlertSecondButtonReturn, NSApplication, NSMenuItem};
use objc2_foundation::{NSObject, NSObjectProtocol, NSString};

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
