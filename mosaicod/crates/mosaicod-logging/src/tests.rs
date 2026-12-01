//! Tests of the use cases of the logs: which logs we keep and what they carry.
//!
//! Each test writes to its own buffer in memory and reads it back.

use std::sync::{Arc, Mutex};

use crate::logger::LogWriter;
use crate::{LogFormat, LogLevel, Logger, LoggerConfig};

/// The logs written by a test logger, kept in memory.
#[derive(Clone, Default)]
struct MemLog(Arc<Mutex<Vec<u8>>>);

impl MemLog {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }

    /// The logs in the JSON format, one object per line.
    fn json_lines(&self) -> Vec<serde_json::Value> {
        self.text()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }
}

/// Sends the logs of `log` to `logger` only, without installing it, so each test
/// keeps its own destination.
fn emit(logger: &Logger, log: impl FnOnce()) {
    tracing::dispatcher::with_default(logger.dispatch(), log);
}

/// A logger with `RUST_LOG` set to `rust_log`, and the logs it writes.
fn mem_logger(level: LogLevel, format: LogFormat, rust_log: Option<&str>) -> (Logger, MemLog) {
    let log = MemLog::default();
    let cfg = LoggerConfig::new(level, format);
    let logger = Logger::with_writer(&cfg, rust_log, LogWriter::Memory(log.0.clone()));
    (logger, log)
}

#[test]
fn the_destination_receives_the_logs() {
    let (logger, log) = mem_logger(LogLevel::Info, LogFormat::Plain, None);

    emit(&logger, || {
        tracing::info!(tag = "ingest", "wrote {} rows", 42)
    });

    let text = log.text();
    assert!(text.contains("INFO"), "{text}");
    assert!(text.contains("wrote 42 rows"), "{text}");
    assert!(text.contains("tag=\"ingest\""), "{text}");
}

#[test]
fn logs_below_the_level_are_dropped() {
    let (logger, log) = mem_logger(LogLevel::Warning, LogFormat::Plain, None);

    emit(&logger, || tracing::info!("too detailed"));
    emit(&logger, || tracing::warn!("disk almost full"));

    let text = log.text();
    assert!(!text.contains("too detailed"), "{text}");
    assert!(text.contains("disk almost full"), "{text}");
}

#[test]
fn debug_level_keeps_trace_logs() {
    let (logger, log) = mem_logger(LogLevel::Debug, LogFormat::Plain, None);

    emit(&logger, || tracing::trace!("every detail"));

    assert!(log.text().contains("every detail"));
}

/// Logs of other crates, like `sqlx`, are too noisy, so we drop them.
#[test]
fn logs_of_other_crates_are_dropped() {
    let (logger, log) = mem_logger(LogLevel::Debug, LogFormat::Plain, None);

    emit(
        &logger,
        || tracing::info!(target: "sqlx::query", "select 1"),
    );

    assert_eq!(log.text(), "");
}

/// A developer can still keep the logs of other crates with `RUST_LOG`.
#[test]
fn rust_log_keeps_other_crates() {
    let (logger, log) = mem_logger(LogLevel::Warning, LogFormat::Plain, Some("sqlx=debug"));

    emit(
        &logger,
        || tracing::debug!(target: "sqlx::query", "select 1"),
    );

    assert!(log.text().contains("select 1"));
}

/// Use case: a `RUST_LOG` left in the environment of a service must not hide the logs
/// of mosaicod, like the audit logs kept for legal compliance.
#[test]
fn rust_log_adds_to_the_level() {
    let (logger, log) = mem_logger(LogLevel::Warning, LogFormat::Plain, Some("sqlx=debug"));

    emit(&logger, || {
        tracing::warn!(target: "mosaicod_core", "permission denied");
        tracing::info!(target: "mosaicod_core", "too detailed");
    });

    let text = log.text();
    assert!(text.contains("permission denied"), "{text}");
    assert!(!text.contains("too detailed"), "{text}");
}

/// `RUST_LOG` still decides for the targets it lists, mosaicod included.
#[test]
fn rust_log_overrides_the_level_of_its_targets() {
    let (logger, log) = mem_logger(
        LogLevel::Warning,
        LogFormat::Plain,
        Some("mosaicod_store=debug"),
    );

    emit(&logger, || {
        tracing::debug!(target: "mosaicod_store", "chunk written");
        tracing::debug!(target: "mosaicod_core", "too detailed");
    });

    let text = log.text();
    assert!(text.contains("chunk written"), "{text}");
    assert!(!text.contains("too detailed"), "{text}");
}

/// A level without a target, like `RUST_LOG=debug`, applies to mosaicod too.
#[test]
fn a_global_rust_log_level_applies_to_mosaicod() {
    let (logger, log) = mem_logger(LogLevel::Warning, LogFormat::Plain, Some("debug"));

    emit(&logger, || {
        tracing::debug!(target: "mosaicod_core", "every detail");
        tracing::debug!(target: "sqlx::query", "select 1");
    });

    let text = log.text();
    assert!(text.contains("every detail"), "{text}");
    assert!(text.contains("select 1"), "{text}");
}

/// Use case: a `RUST_LOG=off` or `RUST_LOG=error` left in the environment of a service
/// must not hide the logs of the configuration, like the audit logs kept for legal
/// compliance.
#[test]
fn a_quieter_global_rust_log_level_keeps_the_level() {
    for rust_log in ["off", "error"] {
        let (logger, log) = mem_logger(LogLevel::Info, LogFormat::Plain, Some(rust_log));

        emit(&logger, || {
            tracing::info!(target: "mosaicod_core", "sequence downloaded");
            tracing::warn!(target: "sqlx::query", "slow query");
        });

        let text = log.text();
        assert!(text.contains("sequence downloaded"), "{rust_log}: {text}");
        assert!(!text.contains("slow query"), "{rust_log}: {text}");
    }
}

#[test]
fn a_blank_rust_log_keeps_the_level() {
    let (logger, log) = mem_logger(LogLevel::Warning, LogFormat::Plain, Some(" "));

    emit(&logger, || tracing::info!("too detailed"));

    assert_eq!(log.text(), "");
}

/// A developer who mistypes `RUST_LOG` learns why the logs of other crates are
/// missing, instead of getting the level of the configuration without a word.
#[test]
fn an_invalid_rust_log_is_reported() {
    let (logger, log) = mem_logger(LogLevel::Warning, LogFormat::Plain, Some("sqlx=loud"));

    emit(&logger, || logger.report_ignored_filter());

    let text = log.text();
    assert!(text.contains("RUST_LOG=\"sqlx=loud\" is ignored"), "{text}");
}

#[test]
fn a_valid_rust_log_is_not_reported() {
    let (logger, log) = mem_logger(LogLevel::Warning, LogFormat::Plain, Some("sqlx=debug"));

    emit(&logger, || logger.report_ignored_filter());

    assert_eq!(log.text(), "");
}

/// Use case: a log interceptor or a log agent reads the logs and forwards them to an
/// aggregator. JSON lines carry the time, the level and the fields, so they don't have
/// to parse the text.
#[test]
fn json_output_is_one_object_per_log() {
    let (logger, log) = mem_logger(LogLevel::Info, LogFormat::Json, None);

    emit(&logger, || {
        tracing::info!(tag = "ingest", rows = 42, "batch written")
    });
    emit(&logger, || tracing::error!(status = 500, "write failed"));

    let lines = log.json_lines();
    assert_eq!(lines.len(), 2);
    assert!(lines[0]["timestamp"].is_string());
    assert_eq!(lines[0]["level"], "INFO");
    assert_eq!(lines[0]["fields"]["message"], "batch written");
    assert_eq!(lines[0]["fields"]["tag"], "ingest");
    assert_eq!(lines[0]["fields"]["rows"], 42);
    assert_eq!(lines[1]["level"], "ERROR");
    assert_eq!(lines[1]["fields"]["status"], 500);
}

/// Use case: the sysadmin looks for malicious accesses, like a user that downloads every
/// sequence to dump the database. The user, the resource and the status code are
/// separate fields, so the aggregator can filter and count them.
#[test]
fn audit_fields_are_separate() {
    let (logger, log) = mem_logger(LogLevel::Info, LogFormat::Json, None);

    emit(&logger, || {
        tracing::info!(
            tag = "audit",
            user = "alice",
            sequence = "run_42",
            status = 200,
            "sequence downloaded"
        )
    });
    emit(&logger, || {
        tracing::warn!(
            tag = "audit",
            user = "bob",
            status = 403,
            "permission denied"
        )
    });

    let lines = log.json_lines();
    assert_eq!(lines.len(), 2);

    let fields = &lines[0]["fields"];
    assert_eq!(fields["message"], "sequence downloaded");
    assert_eq!(fields["tag"], "audit");
    assert_eq!(fields["user"], "alice");
    assert_eq!(fields["sequence"], "run_42");
    assert_eq!(fields["status"], 200);

    assert_eq!(lines[1]["level"], "WARN");
    assert_eq!(lines[1]["fields"]["user"], "bob");
    assert_eq!(lines[1]["fields"]["status"], 403);
}

/// Only a terminal shows colors, so other places never get color codes, even in the
/// pretty format.
#[test]
fn logs_off_a_terminal_have_no_colors() {
    let (logger, log) = mem_logger(LogLevel::Info, LogFormat::Pretty, None);

    emit(&logger, || {
        tracing::info!(user = "alice", "sequence downloaded")
    });

    let text = log.text();
    assert!(text.contains("sequence downloaded"), "{text}");
    assert!(!text.contains('\u{1b}'), "{text}");
}

/// Use case: a user picks a name with a line break, hoping to forge a log line in the
/// logs that the sysadmin reads.
#[test]
fn a_line_break_in_a_value_stays_in_its_log() {
    let (logger, log) = mem_logger(LogLevel::Info, LogFormat::Plain, None);

    emit(&logger, || {
        tracing::info!("sequence {} created", "evil\nERROR fake log")
    });

    let text = log.text();
    assert_eq!(text.lines().count(), 1, "{text}");
    assert!(text.contains("evil\\nERROR fake log"), "{text}");
}

/// Use case: a user picks a name with the escape sequence of a terminal, hoping to
/// recolor or rewrite what the sysadmin reads.
#[test]
fn a_terminal_escape_in_a_value_is_escaped() {
    for format in [LogFormat::Plain, LogFormat::Pretty, LogFormat::Json] {
        let (logger, log) = mem_logger(LogLevel::Info, format, None);

        emit(&logger, || {
            tracing::info!(
                user = "\u{1b}[2Jevil",
                "sequence {} created",
                "\u{1b}[31mred"
            )
        });

        let text = log.text();
        assert!(!text.contains('\u{1b}'), "{format:?}: {text}");
    }
}
