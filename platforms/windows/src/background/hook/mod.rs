//! The Win32 hooks that drive the engine, and the message pump they run on.
//!
//! Three OS callbacks feed the shell, one per module here: [`keyboard`] (the
//! keystrokes themselves), [`mouse`] (a click moves the caret), and [`foreground`]
//! (the focused app changed). All three are bare `extern "system"` functions with
//! no user pointer, so they reach the engine through
//! [`crate::shared::shell`]'s process-global state.
//!
//! [`access_keys`] is state the three share rather than a callback: whether a lone
//! Alt tap has handed the keys to the focused app's menus, which each hook can see
//! end in its own way.
//!
//! Everything runs on the background process's main thread, which must own a
//! message loop — `WH_KEYBOARD_LL` requires one, and the tray shares it.

mod access_keys;
mod foreground;
mod keyboard;
mod mouse;
mod settings_watch;
mod thread_message;
mod toggle;
mod watchdog;

use std::sync::atomic::AtomicBool;

use windows::Win32::UI::Accessibility::SetWinEventHook;
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, EVENT_SYSTEM_FOREGROUND, MSG, PM_REMOVE, PeekMessageW, PostQuitMessage,
    TranslateMessage, WINEVENT_OUTOFCONTEXT, WM_QUIT,
};

use crate::background::instance::{self, WaitKind};
use crate::background::tray;
use crate::ui;

pub use toggle::set_on_toggle;

/// Whether the focused window belongs to Funput itself. Written by [`foreground`],
/// read by [`keyboard`]: our own Settings fields compose in-process, so the global
/// hook must leave their keystrokes alone.
static FOREGROUND_IS_FUNPUT: AtomicBool = AtomicBool::new(false);

/// Install the hooks and tray on the current thread, then run their Win32 message
/// pump until the tray's Quit command posts `WM_QUIT`.
pub fn run() {
    unsafe {
        // Both low-level hooks, plus the timer that puts them back whenever Windows
        // drops them (see [`watchdog`]). A failed first install no longer ends the
        // process: at sign-in the system can be too busy to take the hook, and the
        // watchdog retries every couple of seconds until it does.
        if !watchdog::start() {
            eprintln!("Funput: keyboard hook not installed yet; the watchdog will retry");
        }
        // Also watch foreground changes for per-app VI/EN auto-switch. An OUT_OF_CONTEXT
        // WinEvent hook is delivered to this thread's message queue (same pump below),
        // so its callback shares the engine via `shell` with no extra synchronization.
        let _win_event = SetWinEventHook(
            EVENT_SYSTEM_FOREGROUND,
            EVENT_SYSTEM_FOREGROUND,
            None, // OUT_OF_CONTEXT: no DLL module
            Some(foreground::win_event_proc),
            0,
            0,
            WINEVENT_OUTOFCONTEXT,
        );

        // The tray lives on this thread too, so its menu/click messages flow through
        // the same pump and its events can be drained right after each dispatch.
        tray::install();

        // Wait on the activate Event, the current UI child, and the thread queue
        // together: a second Funput.exe launch must open Settings while the pump is
        // idle, and the Control Center reports the button the user pressed through
        // its exit code, which reaches us only by waiting on its handle.
        let mut msg = MSG::default();
        loop {
            // Re-read every turn: reaping one child can spawn the next (flyout →
            // Settings), so the handle to wait on changes as we go. While a child
            // runs, a timer follows the settings it writes for the tray icon; see
            // [`settings_watch`].
            let child = ui::current_child_handle();
            settings_watch::set_open(child.is_some());
            match instance::wait_activate_message_or_child(child) {
                WaitKind::Activate => {
                    ui::launch_settings(false);
                }
                WaitKind::ChildExited => {
                    ui::reap_ui_child();
                }
                WaitKind::Message => {
                    while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                        if msg.message == WM_QUIT {
                            watchdog::stop();
                            return;
                        }
                        if thread_message::handle(&msg) {
                            continue;
                        }
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                        tray::drain_events();
                    }
                }
                WaitKind::Failed => {
                    watchdog::stop();
                    return;
                }
            }
        }
    }
}

/// Stop the background message loop. Called on the hook/tray thread.
pub fn quit() {
    unsafe { PostQuitMessage(0) };
}
