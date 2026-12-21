//! A progress bar for long commands, drawn on standard error when it's a
//! terminal:
//!
//! ```text
//! Importing  ████████████████▌░░░░░░░░░░░░░░░░░░░░░░░  41%  1,234/3,010 commits
//! ```

use std::io::{IsTerminal, Write};
use std::time::{Duration, Instant};

/// How long a command runs before the bar appears, so quick ones don't
/// flash it.
const DELAY: Duration = Duration::from_millis(200);

/// How often the bar is drawn again, at most.
const FRAME: Duration = Duration::from_millis(33);

/// The widest the bar itself gets, in columns.
const MAX_WIDTH: usize = 40;

/// The bar's colors, from its start to its end: butter yellow to a
/// browned-butter orange.
const FROM: (u8, u8, u8) = (0xff, 0xe0, 0x7a);
const TO: (u8, u8, u8) = (0xf0, 0x8c, 0x2c);
const EMPTY: (u8, u8, u8) = (0x5c, 0x5c, 0x5c);

/// Eighths of a cell, for the bar's leading edge.
const PARTS: [char; 8] = [' ', '▏', '▎', '▍', '▌', '▋', '▊', '▉'];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Colors {
    None,
    Ansi256,
    TrueColor,
}

pub struct Bar {
    /// What's happening, such as `Importing`.
    label: &'static str,
    /// What's counted, such as `commits`.
    unit: &'static str,
    started: Instant,
    last_drawn: Option<Instant>,
    /// Whether to draw at all: only on a terminal.
    enabled: bool,
    colors: Colors,
}

impl Bar {
    pub fn new(label: &'static str, unit: &'static str) -> Bar {
        let term = std::env::var("TERM").unwrap_or_default();
        let enabled = std::io::stderr().is_terminal() && term != "dumb";
        let colors = if std::env::var_os("NO_COLOR").is_some_and(|value| !value.is_empty()) {
            Colors::None
        } else if std::env::var("COLORTERM")
            .is_ok_and(|value| value == "truecolor" || value == "24bit")
        {
            Colors::TrueColor
        } else {
            Colors::Ansi256
        };
        Bar {
            label,
            unit,
            started: Instant::now(),
            last_drawn: None,
            enabled,
            colors,
        }
    }

    /// Shows that `done` of `total` are done.
    pub fn set(&mut self, done: u64, total: u64) {
        if !self.enabled || total == 0 {
            return;
        }
        let now = Instant::now();
        if now.duration_since(self.started) < DELAY {
            return;
        }
        let due = self
            .last_drawn
            .is_none_or(|last| now.duration_since(last) >= FRAME);
        if !due && done < total {
            return;
        }
        self.last_drawn = Some(now);
        let columns = ratatui::crossterm::terminal::size()
            .map(|(columns, _)| usize::from(columns))
            .unwrap_or(80);
        let line = render(self.label, self.unit, done, total, columns, self.colors);
        let mut stderr = std::io::stderr().lock();
        let _ = write!(stderr, "\r{line}\x1b[K");
        let _ = stderr.flush();
    }

    /// Clears the bar, so what's printed next starts on a clean line.
    pub fn finish(&mut self) {
        if self.last_drawn.take().is_some() {
            let mut stderr = std::io::stderr().lock();
            let _ = write!(stderr, "\r\x1b[K");
            let _ = stderr.flush();
        }
    }
}

impl Drop for Bar {
    fn drop(&mut self) {
        self.finish();
    }
}

/// One frame of the bar, fitted to `columns`.
fn render(
    label: &str,
    unit: &str,
    done: u64,
    total: u64,
    columns: usize,
    colors: Colors,
) -> String {
    let done = done.min(total);
    let fraction = done as f64 / total as f64;
    let percent = format!("{:>3}%", (fraction * 100.0).floor() as u64);
    let count = format!("{}/{} {unit}", thousands(done), thousands(total));
    // Two spaces between each part, and a column spare so the cursor
    // never wraps.
    let fixed = label.chars().count() + percent.len() + count.chars().count() + 7;
    let width = columns.saturating_sub(fixed).min(MAX_WIDTH);
    if width < 10 {
        return format!("{label}  {percent}");
    }
    format!(
        "{label}  {}  {percent}  {count}",
        bar(fraction, width, colors)
    )
}

fn bar(fraction: f64, width: usize, colors: Colors) -> String {
    let eighths = (fraction * (width * 8) as f64).round() as usize;
    let full = eighths / 8;
    let part = eighths % 8;
    let mut text = String::new();
    for cell in 0..width {
        let shade = if width > 1 {
            cell as f64 / (width - 1) as f64
        } else {
            0.0
        };
        let (glyph, color) = if cell < full {
            ('█', blend(FROM, TO, shade))
        } else if cell == full && part > 0 {
            (PARTS[part], blend(FROM, TO, shade))
        } else {
            ('░', EMPTY)
        };
        text.push_str(&paint(color, colors));
        text.push(glyph);
    }
    if colors != Colors::None {
        text.push_str("\x1b[39m");
    }
    text
}

fn blend(from: (u8, u8, u8), to: (u8, u8, u8), at: f64) -> (u8, u8, u8) {
    let mix = |a: u8, b: u8| (f64::from(a) + (f64::from(b) - f64::from(a)) * at).round() as u8;
    (mix(from.0, to.0), mix(from.1, to.1), mix(from.2, to.2))
}

/// The escape that sets the text color to `rgb`, as the terminal can.
fn paint((r, g, b): (u8, u8, u8), colors: Colors) -> String {
    match colors {
        Colors::None => String::new(),
        Colors::TrueColor => format!("\x1b[38;2;{r};{g};{b}m"),
        Colors::Ansi256 => {
            // The nearest color in the 6×6×6 cube.
            let level = |value: u8| (u16::from(value) * 5 + 127) / 255;
            let index = 16 + 36 * level(r) + 6 * level(g) + level(b);
            format!("\x1b[38;5;{index}m")
        }
    }
}

/// A count with commas between thousands, such as `12,345`.
fn thousands(count: u64) -> String {
    let digits = count.to_string();
    let mut text = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            text.push(',');
        }
        text.push(digit);
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fills_the_bar_by_eighths() {
        let plain = |fraction| bar(fraction, 10, Colors::None);
        assert_eq!(plain(0.0), "░░░░░░░░░░");
        assert_eq!(plain(0.45), "████▌░░░░░");
        assert_eq!(plain(1.0), "██████████");
    }

    #[test]
    fn fits_the_terminal() {
        let line = render("Importing", "commits", 1234, 3010, 120, Colors::None);
        assert_eq!(
            line,
            format!(
                "Importing  {}   40%  1,234/3,010 commits",
                bar(0.41, 40, Colors::None)
            )
        );
        assert_eq!(
            render("Importing", "commits", 1, 2, 30, Colors::None),
            "Importing   50%"
        );
    }

    #[test]
    fn writes_thousands_with_commas() {
        assert_eq!(thousands(0), "0");
        assert_eq!(thousands(999), "999");
        assert_eq!(thousands(1000), "1,000");
        assert_eq!(thousands(1_234_567), "1,234,567");
    }
}
