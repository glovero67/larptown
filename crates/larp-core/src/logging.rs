//! One tracing setup for every binary.
//!
//! Filter with `LARP_LOG` (falls back to `RUST_LOG`), e.g.
//! `LARP_LOG=larp_loader=trace,info`. A plain release build logs info
//! and above whatever the filter asks for; a build with the `diagnostics`
//! feature can log every level and by default logs the layer's own debug
//! lines too.
//!
//! # Levels
//!
//! - `error`: something failed and has consequences the layer cannot
//!   cover (the device is removed, a call with no fallback fails).
//! - `warn`: something went wrong or is not supported and the layer fell
//!   back in a way that may show (a feature refused, a file missing, a view
//!   left null). Once per kind, with a count if it repeats; never for an
//!   expected event.
//! - `info`, what a release build shows: what is running (build, console,
//!   title, device, the settings and switches in effect, the upscaler),
//!   milestones (the world is running, the title exited), and the periodic
//!   frame line with the presents' timing. A few dozen lines at the start,
//!   then a few lines each report.
//! - `debug`, what a diagnostics build shows: the periodic reports of
//!   counters, once-per-kind notes, the debugging switches' states, and
//!   events that come at most a few hundred times a run.
//! - `trace`: one line per object, call or frame beyond that; shown only
//!   when `LARP_LOG` asks for it.
//!
//! # Form
//!
//! - A message starts with its subject and a colon (`copy queue: ...`,
//!   `pipelines: ...`): the thing it is about, in plain words, not the
//!   module, which the target already names.
//! - Then what happened, in plain words. A report says what it counts and
//!   over what (`per frame`, `since the last line`).
//! - Every number has a label and a unit (`sent 12.3 MB/frame`,
//!   `waited 0.4 ms`); identifiers are fields (`hash=...`).
//! - No history and no commentary: no "as before", run names, or why the
//!   code is as it is. That is for comments.
//! - A count that shows a wrong premise when it is not 0 says `expected 0`.
//! - A long report continues on lines indented two spaces; no line much
//!   past 200 characters.

use tracing_subscriber::EnvFilter;
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

/// The most verbose level this build can log.
const CAP: LevelFilter = if cfg!(feature = "diagnostics") {
    LevelFilter::TRACE
} else {
    LevelFilter::INFO
};

/// The filter without `LARP_LOG`: info, and in a diagnostics build the
/// debug lines of the layer's own crates (every target starting `larp`).
const DEFAULT: &str = if cfg!(feature = "diagnostics") {
    "info,larp=debug"
} else {
    "info"
};

pub fn init() {
    let filter = filter(
        std::env::var("LARP_LOG").ok(),
        std::env::var("RUST_LOG").ok(),
    );
    let queued = queued_wanted(std::env::var("LARP_LOG_ASYNC").ok().as_deref()) && queue::start();
    let _ = tracing_subscriber::registry()
        .with(CAP)
        .with(filter)
        .with(
            tracing_subscriber::fmt::layer()
                .with_target(true)
                .with_writer(queue::Maker { queued }),
        )
        .try_init();
}

/// Whether `LARP_LOG_ASYNC`'s value asks for lines written by a thread of
/// their own (`1`; anything else, or unset: written by the thread that says
/// them, as before).
fn queued_wanted(value: Option<&str>) -> bool {
    value.is_some_and(|v| v.trim() == "1")
}

/// Writes every line said so far (`LARP_LOG_ASYNC=1`; nothing to do
/// otherwise). For before the process ends on purpose.
pub fn flush() {
    queue::flush();
}

/// `LARP_LOG_ASYNC=1`: lines are written to stderr by the `larp-log` thread.
///
/// A write to stderr is one `WriteFile`, and with stderr sent to a file it
/// was seen to block the thread that says the line for 30 to 330 ms (the
/// frame meter's lines on the presenting thread: a hitch each). Queued, a
/// line costs its thread a copy and a channel send. Lines keep their order.
/// Warnings and errors still wait until they are written (and every line
/// before them), a panic writes the queue first; what an abrupt end of the
/// process can lose is the info lines of its last moments.
mod queue {
    use std::io::Write;
    use std::sync::OnceLock;
    use std::sync::mpsc::{Sender, SyncSender, channel, sync_channel};
    use std::time::Duration;

    use tracing::{Level, Metadata};
    use tracing_subscriber::fmt::MakeWriter;

    enum Message {
        Line(Vec<u8>),
        /// Answered once everything sent before it is written.
        Written(SyncSender<()>),
    }

    static QUEUE: OnceLock<Sender<Message>> = OnceLock::new();

    /// Starts the writing thread; false (lines stay direct) if it cannot.
    pub(super) fn start() -> bool {
        let (send, receive) = channel::<Message>();
        let run = move || {
            for message in receive {
                match message {
                    Message::Line(line) => {
                        let _ = std::io::stderr().write_all(&line);
                    }
                    Message::Written(done) => {
                        let _ = done.send(());
                    }
                }
            }
        };
        if std::thread::Builder::new().name("larp-log".into()).spawn(run).is_err() {
            return false;
        }
        if QUEUE.set(send).is_err() {
            return false;
        }
        let before = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            flush();
            before(info);
        }));
        true
    }

    /// Waits until the lines sent so far are written (two seconds at most:
    /// an end of the process must not hang on a disk).
    pub(super) fn flush() {
        if let Some(queue) = QUEUE.get() {
            let (done, written) = sync_channel(1);
            if queue.send(Message::Written(done)).is_ok() {
                let _ = written.recv_timeout(Duration::from_secs(2));
            }
        }
    }

    /// Where an event's line goes.
    pub(super) struct Maker {
        pub(super) queued: bool,
    }

    pub(super) struct Writer {
        queued: bool,
        /// A warning or an error: written before its thread goes on.
        wait: bool,
    }

    impl<'a> MakeWriter<'a> for Maker {
        type Writer = Writer;

        fn make_writer(&'a self) -> Writer {
            Writer { queued: self.queued, wait: false }
        }

        fn make_writer_for(&'a self, meta: &Metadata<'_>) -> Writer {
            Writer { queued: self.queued, wait: *meta.level() <= Level::WARN }
        }
    }

    impl Write for Writer {
        fn write(&mut self, line: &[u8]) -> std::io::Result<usize> {
            let sent = self.queued
                && QUEUE.get().is_some_and(|queue| queue.send(Message::Line(line.to_vec())).is_ok());
            if !sent {
                return std::io::stderr().write(line);
            }
            if self.wait {
                flush();
            }
            Ok(line.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
}

/// The filter `LARP_LOG`'s value asks for, else `RUST_LOG`'s, else
/// [`DEFAULT`]. Surrounding whitespace goes, as cmd keeps it (`set
/// LARP_LOG=info && ...` stores `"info "`, which the filter would read as a
/// target named `info `), and an empty value is as unset (the filter reads
/// it as no level at all, not even errors).
fn filter(larp: Option<String>, rust: Option<String>) -> EnvFilter {
    [larp, rust]
        .into_iter()
        .flatten()
        .map(|v| v.trim().to_owned())
        .find(|v| !v.is_empty())
        .and_then(|v| EnvFilter::try_new(v).ok())
        .unwrap_or_else(|| EnvFilter::new(DEFAULT))
}

#[cfg(test)]
mod tests {
    use super::{DEFAULT, filter};
    use tracing_subscriber::filter::LevelFilter;

    fn read(larp: Option<&str>, rust: Option<&str>) -> String {
        filter(larp.map(str::to_owned), rust.map(str::to_owned)).to_string()
    }

    #[test]
    fn an_empty_value_is_as_unset() {
        assert_eq!(read(Some(""), None), DEFAULT);
        assert_eq!(read(Some("  "), None), DEFAULT);
        assert_eq!(read(Some(""), Some("warn")), "warn");
        let off = filter(Some(String::new()), None).max_level_hint();
        assert_ne!(
            off,
            Some(LevelFilter::OFF),
            "an empty LARP_LOG must not silence every line"
        );
    }

    #[test]
    fn the_spaces_cmd_keeps_are_not_part_of_the_filter() {
        assert_eq!(read(Some("info "), None), "info");
        assert_eq!(
            read(Some("larp_loader=trace,info "), None),
            "larp_loader=trace,info"
        );
        assert_eq!(read(None, Some(" debug\r")), "debug");
    }

    #[test]
    fn lines_are_queued_only_when_asked_with_1() {
        use super::queued_wanted;
        assert!(!queued_wanted(None));
        assert!(!queued_wanted(Some("")));
        assert!(!queued_wanted(Some("0")));
        assert!(!queued_wanted(Some("true")));
        assert!(queued_wanted(Some("1")));
        assert!(queued_wanted(Some("1 ")));
    }

    #[test]
    fn larp_log_wins_over_rust_log() {
        assert_eq!(read(Some("warn"), Some("trace")), "warn");
        assert_eq!(read(None, Some("trace")), "trace");
        assert_eq!(read(None, None), DEFAULT);
    }
}
