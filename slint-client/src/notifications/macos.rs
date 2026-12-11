//! UserNotifications bridge. Objective-C callbacks only send scalar results;
//! they don't touch Slint, or carry any account or message metadata.
use block2::{DynBlock, RcBlock};
use mm_client::NotificationInbox;
use objc2::{
    AnyThread, DefinedClass, define_class, msg_send,
    rc::Retained,
    runtime::{Bool, ProtocolObject},
};
use objc2_foundation::{NSArray, NSBundle, NSError, NSObject, NSObjectProtocol, NSString};
use objc2_user_notifications::{
    UNAuthorizationOptions, UNMutableNotificationContent, UNNotification,
    UNNotificationDefaultActionIdentifier, UNNotificationPresentationOptions,
    UNNotificationRequest, UNNotificationResponse, UNUserNotificationCenter,
    UNUserNotificationCenterDelegate,
};
use tokio::sync::mpsc;
use uuid::Uuid;

use super::Response;

define_class!(
    // NSObject has no additional subclassing obligations; ivars are a
    // thread-safe channel sender since UN can call on a background queue.
    #[unsafe(super = NSObject)]
    #[thread_kind = AnyThread]
    #[ivars = mpsc::UnboundedSender<Response>]
    struct Delegate;

    unsafe impl NSObjectProtocol for Delegate {}

    unsafe impl UNUserNotificationCenterDelegate for Delegate {
        #[unsafe(method(userNotificationCenter:willPresentNotification:withCompletionHandler:))]
        fn will_present(
            &self, _: &UNUserNotificationCenter, _: &UNNotification,
            completion: &DynBlock<dyn Fn(UNNotificationPresentationOptions)>
        ) {
            completion.call((UNNotificationPresentationOptions::Banner | UNNotificationPresentationOptions::List,));
        }

        #[unsafe(method(userNotificationCenter:didReceiveNotificationResponse:withCompletionHandler:))]
        fn did_receive(
            &self, _: &UNUserNotificationCenter, response: &UNNotificationResponse,
            completion: &DynBlock<dyn Fn()>
        ) {
            // The framework's own static NSString is immutable and always present.
            if &*response.actionIdentifier() == unsafe { UNNotificationDefaultActionIdentifier }
                && let Ok(key) = Uuid::parse_str(&response.notification().request().identifier().to_string())
            {
                let _ = self.ivars().send(Response::Open(key));
            }
            completion.call(());
        }
    }
);

pub struct Center {
    center: Retained<UNUserNotificationCenter>,
    _delegate: Retained<Delegate>,
    events: mpsc::UnboundedSender<Response>,
}

impl Center {
    pub fn new(events: mpsc::UnboundedSender<Response>) -> Option<Self> {
        // currentNotificationCenter requires a real bundle; don't call it for
        // cargo run, unbundled binaries, or test executables.
        NSBundle::mainBundle().bundleIdentifier()?;
        let center = UNUserNotificationCenter::currentNotificationCenter();
        let allocated = Delegate::alloc().set_ivars(events.clone());
        // NSObject's ordinary zero-argument initializer for our final class.
        let delegate: Retained<Delegate> = unsafe { msg_send![super(allocated), init] };
        center.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
        Some(Self {
            center,
            _delegate: delegate,
            events,
        })
    }

    pub fn ask(&self, serial: u64) {
        let out = self.events.clone();
        let callback = RcBlock::new(move |allowed: Bool, error: *mut NSError| {
            let _ = out.send(Response::Permission(
                serial,
                allowed.as_bool() && error.is_null(),
            ));
        });
        self.center
            .requestAuthorizationWithOptions_completionHandler(
                UNAuthorizationOptions::Alert,
                &callback,
            );
    }

    pub fn show(&self, serial: u64, key: Uuid) {
        let (_, title) = NotificationInbox::copy();
        let content = UNMutableNotificationContent::new();
        content.setTitle(&NSString::from_str(title));
        let request = UNNotificationRequest::requestWithIdentifier_content_trigger(
            &NSString::from_str(&key.to_string()),
            &content,
            None,
        );
        let out = self.events.clone();
        let callback = RcBlock::new(move |error: *mut NSError| {
            let _ = out.send(Response::Shown(serial, key, error.is_null()));
        });
        self.center
            .addNotificationRequest_withCompletionHandler(&request, Some(&callback));
    }

    pub fn clear(&self) {
        // App-local: this bridge is the only producer for this bundle identity.
        self.center.removeAllPendingNotificationRequests();
        self.center.removeAllDeliveredNotifications();
    }

    pub fn remove(&self, key: Uuid) {
        let key = NSString::from_str(&key.to_string());
        let keys = NSArray::from_slice(&[&*key]);
        self.center
            .removePendingNotificationRequestsWithIdentifiers(&keys);
        self.center
            .removeDeliveredNotificationsWithIdentifiers(&keys);
    }
}
