//! Puts the menu into the title bar on Windows. The window keeps its normal
//! frame, so shadow, snapping, resizing and animations stay those of
//! Windows; only the strip at the top becomes part of the content.

use crate::*;
use slint::winit_030::winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::cell::RefCell;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::ScreenToClient;
use windows_sys::Win32::UI::Controls::WM_MOUSELEAVE;
use windows_sys::Win32::UI::HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{TME_LEAVE, TME_NONCLIENT, TRACKMOUSEEVENT, TrackMouseEvent};
use windows_sys::Win32::UI::Shell::{DefSubclassProc, SetWindowSubclass};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

/// Of the bar and of each window button, as in `menu.slint`.
const BAR: f32 = 36.0;
const BUTTON: f32 = 46.0;
/// Resizes the window at its upper edge.
const EDGE: f32 = 4.0;

const WM_NCMOUSELEAVE: u32 = 0x02A2;

thread_local! {
    static UI: RefCell<slint::Weak<MainWindow>> = RefCell::default();
}

fn state(f: impl FnOnce(AppState<'_>)) {
    if let Some(ui) = UI.with_borrow(|ui| ui.upgrade()) {
        f(ui.global::<AppState>());
    }
}

/// Returns false when the window does not exist yet.
pub fn install(ui: &MainWindow) -> bool {
    let handle = ui.window().window_handle();
    let Ok(handle) = handle.window_handle() else { return false };
    let RawWindowHandle::Win32(handle) = handle.as_raw() else { return false };
    let hwnd = handle.hwnd.get() as HWND;
    UI.set(ui.as_weak());
    // SAFETY: the handle belongs to a window of this thread, and `procedure`
    // stays valid as long as the program runs.
    unsafe {
        let (mut before, mut after) = (RECT::default(), RECT::default());
        GetClientRect(hwnd, &mut before);
        if SetWindowSubclass(hwnd, Some(procedure), 1, 0) == 0 {
            return false;
        }
        let keep = SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE;
        SetWindowPos(hwnd, std::ptr::null_mut(), 0, 0, 0, 0, keep | SWP_NOSIZE | SWP_FRAMECHANGED);
        // The content keeps the size it asked for; otherwise it would grow
        // by a title bar with each start.
        GetClientRect(hwnd, &mut after);
        if IsZoomed(hwnd) == 0 && after.bottom > before.bottom {
            let mut outer = RECT::default();
            GetWindowRect(hwnd, &mut outer);
            let height = outer.bottom - outer.top - (after.bottom - before.bottom);
            SetWindowPos(hwnd, std::ptr::null_mut(), 0, 0, outer.right - outer.left, height, keep);
        }
        let maximized = IsZoomed(hwnd) != 0;
        state(|s| {
            s.set_own_frame(true);
            s.set_maximized(maximized);
        });
    }
    true
}

unsafe extern "system" fn procedure(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM, _: usize, _: usize) -> LRESULT {
    // SAFETY: called by Windows with valid arguments for each message.
    unsafe {
        let next = || DefSubclassProc(hwnd, msg, w, l);
        match msg {
            WM_NCCALCSIZE if w != 0 => {
                let params = &mut *(l as *mut NCCALCSIZE_PARAMS);
                let top = params.rgrc[0].top;
                let result = next();
                // A maximized window is a frame larger than the screen.
                params.rgrc[0].top = top + if IsZoomed(hwnd) != 0 { frame(hwnd) } else { 0 };
                result
            }
            WM_NCHITTEST => {
                let hit = next();
                if hit != HTCLIENT as LRESULT { hit } else { hit_test(hwnd, l) as LRESULT }
            }
            WM_NCMOUSEMOVE => {
                let over = w as u32 == HTMAXBUTTON;
                if over {
                    let mut track = TRACKMOUSEEVENT {
                        cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE | TME_NONCLIENT,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    };
                    TrackMouseEvent(&mut track);
                }
                state(|s| s.set_maximize_hover(over));
                next()
            }
            WM_NCMOUSELEAVE | WM_MOUSELEAVE | WM_MOUSEMOVE => {
                state(|s| s.set_maximize_hover(false));
                next()
            }
            WM_NCLBUTTONDOWN | WM_NCRBUTTONDOWN | WM_NCLBUTTONDBLCLK => {
                state(|s| s.set_menu_open(-1));
                // Windows would draw its own old button here.
                if w as u32 == HTMAXBUTTON { 0 } else { next() }
            }
            WM_NCLBUTTONUP if w as u32 == HTMAXBUTTON => {
                let command = if IsZoomed(hwnd) != 0 { SC_RESTORE } else { SC_MAXIMIZE };
                PostMessageW(hwnd, WM_SYSCOMMAND, command as WPARAM, 0);
                0
            }
            WM_SIZE => {
                state(|s| s.set_maximized(w as u32 == SIZE_MAXIMIZED));
                next()
            }
            _ => next(),
        }
    }
}

/// The part of a maximized window that lies outside of the screen.
unsafe fn frame(hwnd: HWND) -> i32 {
    // SAFETY: plain queries of an existing window.
    unsafe {
        let dpi = GetDpiForWindow(hwnd);
        GetSystemMetricsForDpi(SM_CYSIZEFRAME, dpi) + GetSystemMetricsForDpi(SM_CXPADDEDBORDER, dpi)
    }
}

unsafe fn hit_test(hwnd: HWND, l: LPARAM) -> u32 {
    let mut p = POINT { x: (l & 0xFFFF) as i16 as i32, y: ((l >> 16) & 0xFFFF) as i16 as i32 };
    let mut client = RECT::default();
    // SAFETY: plain queries of an existing window.
    let (scale, zoomed) = unsafe {
        ScreenToClient(hwnd, &mut p);
        GetClientRect(hwnd, &mut client);
        (GetDpiForWindow(hwnd) as f32 / 96.0, IsZoomed(hwnd) != 0)
    };
    let mut menu = 0.0;
    state(|s| menu = s.get_menu_end());
    zone(p.x as f32 / scale, p.y as f32 / scale, client.right as f32 / scale, menu, zoomed)
}

/// What is at this place of the content, for Windows.
fn zone(x: f32, y: f32, width: f32, menu_end: f32, zoomed: bool) -> u32 {
    let from_right = width - x;
    if y >= BAR {
        HTCLIENT
    } else if y < EDGE && !zoomed {
        HTTOP
    } else if from_right <= BUTTON || (BUTTON * 2.0..BUTTON * 3.0).contains(&from_right) {
        HTCLIENT
    } else if from_right < BUTTON * 2.0 {
        // Shows the snap layouts of Windows 11.
        HTMAXBUTTON
    } else if (ICON..menu_end).contains(&x) {
        HTCLIENT
    } else {
        HTCAPTION
    }
}

/// The icon at the left moves the window, too.
const ICON: f32 = 36.0;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zones() {
        let at = |x, y| zone(x, y, 1000.0, 300.0, false);
        assert_eq!(at(500.0, 100.0), HTCLIENT);
        assert_eq!(at(500.0, 1.0), HTTOP);
        assert_eq!(zone(500.0, 1.0, 1000.0, 300.0, true), HTCAPTION);
        assert_eq!((at(10.0, 20.0), at(100.0, 20.0), at(500.0, 20.0)), (HTCAPTION, HTCLIENT, HTCAPTION));
        // Minimize, maximize, close.
        assert_eq!((at(870.0, 20.0), at(930.0, 20.0), at(980.0, 20.0)), (HTCLIENT, HTMAXBUTTON, HTCLIENT));
    }
}
