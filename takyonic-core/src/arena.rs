//! Safe, `std`-only chunked arena allocator for query-lifetime temporaries.
//!
//! Each distinct `T` gets a pool of pre-sized `Vec<T>` chunks. Allocation is a
//! `push` into the current chunk (amortised O(1)); when a chunk fills, a new
//! chunk is started, so pointers into existing chunks never move. All values
//! are dropped and all capacity retained in one deterministic [`Arena::reset`],
//! which makes the arena suitable for per-query AST nodes and intermediates.
//!
//! The type is also exported as [`QueryArena`] to match the architecture
//! terminology.

use std::any::Any;
use std::fmt;
use std::marker::PhantomData;

const DEFAULT_CHUNK_CAPACITY: usize = 64;

/// Type-erased operations required by [`Arena`] for each value type.
trait ArenaPool: Any {
    fn as_any(&self) -> &dyn Any;
    fn as_any_mut(&mut self) -> &mut dyn Any;
    fn clear(&mut self);
    fn retain_first_chunk(&mut self);
}

struct ArenaPoolFor<T: 'static> {
    chunks: Vec<Vec<T>>,
}

impl<T: 'static> ArenaPoolFor<T> {
    fn alloc(&mut self, value: T, chunk_capacity: usize) -> (usize, usize) {
        if self.chunks.is_empty() {
            self.chunks.push(Vec::with_capacity(chunk_capacity));
        }
        let mut chunk_index = self.chunks.len() - 1;
        if self.chunks[chunk_index].len() == self.chunks[chunk_index].capacity() {
            self.chunks.push(Vec::with_capacity(chunk_capacity));
            chunk_index += 1;
        }
        self.chunks[chunk_index].push(value);
        (chunk_index, self.chunks[chunk_index].len() - 1)
    }
}

impl<T: 'static> ArenaPool for ArenaPoolFor<T> {
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }

    fn clear(&mut self) {
        for chunk in &mut self.chunks {
            chunk.clear();
        }
    }

    fn retain_first_chunk(&mut self) {
        self.chunks.truncate(1);
    }
}

/// Handle to a value allocated in an [`Arena`].
///
/// Handles are stable until [`Arena::reset`] and can be copied freely while
/// the arena remains borrowed immutably or mutably at a higher level.
pub struct ArenaRef<T> {
    pool: usize,
    chunk: usize,
    index: usize,
    marker: PhantomData<fn() -> T>,
}

impl<T> Copy for ArenaRef<T> {}

impl<T> Clone for ArenaRef<T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T> PartialEq for ArenaRef<T> {
    fn eq(&self, other: &Self) -> bool {
        self.pool == other.pool && self.chunk == other.chunk && self.index == other.index
    }
}

impl<T> Eq for ArenaRef<T> {}

impl<T> fmt::Debug for ArenaRef<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ArenaRef")
            .field("pool", &self.pool)
            .field("chunk", &self.chunk)
            .field("index", &self.index)
            .field("type", &std::any::type_name::<T>())
            .finish()
    }
}

/// Query-scoped bump-style arena allocator.
///
/// No value moves while it is live, and [`Arena::reset`] drops every value and
/// reclaims all chunks in a single deterministic pass.
pub struct Arena {
    pools: Vec<Box<dyn ArenaPool>>,
    chunk_capacity: usize,
    len: usize,
}

impl Arena {
    /// Creates an arena with a default chunk capacity of 64 values per type.
    #[must_use]
    pub fn new() -> Self {
        Self::with_chunk_capacity(DEFAULT_CHUNK_CAPACITY)
    }

    /// Creates an arena with `chunk_capacity` slots in each new typed chunk.
    ///
    /// A zero capacity is normalised to one so allocation always progresses.
    #[must_use]
    pub fn with_chunk_capacity(chunk_capacity: usize) -> Self {
        Self {
            pools: Vec::new(),
            chunk_capacity: chunk_capacity.max(1),
            len: 0,
        }
    }

    /// Number of slots per chunk.
    #[must_use]
    pub const fn chunk_capacity(&self) -> usize {
        self.chunk_capacity
    }

    /// Total number of live values across all typed pools.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.len
    }

    /// Returns `true` when no values are live.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Number of distinct typed pools created so far.
    #[must_use]
    pub fn pool_count(&self) -> usize {
        self.pools.len()
    }

    fn pool_index<T: 'static>(&self) -> Option<usize> {
        self.pools
            .iter()
            .position(|pool| pool.as_any().is::<ArenaPoolFor<T>>())
    }

    /// Allocates `value` and returns a stable handle to it.
    pub fn alloc<T: 'static>(&mut self, value: T) -> ArenaRef<T> {
        let pool_index = match self.pool_index::<T>() {
            Some(index) => index,
            None => {
                self.pools
                    .push(Box::new(ArenaPoolFor::<T> { chunks: Vec::new() }));
                self.pools.len() - 1
            }
        };

        let Some(pool) = self.pools[pool_index]
            .as_any_mut()
            .downcast_mut::<ArenaPoolFor<T>>()
        else {
            // The slot was just created for T; replacing it can only happen if
            // an external caller corrupted the pool (impossible through the
            // public API), so recover by rebuilding the typed pool.
            self.pools[pool_index] = Box::new(ArenaPoolFor::<T> { chunks: Vec::new() });
            return self.alloc(value);
        };

        let (chunk, index) = pool.alloc(value, self.chunk_capacity);
        self.len += 1;
        ArenaRef {
            pool: pool_index,
            chunk,
            index,
            marker: PhantomData,
        }
    }

    /// Allocates a cloned slice as an arena-owned [`Vec`].
    pub fn alloc_vec<T: Clone + 'static>(&mut self, items: &[T]) -> ArenaRef<Vec<T>> {
        self.alloc(items.to_vec())
    }

    /// Borrows the value referenced by `handle`, or `None` on a wrong type or
    /// stale handle.
    pub fn get<T: 'static>(&self, handle: ArenaRef<T>) -> Option<&T> {
        let pool = self
            .pools
            .get(handle.pool)?
            .as_any()
            .downcast_ref::<ArenaPoolFor<T>>()?;
        pool.chunks.get(handle.chunk)?.get(handle.index)
    }

    /// Mutably borrows the value referenced by `handle`.
    pub fn get_mut<T: 'static>(&mut self, handle: ArenaRef<T>) -> Option<&mut T> {
        let pool = self
            .pools
            .get_mut(handle.pool)?
            .as_any_mut()
            .downcast_mut::<ArenaPoolFor<T>>()?;
        pool.chunks.get_mut(handle.chunk)?.get_mut(handle.index)
    }

    /// Drops every live value and resets all pools to a single reusable chunk.
    pub fn reset(&mut self) {
        for pool in &mut self.pools {
            pool.clear();
            pool.retain_first_chunk();
        }
        self.len = 0;
    }
}

impl Default for Arena {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for Arena {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Arena")
            .field("chunk_capacity", &self.chunk_capacity)
            .field("pools", &self.pools.len())
            .field("len", &self.len)
            .finish()
    }
}

/// Alias matching the terminology used in `Architecture.md`.
pub type QueryArena = Arena;

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::rc::Rc;

    #[test]
    fn allocate_read_and_mutate() {
        let mut arena = Arena::new();
        assert!(arena.is_empty());
        let first = arena.alloc(41_i64);
        let second = arena.alloc(7_i64);
        assert_eq!(arena.len(), 2);
        assert_eq!(arena.get(first), Some(&41));
        assert_eq!(arena.get(second), Some(&7));
        assert_ne!(first, second);

        if let Some(value) = arena.get_mut(first) {
            *value += 1;
        }
        assert_eq!(arena.get(first), Some(&42));
        assert_eq!(arena.pool_count(), 1);
        assert_eq!(arena.chunk_capacity(), DEFAULT_CHUNK_CAPACITY);
    }

    #[test]
    fn multiple_types_have_independent_pools() {
        let mut arena = Arena::new();
        let text = arena.alloc(String::from("node"));
        let numbers = arena.alloc_vec(&[1_u8, 2, 3]);
        let flag = arena.alloc(true);

        assert_eq!(arena.get(text).map(String::as_str), Some("node"));
        assert_eq!(arena.get(numbers).map(Vec::as_slice), Some(&[1, 2, 3][..]));
        assert_eq!(arena.get(flag), Some(&true));
        let wrong_bool = ArenaRef::<bool> {
            pool: 0,
            chunk: 0,
            index: 0,
            marker: PhantomData,
        };
        let wrong_i64 = ArenaRef::<i64> {
            pool: 1,
            chunk: 0,
            index: 0,
            marker: PhantomData,
        };
        assert!(arena.get(wrong_bool).is_none());
        assert!(arena.get(wrong_i64).is_none());
        assert_eq!(arena.pool_count(), 3);
        assert_eq!(arena.len(), 3);
    }

    #[test]
    fn chunk_boundaries_keep_existing_pointers_stable() {
        let mut arena = Arena::with_chunk_capacity(4);
        let mut handles = Vec::new();
        let mut pointers = Vec::new();
        for value in 0..10_u32 {
            let handle = arena.alloc(value);
            pointers.push(arena.get(handle).map(|value| value as *const u32));
            handles.push(handle);
        }

        for (value, (handle, pointer)) in handles.iter().zip(pointers).enumerate() {
            assert_eq!(arena.get(*handle), Some(&(value as u32)));
            assert_eq!(arena.get(*handle).map(|value| value as *const u32), pointer);
        }
        assert_eq!(arena.len(), 10);
    }

    struct Tracked {
        drops: Rc<Cell<usize>>,
    }

    impl Drop for Tracked {
        fn drop(&mut self) {
            self.drops.set(self.drops.get() + 1);
        }
    }

    #[test]
    fn reset_drops_everything_and_reuses_capacity() {
        let drops = Rc::new(Cell::new(0));
        let mut arena = Arena::with_chunk_capacity(2);
        let mut first_pointer = None;
        for index in 0..5 {
            let handle = arena.alloc(Tracked {
                drops: Rc::clone(&drops),
            });
            if index == 0 {
                first_pointer = arena.get(handle).map(|value| value as *const Tracked);
            }
        }
        assert_eq!(drops.get(), 0);
        assert_eq!(arena.len(), 5);

        arena.reset();
        assert_eq!(drops.get(), 5);
        assert!(arena.is_empty());
        assert_eq!(arena.pool_count(), 1);

        let handle = arena.alloc(Tracked {
            drops: Rc::clone(&drops),
        });
        assert_eq!(
            arena.get(handle).map(|value| value as *const Tracked),
            first_pointer
        );
        assert_eq!(drops.get(), 5);
        assert_eq!(arena.len(), 1);
    }

    #[test]
    fn zero_chunk_capacity_is_normalised_and_default_is_usable() {
        let arena = Arena::with_chunk_capacity(0);
        assert_eq!(arena.chunk_capacity(), 1);
        let mut arena = Arena::default();
        let handle = arena.alloc(1_i32);
        assert_eq!(arena.get(handle), Some(&1));
        arena.reset();
        assert!(arena.get(handle).is_none());
        assert!(format!("{arena:?}").contains("Arena"));
        assert!(format!("{handle:?}").contains("ArenaRef"));
    }
}
