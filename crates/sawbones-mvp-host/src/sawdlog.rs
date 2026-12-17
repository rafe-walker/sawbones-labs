//! The daemon's own operational messages, as `saw1` events (telemetry brief,
//! item 6). They used to be free text on stderr (`sawd: ...`); now they are
//! lines made and written by `sawbones-telemetry`, with component `sawd`, a
//! short dotted event name and the old human text as `reason`.
//!
//! [`event_line`] is pure and returns the line; [`log`] writes it through the
//! process-wide `SAW_LOG` filter.

use sawbones_telemetry::{Event, Level};

/// The `saw1` line for a daemon message: component `sawd`, event `ev` and the
/// human text as `reason`.
#[must_use]
pub fn event_line(level: Level, ev: &str, reason: &str) -> String {
    Event::new(level, "sawd", ev).field("reason", reason).line()
}

/// Writes the daemon message for `ev` to stderr (see [`event_line`]).
pub fn log(level: Level, ev: &str, reason: &str) {
    sawbones_telemetry::emit_line(
        sawbones_telemetry::global_filter(),
        &event_line(level, ev, reason),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_daemon_message_has_the_shared_crates_format() {
        assert_eq!(
            event_line(Level::Info, "daemon.listening", "daemon listening"),
            "saw1 lvl=info comp=sawd ev=daemon.listening reason=\"daemon listening\""
        );
        let line = event_line(
            Level::Error,
            "fatal",
            "cannot read the configuration file: permission denied",
        );
        assert!(line.starts_with("saw1 lvl=error comp=sawd ev=fatal reason=\""));
        // The text the deploy checks look for is still in the line.
        assert!(line.contains("cannot read the configuration file: permission denied"));
        assert_eq!(
            sawbones_telemetry::line_head(&line),
            Some((Level::Error, "sawd"))
        );
    }

    #[test]
    fn a_message_with_a_newline_or_quote_stays_one_line() {
        let line = event_line(Level::Warn, "x", "a\nsaw1 lvl=error \"q\"");
        assert!(!line.contains('\n'), "{line:?}");
        assert!(line.contains("\\\"q\\\""), "{line}");
    }
}
