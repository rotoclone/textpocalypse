use std::collections::{HashMap, HashSet, VecDeque};

use bevy_ecs::prelude::*;
use log::debug;

use crate::{
    action::{Action, ActionResult},
    component::{Attribute, Player, Stats},
    notification::{NotificationType, ReturningNotificationType},
    resource::ActionInteractionResult,
    send_messages, tick, GameMessage, GameOptions, InterruptedEntities,
};

const MAX_ACTION_QUEUE_LOOPS: u32 = 100000;
const MAX_ACTION_NOTIFICATION_LOOPS: u32 = 100000;

/// A notification sent to verify an action before it is performed.
#[derive(Debug)]
pub struct VerifyActionNotification {
    /// The entity that wants to perform the action.
    pub performing_entity: Entity,
}

impl ReturningNotificationType for VerifyActionNotification {
    type Return = VerifyResult;
}

/// Result of verifying the contents of a notification.
pub struct VerifyResult {
    /// Whether the notification contents are valid.
    pub is_valid: bool,
    /// Any messages to send to relevant entities explaining why the notification was invalid.
    pub messages: HashMap<Entity, Vec<GameMessage>>,
}

impl VerifyResult {
    /// Creates a result denoting that the notification contents are valid.
    pub fn valid() -> VerifyResult {
        VerifyResult {
            is_valid: true,
            messages: HashMap::new(),
        }
    }

    /// Creates a result denoting that the notification contents are invalid with a single message for an entity.
    pub fn invalid(entity: Entity, message: GameMessage) -> VerifyResult {
        Self::invalid_with_messages([(entity, vec![message])].into())
    }

    /// Creates a result denoting that the notification contents are invalid.
    pub fn invalid_with_messages(messages: HashMap<Entity, Vec<GameMessage>>) -> VerifyResult {
        VerifyResult {
            is_valid: false,
            messages,
        }
    }
}

/// A notification sent before an action is performed.
#[derive(Debug)]
pub struct BeforeActionNotification {
    /// The entity that will perform the action.
    pub performing_entity: Entity,
}

impl NotificationType for BeforeActionNotification {}

/// A notification sent after `perform` is called on an action.
#[derive(Debug)]
pub struct AfterActionPerformNotification {
    /// The entity that performed the action.
    pub performing_entity: Entity,
    /// Whether the action is now complete.
    pub action_complete: bool,
    /// Whether the intended effects of the action actually ocurred.
    pub action_successful: bool,
}

impl NotificationType for AfterActionPerformNotification {}

/// A notification sent after an action is done being performed, whether it completed successfully or was interrupted.
#[derive(Debug)]
pub struct ActionEndNotification {
    /// The entity that performed the action.
    pub performing_entity: Entity,
    /// Whether the action was interrupted.
    #[expect(unused)]
    pub action_interrupted: bool,
}

impl NotificationType for ActionEndNotification {}

/// The state of a queued action.
#[derive(Clone, Copy)]
enum ActionState {
    /// `perform` has not yet been called on the action.
    NotStarted,
    /// `perform` has been called on the action at least once, but the action is not yet complete.
    InProgress,
}

#[derive(Component)]
pub struct ActionQueue {
    /// The queue of actions to be performed.
    actions: VecDeque<(Box<dyn Action>, ActionState)>,
    /// Actions that should be added to the beginning of the queue.
    to_add_front: VecDeque<(Box<dyn Action>, ActionState)>,
    /// Actions that should be added to the end of the queue.
    to_add_back: VecDeque<(Box<dyn Action>, ActionState)>,
}

impl ActionQueue {
    /// Creates an empty action queue.
    pub fn new() -> ActionQueue {
        ActionQueue {
            actions: VecDeque::new(),
            to_add_front: VecDeque::new(),
            to_add_back: VecDeque::new(),
        }
    }

    /// Determines whether the queue has any actions in it.
    pub fn is_empty(&self) -> bool {
        self.actions.is_empty() && self.to_add_front.is_empty() && self.to_add_back.is_empty()
    }

    /// Determines the total number of actions in the queue.
    pub fn number_of_actions(&self) -> usize {
        self.actions.len() + self.to_add_front.len() + self.to_add_back.len()
    }

    /// Determines if calling `update_queue` would modify the main actions queue.
    fn needs_update(&self) -> bool {
        !self.to_add_front.is_empty() || !self.to_add_back.is_empty()
    }

    /// Adds the actions from `to_add_front` and `to_add_back` to the main actions queue.
    fn update_queue(&mut self) {
        for action in self.to_add_front.drain(0..) {
            self.actions.push_front(action);
        }

        self.actions.extend(self.to_add_back.drain(0..));
    }

    /// Clears all queued actions for the provided entity, interrupting any actions that are in progress.
    pub fn clear(world: &mut World, entity: Entity) {
        ActionQueue::cancel(|_| true, world, entity);
    }

    /// Cancels actions for the provided entity for which the provided function returns true, interrupting any actions that are in progress.
    pub fn cancel<F>(should_cancel: F, world: &mut World, entity: Entity)
    where
        F: Fn(&dyn Action) -> bool,
    {
        let mut removed_actions = Vec::new();

        if let Some(mut action_queue) = world.get_mut::<ActionQueue>(entity) {
            removed_actions.extend(remove_if(&mut action_queue.to_add_front, &should_cancel));
            removed_actions.extend(remove_if(&mut action_queue.actions, &should_cancel));
            removed_actions.extend(remove_if(&mut action_queue.to_add_back, &should_cancel));
        }

        for (action, state) in removed_actions {
            if let ActionState::InProgress = state {
                interrupt_action(action.as_ref(), entity, world);
            }
        }
    }

    /// Determines if the provided entity has any actions queued.
    pub fn has_any_queued_actions(world: &World, entity: Entity) -> bool {
        world
            .get::<ActionQueue>(entity)
            .map(|queue| !queue.is_empty())
            .unwrap_or(false)
    }

    /// Queues an action for the provided entity
    pub fn queue(world: &mut World, performing_entity: Entity, action: Box<dyn Action>) {
        if let Some(mut action_queue) = world.get_mut::<ActionQueue>(performing_entity) {
            action_queue
                .to_add_back
                .push_back((action, ActionState::NotStarted));
        } else {
            world.entity_mut(performing_entity).insert(ActionQueue {
                actions: VecDeque::new(),
                to_add_front: VecDeque::new(),
                to_add_back: [(action, ActionState::NotStarted)].into(),
            });
        }
    }

    /// Queues an action for the provided entity to perform before its other queued actions.
    pub fn queue_first(world: &mut World, performing_entity: Entity, action: Box<dyn Action>) {
        queue_action_first_with_state(world, performing_entity, action, ActionState::NotStarted);
    }
}

/// Removes all the actions from `actions` that return true when passed to `should_cancel`.
/// Returns the removed actions.
fn remove_if<F>(
    actions: &mut VecDeque<(Box<dyn Action>, ActionState)>,
    should_cancel: &F,
) -> Vec<(Box<dyn Action>, ActionState)>
where
    F: Fn(&dyn Action) -> bool,
{
    let mut removed_actions = Vec::new();

    /*
      This takes all the actions out of the queue, and then adds back the ones that shouldn't be canceled, which seems silly, but you can't
      remove from a list while iterating over it, and this is the only way I was able to get the ownership to work.
    */
    let mut actions_to_keep = VecDeque::new();
    for (action, state) in actions.drain(0..) {
        if should_cancel(action.as_ref()) {
            removed_actions.push((action, state));
        } else {
            actions_to_keep.push_back((action, state));
        }
    }
    *actions = actions_to_keep;

    removed_actions
}

/// Queues an action with the provided state for the provided entity to perform before its other queued actions.
fn queue_action_first_with_state(
    world: &mut World,
    performing_entity: Entity,
    action: Box<dyn Action>,
    state: ActionState,
) {
    if let Some(mut action_queue) = world.get_mut::<ActionQueue>(performing_entity) {
        action_queue.to_add_front.push_back((action, state));
    } else {
        world.entity_mut(performing_entity).insert(ActionQueue {
            actions: VecDeque::new(),
            to_add_front: [(action, state)].into(),
            to_add_back: VecDeque::new(),
        });
    }
}

/// Performs queued actions if all players have one queued.
/// Returns `true` if any actions were performed, `false` otherwise.
pub fn try_perform_queued_actions(world: &mut World) -> bool {
    let mut loops = 0;
    let mut any_actions_performed = false;
    loop {
        if loops >= MAX_ACTION_QUEUE_LOOPS {
            panic!("players still have actions queued after {loops} loops")
        }
        loops += 1;

        debug!("Performing queued actions...");
        world.resource_mut::<InterruptedEntities>().0.clear();

        // first deal with actions that don't require a tick
        let entities_with_action_queues = world
            .query::<(Entity, &mut ActionQueue)>()
            .iter_mut(world)
            .map(|(entity, mut action_queue)| {
                action_queue.update_queue();
                entity
            })
            .collect::<Vec<Entity>>();

        for entity in entities_with_action_queues.into_iter() {
            let any_tickless_actions_performed = perform_tickless_actions(entity, world);
            if any_tickless_actions_performed {
                any_actions_performed = true;
            }
        }

        // now each player's action queue should either be empty, or have an action at the front that may require a tick to perform
        let mut entities_with_actions = Vec::new();
        let afk_timeout = world.resource::<GameOptions>().afk_timeout;
        // players with actions
        for (entity, mut action_queue, player) in world
            .query::<(Entity, &mut ActionQueue, &Player)>()
            .iter_mut(world)
        {
            action_queue.update_queue();
            if !action_queue.actions.is_empty() {
                debug!("{entity:?} has a queued action");
                entities_with_actions.push(entity);
            } else if !player.is_afk(afk_timeout) {
                // somebody doesn't have any action queued yet, so don't perform any
                debug!("{entity:?} has no queued actions, not performing any");
                return any_actions_performed;
            }
        }

        if entities_with_actions.is_empty() {
            return any_actions_performed;
        }

        // non-players with actions
        for (entity, mut action_queue) in world
            .query_filtered::<(Entity, &mut ActionQueue), Without<Player>>()
            .iter_mut(world)
        {
            action_queue.update_queue();
            if action_queue.actions.is_empty() {
                continue;
            }

            debug!("{entity:?} has a queued action");
            entities_with_actions.push(entity);
        }

        let entities_with_actions = sort_entities_with_actions(entities_with_actions, world);

        // if the first one to act is a player whose action is invalid, let them do something else before anybody acts
        // (only the first one, because what the others need to do might depend on what happens before it's their turn)
        let first_entity = entities_with_actions[0];
        if world.get::<Player>(first_entity).is_some() {
            let Some((action, state)) =
                determine_action_to_perform(first_entity, world, |a, _| a.may_require_tick())
            else {
                continue;
            };

            // put back the action since it's not time to perform it yet
            put_action_back_in_queue(action, state, first_entity, world);
        }

        let mut results = Vec::new();
        let mut entities_with_performed_actions: HashSet<Entity> = HashSet::new();

        // perform any interacting actions first
        for entity in &entities_with_actions {
            if entities_with_performed_actions.contains(entity) {
                continue;
            }

            // new tickless actions may have been queued for this entity due to previously performed actions, so clear 'em out
            perform_tickless_actions(*entity, world);

            let Some((action, state)) =
                determine_action_to_perform(*entity, world, |a, w| a.has_interaction_handlers(w))
            else {
                continue;
            };

            let Some(target_entity) = action.get_interaction_target(world) else {
                // put back the action since it's not going to be performed
                put_action_back_in_queue(action, state, *entity, world);
                continue;
            };

            if entities_with_performed_actions.contains(&target_entity) {
                // the target entity already had an action performed this tick, so don't want to pull another action off its queue since that action should wait until next tick
                put_action_back_in_queue(action, state, *entity, world);
                continue;
            }

            let Some((other_action, other_state)) =
                determine_action_to_perform(target_entity, world, |_, _| true)
            else {
                // put back the action since it's not going to be performed
                put_action_back_in_queue(action, state, *entity, world);
                continue;
            };

            let ActionInteractionResult::Interacted(mut this_result, mut other_result) =
                action.try_interact(*entity, target_entity, other_action.as_ref(), world)
            else {
                // put back the actions since they weren't performed
                put_action_back_in_queue(action, state, *entity, world);
                put_action_back_in_queue(other_action, other_state, target_entity, world);
                continue;
            };

            any_actions_performed = true;

            handle_action_result(*entity, action.as_ref(), &mut this_result, world);
            handle_action_result(
                target_entity,
                other_action.as_ref(),
                &mut other_result,
                world,
            );

            results.push((*entity, action, this_result));
            results.push((target_entity, other_action, other_result));

            entities_with_performed_actions.insert(*entity);
            entities_with_performed_actions.insert(target_entity);
        }

        for entity in entities_with_actions
            .into_iter()
            .filter(|e| !entities_with_performed_actions.contains(e))
        {
            // new tickless actions may have been queued for this entity due to previously performed actions, so clear 'em out
            perform_tickless_actions(entity, world);

            if let Some((mut action, _)) = determine_action_to_perform(entity, world, |_, _| true) {
                debug!("Entity {entity:?} is performing action {action:?}");
                let mut result = action.perform(entity, world);
                any_actions_performed = true;

                handle_action_result(entity, action.as_ref(), &mut result, world);

                results.push((entity, action, result));
            }
        }

        if results.iter().any(|(_, _, result)| result.should_tick) {
            tick(world);
        }

        for (entity, action, result) in results.into_iter() {
            if !result.is_complete {
                if world.resource::<InterruptedEntities>().0.contains(&entity) {
                    // cancel all other queued actions for this entity
                    if let Some(mut action_queue) = world.get_mut::<ActionQueue>(entity) {
                        action_queue.actions.clear();
                    }
                    interrupt_action(action.as_ref(), entity, world);
                    // the action was interrupted, so just drop it
                } else {
                    queue_action_first_with_state(world, entity, action, ActionState::InProgress);
                }
            }
        }
    }
}

/// Sorts entities that want to take actions by priority.
/// Entities with higher agility scores have higher priority.
/// In case of a tie, players are higher priority than non-players, and players are sorted by their entity ID.
fn sort_entities_with_actions(mut entities: Vec<Entity>, world: &World) -> Vec<Entity> {
    entities.sort_by(|a, b| {
        let agility_a = world
            .get::<Stats>(*a)
            .map(|stats| stats.get_attribute_value(&Attribute::Agility).total)
            .unwrap_or(0.0);
        let agility_b = world
            .get::<Stats>(*b)
            .map(|stats| stats.get_attribute_value(&Attribute::Agility).total)
            .unwrap_or(0.0);

        agility_a
            .total_cmp(&agility_b)
            // reverse so entities with higher agility are at the beginning of the list (and therefore take their actions earlier)
            .reverse()
            .then_with(|| {
                let a_is_player = world.get::<Player>(*a).is_some();
                let b_is_player = world.get::<Player>(*b).is_some();

                // reverse so players go earlier in case of agility score ties
                a_is_player.cmp(&b_is_player).reverse()
            })
            // fall back to ordering by however `Entity` is sorted
            .then_with(|| a.cmp(b))
    });

    entities
}

/// Determines the next action for the provided entity to perform and sends pre-perform notifications for it, if the next action for the entity to perform passes the provided filter function.
fn determine_action_to_perform<F>(
    entity: Entity,
    world: &mut World,
    filter_fn: F,
) -> Option<(Box<dyn Action>, ActionState)>
where
    F: Fn(&Box<dyn Action>, &World) -> bool,
{
    let mut loops = 0;
    loop {
        if loops >= MAX_ACTION_NOTIFICATION_LOOPS {
            panic!("action queue for entity {entity:?} still changing after {loops} loops")
        }
        loops += 1;

        let mut action_queue = world.get_mut::<ActionQueue>(entity)?;
        action_queue.update_queue();

        // re-borrow action queue as immutable so the filter fn can take in an immutable world
        let action_queue = world.get::<ActionQueue>(entity)?;

        if action_queue
            .actions
            .front()
            .is_none_or(|(action, _)| !filter_fn(action, world))
        {
            return None;
        }

        let mut action_queue = world.get_mut::<ActionQueue>(entity)?;
        let (action, state) = action_queue.actions.pop_front()?;

        action.send_before_notification(
            BeforeActionNotification {
                performing_entity: entity,
            },
            world,
        );

        let mut action_queue = world.get_mut::<ActionQueue>(entity)?;
        if action_queue.needs_update() {
            // handlers for the before notification caused new actions to be queued, so make sure the correct action will be executed in case the
            // one we've got shouldn't be the first one anymore

            // `action` came from the front of the queue, so put it back
            action_queue.actions.push_front((action, state));
            // add newly queued actions on either side of it
            action_queue.update_queue();
            continue;
        }

        let verify_results = action.send_verify_notification(
            VerifyActionNotification {
                performing_entity: entity,
            },
            world,
        );

        let mut is_valid = true;
        for verify_result in verify_results {
            if !verify_result.is_valid {
                is_valid = false;
                send_messages(&verify_result.messages, world);
            }
        }

        if is_valid {
            return Some((action, state));
        } else {
            debug!("action {action:?} is invalid, canceling");
            // don't put the action back, it's invalid so just drop it
            continue;
        }
    }
}

/// Puts an action back in the queue of `entity`.
///
/// This is for when an action was retrieved from `determine_action_to_perform`, but then it wasn't actually performed.
fn put_action_back_in_queue(
    action: Box<dyn Action>,
    state: ActionState,
    entity: Entity,
    world: &mut World,
) {
    if let Some(mut action_queue) = world.get_mut::<ActionQueue>(entity) {
        // `action` came from the front of the queue (via `determine_action_to_perform`)
        action_queue.actions.push_front((action, state));
    }
}

/// Sends messages and notifications, and performs post effects for an action result.
fn handle_action_result(
    entity: Entity,
    action: &dyn Action,
    result: &mut ActionResult,
    world: &mut World,
) {
    send_messages(&result.messages, world);
    action.send_after_perform_notification(
        AfterActionPerformNotification {
            performing_entity: entity,
            action_complete: result.is_complete,
            action_successful: result.was_successful,
        },
        world,
    );

    if result.is_complete {
        action.send_end_notification(
            ActionEndNotification {
                performing_entity: entity,
                action_interrupted: false,
            },
            world,
        );
    }

    result.post_effects.drain(..).for_each(|f| f(world));
}

/// Starting at the beginning of the provided entity's action queue, performs actions that don't require a tick until one that does require a tick,
/// or the end of the queue, is reached.
///
/// Returns `true` if any actions were performed, `false` otherwise.
fn perform_tickless_actions(entity: Entity, world: &mut World) -> bool {
    let mut any_actions_performed = false;
    loop {
        if let Some((mut action, _)) =
            determine_action_to_perform(entity, world, |action, _| !action.may_require_tick())
        {
            debug!("Entity {entity:?} is performing action {action:?}");
            let mut result = action.perform(entity, world);
            any_actions_performed = true;
            send_messages(&result.messages, world);
            action.send_after_perform_notification(
                AfterActionPerformNotification {
                    performing_entity: entity,
                    action_complete: result.is_complete,
                    action_successful: result.was_successful,
                },
                world,
            );

            if result.is_complete {
                action.send_end_notification(
                    ActionEndNotification {
                        performing_entity: entity,
                        action_interrupted: false,
                    },
                    world,
                );
            }

            result.post_effects.drain(..).for_each(|f| f(world));

            if !result.is_complete {
                ActionQueue::queue_first(world, entity, action);
            }
        } else {
            debug!("Done performing tickless actions for entity {entity:?}");
            return any_actions_performed;
        }
    }
}

/// Interrupts the provided action being performed by the provided entity.
fn interrupt_action(action: &dyn Action, entity: Entity, world: &mut World) {
    let interrupt_result = action.interrupt(entity, world);
    send_messages(&interrupt_result.messages, world);

    action.send_end_notification(
        ActionEndNotification {
            performing_entity: entity,
            action_interrupted: true,
        },
        world,
    );
}

#[cfg(test)]
mod tests {
    use crate::{
        action::{ActionNotificationSender, MoveAction},
        component::{CombatRange, CombatState, EquippedItems, Room, Vitals},
        game_map::Coordinates,
        handle_input,
        test_utils::{spawn_entity_in_location, TestPlayer},
        world_setup::{connect_open, spawn_room},
        Color, Direction, Game, MapIcon, SpawnRoom, Time,
    };

    use super::*;

    #[test]
    fn invalid_action_does_not_take_a_tick() {
        let (game, [player]) = set_up_game();

        // there's no message about the NPC leaving, because it has to wait until the player does something valid
        assert_eq!(
            vec!["You already have your medium thing."],
            enter("get medium thing", &player, &game)
        );
        assert_ticks_passed(0, &game);
    }

    #[test]
    fn throw_at_target_that_left_does_not_take_a_tick() {
        let (game, [player]) = set_up_game();

        assert_eq!(
            vec![
                "You take out your water bottle.",
                "The entity npc name walks north.",
                "the entity npc name isn't here.",
            ],
            enter("throw bottle at entity npc name", &player, &game)
        );
        // only taking out the bottle took a tick
        assert_ticks_passed(1, &game);
    }

    #[test]
    fn invalid_action_does_not_use_up_action_of_next_player() {
        let (game, [player_1, player_2]) = set_up_game();

        assert_eq!(vec!["Action queued."], enter("wait", &player_2, &game));

        assert_eq!(
            vec!["You already have your medium thing."],
            enter("get medium thing", &player_1, &game)
        );
        assert_ticks_passed(0, &game);

        // now both of them wait
        let expected_messages = vec![
            "You wait for a few seconds.",
            "The entity npc name walks north.",
        ];
        assert_eq!(expected_messages, enter("wait", &player_1, &game));
        assert_eq!(expected_messages, receive_messages(&player_2));
        assert_ticks_passed(1, &game);
    }

    #[test]
    fn invalid_action_does_not_affect_next_player() {
        let (game, [player_1, player_2, player_3]) = set_up_game();
        CombatState::set_in_combat(
            player_2.entity,
            player_3.entity,
            CombatRange::Long,
            &mut game.world.write().unwrap(),
        );
        enter("equip bottle", &player_2, &game);
        enter("wait", &player_3, &game);
        enter("wait", &player_1, &game);

        // player 3's action might interact with player 2's action, so that one gets looked at before it's player 2's turn
        enter("drop bottle", &player_2, &game);
        enter("approach", &player_3, &game);
        enter("get medium thing", &player_1, &game);

        // the bottle would've been unequipped if player 2's action had been looked at
        let world = game.world.read().unwrap();
        let equipped_items = world.get::<EquippedItems>(player_2.entity).unwrap();
        assert_eq!(1, equipped_items.get_items().len());
    }

    #[test]
    fn invalid_action_takes_a_tick_if_somebody_already_acted() {
        let (game, [player_1, player_2]) = set_up_game();

        assert_eq!(vec!["Action queued."], enter("wait", &player_1, &game));

        assert_eq!(
            vec![
                "You already have your medium thing.",
                "The entity npc name walks north.",
            ],
            enter("get medium thing", &player_2, &game)
        );
        assert_ticks_passed(1, &game);
    }

    /// Handles input from the provided player, and returns the messages they receive because of it
    fn enter(input: &str, player: &TestPlayer, game: &Game) -> Vec<String> {
        // skip past any previous messages (like a description of the room the player spawned in)
        player.message_receiver.drain();
        handle_input(&game.world, input.to_string(), player.entity);

        receive_messages(player)
    }

    /// Gets the contents of all the messages the provided player hasn't seen yet
    fn receive_messages(player: &TestPlayer) -> Vec<String> {
        player
            .message_receiver
            .drain()
            .map(|(message, _)| match message {
                GameMessage::Error(content) | GameMessage::Message { content, .. } => content,
                m => panic!("Unexpected message: {m:?}"),
            })
            .collect()
    }

    /// Asserts that the provided number of ticks have happened since the game started
    fn assert_ticks_passed(expected_ticks: u32, game: &Game) {
        let mut expected_time = Time::new();
        for _ in 0..expected_ticks {
            expected_time.tick();
        }

        let world = game.world.read().unwrap();
        assert_eq!(&expected_time, world.resource::<Time>());
    }

    /// Creates a game with players who act in the order they're returned, and an NPC that's about to walk north and then come back
    fn set_up_game<const NUM_PLAYERS: usize>() -> (Game, [TestPlayer; NUM_PLAYERS]) {
        let mut game = Game::new(GameOptions {
            skip_worldgen: true,
            ..GameOptions::default()
        });

        let mut world = game.world.write().unwrap();
        let [south_room, north_room] = [0, 1].map(|y| {
            spawn_room(
                Room {
                    name: "room name".to_string(),
                    description: "it's a room".to_string(),
                    map_icon: MapIcon::new_uniform(Color::Black, Color::White, ['[', ']']),
                },
                Coordinates {
                    x: 0,
                    y,
                    z: 0,
                    parent: None,
                },
                &mut world,
            )
        });
        connect_open(south_room, Direction::North, north_room, &mut world);
        let spawn_room_coords = world.get::<Coordinates>(south_room).unwrap().clone();
        world.insert_resource(SpawnRoom(spawn_room_coords));

        let npc = spawn_entity_in_location("npc", south_room, &mut world);
        world.entity_mut(npc).insert(Vitals::new());
        for direction in [Direction::North, Direction::South] {
            ActionQueue::queue(
                &mut world,
                npc,
                Box::new(MoveAction {
                    direction,
                    notification_sender: ActionNotificationSender::new(),
                }),
            );
        }
        drop(world);

        let players = std::array::from_fn(|i| {
            let (entity, command_sender, message_receiver) =
                game.add_player(format!("player {}", i + 1));
            TestPlayer {
                entity,
                command_sender,
                message_receiver,
            }
        });

        (game, players)
    }
}
