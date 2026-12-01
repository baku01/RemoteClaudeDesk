//! Mouse and keyboard, through `enigo`. Positions are screen units: physical pixels on Windows
//! (enigo switches the thread to per-monitor DPI awareness for them), points on macOS.

use std::time::Duration;

use anyhow::{anyhow, bail, Result};
use enigo::{Axis, Button, Direction, Enigo, Key, Keyboard as _, Mouse as _, Settings};

use crate::protocol::{MouseButton, ScrollDirection};

pub struct Input {
    enigo: Enigo,
}

impl Input {
    pub fn new() -> Result<Self> {
        let settings = Settings {
            // The app asks for its permissions at startup (`permissions`), not mid-session.
            open_prompt_to_get_permissions: false,
            ..Settings::default()
        };
        let enigo = Enigo::new(&settings).map_err(|e| {
            anyhow!(
                "cannot control the mouse and keyboard ({e}). On macOS the app needs Accessibility \
                 permission (System Settings → Privacy & Security)."
            )
        })?;
        Ok(Self { enigo })
    }

    /// Puts the pointer at a screen position. On Windows through `SetCursorPos`: enigo 0.6.1
    /// scales absolute moves to the primary monitor only (no `MOUSEEVENTF_VIRTUALDESK`), which
    /// misses on a second monitor; `SetCursorPos` takes the same physical pixels (the screen
    /// thread is per-monitor DPI aware) on any monitor, and posts the move apps react to.
    fn pointer(&mut self, x: i32, y: i32) -> Result<()> {
        #[cfg(windows)]
        {
            unsafe { windows::Win32::UI::WindowsAndMessaging::SetCursorPos(x, y) }.map_err(|e| anyhow!("moving the pointer: {e}"))?;
            Ok(())
        }
        #[cfg(not(windows))]
        {
            self.enigo.move_mouse(x, y, enigo::Coordinate::Abs)?;
            Ok(())
        }
    }

    pub fn click(&mut self, (x, y): (i32, i32), button: MouseButton, clicks: u32) -> Result<()> {
        self.pointer(x, y)?;
        pause(30);
        let button = match button {
            MouseButton::Left => Button::Left,
            MouseButton::Right => Button::Right,
            MouseButton::Middle => Button::Middle,
        };
        for _ in 0..clicks.clamp(1, 3) {
            self.enigo.button(button, Direction::Click)?;
            pause(40);
        }
        Ok(())
    }

    /// Moves the pointer without clicking: hover menus, tooltips.
    pub fn move_to(&mut self, (x, y): (i32, i32)) -> Result<()> {
        self.pointer(x, y)?;
        Ok(())
    }

    pub fn type_text(&mut self, text: &str) -> Result<()> {
        // Line breaks as Enter, which every text field understands.
        for (i, line) in text.split('\n').enumerate() {
            if i > 0 {
                self.enigo.key(Key::Return, Direction::Click)?;
            }
            let line = line.trim_end_matches('\r');
            if !line.is_empty() {
                self.enigo.text(line)?;
            }
        }
        Ok(())
    }

    /// Holds the modifiers, taps the last key, releases in reverse.
    pub fn keys(&mut self, combo: &str) -> Result<()> {
        let keys = parse_keys(combo)?.into_iter().map(physical).collect::<Result<Vec<_>>>()?;
        let (last, modifiers) = keys.split_last().ok_or_else(|| anyhow!("no key given"))?;
        for k in modifiers {
            self.enigo.key(*k, Direction::Press)?;
        }
        let tapped = self.enigo.key(*last, Direction::Click);
        for k in modifiers.iter().rev() {
            let _ = self.enigo.key(*k, Direction::Release);
        }
        tapped?;
        Ok(())
    }

    pub fn scroll(&mut self, at: Option<(i32, i32)>, direction: ScrollDirection, amount: i32) -> Result<()> {
        if let Some((x, y)) = at {
            self.pointer(x, y)?;
            pause(30);
        }
        let amount = amount.clamp(1, 30);
        // Positive lengths scroll down and right.
        let (length, axis) = match direction {
            ScrollDirection::Down => (amount, Axis::Vertical),
            ScrollDirection::Up => (-amount, Axis::Vertical),
            ScrollDirection::Right => (amount, Axis::Horizontal),
            ScrollDirection::Left => (-amount, Axis::Horizontal),
        };
        self.enigo.scroll(length, axis)?;
        Ok(())
    }

    /// Press, move in steps (apps ignore a jump), release.
    pub fn drag(&mut self, from: (i32, i32), to: (i32, i32)) -> Result<()> {
        self.pointer(from.0, from.1)?;
        pause(50);
        self.enigo.button(Button::Left, Direction::Press)?;
        let steps = 12;
        let mut moved = Ok(());
        for i in 1..=steps {
            let x = from.0 + (to.0 - from.0) * i / steps;
            let y = from.1 + (to.1 - from.1) * i / steps;
            moved = self.pointer(x, y);
            if moved.is_err() {
                break;
            }
            pause(15);
        }
        let released = self.enigo.button(Button::Left, Direction::Release);
        moved?;
        released?;
        Ok(())
    }
}

/// On macOS a character key becomes its fixed key code. For `Key::Unicode`, enigo 0.6 asks the
/// keyboard layout (`TISCopyCurrentKeyboardInputSource`), and macOS 15 aborts the whole process
/// when that happens off the main thread, which is where the screen worker runs
/// (enigo-rs/enigo#352; fixed upstream after 0.6.1). Codes are positions on the ANSI keyboard,
/// which ABNT2 and other QWERTY layouts share for letters and digits; shortcuts are what this is
/// for, while text goes through `type`, which needs no layout.
#[cfg(target_os = "macos")]
fn physical(key: Key) -> Result<Key> {
    let Key::Unicode(c) = key else { return Ok(key) };
    let code: u32 = match c.to_ascii_lowercase() {
        'a' => 0x00,
        's' => 0x01,
        'd' => 0x02,
        'f' => 0x03,
        'h' => 0x04,
        'g' => 0x05,
        'z' => 0x06,
        'x' => 0x07,
        'c' => 0x08,
        'v' => 0x09,
        'b' => 0x0B,
        'q' => 0x0C,
        'w' => 0x0D,
        'e' => 0x0E,
        'r' => 0x0F,
        'y' => 0x10,
        't' => 0x11,
        '1' => 0x12,
        '2' => 0x13,
        '3' => 0x14,
        '4' => 0x15,
        '6' => 0x16,
        '5' => 0x17,
        '=' | '+' => 0x18,
        '9' => 0x19,
        '7' => 0x1A,
        '-' | '_' => 0x1B,
        '8' => 0x1C,
        '0' => 0x1D,
        ']' => 0x1E,
        'o' => 0x1F,
        'u' => 0x20,
        '[' => 0x21,
        'i' => 0x22,
        'p' => 0x23,
        'l' => 0x25,
        'j' => 0x26,
        '\'' => 0x27,
        'k' => 0x28,
        ';' => 0x29,
        '\\' => 0x2A,
        ',' => 0x2B,
        '/' => 0x2C,
        'n' => 0x2D,
        'm' => 0x2E,
        '.' => 0x2F,
        '`' => 0x32,
        _ => bail!("\"{c}\" cannot be part of a key combination on macOS; enter text with a type action"),
    };
    Ok(Key::Other(code))
}

#[cfg(not(target_os = "macos"))]
fn physical(key: Key) -> Result<Key> {
    Ok(key)
}

fn pause(ms: u64) {
    std::thread::sleep(Duration::from_millis(ms));
}

/// `ctrl+shift+s`, `cmd+space`, `alt+f4`, `enter`... `cmd`, `win`, `meta` and `super` are the
/// same key: Command on macOS, Windows on Windows.
pub fn parse_keys(combo: &str) -> Result<Vec<Key>> {
    let parts: Vec<&str> = combo.split('+').map(str::trim).collect();
    // A lone "+" (or "ctrl++") means the plus key.
    let parts: Vec<&str> = if combo.trim().ends_with("++") || combo.trim() == "+" {
        let mut p: Vec<&str> = parts.into_iter().filter(|p| !p.is_empty()).collect();
        p.push("+");
        p
    } else {
        parts
    };
    parts.iter().map(|p| key(p)).collect()
}

fn key(name: &str) -> Result<Key> {
    let lower = name.to_lowercase();
    let key = match lower.as_str() {
        "ctrl" | "control" => Key::Control,
        "alt" | "option" | "opt" => Key::Alt,
        "shift" => Key::Shift,
        "cmd" | "command" | "meta" | "win" | "windows" | "super" => Key::Meta,
        "enter" | "return" => Key::Return,
        "tab" => Key::Tab,
        "esc" | "escape" => Key::Escape,
        "space" => Key::Space,
        "backspace" => Key::Backspace,
        "delete" | "del" => Key::Delete,
        "up" => Key::UpArrow,
        "down" => Key::DownArrow,
        "left" => Key::LeftArrow,
        "right" => Key::RightArrow,
        "home" => Key::Home,
        "end" => Key::End,
        "pageup" | "page_up" => Key::PageUp,
        "pagedown" | "page_down" => Key::PageDown,
        "f1" => Key::F1,
        "f2" => Key::F2,
        "f3" => Key::F3,
        "f4" => Key::F4,
        "f5" => Key::F5,
        "f6" => Key::F6,
        "f7" => Key::F7,
        "f8" => Key::F8,
        "f9" => Key::F9,
        "f10" => Key::F10,
        "f11" => Key::F11,
        "f12" => Key::F12,
        _ => {
            let mut chars = lower.chars();
            match (chars.next(), chars.next()) {
                (Some(c), None) => Key::Unicode(c),
                _ => bail!("unknown key \"{name}\" in a combination such as ctrl+s, alt+f4 or cmd+space"),
            }
        }
    };
    Ok(key)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_combinations() {
        assert_eq!(parse_keys("ctrl+s").unwrap(), vec![Key::Control, Key::Unicode('s')]);
        assert_eq!(parse_keys("Cmd+Shift+T").unwrap(), vec![Key::Meta, Key::Shift, Key::Unicode('t')]);
        assert_eq!(parse_keys("alt+F4").unwrap(), vec![Key::Alt, Key::F4]);
        assert_eq!(parse_keys("enter").unwrap(), vec![Key::Return]);
        assert_eq!(parse_keys("ctrl++").unwrap(), vec![Key::Control, Key::Unicode('+')]);
        assert!(parse_keys("ctrl+banana").is_err());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_combinations_never_ask_the_layout() {
        let keys: Vec<Key> = parse_keys("cmd+shift+S")
            .unwrap()
            .into_iter()
            .map(|k| physical(k).unwrap())
            .collect();
        assert_eq!(keys, vec![Key::Meta, Key::Shift, Key::Other(0x01)]);
        assert_eq!(physical(Key::Unicode('+')).unwrap(), Key::Other(0x18));
        assert!(physical(Key::Unicode('ç')).is_err());
    }
}
