//! Text in the clipboard of the system.

pub struct Clipboard(Kind);

enum Kind {
    System(arboard::Clipboard),
    /// Through the window's own connection, which every desktop allows.
    #[cfg(target_os = "linux")]
    Wayland(smithay_clipboard::Clipboard),
}

impl Clipboard {
    /// On Wayland it must exist before the key that copies is pressed, and be
    /// dropped before the window's connection is closed.
    pub fn new(window: &slint::Window) -> anyhow::Result<Clipboard> {
        #[cfg(target_os = "linux")]
        {
            use slint::winit_030::winit::raw_window_handle::{HasDisplayHandle, RawDisplayHandle};
            let handle = window.window_handle();
            if let Ok(RawDisplayHandle::Wayland(h)) = handle.display_handle().map(|h| h.as_raw()) {
                // SAFETY: the display lives until the event loop ends, and
                // `main` drops the clipboard right after it.
                return Ok(Clipboard(Kind::Wayland(unsafe { smithay_clipboard::Clipboard::new(h.display.as_ptr()) })));
            }
        }
        let _ = window;
        Ok(Clipboard(Kind::System(arboard::Clipboard::new()?)))
    }

    pub fn set_text(&mut self, text: String) -> anyhow::Result<()> {
        match &mut self.0 {
            Kind::System(c) => c.set_text(text)?,
            #[cfg(target_os = "linux")]
            Kind::Wayland(c) => c.store(text),
        }
        Ok(())
    }

    pub fn text(&mut self) -> Option<String> {
        match &mut self.0 {
            Kind::System(c) => c.get_text().ok(),
            #[cfg(target_os = "linux")]
            Kind::Wayland(c) => c.load().ok(),
        }
    }
}
