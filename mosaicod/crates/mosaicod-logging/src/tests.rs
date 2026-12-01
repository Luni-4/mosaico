//! Tests of the use cases of the logs: where they go and what they carry.
//!
//! Each test writes to its own temporary file and reads it back.

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::{Destination, LogFormat, LogLevel, Logger, LoggerConfig};

/// A path in the temporary directory that no other test uses.
fn unique_path() -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    std::env::temp_dir().join(format!(
        "mosaicod-logging-{}-{}.log",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ))
}

/// A temporary log file, removed when the test ends.
struct TempLog(PathBuf);

impl TempLog {
    /// A new path. The file starts missing.
    fn new() -> Self {
        let path = unique_path();
        let _ = std::fs::remove_file(&path);
        Self(path)
    }

    fn config(&self, level: LogLevel, format: LogFormat) -> LoggerConfig {
        LoggerConfig {
            level,
            format,
            destination: Destination::File(self.0.clone()),
        }
    }

    fn text(&self) -> String {
        std::fs::read_to_string(&self.0).unwrap_or_default()
    }

    /// The logs of a JSON file, one object per line.
    fn json_lines(&self) -> Vec<serde_json::Value> {
        self.text()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }
}

impl Drop for TempLog {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// A temporary directory, removed with its content when the test ends, even when it
/// fails.
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let path = unique_path();
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Sends the logs of `log` to `logger` only, without installing it, so each test
/// keeps its own destination.
fn emit(logger: &Logger, log: impl FnOnce()) {
    tracing::dispatcher::with_default(logger.dispatch(), log);
}

/// A logger that writes to a new temporary file, and that file.
fn file_logger(level: LogLevel, format: LogFormat) -> (Logger, TempLog) {
    let log = TempLog::new();
    let logger = Logger::with_filter(&log.config(level, format), None).unwrap();
    (logger, log)
}

#[test]
fn the_destination_receives_the_logs() {
    let (logger, log) = file_logger(LogLevel::Info, LogFormat::Plain);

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
    let (logger, log) = file_logger(LogLevel::Warning, LogFormat::Plain);

    emit(&logger, || tracing::info!("too detailed"));
    emit(&logger, || tracing::warn!("disk almost full"));

    let text = log.text();
    assert!(!text.contains("too detailed"), "{text}");
    assert!(text.contains("disk almost full"), "{text}");
}

#[test]
fn debug_level_keeps_trace_logs() {
    let (logger, log) = file_logger(LogLevel::Debug, LogFormat::Plain);

    emit(&logger, || tracing::trace!("every detail"));

    assert!(log.text().contains("every detail"));
}

/// Logs of other crates, like `sqlx`, are too noisy, so we drop them.
#[test]
fn logs_of_other_crates_are_dropped() {
    let (logger, log) = file_logger(LogLevel::Debug, LogFormat::Plain);

    emit(
        &logger,
        || tracing::info!(target: "sqlx::query", "select 1"),
    );

    assert_eq!(log.text(), "");
}

/// A developer can still keep the logs of other crates with `RUST_LOG`.
#[test]
fn rust_log_keeps_other_crates() {
    let log = TempLog::new();
    let cfg = log.config(LogLevel::Warning, LogFormat::Plain);
    let logger = Logger::with_filter(&cfg, Some("sqlx=debug")).unwrap();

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
    let log = TempLog::new();
    let cfg = log.config(LogLevel::Warning, LogFormat::Plain);
    let logger = Logger::with_filter(&cfg, Some("sqlx=debug")).unwrap();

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
    let log = TempLog::new();
    let cfg = log.config(LogLevel::Warning, LogFormat::Plain);
    let logger = Logger::with_filter(&cfg, Some("mosaicod_store=debug")).unwrap();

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
    let log = TempLog::new();
    let cfg = log.config(LogLevel::Warning, LogFormat::Plain);
    let logger = Logger::with_filter(&cfg, Some("debug")).unwrap();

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
        let log = TempLog::new();
        let cfg = log.config(LogLevel::Info, LogFormat::Plain);
        let logger = Logger::with_filter(&cfg, Some(rust_log)).unwrap();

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
    let log = TempLog::new();
    let cfg = log.config(LogLevel::Warning, LogFormat::Plain);
    let logger = Logger::with_filter(&cfg, Some(" ")).unwrap();

    emit(&logger, || tracing::info!("too detailed"));

    assert_eq!(log.text(), "");
}

/// Use case: a log interceptor or a log agent reads the logs and forwards them to an
/// aggregator. JSON lines carry the time, the level and the fields, so they don't have
/// to parse the text.
#[test]
fn json_output_is_one_object_per_log() {
    let (logger, log) = file_logger(LogLevel::Info, LogFormat::Json);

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
    let (logger, log) = file_logger(LogLevel::Info, LogFormat::Json);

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

/// A file is not a terminal, so it never holds color codes, even in the pretty format.
#[test]
fn a_file_has_no_colors() {
    let (logger, log) = file_logger(LogLevel::Info, LogFormat::Pretty);

    emit(&logger, || {
        tracing::info!(user = "alice", "sequence downloaded")
    });

    let text = log.text();
    assert!(text.contains("sequence downloaded"), "{text}");
    assert!(!text.contains('\u{1b}'), "{text}");
}

/// Use case: the company keeps the logs for legal compliance, so a restart must not
/// remove the logs that the file already holds.
#[test]
fn a_restart_keeps_the_old_logs() {
    let log = TempLog::new();
    let cfg = log.config(LogLevel::Info, LogFormat::Json);

    let first_run = Logger::with_filter(&cfg, None).unwrap();
    emit(&first_run, || tracing::info!("before the restart"));

    let second_run = Logger::with_filter(&cfg, None).unwrap();
    emit(&second_run, || tracing::info!("after the restart"));

    let messages: Vec<_> = log
        .json_lines()
        .into_iter()
        .map(|line| line["fields"]["message"].clone())
        .collect();
    assert_eq!(messages, ["before the restart", "after the restart"]);
}

#[test]
fn a_file_that_cant_be_opened_is_an_error() {
    let missing_dir = TempLog::new();
    let path = missing_dir.0.join("mosaicod.log");
    let cfg = LoggerConfig {
        level: LogLevel::Info,
        format: LogFormat::Json,
        destination: Destination::File(path.clone()),
    };

    let err = Logger::with_filter(&cfg, None).err().unwrap();

    assert_eq!(err.path, path);
}

/// Use case: `logrotate` renames the log file and creates a new one, then tells
/// mosaicod to reopen it. The logs before the rotation stay in the renamed file, and
/// the logs after it go to the new one, which the log agent reads.
#[test]
fn a_reopen_after_a_rotation_writes_to_the_new_file() {
    let (logger, log) = file_logger(LogLevel::Info, LogFormat::Plain);
    let rotated = TempLog::new();

    emit(&logger, || tracing::info!("before the rotation"));
    std::fs::rename(&log.0, &rotated.0).unwrap();
    logger.file().unwrap().reopen().unwrap();
    emit(&logger, || tracing::info!("after the rotation"));

    let old = rotated.text();
    let new = log.text();
    assert!(old.contains("before the rotation"), "{old}");
    assert!(!old.contains("after the rotation"), "{old}");
    assert!(new.contains("after the rotation"), "{new}");
    assert!(!new.contains("before the rotation"), "{new}");
}

/// Use case: the rotation leaves the path unusable, so the logs must keep going to
/// the file opened before instead of being lost.
#[test]
fn a_failed_reopen_keeps_the_old_file() {
    let dir = TempDir::new();
    let path = dir.0.join("mosaicod.log");
    let cfg = LoggerConfig::new(
        LogLevel::Info,
        LogFormat::Plain,
        Destination::File(path.clone()),
    );
    let logger = Logger::with_filter(&cfg, None).unwrap();

    let kept = TempLog::new();
    std::fs::rename(&path, &kept.0).unwrap();
    std::fs::remove_dir(&dir.0).unwrap();
    let err = logger.file().unwrap().reopen().unwrap_err();
    emit(&logger, || tracing::info!("after the failed reopen"));

    assert_eq!(err.path, path);
    let text = kept.text();
    assert!(text.contains("after the failed reopen"), "{text}");
}

#[test]
fn stdout_has_no_file_to_reopen() {
    let cfg = LoggerConfig::new(LogLevel::Info, LogFormat::Plain, Destination::Stdout);
    let logger = Logger::with_filter(&cfg, None).unwrap();

    assert!(logger.file().is_none());
}

/// A developer who mistypes `RUST_LOG` learns why the logs of other crates are
/// missing, instead of getting the level of the configuration without a word.
#[test]
fn an_invalid_rust_log_is_reported() {
    let log = TempLog::new();
    let cfg = log.config(LogLevel::Warning, LogFormat::Plain);
    let logger = Logger::with_filter(&cfg, Some("sqlx=loud")).unwrap();

    emit(&logger, || logger.report_ignored_filter());

    let text = log.text();
    assert!(text.contains("RUST_LOG=\"sqlx=loud\" is ignored"), "{text}");
}

#[test]
fn a_valid_rust_log_is_not_reported() {
    let log = TempLog::new();
    let cfg = log.config(LogLevel::Warning, LogFormat::Plain);
    let logger = Logger::with_filter(&cfg, Some("sqlx=debug")).unwrap();

    emit(&logger, || logger.report_ignored_filter());

    assert_eq!(log.text(), "");
}

/// A relative path starts from the directory where mosaicod starts, and a reopen must
/// find the same file even if the current directory changes later.
#[test]
fn a_relative_path_is_kept_absolute() {
    let log = TempLog::new();
    let name = log.0.file_name().unwrap();
    let relative = PathBuf::from(name);
    let cfg = LoggerConfig::new(
        LogLevel::Info,
        LogFormat::Plain,
        Destination::File(relative.clone()),
    );

    let logger = Logger::with_filter(&cfg, None).unwrap();
    let path = logger.file().unwrap().path().to_owned();
    let _created = TempLog(path.clone());

    assert!(path.is_absolute(), "{}", path.display());
    assert!(path.ends_with(&relative), "{}", path.display());
}

/// Use case: the logs hold the users and the resources they access, so other users of
/// the machine must not read them.
#[cfg(unix)]
#[test]
fn a_new_file_is_hidden_from_other_users() {
    use std::os::unix::fs::PermissionsExt;

    let (_logger, log) = file_logger(LogLevel::Info, LogFormat::Plain);

    let mode = std::fs::metadata(&log.0).unwrap().permissions().mode();
    assert_eq!(mode & 0o007, 0, "{mode:o}");
}

/// Use case: the sysadmin chose the permissions of the file, for example to let a log
/// agent of another group read it, so mosaicod keeps them.
#[cfg(unix)]
#[test]
fn an_existing_file_keeps_its_permissions() {
    use std::os::unix::fs::PermissionsExt;

    let log = TempLog::new();
    std::fs::write(&log.0, "").unwrap();
    std::fs::set_permissions(&log.0, std::fs::Permissions::from_mode(0o644)).unwrap();

    let _logger = Logger::with_filter(&log.config(LogLevel::Info, LogFormat::Plain), None).unwrap();

    let mode = std::fs::metadata(&log.0).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o644, "{mode:o}");
}

/// Use case: a user picks a name with a line break, hoping to forge a log line in the
/// file that the sysadmin reads.
#[test]
fn a_line_break_in_a_value_stays_in_its_log() {
    let (logger, log) = file_logger(LogLevel::Info, LogFormat::Plain);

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
        let (logger, log) = file_logger(LogLevel::Info, format);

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

/// Use case: the cleanup routine is configured with the log file of the server, so a
/// rotation must reach both of them.
#[test]
fn a_second_writer_of_the_file_is_detected() {
    let (first, log) = file_logger(LogLevel::Info, LogFormat::Plain);
    let second = Logger::with_filter(&log.config(LogLevel::Info, LogFormat::Plain), None).unwrap();

    assert!(!first.file().unwrap().is_shared());
    assert!(second.file().unwrap().is_shared());

    emit(&second, || second.file().unwrap().report_if_shared());
    assert!(
        log.text().contains("another process also writes"),
        "{}",
        log.text()
    );

    // Once the first writer is gone, a reopen of the second one owns the file.
    drop(first);
    second.file().unwrap().reopen().unwrap();
    assert!(!second.file().unwrap().is_shared());
}
