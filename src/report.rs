//! Command output: human-readable lines, or JSON lines for the GUI and scripts.

use std::io::{ErrorKind, IsTerminal, Write};

use serde_json::{json, Value};

/// How many warning lines a run may print before the rest are only counted: a
/// 60 000-entry package must not bury the summary.
pub const MAX_WARN_LINES: usize = 10;

#[derive(Clone, Copy)]
pub struct Reporter {
    pub json: bool,
    /// Suppress informational lines; warnings and errors still appear.
    pub quiet: bool,
}

impl Reporter {
    pub const fn new(json: bool) -> Self {
        Self { json, quiet: false }
    }

    /// The same streams with informational lines muted, for reading a header a
    /// command deliberately does not print.
    pub const fn silenced(&self) -> Self {
        Self { json: self.json, quiet: true }
    }

    pub const fn with_quiet(mut self, quiet: bool) -> Self {
        self.quiet = quiet;
        self
    }

    pub fn is_json(&self) -> bool {
        self.json
    }

    pub fn line(&self, text: impl AsRef<str>) {
        if !self.json && !self.quiet {
            emit(text.as_ref());
        }
    }

    /// Output the command exists to produce (a listing, a dumped index); printed
    /// even under `--quiet`.
    pub fn out(&self, text: impl AsRef<str>) {
        if !self.json {
            emit(text.as_ref());
        }
    }

    /// A warning the user should see: `[!] …` for a human, a `warn` event for a
    /// consumer (`--quiet` does not mute it, and it never goes to stderr only).
    pub fn warn(&self, message: impl AsRef<str>) {
        let message = message.as_ref();
        if self.json {
            emit(&json!({ "event": "warn", "message": message }).to_string());
        } else {
            emit(&format!("[!] {message}"));
        }
    }

    /// A progress counter: a terminal gets one rewritten line, a redirected
    /// stdout keeps one line per update, `--json`/`--quiet` get nothing (the JSON
    /// stream carries `progress` events).
    pub fn progress_line(&self, text: impl AsRef<str>) {
        if self.json || self.quiet {
            return;
        }
        let text = text.as_ref();
        let stdout = std::io::stdout();
        if !stdout.is_terminal() {
            emit(text);
            return;
        }
        let mut out = stdout.lock();
        let _ = write!(out, "\r{text}\u{1b}[K");
        let _ = out.flush();
    }

    pub fn event(&self, value: Value) {
        if self.json {
            emit(&value.to_string());
        }
    }

    pub fn progress(&self, phase: &str, done: usize, total: usize) {
        self.event(json!({
            "event": "progress",
            "phase": phase,
            "done": done,
            "total": total,
        }));
    }

    pub fn result(&self, value: Value) {
        self.event(json!({ "event": "result", "data": value }));
    }

    pub fn error(&self, message: &str) {
        self.event(json!({ "event": "error", "message": message }));
        eprintln!("[-] {message}");
    }
}

/// Write one stdout line without panicking when the reader goes away
/// (`mnpkgtools list … | head` must not abort with a Rust panic).
fn emit(text: &str) {
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    if let Err(e) = writeln!(out, "{text}").and_then(|()| out.flush()) {
        if e.kind() == ErrorKind::BrokenPipe {
            std::process::exit(0);
        }
        eprintln!("[-] stdout write failed: {e}");
    }
}
