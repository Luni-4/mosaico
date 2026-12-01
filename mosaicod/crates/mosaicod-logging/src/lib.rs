//! The logs of mosaicod, the ones a sysadmin reads and filters in tools like Loki or
//! CloudWatch.
//!
//! Every log comes from the `tracing` crate. Where the logs go depends on the
//! configuration (see [`Destination`]):
//!
//! - when the configuration assigns a destination, the logs go only there, for example
//!   to a file that a log agent sends to the aggregator of the company
//! - otherwise the logs go to the standard output, where the user reads them or a log
//!   interceptor forwards them somewhere else
//!
//! A log file also covers companies that must keep the logs for legal compliance: we
//! only add logs at its end and never remove what it already holds.
//!
//! The logs can help the sysadmin spot malicious accesses too. For example, a user that
//! downloads every sequence of a large instance might be dumping the database. In the
//! JSON format, each field of a log, like the user or the status code below, stays a
//! separate value, so the aggregator can filter and count it:
//!
//! ```
//! # #[cfg(feature = "subscriber")]
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! use mosaicod_logging::{Destination, LogFormat, LogLevel, Logger, LoggerConfig};
//!
//! // Without a file, the logs go to the standard output.
//! let cfg = LoggerConfig::new(LogLevel::Info, LogFormat::Json, Destination::Stdout);
//! Logger::new(&cfg)?.install()?;
//!
//! tracing::info!(user = "alice", status = 200, "sequence downloaded");
//! # Ok(())
//! # }
//! # #[cfg(not(feature = "subscriber"))]
//! # fn main() {}
//! ```
//!
//! Each log is written before the macro returns, on the thread that calls it. A slow
//! disk therefore slows down that thread, but a crash of the mosaicod process never
//! loses a log that a macro already returned from, which matters when the logs are kept
//! for legal compliance. A background writer, like the one of `tracing-appender`, would
//! make the opposite trade.
//!
//! We don't sync the file to the disk after each log, so the operating system keeps the
//! last logs in memory for a short time. A power loss or a crash of the operating
//! system can therefore lose them. Syncing every log would make each one wait for the
//! disk.

mod config;
mod level;
#[cfg(feature = "subscriber")]
mod logger;

pub use config::*;
pub use level::*;
#[cfg(feature = "subscriber")]
pub use logger::*;

#[cfg(all(test, feature = "subscriber"))]
mod tests;
