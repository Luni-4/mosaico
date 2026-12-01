//! The installed logger, the way mosaicod sets it up at startup.
//!
//! It lives in its own test binary because a process can install a logger only once,
//! and because the global level of `tracing` must not be raised by the loggers of other
//! tests.

use mosaicod_logging::{Destination, LogFormat, LogLevel, Logger, LoggerConfig, RUST_LOG_VAR};

/// Without `RUST_LOG`, the level of the configuration is the only filter, and it must
/// still apply once the logger is installed as the global one.
#[test]
fn installed_logger_keeps_the_level_of_the_configuration() {
    let path = std::env::temp_dir().join(format!(
        "mosaicod-logging-install-{}.log",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);

    // SAFETY: this is the only test of this binary, so no other thread reads the
    // environment while we change it.
    unsafe { std::env::remove_var(RUST_LOG_VAR) };

    let cfg = LoggerConfig::new(
        LogLevel::Info,
        LogFormat::Plain,
        Destination::File(path.clone()),
    );
    Logger::new(&cfg).unwrap().install().unwrap();

    tracing::debug!(target: "mosaicod_core", "too detailed");
    tracing::info!(target: "mosaicod_core", "server started");
    tracing::warn!(target: "sqlx::query", "slow query");

    let text = std::fs::read_to_string(&path).unwrap_or_default();
    let _ = std::fs::remove_file(&path);

    assert!(text.contains("server started"), "{text}");
    assert!(!text.contains("too detailed"), "{text}");
    assert!(!text.contains("slow query"), "{text}");
}
