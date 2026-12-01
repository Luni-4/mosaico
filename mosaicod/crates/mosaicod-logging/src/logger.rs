use std::fs::{File, OpenOptions};
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, PoisonError, RwLock, RwLockReadGuard};

use tracing::{Dispatch, Subscriber};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::Layer;
use tracing_subscriber::filter::{LevelFilter, Targets};
use tracing_subscriber::fmt::{self, MakeWriter};
use tracing_subscriber::prelude::*;
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::util::TryInitError;

use crate::{Destination, LogFormat, LogLevel, LoggerConfig};

/// The prefix that all mosaicod crate names start with.
///
/// Dependencies such as `tonic` or `sqlx` produce too many logs, so we only keep logs
/// whose target starts with this prefix. The match is on the text, not on the
/// crate name, so a dependency whose name also starts with `mosaico` would pass too.
const MOSAICOD_TARGET: &str = "mosaico";

/// The variable that turns colors off, see <https://no-color.org>.
const NO_COLOR_VAR: &str = "NO_COLOR";

/// The `tracing` variable that developers use to pick the logs to keep, including the
/// logs of other crates, like `RUST_LOG=mosaicod_store=trace,sqlx=debug`. When set, it
/// adds to the level of the configuration, see [`with_level`].
pub const RUST_LOG_VAR: &str = "RUST_LOG";

/// Receives the logs and writes them to the destination of a [`LoggerConfig`].
///
/// Call [`Logger::install`] once at startup, so every `tracing` macro of the process,
/// like `tracing::info!`, goes through this logger.
pub struct Logger {
    dispatch: Dispatch,
    file: Option<LogFile>,
    /// The warning about a `RUST_LOG` that we ignored because it is invalid. We can only
    /// report it once the logger is installed.
    ignored_filter: Option<String>,
}

impl Logger {
    /// Creates a logger for `cfg`.
    ///
    /// # Errors
    ///
    /// Returns a [`LogFileError`] when the destination is a file that can't be opened,
    /// for example because its directory is missing or we lack the permission.
    pub fn new(cfg: &LoggerConfig) -> Result<Self, LogFileError> {
        Self::with_filter(cfg, std::env::var(RUST_LOG_VAR).ok().as_deref())
    }

    /// Same as [`Self::new`], but takes the value of [`RUST_LOG_VAR`] as an argument, so
    /// tests do not have to change the environment of the process.
    ///
    /// # Errors
    ///
    /// Same as [`Self::new`].
    pub(crate) fn with_filter(
        cfg: &LoggerConfig,
        filter: Option<&str>,
    ) -> Result<Self, LogFileError> {
        let file = match &cfg.destination {
            Destination::Stdout => None,
            Destination::File(path) => Some(LogFile::open(path)?),
        };
        let writer = match &file {
            None => LogWriter::Stdout,
            Some(file) => LogWriter::File(file.clone()),
        };

        // Only terminals show colors, so a pipe like `docker logs` or a file gets plain
        // text. `NO_COLOR` turns them off on a terminal too.
        let ansi = cfg.format == LogFormat::Pretty
            && matches!(writer, LogWriter::Stdout)
            && io::stdout().is_terminal()
            && std::env::var_os(NO_COLOR_VAR).is_none_or(|v| v.is_empty());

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
            .with(output_layer(cfg.format, ansi, writer));

        Ok(Self {
            dispatch: Dispatch::new(subscriber),
            file,
            ignored_filter,
        })
    }

    /// The log file of this logger, or `None` when the logs go to the standard output.
    pub fn file(&self) -> Option<&LogFile> {
        self.file.as_ref()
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
        if let Some(file) = &self.file {
            file.report_if_shared();
        }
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
///
/// It takes any writer, so the tests can check the formatter with the same settings
/// as the logger.
fn output_layer<S, W>(format: LogFormat, ansi: bool, writer: W) -> Box<dyn Layer<S> + Send + Sync>
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    W: for<'w> MakeWriter<'w> + Send + Sync + 'static,
{
    match format {
        // The aggregators filter on the layout of each line, so we set it here instead
        // of relying on the defaults of `tracing-subscriber`, which could change on
        // an upgrade: the fields of a log stay under `fields`, next to the current
        // span and the list of its parents.
        LogFormat::Json => fmt::layer()
            .json()
            .flatten_event(false)
            .with_current_span(true)
            .with_span_list(true)
            .with_writer(writer)
            .boxed(),
        // A value chosen by a user, like a name, could hold the escape sequences of a
        // terminal and recolor or rewrite what the sysadmin reads. `tracing-subscriber`
        // escapes them, like `\x1b`, by default since 0.3.20, and we set it here so an
        // upgrade can't turn it off. JSON escapes them on its own. The line breaks are
        // left to [`escape_line_breaks`].
        LogFormat::Pretty | LogFormat::Plain => fmt::layer()
            .with_target(false)
            .with_ansi(ansi)
            .with_ansi_sanitization(true)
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

/// The log file, which a rotation tool like `logrotate` can replace while mosaicod
/// runs.
///
/// A rotation tool renames the file and creates a new one with the same path. The
/// open file still points to the renamed one, so the logs would keep going there and
/// the log agent, which reads the path, would see nothing. After the rotation, the
/// tool tells mosaicod to [`LogFile::reopen`] the path, usually with `SIGHUP`.
///
/// Every process that writes to the file must reopen it, or its logs keep going to the
/// renamed file. To spot a second process, we take an advisory lock on the file, see
/// [`LogFile::is_shared`].
///
/// Clones share the same file, so the logger sees the file opened by any clone.
#[derive(Clone)]
pub struct LogFile(Arc<LogFileInner>);

struct LogFileInner {
    path: PathBuf,
    // Each log takes the read lock, so logs of different threads don't wait for each
    // other. Only a reopen takes the write lock.
    file: RwLock<File>,
    shared: AtomicBool,
}

impl LogFile {
    /// Opens `path`. A relative path starts from the current directory, and we keep
    /// it absolute, so every reopen finds the same file.
    fn open(path: &Path) -> Result<Self, LogFileError> {
        let path = std::path::absolute(path).map_err(|source| LogFileError {
            path: path.to_owned(),
            source,
        })?;
        let (file, shared) = open_log_file(&path)?;
        Ok(Self(Arc::new(LogFileInner {
            path,
            file: RwLock::new(file),
            shared: AtomicBool::new(shared),
        })))
    }

    /// Opens the path again, so the next logs go to the file that now has that path.
    ///
    /// # Errors
    ///
    /// Returns a [`LogFileError`] when the path can't be opened, for example because
    /// the rotation tool hasn't created its directory or we lack the permission. The
    /// logs then keep going to the file opened before.
    pub fn reopen(&self) -> Result<(), LogFileError> {
        let (file, shared) = open_log_file(&self.0.path)?;
        *self.0.file.write().unwrap_or_else(PoisonError::into_inner) = file;
        self.0.shared.store(shared, Ordering::Relaxed);
        Ok(())
    }

    /// Whether another process held the file when we last opened it, for example a
    /// second mosaicod service configured with the same path.
    ///
    /// Each process takes an exclusive advisory lock on the file it opens, so a lock
    /// that is already taken means that another process writes there too. The logs
    /// themselves stay correct, because every log is added at the end of the file, but a
    /// rotation must then reach every process. When the file system doesn't support
    /// locks, we can't tell, and we assume the file isn't shared.
    ///
    /// Only the process that opens the file last finds the lock taken, so the first one
    /// never learns that it shares the file. That is enough, because the warning of
    /// [`Self::report_if_shared`] goes to the shared file, where the sysadmin reads it
    /// whichever process wrote it.
    pub(crate) fn is_shared(&self) -> bool {
        self.0.shared.load(Ordering::Relaxed)
    }

    /// Warns when [`Self::is_shared`], so the sysadmin learns that a rotation must
    /// signal every process that writes to the file.
    pub fn report_if_shared(&self) {
        if self.is_shared() {
            tracing::warn!(
                "another process also writes to the log file {}: after a rotation, send \
                 SIGHUP to every one of them, or give each service its own log file",
                self.0.path.display()
            );
        }
    }

    /// The path of the log file.
    pub fn path(&self) -> &Path {
        &self.0.path
    }
}

/// Gives the formatter a place to write each log.
///
/// The formatter asks for a writer at every log. A boxed writer would allocate memory
/// each time, while this enum only borrows the file or takes the stdout handle.
enum LogWriter {
    Stdout,
    File(LogFile),
}

/// The writer of one log. It holds the read lock of the file until the log is
/// written, so a reopen never splits a log between two files.
enum LogOutput<'a> {
    Stdout(io::Stdout),
    File(RwLockReadGuard<'a, File>),
}

impl<'a> MakeWriter<'a> for LogWriter {
    type Writer = LogOutput<'a>;

    fn make_writer(&'a self) -> Self::Writer {
        match self {
            Self::Stdout => LogOutput::Stdout(io::stdout()),
            // A panic while writing a log leaves the file as usable as before, so a
            // poisoned lock is safe to use.
            Self::File(file) => {
                LogOutput::File(file.0.file.read().unwrap_or_else(PoisonError::into_inner))
            }
        }
    }
}

impl Write for LogOutput<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.write_all(buf)?;
        Ok(buf.len())
    }

    /// Writes one log, with the line breaks inside it escaped, see
    /// [`escape_line_breaks`].
    fn write_all(&mut self, buf: &[u8]) -> io::Result<()> {
        let buf = escape_line_breaks(buf);
        match self {
            Self::Stdout(stdout) => stdout.write_all(&buf),
            Self::File(file) => (&**file).write_all(&buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Stdout(stdout) => stdout.flush(),
            Self::File(file) => (&**file).flush(),
        }
    }
}

/// Escapes the line breaks inside one log, `\n` and `\r`, and keeps the one that ends
/// it.
///
/// A log is one line, and the aggregators split the file, or the standard output that
/// a log interceptor like `docker logs` forwards, at each line break. A text log writes
/// the values of its fields as they are, so a value with a line break, like a name
/// chosen by a user, would add a line that looks like a separate log and could forge
/// one. JSON logs already escape them, so this changes nothing there.
///
/// The escaped line break is the text `\n`, so it reads the same as a value that holds
/// those two characters. It still can't forge a log, because it stays on the line of
/// its own log.
///
/// The formatter writes each log with a single call, so `buf` holds a whole log, see
/// the test `the_formatter_writes_each_log_at_once`. The logs without line breaks
/// inside, almost all of them, are written without a copy.
fn escape_line_breaks(buf: &[u8]) -> std::borrow::Cow<'_, [u8]> {
    let body = buf.strip_suffix(b"\n").unwrap_or(buf);
    if !body.iter().any(|b| matches!(b, b'\n' | b'\r')) {
        return std::borrow::Cow::Borrowed(buf);
    }
    let mut escaped = Vec::with_capacity(buf.len() + 8);
    for &b in body {
        match b {
            b'\n' => escaped.extend_from_slice(b"\\n"),
            b'\r' => escaped.extend_from_slice(b"\\r"),
            b => escaped.push(b),
        }
    }
    escaped.extend_from_slice(&buf[body.len()..]);
    std::borrow::Cow::Owned(escaped)
}

/// Opens `path` to add logs at its end, and creates it when missing. We never remove
/// what the file already holds, because it might be kept for legal compliance.
///
/// On Unix, a new file is readable only by its owner and its group, because the logs
/// can hold the users and the resources they access. An existing file keeps its
/// permissions, so the sysadmin can choose them.
///
/// It also returns whether another process holds the file, see [`LogFile::is_shared`].
fn open_log_file(path: &Path) -> Result<(File, bool), LogFileError> {
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, LOG_FILE_MODE);
    let file = options.open(path).map_err(|source| LogFileError {
        path: path.to_owned(),
        source,
    })?;
    // The lock stays until the file is closed, so a reopen releases the lock of the
    // renamed file and takes the one of the new file.
    let shared = matches!(file.try_lock(), Err(std::fs::TryLockError::WouldBlock));
    Ok((file, shared))
}

/// The permissions of a new log file: the owner reads and writes it, the group reads
/// it, and the others can't access it.
#[cfg(unix)]
const LOG_FILE_MODE: u32 = 0o640;

/// The log file can't be opened.
#[derive(Debug, thiserror::Error)]
#[error("unable to open the log file {}: {source}", path.display())]
pub struct LogFileError {
    pub path: PathBuf,
    pub source: io::Error,
}

#[cfg(test)]
mod level_tests {
    use std::sync::Mutex;

    use tracing::Level;

    use super::*;

    /// Keeps every buffer that the formatter writes, one entry per call.
    #[derive(Clone, Default)]
    struct Writes(Arc<Mutex<Vec<Vec<u8>>>>);

    impl Write for Writes {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().push(buf.to_vec());
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl<'a> MakeWriter<'a> for Writes {
        type Writer = Self;

        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    /// [`escape_line_breaks`] only sees a whole log when the formatter writes it with a
    /// single call. That's how `tracing-subscriber` works today, but nothing promises
    /// it, so this test fails if an upgrade starts writing a log in pieces.
    #[test]
    fn the_formatter_writes_each_log_at_once() {
        let long = "x".repeat(64 * 1024);

        for format in [LogFormat::Json, LogFormat::Plain, LogFormat::Pretty] {
            let writes = Writes::default();
            let subscriber =
                tracing_subscriber::registry().with(output_layer(format, true, writes.clone()));

            tracing::subscriber::with_default(subscriber, || {
                let span = tracing::info_span!("request", user = "alice", id = 7);
                let _entered = span.enter();
                tracing::info!(
                    tag = "audit",
                    user = "alice",
                    sequence = "run_42",
                    status = 200,
                    bytes = 1_u64 << 40,
                    payload = %long,
                    last = "end-of-log",
                    "sequence downloaded"
                );
            });

            let writes = writes.0.lock().unwrap();
            assert_eq!(writes.len(), 1, "{format:?}");
            let log = String::from_utf8_lossy(&writes[0]);
            assert!(log.ends_with('\n'), "{format:?}");
            assert!(log.contains("end-of-log"), "{format:?}");
        }
    }

    #[test]
    fn only_the_line_breaks_inside_a_log_are_escaped() {
        assert_eq!(&*escape_line_breaks(b"plain log\n"), b"plain log\n");
        assert_eq!(&*escape_line_breaks(b"a\nb\r\n"), b"a\\nb\\r\n");
        assert_eq!(&*escape_line_breaks(b"no end"), b"no end");
    }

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
