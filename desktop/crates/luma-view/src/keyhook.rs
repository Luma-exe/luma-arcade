//! The keys Windows keeps for itself (the Windows key, Alt+Tab, Alt+Esc,
//! Ctrl+Esc) while the game has the mouse and keyboard, like the browser's
//! Keyboard Lock in fullscreen.
//!
//! It is a low-level keyboard hook, so it only exists between capturing and
//! releasing the input: [`KeyboardHook`] is created when the game takes the
//! mouse and dropped on focus loss, when the side panel opens and when the
//! stream ends. It also checks for every key that the stream window is in
//! front, lives on a thread of its own (a busy window can't slow the user's
//! typing down) and goes with the process, so no exit leaves it behind.

use winit::keyboard::KeyCode;

/// The Windows key codes this is about.
const VK_TAB: u32 = 0x09;
const VK_ESCAPE: u32 = 0x1B;
const VK_LWIN: u32 = 0x5B;
const VK_RWIN: u32 = 0x5C;

/// Which keys go to the game instead of Windows.
#[derive(Default)]
struct Filter {
    /// Taken on the way down, so their release is taken too (and only theirs:
    /// Windows must see the release of every key it saw go down).
    taken: Vec<u32>,
}

impl Filter {
    /// `Some` takes the key away from Windows and gives it to the game.
    fn key(&mut self, vk: u32, down: bool, alt: bool, ctrl: bool, ours: bool) -> Option<KeyCode> {
        let code = match vk {
            VK_LWIN => KeyCode::SuperLeft,
            VK_RWIN => KeyCode::SuperRight,
            VK_TAB => KeyCode::Tab,
            VK_ESCAPE => KeyCode::Escape,
            _ => return None,
        };
        if !down {
            let i = self.taken.iter().position(|k| *k == vk)?;
            self.taken.remove(i);
            return Some(code);
        }
        let system = match vk {
            VK_LWIN | VK_RWIN => true,
            VK_TAB => alt,
            _ => alt || ctrl,
        };
        if !ours || !system {
            return None;
        }
        if !self.taken.contains(&vk) {
            self.taken.push(vk);
        }
        Some(code)
    }
}

pub use imp::KeyboardHook;

#[cfg(windows)]
mod imp {
    use super::*;
    use std::cell::RefCell;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{mpsc, Arc};
    use std::thread::JoinHandle;

    use windows_sys::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
    use windows_sys::Win32::System::Threading::GetCurrentThreadId;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_CONTROL};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, GetForegroundWindow, GetMessageW, PeekMessageW, PostThreadMessageW, SetWindowsHookExW, UnhookWindowsHookEx, HC_ACTION,
        KBDLLHOOKSTRUCT, LLKHF_ALTDOWN, LLKHF_UP, MSG, PM_NOREMOVE, WH_KEYBOARD_LL, WM_QUIT,
    };

    struct State {
        filter: Filter,
        window: isize,
        active: Arc<AtomicBool>,
        send: Box<dyn Fn(KeyCode, bool)>,
    }

    thread_local! {
        /// Low-level hooks are called on the thread that set them.
        static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
    }

    /// Set while the game has the input; dropping it gives the keys back.
    pub struct KeyboardHook {
        active: Arc<AtomicBool>,
        thread_id: u32,
        thread: Option<JoinHandle<()>>,
    }

    impl KeyboardHook {
        /// `window`: the stream window's HWND. `send` gets each taken key.
        pub fn install(window: isize, send: impl Fn(KeyCode, bool) + Send + 'static) -> Option<KeyboardHook> {
            let active = Arc::new(AtomicBool::new(true));
            let (ready_tx, ready) = mpsc::channel();
            let on = active.clone();
            let thread = std::thread::Builder::new()
                .name("luma-keys".into())
                .spawn(move || {
                    STATE.with(|s| *s.borrow_mut() = Some(State { filter: Filter::default(), window, active: on, send: Box::new(send) }));
                    // SAFETY: plain hook and message calls on this thread; the
                    // hook is removed before the thread (and STATE) goes.
                    unsafe {
                        let mut msg: MSG = std::mem::zeroed();
                        // Gives the thread its message queue, for WM_QUIT below.
                        PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_NOREMOVE);
                        let hook = SetWindowsHookExW(WH_KEYBOARD_LL, Some(on_key), std::ptr::null_mut(), 0);
                        let _ = ready_tx.send((!hook.is_null()).then(|| GetCurrentThreadId()));
                        if hook.is_null() {
                            return;
                        }
                        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {}
                        UnhookWindowsHookEx(hook);
                    }
                })
                .ok()?;
            match ready.recv().ok().flatten() {
                Some(thread_id) => Some(KeyboardHook { active, thread_id, thread: Some(thread) }),
                None => {
                    log::warn!("couldn't take Alt+Tab and the Windows key for the game");
                    None
                }
            }
        }
    }

    impl Drop for KeyboardHook {
        fn drop(&mut self) {
            self.active.store(false, Ordering::Release);
            // SAFETY: the thread runs its message loop until this arrives.
            unsafe { PostThreadMessageW(self.thread_id, WM_QUIT, 0, 0) };
            if let Some(t) = self.thread.take() {
                let _ = t.join();
            }
        }
    }

    unsafe extern "system" fn on_key(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        if code == HC_ACTION as i32 {
            // SAFETY: for HC_ACTION, lparam points at the key's data.
            let key = unsafe { &*(lparam as *const KBDLLHOOKSTRUCT) };
            let down = key.flags & LLKHF_UP == 0;
            let alt = key.flags & LLKHF_ALTDOWN != 0;
            // SAFETY: no arguments to get wrong.
            let (ctrl, front) = unsafe { (GetAsyncKeyState(VK_CONTROL as i32) < 0, GetForegroundWindow() as isize) };
            let taken = STATE.with(|s| {
                let Ok(mut s) = s.try_borrow_mut() else { return false };
                let Some(s) = s.as_mut() else { return false };
                let ours = s.active.load(Ordering::Acquire) && front == s.window;
                match s.filter.key(key.vkCode, down, alt, ctrl, ours) {
                    Some(code) => {
                        (s.send)(code, down);
                        true
                    }
                    None => false,
                }
            });
            if taken {
                return 1;
            }
        }
        // SAFETY: passes the call on unchanged.
        unsafe { CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam) }
    }
}

#[cfg(not(windows))]
mod imp {
    use super::*;

    /// macOS and Linux keep their own shortcuts.
    pub struct KeyboardHook;

    impl KeyboardHook {
        pub fn install(_window: isize, _send: impl Fn(KeyCode, bool) + Send + 'static) -> Option<KeyboardHook> {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn takes_only_what_windows_would_keep() {
        let mut f = Filter::default();
        assert_eq!(f.key(VK_LWIN, true, false, false, true), Some(KeyCode::SuperLeft));
        assert_eq!(f.key(VK_LWIN, false, false, false, true), Some(KeyCode::SuperLeft));
        assert_eq!(f.key(VK_TAB, true, true, false, true), Some(KeyCode::Tab));
        assert_eq!(f.key(VK_ESCAPE, true, false, true, true), Some(KeyCode::Escape));
        // Plain Tab, Esc and letters reach the window by themselves.
        let mut f = Filter::default();
        assert_eq!(f.key(VK_TAB, true, false, false, true), None);
        assert_eq!(f.key(VK_TAB, false, false, false, true), None);
        assert_eq!(f.key(VK_ESCAPE, true, false, false, true), None);
        assert_eq!(f.key(0x41, true, true, true, true), None);
    }

    #[test]
    fn never_splits_a_press_from_its_release() {
        // Went down in another window: Windows gets the release.
        let mut f = Filter::default();
        assert_eq!(f.key(VK_LWIN, true, false, false, false), None);
        assert_eq!(f.key(VK_LWIN, false, false, false, true), None);
        // Went down in the game: so does the release, whoever has the focus by then.
        assert!(f.key(VK_RWIN, true, false, false, true).is_some());
        assert!(f.key(VK_RWIN, true, false, false, true).is_some());
        assert_eq!(f.key(VK_RWIN, false, false, false, false), Some(KeyCode::SuperRight));
        assert_eq!(f.key(VK_RWIN, false, false, false, true), None);
    }

    #[cfg(windows)]
    #[test]
    fn hook_comes_and_goes() {
        for _ in 0..3 {
            let hook = KeyboardHook::install(1, |_, _| {});
            drop(hook);
        }
    }
}
