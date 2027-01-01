use alloc::vec::Vec;

use crate::Error;

/// A type whose every value may be the all-zero bit pattern.
///
/// # Safety
///
/// Implement only for types for which all-zero bytes are a valid value.
pub(crate) unsafe trait Zeroable: Copy {}
// SAFETY: every bit pattern is valid for an unsigned integer.
unsafe impl Zeroable for u8 {}
// SAFETY: every bit pattern is valid for an unsigned integer.
unsafe impl Zeroable for u32 {}

// Allocate initialized zeroes without eagerly writing pages that the allocator
// already knows are zero. C: LzmaDec_Allocate and MatchFinder_Create allocate
// dictionaries before input determines how much of them is actually used.
pub(crate) fn zeroed_vec<T: Zeroable>(len: usize) -> Result<Vec<T>, Error> {
    if len == 0 || core::mem::size_of::<T>() == 0 {
        return Ok(Vec::new());
    }
    let layout = core::alloc::Layout::array::<T>(len).map_err(|_| Error::Alloc)?;
    // SAFETY: the checks above establish a non-zero allocation size.
    let ptr = unsafe { alloc::alloc::alloc_zeroed(layout) } as *mut T;
    if ptr.is_null() {
        return Err(Error::Alloc);
    }
    // SAFETY: the global allocator returned room and alignment for exactly len
    // initialized values: Zeroable guarantees that zero is valid. Vec owns the
    // allocation and deallocates it with the same layout. The test below
    // covers this under Miri.
    Ok(unsafe { Vec::from_raw_parts(ptr, len, len) })
}

/// A zeroed dictionary, advised for huge pages where the system has them
/// ([`crate::huge_pages`]). It is advised before a byte of it is written, so
/// the pages the decoder touches are faulted in huge.
pub(crate) fn zeroed_dic(len: usize) -> Result<Vec<u8>, Error> {
    let dic = zeroed_vec(len)?;
    crate::huge_pages::advise_vec(&dic);
    Ok(dic)
}

/// The largest allocation Darwin's malloc serves from its medium-size zone;
/// anything bigger is a large allocation of its own, cached with its pages
/// when freed. The policies that release large buffers are drawn here.
#[cfg(all(
    feature = "std",
    any(feature = "enc", all(test, target_os = "macos", not(miri)))
))]
pub(crate) const DARWIN_MEDIUM_MAX: usize = 8 << 20;

/// Frees a buffer whose bytes are done with, so that its memory goes back to
/// the system and not only to the allocator.
///
/// Darwin's allocator can keep a large freed block with its pages resident.
/// There, only pages wholly owned by the allocation are discarded before it is
/// freed; consuming the Vec prevents later reads of them. Buffers of
/// [`DARWIN_MEDIUM_MAX`] or less, and every buffer elsewhere, are just freed.
#[cfg(all(feature = "std", any(feature = "enc", test)))]
pub(crate) fn release_large(data: Vec<u8>) {
    #[cfg(all(target_os = "macos", not(miri)))]
    discard_pages(data);
    #[cfg(not(all(target_os = "macos", not(miri))))]
    drop(data);
}

#[cfg(all(
    feature = "std",
    any(feature = "enc", test),
    target_os = "macos",
    not(miri)
))]
fn discard_pages(mut data: Vec<u8>) {
    if data.capacity() <= DARWIN_MEDIUM_MAX {
        return;
    }
    // A substantial shrink while still above the 8 MiB medium-size boundary
    // releases the trailing mapping in place. Use the ordinary global
    // allocator contract, not allocator-private entry points. Realloc refusal
    // keeps the original allocation for the advice/free fallback.
    const LARGE_REMAINDER: usize = DARWIN_MEDIUM_MAX + 1;
    if data.len() >= LARGE_REMAINDER && data.capacity() / 2 >= LARGE_REMAINDER {
        data.truncate(LARGE_REMAINDER);
        data = shrink_result(data);
    }
    /// `MADV_FREE` in Darwin's `<sys/mman.h>`.
    const MADV_FREE: core::ffi::c_int = 5;
    unsafe extern "C" {
        fn getpagesize() -> core::ffi::c_int;
        fn madvise(
            addr: *mut core::ffi::c_void,
            len: usize,
            advice: core::ffi::c_int,
        ) -> core::ffi::c_int;
    }
    // SAFETY: getpagesize has no arguments or pointer preconditions.
    let page = unsafe { getpagesize() };
    if page <= 0 {
        return;
    }
    let page = page as usize;
    let offset = (page - data.as_ptr().addr() % page) % page;
    let length = data.capacity().saturating_sub(offset) / page * page;
    if length == 0 {
        return;
    }
    // SAFETY: offset..offset+length consists only of complete pages inside
    // this exclusively owned allocation. MADV_FREE retains the
    // mapping but permits discarding its contents. This consumed byte Vec is
    // only deallocated afterward; u8 has no destructor and no bytes are read.
    // Refusal leaves ordinary allocator reclamation in place.
    // `releasing_a_large_buffer_leaves_its_neighbours` checks this.
    unsafe {
        let _ = madvise(data.as_mut_ptr().add(offset).cast(), length, MADV_FREE);
    }
}

/// Release unused output capacity when the allocator permits it. A completed
/// stream remains usable if shrinking fails; do not invoke the allocation
/// error handler for this optional reduction.
#[cfg(all(
    feature = "std",
    any(feature = "enc", all(test, target_os = "macos", not(miri)))
))]
pub(crate) fn shrink_result(bytes: Vec<u8>) -> Vec<u8> {
    let len = bytes.len();
    if len == bytes.capacity() {
        return bytes;
    }
    if len == 0 {
        return Vec::new();
    }
    let layout = alloc::alloc::Layout::array::<u8>(bytes.capacity())
        .expect("an existing byte vector has a valid allocation layout");
    let mut bytes = core::mem::ManuallyDrop::new(bytes);
    // SAFETY: the Vec owns a global-allocator allocation with this exact
    // layout. The checks above establish 0 < len < capacity, so the new size
    // is nonzero and fits isize. No other owner can access the allocation.
    let ptr = unsafe { alloc::alloc::realloc(bytes.as_mut_ptr(), layout, len) };
    if ptr.is_null() {
        // A failed realloc leaves the original allocation and contents intact.
        return core::mem::ManuallyDrop::into_inner(bytes);
    }
    // SAFETY: successful realloc transfers ownership to ptr, preserves the
    // initialized len bytes, and supplies a u8 allocation of exactly len.
    // ManuallyDrop prevents freeing the old, now invalid allocation.
    unsafe { Vec::from_raw_parts(ptr, len, len) }
}

/// The decoder's dictionary: its own zeroed allocation, or memory a caller
/// lent it through [`crate::window::WindowAllocator`].
///
/// Either way it is used through the same two shapes the decoder always
/// used: a raw base pointer for the fast loops, and a byte slice for the
/// rest.
pub(crate) enum DicBuf {
    Owned(Vec<u8>),
    #[cfg(feature = "std")]
    Caller(crate::window::CallerWindow),
}

impl Default for DicBuf {
    fn default() -> Self {
        DicBuf::Owned(Vec::new())
    }
}

impl DicBuf {
    /// The base pointer the decode loops index from. `Vec::as_mut_ptr`
    /// rather than a slice's, so no reference is made on the way.
    #[inline(always)]
    pub(crate) fn as_mut_ptr(&mut self) -> *mut u8 {
        match self {
            DicBuf::Owned(v) => v.as_mut_ptr(),
            #[cfg(feature = "std")]
            DicBuf::Caller(c) => c.as_mut_ptr(),
        }
    }

    /// Gives back an owned buffer, leaving an empty one. Caller memory is
    /// released and an empty `Vec` returned in its place.
    #[cfg(feature = "std")]
    pub(crate) fn take_vec(&mut self) -> Vec<u8> {
        match core::mem::take(self) {
            DicBuf::Owned(v) => v,
            DicBuf::Caller(_) => Vec::new(),
        }
    }

    /// The bytes this buffer holds: an owned buffer's capacity, which may be
    /// more than its length, or the length of caller memory.
    #[cfg(feature = "std")]
    pub(crate) fn capacity(&self) -> usize {
        match self {
            DicBuf::Owned(v) => v.capacity(),
            DicBuf::Caller(c) => c.as_slice().len(),
        }
    }

    /// The bytes of RAM this buffer holds: an owned buffer's capacity, and
    /// nothing for caller memory, which no memory limit counts.
    #[cfg(feature = "std")]
    pub(crate) fn ram(&self) -> u64 {
        match self {
            DicBuf::Owned(v) => v.capacity() as u64,
            DicBuf::Caller(_) => 0,
        }
    }

    /// Whether this is memory a caller lent.
    #[cfg(feature = "std")]
    pub(crate) fn is_lent(&self) -> bool {
        matches!(self, DicBuf::Caller(_))
    }

    /// Keeps an owned buffer in `spare` for the next block; drops caller
    /// memory, which goes back to its allocator.
    #[cfg(all(feature = "std", feature = "xz"))]
    pub(crate) fn recycle_into(self, spare: &mut Vec<Vec<u8>>) {
        if let DicBuf::Owned(v) = self {
            spare.push(v);
        }
    }
}

impl core::ops::Deref for DicBuf {
    type Target = [u8];

    #[inline(always)]
    fn deref(&self) -> &[u8] {
        match self {
            DicBuf::Owned(v) => v,
            #[cfg(feature = "std")]
            DicBuf::Caller(c) => c.as_slice(),
        }
    }
}

impl core::ops::DerefMut for DicBuf {
    #[inline(always)]
    fn deref_mut(&mut self) -> &mut [u8] {
        match self {
            DicBuf::Owned(v) => v,
            #[cfg(feature = "std")]
            DicBuf::Caller(c) => c.as_mut_slice(),
        }
    }
}

#[cfg(test)]
mod tests {
    /// Releasing a buffer, above or below the size that is treated as large,
    /// touches no other allocation.
    #[cfg(all(feature = "std", not(miri)))]
    #[test]
    fn releasing_a_large_buffer_leaves_its_neighbours() {
        for len in [0usize, 1, 4096, 8 << 20, (8 << 20) + 1, 17 << 20, 40 << 20] {
            let filled = |byte: u8| alloc::vec![byte; len];
            let (before, buf, after) = (filled(1), filled(2), filled(3));
            // Capacity without length, as a decoder's output buffer has it.
            let mut reserved = alloc::vec::Vec::<u8>::with_capacity(len);
            reserved.extend_from_slice(&buf[..len / 3]);
            super::release_large(buf);
            super::release_large(reserved);
            assert!(before.iter().all(|&b| b == 1), "{len}");
            assert!(after.iter().all(|&b| b == 3), "{len}");
            assert!(
                super::zeroed_vec::<u8>(len)
                    .unwrap()
                    .iter()
                    .all(|&b| b == 0)
            );
        }
    }

    /// A zeroed allocation of every [`super::Zeroable`] type is the length
    /// asked for, all zero and writable to its last element, at odd lengths
    /// and across a page; an empty one is empty, and one the allocator
    /// cannot describe is refused. CI runs this under Miri too, which checks
    /// the allocation, the initialisation and the free against the layout.
    #[test]
    fn a_zeroed_vec_is_zeroes_of_every_zeroable_type() {
        fn check<T: super::Zeroable + PartialEq + core::fmt::Debug>(one: T, zero: T) {
            for len in [1usize, 3, 7, 61, 4_097, 70_001] {
                let mut v = super::zeroed_vec::<T>(len).unwrap();
                assert_eq!((v.len(), v.capacity()), (len, len));
                assert!(v.iter().all(|&x| x == zero), "{len}");
                v[len - 1] = one;
                v[0] = one;
                assert_eq!((v[0], v[len - 1]), (one, one));
                v.push(one);
                assert_eq!(v.len(), len + 1);
            }
            assert!(super::zeroed_vec::<T>(0).unwrap().is_empty());
            assert!(matches!(
                super::zeroed_vec::<T>(usize::MAX),
                Err(crate::Error::Alloc)
            ));
        }
        check::<u8>(0xA5, 0);
        check::<u32>(0xDEAD_BEEF, 0);
    }
}
