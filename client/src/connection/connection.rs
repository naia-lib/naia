use std::collections::VecDeque;
use std::hash::Hash;

use log::{debug, warn};

use naia_shared::{
    BaseConnection, BitReader, BitWriter, ChannelKinds, ComponentKinds, ConnectionConfig, DiffMask,
    EntityAndGlobalEntityConverter, EntityCommand, EntityEvent, GameInstant, GlobalEntity,
    GlobalEntityIndex, GlobalEntitySpawner, GlobalRequestId, HostType, Instant, MessageContainer,
    MessageIndex, MessageKinds,
    PacketType, Protocol, Serde, SerdeErr, StandardHeader, Tick, Timer, UpdateKinds, WorldMutType,
    WorldRefType, MTU_SIZE_BYTES,
};

use crate::{
    connection::{
        io::Io,
        jitter_buffer::{JitterBuffer, JitterBufferType},
        tick_buffer_sender::TickBufferSender,
        time_manager::TimeManager,
    },
    request::{GlobalRequestManager, GlobalResponseManager},
    world::global_world_manager::GlobalWorldManager,
    world_events::Events,
};

pub struct Connection {
    pub base: BaseConnection,
    pub timeout_timer: Timer,
    pub time_manager: TimeManager,
    pub tick_buffer: TickBufferSender,
    // Request/Response
    pub global_request_manager: GlobalRequestManager,
    pub global_response_manager: GlobalResponseManager,
    /// Small buffer when receiving updates (entity actions, entity updates) from the server
    /// to make sure we receive them in order
    jitter_buffer: JitterBuffer,
    /// Highest server tick whose data packet has actually been delivered (buffered).
    /// Used in `Bypass` mode to cap the receiving tick at delivery, so the client
    /// never reconstructs a tick whose authoritative state hasn't arrived. `Real`
    /// mode relies on the jitter buffer + latency margin instead and ignores this.
    last_received_server_tick: Option<Tick>,
}

impl Connection {
    #[expect(
        clippy::unwrap_used,
        reason = "entity came from this same global_world_manager, so it always has component_kinds"
    )]
    pub fn new(
        connection_config: &ConnectionConfig,
        channel_kinds: &ChannelKinds,
        time_manager: TimeManager,
        global_world_manager: &GlobalWorldManager,
        jitter_buffer_type: JitterBufferType,
        component_kinds_map: &ComponentKinds,
    ) -> Self {
        let mut connection = Self {
            timeout_timer: Timer::new(connection_config.disconnection_timeout_duration),
            base: BaseConnection::new(
                connection_config,
                &None,
                HostType::Client,
                0,
                channel_kinds,
                global_world_manager,
            ),
            time_manager,
            tick_buffer: TickBufferSender::new(channel_kinds),
            jitter_buffer: JitterBuffer::new(jitter_buffer_type),
            last_received_server_tick: None,
            global_request_manager: GlobalRequestManager::new(),
            global_response_manager: GlobalResponseManager::new(),
        };

        let existing_entities = global_world_manager.entities();
        for entity in existing_entities {
            let component_kinds = global_world_manager.component_kinds(&entity).unwrap();
            let is_static = global_world_manager.entity_is_static(&entity);
            connection.base.send.world_manager.host_init_entity(
                entity,
                component_kinds,
                component_kinds_map,
                is_static,
            );
        }

        connection
    }

    // Incoming data

    /// Record that a message has been sent (to prevent needing to send a
    /// heartbeat)
    pub fn mark_sent(&mut self) {
        self.base.mark_sent();
    }

    pub fn mark_heard(&mut self) {
        self.timeout_timer.reset();
    }

    pub fn should_drop(&self) -> bool {
        self.timeout_timer.ringing()
    }

    pub fn process_incoming_header(&mut self, header: &StandardHeader) {
        self.base
            .process_incoming_header(header, &mut [&mut self.tick_buffer]);
    }

    pub fn buffer_data_packet(
        &mut self,
        incoming_tick: &Tick,
        reader: &mut BitReader,
    ) -> Result<(), SerdeErr> {
        // Use debug logging instead of println to reduce noise
        debug!(
            "[CLIENT_CONN] buffer_data_packet: Buffering packet for server_tick={incoming_tick:?}"
        );
        self.jitter_buffer
            .add_item(*incoming_tick, reader.to_owned());
        // Track the highest delivered server tick (monotonic) for the bypass
        // receiving-tick cap.
        let newer = match self.last_received_server_tick {
            Some(last) => naia_shared::sequence_greater_than(*incoming_tick, last),
            None => true,
        };
        if newer {
            self.last_received_server_tick = Some(*incoming_tick);
        }
        Ok(())
    }

    /// Highest server tick whose data has actually been delivered (buffered), or
    /// `None` if nothing has arrived yet. Used by `take_tick_events` to cap the
    /// receiving tick in `Bypass` mode.
    pub fn last_received_server_tick(&self) -> Option<Tick> {
        self.last_received_server_tick
    }

    /// Read the packets (raw bits) from the jitter buffer that correspond to the
    /// `receiving_tick`. Reads packets, storing necessary data into an internal buffer
    pub fn read_buffered_packets(
        &mut self,
        channel_kinds: &ChannelKinds,
        message_kinds: &MessageKinds,
        component_kinds: &ComponentKinds,
    ) -> Result<(), SerdeErr> {
        let receiving_tick = self.time_manager.client_receiving_tick;
        debug!(
            "[CLIENT_CONN] read_buffered_packets: Reading packets for receiving_tick={receiving_tick:?}"
        );

        let mut packets_read = 0;
        while let Some((server_tick, owned_reader)) = self.jitter_buffer.pop_item(receiving_tick) {
            packets_read += 1;
            debug!(
                "[CLIENT_CONN] read_buffered_packets: Reading packet server_tick={server_tick:?}"
            );
            let mut reader = owned_reader.borrow();

            self.base.read_packet(
                channel_kinds,
                message_kinds,
                component_kinds,
                server_tick,
                true,
                &mut reader,
            )?;
        }
        if packets_read > 0 {
            debug!("[CLIENT_CONN] read_buffered_packets: Read {packets_read} packets");
        }

        Ok(())
    }

    /// Receive & process messages / entity actions / entity updates and emit events for them
    pub fn process_packets<E: Copy + Eq + Hash + Send + Sync, W: WorldMutType<E>>(
        &mut self,
        global_entity_map: &mut dyn GlobalEntitySpawner<E>,
        global_world_manager: &mut GlobalWorldManager,
        protocol: &Protocol,
        world: &mut W,
        now: &Instant,
        incoming_events: &mut Events<E>,
    ) -> Vec<(Option<MessageIndex>, EntityEvent)> {
        // Receive Message Events. Scope the entity-map read guard (held by the
        // converter) so it drops before any &mut world_manager access below.
        let messages = {
            let (entity_converter, entity_waitlist) =
                self.base.send.world_manager.get_message_processor_helpers();
            self.base.send.message_manager.receive_messages(
                &protocol.message_kinds,
                now,
                &entity_converter,
                entity_waitlist,
            )
        };
        for (channel_kind, messages) in messages {
            for message in messages {
                incoming_events.push_message(&channel_kind, message);
            }
        }

        // Receive Request and Response Events
        let (requests, responses) = self
            .base
            .send
            .message_manager
            .receive_requests_and_responses();
        // Requests
        for (channel_kind, requests) in requests {
            for (local_response_id, wire_nonce, request) in requests {
                let global_response_id = self.global_response_manager.create_response_id(
                    &channel_kind,
                    &local_response_id,
                    wire_nonce,
                );
                incoming_events.push_request(&channel_kind, global_response_id, request);
            }
        }
        // Responses
        for (global_request_id, response) in responses {
            self.deliver_response(&global_request_id, response);
        }

        // Receive World Events
        self.base.send.world_manager.take_incoming_events(
            global_entity_map,
            global_world_manager,
            &protocol.component_kinds,
            world,
            now,
        )
    }

    // Outgoing data

    /// Collect and send any outgoing packets from client to server
    pub fn send_packets<E: Copy + Eq + Hash + Send + Sync, W: WorldRefType<E>>(
        &mut self,
        protocol: &Protocol,
        now: &Instant,
        io: &mut Io,
        world: &W,
        converter: &dyn EntityAndGlobalEntityConverter<E>,
        global_world_manager: &GlobalWorldManager,
    ) {
        let rtt_millis = self.time_manager.rtt();
        self.base.collect_messages(now, rtt_millis);
        self.tick_buffer.collect_messages(
            &self.time_manager.client_sending_tick,
            &self.time_manager.server_receivable_tick,
        );
        let (mut host_world_events, update_events_map) = self
            .base
            .send
            .world_manager
            .take_outgoing_events(now, rtt_millis, world, converter, global_world_manager);
        // MISSION_TICK_FLOOR Lever 3: `write_update`'s plan entry is now
        // `(kind_bit, DiffMask)`. The client send is synchronous (no
        // prepare/transmit lag split), so `write_update` still live-fetches the
        // mask for the `entity_idx INVALID` (client) arm and records+clears it
        // there — the placeholder mask carried here is never read. `kind_bit`
        // stays 0: PATH A/B (which need it) are server-only.
        let mut update_list: Vec<(GlobalEntity, GlobalEntityIndex, E, UpdateKinds)> =
            update_events_map
                .into_iter()
                .filter_map(|(ge, kinds)| {
                    converter.global_entity_to_entity(ge).ok().map(|we| {
                        let kind_vec: UpdateKinds = kinds
                            .into_iter()
                            .map(|k| (k, 0u16, DiffMask::new(0)))
                            .collect();
                        (ge, GlobalEntityIndex::INVALID, we, kind_vec)
                    })
                })
                .collect();

        // Phase A: tick the outbound token-bucket bandwidth accumulator
        // before the send cycle. Refreshes budget + one-packet overshoot.
        self.base.accumulate_bandwidth(now);

        let mut any_sent = false;
        let mut iteration = 0;
        loop {
            if self.send_packet(
                protocol,
                now,
                io,
                world,
                converter,
                global_world_manager,
                &mut host_world_events,
                &mut update_list,
            ) {
                any_sent = true;
            } else {
                break;
            }
            iteration += 1;
            if iteration > 5 {
                break;
            }
        }
        if any_sent {
            self.mark_sent();
        }
    }

    // Sends packet and returns whether or not a packet was sent
    #[expect(
        clippy::too_many_arguments,
        reason = "the transport operation carries independently typed protocol and world state"
    )]
    fn send_packet<E: Copy + Eq + Hash + Send + Sync, W: WorldRefType<E>>(
        &mut self,
        protocol: &Protocol,
        now: &Instant,
        io: &mut Io,
        world: &W,
        converter: &dyn EntityAndGlobalEntityConverter<E>,
        global_world_manager: &GlobalWorldManager,
        host_world_events: &mut VecDeque<(MessageIndex, EntityCommand)>,
        update_list: &mut Vec<(GlobalEntity, GlobalEntityIndex, E, UpdateKinds)>,
    ) -> bool {
        if !host_world_events.is_empty()
            || !update_list.is_empty()
            || self.base.send.message_manager.has_outgoing_messages()
            || self.tick_buffer.has_messages()
        {
            // Phase A: bandwidth budget gate — defer further work to next
            // tick if the token-bucket is exhausted (one-packet overshoot
            // included). Unsent items compound; no starvation.
            if !self.base.can_spend_bandwidth(MTU_SIZE_BYTES as u32) {
                self.base.record_bandwidth_deferred();
                return false;
            }

            let writer = self.write_packet(
                protocol,
                now,
                world,
                converter,
                global_world_manager,
                host_world_events,
                update_list,
            );

            // send packet, measuring actual size before the move so we can
            // spend exactly what went on the wire.
            let packet = writer.to_packet();
            let packet_bytes = packet.slice().len() as u32;
            if io.send_packet(packet).is_err() {
                // UDP send failure is transient: packet loss is recoverable
                // through reliable-channel retransmit and unreliable-channel
                // natural tolerance. Persistent failures show up via timeout.
                warn!("Client Error: Cannot send data packet to Server");
            } else {
                self.base.spend_bandwidth(packet_bytes);
            }

            return true;
        }

        false
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "the transport operation carries independently typed protocol and world state"
    )]
    fn write_packet<E: Copy + Eq + Hash + Send + Sync, W: WorldRefType<E>>(
        &mut self,
        protocol: &Protocol,
        now: &Instant,
        world: &W,
        entity_converter: &dyn EntityAndGlobalEntityConverter<E>,
        global_world_manager: &GlobalWorldManager,
        host_world_events: &mut VecDeque<(MessageIndex, EntityCommand)>,
        update_list: &mut Vec<(GlobalEntity, GlobalEntityIndex, E, UpdateKinds)>,
    ) -> BitWriter {
        let next_packet_index = self.base.next_packet_index();

        let mut writer = BitWriter::new();

        // Reserve bits we know will be required to finish the message:
        // 1. Tick buffer finish bit
        // 2. Messages finish bit
        // 3. Updates finish bit
        // 4. Actions finish bit
        writer.reserve_bits(4);

        // write header
        self.base.write_header(PacketType::Data, &mut writer);

        // write client tick
        let client_tick: Tick = self.time_manager.client_sending_tick;
        client_tick.ser(&mut writer);

        let mut has_written = false;

        // write tick buffered messages
        self.tick_buffer.write_messages(
            protocol,
            global_world_manager,
            &mut self.base,
            &mut writer,
            next_packet_index,
            &client_tick,
            &mut has_written,
        );

        // write common parts of packet (messages & world events).
        // Client has only one connection — no priority arbitration needed,
        // and `None, None` for the server-only PATH A/B optimization context
        // (diff_handler + snapshot_map).
        self.base.write_packet(
            &protocol.channel_kinds,
            &protocol.message_kinds,
            &protocol.component_kinds,
            now,
            &mut writer,
            next_packet_index,
            world,
            entity_converter,
            global_world_manager,
            &mut has_written,
            protocol.client_authoritative_entities,
            host_world_events,
            update_list,
            None,
            None,
            // Client-side commands (authority requests, delegation acks)
            // are not applied-cause evidence: neither side journals them.
            None,
        );

        writer
    }

    pub fn process_received_commands(&mut self) {
        self.base.send.world_manager.process_delivered_commands();
    }

    /// Hand one arrived reply to the request manager, stamped with its
    /// arrival instant. The stamp is the connection's own game time —
    /// the same clock frame the request deadlines are armed in
    /// (`Client::send_request` bases them on `time_manager.game_time_now()`).
    /// Stamping a freshly sampled `Instant` instead would read ~0 and
    /// drop on-time replies once the connection clock passes the
    /// half-cycle (~35 minutes; nydus-2q0).
    fn deliver_response(
        &mut self,
        global_request_id: &GlobalRequestId,
        response: MessageContainer,
    ) {
        let arrival = self.time_manager.game_time_now();
        self.global_request_manager
            .receive_response(global_request_id, response, arrival);
    }
}

#[cfg(test)]
mod arrival_clock_tests {
    use std::time::Duration;

    use naia_shared::{Message, MessageContainer, Protocol};

    use super::*;
    use crate::connection::base_time_manager::BaseTimeManager;

    #[derive(Message)]
    struct ProbeMessage {
        value: u8,
    }

    /// nydus-2q0: a reply that arrives on time must land, however long
    /// the connection has been up. Request deadlines are armed in the
    /// connection's game-time frame (elapsed since its base clock
    /// started, wrapping every ~70 minutes), so with the base clock
    /// 36 minutes in the past a freshly sampled arrival stamp reads
    /// ~0 — past the half-cycle from the deadline, and the on-time
    /// reply is dropped as late.
    #[test]
    fn on_time_reply_lands_past_35_minutes() {
        let mut base = BaseTimeManager::new();
        base.start_instant = Instant::now();
        base.start_instant.subtract_millis(36 * 60 * 1000);
        let time_manager = TimeManager::from_parts(
            Duration::from_millis(100),
            base,
            0,
            GameInstant::new(&Instant::now()),
            16.0,
            0.0,
            0.0,
            0.0,
            0.0,
        );
        let protocol = Protocol::builder().build();
        let config = ConnectionConfig::default();
        let global_world_manager = GlobalWorldManager::new();
        let mut connection = Connection::new(
            &config,
            &protocol.channel_kinds,
            time_manager,
            &global_world_manager,
            JitterBufferType::Bypass,
            &protocol.component_kinds,
        );

        let send_now = connection.time_manager.game_time_now();
        let (request_id, _) = connection
            .global_request_manager
            .create_request_id(Some(Duration::from_secs(30)), send_now)
            .expect("nonce supply remains");

        connection.deliver_response(
            &request_id,
            MessageContainer::new(Box::new(ProbeMessage { value: 7 })),
        );

        assert!(
            connection.global_request_manager.has_response(&request_id),
            "on-time reply dropped as late: arrival stamped in the wrong clock"
        );
    }
}
