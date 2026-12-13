//! # Naia Shared
//! Common functionality shared by the naia-server and naia-client crates.

#![deny(trivial_numeric_casts, unstable_features, unused_import_braces)]
#![warn(missing_docs)]

#[macro_use]
extern crate cfg_if;
extern crate core;

cfg_if! {
    if #[cfg(all(target_arch = "wasm32", feature = "wbindgen", feature = "mquad"))]
    {
        // Use both protocols...
        compile_error!("wasm target for 'naia_shared' crate requires either the 'wbindgen' OR 'mquad' feature to be enabled, you must pick one.");
    }
    else if #[cfg(all(target_arch = "wasm32", not(feature = "wbindgen"), not(feature = "mquad")))]
    {
        // Use no protocols...
        compile_error!("wasm target for 'naia_shared' crate requires either the 'wbindgen' or 'mquad' feature to be enabled, you must pick one.");
    }
}

// `#[derive(Replicate)]` expands to `naia_shared::…` paths, which do not resolve
// inside this crate itself. This alias makes the crate reachable by its own
// external name so in-crate unit tests can use the derive on a fixture component.
// Test-only, zero runtime effect.
#[cfg(test)]
extern crate self as naia_shared;

// Bevy-flavored Serde derive macros — live in naia-bevy-derive.
// The corresponding type aliases (Serde trait) for these names come from naia_serde below,
// coexisting in different namespaces (macro-ns vs type-ns).
pub use naia_bevy_derive::{SerdeBevyClient, SerdeBevyServer, SerdeBevyShared};
pub use naia_derive::{Channel, Message, Replicate};
#[cfg(feature = "bench_instrumentation")]
pub use naia_serde::bench_serde_counters;
pub use naia_serde::{
    wire_schema_count, wire_schema_custom_leaf, wire_schema_field, wire_schema_label, BitCounter,
    BitReader, BitWrite, BitWriter, CachedComponentUpdate, ConstBitLength, FileBitWriter, MaxBits,
    MaxBitsFallback, OutgoingPacket, OwnedBitReader, Serde, SerdeBevyClient, SerdeBevyServer,
    SerdeBevyShared, SerdeErr, SerdeFloatConversion, SerdeIntegerConversion, SerdeInternal,
    SignedFloat, SignedInteger, SignedVariableFloat, SignedVariableInteger, UnsignedFloat,
    UnsignedInteger, UnsignedVariableFloat, UnsignedVariableInteger, WireSchema, WireSchemaContext,
    CACHED_UPDATE_BITS, CACHED_UPDATE_BYTES, MTU_SIZE_BITS, MTU_SIZE_BYTES, SCHEMA_NATIVE_ENDIAN,
    SCHEMA_ORDERED, SCHEMA_TAG_ARRAY, SCHEMA_TAG_BACKREF, SCHEMA_TAG_BOOL, SCHEMA_TAG_BYTES,
    SCHEMA_TAG_CHAR, SCHEMA_TAG_CUSTOM_LEAF, SCHEMA_TAG_ENTITY_PROPERTY, SCHEMA_TAG_ENUM,
    SCHEMA_TAG_FLOAT, SCHEMA_TAG_HASH_MAP, SCHEMA_TAG_HASH_SET, SCHEMA_TAG_INTEGER,
    SCHEMA_TAG_NATIVE, SCHEMA_TAG_OPTION, SCHEMA_TAG_PHANTOM, SCHEMA_TAG_STRING, SCHEMA_TAG_STRUCT,
    SCHEMA_TAG_TUPLE, SCHEMA_TAG_UNIT, SCHEMA_TAG_VECTOR, SCHEMA_UNORDERED, UNBOUNDED_BIT_LENGTH,
    WIRE_SCHEMA_DOMAIN,
};
pub use naia_socket_shared::{
    link_condition_logic, IdentityToken, Instant, LinkConditionerConfig, Random, SocketConfig,
    TimeQueue,
};

/// Emits the [transport-04] malformed/oversize-drop warning in Debug builds.
///
/// [transport-04] requires a malformed or oversize inbound packet to be
/// dropped silently in Prod and dropped with a warning in Debug. Call this at
/// every site that drops such a packet instead of `log::warn!` directly, so
/// the split holds uniformly. (Exact warning text is not part of the
/// contract.)
#[cfg(debug_assertions)]
pub fn malformed_drop_warn(msg: String) {
    log::warn!("{msg}");
}

/// Release half of [transport-04]: the drop stays silent, so the message is
/// discarded without emitting anything.
#[cfg(not(debug_assertions))]
pub fn malformed_drop_warn(_msg: String) {}

#[cfg(feature = "test_time")]
pub use naia_socket_shared::TestClock;

mod applied_cause;
mod backends;
mod bigmap;
mod connection;

/// Observability counter name for total messages sent by the server.
#[cfg(feature = "observability")]
pub const MESSAGES_SENT_TOTAL: &str = "naia_messages_sent_total";
/// Observability counter name for total entity spawns issued by the server.
#[cfg(feature = "observability")]
pub const SERVER_SPAWNS_TOTAL: &str = "naia_server_spawns_total";
/// Observability counter name for total entity despawns issued by the server.
#[cfg(feature = "observability")]
pub const SERVER_DESPAWNS_TOTAL: &str = "naia_server_despawns_total";
/// Observability counter name for total component inserts issued by the server.
#[cfg(feature = "observability")]
pub const SERVER_COMPONENT_INSERTS_TOTAL: &str = "naia_server_component_inserts_total";
/// Observability counter name for total component removes issued by the server.
#[cfg(feature = "observability")]
pub const SERVER_COMPONENT_REMOVES_TOTAL: &str = "naia_server_component_removes_total";
mod constants;
mod game_time;
/// Standard handshake protocol module for client identification and connection timing exchange.
pub mod handshake;
mod key_generator;
mod messages;
mod named;
mod protocol;
mod protocol_id;
mod sequence_list;
mod types;
mod world;
mod wrapping_number;

cfg_if! {
    if #[cfg(any(feature = "transport_udp", feature = "transport_local"))]{
        #[doc(hidden)]
        pub mod transport;
        #[doc(hidden)]
        pub use transport as http_utils;
    }
}

cfg_if! {
    if #[cfg(feature = "interior_visibility")] {
        pub use world::local::LocalEntity;
    }
}

pub use applied_cause::{
    assert_updates_unique_per_tick, AppliedCause, CauseIdentity, CauseKind, CauseStream, Coverage,
    EvidenceEntry, DEFAULT_CAUSE_EVIDENCE_WINDOW,
};
pub use backends::{Timer, Timestamp};
pub use connection::{
    ack_manager::{AckManager, REDUNDANT_PACKET_ACKS_SIZE},
    bandwidth::BandwidthConfig,
    bandwidth_monitor::BandwidthMonitor,
    base_connection::{BaseConnection, BaseRecvConnection, BaseSendConnection},
    compression_config::{CompressionConfig, CompressionMode},
    connection_config::ConnectionConfig,
    connection_stats::ConnectionStats,
    decoder::Decoder,
    encoder::Encoder,
    entity_priority::{EntityPriorityMut, EntityPriorityRef},
    loss_monitor::LossMonitor,
    packet_notifiable::PacketNotifiable,
    packet_type::PacketType,
    ping_store::{PingIndex, PingStore},
    priority_state::{GlobalPriorityState, OutgoingPriorityHook, UserPriorityState},
    standard_header::StandardHeader,
};
pub use constants::{FRAGMENTATION_LIMIT_BITS, FRAGMENTATION_LIMIT_BYTES};
pub use messages::{
    abandonment::{
        AbandonDisposition, CancelDisposition, ConnectionRequestNonce, NonceAllocator,
        NonceExhaustion, RequestPoll, TransportTerminal,
    },
    channels::{
        channel::{
            Channel, Channel as ChannelTrait, ChannelCriticality, ChannelDirection, ChannelMode,
            ChannelSettings, ReliableSettings, TickBufferSettings,
        },
        channel_kinds::{ChannelKind, ChannelKinds},
        default_channels,
        receivers::{
            channel_receiver::ChannelReceiver, ordered_reliable_receiver::OrderedReliableReceiver,
            unordered_reliable_receiver::UnorderedReliableReceiver,
        },
        senders::{
            channel_sender::{ChannelSender, MessageChannelSender},
            reliable_sender::ReliableSender,
            request_sender::{LocalRequestId, LocalResponseId},
        },
    },
    message::{Message, Message as MessageTrait, MessageBuilder},
    message_container::MessageContainer,
    message_kinds::{MessageKind, MessageKinds},
    message_manager::MessageManager,
    request::{
        GlobalRequestId, GlobalResponseId, Request, RequestTimeout, Response, ResponseReceiveKey,
        ResponseSendKey,
    },
};
pub use named::Named;
pub use world::{
    component::{
        cached_replicate::CachedReplicate,
        component_kinds::{ComponentFacts, ComponentKind, ComponentKinds},
        entity_property::EntityProperty,
        property::Property,
        property_mutate::{PropertyMutate, PropertyMutator},
        replica_ref::{
            ReplicaDynMut, ReplicaDynMutTrait, ReplicaDynMutWrapper, ReplicaDynRef,
            ReplicaDynRefTrait, ReplicaDynRefWrapper, ReplicaMutTrait, ReplicaMutWrapper,
            ReplicaRefTrait, ReplicaRefWrapper,
        },
        replicate::{
            HostComponent, Replicate, Replicate as ReplicateTrait, ReplicateBuilder,
            ReplicatedComponent,
        },
    },
    delegation::{
        auth_channel::EntityAuthAccessor,
        entity_auth_status::{EntityAuthStatus, HostEntityAuthStatus},
        host_auth_handler::HostAuthHandler,
    },
    entity::{
        entity_converters::{
            EntityAndGlobalEntityConverter, EntityConverterMut, EntityMapConverterMut,
            EntityMapReadConverter, FakeEntityConverter, GlobalWorldManagerType,
            LocalEntityAndGlobalEntityConverter, LocalEntityAndGlobalEntityConverterMut,
        },
        entity_message::EntityMessage,
        entity_message_receiver::EntityMessageReceiver,
        entity_message_type::EntityMessageType,
        error::EntityDoesNotExistError,
        global_entity::GlobalEntity,
        global_entity_map::{GlobalEntityMap, GlobalEntitySpawner},
        in_scope_entities::InScopeEntities,
    },
    host::host_world_manager::HostWorldManager,
    remote::remote_world_manager::RemoteWorldManager,
    resource::{resource_registry::ResourceAlreadyExists, ResourceKinds, ResourceRegistry},
    shared_global_world_manager::SharedGlobalWorldManager,
    world_type::{WorldMutType, WorldRefType},
};

pub use bigmap::{BigMap, BigMapKey};
pub use game_time::{GameDuration, GameInstant, GAME_TIME_LIMIT};
pub use key_generator::KeyGenerator;
pub use messages::channels::senders::request_sender::{
    LocalRequestOrResponseId, RequestOrResponse,
};
pub use protocol::{Protocol, ProtocolPlugin};
pub use protocol_id::{
    stamp_protocol_id_header, ProtocolId, PROTOCOL_ID_HEADER, PROTOCOL_ID_HEADER_VALUE_LEN,
    PROTOCOL_MISMATCH_STATUS,
};
pub use types::{DisconnectReason, HostType, MessageIndex, PacketIndex, ShortMessageIndex, Tick};
pub use world::entity_command::EntityCommand;
pub use world::entity_event::EntityEvent;
pub use world::entity_index::LocalEntityIndex;
pub use world::host::host_entity_generator::HostEntityGenerator;
pub use world::host::host_world_manager::{CommandId, SubCommandId};
pub use world::local::local_entity::{HostEntity, OwnedLocalEntity, RemoteEntity};
pub use world::local::local_entity_map::LocalEntityMap;
#[cfg(feature = "bench_instrumentation")]
pub use world::local::local_world_manager::bench_take_events_counters;
#[cfg(feature = "bench_instrumentation")]
pub use world::local::local_world_manager::cmd_emission_counters;
pub use world::local::local_world_manager::LocalWorldManager;
pub use world::publicity::Publicity;
pub use world::snapshot_world::{SendPlan, SendUpdateEvents, SnapshotWorld};
pub use world::sync::auth_channel::EntityAuthChannelState;
pub use world::sync::authority_error::AuthorityError;
pub use world::sync::host_entity_channel::HostEntityChannel;
pub use world::sync::remote_entity_channel::RemoteEntityChannel;
#[cfg(feature = "e2e_debug")]
pub use world::sync::remote_entity_channel::{
    DebugChannelDiagnostic, DebugChannelSnapshot, EntityChannelState,
};
pub use world::update::atomic_bit_set::AtomicBitSet;
pub use world::update::component_update::{ComponentFieldUpdate, PendingComponentUpdate};
pub use world::update::connection_visibility_bitset::ConnectionVisibilityBitset;
pub use world::update::diff_mask::DiffMask;
pub use world::update::global_diff_handler::GlobalDiffHandler;
pub use world::update::global_dirty_bitset::{FrozenGlobalDirty, GlobalDirtyBitset};
pub use world::update::global_entity_index::GlobalEntityIndex;
#[cfg(feature = "bench_instrumentation")]
pub use world::update::mut_channel::{DirtyNotifier, DirtyQueue, DirtySet};
pub use world::update::mut_channel::{MutChannelType, MutReceiver};
#[cfg(feature = "bench_instrumentation")]
pub use world::update::user_diff_handler::dirty_scan_counters;
pub use world::update::user_diff_handler::UserDiffHandler;
pub use world::world_reader::WorldReader;
#[cfg(feature = "bench_instrumentation")]
pub use world::world_writer::bench_write_counters;
pub use world::world_writer::{SnapshotMap, UpdateKinds};
pub use wrapping_number::{
    sequence_equal_or_greater_than, sequence_equal_or_less_than, sequence_greater_than,
    sequence_less_than, wrapping_diff,
};

/// Atomic diagnostics shared with the client debug API.
#[cfg(feature = "e2e_debug")]
pub mod diagnostic_counters;
