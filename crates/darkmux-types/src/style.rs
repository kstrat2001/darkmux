//! ANSI styling helpers for terminal output; `set_colorize_override` forces color on or off.

use std::io::IsTerminal;
use std::sync::atomic::{AtomicU8, Ordering};

/// Process-global override for colorize behavior.
/// 0 = auto-detect (TTY + NO_COLOR), 1 = force on, 2 = force off.
const OVERRIDE_AUTO: u8 = 0;
const OVERRIDE_ON: u8 = 1;
const OVERRIDE_OFF: u8 = 2;

static COLORIZE_OVERRIDE: AtomicU8 = AtomicU8::new(OVERRIDE_AUTO);

/// `NO_COLOR` wins; then `CLICOLOR_FORCE` turns color on without a TTY (the daemon's panels read
/// stdout through a pipe); else the TTY decides. Why: #1569.
pub fn colorize_enabled() -> bool {
    match COLORIZE_OVERRIDE.load(Ordering::SeqCst) {
        OVERRIDE_ON => true,   // forced on
        OVERRIDE_OFF => false,  // forced off
        _ => {
            if std::env::var("NO_COLOR").is_ok() {
                return false;
            }
            if std::env::var("CLICOLOR_FORCE").is_ok_and(|v| !v.is_empty() && v != "0") {
                return true;
            }
            std::io::stdout().is_terminal()
        }
    }
}

/// `Some(true)` forces color on, `Some(false)` off (`--json`), `None` returns to auto-detect.
pub fn set_colorize_override(val: Option<bool>) {
    COLORIZE_OVERRIDE.store(match val {
        Some(true) => OVERRIDE_ON,
        Some(false) => OVERRIDE_OFF,
        None => OVERRIDE_AUTO,
    }, Ordering::SeqCst);
}

/// Usable width in columns, or `None` when stdout is not a terminal, so piped output keeps its full
/// form. An exported `COLUMNS` wins even when piped; then the TTY and `ioctl(TIOCGWINSZ)`.
#[must_use]
pub fn terminal_width() -> Option<usize> {
    if let Some(c) = std::env::var("COLUMNS").ok().and_then(|v| v.parse::<usize>().ok()).filter(|c| *c > 0) {
        return Some(c);
    }
    if !std::io::stdout().is_terminal() {
        return None;
    }
    terminal_width_ioctl()
}

/// Unix only; elsewhere the width comes from `COLUMNS` alone.
#[cfg(unix)]
fn terminal_width_ioctl() -> Option<usize> {
    // SAFETY: `winsize` is four `u16`s, valid all-zero; the pointer is to a live local,
    // read only when `ioctl` reports success.
    let cols = unsafe {
        let mut ws: libc::winsize = std::mem::zeroed();
        if libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut ws) == 0 {
            ws.ws_col as usize
        } else {
            0
        }
    };
    // A successful ioctl can still report 0 (e.g. a pty with no size set).
    (cols > 0).then_some(cols)
}

#[cfg(not(unix))]
fn terminal_width_ioctl() -> Option<usize> {
    None
}

/// Wrap `s` in green ANSI escape (success indicator).
#[must_use]
pub fn success(s: &str) -> String { colorize("32", s) }

/// Wrap `s` in yellow ANSI escape (warning indicator).
#[must_use]
pub fn warn(s: &str) -> String { colorize("33", s) }

/// Wrap `s` in red ANSI escape (error indicator).
#[must_use]
pub fn error(s: &str) -> String { colorize("31", s) }

/// Wrap `s` in dim ANSI escape (secondary text).
#[must_use]
pub fn dim(s: &str) -> String { colorize("2", s) }

/// Wrap `s` in cyan ANSI escape (accent / label).
#[must_use]
pub fn accent(s: &str) -> String { colorize("36", s) }

/// Wrap `s` in bold + cyan ANSI escape (header / title).
#[must_use]
pub fn header(s: &str) -> String { colorize("1;36", s) }

/// Wrap `s` in bold ANSI escape (emphasis).
#[must_use]
pub fn bold(s: &str) -> String { colorize("1", s) }

/// `text` as an OSC 8 hyperlink to `url`, only when color is enabled (piped output stays byte-clean).
/// Control bytes in `url` are stripped; it is not otherwise escaped. Why: #1569.
#[must_use]
pub fn link(url: &str, text: &str) -> String {
    if !colorize_enabled() {
        return text.to_string();
    }
    // `ESC` and `BEL` would end the escape early.
    let safe: String = url.chars().filter(|c| !c.is_control()).collect();
    format!("\x1b]8;;{safe}\x1b\\{text}\x1b]8;;\x1b\\")
}

/// Internal helper: wrap `s` in the given ANSI code when coloring is enabled.
fn colorize(code: &str, s: &str) -> String {
    if colorize_enabled() {
        format!("\x1b[{}m{}\x1b[0m", code, s)
    } else {
        s.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// When override is OFF, every helper returns the input unchanged —
    /// no ANSI escape sequences at all.
    #[serial_test::serial]
    #[test]
    fn override_off_returns_plain() {
        set_colorize_override(Some(false));

        assert!(!success("ok").contains("\x1b["));
        assert!(!warn("ok").contains("\x1b["));
        assert!(!error("ok").contains("\x1b["));
        assert!(!dim("ok").contains("\x1b["));
        assert!(!accent("ok").contains("\x1b["));
        assert!(!header("ok").contains("\x1b["));
        assert!(!bold("ok").contains("\x1b["));

        assert_eq!(success("ok"), "ok");
        assert_eq!(warn("ok"), "ok");

        // Why: #1569.
        assert_eq!(link("http://127.0.0.1:8765/", "m1"), "m1");
        assert!(!link("http://x/", "m1").contains('\x1b'));

        set_colorize_override(None); // restore
    }

    /// `ESC ] 8 ; ; <url> ESC \  <text>  ESC ] 8 ; ; ESC \`, frozen. Why: #1569.
    #[serial_test::serial]
    #[test]
    fn link_emits_the_exact_osc8_sequence() {
        set_colorize_override(Some(true));

        assert_eq!(
            link("http://127.0.0.1:8765/mission/m1/graph", "◆ m1"),
            "\x1b]8;;http://127.0.0.1:8765/mission/m1/graph\x1b\\◆ m1\x1b]8;;\x1b\\"
        );

        set_colorize_override(None);
    }

    #[serial_test::serial]
    #[test]
    fn link_strips_control_bytes_that_would_break_out_of_the_escape() {
        set_colorize_override(Some(true));

        let out = link("http://x/\x1b\\evil\x07more\n", "t");
        // Exactly two STs: an injected ESC or BEL would add more.
        assert_eq!(out.matches("\x1b\\").count(), 2, "{out:?}");
        assert!(!out.contains('\x07'), "BEL also terminates OSC 8: {out:?}");
        assert!(!out.contains('\n'), "{out:?}");
        // The literal `\` is not a control byte and cannot end the escape.
        assert!(out.contains("http://x/\\evilmore"), "{out:?}");

        set_colorize_override(None);
    }

    /// When override is ON, helpers DO wrap with the expected ANSI codes.
    #[serial_test::serial]
    #[test]
    fn override_on_returns_ansi() {
        set_colorize_override(Some(true));

        assert!(success("ok").contains("\x1b[32m"));
        assert!(warn("ok").contains("\x1b[33m"));
        assert!(error("ok").contains("\x1b[31m"));
        assert!(dim("ok").contains("\x1b[2m"));
        assert!(accent("ok").contains("\x1b[36m"));
        assert!(header("ok").contains("\x1b[1;36m"));
        assert!(bold("ok").contains("\x1b[1m"));

        assert!(success("ok").ends_with("\x1b[0m"));
        assert!(warn("ok").ends_with("\x1b[0m"));
        assert!(error("ok").ends_with("\x1b[0m"));

        set_colorize_override(None); // restore
    }

    /// Why: #1569.
    #[serial_test::serial]
    #[test]
    fn clicolor_force_enables_without_a_tty_but_no_color_wins() {
        let prev_force = std::env::var("CLICOLOR_FORCE").ok();
        let prev_no = std::env::var("NO_COLOR").ok();
        unsafe {
            std::env::remove_var("NO_COLOR");
            std::env::set_var("CLICOLOR_FORCE", "1");
        }
        assert!(colorize_enabled(), "CLICOLOR_FORCE=1 must force color on a pipe");

        unsafe { std::env::set_var("CLICOLOR_FORCE", "0") };
        assert!(!colorize_enabled(), "CLICOLOR_FORCE=0 is not a force (test runs piped)");

        unsafe {
            std::env::set_var("CLICOLOR_FORCE", "1");
            std::env::set_var("NO_COLOR", "1");
        }
        assert!(!colorize_enabled(), "NO_COLOR wins over CLICOLOR_FORCE");

        unsafe {
            match prev_force {
                Some(v) => std::env::set_var("CLICOLOR_FORCE", v),
                None => std::env::remove_var("CLICOLOR_FORCE"),
            }
            match prev_no {
                Some(v) => std::env::set_var("NO_COLOR", v),
                None => std::env::remove_var("NO_COLOR"),
            }
        }
    }

    /// NO_COLOR env var disables coloring even when stdout is a TTY.
    #[serial_test::serial]
    #[test]
    fn no_color_disables_auto() {
        let had_no_color = std::env::var("NO_COLOR").is_ok();

        unsafe { std::env::set_var("NO_COLOR", "1"); }

        assert!(!colorize_enabled());

        unsafe { std::env::remove_var("NO_COLOR"); }

        // Under `cargo test` stdout is not a TTY: removing `NO_COLOR` alone must not turn color on.
        assert!(!success("x").contains("\x1b["));

        if had_no_color {
            unsafe { std::env::set_var("NO_COLOR", "1"); }
        } else {
            unsafe { std::env::remove_var("NO_COLOR"); }
        }

        set_colorize_override(None);
    }
}
