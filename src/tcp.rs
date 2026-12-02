//! # TCP Connection Management
//!
//! This module handles TCP connections for SOME/IP RPC communication.
//! It provides connection pooling, message framing, and Magic Cookie support.
//!
//! ## SOME/IP TCP Requirements
//!
//! Per specification:
//! - **`feat_req_someip_644`**: Single TCP connection per client-server pair
//! - **`feat_req_someip_646`**: Client opens connection on first request
//! - **`feat_req_someip_647`**: Client reestablishes after failure
//! - **`feat_req_someip_586`**: Optional Magic Cookies for resynchronization
//!
//! ## Message Framing
//!
//! TCP doesn't have message boundaries. SOME/IP uses the length field in the
//! header to delimit messages:
//!
//! ```text
//! ┌────────────────────────────────────────────────┐
//! │ [Magic Cookie?] [Msg1] [Msg2] [Msg3] ...    │
//! │ ────────────── ───── ───── ─────           │
//! │      16 bytes   Header + Payload per msg    │
//! └────────────────────────────────────────────────┘
//! ```
//!
//! A Length field below 8 cannot cover the rest of the 16-byte header, and one
//! announcing a message larger than 10 MiB would let a peer grow the receive
//! buffer without limit. TCP has no other message boundary, so in both cases
//! the stream cannot be re-framed and the connection is closed. To keep a peer
//! from closing a shared connection, messages over 10 MiB are never sent
//! either.
//!
//! ## Magic Cookies
//!
//! When enabled, each TCP segment starts with a 16-byte Magic Cookie for
//! stream resynchronization (useful in testing/debugging):
//!
//! - Service ID: 0xFFFF
//! - Method ID: 0x0000 (client) or 0x8000 (server)
//! - Recognizable pattern allows recovery from stream corruption
//!
//! ## Server-Side TCP
//!
//! The [`TcpServer`] handles incoming connections for an offered service.
//! It spawns reader tasks for each accepted connection.

use std::collections::HashMap;
use std::io;
use std::net::{Ipv4Addr, SocketAddrV4};

use crate::config::{PortSpec, TcpKeepaliveConfig};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use bytes::{Buf, Bytes, BytesMut};
use dashmap::DashMap;
use tokio::sync::{Semaphore, mpsc, watch};

use crate::net::{TcpListener, TcpStream};
use crate::wire::{
    Header, is_magic_cookie, magic_cookie_client, magic_cookie_server, parse_someip_length,
};

/// Message received from a client-side TCP connection (responses to our requests)
#[derive(Debug)]
pub struct ClientTcpMessage {
    /// The raw message data including SOME/IP header
    pub data: Bytes,
    /// The peer address this message came from
    pub from: SocketAddrV4,
    /// The connection key (subscription slot) of the connection this message arrived on
    pub subscription_id: u64,
}

/// Message received from a server-side TCP connection (requests from clients)
#[derive(Debug)]
pub struct ServerTcpMessage {
    /// The raw message data including SOME/IP header
    pub data: Bytes,
    /// The peer address this message came from
    pub from: SocketAddrV4,
    /// The local port that received this message (server's listening port)
    pub local_port: u16,
}

/// Request to clean up a TCP connection.
///
/// Sent by connection handler tasks when they exit. The event loop verifies
/// ownership via `connection_id` before removing — this prevents a race where
/// closing an old connection removes a newer connection's entry.
#[derive(Debug)]
pub struct TcpCleanupRequest {
    /// The connection key (peer address, subscription_id)
    pub key: (SocketAddrV4, u64),
    /// Unique ID assigned when the connection was created
    pub connection_id: u64,
}

/// Connection key of the first subscription slot of every service.
///
/// `RuntimeState::allocate_tcp_conn_key` hands out slots starting here, and
/// [`TcpConnectionPool::send`] opens a missing RPC connection in this slot. The
/// first TCP subscription of each service therefore shares the RPC connection
/// (`feat_req_someip_644`), while further subscriptions of the same service get
/// their own connections and keep their events apart.
pub const FIRST_SUBSCRIPTION_CONN_KEY: u64 = 1;

/// TCP connection pool manages connections to remote peers.
///
/// Connections are keyed by (`remote_endpoint`, `subscription_id`) to allow
/// separate connections per subscription (like UDP's per-subscription sockets).
/// The pool handles connection establishment, reuse, and reconnection.
///
/// For client-side TCP: When a connection is established, a reader task is spawned
/// to receive responses and forward them to the runtime.
///
/// Uses a single DashMap with `OnceCell` for both coordination of concurrent
/// connection attempts AND storage of established connection state.
pub struct TcpConnectionPool<T: TcpStream> {
    /// Connections indexed by (peer address, `subscription_id`).
    /// OnceCell coordinates concurrent attempts: first caller connects, others wait.
    /// Once initialized, contains full connection state.
    connections: Arc<DashMap<(SocketAddrV4, u64), Arc<tokio::sync::OnceCell<TcpConnectionState>>>>,
    /// Channel to forward received messages to the runtime
    msg_tx: mpsc::Sender<ClientTcpMessage>,
    /// Channel to send cleanup requests to the event loop
    cleanup_tx: mpsc::Sender<TcpCleanupRequest>,
    /// Counter for generating unique connection IDs (atomic for thread-safety)
    next_connection_id: Arc<std::sync::atomic::AtomicU64>,
    /// Enable Magic Cookies for TCP resync (`feat_req_someip_586`)
    magic_cookies: bool,
    /// TCP keepalive settings applied to outgoing connections (`None` = OS default).
    keepalive_client: Option<TcpKeepaliveConfig>,
    /// Phantom data for the stream type - use `fn()` -> T for Send+Sync
    _phantom: std::marker::PhantomData<fn() -> T>,
}

/// Full state of an established TCP connection
struct TcpConnectionState {
    /// The local address of this connection (what the peer sees us as)
    local_addr: SocketAddrV4,
    /// Handle to abort the reader task
    task_handle: tokio::task::AbortHandle,
    /// Unique ID for this connection (for cleanup verification)
    connection_id: u64,
    /// Channel to send data on this connection; a stalled server cannot block it
    sender: ConnectionSender,
}

impl<T: TcpStream> TcpConnectionPool<T> {
    /// Create a new connection pool with a message receiver channel.
    ///
    /// The `cleanup_tx` channel is used to send cleanup requests to the event loop
    /// when connections close. This ensures proper synchronization and prevents
    /// race conditions where closing an old connection could remove a newer one.
    pub fn new(
        msg_tx: mpsc::Sender<ClientTcpMessage>,
        cleanup_tx: mpsc::Sender<TcpCleanupRequest>,
        magic_cookies: bool,
        keepalive_client: Option<TcpKeepaliveConfig>,
    ) -> Self {
        Self {
            connections: Arc::new(DashMap::new()),
            msg_tx,
            cleanup_tx,
            next_connection_id: Arc::new(std::sync::atomic::AtomicU64::new(1)),
            magic_cookies,
            keepalive_client,
            _phantom: std::marker::PhantomData,
        }
    }

    /// Send data to a peer, establishing connection if needed.
    ///
    /// This implements:
    /// - `feat_req_someip_646`: Opens connection on first request
    /// - `feat_req_someip_644`: Reuses existing connection
    ///
    /// When a new connection is established, a reader task is spawned to receive
    /// responses and forward them to the runtime via the `msg_tx` channel.
    /// Reuses any existing connection to the same target rather than opening a
    /// second TCP connection (`feat_req_someip_644`). A new connection is opened in
    /// the first subscription slot ([`FIRST_SUBSCRIPTION_CONN_KEY`]).
    ///
    /// # Errors
    ///
    /// Returns an I/O error if connection or send fails, or
    /// [`io::ErrorKind::InvalidInput`] if `data` exceeds the TCP maximum
    /// message size.
    pub async fn send(&self, target: SocketAddrV4, data: Bytes) -> io::Result<()> {
        ensure_fits_tcp_message(data.len())?;

        // If there is already an established connection to this target (any
        // subscription_id, including dedicated subscription slots), reuse it.
        // This satisfies feat_req_someip_644: one TCP connection per client–server
        // pair, regardless of whether the connection was opened for RPC or pub/sub.
        let existing_cell = self
            .connections
            .iter()
            .find(|e| e.key().0 == target && e.value().get().is_some())
            .map(|e| e.value().clone());

        if let Some(cell) = existing_cell {
            // SAFETY: we checked `is_some()` above; no await between check and use,
            // but the cell itself is a OnceCell — `get()` is infallible once initialized.
            if let Some(state) = cell.get() {
                return state
                    .sender
                    .send(data, target)
                    .await
                    .map_err(io::Error::from);
            }
        }

        // No existing connection — open one in the first subscription slot.
        let key = (target, FIRST_SUBSCRIPTION_CONN_KEY);
        let cell = self
            .connections
            .entry(key)
            .or_insert_with(|| Arc::new(tokio::sync::OnceCell::new()))
            .clone();

        let state = cell
            .get_or_try_init(|| {
                self.do_connect(
                    target,
                    FIRST_SUBSCRIPTION_CONN_KEY,
                    Ipv4Addr::UNSPECIFIED,
                    PortSpec::Any,
                )
            })
            .await?;

        // Send the data
        state
            .sender
            .send(data, target)
            .await
            .map_err(io::Error::from)
    }

    /// Ensure a connection exists to a peer and return our local address on that connection.
    ///
    /// This is used for TCP pub/sub: the client must connect to the server BEFORE
    /// subscribing (per `feat_req_someipsd_767`), and must advertise the correct
    /// endpoint (our local address on the TCP connection) so the server can send
    /// events back on the same connection.
    ///
    /// The `subscription_id` allows multiple connections per server (one per subscription),
    /// mirroring UDP's per-subscription socket approach. An RPC connection opened by
    /// [`Self::send`] occupies slot [`FIRST_SUBSCRIPTION_CONN_KEY`] and is reused by
    /// the subscription requesting that slot.
    ///
    /// This method coordinates concurrent connection attempts to the same endpoint:
    /// only one task actually establishes the connection while others wait on the result.
    /// This prevents multiple TCP connections being established to the same endpoint.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if connection establishment fails.
    pub async fn ensure_connected(
        &self,
        target: SocketAddrV4,
        subscription_id: u64,
        local_ip: Ipv4Addr,
        local_port: PortSpec,
    ) -> io::Result<SocketAddrV4> {
        let key = (target, subscription_id);

        // Get or create a OnceCell for this connection
        let cell = self
            .connections
            .entry(key)
            .or_insert_with(|| Arc::new(tokio::sync::OnceCell::new()))
            .clone();

        // OnceCell::get_or_try_init ensures exactly one task runs the init closure.
        // If it fails, the cell stays uninitialized - next call will retry.
        let state = cell
            .get_or_try_init(|| self.do_connect(target, subscription_id, local_ip, local_port))
            .await?;

        Ok(state.local_addr)
    }

    /// Perform the actual TCP connection and setup.
    ///
    /// Called by `OnceCell::get_or_try_init` - exactly one task executes this.
    async fn do_connect(
        &self,
        target: SocketAddrV4,
        subscription_id: u64,
        local_ip: Ipv4Addr,
        local_port: PortSpec,
    ) -> io::Result<TcpConnectionState> {
        tracing::debug!(
            "Establishing TCP connection to {} for subscription (feat_req_someipsd_767)",
            target
        );

        let stream = tcp_connect::<T>(local_ip, local_port, target).await?;
        let local_addr = stream.local_addr()?;

        // Apply client-side keepalive if configured
        if let Some(ka) = &self.keepalive_client
            && let Err(e) = stream.set_keepalive(ka)
        {
            tracing::warn!(
                "Failed to set TCP keepalive on client connection to {}: {}",
                target,
                e
            );
        }

        // Fine-grained write progress for stall detection (ConnectionSender)
        if let Err(e) = stream.limit_unsent_data() {
            tracing::warn!(
                "Failed to limit unsent data on client connection to {}: {}",
                target,
                e
            );
        }

        // Allocate unique connection ID for cleanup verification
        let connection_id = self
            .next_connection_id
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);

        // Create the queue for sending data to this connection
        let (sender, outgoing) = connection_queue(CONNECTION_QUEUE_SLOTS);

        // Spawn connection handler task
        let msg_tx = self.msg_tx.clone();
        let cleanup_tx = self.cleanup_tx.clone();
        let magic_cookies = self.magic_cookies;

        let task = tokio::spawn(async move {
            handle_client_tcp_connection(
                stream,
                target,
                msg_tx,
                outgoing,
                cleanup_tx,
                connection_id,
                magic_cookies,
                subscription_id,
            )
            .await;
        });

        Ok(TcpConnectionState {
            local_addr,
            task_handle: task.abort_handle(),
            connection_id,
            sender,
        })
    }

    /// Handle a cleanup request from a connection task.
    ///
    /// Only removes the connection if the `connection_id` matches the currently
    /// stored connection. This prevents a race where closing an old connection
    /// would incorrectly remove a newer connection that replaced it.
    pub fn handle_cleanup(&self, request: &TcpCleanupRequest) {
        let key = request.key;

        // Check if the connection still belongs to this task before removing
        let should_remove = self.connections.get(&key).is_some_and(|cell| {
            cell.get()
                .is_some_and(|state| state.connection_id == request.connection_id)
        });

        if should_remove {
            tracing::debug!(
                "Cleaning up TCP connection to {:?} (connection_id={})",
                key,
                request.connection_id
            );
            self.connections.remove(&key);
        } else {
            tracing::debug!(
                "Ignoring cleanup for {:?} (connection_id={}): connection was replaced",
                key,
                request.connection_id
            );
        }
    }

    /// Slots (`subscription_id`s) that hold a connection to `target`, each with
    /// the local port the connection is bound to (`None` while it is still
    /// being established).
    ///
    /// [`ensure_connected`](Self::ensure_connected) hands out whatever
    /// connection a slot holds, so a subscription that requires a fixed local
    /// port picks its slot from this list.
    pub fn connection_slots(&self, target: SocketAddrV4) -> Vec<(u64, Option<u16>)> {
        self.connections
            .iter()
            .filter(|entry| entry.key().0 == target)
            .map(|entry| {
                (
                    entry.key().1,
                    entry.value().get().map(|state| state.local_addr.port()),
                )
            })
            .collect()
    }

    /// Close connections to specific remote endpoints (for split-server reboot handling)
    ///
    /// This closes all connections whose remote `SocketAddr` appears in `endpoints`,
    /// regardless of the source IP of the SD peer that announced the service.
    /// Used for split-server topologies where the SD host and TCP host are different IPs.
    pub fn close_endpoints(&self, endpoints: &[SocketAddrV4]) {
        if endpoints.is_empty() {
            return;
        }

        let keys_to_close: Vec<_> = self
            .connections
            .iter()
            .filter(|entry| endpoints.contains(&entry.key().0) && entry.value().get().is_some())
            .map(|entry| *entry.key())
            .collect();

        if keys_to_close.is_empty() {
            tracing::debug!("No TCP connections to close for endpoints {:?}", endpoints);
            return;
        }

        tracing::debug!(
            "Closing {} TCP connection(s) to endpoints {:?}",
            keys_to_close.len(),
            endpoints
        );

        for key in keys_to_close {
            if let Some((_, cell)) = self.connections.remove(&key)
                && let Some(state) = cell.get()
            {
                state.task_handle.abort();
            }
        }
    }
}

/// Handle a client-side TCP connection - both reading and writing
///
/// When `magic_cookies` is enabled:
/// - Each write is prepended with a Magic Cookie (`feat_req_someip_591`)
///
/// Connect a TCP stream, honouring `local_port`:
/// - `Any` → OS picks local address/port (plain `connect`)
/// - `Fixed(p)` → bind to `local_ip:p` then connect
/// - `Range(s,e)` → try each port `s..=e`, return `AddrInUse` if all fail
async fn tcp_connect<T: TcpStream>(
    local_ip: Ipv4Addr,
    local_port: PortSpec,
    target: SocketAddrV4,
) -> io::Result<T> {
    match local_port {
        PortSpec::Any => T::connect(target).await,
        PortSpec::Fixed(port) => T::connect_from(SocketAddrV4::new(local_ip, port), target).await,
        /*
        PortSpec::Range(start, end) => {
            let mut last_err = None;
            for port in start..=end {
                match T::connect_from(SocketAddrV4::new(local_ip, port), target).await {
                    Ok(s) => return Ok(s),
                    Err(e) => last_err = Some(e),
                }
            }
            Err(last_err.unwrap_or_else(|| {
                io::Error::new(
                    io::ErrorKind::AddrInUse,
                    format!("no TCP local port available in range {start}..={end}"),
                )
            }))
        }
        */
    }
}

/// Result of trying to take one SOME/IP message off the front of a TCP receive buffer.
#[derive(Debug, PartialEq, Eq)]
enum TcpFrame {
    /// A complete SOME/IP message (header and payload), removed from the buffer.
    Message(BytesMut),
    /// The buffer holds only part of a message; read more bytes and retry.
    Incomplete,
    /// The Length field is smaller than the header bytes it must cover, or
    /// announces a message larger than [`MAX_TCP_MESSAGE_SIZE`].
    ///
    /// TCP carries no other message boundary, so the stream cannot be
    /// re-framed and the connection must be closed.
    InvalidLength(u32),
}

/// Bytes of the SOME/IP header that precede (and include) the Length field.
/// The Length field counts every byte after it.
const LENGTH_FIELD_END: usize = 8;

/// Smallest valid Length value: the remainder of the 16-byte header, no payload.
const MIN_SOMEIP_LENGTH: u32 = (Header::SIZE - LENGTH_FIELD_END) as u32;

/// Largest SOME/IP message (header and payload) a TCP connection will buffer.
///
/// Bounds each connection's receive buffer against a peer announcing a Length
/// of up to `u32::MAX`. Same default as vsomeip's `DEFAULT_MAX_MESSAGE_SIZE`
/// (CVE-2026-91141).
const MAX_TCP_MESSAGE_SIZE: u32 = 10 * 1024 * 1024;

/// Largest valid Length value: everything after the Length field of a
/// [`MAX_TCP_MESSAGE_SIZE`] message.
const MAX_SOMEIP_LENGTH: u32 = MAX_TCP_MESSAGE_SIZE - LENGTH_FIELD_END as u32;

/// Refuse to send a message the receiving peer's framing would reject.
///
/// A receiver closes the connection on a Length announcing more than
/// [`MAX_TCP_MESSAGE_SIZE`] (see [`next_tcp_frame`]), which would also drop
/// every other message in flight on that shared connection.
///
/// # Errors
///
/// Returns [`io::ErrorKind::InvalidInput`] if `message_len` (header and
/// payload) exceeds [`MAX_TCP_MESSAGE_SIZE`].
pub fn ensure_fits_tcp_message(message_len: usize) -> io::Result<()> {
    if u32::try_from(message_len).is_ok_and(|len| len <= MAX_TCP_MESSAGE_SIZE) {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "SOME/IP message of {message_len} bytes exceeds the TCP maximum of {MAX_TCP_MESSAGE_SIZE} bytes"
            ),
        ))
    }
}

/// Take the next complete SOME/IP message off the front of `buffer`.
///
/// Magic Cookies are consumed and skipped (`feat_req_someip_586`). Bytes that
/// do not yet form a complete message stay in `buffer`.
fn next_tcp_frame(buffer: &mut BytesMut) -> TcpFrame {
    loop {
        if buffer.len() < Header::SIZE {
            return TcpFrame::Incomplete;
        }
        let Some(length) = parse_someip_length(buffer) else {
            return TcpFrame::Incomplete;
        };
        if !(MIN_SOMEIP_LENGTH..=MAX_SOMEIP_LENGTH).contains(&length) {
            return TcpFrame::InvalidLength(length);
        }
        // `length` is at most MAX_SOMEIP_LENGTH here; saturating keeps the
        // conversion panic-free on any usize width.
        let total_size = usize::try_from(length)
            .map_or(usize::MAX, |length| length.saturating_add(LENGTH_FIELD_END));
        if buffer.len() < total_size {
            return TcpFrame::Incomplete;
        }
        if is_magic_cookie(buffer) {
            buffer.advance(total_size);
            continue;
        }
        return TcpFrame::Message(buffer.split_to(total_size));
    }
}

/// - Magic Cookies in received data are skipped (`feat_req_someip_586`)
///
/// On exit, sends a cleanup request to the event loop (via `cleanup_tx`) with the
/// `connection_id`. The event loop verifies ownership before removing the entry,
/// preventing a race where closing an old connection removes a newer one.
async fn handle_client_tcp_connection<T: TcpStream>(
    mut stream: T,
    peer_addr: SocketAddrV4,
    msg_tx: mpsc::Sender<ClientTcpMessage>,
    mut outgoing: ConnectionReceiver,
    cleanup_tx: mpsc::Sender<TcpCleanupRequest>,
    connection_id: u64,
    magic_cookies: bool,
    subscription_id: u64,
) {
    let mut read_buffer = BytesMut::new();
    let mut read_buf = [0u8; 8192];

    'connection: loop {
        tokio::select! {
            // Read from the stream
            result = stream.read(&mut read_buf) => {
                match result {
                    Ok(0) => {
                        // Connection closed
                        tracing::debug!("TCP connection to {} closed", peer_addr);
                        break;
                    }
                    Ok(n) => {
                        if let Some(received) = read_buf.get(..n) {
                            read_buffer.extend_from_slice(received);
                        }

                        // Try to parse complete messages
                        loop {
                            match next_tcp_frame(&mut read_buffer) {
                                TcpFrame::Message(message_data) => {
                                    let msg = ClientTcpMessage {
                                        data: message_data.freeze(),
                                        from: peer_addr,
                                        subscription_id,
                                    };
                                    if msg_tx.send(msg).await.is_err() {
                                        tracing::debug!("SomeIp closed, stopping TCP client connection");
                                        break;
                                    }
                                }
                                TcpFrame::Incomplete => break,
                                TcpFrame::InvalidLength(length) => {
                                    tracing::warn!(
                                        "Invalid SOME/IP length {} from {}, closing TCP connection",
                                        length, peer_addr
                                    );
                                    break 'connection;
                                }
                            }
                        }
                    }
                    Err(e) => {
                        tracing::error!("TCP read error from {}: {}", peer_addr, e);
                        break;
                    }
                }
            }

            // Write to the stream
            data = outgoing.recv() => {
                let Some(data) = data else {
                    // Channel closed - runtime is shutting down
                    tracing::debug!("Send channel closed, closing TCP connection to {}", peer_addr);
                    break;
                };
                // Prepend Magic Cookie if enabled (feat_req_someip_591)
                if magic_cookies {
                    let cookie = magic_cookie_client();
                    if let Err(e) = outgoing.write(&mut stream, &cookie).await {
                        tracing::error!("TCP write error (magic cookie) to {}: {}", peer_addr, e);
                        break;
                    }
                }
                if let Err(e) = outgoing.write(&mut stream, &data).await {
                    tracing::error!("TCP write error to {}: {}", peer_addr, e);
                    break;
                }
            }
        }
    }

    // Request cleanup via channel - event loop will verify ownership before removing
    let key = (peer_addr, subscription_id);
    let _ = cleanup_tx
        .send(TcpCleanupRequest { key, connection_id })
        .await;
}

/// Message to send to a specific TCP connection
#[derive(Debug)]
pub struct TcpSendMessage {
    /// Data to send
    pub data: Bytes,
    /// Target peer address
    pub to: SocketAddrV4,
}

/// How long a full send queue may hold up the sender while the connection's
/// writer gets no byte into the socket before the peer counts as stalled.
///
/// On a server, one task routes messages to every connection on a port and the
/// runtime's event loop waits for that task's send queue; on a client, the
/// event loop sends to the connection pool directly. A peer that stops reading
/// its socket (e.g. an ECU that lost power without sending FIN) would otherwise
/// block the event loop until the kernel gives up on the connection, which
/// takes about 15 minutes. See [`ConnectionSender`] for what happens instead.
const STALLED_CONNECTION_TIMEOUT: Duration = Duration::from_secs(1);

/// Droppable messages a connection's writer queue holds before senders wait.
const CONNECTION_QUEUE_SLOTS: usize = 32;

/// Bytes of queued replies (which are never dropped) at which a server
/// connection stops taking requests from its peer until its writer caught up:
/// 1 MiB.
///
/// A peer that pipelines requests without reading the replies could otherwise
/// make the server queue replies without limit. Replies to requests that were
/// already taken still arrive past this limit; those are bounded by the
/// runtime's request channels.
const REPLY_BACKLOG_LIMIT: u64 = 1 << 20;

/// A message queued for a connection's writer task.
struct Outgoing {
    data: Bytes,
    /// Whether the message holds one of the queue's
    /// [`CONNECTION_QUEUE_SLOTS`] for droppable messages, released when the
    /// writer takes it. A reply holds none; it is counted in
    /// [`ConnectionProgress::reply_backlog`] instead.
    holds_slot: bool,
}

/// State a connection's writer task shares with its [`ConnectionSender`].
struct ConnectionProgress {
    /// Free places for droppable messages in the queue.
    slots: Semaphore,
    /// Bytes the writer task has handed to the socket so far.
    written: AtomicU64,
    /// Bytes of replies queued but not yet taken by the writer task.
    reply_backlog: AtomicU64,
}

fn byte_len(data: &[u8]) -> u64 {
    u64::try_from(data.len()).unwrap_or(u64::MAX)
}

/// Create a connection's writer queue: one FIFO, so the peer gets messages in
/// the order they were sent, with `slots` places for droppable messages.
fn connection_queue(slots: usize) -> (ConnectionSender, ConnectionReceiver) {
    let (sender, receiver) = mpsc::unbounded_channel();
    let progress = Arc::new(ConnectionProgress {
        slots: Semaphore::new(slots),
        written: AtomicU64::new(0),
        reply_backlog: AtomicU64::new(0),
    });
    let sender = ConnectionSender {
        sender,
        progress: Arc::clone(&progress),
        stalled_at: AtomicU64::new(0),
        dropped: AtomicU64::new(0),
    };
    (sender, ConnectionReceiver { receiver, progress })
}

/// Sending side of a connection's writer queue that a stalled peer cannot block.
///
/// Droppable messages ([`Self::send`]) need one of the queue's slots. With all
/// slots taken, the sender waits for as long as the writer task keeps getting
/// bytes into the socket, however slowly the peer reads (large messages, slow
/// links). Only once [`STALLED_CONNECTION_TIMEOUT`] passes without a single
/// byte written has the peer stopped reading: its droppable messages are then
/// dropped, and reported as [`SendFailure::Dropped`], without waiting until
/// the writer makes progress again, which resumes normal delivery.
///
/// The kernel lets a blocked writer continue only once enough of its send
/// buffer has drained, so every connection calls
/// [`TcpStream::limit_unsent_data`]: on Linux, a peer that consumes more than
/// 64 KiB per second keeps making progress; one reading slower than that with
/// a full queue counts as stalled. Without that option (e.g. QNX), the step is
/// the kernel's own send-buffer wakeup threshold.
///
/// Droppable are server notifications and client requests (a dropped request
/// fails its call). Server replies go through [`Self::send_reliable`]: never
/// dropped, never waited for, in order with everything else, and bounded by
/// [`REPLY_BACKLOG_LIMIT`].
///
/// The connection is kept open rather than closed: a peer that only paused
/// (e.g. a blocked client runtime) gets its messages again when it resumes,
/// whereas a closed connection leaves its TCP subscriptions without events
/// for good, as neither side re-establishes them.
struct ConnectionSender {
    sender: mpsc::UnboundedSender<Outgoing>,
    progress: Arc<ConnectionProgress>,
    /// `progress.written` when the peer was found stalled.
    stalled_at: AtomicU64,
    /// Messages dropped since the peer was found stalled (0 = not stalled).
    dropped: AtomicU64,
}

/// Why [`ConnectionSender`] did not queue a message.
enum SendFailure {
    /// The connection's writer task has ended.
    Closed,
    /// The peer is stalled; the message was dropped.
    Dropped,
}

impl From<SendFailure> for io::Error {
    fn from(failure: SendFailure) -> Self {
        match failure {
            SendFailure::Closed => Self::new(io::ErrorKind::BrokenPipe, "Connection task closed"),
            SendFailure::Dropped => Self::new(
                io::ErrorKind::WouldBlock,
                "TCP peer stopped reading, message dropped",
            ),
        }
    }
}

impl ConnectionSender {
    /// Queue droppable `data` for the connection to `peer`, or drop it if
    /// `peer` is stalled.
    async fn send(&self, data: Bytes, peer: SocketAddrV4) -> Result<(), SendFailure> {
        if let Ok(slot) = self.progress.slots.try_acquire() {
            slot.forget();
            self.end_stall(peer);
        } else {
            self.wait_for_slot(peer).await?;
        }
        self.push(data, true)
    }

    /// Queue `data`, which must not be lost, without waiting.
    fn send_reliable(&self, data: Bytes) -> Result<(), SendFailure> {
        let len = byte_len(&data);
        self.progress
            .reply_backlog
            .fetch_add(len, Ordering::Relaxed);
        self.push(data, false).inspect_err(|_| {
            self.progress
                .reply_backlog
                .fetch_sub(len, Ordering::Relaxed);
        })
    }

    fn push(&self, data: Bytes, holds_slot: bool) -> Result<(), SendFailure> {
        self.sender
            .send(Outgoing { data, holds_slot })
            .map_err(|_| SendFailure::Closed)
    }

    /// Take a slot for a droppable message once the writer frees one, unless
    /// the peer turns out to be stalled.
    async fn wait_for_slot(&self, peer: SocketAddrV4) -> Result<(), SendFailure> {
        loop {
            if self.sender.is_closed() {
                return Err(SendFailure::Closed);
            }
            let progress = self.progress.written.load(Ordering::Relaxed);
            if self.dropped.load(Ordering::Relaxed) > 0 {
                if progress == self.stalled_at.load(Ordering::Relaxed) {
                    self.record_drop(peer);
                    return Err(SendFailure::Dropped);
                }
                self.end_stall(peer);
            }
            let slot = async {
                tokio::select! {
                    slot = self.progress.slots.acquire() => {
                        slot.map(tokio::sync::SemaphorePermit::forget).map_err(|_| SendFailure::Closed)
                    }
                    () = self.sender.closed() => Err(SendFailure::Closed),
                }
            };
            match tokio::time::timeout(STALLED_CONNECTION_TIMEOUT, slot).await {
                Ok(slot) => return slot,
                // The writer is still getting bytes out: a slow peer, not a stalled one.
                Err(_) if self.progress.written.load(Ordering::Relaxed) != progress => {}
                Err(_) => {
                    self.stalled_at.store(progress, Ordering::Relaxed);
                    self.record_drop(peer);
                    return Err(SendFailure::Dropped);
                }
            }
        }
    }

    fn record_drop(&self, peer: SocketAddrV4) {
        if self.dropped.fetch_add(1, Ordering::Relaxed) == 0 {
            tracing::warn!(
                "TCP peer {} stopped reading (nothing written to it for {:?}), dropping messages to it until it reads again",
                peer,
                STALLED_CONNECTION_TIMEOUT
            );
        }
    }

    fn end_stall(&self, peer: SocketAddrV4) {
        if self.dropped.load(Ordering::Relaxed) == 0 {
            return;
        }
        let dropped = self.dropped.swap(0, Ordering::Relaxed);
        if dropped != 0 {
            tracing::warn!(
                "TCP peer {} reads again, {} messages to it were dropped",
                peer,
                dropped
            );
        }
    }
}

/// Receiving side of a connection's writer queue, owned by its writer task.
struct ConnectionReceiver {
    receiver: mpsc::UnboundedReceiver<Outgoing>,
    progress: Arc<ConnectionProgress>,
}

impl ConnectionReceiver {
    /// The next message to write, in the order the messages were queued.
    async fn recv(&mut self) -> Option<Bytes> {
        let Outgoing { data, holds_slot } = self.receiver.recv().await?;
        if holds_slot {
            self.progress.slots.add_permits(1);
        } else {
            self.progress
                .reply_backlog
                .fetch_sub(byte_len(&data), Ordering::Relaxed);
        }
        Some(data)
    }

    /// Whether so many replies wait to be written that the peer's requests
    /// should not be taken for now ([`REPLY_BACKLOG_LIMIT`]).
    fn replies_backlogged(&self) -> bool {
        self.progress.reply_backlog.load(Ordering::Relaxed) >= REPLY_BACKLOG_LIMIT
    }

    /// Write all of `buf` to `stream`, counting every byte the socket accepts
    /// as progress, so that a peer that reads slowly can be told apart from
    /// one that stopped reading while a large message is being written.
    async fn write<T: TcpStream>(&self, stream: &mut T, buf: &[u8]) -> io::Result<()> {
        let mut rest = buf;
        while !rest.is_empty() {
            let n = stream.write(rest).await?;
            if n == 0 {
                return Err(io::ErrorKind::WriteZero.into());
            }
            self.progress
                .written
                .fetch_add(u64::try_from(n).unwrap_or(u64::MAX), Ordering::Relaxed);
            rest = rest.get(n..).unwrap_or_default();
        }
        Ok(())
    }
}

/// Sending half of one connection accepted by [`TcpServer`].
struct ServerConnection {
    sender: ConnectionSender,
    /// Lets the cleanup arm verify ownership before removing the entry.
    connection_id: u64,
}

impl ServerConnection {
    /// Notifications may be dropped while the peer is stalled; responses and
    /// errors never are, as a lost response would leave the peer's call
    /// waiting forever.
    async fn send(&self, data: Bytes, peer: SocketAddrV4) -> Result<(), SendFailure> {
        let is_notification = Header::parse(&mut data.clone())
            .is_some_and(|header| header.message_type.is_notification());
        if is_notification {
            self.sender.send(data, peer).await
        } else {
            self.sender.send_reliable(data)
        }
    }
}

/// How long a [`TcpServer`] keeps accepted connections open after every service using
/// it stopped offering.
///
/// `feat_req_someip_680`: the server leaves closing the connection to the client and
/// gives it time to process the `StopOfferService`. Connections still open afterwards
/// (the client missed the `StopOfferService`, crashed, or never closes) are closed by
/// the server so they are not held until the runtime shuts down.
const STOP_OFFER_CLOSE_GRACE: Duration = Duration::from_secs(5);

/// Manages a TCP server for an offered service.
///
/// This handles:
/// - Accepting incoming TCP connections
/// - Reading framed SOME/IP messages from clients
/// - Sending responses back to the correct client
/// - Closing connections from specific peers (feat_req_someipsd_872)
/// - Not letting a peer that stopped reading block the others (`ConnectionSender`)
pub struct TcpServer<T: TcpStream> {
    /// Local address the server is listening on
    pub local_addr: SocketAddrV4,
    /// Channel to send responses to clients
    pub send_tx: mpsc::Sender<TcpSendMessage>,
    /// Channel to close specific connections from a peer IP (by port)
    pub close_peer_tx: mpsc::Sender<(Ipv4Addr, Vec<u16>)>,
    /// Phantom for the stream type
    _phantom: std::marker::PhantomData<T>,
}

impl<T: TcpStream> TcpServer<T> {
    /// Spawn a new TCP server for an offered service.
    ///
    /// Returns the server handle and immediately starts accepting connections.
    /// Messages received from clients are forwarded via `msg_tx`.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if retrieving the local address fails.
    pub fn spawn<L: TcpListener<Stream = T>>(
        listener: L,
        msg_tx: mpsc::Sender<ServerTcpMessage>,
        magic_cookies: bool,
        keepalive_server: Option<TcpKeepaliveConfig>,
    ) -> io::Result<Self> {
        let local_addr = listener.local_addr()?;
        let local_port = local_addr.port();

        // Channel for sending responses to clients
        let (send_tx, mut send_rx) = mpsc::channel::<TcpSendMessage>(100);

        // Channel for closing specific connections from a peer (feat_req_someipsd_872)
        // Tuple: (peer_ip, close_ports) - only connections matching these ports are closed
        let (close_peer_tx, mut close_peer_rx) = mpsc::channel::<(Ipv4Addr, Vec<u16>)>(16);

        // Channel for connection-handler tasks to request cleanup when they exit.
        // Carrying the connection_id prevents a stale cleanup from removing a newer
        // connection's sender (Bug [3]: blind removal on reconnect).
        let (cleanup_tx, mut cleanup_rx) = mpsc::channel::<(SocketAddrV4, u64)>(1024);

        // Track active client connections by peer addr.
        let mut client_senders: HashMap<SocketAddrV4, ServerConnection> = HashMap::new();

        // Track connection task handles for abort
        let client_tasks: Arc<DashMap<SocketAddrV4, tokio::task::JoinHandle<()>>> =
            Arc::new(DashMap::new());
        let client_tasks_for_close = Arc::clone(&client_tasks);

        // Flipped to `true` once every service using this listener stopped offering.
        // Connection handlers then stop forwarding requests (see `handle_tcp_connection`).
        let (offer_stopped_tx, offer_stopped_rx) = watch::channel(false);

        // Spawn the main server task
        tokio::spawn(async move {
            // Monotone counter local to this task — no atomics needed.
            let mut next_conn_id: u64 = 0;
            loop {
                tokio::select! {
                    // Accept new connections
                    result = listener.accept() => {
                        match result {
                            Ok((stream, peer_addr)) => {
                                tracing::debug!(
                                    "TCP server on port {}: accepted connection from {}",
                                    local_port, peer_addr
                                );

                                // Apply server-side keepalive if configured
                                if let Some(ka) = &keepalive_server
                                    && let Err(e) = stream.set_keepalive(ka)
                                {
                                    tracing::warn!(
                                        "Failed to set TCP keepalive on accepted connection from {}: {}",
                                        peer_addr, e
                                    );
                                }

                                // Fine-grained write progress for stall detection (ConnectionSender)
                                if let Err(e) = stream.limit_unsent_data() {
                                    tracing::warn!(
                                        "Failed to limit unsent data on accepted connection from {}: {}",
                                        peer_addr, e
                                    );
                                }

                                // Assign a unique ID to this connection.
                                // Used by the cleanup arm to verify ownership before
                                // removing the sender, preventing Bug [3].
                                next_conn_id = next_conn_id.wrapping_add(1);
                                let connection_id = next_conn_id;

                                // Create the per-connection writer queue
                                let (sender, outgoing) = connection_queue(CONNECTION_QUEUE_SLOTS);

                                // Register this connection (sender + id)
                                client_senders.insert(peer_addr, ServerConnection {
                                    sender,
                                    connection_id,
                                });

                                // Spawn task to handle this client connection
                                let msg_tx = msg_tx.clone();
                                let cleanup_tx_conn = cleanup_tx.clone();
                                let offer_stopped = offer_stopped_rx.clone();
                                let tasks = Arc::clone(&client_tasks);
                                let handle = tokio::spawn(async move {
                                    handle_tcp_connection(
                                        stream,
                                        peer_addr,
                                        local_port,
                                        msg_tx,
                                        outgoing,
                                        cleanup_tx_conn,
                                        connection_id,
                                        magic_cookies,
                                        offer_stopped,
                                    ).await;
                                    // Clean up task handle when done
                                    tasks.remove(&peer_addr);
                                });
                                client_tasks.insert(peer_addr, handle);
                            }
                            Err(e) => {
                                tracing::error!(
                                    "TCP accept error on port {}: {}",
                                    local_port, e
                                );
                            }
                        }
                    }

                    // TODO BUG: do newer subscription overwrite older ones?

                    // TODO BUG: reboot cleanup misses multiple sockets for the same client/server port

                    // Close specific connections from a peer (reboot detection)
                    // close_ports contains ports from old subscriptions that should be closed
                    Some((peer_ip, close_ports)) = close_peer_rx.recv() => {
                        tracing::debug!(
                            "TCP server on port {}: received close_peer request for peer {} ports {:?}",
                            local_port, peer_ip, close_ports
                        );

                        // Log all current connections for debugging
                        let current_connections: Vec<SocketAddrV4> = client_senders.keys().copied().collect();
                        tracing::debug!(
                            "TCP server on port {}: current connections: {:?}",
                            local_port, current_connections
                        );

                        let mut addrs_to_remove: Vec<SocketAddrV4> = Vec::new();
                        for key in client_senders.keys() {
                            // Only close connections matching BOTH the peer IP AND a port in close_ports
                            if *key.ip() == peer_ip && close_ports.contains(&key.port()) {
                                tracing::debug!(
                                    "TCP server on port {}: MATCH - will close connection from {:?}",
                                    local_port, key
                                );
                                addrs_to_remove.push(*key);
                            }
                        }
                        if addrs_to_remove.is_empty() {
                            tracing::warn!(
                                "TCP server on port {}: No matching connections found for peer {} ports {:?}",
                                local_port, peer_ip, close_ports
                            );
                        } else {
                            tracing::debug!(
                                "TCP server on port {}: closing {} connection(s) from peer {} (reboot detected, ports: {:?})",
                                local_port, addrs_to_remove.len(), peer_ip, close_ports
                            );
                            for addr in addrs_to_remove {
                                // Remove sender (causes connection task to exit).
                                // Intentional server-initiated close: no id check needed.
                                client_senders.remove(&addr);
                                // Abort the task to ensure it stops immediately
                                if let Some((_, handle)) = client_tasks_for_close.remove(&addr) {
                                    handle.abort();
                                }
                            }
                        }
                    }

                    // Route responses to the appropriate client connection - exit when channel closes
                    msg = send_rx.recv() => {
                        if let Some(send_msg) = msg {
                            if let Some(connection) = client_senders.get(&send_msg.to) {
                                // A dropped notification is already logged by the sender.
                                if matches!(connection.send(send_msg.data, send_msg.to).await, Err(SendFailure::Closed)) {
                                    tracing::warn!("Failed to send response to {}: connection closed", send_msg.to);
                                }
                            } else {
                                tracing::warn!("No TCP connection for peer {}", send_msg.to);
                            }
                        } else {
                            // Every service using this listener stopped offering - stop accepting
                            tracing::debug!(
                                "TCP server on port {} stopped offering - sender dropped",
                                local_port
                            );
                            break;
                        }
                    }

                    // Connection-handler cleanup — verify ownership before removing.
                    // If the peer reconnected and got a new connection_id, the stored id
                    // will differ and we leave the new connection's sender in place.
                    Some((addr, conn_id)) = cleanup_rx.recv() => {
                        remove_closed_connection(&mut client_senders, addr, conn_id, local_port);
                    }
                }
            }

            // feat_req_someip_680: the server shall not stop the TCP connections when stopping
            // all services they were used for; the clients close them (feat_req_someip_678/679).
            // Release the port, but keep the accepted connections until their clients close
            // them, the grace period ends, or the runtime shuts down.
            drop(listener);
            offer_stopped_tx.send_replace(true);
            let grace = tokio::time::sleep(STOP_OFFER_CLOSE_GRACE);
            tokio::pin!(grace);
            while !client_senders.is_empty() {
                tokio::select! {
                    Some((addr, conn_id)) = cleanup_rx.recv() => {
                        remove_closed_connection(&mut client_senders, addr, conn_id, local_port);
                    }
                    () = &mut grace => {
                        tracing::debug!(
                            "TCP server on port {}: grace period over, closing {} connection(s) left open",
                            local_port, client_senders.len()
                        );
                        break;
                    }
                    () = msg_tx.closed() => break,
                }
            }
            // Dropping the remaining senders makes their connection handlers close the streams.
            tracing::debug!("TCP server on port {} shut down", local_port);
        });

        Ok(Self {
            local_addr,
            send_tx,
            close_peer_tx,
            _phantom: std::marker::PhantomData,
        })
    }
}

/// Remove the sender of a closed connection handler, verifying ownership first.
///
/// If the peer reconnected and got a new `connection_id`, the stored id differs and
/// the new connection's sender stays in place.
fn remove_closed_connection(
    client_senders: &mut HashMap<SocketAddrV4, ServerConnection>,
    addr: SocketAddrV4,
    conn_id: u64,
    local_port: u16,
) {
    let should_remove = client_senders
        .get(&addr)
        .is_some_and(|connection| connection.connection_id == conn_id);
    if should_remove {
        tracing::debug!(
            "TCP server on port {}: cleaning up sender for {} (connection_id={})",
            local_port,
            addr,
            conn_id
        );
        client_senders.remove(&addr);
    } else {
        tracing::debug!(
            "TCP server on port {}: ignoring stale cleanup for {} (connection_id={}): newer connection exists",
            local_port,
            addr,
            conn_id
        );
    }
}

/// Handle a single TCP client connection (server-side).
///
/// Reads messages and forwards them to the runtime, while also
/// handling outgoing responses.
///
/// While more than [`REPLY_BACKLOG_LIMIT`] bytes of replies wait to be written,
/// the peer's requests are neither forwarded nor read, so a peer that does not
/// read its replies cannot make the server queue them without limit.
///
/// When `magic_cookies` is enabled:
/// - Each write is prepended with a Magic Cookie (`feat_req_someip_591`)
/// - Magic Cookies in received data are skipped (`feat_req_someip_586`)
///
/// When `offer_stopped` turns `true`, no service is offered on this connection any
/// more. A request then closes the connection instead of being forwarded: the server
/// could not route a response back over it, and closing lets the client reconnect
/// (`feat_req_someip_647`), e.g. to a re-offer on the same port.
///
/// On exit, sends `(peer_addr, connection_id)` to `cleanup_tx`. The server
/// event loop verifies the stored connection_id matches before removing the
/// sender entry, preventing Bug [3]: a stale cleanup wiping a newer connection.
async fn handle_tcp_connection<T: TcpStream>(
    mut stream: T,
    peer_addr: SocketAddrV4,
    local_port: u16,
    msg_tx: mpsc::Sender<ServerTcpMessage>,
    mut outgoing: ConnectionReceiver,
    cleanup_tx: mpsc::Sender<(SocketAddrV4, u64)>,
    connection_id: u64,
    magic_cookies: bool,
    offer_stopped: watch::Receiver<bool>,
) {
    let mut read_buffer = BytesMut::new();
    let mut read_buf = [0u8; 8192];

    'connection: loop {
        // Forward buffered requests, unless their replies are piling up unread
        while !outgoing.replies_backlogged() {
            match next_tcp_frame(&mut read_buffer) {
                TcpFrame::Message(message_data) => {
                    if *offer_stopped.borrow() {
                        tracing::debug!(
                            "Request from {} on server port {} after its services stopped offering, closing TCP connection",
                            peer_addr,
                            local_port
                        );
                        break 'connection;
                    }
                    // TODO: Weird to put the ids here, since the socket can be reused
                    let msg = ServerTcpMessage {
                        data: message_data.freeze(),
                        from: peer_addr,
                        local_port,
                    };
                    if msg_tx.send(msg).await.is_err() {
                        tracing::debug!("SomeIp closed, stopping TCP connection handler");
                        break;
                    }
                }
                TcpFrame::Incomplete => break,
                TcpFrame::InvalidLength(length) => {
                    tracing::warn!(
                        "Invalid SOME/IP length {} from {} on server port {}, closing TCP connection",
                        length,
                        peer_addr,
                        local_port
                    );
                    break 'connection;
                }
            }
        }

        tokio::select! {
            // Read from client
            result = stream.read(&mut read_buf), if !outgoing.replies_backlogged() => {
                match result {
                    Ok(0) => {
                        // Connection closed
                        tracing::debug!("TCP client {} disconnected from server port {}",
                            peer_addr, local_port);
                        break;
                    }
                    Ok(n) => {
                        if let Some(received) = read_buf.get(..n) {
                            read_buffer.extend_from_slice(received);
                        }

                    }
                    Err(e) => {
                        tracing::error!("TCP read error from {} on server port {}: {}",
                            peer_addr, local_port, e);
                        break;
                    }
                }
            }

            // Write responses and notifications to client, in the order they were sent
            data = outgoing.recv() => {
                let Some(data) = data else {
                    // Channel closed - runtime is shutting down
                    tracing::debug!("Response channel closed, closing TCP connection to {}", peer_addr);
                    break;
                };
                // Prepend Magic Cookie if enabled (feat_req_someip_591)
                if magic_cookies {
                    let cookie = magic_cookie_server();
                    if let Err(e) = outgoing.write(&mut stream, &cookie).await {
                        tracing::error!("TCP write error (magic cookie) to {} on server port {}: {}",
                            peer_addr, local_port, e);
                        break;
                    }
                }
                if let Err(e) = outgoing.write(&mut stream, &data).await {
                    tracing::error!("TCP write error to {} on server port {}: {}",
                        peer_addr, local_port, e);
                    break;
                }
            }
        }
    }

    // Request cleanup via channel — event loop verifies connection_id before removing,
    // preventing a stale cleanup from wiping a newer connection's sender (Bug [3]).
    let _ = cleanup_tx.send((peer_addr, connection_id)).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::MessageType;

    /// Build a SOME/IP request header carrying `length` in its Length field.
    fn header_with_length(length: u32) -> Vec<u8> {
        let mut header = vec![0x12, 0x34, 0x00, 0x01];
        header.extend_from_slice(&length.to_be_bytes());
        header.extend_from_slice(&[0x00, 0x01, 0x00, 0x01, 0x01, 0x01, 0x00, 0x00]);
        header
    }

    /// Build a well-formed SOME/IP message with `payload`.
    fn message(payload: &[u8]) -> Vec<u8> {
        let length = u32::try_from(payload.len())
            .map_or(u32::MAX, |len| len.saturating_add(MIN_SOMEIP_LENGTH));
        let mut message = header_with_length(length);
        message.extend_from_slice(payload);
        message
    }

    fn frame(bytes: &[u8]) -> TcpFrame {
        TcpFrame::Message(BytesMut::from(bytes))
    }

    #[test_log::test]
    fn back_to_back_messages_are_framed_individually() {
        let first = message(b"first");
        let second = message(b"");
        let mut buffer = BytesMut::from([first.as_slice(), second.as_slice()].concat().as_slice());

        assert_eq!(next_tcp_frame(&mut buffer), frame(&first));
        assert_eq!(next_tcp_frame(&mut buffer), frame(&second));
        assert_eq!(next_tcp_frame(&mut buffer), TcpFrame::Incomplete);
        assert!(buffer.is_empty());
    }

    #[test_log::test]
    fn message_split_across_reads_waits_for_payload() {
        let whole = message(b"payload");
        let (header, payload) = whole.split_at(Header::SIZE);
        let mut buffer = BytesMut::from(header);

        assert_eq!(next_tcp_frame(&mut buffer), TcpFrame::Incomplete);
        assert_eq!(
            buffer.len(),
            Header::SIZE,
            "partial message must stay buffered"
        );

        buffer.extend_from_slice(payload);
        assert_eq!(next_tcp_frame(&mut buffer), frame(&whole));
    }

    #[test_log::test]
    fn partial_header_waits_for_more_bytes() {
        let whole = message(b"");
        let (head, tail) = whole.split_at(Header::SIZE - 1);
        let mut buffer = BytesMut::from(head);

        assert_eq!(next_tcp_frame(&mut buffer), TcpFrame::Incomplete);

        buffer.extend_from_slice(tail);
        assert_eq!(next_tcp_frame(&mut buffer), frame(&whole));
    }

    #[test_log::test]
    fn length_eight_is_a_header_only_message() {
        let header = header_with_length(8);
        let mut buffer = BytesMut::from(header.as_slice());

        assert_eq!(next_tcp_frame(&mut buffer), frame(&header));
    }

    #[test_log::test]
    fn length_below_eight_is_rejected() {
        for length in 0..MIN_SOMEIP_LENGTH {
            let trailing = message(b"next");
            let mut buffer =
                BytesMut::from([header_with_length(length), trailing].concat().as_slice());

            assert_eq!(
                next_tcp_frame(&mut buffer),
                TcpFrame::InvalidLength(length),
                "Length {length} would cut the 16-byte header short"
            );
        }
    }

    #[test_log::test]
    fn magic_cookie_with_length_below_eight_is_rejected() {
        let mut cookie = magic_cookie_client();
        cookie[4..8].copy_from_slice(&0u32.to_be_bytes());
        let mut buffer = BytesMut::from(cookie.as_slice());

        assert_eq!(next_tcp_frame(&mut buffer), TcpFrame::InvalidLength(0));
    }

    #[test_log::test]
    fn magic_cookie_followed_by_partial_message_keeps_partial_bytes() {
        let whole = message(b"after cookie");
        let (head, tail) = whole.split_at(Header::SIZE + 3);
        let mut buffer = BytesMut::from(magic_cookie_server().as_slice());
        buffer.extend_from_slice(head);

        assert_eq!(next_tcp_frame(&mut buffer), TcpFrame::Incomplete);
        assert_eq!(buffer.as_ref(), head, "only the cookie is consumed");

        buffer.extend_from_slice(tail);
        assert_eq!(next_tcp_frame(&mut buffer), frame(&whole));
    }

    /// Largest Length accepted: a whole message of 10 MiB (header and payload).
    const LARGEST_ACCEPTED_LENGTH: u32 = 10 * 1024 * 1024 - 8;

    #[test_log::test]
    fn largest_accepted_length_waits_without_consuming() {
        let header = header_with_length(LARGEST_ACCEPTED_LENGTH);
        let mut buffer = BytesMut::from(header.as_slice());

        assert_eq!(next_tcp_frame(&mut buffer), TcpFrame::Incomplete);
        assert_eq!(buffer.as_ref(), header.as_slice());
    }

    #[test_log::test]
    fn length_above_maximum_message_size_is_rejected() {
        for length in [LARGEST_ACCEPTED_LENGTH + 1, u32::MAX] {
            let mut buffer = BytesMut::from(header_with_length(length).as_slice());

            assert_eq!(
                next_tcp_frame(&mut buffer),
                TcpFrame::InvalidLength(length),
                "Length {length} announces more than the receive buffer may hold"
            );
        }
    }

    /// Messages flooded to the stalled peer: many more than the kernel socket
    /// buffers, the per-connection queue and the server's send queue hold.
    const FLOOD_MESSAGES: u32 = 500;
    const FLOOD_MESSAGE_SIZE: usize = 60_000;
    /// Generous bound for operations that must not wait on the stalled peer.
    const NOT_BLOCKED: Duration = Duration::from_secs(5);

    async fn within<F: Future>(what: &str, future: F) -> io::Result<F::Output> {
        tokio::time::timeout(NOT_BLOCKED, future)
            .await
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("{what} did not complete within {NOT_BLOCKED:?}"),
                )
            })
    }

    async fn send(
        server: &TcpServer<tokio::net::TcpStream>,
        what: &str,
        msg: TcpSendMessage,
    ) -> io::Result<()> {
        within(what, server.send_tx.send(msg))
            .await?
            .map_err(|_| io::Error::other("TCP server stopped"))
    }

    /// Connect to `server` and wait until it has registered the connection:
    /// a request is forwarded only by a registered connection's handler.
    async fn connect_registered(
        socket: tokio::net::TcpSocket,
        server: SocketAddrV4,
        requests: &mut mpsc::Receiver<ServerTcpMessage>,
    ) -> io::Result<(tokio::net::TcpStream, SocketAddrV4)> {
        let mut stream = socket.connect(server.into()).await?;
        let local = TcpStream::local_addr(&stream)?;
        stream.write_all(&message(b"hello")).await?;
        let request = within("request forwarding", requests.recv())
            .await?
            .ok_or_else(|| io::Error::other("TCP server stopped"))?;
        assert_eq!(request.from, local);
        Ok((stream, local))
    }

    /// A SOME/IP message of `size` bytes whose payload starts with `seq`.
    fn numbered_message(message_type: MessageType, seq: u32, size: usize) -> Bytes {
        let length = u32::try_from(size - 8).unwrap_or(u32::MAX);
        let mut data = vec![0x12, 0x34, 0x80, 0x01];
        data.extend_from_slice(&length.to_be_bytes());
        data.extend_from_slice(&[0x00, 0x01, 0x00, 0x01, 0x01, 0x01, message_type as u8, 0x00]);
        data.extend_from_slice(&seq.to_be_bytes());
        data.resize(size, 0);
        data.into()
    }

    fn flood_message(seq: u32) -> Bytes {
        numbered_message(MessageType::Notification, seq, FLOOD_MESSAGE_SIZE)
    }

    /// Read one SOME/IP message, returning its message type and number.
    async fn read_numbered(stream: &mut tokio::net::TcpStream) -> io::Result<(u8, u32)> {
        let mut header = [0u8; Header::SIZE];
        tokio::io::AsyncReadExt::read_exact(stream, &mut header).await?;
        let length = parse_someip_length(&header).unwrap_or(8) as usize;
        let mut rest = vec![0u8; length.saturating_sub(8)];
        tokio::io::AsyncReadExt::read_exact(stream, &mut rest).await?;
        let seq = rest.first_chunk().map_or(0, |seq| u32::from_be_bytes(*seq));
        Ok((header.get(14).copied().unwrap_or_default(), seq))
    }

    /// Send `FLOOD_MESSAGES` numbered notifications to a peer that does not
    /// read. The whole flood must complete within `NOT_BLOCKED` although the
    /// peer's buffers fill up: once the peer counts as stalled, its messages
    /// are dropped without waiting, so the stall costs the sender one
    /// `STALLED_CONNECTION_TIMEOUT`, not one per message.
    /// Returns how many sends reported an error (a dropped message).
    async fn flood<Fut>(mut send: impl FnMut(Bytes) -> Fut) -> io::Result<u32>
    where
        Fut: Future<Output = io::Result<()>>,
    {
        within("flood to the stalled peer", async {
            let mut failed = 0;
            for seq in 0..FLOOD_MESSAGES {
                if send(flood_message(seq)).await.is_err() {
                    failed += 1;
                }
            }
            failed
        })
        .await
    }

    /// Read messages from `stream` until a notification numbered
    /// `FLOOD_MESSAGES` or later (sent after the reader resumed) arrived and,
    /// if `responses` > 0, that many responses. Notifications may be missing,
    /// but never reordered, duplicated or cut.
    async fn read_until_resumed(
        mut stream: tokio::net::TcpStream,
        mut responses: u32,
    ) -> io::Result<()> {
        let mut previous = None;
        let mut resumed = false;
        while !resumed || responses > 0 {
            let (message_type, seq) = read_numbered(&mut stream).await?;
            if message_type == MessageType::Response as u8 {
                responses = responses.saturating_sub(1);
                continue;
            }
            assert!(
                previous.is_none_or(|previous| seq > previous),
                "message {seq} after {previous:?}: reordered or duplicated"
            );
            resumed |= seq >= FLOOD_MESSAGES;
            previous = Some(seq);
        }
        Ok(())
    }

    /// Let the stalled peer read again and keep sending until a message sent
    /// after that reaches it (and `responses` responses did): the connection
    /// must survive the stall.
    async fn resume<Fut>(
        stalled: tokio::net::TcpStream,
        responses: u32,
        mut send: impl FnMut(Bytes) -> Fut,
    ) -> io::Result<()>
    where
        Fut: Future<Output = io::Result<()>>,
    {
        let mut reader = tokio::spawn(read_until_resumed(stalled, responses));
        let mut seq = FLOOD_MESSAGES;
        within("delivery after the stalled peer reads again", async {
            loop {
                tokio::select! {
                    read = &mut reader => return read.map_err(io::Error::other)?,
                    () = tokio::time::sleep(Duration::from_millis(20)) => {
                        // May still be dropped until the writer gets going again.
                        let _ = within("send after resume", send(flood_message(seq))).await?;
                        seq += 1;
                    }
                }
            }
        })
        .await?
    }

    /// A peer that stops reading its socket (e.g. an ECU that lost power
    /// without sending FIN, or a client whose runtime is blocked for a while)
    /// must not stall the server's send path: sends for it complete and other
    /// connections keep being served. Its connection stays open, so delivery
    /// resumes once it reads again.
    #[test_log::test(tokio::test)]
    async fn stalled_peer_does_not_block_other_connections() -> io::Result<()> {
        let listener =
            tokio::net::TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).await?;
        let (requests_tx, mut requests) = mpsc::channel(8);
        let server = TcpServer::<tokio::net::TcpStream>::spawn(listener, requests_tx, false, None)?;

        let stalled_socket = tokio::net::TcpSocket::new_v4()?;
        stalled_socket.set_recv_buffer_size(4096)?;
        let (stalled, stalled_addr) =
            connect_registered(stalled_socket, server.local_addr, &mut requests).await?;
        let (mut healthy, healthy_addr) = connect_registered(
            tokio::net::TcpSocket::new_v4()?,
            server.local_addr,
            &mut requests,
        )
        .await?;
        let server = &server;
        let send_to_stalled = move |data| async move {
            let msg = TcpSendMessage {
                data,
                to: stalled_addr,
            };
            server
                .send_tx
                .send(msg)
                .await
                .map_err(|_| io::Error::other("TCP server stopped"))
        };

        flood(send_to_stalled).await?;

        let response = message(b"response");
        let msg = TcpSendMessage {
            data: Bytes::from(response.clone()),
            to: healthy_addr,
        };
        send(server, "send to the healthy peer", msg).await?;
        let mut received = vec![0u8; response.len()];
        within(
            "response to the healthy peer",
            tokio::io::AsyncReadExt::read_exact(&mut healthy, &mut received),
        )
        .await??;
        assert_eq!(received, response);

        // A response must reach the stalled peer once it reads again: only
        // notifications may be dropped, a lost response would leave a call
        // waiting forever.
        let msg = TcpSendMessage {
            data: numbered_message(MessageType::Response, 0, 64),
            to: stalled_addr,
        };
        send(server, "response to the stalled peer", msg).await?;

        resume(stalled, 1, send_to_stalled).await
    }

    /// Messages reach a peer in the order the runtime sent them, whatever
    /// their type: a response sent after notifications must not overtake them
    /// (a client may rely on having the notification once the call returns).
    #[test_log::test(tokio::test)]
    async fn response_does_not_overtake_earlier_notifications() -> io::Result<()> {
        let listener =
            tokio::net::TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).await?;
        let (requests_tx, mut requests) = mpsc::channel(8);
        let server = TcpServer::<tokio::net::TcpStream>::spawn(listener, requests_tx, false, None)?;
        let (mut peer, peer_addr) = connect_registered(
            tokio::net::TcpSocket::new_v4()?,
            server.local_addr,
            &mut requests,
        )
        .await?;

        let mut sent = Vec::new();
        for seq in 0..6 {
            let msg = TcpSendMessage {
                data: flood_message(seq),
                to: peer_addr,
            };
            send(&server, "notification", msg).await?;
            sent.push((MessageType::Notification as u8, seq));
        }
        let msg = TcpSendMessage {
            data: numbered_message(MessageType::Response, 100, 64),
            to: peer_addr,
        };
        send(&server, "response", msg).await?;
        sent.push((MessageType::Response as u8, 100));

        let mut received = Vec::new();
        for _ in 0..sent.len() {
            received.push(within("message", read_numbered(&mut peer)).await??);
        }
        assert_eq!(received, sent);
        Ok(())
    }

    /// A peer that pipelines requests but does not read the replies cannot
    /// make the server queue replies without limit: past a bounded backlog the
    /// server stops taking its requests, and goes on once it reads again.
    #[test_log::test(tokio::test)]
    async fn unread_replies_pause_request_intake() -> io::Result<()> {
        const REQUESTS: u32 = 4000;
        const REPLY_SIZE: usize = 16 * 1024;
        let listener =
            tokio::net::TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).await?;
        let (requests_tx, mut requests) = mpsc::channel(8);
        let server = TcpServer::<tokio::net::TcpStream>::spawn(listener, requests_tx, false, None)?;
        let peer_socket = tokio::net::TcpSocket::new_v4()?;
        peer_socket.set_recv_buffer_size(4096)?;
        let (mut peer, _) =
            connect_registered(peer_socket, server.local_addr, &mut requests).await?;

        // Answer every request the server forwards, like a service would.
        let answered = Arc::new(AtomicU64::new(0));
        let driver = {
            let answered = Arc::clone(&answered);
            let send_tx = server.send_tx.clone();
            tokio::spawn(async move {
                while let Some(request) = requests.recv().await {
                    let seq =
                        u32::try_from(answered.fetch_add(1, Ordering::Relaxed)).unwrap_or(u32::MAX);
                    let msg = TcpSendMessage {
                        data: numbered_message(MessageType::Response, seq, REPLY_SIZE),
                        to: request.from,
                    };
                    if send_tx.send(msg).await.is_err() {
                        break;
                    }
                }
            })
        };

        let pipelined: Vec<u8> = (0..REQUESTS).flat_map(|_| message(b"")).collect();
        within("pipelining requests", peer.write_all(&pipelined)).await??;
        tokio::time::sleep(Duration::from_secs(2)).await;
        let answered_unread = answered.load(Ordering::Relaxed);
        assert!(
            answered_unread < 1000,
            "{answered_unread} requests taken from a peer that reads none of the replies"
        );

        for expected in 0..REQUESTS {
            let (message_type, seq) = within("reply", read_numbered(&mut peer)).await??;
            assert_eq!((message_type, seq), (MessageType::Response as u8, expected));
        }
        driver.abort();
        Ok(())
    }

    /// A response queued just before the server stops offering (e.g. a StopOffer
    /// right after replying) is still written; otherwise the peer's call would
    /// wait forever. Closing the connection is left to the peer
    /// (`feat_req_someip_680`), so the peer reads just the response.
    #[test_log::test(tokio::test)]
    async fn reply_queued_before_shutdown_is_delivered() -> io::Result<()> {
        for run in 0..50 {
            let listener =
                tokio::net::TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).await?;
            let (requests_tx, mut requests) = mpsc::channel(8);
            let server =
                TcpServer::<tokio::net::TcpStream>::spawn(listener, requests_tx, false, None)?;
            let (mut peer, peer_addr) = connect_registered(
                tokio::net::TcpSocket::new_v4()?,
                server.local_addr,
                &mut requests,
            )
            .await?;

            let msg = TcpSendMessage {
                data: numbered_message(MessageType::Response, run, 64),
                to: peer_addr,
            };
            send(&server, "response", msg).await?;
            drop(server);

            let expected = numbered_message(MessageType::Response, run, 64);
            let mut received = vec![0u8; expected.len()];
            within(
                "response",
                tokio::io::AsyncReadExt::read_exact(&mut peer, &mut received),
            )
            .await??;
            assert_eq!(
                received, expected,
                "run {run}: response lost when the server shut down"
            );
        }
        Ok(())
    }

    /// A burst far larger than the per-connection queue reaches a peer that
    /// keeps reading completely and in order: only a stalled peer loses messages.
    #[test_log::test(tokio::test)]
    async fn burst_to_reading_peer_is_delivered_completely() -> io::Result<()> {
        const BURST: u32 = 300;
        let listener =
            tokio::net::TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).await?;
        let (requests_tx, mut requests) = mpsc::channel(8);
        let server = TcpServer::<tokio::net::TcpStream>::spawn(listener, requests_tx, false, None)?;
        let (mut peer, peer_addr) = connect_registered(
            tokio::net::TcpSocket::new_v4()?,
            server.local_addr,
            &mut requests,
        )
        .await?;

        let reader = tokio::spawn(async move {
            for expected in 0..BURST {
                let (_, seq) = read_numbered(&mut peer).await?;
                assert_eq!(seq, expected, "burst message lost or reordered");
            }
            io::Result::Ok(())
        });
        for seq in 0..BURST {
            let msg = TcpSendMessage {
                data: flood_message(seq),
                to: peer_addr,
            };
            send(&server, "burst send", msg).await?;
        }
        within("burst delivery", reader)
            .await?
            .map_err(io::Error::other)?
    }

    /// A server that stops reading must not block the client's sends (the
    /// runtime's event loop awaits them), a dropped request must be reported
    /// to the sender, and the connection keeps working once the server reads
    /// again.
    #[test_log::test(tokio::test)]
    async fn stalled_server_does_not_block_client_sends() -> io::Result<()> {
        let socket = tokio::net::TcpSocket::new_v4()?;
        socket.set_recv_buffer_size(4096)?;
        socket.bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0).into())?;
        let listener = socket.listen(8)?;
        let target = TcpListener::local_addr(&listener)?;
        let (msg_tx, _msg_rx) = mpsc::channel(8);
        let (cleanup_tx, _cleanup_rx) = mpsc::channel(8);
        let pool = TcpConnectionPool::<tokio::net::TcpStream>::new(msg_tx, cleanup_tx, false, None);
        within(
            "connect",
            pool.ensure_connected(target, 0, Ipv4Addr::UNSPECIFIED, PortSpec::Any),
        )
        .await??;
        let (stalled, _) = within("accept", listener.accept()).await??;
        let pool = &pool;
        let send_to_stalled = move |data| pool.send(target, data);

        let dropped = flood(send_to_stalled).await?;
        assert!(dropped > 0, "dropped requests must be reported as errors");
        resume(stalled, 0, send_to_stalled).await
    }

    /// A peer that keeps reading but needs longer than
    /// `STALLED_CONNECTION_TIMEOUT` to take one message (a large message or a
    /// slow link) is not stalled: none of its messages are dropped.
    #[test_log::test(tokio::test)]
    async fn slow_but_reading_peer_loses_nothing() -> io::Result<()> {
        const MESSAGES: u8 = 3;
        let (sender, mut outgoing) = connection_queue(1);
        let writer = tokio::spawn(async move {
            let mut received = Vec::new();
            while let Some(message) = outgoing.recv().await {
                // The socket accepts the message bit by bit over 1.3 s.
                for _ in 0..13 {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    outgoing.progress.written.fetch_add(1, Ordering::Relaxed);
                }
                received.extend_from_slice(&message);
            }
            received
        });

        let peer = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 1);
        for seq in 0..MESSAGES {
            let queued = sender.send(Bytes::from(vec![seq]), peer).await;
            assert!(queued.is_ok(), "connection closed");
        }
        drop(sender);

        let received = writer.await.map_err(io::Error::other)?;
        assert_eq!(received, (0..MESSAGES).collect::<Vec<_>>());
        Ok(())
    }

    /// Counts the WARN events emitted on the current thread while it is the
    /// thread's default subscriber.
    struct WarningCounter(Arc<std::sync::atomic::AtomicUsize>);

    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for WarningCounter {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _: tracing_subscriber::layer::Context<'_, S>,
        ) {
            if *event.metadata().level() == tracing::Level::WARN {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// Once a peer counts as stalled, its messages are dropped without
    /// waiting. The stall is reported once when it starts and once when the
    /// writer gets bytes out again, not once per dropped message: a dead peer
    /// would otherwise flood the log.
    #[tokio::test(start_paused = true)]
    async fn stalled_peer_is_reported_once_and_dropped_without_waiting() {
        use tracing_subscriber::layer::SubscriberExt as _;
        let warnings = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = WarningCounter(Arc::clone(&warnings));
        let _log = tracing::subscriber::set_default(tracing_subscriber::registry().with(counter));
        let warned = || warnings.load(Ordering::Relaxed);
        let peer = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 1);
        let message = |seq: u8| Bytes::from(vec![seq]);
        let (sender, mut outgoing) = connection_queue(1);
        assert!(
            sender.send(message(0), peer).await.is_ok(),
            "connection closed"
        );

        // No byte gets written: the peer counts as stalled after the timeout...
        // (bounded: a sender that never gives up must fail, not hang the test)
        let start = tokio::time::Instant::now();
        let dropped =
            tokio::time::timeout(Duration::from_secs(5), sender.send(message(1), peer)).await;
        assert!(
            matches!(dropped, Ok(Err(SendFailure::Dropped))),
            "message 1 not dropped"
        );
        assert!(start.elapsed() >= STALLED_CONNECTION_TIMEOUT);
        assert_eq!(warned(), 1, "start of the stall not reported once");

        // ...and from then on its messages are dropped at once.
        let start = tokio::time::Instant::now();
        let dropped = sender.send(message(2), peer).await;
        assert!(
            matches!(dropped, Err(SendFailure::Dropped)),
            "message 2 not dropped"
        );
        assert_eq!(start.elapsed(), Duration::ZERO, "waited for a stalled peer");
        assert_eq!(warned(), 1, "reported again while still stalled");

        // The writer gets part of message 0 out: the peer reads again, and the
        // next message waits for the writer to take message 0. Every read from
        // the queue is bounded: a message that never reaches it must fail the
        // test, not park it forever.
        async fn take(
            outgoing: &mut ConnectionReceiver,
        ) -> Result<Option<Bytes>, tokio::time::error::Elapsed> {
            tokio::time::timeout(Duration::from_secs(5), outgoing.recv()).await
        }
        outgoing.progress.written.fetch_add(1, Ordering::Relaxed);
        let (queued, taken) = tokio::join!(sender.send(message(3), peer), take(&mut outgoing));
        assert!(
            queued.is_ok(),
            "message 3 not queued after the peer read again"
        );
        assert_eq!(warned(), 2, "end of the stall not reported once");
        drop(sender);

        let rest = [take(&mut outgoing).await, take(&mut outgoing).await];
        assert_eq!(taken, Ok(Some(message(0))));
        assert_eq!(rest, [Ok(Some(message(3))), Ok(None)]);
    }

    /// A peer that reads steadily but far slower than the server sends
    /// (16 KiB every 20 ms) keeps receiving every notification: the server
    /// waits for it instead of counting it as stalled, although the kernel
    /// reports free send-buffer space to a blocked writer only in large steps.
    /// The reader stops once nothing arrived for `NOT_BLOCKED`, so a lost
    /// notification fails the test in seconds instead of hanging it.
    #[cfg(target_os = "linux")]
    #[test_log::test(tokio::test)]
    async fn slow_steady_reader_receives_every_notification() -> io::Result<()> {
        const MESSAGES: u32 = 120;
        let listener =
            tokio::net::TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).await?;
        let (requests_tx, mut requests) = mpsc::channel(8);
        let server = TcpServer::<tokio::net::TcpStream>::spawn(listener, requests_tx, false, None)?;
        let (mut peer, peer_addr) = connect_registered(
            tokio::net::TcpSocket::new_v4()?,
            server.local_addr,
            &mut requests,
        )
        .await?;

        let reader = tokio::spawn(async move {
            let mut buffer = BytesMut::new();
            let mut chunk = vec![0u8; 16 * 1024];
            let mut received = Vec::new();
            while received.last() != Some(&(MESSAGES - 1)) {
                let Ok(read) = tokio::time::timeout(NOT_BLOCKED, peer.read(&mut chunk)).await
                else {
                    break;
                };
                let n = read?;
                if n == 0 {
                    break;
                }
                buffer.extend_from_slice(chunk.get(..n).unwrap_or_default());
                while let TcpFrame::Message(frame) = next_tcp_frame(&mut buffer) {
                    let seq = frame
                        .get(Header::SIZE..)
                        .and_then(|payload| payload.first_chunk());
                    received.push(seq.map_or(u32::MAX, |seq| u32::from_be_bytes(*seq)));
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            io::Result::Ok(received)
        });
        for seq in 0..MESSAGES {
            let msg = TcpSendMessage {
                data: flood_message(seq),
                to: peer_addr,
            };
            server
                .send_tx
                .send(msg)
                .await
                .map_err(|_| io::Error::other("TCP server stopped"))?;
        }

        let received = tokio::time::timeout(Duration::from_secs(30), reader)
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "notifications missing"))?
            .map_err(io::Error::other)??;
        assert_eq!(received, (0..MESSAGES).collect::<Vec<_>>());
        Ok(())
    }

    type Senders = HashMap<SocketAddrV4, ServerConnection>;

    fn peer() -> SocketAddrV4 {
        SocketAddrV4::new(Ipv4Addr::new(192, 168, 0, 2), 40_000)
    }

    fn senders_with(addr: SocketAddrV4, connection_id: u64) -> (Senders, ConnectionReceiver) {
        let (sender, outgoing) = connection_queue(1);
        let connection = ServerConnection {
            sender,
            connection_id,
        };
        (HashMap::from([(addr, connection)]), outgoing)
    }

    #[test_log::test]
    fn cleanup_of_current_connection_removes_its_sender() {
        let (mut senders, _rx) = senders_with(peer(), 7);

        remove_closed_connection(&mut senders, peer(), 7, 30_509);

        assert!(senders.is_empty());
    }

    #[test_log::test]
    fn stale_cleanup_keeps_newer_connection_sender() {
        let (mut senders, _rx) = senders_with(peer(), 8);

        remove_closed_connection(&mut senders, peer(), 7, 30_509);

        assert_eq!(
            senders
                .get(&peer())
                .map(|connection| connection.connection_id),
            Some(8),
            "a closed older connection must not remove the reconnected peer's sender (Bug [3])"
        );
    }
}
