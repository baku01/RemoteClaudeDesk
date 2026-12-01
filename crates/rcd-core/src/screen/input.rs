//! Mouse and keyboard, through `enigo`. Positions are screen units: physical pixels on Windows
//! (enigo switches the thread to per-monitor DPI awareness for them), points on macOS.

use std::time::Duration;

use anyhow::{anyhow, bail, Result};
use enigo::{Axis, Button, Coordinate, Direction, Enigo, Key, Keyboard as _, Mouse as _, Settings};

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

    pub fn click(&mut self, (x, y): (i32, i32), button: MouseButton, clicks: u32) -> Result<()> {
        self.enigo.move_mouse(x, y, Coordinate::Abs)?;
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
        let keys = parse_keys(combo)?;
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
            self.enigo.move_mouse(x, y, Coordinate::Abs)?;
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
        self.enigo.move_mouse(from.0, from.1, Coordinate::Abs)?;
        pause(50);
        self.enigo.button(Button::Left, Direction::Press)?;
        let steps = 12;
        let mut moved = Ok(());
        for i in 1..=steps {
            let x = from.0 + (to.0 - from.0) * i / steps;
            let y = from.1 + (to.1 - from.1) * i / steps;
            moved = self.enigo.move_mouse(x, y, Coordinate::Abs);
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
}
