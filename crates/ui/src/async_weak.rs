//! Non-reentrant weak entity handle that restricts access to async or deferred contexts.
//!
//! Storing `AsyncWeakEntity<Parent>` instead of a raw `WeakEntity<Parent>` in child stores
//! or child views prevents synchronous `parent.update(cx, ...)` or `parent.read(cx)` calls
//! from compiling inside synchronous `&mut Context<Self>` / `&mut App` methods.

use gpui::{App, AsyncApp, Context, Entity, EntityId, Result, WeakEntity, Window};

/// Weak reference to a GPUI entity whose read/update operations only run asynchronously
/// (`&mut AsyncApp`) or via `cx.defer` / `window.defer` after the active update stack unwinds.
pub struct AsyncWeakEntity<T>(WeakEntity<T>);

impl<T> Clone for AsyncWeakEntity<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<T> From<WeakEntity<T>> for AsyncWeakEntity<T> {
    fn from(weak: WeakEntity<T>) -> Self {
        Self(weak)
    }
}

impl<T: 'static> From<&Entity<T>> for AsyncWeakEntity<T> {
    fn from(entity: &Entity<T>) -> Self {
        Self(entity.downgrade())
    }
}

impl<T> AsyncWeakEntity<T> {
    pub fn new(weak: WeakEntity<T>) -> Self {
        Self(weak)
    }

    pub fn entity_id(&self) -> EntityId {
        self.0.entity_id()
    }
}

impl<T: 'static> AsyncWeakEntity<T> {
    pub fn from_entity(entity: &Entity<T>) -> Self {
        Self(entity.downgrade())
    }

    pub fn is_alive(&self) -> bool {
        self.0.upgrade().is_some()
    }

    /// Updates the target entity from an async foreground task (`&mut AsyncApp`).
    ///
    /// Rejects synchronous `&mut App` / `&mut Context<_>` at compile time so a child entity
    /// cannot synchronously re-enter an already-leased ancestor entity.
    pub fn update<R>(
        &self,
        cx: &mut AsyncApp,
        f: impl FnOnce(&mut T, &mut Context<T>) -> R,
    ) -> Result<R> {
        self.0.update(cx, f)
    }

    /// Reads the target entity from an async foreground task (`&AsyncApp`).
    pub fn read_with<R>(&self, cx: &AsyncApp, f: impl FnOnce(&T, &App) -> R) -> Result<R> {
        self.0.read_with(cx, f)
    }

    /// Schedules an update via `cx.defer`, running once the active update stack unwinds and
    /// releases all entity leases (before the next frame renders).
    pub fn defer_update(&self, cx: &mut App, f: impl FnOnce(&mut T, &mut Context<T>) + 'static) {
        let weak = self.0.clone();

        cx.defer(move |cx| {
            let _ = weak.update(cx, f);
        });
    }

    /// Schedules a window-aware update via `window.defer`, running once the active update stack
    /// unwinds and releases all entity leases (before the next frame renders).
    pub fn defer_update_in(
        &self,
        window: &mut Window,
        cx: &mut App,
        f: impl FnOnce(&mut T, &mut Window, &mut Context<T>) + 'static,
    ) {
        let weak = self.0.clone();

        window.defer(cx, move |window, cx| {
            let _ = weak.update(cx, |this, cx| f(this, window, cx));
        });
    }
}

#[cfg(test)]
mod tests {
    use gpui::{AppContext, Entity, TestAppContext};

    use super::AsyncWeakEntity;

    struct Parent {
        child: Entity<Child>,
        counter: usize,
    }

    struct Child {
        parent: AsyncWeakEntity<Parent>,
    }

    #[gpui::test]
    async fn defer_update_from_child_during_parent_update_does_not_reenter(
        cx: &mut TestAppContext,
    ) {
        let parent = cx.new(|cx| {
            let weak_parent = AsyncWeakEntity::new(cx.weak_entity());
            let child = cx.new(|_| Child {
                parent: weak_parent,
            });
            Parent { child, counter: 0 }
        });

        parent.update(cx, |p, cx| {
            p.child.update(cx, |child, cx| {
                child.parent.defer_update(cx, |parent, _| {
                    parent.counter += 1;
                });
            });
            assert_eq!(p.counter, 0);
        });

        assert_eq!(parent.read_with(cx, |p, _| p.counter), 1);
    }

    #[gpui::test]
    async fn async_update_and_read_with_work_on_foreground_task(cx: &mut TestAppContext) {
        let parent = cx.new(|cx| {
            let weak_parent = AsyncWeakEntity::new(cx.weak_entity());
            let child = cx.new(|_| Child {
                parent: weak_parent,
            });
            Parent { child, counter: 0 }
        });

        let weak = AsyncWeakEntity::from_entity(&parent);
        assert!(weak.is_alive());
        assert_eq!(weak.entity_id(), parent.entity_id());

        let task = cx.update(|cx| {
            cx.spawn(async move |cx| {
                weak.update(cx, |p, _| {
                    p.counter = 42;
                })
                .expect("async update");

                weak.read_with(cx, |p, _| p.counter).expect("async read")
            })
        });

        assert_eq!(task.await, 42);
    }
}
