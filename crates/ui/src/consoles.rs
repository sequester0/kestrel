//! Registry of open SQL consoles keyed by connection and ordinal.
//!
//! The registry is pure state so its ordinal assignment and MRU bookkeeping can be tested without
//! a window or an app. Console panels themselves live in the dock; this maps their entity ids to
//! the connection and ordinal shown in their tab titles, and remembers which console was used
//! last per connection and overall.

use gpui_kit::EntityId;
use uuid::Uuid;

/// One open console tracked by [`ConsoleRegistry`].
pub struct ConsoleEntry<T> {
    /// Entity id of the panel representing the console.
    pub key: EntityId,
    /// Connection profile the console is bound to.
    pub connection_id: Uuid,
    /// Positive ordinal shown as `console_{ordinal}` in the tab title.
    pub ordinal: u32,
    /// Monotonic recency stamp updated by insertion and [`ConsoleRegistry::touch`].
    last_used: u64,
    /// The panel entity (or whatever value the caller associates with the entry).
    pub value: T,
}

/// Tracks every open console and its MRU ordering.
pub struct ConsoleRegistry<T> {
    entries: Vec<ConsoleEntry<T>>,
    clock: u64,
}

impl<T> Default for ConsoleRegistry<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> ConsoleRegistry<T> {
    /// Creates an empty registry.
    pub fn new() -> Self {
        Self {
            entries: Vec::new(),
            clock: 0,
        }
    }

    fn tick(&mut self) -> u64 {
        self.clock = self.clock.wrapping_add(1);
        self.clock
    }

    /// Lowest unused positive ordinal for `connection_id`.
    ///
    /// Ordinal 1 is used first; removing a console frees its ordinal so the next console of that
    /// connection reuses the gap.
    pub fn next_ordinal(&self, connection_id: Uuid) -> u32 {
        self.next_ordinal_where(connection_id, |_| true)
    }

    /// Lowest unused positive ordinal among entries matching `include`.
    ///
    /// Table preview consoles carry a custom tab title instead of `console_N`, so the workspace
    /// allocates their ordinals from a separate pool and manual consoles keep starting at 1.
    pub fn next_ordinal_where(
        &self,
        connection_id: Uuid,
        include: impl Fn(&ConsoleEntry<T>) -> bool,
    ) -> u32 {
        let mut used: Vec<u32> = self
            .entries
            .iter()
            .filter(|entry| entry.connection_id == connection_id && include(entry))
            .map(|entry| entry.ordinal)
            .collect();
        used.sort_unstable();

        let mut candidate = 1u32;
        for ordinal in used {
            if ordinal == candidate {
                candidate = candidate.saturating_add(1);
            } else if ordinal > candidate {
                break;
            }
        }
        candidate
    }

    /// Adds a console and marks it as the most recently used.
    pub fn insert(&mut self, key: EntityId, connection_id: Uuid, ordinal: u32, value: T) {
        let last_used = self.tick();
        if let Some(entry) = self.entries.iter_mut().find(|entry| entry.key == key) {
            entry.connection_id = connection_id;
            entry.ordinal = ordinal;
            entry.last_used = last_used;
            entry.value = value;
            return;
        }
        self.entries.push(ConsoleEntry {
            key,
            connection_id,
            ordinal,
            last_used,
            value,
        });
    }

    /// Marks the console with `key` as the most recently used.
    pub fn touch(&mut self, key: EntityId) {
        let last_used = self.tick();
        if let Some(entry) = self.entries.iter_mut().find(|entry| entry.key == key) {
            entry.last_used = last_used;
        }
    }

    /// Removes the console with `key`, returning it when present.
    pub fn remove(&mut self, key: EntityId) -> Option<ConsoleEntry<T>> {
        let index = self.entries.iter().position(|entry| entry.key == key)?;
        Some(self.entries.remove(index))
    }

    /// Removes every console of `connection_id`, returning them in their previous order.
    pub fn remove_connection(&mut self, connection_id: Uuid) -> Vec<ConsoleEntry<T>> {
        let mut removed = Vec::new();
        let mut kept = Vec::with_capacity(self.entries.len());
        for entry in self.entries.drain(..) {
            if entry.connection_id == connection_id {
                removed.push(entry);
            } else {
                kept.push(entry);
            }
        }
        self.entries = kept;
        removed
    }

    /// Looks up one console by its entity key.
    pub fn get(&self, key: EntityId) -> Option<&ConsoleEntry<T>> {
        self.entries.iter().find(|entry| entry.key == key)
    }

    /// The most recently used console of `connection_id`.
    pub fn most_recent(&self, connection_id: Uuid) -> Option<&ConsoleEntry<T>> {
        self.entries
            .iter()
            .filter(|entry| entry.connection_id == connection_id)
            .max_by_key(|entry| entry.last_used)
    }

    /// The most recently used console across every connection.
    pub fn most_recent_any(&self) -> Option<&ConsoleEntry<T>> {
        self.entries.iter().max_by_key(|entry| entry.last_used)
    }

    /// Every console of `connection_id`.
    pub fn iter_connection(&self, connection_id: Uuid) -> impl Iterator<Item = &ConsoleEntry<T>> {
        self.entries
            .iter()
            .filter(move |entry| entry.connection_id == connection_id)
    }

    /// Every console in the registry.
    pub fn iter(&self) -> impl Iterator<Item = &ConsoleEntry<T>> {
        self.entries.iter()
    }

    /// Whether no console is open.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::ConsoleRegistry;
    use gpui_kit::EntityId;
    use uuid::Uuid;

    fn key(raw: u64) -> EntityId {
        EntityId::from(raw)
    }

    fn connection(raw: u128) -> Uuid {
        Uuid::from_u128(raw)
    }

    #[test]
    fn next_ordinal_picks_the_lowest_free_positive_integer() {
        let connection_id = connection(1);
        let other = connection(2);
        let mut registry = ConsoleRegistry::<u32>::new();
        assert!(registry.is_empty());
        assert_eq!(registry.next_ordinal(connection_id), 1);
        assert_eq!(registry.next_ordinal(other), 1);

        registry.insert(key(1), connection_id, 1, 10);
        assert_eq!(registry.next_ordinal(connection_id), 2);
        registry.insert(key(2), connection_id, 2, 20);
        assert_eq!(registry.next_ordinal(connection_id), 3);

        let removed = registry.remove(key(1)).expect("console 1 is tracked");
        assert_eq!(removed.ordinal, 1);
        assert_eq!(registry.next_ordinal(connection_id), 1);

        registry.insert(key(3), connection_id, 1, 30);
        assert_eq!(registry.next_ordinal(connection_id), 3);
        assert_eq!(registry.next_ordinal(other), 1);
    }

    #[test]
    fn recency_follows_insert_touch_and_remove() {
        let connection_id = connection(1);
        let other = connection(2);
        let mut registry = ConsoleRegistry::<&'static str>::new();
        registry.insert(key(1), connection_id, 1, "first");
        registry.insert(key(2), connection_id, 2, "second");
        registry.insert(key(3), other, 1, "other");

        assert_eq!(
            registry.most_recent(connection_id).map(|entry| entry.value),
            Some("second")
        );
        assert_eq!(
            registry.most_recent_any().map(|entry| entry.value),
            Some("other")
        );

        registry.touch(key(1));
        assert_eq!(
            registry.most_recent(connection_id).map(|entry| entry.value),
            Some("first")
        );
        assert_eq!(
            registry.most_recent_any().map(|entry| entry.value),
            Some("first")
        );
        assert_eq!(registry.get(key(1)).map(|entry| entry.value), Some("first"));

        let removed = registry.remove(key(1)).expect("console 1 is tracked");
        assert_eq!(removed.value, "first");
        assert!(registry.get(key(1)).is_none());
        assert_eq!(
            registry.most_recent(connection_id).map(|entry| entry.value),
            Some("second")
        );
        assert_eq!(
            registry.most_recent_any().map(|entry| entry.value),
            Some("other")
        );
    }

    #[test]
    fn remove_connection_drops_only_that_connections_consoles() {
        let first = connection(1);
        let second = connection(2);
        let mut registry = ConsoleRegistry::<u32>::new();
        registry.insert(key(1), first, 1, 10);
        registry.insert(key(2), first, 2, 20);
        registry.insert(key(3), second, 1, 30);

        let removed = registry.remove_connection(first);
        assert_eq!(
            removed
                .iter()
                .map(|entry| (entry.key, entry.ordinal, entry.value))
                .collect::<Vec<_>>(),
            vec![(key(1), 1, 10), (key(2), 2, 20)]
        );
        assert_eq!(registry.iter_connection(first).count(), 0);
        assert_eq!(
            registry
                .iter_connection(second)
                .map(|entry| entry.value)
                .collect::<Vec<_>>(),
            vec![30]
        );
        assert_eq!(registry.iter().count(), 1);
        assert!(!registry.is_empty());
    }
}
