//! Recv-thread state owned by `InternalWorldServer` (step 4-D).
//!
//! Bundles the recv-thread-exclusive fields that previously lived directly
//! on `InternalWorldServer`. Step 4-E moves this struct out from under
//! `Arc<Mutex<InternalWorldServer>>` into `RecvHandle<E>` directly (and adds
//! `recv_user_connections` + `recv_io` once the symmetric `SendState`
//! extraction lifts the matching pieces out of `InternalWorldServer`).

use std::{
    collections::{HashMap, HashSet},
    net::SocketAddr,
    sync::Arc,
};

use log::warn;

use naia_shared::{
    handshake::HandshakeHeader, malformed_drop_warn, BitReader, DisconnectReason, OwnedBitReader,
    PacketType, Serde, SerdeErr, StandardHeader, Tick, Timer,
};

use crate::{
    connection::{io::RecvIo, RecvConnection},
    error::NaiaServerError,
    events::{TickEvents, WorldEvents},
    handshake::HandshakeManager,
    server::ServerShared,
    user::UserKey,
};

/// Bundles the recv-thread-exclusive `InternalWorldServer` fields (step 4-D).
pub struct RecvState<E: Copy + Eq + std::hash::Hash + Send + Sync> {
    /// Periodic outer-loop tick that drives `handle_disconnects`.
    pub(crate) timeout_timer: Timer,

    /// Addresses that delivered at least one Data packet during the
    /// current recv cycle — drives `process_all_packets`'s per-address
    /// loop.
    pub(crate) addrs_with_new_packets: HashSet<SocketAddr>,

    /// Addresses that delivered at least ONE packet of ANY type during
    /// the current recv cycle (step 4-F.naia.c.2b). Superset of
    /// `addrs_with_new_packets`. Consumed by `SendState::process_recv_packets`
    /// for the per-address `drain_acks` + `process_received_commands`
    /// sweep that used to run inline at the tail of the recv loop.
    pub(crate) received_addresses: HashSet<SocketAddr>,
    /// Users flagged for disconnection in this recv cycle (timeout,
    /// manual disconnect, peer disconnect). Drained by the coordinator's
    /// disconnect handler.
    pub(crate) outstanding_disconnects: Vec<(UserKey, DisconnectReason)>,

    /// World events accumulated during this recv cycle. The coordinator
    /// drains via `take_world_events()` before kicking the next sim step.
    pub(crate) incoming_world_events: WorldEvents<E>,
    /// Tick events fired by `recv_server_tick`. Drained by
    /// `take_tick_events()` (which moves into the `ReceiveOutput`
    /// `pending_ticks` list).
    pub(crate) incoming_tick_events: TickEvents,

    /// Shared `Arc<ServerShared<E>>` — gives the recv path lock-free
    /// access to init-only config + the `connection_shared` map (for
    /// observing coordinator-initiated disconnect signals).
    pub(crate) shared: Arc<ServerShared<E>>,

    /// Per-address map of recv-side connection halves.
    ///
    /// Populated by `InternalWorldServer::into_pipeline_states()` when the
    /// pipeline coordinator takes ownership; empty in serial mode
    /// (where `InternalWorldServer::user_connections` holds the full
    /// `Connection` wrappers). Once the recv thread runs against
    /// `RecvState` directly (step 4-F), this map replaces
    /// `InternalWorldServer::user_connections` for recv-path lookups.
    pub recv_user_connections: HashMap<SocketAddr, RecvConnection>,

    /// Receive half of the transport (step 4-E.2a). Owned here so the
    /// recv thread has exclusive mutable access without locking.
    pub(crate) recv_io: RecvIo,

    /// Data packets buffered by the recv path for later coordinator-side
    /// decode (step 4-E.2e). Each tuple is `(addr, client_tick,
    /// owned_reader)` where the reader's internal state has already
    /// advanced past the `StandardHeader` and the `Tick` field — the
    /// decoder starts at the message/world section directly.
    ///
    /// The recv thread reads `StandardHeader` + the client tick, calls
    /// `RecvConnection::process_incoming_header` (so the ACK snapshot
    /// publishes immediately on the cross-half atomic), then snapshots
    /// the in-flight `BitReader` into an `OwnedBitReader` and pushes
    /// here. In serial mode the queue drains inline at the tail of
    /// `InternalWorldServer::receive_all_packets`; in pipeline mode the
    /// coordinator drains via `SendHandle::process_recv_packets` (4-E.2f).
    pub(crate) pending_data_packets: Vec<(SocketAddr, Tick, OwnedBitReader)>,
}

impl<E: Copy + Eq + std::hash::Hash + Send + Sync> RecvState<E> {
    /// Construct a new `RecvState` with default timers seeded from the
    /// shared `ServerShared<E>` server-config Arc.
    pub fn new(shared: Arc<ServerShared<E>>, recv_io: RecvIo) -> Self {
        let disconnect_timeout = shared
            .server_config
            .connection
            .disconnection_timeout_duration;
        Self {
            timeout_timer: Timer::new(disconnect_timeout),
            addrs_with_new_packets: HashSet::new(),
            received_addresses: HashSet::new(),
            outstanding_disconnects: Vec::new(),
            incoming_world_events: WorldEvents::new(),
            incoming_tick_events: TickEvents::new(),
            shared,
            recv_user_connections: HashMap::new(),
            recv_io,
            pending_data_packets: Vec::new(),
        }
    }
}

impl<E: Copy + Eq + std::hash::Hash + Send + Sync> RecvState<E> {
    /// Awaitable readiness of the recv transport, if event-driven (see
    /// [`crate::transport::PacketReceiver::readiness`]).
    #[must_use]
    pub fn readiness(&self) -> Option<crate::transport::PacketReadiness> {
        self.recv_io.readiness()
    }

    /// Recv-only socket-read loop (step 4-F.naia.c.2b).
    ///
    /// Body of `InternalWorldServer::receive_all_packets`'s recv-side work,
    /// hoisted onto `RecvState` so `RecvHandle::receive` can drive it
    /// directly on the recv thread. Touches ONLY `self.*` fields
    /// (`recv_user_connections`, `recv_io`, `pending_data_packets`,
    /// `received_addresses`, `addrs_with_new_packets`, the disconnect
    /// queue, `incoming_world_events`) and `self.shared` (for the
    /// outbound-packet / handshake ferry queues + `time_manager` read).
    /// Specifically does NOT touch `SendState` — every cross-half hop
    /// goes through a queue on `ServerShared`.
    ///
    /// In serial mode `InternalWorldServer::receive_all_packets` calls this and
    /// then runs the coordination-stage `drain_pending_handshakes` +
    /// `SendState::process_recv_packets` post-passes; in pipeline mode
    /// `RecvHandle::receive` calls this and drains the
    /// `received_addresses` + `pending_data_packets` fields into the
    /// returned `ReceiveOutput` for the coordinator to feed into
    /// `SendHandle::process_recv_packets`.
    pub fn receive(&mut self) {
        // Tick the recv-side bandwidth monitor.
        self.recv_io.tick_bandwidth_monitor();

        // 4-F.naia.c.2b: per-packet `send_conn.drain_acks(&mut [])` calls
        // (Heartbeat / Ping / Pong) no longer fire here — RecvHandle must
        // be send-side-free. The consolidating per-address `drain_acks`
        // runs once in `SendState::process_recv_packets` over
        // `self.received_addresses`. See `SendState::process_recv_packets`
        // for the rationale.
        loop {
            match self.recv_io.recv_reader() {
                Ok(Some((address, owned_reader))) => {
                    let mut reader = owned_reader.borrow();

                    let Ok(header) = StandardHeader::de(&mut reader) else {
                        // Received a malformed packet
                        // TODO: increase suspicion against packet sender
                        // [transport-04]: dropped; Debug warns, Prod is silent.
                        malformed_drop_warn(
                            "Server Error: cannot read malformed packet".to_string(),
                        );
                        continue;
                    };

                    self.received_addresses.insert(address);

                    match header.packet_type {
                        PacketType::Data => {
                            self.addrs_with_new_packets.insert(address);
                            if self
                                .read_data_packet(&address, &header, &mut reader)
                                .is_err()
                            {
                                // [transport-04]: undecodable data bytes are
                                // dropped; Debug warns, Prod is silent.
                                malformed_drop_warn(
                                    "Server Error: cannot read malformed packet".to_string(),
                                );
                            }
                        }
                        PacketType::Heartbeat => {
                            if let Some(recv_conn) = self.recv_user_connections.get_mut(&address) {
                                recv_conn.process_incoming_header(&header);
                            }
                        }
                        PacketType::Ping => {
                            // 4-F.naia.c.1: queue the pong response on
                            // `pending_outbound_packets`; the send thread
                            // flushes it at the top of `send_all_packets`.
                            let Ok(response) =
                                self.shared.time_manager.read().process_ping(&mut reader)
                            else {
                                // common-02 + [transport-04]: undecodable ping
                                // bytes are dropped, never fatal; Debug warns,
                                // Prod is silent. No pong is owed for a
                                // ping_index never decoded.
                                malformed_drop_warn(
                                    "Server Error: cannot read ping index".to_string(),
                                );
                                continue;
                            };
                            self.shared
                                .pending_outbound_packets
                                .lock()
                                .push((address, response.to_packet()));

                            if let Some(recv_conn) = self.recv_user_connections.get_mut(&address) {
                                recv_conn.process_incoming_header(&header);
                            }
                        }
                        PacketType::Pong => {
                            if let Some(recv_conn) = self.recv_user_connections.get_mut(&address) {
                                recv_conn.process_incoming_header(&header);
                                let tm = self.shared.time_manager.read();
                                recv_conn.ping_manager.process_pong(&tm, &mut reader);
                                // 4-F.naia.h: mirror the recv-side RTT EMA into
                                // `ConnectionShared::rtt_avg_ms` so the send half
                                // (Iris Phase 3B in `SendState::send_all_packets`)
                                // can read RTT without touching `recv_user_connections`.
                                recv_conn
                                    .shared
                                    .set_rtt_avg_ms(recv_conn.ping_manager.rtt_average);
                            }
                        }
                        PacketType::Handshake => {
                            // [transport-04]: undecodable handshake bytes are
                            // dropped (Debug warns, Prod is silent); a
                            // decodable-but-unexpected variant keeps its
                            // unconditional warn as a state-machine diagnostic
                            // outside the malformed remit.
                            let Ok(handshake_header) = HandshakeHeader::de(&mut reader) else {
                                malformed_drop_warn(
                                    "Server Error: received malformed handshake packet".to_string(),
                                );
                                continue;
                            };
                            if !matches!(handshake_header, HandshakeHeader::ClientConnectRequest) {
                                warn!(
                                    "Server Error: received invalid handshake packet: {handshake_header:?}"
                                );
                                continue;
                            }
                            // 4-F.naia.c.1: defer `finalize_connection` to
                            // the coordination stage via `pending_handshakes`.
                            self.shared.pending_handshakes.lock().push(address);

                            // Queue the Connect Response on
                            // `pending_outbound_packets`.
                            let packet = HandshakeManager::write_connect_response().to_packet();
                            self.shared
                                .pending_outbound_packets
                                .lock()
                                .push((address, packet));
                        }
                    }
                }
                Ok(None) => break,
                Err(error) => {
                    // [b4-oom] Record one error per receive() call and
                    // return: a persistently-failing transport must not
                    // trap this drain loop. Previously this arm pushed
                    // and looped without a break, so a disconnected
                    // channel spun forever pushing Boxed errors (21 GB
                    // anon-rss in the b4 gate) and the recv worker never
                    // reached its shutdown checkpoint, hanging the
                    // drop-join. The worker re-drives receive() on the
                    // next readiness wakeup, so a still-broken transport
                    // surfaces again there — bounded by the drain rate,
                    // not by the spin rate.
                    self.incoming_world_events
                        .push_error(NaiaServerError::Wrapped(Box::new(error)));
                    break;
                }
            }
        }

        // Recv-only periodic: scan for timed-out connections AFTER the
        // drain (nydus-gzk review): a packet queued this cycle re-arms
        // its connection's timer first, so the deadline-precision scan
        // never drops a connection whose packet was already waiting.
        self.handle_disconnects();
    }

    /// Drain accumulated world events (step 4-F.naia.c.2b).
    pub fn take_world_events(&mut self) -> WorldEvents<E> {
        std::mem::take(&mut self.incoming_world_events)
    }

    /// Advance the tick clock and return any newly-fired tick events
    /// (step 4-F.naia.c.2b — recv-side equivalent of
    /// `InternalWorldServer::take_tick_events`).
    pub fn take_tick_events(&mut self, now: &naia_shared::Instant) -> TickEvents {
        // Drain ALL ticks due at `now` (grid catch-up): `recv_server_tick`
        // advances the grid by one interval per call, so loop until it reports
        // no more are due.
        {
            let mut tm = self.shared.time_manager.write();
            while tm.recv_server_tick(now) {
                let tick = tm.current_tick();
                self.incoming_tick_events.push_tick(tick);
            }
        }
        std::mem::replace(&mut self.incoming_tick_events, TickEvents::new())
    }

    /// Recv-side periodic disconnect scan (step 4-F.naia.c.2b).
    /// Pure recv-only — touches only `self.timeout_timer`,
    /// `self.recv_user_connections`, `self.outstanding_disconnects`.
    pub(crate) fn handle_disconnects(&mut self) {
        // nydus-gzk: scan on the periodic timer OR the moment any
        // connection crosses its own deadline — a silent client is
        // dropped at ~its timeout, not up to one scan period later.
        let scan_due = self.timeout_timer.ringing();
        let deadline_crossed = self
            .recv_user_connections
            .values()
            .any(|recv_conn| recv_conn.should_drop() && !recv_conn.manual_disconnect);
        if scan_due || deadline_crossed {
            if scan_due {
                self.timeout_timer.reset();
            }
            let now = naia_shared::Instant::now();
            let mut user_disconnects: Vec<UserKey> = Vec::new();
            for recv_conn in self.recv_user_connections.values_mut() {
                if recv_conn.should_drop() && !recv_conn.manual_disconnect {
                    // Post-Connected liveness marker (Usher 42587 fork (a)):
                    // name the silent side at the drop decision.
                    warn!(
                        "naia: Server timing out connection user={:?} addr={} silent_secs={} outbound_sent={}",
                        recv_conn.user_key,
                        recv_conn.address,
                        recv_conn.last_inbound_at.elapsed(&now).as_secs(),
                        recv_conn.shared.outbound_packets_sent()
                    );
                    // Mark the connection so a kick for the same user in
                    // the same pass dedupes at `user_queue_disconnect`
                    // instead of queueing a second disconnect whose
                    // drain would panic in `user_delete` (nydus-4pu).
                    recv_conn.manual_disconnect = true;
                    user_disconnects.push(recv_conn.user_key);
                }
            }
            for user_key in user_disconnects {
                self.outstanding_disconnects
                    .push((user_key, DisconnectReason::TimedOut));
            }
        }
    }

    /// Recv-side Data-packet bookkeeping (step 4-F.naia.c.2b).
    /// Publishes the ack snapshot via `process_incoming_header`, reads
    /// the client tick, and buffers the rest of the reader into
    /// `pending_data_packets` for `SendState::process_recv_packets` to
    /// decode at coordination stage.
    fn read_data_packet(
        &mut self,
        address: &std::net::SocketAddr,
        header: &StandardHeader,
        reader: &mut BitReader,
    ) -> Result<(), SerdeErr> {
        assert!(
            header.packet_type == PacketType::Data,
            "Server Error: received non-data packet in data packet handler"
        );

        let Some(recv_conn) = self.recv_user_connections.get_mut(address) else {
            return Ok(());
        };

        #[cfg(feature = "e2e_debug")]
        {
            use std::sync::atomic::Ordering;
            crate::server::world_server::SERVER_RX_FRAMES.fetch_add(1, Ordering::Relaxed);
        }

        recv_conn.process_incoming_header(header);

        let client_tick = Tick::de(reader)?;
        let owned = reader.to_owned();
        self.pending_data_packets
            .push((*address, client_tick, owned));

        Ok(())
    }
}

// SAFETY: All fields are Send: HashMap of RecvConnection (which is Send
// because PingManager / TickBufferReceiver / Timer / Arc<ConnectionShared>
// are all Send) plus owned timer/queue/event state.

fn _assert_recv_state_send<E: Copy + Eq + std::hash::Hash + Send + Sync + 'static>() {
    fn require_send<T: Send>() {}
    require_send::<RecvState<E>>();
}

// ---- [115662-1] truncated server Ping: a Ping whose ping_index is cut
// short must drop like any other malformed inbound, never panic the recv
// loop. Mirrors the client-side `truncated_ping_index_is_dropped_without_panic`.
#[cfg(test)]
mod truncated_ping_tests {
    use std::net::SocketAddr;

    use naia_shared::{BitWriter, PacketType, Protocol, Serde, StandardHeader};

    use crate::{
        server::{InternalWorldServer, ServerConfig},
        transport::{PacketReceiver, PacketSender, RecvError, SendError},
    };

    #[derive(Clone)]
    struct OkPacketSender;

    impl PacketSender for OkPacketSender {
        fn send(&self, _address: &SocketAddr, _payload: &[u8]) -> Result<(), SendError> {
            Ok(())
        }
    }

    #[derive(Clone)]
    struct ScriptedReceiver {
        packets: Vec<(SocketAddr, Vec<u8>)>,
        next: usize,
    }

    impl PacketReceiver for ScriptedReceiver {
        fn receive(&mut self) -> Result<Option<(SocketAddr, &[u8])>, RecvError> {
            let out = self
                .packets
                .get(self.next)
                .map(|(address, bytes)| (*address, bytes.as_slice()));
            if out.is_some() {
                self.next += 1;
            }
            Ok(out)
        }
    }

    /// A Ping whose ping_index (`u16`) is truncated to one trailing byte:
    /// undecodable at the packet boundary, the way a malformed client Ping
    /// arrives.
    fn truncated_ping_packet() -> Vec<u8> {
        let mut writer = BitWriter::new();
        StandardHeader::new(PacketType::Ping, 0, 0, 0).ser(&mut writer);
        0xABu8.ser(&mut writer);
        writer.to_packet().slice().to_vec()
    }

    #[test]
    fn truncated_ping_index_is_dropped_without_panic() {
        // common-02: remote input must not panic. A Ping with an undecodable
        // ping_index is dropped like any other malformed inbound; no pong is
        // owed for bytes unheard.
        let mut server =
            InternalWorldServer::<u64>::new(ServerConfig::default(), Protocol::builder().build());
        let address: SocketAddr = "127.0.0.1:9999".parse().unwrap();
        server.io_load(
            Box::new(OkPacketSender),
            Box::new(ScriptedReceiver {
                packets: vec![(address, truncated_ping_packet())],
                next: 0,
            }),
        );
        server.receive_all_packets();
        assert!(
            server.shared.pending_outbound_packets.lock().is_empty(),
            "no pong is owed for a ping_index never decoded",
        );
    }

    /// nydus-4pu: a timeout and a kick for the same player in one pass must
    /// queue exactly one disconnect. The timeout scan runs first (the
    /// player went silent), then the kick lands before the drain.
    /// Pre-cure the scan did not set `manual_disconnect`, so the kick
    /// queued a second entry and the drain's second `user_disconnect`
    /// panicked in `user_delete`, dropping every player on the server.
    #[test]
    fn timeout_then_kick_queues_exactly_one_disconnect() {
        use naia_shared::{BigMapKey, DisconnectReason};

        use crate::connection::connection::new_connection_pair;
        use crate::user::{UserKey, WorldUser};

        // Zero disconnection timeouts: under the frozen `test_time` clock
        // both timers then ring deterministically (where `ring_manual`
        // alone lands exactly on the `elapsed > duration` boundary and
        // does not ring). Under the native/wasm clocks a zero timer rings
        // once any positive time has elapsed, which the setup between
        // `ring_manual` and the scan guarantees in practice.
        let mut config = ServerConfig::default();
        config.connection.disconnection_timeout_duration = std::time::Duration::ZERO;
        let mut server = InternalWorldServer::<u64>::new(config, Protocol::builder().build());
        let address: SocketAddr = "127.0.0.1:9999".parse().unwrap();
        let user_key = UserKey::from_u64(77);

        let (mut recv_conn, _send_conn) = {
            let cfg = &server.shared.server_config;
            let gwm = server.shared.global_world_manager.read();
            new_connection_pair(
                &cfg.connection,
                &cfg.ping,
                &address,
                user_key,
                &server.shared.channel_kinds,
                &gwm,
                cfg.max_replicated_entities as usize,
            )
        };
        recv_conn.timeout_timer.ring_manual();
        server
            .recv
            .state
            .recv_user_connections
            .insert(address, recv_conn);
        server
            .sim_handle
            .state
            .user_store
            .insert(user_key, WorldUser::new(address));

        // The timeout scan fires first and queues the TimedOut disconnect.
        server.recv.state.timeout_timer.ring_manual();
        server.recv.state.handle_disconnects();
        let outstanding = &server.recv.state.outstanding_disconnects;
        assert_eq!(
            outstanding.len(),
            1,
            "timeout scan must queue exactly one disconnect, got: {outstanding:?}"
        );
        assert!(
            matches!(outstanding[0].1, DisconnectReason::TimedOut),
            "the queued disconnect must be the timeout, got: {:?}",
            outstanding[0].1
        );

        // A kick for the same player in the same pass queues nothing more:
        // one disconnect total, so the drain cannot panic on a second.
        server.user_queue_disconnect(user_key, DisconnectReason::Kicked);
        assert_eq!(
            server.recv.state.outstanding_disconnects.len(),
            1,
            "timeout+kick in one pass must queue exactly one disconnect, got: {:?}",
            server.recv.state.outstanding_disconnects
        );
    }

    /// nydus-gzk: a silent client must be dropped at ~its deadline, not
    /// up to one scan period later. The periodic scan timer is replaced
    /// with a long one that never rings here; only the connection's own
    /// deadline crossed. The scan must still fire on that crossing.
    #[test]
    fn deadline_crossing_scans_without_scan_timer() {
        use naia_shared::{BigMapKey, DisconnectReason};

        use crate::connection::connection::new_connection_pair;
        use crate::user::{UserKey, WorldUser};

        // Zero connection timeout: the connection timer rings
        // deterministically once `ring_manual` lands (see the sibling
        // test above for the per-backend reasoning).
        let mut config = ServerConfig::default();
        config.connection.disconnection_timeout_duration = std::time::Duration::ZERO;
        let mut server = InternalWorldServer::<u64>::new(config, Protocol::builder().build());
        let address: SocketAddr = "127.0.0.1:9999".parse().unwrap();
        let user_key = UserKey::from_u64(78);

        let (mut recv_conn, _send_conn) = {
            let cfg = &server.shared.server_config;
            let gwm = server.shared.global_world_manager.read();
            new_connection_pair(
                &cfg.connection,
                &cfg.ping,
                &address,
                user_key,
                &server.shared.channel_kinds,
                &gwm,
                cfg.max_replicated_entities as usize,
            )
        };
        recv_conn.timeout_timer.ring_manual();
        server
            .recv
            .state
            .recv_user_connections
            .insert(address, recv_conn);
        server
            .sim_handle
            .state
            .user_store
            .insert(user_key, WorldUser::new(address));

        // The periodic scan timer does NOT ring: only the connection
        // deadline crossed.
        server.recv.state.timeout_timer =
            naia_shared::Timer::new(std::time::Duration::from_secs(3600));
        server.recv.state.handle_disconnects();
        let outstanding = &server.recv.state.outstanding_disconnects;
        assert_eq!(
            outstanding.len(),
            1,
            "deadline crossing alone must queue exactly one disconnect, got: {outstanding:?}"
        );
        assert!(
            matches!(outstanding[0].1, DisconnectReason::TimedOut),
            "the queued disconnect must be the timeout, got: {:?}",
            outstanding[0].1
        );
    }
}
