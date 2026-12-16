//! Main-process entry point for the Dragonglass CEF sidecar.
//!
//! Responsibilities, in order:
//! 1. Load the CEF framework from our app bundle.
//! 2. Dispatch to `execute_process` — if we were launched as a CEF
//!    subprocess (renderer/gpu/utility) it handles the run and we exit.
//!    In normal operation the helper binary catches those; this call is
//!    defensive.
//! 3. Set up a CEF-compatible NSApplication subclass on macOS.
//! 4. Open the shared-memory file and create the `ShmWriter` +
//!    `InputRingReader`.
//! 5. Build the `App`/`Client`/`RenderHandler`/`DisplayHandler` tree,
//!    giving the render handler exclusive ownership of the writer.
//! 6. Call `cef::initialize` and run the external message pump loop,
//!    draining the input ring into `BrowserHost::send_mouse_*` each
//!    tick.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use cef::{args::Args, *};

use dg_sidecar::app::{
    BrowserSlot, KspAppBuilder, KspAppInner, KspBrowserProcessHandlerBuilder,
    KspBrowserProcessHandlerInner, KspClientBuilder, KspRenderHandlerBuilder,
    KspRenderHandlerInner, INITIAL_HEIGHT, INITIAL_WIDTH,
};
use dg_sidecar::static_server::{self, StaticServerConfig};
use dg_shm::{shm_path_for_session, InputEvent, ShmWriter};

/// Watch the parent process and self-terminate if it disappears.
///
/// When KSP is force-quit, the C# `Application.quitting` hook never
/// fires, so `SidecarHost.Stop()` never gets to kill us. Without this
/// watchdog the sidecar leaks and the user has to Force Quit it from
/// the Dock.
///
/// Exit before logging: when the parent dies, our stderr pipe dies
/// with it, and `eprintln!` panics on the resulting EPIPE — taking
/// out the watchdog thread before `exit()` ever runs and leaving the
/// main process to spin forever in `do_message_loop_work()`.
#[cfg(target_os = "macos")]
fn spawn_parent_watchdog() {
    // SAFETY: getppid() is always safe.
    let original_parent = unsafe { libc::getppid() };
    std::thread::Builder::new()
        .name("parent-watchdog".into())
        .spawn(move || loop {
            std::thread::sleep(std::time::Duration::from_secs(1));
            let ppid = unsafe { libc::getppid() };
            if ppid != original_parent {
                std::process::exit(0);
            }
        })
        .expect("spawn parent-watchdog thread");
}

#[cfg(target_os = "linux")]
fn spawn_parent_watchdog() {
    let original_parent = unsafe { libc::getppid() };
    // Ask the Linux kernel to send SIGTERM the instant KSP dies (even on SIGKILL).
    unsafe {
        libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
    }
    // Close the race window if our parent died before prctl() ran.
    if unsafe { libc::getppid() } != original_parent {
        std::process::exit(0);
    }
    // Fallback poll in case a subreaper/container masks PDEATHSIG.
    std::thread::Builder::new()
        .name("parent-watchdog".into())
        .spawn(move || loop {
            std::thread::sleep(std::time::Duration::from_secs(1));
            let ppid = unsafe { libc::getppid() };
            if ppid != original_parent {
                std::process::exit(0);
            }
        })
        .expect("spawn parent-watchdog thread");
}

// The static server lives in `dg_sidecar::static_server`. It composes
// a synthesized shell HTML at `/`, an import map covering core
// runtime ESM bundles, and per-mod URL prefixes for any
// `GameData/<dir>/UI/` package. See that module for the routing
// table and security checks.

/// Translate a Windows virtual-key code (which is what the plugin
/// ships on the wire, regardless of host OS) into the platform-native
/// key code Chromium wants in `KeyEvent::native_key_code`.
///
/// macOS: Chromium's `keyboard_code_conversion_mac.mm` uses the NSEvent
/// scancode to synthesise the Blink key identity — feeding it `0` makes
/// every press look like the 'A' key, because NSEvent `0x00` is 'A'.
/// Return the actual Mac scancode so DOM `keydown` reports the right
/// key and editor commands (deleteContentBackward, moveCaret, …) fire.
/// Unknown VKs fall through to `0xFFFF`, which Chromium treats as
/// "no native mapping" rather than a valid scancode.
///
/// Windows: `native_key_code` carries the lParam-style scancode; for
/// our purposes passing through the VK is the safer default (Chromium's
/// Windows routing uses `windows_key_code` as the primary signal).
#[cfg(target_os = "macos")]
fn native_key_code_for(windows_vk: i32) -> i32 {
    // Windows VK → macOS NSEvent keyCode. Covers the keys we emit from
    // the plugin's `PolledKeyCodes` list (arrows / editing / function /
    // navigation) plus the letters, digits, and keypad we hand through
    // for completeness. Derived from `<HIToolbox/Events.h>` (`kVK_*`).
    match windows_vk {
        0x08 => 0x33,         // VK_BACK → Delete (Mac Backspace)
        0x09 => 0x30,         // VK_TAB
        0x0D => 0x24,         // VK_RETURN
        0x10 => 0x38,         // VK_SHIFT (left)
        0x11 => 0x3B,         // VK_CONTROL (left)
        0x12 => 0x3A,         // VK_MENU (left alt/option)
        0x13 => 0x71,         // VK_PAUSE → F15 (closest analogue)
        0x14 => 0x39,         // VK_CAPITAL
        0x1B => 0x35,         // VK_ESCAPE
        0x20 => 0x31,         // VK_SPACE
        0x21 => 0x74,         // VK_PRIOR (PageUp)
        0x22 => 0x79,         // VK_NEXT  (PageDown)
        0x23 => 0x77,         // VK_END
        0x24 => 0x73,         // VK_HOME
        0x25 => 0x7B,         // VK_LEFT
        0x26 => 0x7E,         // VK_UP
        0x27 => 0x7C,         // VK_RIGHT
        0x28 => 0x7D,         // VK_DOWN
        0x2D => 0x72,         // VK_INSERT → Help on Mac layouts
        0x2E => 0x75,         // VK_DELETE (forward)
        0x30 => 0x1D,         // 0
        0x31 => 0x12,         // 1
        0x32 => 0x13,         // 2
        0x33 => 0x14,         // 3
        0x34 => 0x15,         // 4
        0x35 => 0x17,         // 5
        0x36 => 0x16,         // 6
        0x37 => 0x1A,         // 7
        0x38 => 0x1C,         // 8
        0x39 => 0x19,         // 9
        0x41 => 0x00,         // A
        0x42 => 0x0B,         // B
        0x43 => 0x08,         // C
        0x44 => 0x02,         // D
        0x45 => 0x0E,         // E
        0x46 => 0x03,         // F
        0x47 => 0x05,         // G
        0x48 => 0x04,         // H
        0x49 => 0x22,         // I
        0x4A => 0x26,         // J
        0x4B => 0x28,         // K
        0x4C => 0x25,         // L
        0x4D => 0x2E,         // M
        0x4E => 0x2D,         // N
        0x4F => 0x1F,         // O
        0x50 => 0x23,         // P
        0x51 => 0x0C,         // Q
        0x52 => 0x0F,         // R
        0x53 => 0x01,         // S
        0x54 => 0x11,         // T
        0x55 => 0x20,         // U
        0x56 => 0x09,         // V
        0x57 => 0x0D,         // W
        0x58 => 0x07,         // X
        0x59 => 0x10,         // Y
        0x5A => 0x06,         // Z
        0x5B => 0x37,         // VK_LWIN → Cmd
        0x5C => 0x36,         // VK_RWIN → right Cmd
        0x60..=0x69 => match windows_vk {
            0x60 => 0x52, 0x61 => 0x53, 0x62 => 0x54, 0x63 => 0x55,
            0x64 => 0x56, 0x65 => 0x57, 0x66 => 0x58, 0x67 => 0x59,
            0x68 => 0x5B, 0x69 => 0x5C, _ => 0xFFFF,
        },
        0x70..=0x7B => match windows_vk {
            0x70 => 0x7A, 0x71 => 0x78, 0x72 => 0x63, 0x73 => 0x76,
            0x74 => 0x60, 0x75 => 0x61, 0x76 => 0x62, 0x77 => 0x64,
            0x78 => 0x65, 0x79 => 0x6D, 0x7A => 0x67, 0x7B => 0x6F,
            _ => 0xFFFF,
        },
        0xA0 => 0x38,         // VK_LSHIFT
        0xA1 => 0x3C,         // VK_RSHIFT
        0xA2 => 0x3B,         // VK_LCONTROL
        0xA3 => 0x3E,         // VK_RCONTROL
        0xA4 => 0x3A,         // VK_LMENU (left alt)
        0xA5 => 0x3D,         // VK_RMENU (right alt)
        0xBA => 0x29,         // ;:
        0xBB => 0x18,         // =+
        0xBC => 0x2B,         // ,<
        0xBD => 0x1B,         // -_
        0xBE => 0x2F,         // .>
        0xBF => 0x2C,         // /?
        0xC0 => 0x32,         // `~
        0xDB => 0x21,         // [
        0xDC => 0x2A,         // \
        0xDD => 0x1E,         // ]
        0xDE => 0x27,         // '
        _ => 0xFFFF,
    }
}

#[cfg(target_os = "windows")]
fn native_key_code_for(windows_vk: i32) -> i32 {
    // On Windows Chromium reads the lParam-style scancode from
    // native_key_code; the VK in windows_key_code is the primary
    // routing signal. Passing the VK through here is fine — Chromium
    // only uses native_key_code for disambiguation (left vs right
    // shift, numpad vs top-row digits) which we don't distinguish
    // from Unity's KeyCode anyway.
    windows_vk
}

#[cfg(target_os = "linux")]
fn native_key_code_for(windows_vk: i32) -> i32 {
    // Windows VK → X11 hardware keycode (evdev keycode + 8, standard PC-105
    // XKB layout). Matches the plugin's `PolledKeyCodes` set so Chromium's
    // Linux/Aura key conversion populates `KeyboardEvent.code` and routes
    // editing/navigation keys cleanly.
    match windows_vk {
        0x08 => 22,  // VK_BACK -> BackSpace
        0x09 => 23,  // VK_TAB
        0x0D => 36,  // VK_RETURN
        0x10 => 50,  // VK_SHIFT (Shift_L)
        0x11 => 37,  // VK_CONTROL (Control_L)
        0x12 => 64,  // VK_MENU (Alt_L)
        0x13 => 127, // VK_PAUSE
        0x14 => 66,  // VK_CAPITAL (Caps_Lock)
        0x1B => 9,   // VK_ESCAPE
        0x20 => 65,  // VK_SPACE
        0x21 => 112, // VK_PRIOR (Page_Up)
        0x22 => 117, // VK_NEXT (Page_Down)
        0x23 => 115, // VK_END
        0x24 => 110, // VK_HOME
        0x25 => 113, // VK_LEFT
        0x26 => 111, // VK_UP
        0x27 => 114, // VK_RIGHT
        0x28 => 116, // VK_DOWN
        0x2D => 118, // VK_INSERT
        0x2E => 119, // VK_DELETE
        0x30 => 19,  // 0
        0x31 => 10,  // 1
        0x32 => 11,  // 2
        0x33 => 12,  // 3
        0x34 => 13,  // 4
        0x35 => 14,  // 5
        0x36 => 15,  // 6
        0x37 => 16,  // 7
        0x38 => 17,  // 8
        0x39 => 18,  // 9
        0x41 => 38,  // A
        0x42 => 56,  // B
        0x43 => 54,  // C
        0x44 => 40,  // D
        0x45 => 26,  // E
        0x46 => 41,  // F
        0x47 => 42,  // G
        0x48 => 43,  // H
        0x49 => 31,  // I
        0x4A => 44,  // J
        0x4B => 45,  // K
        0x4C => 46,  // L
        0x4D => 58,  // M
        0x4E => 57,  // N
        0x4F => 32,  // O
        0x50 => 33,  // P
        0x51 => 24,  // Q
        0x52 => 27,  // R
        0x53 => 39,  // S
        0x54 => 28,  // T
        0x55 => 30,  // U
        0x56 => 55,  // V
        0x57 => 25,  // W
        0x58 => 53,  // X
        0x59 => 29,  // Y
        0x5A => 52,  // Z
        0x5B => 133, // VK_LWIN (Super_L)
        0x5C => 134, // VK_RWIN (Super_R)
        0x60 => 90,  // KP_0
        0x61 => 87,  // KP_1
        0x62 => 88,  // KP_2
        0x63 => 89,  // KP_3
        0x64 => 83,  // KP_4
        0x65 => 84,  // KP_5
        0x66 => 85,  // KP_6
        0x67 => 79,  // KP_7
        0x68 => 80,  // KP_8
        0x69 => 81,  // KP_9
        0x70 => 67,  // F1
        0x71 => 68,  // F2
        0x72 => 69,  // F3
        0x73 => 70,  // F4
        0x74 => 71,  // F5
        0x75 => 72,  // F6
        0x76 => 73,  // F7
        0x77 => 74,  // F8
        0x78 => 75,  // F9
        0x79 => 76,  // F10
        0x7A => 95,  // F11
        0x7B => 96,  // F12
        0xA0 => 50,  // VK_LSHIFT
        0xA1 => 62,  // VK_RSHIFT
        0xA2 => 37,  // VK_LCONTROL
        0xA3 => 105, // VK_RCONTROL
        0xA4 => 64,  // VK_LMENU
        0xA5 => 108, // VK_RMENU
        0xBA => 47,  // ;:
        0xBB => 21,  // =+
        0xBC => 59,  // ,<
        0xBD => 20,  // -_
        0xBE => 60,  // .>
        0xBF => 61,  // /?
        0xC0 => 49,  // `~
        0xDB => 34,  // [{
        0xDC => 51,  // \|
        0xDD => 35,  // ]}
        0xDE => 48,  // '"
        _ => 0,
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
fn native_key_code_for(_windows_vk: i32) -> i32 {
    0
}

/// Translate a Windows VK into the `character` / `unmodified_character`
/// that CEF expects when the plugin has no Unity `Event.character` to
/// hand us (our `Input.GetKeyDown`-based polling can't surface the
/// character for non-text keys).
///
/// This matters because CEF's OSR key path reads these fields to
/// build the `NativeWebKeyboardEvent` text / unmodified-text strings,
/// and Blink's editor-command routing keys off them. Leaving them at
/// zero causes the documented "Backspace deletes two characters / held
/// arrows never stop repeating" bugs (CEF forum thread 11650): the
/// browser's RAWKEYDOWN and KEYUP both look like "press with no
/// character" which Chromium handles as two synthetic presses rather
/// than a single press + release.
///
/// Returning `(0, 0)` means we have no correction for this VK — pass
/// through whatever the plugin sent (including real text characters
/// it extracted from `Input.inputString`).
#[cfg(target_os = "macos")]
fn mac_character_for(windows_vk: i32) -> Option<u16> {
    // Windows VK → macOS NSEvent character (Cocoa NSFunctionKey PUA
    // values + legacy ASCII controls). Derived from
    // `<AppKit/NSEvent.h>` (NSDeleteCharacter, NS*ArrowFunctionKey,
    // NSPageUpFunctionKey, …).
    //
    // Letters and digits also live here. Plain ASCII for both: VK
    // 0x41..=0x5A → lowercase 0x61..=0x7A; VK 0x30..=0x39 → digit
    // 0x30..=0x39. Without these, `character` stays at 0 on
    // RAWKEYDOWN for letter/digit keys — Chromium then treats each
    // press as the documented "press with no character" sequence
    // (two synthetic presses, no DOM keydown), so game-style hotkey
    // listeners on `window.keydown` silently no-op. The CHAR pass
    // still drives `keypress`/text input from the shifted character
    // the plugin extracted from `Input.inputString`, so typing into
    // editables is unaffected by this baseline.
    if (0x41..=0x5A).contains(&windows_vk) {
        return Some((windows_vk + 0x20) as u16); // 'A'..'Z' → 'a'..'z'
    }
    if (0x30..=0x39).contains(&windows_vk) {
        return Some(windows_vk as u16);          // '0'..'9' identity
    }
    let c: u16 = match windows_vk {
        0x08 => 0x7F,   // VK_BACK → NSDeleteCharacter
        0x09 => 0x09,   // VK_TAB
        0x0D => 0x0D,   // VK_RETURN
        0x1B => 0x1B,   // VK_ESCAPE
        0x20 => 0x20,   // VK_SPACE
        0x21 => 0xF72C, // VK_PRIOR (PageUp)   → NSPageUpFunctionKey
        0x22 => 0xF72D, // VK_NEXT  (PageDown) → NSPageDownFunctionKey
        0x23 => 0xF72B, // VK_END              → NSEndFunctionKey
        0x24 => 0xF729, // VK_HOME             → NSHomeFunctionKey
        0x25 => 0xF702, // VK_LEFT             → NSLeftArrowFunctionKey
        0x26 => 0xF700, // VK_UP               → NSUpArrowFunctionKey
        0x27 => 0xF703, // VK_RIGHT            → NSRightArrowFunctionKey
        0x28 => 0xF701, // VK_DOWN             → NSDownArrowFunctionKey
        0x2D => 0xF746, // VK_INSERT           → NSHelpFunctionKey
        0x2E => 0xF728, // VK_DELETE (forward) → NSDeleteFunctionKey
        0x70..=0x7B => 0xF704 + (windows_vk - 0x70) as u16, // F1..F12
        // Punctuation — unshifted ASCII char. Without these, RAWKEYDOWN
        // for `;`, `/`, `[`, `'` etc. lands with `character = 0` on
        // macOS, which Chromium treats as "press with no character" and
        // suppresses the DOM `keydown` (same failure mode the comment
        // above documents for letters/digits). Shift-modified variants
        // (`?` for slash, `:` for semicolon, …) still flow through the
        // CHAR pass for text input — these baseline chars are just to
        // unblock the keydown for hotkey listeners on `window`.
        0xBA => b';'  as u16, // VK_OEM_1      ;:
        0xBB => b'='  as u16, // VK_OEM_PLUS   =+
        0xBC => b','  as u16, // VK_OEM_COMMA  ,<
        0xBD => b'-'  as u16, // VK_OEM_MINUS  -_
        0xBE => b'.'  as u16, // VK_OEM_PERIOD .>
        0xBF => b'/'  as u16, // VK_OEM_2      /?
        0xC0 => b'`'  as u16, // VK_OEM_3      `~
        0xDB => b'['  as u16, // VK_OEM_4      [{
        0xDC => b'\\' as u16, // VK_OEM_5      \|
        0xDD => b']'  as u16, // VK_OEM_6      ]}
        0xDE => b'\'' as u16, // VK_OEM_7      '"
        _ => return None,
    };
    Some(c)
}

#[cfg(not(target_os = "macos"))]
fn mac_character_for(_windows_vk: i32) -> Option<u16> {
    None
}

/// Map an `InputEvent` from the SHM ring buffer into a CEF
/// `BrowserHost::send_mouse_*` call. Resize and navigate events are
/// handled in the drain block instead — they need extra state (the
/// render handler / canvas bridge for resize, the cross-slot URL
/// accumulator and browser handle for navigate).
///
/// Coordinate space. The plugin writes mouse coords in **paint
/// pixels** — Unity's `Input.mousePosition` mapped into the overlay's
/// extent, which the plugin sizes to the IOSurface we publish. That
/// surface is `window × render_scale` when supersampling is on, so the
/// incoming coords already carry the render-scale factor (the plugin
/// needs them in this space to alpha-hit-test the supersampled
/// surface). CEF's OSR input API expects **DIP / CSS pixels**, and CEF
/// derives its physical paint from `view_rect × device_scale_factor`
/// where `device_scale_factor = native_scale × render_scale` (see
/// `screen_info`). So we divide the incoming paint coords by that same
/// full factor — `device_scale` already folds in `render_scale` at the
/// call site. Without the render-scale term, a 2× supersample lands
/// every click at 2× the cursor's true DIP position, off-screen or on
/// the wrong element; without the native term, the same happens on a
/// 2× Retina display.
fn inject_input_event(host: &cef::BrowserHost, evt: InputEvent, device_scale: f32) {
    use dg_shm::layout::{
        CLICK_COUNT_SHIFT, INPUT_BTN_LEFT, INPUT_BTN_MIDDLE, INPUT_BTN_RIGHT, INPUT_KEY_CHAR,
        INPUT_KEY_DOWN, INPUT_KEY_UP, INPUT_MOUSE_DOWN, INPUT_MOUSE_MOVE, INPUT_MOUSE_UP,
        INPUT_MOUSE_WHEEL, KEY_MOD_ALT, KEY_MOD_CONTROL, KEY_MOD_META, KEY_MOD_SHIFT,
        MOUSE_HELD_LEFT, MOUSE_HELD_MIDDLE, MOUSE_HELD_RIGHT,
    };

    // CEF's `cef_event_flags_t` bit values — the cef Rust crate doesn't
    // expose named constants for these in 146, and they've been stable
    // in CEF for years.
    const EVENTFLAG_SHIFT_DOWN: u32 = 1 << 1;
    const EVENTFLAG_CONTROL_DOWN: u32 = 1 << 2;
    const EVENTFLAG_ALT_DOWN: u32 = 1 << 3;
    const EVENTFLAG_LEFT_MOUSE_BUTTON: u32 = 1 << 4;
    const EVENTFLAG_MIDDLE_MOUSE_BUTTON: u32 = 1 << 5;
    const EVENTFLAG_RIGHT_MOUSE_BUTTON: u32 = 1 << 6;
    const EVENTFLAG_COMMAND_DOWN: u32 = 1 << 7;

    // Keyboard events. The plugin emits KEYDOWN (with VK + modifiers +
    // character), optionally followed by CHAR, then KEYUP on release —
    // matching CEF's RAWKEYDOWN → CHAR → KEYUP contract. Setting
    // `character` on KEYDOWN (not just CHAR) matters on macOS: that's
    // how Chromium's editor-command dispatch recognises Backspace /
    // Delete / Enter and fires deleteContentBackward / insertParagraph.
    if evt.kind == INPUT_KEY_DOWN || evt.kind == INPUT_KEY_UP {
        let mut cef_mods: u32 = 0;
        if evt.y & KEY_MOD_SHIFT != 0 {
            cef_mods |= EVENTFLAG_SHIFT_DOWN;
        }
        if evt.y & KEY_MOD_CONTROL != 0 {
            cef_mods |= EVENTFLAG_CONTROL_DOWN;
        }
        if evt.y & KEY_MOD_ALT != 0 {
            cef_mods |= EVENTFLAG_ALT_DOWN;
        }
        if evt.y & KEY_MOD_META != 0 {
            cef_mods |= EVENTFLAG_COMMAND_DOWN;
        }
        let character = (evt.extra as u32 & 0xFFFF) as u16;
        let native = native_key_code_for(evt.x);
        // CEF requires character / unmodified_character populated for
        // editor keys (Backspace, arrows, …) — zeroes cause Chromium
        // to treat each press as two synthetic presses, the
        // double-delete / stuck-arrow-repeat bug documented in
        // magpcss CEF forum thread 11650. Prefer the character the
        // plugin sent (from Unity's `Event.character` on text keys);
        // otherwise fall back to the VK-derived macOS NSEvent
        // character for known editor keys.
        let effective_character = if character != 0 {
            character
        } else {
            mac_character_for(evt.x).unwrap_or(0)
        };
        let key_event = cef::KeyEvent {
            type_: if evt.kind == INPUT_KEY_DOWN {
                cef::KeyEventType::RAWKEYDOWN
            } else {
                cef::KeyEventType::KEYUP
            },
            modifiers: cef_mods,
            windows_key_code: evt.x,
            native_key_code: native,
            character: effective_character,
            unmodified_character: effective_character,
            focus_on_editable_field: 1,
            ..Default::default()
        };
        host.send_key_event(Some(&key_event));
        return;
    }
    if evt.kind == INPUT_KEY_CHAR {
        // UTF-16 code unit in the low 16 bits of `extra`. Typed char
        // events don't need key-code routing or modifier hints —
        // Unity's Event.character has already resolved layout / shift
        // / IME into the final character.
        let key_event = cef::KeyEvent {
            type_: cef::KeyEventType::CHAR,
            character: (evt.extra as u32 & 0xFFFF) as u16,
            unmodified_character: (evt.extra as u32 & 0xFFFF) as u16,
            focus_on_editable_field: 1,
            ..Default::default()
        };
        host.send_key_event(Some(&key_event));
        return;
    }

    let scale = device_scale.max(0.1);
    let dip_x = (evt.x as f32 / scale).round() as i32;
    let dip_y = (evt.y as f32 / scale).round() as i32;

    // Held-button bitmask — plugin packs it into `extra` on every
    // non-wheel mouse event. Chromium reads these flags from
    // MouseEvent.modifiers to distinguish a drag from free hover; a
    // text-selection drag fails silently without them.
    let mouse_modifiers = if evt.kind != INPUT_MOUSE_WHEEL {
        let mut m = 0u32;
        if evt.extra & MOUSE_HELD_LEFT != 0 {
            m |= EVENTFLAG_LEFT_MOUSE_BUTTON;
        }
        if evt.extra & MOUSE_HELD_RIGHT != 0 {
            m |= EVENTFLAG_RIGHT_MOUSE_BUTTON;
        }
        if evt.extra & MOUSE_HELD_MIDDLE != 0 {
            m |= EVENTFLAG_MIDDLE_MOUSE_BUTTON;
        }
        m
    } else {
        0
    };

    let mouse_event = cef::MouseEvent {
        x: dip_x,
        y: dip_y,
        modifiers: mouse_modifiers,
    };

    match evt.kind {
        INPUT_MOUSE_MOVE => {
            host.send_mouse_move_event(Some(&mouse_event), 0);
        }
        INPUT_MOUSE_DOWN | INPUT_MOUSE_UP => {
            let btn = match evt.button {
                INPUT_BTN_LEFT => cef::MouseButtonType::LEFT,
                INPUT_BTN_RIGHT => cef::MouseButtonType::RIGHT,
                INPUT_BTN_MIDDLE => cef::MouseButtonType::MIDDLE,
                _ => return,
            };
            let mouse_up = if evt.kind == INPUT_MOUSE_UP { 1 } else { 0 };
            // Click count rides in the high byte of `extra` (see
            // `Layout.ClickCountShift` on the plugin side). Chromium
            // uses this to synthesize DOM `dblclick` (count == 2) and
            // triple-click sequences; without a non-1 count it only
            // ever fires single-click events.
            let click_count = (evt.extra >> CLICK_COUNT_SHIFT) & 0xFF;
            host.send_mouse_click_event(Some(&mouse_event), btn, mouse_up, click_count);
        }
        INPUT_MOUSE_WHEEL => {
            host.send_mouse_wheel_event(Some(&mouse_event), 0, evt.extra);
        }
        _ => {}
    }
}

/// In-progress `INPUT_NAVIGATE` message. The header slot establishes
/// the expected URL byte length; subsequent `INPUT_NAVIGATE_CHUNK`
/// slots append 12 bytes each until `buf.len() >= expected`. State
/// lives across drain calls because the plugin may publish header +
/// chunks across the sidecar's 8 ms sleep.
struct NavAccumulator {
    expected: usize,
    buf: Vec<u8>,
}

/// Append up to 12 bytes from a chunk slot's x / y / extra fields
/// into `buf`, capped so the final chunk's zero-padding is dropped.
fn push_nav_chunk(buf: &mut Vec<u8>, evt: &InputEvent, expected: usize) {
    let mut tmp = [0u8; 12];
    tmp[0..4].copy_from_slice(&evt.x.to_le_bytes());
    tmp[4..8].copy_from_slice(&evt.y.to_le_bytes());
    tmp[8..12].copy_from_slice(&evt.extra.to_le_bytes());
    let take = expected.saturating_sub(buf.len()).min(12);
    buf.extend_from_slice(&tmp[..take]);
}

/// Multiply a pixel dimension by the render-scale factor, rounding
/// to the nearest whole pixel and clamping to ≥ 1 (an IOSurface
/// can't be zero-sized). The non-integer-ratio downsample has minor
/// phase artifacts (uneven bilinear weighting) but Apple ships the
/// same pattern for the "More Space" Retina mode, so it's well-
/// behaved at typical scales (1.25–2.0).
fn scale_dim(d: u32, scale: f32) -> u32 {
    ((d as f32) * scale).round().max(1.0) as u32
}

/// Handle an `INPUT_RESIZE` event from the plugin. Recreates the
/// canvas IOSurface at the requested dims, republishes the new size
/// in the SHM header, and tells CEF to re-query `view_rect` via
/// `was_resized`. Order matters: the new canvas bridge + atomics land
/// first so the next `on_accelerated_paint` writes into a surface
/// that's already at the new size.
///
/// The plugin sends physical *window* dimensions. The IOSurface +
/// SHM size are scaled up by `render_scale` so CEF has room to
/// supersample into; `handler.set_size` stores the window dims so
/// `view_rect` (which divides by `device_scale` to produce DIP) keeps
/// reporting the same DIP the page has always seen.
fn handle_resize(
    handler: &KspRenderHandlerInner,
    host: &cef::BrowserHost,
    evt: InputEvent,
    #[cfg(target_os = "linux")] canvas_server: Option<&dg_gpu::CanvasServer>,
) {
    if evt.x <= 0 || evt.y <= 0 {
        eprintln!("resize: ignoring invalid dims {}x{}", evt.x, evt.y);
        return;
    }
    let (w, h) = (evt.x as u32, evt.y as u32);
    let render_scale = handler.render_scale();
    let (paint_w, paint_h) = (scale_dim(w, render_scale), scale_dim(h, render_scale));
    if render_scale == 1.0 {
        eprintln!("resize → {}x{}", w, h);
    } else {
        eprintln!(
            "resize → {}x{} (paint {}x{} @ {:.2}x SS)",
            w, h, paint_w, paint_h, render_scale
        );
    }

    #[cfg(target_os = "macos")]
    match dg_gpu::IOSurfaceBridge::create(paint_w, paint_h) {
        Ok(bridge) => handler.set_io_surface_bridge(bridge),
        Err(e) => {
            eprintln!("resize: bridge recreate failed: {} — keeping old bridge", e);
            return;
        }
    }

    #[cfg(target_os = "windows")]
    match dg_gpu::D3D11Bridge::create(paint_w, paint_h) {
        Ok(bridge) => handler.set_d3d11_bridge(bridge),
        Err(e) => {
            eprintln!("resize: bridge recreate failed: {} — keeping old bridge", e);
            return;
        }
    }

    #[cfg(target_os = "linux")]
    {
        if handler.is_cpu_fallback_active() {
            if let Err(e) = handler.ensure_shm_canvas(paint_w, paint_h) {
                eprintln!("resize: cpu shm canvas recreate failed: {e} — keeping old canvas");
                return;
            }
            // If CEF is still delivering DMA-BUFs (e.g. Nouveau GLX UUID mismatch
            // where Vulkan handles the DMA-BUF un-premul before CPU readback),
            // keep the Vulkan bridge size-matched too without publishing its GPU FD.
            if handler.has_vulkan_bridge() {
                match dg_gpu::VulkanBridge::create(paint_w, paint_h, None) {
                    Ok(bridge) => handler.set_vulkan_bridge(bridge),
                    Err(e) => eprintln!("resize: vulkan readback bridge recreate failed: {e}"),
                }
            }
        } else {
            let pinned_uuid = canvas_server
                .and_then(|s| s.pinned_uuid())
                .filter(|u| *u != dg_gpu::CPU_FALLBACK_UUID);
            match dg_gpu::VulkanBridge::create(paint_w, paint_h, pinned_uuid) {
                Ok(bridge) => match bridge.export_canvas_fd() {
                    Ok(fd) => {
                        if let Some(srv) = canvas_server {
                            srv.publish_canvas(bridge.descriptor(), fd);
                        }
                        handler.set_vulkan_bridge(bridge);
                    }
                    Err(e) => {
                        eprintln!("resize: export_canvas_fd failed: {e} — keeping old bridge");
                        return;
                    }
                },
                Err(e) => {
                    eprintln!("resize: vulkan bridge recreate failed: {e} — falling back to CPU SHM");
                    handler.set_cpu_fallback_active(true);
                    if let Err(se) = handler.ensure_shm_canvas(paint_w, paint_h) {
                        eprintln!("resize: cpu shm fallback failed: {se}");
                        return;
                    }
                }
            }
        }
    }

    handler.set_size(w, h);

    if let Ok(mut writer) = handler.writer().lock() {
        writer.set_dimensions(paint_w, paint_h);
    }

    host.was_resized();
}

fn main() -> Result<()> {
    // CLI: positional `<session-id> [ws-url]`, plus required flags
    // `--gamedata=<path>` and `--entry=<specifier>`, and optional
    // `--device-scale=<f>` and `--render-scale=<u32>`. The C# plugin
    // assembles these in `SidecarHost.EnsureRunning`. The Dragonglass
    // runtime lives at `<gamedata>/Dragonglass_Hud/UI/`; no separate
    // path arg.
    let raw: Vec<String> = std::env::args().collect();
    let mut device_scale: f32 = 1.0;
    let mut render_scale: f32 = 1.0;
    let mut gamedata: Option<PathBuf> = None;
    let mut entry: Option<String> = None;
    let mut positional: Vec<String> = Vec::with_capacity(raw.len());
    for arg in raw.iter().skip(1) {
        if let Some(v) = arg.strip_prefix("--device-scale=") {
            match v.parse::<f32>() {
                Ok(f) if f.is_finite() && f > 0.0 => {
                    device_scale = f.clamp(0.5, 3.0);
                }
                _ => eprintln!("--device-scale: ignoring invalid value {v:?}; using 1.0"),
            }
        } else if let Some(v) = arg.strip_prefix("--render-scale=") {
            // Fractional supersampling multiplier on top of
            // device_scale. Clamped to [1.0, 4.0]: 4× is the GPU /
            // memory ceiling beyond which CEF + Unity blit costs
            // explode quadratically. Useful values include 1.5 (a
            // ~2.25× cost sweet spot) and 2.0 (clean integer
            // downsample, ~4× cost).
            match v.parse::<f32>() {
                Ok(f) if f.is_finite() => render_scale = f.clamp(1.0, 4.0),
                _ => eprintln!("--render-scale: ignoring invalid value {v:?}; using 1.0"),
            }
        } else if let Some(v) = arg.strip_prefix("--gamedata=") {
            gamedata = Some(PathBuf::from(v));
        } else if let Some(v) = arg.strip_prefix("--entry=") {
            entry = Some(v.to_string());
        } else {
            positional.push(arg.clone());
        }
    }
    if positional.is_empty() {
        anyhow::bail!(
            "usage: dg-sidecar <session-id> [ws-url] \
             --gamedata=<path> --entry=<specifier> \
             [--device-scale=<f>] [--render-scale=<f>]"
        );
    }
    let gamedata = gamedata.ok_or_else(|| anyhow::anyhow!("missing --gamedata=<path>"))?;
    let entry = entry.ok_or_else(|| anyhow::anyhow!("missing --entry=<specifier>"))?;
    if !gamedata.is_dir() {
        anyhow::bail!("--gamedata is not a directory: {}", gamedata.display());
    }
    let session_id = &positional[0];
    // Optional second positional: live-telemetry WS URL. The sidecar
    // appends it to the loaded page as `?ws=<encoded>` so the UI
    // auto-connects when launched by the KSP HUD. Browser-side
    // iteration (`just ui-dev`) doesn't pass it and falls back to the
    // simulated feed.
    let ws_url = positional.get(1);
    eprintln!("device scale factor: {device_scale} · render scale: {render_scale:.2}x");

    let base_url = static_server::start(StaticServerConfig {
        gamedata: gamedata.clone(),
        entry: entry.clone(),
    })?;
    eprintln!(
        "static file server → {base_url} (gamedata: {}, entry: {entry})",
        gamedata.display()
    );

    // `host=ksp` tags every page load from this sidecar so the UI can
    // distinguish "running under the KSP-launched compositor" from
    // "running under `vite dev` / a vanilla browser tab". Used e.g. by
    // PunchThroughProvider to decide whether the encoded-row canvas
    // should be painted (it's only meaningful when the Unity-side
    // plugin is on the other end).
    let boot_url = match ws_url {
        Some(ws) => format!("{base_url}?host=ksp&ws={}", urlencoding::encode(ws)),
        None => format!("{base_url}?host=ksp"),
    };
    #[cfg(target_os = "macos")]
    let _library = {
        let loader = library_loader::LibraryLoader::new(&std::env::current_exe()?, false);
        if !loader.load() {
            anyhow::bail!("failed to load CEF framework (main process)");
        }
        loader
    };

    let _ = api_hash(sys::CEF_API_VERSION_LAST, 0);

    let args = Args::new();
    let cmd_line = args
        .as_cmd_line()
        .ok_or_else(|| anyhow::anyhow!("failed to parse command line"))?;

    // Defensive subprocess dispatch.
    let type_switch = CefString::from("type");
    let is_browser_process = cmd_line.has_switch(Some(&type_switch)) != 1;
    let ret = execute_process(
        Some(args.as_main_args()),
        None::<&mut App>,
        std::ptr::null_mut(),
    );
    if !is_browser_process {
        if ret < 0 {
            anyhow::bail!("execute_process reported failure in subprocess");
        }
        return Ok(());
    }
    debug_assert_eq!(ret, -1);

    eprintln!("main process starting");

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    spawn_parent_watchdog();

    #[cfg(target_os = "macos")]
    dg_sidecar::mac::setup_application();

    // --- Shared memory (4096 bytes: 128-byte header + input ring) ---
    //
    // SHM header is initialised at window dims because
    // `KspRenderHandlerInner::new` seeds its width/height atomics from
    // `writer.width()/height()`, and those atomics MUST hold the
    // window-DIP-derivable size (view_rect divides them by
    // device_scale to produce the page's CSS canvas). The IOSurface
    // is then created at `window × render_scale` so CEF has room to
    // supersample into. The first INPUT_RESIZE from the plugin
    // updates set_dimensions to the SS paint size; the C# plugin
    // reads source dims from the IOSurface directly via
    // DgHudNative_GetSourceSize, not from this SHM header, so the
    // brief startup mismatch is invisible.
    let initial_paint_w = scale_dim(INITIAL_WIDTH, render_scale);
    let initial_paint_h = scale_dim(INITIAL_HEIGHT, render_scale);
    let shm_path = shm_path_for_session(session_id);
    eprintln!(
        "creating shm {} ({}x{} window, {}x{} paint @ {:.2}x SS + input ring)",
        shm_path.display(),
        INITIAL_WIDTH,
        INITIAL_HEIGHT,
        initial_paint_w,
        initial_paint_h,
        render_scale
    );
    let writer = ShmWriter::create(&shm_path, INITIAL_WIDTH, INITIAL_HEIGHT)
        .map_err(|e| anyhow::anyhow!("ShmWriter::create failed: {e}"))?;
    // Input ring reader shares the same mmap as the writer.
    let input_ring = unsafe { dg_shm::InputRingReader::new(writer.mmap_base()) };

    eprintln!("loading {}", boot_url);

    // --- Browser slot: populated by on_context_initialized ---
    let browser_slot: BrowserSlot = Arc::new(Mutex::new(None));

    // --- Build CEF tree ---
    let render_inner = KspRenderHandlerInner::new(writer, device_scale, render_scale);

    #[cfg(target_os = "macos")]
    {
        match dg_gpu::IOSurfaceBridge::create(initial_paint_w, initial_paint_h) {
            Ok(bridge) => render_inner.set_io_surface_bridge(bridge),
            Err(e) => {
                eprintln!("canvas bridge init failed: {} — zero-copy disabled", e);
            }
        }
    }

    #[cfg(target_os = "windows")]
    {
        match dg_gpu::D3D11Bridge::create(initial_paint_w, initial_paint_h) {
            Ok(bridge) => render_inner.set_d3d11_bridge(bridge),
            Err(e) => {
                eprintln!("d3d11 bridge init failed: {} — zero-copy disabled", e);
            }
        }
    }

    #[cfg(not(target_os = "linux"))]
    let shared_texture_enabled = true;

    #[cfg(target_os = "linux")]
    let (canvas_server, shared_texture_enabled) = {
        let force_cpu = std::env::var("DRAGONGLASS_FORCE_CPU")
            .ok()
            .is_some_and(|v| !v.is_empty() && v != "0");
        let sock_path = dg_gpu::canvas_socket_path(session_id);
        let srv = match dg_gpu::CanvasServer::bind(&sock_path) {
            Ok(s) => {
                let s = Arc::new(s);
                eprintln!("canvas IPC server listening → {}", sock_path.display());
                render_inner.set_canvas_server(Arc::clone(&s));
                Some(s)
            }
            Err(e) => {
                eprintln!("canvas IPC server bind failed ({}): {e}", sock_path.display());
                None
            }
        };

        let use_shared_tex = if force_cpu {
            eprintln!("DRAGONGLASS_FORCE_CPU is set — starting in CPU SHM mode");
            render_inner.set_cpu_fallback_active(true);
            if let Err(e) = render_inner.ensure_shm_canvas(initial_paint_w, initial_paint_h) {
                eprintln!("initial cpu shm canvas failed: {e}");
            }
            false
        } else {
            match dg_gpu::VulkanBridge::create(initial_paint_w, initial_paint_h, None) {
                Ok(bridge) => match bridge.export_canvas_fd() {
                    Ok(fd) => {
                        if let Some(ref s) = srv {
                            s.publish_canvas(bridge.descriptor(), fd);
                        }
                        render_inner.set_vulkan_bridge(bridge);
                        true
                    }
                    Err(e) => {
                        eprintln!("vulkan export_canvas_fd failed: {e} — falling back to CPU SHM");
                        render_inner.set_cpu_fallback_active(true);
                        let _ = render_inner.ensure_shm_canvas(initial_paint_w, initial_paint_h);
                        false
                    }
                },
                Err(e) => {
                    eprintln!("vulkan bridge init failed: {e} — falling back to CPU SHM");
                    render_inner.set_cpu_fallback_active(true);
                    let _ = render_inner.ensure_shm_canvas(initial_paint_w, initial_paint_h);
                    false
                }
            }
        };
        (srv, use_shared_tex)
    };

    // Keep a clone of the render-handler inner for the main loop so we
    // can drive size updates + bridge swaps from the INPUT_RESIZE branch.
    // Inner is Clone and all its mutable state lives behind Arcs, so
    // both this handle and the CEF-owned handler observe the same state.
    let render_inner_main = render_inner.clone();

    let render_handler = KspRenderHandlerBuilder::build(render_inner);
    let client = KspClientBuilder::build(render_handler);
    let process_inner = KspBrowserProcessHandlerInner::new(
        client,
        boot_url,
        browser_slot.clone(),
        shared_texture_enabled,
    );
    let process_handler = KspBrowserProcessHandlerBuilder::build(process_inner);
    let app_inner = KspAppInner::new(process_handler);
    let mut app = KspAppBuilder::build(app_inner);

    // Session-scoped CEF cache so multiple sidecar instances don't
    // fight over the singleton lock.
    let cache_dir = std::env::temp_dir().join(format!("dragonglass-cef-{session_id}"));
    std::fs::create_dir_all(&cache_dir)?;
    let cache_path = CefString::from(cache_dir.to_str().unwrap());

    #[allow(unused_mut)]
    let mut settings = Settings {
        no_sandbox: 1,
        windowless_rendering_enabled: 1,
        external_message_pump: 1,
        root_cache_path: cache_path,
        ..Default::default()
    };

    // Windows has no helper .app bundle, so CEF by default uses the
    // main exe for renderer/gpu/utility subprocesses. The main exe
    // parses our URL + session-id positional args up front and bails
    // before hitting the `execute_process` defensive dispatch below,
    // so subprocess launches would fail with "UI path is not a
    // directory: --type=gpu-process". Point CEF at the dedicated
    // helper exe instead — its `main()` goes straight to
    // `execute_process`.
    #[cfg(any(target_os = "windows", target_os = "linux"))]
    {
        let exe = std::env::current_exe()?;
        #[cfg(target_os = "windows")]
        let helper_name = "dg-sidecar-helper.exe";
        #[cfg(target_os = "linux")]
        let helper_name = "dg-sidecar-helper";
        let helper = exe
            .parent()
            .ok_or_else(|| anyhow::anyhow!("sidecar exe has no parent dir"))?
            .join(helper_name);
        let helper_str = helper
            .to_str()
            .ok_or_else(|| anyhow::anyhow!("helper path is not valid UTF-8"))?;
        settings.browser_subprocess_path = CefString::from(helper_str);
    }

    let initialized = initialize(
        Some(args.as_main_args()),
        Some(&settings),
        Some(&mut app),
        std::ptr::null_mut(),
    );
    if initialized != 1 {
        anyhow::bail!("cef::initialize failed");
    }

    eprintln!("entering CEF message pump loop");

    // In-progress navigate URL accumulator. Lives across drain calls
    // because the plugin's multi-slot navigate write may straddle our
    // 8 ms sleep.
    let mut nav: Option<NavAccumulator> = None;

    // Manual pump loop. Sleep interval is 8 ms — balances latency
    // against GPU contention with Unity's Metal work.
    loop {
        do_message_loop_work();

        // Drain input events from the SHM ring buffer and inject them
        // into CEF. Resize needs the render handler (to swap the
        // canvas bridge + update atomics); navigate needs both the
        // cross-slot accumulator and the browser handle for
        // `main_frame().load_url()`. Mouse events fall through to
        // `inject_input_event`.
        if let Ok(slot) = browser_slot.lock() {
            if let Some(ref browser) = *slot {
                if let Some(host) = browser.host() {
                    use dg_shm::layout::{
                        INPUT_NAVIGATE, INPUT_NAVIGATE_CHUNK, INPUT_RESIZE, MAX_NAV_URL_BYTES,
                    };
                    // Full device_scale_factor CEF rasters at — native
                    // device scale × supersample. Mouse coords arrive in
                    // paint pixels (window × render_scale), so injection
                    // must divide by this combined factor to reach DIP.
                    let device_scale =
                        render_inner_main.device_scale() * render_inner_main.render_scale();
                    #[cfg(target_os = "linux")]
                    if let Some(ref srv) = canvas_server {
                        if let Some(req_uuid) = srv.take_requested_uuid() {
                            let (w, h) = render_inner_main.window_size();
                            let rs = render_inner_main.render_scale();
                            let (pw, ph) = (scale_dim(w, rs), scale_dim(h, rs));
                            if req_uuid == dg_gpu::CPU_FALLBACK_UUID {
                                eprintln!(
                                    "plugin requested CPU SHM fallback ({pw}x{ph}) — enabling CPU copy path"
                                );
                                render_inner_main.set_cpu_fallback_active(true);
                                match render_inner_main.ensure_shm_canvas(pw, ph) {
                                    Ok(_) => host.invalidate(cef::PaintElementType::default()),
                                    Err(e) => {
                                        eprintln!("cpu shm fallback init failed: {e}");
                                        srv.publish_error(dg_gpu::CANVAS_STATUS_ERROR, req_uuid);
                                    }
                                }
                            } else {
                                eprintln!(
                                    "recreating vulkan bridge for Unity GL UUID {} ({pw}x{ph})",
                                    dg_gpu::format_uuid(&req_uuid)
                                );
                                match dg_gpu::VulkanBridge::create(pw, ph, Some(req_uuid)) {
                                    Ok(bridge) => match bridge.export_canvas_fd() {
                                        Ok(fd) => {
                                            render_inner_main.set_cpu_fallback_active(false);
                                            srv.publish_canvas(bridge.descriptor(), fd);
                                            render_inner_main.set_vulkan_bridge(bridge);
                                            host.invalidate(cef::PaintElementType::default());
                                        }
                                        Err(e) => {
                                            eprintln!(
                                                "uuid switch export_canvas_fd failed: {e} — falling back to CPU SHM"
                                            );
                                            render_inner_main.set_cpu_fallback_active(true);
                                            if render_inner_main.ensure_shm_canvas(pw, ph).is_ok() {
                                                host.invalidate(cef::PaintElementType::default());
                                            }
                                        }
                                    },
                                    Err(e) => {
                                        eprintln!(
                                            "{e} — falling back to CPU SHM copy path"
                                        );
                                        render_inner_main.set_cpu_fallback_active(true);
                                        match render_inner_main.ensure_shm_canvas(pw, ph) {
                                            Ok(_) => {
                                                host.invalidate(cef::PaintElementType::default());
                                            }
                                            Err(se) => {
                                                eprintln!("cpu shm fallback init failed: {se}");
                                                srv.publish_error(
                                                    dg_gpu::CANVAS_STATUS_UUID_MISMATCH,
                                                    req_uuid,
                                                );
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }

                    input_ring.drain(|evt| match evt.kind {
                        INPUT_RESIZE => {
                            nav = None;
                            handle_resize(
                                &render_inner_main,
                                &host,
                                evt,
                                #[cfg(target_os = "linux")]
                                canvas_server.as_deref(),
                            );
                        }
                        INPUT_NAVIGATE => {
                            let n = (evt.extra as usize).min(MAX_NAV_URL_BYTES);
                            nav = Some(NavAccumulator {
                                expected: n,
                                buf: Vec::with_capacity(n),
                            });
                        }
                        INPUT_NAVIGATE_CHUNK => match nav.as_mut() {
                            Some(acc) => {
                                push_nav_chunk(&mut acc.buf, &evt, acc.expected);
                                if acc.buf.len() >= acc.expected {
                                    match std::str::from_utf8(&acc.buf) {
                                        Ok(url) => {
                                            if let Some(frame) = browser.main_frame() {
                                                frame.load_url(Some(&CefString::from(url)));
                                            }
                                        }
                                        Err(_) => {
                                            eprintln!("nav: dropped non-UTF-8 URL");
                                        }
                                    }
                                    nav = None;
                                }
                            }
                            None => {
                                eprintln!("nav: stray chunk without header — dropping");
                            }
                        },
                        _ => inject_input_event(&host, evt, device_scale),
                    });
                }
            }
        }

        std::thread::sleep(std::time::Duration::from_millis(8));
    }

    #[allow(unreachable_code)]
    {
        shutdown();
        Ok(())
    }
}
