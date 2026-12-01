use std::io;

use tracing::{Dispatch, Subscriber};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::Layer;
use tracing_subscriber::filter::{LevelFilter, Targets};
use tracing_subscriber::fmt::{self, MakeWriter};
use tracing_subscriber::prelude::*;
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::util::TryInitError;

use crate::{LogFormat, LogLevel, LoggerConfig};

/// The prefix that all mosaicod crate names start with.
///
/// Dependencies such as `tonic` or `sqlx` produce too many logs, so we only keep logs
/// whose target starts with this prefix. The match is on the text, not on the
/// crate name, so a dependency whose name also starts with `mosaico` would pass too.
const MOSAICOD_TARGET: &str = "mosaico";

/// The `tracing` variable that developers use to pick the logs to keep, including the
/// logs of other crates, like `RUST_LOG=mosaicod_store=trace,sqlx=debug`. When set, it
/// adds to the level of the configuration, see [`with_level`].
pub const RUST_LOG_VAR: &str = "RUST_LOG";

/// Receives the logs and writes them to the standard output.
///
/// Call [`Logger::install`] once at startup, so every `tracing` macro of the process,
/// like `tracing::info!`, goes through this logger.
pub struct Logger {
    dispatch: Dispatch,
    /// The warning about a `RUST_LOG` that we ignored because it is invalid. We can only
    /// report it once the logger is installed.
    ignored_filter: Option<String>,
}

impl Logger {
    /// Creates a logger for `cfg`.
    pub fn new(cfg: &LoggerConfig) -> Self {
        Self::with_writer(cfg, std::env::var(RUST_LOG_VAR).ok().as_deref(), io::stdout)
    }

    /// Same as [`Self::new`], but takes the value of [`RUST_LOG_VAR`] and the place
    /// that receives the logs as arguments, so tests can read the logs without changing
    /// the environment of the process.
    pub(crate) fn with_writer<W>(cfg: &LoggerConfig, filter: Option<&str>, writer: W) -> Self
    where
        W: for<'w> MakeWriter<'w> + Send + Sync + 'static,
    {
        // A valid filter adds to the level, see [`with_level`]. An invalid or blank one
        // is ignored, and we report the invalid one once the logger is installed.
        let mut ignored_filter = None;
        let env_filter =
            filter
                .filter(|f| !f.trim().is_empty())
                .and_then(|raw| match EnvFilter::try_new(raw) {
                    Ok(_) => Some(with_level(cfg.level, raw)),
                    Err(e) => {
                        ignored_filter = Some(format!("{RUST_LOG_VAR}={raw:?} is ignored: {e}"));
                        None
                    }
                });

        // Each filter and each format has its own type, so we box them to pick one of
        // each. The boxes are built once, not at every log.
        let filter = match env_filter {
            Some(filter) => filter.boxed(),
            None => level_targets(cfg.level).boxed(),
        };
        let subscriber = tracing_subscriber::registry()
            .with(filter)
            .with(output_layer(cfg.format, writer));

        Self {
            dispatch: Dispatch::new(subscriber),
            ignored_filter,
        }
    }

    /// The tracing dispatcher behind this logger, so tests can use a logger without
    /// installing it.
    #[cfg(test)]
    pub(crate) fn dispatch(&self) -> &Dispatch {
        &self.dispatch
    }

    /// Makes this logger the one used by every `tracing` macro of the process.
    ///
    /// It also forwards the records of the `log` crate to this logger, because some
    /// dependencies, like DataFusion, use `log` instead of `tracing`. Without it,
    /// `RUST_LOG=datafusion=debug` would show nothing.
    ///
    /// # Errors
    ///
    /// Returns a [`TryInitError`] when the process already has a global logger, either
    /// a `tracing` subscriber or a `log` logger.
    pub fn install(&self) -> Result<(), TryInitError> {
        self.dispatch.clone().try_init()?;
        self.report_ignored_filter();
        Ok(())
    }

    /// Warns that an invalid [`RUST_LOG_VAR`] was ignored, so a developer doesn't wonder
    /// why the logs of other crates are missing.
    pub(crate) fn report_ignored_filter(&self) {
        if let Some(warning) = &self.ignored_filter {
            tracing::warn!("{warning}");
        }
    }
}

/// The layer that formats each log in `format` and hands it to `writer`.
fn output_layer<S, W>(format: LogFormat, writer: W) -> Box<dyn Layer<S> + Send + Sync>
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    W: for<'w> MakeWriter<'w> + Send + Sync + 'static,
{
    match format {
        LogFormat::Json => fmt::layer().json().with_writer(writer).boxed(),
        LogFormat::Pretty | LogFormat::Plain => fmt::layer()
            .with_target(false)
            .with_ansi(format == LogFormat::Pretty)
            .with_writer(writer)
            .boxed(),
    }
}

/// A filter that keeps the logs of mosaicod at `level` and drops the logs of other
/// crates, see [`MOSAICOD_TARGET`] for how a crate counts as part of mosaicod.
fn level_targets(level: LogLevel) -> Targets {
    Targets::new().with_target(MOSAICOD_TARGET, level_filter(level))
}

/// The `tracing` level of `level`.
///
/// mosaicod has no separate trace level, so [`LogLevel::Debug`] also includes `trace`
/// logs.
fn level_filter(level: LogLevel) -> LevelFilter {
    match level {
        LogLevel::Warning => LevelFilter::WARN,
        LogLevel::Info => LevelFilter::INFO,
        LogLevel::Debug => LevelFilter::TRACE,
    }
}

/// The filter of a valid [`RUST_LOG_VAR`], `rust_log`, added to the logs of mosaicod
/// at `level`.
///
/// `RUST_LOG=sqlx=debug` therefore adds the logs of `sqlx` and keeps the logs of
/// mosaicod at `level`.
///
/// A level without a target, like `RUST_LOG=debug`, applies to every crate. For
/// mosaicod, it can only show more logs than `level`, never fewer, so `RUST_LOG=off` or
/// `RUST_LOG=error` left in the environment of a service never hides the logs of the
/// configuration, for example the audit logs that a company keeps for legal compliance.
///
/// `rust_log` comes after the level, so it still decides for the targets it lists:
/// `RUST_LOG=mosaico=trace` replaces the level, and `RUST_LOG=mosaicod_store=trace`,
/// which is more specific, applies to that crate only. Naming a mosaicod target is a
/// deliberate choice, unlike a global level that a variable might carry by accident.
fn with_level(level: LogLevel, rust_log: &str) -> EnvFilter {
    // A more verbose `LevelFilter` is greater, so the maximum keeps the most logs.
    let mosaicod_level = global_levels(rust_log).fold(level_filter(level), Ord::max);
    let filter = format!("{MOSAICOD_TARGET}={mosaicod_level},{rust_log}");
    // Both parts are valid, so their union is too.
    EnvFilter::try_new(filter).expect("a valid RUST_LOG with a valid level")
}

/// The levels without a target in `rust_log`, like the `warn` of `warn,sqlx=debug`.
fn global_levels(rust_log: &str) -> impl Iterator<Item = LevelFilter> + '_ {
    rust_log
        .split(',')
        .filter_map(|directive| directive.trim().parse::<LevelFilter>().ok())
}

#[cfg(test)]
mod level_tests {
    use tracing::Level;

    use super::*;

    #[test]
    fn debug_level_keeps_every_log() {
        let targets = level_targets(LogLevel::Debug);

        assert!(targets.would_enable("mosaicod_core::store", &Level::TRACE));
    }

    #[test]
    fn filter_drops_logs_of_other_crates() {
        let targets = level_targets(LogLevel::Info);

        assert!(targets.would_enable("mosaicod_core::store", &Level::INFO));
        assert!(!targets.would_enable("mosaicod_core::store", &Level::DEBUG));
        assert!(!targets.would_enable("sqlx::query", &Level::WARN));
    }
}
