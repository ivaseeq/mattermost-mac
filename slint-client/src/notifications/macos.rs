//! UserNotifications bridge. Objective-C callbacks only send scalar results;
//! they do not access Slint or routing data.
use block2::{DynBlock, RcBlock};
use mm_client::{NotificationInbox, PreparedNotification};
use objc2::{
    AnyThread, DefinedClass, MainThreadMarker, define_class, msg_send,
    rc::Retained,
    runtime::{Bool, ProtocolObject},
};
use objc2_app_kit::{NSApplication, NSRequestUserAttentionType};
use objc2_foundation::{NSArray, NSBundle, NSError, NSObject, NSObjectProtocol, NSString};
use objc2_user_notifications::{
    UNAuthorizationOptions, UNAuthorizationStatus, UNMutableNotificationContent, UNNotification,
    UNNotificationDefaultActionIdentifier, UNNotificationPresentationOptions,
    UNNotificationRequest, UNNotificationResponse, UNNotificationSetting, UNNotificationSettings,
    UNNotificationSound, UNUserNotificationCenter, UNUserNotificationCenterDelegate,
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
            &self, _: &UNUserNotificationCenter, notification: &UNNotification,
            completion: &DynBlock<dyn Fn(UNNotificationPresentationOptions)>
        ) {
            let mut options = UNNotificationPresentationOptions::Banner | UNNotificationPresentationOptions::List;
            if notification.request().content().sound().is_some() {
                options |= UNNotificationPresentationOptions::Sound;
            }
            completion.call((options,));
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
        let center = self.center.clone();
        let callback = RcBlock::new(move |allowed: Bool, error: *mut NSError| {
            if allowed.as_bool() && error.is_null() {
                Self::read_permission(&center, out.clone(), serial, true);
            } else {
                let _ = out.send(Response::Permission(serial, true, false));
            }
        });
        self.center
            .requestAuthorizationWithOptions_completionHandler(
                UNAuthorizationOptions::Alert | UNAuthorizationOptions::Sound,
                &callback,
            );
    }

    pub fn check(&self, serial: u64) {
        Self::read_permission(&self.center, self.events.clone(), serial, false);
    }

    fn read_permission(
        center: &UNUserNotificationCenter,
        out: mpsc::UnboundedSender<Response>,
        serial: u64,
        requested: bool,
    ) {
        let callback = RcBlock::new(move |settings: std::ptr::NonNull<UNNotificationSettings>| {
            // The framework supplies a non-null argument valid for this call.
            let settings = unsafe { settings.as_ref() };
            let allowed = settings.authorizationStatus() == UNAuthorizationStatus::Authorized
                && settings.alertSetting() == UNNotificationSetting::Enabled;
            let _ = out.send(Response::Permission(serial, requested, allowed));
        });
        center.getNotificationSettingsWithCompletionHandler(&callback);
    }

    pub fn show(&self, serial: u64, alert: PreparedNotification) {
        let key = alert.key;
        let (application, generic) = NotificationInbox::copy();
        let content = UNMutableNotificationContent::new();
        content.setTitle(&NSString::from_str(application));
        content.setBody(&NSString::from_str(
            alert.preview.as_deref().unwrap_or(generic),
        ));
        if alert.sound {
            content.setSound(Some(&UNNotificationSound::defaultSound()));
        }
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

    pub fn badge(&self, count: u64) {
        if let Some(main) = MainThreadMarker::new() {
            let label = match count {
                0 => None,
                1..=999 => Some(NSString::from_str(&count.to_string())),
                _ => Some(NSString::from_str("999+")),
            };
            NSApplication::sharedApplication(main)
                .dockTile()
                .setBadgeLabel(label.as_deref());
        }
    }

    pub fn bounce(&self) {
        if let Some(main) = MainThreadMarker::new() {
            let app = NSApplication::sharedApplication(main);
            if !app.isActive() {
                app.requestUserAttention(NSRequestUserAttentionType::InformationalRequest);
            }
        }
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
