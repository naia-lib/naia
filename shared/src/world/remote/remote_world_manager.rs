use std::{collections::HashSet, hash::Hash};

use log::warn;

use naia_socket_shared::Instant;

use crate::{
    malformed_drop_warn,
    world::{
        entity::in_scope_entities::InScopeEntities,
        entity_event::EntityEvent,
        host::host_world_manager::CommandId,
        local::local_entity::RemoteEntity,
        remote::{
            remote_entity_waitlist::{RemoteEntityWaitlist, WaitlistStore},
            remote_world_waitlist::RemoteWorldWaitlist,
        },
        sync::{RemoteEngine, RemoteEntityChannel},
    },
    ComponentKind, ComponentKinds, EntityAndGlobalEntityConverter, EntityAuthStatus, EntityCommand,
    EntityMessage, EntityMessageReceiver, GlobalEntity, GlobalEntitySpawner,
    GlobalWorldManagerType, HostType, LocalEntityAndGlobalEntityConverter, LocalEntityMap,
    MessageIndex, OwnedLocalEntity, PendingComponentUpdate, Replicate, Tick, WorldMutType,
};

cfg_if! {
    if #[cfg(feature = "e2e_debug")] {
        use crate::world::sync::remote_entity_channel::{DebugChannelDiagnostic, DebugChannelSnapshot};
    }
}

/// Manages the inbound side of entity replication — entities whose authoritative state comes from the remote peer.
pub struct RemoteWorldManager {
    // For Server, this contains the Entities that have been received from the Client, that the Client has authority over.
    // For Client, this contains the Entities that have been received from the Server, that the Server has authority over.
    remote_engine: RemoteEngine<RemoteEntity>,

    // For Server, this is None
    // For Client, it reflects the delegated RemoteEntities it has temporary authority over
    authed_entities_opt: Option<HashSet<RemoteEntity>>,

    // incoming messages
    incoming_events: Vec<(Option<MessageIndex>, EntityEvent)>,
    waitlist: RemoteWorldWaitlist,
    // The connected user's key on this connection (0 on connections with no
    // user); the server consults it when deciding whether a received
    // update may be applied (contract entity-ownership-03).
    user_key: u64,
    // outgoing messages
}

/// Arguments shared by the component-insert path (`process_insert` /
/// `finish_insert`), bundled so neither function grows past the
/// argument-count limit as the pipeline evolves.
struct InsertParams<'w, 'c, E, W> {
    tick: Tick,
    command_id: MessageIndex,
    world: &'w mut W,
    converter: &'c dyn LocalEntityAndGlobalEntityConverter,
    entity: RemoteEntity,
    world_entity: &'w E,
    component: Box<dyn Replicate>,
    component_kind: ComponentKind,
    write_checker: &'w dyn Fn(GlobalEntity) -> bool,
}

impl RemoteWorldManager {
    /// Creates a `RemoteWorldManager` for the given `host_type` side of a connection.
    #[must_use]
    pub fn new(host_type: HostType, user_key: u64) -> Self {
        let delegated_world_opt = if host_type == HostType::Client {
            Some(HashSet::new())
        } else {
            None
        };
        Self {
            remote_engine: RemoteEngine::new(host_type),
            authed_entities_opt: delegated_world_opt,
            incoming_events: Vec::new(),
            waitlist: RemoteWorldWaitlist::new(),
            user_key,
        }
    }

    pub(crate) fn deliver_message(
        &mut self,
        _command_id: CommandId,
        _message: EntityMessage<RemoteEntity>,
    ) {
        // so far, it seems like we don't need to do anything specific when delivering a remote-entity message.. we'll see
    }

    pub(crate) fn entity_waitlist_queue<T>(
        &mut self,
        remote_entity_set: &HashSet<RemoteEntity>,
        waitlist_store: &mut WaitlistStore<T>,
        message: T,
    ) {
        self.waitlist.entity_waitlist_mut().queue(
            &self.remote_engine,
            remote_entity_set,
            waitlist_store,
            message,
        );
    }

    /// Returns a shared reference to the entity waitlist.
    #[must_use]
    pub fn entity_waitlist(&self) -> &RemoteEntityWaitlist {
        self.waitlist.entity_waitlist()
    }

    /// Returns a mutable reference to the entity waitlist.
    pub fn entity_waitlist_mut(&mut self) -> &mut RemoteEntityWaitlist {
        self.waitlist.entity_waitlist_mut()
    }

    pub(crate) fn register_authed_entity(&mut self, remote_entity: RemoteEntity) {
        let Some(authed_entities) = self.authed_entities_opt.as_mut() else {
            return;
        };

        authed_entities.insert(remote_entity);
    }

    /// Returns the auth diagnostic for one remote entity's channel (E2E-debug only).
    #[cfg(feature = "e2e_debug")]
    pub fn debug_channel_diagnostic(
        &self,
        remote_entity: RemoteEntity,
    ) -> Option<DebugChannelDiagnostic> {
        self.remote_engine
            .get_world()
            .get(&remote_entity)
            .map(|channel| channel.debug_auth_diagnostic())
    }

    /// Returns the channel snapshot for one remote entity (E2E-debug only).
    #[cfg(feature = "e2e_debug")]
    pub fn debug_channel_snapshot(
        &self,
        remote_entity: RemoteEntity,
    ) -> Option<DebugChannelSnapshot> {
        self.remote_engine
            .get_world()
            .get(&remote_entity)
            .map(|channel| channel.debug_channel_snapshot())
    }

    pub(crate) fn deregister_authed_entity(&mut self, remote_entity: RemoteEntity) {
        let Some(authed_entities) = self.authed_entities_opt.as_mut() else {
            return;
        };

        authed_entities.remove(&remote_entity);
    }

    pub(crate) fn is_component_updatable(
        &self,
        local_converter: &dyn LocalEntityAndGlobalEntityConverter,
        global_entity: GlobalEntity,
        kind: ComponentKind,
    ) -> bool {
        let Some(authed_entities) = self.authed_entities_opt.as_ref() else {
            return false;
        };
        let Ok(remote_entity) = local_converter.global_entity_to_remote_entity(global_entity)
        else {
            return false;
        };
        if !authed_entities.contains(&remote_entity) {
            return false;
        }
        let Some(remote_channel) = self.remote_engine.get_world().get(&remote_entity) else {
            return false;
        };
        remote_channel.has_component_kind(kind)
    }

    /// Drains and returns all pending outbound [`EntityCommand`]s from the remote engine.
    pub fn take_outgoing_commands(&mut self) -> Vec<EntityCommand> {
        self.remote_engine.take_outgoing_commands()
    }

    /// Enqueues `command` for the entity identified in `command` via the remote engine, silently skipping if the entity no longer exists.
    pub fn send_entity_command(
        &mut self,
        converter: &dyn LocalEntityAndGlobalEntityConverter,
        command: EntityCommand,
    ) {
        let global_entity = command.entity();
        // Entity may no longer exist if it went out of scope before this command
        // was processed. In that case, the command is no longer relevant - silently skip.
        let Ok(remote_entity) = converter.global_entity_to_remote_entity(global_entity) else {
            warn!(
                "send_entity_command: entity {global_entity:?} no longer exists (likely out of scope), skipping"
            );
            return;
        };
        self.remote_engine
            .send_entity_command(remote_entity, command);
    }

    pub(crate) fn send_auth_command(
        &mut self,
        converter: &dyn LocalEntityAndGlobalEntityConverter,
        command: EntityCommand,
    ) {
        let global_entity = command.entity();
        // Entity may no longer exist if it went out of scope before this auth command
        // was processed. In that case, the command is no longer relevant - silently skip.
        let Ok(remote_entity) = converter.global_entity_to_remote_entity(global_entity) else {
            warn!(
                "send_auth_command: entity {global_entity:?} no longer exists (likely out of scope), skipping"
            );
            return;
        };
        self.remote_engine.send_auth_command(remote_entity, command);
    }

    /// Update authority status in `RemoteEntityChannel` (used after migration)
    pub(crate) fn receive_set_auth_status(
        &mut self,
        remote_entity: RemoteEntity,
        auth_status: EntityAuthStatus,
    ) {
        self.remote_engine
            .receive_set_auth_status(remote_entity, auth_status);
    }

    /// Notifies the waitlist that `entity` has been spawned, unblocking any queued operations.
    pub fn spawn_entity(
        &mut self,
        // converter: &dyn LocalEntityAndGlobalEntityConverter,
        entity: RemoteEntity,
    ) {
        self.waitlist.spawn_entity(&self.remote_engine, entity);
    }

    /// Purges `entity`'s buffered waitlist entries and tombstones the id.
    /// Spec entity-replication-06b (Usher 113376 item 3). Forwards to
    /// `RemoteWorldWaitlist::despawn_entity`.
    pub fn despawn_entity(&mut self, _local_entity_map: &mut LocalEntityMap, entity: RemoteEntity) {
        self.waitlist.despawn_entity(entity);
    }

    /// Whether `entity`'s lifetime has ended. Park paths consult this to
    /// drop late old-lifetime packets instead of buffering them.
    pub(crate) fn is_tombstoned(&self, entity: RemoteEntity) -> bool {
        self.waitlist.is_tombstoned(entity)
    }

    /// Processes all buffered incoming messages and updates, applying them to `world` and returning the resulting [`EntityEvent`]s.
    #[expect(
        clippy::too_many_arguments,
        reason = "the transport operation carries independently typed protocol and world state"
    )]
    pub fn take_incoming_events<E: Copy + Eq + Hash + Send + Sync, W: WorldMutType<E>>(
        &mut self,
        spawner: &mut dyn GlobalEntitySpawner<E>,
        global_world_manager: &dyn GlobalWorldManagerType,
        local_entity_map: &mut LocalEntityMap,
        component_kinds: &ComponentKinds,
        world: &mut W,
        now: &Instant,
        incoming_components: &mut Vec<(Tick, OwnedLocalEntity, ComponentKind, Box<dyn Replicate>)>,
        incoming_updates: Vec<(Tick, OwnedLocalEntity, PendingComponentUpdate)>,
        incoming_messages: Vec<(MessageIndex, Tick, EntityMessage<RemoteEntity>)>,
    ) -> Vec<(Option<MessageIndex>, EntityEvent)> {
        let incoming_messages = EntityMessageReceiver::remote_take_incoming_messages(
            &mut self.remote_engine,
            incoming_messages,
        );

        let user_key = self.user_key;
        let write_checker = |global_entity: GlobalEntity| {
            global_world_manager.client_write_accepted(user_key, global_entity)
        };
        self.process_updates(
            local_entity_map.entity_converter(),
            spawner.to_converter(),
            component_kinds,
            world,
            &write_checker,
            now,
            incoming_updates,
        );
        self.process_incoming_messages(
            spawner,
            global_world_manager,
            local_entity_map,
            world,
            &write_checker,
            now,
            incoming_components,
            incoming_messages,
        );

        std::mem::take(&mut self.incoming_events)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "the transport operation carries independently typed protocol and world state"
    )]
    fn process_incoming_messages<E: Copy + Eq + Hash + Send + Sync, W: WorldMutType<E>>(
        &mut self,
        spawner: &mut dyn GlobalEntitySpawner<E>,
        global_world_manager: &dyn GlobalWorldManagerType,
        local_entity_map: &mut LocalEntityMap,
        world: &mut W,
        write_checker: &dyn Fn(GlobalEntity) -> bool,
        now: &Instant,
        incoming_components: &mut Vec<(Tick, OwnedLocalEntity, ComponentKind, Box<dyn Replicate>)>,
        incoming_messages: Vec<(MessageIndex, Tick, EntityMessage<RemoteEntity>)>,
    ) {
        self.process_ready_messages(
            spawner,
            global_world_manager,
            local_entity_map,
            world,
            write_checker,
            incoming_components,
            incoming_messages,
        );
        let world_converter = spawner.to_converter();
        self.process_waitlist_messages(
            local_entity_map.entity_converter(),
            world_converter,
            world,
            write_checker,
            now,
        );
    }

    /// For each [`EntityMessage`] that can be executed now,
    /// execute it and emit a corresponding event.
    #[expect(
        clippy::expect_used,
        reason = "global_entity/world_entity lookups below are reached only after their remote_entity is confirmed present in local_entity_map; a miss is a bookkeeping bug linking local_entity_map to the spawner's reverse map"
    )]
    #[expect(
        clippy::too_many_arguments,
        reason = "the write checker joins the independently borrowed transport state this step already carries"
    )]
    fn process_ready_messages<E: Copy + Eq + Hash + Send + Sync, W: WorldMutType<E>>(
        &mut self,
        spawner: &mut dyn GlobalEntitySpawner<E>,
        global_world_manager: &dyn GlobalWorldManagerType,
        local_entity_map: &mut LocalEntityMap,
        world: &mut W,
        write_checker: &dyn Fn(GlobalEntity) -> bool,
        incoming_components: &mut Vec<(Tick, OwnedLocalEntity, ComponentKind, Box<dyn Replicate>)>,
        incoming_messages: Vec<(MessageIndex, Tick, EntityMessage<RemoteEntity>)>,
    ) {
        // execute the action and emit an event. Every message arm tags its
        // event with the wire id it rode in on (Ada eighth read: both sides
        // carry the CommandId; updates have no wire id and tag None).
        for (id, tick, message) in incoming_messages {
            // info!("Processing EntityMessage: {:?}", message);
            match message {
                EntityMessage::Spawn(remote_entity) => {
                    // set up entity
                    let world_entity = world.spawn_entity();
                    let global_entity = spawner.spawn(world_entity, Some(remote_entity));
                    let already_mapped = local_entity_map.contains_remote_entity(remote_entity);
                    if already_mapped {
                        // mapped remote entity already when reserving global entity
                    } else {
                        local_entity_map.insert_with_remote_entity(global_entity, remote_entity);
                    }

                    self.incoming_events
                        .push((Some(id), EntityEvent::Spawn(tick, global_entity)));
                }
                EntityMessage::Despawn(remote_entity) => {
                    // On the client (authed_entities_opt is Some): read the mapping before
                    // removing it so that process_remove can resolve remote_entity →
                    // global_entity and emit RemoveComponent events. The client has no relay
                    // path, so firing EntityEvent::RemoveComponent here is necessary
                    // for the events API to surface component removals on entity despawn.
                    //
                    // On the server (authed_entities_opt is None): remove the mapping first.
                    // process_remove then silently skips event emission (converter lookup
                    // fails) because the server already fires push_remove_synthetic in
                    // world_server.rs before the despawn — firing it again here would cause
                    // remove_component_worldless to be called for an entity whose component
                    // records have already been cleaned up.
                    // [115662-5] common-02: no mapping (migration cleanup or an
                    // earlier despawn in this drain removed it) drops the
                    // despawn instead of panicking in either lookup below.
                    if !local_entity_map.contains_remote_entity(remote_entity) {
                        malformed_drop_warn(format!(
                            "dropping Despawn for unmapped remote entity {remote_entity:?}"
                        ));
                        continue;
                    }
                    let is_client = self.authed_entities_opt.is_some();
                    let global_entity = if is_client {
                        *local_entity_map
                            .global_entity_from_remote(remote_entity)
                            .expect(
                            "remote_entity was confirmed mapped by contains_remote_entity above",
                        )
                    } else {
                        local_entity_map.remove_by_remote_entity(remote_entity)
                    };
                    let world_entity = spawner.global_entity_to_entity(global_entity).expect(
                        "global_entity resolved from a known remote entity must have a live spawner entity",
                    );

                    // Contract entity-ownership-03: refuse before any
                    // component removal or world despawn is applied.
                    if !write_checker(global_entity) {
                        continue;
                    }
                    if let Some(component_kinds) =
                        global_world_manager.component_kinds(global_entity)
                    {
                        for component_kind in component_kinds {
                            self.process_remove(
                                Some(id),
                                tick,
                                world,
                                local_entity_map,
                                remote_entity,
                                &world_entity,
                                component_kind,
                                write_checker,
                            );
                        }
                    }

                    if is_client {
                        local_entity_map.remove_by_remote_entity(remote_entity);
                    }
                    // Spec entity-replication-06b (Usher 113376 item 3): the
                    // lifetime ends here -- purge buffered entries for this id
                    // and tombstone it so late packets read as ended-lifetime.
                    self.waitlist.despawn_entity(remote_entity);
                    world.despawn_entity(&world_entity);

                    self.incoming_events
                        .push((Some(id), EntityEvent::Despawn(tick, global_entity)));
                }
                EntityMessage::InsertComponent(remote_entity, component_kind) => {
                    let local_entity = remote_entity.copy_to_owned();
                    // Consume this tick's own payload: inserts are never
                    // collapsed, so match the exact (tick, entity, kind) entry.
                    let position = incoming_components.iter().position(
                        |(entry_tick, entry_entity, entry_kind, _)| {
                            *entry_tick == tick
                                && *entry_entity == local_entity
                                && *entry_kind == component_kind
                        },
                    );
                    // [115662-8] common-02: the message and its payload ride
                    // separate buffers a rogue peer can desync. A missing
                    // payload drops the insert instead of panicking; honest
                    // paired inserts still hit the lookup above.
                    let Some(position) = position else {
                        malformed_drop_warn(format!(
                            "dropping InsertComponent with no payload: \
                             (tick {tick:?}, entity {local_entity:?}, kind {component_kind:?})"
                        ));
                        continue;
                    };
                    let (_, _, _, component) = incoming_components.remove(position);

                    if let Some(&global_entity) =
                        local_entity_map.global_entity_from_remote(remote_entity)
                    {
                        let world_entity = spawner.global_entity_to_entity(global_entity).expect(
                            "global_entity resolved from a known remote entity must have a live spawner entity",
                        );

                        self.process_insert(InsertParams {
                            tick,
                            command_id: id,
                            world,
                            converter: local_entity_map,
                            entity: remote_entity,
                            world_entity: &world_entity,
                            component,
                            component_kind,
                            write_checker,
                        });
                    } else {
                        // entity may have despawned on disconnect or something similar?
                        warn!("received InsertComponent message for nonexistant entity");
                    }
                }
                EntityMessage::RemoveComponent(remote_entity, component_kind) => {
                    // [115662-5] common-02: same guard as the Despawn arm
                    // above — no mapping drops the remove instead of
                    // panicking in the lookup below.
                    if !local_entity_map.contains_remote_entity(remote_entity) {
                        malformed_drop_warn(format!(
                            "dropping RemoveComponent for unmapped remote entity {remote_entity:?}"
                        ));
                        continue;
                    }
                    let global_entity = local_entity_map
                        .global_entity_from_remote(remote_entity)
                        .expect(
                            "remote_entity was confirmed mapped by contains_remote_entity above",
                        );
                    let world_entity = spawner.global_entity_to_entity(*global_entity).expect(
                        "global_entity resolved from a known remote entity must have a live spawner entity",
                    );
                    self.process_remove(
                        Some(id),
                        tick,
                        world,
                        local_entity_map,
                        remote_entity,
                        &world_entity,
                        component_kind,
                        write_checker,
                    );
                }
                EntityMessage::Noop => {
                    // do nothing
                }
                EntityMessage::SetAuthority(_, remote_entity, auth_status) => {
                    // Update the stored auth status so get_entity_auth_status() reflects the new value
                    self.remote_engine
                        .receive_set_auth_status(remote_entity, auth_status);
                    let Some(global_entity) =
                        local_entity_map.global_entity_from_remote(remote_entity)
                    else {
                        continue;
                    };
                    self.incoming_events
                        .push((None, EntityEvent::SetAuthority(*global_entity, auth_status)));
                }
                msg => {
                    // let msg_type = msg.get_type();
                    if let Some(event) = msg.to_event(local_entity_map, tick) {
                        self.incoming_events.push((Some(id), event));
                    }
                }
            }
        }
    }

    fn process_insert<E: Copy + Eq + Hash + Send + Sync, W: WorldMutType<E>>(
        &mut self,
        params: InsertParams<'_, '_, E, W>,
    ) {
        let InsertParams {
            tick,
            command_id,
            world,
            converter,
            entity,
            world_entity,
            component,
            component_kind,
            write_checker,
        } = params;
        if let Some(remote_entity_set) = component.relations_waiting() {
            self.waitlist.waitlist_queue_entity(
                &self.remote_engine,
                entity,
                command_id,
                tick,
                component,
                component_kind,
                &remote_entity_set,
            );
        } else {
            self.finish_insert(InsertParams {
                tick,
                command_id,
                world,
                converter,
                entity,
                world_entity,
                component,
                component_kind,
                write_checker,
            });
        }
    }

    #[expect(
        clippy::expect_used,
        reason = "entity is already known-mapped by every caller (InsertComponent arm checks contains_remote_entity; process_waitlist_messages checks remote_entity_to_global_entity) before reaching finish_insert"
    )]
    fn finish_insert<E: Copy + Eq + Hash + Send + Sync, W: WorldMutType<E>>(
        &mut self,
        params: InsertParams<'_, '_, E, W>,
    ) {
        let InsertParams {
            tick,
            command_id,
            world,
            converter,
            entity,
            world_entity,
            component,
            component_kind,
            write_checker,
        } = params;
        // let name = component.name();
        // info!(
        //     "Remote World Manager: finish inserting component {:?} for entity {:?}",
        //     &name, global_entity
        // );

        let global_entity = converter
            .remote_entity_to_global_entity(entity)
            .expect("entity is already known-mapped by every caller of finish_insert");

        // Contract entity-ownership-03: refuse the insert before any world
        // mutation when the sender may not write this entity.
        if !write_checker(global_entity) {
            return;
        }
        world.insert_boxed_component(world_entity, component);

        self.incoming_events.push((
            Some(command_id),
            EntityEvent::InsertComponent(tick, global_entity, component_kind),
        ));
    }

    /// Same per-message apply context as `process_insert`; same reason for
    /// the allow.
    #[expect(
        clippy::too_many_arguments,
        reason = "the transport operation carries independently typed protocol and world state"
    )]
    fn process_remove<E: Copy + Eq + Hash + Send + Sync, W: WorldMutType<E>>(
        &mut self,
        command_id: Option<MessageIndex>,
        tick: Tick,
        world: &mut W,
        converter: &dyn LocalEntityAndGlobalEntityConverter,
        entity: RemoteEntity,
        world_entity: &E,
        component_kind: ComponentKind,
        write_checker: &dyn Fn(GlobalEntity) -> bool,
    ) {
        // Contract entity-ownership-03: refuse before any world mutation
        // when the sender may not write this entity. Unresolvable entities
        // keep the previous silent-skip behavior.
        let Ok(global_entity) = converter.remote_entity_to_global_entity(entity) else {
            return;
        };
        if !write_checker(global_entity) {
            return;
        }
        if self.waitlist.process_remove(entity, component_kind) {
            return;
        }
        // Remove from world
        if let Some(component) = world.remove_component_of_kind(world_entity, component_kind) {
            // Send out event
            self.incoming_events.push((
                command_id,
                EntityEvent::RemoveComponent(tick, global_entity, component),
            ));
        }
    }

    fn process_waitlist_messages<E: Copy + Eq + Hash + Send + Sync, W: WorldMutType<E>>(
        &mut self,
        local_converter: &dyn LocalEntityAndGlobalEntityConverter,
        world_converter: &dyn EntityAndGlobalEntityConverter<E>,
        world: &mut W,
        write_checker: &dyn Fn(GlobalEntity) -> bool,
        now: &Instant,
    ) {
        for (command_id, tick, entity, component_kind, component) in
            self.waitlist.entities_to_insert(now, local_converter)
        {
            // The target entity may have despawned while the component sat
            // in the waitlist (e.g. an avatar's despawn racing a waitlisted
            // AssetRef insert) — `RemoteWorldWaitlist::despawn_entity` does
            // not purge queued inserts, so a ready item can reference a
            // dead entity. The insert is moot then: drop it.
            let Ok(global_entity) = local_converter.remote_entity_to_global_entity(entity) else {
                continue;
            };
            let Ok(world_entity) = world_converter.global_entity_to_entity(global_entity) else {
                continue;
            };
            self.finish_insert(InsertParams {
                tick,
                command_id,
                world,
                converter: local_converter,
                entity,
                world_entity: &world_entity,
                component,
                component_kind,
                write_checker,
            });
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "the write checker joins the independently borrowed transport state this step already carries"
    )]
    fn process_updates<E: Copy + Eq + Hash + Send + Sync, W: WorldMutType<E>>(
        &mut self,
        local_converter: &dyn LocalEntityAndGlobalEntityConverter,
        world_converter: &dyn EntityAndGlobalEntityConverter<E>,
        component_kinds: &ComponentKinds,
        world: &mut W,
        write_checker: &dyn Fn(GlobalEntity) -> bool,
        now: &Instant,
        incoming_updates: Vec<(Tick, OwnedLocalEntity, PendingComponentUpdate)>,
    ) {
        self.process_ready_updates(
            local_converter,
            world_converter,
            component_kinds,
            world,
            write_checker,
            incoming_updates,
        );
        self.process_waitlist_updates(local_converter, world_converter, world, write_checker, now);
        self.process_self_waitlist_updates(
            local_converter,
            world_converter,
            world,
            write_checker,
            now,
        );
    }

    /// Process component updates from raw bits for a given entity
    #[expect(
        clippy::expect_used,
        reason = "local_entity is returned by self.waitlist.process_ready_updates, which only yields entities it already resolved through this same converter"
    )]
    fn process_ready_updates<WE: Copy + Eq + Hash + Send + Sync, W: WorldMutType<WE>>(
        &mut self,
        local_converter: &dyn LocalEntityAndGlobalEntityConverter,
        world_converter: &dyn EntityAndGlobalEntityConverter<WE>,
        component_kinds: &ComponentKinds,
        world: &mut W,
        write_checker: &dyn Fn(GlobalEntity) -> bool,
        incoming_updates: Vec<(Tick, OwnedLocalEntity, PendingComponentUpdate)>,
    ) {
        for (tick, local_entity, component_kind) in self.waitlist.process_ready_updates(
            &self.remote_engine,
            local_converter,
            world_converter,
            component_kinds,
            world,
            write_checker,
            incoming_updates,
        ) {
            let global_entity = local_converter
                .owned_entity_to_global_entity(local_entity)
                .expect("local_entity came from this same converter via self.waitlist.process_ready_updates");
            self.incoming_events.push((
                None,
                EntityEvent::UpdateComponent(tick, global_entity, component_kind),
            ));
        }
    }

    #[expect(
        clippy::expect_used,
        reason = "remote_entity is returned by self.waitlist.process_waitlist_updates, which only yields entities it already resolved through this same converter"
    )]
    fn process_waitlist_updates<E: Copy + Eq + Hash + Send + Sync, W: WorldMutType<E>>(
        &mut self,
        local_converter: &dyn LocalEntityAndGlobalEntityConverter,
        world_converter: &dyn EntityAndGlobalEntityConverter<E>,
        world: &mut W,
        write_checker: &dyn Fn(GlobalEntity) -> bool,
        now: &Instant,
    ) {
        for (tick, remote_entity, component_kind) in self.waitlist.process_waitlist_updates(
            local_converter,
            world_converter,
            world,
            write_checker,
            now,
        ) {
            let global_entity = local_converter
                .remote_entity_to_global_entity(remote_entity)
                .expect("remote_entity came from this same converter via self.waitlist.process_waitlist_updates");
            self.incoming_events.push((
                None,
                EntityEvent::UpdateComponent(tick, global_entity, component_kind),
            ));
        }
    }

    /// Emit `UpdateComponent` events for updates that were buffered waiting on
    /// their own target entity to spawn, and have now been applied. Mirrors
    /// `process_waitlist_updates`.
    #[expect(
        clippy::expect_used,
        reason = "remote_entity is returned by self.waitlist.process_self_waitlist_updates, which only yields entities it already resolved through this same converter"
    )]
    fn process_self_waitlist_updates<E: Copy + Eq + Hash + Send + Sync, W: WorldMutType<E>>(
        &mut self,
        local_converter: &dyn LocalEntityAndGlobalEntityConverter,
        world_converter: &dyn EntityAndGlobalEntityConverter<E>,
        world: &mut W,
        write_checker: &dyn Fn(GlobalEntity) -> bool,
        now: &Instant,
    ) {
        for (tick, remote_entity, component_kind) in self.waitlist.process_self_waitlist_updates(
            local_converter,
            world_converter,
            world,
            write_checker,
            now,
        ) {
            let global_entity = local_converter
                .remote_entity_to_global_entity(remote_entity)
                .expect("remote_entity came from this same converter via self.waitlist.process_self_waitlist_updates");
            self.incoming_events.push((
                None,
                EntityEvent::UpdateComponent(tick, global_entity, component_kind),
            ));
        }
    }

    pub(crate) fn force_drain_entity_buffers(&mut self, remote_entity: RemoteEntity) {
        let Some(channel) = self.remote_engine.get_world_mut().get_mut(&remote_entity) else {
            panic!("Cannot force-drain non-existent entity");
        };
        channel.force_drain_all_buffers();
    }

    pub(crate) fn extract_component_kinds(
        &self,
        remote_entity: RemoteEntity,
    ) -> HashSet<ComponentKind> {
        let Some(channel) = self.remote_engine.get_world().get(&remote_entity) else {
            panic!("Cannot extract component kinds from non-existent entity");
        };
        channel.extract_inserted_component_kinds()
    }

    pub(crate) fn remove_entity_channel(
        &mut self,
        remote_entity: RemoteEntity,
    ) -> RemoteEntityChannel {
        self.remote_engine.remove_entity_channel(&remote_entity)
    }

    pub(crate) fn insert_entity_channel(
        &mut self,
        remote_entity: RemoteEntity,
        channel: RemoteEntityChannel,
    ) {
        self.remote_engine
            .insert_entity_channel(remote_entity, channel);
    }

    #[cfg(test)]
    pub(crate) fn has_entity_channel(&self, remote_entity: RemoteEntity) -> bool {
        self.remote_engine.has_entity(&remote_entity)
    }

    pub(crate) fn get_entity_channel_mut(
        &mut self,
        remote_entity: RemoteEntity,
    ) -> Option<&mut RemoteEntityChannel> {
        self.remote_engine.get_entity_channel_mut(&remote_entity)
    }

    /// See [`RemoteEngine::flush_entity_channel`] — surfaces messages a
    /// migration upgrade released from the channel's pre-spawn buffers.
    pub(crate) fn flush_entity_channel(&mut self, remote_entity: RemoteEntity) {
        self.remote_engine.flush_entity_channel(remote_entity);
    }

    /// Returns the current authority status for `entity`'s remote channel, if one exists.
    #[must_use]
    pub fn get_entity_auth_status(&self, entity: RemoteEntity) -> Option<EntityAuthStatus> {
        self.remote_engine.get_entity_auth_status(&entity)
    }

    /// Queues `command` directly onto the remote engine's outgoing command buffer for reliable
    /// transmission to the server.  Only call this for intentional client-initiated despawns of
    /// server-created entities where the client holds Granted authority.
    pub fn push_outgoing_despawn(&mut self, command: EntityCommand) {
        self.remote_engine.push_outgoing_despawn(command);
    }
}

impl InScopeEntities<RemoteEntity> for RemoteWorldManager {
    fn has_entity(&self, entity: RemoteEntity) -> bool {
        self.remote_engine.has_entity(&entity)
    }
}

#[cfg(test)]
mod remote_world_manager_tests {
    use super::*;

    use crate::{
        bigmap::BigMapKey,
        world::entity::error::EntityDoesNotExistError,
        world::{
            test_support::TestGwm,
            test_world::{remote_component, TestSpawner, TestWorld},
        },
        EntityMessageType, Property,
    };

    #[derive(Replicate)]
    struct Ghost {
        value: Property<u8>,
    }

    /// A second kind, so "the channel does not carry this component" can be
    /// asked without inventing an entity for it.
    #[derive(Replicate)]
    struct Wraith {
        value: Property<u8>,
    }

    fn kinds() -> ComponentKinds {
        let mut kinds = ComponentKinds::new();
        kinds.add_component::<Ghost>();
        kinds
    }

    fn ghost() -> ComponentKind {
        ComponentKind::of::<Ghost>()
    }

    fn remote(id: u16) -> RemoteEntity {
        RemoteEntity::new(id as u32)
    }

    /// Everything `take_incoming_events` needs, plus the message index counter
    /// the remote engine orders by.
    struct Fixture {
        manager: RemoteWorldManager,
        spawner: TestSpawner,
        gwm: TestGwm,
        map: LocalEntityMap,
        kinds: ComponentKinds,
        world: TestWorld,
        next_index: MessageIndex,
    }

    impl Fixture {
        fn new(host_type: HostType) -> Self {
            let kinds = kinds();
            Self {
                manager: RemoteWorldManager::new(host_type, 1),
                spawner: TestSpawner::new(),
                gwm: TestGwm::new(&kinds),
                map: LocalEntityMap::new(host_type),
                kinds,
                world: TestWorld::new(),
                next_index: 0,
            }
        }

        /// Feeds tick-tagged `messages` through the manager and returns the
        /// (wire id, event) pairs raised. The manager tags every
        /// message-sourced event with the `CommandId` it rode in on.
        fn deliver(
            &mut self,
            messages: Vec<(Tick, EntityMessage<RemoteEntity>)>,
        ) -> Vec<(Option<MessageIndex>, EntityEvent)> {
            self.deliver_with(messages, &mut Vec::new())
        }

        fn deliver_with(
            &mut self,
            messages: Vec<(Tick, EntityMessage<RemoteEntity>)>,
            incoming_components: &mut Vec<(
                Tick,
                OwnedLocalEntity,
                ComponentKind,
                Box<dyn Replicate>,
            )>,
        ) -> Vec<(Option<MessageIndex>, EntityEvent)> {
            let indexed = messages
                .into_iter()
                .map(|(tick, message)| {
                    let index = self.next_index;
                    self.next_index += 1;
                    (index, tick, message)
                })
                .collect();
            self.manager.take_incoming_events(
                &mut self.spawner,
                &self.gwm,
                &mut self.map,
                &self.kinds,
                &mut self.world,
                &Instant::now(),
                incoming_components,
                Vec::new(),
                indexed,
            )
        }

        /// Feeds `messages` straight to the apply arms, bypassing the remote
        /// engine's per-entity channel. The channel parks pre-spawn messages
        /// and swallows same-lifetime duplicates before the arms ever see
        /// them, so arm-level guards (mapping gone via migration cleanup or
        /// an earlier despawn in the same drain) are only reachable this way.
        fn deliver_direct(
            &mut self,
            messages: Vec<(Tick, EntityMessage<RemoteEntity>)>,
        ) -> Vec<(Option<MessageIndex>, EntityEvent)> {
            let indexed = messages
                .into_iter()
                .map(|(tick, message)| {
                    let index = self.next_index;
                    self.next_index += 1;
                    (index, tick, message)
                })
                .collect();
            self.manager.process_ready_messages(
                &mut self.spawner,
                &self.gwm,
                &mut self.map,
                &mut self.world,
                &|_| true,
                &mut Vec::new(),
                indexed,
            );
            std::mem::take(&mut self.manager.incoming_events)
        }

        /// Feeds `updates` through the manager with no messages.
        fn deliver_updates(
            &mut self,
            updates: Vec<(Tick, OwnedLocalEntity, PendingComponentUpdate)>,
        ) -> Vec<(Option<MessageIndex>, EntityEvent)> {
            self.manager.take_incoming_events(
                &mut self.spawner,
                &self.gwm,
                &mut self.map,
                &self.kinds,
                &mut self.world,
                &Instant::now(),
                &mut Vec::new(),
                updates,
                Vec::new(),
            )
        }

        /// Spawns `entity` remotely and gives it a Ghost, which is the state
        /// every later message assumes.
        fn spawn_with_ghost(&mut self, entity: RemoteEntity) -> GlobalEntity {
            let mut components: Vec<(Tick, OwnedLocalEntity, ComponentKind, Box<dyn Replicate>)> =
                Vec::new();
            components.push((
                0,
                entity.copy_to_owned(),
                ghost(),
                remote_component(&self.kinds, &Ghost::new_complete(1)),
            ));
            self.deliver_with(
                vec![
                    (0, EntityMessage::Spawn(entity)),
                    (0, EntityMessage::InsertComponent(entity, ghost())),
                ],
                &mut components,
            );
            let global = *self
                .map
                .global_entity_from_remote(entity)
                .expect("the spawn must have mapped the entity");
            self.gwm.declare_kinds(global, vec![ghost()]);
            global
        }
    }

    /// `EntityEvent` carries a boxed component and so is neither `Debug` nor
    /// `PartialEq`. Its type and subject are what the tests are about.
    fn summarize(
        events: &[(Option<MessageIndex>, EntityEvent)],
    ) -> Vec<(Option<EntityMessageType>, GlobalEntity)> {
        events
            .iter()
            .map(|(_, event)| (event.to_type(), event.entity()))
            .collect()
    }

    #[test]
    fn a_spawn_message_maps_the_entity_and_raises_a_spawn_event() {
        let mut fixture = Fixture::new(HostType::Client);
        let events = fixture.deliver(vec![(1, EntityMessage::Spawn(remote(1)))]);

        let global = *fixture
            .map
            .global_entity_from_remote(remote(1))
            .expect("a spawned entity must be mapped");
        assert_eq!(
            summarize(&events),
            vec![(Some(EntityMessageType::Spawn), global)],
        );
    }

    #[test]
    fn inserting_a_component_puts_it_in_the_world_and_raises_an_event() {
        let mut fixture = Fixture::new(HostType::Client);
        let global = fixture.spawn_with_ghost(remote(1));

        assert_eq!(
            *fixture
                .world
                .value_of::<Ghost>(&BigMapKey::to_u64(&global))
                .expect("the component must have reached the world")
                .value,
            1,
        );
    }

    #[test]
    fn a_component_for_an_entity_that_was_never_spawned_is_dropped() {
        let mut fixture = Fixture::new(HostType::Client);
        let mut components: Vec<(Tick, OwnedLocalEntity, ComponentKind, Box<dyn Replicate>)> =
            Vec::new();
        components.push((
            1,
            remote(1).copy_to_owned(),
            ghost(),
            remote_component(&kinds(), &Ghost::new_complete(1)),
        ));

        let events = fixture.deliver_with(
            vec![(1, EntityMessage::InsertComponent(remote(1), ghost()))],
            &mut components,
        );

        assert!(
            summarize(&events).is_empty(),
            "a component for an unknown entity must not raise an insert event",
        );
    }

    // ---- [115662-5] RED: a Despawn naming an entity with no mapping.
    // Direct arm delivery: the engine channel parks pre-spawn messages, so
    // the public path buffers this instead of panicking; the arm guard
    // covers mapping-removal races (migration cleanup, an earlier despawn
    // in the same drain). Pre-fix the lookup unwraps and panics.
    #[test]
    fn despawn_for_an_unmapped_entity_is_dropped() {
        // common-02: remote input must not panic. An unmapped despawn
        // carries nothing to tear down, so it raises no event.
        let mut fixture = Fixture::new(HostType::Client);
        let events = fixture.deliver_direct(vec![(1, EntityMessage::Despawn(remote(9)))]);
        assert!(
            summarize(&events).is_empty(),
            "a despawn for an unmapped entity must raise no event",
        );
    }

    // ---- [115662-5] RED: a RemoveComponent naming an entity with no
    // mapping. Same direct-arm shape as the despawn above.
    #[test]
    fn remove_component_for_an_unmapped_entity_is_dropped() {
        // common-02: remote input must not panic. An unmapped remove
        // carries nothing to process, so it raises no event.
        let mut fixture = Fixture::new(HostType::Client);
        let events = fixture.deliver_direct(vec![(
            1,
            EntityMessage::RemoveComponent(remote(9), ghost()),
        )]);
        assert!(
            summarize(&events).is_empty(),
            "a remove for an unmapped entity must raise no event",
        );
    }

    // ---- [115662-8] RED: a rogue re-insert whose component payload never
    // arrived. The payload and the message ride separate buffers a rogue
    // peer can desync: the ghost is inserted with its payload at tick 0,
    // removed at tick 1, then re-inserted at tick 2 with no payload. The
    // component channel forwards the re-insert (no longer inserted) and
    // pre-fix the missing entry panics. Honest paired inserts are
    // untouched: the lookup succeeds and the flow is identical.
    #[test]
    fn insert_component_without_its_payload_is_dropped() {
        // common-02: remote input must not panic. A payload-less insert
        // carries nothing to apply, so it raises no event.
        let mut fixture = Fixture::new(HostType::Client);
        fixture.spawn_with_ghost(remote(1));
        let removed = fixture.deliver(vec![(
            1,
            EntityMessage::RemoveComponent(remote(1), ghost()),
        )]);
        assert_eq!(
            summarize(&removed).len(),
            1,
            "setup: the tick-1 remove must apply so the tick-2 insert forwards",
        );
        let events = fixture.deliver_with(
            vec![(2, EntityMessage::InsertComponent(remote(1), ghost()))],
            &mut Vec::new(),
        );
        assert!(
            summarize(&events).is_empty(),
            "a payload-less insert must raise no event",
        );
    }

    // ---- [115662-5] RED: the same entity despawned twice in one drain.
    // Direct arm delivery: the engine channel swallows same-lifetime
    // duplicates, so the public path never shows the arm two despawns; the
    // arm guard covers the second despawn after the first removed the
    // mapping. Pre-fix the second unwraps and panics.
    #[test]
    fn repeated_despawn_of_the_same_entity_is_dropped() {
        // common-02: remote input must not panic. A duplicate despawn is a
        // no-op: exactly one spawn and one despawn event for the drain.
        let mut fixture = Fixture::new(HostType::Client);
        let events = fixture.deliver_direct(vec![
            (1, EntityMessage::Spawn(remote(1))),
            (2, EntityMessage::Despawn(remote(1))),
            (2, EntityMessage::Despawn(remote(1))),
        ]);
        assert_eq!(
            summarize(&events).len(),
            2,
            "a duplicate despawn must not raise a second despawn event",
        );
    }

    /// Window test (Usher 40933/40949): one receive window carries entity 1's
    /// insert at tick T and its remove at tick T+1, plus entity 2's spawn at
    /// tick T+2. All three must arrive as separate events, each with its own
    /// tick, in order — never collapsed last-wins.
    #[test]
    fn insert_then_remove_then_spawn_in_one_window_keep_per_tick_order() {
        let mut fixture = Fixture::new(HostType::Client);

        // Entity 1: spawn only (no insert), so the window's insert is a real
        // toggle rather than a duplicate.
        let setup = fixture.deliver(vec![(5, EntityMessage::Spawn(remote(1)))]);
        let global_1 = *fixture
            .map
            .global_entity_from_remote(remote(1))
            .expect("entity 1 must be mapped after its spawn");
        assert!(
            matches!(&setup[0].1, EntityEvent::Spawn(5, entity) if *entity == global_1),
            "setup spawn must already carry its tick",
        );
        fixture.gwm.declare_kinds(global_1, vec![ghost()]);

        let component = remote_component(&fixture.kinds, &Ghost::new_complete(7));
        let mut components = vec![(10, remote(1).copy_to_owned(), ghost(), component)];
        let events = fixture.deliver_with(
            vec![
                (10, EntityMessage::InsertComponent(remote(1), ghost())),
                (11, EntityMessage::RemoveComponent(remote(1), ghost())),
                (12, EntityMessage::Spawn(remote(2))),
            ],
            &mut components,
        );

        let global_2 = *fixture
            .map
            .global_entity_from_remote(remote(2))
            .expect("entity 2 must be mapped after its spawn");
        assert_eq!(events.len(), 3, "no existence event may be dropped");
        assert!(
            matches!(&events[0].1, EntityEvent::InsertComponent(10, entity, kind)
                if *entity == global_1 && *kind == ghost()),
            "insert must arrive first, stamped with tick 10",
        );
        assert!(
            matches!(&events[1].1, EntityEvent::RemoveComponent(11, entity, _)
                if *entity == global_1),
            "remove must arrive second, stamped with tick 11",
        );
        assert!(
            matches!(&events[2].1, EntityEvent::Spawn(12, entity) if *entity == global_2),
            "spawn must arrive third, stamped with tick 12",
        );
    }

    /// Window test (Usher 40949): a short-lived projectile — entity spawned
    /// at tick T and despawned at tick T+1 inside one receive — must reach
    /// the app as two events, each with its own tick.
    #[test]
    fn spawn_then_despawn_in_one_window_arrive_as_two_ticked_events() {
        let mut fixture = Fixture::new(HostType::Client);

        let events = fixture.deliver(vec![
            (20, EntityMessage::Spawn(remote(3))),
            (21, EntityMessage::Despawn(remote(3))),
        ]);

        assert_eq!(events.len(), 2, "spawn and despawn must both survive");
        // The despawn cleans the entity map in the same window, so the
        // Spawn event itself — not the map — is what names the entity.
        let global_3 = events[0].1.entity();
        assert!(
            matches!(&events[0].1, EntityEvent::Spawn(20, entity) if *entity == global_3),
            "spawn must arrive first, stamped with tick 20",
        );
        // Entity 3 holds no components, so its despawn raises no
        // RemoveComponent events — only the despawn itself, stamped 21.
        assert!(
            matches!(&events[1].1, EntityEvent::Despawn(21, entity) if *entity == global_3),
            "despawn must arrive second, stamped with tick 21",
        );
    }

    /// nydus-dm9 Fix3 RED (Ada 181408 point 3): a scope re-entry must
    /// carry its own packet tick, not the message's sub-command id and
    /// not the client's last-applied entity tick, or the two evidence
    /// streams can never agree. The cycle goes through Unpublish first
    /// because a client's remote channel starts `Published`: a bare
    /// Publish for it is an illegal transition and the channel drops it,
    /// the same way it discards a duplicate Spawn. Honest servers only
    /// Publish after an Unpublish.
    #[test]
    fn publish_arrives_stamped_with_its_packet_tick() {
        let mut fixture = Fixture::new(HostType::Client);
        let global_1 = fixture.spawn_with_ghost(remote(1));

        // Scope leave rides tick 5: the stamp must be 5.
        let events = fixture.deliver(vec![(5, EntityMessage::Unpublish(0, remote(1)))]);
        assert_eq!(events.len(), 1, "unpublish must raise exactly one event");
        assert!(
            matches!(&events[0].1, EntityEvent::Unpublish(5, entity) if *entity == global_1),
            "unpublish must arrive stamped with tick 5",
        );

        // Scope re-entry rides tick 9 alone: the stamp must be 9 even
        // though the last applied entity tick is older. Sub-command id 1:
        // the auth receiver sequences sub-commands per entity, so a
        // second sub-id 0 would park behind the Unpublish above.
        let events = fixture.deliver(vec![(9, EntityMessage::Publish(1, remote(1)))]);
        assert_eq!(events.len(), 1, "publish must raise exactly one event");
        assert!(
            matches!(&events[0].1, EntityEvent::Publish(9, entity) if *entity == global_1),
            "publish must arrive stamped with tick 9",
        );
    }

    #[test]
    fn removing_a_component_raises_an_event_carrying_the_value_it_had() {
        let mut fixture = Fixture::new(HostType::Client);
        let global = fixture.spawn_with_ghost(remote(1));

        let events = fixture.deliver(vec![(
            1,
            EntityMessage::RemoveComponent(remote(1), ghost()),
        )]);

        assert_eq!(
            summarize(&events),
            vec![(Some(EntityMessageType::RemoveComponent), global)],
        );
        let (_, EntityEvent::RemoveComponent(_, _, component)) = &events[0] else {
            panic!("expected a RemoveComponent event");
        };
        assert_eq!(component.kind(), ghost());
        assert!(
            fixture
                .world
                .value_of::<Ghost>(&BigMapKey::to_u64(&global))
                .is_none(),
            "the component must be gone from the world, not just reported",
        );
    }

    /// The client fires RemoveComponent for each of a despawned entity's
    /// components; the server does not, because `world_server.rs` has already
    /// fired them synthetically before the despawn reaches here. The mapping
    /// removal order is what makes the difference: the client reads the
    /// mapping first and drops it afterwards, the server drops it up front so
    /// the converter lookup in `process_remove` fails and the event is
    /// skipped.
    #[test]
    fn a_client_reports_the_components_a_despawn_takes_with_it() {
        let mut fixture = Fixture::new(HostType::Client);
        let global = fixture.spawn_with_ghost(remote(1));

        let events = fixture.deliver(vec![(1, EntityMessage::Despawn(remote(1)))]);

        assert_eq!(
            summarize(&events),
            vec![
                (Some(EntityMessageType::RemoveComponent), global),
                (Some(EntityMessageType::Despawn), global),
            ],
        );
        assert!(
            !fixture.map.contains_remote_entity(remote(1)),
            "the mapping must be dropped once the despawn is done with it",
        );
    }

    #[test]
    fn a_server_reports_only_the_despawn_because_the_removals_already_fired() {
        let mut fixture = Fixture::new(HostType::Server);
        let global = fixture.spawn_with_ghost(remote(1));

        let events = fixture.deliver(vec![(1, EntityMessage::Despawn(remote(1)))]);

        assert_eq!(
            summarize(&events),
            vec![(Some(EntityMessageType::Despawn), global)],
            "firing removals here would double-remove records world_server \
             has already cleaned up",
        );
        assert!(!fixture.map.contains_remote_entity(remote(1)));
    }

    #[test]
    fn a_noop_message_raises_nothing() {
        let mut fixture = Fixture::new(HostType::Client);
        let events = fixture.deliver(vec![(1, EntityMessage::Noop)]);
        assert!(summarize(&events).is_empty());
    }

    /// Everything the manager does not handle specially is turned into an
    /// event by `EntityMessage::to_event`, which resolves the entity through
    /// the map. The message still has to survive the entity channel's auth
    /// gate to get here, so this uses the two that a spawned, undelegated
    /// entity accepts.
    #[test]
    fn a_message_with_no_special_handling_becomes_its_own_event() {
        for (message, expected) in [
            (
                EntityMessage::EnableDelegation(0, remote(1)),
                EntityMessageType::EnableDelegation,
            ),
            (
                EntityMessage::Unpublish(0, remote(1)),
                EntityMessageType::Unpublish,
            ),
        ] {
            let mut fixture = Fixture::new(HostType::Client);
            let global = fixture.spawn_with_ghost(remote(1));

            let events = fixture.deliver(vec![(1, message)]);

            assert_eq!(summarize(&events), vec![(Some(expected), global)]);
        }
    }

    // -- what a delegated client may update ---------------------------------

    /// `is_component_updatable` gates whether a client may write to a
    /// component it does not own. Every one of its five refusals returns the
    /// same `false`, so each has to be reached on its own.
    #[test]
    fn only_an_authed_entitys_own_components_are_updatable() {
        let mut fixture = Fixture::new(HostType::Client);
        let global = fixture.spawn_with_ghost(remote(1));
        let converter_map = {
            let mut map = LocalEntityMap::new(HostType::Client);
            map.insert_with_remote_entity(global, remote(1));
            map
        };

        assert!(
            !fixture.manager.is_component_updatable(
                converter_map.entity_converter(),
                global,
                ghost(),
            ),
            "an entity this peer has no authority over is not updatable",
        );

        fixture.manager.register_authed_entity(remote(1));
        assert!(
            fixture.manager.is_component_updatable(
                converter_map.entity_converter(),
                global,
                ghost(),
            ),
            "an authed entity's own component is updatable",
        );
        assert!(
            !fixture.manager.is_component_updatable(
                converter_map.entity_converter(),
                global,
                ComponentKind::of::<Wraith>(),
            ),
            "a component the channel does not carry is not updatable",
        );

        let unmapped = LocalEntityMap::new(HostType::Client);
        assert!(
            !fixture
                .manager
                .is_component_updatable(unmapped.entity_converter(), global, ghost()),
            "an entity with no remote address cannot be checked at all",
        );

        fixture.manager.deregister_authed_entity(remote(1));
        assert!(
            !fixture.manager.is_component_updatable(
                converter_map.entity_converter(),
                global,
                ghost(),
            ),
            "authority handed back must close the gate again",
        );
    }

    #[test]
    fn a_server_never_treats_a_component_as_remotely_updatable() {
        let mut fixture = Fixture::new(HostType::Server);
        let global = fixture.spawn_with_ghost(remote(1));
        let mut map = LocalEntityMap::new(HostType::Server);
        map.insert_with_remote_entity(global, remote(1));

        // The server has no authed set at all, so registering is a no-op
        // rather than an error.
        fixture.manager.register_authed_entity(remote(1));

        assert!(
            !fixture
                .manager
                .is_component_updatable(map.entity_converter(), global, ghost()),
            "only a client holds delegated authority over a remote entity",
        );
    }

    // -- commands going back out --------------------------------------------

    #[test]
    fn a_command_for_an_entity_that_left_scope_is_dropped_rather_than_sent() {
        let mut fixture = Fixture::new(HostType::Client);
        let global = fixture.spawn_with_ghost(remote(1));
        let empty = LocalEntityMap::new(HostType::Client);

        fixture
            .manager
            .send_entity_command(empty.entity_converter(), EntityCommand::Despawn(global));
        fixture.manager.send_auth_command(
            empty.entity_converter(),
            EntityCommand::Publish(None, global),
        );

        assert!(
            fixture.manager.take_outgoing_commands().is_empty(),
            "a command naming an entity with no remote address has nowhere to go",
        );
    }

    // -- things that arrive before what they depend on ----------------------

    use crate::EntityProperty;

    /// A component that points at another entity.
    #[derive(Replicate)]
    struct Haunt {
        value: Property<u8>,
        target: EntityProperty,
    }

    /// Addresses every entity as `referenced`'s HOST half, which reverses on
    /// the way out so the component lands on the wire naming a remote entity
    /// the receiver may not have yet.
    struct PointsAt {
        referenced: RemoteEntity,
    }

    impl LocalEntityAndGlobalEntityConverter for PointsAt {
        fn global_entity_to_host_entity(
            &self,
            _: GlobalEntity,
        ) -> Result<crate::HostEntity, EntityDoesNotExistError> {
            Err(EntityDoesNotExistError)
        }
        fn global_entity_to_remote_entity(
            &self,
            _: GlobalEntity,
        ) -> Result<RemoteEntity, EntityDoesNotExistError> {
            Ok(self.referenced)
        }
        fn global_entity_to_owned_entity(
            &self,
            _: GlobalEntity,
        ) -> Result<OwnedLocalEntity, EntityDoesNotExistError> {
            Ok(self.referenced.to_host().copy_to_owned())
        }
        fn host_entity_to_global_entity(
            &self,
            _: crate::HostEntity,
        ) -> Result<GlobalEntity, EntityDoesNotExistError> {
            Err(EntityDoesNotExistError)
        }
        fn static_host_entity_to_global_entity(
            &self,
            _: crate::HostEntity,
        ) -> Result<GlobalEntity, EntityDoesNotExistError> {
            Err(EntityDoesNotExistError)
        }
        fn remote_entity_to_global_entity(
            &self,
            _: RemoteEntity,
        ) -> Result<GlobalEntity, EntityDoesNotExistError> {
            Ok(GlobalEntity::from_u64(99))
        }
        fn apply_entity_redirect(&self, entity: OwnedLocalEntity) -> OwnedLocalEntity {
            entity
        }
    }

    impl crate::LocalEntityAndGlobalEntityConverterMut for PointsAt {
        fn get_or_reserve_entity(
            &mut self,
            _: GlobalEntity,
        ) -> Result<OwnedLocalEntity, EntityDoesNotExistError> {
            Ok(self.referenced.to_host().copy_to_owned())
        }
    }

    /// A `Haunt` pointing at *something*. Which entity it names on the wire is
    /// decided by the converter it is written through, not here.
    fn a_haunt(value: u8) -> Haunt {
        let mut component = Haunt::new_complete(value);
        component
            .target
            .set(&crate::world::test_world::IdentityConverter, &99);
        component
    }

    /// Serializes a `Haunt` naming `referenced` and reads it back through
    /// `converter`, so a component that names an entity the converter cannot
    /// resolve comes back still waiting on it.
    fn a_haunt_component_pointing_at(
        component_kinds: &ComponentKinds,
        value: u8,
        referenced: RemoteEntity,
        converter: &dyn LocalEntityAndGlobalEntityConverter,
    ) -> Box<dyn Replicate> {
        use naia_serde::{BitReader, BitWriter};

        let mut writer = BitWriter::new();
        a_haunt(value).write(component_kinds, &mut writer, &mut PointsAt { referenced });
        let bytes = writer.to_bytes();
        let mut reader = BitReader::new(&bytes);
        component_kinds
            .read(&mut reader, converter)
            .expect("a freshly written component should read back")
    }

    /// The same, as a wire update rather than a whole component.
    fn a_haunt_update_pointing_at(
        component_kinds: &ComponentKinds,
        value: u8,
        referenced: RemoteEntity,
    ) -> PendingComponentUpdate {
        use naia_serde::{BitReader, BitWriter};

        let component = a_haunt(value);
        let mut writer = BitWriter::new();
        ComponentKind::of::<Haunt>().ser(component_kinds, &mut writer);
        let mut diff_mask = crate::DiffMask::new(component.diff_mask_size());
        for index in 0..(diff_mask.byte_number() * 8) {
            diff_mask.set_bit(index, true);
        }
        component.write_update(&diff_mask, &mut writer, &mut PointsAt { referenced });

        let bytes = writer.to_bytes();
        let mut reader = BitReader::new(&bytes);
        component_kinds
            .read_create_update(&mut reader)
            .expect("a freshly written update should read back")
    }

    /// An insert whose component names an entity that has not arrived yet is
    /// held rather than applied, and lands when that entity spawns.
    #[test]
    fn a_component_naming_an_unknown_entity_waits_for_it() {
        let mut fixture = Fixture::new(HostType::Client);
        fixture.kinds.add_component::<Haunt>();
        let global = fixture.spawn_with_ghost(remote(1));

        let waiting = a_haunt_component_pointing_at(
            &fixture.kinds,
            5,
            remote(2),
            fixture.map.entity_converter(),
        );
        let mut components: Vec<(Tick, OwnedLocalEntity, ComponentKind, Box<dyn Replicate>)> =
            Vec::new();
        components.push((
            1,
            remote(1).copy_to_owned(),
            ComponentKind::of::<Haunt>(),
            waiting,
        ));

        let events = fixture.deliver_with(
            vec![(
                1,
                EntityMessage::InsertComponent(remote(1), ComponentKind::of::<Haunt>()),
            )],
            &mut components,
        );
        assert!(
            summarize(&events).is_empty(),
            "the component names an entity this peer has not seen",
        );

        let events = fixture.deliver(vec![(1, EntityMessage::Spawn(remote(2)))]);
        let spawned = *fixture.map.global_entity_from_remote(remote(2)).unwrap();
        assert_eq!(
            summarize(&events),
            vec![(Some(EntityMessageType::Spawn), spawned)]
        );

        // The connection tells the manager about the spawn separately: the
        // Spawn arm maps the entity, `spawn_entity` is what releases whatever
        // was waiting on it.
        fixture.manager.spawn_entity(remote(2));
        let events = fixture.deliver(Vec::new());
        assert_eq!(
            summarize(&events),
            vec![(Some(EntityMessageType::InsertComponent), global)],
            "the entity arriving must release the insert that was waiting on it",
        );
    }

    /// An update whose field names an entity that has not arrived yet is held
    /// the same way, and raises its UpdateComponent event on release.
    #[test]
    fn an_update_naming_an_unknown_entity_waits_for_it() {
        let mut fixture = Fixture::new(HostType::Client);
        fixture.kinds.add_component::<Haunt>();
        let global = fixture.spawn_with_ghost(remote(1));

        let present = a_haunt_component_pointing_at(
            &fixture.kinds,
            1,
            remote(1),
            fixture.map.entity_converter(),
        );
        let mut components: Vec<(Tick, OwnedLocalEntity, ComponentKind, Box<dyn Replicate>)> =
            Vec::new();
        components.push((
            1,
            remote(1).copy_to_owned(),
            ComponentKind::of::<Haunt>(),
            present,
        ));
        fixture.deliver_with(
            vec![(
                1,
                EntityMessage::InsertComponent(remote(1), ComponentKind::of::<Haunt>()),
            )],
            &mut components,
        );

        let update = a_haunt_update_pointing_at(&fixture.kinds, 5, remote(2));
        let events = fixture.deliver_updates(vec![(0, remote(1).copy_to_owned(), update)]);
        assert_eq!(
            summarize(&events),
            vec![(None, global)],
            "the half of the update that names nothing applies straight away",
        );

        fixture.deliver(vec![(1, EntityMessage::Spawn(remote(2)))]);
        fixture.manager.spawn_entity(remote(2));
        let events = fixture.deliver(Vec::new());
        assert_eq!(
            summarize(&events),
            vec![(None, global)],
            "the entity arriving must release the field that was waiting on it",
        );
    }

    /// An update that outruns its own entity's spawn is held until the spawn
    /// catches up — a separate queue from the one above.
    #[test]
    fn an_update_that_outruns_its_own_entitys_spawn_is_held() {
        let mut fixture = Fixture::new(HostType::Client);

        let update = crate::world::test_world::full_update(&kinds(), &Ghost::new_complete(9));
        let events = fixture.deliver_updates(vec![(0, remote(1).copy_to_owned(), update)]);
        assert!(
            summarize(&events).is_empty(),
            "there is no entity to apply the update to yet",
        );

        let global = fixture.spawn_with_ghost(remote(1));
        fixture.manager.spawn_entity(remote(1));
        let events = fixture.deliver_updates(Vec::new());
        assert_eq!(
            summarize(&events),
            vec![(None, global)],
            "the spawn must release the update that was waiting for it",
        );
    }

    /// Despawn purges relation-parked entries: after a same-id respawn,
    /// satisfying the old dependency must not release the stale insert.
    /// Contract: [entity-replication-06] (Usher 113376 item 3: 06b purge)
    #[test]
    fn despawn_purges_relation_parked_inserts_before_a_same_id_respawn() {
        let mut fixture = Fixture::new(HostType::Client);
        fixture.kinds.add_component::<Haunt>();
        fixture.spawn_with_ghost(remote(1));

        // Park a Haunt insert for 1 behind unknown dep 2.
        let waiting = a_haunt_component_pointing_at(
            &fixture.kinds,
            5,
            remote(2),
            fixture.map.entity_converter(),
        );
        let mut components: Vec<(Tick, OwnedLocalEntity, ComponentKind, Box<dyn Replicate>)> =
            Vec::new();
        components.push((
            1,
            remote(1).copy_to_owned(),
            ComponentKind::of::<Haunt>(),
            waiting,
        ));
        let events = fixture.deliver_with(
            vec![(
                1,
                EntityMessage::InsertComponent(remote(1), ComponentKind::of::<Haunt>()),
            )],
            &mut components,
        );
        assert!(
            summarize(&events).is_empty(),
            "the insert must park behind the unknown dep",
        );

        // Lifetime ends: purge + tombstone.
        fixture.deliver(vec![(2, EntityMessage::Despawn(remote(1)))]);

        // Same id respawns; the old dep arrives and releases are polled.
        // The purged insert must not come back.
        fixture.spawn_with_ghost(remote(1));
        fixture.deliver(vec![(3, EntityMessage::Spawn(remote(2)))]);
        fixture.manager.spawn_entity(remote(2));
        let events = fixture.deliver(Vec::new());
        assert!(
            summarize(&events)
                .iter()
                .all(|(kind, _)| *kind != Some(EntityMessageType::InsertComponent)),
            "the respawn must not inherit the purged insert",
        );
    }

    /// A Remove sent before its entity's Spawn belongs to no lifetime and
    /// dies with the epoch: the later Insert applies normally and the
    /// component is present. Contract: [entity-replication-06] (Usher
    /// 113376 item 4: 06d variant (a) -- park-then-apply across an epoch
    /// is not wanted; the channel's epoch barrier makes it unreachable).
    #[test]
    fn a_pre_spawn_remove_dies_with_the_epoch() {
        let mut fixture = Fixture::new(HostType::Client);

        // Remove for never-spawned 2: no lifetime owns it. Nothing
        // surfaces, nothing panics -- the channel holds it pre-spawn.
        let events = fixture.deliver(vec![(
            5,
            EntityMessage::RemoveComponent(remote(2), ghost()),
        )]);
        assert!(
            summarize(&events).is_empty(),
            "a pre-spawn remove surfaces nothing",
        );

        // Spawn maps 2 and the epoch drops the stale Remove; the Insert
        // applies normally and the component is present.
        let mut components: Vec<(Tick, OwnedLocalEntity, ComponentKind, Box<dyn Replicate>)> =
            Vec::new();
        components.push((
            7,
            remote(2).copy_to_owned(),
            ghost(),
            remote_component(&fixture.kinds, &Ghost::new_complete(5)),
        ));
        let events = fixture.deliver_with(
            vec![
                (6, EntityMessage::Spawn(remote(2))),
                (7, EntityMessage::InsertComponent(remote(2), ghost())),
            ],
            &mut components,
        );
        let global = *fixture
            .map
            .global_entity_from_remote(remote(2))
            .expect("spawn must have mapped 2");
        let kinds: Vec<Option<EntityMessageType>> = summarize(&events)
            .into_iter()
            .filter_map(|(kind, entity)| (entity == global).then_some(kind))
            .collect();
        assert_eq!(
            kinds,
            vec![
                Some(EntityMessageType::Spawn),
                Some(EntityMessageType::InsertComponent)
            ],
            "spawn maps, the insert applies, the epoch-stale remove is gone",
        );
        assert!(
            fixture.world.value_of::<Ghost>(&global.to_u64()).is_some(),
            "the component is present after the insert",
        );
    }

    /// A post-spawn Remove racing a relation-parked insert cancels the
    /// parked insert: the component ends up absent, with no panic and no
    /// Remove event (nothing materialized to remove).
    /// Contract: [entity-replication-06] (Usher 113376 item 4: 06d
    /// variant (b)).
    #[test]
    fn a_remove_racing_a_parked_insert_cancels_it() {
        let mut fixture = Fixture::new(HostType::Client);
        fixture.kinds.add_component::<Haunt>();
        fixture.spawn_with_ghost(remote(1));

        // Park a Haunt insert for 1 behind unknown dep 2.
        let waiting = a_haunt_component_pointing_at(
            &fixture.kinds,
            5,
            remote(2),
            fixture.map.entity_converter(),
        );
        let mut components: Vec<(Tick, OwnedLocalEntity, ComponentKind, Box<dyn Replicate>)> =
            Vec::new();
        components.push((
            1,
            remote(1).copy_to_owned(),
            ComponentKind::of::<Haunt>(),
            waiting,
        ));
        let events = fixture.deliver_with(
            vec![(
                1,
                EntityMessage::InsertComponent(remote(1), ComponentKind::of::<Haunt>()),
            )],
            &mut components,
        );
        assert!(
            summarize(&events).is_empty(),
            "the insert parks behind the unknown dep",
        );

        // Remove arrives while the insert is still parked: cancels it.
        let events = fixture.deliver(vec![(
            2,
            EntityMessage::RemoveComponent(remote(1), ComponentKind::of::<Haunt>()),
        )]);
        assert!(
            summarize(&events).is_empty(),
            "cancelling a parked insert surfaces nothing, and must not panic",
        );

        // The dep arrives and releases are polled: nothing comes back.
        fixture.deliver(vec![(3, EntityMessage::Spawn(remote(2)))]);
        fixture.manager.spawn_entity(remote(2));
        let events = fixture.deliver(Vec::new());
        assert!(
            summarize(&events)
                .iter()
                .all(|(kind, _)| *kind != Some(EntityMessageType::InsertComponent)),
            "the cancelled insert stays gone after the dep arrives",
        );
        let global = *fixture
            .map
            .global_entity_from_remote(remote(1))
            .expect("1 stays mapped");
        assert!(
            fixture.world.value_of::<Haunt>(&global.to_u64()).is_none(),
            "the component ends up absent",
        );
    }

    // -- the entity channels the connection reaches for ---------------------

    #[test]
    fn a_channel_exists_only_for_an_entity_the_peer_has_sent() {
        let mut fixture = Fixture::new(HostType::Client);
        fixture.spawn_with_ghost(remote(1));

        assert!(fixture.manager.has_entity_channel(remote(1)));
        assert!(!fixture.manager.has_entity_channel(remote(2)));
        assert!(fixture.manager.get_entity_channel_mut(remote(1)).is_some());
        assert!(fixture.manager.get_entity_channel_mut(remote(2)).is_none());
        assert_eq!(
            fixture.manager.extract_component_kinds(remote(1)),
            HashSet::from([ghost()]),
        );

        let channel = fixture.manager.remove_entity_channel(remote(1));
        assert!(
            !fixture.manager.has_entity_channel(remote(1)),
            "a channel lifted out for migration must not still be findable",
        );
        fixture.manager.insert_entity_channel(remote(1), channel);
        assert!(fixture.manager.has_entity_channel(remote(1)));
    }

    /// A migration takes a channel over mid-stream, and whatever the spawn
    /// barrier was holding has to be let out by hand: `force_drain_entity_buffers`
    /// moves the buffered messages into the channel's incoming list, and
    /// `flush_entity_channel` lifts them from there into the engine. Neither
    /// step surfaces anything on its own.
    #[test]
    fn force_draining_and_flushing_release_what_the_spawn_barrier_held() {
        let mut fixture = Fixture::new(HostType::Client);
        fixture.world.spawn_at(1);
        fixture
            .map
            .insert_with_remote_entity(GlobalEntity::from_u64(1), remote(1));

        // A despawn for an entity whose channel never saw a spawn stays in the
        // channel's buffer rather than being processed.
        let events = fixture.deliver(vec![(1, EntityMessage::Despawn(remote(1)))]);
        assert!(summarize(&events).is_empty());
        assert!(fixture.manager.has_entity_channel(remote(1)));

        fixture.manager.force_drain_entity_buffers(remote(1));
        let events = fixture.deliver(Vec::new());
        assert!(
            summarize(&events).is_empty(),
            "draining moves the message off the buffer but no further",
        );

        fixture.manager.flush_entity_channel(remote(1));
        let events = fixture.deliver(Vec::new());
        assert_eq!(
            summarize(&events),
            vec![(Some(EntityMessageType::Despawn), GlobalEntity::from_u64(1))],
            "flushing is what hands the released message to the manager",
        );
    }

    /// Scope Leave->Enter cycles (Roger 92721): alternating Despawn/Spawn
    /// applications must never hold two live world entities for one remote
    /// entity — not across ticks, not within one batch.
    #[test]
    fn scope_leave_enter_cycles_never_hold_two_live_entities() {
        let mut fixture = Fixture::new(HostType::Client);

        // Enter: spawn applies, one live entity, mapped.
        let events = fixture.deliver(vec![(370, EntityMessage::Spawn(remote(1)))]);
        assert_eq!(summarize(&events).len(), 1);
        assert_eq!(fixture.world.entity_count(), 1);
        assert!(fixture.map.contains_remote_entity(remote(1)));

        // Leave->Enter flap inside ONE batch (adjacent-tick scope churn):
        // the despawn must apply before the respawn, ending with exactly
        // one live entity.
        let events = fixture.deliver(vec![
            (372, EntityMessage::Despawn(remote(1))),
            (372, EntityMessage::Spawn(remote(1))),
        ]);
        assert_eq!(
            summarize(&events)
                .iter()
                .map(|(t, _)| *t)
                .collect::<Vec<_>>(),
            vec![
                Some(EntityMessageType::Despawn),
                Some(EntityMessageType::Spawn)
            ],
            "despawn must apply before the respawn in the same batch",
        );
        assert_eq!(fixture.world.entity_count(), 1);
        assert!(fixture.map.contains_remote_entity(remote(1)));

        // Leave: despawn applies, nothing live, unmapped.
        let events = fixture.deliver(vec![(374, EntityMessage::Despawn(remote(1)))]);
        assert_eq!(summarize(&events).len(), 1);
        assert_eq!(fixture.world.entity_count(), 0);
        assert!(!fixture.map.contains_remote_entity(remote(1)));
    }

    /// Re-entry under a FRESH remote id (the server allocates one when the
    /// old lifetime's despawn is still unacked — see the stale-mapping
    /// eviction in `host_init_entity`): once the ordered despawn lands,
    /// exactly one entity stays live.
    #[test]
    fn reentry_under_fresh_remote_id_balances_once_despawn_lands() {
        let mut fixture = Fixture::new(HostType::Client);

        fixture.deliver(vec![(370, EntityMessage::Spawn(remote(1)))]);
        assert_eq!(fixture.world.entity_count(), 1);

        // Ordered stream: despawn of the old id lands before the fresh spawn.
        let events = fixture.deliver(vec![
            (372, EntityMessage::Despawn(remote(1))),
            (372, EntityMessage::Spawn(remote(2))),
        ]);
        assert_eq!(summarize(&events).len(), 2);
        assert_eq!(fixture.world.entity_count(), 1);
        assert!(!fixture.map.contains_remote_entity(remote(1)));
        assert!(fixture.map.contains_remote_entity(remote(2)));

        let events = fixture.deliver(vec![(374, EntityMessage::Despawn(remote(2)))]);
        assert_eq!(summarize(&events).len(), 1);
        assert_eq!(fixture.world.entity_count(), 0);
    }

    /// The receive airlock (Roger 92721 flip (i) control): a second Spawn
    /// with no intervening Despawn — the shape a lost despawn would take —
    /// must STALL in the channel, never double-spawn the world.
    #[test]
    fn spawn_without_intervening_despawn_stalls_instead_of_doubling() {
        let mut fixture = Fixture::new(HostType::Client);

        fixture.deliver(vec![(370, EntityMessage::Spawn(remote(1)))]);
        assert_eq!(fixture.world.entity_count(), 1);

        // No despawn between the lifetimes: the respawn cannot apply.
        let events = fixture.deliver(vec![(372, EntityMessage::Spawn(remote(1)))]);
        assert!(
            summarize(&events).is_empty(),
            "a spawn with no intervening despawn must stall, never emit",
        );
        assert_eq!(fixture.world.entity_count(), 1);
        assert!(fixture.map.contains_remote_entity(remote(1)));
    }

    /// Roger 93102: a second Spawn for an already-live id is a server
    /// re-assertion, not a new lifetime. The channel discards it; the
    /// entity stays single-mapped and no duplicate Spawn event fires.
    #[test]
    fn a_duplicate_spawn_for_a_live_entity_is_discarded() {
        let mut fixture = Fixture::new(HostType::Client);

        fixture.deliver(vec![(370, EntityMessage::Spawn(remote(1)))]);
        assert_eq!(fixture.world.entity_count(), 1);

        let events = fixture.deliver(vec![(372, EntityMessage::Spawn(remote(1)))]);
        assert!(summarize(&events).is_empty());
        assert_eq!(fixture.world.entity_count(), 1);
        assert!(fixture.map.contains_remote_entity(remote(1)));
    }

    /// Roger 93102: the Despawn queued behind a duplicate Spawn still
    /// applies. Breaking on the duplicate head wedged the channel for
    /// life, leaking the entity and its map entry (the retained ghost
    /// behind the tower DuplicateId pair).
    #[test]
    fn a_despawn_queued_behind_a_duplicate_spawn_still_applies() {
        let mut fixture = Fixture::new(HostType::Client);

        fixture.deliver(vec![(370, EntityMessage::Spawn(remote(1)))]);
        let events = fixture.deliver(vec![(372, EntityMessage::Spawn(remote(1)))]);
        assert!(summarize(&events).is_empty());

        let events = fixture.deliver(vec![(374, EntityMessage::Despawn(remote(1)))]);
        assert_eq!(
            summarize(&events),
            vec![(Some(EntityMessageType::Despawn), GlobalEntity::from_u64(0))],
        );
        assert_eq!(fixture.world.entity_count(), 0);
        assert!(!fixture.map.contains_remote_entity(remote(1)));
    }

    /// Roger 93102: same discard for a duplicate coalesced init. The
    /// components it names are already live; the queued Despawn still
    /// applies afterwards.
    #[test]
    fn a_duplicate_spawn_with_components_for_a_live_entity_is_discarded() {
        let mut fixture = Fixture::new(HostType::Client);

        fixture.deliver(vec![(370, EntityMessage::Spawn(remote(1)))]);
        let events = fixture.deliver(vec![(
            372,
            EntityMessage::SpawnWithComponents(remote(1), vec![ghost()]),
        )]);
        assert!(summarize(&events).is_empty());
        assert_eq!(fixture.world.entity_count(), 1);

        let events = fixture.deliver(vec![(374, EntityMessage::Despawn(remote(1)))]);
        assert_eq!(
            summarize(&events),
            vec![(Some(EntityMessageType::Despawn), GlobalEntity::from_u64(0))],
        );
        assert_eq!(fixture.world.entity_count(), 0);
    }
}
