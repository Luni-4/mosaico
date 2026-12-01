use std::path::PathBuf;

use crate::{LogFormat, LogLevel};

/// Where the logs go and which logs we keep.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoggerConfig {
    pub level: LogLevel,
    pub format: LogFormat,
    pub destination: Destination,
}

/// The place that receives the logs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Destination {
    /// The standard output of the process.
    Stdout,
    /// A file. We add the logs at its end and never remove what it already holds.
    File(PathBuf),
}

/// Reads the path of a log file, the same way from every source: the flag, the variable
/// and the config file.
///
/// The spaces around the path are dropped, because they come from a copy and are not
/// part of the name. A blank path gives `None`, which a variable and the config file
/// treat as unset, like their other settings.
pub fn log_file_path(raw: &str) -> Option<PathBuf> {
    let path = raw.trim();
    (!path.is_empty()).then(|| PathBuf::from(path))
}

impl LoggerConfig {
    pub fn new(level: LogLevel, format: LogFormat, destination: Destination) -> Self {
        Self {
            level,
            format,
            destination,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_log_file_path_is_trimmed_and_blank_is_none() {
        assert_eq!(
            log_file_path(" /var/log/mosaicod.log\n"),
            Some(PathBuf::from("/var/log/mosaicod.log"))
        );
        assert_eq!(log_file_path("   "), None);
        assert_eq!(log_file_path(""), None);
    }
}
