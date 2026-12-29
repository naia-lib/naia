use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, RwLock},
};

use log::warn;

use naia_shared::{
    AuthorityError, BigMapKey, ComponentKind, ComponentKinds, EntityAuthAccessor, EntityAuthStatus,
    GlobalDiffHandler, GlobalDirtyBitset, GlobalEntity, GlobalEntityIndex, GlobalWorldManagerType,
    HostEntityAuthStatus, HostType, InScopeEntities, MutChannelType, PropertyMutator, Replicate,
};

use super::global_entity_record::GlobalEntityRecord;
use crate::{
    world::{
        mut_channel::MutChannelData,
        server_auth_handler::{AuthOwner, ServerAuthHandler},
    },
    EntityOwner, Publicity, ReplicationConfig, ScopeExit, UserKey,
};

pub struct GlobalWorldManager {
    /// Manages authorization to mutate delegated Entities
    auth_handler: ServerAuthHandler,
    /// Manages mutation of individual Component properties
    diff_handler: Arc<RwLock<GlobalDiffHandler>>,
    /// Information about entities in the internal ECS World
    entity_records: HashMap<GlobalEntity, GlobalEntityRecord>,
    /// Server-global dirty bitset; set after construction via `set_global_dirty`.
    global_dirty: Option<Arc<GlobalDirtyBitset>>,
}

impl GlobalWorldManager {
    pub fn new() -> Self {
        Self {
            auth_handler: ServerAuthHandler::new(),
            diff_handler: Arc::new(RwLock::new(GlobalDiffHandler::new())),
            entity_records: HashMap::new(),
            global_dirty: None,
        }
    }

    /// Stores the server-global dirty bitset so it can be handed out to
    /// `UserDiffHandler` instances via `GlobalWorldManagerType::global_dirty_bitset`.
    pub fn set_global_dirty(&mut self, bitset: Arc<GlobalDirtyBitset>) {
        self.global_dirty = Some(bitset);
    }

    /// Pre-populates the stride from the static protocol `ComponentKinds` total.
    /// Must be called at startup (after `Protocol::build()`) and before any connection
    /// is accepted, so that `UserDiffHandler::new()` reads a non-zero `kind_count`.
    #[expect(
        clippy::expect_used,
        reason = "a poisoned GlobalDiffHandler lock means a writer panicked mid-update; replicating from it would corrupt every peer"
    )]
    pub fn init_protocol_kind_count(&mut self, count: u16) {
        self.diff_handler
            .write()
            .expect("GlobalDiffHandler lock poisoned")
            .set_protocol_kind_count(count);
    }

    pub fn has_entity(&self, global_entity: GlobalEntity) -> bool {
        self.entity_records.contains_key(&global_entity)
    }

    pub fn entity_owner(&self, global_entity: GlobalEntity) -> Option<EntityOwner> {
        if let Some(record) = self.entity_records.get(&global_entity) {
            return Some(record.owner);
        }
        None
    }

    // Spawn
    #[expect(
        clippy::expect_used,
        reason = "a poisoned GlobalDiffHandler lock means a writer panicked mid-update; replicating from it would corrupt every peer"
    )]
    pub fn insert_entity_record(
        &mut self,
        global_entity: GlobalEntity,
        entity_owner: EntityOwner,
    ) -> GlobalEntityIndex {
        assert!(
            !self.entity_records.contains_key(&global_entity),
            "entity already initialized!"
        );
        self.entity_records
            .insert(global_entity, GlobalEntityRecord::new(entity_owner));
        self.diff_handler
            .write()
            .expect("GlobalDiffHandler lock poisoned")
            .alloc_entity(global_entity)
    }

    #[expect(
        clippy::expect_used,
        reason = "a poisoned GlobalDiffHandler lock means a writer panicked mid-update; replicating from it would corrupt every peer"
    )]
    pub fn insert_static_entity_record(
        &mut self,
        global_entity: GlobalEntity,
        entity_owner: EntityOwner,
    ) -> GlobalEntityIndex {
        assert!(
            !self.entity_records.contains_key(&global_entity),
            "entity already initialized!"
        );
        self.entity_records
            .insert(global_entity, GlobalEntityRecord::new_static(entity_owner));
        self.diff_handler
            .write()
            .expect("GlobalDiffHandler lock poisoned")
            .alloc_entity(global_entity)
    }

    pub fn mark_entity_as_static(&mut self, global_entity: GlobalEntity) {
        let Some(record) = self.entity_records.get_mut(&global_entity) else {
            panic!("entity record does not exist!");
        };
        record.is_static = true;
    }

    // Despawn
    pub fn remove_entity_diff_handlers(&mut self, global_entity: GlobalEntity) {
        let Some(kinds) = self.component_kinds(global_entity) else {
            return;
        };
        for component_kind in kinds {
            self.remove_component_diff_handler(global_entity, &component_kind);
        }
    }

    /// # Panics
    /// Panics if `global_entity` has no entity record. Callers must only
    /// despawn an entity they already hold a record for; this is a naia-side
    /// invariant, never reachable from peer input.
    #[expect(
        clippy::expect_used,
        reason = "internal invariant: caller already holds this entity's record"
    )]
    pub fn remove_entity_record(&mut self, global_entity: GlobalEntity) {
        // info!("Despawning Entity: {:?}", global_entity);
        self.diff_handler
            .write()
            .expect("GlobalDiffHandler lock poisoned")
            .free_entity(global_entity);
        self.entity_records
            .remove(&global_entity)
            .expect("Cannot despawn non-existant entity!");
    }

    /// Returns an iterator over all tracked `GlobalEntities`.
    /// Used by the Historian to snapshot all replicated entities each tick.
    pub fn all_global_entities(&self) -> impl Iterator<Item = &GlobalEntity> {
        self.entity_records.keys()
    }

    // Component Kinds
    pub fn component_kinds(&self, global_entity: GlobalEntity) -> Option<Vec<ComponentKind>> {
        let record = self.entity_records.get(&global_entity)?;
        Some(record.component_kinds.iter().copied().collect())
    }

    // Insert Component
    pub fn insert_component_record(
        &mut self,
        // component_kinds: &ComponentKinds,
        global_entity: GlobalEntity,
        component_kind: &ComponentKind,
    ) {
        let Some(record) = self.entity_records.get_mut(&global_entity) else {
            panic!("entity does not exist!");
        };
        record.component_kinds.insert(*component_kind);
        // info!("Registered Component: {:?} for Entity: {:?}", component_kinds.kind_to_name(component_kind), global_entity);
    }

    pub fn has_component_record(
        &self,
        global_entity: GlobalEntity,
        component_kind: &ComponentKind,
    ) -> bool {
        let Some(record) = self.entity_records.get(&global_entity) else {
            return false;
        };
        record.component_kinds.contains(component_kind)
    }

    pub fn insert_component_diff_handler(
        &mut self,
        component_kinds: &ComponentKinds,
        global_entity: GlobalEntity,
        component: &mut dyn Replicate,
    ) {
        if component.is_immutable() {
            return;
        }
        let kind = component.kind();
        let diff_mask_length: u8 = component.diff_mask_size();
        let prop_mutator =
            self.register_component(component_kinds, global_entity, kind, diff_mask_length);
        component.set_mutator(&prop_mutator);
    }

    // Remove Component
    pub fn remove_component_record(
        &mut self,
        global_entity: GlobalEntity,
        component_kind: &ComponentKind,
    ) {
        let Some(record) = self.entity_records.get_mut(&global_entity) else {
            panic!("entity does not exist!");
        };
        assert!(
            record.component_kinds.remove(component_kind),
            "component does not exist!"
        );
    }

    #[expect(
        clippy::expect_used,
        reason = "a poisoned GlobalDiffHandler lock means a writer panicked mid-update; replicating from it would corrupt every peer"
    )]
    pub fn remove_component_diff_handler(
        &mut self,
        global_entity: GlobalEntity,
        component_kind: &ComponentKind,
    ) {
        self.diff_handler
            .as_ref()
            .write()
            .expect("GlobalDiffHandler lock poisoned")
            .deregister_component(global_entity, *component_kind);
    }

    // Public

    pub(crate) fn entity_publish(&mut self, global_entity: GlobalEntity) -> bool {
        let Some(record) = self.entity_records.get_mut(&global_entity) else {
            panic!("entity record does not exist!");
        };

        match record.owner {
            EntityOwner::Local => {
                panic!(
                    "Can only publish an Entity that is owned by a Client! Current owner: {:?}",
                    record.owner
                );
            }
            EntityOwner::Server => {
                warn!(
                    "Can only publish an Entity that is owned by a Client! Current owner: {:?}",
                    record.owner
                );
                false
            }
            EntityOwner::ClientWaiting(_user_key) => {
                panic!("Attempting to publish an Entity that is waiting for a Client to take ownership");
            }
            EntityOwner::Client(user_key) => {
                // info!("Publishing Entity owned by User: {:?}", user_key);
                record.owner = EntityOwner::ClientPublic(user_key);
                record.replication_config.publicity = Publicity::Public;
                true
            }
            EntityOwner::ClientPublic(user_key) => {
                warn!("Published Entity is being published again!");
                record.owner = EntityOwner::ClientPublic(user_key);
                record.replication_config.publicity = Publicity::Public;
                true
            }
        }
    }

    pub(crate) fn entity_unpublish(&mut self, global_entity: GlobalEntity) {
        let Some(record) = self.entity_records.get_mut(&global_entity) else {
            panic!("entity record does not exist!");
        };
        if let EntityOwner::ClientPublic(user_key) = record.owner {
            record.owner = EntityOwner::Client(user_key);
            record.replication_config.publicity = Publicity::Private;
        } else {
            panic!("Can only unpublish an Entity that is Client-owned and Public!");
        }
    }

    pub(crate) fn entity_is_public_and_client_owned(&self, global_entity: GlobalEntity) -> bool {
        let Some(record) = self.entity_records.get(&global_entity) else {
            return false;
        };
        matches!(record.owner, EntityOwner::ClientPublic(_))
    }

    pub(crate) fn entity_is_public_and_owned_by_user(
        &self,
        user_key: UserKey,
        global_entity: GlobalEntity,
    ) -> bool {
        let Some(record) = self.entity_records.get(&global_entity) else {
            return false;
        };
        match &record.owner {
            EntityOwner::ClientPublic(owning_user_key) => *owning_user_key == user_key,
            _ => false,
        }
    }

    pub(crate) fn entity_replication_config(
        &self,
        global_entity: GlobalEntity,
    ) -> Option<ReplicationConfig> {
        if let Some(record) = self.entity_records.get(&global_entity) {
            return Some(record.replication_config);
        }
        None
    }

    pub(crate) fn entity_set_scope_exit(
        &mut self,
        global_entity: GlobalEntity,
        scope_exit: ScopeExit,
    ) {
        if let Some(record) = self.entity_records.get_mut(&global_entity) {
            record.replication_config.scope_exit = scope_exit;
        }
    }

    pub(crate) fn entity_is_delegated(&self, global_entity: GlobalEntity) -> bool {
        if let Some(record) = self.entity_records.get(&global_entity) {
            return record.replication_config.publicity == Publicity::Delegated;
        }
        false
    }
    pub(crate) fn entity_enable_delegation(&mut self, global_entity: GlobalEntity) {
        let Some(record) = self.entity_records.get_mut(&global_entity) else {
            panic!("entity record does not exist!");
        };
        assert!(
            record.replication_config.publicity == Publicity::Public,
            "Can only enable delegation on an Entity that is Public!"
        );

        record.replication_config.publicity = Publicity::Delegated;
        self.auth_handler.register_entity(global_entity);
    }

    pub(crate) fn migrate_entity_to_server(&mut self, global_entity: GlobalEntity) {
        let Some(record) = self.entity_records.get_mut(&global_entity) else {
            panic!("entity record does not exist!");
        };

        if record.owner.is_client() {
            record.owner = EntityOwner::Server;
        } else {
            panic!("Can only migrate an Entity that is owned by a Client!");
        }
    }

    pub(crate) fn entity_disable_delegation(&mut self, global_entity: GlobalEntity) {
        let Some(record) = self.entity_records.get_mut(&global_entity) else {
            panic!("entity record does not exist!");
        };
        assert!(
            record.replication_config.publicity == Publicity::Delegated,
            "Can only disable delegation on an Entity that is Delegated!"
        );

        record.replication_config.publicity = Publicity::Public;
        self.auth_handler.deregister_entity(global_entity);
    }

    pub(crate) fn entity_authority_status(
        &self,
        global_entity: GlobalEntity,
    ) -> Option<EntityAuthStatus> {
        self.auth_handler.authority_status(global_entity)
    }

    #[cfg(feature = "entity_delegation")]
    pub(crate) fn server_take_authority(
        &mut self,
        global_entity: GlobalEntity,
    ) -> Result<AuthOwner, AuthorityError> {
        if !self.entity_is_delegated(global_entity) {
            return Err(AuthorityError::NotDelegated);
        }
        self.auth_handler.server_take_authority(global_entity)
    }

    // Card 27945: without the feature every authority operation fails
    // closed with the named error.
    #[cfg(not(feature = "entity_delegation"))]
    pub(crate) fn server_take_authority(
        &mut self,
        _global_entity: &GlobalEntity,
    ) -> Result<AuthOwner, AuthorityError> {
        Err(AuthorityError::DelegationDisabled)
    }

    #[cfg(feature = "entity_delegation")]
    pub(crate) fn client_request_authority(
        &mut self,
        global_entity: GlobalEntity,
        requester: &AuthOwner,
    ) -> Result<(), AuthorityError> {
        if !self.entity_is_delegated(global_entity) {
            return Err(AuthorityError::NotDelegated);
        }
        self.auth_handler
            .client_request_authority(global_entity, requester)
    }

    // Card 27945: without the feature every authority operation fails
    // closed with the named error.
    #[cfg(not(feature = "entity_delegation"))]
    pub(crate) fn client_request_authority(
        &mut self,
        _global_entity: &GlobalEntity,
        _requester: &AuthOwner,
    ) -> Result<(), AuthorityError> {
        Err(AuthorityError::DelegationDisabled)
    }

    /// Server-priority `give_authority` — sovereign assignment that
    /// overrides any current holder. See
    /// `ServerAuthHandler::server_give_authority_to_client` for the
    /// contract reference.
    #[cfg(feature = "entity_delegation")]
    pub(crate) fn server_give_authority_to_client(
        &mut self,
        global_entity: GlobalEntity,
        target_user: UserKey,
    ) -> Result<AuthOwner, AuthorityError> {
        if !self.entity_is_delegated(global_entity) {
            return Err(AuthorityError::NotDelegated);
        }
        self.auth_handler
            .server_give_authority_to_client(global_entity, target_user)
    }

    // Card 27945: without the feature every authority operation fails
    // closed with the named error.
    #[cfg(not(feature = "entity_delegation"))]
    pub(crate) fn server_give_authority_to_client(
        &mut self,
        _global_entity: &GlobalEntity,
        _target_user: &UserKey,
    ) -> Result<AuthOwner, AuthorityError> {
        Err(AuthorityError::DelegationDisabled)
    }

    #[cfg(feature = "entity_delegation")]
    pub(crate) fn client_release_authority(
        &mut self,
        global_entity: GlobalEntity,
        releaser: &AuthOwner,
    ) -> Result<(), AuthorityError> {
        if !self.entity_is_delegated(global_entity) {
            return Err(AuthorityError::NotDelegated);
        }
        self.auth_handler
            .client_release_authority(global_entity, releaser)
    }

    // Card 27945: without the feature every authority operation fails
    // closed with the named error.
    #[cfg(not(feature = "entity_delegation"))]
    pub(crate) fn client_release_authority(
        &mut self,
        _global_entity: &GlobalEntity,
        _releaser: &AuthOwner,
    ) -> Result<(), AuthorityError> {
        Err(AuthorityError::DelegationDisabled)
    }

    pub(crate) fn user_all_owned_entities(
        &self,
        user_key: UserKey,
    ) -> Option<&HashSet<GlobalEntity>> {
        self.auth_handler.user_all_owned_entities(user_key)
    }

    /// Check if a user is the authority holder for a specific entity
    pub(crate) fn user_is_authority_holder(
        &self,
        user_key: UserKey,
        global_entity: GlobalEntity,
    ) -> bool {
        self.auth_handler
            .user_is_authority_holder(user_key, global_entity)
    }

    /// Whether component updates (and lifecycle writes) received from
    /// `user_key` for `global_entity` may be applied server-side
    /// (contract entity-ownership-03): the entity's owning client may
    /// write its own client-owned entities; a server-owned entity accepts
    /// client writes only when delegated and the user currently (or, for
    /// a write still in flight across a revocation, most recently) holds
    /// authority — while another client holds it, only that client may
    /// write. Unknown entities answer `true` so pre-record buffering
    /// (entity-replication-06) is preserved — the apply sites re-check
    /// once the entity resolves, and an unrecorded entity has no world
    /// entity to apply into.
    pub(crate) fn user_may_write_entity(
        &self,
        user_key: UserKey,
        global_entity: GlobalEntity,
    ) -> bool {
        let Some(record) = self.entity_records.get(&global_entity) else {
            return true;
        };
        match record.owner {
            EntityOwner::Client(owner)
            | EntityOwner::ClientWaiting(owner)
            | EntityOwner::ClientPublic(owner) => owner == user_key,
            EntityOwner::Server => {
                self.entity_is_delegated(global_entity)
                    && (self.user_is_authority_holder(user_key, global_entity)
                        || self
                            .auth_handler
                            .user_last_holder(user_key, global_entity))
            }
            EntityOwner::Local => false,
        }
    }

    /// True iff some user (or the server) currently holds authority on
    /// `global_entity`. Used by scope-re-entry fan-out to decide whether
    /// the freshly-included client should observe Denied (holder exists)
    /// or stay at the default Available emitted by `EnableDelegation`.
    pub(crate) fn entity_has_holder(&self, global_entity: GlobalEntity) -> bool {
        self.auth_handler.entity_has_holder(global_entity)
    }

    pub(crate) fn pause_entity_replication(&mut self, global_entity: GlobalEntity) {
        let Some(record) = self.entity_records.get_mut(&global_entity) else {
            warn!("pause_entity_replication: entity record does not exist; entity may have been despawned");
            return;
        };
        record.is_replicating = false;
    }

    pub(crate) fn resume_entity_replication(&mut self, global_entity: GlobalEntity) {
        let Some(record) = self.entity_records.get_mut(&global_entity) else {
            warn!("resume_entity_replication: entity record does not exist; entity may have been despawned");
            return;
        };
        record.is_replicating = true;
    }
}

impl GlobalWorldManagerType for GlobalWorldManager {
    fn component_kinds(&self, global_entity: GlobalEntity) -> Option<Vec<ComponentKind>> {
        self.component_kinds(global_entity)
    }

    /// Whether or not a given user can receive a Message/Component with an `EntityProperty` relating to the given Entity
    fn entity_can_relate_to_user(&self, global_entity: GlobalEntity, user_key: &u64) -> bool {
        if let Some(record) = self.entity_records.get(&global_entity) {
            return match record.owner {
                EntityOwner::Server | EntityOwner::ClientPublic(_) => true,
                EntityOwner::Client(owning_user_key)
                | EntityOwner::ClientWaiting(owning_user_key) => {
                    return owning_user_key.to_u64() == *user_key;
                }
                EntityOwner::Local => false,
            };
        }
        false
    }

    fn new_mut_channel(&self, diff_mask_length: u8) -> Arc<RwLock<dyn MutChannelType>> {
        let mut_channel = MutChannelData::new(diff_mask_length);
        Arc::new(RwLock::new(mut_channel))
    }

    fn diff_handler(&self) -> Arc<RwLock<GlobalDiffHandler>> {
        self.diff_handler.clone()
    }

    #[expect(
        clippy::expect_used,
        reason = "a poisoned GlobalDiffHandler lock means a writer panicked mid-update; replicating from it would corrupt every peer"
    )]
    fn register_component(
        &self,
        component_kinds: &ComponentKinds,
        global_entity: GlobalEntity,
        component_kind: ComponentKind,
        diff_mask_length: u8,
    ) -> PropertyMutator {
        let mut_sender = self
            .diff_handler
            .as_ref()
            .write()
            .expect("GlobalDiffHandler lock poisoned")
            .register_component(
                component_kinds,
                self,
                global_entity,
                component_kind,
                diff_mask_length,
            );

        PropertyMutator::new(mut_sender)
    }

    fn get_entity_auth_accessor(&self, global_entity: GlobalEntity) -> EntityAuthAccessor {
        self.auth_handler.get_accessor(global_entity)
    }

    /// The trait default is `None`, which is fail-open: it disables the
    /// `UpdateDropReason::AuthorityLost` guard on the send path entirely. The
    /// server does not *need* the guard -- `can_write()` is true for every
    /// server auth status -- but relying on the default to be harmless couples
    /// the server's correctness to a value chosen for unrelated implementors.
    /// Report the real status instead, so no production implementor is
    /// fail-open and the guard is uniform on both sides of the wire.
    fn entity_auth_status(&self, global_entity: GlobalEntity) -> Option<HostEntityAuthStatus> {
        self.auth_handler
            .authority_status(global_entity)
            .map(|status| HostEntityAuthStatus::new(HostType::Server, status))
    }

    fn entity_needs_mutator_for_delegation(&self, _global_entity: GlobalEntity) -> bool {
        false
    }

    fn entity_is_replicating(&self, global_entity: GlobalEntity) -> bool {
        let Some(record) = self.entity_records.get(&global_entity) else {
            return false;
        };
        record.is_replicating
    }

    fn entity_is_static(&self, global_entity: GlobalEntity) -> bool {
        self.entity_records
            .get(&global_entity)
            .is_some_and(|r| r.is_static)
    }

    fn global_dirty_bitset(&self) -> Option<Arc<GlobalDirtyBitset>> {
        self.global_dirty.clone()
    }

    fn client_write_accepted(&self, user_key: u64, global_entity: GlobalEntity) -> bool {
        self.user_may_write_entity(UserKey::from_u64(user_key), global_entity)
    }
}

impl InScopeEntities<GlobalEntity> for GlobalWorldManager {
    fn has_entity(&self, global_entity: GlobalEntity) -> bool {
        self.entity_records.contains_key(&global_entity)
    }
}

#[cfg(feature = "test_utils")]
impl GlobalWorldManager {
    #[expect(
        clippy::expect_used,
        reason = "a poisoned GlobalDiffHandler lock means a writer panicked mid-update; replicating from it would corrupt every peer"
    )]
    pub fn global_diff_handler_count(&self) -> usize {
        self.diff_handler
            .read()
            .expect("GlobalDiffHandler lock poisoned")
            .receiver_count()
    }

    #[expect(
        clippy::expect_used,
        reason = "a poisoned GlobalDiffHandler lock means a writer panicked mid-update; replicating from it would corrupt every peer"
    )]
    pub fn global_diff_handler_count_by_kind(
        &self,
    ) -> std::collections::HashMap<naia_shared::ComponentKind, usize> {
        self.diff_handler
            .read()
            .expect("GlobalDiffHandler lock poisoned")
            .receiver_count_by_kind()
    }
}

#[cfg(test)]
mod write_authority_tests {
    //! Contract entity-ownership-03.t1 predicate coverage: which received
    //! client writes the server may apply, per ownership/delegation state.
    use super::*;

    fn user(id: u64) -> UserKey {
        UserKey::from_u64(id)
    }

    fn entity(id: u64) -> GlobalEntity {
        GlobalEntity::from_u64(id)
    }

    fn gwm_with_diff_capacity() -> GlobalWorldManager {
        let mut gwm = GlobalWorldManager::new();
        gwm.init_protocol_kind_count(1);
        gwm
    }

    #[test]
    fn server_owned_non_delegated_refuses_every_client_write() {
        let mut gwm = gwm_with_diff_capacity();
        let e = entity(1);
        gwm.insert_entity_record(e, EntityOwner::Server);
        assert!(!gwm.user_may_write_entity(user(1), e));
        assert!(!gwm.user_may_write_entity(user(2), e));
    }

    #[test]
    fn server_owned_delegated_accepts_only_the_current_holder() {
        let mut gwm = gwm_with_diff_capacity();
        let e = entity(2);
        gwm.insert_entity_record(e, EntityOwner::Server);
        gwm.entity_enable_delegation(e);
        assert!(
            !gwm.user_may_write_entity(user(1), e),
            "delegated but unheld must refuse"
        );

        gwm.auth_handler
            .client_request_authority(e, &AuthOwner::Client(user(1)))
            .expect("first requester takes Available authority");
        assert!(gwm.user_may_write_entity(user(1), e), "holder may write");
        assert!(
            !gwm.user_may_write_entity(user(2), e),
            "another user must not write while user 1 holds authority"
        );
    }

    #[test]
    fn displaced_holder_may_write_until_another_client_holds() {
        let mut gwm = gwm_with_diff_capacity();
        let e = entity(5);
        gwm.insert_entity_record(e, EntityOwner::Server);
        gwm.entity_enable_delegation(e);
        gwm.auth_handler
            .client_request_authority(e, &AuthOwner::Client(user(1)))
            .expect("first requester takes Available authority");

        // Server takes authority back: user 1's write sent while it held
        // authority may still be in flight, so it is accepted; user 2,
        // who never held, is refused.
        gwm.auth_handler
            .server_take_authority(e)
            .expect("server take succeeds");
        assert!(
            gwm.user_may_write_entity(user(1), e),
            "in-flight write from the displaced holder is accepted"
        );
        assert!(
            !gwm.user_may_write_entity(user(2), e),
            "a user who never held must not write"
        );

        // Once another client holds authority, the displaced holder is
        // fully cut off.
        gwm.auth_handler
            .server_give_authority_to_client(e, user(2))
            .expect("server grant succeeds");
        assert!(
            !gwm.user_may_write_entity(user(1), e),
            "displaced holder must not write while user 2 holds"
        );
        assert!(gwm.user_may_write_entity(user(2), e), "new holder may write");
    }

    #[test]
    fn client_owned_accepts_only_the_owning_user() {
        let mut gwm = gwm_with_diff_capacity();
        let private_e = entity(3);
        gwm.insert_entity_record(private_e, EntityOwner::Client(user(1)));
        let public_e = entity(4);
        // ClientPublic records are inserted through the static-record path in
        // production; here the record map is populated the same way the
        // predicate reads it.
        gwm.entity_records.insert(
            public_e,
            GlobalEntityRecord::new(EntityOwner::Client(user(1))),
        );
        gwm.entity_records.get_mut(&public_e).unwrap().owner = EntityOwner::ClientPublic(user(1));

        for e in [private_e, public_e] {
            assert!(gwm.user_may_write_entity(user(1), e), "owner may write");
            assert!(
                !gwm.user_may_write_entity(user(2), e),
                "non-owner must not write"
            );
        }
    }

    #[test]
    fn unknown_entity_is_accepted_for_pre_record_buffering() {
        let gwm = GlobalWorldManager::new();
        assert!(gwm.user_may_write_entity(user(1), entity(99)));
    }
}
