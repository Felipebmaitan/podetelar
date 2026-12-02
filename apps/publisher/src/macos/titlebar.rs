use eframe::egui::Color32;
use objc2::{
    DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send,
    rc::{Retained, Weak},
};
use objc2_app_kit::{
    NSAutoresizingMaskOptions, NSBezierPath, NSColor, NSView, NSWindow, NSWindowButton,
    NSWindowOrderingMode, NSWindowStyleMask,
};
use objc2_foundation::{NSPoint, NSRect};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::cell::Cell;

define_class!(
    #[unsafe(super(NSView))]
    #[name = "PodeTelarTitlebarTintView"]
    #[ivars = Cell<Color32>]
    struct TintView;

    impl TintView {
        #[unsafe(method(hitTest:))]
        fn hit_test(&self, _: NSPoint) -> *mut NSView {
            std::ptr::null_mut()
        }

        #[unsafe(method(drawRect:))]
        fn draw(&self, _: NSRect) {
            let [red, green, blue, alpha] = self.ivars().get().to_srgba_unmultiplied();
            NSColor::colorWithSRGBRed_green_blue_alpha(
                f64::from(red) / 255.0,
                f64::from(green) / 255.0,
                f64::from(blue) / 255.0,
                f64::from(alpha) / 255.0,
            )
            .setFill();
            // AppKit can pass a dirty rect that extends outside this view.
            NSBezierPath::fillRect(self.bounds());
        }
    }
);

pub(crate) struct Titlebar {
    window: Weak<NSWindow>,
    tint: Retained<TintView>,
}

impl Titlebar {
    pub(crate) fn new(context: &eframe::CreationContext<'_>) -> Option<Self> {
        let mtm = MainThreadMarker::new()?;
        let handle = context.window_handle().ok()?;
        let RawWindowHandle::AppKit(handle) = handle.as_raw() else {
            return None;
        };
        // The borrowed eframe window handle keeps the AppKit view valid here,
        // and all AppKit access is on the main thread.
        let view = unsafe { handle.ns_view.cast::<NSView>().as_ref() };
        let window = view.window()?;
        let tint = TintView::alloc(mtm).set_ivars(Cell::new(Color32::BLACK));
        // Initialize the NSView superclass with the subclass's ivars in place.
        let tint: Retained<TintView> =
            unsafe { msg_send![super(tint), initWithFrame: NSRect::ZERO] };
        tint.setAutoresizingMask(
            NSAutoresizingMaskOptions::ViewWidthSizable
                | NSAutoresizingMaskOptions::ViewHeightSizable,
        );
        Some(Self {
            window: Weak::from_retained(&window),
            tint,
        })
    }

    pub(crate) fn update(&self, color: Color32) {
        let parent = self.window.load().and_then(|window| tint_parent(&window));
        // AppKit owns both views' hierarchy on this thread. Fullscreen can
        // replace the title bar, so check the parent before reusing the tint.
        let current = unsafe { self.tint.superview() };
        if current.as_deref().map(std::ptr::from_ref) != parent.as_deref().map(std::ptr::from_ref) {
            self.tint.removeFromSuperview();
            if let Some(parent) = parent {
                self.tint.setFrame(parent.bounds());
                parent.addSubview_positioned_relativeTo(
                    &self.tint,
                    NSWindowOrderingMode::Below,
                    None,
                );
            }
        }

        if self.tint.ivars().replace(color) != color {
            self.tint.setNeedsDisplay(true);
        }
    }
}

fn tint_parent(window: &NSWindow) -> Option<Retained<NSView>> {
    if window.styleMask().contains(NSWindowStyleMask::FullScreen) {
        return None;
    }
    let button = window.standardWindowButton(NSWindowButton::CloseButton)?;
    if !button
        .window()
        .as_deref()
        .is_some_and(|owner| std::ptr::eq(owner, window))
    {
        return None;
    }
    // The live window owns the native button and its container.
    let parent = unsafe { button.superview()? };
    let bounds = parent.convertRect_toView(parent.bounds(), None);
    let window_size = window.frame().size;
    let content_top = window.contentLayoutRect().max().y;
    // Only paint if the button's container is the entire native title bar.
    // Other layouts retain AppKit's default appearance.
    (bounds.size.height > 0.0
        && bounds.origin.x.abs() <= 1.0
        && (bounds.size.width - window_size.width).abs() <= 1.0
        && (bounds.origin.y - content_top).abs() <= 1.0
        && (bounds.max().y - window_size.height).abs() <= 1.0)
        .then_some(parent)
}
