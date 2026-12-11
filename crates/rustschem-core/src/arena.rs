// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Safe generational index arena (`SlotId<Tag>` / `Arena<Tag, T>`), zero `unsafe`, zero `Rc<RefCell>`.

use std::cmp::Ordering;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::marker::PhantomData;

/// Generational typed slot identifier into an [`Arena`].
pub struct SlotId<Tag> {
    index: u32,
    generation: u32,
    _marker: PhantomData<fn() -> Tag>,
}

impl<Tag> SlotId<Tag> {
    #[must_use]
    pub const fn index(self) -> u32 {
        self.index
    }

    #[must_use]
    pub const fn generation(self) -> u32 {
        self.generation
    }
}

impl<Tag> Copy for SlotId<Tag> {}

impl<Tag> Clone for SlotId<Tag> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<Tag> PartialEq for SlotId<Tag> {
    fn eq(&self, other: &Self) -> bool {
        self.index == other.index && self.generation == other.generation
    }
}

impl<Tag> Eq for SlotId<Tag> {}

impl<Tag> PartialOrd for SlotId<Tag> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl<Tag> Ord for SlotId<Tag> {
    fn cmp(&self, other: &Self) -> Ordering {
        self.index
            .cmp(&other.index)
            .then_with(|| self.generation.cmp(&other.generation))
    }
}

impl<Tag> Hash for SlotId<Tag> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.index.hash(state);
        self.generation.hash(state);
    }
}

impl<Tag> fmt::Debug for SlotId<Tag> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SlotId({}v{})", self.index, self.generation)
    }
}

#[derive(Debug, Clone)]
enum Entry<T> {
    Occupied {
        generation: u32,
        value: T,
    },
    Vacant {
        generation: u32,
        next_free: Option<u32>,
    },
}

/// Generational arena storing schematic graph entities without reference cycles or `unsafe`.
#[derive(Debug, Clone)]
pub struct Arena<Tag, T> {
    entries: Vec<Entry<T>>,
    free_head: Option<u32>,
    len: usize,
    _marker: PhantomData<fn() -> Tag>,
}

impl<Tag, T> Default for Arena<Tag, T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<Tag, T> Arena<Tag, T> {
    #[must_use]
    pub fn new() -> Self {
        Self {
            entries: Vec::new(),
            free_head: None,
            len: 0,
            _marker: PhantomData,
        }
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.len
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Insert a value and return its generational [`SlotId`].
    pub fn insert(&mut self, value: T) -> SlotId<Tag> {
        self.len += 1;
        if let Some(idx) = self.free_head {
            let slot = &mut self.entries[idx as usize];
            let (generation, next_free) = match slot {
                Entry::Vacant {
                    generation,
                    next_free,
                } => (*generation, *next_free),
                Entry::Occupied { .. } => unreachable!("free list pointed to occupied slot"),
            };
            self.free_head = next_free;
            *slot = Entry::Occupied { generation, value };
            SlotId {
                index: idx,
                generation,
                _marker: PhantomData,
            }
        } else {
            let idx = u32::try_from(self.entries.len())
                .expect("arena capacity exceeded u32::MAX entries");
            self.entries.push(Entry::Occupied {
                generation: 1,
                value,
            });
            SlotId {
                index: idx,
                generation: 1,
                _marker: PhantomData,
            }
        }
    }

    /// Lookup an immutable reference if `id` is still live.
    #[must_use]
    pub fn get(&self, id: SlotId<Tag>) -> Option<&T> {
        match self.entries.get(id.index as usize) {
            Some(Entry::Occupied { generation, value }) if *generation == id.generation => {
                Some(value)
            }
            _ => None,
        }
    }

    /// Lookup a mutable reference if `id` is still live.
    #[must_use]
    pub fn get_mut(&mut self, id: SlotId<Tag>) -> Option<&mut T> {
        match self.entries.get_mut(id.index as usize) {
            Some(Entry::Occupied { generation, value }) if *generation == id.generation => {
                Some(value)
            }
            _ => None,
        }
    }

    /// Return true iff `id` currently refers to a live entry.
    #[must_use]
    pub fn contains(&self, id: SlotId<Tag>) -> bool {
        self.get(id).is_some()
    }

    /// Remove and return the value if `id` is live, advancing the slot generation to invalidate stale handles.
    pub fn remove(&mut self, id: SlotId<Tag>) -> Option<T> {
        let slot = self.entries.get_mut(id.index as usize)?;
        match slot {
            Entry::Occupied { generation, .. } if *generation == id.generation => {
                // Retire exhausted slots permanently to avoid reissuing an old ID.
                let next_gen = generation.checked_add(1);
                let prev = std::mem::replace(
                    slot,
                    Entry::Vacant {
                        generation: next_gen.unwrap_or(u32::MAX),
                        next_free: self.free_head,
                    },
                );
                if next_gen.is_some() {
                    self.free_head = Some(id.index);
                }
                self.len -= 1;
                match prev {
                    Entry::Occupied { value, .. } => Some(value),
                    Entry::Vacant { .. } => None,
                }
            }
            _ => None,
        }
    }

    /// Remove all values, retaining generation counters to invalidate old handles.
    pub fn clear(&mut self) {
        for index in (0..self.entries.len()).rev() {
            if let Entry::Occupied { generation, .. } = self.entries[index] {
                self.remove(SlotId {
                    index: index as u32,
                    generation,
                    _marker: PhantomData,
                });
            }
        }
    }

    /// Deterministic iteration in ascending slot-index order.
    pub fn iter(&self) -> impl Iterator<Item = (SlotId<Tag>, &T)> {
        self.entries
            .iter()
            .enumerate()
            .filter_map(|(i, entry)| match entry {
                Entry::Occupied { generation, value } => Some((
                    SlotId {
                        index: i as u32,
                        generation: *generation,
                        _marker: PhantomData,
                    },
                    value,
                )),
                Entry::Vacant { .. } => None,
            })
    }

    /// Deterministic mutable iteration in ascending slot-index order.
    pub fn iter_mut(&mut self) -> impl Iterator<Item = (SlotId<Tag>, &mut T)> {
        self.entries
            .iter_mut()
            .enumerate()
            .filter_map(|(i, entry)| match entry {
                Entry::Occupied { generation, value } => Some((
                    SlotId {
                        index: i as u32,
                        generation: *generation,
                        _marker: PhantomData,
                    },
                    value,
                )),
                Entry::Vacant { .. } => None,
            })
    }
}

/// Phantom tag types for schematic entities.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SheetTag;
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SymbolTag;
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct InstTag;
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PinTag;
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WireTag;
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct JunctionTag;
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LabelTag;
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PortTag;
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct EmBlockTag;
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SimConfigTag;
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AnnotationTag;
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NetTag;

pub type SheetId = SlotId<SheetTag>;
pub type SymbolId = SlotId<SymbolTag>;
pub type InstId = SlotId<InstTag>;
pub type PinId = SlotId<PinTag>;
pub type WireId = SlotId<WireTag>;
pub type JunctionId = SlotId<JunctionTag>;
pub type LabelId = SlotId<LabelTag>;
pub type PortId = SlotId<PortTag>;
pub type EmBlockId = SlotId<EmBlockTag>;
pub type SimConfigId = SlotId<SimConfigTag>;
pub type AnnotationId = SlotId<AnnotationTag>;
pub type NetId = SlotId<NetTag>;
