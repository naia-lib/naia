use std::collections::{HashMap, HashSet};

use bevy_app::{App, Update};
use bevy_ecs::{
    component::{Component, Mutable},
    entity::Entity,
    prelude::Resource,
    schedule::{InternedScheduleLabel, IntoScheduleConfigs, ScheduleLabel},
};

use naia_shared::{ComponentKind, Replicate};

use super::{
    component_access::{ComponentAccess, ComponentAccessor},
    system_set::{HostSyncDespawnTrailer, HostSyncKindSlot},
};

/// Per-`Protocol` bevy-world bookkeeping: tracks spawned entities, the
/// `ComponentAccess` for each registered component kind, and which kinds
/// and entities are Replicated Resources (so the despawn chokepoint can
/// emulate bevy's resource lifecycle instead of calling `World::despawn`).
#[derive(Resource, Default)]
pub struct WorldData {
    entities: HashSet<Entity>,
    kind_to_accessor_map: HashMap<ComponentKind, Box<dyn ComponentAccess>>,
    /// Component kinds in protocol registration order (the `ComponentKinds`
    /// net-ID order). `put_kind` is called once per `register_component` in
    /// registration order, so this mirrors the wire order both ends agree
    /// on. Tracker registration and kind enumeration walk this order so
    /// `HashMap` iteration order never leaks into system execution.
    registration_order: Vec<ComponentKind>,
}

impl Clone for WorldData {
    fn clone(&self) -> Self {
        Self {
            entities: self.entities.clone(),
            kind_to_accessor_map: self
                .kind_to_accessor_map
                .iter()
                .map(|(kind, accessor)| (*kind, accessor.box_clone()))
                .collect(),
            registration_order: self.registration_order.clone(),
        }
    }
}

impl WorldData {
    /// Creates an empty `WorldData`.
    pub fn new() -> Self {
        Self::default()
    }

    /// Merges `other`'s registered component kinds into `self`. Panics if either side already has spawned entities.
    pub fn merge(&mut self, other: Self) {
        if !self.entities.is_empty() || !other.entities.is_empty() {
            panic!("merging world data with non-empty entities");
        }
        for kind in &other.registration_order {
            if !self.kind_to_accessor_map.contains_key(kind) {
                self.registration_order.push(*kind);
            }
        }
        self.kind_to_accessor_map.extend(other.kind_to_accessor_map);
    }

    /// Registers every component kind's `on_component_added` /
    /// `on_component_removed` systems under `Update` on `app`, in protocol
    /// registration order: each kind's added-before-removed pair joins its
    /// own [`HostSyncKindSlot`], and consecutive slots (plus the trailing
    /// [`HostSyncDespawnTrailer`], where `on_despawn` is registered by the
    /// plugins) are chained so the trackers execute as one deterministic
    /// sequence.
    #[expect(
        clippy::expect_used,
        reason = "registration_order and kind_to_accessor_map are filled together"
    )]
    pub fn add_systems(&self, app: &mut App) {
        for (ordinal, kind) in self.registration_order.iter().enumerate() {
            let accessor = self
                .kind_to_accessor_map
                .get(kind)
                .expect("every registered ComponentKind must have an accessor");
            accessor.add_systems_in_slot(app, HostSyncKindSlot(ordinal as u32));
        }
        self.configure_tracker_ordering(app, Update);
    }

    /// Like [`WorldData::add_systems`], but registers every per-Replicate
    /// `on_component_added` / `on_component_removed` system in
    /// `schedule` instead of `Update`. Used by `Plugin::sim_integration`
    /// when the host bevy app's gameplay schedule is e.g. `SimMain`
    /// rather than the canonical `Update`.
    #[expect(
        clippy::expect_used,
        reason = "registration_order and kind_to_accessor_map are filled together"
    )]
    pub fn add_systems_to_schedule(&self, app: &mut App, schedule: InternedScheduleLabel) {
        for (ordinal, kind) in self.registration_order.iter().enumerate() {
            let accessor = self
                .kind_to_accessor_map
                .get(kind)
                .expect("every registered ComponentKind must have an accessor");
            accessor.add_systems_to_schedule_in_slot(
                app,
                schedule,
                HostSyncKindSlot(ordinal as u32),
            );
        }
        self.configure_tracker_ordering(app, schedule);
    }

    /// Chains the per-kind [`HostSyncKindSlot`]s in registration order and
    /// the [`HostSyncDespawnTrailer`] behind the last one, inside
    /// `schedule`. With no registered kinds there is nothing to chain;
    /// `on_despawn` still joins the trailer slot on its own.
    fn configure_tracker_ordering<S: ScheduleLabel + Clone>(&self, app: &mut App, schedule: S) {
        let count = self.registration_order.len() as u32;
        for ordinal in 0..count.saturating_sub(1) {
            app.configure_sets(
                schedule.clone(),
                HostSyncKindSlot(ordinal).before(HostSyncKindSlot(ordinal + 1)),
            );
        }
        if count > 0 {
            app.configure_sets(
                schedule,
                HostSyncKindSlot(count - 1).before(HostSyncDespawnTrailer),
            );
        }
    }

    // Entities //

    /// Returns every entity currently tracked as spawned.
    pub fn entities(&self) -> Vec<Entity> {
        let mut output = Vec::new();

        for entity in &self.entities {
            output.push(*entity);
        }

        output
    }

    /// Records `entity` as spawned.
    pub fn spawn_entity(&mut self, entity: &Entity) {
        self.entities.insert(*entity);
    }

    /// Stops tracking `entity` as spawned.
    pub fn despawn_entity(&mut self, entity: &Entity) {
        self.entities.remove(entity);
    }

    // Components

    /// Every registered replicated-component kind, in protocol registration
    /// order. Used by the host-sync initial-insert pass, which enumerates
    /// an entity's current components when tracking begins (cross-frame
    /// enable); registration order keeps the emitted `Insert` events
    /// deterministic across processes.
    pub fn component_kinds(&self) -> impl Iterator<Item = &ComponentKind> {
        self.registration_order.iter()
    }

    /// Returns the registered `ComponentAccess` for `component_kind`, if any.
    #[expect(
        clippy::borrowed_box,
        reason = "the reflection API passes the erased component container by reference"
    )]
    pub fn component_access(
        &self,
        component_kind: &ComponentKind,
    ) -> Option<&Box<dyn ComponentAccess>> {
        self.kind_to_accessor_map.get(component_kind)
    }

    /// D.3 sugar: lookup `ComponentAccess` by kind and invoke
    /// `insert_component` in one call. Panics if the kind is not registered.
    #[expect(
        clippy::expect_used,
        reason = "an unregistered ComponentKind is API misuse; the docs promise this panic"
    )]
    pub fn insert_component_dyn(
        &self,
        world: &mut bevy_ecs::world::World,
        entity: &Entity,
        kind: &ComponentKind,
        boxed: Box<dyn Replicate>,
    ) {
        let accessor = self
            .component_access(kind)
            .expect("ComponentKind must be registered in this WorldData");
        accessor.insert_component(world, entity, boxed);
    }

    pub(crate) fn put_kind<R: Replicate + Component<Mutability = Mutable>>(
        &mut self,
        component_kind: &ComponentKind,
    ) {
        // `register_component` calls this once per kind in registration
        // order, so pushing unseen kinds here mirrors the protocol (wire
        // net-ID) order both ends agree on.
        if !self.kind_to_accessor_map.contains_key(component_kind) {
            self.registration_order.push(*component_kind);
        }
        self.kind_to_accessor_map
            .insert(*component_kind, ComponentAccessor::<R>::create());
    }

    pub(crate) fn has_kind(&self, component_kind: &ComponentKind) -> bool {
        self.kind_to_accessor_map.contains_key(component_kind)
    }
}
