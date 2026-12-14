//! Lightweight heap memory estimation trait for diagnostics and per-tab accounting.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::hash::BuildHasher;
use std::mem;
use std::path::PathBuf;

use smol_str::SmolStr;

use crate::id::{
    BackgroundTaskId, BlobId, ChatId, ClientId, DeviceId, ExternalChatId, HtmlRenderId,
    McpServerId, ProviderId, SubagentId, TerminalId, TerminalProfileId, ThemeId, ToolCallId,
    TranscriptItemId, WorkspaceId,
};

/// Estimates heap-allocated bytes owned directly by a value (excluding `size_of_val(self)`).
pub trait HeapSize {
    fn heap_size(&self) -> usize;

    fn deep_size(&self) -> usize
    where
        Self: Sized,
    {
        mem::size_of::<Self>() + self.heap_size()
    }
}

macro_rules! impl_zero_heap_size {
    ($($ty:ty),* $(,)?) => {
        $(
            impl HeapSize for $ty {
                fn heap_size(&self) -> usize {
                    0
                }
            }
        )*
    };
}

impl_zero_heap_size!(
    (),
    bool,
    char,
    u8,
    u16,
    u32,
    u64,
    u128,
    usize,
    i8,
    i16,
    i32,
    i64,
    i128,
    isize,
    f32,
    f64,
);

impl HeapSize for String {
    fn heap_size(&self) -> usize {
        self.capacity()
    }
}

impl HeapSize for Box<str> {
    fn heap_size(&self) -> usize {
        self.len()
    }
}

impl HeapSize for PathBuf {
    fn heap_size(&self) -> usize {
        self.capacity()
    }
}

impl HeapSize for SmolStr {
    fn heap_size(&self) -> usize {
        if self.is_heap_allocated() {
            self.len()
        } else {
            0
        }
    }
}

impl<T: HeapSize> HeapSize for Option<T> {
    fn heap_size(&self) -> usize {
        self.as_ref().map_or(0, HeapSize::heap_size)
    }
}

impl<T: HeapSize> HeapSize for Box<T> {
    fn heap_size(&self) -> usize {
        mem::size_of::<T>() + (**self).heap_size()
    }
}

impl<T: HeapSize> HeapSize for Vec<T> {
    fn heap_size(&self) -> usize {
        let buffer = self.capacity() * mem::size_of::<T>();
        let elements: usize = self.iter().map(HeapSize::heap_size).sum();

        buffer + elements
    }
}

impl<T: HeapSize> HeapSize for VecDeque<T> {
    fn heap_size(&self) -> usize {
        let buffer = self.capacity() * mem::size_of::<T>();
        let elements: usize = self.iter().map(HeapSize::heap_size).sum();

        buffer + elements
    }
}

impl<T: HeapSize> HeapSize for Box<[T]> {
    fn heap_size(&self) -> usize {
        let buffer = self.len() * mem::size_of::<T>();
        let elements: usize = self.iter().map(HeapSize::heap_size).sum();

        buffer + elements
    }
}

impl<K: HeapSize, V: HeapSize, S: BuildHasher> HeapSize for HashMap<K, V, S> {
    fn heap_size(&self) -> usize {
        // Approximate SwissTable bucket + control byte overhead per allocated slot.
        let buckets = self.capacity() * (mem::size_of::<(K, V)>() + 1);

        let entries: usize = self
            .iter()
            .map(|(k, v)| k.heap_size() + v.heap_size())
            .sum();

        buckets + entries
    }
}

impl<T: HeapSize, S: BuildHasher> HeapSize for HashSet<T, S> {
    fn heap_size(&self) -> usize {
        let buckets = self.capacity() * (mem::size_of::<T>() + 1);
        let entries: usize = self.iter().map(HeapSize::heap_size).sum();

        buckets + entries
    }
}

impl<K: HeapSize, V: HeapSize> HeapSize for BTreeMap<K, V> {
    fn heap_size(&self) -> usize {
        let nodes = self.len() * (mem::size_of::<(K, V)>() + 16);

        let entries: usize = self
            .iter()
            .map(|(k, v)| k.heap_size() + v.heap_size())
            .sum();

        nodes + entries
    }
}

impl<T: HeapSize> HeapSize for BTreeSet<T> {
    fn heap_size(&self) -> usize {
        let nodes = self.len() * (mem::size_of::<T>() + 16);
        let entries: usize = self.iter().map(HeapSize::heap_size).sum();

        nodes + entries
    }
}

impl<A: HeapSize, B: HeapSize> HeapSize for (A, B) {
    fn heap_size(&self) -> usize {
        self.0.heap_size() + self.1.heap_size()
    }
}

macro_rules! impl_id_heap_size {
    ($($ty:ty),* $(,)?) => {
        $(
            impl HeapSize for $ty {
                fn heap_size(&self) -> usize {
                    let s = self.as_str();

                    if s.len() > 23 { s.len() } else { 0 }
                }
            }
        )*
    };
}

impl_id_heap_size!(
    BackgroundTaskId,
    BlobId,
    ChatId,
    ClientId,
    DeviceId,
    ExternalChatId,
    HtmlRenderId,
    McpServerId,
    ProviderId,
    SubagentId,
    TerminalId,
    TerminalProfileId,
    ThemeId,
    ToolCallId,
    TranscriptItemId,
    WorkspaceId,
);

/// Estimates heap bytes of a slice of byte buffers or strings without requiring `HeapSize`.
pub fn str_heap_size(s: &str) -> usize {
    s.len()
}
