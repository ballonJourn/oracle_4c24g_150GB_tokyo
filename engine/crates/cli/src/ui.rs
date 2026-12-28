//! Terminal output and desktop notifications.

use std::io::{IsTerminal as _, Write as _};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use oci_arm_catcher_core::{Environment, Event, RetryReason, catcher, clean};

/// Prints progress, counts down between attempts, and notifies on the way out.
pub struct Console {
    started: Instant,
    interactive: bool,
    /// Fast polling: print a summary every [`SUMMARY_EVERY`] instead of two lines per attempt
    /// (at 1.5 s that would be ~115k journal lines a day).
    quiet: bool,
    capacity_since_summary: u64,
    attempts: u64,
    last_summary: Instant,
}

/// Quiet mode kicks in below this interval.
const QUIET_BELOW: Duration = Duration::from_secs(30);
/// Summary cadence in quiet mode.
const SUMMARY_EVERY: Duration = Duration::from_secs(300);
/// Attempts printed in full before quiet mode starts summarising.
const LOUD_FIRST: u64 = 3;

impl Console {
    pub fn new(interval: Duration) -> Self {
        Self {
            started: Instant::now(),
            interactive: std::io::stdout().is_terminal(),
            quiet: interval < QUIET_BELOW,
            capacity_since_summary: 0,
            attempts: 0,
            last_summary: Instant::now(),
        }
    }

    fn loud(&self) -> bool {
        !self.quiet || self.attempts <= LOUD_FIRST
    }

    fn maybe_summary(&mut self) {
        if self.quiet
            && self.last_summary.elapsed() >= SUMMARY_EVERY
            && self.capacity_since_summary > 0
        {
            println!(
                "{} {} attempts in the last {} min, all \"Out of host capacity\" (total {})",
                dim(&self.stamp()),
                self.capacity_since_summary,
                SUMMARY_EVERY.as_secs() / 60,
                self.attempts
            );
            self.capacity_since_summary = 0;
            self.last_summary = Instant::now();
        }
    }

    /// `[+hh:mm:ss]` since start: on a multi-day hunt, more useful than wall-clock time.
    fn stamp(&self) -> String {
        let s = self.started.elapsed().as_secs();
        format!("[+{:02}:{:02}:{:02}]", s / 3600, s / 60 % 60, s % 60)
    }
}

impl Environment for Console {
    fn event(&mut self, event: Event<'_>) {
        match event {
            Event::Attempt {
                number,
                availability_domain,
            } => {
                self.attempts = number;
                if self.loud() {
                    println!(
                        "{} Attempt #{number}  {}",
                        dim(&self.stamp()),
                        dim(&format!("({availability_domain})"))
                    );
                    if self.quiet && number == LOUD_FIRST {
                        println!(
                            "{}",
                            dim("  (fast polling: from now on a summary every 5 min)")
                        );
                    }
                }
            }
            Event::GuardFailed { error, .. } => println!(
                "  -> {}  {}",
                red(&clean(&error.to_string(), 300)),
                dim(
                    "[could not list instances; skipping this attempt rather than launching blind]"
                )
            ),
            Event::Retrying {
                reason: RetryReason::OutOfCapacity,
                ..
            } if !self.loud() => {
                self.capacity_since_summary += 1;
                self.maybe_summary();
            }
            Event::Retrying {
                error,
                reason,
                wait,
            } => {
                let label = match reason {
                    RetryReason::OutOfCapacity => "no capacity yet",
                    RetryReason::Throttled => "throttled",
                    RetryReason::ServerError => "OCI server error",
                    RetryReason::Network => "network error, resending the same request",
                };
                // "Code: message" -> code in red, so a new kind of error stands out.
                let text = clean(&error.to_string(), 400);
                let line = match text.split_once(": ") {
                    Some((code, message)) => format!("{}: {message}", red(code)),
                    None => red(&text),
                };
                if reason == RetryReason::Throttled {
                    println!(
                        "  -> {line}  {}",
                        dim(&format!("[{label}, backing off {}s]", wait.as_secs()))
                    );
                } else {
                    println!("  -> {line}  {}", dim(&format!("[{label}]")));
                }
            }
        }
    }

    fn sleep(&mut self, duration: Duration) {
        if !self.interactive || duration < Duration::from_secs(5) {
            std::thread::sleep(duration);
            return;
        }
        let end = Instant::now() + duration;
        let mut out = std::io::stdout();
        while let Some(left) = end.checked_duration_since(Instant::now()) {
            let s = left.as_secs();
            let _ = write!(
                out,
                "\r  {}",
                yellow(&format!("... next attempt in {:02}:{:02} ", s / 60, s % 60))
            );
            let _ = out.flush();
            std::thread::sleep(left.min(Duration::from_secs(1)));
        }
        let _ = write!(out, "\r\x1b[K");
        let _ = out.flush();
    }

    fn new_token(&mut self) -> String {
        catcher::random_token()
    }
}

/// ANSI styling only on a terminal, and never with `NO_COLOR` set (https://no-color.org).
fn color() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty())
    })
}

fn paint(code: &str, text: &str) -> String {
    if color() {
        format!("\x1b[{code}m{text}\x1b[0m")
    } else {
        text.to_owned()
    }
}

pub fn dim(text: &str) -> String {
    paint("2", text)
}

pub fn red(text: &str) -> String {
    paint("31", text)
}

pub fn yellow(text: &str) -> String {
    paint("33", text)
}

pub fn green(text: &str) -> String {
    paint("1;32", text)
}

/// Best-effort desktop notification; the terminal output is the record.
/// Print an error and its causes to stderr.
pub fn report_error(error: &anyhow::Error) {
    // Messages are multi-line on purpose (hints); clean each line on its own.
    for (i, line) in error.to_string().lines().enumerate() {
        eprintln!(
            "{}{}",
            if i == 0 { "error: " } else { "" },
            clean(line, 600)
        );
    }
    for cause in error.chain().skip(1) {
        eprintln!("  caused by: {}", clean(&cause.to_string(), 600));
    }
}
