use chrono::{DateTime, Local};
use indicatif::{MultiProgress, ProgressBar, ProgressDrawTarget, ProgressStyle};
use owo_colors::OwoColorize;
use std::io::{self, IsTerminal, Write};
use std::sync::atomic::{AtomicBool, Ordering};

/// Format an optional Unix timestamp (seconds) in local time as `YYYY-MM-DD HH:MM:SS`.
pub fn format_local_timestamp(ts: Option<i64>) -> String {
    ts.and_then(|secs| DateTime::from_timestamp(secs, 0))
        .map(|dt| {
            let local: DateTime<Local> = dt.with_timezone(&Local);
            local.format("%Y-%m-%d %H:%M:%S").to_string()
        })
        .unwrap_or_default()
}

static COLOR_ENABLED: AtomicBool = AtomicBool::new(true);
static VERBOSE_ENABLED: AtomicBool = AtomicBool::new(false);

pub fn init_color(no_color_flag: bool) {
    let env_no_color = std::env::var_os("NO_COLOR").is_some();
    let is_tty = io::stdout().is_terminal();
    let enabled = !no_color_flag && !env_no_color && is_tty;
    COLOR_ENABLED.store(enabled, Ordering::Relaxed);
}

pub fn init_verbose(verbose_flag: bool) {
    let env_verbose = std::env::var("HAYAKU_VERBOSE")
        .map(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes" | "on"))
        .unwrap_or(false);
    VERBOSE_ENABLED.store(verbose_flag || env_verbose, Ordering::Relaxed);
}

#[inline]
pub fn is_verbose() -> bool {
    VERBOSE_ENABLED.load(Ordering::Relaxed)
}

#[inline]
pub fn verbose(msg: &str) {
    if is_verbose() {
        eprintln!("{}", style_dim(&format!("[verbose] {msg}")));
    }
}

#[inline]
pub fn warn(msg: &str) {
    eprintln!("{} {msg}", style_yellow("WARN "));
}

#[inline]
pub fn color_enabled() -> bool {
    COLOR_ENABLED.load(Ordering::Relaxed)
}

#[inline]
pub fn is_stdout_tty() -> bool {
    io::stdout().is_terminal()
}

#[inline]
pub fn is_stderr_tty() -> bool {
    io::stderr().is_terminal()
}

/// Format a byte count into a concise human-readable size (e.g., `12.4 MiB`).
pub fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.2} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.1} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

macro_rules! define_style {
    ($fn_name:ident, $method:ident) => {
        pub fn $fn_name(s: &str) -> String {
            if color_enabled() {
                format!("{}", s.$method())
            } else {
                s.to_string()
            }
        }
    };
}

define_style!(style_green, green);
define_style!(style_yellow, yellow);
define_style!(style_red, red);
define_style!(style_cyan, cyan);
define_style!(style_dim, bright_black);
define_style!(style_bold, bold);

/// Render an aligned plain-text table directly to a buffered writer.
pub fn write_table<W: Write>(
    out: &mut W,
    headers: &[&str],
    rows: &[Vec<String>],
) -> io::Result<()> {
    let cols = headers.len();
    let mut widths: Vec<usize> = headers.iter().map(|h| h.len()).collect();

    for row in rows {
        for (i, cell) in row.iter().enumerate().take(cols) {
            let w = visible_len(cell);
            if w > widths[i] {
                widths[i] = w;
            }
        }
    }

    // Header line
    for (i, h) in headers.iter().enumerate() {
        if i + 1 < cols {
            write!(out, "{:<width$}  ", h, width = widths[i])?;
        } else {
            writeln!(out, "{}", h)?;
        }
    }
    // Underline
    for (i, &w) in widths.iter().enumerate() {
        let dashes = "-".repeat(headers[i].len());
        if i + 1 < cols {
            write!(out, "{:<width$}  ", dashes, width = w)?;
        } else {
            writeln!(out, "{}", dashes)?;
        }
    }
    // Rows
    for row in rows {
        for (i, cell) in row.iter().enumerate().take(cols) {
            if i + 1 < cols {
                let pad = widths[i].saturating_sub(visible_len(cell));
                write!(out, "{}{}  ", cell, " ".repeat(pad))?;
            } else {
                writeln!(out, "{}", cell)?;
            }
        }
    }
    Ok(())
}

/// Strip ANSI escape codes to measure display width accurately.
fn visible_len(s: &str) -> usize {
    let mut len = 0usize;
    let mut bytes = s.bytes().peekable();
    while let Some(b) = bytes.next() {
        if b == 0x1b && bytes.peek() == Some(&b'[') {
            bytes.next();
            for c in bytes.by_ref() {
                if (0x40..=0x7e).contains(&c) {
                    break;
                }
            }
        } else {
            // Approximate UTF-8 char boundary
            if (b & 0xc0) != 0x80 {
                len += 1;
            }
        }
    }
    len
}

/// Create a MultiProgress that renders only when stderr is a TTY (non-blocking, hidden in pipes/tests).
pub fn create_multi_progress(quiet: bool) -> MultiProgress {
    let mp = MultiProgress::new();
    if quiet || !is_stderr_tty() {
        mp.set_draw_target(ProgressDrawTarget::hidden());
    }
    mp
}

pub fn download_bar_style() -> ProgressStyle {
    ProgressStyle::with_template(
        "{spinner:.cyan} {prefix:<18.bold} [{bar:28.cyan/blue}] {bytes}/{total_bytes} ({bytes_per_sec}, {eta})",
    )
    .unwrap_or_else(|_| ProgressStyle::default_bar())
    .progress_chars("=>-")
}

pub fn spinner_style() -> ProgressStyle {
    ProgressStyle::with_template("{spinner:.cyan} {prefix:<18.bold} {msg}")
        .unwrap_or_else(|_| ProgressStyle::default_spinner())
}

pub fn make_spinner(mp: &MultiProgress, prefix: &str, msg: &str) -> ProgressBar {
    let pb = mp.add(ProgressBar::new_spinner());
    pb.set_style(spinner_style());
    pb.set_prefix(prefix.to_string());
    pb.set_message(msg.to_string());
    pb.enable_steady_tick(std::time::Duration::from_millis(80));
    pb
}

/// Fast lightweight JSON syntax highlighter for `hk cat` on TTY (caller provides buffering).
pub fn write_highlighted_json<W: Write>(writer: &mut W, raw: &str) -> io::Result<()> {
    if !color_enabled() {
        return writer.write_all(raw.as_bytes());
    }
    let bytes = raw.as_bytes();
    let len = bytes.len();
    let mut i = 0;

    while i < len {
        match bytes[i] {
            b'"' => {
                let start = i;
                i += 1;
                while i < len {
                    if bytes[i] == b'\\' {
                        i = (i + 2).min(len);
                    } else if bytes[i] == b'"' {
                        i += 1;
                        break;
                    } else {
                        i += 1;
                    }
                }
                let token = &raw[start..i];
                // Look ahead for ':' to determine if this string is an object key
                let mut j = i;
                while j < len && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if j < len && bytes[j] == b':' {
                    write!(writer, "{}", token.cyan())?;
                } else {
                    write!(writer, "{}", token.green())?;
                }
            }
            b'0'..=b'9' | b'-' => {
                let start = i;
                i += 1;
                while i < len
                    && (bytes[i].is_ascii_digit()
                        || matches!(bytes[i], b'.' | b'e' | b'E' | b'+' | b'-'))
                {
                    i += 1;
                }
                write!(writer, "{}", (&raw[start..i]).yellow())?;
            }
            b't' if raw[i..].starts_with("true") => {
                write!(writer, "{}", "true".magenta())?;
                i += 4;
            }
            b'f' if raw[i..].starts_with("false") => {
                write!(writer, "{}", "false".magenta())?;
                i += 5;
            }
            b'n' if raw[i..].starts_with("null") => {
                write!(writer, "{}", "null".bright_black())?;
                i += 4;
            }
            _ => {
                // Write single UTF-8 char
                let ch = raw[i..].chars().next().unwrap();
                write!(writer, "{}", ch)?;
                i += ch.len_utf8();
            }
        }
    }
    Ok(())
}
