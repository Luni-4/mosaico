//! The metrics of mosaicod, as a typed API for every crate that records one.
//!
//! This module owns the name, the unit and the attributes of every metric, so the crates
//! that record them only call a function. It is always compiled: with the `otel` feature
//! the functions record into OpenTelemetry instruments, and without it they are empty and
//! [`Timer`] reads no clock, so a build without telemetry pays nothing for them.
//!
//! The instruments are created on first use, after [`Telemetry`](crate::Telemetry) has
//! installed the meter provider. Until telemetry is enabled at runtime, they record into
//! the no-op provider of OpenTelemetry.

/// Measures the duration of an operation. Without the `otel` feature it is empty and
/// reads no clock.
#[derive(Clone, Copy, Debug)]
pub struct Timer {
    #[cfg(feature = "otel")]
    start: std::time::Instant,
}

impl Timer {
    #[inline]
    pub fn start() -> Self {
        Self {
            #[cfg(feature = "otel")]
            start: std::time::Instant::now(),
        }
    }
}

/// Records one request to the object store: `operation` is the method of the store, such
/// as `get`, and `error_type` a fixed name of the error of a failed request.
#[inline]
pub fn store_request(operation: &'static str, timer: Timer, error_type: Option<&'static str>) {
    #[cfg(feature = "otel")]
    imp::store_request(operation, timer, error_type);
    #[cfg(not(feature = "otel"))]
    let _ = (operation, timer, error_type);
}

/// Registers the gauges of the connection pool of the database. `size` and `idle` read the
/// connections that the pool holds at each export, and `max` is its limit.
pub fn register_pool(
    size: impl Fn() -> u32 + Send + Sync + 'static,
    idle: impl Fn() -> usize + Send + Sync + 'static,
    max: u32,
) {
    #[cfg(feature = "otel")]
    imp::register_pool(size, idle, max);
    #[cfg(not(feature = "otel"))]
    let _ = (size, idle, max);
}

#[cfg(feature = "otel")]
pub(crate) mod imp {
    use std::sync::LazyLock;

    use opentelemetry::{KeyValue, global, metrics::Histogram};

    use super::Timer;
    use crate::{DURATION_BOUNDARIES_SECONDS, METER_NAME};

    /// Value of the `db.client.connection.pool.name` attribute. mosaicod has one pool.
    pub(crate) const POOL_NAME: &str = "mosaicod";

    static INSTRUMENTS: LazyLock<Instruments> = LazyLock::new(Instruments::new);

    struct Instruments {
        store_duration: Histogram<f64>,
    }

    impl Instruments {
        fn new() -> Self {
            let meter = global::meter(METER_NAME);

            Self {
                store_duration: meter
                    .f64_histogram("mosaicod.store.request.duration")
                    .with_description(
                        "Duration of the object store requests, until the response, or \
                         until the end of the stream for listings and deletions.",
                    )
                    .with_unit("s")
                    .with_boundaries(DURATION_BOUNDARIES_SECONDS.to_vec())
                    .build(),
            }
        }
    }

    fn seconds(timer: Timer) -> f64 {
        timer.start.elapsed().as_secs_f64()
    }

    pub(super) fn store_request(
        operation: &'static str,
        timer: Timer,
        error_type: Option<&'static str>,
    ) {
        let operation = KeyValue::new("operation", operation);
        let elapsed = seconds(timer);
        match error_type {
            Some(error_type) => INSTRUMENTS.store_duration.record(
                elapsed,
                &[operation, KeyValue::new("error.type", error_type)],
            ),
            None => INSTRUMENTS.store_duration.record(elapsed, &[operation]),
        }
    }

    pub(super) fn register_pool(
        size: impl Fn() -> u32 + Send + Sync + 'static,
        idle: impl Fn() -> usize + Send + Sync + 'static,
        max: u32,
    ) {
        let meter = global::meter(METER_NAME);
        let pool_name = KeyValue::new("db.client.connection.pool.name", POOL_NAME);

        let name = pool_name.clone();
        meter
            .i64_observable_up_down_counter("db.client.connection.count")
            .with_description("Connections of the pool, by state.")
            .with_unit("{connection}")
            .with_callback(move |observer| {
                let size = i64::from(size());
                let idle = i64::try_from(idle()).unwrap_or(i64::MAX);
                for (value, state) in [(idle, "idle"), ((size - idle).max(0), "used")] {
                    observer.observe(
                        value,
                        &[
                            name.clone(),
                            KeyValue::new("db.client.connection.state", state),
                        ],
                    );
                }
            })
            .build();

        let max = i64::from(max);
        meter
            .i64_observable_up_down_counter("db.client.connection.max")
            .with_description("Maximum number of connections of the pool.")
            .with_unit("{connection}")
            .with_callback(move |observer| {
                observer.observe(max, std::slice::from_ref(&pool_name));
            })
            .build();
    }
}

#[cfg(all(test, feature = "otel"))]
mod tests {
    use opentelemetry_sdk::metrics::{
        InMemoryMetricExporter, SdkMeterProvider,
        data::{AggregatedMetrics, MetricData},
    };

    use super::*;

    /// Every metric of the API, recorded once against an in-memory provider. A single test,
    /// since the instruments bind to the global provider on first use.
    #[test]
    fn every_metric_is_recorded() {
        let exporter = InMemoryMetricExporter::default();
        let provider = SdkMeterProvider::builder()
            .with_periodic_exporter(exporter.clone())
            .build();
        opentelemetry::global::set_meter_provider(provider.clone());

        store_request("get", Timer::start(), None);
        store_request("get", Timer::start(), Some("not_found"));
        register_pool(|| 4, || 3, 10);

        provider.force_flush().unwrap();

        let mut points = Vec::new();
        for rm in exporter.get_finished_metrics().unwrap() {
            for sm in rm.scope_metrics() {
                for metric in sm.metrics() {
                    let name = metric.name().to_owned();
                    let mut push = |attributes: Vec<String>, value: String| {
                        let mut attributes = attributes;
                        attributes.sort();
                        points.push(format!("{name} {} = {value}", attributes.join(",")));
                    };
                    let attrs = |it: &mut dyn Iterator<Item = &KeyValueRef>| {
                        it.map(|kv| format!("{}={}", kv.key, kv.value)).collect()
                    };
                    match metric.data() {
                        AggregatedMetrics::F64(MetricData::Histogram(h)) => {
                            for dp in h.data_points() {
                                push(attrs(&mut dp.attributes()), format!("#{}", dp.count()));
                            }
                        }
                        AggregatedMetrics::I64(MetricData::Sum(s)) => {
                            for dp in s.data_points() {
                                push(attrs(&mut dp.attributes()), dp.value().to_string());
                            }
                        }
                        _ => panic!("unexpected data for {name}"),
                    }
                }
            }
        }
        points.sort();

        assert_eq!(
            points,
            [
                "db.client.connection.count db.client.connection.pool.name=mosaicod,db.client.connection.state=idle = 3",
                "db.client.connection.count db.client.connection.pool.name=mosaicod,db.client.connection.state=used = 1",
                "db.client.connection.max db.client.connection.pool.name=mosaicod = 10",
                "mosaicod.store.request.duration error.type=not_found,operation=get = #1",
                "mosaicod.store.request.duration operation=get = #1",
            ]
        );
    }

    type KeyValueRef = opentelemetry::KeyValue;
}
