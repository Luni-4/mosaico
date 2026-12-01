//! The pieces of the command line shared by every mosaicod binary.
//!
//! Each binary defines its own CLI with clap: it flattens [`GlobalArgs`] and the command
//! groups of [`crate::command`] it wants ([`crate::command::ServiceCommands`],
//! [`crate::command::UtilityCommands`]) into it, adds its own commands, and hands the
//! parsed command line to [`start`] through [`CommandLine`]. Every command implements
//! [`Execute`].

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, OnceLock};
use std::thread;

use clap::Args;
use mosaicod_config::{self as config, default};
use mosaicod_core::{self as core, error::PublicResult as Result};
use mosaicod_logging::{self as logging, Destination, LogFile, Logger, LoggerConfig};
use signal_hook::consts::SIGHUP;
use signal_hook::iterator::Signals;
use tracing::{debug, info, warn};

use crate::{common, print};

/// The flags every mosaicod binary accepts, to add to its CLI with `#[command(flatten)]`.
#[derive(Args, Debug)]
pub struct GlobalArgs {
    /// Path to a config.toml file. Defaults to MOSAICOD_CONFIG_FILE, then
    /// $XDG_CONFIG_HOME/mosaicod/config.toml (or ~/.config/mosaicod/config.toml),
    /// then /etc/mosaicod/config.toml, then no config file.
    #[arg(long, global = true)]
    pub config: Option<std::path::PathBuf>,

    /// Set the log output format. Defaults to MOSAICOD_LOG_FORMAT, then `pretty`.
    // Case is ignored, like in the variable and the config file.
    #[arg(long, global = true, ignore_case = true)]
    pub log_format: Option<logging::LogFormat>,

    /// Set the log level. Defaults to MOSAICOD_LOG_LEVEL, then `warning`.
    #[arg(long, global = true, ignore_case = true)]
    pub log_level: Option<logging::LogLevel>,

    /// Write the logs to this file instead of the standard output. For the services, it
    /// defaults to MOSAICOD_LOG_FILE. The other commands log to the standard output
    /// unless this flag is given.
    #[arg(long, global = true, value_name = "FILE", value_parser = parse_log_file)]
    pub log_file: Option<PathBuf>,

    /// Write the logs to the standard output, even when MOSAICOD_LOG_FILE or the config
    /// file sets a log file.
    #[arg(long, global = true, conflicts_with = "log_file")]
    pub log_stdout: bool,
}

/// Reads the path of `--log-file` with [`logging::log_file_path`], like the variable and
/// the config file. A blank path is an error here rather than unset, because a flag is
/// given on purpose.
fn parse_log_file(s: &str) -> std::result::Result<PathBuf, String> {
    logging::log_file_path(s).ok_or_else(|| "the path is empty".to_owned())
}

/// What the global flags resolved to, for the command being run.
pub struct Context {
    /// Whether the standard output carries JSON logs, so commands must not print
    /// text there, like the startup banner. It is `false` when the logs go to a file.
    pub is_json_output: bool,
}

/// What `SIGHUP` does in a service, set once the logger is installed: reopen the log
/// file, or stop the service when the logs go to the standard output. While it is
/// unset, the service is still starting.
type SighupTarget = Arc<OnceLock<Option<LogFile>>>;

/// Listens to `SIGHUP`, the signal that rotation tools like `logrotate` send once they
/// have replaced the log file.
///
/// Only the services, which run until they are stopped, call it, and [`init`] calls it
/// first, before loading the configuration. A rotation can then never stop a service,
/// even one that is still starting. What the signal does depends on the
/// [`SighupTarget`]:
///
/// - while the service starts, the signal is ignored: the logger opens the path later,
///   so it finds the new file anyway
/// - with a log file, the signal reopens it, and never stops the service, which stops
///   with `SIGINT` or `SIGTERM`
/// - with the standard output, there is nothing to reopen, so the signal stops the
///   service like its default behavior, for example when the terminal that runs it
///   closes
///
/// No unit test covers this wiring, because it would install a global logger and send
/// real signals to the test process. The risky parts are covered in `mosaicod-logging`:
/// the reopen itself, and its failure, by the unit tests, and the installed logger by
/// its test binaries. What is left here is a plain loop.
///
/// # Errors
///
/// Returns an internal error when we can't listen to `SIGHUP` or can't start the thread
/// that waits for it.
fn listen_to_sighup() -> Result<SighupTarget> {
    let mut signals = Signals::new([SIGHUP]).map_err(|_| {
        core::Error::internal(Some("unable to listen to the reopen signal".to_owned()))
    })?;
    let target = SighupTarget::default();
    let thread_target = Arc::clone(&target);

    // `thread::spawn` panics when the thread can't start, so we use the builder, which
    // returns the error instead.
    thread::Builder::new()
        .name("log-reopen".to_owned())
        .spawn(move || {
            for _ in signals.forever() {
                match thread_target.get() {
                    None => {}
                    Some(Some(file)) => reopen_log_file(file),
                    Some(None) => stop_on_sighup(),
                }
            }
        })
        .map_err(|_| {
            core::Error::internal(Some("unable to start the log reopen thread".to_owned()))
        })?;

    Ok(target)
}

/// Reopens the log file after a rotation. On error, the logs keep going to the file
/// opened before.
fn reopen_log_file(file: &LogFile) {
    match file.reopen() {
        Ok(()) => {
            info!("log file {} reopened", file.path().display());
            // Another service might have started writing to the new file since the
            // startup, and it must receive the signal too.
            file.report_if_shared();
        }
        Err(e) => {
            // The rotation tool might have removed the old file, so nobody would read
            // the warning there. The standard error reaches journald or `docker logs`.
            eprintln!("warning: {e}, the logs keep going to the old file");
            warn!("{e}");
        }
    }
}

/// Stops the process the way the default behavior of `SIGHUP` would, so its parent
/// sees that the signal stopped it.
fn stop_on_sighup() -> ! {
    // It only returns when the default behavior can't be restored, so we exit with the
    // code of a shell for a process stopped by the signal.
    let _ = signal_hook::low_level::emulate_default_handler(SIGHUP);
    std::process::exit(128 + SIGHUP)
}

/// A command of a mosaicod binary, run by [`start`] once the process is set up.
///
/// A binary implements it for its own enum of commands, delegating each variant to the
/// command it holds.
pub trait Execute {
    fn execute(self, ctx: &Context) -> Result<()>;
}

/// The parsed command line of a mosaicod binary, handed to [`start`]: its global flags
/// and the command to run.
pub trait CommandLine {
    type Command: Execute;

    /// Whether the command is a service, which runs until it is stopped, like the
    /// server. Only services follow the log file of the configuration, see
    /// [`resolve_destination`].
    ///
    /// The binary answers it, because its enum of commands already groups the
    /// services, so a single match covers every command. Write that match without a
    /// wildcard, so a new command doesn't compile until it is classified, otherwise a
    /// new service would quietly ignore the configured log file.
    fn is_service(&self) -> bool;

    fn into_parts(self) -> (GlobalArgs, Self::Command);
}

/// Runs the command parsed from the command line: loads the configuration from the
/// sources of `config`, sets up the logger, then executes it. On error, prints it and
/// returns a failure exit code.
pub fn start(config: config::ConfigBuilder, cli: impl CommandLine) -> ExitCode {
    let is_service = cli.is_service();
    let (args, command) = cli.into_parts();

    match init(config, &args, is_service).and_then(|ctx| command.execute(&ctx)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            print::error(e);
            ExitCode::FAILURE
        }
    }
}

/// Prepares the process to run a command: pins the startup time, loads the configuration
/// from the sources of `config` and sets up the logger.
fn init(config: config::ConfigBuilder, args: &GlobalArgs, is_service: bool) -> Result<Context> {
    common::pin_startup_time();

    // Before anything slow, so a rotation during the startup can't stop a service.
    let sighup = is_service.then(listen_to_sighup).transpose()?;

    common::load_config(config, args.config.as_deref())?;

    let params = default::params();
    let log_format = args.log_format.unwrap_or(params.log_format.value);
    let log_level = args.log_level.unwrap_or(params.log_level.value);

    let destination = resolve_destination(args, params.log_file.value.as_deref(), is_service);
    let is_stdout = destination == Destination::Stdout;

    // The log format describes the logs, so it only sets the colors of the terminal
    // when the logs share it with the startup banner.
    if is_stdout {
        print::set_colors(log_format);
    }

    let logger_config = LoggerConfig::new(log_level, log_format, destination);
    // The error names the setting that gave the path: the flag, the key of the config
    // file or the variable.
    let logger = Logger::new(&logger_config).map_err(|e| {
        let setting = match args.log_file {
            Some(_) => "--log-file".to_owned(),
            None if params.log_file.from_file => "logging.file".to_owned(),
            None => params.log_file.env.clone(),
        };
        core::Error::invalid_configuration(setting, e.to_string())
    })?;
    logger
        .install()
        .map_err(|e| core::Error::internal(Some(format!("unable to set up the logger: {e}"))))?;

    if let Some(sighup) = sighup {
        // `init` runs once, so the target is still unset.
        let _ = sighup.set(logger.file().cloned());
    }

    debug!("{:#?}", params);

    Ok(Context {
        is_json_output: log_format == logging::LogFormat::Json && is_stdout,
    })
}

/// Where the logs of a command go.
///
/// `--log-stdout` and `--log-file` decide first. Without them, a service logs to
/// `configured_file`, the path of `MOSAICOD_LOG_FILE` or the config file, when it is
/// set, and to the standard output otherwise.
///
/// The other commands log to the standard output unless `--log-file` is given. An admin
/// often runs them by hand, maybe as root, so following the file of the service would
/// create it with the wrong owner, and the service could no longer open it. It would
/// also hide the logs of the command from the terminal that runs it.
fn resolve_destination(
    args: &GlobalArgs,
    configured_file: Option<&Path>,
    is_service: bool,
) -> Destination {
    if args.log_stdout {
        return Destination::Stdout;
    }
    match (&args.log_file, configured_file) {
        (Some(path), _) => Destination::File(path.clone()),
        (None, Some(path)) if is_service => Destination::File(path.to_owned()),
        _ => Destination::Stdout,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONFIGURED_PATH: &str = "/var/log/mosaicod.log";

    /// The path of `MOSAICOD_LOG_FILE` or the config file.
    fn configured() -> Option<&'static Path> {
        Some(Path::new(CONFIGURED_PATH))
    }

    /// The global flags with only the log destination flags set.
    fn flags(file: Option<&str>, stdout: bool) -> GlobalArgs {
        GlobalArgs {
            config: None,
            log_format: None,
            log_level: None,
            log_file: file.map(PathBuf::from),
            log_stdout: stdout,
        }
    }

    /// Use case: the config file sets a log file, and the service logs there.
    #[test]
    fn a_service_follows_the_configured_file() {
        assert_eq!(
            resolve_destination(&flags(None, false), configured(), true),
            Destination::File(CONFIGURED_PATH.into())
        );
    }

    #[test]
    fn without_a_file_a_service_logs_to_stdout() {
        assert_eq!(
            resolve_destination(&flags(None, false), None, true),
            Destination::Stdout
        );
    }

    /// Use case: an admin runs a utility command by hand, maybe as root, so it must not
    /// create or write the log file of the service.
    #[test]
    fn a_utility_command_ignores_the_configured_file() {
        assert_eq!(
            resolve_destination(&flags(None, false), configured(), false),
            Destination::Stdout
        );
    }

    /// Use case: an admin wants the logs of a utility command in a file anyway.
    #[test]
    fn a_utility_command_follows_the_file_flag() {
        assert_eq!(
            resolve_destination(&flags(Some("/tmp/api-key.log"), false), configured(), false),
            Destination::File("/tmp/api-key.log".into())
        );
    }

    /// Use case: the config file sets a log file, but this run of the service must log
    /// to the terminal.
    #[test]
    fn the_stdout_flag_overrides_the_configured_file() {
        assert_eq!(
            resolve_destination(&flags(None, true), configured(), true),
            Destination::Stdout
        );
    }

    /// Use case: this run of the service writes to another file than the configured one.
    #[test]
    fn the_file_flag_overrides_the_configured_file() {
        assert_eq!(
            resolve_destination(&flags(Some("/tmp/debug.log"), false), configured(), true),
            Destination::File("/tmp/debug.log".into())
        );
    }
}
