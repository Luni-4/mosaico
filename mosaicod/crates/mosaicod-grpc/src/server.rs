use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use mosaicod_config::default;
use mosaicod_core::{error::PublicResult as Result, types::auth::Permissions};
use mosaicod_db as db;
use mosaicod_ext as ext;
use mosaicod_grpc_common as grpc_common;
use mosaicod_grpc_flight as grpc_flight;
use mosaicod_hook as hook;
use mosaicod_instance_registry::InstanceHeartbeat;
use mosaicod_store as store;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use tonic::transport::Server as TonicServer;
use tracing::{debug, error, info, warn};

use crate::dependency::dependency_check_loop;
use crate::health;

/// Mosaico server.
/// Handles incoming requests and manages the database and store.
pub struct Server {
    /// Shutdown notifier used to signal server shutdown.
    pub shutdown: grpc_common::ShutdownNotifier,

    pub options: Options,

    /// Store engine.
    store: store::StoreRef,

    /// Database handler.
    db: db::Database,

    /// Whether the drain has started, which makes readiness `NOT_SERVING`.
    draining: Arc<watch::Sender<bool>>,
}

#[derive(Clone)]
pub struct TlsConfig {
    pub certificate_file: std::path::PathBuf,
    pub private_key_file: std::path::PathBuf,
}

#[derive(Clone)]
pub struct Options {
    pub host: IpAddr,

    /// Default port.
    pub port: u16,

    /// If this option is `Some` the server will try to enable TLS.
    tls: Option<TlsConfig>,

    /// If this option is true the server will require API keys for every operation.
    enable_api_key_management: bool,

    /// Enable gzip encoding in gRPC.
    gzip: bool,

    /// Port of a plain-text server with only the health service.
    health_port: Option<u16>,

    /// Age after which a connection is closed.
    max_connection_age: Option<Duration>,

    /// Time that the calls in progress get once a connection reaches its maximum age.
    max_connection_age_grace: Option<Duration>,

    /// Whether the dependency check runs, which only publishes a metric.
    dependency_check: bool,
}

impl Options {
    pub fn new(host: IpAddr, port: u16) -> Self {
        Self {
            host,
            port,
            tls: None,
            enable_api_key_management: false,
            gzip: false,
            health_port: None,
            max_connection_age: None,
            max_connection_age_grace: None,
            dependency_check: false,
        }
    }

    /// Enable TLS.
    pub fn tls(&mut self, tls: TlsConfig) {
        self.tls = Some(tls);
    }

    /// Enables gzip compression for both incoming and outgoing gRPC messages.
    pub fn gzip(&mut self, enable: bool) {
        self.gzip = enable;
    }

    /// Enable API key management.
    pub fn enable_api_key_management(&mut self) {
        self.enable_api_key_management = true;
    }

    /// Serves the health service alone, in plain text, on `port`, for the probes that
    /// cannot speak TLS. The main port serves it too, so without TLS the extra port only
    /// lets the probes use the same port whether TLS is enabled or not.
    pub fn health_port(&mut self, port: u16) {
        self.health_port = Some(port);
    }

    /// Closes every connection once it is `age` old, and gives its calls in progress up
    /// to `grace` to finish, or no limit without one.
    pub fn max_connection_age(&mut self, age: Duration, grace: Option<Duration>) {
        self.max_connection_age = Some(age);
        self.max_connection_age_grace = grace;
    }

    /// Runs the periodic check of the database and of the object store, which publishes
    /// the `mosaicod.dependency.up` metric. Enable it only when telemetry is on.
    pub fn dependency_check(&mut self, enable: bool) {
        self.dependency_check = enable;
    }
}

impl Server {
    /// Creates a new server.
    pub fn new(host: IpAddr, port: u16, store: store::StoreRef, db: db::Database) -> Self {
        Self {
            options: Options::new(host, port),
            store,
            db,
            draining: Arc::new(watch::Sender::new(false)),
            shutdown: grpc_common::ShutdownNotifier::default(),
        }
    }

    /// Returns the handle that drains the server on shutdown.
    pub fn drain(&self) -> Drain {
        Drain {
            draining: self.draining.clone(),
            shutdown: self.shutdown.clone(),
        }
    }

    /// Start the server and wait for it to finish.
    ///
    /// The `on_start` callback is called once the server has started.
    ///
    /// `instance_id` is this process's entry in the instance registry (see `mosaicod ps`).
    /// The caller registers it before calling this and deregisters it once this returns. In
    /// between, a background task sends its heartbeats until the server shuts down, so that
    /// the entry isn't purged as expired. The heartbeat also drives the readiness health status
    /// (see [`health::READINESS_SERVICE`]).
    pub fn start_and_wait<F>(
        &mut self,
        rt: &tokio::runtime::Runtime,
        instance_id: i32,
        on_start: F,
    ) -> Result<()>
    where
        F: FnOnce(),
    {
        let shutdown = self.shutdown.clone();

        let opts = self.options.clone();

        let res: Result<()> = rt.block_on(async {
            let server_store = self.store.clone();
            let server_db = self.db.clone();
            let hooks = hook::Dispatcher::spawn(server_db.clone(), shutdown.token())?;

            let heartbeat = InstanceHeartbeat::new(server_db.clone(), instance_id);
            let db_reachable = heartbeat.db_reachable();
            let handle_heartbeat = rt.spawn(heartbeat.run(shutdown.token()));

            let handle_dependencies = opts.dependency_check.then(|| {
                rt.spawn(dependency_check_loop(
                    server_db.clone(),
                    server_store.clone(),
                    shutdown.token(),
                ))
            });

            let draining = self.draining.subscribe();

            // Create a thread in tokio runtime to handle flight requests
            let handle_flight = rt.spawn(async move {
                debug!("grpc server starting");
                if let Err(err) = serve_draining(
                    server_store,
                    server_db,
                    hooks,
                    opts,
                    db_reachable,
                    draining,
                    Some(shutdown.clone()),
                )
                .await
                {
                    error!("{}", err);
                }

                shutdown.shutdown();
            });

            on_start();

            let _ = handle_flight.await;
            let _ = handle_heartbeat.await;
            if let Some(handle) = handle_dependencies {
                let _ = handle.await;
            }

            Ok(())
        });

        res?;

        debug!("grpc server stopped");

        Ok(())
    }
}

/// Formats `error` followed by its sources, which hold the cause of a failure, such as a
/// port already in use for the transport of tonic, or an unreachable host for a connection.
pub fn with_sources(error: &dyn std::error::Error) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(e) = source {
        text.push_str(": ");
        text.push_str(&e.to_string());
        source = e.source();
    }
    text
}

/// Drains the server on shutdown. See [`Drain::run`].
#[derive(Clone)]
pub struct Drain {
    draining: Arc<watch::Sender<bool>>,
    shutdown: grpc_common::ShutdownNotifier,
}

impl Drain {
    /// Reports the server as not ready at once, so that the load balancer stops sending
    /// it new connections, then stops the server after `delay`. The stop sends `GOAWAY`
    /// on every connection and waits for the calls in progress.
    pub async fn run(self, delay: Duration) {
        self.draining.send_replace(true);
        info!("draining, the server stops in {delay:?}");
        tokio::time::sleep(delay).await;
        self.shutdown.shutdown();
    }

    /// Stops the server at once, without the delay.
    pub fn stop(&self) {
        self.shutdown.shutdown();
    }
}

/// Configures all gRPC services and start to serve requests.
/// This function is blocking until a shutdown signal is received, if configured.
///
/// `db_reachable` drives the readiness health status, see [`health::READINESS_SERVICE`].
pub async fn serve(
    store: store::StoreRef,
    db: db::Database,
    hooks: hook::Dispatcher,
    opts: Options,
    db_reachable: watch::Receiver<bool>,
    shutdown: Option<grpc_common::ShutdownNotifier>,
) -> std::result::Result<(), Box<dyn std::error::Error>> {
    // Never drains: the sender is dropped, so readiness only follows `db_reachable`.
    let draining = watch::channel(false).1;
    serve_draining(store, db, hooks, opts, db_reachable, draining, shutdown).await
}

/// Like [`serve`], with readiness `NOT_SERVING` once `draining` turns true.
async fn serve_draining(
    store: store::StoreRef,
    db: db::Database,
    hooks: hook::Dispatcher,
    opts: Options,
    db_reachable: watch::Receiver<bool>,
    draining: watch::Receiver<bool>,
    shutdown: Option<grpc_common::ShutdownNotifier>,
) -> std::result::Result<(), Box<dyn std::error::Error>> {
    let addr = SocketAddr::new(opts.host, opts.port);

    let mut grpc_flight_svc = grpc_flight::Service::try_new(store, db.clone(), hooks)?;

    if opts.enable_api_key_management {
        grpc_flight_svc.enable_api_key_manegement();
    }

    let mut auth_layer = grpc_common::middleware::AuthLayer::new(grpc_flight_svc.context());

    let mut flight_svc =
        arrow_flight::flight_service_server::FlightServiceServer::new(grpc_flight_svc);

    if !opts.enable_api_key_management {
        auth_layer = auth_layer.with_permission_passthrough(Permissions::all());
    }
    // The RPC metrics layer wraps the API key check, so rejected calls are measured too.
    // Without telemetry, it passes every call through.
    let layer = tower::ServiceBuilder::new()
        .layer(mosaicod_telemetry::RpcLayer::new())
        .layer(auth_layer)
        .into_inner();

    let mut builder = TonicServer::builder();

    let mut tls_enabled = false;

    if let Some(age) = opts.max_connection_age {
        builder = builder.max_connection_age(age);
    }
    if let Some(grace) = opts.max_connection_age_grace {
        builder = builder.max_connection_age_grace(grace);
    }

    if opts.health_port.is_none() && opts.tls.is_some() {
        warn!(
            "TLS is enabled and no health port is set, so probes that cannot speak TLS \
             cannot reach the health service"
        );
    }

    if let Some(tls) = opts.tls {
        builder = builder.tls_config(ext::tonic::load_tls_config(
            &tls.certificate_file,
            &tls.private_key_file,
        )?)?;
        tls_enabled = true;
    }

    if !tls_enabled {
        warn!("TLS is currently disabled. Traffic is being sent unencrypted.");
    }

    // If API key management is disabled define a custom permission with all permissions
    // and enable permissions passthrough in the auth middleware
    if !opts.enable_api_key_management {
        warn!("API key management is currently disabled.");
    } else if !tls_enabled {
        warn!(
            "API key management is currently enabled but TLS is disabled. Sensitive credential are sent unencrypted and could be intercepted."
        );
    }

    // Decoding is bounded by the user-tunable `grpc_max_decode_message_size`. Encoding is
    // pinned to the fixed absolute ceiling instead of that tunable: since it governs
    // outgoing (retrieval) messages, tying it to a value that can be lowered later
    // would risk making previously-accepted, already-stored data unretrievable.
    flight_svc = flight_svc
        .max_decoding_message_size(default::params().grpc_max_decode_message_size.value)
        .max_encoding_message_size(default::GRPC_MSG_MAX_SIZE_BYTES);

    if opts.gzip {
        flight_svc = flight_svc
            .send_compressed(tonic::codec::CompressionEncoding::Gzip)
            .accept_compressed(tonic::codec::CompressionEncoding::Gzip);
        info!("gzip compression for gRPC requests is enabled");
    }

    let (health, health_svc) = health::Health::start(db_reachable, draining).await;

    let health_server = opts.health_port.map(|port| {
        info!("serving the health service in plain text on port {port}");
        (
            SocketAddr::new(opts.host, port),
            TonicServer::builder().add_service(health.service()),
        )
    });

    let server = builder
        .layer(layer)
        .add_service(flight_svc)
        .add_service(health_svc);

    // Both servers stop once the health statuses are `NOT_SERVING` and their `Watch` streams
    // have ended, which would otherwise hold up a graceful shutdown forever.
    let stopped = CancellationToken::new();
    let stop = async {
        match shutdown {
            Some(shutdown_notifier) => {
                shutdown_notifier.wait_for_shutdown().await;
                debug!("received shutdown notification");
                health.shutdown().await;
                stopped.cancel();
            }
            None => std::future::pending().await,
        }
    };

    let serve_main = async {
        server
            .serve_with_shutdown(addr, stopped.clone().cancelled_owned())
            .await
            .map_err(|e| format!("grpc server on port {}: {}", opts.port, with_sources(&e)))
    };
    let serve_health = async {
        match health_server {
            Some((addr, server)) => server
                .serve_with_shutdown(addr, stopped.clone().cancelled_owned())
                .await
                .map_err(|e| {
                    format!(
                        "health server on port {}: {}",
                        addr.port(),
                        with_sources(&e)
                    )
                }),
            None => Ok(()),
        }
    };

    // A server that fails stops the other one too.
    let served = async {
        let res = tokio::try_join!(serve_main, serve_health);
        stopped.cancel();
        res
    };

    let (res, ()) = tokio::join!(served, async {
        tokio::select! {
            () = stop => {}
            () = stopped.cancelled() => {}
        }
    });
    res?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration as StdDuration;

    use mosaicod_core::types::InstanceKind;

    use super::*;

    /// If the flight service fails on its very first attempt to start (e.g. because of an
    /// invalid bind address), `start_and_wait` must still join both the flight and the cleanup
    /// background tasks instead of hanging forever waiting on a shutdown signal that never
    /// comes.
    #[sqlx::test(migrator = "db::testing::MIGRATOR")]
    async fn test_start_and_wait_joins_all_tasks_on_first_failure(
        pool: sqlx::Pool<db::DatabaseType>,
    ) {
        // `start_and_wait` reads `default::params()` internally, so it must be initialized first.
        mosaicod_config::testing::load();

        let test_store =
            store::testing::Store::new_random_on_tmp().expect("failed to create test store");

        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("failed to build tokio runtime");

        // The instance registration below runs on `rt`, and so do `start_and_wait`'s queries.
        // `pool`, however, was established under the ambient `#[sqlx::test]` runtime: a
        // `sqlx::Pool`'s already-open connections are tied to the reactor of whichever runtime
        // was driving them when they were opened, and can't be safely reused from a different
        // runtime. So a fresh pool, opened from within `rt` itself (from the dedicated thread
        // below, since `rt.block_on` can't be called from within the ambient test runtime), is
        // required here.
        let connect_options = pool.connect_options();

        let (tx, rx) = mpsc::channel();

        let handle = thread::spawn(move || {
            let test_db = rt.block_on(async {
                let fresh_pool = sqlx::postgres::PgPoolOptions::new()
                    .connect_with((*connect_options).clone())
                    .await
                    .expect("failed to open a fresh pool on `rt`");
                db::testing::Database::new(fresh_pool)
            });

            let instance_id = rt
                .block_on(db::instance_registry_create(
                    &mut test_db.connection(),
                    InstanceKind::Server,
                    "test-host",
                    1,
                    0,
                    false,
                ))
                .expect("failed to register the instance")
                .instance_id;

            // "123.123.123.123" is a valid IP address, but no interface has this IP associated.
            // So `serve()` fails immediately while parsing the bind address.
            let mut server = Server::new(
                "123.123.123.123".parse().unwrap(),
                0,
                (*test_store).clone(),
                (*test_db).clone(),
            );

            let result = server.start_and_wait(&rt, instance_id, || {});
            // The receiver may already be gone if the test failed on the timeout below.
            let _ = tx.send(result.is_ok());
        });

        let completed = rx.recv_timeout(StdDuration::from_secs(60));

        assert!(
            completed.is_ok(),
            "start_and_wait() did not return within the timeout: the cleanup background task \
             likely never joined after the flight server failed on its first attempt to start"
        );
        assert!(
            completed.unwrap(),
            "start_and_wait() should return Ok(()) even when the flight server fails to start"
        );

        handle.join().expect("start_and_wait thread panicked");
    }

    /// Returns a port that no process listens on.
    fn free_port() -> u16 {
        std::net::TcpListener::bind("127.0.0.1:0")
            .and_then(|listener| listener.local_addr())
            .expect("failed to find a free port")
            .port()
    }

    /// Opens a connection to the server, or returns `None` if it is not reachable.
    async fn channel(port: u16) -> Option<tonic::transport::Channel> {
        tonic::transport::Endpoint::from_shared(format!("http://127.0.0.1:{port}"))
            .ok()?
            .connect()
            .await
            .ok()
    }

    /// Returns the health status of `service`, or `None` if the server is not reachable.
    async fn health_status(port: u16, service: &str) -> Option<i32> {
        use tonic_health::pb::{HealthCheckRequest, health_client::HealthClient};

        let mut client = HealthClient::new(channel(port).await?);
        let request = HealthCheckRequest {
            service: service.to_owned(),
        };
        Some(client.check(request).await.ok()?.into_inner().status)
    }

    /// Returns the status code of a Flight call.
    async fn flight_code(port: u16) -> tonic::Code {
        use arrow_flight::{Empty, flight_service_client::FlightServiceClient};

        let channel = channel(port)
            .await
            .expect("failed to connect to the flight service");
        let mut client = FlightServiceClient::new(channel);
        match client.list_actions(Empty {}).await {
            Ok(_) => tonic::Code::Ok,
            Err(status) => status.code(),
        }
    }

    /// Waits up to `timeout` for `check` to hold, polling it every 100 ms.
    async fn eventually<F: std::future::Future<Output = bool>>(
        timeout: StdDuration,
        mut check: impl FnMut() -> F,
    ) {
        let deadline = tokio::time::Instant::now() + timeout;
        while !check().await {
            assert!(
                tokio::time::Instant::now() < deadline,
                "condition not met within {timeout:?}"
            );
            tokio::time::sleep(StdDuration::from_millis(100)).await;
        }
    }

    /// Covers the drain that the probes of Kubernetes see, on the main port and on the
    /// health port. The drain reports the server as not ready at once, keeps it alive and
    /// serving during the delay, then stops the server.
    #[sqlx::test(migrator = "db::testing::MIGRATOR")]
    async fn drain_reports_not_ready_then_stops(pool: sqlx::Pool<db::DatabaseType>) {
        use health::{LIVENESS_SERVICE, READINESS_SERVICE};
        use tonic_health::ServingStatus;

        const SERVING: Option<i32> = Some(ServingStatus::Serving as i32);
        const NOT_SERVING: Option<i32> = Some(ServingStatus::NotServing as i32);
        const DRAIN_DELAY: StdDuration = StdDuration::from_secs(2);

        mosaicod_config::testing::load();

        let test_store =
            store::testing::Store::new_random_on_tmp().expect("failed to create test store");
        let connect_options = pool.connect_options();

        let port = free_port();
        let health_port = free_port();

        let (drain_tx, drain_rx) = mpsc::channel();
        let (stopped_tx, stopped_rx) = tokio::sync::oneshot::channel();
        let handle = thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .expect("failed to build tokio runtime");

            // Opened on `rt`, for the reason that the test above explains.
            let test_db = rt.block_on(async {
                let fresh_pool = sqlx::postgres::PgPoolOptions::new()
                    .connect_with((*connect_options).clone())
                    .await
                    .expect("failed to open a fresh pool on `rt`");
                db::testing::Database::new(fresh_pool)
            });

            let instance_id = rt
                .block_on(db::instance_registry_create(
                    &mut test_db.connection(),
                    InstanceKind::Server,
                    "test-host",
                    1,
                    0,
                    false,
                ))
                .expect("failed to register the instance")
                .instance_id;

            let mut server = Server::new(
                "127.0.0.1".parse().unwrap(),
                port,
                (*test_store).clone(),
                (*test_db).clone(),
            );
            server.options.health_port(health_port);
            let _ = drain_tx.send(server.drain());

            let result = server.start_and_wait(&rt, instance_id, || {});
            let _ = stopped_tx.send(result.map_err(|e| e.to_string()));
        });

        let drain = drain_rx.recv().expect("start_and_wait thread panicked");

        // Running: alive and ready on both ports.
        for port in [port, health_port] {
            eventually(StdDuration::from_secs(30), async || {
                health_status(port, READINESS_SERVICE).await == SERVING
            })
            .await;
            assert_eq!(health_status(port, LIVENESS_SERVICE).await, SERVING);
        }
        assert_ne!(flight_code(port).await, tonic::Code::Unavailable);

        // Draining: not ready at once, but still alive and serving until the delay ends.
        let drain_started = tokio::time::Instant::now();
        tokio::spawn(drain.run(DRAIN_DELAY));
        for port in [port, health_port] {
            eventually(StdDuration::from_secs(1), async || {
                health_status(port, READINESS_SERVICE).await == NOT_SERVING
            })
            .await;
            assert_eq!(health_status(port, LIVENESS_SERVICE).await, SERVING);
        }
        assert_ne!(flight_code(port).await, tonic::Code::Unavailable);

        let stopped = tokio::time::timeout(StdDuration::from_secs(30), stopped_rx)
            .await
            .expect("the server did not stop after the drain")
            .expect("start_and_wait thread dropped its result");
        assert_eq!(stopped, Ok(()));
        assert!(drain_started.elapsed() >= DRAIN_DELAY);
        assert_eq!(health_status(port, LIVENESS_SERVICE).await, None);
        assert_eq!(health_status(health_port, LIVENESS_SERVICE).await, None);

        handle.join().expect("start_and_wait thread panicked");
    }
}
