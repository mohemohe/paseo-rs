//! Main-thread AppKit and WebKit calls for the wry browser backend.

use std::{
    cell::Cell,
    time::{SystemTime, UNIX_EPOCH},
};

use block2::{DynBlock, RcBlock};
use objc2::{
    ClassType, DefinedClass, MainThreadOnly, define_class, msg_send,
    rc::Retained,
    runtime::{Bool, NSObject, NSObjectProtocol, ProtocolObject, Sel},
    sel,
};
use objc2_app_kit::{
    NSBitmapImageFileType, NSBitmapImageRep, NSDeleteFunctionKey, NSDownArrowFunctionKey,
    NSEndFunctionKey, NSEvent, NSEventModifierFlags, NSEventType, NSHomeFunctionKey, NSImage,
    NSLeftArrowFunctionKey, NSPageDownFunctionKey, NSPageUpFunctionKey, NSResponder,
    NSRightArrowFunctionKey, NSUpArrowFunctionKey,
};
use objc2_foundation::{
    NSDictionary, NSError, NSNotFound, NSPoint, NSProcessInfo, NSRange, NSRect, NSSize, NSString,
};
use objc2_web_kit::{WKFrameInfo, WKSnapshotConfiguration, WKUIDelegate, WKWebView};
use paseo_protocol::browser::{BrowserDialogAction, BrowserDialogType};

use super::{
    InputModifiers, MouseButton, NativeDialog, NativeInput, ScreenshotError, ScreenshotImage,
    WebviewEvent, WebviewEventSink,
};

pub(super) fn take_screenshot(
    webview: &WKWebView,
    rect: Option<[f64; 4]>,
    done: impl Fn(Result<ScreenshotImage, ScreenshotError>) + 'static,
) {
    let configuration = rect.map(|[x, y, width, height]| {
        let rect = NSRect::new(NSPoint::new(x, y), NSSize::new(width, height));
        // SAFETY: The live WKWebView supplies the main-thread marker. Both setters
        // take values on a newly created, exclusively configured snapshot object.
        unsafe {
            let configuration = WKSnapshotConfiguration::new(webview.mtm());
            configuration.setRect(rect);
            configuration.setAfterScreenUpdates(true);
            configuration
        }
    });
    let done = Cell::new(Some(done));
    let completion = RcBlock::new(move |image: *mut NSImage, error: *mut NSError| {
        let Some(done) = done.take() else { return };
        // SAFETY: WebKit passes nullable, borrowed objects valid for the duration
        // of this main-thread callback. Only owned bytes or text escape it.
        let (image, error) = unsafe { (image.as_ref(), error.as_ref()) };
        done(match (image, error) {
            (_, Some(error)) => Err(ScreenshotError::Failed(
                error.localizedDescription().to_string(),
            )),
            (None, None) => Err(ScreenshotError::NoFrame),
            (Some(image), None) => encode_png(image),
        });
    });
    // SAFETY: Called on the view's main thread with a live optional configuration.
    // WebKit copies the correctly typed heap block for asynchronous completion.
    unsafe {
        webview
            .takeSnapshotWithConfiguration_completionHandler(configuration.as_deref(), &completion);
    }
}

fn encode_png(image: &NSImage) -> Result<ScreenshotImage, ScreenshotError> {
    let size = image.size();
    if size.width <= 0. || size.height <= 0. {
        return Err(ScreenshotError::NoFrame);
    }
    let tiff = image
        .TIFFRepresentation()
        .ok_or_else(|| ScreenshotError::Failed("Could not encode snapshot as TIFF".into()))?;
    let bitmap = NSBitmapImageRep::imageRepWithData(&tiff)
        .ok_or_else(|| ScreenshotError::Failed("Could not decode snapshot bitmap".into()))?;
    let width = u32::try_from(bitmap.pixelsWide()).unwrap_or_default();
    let height = u32::try_from(bitmap.pixelsHigh()).unwrap_or_default();
    if width == 0 || height == 0 {
        return Err(ScreenshotError::NoFrame);
    }
    // SAFETY: The empty dictionary contains no keys or values of an invalid
    // type and lives through the synchronous PNG conversion.
    let png = unsafe {
        bitmap.representationUsingType_properties(NSBitmapImageFileType::PNG, &NSDictionary::new())
    }
    .map(|data| data.to_vec())
    .filter(|bytes| !bytes.is_empty())
    .ok_or_else(|| ScreenshotError::Failed("Could not encode snapshot as PNG".into()))?;
    Ok(ScreenshotImage { png, width, height })
}

fn modifier_flags(modifiers: InputModifiers) -> NSEventModifierFlags {
    let mut flags = NSEventModifierFlags::empty();
    flags.set(NSEventModifierFlags::Option, modifiers.alt);
    flags.set(NSEventModifierFlags::Control, modifiers.control);
    flags.set(NSEventModifierFlags::Command, modifiers.meta);
    flags.set(NSEventModifierFlags::Shift, modifiers.shift);
    flags
}

fn window_point(webview: &WKWebView, x: f64, y: f64) -> NSPoint {
    let bounds = webview.bounds();
    let y = if webview.isFlipped() {
        y
    } else {
        bounds.size.height - y
    };
    let point = NSPoint::new(bounds.origin.x + x, bounds.origin.y + y);
    webview.convertPoint_toView(point, None)
}

fn key_mapping(key: &str) -> Result<(u16, char), String> {
    let (code, scalar) = match key {
        "Enter" => (36, '\r' as u32),
        "Tab" => (48, '\t' as u32),
        " " | "Space" => (49, ' ' as u32),
        "Backspace" => (51, 0x7f),
        "Delete" => (117, NSDeleteFunctionKey),
        "Escape" => (53, 0x1b),
        "ArrowLeft" => (123, NSLeftArrowFunctionKey),
        "ArrowRight" => (124, NSRightArrowFunctionKey),
        "ArrowDown" => (125, NSDownArrowFunctionKey),
        "ArrowUp" => (126, NSUpArrowFunctionKey),
        "Home" => (115, NSHomeFunctionKey),
        "End" => (119, NSEndFunctionKey),
        "PageUp" => (116, NSPageUpFunctionKey),
        "PageDown" => (121, NSPageDownFunctionKey),
        _ => {
            let mut chars = key.chars();
            return match (chars.next(), chars.next()) {
                (Some(ch), None) => Ok((0, ch)),
                _ => Err(format!("unsupported key: {key}")),
            };
        }
    };
    char::from_u32(scalar)
        .map(|ch| (code, ch))
        .ok_or_else(|| format!("unsupported key: {key}"))
}

fn send_key(
    webview: &WKWebView,
    window_number: isize,
    key: &str,
    modifiers: InputModifiers,
) -> Result<(), String> {
    let (code, ch) = key_mapping(key)?;
    let characters = NSString::from_str(&ch.to_string());
    let location = window_point(webview, 0., 0.);
    let event = |kind| {
        NSEvent::keyEventWithType_location_modifierFlags_timestamp_windowNumber_context_characters_charactersIgnoringModifiers_isARepeat_keyCode(
            kind,
            location,
            modifier_flags(modifiers),
            NSProcessInfo::processInfo().systemUptime(),
            window_number,
            None,
            &characters,
            &characters,
            false,
            code,
        )
        .ok_or("Could not create key event")
    };
    let down = event(NSEventType::KeyDown)?;
    let up = event(NSEventType::KeyUp)?;
    webview.keyDown(&down);
    webview.keyUp(&up);
    Ok(())
}

const NO_WINDOW: &str = "Webview is not attached to a window";

pub(super) fn send_input(webview: &WKWebView, input: &[NativeInput]) -> Result<(), String> {
    use MouseButton::{Left, Middle, Right};
    use NSEventType as Event;

    type MouseDispatch = (Event, fn(&NSResponder, &NSEvent));

    let window = webview.window().ok_or(NO_WINDOW)?;
    let window_number = window.windowNumber();
    for item in input {
        let (x, y, modifiers, count, pressure, mouse) = match *item {
            NativeInput::Key { ref key, modifiers } => {
                send_key(webview, window_number, key, modifiers)?;
                continue;
            }
            NativeInput::MouseMove {
                x,
                y,
                pressed,
                modifiers,
            } => {
                let mouse: MouseDispatch = match pressed {
                    None => (Event::MouseMoved, NSResponder::mouseMoved),
                    Some(Left) => (Event::LeftMouseDragged, NSResponder::mouseDragged),
                    Some(Right) => (Event::RightMouseDragged, NSResponder::rightMouseDragged),
                    Some(Middle) => (Event::OtherMouseDragged, NSResponder::otherMouseDragged),
                };
                (
                    x,
                    y,
                    modifiers,
                    0,
                    if pressed.is_some() { 1. } else { 0. },
                    mouse,
                )
            }
            NativeInput::MouseDown {
                x,
                y,
                button,
                click_count,
                modifiers,
            } => {
                let mouse: MouseDispatch = match button {
                    Left => (Event::LeftMouseDown, NSResponder::mouseDown),
                    Right => (Event::RightMouseDown, NSResponder::rightMouseDown),
                    Middle => (Event::OtherMouseDown, NSResponder::otherMouseDown),
                };
                (x, y, modifiers, click_count, 1., mouse)
            }
            NativeInput::MouseUp {
                x,
                y,
                button,
                click_count,
                modifiers,
            } => {
                let mouse: MouseDispatch = match button {
                    Left => (Event::LeftMouseUp, NSResponder::mouseUp),
                    Right => (Event::RightMouseUp, NSResponder::rightMouseUp),
                    Middle => (Event::OtherMouseUp, NSResponder::otherMouseUp),
                };
                (x, y, modifiers, click_count, 0., mouse)
            }
        };
        let (kind, deliver) = mouse;
        let event = NSEvent::mouseEventWithType_location_modifierFlags_timestamp_windowNumber_context_eventNumber_clickCount_pressure(
            kind,
            window_point(webview, x, y),
            modifier_flags(modifiers),
            NSProcessInfo::processInfo().systemUptime(),
            window_number,
            None,
            0,
            count as isize,
            pressure,
        )
        .ok_or("Could not create mouse event")?;
        deliver(webview, &event);
    }
    Ok(())
}

pub(super) fn insert_text(webview: &WKWebView, text: &str) -> Result<(), String> {
    let _window = webview.window().ok_or(NO_WINDOW)?;
    if !webview.respondsToSelector(sel!(insertText:replacementRange:)) {
        return Err("Webview does not support text insertion".into());
    }
    let text = NSString::from_str(text);
    let range = NSRange::new(NSNotFound as usize, 0);
    // SAFETY: The attached main-thread view responds to the NSTextInputClient
    // selector (id, NSRange) -> void. The NSString is live for the entire call.
    unsafe {
        let _: () = msg_send![webview, insertText: &*text, replacementRange: range];
    }
    Ok(())
}

pub(super) struct DialogIvars {
    inner: Option<Retained<ProtocolObject<dyn WKUIDelegate>>>,
    capture: Cell<bool>,
    events: WebviewEventSink,
}

define_class!(
    // SAFETY: This main-thread NSObject subclass owns its Rust ivars and uses
    // NSObject's initializer. All delegate calls run on WebKit's UI thread.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = DialogIvars]
    pub(super) struct DialogProxy;

    // SAFETY: NSObject provides the protocol. The override preserves its BOOL(SEL) ABI.
    unsafe impl NSObjectProtocol for DialogProxy {
        #[unsafe(method(respondsToSelector:))]
        fn responds_to_selector(&self, selector: Sel) -> bool {
            Self::class().responds_to(selector)
                || self.ivars().inner.as_ref().is_some_and(|inner| inner.respondsToSelector(selector))
        }
    }

    impl DialogProxy {
        // SAFETY: NSObject's forwarding hook returns a nullable, autoreleased
        // object. method_id handles that ownership convention for the clone.
        #[unsafe(method_id(forwardingTargetForSelector:))]
        fn forwarding_target(
            &self,
            selector: Sel,
        ) -> Option<Retained<ProtocolObject<dyn WKUIDelegate>>> {
            if Self::class().responds_to(selector) {
                None
            } else {
                self.ivars().inner.as_ref()
                    .filter(|inner| inner.respondsToSelector(selector))
                    .cloned()
            }
        }

        // SAFETY: This WebKit SPI takes a view, message, frame and void (^)(BOOL).
        // All arguments are borrowed only until we complete the request inline.
        #[unsafe(method(_webView:runBeforeUnloadConfirmPanelWithMessage:initiatedByFrame:completionHandler:))]
        fn before_unload(
            &self,
            _view: &WKWebView,
            message: &NSString,
            _frame: &WKFrameInfo,
            complete: &DynBlock<dyn Fn(Bool)>,
        ) {
            let accept = !self.ivars().capture.get();
            let action = if accept {
                BrowserDialogAction::Accepted
            } else {
                BrowserDialogAction::Dismissed
            };
            self.emit(BrowserDialogType::BeforeUnload, message, None, action);
            complete.call((Bool::new(accept),));
        }
    }

    // SAFETY: Selectors and argument types match WKUIDelegate, including the
    // nullable prompt default. Each borrowed block is invoked exactly once inline.
    unsafe impl WKUIDelegate for DialogProxy {
        #[unsafe(method(webView:runJavaScriptAlertPanelWithMessage:initiatedByFrame:completionHandler:))]
        fn alert(
            &self,
            _view: &WKWebView,
            message: &NSString,
            _frame: &WKFrameInfo,
            complete: &DynBlock<dyn Fn()>,
        ) {
            self.emit(BrowserDialogType::Alert, message, None, BrowserDialogAction::Accepted);
            complete.call(());
        }

        #[unsafe(method(webView:runJavaScriptConfirmPanelWithMessage:initiatedByFrame:completionHandler:))]
        fn confirm(
            &self,
            _view: &WKWebView,
            message: &NSString,
            _frame: &WKFrameInfo,
            complete: &DynBlock<dyn Fn(Bool)>,
        ) {
            self.emit(BrowserDialogType::Confirm, message, None, BrowserDialogAction::Dismissed);
            complete.call((Bool::NO,));
        }

        #[unsafe(method(webView:runJavaScriptTextInputPanelWithPrompt:defaultText:initiatedByFrame:completionHandler:))]
        fn prompt(
            &self,
            _view: &WKWebView,
            prompt: &NSString,
            default_text: Option<&NSString>,
            _frame: &WKFrameInfo,
            complete: &DynBlock<dyn Fn(*mut NSString)>,
        ) {
            self.emit(BrowserDialogType::Prompt, prompt, default_text, BrowserDialogAction::Dismissed);
            complete.call((std::ptr::null_mut(),));
        }
    }
);

impl DialogProxy {
    pub(super) fn install(webview: &WKWebView, events: WebviewEventSink) -> Retained<Self> {
        // SAFETY: The view was just built by wry on the main thread. The getter
        // returns a retained reference to its conforming UI delegate, if present.
        let inner = unsafe { webview.UIDelegate() };
        let proxy = Self::alloc(webview.mtm()).set_ivars(DialogIvars {
            inner,
            capture: Cell::new(false),
            events,
        });
        // SAFETY: All ivars are initialized before calling NSObject's designated
        // initializer on the newly allocated main-thread subclass.
        let proxy: Retained<Self> = unsafe { msg_send![super(proxy), init] };
        // SAFETY: The proxy implements WKUIDelegate and the backend keeps it
        // alive alongside the webview, whose delegate reference is weak.
        unsafe { webview.setUIDelegate(Some(ProtocolObject::from_ref(&*proxy))) };
        proxy
    }

    pub(super) fn set_capture(&self, active: bool) {
        self.ivars().capture.set(active);
    }

    fn emit(
        &self,
        kind: BrowserDialogType,
        message: &NSString,
        default_text: Option<&NSString>,
        action: BrowserDialogAction,
    ) {
        (self.ivars().events)(WebviewEvent::Dialog(NativeDialog {
            kind,
            message: message.to_string(),
            default_value: default_text.map(ToString::to_string),
            action,
            timestamp_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64,
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::{InputModifiers, NSEventModifierFlags as Flags, key_mapping, modifier_flags};

    #[test]
    fn maps_dom_keys_and_rejects_unknown_names() {
        for (key, code, ch) in [
            ("Enter", 36, '\r'),
            ("Tab", 48, '\t'),
            (" ", 49, ' '),
            ("Space", 49, ' '),
            ("Backspace", 51, '\u{7f}'),
            ("Delete", 117, '\u{f728}'),
            ("Escape", 53, '\u{1b}'),
            ("ArrowLeft", 123, '\u{f702}'),
            ("ArrowRight", 124, '\u{f703}'),
            ("ArrowDown", 125, '\u{f701}'),
            ("ArrowUp", 126, '\u{f700}'),
            ("Home", 115, '\u{f729}'),
            ("End", 119, '\u{f72b}'),
            ("PageUp", 116, '\u{f72c}'),
            ("PageDown", 121, '\u{f72d}'),
            ("a", 0, 'a'),
            ("字", 0, '字'),
        ] {
            assert_eq!(key_mapping(key), Ok((code, ch)), "{key}");
        }
        for key in ["", "F1", "abc"] {
            assert_eq!(key_mapping(key), Err(format!("unsupported key: {key}")));
        }
    }

    #[test]
    fn maps_modifiers_independently() {
        let mut modifiers = InputModifiers::default();
        assert_eq!(modifier_flags(modifiers), Flags::empty());
        modifiers.alt = true;
        assert_eq!(modifier_flags(modifiers), Flags::Option);
        modifiers.meta = true;
        assert_eq!(modifier_flags(modifiers), Flags::Option | Flags::Command);
        modifiers.control = true;
        assert_eq!(
            modifier_flags(modifiers),
            Flags::Option | Flags::Command | Flags::Control
        );
        modifiers.shift = true;
        assert_eq!(
            modifier_flags(modifiers),
            Flags::Option | Flags::Command | Flags::Control | Flags::Shift
        );
    }
}
