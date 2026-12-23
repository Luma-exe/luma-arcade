//! The Edit menu: on a Mac, Cmd+C, Cmd+V and friends only work in a web view
//! when the app's menu has them. winit's own menu has only the app's items.

use objc2::runtime::Sel;
use objc2::{sel, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{NSApplication, NSMenu, NSMenuItem};
use objc2_foundation::NSString;

pub fn add_edit_menu() {
    let Some(mtm) = MainThreadMarker::new() else { return };
    let Some(bar) = NSApplication::sharedApplication(mtm).mainMenu() else { return };
    let title = NSString::from_str("Edit");
    let menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), &title);
    let items: [(&str, Sel, &str); 6] = [
        ("Undo", sel!(undo:), "z"),
        ("Redo", sel!(redo:), "Z"),
        ("Cut", sel!(cut:), "x"),
        ("Copy", sel!(copy:), "c"),
        ("Paste", sel!(paste:), "v"),
        ("Select All", sel!(selectAll:), "a"),
    ];
    for (name, action, key) in items {
        // SAFETY: standard responder actions, answered by whatever has the focus.
        let item = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(NSMenuItem::alloc(mtm), &NSString::from_str(name), Some(action), &NSString::from_str(key))
        };
        menu.addItem(&item);
    }
    let holder = NSMenuItem::new(mtm);
    holder.setTitle(&title);
    holder.setSubmenu(Some(&menu));
    bar.addItem(&holder);
}
