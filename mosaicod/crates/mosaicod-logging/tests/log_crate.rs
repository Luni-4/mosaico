//! The `log` crate records, the way mosaicod receives them once the logger is
//! installed.
//!
//! It lives in its own test binary because a process can install a logger only once,
//! and because the global level of `tracing` must not be raised by the loggers of other
//! tests.

use mosaicod_logging::{Destination, LogFormat, LogLevel, Logger, LoggerConfig, RUST_LOG_VAR};

/// Some dependencies, like DataFusion, write their logs with the `log` crate, so the
/// installed logger must receive them too.
#[test]
fn installed_logger_receives_the_log_crate_records() {
    let path = std::env::temp_dir().join(format!(
        "mosaicod-logging-log-crate-{}.log",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);

    // SAFETY: this is the only test of this binary, so no other thread reads the
    // environment while we change it.
    unsafe { std::env::set_var(RUST_LOG_VAR, "datafusion=debug") };

    let cfg = LoggerConfig::new(
        LogLevel::Warning,
        LogFormat::Plain,
        Destination::File(path.clone()),
    );
    Logger::new(&cfg).unwrap().install().unwrap();

    log::debug!(target: "datafusion::optimizer", "plan optimized");

    let text = std::fs::read_to_string(&path).unwrap_or_default();
    let _ = std::fs::remove_file(&path);

    assert!(text.contains("plan optimized"), "{text}");
}
