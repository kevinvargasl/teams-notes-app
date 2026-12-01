use std::time::{Duration, Instant};

use async_channel::{Receiver, Sender};
use block2::{DynBlock, RcBlock};
use gpui_kit::App;
use objc2::rc::Retained;
use objc2::runtime::{Bool, ProtocolObject};
use objc2::{AnyThread, DefinedClass, define_class, msg_send};
use objc2_foundation::{NSArray, NSBundle, NSError, NSObject, NSObjectProtocol, NSSet, NSString};
use objc2_user_notifications::{
    UNAuthorizationOptions, UNMutableNotificationContent, UNNotification, UNNotificationAction,
    UNNotificationActionOptions, UNNotificationCategory, UNNotificationCategoryOptions,
    UNNotificationDefaultActionIdentifier, UNNotificationPresentationOptions,
    UNNotificationRequest, UNNotificationResponse, UNNotificationSound, UNUserNotificationCenter,
    UNUserNotificationCenterDelegate,
};
use uuid::Uuid;

pub(super) const TITLE: &str = "¿Terminó la llamada de Teams?";
pub(super) const STOP_LABEL: &str = "Detener grabación";
pub(super) const KEEP_LABEL: &str = "Seguir grabando";
const STOP: &str = "teams-call-stop";
const KEEP: &str = "teams-call-keep";
const CATEGORY: &str = "teams-call-reminder";
const INACTIVE_FOR: Duration = Duration::from_secs(5);

pub(super) enum NotificationAction {
    Stop,
    KeepRecording,
    Open,
}

pub(super) struct Notifications {
    center: Retained<UNUserNotificationCenter>,
    // macOS holds the delegate weakly.
    _delegate: Retained<NotificationDelegate>,
}

impl Notifications {
    pub(super) fn new(cx: &App) -> Option<(Self, Receiver<(Uuid, NotificationAction)>)> {
        // The notification center requires a real app bundle.
        if !cx
            .app_path()
            .is_ok_and(|path| path.extension().is_some_and(|ext| ext == "app"))
            || NSBundle::mainBundle().bundleIdentifier().is_none()
        {
            return None;
        }
        let (sender, receiver) = async_channel::unbounded();
        let delegate = NotificationDelegate::alloc().set_ivars(sender);
        // SAFETY: NSObject's designated initializer initializes the retained delegate.
        let delegate: Retained<NotificationDelegate> = unsafe { msg_send![super(delegate), init] };
        let center = UNUserNotificationCenter::currentNotificationCenter();
        center.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));

        let actions = [(STOP, STOP_LABEL), (KEEP, KEEP_LABEL)].map(|(id, label)| {
            UNNotificationAction::actionWithIdentifier_title_options(
                &NSString::from_str(id),
                &NSString::from_str(label),
                UNNotificationActionOptions::empty(),
            )
        });
        let category =
            UNNotificationCategory::categoryWithIdentifier_actions_intentIdentifiers_options(
                &NSString::from_str(CATEGORY),
                &NSArray::from_retained_slice(&actions),
                &NSArray::new(),
                UNNotificationCategoryOptions::empty(),
            );
        center.setNotificationCategories(&NSSet::from_retained_slice(&[category]));
        Some((
            Self {
                center,
                _delegate: delegate,
            },
            receiver,
        ))
    }

    pub(super) fn request_permission(&self) {
        self.center
            .requestAuthorizationWithOptions_completionHandler(
                UNAuthorizationOptions::Alert | UNAuthorizationOptions::Sound,
                &RcBlock::new(|_: Bool, _: *mut NSError| {}),
            );
    }

    pub(super) fn show(&self, id: Uuid) {
        let content = UNMutableNotificationContent::new();
        content.setTitle(&NSString::from_str(TITLE));
        content.setBody(&NSString::from_str("Reuniones sigue grabando."));
        content.setCategoryIdentifier(&NSString::from_str(CATEGORY));
        content.setSound(Some(&UNNotificationSound::defaultSound()));
        let request = UNNotificationRequest::requestWithIdentifier_content_trigger(
            &NSString::from_str(&id.to_string()),
            &content,
            None,
        );
        let completion = RcBlock::new(|error: *mut NSError| {
            // SAFETY: macOS provides a valid NSError for the duration of the callback.
            if let Some(error) = unsafe { error.as_ref() } {
                eprintln!(
                    "No se pudo enviar el aviso de Teams: {}",
                    error.localizedDescription()
                );
            }
        });
        self.center
            .addNotificationRequest_withCompletionHandler(&request, Some(&completion));
    }

    pub(super) fn dismiss(&self, id: Uuid) {
        let ids = NSArray::from_retained_slice(&[NSString::from_str(&id.to_string())]);
        self.center
            .removePendingNotificationRequestsWithIdentifiers(&ids);
        self.center
            .removeDeliveredNotificationsWithIdentifiers(&ids);
    }
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements and the delegate has no Drop impl.
    #[unsafe(super(NSObject))]
    #[ivars = Sender<(Uuid, NotificationAction)>]
    struct NotificationDelegate;

    unsafe impl NSObjectProtocol for NotificationDelegate {}

    unsafe impl UNUserNotificationCenterDelegate for NotificationDelegate {
        #[unsafe(method(userNotificationCenter:willPresentNotification:withCompletionHandler:))]
        fn will_present(
            &self,
            _: &UNUserNotificationCenter,
            _: &UNNotification,
            completion: &DynBlock<dyn Fn(UNNotificationPresentationOptions)>,
        ) {
            completion.call((UNNotificationPresentationOptions::Banner
                | UNNotificationPresentationOptions::List
                | UNNotificationPresentationOptions::Sound,));
        }

        #[unsafe(method(userNotificationCenter:didReceiveNotificationResponse:withCompletionHandler:))]
        fn did_respond(
            &self,
            _: &UNUserNotificationCenter,
            response: &UNNotificationResponse,
            completion: &DynBlock<dyn Fn()>,
        ) {
            let id = Uuid::parse_str(&response.notification().request().identifier().to_string());
            let identifier = response.actionIdentifier();
            // SAFETY: UserNotifications exports this immutable action identifier.
            let action = if &*identifier == unsafe { UNNotificationDefaultActionIdentifier } {
                Some(NotificationAction::Open)
            } else {
                match identifier.to_string().as_str() {
                    STOP => Some(NotificationAction::Stop),
                    KEEP => Some(NotificationAction::KeepRecording),
                    _ => None,
                }
            };
            if let (Ok(id), Some(action)) = (id, action) {
                let _ = self.ivars().try_send((id, action));
            }
            completion.call(());
        }
    }
);

#[derive(Default)]
pub(super) struct CallReminder {
    saw_input: bool,
    inactive_since: Option<Instant>,
    offered: bool,
    pub(super) visible: Option<Uuid>,
}

impl CallReminder {
    pub(super) fn observe(&mut self, input: Option<bool>, now: Instant) -> bool {
        match input {
            Some(true) => {
                self.saw_input = true;
                self.inactive_since = None;
                self.offered = false;
                false
            }
            Some(false) if self.saw_input && !self.offered => {
                let since = self.inactive_since.get_or_insert(now);
                self.offered = now.saturating_duration_since(*since) >= INACTIVE_FOR;
                self.offered
            }
            _ => {
                self.inactive_since = None;
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{CallReminder, INACTIVE_FOR};
    use std::time::{Duration, Instant};

    #[test]
    fn inactivity_only_triggers_after_active_input_and_fires_once_per_gap() {
        let mut reminder = CallReminder::default();
        let start = Instant::now();
        let mut observe =
            |input, seconds| reminder.observe(input, start + Duration::from_secs(seconds));

        assert!(!observe(Some(false), 0));
        assert!(!observe(Some(false), 10));
        assert!(!observe(Some(true), 11));
        assert!(!observe(Some(false), 12));
        assert!(!observe(None, 21));
        assert!(!observe(Some(false), 22));
        assert!(observe(Some(false), 22 + INACTIVE_FOR.as_secs()));
        assert!(!observe(Some(false), 40));
        assert!(!observe(Some(true), 41));
        assert!(!observe(Some(false), 42));
        assert!(observe(Some(false), 42 + INACTIVE_FOR.as_secs()));
    }
}
