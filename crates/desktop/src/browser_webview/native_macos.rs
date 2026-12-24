//! Main-thread AppKit and WebKit calls for the wry browser backend.

use std::{
    cell::Cell,
    time::{SystemTime, UNIX_EPOCH},
};

use block2::{DynBlock, RcBlock};
use objc2::{
    AnyThread, ClassType, DefinedClass, MainThreadOnly, define_class, msg_send,
    rc::Retained,
    runtime::{Bool, NSObject, NSObjectProtocol, ProtocolObject, Sel},
    sel,
};
use objc2_app_kit::{
    NSBitmapImageFileType, NSBitmapImageRep, NSCompositingOperation, NSDeleteFunctionKey,
    NSDeviceRGBColorSpace, NSDownArrowFunctionKey, NSEndFunctionKey, NSEvent, NSEventModifierFlags,
    NSEventType, NSGraphicsContext, NSHomeFunctionKey, NSImage, NSLeftArrowFunctionKey,
    NSPageDownFunctionKey, NSPageUpFunctionKey, NSRightArrowFunctionKey, NSUpArrowFunctionKey,
    NSView,
};
use objc2_foundation::{
    NSData, NSDictionary, NSError, NSNotFound, NSPoint, NSProcessInfo, NSRange, NSRect, NSSize,
    NSString, NSURL,
};
use objc2_web_kit::{WKFrameInfo, WKSnapshotConfiguration, WKUIDelegate, WKWebView};
use paseo_protocol::browser::{BrowserDialogAction, BrowserDialogType};

use super::{
    Document, InputModifiers, MouseButton, NativeDialog, NativeInput, ScreenshotError,
    ScreenshotImage, ScreenshotTarget, WebviewEvent, WebviewEventSink,
};

// WebKit can preserve lone JavaScript surrogates that have no UTF-8 encoding.
fn decode_string(value: &NSString) -> String {
    let units: Vec<_> = (0..value.length())
        .map(|i| value.characterAtIndex(i))
        .collect();
    String::from_utf16_lossy(&units)
}

/// A view that cuts off the one inside of it.
pub(super) struct Clip(Retained<NSView>);

impl Clip {
    /// Puts itself where the view is, with the view inside.
    pub(super) fn around(webview: &WKWebView) -> Result<Self, String> {
        // SAFETY: Reading the hierarchy of a live view on the main thread.
        let parent = unsafe { webview.superview() }.ok_or("The document has no window")?;
        let view = NSView::initWithFrame(NSView::alloc(webview.mtm()), webview.frame());
        view.setClipsToBounds(true);
        view.setHidden(true);
        parent.addSubview(&view);
        view.addSubview(webview);
        Ok(Self(view))
    }

    /// Window-local logical points from the top left.
    pub(super) fn set_bounds(&self, [x, y, width, height]: [f32; 4]) {
        // SAFETY: As above.
        let Some(parent) = (unsafe { self.0.superview() }) else {
            return;
        };
        let y = if parent.isFlipped() {
            f64::from(y)
        } else {
            parent.frame().size.height - f64::from(y) - f64::from(height)
        };
        let size = NSSize::new(width.into(), height.into());
        let frame = NSRect::new(NSPoint::new(x.into(), y), size);
        self.0.setFrame(frame);
    }

    pub(super) fn set_visible(&self, visible: bool) {
        self.0.setHidden(!visible);
    }
}

impl Drop for Clip {
    fn drop(&mut self) {
        self.0.removeFromSuperview();
    }
}

pub(super) fn load_document(
    webview: &WKWebView,
    document: &Document,
    url: &str,
) -> Result<(), String> {
    let url = NSURL::URLWithString(&NSString::from_str(url)).ok_or("Invalid document URL")?;
    // SAFETY: The arguments outlive the call, which copies what it keeps.
    let navigation = unsafe {
        webview.loadData_MIMEType_characterEncodingName_baseURL(
            &NSData::with_bytes(&document.bytes),
            &NSString::from_str(&document.media_type),
            &NSString::from_str("utf-8"),
            &url,
        )
    };
    navigation
        .map(drop)
        .ok_or("Cannot load the document".into())
}

pub(super) fn take_screenshot(
    webview: &WKWebView,
    target: ScreenshotTarget,
    done: impl Fn(Result<ScreenshotImage, ScreenshotError>) + 'static,
) {
    let (configuration, clip) = if let ScreenshotTarget::FullDocument(size) = target {
        // SAFETY: The live view supplies the main-thread marker.
        let configuration = unsafe { WKSnapshotConfiguration::new(webview.mtm()) };
        if !configuration.respondsToSelector(sel!(_setUsesContentsRect:)) {
            done(Err(ScreenshotError::FullPageUnsupported));
            return;
        }
        // SAFETY: Checked the macOS 15+ void (BOOL) setter on this instance.
        unsafe {
            let _: () = msg_send![&*configuration, _setUsesContentsRect: Bool::YES];
        }
        // FullContentRect ignores rect and snapshotWidth. WebKit sizes the
        // NSImage in backing pixels, so apply the CSS limit at the same scale.
        let pixels =
            webview.convertSizeToBacking(NSSize::new(size.width.into(), size.height.into()));
        (Some(configuration), Some((pixels, size)))
    } else {
        (None, None)
    };
    let done = Cell::new(Some(done));
    let completion = RcBlock::new(move |image: *mut NSImage, error: *mut NSError| {
        let Some(done) = done.take() else { return };
        // SAFETY: WebKit passes nullable, borrowed objects valid for the duration
        // of this main-thread callback. Only owned bytes or text escape it.
        let (image, error) = unsafe { (image.as_ref(), error.as_ref()) };
        done(match (image, error) {
            (_, Some(error)) => Err(ScreenshotError::Failed(decode_string(
                &error.localizedDescription(),
            ))),
            (None, None) => Err(ScreenshotError::NoFrame),
            (Some(image), None) => screenshot(image, clip),
        });
    });
    // SAFETY: Called on the view's main thread with a live optional configuration.
    // WebKit copies the correctly typed heap block for asynchronous completion.
    unsafe {
        webview
            .takeSnapshotWithConfiguration_completionHandler(configuration.as_deref(), &completion);
    }
}

fn rgba_bitmap(size: NSSize) -> Result<Retained<NSBitmapImageRep>, ScreenshotError> {
    // SAFETY: Null planes let AppKit allocate the 8-bit RGBA storage and
    // choose the row stride. NSDeviceRGBColorSpace is an AppKit constant.
    unsafe {
        NSBitmapImageRep::initWithBitmapDataPlanes_pixelsWide_pixelsHigh_bitsPerSample_samplesPerPixel_hasAlpha_isPlanar_colorSpaceName_bytesPerRow_bitsPerPixel(
            NSBitmapImageRep::alloc(), std::ptr::null_mut(), size.width as isize,
            size.height as isize, 8, 4, true, false, NSDeviceRGBColorSpace, 0, 0,
        )
    }.ok_or_else(|| ScreenshotError::Failed("Could not allocate snapshot crop".into()))
}

fn crop_top_left(
    image: &NSImage,
    clip: NSSize,
) -> Result<Retained<NSBitmapImageRep>, ScreenshotError> {
    let bitmap = rgba_bitmap(clip)?;
    let context = NSGraphicsContext::graphicsContextWithBitmapImageRep(&bitmap)
        .ok_or_else(|| ScreenshotError::Failed("Could not create snapshot context".into()))?;
    // AppKit's source origin is bottom-left. Copy pixel-for-pixel without
    // scaling the part of the document beyond the limit into the result.
    let source = NSRect::new(NSPoint::new(0., image.size().height - clip.height), clip);
    NSGraphicsContext::saveGraphicsState_class();
    NSGraphicsContext::setCurrentContext(Some(&context));
    image.drawAtPoint_fromRect_operation_fraction(
        NSPoint::new(0., 0.),
        source,
        NSCompositingOperation::Copy,
        1.,
    );
    NSGraphicsContext::restoreGraphicsState_class();
    Ok(bitmap)
}

fn screenshot(
    image: &NSImage,
    clip: Option<(NSSize, super::FullDocumentSize)>,
) -> Result<ScreenshotImage, ScreenshotError> {
    let mut shot = encode_png(image, clip.map(|(pixels, _)| pixels))?;
    // WebKit returns backing pixels, but full-page responses use CSS units.
    if let Some((pixels, css)) = clip {
        shot.width = (f64::from(shot.width) * f64::from(css.width) / pixels.width).ceil() as u32;
        shot.height =
            (f64::from(shot.height) * f64::from(css.height) / pixels.height).ceil() as u32;
    }
    Ok(shot)
}

fn encode_png(image: &NSImage, clip: Option<NSSize>) -> Result<ScreenshotImage, ScreenshotError> {
    let size = image.size();
    if size.width <= 0. || size.height <= 0. {
        return Err(ScreenshotError::NoFrame);
    }
    // An independently scrolling body can exceed WebKit's frame bounds.
    let bounds =
        clip.map(|limit| NSSize::new(size.width.min(limit.width), size.height.min(limit.height)));
    let bitmap = match bounds {
        Some(clip) if size != clip => crop_top_left(image, clip)?,
        _ => {
            let tiff = image.TIFFRepresentation().ok_or_else(|| {
                ScreenshotError::Failed("Could not encode snapshot as TIFF".into())
            })?;
            NSBitmapImageRep::imageRepWithData(&tiff)
                .ok_or_else(|| ScreenshotError::Failed("Could not decode snapshot bitmap".into()))?
        }
    };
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

// macOS US-ANSI virtual key codes. Shifted characters share the physical key.
fn printable_code(ch: char) -> Option<u16> {
    Some(match ch {
        '`' | '~' => 50,
        '1' | '!' => 18,
        '2' | '@' => 19,
        '3' | '#' => 20,
        '4' | '$' => 21,
        '5' | '%' => 23,
        '6' | '^' => 22,
        '7' | '&' => 26,
        '8' | '*' => 28,
        '9' | '(' => 25,
        '0' | ')' => 29,
        '-' | '_' => 27,
        '=' | '+' => 24,
        'q' | 'Q' => 12,
        'w' | 'W' => 13,
        'e' | 'E' => 14,
        'r' | 'R' => 15,
        't' | 'T' => 17,
        'y' | 'Y' => 16,
        'u' | 'U' => 32,
        'i' | 'I' => 34,
        'o' | 'O' => 31,
        'p' | 'P' => 35,
        '[' | '{' => 33,
        ']' | '}' => 30,
        '\\' | '|' => 42,
        'a' | 'A' => 0,
        's' | 'S' => 1,
        'd' | 'D' => 2,
        'f' | 'F' => 3,
        'g' | 'G' => 5,
        'h' | 'H' => 4,
        'j' | 'J' => 38,
        'k' | 'K' => 40,
        'l' | 'L' => 37,
        ';' | ':' => 41,
        '\'' | '"' => 39,
        'z' | 'Z' => 6,
        'x' | 'X' => 7,
        'c' | 'C' => 8,
        'v' | 'V' => 9,
        'b' | 'B' => 11,
        'n' | 'N' => 45,
        'm' | 'M' => 46,
        ',' | '<' => 43,
        '.' | '>' => 47,
        '/' | '?' => 44,
        _ => return None,
    })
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
            return key
                .chars()
                .next()
                .filter(|ch| ch.len_utf8() == key.len())
                .and_then(|ch| printable_code(ch).map(|code| (code, ch)))
                .ok_or_else(|| format!("unsupported key: {key}"));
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

const MIDDLE_UNSUPPORTED: &str = "middle button is not supported by native input";

// The caller retries the whole batch synthetically. Reject unsupported input
// before sending even the first event.
fn validate_input(input: &[NativeInput]) -> Result<(), String> {
    for item in input {
        let button = match item {
            NativeInput::MouseMove { pressed, .. } => *pressed,
            NativeInput::MouseDown { button, .. } | NativeInput::MouseUp { button, .. } => {
                Some(*button)
            }
            NativeInput::Key { .. } => None,
        };
        if button == Some(MouseButton::Middle) {
            return Err(MIDDLE_UNSUPPORTED.into());
        }
    }
    for item in input {
        if let NativeInput::Key { key, .. } = item {
            key_mapping(key)?;
        }
    }
    Ok(())
}

pub(super) fn send_input(webview: &WKWebView, input: &[NativeInput]) -> Result<(), String> {
    use MouseButton::{Left, Middle, Right};
    use NSEventType as Event;

    type MouseDispatch = (Event, fn(&WKWebView, &NSEvent));

    validate_input(input)?;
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
                    None => {
                        // WebKit's tracking-area observer owns mouseMoved:, not the view.
                        if !webview.respondsToSelector(sel!(_simulateMouseMove:)) {
                            return Err("Webview does not support _simulateMouseMove:".into());
                        }
                        (Event::MouseMoved, |view, event| {
                            // SAFETY: Checked this view's void (NSEvent *) SPI above.
                            // The event stays live throughout the main-thread call.
                            unsafe {
                                let _: () = msg_send![view, _simulateMouseMove: event];
                            }
                        })
                    }
                    Some(Left) => (Event::LeftMouseDragged, |v, e| v.mouseDragged(e)),
                    Some(Right) => (Event::RightMouseDragged, |v, e| v.rightMouseDragged(e)),
                    Some(Middle) => return Err(MIDDLE_UNSUPPORTED.into()),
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
                    Left => (Event::LeftMouseDown, |v, e| v.mouseDown(e)),
                    Right => (Event::RightMouseDown, |v, e| v.rightMouseDown(e)),
                    Middle => return Err(MIDDLE_UNSUPPORTED.into()),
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
                    Left => (Event::LeftMouseUp, |v, e| v.mouseUp(e)),
                    Right => (Event::RightMouseUp, |v, e| v.rightMouseUp(e)),
                    Middle => return Err(MIDDLE_UNSUPPORTED.into()),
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

fn before_unload_response(capturing: bool) -> (BrowserDialogAction, Bool) {
    if capturing {
        (BrowserDialogAction::Dismissed, Bool::NO)
    } else {
        (BrowserDialogAction::Accepted, Bool::YES)
    }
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
            let (action, accept) = before_unload_response(self.ivars().capture.get());
            self.emit(BrowserDialogType::BeforeUnload, message, None, action);
            complete.call((accept,));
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
            message: decode_string(message),
            default_value: default_text.map(decode_string),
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
    use super::{
        InputModifiers, MouseButton, NSEventModifierFlags as Flags, NativeInput, key_mapping,
        modifier_flags, validate_input,
    };

    #[test]
    fn document_png_clips_to_top_left_without_scaling_or_padding() {
        use super::{
            AnyThread, NSBitmapImageRep, NSImage, NSSize, encode_png, rgba_bitmap, screenshot,
        };
        use objc2_foundation::NSData;
        use std::ptr::NonNull;

        let size = NSSize::new(2., 2.);
        let bitmap = rgba_bitmap(size).unwrap();
        for y in 0..2 {
            for x in 0..2 {
                let mut pixel: [usize; 4] = if (x, y) == (0, 0) {
                    [255; 4]
                } else {
                    [0, 0, 0, 255]
                };
                // SAFETY: One sample per RGBA channel, within this 2x2 bitmap.
                unsafe { bitmap.setPixel_atX_y(NonNull::from(&mut pixel).cast(), x, y) };
            }
        }
        let image = NSImage::initWithSize(NSImage::alloc(), size);
        image.addRepresentation(&bitmap);
        let shot = encode_png(&image, Some(NSSize::new(1., 1.))).unwrap();
        assert_eq!((shot.width, shot.height), (1, 1));
        let decoded = NSBitmapImageRep::imageRepWithData(&NSData::with_bytes(&shot.png)).unwrap();
        let mut pixel = [0usize; 4];
        assert!(decoded.samplesPerPixel() <= 4);
        // SAFETY: The output buffer holds every sample of the single pixel.
        unsafe { decoded.getPixel_atX_y(NonNull::from(&mut pixel).cast(), 0, 0) };
        assert!(
            pixel[0] > 250,
            "expected white top-left pixel, got {pixel:?}"
        );
        let css = crate::browser_webview::FullDocumentSize {
            width: 1,
            height: 3,
        };
        let shot = screenshot(&image, Some((NSSize::new(2., 6.), css))).unwrap();
        assert_eq!((shot.width, shot.height), (1, 1));
        let decoded = NSBitmapImageRep::imageRepWithData(&NSData::with_bytes(&shot.png)).unwrap();
        assert_eq!((decoded.pixelsWide(), decoded.pixelsHigh()), (2, 2));
    }

    #[test]
    fn before_unload_cancels_only_during_capture() {
        use super::{Bool, BrowserDialogAction, before_unload_response};
        assert_eq!(
            before_unload_response(true),
            (BrowserDialogAction::Dismissed, Bool::NO)
        );
        assert_eq!(
            before_unload_response(false),
            (BrowserDialogAction::Accepted, Bool::YES)
        );
    }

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
        ] {
            assert_eq!(key_mapping(key), Ok((code, ch)), "{key}");
        }
        for key in ["", "F1", "abc", "字", "😀"] {
            assert_eq!(key_mapping(key), Err(format!("unsupported key: {key}")));
        }
    }

    #[test]
    fn maps_printable_keys_in_virtual_code_order() {
        // Gaps include ISO section, Return, Tab and Space.
        for keys in [
            "asdfhgzxcv bqweryt123465=97-80]ou[ip lj'k;\\,/nm.  `",
            "ASDFHGZXCV BQWERYT!@#$^%+(&_*)}OU{IP LJ\"K:|<?NM>  ~",
        ] {
            for (code, ch) in keys.chars().enumerate() {
                if ch != ' ' {
                    assert_eq!(key_mapping(&ch.to_string()), Ok((code as u16, ch)), "{ch}");
                }
            }
        }
    }

    #[test]
    fn rejects_middle_button_anywhere_in_batch() {
        let modifiers = InputModifiers::default();
        let first = NativeInput::MouseMove {
            x: 0.,
            y: 0.,
            pressed: None,
            modifiers,
        };
        assert_eq!(validate_input(std::slice::from_ref(&first)), Ok(()));
        let button = MouseButton::Middle;
        for event in [
            NativeInput::MouseMove {
                x: 1.,
                y: 1.,
                pressed: Some(button),
                modifiers,
            },
            NativeInput::MouseDown {
                x: 1.,
                y: 1.,
                button,
                click_count: 1,
                modifiers,
            },
            NativeInput::MouseUp {
                x: 1.,
                y: 1.,
                button,
                click_count: 1,
                modifiers,
            },
        ] {
            assert_eq!(
                validate_input(&[first.clone(), event]),
                Err("middle button is not supported by native input".into())
            );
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
