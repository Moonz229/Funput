//! Keeps the low-level hooks installed for the whole session.
//!
//! Windows removes a `WH_KEYBOARD_LL` / `WH_MOUSE_LL` hook *silently* when its
//! callback overruns `LowLevelHooksTimeout` (see [`super::toggle`]). Nothing
//! reports it: the tray icon stays, Settings still opens, but no key reaches the
//! engine again until Funput is restarted. Right after sign-in is when this bites
//! most — dozens of startup apps compete for the CPU and Explorer answers tray
//! calls slowly, so a callback can wait past the limit through no fault of its own.
//! The first install can fail at that moment too, which used to end the process.
//!
//! There is no API that says whether a hook is still installed, so this watches
//! for the symptom instead: Windows saw input (`GetLastInputInfo`) that none of our
//! hooks did. Every hook callback stamps the event time on entry, before anything
//! else, so a live hook keeps the stamp current. When input is newer than the stamp
//! by more than [`GRACE_MS`], the hooks are put back.
//!
//! Reinstalling is harmless when it was not needed — the case of another app's
//! hook swallowing input before ours, or of input on the secure desktop. Both hooks
//! are swapped on this thread between two pump turns, so no callback can run while
//! old and new are both installed and see one key twice.

use std::cell::Cell;
use std::sync::atomic::{AtomicU32, Ordering};

use windows::Win32::Foundation::HINSTANCE;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
use windows::Win32::UI::WindowsAndMessaging::{
    HHOOK, KillTimer, SetTimer, SetWindowsHookExW, UnhookWindowsHookEx, WH_KEYBOARD_LL, WH_MOUSE_LL,
};

use super::{keyboard, mouse};

/// How often to compare. Cheap: one syscall and an atomic load.
const INTERVAL_MS: u32 = 2_000;

/// How far input may run ahead of the stamp before the hooks count as gone. Wide
/// enough for a callback still in flight at the moment of the check.
const GRACE_MS: u32 = 1_000;

/// Event time (`GetTickCount` clock, as `KBDLLHOOKSTRUCT::time` and
/// `LASTINPUTINFO::dwTime` both use) of the last event any of our hooks saw.
static LAST_SEEN: AtomicU32 = AtomicU32::new(0);

thread_local! {
    static KEYBOARD: Cell<HHOOK> = Cell::new(HHOOK::default());
    static MOUSE: Cell<HHOOK> = Cell::new(HHOOK::default());
    static TIMER: Cell<usize> = const { Cell::new(0) };
}

/// Called first thing in every hook callback, with the event's own timestamp.
#[inline]
pub(super) fn note_alive(event_time: u32) {
    LAST_SEEN.store(event_time, Ordering::Relaxed);
}

/// Install both hooks and start watching them. Returns whether the keyboard hook
/// is in; if not, the watchdog keeps retrying rather than giving up.
pub(super) fn start() -> bool {
    LAST_SEEN.store(last_input().unwrap_or(0), Ordering::Relaxed);
    let ok = install();
    // SAFETY: a null window makes this a thread timer on the hook pump, which
    // hands its `WM_TIMER` to [`deliver`]. Zero means refused: the hooks then live
    // as before, unwatched.
    let id = unsafe { SetTimer(None, 0, INTERVAL_MS, None) };
    if id == 0 {
        eprintln!("Funput: failed to arm the hook watchdog");
    }
    TIMER.with(|t| t.set(id));
    ok
}

/// Stop watching and take the hooks out (on quit).
pub(super) fn stop() {
    let id = TIMER.with(|t| t.replace(0));
    if id != 0 {
        // SAFETY: `id` came from `SetTimer(None, ..)` on this thread.
        let _ = unsafe { KillTimer(None, id) };
    }
    unhook(&KEYBOARD);
    unhook(&MOUSE);
}

/// `true` when `id` is the watchdog's timer, which has then been handled.
pub(super) fn deliver(id: usize) -> bool {
    let ours = id != 0 && TIMER.with(|t| t.get()) == id;
    if ours {
        check();
    }
    ours
}

fn check() {
    let keyboard_missing = KEYBOARD.with(|h| h.get().is_invalid());
    let Some(input) = last_input() else { return };
    let seen = LAST_SEEN.load(Ordering::Relaxed);
    if keyboard_missing || input_ran_ahead(input, seen) {
        eprintln!("Funput: hooks stopped receiving input, reinstalling");
        install();
        // Whatever happened, start the next comparison from now.
        LAST_SEEN.store(input, Ordering::Relaxed);
    }
}

/// Whether Windows saw input more than [`GRACE_MS`] after the last event our hooks
/// saw. Wrapping arithmetic: the tick count rolls over every 49.7 days, and a
/// negative difference means our stamp is the newer one — the healthy case.
fn input_ran_ahead(input: u32, seen: u32) -> bool {
    input.wrapping_sub(seen) as i32 > GRACE_MS as i32
}

/// (Re)install both hooks: the new one goes in before the old one comes out, so
/// there is no moment with no hook at all.
fn install() -> bool {
    // SAFETY: plain Win32 calls with this module's own callbacks; the handles are
    // kept in this thread's cells and only ever unhooked once.
    unsafe {
        let hmod = GetModuleHandleW(None).unwrap_or_default();
        let hinst = Some(HINSTANCE(hmod.0));
        let keyboard_ok =
            match SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard::keyboard_proc), hinst, 0) {
                Ok(new) => {
                    replace(&KEYBOARD, new);
                    true
                }
                Err(e) => {
                    eprintln!("Funput: failed to install keyboard hook: {e:?}");
                    false
                }
            };
        // Non-fatal: typing still works, only the mouse-click flush is unavailable.
        match SetWindowsHookExW(WH_MOUSE_LL, Some(mouse::mouse_proc), hinst, 0) {
            Ok(new) => replace(&MOUSE, new),
            Err(e) => eprintln!("Funput: failed to install mouse hook: {e:?}"),
        }
        keyboard_ok
    }
}

fn replace(cell: &'static std::thread::LocalKey<Cell<HHOOK>>, new: HHOOK) {
    let old = cell.with(|c| c.replace(new));
    if !old.is_invalid() {
        // SAFETY: `old` was returned by SetWindowsHookExW and not yet unhooked.
        // Fails harmlessly when Windows already removed it.
        let _ = unsafe { UnhookWindowsHookEx(old) };
    }
}

fn unhook(cell: &'static std::thread::LocalKey<Cell<HHOOK>>) {
    let old = cell.with(|c| c.replace(HHOOK::default()));
    if !old.is_invalid() {
        // SAFETY: as in [`replace`].
        let _ = unsafe { UnhookWindowsHookEx(old) };
    }
}

fn last_input() -> Option<u32> {
    let mut info = LASTINPUTINFO {
        cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32,
        dwTime: 0,
    };
    // SAFETY: `info` is a properly sized, writable LASTINPUTINFO.
    unsafe { GetLastInputInfo(&mut info) }
        .as_bool()
        .then_some(info.dwTime)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_live_hook_keeps_up_with_input() {
        assert!(!input_ran_ahead(10_000, 10_000));
        // A callback still in flight at the moment of the check.
        assert!(!input_ran_ahead(10_500, 10_000));
        // Our stamp newer than Windows' figure: healthy, never a reinstall.
        assert!(!input_ran_ahead(10_000, 10_200));
    }

    #[test]
    fn input_the_hooks_never_saw_means_they_are_gone() {
        assert!(input_ran_ahead(12_000, 10_000));
    }

    #[test]
    fn the_tick_count_rolling_over_changes_nothing() {
        // 49.7 days of uptime: input just past zero, our stamp just before it.
        assert!(!input_ran_ahead(100, u32::MAX - 100));
        assert!(input_ran_ahead(5_000, u32::MAX - 100));
    }
}
