//! The title's first-person view, which no control of its reaches
//! (`larp_game::hooks::FirstPerson`): the settings' `first_person`, its
//! row of the menu, or F7.
//!
//! The title's own test for that view is true when its view mode is 2; its
//! camera selector then picks the first-person camera. While the option is
//! on, the mode is kept at 2 from the selector's entry ([`selecting`]),
//! which runs on the title's camera thread; switched off, the value found
//! there is put back. A short black cut, as when the title changes view.
//! The hook: `apps/larp` `hooks.rs` `first_person`.

use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering};

const FIRST_PERSON: u32 = 2;

static ON: AtomicBool = AtomicBool::new(false);
/// The mode is ours, and what the title's was.
static HELD: AtomicBool = AtomicBool::new(false);
static SAVED: AtomicU32 = AtomicU32::new(0);
/// Hook install outcome reported by `apps/larp` `hooks::first_person`.
static PLACED: AtomicU8 = AtomicU8::new(PLACED_NOT_TRIED);
const PLACED_NOT_TRIED: u8 = 0;
const PLACED_YES: u8 = 1;
const PLACED_OTHER_BUILD: u8 = 2;
const PLACED_FAILED: u8 = 3;

/// The option's value (`crate::settings`).
pub fn set(on: bool) {
    ON.store(on, Ordering::Release);
}

pub fn on() -> bool {
    ON.load(Ordering::Acquire)
}

pub fn record_hook_placed() {
    PLACED.store(PLACED_YES, Ordering::Relaxed);
}

pub fn record_hook_other_build() {
    PLACED.store(PLACED_OTHER_BUILD, Ordering::Relaxed);
}

pub fn record_hook_failed() {
    PLACED.store(PLACED_FAILED, Ordering::Relaxed);
}

/// Status line for the `first_person` settings row.
pub fn status() -> String {
    status_of(PLACED.load(Ordering::Relaxed), on()).to_owned()
}

fn status_of(placed: u8, on: bool) -> &'static str {
    match (placed, on) {
        (PLACED_YES, true) => "active",
        (PLACED_YES, false) => "off",
        (PLACED_OTHER_BUILD, _) => "not for this game build",
        (PLACED_FAILED, _) => "hook failed (see the log)",
        _ => "",
    }
}

/// At the entry of the title's camera selector: the view mode at `mode`
/// is made first person while the option is on, and the title's own again
/// once it is off.
///
/// # Safety
/// `mode` is the title's view mode, readable and writable, on the thread
/// that selects the camera.
pub unsafe fn selecting(mode: *mut u32) {
    // SAFETY: the caller's view mode.
    let now = unsafe { mode.read_unaligned() };
    if on() {
        if now != FIRST_PERSON {
            if !HELD.swap(true, Ordering::Relaxed) {
                SAVED.store(now, Ordering::Relaxed);
            }
            // SAFETY: as above.
            unsafe { mode.write_unaligned(FIRST_PERSON) };
        }
    } else if HELD.swap(false, Ordering::Relaxed) {
        // SAFETY: as above.
        unsafe { mode.write_unaligned(SAVED.load(Ordering::Relaxed)) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn holds_first_person_and_gives_the_titles_mode_back() {
        let mut mode = 1u32;
        // SAFETY: a u32 of the test's own.
        let mut select = || unsafe {
            selecting(&mut mode);
            mode
        };
        assert_eq!(select(), 1);
        set(true);
        assert_eq!(select(), FIRST_PERSON);
        // Held: a second look does not take 2 for the title's mode.
        assert_eq!(select(), FIRST_PERSON);
        set(false);
        assert_eq!(select(), 1);
        assert_eq!(select(), 1);
    }

    #[test]
    fn status_reports_hook_install_outcomes() {
        assert_eq!(status_of(PLACED_NOT_TRIED, false), "");
        assert_eq!(status_of(PLACED_YES, true), "active");
        assert_eq!(status_of(PLACED_YES, false), "off");
        assert!(status_of(PLACED_OTHER_BUILD, true).contains("build"));
        assert!(status_of(PLACED_FAILED, true).contains("failed"));
    }
}
