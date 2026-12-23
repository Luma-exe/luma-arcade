//! The app's own small menu, when the server's web client has no native
//! mode: Ctrl+Alt+Shift+M or holding Esc in the stream window opens it.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Choice {
    Stats,
    #[cfg_attr(not(windows), allow(dead_code))]
    Fullscreen,
    Exit,
}

pub use imp::show;

#[cfg(windows)]
mod imp {
    use super::Choice;
    use windows_sys::Win32::Foundation::{HWND, POINT};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, CreatePopupMenu, DestroyMenu, GetCursorPos, SetForegroundWindow, TrackPopupMenu, MF_SEPARATOR, MF_STRING, TPM_RETURNCMD,
        TPM_RIGHTBUTTON,
    };
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use winit::window::Window;

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn hwnd(window: &Window) -> Option<HWND> {
        match window.window_handle().ok()?.as_raw() {
            RawWindowHandle::Win32(h) => Some(h.hwnd.get() as HWND),
            _ => None,
        }
    }

    /// Shows the menu at the pointer and waits for a pick.
    pub fn show(window: &Window, stats_shown: bool) -> Option<Choice> {
        let hwnd = hwnd(window)?;
        let items = [
            (1usize, if stats_shown { "Hide stats" } else { "Show stats (in the title bar)" }),
            (2, "Fullscreen (F11)"),
            (0, ""),
            (3, "Exit stream"),
        ];
        // SAFETY: a popup menu owned by this function, shown on our own window.
        unsafe {
            let menu = CreatePopupMenu();
            if menu.is_null() {
                return None;
            }
            let labels: Vec<Vec<u16>> = items.iter().map(|(_, l)| wide(l)).collect();
            for ((id, _), label) in items.iter().zip(&labels) {
                if *id == 0 {
                    AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
                } else {
                    AppendMenuW(menu, MF_STRING, *id, label.as_ptr());
                }
            }
            let mut at = POINT { x: 0, y: 0 };
            GetCursorPos(&mut at);
            SetForegroundWindow(hwnd);
            let picked = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON, at.x, at.y, 0, hwnd, std::ptr::null());
            DestroyMenu(menu);
            match picked {
                1 => Some(Choice::Stats),
                2 => Some(Choice::Fullscreen),
                3 => Some(Choice::Exit),
                _ => None,
            }
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use super::Choice;
    use rfd::{MessageButtons, MessageDialog, MessageDialogResult};
    use winit::window::Window;

    /// Asks what to do and waits for a pick.
    pub fn show(_window: &Window, stats_shown: bool) -> Option<Choice> {
        const EXIT: &str = "Exit stream";
        const CLOSE: &str = "Keep playing";
        let stats = if stats_shown { "Hide stats" } else { "Show stats" };
        let picked = MessageDialog::new()
            .set_title("Luma Arcade")
            .set_description("F11 switches fullscreen on and off.")
            .set_buttons(MessageButtons::YesNoCancelCustom(stats.into(), EXIT.into(), CLOSE.into()))
            .show();
        match picked {
            MessageDialogResult::Custom(s) if s == stats => Some(Choice::Stats),
            MessageDialogResult::Custom(s) if s == EXIT => Some(Choice::Exit),
            MessageDialogResult::Yes => Some(Choice::Stats),
            MessageDialogResult::No => Some(Choice::Exit),
            _ => None,
        }
    }
}
