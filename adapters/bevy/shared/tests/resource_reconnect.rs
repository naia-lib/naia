//! A replicated resource must be readable again after its carrier entity is
//! despawned and a new carrier arrives, which is what every client does when
//! it leaves one server and joins the next in the same `World`.
//!
//! Bevy 0.19 keeps one entity per resource and strips the value from any
//! other entity it is inserted on. A retained carrier that still holds that
//! slot would therefore leave `Res<R>` absent for the whole second connection.

use bevy_ecs::{prelude::Resource, world::World};
use naia_bevy_shared::{Protocol, Replicate, WorldMutType, WorldProxyMut};
use naia_shared::Property;

#[derive(Replicate, Resource)]
struct Score {
    value: Property<u32>,
}

fn world() -> World {
    let mut protocol = Protocol::builder();
    protocol.add_resource::<Score>();
    let mut world = World::new();
    world.insert_resource(protocol.take_world_data());
    world
}

fn score(world: &World) -> Option<u32> {
    world.get_resource::<Score>().map(|score| *score.value)
}

#[test]
fn a_new_carrier_replaces_a_despawned_one() {
    let mut world = world();
    for value in [7, 11, 13] {
        let carrier = world.proxy_mut().spawn_entity();
        world
            .proxy_mut()
            .insert_component(&carrier, Score::new_complete(value));
        assert_eq!(score(&world), Some(value), "the live carrier is Res<Score>");
        world.proxy_mut().despawn_entity(&carrier);
        assert_eq!(score(&world), None, "a despawned carrier holds nothing");
    }
}

#[test]
fn a_new_carrier_replaces_one_removed_then_despawned() {
    let mut world = world();
    for value in [7, 11] {
        let carrier = world.proxy_mut().spawn_entity();
        world
            .proxy_mut()
            .insert_component(&carrier, Score::new_complete(value));
        assert_eq!(score(&world), Some(value));
        // A server's `remove_resource` replicates as these two steps.
        world.proxy_mut().remove_component::<Score>(&carrier);
        world.proxy_mut().despawn_entity(&carrier);
        assert_eq!(score(&world), None);
    }
}
