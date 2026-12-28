//! Window-aware pointer hover synchronization helper for compact interactive regions.
//!
//! Tracks `MouseMoveEvent` hitbox membership and `MouseExitEvent` window leaves so hover-revealed
//! controls never remain stuck when the cursor leaves the window directly from a tracked header.

use gpui::{
    AnyElement, Context, DispatchPhase, Entity, HitboxBehavior, IntoElement, MouseExitEvent,
    MouseMoveEvent, Styled, canvas,
};

/// Renders an absolute full-bleed transparent hitbox tracker that synchronizes pointer hover
/// and window-exit state onto `entity` without allocating closures per frame in callers.
pub fn window_hover_tracker<V: 'static>(
    entity: Entity<V>,
    is_hovered: fn(&V) -> bool,
    is_exited: fn(&V) -> bool,
    on_update: fn(&mut V, bool, bool, &mut Context<V>),
) -> AnyElement {
    canvas(
        |bounds, window, _cx| window.insert_hitbox(bounds, HitboxBehavior::Normal),
        move |_bounds, hitbox, window, _cx| {
            let entity_move = entity.clone();

            window.on_mouse_event_with_offset(
                move |_: &MouseMoveEvent, _offset, phase, window, cx| {
                    if phase != DispatchPhase::Bubble {
                        return;
                    }

                    let hovered = hitbox.is_hovered(window);
                    let state = entity_move.read(cx);

                    if is_exited(state) || is_hovered(state) != hovered {
                        entity_move.update(cx, |this, cx| {
                            on_update(this, hovered, false, cx);
                        });
                    }
                },
            );

            let entity_exit = entity;

            window.on_mouse_event_with_offset(
                move |_: &MouseExitEvent, _offset, phase, _window, cx| {
                    if phase != DispatchPhase::Bubble {
                        return;
                    }

                    let state = entity_exit.read(cx);

                    if !is_exited(state) || is_hovered(state) {
                        entity_exit.update(cx, |this, cx| {
                            on_update(this, false, true, cx);
                        });
                    }
                },
            );
        },
    )
    .absolute()
    .inset_0()
    .into_any_element()
}
