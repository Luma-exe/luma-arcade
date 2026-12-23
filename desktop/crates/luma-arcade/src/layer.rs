//! What differs between Windows, macOS and Linux about the web views: laying
//! one over the video so that only parts of it show and take the mouse, and
//! passing messages to a page.
//!
//! - Windows: a WebView2 child window, its window region cut to the boxes.
//! - macOS: a WKWebView inside a view of ours that lets clicks outside the
//!   boxes through to the video.
//! - Linux: a WebKitGTK window inside ours (X11, or XWayland), cut to the
//!   boxes with the Shape extension. X11 can't blend a child window with the
//!   video behind it, so an open panel is cut to its own box too (`cover`).

use anyhow::{Context, Result};
use serde_json::Value;
use winit::window::Window;
use wry::{WebView, WebViewBuilder};

/// Gives pages the message channel WebView2 has (`window.chrome.webview`),
/// which is what the server's web client talks to.
#[cfg(not(windows))]
const CHANNEL: &str = r#"(() => {
  if (window.chrome && window.chrome.webview) return;
  const events = new EventTarget();
  const webview = {
    postMessage: (m) => window.ipc.postMessage(typeof m === "string" ? m : JSON.stringify(m)),
    addEventListener: events.addEventListener.bind(events),
    removeEventListener: events.removeEventListener.bind(events),
  };
  window.chrome = Object.assign(window.chrome || {}, { webview });
  Object.defineProperty(window, "__lumaPost", { value: (data) => events.dispatchEvent(new MessageEvent("message", { data })) });
})()"#;

/// What every web view of ours gets on this system.
pub fn prepare<'a>(builder: WebViewBuilder<'a>, browser_args: &str) -> WebViewBuilder<'a> {
    #[cfg(windows)]
    {
        use wry::WebViewBuilderExtWindows;
        builder.with_additional_browser_args(browser_args)
    }
    #[cfg(not(windows))]
    {
        let _ = browser_args;
        builder.with_initialization_script(CHANNEL)
    }
}

/// Posts `message` to a page of ours (its "message" event gets the object).
pub fn post_json(webview: &WebView, message: &Value) {
    #[cfg(windows)]
    {
        use wry::WebViewExtWindows;
        let text: Vec<u16> = message.to_string().encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: `text` is a NUL-terminated UTF-16 string that outlives the call.
        let result = unsafe { webview.webview().PostWebMessageAsJson(windows_core::PCWSTR(text.as_ptr())) };
        if let Err(e) = result {
            log::debug!("couldn't post to the page: {e}");
        }
    }
    #[cfg(not(windows))]
    if let Err(e) = webview.evaluate_script(&format!("window.__lumaPost && window.__lumaPost({message})")) {
        log::debug!("couldn't post to the page: {e}");
    }
}

pub use imp::Layer;

#[cfg(windows)]
mod imp {
    use super::*;
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::Graphics::Gdi::{CombineRgn, CreateRectRgn, DeleteObject, SetWindowRgn, RGN_OR};
    use wry::WebViewExtWindows;

    pub struct Layer {
        hwnd: HWND,
    }

    impl Layer {
        pub fn build(builder: WebViewBuilder, window: &Window) -> Result<(WebView, Layer)> {
            let webview = builder.build_as_child(window).context("creating the quick controls layer")?;
            let hwnd = webview.hwnd().0 as _;
            Ok((webview, Layer { hwnd }))
        }

        pub fn show_all(&self) {
            // SAFETY: our own child window; a null region means the whole window.
            unsafe {
                SetWindowRgn(self.hwnd, std::ptr::null_mut(), 1);
            }
        }

        /// Only these boxes ([left, top, right, bottom], physical pixels) show and take the mouse.
        pub fn show_only(&self, rects: &[[i32; 4]]) {
            // SAFETY: plain GDI region calls on our own child window; the system
            // owns the region after SetWindowRgn succeeds.
            unsafe {
                let region = CreateRectRgn(0, 0, 0, 0);
                for r in rects {
                    let part = CreateRectRgn(r[0], r[1], r[2], r[3]);
                    CombineRgn(region, region, part, RGN_OR);
                    DeleteObject(part);
                }
                if SetWindowRgn(self.hwnd, region, 1) == 0 {
                    DeleteObject(region);
                }
            }
        }

        pub fn focus_page(&self, webview: &WebView) {
            let _ = webview.focus();
        }

        pub fn focus_game(&self, webview: &WebView) {
            let _ = webview.focus_parent();
        }
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::ptr::NonNull;

    use objc2::rc::Retained;
    use objc2::{define_class, msg_send, DefinedClass, MainThreadMarker, MainThreadOnly};
    use objc2_app_kit::{NSAutoresizingMaskOptions, NSView};
    use objc2_foundation::{NSPoint, NSRect};
    use winit::raw_window_handle::{AppKitWindowHandle, HandleError, HasWindowHandle, RawWindowHandle, WindowHandle};

    #[derive(Default)]
    pub struct Boxes {
        all: Cell<bool>,
        rects: RefCell<Vec<[i32; 4]>>,
    }

    define_class!(
        // Holds the web view; a click outside the boxes isn't for it, so
        // AppKit gives it to the video behind.
        #[unsafe(super(NSView))]
        #[thread_kind = MainThreadOnly]
        #[ivars = Boxes]
        struct Holder;

        impl Holder {
            #[unsafe(method_id(hitTest:))]
            fn hit_test(&self, point: NSPoint) -> Option<Retained<NSView>> {
                // `point` is in the parent's coordinates.
                // SAFETY: the superview is alive while it asks us.
                let parent = unsafe { self.superview() };
                let p = self.convertPoint_fromView(point, parent.as_deref());
                let scale = self.window().map_or(1.0, |w| w.backingScaleFactor());
                let top = if self.isFlipped() { p.y } else { self.bounds().size.height - p.y };
                let (x, y) = ((p.x * scale) as i32, (top * scale) as i32);
                let boxes = self.ivars();
                let ours = boxes.all.get() || boxes.rects.borrow().iter().any(|r| x >= r[0] && x < r[2] && y >= r[1] && y < r[3]);
                if ours {
                    // SAFETY: NSView's own implementation.
                    unsafe { msg_send![super(self), hitTest: point] }
                } else {
                    None
                }
            }
        }
    );

    impl Holder {
        fn new(mtm: MainThreadMarker, frame: NSRect) -> Retained<Self> {
            let this = Self::alloc(mtm).set_ivars(Boxes::default());
            // SAFETY: NSView's designated initializer.
            unsafe { msg_send![super(this), initWithFrame: frame] }
        }
    }

    impl HasWindowHandle for Layer {
        fn window_handle(&self) -> Result<WindowHandle<'_>, HandleError> {
            let view = NonNull::from(&*self.holder).cast();
            // SAFETY: the view lives as long as the layer.
            Ok(unsafe { WindowHandle::borrow_raw(RawWindowHandle::AppKit(AppKitWindowHandle::new(view))) })
        }
    }

    pub struct Layer {
        holder: Retained<Holder>,
        game: Retained<NSView>,
    }

    impl Layer {
        pub fn build(builder: WebViewBuilder, window: &Window) -> Result<(WebView, Layer)> {
            let mtm = MainThreadMarker::new().context("not on the main thread")?;
            let RawWindowHandle::AppKit(handle) = window.window_handle()?.as_raw() else { anyhow::bail!("not an AppKit window") };
            // SAFETY: winit's content view, alive as long as its window.
            let game: Retained<NSView> = unsafe { Retained::retain(handle.ns_view.as_ptr().cast()) }.context("the window has no view")?;
            let holder = Holder::new(mtm, game.bounds());
            holder.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable);
            game.addSubview(&holder);
            let layer = Layer { holder, game };
            let webview = builder.build_as_child(&layer).context("creating the quick controls layer")?;
            Ok((webview, layer))
        }

        pub fn show_all(&self) {
            self.holder.ivars().all.set(true);
        }

        /// Only these boxes take the mouse; the page itself is transparent.
        pub fn show_only(&self, rects: &[[i32; 4]]) {
            let boxes = self.holder.ivars();
            boxes.all.set(false);
            *boxes.rects.borrow_mut() = rects.to_vec();
        }

        pub fn focus_page(&self, webview: &WebView) {
            let _ = webview.focus();
        }

        pub fn focus_game(&self, _webview: &WebView) {
            if let Some(window) = self.game.window() {
                window.makeFirstResponder(Some(&self.game));
            }
        }
    }

    impl Drop for Layer {
        fn drop(&mut self) {
            self.holder.removeFromSuperview();
        }
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use super::*;
    use gtk::prelude::*;
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use wry::WebViewExtUnix;
    use x11rb::connection::Connection;
    use x11rb::protocol::shape::{ConnectionExt as _, SK, SO};
    use x11rb::protocol::xproto::{ClipOrdering, ConnectionExt as _, InputFocus, Rectangle};
    use x11rb::rust_connection::RustConnection;

    pub struct Layer {
        x: RustConnection,
        /// The window wry made for the page, and the stream window it is in.
        page: u32,
        game: u32,
    }

    impl Layer {
        pub fn build(builder: WebViewBuilder, window: &Window) -> Result<(WebView, Layer)> {
            let RawWindowHandle::Xlib(handle) = window.window_handle()?.as_raw() else { anyhow::bail!("not an X11 window") };
            let webview = builder.build_as_child(window).context("creating the quick controls layer")?;
            let holder = webview.webview().toplevel().and_then(|t| t.window()).context("the page has no window")?;
            let page = holder.downcast_ref::<gdkx11::X11Window>().context("the page isn't in an X11 window")?.xid() as u32;
            // GTK's connection made it: the server has to know it before ours asks about it.
            holder.display().sync();
            let (x, _) = x11rb::connect(None).context("connecting to the X server")?;
            Ok((webview, Layer { x, page, game: handle.window as u32 }))
        }

        pub fn show_all(&self) {
            // (No shape: the whole window.)
            let _ = self.x.shape_mask(SO::SET, SK::BOUNDING, self.page, 0, 0, x11rb::NONE);
            let _ = self.x.flush();
        }

        /// Only these boxes show and take the mouse.
        pub fn show_only(&self, rects: &[[i32; 4]]) {
            let clamp = |v: i32| v.clamp(0, i16::MAX as i32);
            let rects: Vec<Rectangle> = rects
                .iter()
                .map(|r| {
                    let (x, y) = (clamp(r[0]), clamp(r[1]));
                    Rectangle { x: x as i16, y: y as i16, width: (clamp(r[2]) - x).max(0) as u16, height: (clamp(r[3]) - y).max(0) as u16 }
                })
                .collect();
            let _ = self.x.shape_rectangles(SO::SET, SK::BOUNDING, ClipOrdering::UNSORTED, self.page, 0, 0, &rects);
            let _ = self.x.flush();
        }

        fn give_focus(&self, window: u32) {
            let _ = self.x.set_input_focus(InputFocus::PARENT, window, x11rb::CURRENT_TIME);
            let _ = self.x.flush();
        }

        pub fn focus_page(&self, webview: &WebView) {
            self.give_focus(self.page);
            let _ = webview.focus();
        }

        pub fn focus_game(&self, _webview: &WebView) {
            self.give_focus(self.game);
        }
    }
}
