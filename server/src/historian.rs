use std::{
    collections::{HashMap, HashSet},
    hash::Hash,
};

use naia_shared::{
    ComponentKind, EntityAndGlobalEntityConverter, GlobalEntity, Replicate, Tick, WorldRefType,
};

use crate::world::global_world_manager::GlobalWorldManager;

/// Per-entity snapshot: one cloned component value per replicated component.
pub type EntitySnapshot = HashMap<ComponentKind, Box<dyn Replicate>>;

/// Rolling per-tick snapshot buffer for server-side lag compensation.
///
/// # Purpose
///
/// When a client fires a weapon it sends the *client* tick at which it fired.
/// By the time the server processes the packet, the game state has advanced by
/// roughly `RTT/2 + client_interp_offset` ticks. The Historian lets the server
/// "look back" to the tick the client was seeing and perform hit detection
/// against the world state at that moment — preventing the client from being
/// penalised for normal network latency.
///
/// # Usage
///
/// ```no_run
/// # use naia_server::{Server, UserKey};
/// # use naia_shared::{Tick, WorldRefType};
/// # fn example<E: Copy + Eq + std::hash::Hash + Send + Sync, W: WorldRefType<E>>(
/// #     server: &mut Server<E>, world: W, current_tick: Tick, fire_tick: Tick
/// # ) {
/// // Opt-in once at startup:
/// server.enable_historian(64);
///
/// // Inside tick processing — call before send_all_packets so the snapshot
/// // reflects the state *after* mutation but *before* replication sends:
/// server.record_historian_tick(&world, current_tick);
///
/// // On receiving a fire command with client tick T:
/// if let Some(historian) = server.historian() {
///     if let Some(snapshot) = historian.snapshot_at_tick(fire_tick) {
///         // snapshot: HashMap<GlobalEntity, EntitySnapshot>
///         // Iterate snapshot, perform spatial query + hit test, apply damage.
///     }
/// }
/// # }
/// ```
///
/// # Notes
///
/// - Components are cloned via `Replicate::copy_to_box()` at snapshot time —
///   cheap for small structs (position, health), potentially heavy for large
///   components.  Use `enable_historian_filtered` to restrict snapshotting to
///   only the component kinds relevant to your hit detection logic.
/// - The buffer auto-evicts snapshots older than `max_ticks`.
/// - Entity additions/removals are reflected in the next snapshot; the
///   Historian does NOT back-fill missing entities into past snapshots.
pub struct Historian {
    max_ticks: u16,
    snapshots: std::collections::VecDeque<(Tick, HashMap<GlobalEntity, EntitySnapshot>)>,
    /// If `Some`, only components whose `ComponentKind` is in this set are
    /// captured. If `None`, all replicated components are captured (default).
    component_filter: Option<HashSet<ComponentKind>>,
}

impl Historian {
    /// Creates a historian that retains snapshots whose age is at most
    /// `max_ticks` ticks before evicting the oldest.
    #[must_use]
    pub fn new(max_ticks: u16) -> Self {
        Self {
            max_ticks,
            snapshots: std::collections::VecDeque::new(),
            component_filter: None,
        }
    }

    /// Create a Historian that only snapshots component kinds in `filter`.
    ///
    /// This reduces per-tick clone cost on servers with many component types.
    /// Components not in the filter are invisible to `snapshot_at_tick`.
    ///
    /// ```no_run
    /// # use naia_server::Server;
    /// # use naia_shared::{ComponentKind, Replicate};
    /// # fn example<E: Copy + Eq + std::hash::Hash + Send + Sync,
    /// #            Position: Replicate, Health: Replicate>(server: &mut Server<E>) {
    /// server.enable_historian_filtered(
    ///     64,
    ///     [ComponentKind::of::<Position>(), ComponentKind::of::<Health>()],
    /// );
    /// # }
    /// ```
    pub fn new_filtered(max_ticks: u16, filter: impl IntoIterator<Item = ComponentKind>) -> Self {
        Self {
            max_ticks,
            snapshots: std::collections::VecDeque::new(),
            component_filter: Some(filter.into_iter().collect()),
        }
    }

    /// Record a snapshot of every replicated entity's components at `tick`.
    ///
    /// Call this after all game-state mutations for the tick have been applied
    /// and before `send_all_packets`, so the snapshot reflects authoritative
    /// game state.
    pub fn record_tick<E: Copy + Eq + Hash + Send + Sync, W: WorldRefType<E>>(
        &mut self,
        tick: Tick,
        global_world_manager: &GlobalWorldManager,
        global_entity_map: &impl EntityAndGlobalEntityConverter<E>,
        world: &W,
    ) {
        let mut tick_snapshot: HashMap<GlobalEntity, EntitySnapshot> = HashMap::new();

        for &global_entity in global_world_manager.all_global_entities() {
            let Ok(world_entity) = global_entity_map.global_entity_to_entity(global_entity) else {
                continue;
            };
            let Some(kinds) = global_world_manager.component_kinds(global_entity) else {
                continue;
            };
            let mut entity_snapshot = EntitySnapshot::new();
            for kind in kinds {
                if let Some(ref filter) = self.component_filter {
                    if !filter.contains(&kind) {
                        continue;
                    }
                }
                if let Some(component_ref) = world.component_of_kind(&world_entity, kind) {
                    entity_snapshot.insert(kind, component_ref.copy_to_box());
                }
            }
            if !entity_snapshot.is_empty() {
                tick_snapshot.insert(global_entity, entity_snapshot);
            }
        }

        self.snapshots.push_back((tick, tick_snapshot));

        // Evict snapshots older than max_ticks relative to the current tick.
        // Age is computed in u16 tick space, so a snapshot recorded just
        // before a tick wrap reads young, not ~2^32 old. The count cap
        // bounds the buffer when max_ticks = u16::MAX, where no u16 age
        // can exceed the limit and the age rule alone never evicts.
        let max_len = usize::from(self.max_ticks) + 1;
        while let Some(&(oldest_tick, _)) = self.snapshots.front() {
            let age = tick.wrapping_sub(oldest_tick);
            if age > self.max_ticks || self.snapshots.len() > max_len {
                self.snapshots.pop_front();
            } else {
                break;
            }
        }
    }

    /// Returns the snapshot for the exact given tick, or `None` if it has
    /// been evicted or never recorded.
    #[must_use]
    pub fn snapshot_at_tick(&self, tick: Tick) -> Option<&HashMap<GlobalEntity, EntitySnapshot>> {
        for (t, snapshot) in &self.snapshots {
            if *t == tick {
                return Some(snapshot);
            }
        }
        None
    }

    /// Returns the snapshot that was current `time_ago_ms` milliseconds in the
    /// past, given the server's current tick and tick duration.
    ///
    /// Converts the time offset to ticks and delegates to `snapshot_at_tick`.
    /// Clamps to the oldest available tick rather than returning `None` when
    /// `time_ago_ms` is large.
    #[must_use]
    // NOTE (clippy float casts): `time_ago_ms as f32` and the final
    // `as u32` below have no `TryFrom` replacement on this toolchain
    // (no float/int conversions exist); the lookback inputs are small
    // in practice and the wrapping tick arithmetic below must keep its
    // exact `as`-cast bit behavior.
    pub fn snapshot_at_time_ago_ms(
        &self,
        time_ago_ms: u32,
        current_tick: Tick,
        tick_duration_ms: f32,
    ) -> Option<&HashMap<GlobalEntity, EntitySnapshot>> {
        if self.snapshots.is_empty() {
            return None;
        }
        let ticks_ago = (time_ago_ms as f32 / tick_duration_ms).round() as u32;
        // A lookback past one full u16 tick epoch has no exact tick to hit;
        // fall back to the oldest snapshot instead of wrapping the target
        // onto a recent tick.
        if ticks_ago > u32::from(u16::MAX) {
            return self.snapshots.front().map(|(_, s)| s);
        }
        // The guard above bounds ticks_ago below 2^16, so this cast is lossless.
        let ticks_ago_u16 = ticks_ago as u16;
        let target_tick = current_tick.wrapping_sub(ticks_ago_u16);
        // Try exact match first, then fall back to nearest available.
        if let Some(snap) = self.snapshot_at_tick(target_tick) {
            return Some(snap);
        }
        // Return the oldest snapshot as the best approximation.
        self.snapshots.front().map(|(_, s)| s)
    }

    /// Number of snapshots currently retained.
    #[must_use]
    pub fn len(&self) -> usize {
        self.snapshots.len()
    }

    /// Returns `true` if no snapshots are currently stored.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.snapshots.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use naia_shared::{
        BigMapKey, ComponentKind, EntityAndGlobalEntityConverter, EntityDoesNotExistError,
        GlobalEntity, ReplicaDynRefWrapper, ReplicaRefWrapper, ReplicatedComponent, WorldRefType,
    };

    use super::Historian;
    use crate::world::global_world_manager::GlobalWorldManager;

    /// Identity converter; never called, the world manager below is empty.
    struct Converter;

    impl EntityAndGlobalEntityConverter<u64> for Converter {
        fn global_entity_to_entity(
            &self,
            entity: GlobalEntity,
        ) -> Result<u64, EntityDoesNotExistError> {
            Ok(entity.to_u64())
        }

        fn entity_to_global_entity(
            &self,
            entity: &u64,
        ) -> Result<GlobalEntity, EntityDoesNotExistError> {
            Ok(GlobalEntity::from_u64(*entity))
        }
    }

    /// Empty world; never queried, there are no entities to snapshot.
    struct StubWorld;

    impl WorldRefType<u64> for StubWorld {
        fn has_entity(&self, _world_entity: &u64) -> bool {
            false
        }
        fn entities(&self) -> Vec<u64> {
            Vec::new()
        }
        fn has_component<R: ReplicatedComponent>(&self, _world_entity: &u64) -> bool {
            false
        }
        fn has_component_of_kind(
            &self,
            _world_entity: &u64,
            _component_kind: ComponentKind,
        ) -> bool {
            false
        }
        fn component<'a, R: ReplicatedComponent>(
            &'a self,
            _entity: &u64,
        ) -> Option<ReplicaRefWrapper<'a, R>> {
            None
        }
        fn component_of_kind<'a>(
            &'a self,
            _entity: &u64,
            _component_kind: ComponentKind,
        ) -> Option<ReplicaDynRefWrapper<'a>> {
            None
        }
    }

    #[test]
    fn snapshots_recorded_across_tick_wrap_survive() {
        let mut historian = Historian::new(64);
        let global_world_manager = GlobalWorldManager::new();
        let converter = Converter;
        let world = StubWorld;

        // Record 36 ticks up to the u16 wrap, then 11 past it: 47 snapshots,
        // none older than max_ticks=64, so none may evict.
        for tick in 65_500u16..=65_535 {
            historian.record_tick(tick, &global_world_manager, &converter, &world);
        }
        for tick in 0u16..=10 {
            historian.record_tick(tick, &global_world_manager, &converter, &world);
        }

        assert_eq!(historian.len(), 47);
        assert!(historian.snapshot_at_tick(65_500).is_some());
        assert!(historian.snapshot_at_tick(65_535).is_some());
        assert!(historian.snapshot_at_tick(0).is_some());
        assert!(historian.snapshot_at_tick(10).is_some());

        // Advance to tick 100: only snapshots with age <= 64 survive, i.e.
        // ticks 36..=100 after the wrap; every pre-wrap snapshot is gone.
        for tick in 11u16..=100 {
            historian.record_tick(tick, &global_world_manager, &converter, &world);
        }
        assert_eq!(historian.len(), 65);
        assert!(historian.snapshot_at_tick(65_535).is_none());
        assert!(historian.snapshot_at_tick(35).is_none());
        assert!(historian.snapshot_at_tick(36).is_some());
        assert!(historian.snapshot_at_tick(100).is_some());
    }

    #[test]
    fn max_ticks_u16_max_still_bounds_the_buffer() {
        // At max_ticks = u16::MAX no u16 age exceeds the limit, so the
        // count cap is what bounds retention: u16::MAX + 1 snapshots.
        let mut historian = Historian::new(u16::MAX);
        let global_world_manager = GlobalWorldManager::new();
        let converter = Converter;
        let world = StubWorld;

        for tick in 0u32..70_000 {
            historian.record_tick(tick as u16, &global_world_manager, &converter, &world);
        }

        assert_eq!(historian.len(), usize::from(u16::MAX) + 1);
    }

    #[test]
    fn time_ago_beyond_one_epoch_falls_back_to_oldest() {
        let mut historian = Historian::new(64);
        let global_world_manager = GlobalWorldManager::new();
        let converter = Converter;
        let world = StubWorld;

        for tick in 90u16..=120 {
            historian.record_tick(tick, &global_world_manager, &converter, &world);
        }

        // 65556 ticks ago at 10 ms/tick: one full epoch plus 20. The wrapped
        // target (tick 100) exists in the buffer, but the documented
        // fallback for an out-of-range lookback is the oldest snapshot.
        let oldest = historian.snapshot_at_tick(90);
        let wrapped_target = historian.snapshot_at_tick(100);
        let result = historian.snapshot_at_time_ago_ms(655_560, 120, 10.0);
        assert!(std::ptr::eq(result.unwrap(), oldest.unwrap()));
        assert!(!std::ptr::eq(result.unwrap(), wrapped_target.unwrap()));
    }
}
