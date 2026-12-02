//! # SOME/IP `SomeIp`
//!
//! The runtime is the **central coordinator** for all SOME/IP communication.
//! It manages network I/O, service discovery, and dispatches commands from handles.
//!
//! ## Role in the Architecture
//!
//! The runtime implements an **event loop pattern** where:
//!
//! 1. All state lives in a single `RuntimeState` struct
//! 2. Handles send `Command` messages via channels
//! 3. The event loop processes commands and I/O events in a `tokio::select!` loop
//! 4. Responses flow back through oneshot channels or notification channels
//!
//! This design ensures **thread-safety without locks** (single-threaded event loop)
//! and enables **efficient socket multiplexing** (one SD socket shared by all services).
//!
//! ## Lifetime and Shutdown
//!
//! The runtime task runs until:
//! - All handles are dropped (command channel closes)
//! - An unrecoverable I/O error occurs
//!
//! When the [`SomeIp`] struct is dropped, it signals shutdown and waits for
//! the background task to complete gracefully.

use std::net::{Ipv4Addr, SocketAddrV4};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use tokio::sync::mpsc;

use crate::config::{MethodConfig, RuntimeConfig, Transport};
use crate::error::{Error, Result};
use crate::handles::{FindBuilder, ServiceOffering};
use crate::net::{TcpListener, TcpStream, UdpSocket};
use crate::runtime::{
    Command, SequencedTeardown, TeardownCommand,
    event_loop::runtime_task,
    state::{RpcMessage, RpcSendMessage, RuntimeState},
};
use crate::tcp::{ClientTcpMessage, ServerTcpMessage, TcpCleanupRequest, TcpConnectionPool};
use crate::{InstanceId, SdEvent, ServiceId};

// ============================================================================
// RUNTIME INNER
// ============================================================================

/// Shared state between the `SomeIp` handle and the runtime task.
///
/// This is an implementation detail. Users interact with [`SomeIp`] directly.
#[derive(Debug)]
pub(crate) struct RuntimeInner {
    /// Channel to send commands to the runtime task.
    ///
    /// All handle operations (find, offer, call, etc.) send commands through
    /// this channel. The runtime's event loop receives and processes them.
    /// Use [`RuntimeInner::send_command`] so `enqueued_commands` stays exact.
    cmd_tx: mpsc::Sender<Command>,
    /// Unbounded channel for lifecycle teardown sent from handle `Drop` impls.
    ///
    /// Separate from `cmd_tx` so a saturated command channel cannot cause a
    /// dropped handle's `StopOffer`/`Unsubscribe` to be lost.
    /// Use [`RuntimeInner::send_teardown`].
    teardown_tx: mpsc::UnboundedSender<SequencedTeardown>,
    /// Number of commands enqueued on `cmd_tx`.
    ///
    /// Incremented in the same critical section as the enqueue, and read in
    /// the same critical section as a teardown send, so the stamp on every
    /// teardown is exactly its position in the command stream.
    enqueued_commands: Mutex<u64>,
    /// `SomeIp` configuration (for static proxy creation)
    pub(crate) config: crate::config::RuntimeConfig,
    /// Discovered services (shared for is_offer_alive() checks)
    pub(crate) discovered: std::sync::Arc<
        dashmap::DashMap<
            crate::runtime::state::ServiceKey,
            crate::runtime::state::DiscoveredService,
        >,
    >,
}

impl RuntimeInner {
    /// Send a command to the runtime task, waiting for channel capacity.
    ///
    /// # Errors
    ///
    /// Returns [`Error::RuntimeShutdown`] if the runtime task has stopped.
    pub(crate) async fn send_command(&self, cmd: Command) -> Result<()> {
        let permit = self
            .cmd_tx
            .reserve()
            .await
            .map_err(|_| Error::RuntimeShutdown)?;
        let mut enqueued = self.lock_enqueued_commands();
        *enqueued += 1;
        permit.send(cmd);
        drop(enqueued);
        Ok(())
    }

    /// Deliver a teardown command to the runtime task from a `Drop` impl.
    ///
    /// Never blocks and never fails while the runtime is alive. The runtime
    /// applies it after every command enqueued before this call and before
    /// every command enqueued after it. If the runtime has already shut down,
    /// there is nothing left to tear down and the command is discarded.
    pub(crate) fn send_teardown(&self, command: TeardownCommand) {
        let enqueued = self.lock_enqueued_commands();
        let sent = self.teardown_tx.send(SequencedTeardown {
            after_commands: *enqueued,
            command,
        });
        drop(enqueued);
        if let Err(mpsc::error::SendError(teardown)) = sent {
            tracing::debug!("Teardown skipped: runtime already shut down ({teardown:?})");
        }
    }

    fn lock_enqueued_commands(&self) -> MutexGuard<'_, u64> {
        // The guarded sections cannot panic; recover the count regardless.
        self.enqueued_commands
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

// ============================================================================
// RUNTIME
// ============================================================================

/// SOME/IP `SomeIp` — the central coordinator for all SOME/IP communication.
///
/// Create one `SomeIp` per application. It manages:
///
/// - **Service Discovery**: Multicast offers, finds, and subscription exchanges
/// - **RPC Communication**: Request/response and fire-and-forget calls
/// - **Event Delivery**: Pub/sub notifications via eventgroups
/// - **Connection Management**: UDP sockets and TCP connection pooling
///
/// # Lifecycle
///
/// The runtime spawns a background task that runs until:
/// 1. All handles (`OfferedService`, `ServiceOffering`) are dropped
/// 2. An unrecoverable error occurs
///
/// When the `SomeIp` is dropped, it signals shutdown and waits for cleanup.
///
/// # Graceful Shutdown
///
/// For production code, prefer calling [`shutdown()`](Self::shutdown) explicitly
/// to ensure all pending RPC responses are sent:
///
/// ```no_run
/// # use recentip::prelude::*;
/// # async fn example(runtime: SomeIp) {
/// // Process requests...
/// runtime.shutdown().await;  // Ensures all pending responses are sent
/// # }
/// ```
///
/// # Socket Types
///
/// The runtime is generic over socket types to support testing with network
/// simulators like [turmoil](https://docs.rs/turmoil). For production use,
/// the default tokio types are used:
///
/// ```no_run
/// use recentip::prelude::*;
///
/// #[tokio::main]
/// async fn main() -> Result<()> {
///     // Production (default)
///     let runtime = recentip::configure()
///         .sd_unicast("192.168.1.100".parse().unwrap())
///         .sd_multicast_group("239.255.255.250".parse().unwrap())
///         .start().await?;
///
///     // For turmoil testing, the runtime is parameterized:
///     // type TestRuntime = SomeIp<turmoil::net::UdpSocket, ...>;
///     // See tests/compliance/ for examples.
///     Ok(())
/// }
/// ```
///
/// # Thread Safety
///
/// The `SomeIp` can be shared across tasks via its handles. Internally,
/// all state is managed by a single-threaded event loop, avoiding locks.
pub struct SomeIp<
    U: UdpSocket = tokio::net::UdpSocket,
    T: TcpStream = tokio::net::TcpStream,
    L: TcpListener<Stream = T> = tokio::net::TcpListener,
> {
    inner: Arc<RuntimeInner>,
    /// Handle to the runtime task, used for graceful shutdown
    runtime_task: Option<tokio::task::JoinHandle<()>>,
    _phantom: std::marker::PhantomData<(U, T, L)>,
}

impl<U: UdpSocket, T: TcpStream, L: TcpListener<Stream = T>> SomeIp<U, T, L> {
    /// Create a new runtime with a specific socket type.
    ///
    /// This is mainly useful for testing with turmoil.
    pub(crate) async fn new(config: RuntimeConfig) -> Result<Self> {
        // Dual-socket SD architecture:
        //
        // - Multicast socket: bound to <sd_multicast>:<sd_port> (e.g.
        //   239.255.255.250:30490) in dual-socket mode, or 0.0.0.0:<sd_port>
        //   in single-socket mode.  Receives all SD multicast messages (Offer,
        //   Find).  The multicast-address bind keeps this socket out of the
        //   SO_REUSEPORT pool for wildcard sockets, avoiding interference with
        //   unrelated applications.
        //
        // - Unicast socket: bound to <sd_unicast>:<sd_port> in dual-socket mode.
        //   Receives unicast SD responses (SubscribeEventgroupAck) addressed to
        //   this runtime specifically.  On Linux a specific-IP bind takes
        //   precedence over 0.0.0.0 for incoming unicast.

        // Dual-socket mode unless single_socket is requested.
        let dual_socket = !config.single_socket;

        // config fields are validated types — no additional try_from needed.
        let sd_unicast = config.sd_unicast;
        let sd_multicast = config.sd_multicast;

        let mc_bind_addr = if dual_socket {
            SocketAddrV4::new(sd_multicast.get(), config.sd_port)
        } else {
            SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, config.sd_port)
        };
        let sd_multicast_socket = U::bind_shared(mc_bind_addr).await?;

        if let Err(e) = sd_multicast_socket.set_multicast_if_v4(sd_unicast.get()) {
            tracing::warn!(
                "Could not set IP_MULTICAST_IF={ip} on SD multicast socket: {e}",
                ip = sd_unicast
            );
        }

        // Join the SD multicast group on the interface that matches IP_MULTICAST_IF.
        sd_multicast_socket.join_multicast_v4(sd_multicast.get(), sd_unicast.get())?;

        // Unicast socket: only created in dual-socket mode.
        let uc_addr = SocketAddrV4::new(sd_unicast.get(), config.sd_port);
        let sd_unicast_socket: Option<U> = if dual_socket {
            Some(U::bind_shared(uc_addr).await?)
        } else {
            None
        };

        // Create command channel
        let (cmd_tx, cmd_rx) = mpsc::channel(64);
        // Teardown channel: unbounded so handle Drop impls can never lose a
        // teardown to back-pressure. Bounded in practice by live handles.
        let (teardown_tx, teardown_rx) = mpsc::unbounded_channel();

        // Create RPC message channel (for messages from UDP RPC socket tasks to runtime)
        let (method_tx, method_rx) = mpsc::channel::<RpcMessage>(100);

        // Create TCP RPC message channel (for messages from TCP server connections to runtime)
        let (tcp_method_tx, tcp_method_rx) = mpsc::channel::<ServerTcpMessage>(100);

        // Create TCP client message channel (for responses received on client TCP connections)
        let (tcp_client_tx, tcp_client_rx) = mpsc::channel::<ClientTcpMessage>(100);

        // Create TCP cleanup channel (for connection tasks to request cleanup via event loop)
        let (tcp_cleanup_tx, tcp_cleanup_rx) = mpsc::channel::<TcpCleanupRequest>(100);

        // Create TCP connection pool for client-side TCP connections
        let tcp_pool: TcpConnectionPool<T> = TcpConnectionPool::new(
            tcp_client_tx,
            tcp_cleanup_tx,
            config.magic_cookies,
            config.tcp_keepalive_client.clone(),
        );

        // Create dedicated client RPC socket (ephemeral port)
        // Per feat_req_someip_676: Port 30490 is only for SD, not for RPC
        // Clients need their own socket for sending RPC requests, separate from SD
        let client_method_socket = U::bind(SocketAddrV4::new(config.sd_unicast.get(), 0)).await?;
        let client_method_addr = client_method_socket.local_addr()?;

        // Spawn task to handle client RPC socket (receives responses to our requests)
        let (client_method_send_tx, mut client_method_send_rx) =
            mpsc::channel::<RpcSendMessage>(100);
        let client_method_tx_clone = method_tx.clone();
        tokio::spawn(async move {
            let mut buf = [0u8; 65535];
            loop {
                tokio::select! {
                    // Receive incoming method responses
                    result = client_method_socket.recv_from(&mut buf) => {
                        match result {
                            Ok((len, from)) => {
                                let Some(received) = buf.get(..len) else {
                                    continue;
                                };
                                let data = received.to_vec();
                                // Forward to runtime task for processing. A failed send (runtime
                                // gone) must not end the task: requests still queued in
                                // client_method_send_rx would be lost. The recv() arm below exits
                                // once that queue is drained and closed.
                                let _ = client_method_tx_clone.send(RpcMessage {
                                    local_port: client_method_addr.port(),
                                    data: data.into(),
                                    from,
                                }).await;
                            }
                            Err(e) => {
                                tracing::error!("Error receiving on client method socket: {}", e);
                            }
                        }
                    }

                    // Send outgoing method requests - exit when channel closes
                    msg = client_method_send_rx.recv() => {
                        let Some(send_msg) = msg else {
                            // Runtime task dropped its sender (shutdown or runtime dropped) - exit
                            tracing::debug!("Client RPC socket task shutting down - sender dropped");
                            break;
                        };
                        if let Err(e) = client_method_socket.send_to(&send_msg.data, send_msg.to).await {
                            tracing::error!("Error sending on client RPC socket: {}", e);
                        }
                    }
                }
            }
        });

        // Spawn the runtime task
        let state = RuntimeState::new(
            uc_addr,
            client_method_addr,
            client_method_send_tx,
            config.clone(),
        );

        let inner = Arc::new(RuntimeInner {
            cmd_tx,
            teardown_tx,
            enqueued_commands: Mutex::new(0),
            config: config.clone(),
            discovered: Arc::clone(&state.discovered),
        });

        let runtime_task = tokio::spawn(async move {
            runtime_task::<U, T, L>(
                sd_multicast_socket,
                sd_unicast_socket,
                config,
                cmd_rx,
                teardown_rx,
                method_rx,
                method_tx,
                tcp_method_rx,
                tcp_method_tx,
                tcp_client_rx,
                tcp_cleanup_rx,
                state,
                tcp_pool,
            )
            .await;
        });

        Ok(Self {
            inner,
            runtime_task: Some(runtime_task),
            _phantom: std::marker::PhantomData,
        })
    }

    /// Find a remote SOME/IP service.
    ///
    /// Returns a [`FindBuilder`] to configure the find criteria, then `.await`
    /// to discover the first matching service.
    ///
    /// # Arguments
    ///
    /// - `service_id`: The service ID to find (required)
    ///
    /// # Find Criteria (via builder)
    ///
    /// - **Instance ID**: Default `Any`, configurable via `.instance()`
    /// - **Major Version**: Default `Any`, configurable via `.major_version()`
    ///
    /// # Example
    ///
    /// ```no_run
    /// use recentip::prelude::*;
    ///
    /// const MY_SERVICE_ID: u16 = 0x1234;
    ///
    /// #[tokio::main]
    /// async fn main() -> Result<()> {
    ///     let runtime = recentip::configure()
    ///         .sd_unicast("192.168.1.100".parse().unwrap())
    ///         .sd_multicast_group("239.255.255.250".parse().unwrap())
    ///         .start().await?;
    ///
    ///     // Simple: find any instance
    ///     let proxy = runtime.find(MY_SERVICE_ID).await?;
    ///
    ///     // With criteria: specific instance and version
    ///     let proxy = runtime.find(MY_SERVICE_ID)
    ///         .instance(InstanceId::Id(1))
    ///         .major_version(1)
    ///         .await?;
    ///
    ///     Ok(())
    /// }
    /// ```
    pub const fn find(&self, service_id: u16) -> FindBuilder<'_, U, T, L> {
        FindBuilder::new(self, ServiceId::new(service_id))
    }

    /// Offer a service with configurable transport endpoints.
    ///
    /// Returns an `OfferBuilder` that allows configuring which transports (TCP/UDP)
    /// the service should be offered on, and with which ports.
    ///
    /// # Arguments
    ///
    /// - `service_id`: The service ID to offer (required)
    /// - `instance`: The instance ID (required)
    ///
    /// # Example
    /// ```no_run
    /// use recentip::prelude::*;
    ///
    /// const MY_SERVICE_ID: u16 = 0x1234;
    ///
    /// #[tokio::main]
    /// async fn main() -> Result<()> {
    ///     let runtime = recentip::configure()
    ///         .sd_unicast("192.168.1.100".parse().unwrap())
    ///         .sd_multicast_group("239.255.255.250".parse().unwrap())
    ///         .start().await?;
    ///
    ///     // Offer on both TCP and UDP with custom ports
    ///     let offering = runtime.offer(MY_SERVICE_ID, InstanceId::Id(1))
    ///         .version(1, 0)  // major, minor
    ///         .tcp_port(30501)
    ///         .udp_port(30502)
    ///         .start()
    ///         .await?;
    ///
    ///     // Or use defaults from runtime config
    ///     let offering2 = runtime.offer(MY_SERVICE_ID, InstanceId::Id(2))
    ///         .version(1, 0)
    ///         .udp()  // Use default UDP port
    ///         .start()
    ///         .await?;
    ///
    ///     Ok(())
    /// }
    /// ```
    pub fn offer(&self, service_id: u16, instance: InstanceId) -> OfferBuilder<'_, U, T, L> {
        OfferBuilder::new(self, ServiceId::new(service_id), instance)
    }

    /// Gracefully shutdown the runtime.
    ///
    /// This sends a shutdown command to the runtime task and waits for it to
    /// complete all pending operations (including sending any pending RPC responses).
    ///
    /// Use this when you need to ensure all in-flight responses are sent before
    /// the runtime exits. If you just drop the runtime, pending responses may
    /// not be sent.
    ///
    /// # Example
    /// ```no_run
    /// use recentip::prelude::*;
    /// use recentip::handle::ServiceEvent;
    ///
    /// const MY_SERVICE_ID: u16 = 0x1234;
    ///
    /// #[tokio::main]
    /// async fn main() -> Result<()> {
    ///     let runtime = recentip::configure()
    ///         .sd_unicast("192.168.1.100".parse().unwrap())
    ///         .sd_multicast_group("239.255.255.250".parse().unwrap())
    ///         .start().await?;
    ///     let mut offering = runtime.offer(MY_SERVICE_ID, InstanceId::Id(1))
    ///         .version(1, 0)
    ///         .start()
    ///         .await?;
    ///
    ///     // Process one request then shutdown
    ///     if let Some(ServiceEvent::Call { responder, .. }) = offering.next().await {
    ///         responder.reply(b"response")?;
    ///     }
    ///
    ///     // Ensure the response is actually sent before exiting
    ///     runtime.shutdown().await;
    ///     Ok(())
    /// }
    /// ```
    pub async fn shutdown(mut self) {
        // Send shutdown command to the runtime task
        let _ = self.inner.send_command(Command::Shutdown).await;

        // Wait for the runtime task to complete
        if let Some(handle) = self.runtime_task.take() {
            let _ = handle.await;
        }
    }

    /// Monitor all Service Discovery (SD) events.
    ///
    /// Returns a channel that receives [`SdEvent`] notifications for all SD-related
    /// activity: service announcements, service unavailability, and service expiration.
    ///
    /// This allows applications to monitor the dynamic service landscape without
    /// knowing specific service IDs in advance.
    ///
    /// # Returns
    ///
    /// A `Result` containing a receiver channel for [`SdEvent`]s, or an error if
    /// the command could not be sent.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use recentip::{SomeIp, SdEvent};
    /// # use recentip::config::{UnicastAddress, MulticastAddress};
    /// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
    /// let runtime = recentip::configure()
    ///     .sd_unicast("192.168.1.100".parse().unwrap())
    ///     .sd_multicast_group("239.255.255.250".parse().unwrap())
    ///     .start().await?;
    /// let mut sd_events = runtime.monitor_sd().await?;
    ///
    /// while let Some(event) = sd_events.recv().await {
    ///     match event {
    ///         SdEvent::ServiceAvailable { service_id, instance_id, .. } => {
    ///             println!("Service available: {}:{}", service_id, instance_id);
    ///         }
    ///         SdEvent::ServiceUnavailable { service_id, instance_id } => {
    ///             println!("Service unavailable: {}:{}", service_id, instance_id);
    ///         }
    ///         SdEvent::ServiceExpired { service_id, instance_id } => {
    ///             println!("Service expired: {}:{}", service_id, instance_id);
    ///         }
    ///     }
    /// }
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// Returns [`Error::RuntimeShutdown`] if the runtime has been dropped.
    pub async fn monitor_sd(&self) -> Result<mpsc::Receiver<SdEvent>> {
        let (tx, rx) = mpsc::channel(100);
        self.inner
            .send_command(Command::MonitorSd { events: tx })
            .await?;
        Ok(rx)
    }

    /// Get a reference to the runtime inner for use by builders.
    #[doc(hidden)]
    pub(crate) const fn inner(&self) -> &Arc<RuntimeInner> {
        &self.inner
    }

    /// Get a list of currently discovered services.
    ///
    /// Returns [`OfferedService`](crate::OfferedService) handles for all services that have been discovered
    /// via Service Discovery and have not yet expired. The returned handles can be
    /// used directly to call methods, subscribe to events, or check liveness.
    ///
    /// Useful for introspection, monitoring, and accessing discovered services without
    /// needing to call [`find`](Self::find) again.
    ///
    /// # Returns
    ///
    /// A vector of [`OfferedService`](crate::OfferedService) handles for all currently alive discovered services.
    /// Each handle provides access to the service's methods and events.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use recentip::SomeIp;
    /// # use recentip::config::{UnicastAddress, MulticastAddress};
    /// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
    /// let runtime = recentip::configure()
    ///     .sd_unicast("192.168.1.100".parse().unwrap())
    ///     .sd_multicast_group("239.255.255.250".parse().unwrap())
    ///     .start().await?;
    ///
    /// // Wait for some services to be discovered
    /// tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    ///
    /// // Get all discovered services and use them
    /// for service in runtime.discovered_services() {
    ///     println!(
    ///         "Service {:04X}:{:04X} v{} alive: {}",
    ///         service.service_id().value(),
    ///         service.instance_id().value(),
    ///         service.major_version(),
    ///         service.is_offer_alive()
    ///     );
    /// }
    /// # Ok(())
    /// # }
    /// ```
    pub fn discovered_services(&self) -> Vec<crate::handle::OfferedService> {
        self.inner
            .discovered
            .iter()
            .filter_map(|entry| {
                let key = entry.key();
                let service = entry.value();

                // Only include alive services that have an endpoint
                if !service.is_alive() {
                    return None;
                }

                let service_id = ServiceId::new(key.service_id)?;
                let instance_id = InstanceId::new(key.instance_id)?;
                Some(crate::handle::OfferedService::new(
                    self,
                    service_id,
                    instance_id,
                    key.major_version,
                    service.offered_endpoints.clone(),
                    service.sd_endpoint,
                ))
            })
            .collect()
    }
}

// ============================================================================
// OFFER BUILDER
// ============================================================================

/// Builder for configuring and starting a service offering.
///
/// Created by [`SomeIp::offer`]. Configure transport endpoints using the builder
/// methods, then call [`start`](OfferBuilder::start) to begin offering the service.
///
/// # Example
/// ```no_run
/// use recentip::prelude::*;
///
/// const MY_SERVICE_ID: u16 = 0x1234;
///
/// # async fn example(runtime: SomeIp) -> Result<()> {
/// // Offer on both TCP and UDP
/// let offering = runtime.offer(MY_SERVICE_ID, InstanceId::Id(1))
///     .version(1, 0)
///     .tcp_port(30501)
///     .udp_port(30502)
///     .start()
///     .await?;
///
/// // Offer on TCP only with default port
/// let tcp_offering = runtime.offer(MY_SERVICE_ID, InstanceId::Id(2))
///     .version(1, 0)
///     .tcp()
///     .start()
///     .await?;
/// # Ok(())
/// # }
/// ```
#[must_use]
pub struct OfferBuilder<'a, U: UdpSocket, T: TcpStream, L: TcpListener<Stream = T>> {
    runtime: &'a SomeIp<U, T, L>,
    service_id: Option<ServiceId>,
    instance: InstanceId,
    major_version: u8,
    minor_version: u32,
    config: crate::config::OfferConfig,
}

impl<'a, U: UdpSocket, T: TcpStream, L: TcpListener<Stream = T>> OfferBuilder<'a, U, T, L> {
    pub(crate) fn new(
        runtime: &'a SomeIp<U, T, L>,
        service_id: Option<ServiceId>,
        instance: InstanceId,
    ) -> Self {
        Self {
            runtime,
            service_id,
            instance,
            major_version: 0,
            minor_version: 0,
            config: crate::config::OfferConfig::new(),
        }
    }

    /// Set the major and minor version for the service offering.
    ///
    /// This is required for proper SD announcements.
    pub const fn version(mut self, major: u8, minor: u32) -> Self {
        self.major_version = major;
        self.minor_version = minor;
        self
    }

    /// Enable TCP transport with the default RPC port (30491).
    pub fn tcp(mut self) -> Self {
        self.config = self.config.tcp();
        self
    }

    /// Enable TCP transport with a specific port.
    pub fn tcp_port(mut self, port: u16) -> Self {
        self.config = self.config.tcp_port(port);
        self
    }

    /// Enable UDP transport with the default RPC port (30491).
    pub fn udp(mut self) -> Self {
        self.config = self.config.udp();
        self
    }

    /// Enable UDP transport with a specific port.
    pub fn udp_port(mut self, port: u16) -> Self {
        self.config = self.config.udp_port(port);
        self
    }

    /// Configure method-specific behavior (e.g., exception handling).
    pub fn method_config(mut self, config: MethodConfig) -> Self {
        self.config = self.config.method_config(config);
        self
    }

    /// Start offering the service with the configured transports.
    ///
    /// If no transports are configured, falls back to the runtime's default
    /// transport configuration for backward compatibility.
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidServiceId`] if the service ID is reserved (0x0000 or 0xFFFF).
    /// - [`Error::Config`] if the instance ID is reserved (0x0000 or 0xFFFF,
    ///   including [`InstanceId::Any`]), per `feat_req_someip_579`.
    /// - [`Error::AlreadyOffered`] if the service is already being offered.
    /// - [`Error::RuntimeShutdown`] if the runtime has been dropped.
    pub async fn start(mut self) -> Result<ServiceOffering> {
        // Check for invalid service ID (reserved values)
        let Some(service_id) = self.service_id else {
            return Err(Error::InvalidServiceId);
        };

        // Instance IDs 0x0000 and 0xFFFF must not be used for a service
        // instance (feat_req_someip_579); 0xFFFF is the "all instances" wildcard.
        if matches!(self.instance.value(), 0x0000 | 0xFFFF) {
            return Err(Error::Config(crate::error::ConfigError::new(format!(
                "Instance ID 0x{:04x} is reserved and cannot be offered",
                self.instance.value()
            ))));
        }

        // Fallback to runtime config if no transport specified
        if !self.config.has_transport() {
            match self.runtime.inner.config.transport_policy.primary() {
                Transport::Tcp => self.config = self.config.tcp(),
                Transport::Udp => self.config = self.config.udp(),
            }
        }

        let (response_tx, response_rx) = tokio::sync::oneshot::channel();

        self.runtime
            .inner
            .send_command(Command::Offer {
                service_id,
                instance_id: self.instance,
                major_version: self.major_version,
                minor_version: self.minor_version,
                offer_config: self.config,
                response: response_tx,
            })
            .await?;

        let requests_rx = response_rx.await.map_err(|_| Error::RuntimeShutdown)??;

        Ok(ServiceOffering::new(
            Arc::clone(&self.runtime.inner),
            service_id,
            self.instance,
            self.major_version,
            requests_rx,
        ))
    }
}
