//! Bundled macOS notifications through `UNUserNotificationCenter`, with clicks queued for the UI.
//!
//! Only a bundled app can post through `UNUserNotificationCenter`; anything else falls back to
//! `osascript` in the parent module, where clicks are not delivered. A denied authorization is
//! respected and posts nothing. The delegate is installed on the UI thread while the app starts. Rune core does
//! not install a `UNUserNotificationCenter` delegate on macOS (its remote-notification hooks are
//! iOS-only), so there is nothing to chain with.

use std::ffi::{CStr, CString};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Once, OnceLock};

use block2::{Block, DynBlock, RcBlock};
use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject, Bool, NSObject};
use objc2::{ClassType, class, define_class, msg_send};

#[link(name = "UserNotifications", kind = "framework")]
unsafe extern "C" {}

// UNAuthorizationOptionSound | UNAuthorizationOptionAlert.
const AUTH_ALERT_SOUND: usize = (1 << 1) | (1 << 2);
// UNNotificationPresentationOptionSound | List | Banner: shown even while the app is active.
// Whether to post at all was already decided in `notifications.rs`.
const PRESENT_SOUND_LIST_BANNER: usize = (1 << 1) | (1 << 3) | (1 << 4);

static NEXT_ID: AtomicU64 = AtomicU64::new(1);
static INSTALL_DELEGATE: Once = Once::new();

/// A process-unique prefix (start time in nanoseconds and pid) so identifiers never collide with
/// notifications left by a previous launch.
fn process_id() -> &'static str {
    static PROCESS_ID: OnceLock<String> = OnceLock::new();
    PROCESS_ID.get_or_init(|| {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos());
        format!("{nanos}-{}", std::process::id())
    })
}

fn next_identifier() -> String {
    format!(
        "dev.paseo-rs.desktop.{}.{}",
        process_id(),
        NEXT_ID.fetch_add(1, Ordering::Relaxed)
    )
}

/// Whether a bundled delivery should fall back to `osascript`. A denied authorization posts
/// nothing; a granted authorization whose request could not be added falls back.
fn should_fallback_osascript(granted: bool, added: bool) -> bool {
    granted && !added
}

fn objc_class(name: &CStr) -> Option<&'static AnyClass> {
    AnyClass::get(name)
}

fn bundled() -> bool {
    // SAFETY: `NSBundle.mainBundle` and `bundleIdentifier` are thread-safe Foundation getters.
    unsafe {
        let bundle: *mut AnyObject = msg_send![class!(NSBundle), mainBundle];
        if bundle.is_null() {
            return false;
        }
        let id: *mut AnyObject = msg_send![bundle, bundleIdentifier];
        !id.is_null()
    }
}

unsafe fn ns(s: &str) -> *mut AnyObject {
    let c = CString::new(s.replace('\0', "")).unwrap_or_default();
    // SAFETY: `c` is a NUL-terminated UTF-8 C string; the returned autoreleased `NSString` is
    // used inside the caller's autorelease pool.
    unsafe { msg_send![class!(NSString), stringWithUTF8String: c.as_ptr()] }
}

unsafe fn string(s: *mut AnyObject) -> Option<String> {
    if s.is_null() {
        return None;
    }
    // SAFETY: caller guarantees `s` is a live `NSString`; `UTF8String` returns a NUL-terminated
    // buffer valid for `s`'s lifetime (or null).
    let utf8: *const std::ffi::c_char = unsafe { msg_send![s, UTF8String] };
    // SAFETY: checked non-null; the buffer is NUL-terminated and owned by `s`.
    (!utf8.is_null()).then(|| {
        unsafe { CStr::from_ptr(utf8) }
            .to_string_lossy()
            .into_owned()
    })
}

/// Reads the string entries of a clicked notification's `userInfo`.
unsafe fn user_info(response: *mut AnyObject) -> Vec<(String, String)> {
    let mut pairs = Vec::new();
    // SAFETY: every object is checked for null before it is messaged; the response and its
    // notification objects are borrowed for the duration of the callback.
    unsafe {
        let notification: *mut AnyObject = msg_send![response, notification];
        if notification.is_null() {
            return pairs;
        }
        let request: *mut AnyObject = msg_send![notification, request];
        if request.is_null() {
            return pairs;
        }
        let content: *mut AnyObject = msg_send![request, content];
        if content.is_null() {
            return pairs;
        }
        let info: *mut AnyObject = msg_send![content, userInfo];
        if info.is_null() {
            return pairs;
        }
        let keys: *mut AnyObject = msg_send![info, allKeys];
        if keys.is_null() {
            return pairs;
        }
        let count: usize = msg_send![keys, count];
        let ns_string = class!(NSString);
        for i in 0..count {
            let key: *mut AnyObject = msg_send![keys, objectAtIndex: i];
            let value: *mut AnyObject = msg_send![info, objectForKey: key];
            let is_string = |object: *mut AnyObject| -> bool {
                !object.is_null() && msg_send![object, isKindOfClass: ns_string]
            };
            if is_string(key) && is_string(value) {
                pairs.push((
                    string(key).unwrap_or_default(),
                    string(value).unwrap_or_default(),
                ));
            }
        }
    }
    pairs
}

define_class!(
    // SAFETY: A stateless NSObject subclass; the center holds its delegate weakly and sends the
    // two optional delegate selectors from its own queue.
    #[unsafe(super(NSObject))]
    struct PaseoNotificationDelegate;

    impl PaseoNotificationDelegate {
        #[unsafe(method(userNotificationCenter:willPresentNotification:withCompletionHandler:))]
        fn will_present(
            &self,
            _center: &AnyObject,
            _notification: &AnyObject,
            completion: &DynBlock<dyn Fn(usize)>,
        ) {
            // The suppression rules in notifications.rs already decided whether to post.
            completion.call((PRESENT_SOUND_LIST_BANNER,));
        }

        #[unsafe(method(userNotificationCenter:didReceiveNotificationResponse:withCompletionHandler:))]
        fn did_receive(
            &self,
            _center: &AnyObject,
            response: &AnyObject,
            completion: &DynBlock<dyn Fn()>,
        ) {
            let handled = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                // SAFETY: `response` is the live response for this callback; `user_info` reads
                // borrowed objects inside an autorelease pool.
                objc2::rc::autoreleasepool(|_| {
                    let pairs = unsafe { user_info(std::ptr::from_ref(response).cast_mut()) };
                    super::clicked_pairs(&pairs);
                });
            }));
            let _ = handled;
            completion.call(());
        }
    }
);

/// Installs the notification delegate once, on the UI thread, when running from a bundle.
pub(super) fn prepare() {
    if !bundled() {
        return;
    }
    INSTALL_DELEGATE.call_once(|| {
        // SAFETY: bundled() passed, so the center exists; the center holds its delegate weakly, so
        // this one is leaked for the process lifetime.
        unsafe {
            let Some(center_class) = objc_class(c"UNUserNotificationCenter") else {
                return;
            };
            let center: *mut AnyObject = msg_send![center_class, currentNotificationCenter];
            if center.is_null() {
                return;
            }
            let delegate: *mut AnyObject = msg_send![PaseoNotificationDelegate::class(), new];
            if delegate.is_null() {
                return;
            }
            let _: () = msg_send![center, setDelegate: delegate];
        }
    });
}

unsafe fn request_authorization(
    center: *mut AnyObject,
    options: usize,
    done: &Block<dyn Fn(Bool, *mut AnyObject)>,
) {
    // SAFETY: `center` is a live notification center and `done` is a copied completion block.
    unsafe {
        let _: () = msg_send![
            center,
            requestAuthorizationWithOptions: options,
            completionHandler: done
        ];
    }
}

unsafe fn add_notification(
    center: *mut AnyObject,
    request: *mut AnyObject,
    done: &Block<dyn Fn(*mut AnyObject)>,
) {
    // SAFETY: `center` is a live notification center, `request` a live request, and `done` a
    // copied completion block.
    unsafe {
        let _: () = msg_send![
            center,
            addNotificationRequest: request,
            withCompletionHandler: done
        ];
    }
}

/// Posts through `UNUserNotificationCenter`. Returns false when the bundle or framework classes
/// are unavailable so the caller can fall back to `osascript` immediately; authorization and
/// delivery failures fall back asynchronously.
pub(super) fn post(title: &str, body: &str, target: Option<&super::NotificationTarget>) -> bool {
    if !bundled() {
        return false;
    }
    let Some(center_class) = objc_class(c"UNUserNotificationCenter") else {
        return false;
    };
    if objc_class(c"UNMutableNotificationContent").is_none()
        || objc_class(c"UNNotificationRequest").is_none()
    {
        return false;
    }
    prepare();
    let title = title.to_owned();
    let body = body.to_owned();
    let target = target.cloned();
    // SAFETY: the bundled check and class lookups passed; `center` is the process singleton.
    unsafe {
        let center: *mut AnyObject = msg_send![center_class, currentNotificationCenter];
        if center.is_null() {
            return false;
        }
        let done = RcBlock::new(move |granted: Bool, _error: *mut AnyObject| {
            let granted = granted.as_bool();
            let added = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                granted && add(&title, &body, target.as_ref())
            }))
            .unwrap_or(false);
            if should_fallback_osascript(granted, added) {
                super::post_osascript(&title, &body);
            }
        });
        request_authorization(center, AUTH_ALERT_SOUND, &done);
    }
    true
}

unsafe fn add(title: &str, body: &str, target: Option<&super::NotificationTarget>) -> bool {
    let Some(content_class) = objc_class(c"UNMutableNotificationContent") else {
        return false;
    };
    let Some(request_class) = objc_class(c"UNNotificationRequest") else {
        return false;
    };
    let Some(center_class) = objc_class(c"UNUserNotificationCenter") else {
        return false;
    };
    let mut added = true;
    // SAFETY: `title`, `body`, and `target` are borrowed for this call; every Objective-C message
    // uses a class checked above and stays inside an autorelease pool.
    unsafe {
        objc2::rc::autoreleasepool(|_| {
            let content: Retained<AnyObject> = msg_send![content_class, new];
            let content_ptr = Retained::as_ptr(&content).cast_mut();
            let _: () = msg_send![content_ptr, setTitle: ns(title)];
            let _: () = msg_send![content_ptr, setBody: ns(body)];
            if let Some(target) = target {
                let info = [
                    (super::SERVER_ID_KEY, target.server_id.as_str()),
                    (super::AGENT_ID_KEY, target.agent_id.as_str()),
                ];
                let keys: Vec<*mut AnyObject> = info.iter().map(|(key, _)| ns(key)).collect();
                let values: Vec<*mut AnyObject> = info.iter().map(|(_, value)| ns(value)).collect();
                let dictionary: *mut AnyObject = msg_send![
                    class!(NSDictionary),
                    dictionaryWithObjects: values.as_ptr(),
                    forKeys: keys.as_ptr(),
                    count: info.len()
                ];
                let _: () = msg_send![content_ptr, setUserInfo: dictionary];
            }
            if let Some(sound_class) = objc_class(c"UNNotificationSound") {
                let sound: *mut AnyObject = msg_send![sound_class, defaultSound];
                let _: () = msg_send![content_ptr, setSound: sound];
            }
            let id = next_identifier();
            let request: *mut AnyObject = msg_send![
                request_class,
                requestWithIdentifier: ns(&id),
                content: content_ptr,
                trigger: std::ptr::null::<AnyObject>()
            ];
            if request.is_null() {
                added = false;
                return;
            }
            let center: *mut AnyObject = msg_send![center_class, currentNotificationCenter];
            if center.is_null() {
                added = false;
                return;
            }
            let fallback_title = title.to_owned();
            let fallback_body = body.to_owned();
            let done = RcBlock::new(move |error: *mut AnyObject| {
                if !error.is_null() {
                    super::post_osascript(&fallback_title, &fallback_body);
                }
            });
            add_notification(center, request, &done);
        });
    }
    added
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn denied_authorization_never_falls_back_to_osascript() {
        assert!(!should_fallback_osascript(false, false));
        assert!(!should_fallback_osascript(false, true));
        assert!(!should_fallback_osascript(true, true));
        assert!(should_fallback_osascript(true, false));
    }

    #[test]
    fn notification_identifiers_are_unique_per_process() {
        let first = next_identifier();
        let second = next_identifier();
        assert_ne!(first, second);
        let prefix = format!("dev.paseo-rs.desktop.{}.", process_id());
        assert!(first.starts_with(&prefix), "{first}");
        assert!(second.starts_with(&prefix), "{second}");
        assert!(
            process_id().ends_with(&format!("-{}", std::process::id())),
            "{}",
            process_id()
        );
    }
}
