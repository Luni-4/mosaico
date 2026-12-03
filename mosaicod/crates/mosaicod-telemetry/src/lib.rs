//! OpenTelemetry support for `mosaicod`.
//!
//! The OpenTelemetry crates sit behind the `otel` feature: without it, [`Telemetry`] never
//! exports anything, so nothing else needs a feature of its own.
//!
//! With the `otel` feature, the crate exports metrics and traces over OTLP (HTTP/protobuf)
//! to an OpenTelemetry Collector. By default logs are not exported here: they go to stdout
//! and are collected by the platform (e.g. the Collector `filelog` receiver on Kubernetes).
//! With `OTEL_LOGS_EXPORTER=otlp` they are also exported over OTLP, next to metrics and
//! traces, and the Collector should then stop reading them from stdout.
//!
//! [`Telemetry`] sets up the meter, tracer and logger providers from the standard `OTEL_*`
//! environment variables, installs them globally and flushes them on shutdown. Telemetry is
//! disabled when no OTLP endpoint is configured, so `mosaicod` behaves as before unless
//! explicitly opted in.

#[cfg(feature = "otel")]
mod provider;

#[cfg(feature = "otel")]
pub use provider::{Error, Telemetry};

#[cfg(not(feature = "otel"))]
mod disabled;
#[cfg(not(feature = "otel"))]
pub use disabled::{Error, Telemetry};

/// Whether this build can export telemetry, which needs the `otel` feature.
pub const COMPILED: bool = cfg!(feature = "otel");

/// Name of the meter and of the tracer of mosaicod.
#[cfg(feature = "otel")]
const METER_NAME: &str = "mosaicod";
