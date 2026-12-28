//! Terminal styling and testable interactive prompt helpers for `osh setup`.

use std::io::{BufRead, IsTerminal, Write};

/// Terminal rendering and interactivity capabilities detected from the environment.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub struct UiStyle {
    pub color: bool,
    pub unicode: bool,
    pub interactive: bool,
}

impl UiStyle {
    /// Detects capabilities from stdio TTY status, `TERM`, `NO_COLOR`, and `FORCE_COLOR`.
    #[must_use]
    pub fn detect() -> Self {
        let stdout_tty = std::io::stdout().is_terminal();
        let stdin_tty = std::io::stdin().is_terminal();
        let dumb = std::env::var("TERM").is_ok_and(|t| t == "dumb");
        let no_color = std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty());
        let force_color =
            std::env::var_os("FORCE_COLOR").is_some_and(|v| !v.is_empty() && v != "0");
        Self::from_flags(stdout_tty, stdin_tty, dumb, no_color, force_color)
    }

    /// Computes a [`UiStyle`] from explicit flags (used directly in unit tests).
    #[must_use]
    pub const fn from_flags(
        stdout_tty: bool,
        stdin_tty: bool,
        dumb: bool,
        no_color: bool,
        force_color: bool,
    ) -> Self {
        Self {
            color: !no_color && !dumb && (force_color || stdout_tty),
            unicode: stdout_tty && !dumb,
            interactive: stdin_tty && stdout_tty && !dumb,
        }
    }

    /// Plain ASCII, non-interactive style suitable for logs and deterministic tests.
    #[must_use]
    pub const fn plain() -> Self {
        Self {
            color: false,
            unicode: false,
            interactive: false,
        }
    }

    fn paint(&self, code: &str, text: &str) -> String {
        if self.color {
            format!("\x1b[{code}m{text}\x1b[0m")
        } else {
            text.to_owned()
        }
    }

    /// Green success badge (`✓` or `[ok]`).
    #[must_use]
    pub fn ok_badge(&self) -> String {
        let glyph = if self.unicode { "✓" } else { "[ok]" };
        self.paint("32", glyph)
    }

    /// Yellow warning badge (`!` or `[warn]`).
    #[must_use]
    pub fn warn_badge(&self) -> String {
        let glyph = if self.unicode { "!" } else { "[warn]" };
        self.paint("33", glyph)
    }

    /// Red failure badge (`✗` or `[fail]`).
    #[must_use]
    pub fn fail_badge(&self) -> String {
        let glyph = if self.unicode { "✗" } else { "[fail]" };
        self.paint("31", glyph)
    }

    /// Cyan info badge (`→` or `->`).
    #[must_use]
    pub fn info_badge(&self) -> String {
        let glyph = if self.unicode { "→" } else { "->" };
        self.paint("36", glyph)
    }

    /// Bold heading or emphasis.
    #[must_use]
    pub fn bold(&self, text: &str) -> String {
        self.paint("1", text)
    }

    /// Dimmed secondary text.
    #[must_use]
    pub fn dim(&self, text: &str) -> String {
        self.paint("2", text)
    }

    /// Highlighted shell command text.
    #[must_use]
    pub fn cmd(&self, text: &str) -> String {
        self.paint("36", text)
    }
}

/// Prompts for a yes/no confirmation with a clear default.
///
/// Empty input or EOF selects `default_yes`. Re-prompts up to 3 times on invalid answers.
///
/// # Errors
///
/// Returns an error if writing/reading fails or 3 consecutive invalid answers are given.
pub fn prompt_confirm(
    reader: &mut dyn BufRead,
    writer: &mut dyn Write,
    style: UiStyle,
    question: &str,
    default_yes: bool,
) -> Result<bool, String> {
    let hint = if default_yes { "[Y/n]" } else { "[y/N]" };
    let mut line = String::new();
    for attempt in 0..3 {
        write!(writer, "{} {} ", style.bold(question), style.dim(hint))
            .map_err(|e| format!("prompt write error: {e}"))?;
        writer
            .flush()
            .map_err(|e| format!("prompt flush error: {e}"))?;
        line.clear();
        let read = reader
            .read_line(&mut line)
            .map_err(|e| format!("prompt read error: {e}"))?;
        if read == 0 {
            let _ = writeln!(writer);
            return Ok(default_yes);
        }
        match line.trim().to_ascii_lowercase().as_str() {
            "" => return Ok(default_yes),
            "y" | "yes" => return Ok(true),
            "n" | "no" => return Ok(false),
            _ if attempt < 2 => {
                let _ = writeln!(writer, "Please answer y or n.");
            }
            _ => return Err("too many invalid confirmation responses".to_owned()),
        }
    }
    Ok(default_yes)
}

/// Prompts the user to pick one option from a 1-based numbered menu.
///
/// Empty input or EOF selects `default_idx`. Re-prompts up to 3 times on invalid answers.
///
/// # Errors
///
/// Returns an error if `options` is empty, `default_idx` is out of bounds, I/O fails,
/// or 3 consecutive invalid answers are entered.
pub fn prompt_choice(
    reader: &mut dyn BufRead,
    writer: &mut dyn Write,
    style: UiStyle,
    header: &str,
    options: &[(&str, &str)],
    default_idx: usize,
) -> Result<usize, String> {
    if options.is_empty() || default_idx >= options.len() {
        return Err("invalid choice menu configuration".to_owned());
    }
    writeln!(writer, "{}", style.bold(header)).map_err(|e| format!("prompt write error: {e}"))?;
    for (idx, (label, detail)) in options.iter().enumerate() {
        let marker = if idx == default_idx {
            style.dim(" (default)")
        } else {
            String::new()
        };
        if detail.is_empty() {
            writeln!(writer, "  {}) {}{}", idx + 1, label, marker)
                .map_err(|e| format!("prompt write error: {e}"))?;
        } else {
            writeln!(
                writer,
                "  {}) {}{}\n     {}",
                idx + 1,
                label,
                marker,
                style.dim(detail)
            )
            .map_err(|e| format!("prompt write error: {e}"))?;
        }
    }

    let mut line = String::new();
    for attempt in 0..3 {
        write!(
            writer,
            "{} {} ",
            style.bold(&format!("Choose [1-{}]", options.len())),
            style.dim(&format!("(default {}):", default_idx + 1))
        )
        .map_err(|e| format!("prompt write error: {e}"))?;
        writer
            .flush()
            .map_err(|e| format!("prompt flush error: {e}"))?;
        line.clear();
        let read = reader
            .read_line(&mut line)
            .map_err(|e| format!("prompt read error: {e}"))?;
        if read == 0 {
            let _ = writeln!(writer);
            return Ok(default_idx);
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return Ok(default_idx);
        }
        if let Ok(num) = trimmed.parse::<usize>()
            && (1..=options.len()).contains(&num)
        {
            return Ok(num - 1);
        }
        if attempt < 2 {
            let _ = writeln!(writer, "Enter a number between 1 and {}.", options.len());
        } else {
            return Err("too many invalid menu selections".to_owned());
        }
    }
    Ok(default_idx)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn ui_style_respects_no_color_force_color_and_dumb_term() {
        let tty = UiStyle::from_flags(true, true, false, false, false);
        assert!(tty.color);
        assert!(tty.unicode);
        assert!(tty.interactive);
        assert!(tty.ok_badge().contains("\x1b[32m"));

        let no_color = UiStyle::from_flags(true, true, false, true, true);
        assert!(!no_color.color);
        assert!(no_color.unicode);
        assert!(no_color.interactive);
        assert_eq!(no_color.ok_badge(), "✓");

        let dumb = UiStyle::from_flags(true, true, true, false, true);
        assert!(!dumb.color);
        assert!(!dumb.unicode);
        assert!(!dumb.interactive);
        assert_eq!(dumb.ok_badge(), "[ok]");

        let forced_pipe = UiStyle::from_flags(false, false, false, false, true);
        assert!(forced_pipe.color);
        assert!(!forced_pipe.unicode);
        assert!(!forced_pipe.interactive);
    }

    #[test]
    fn prompt_confirm_handles_default_eof_and_retries() {
        let style = UiStyle::plain();
        let mut out = Vec::new();
        assert!(
            prompt_confirm(&mut Cursor::new("\n"), &mut out, style, "Continue?", true).unwrap()
        );
        assert!(
            !prompt_confirm(&mut Cursor::new(""), &mut out, style, "Continue?", false).unwrap()
        );
        assert!(
            prompt_confirm(
                &mut Cursor::new("maybe\nyes\n"),
                &mut out,
                style,
                "Continue?",
                false
            )
            .unwrap()
        );
        assert!(
            prompt_confirm(
                &mut Cursor::new("a\nb\nc\n"),
                &mut out,
                style,
                "Continue?",
                false
            )
            .is_err()
        );
    }

    #[test]
    fn prompt_choice_handles_default_eof_and_bounds() {
        let style = UiStyle::plain();
        let opts = [("PATH", "Reversible"), ("Skip", "")];
        let mut out = Vec::new();
        assert_eq!(
            prompt_choice(&mut Cursor::new("\n"), &mut out, style, "Pick:", &opts, 0).unwrap(),
            0
        );
        assert_eq!(
            prompt_choice(&mut Cursor::new(""), &mut out, style, "Pick:", &opts, 1).unwrap(),
            1
        );
        assert_eq!(
            prompt_choice(
                &mut Cursor::new("9\n2\n"),
                &mut out,
                style,
                "Pick:",
                &opts,
                0
            )
            .unwrap(),
            1
        );
        assert!(
            prompt_choice(
                &mut Cursor::new("x\ny\nz\n"),
                &mut out,
                style,
                "Pick:",
                &opts,
                0
            )
            .is_err()
        );
    }
}
