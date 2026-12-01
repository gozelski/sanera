use core::{
    alloc::{AllocError, Allocator, Layout},
    cell::Cell,
    ptr::{NonNull, null_mut},
};

#[cfg(feature = "std")]
use std::alloc::Global;

/// An arena allocator to be used with types implementing the allocator API.
/// The allocator is lazy and only pre-allocates a large chunk of memory once used.
/// `Arena` grows by powers of two in size.
/// When an `Arena` is reset, only the last (and largest) chunk is kept while the other chunks are deallocated.
/// The allocator deallocates only when `Arena` is dropped or the allocator is `reset`.
///
/// Arena takes a parent allocator and a minimum chunk size (defaulting to 4096 bytes)
///
/// Safety: `Arena` can only be dropped or reset when nothing is allocated on the Arena.
pub struct Arena<
    #[cfg(not(feature = "std"))] A: Allocator,
    #[cfg(feature = "std")] A: Allocator = Global,
    const MIN_CHUNK_SIZE: usize = 4096,
> {
    parent: A,
    ptr: Cell<*mut u8>,
    head: Cell<Option<NonNull<ChunkHeader>>>,
}

#[cfg(feature = "std")]
impl Arena {
    // Lazily create an arena in the standard library default `Global` allocator.
    // No backing memory is allocated until requested by an allocation.
    pub fn new() -> Self {
        Self::with_min_chunk_size_in(Global)
    }
}

#[cfg(feature = "std")]
impl<const MIN_CHUNK_SIZE: usize> Arena<Global, MIN_CHUNK_SIZE> {
    // Lazily create an arena in the standard library default `Global` allocator, specifying the minimum chunk size.
    // No backing memory is allocated until requested by an allocation.
    pub fn with_min_chunk_size() -> Self {
        Self::with_min_chunk_size_in(Global)
    }
}

impl<A: Allocator> Arena<A> {
    // Lazily create an arena in a given parent allocator.
    // No backing memory is allocated until requested by an allocation.
    pub fn new_in(parent: A) -> Self {
        Arena::with_min_chunk_size_in(parent)
    }
}

impl<A: Allocator, const MIN_CHUNK_SIZE: usize> Arena<A, MIN_CHUNK_SIZE> {
    // Lazily create an arena in a given parent allocator, specifying the minimum chunk size.
    // No backing memory is allocated until requested by an allocation.
    pub fn with_min_chunk_size_in(parent: A) -> Self {
        Arena {
            parent,
            ptr: Cell::new(null_mut()),
            head: Cell::new(None),
        }
    }
}

impl<A: Allocator + Default, const MIN_CHUNK_SIZE: usize> Default for Arena<A, MIN_CHUNK_SIZE> {
    fn default() -> Self {
        Arena::<A, MIN_CHUNK_SIZE>::with_min_chunk_size_in(A::default())
    }
}

impl<A: Allocator, const MIN_CHUNK_SIZE: usize> Arena<A, MIN_CHUNK_SIZE> {
    fn try_alloc_layout(&self, chunk: NonNull<ChunkHeader>, layout: Layout) -> Option<NonNull<u8>> {
        unsafe {
            let chunk_start = chunk.as_ptr().cast::<u8>();
            let chunk_end = chunk_start.add(chunk.as_ref().layout.size());

            let cur = self.ptr.get();
            let align_offset = cur.align_offset(layout.align());
            if align_offset == usize::MAX {
                return None;
            }

            let aligned = cur.add(align_offset);
            let end_ptr = aligned.add(layout.size());

            if end_ptr <= chunk_end {
                self.ptr.set(end_ptr);
                NonNull::new(aligned)
            } else {
                None
            }
        }
    }

    #[cold]
    fn extend(&self, layout: Layout) -> Result<NonNull<ChunkHeader>, AllocError> {
        let prev = self.head.get();
        let prev_size = prev.map_or(0, |p| unsafe { p.as_ref().layout.size() });

        let header_layout = Layout::new::<ChunkHeader>();

        let (min_full_layout, data_offset) =
            header_layout.extend(layout).map_err(|_| AllocError)?;

        let target_layout_size = prev_size
            .saturating_mul(2)
            .max(min_full_layout.size())
            .max(MIN_CHUNK_SIZE);

        let full_layout = Layout::from_size_align(target_layout_size, min_full_layout.align())
            .map_err(|_| AllocError)?;

        let full_layout = full_layout.pad_to_align();

        unsafe {
            let raw = self.parent.allocate(full_layout).map_err(|_| AllocError)?;
            let chunk = raw.cast::<ChunkHeader>();
            chunk.as_ptr().write(ChunkHeader {
                prev,
                layout: full_layout,
            });
            self.head.set(Some(chunk));
            self.ptr.set(raw.as_ptr().cast::<u8>().add(data_offset));
            Ok(chunk)
        }
    }

    /// Reset the `Arena`'s state.
    /// This will also deallocate all but the current (and largest) chunk.
    pub fn reset(&mut self) {
        let Some(head) = self.head.get() else {
            return;
        };

        unsafe {
            let mut current = head.as_ref().prev;
            while let Some(chunk) = current {
                let header = chunk.as_ptr().read();
                current = header.prev;
                self.deallocate(chunk.cast::<u8>(), header.layout);
            }

            (*head.as_ptr()).prev = None;

            let header_layout = Layout::new::<ChunkHeader>();
            let data_align = head.as_ref().layout.align();
            let (_, data_offset) = header_layout
                .extend(Layout::from_size_align_unchecked(0, data_align))
                .unwrap_unchecked();
            self.ptr.set(head.as_ptr().cast::<u8>().add(data_offset));
        }
    }
}

unsafe impl<A: Allocator, const MIN_CHUNK_SIZE: usize> Allocator for Arena<A, MIN_CHUNK_SIZE> {
    fn allocate(
        &self,
        layout: std::alloc::Layout,
    ) -> Result<std::ptr::NonNull<[u8]>, std::alloc::AllocError> {
        if layout.size() == 0 {
            let ptr = NonNull::<u8>::without_provenance(layout.align().try_into().unwrap());
            return Ok(NonNull::slice_from_raw_parts(ptr, 0));
        }

        if let Some(head) = self.head.get() {
            if let Some(ptr) = self.try_alloc_layout(head, layout) {
                return Ok(NonNull::slice_from_raw_parts(ptr, layout.size()));
            }
        }

        let new_head = self.extend(layout)?;
        let ptr = self.try_alloc_layout(new_head, layout).ok_or(AllocError)?;
        return Ok(NonNull::slice_from_raw_parts(ptr, layout.size()));
    }

    ///Deallocation is lazy and only occurs when `Arena` is dropped
    /// However, drop is called the same.
    unsafe fn deallocate(&self, ptr: std::ptr::NonNull<u8>, layout: std::alloc::Layout) {
        if layout.size() == 0 {
            return;
        }

        // LIFO optimization.
        // If we are at the last element, instead of NO-OP we can reset to its base address.
        let end_of_block = unsafe { ptr.as_ptr().add(layout.size()) };
        if end_of_block == self.ptr.get() {
            self.ptr.set(ptr.as_ptr());
        }
    }

    unsafe fn grow(
        &self,
        ptr: std::ptr::NonNull<u8>,
        old_layout: std::alloc::Layout,
        new_layout: std::alloc::Layout,
    ) -> Result<std::ptr::NonNull<[u8]>, std::alloc::AllocError> {
        debug_assert!(
            new_layout.size() >= old_layout.size(),
            "`new_layout.size()` must be greater than or equal to `old_layout.size()`"
        );

        // LIFO optimization.
        let end_of_old_block = unsafe { ptr.as_ptr().add(old_layout.size()) };
        let end_of_new_block = unsafe { ptr.as_ptr().add(new_layout.size()) };
        let chunk_start = self.head.as_ptr().cast::<u8>();
        let chunk_end =
            unsafe { chunk_start.add(self.head.get().ok_or(AllocError)?.as_ref().layout.size()) };
        if self.ptr.get() == end_of_old_block && end_of_new_block <= chunk_end {
            self.ptr.set(ptr.as_ptr());
            if let Some(ptr) = NonNull::new(self.ptr.get()) {
                return Ok(NonNull::slice_from_raw_parts(ptr, new_layout.size()));
            }
        }

        return self.allocate(new_layout);
    }
}

impl<A: Allocator, const MIN_CHUNK_SIZE: usize> Drop for Arena<A, MIN_CHUNK_SIZE> {
    fn drop(&mut self) {
        let mut current = self.head.get();
        while let Some(chunk) = current {
            unsafe {
                let header = chunk.as_ptr().read();
                // Safety: We take current by value before the chunk it is stored in is deallocated.
                current = header.prev;
                self.parent.deallocate(chunk.cast::<u8>(), header.layout);
            }
        }
    }
}

/// Internal type. This is not to be used as API.
/// A header representing a chunk of memory, tracked by its layout and previous chunk.
#[repr(C)]
struct ChunkHeader {
    prev: Option<NonNull<ChunkHeader>>,
    layout: Layout,
}

#[cfg(test)]
mod tests {

    use crate::Arena;

    #[cfg(feature = "std")]
    #[test]
    fn simple_create_arena_in_global() {
        let arena = Arena::new();
    }

    #[cfg(feature = "std")]
    #[test]
    fn simple_create_arena_with_default() {
        use std::alloc::Global;

        let arena: Arena<Global, 512> = Arena::default();
    }

    #[cfg(feature = "std")]
    #[test]
    fn simple_create_arena_in_global_specified() {
        use std::alloc::Global;
        let arena = Arena::<Global, 0>::with_min_chunk_size_in(Global);
    }

    #[cfg(feature = "std")]
    #[test]
    fn alloc_box_in_arena_std() {
        use std::alloc::Global;

        let arena: Arena<Global, 100> = Arena::with_min_chunk_size();
    }
}
