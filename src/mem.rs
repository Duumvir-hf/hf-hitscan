//! Guarded reads. Every pointer the mod follows is range-checked with
//! [`crate::readable`] before it is dereferenced, unless a caller has already proved a wider
//! extent readable in this same call (see [`crate::readable_extent`]) and reads the field with
//! [`crate::read`] instead.
//!
//! The phase 1 probe measured 3.0–5.6 ms per shot, almost all of it these checks (4–5
//! `VirtualQuery` per body). Phase 2 keeps exactly one query per body (the body is a single
//! `0xa40` allocation, so proving `crate::body::SCAN_EXTENT` bytes readable proves every field the
//! scan reads) and trusts what Box2D owns — see `ray.rs`.
//!
//! # The range cache — `VirtualQuery` is not always a cheap syscall
//!
//! One query per body is only cheap if the syscall is. On 2026-12-13 the same scan cost **30 ms on
//! 166 bodies** (see `docs/DESIGN.md`, *Cost*): `VirtualQuery` answered in **70–135 µs** on the
//! machine, against ~1 µs for an ordinary syscall like `GetCurrentProcessId`, so the 2 queries per
//! body *were* the whole frame-time cost of a shot. The price is not constant per call either — it
//! depends on the address — which is why the fix is not "fewer bodies" but "fewer queries".
//!
//! [`readable`] therefore remembers the ranges `VirtualQuery` has already reported readable and
//! answers any address inside one of them without a syscall. Bodies come from a pool, so a scan
//! over a whole battle costs a handful of queries instead of two per body.
//!
//! A cached range is only trusted **within one shot**: [`reset_readable_ranges`] clears it, and
//! [`crate::damage::try_fire`] calls that before it touches anything, so no read can be based on a
//! proof that predates the frame. (Heap frees do not decommit pages anyway, but the window is kept
//! at one shot rather than argued about.) The beam's per-frame draw tick deliberately does not
//! reset it: its only proofs are the `HGE` singleton's own fields, which outlive the process, and
//! re-proving them every frame would hand back the 70 µs it just saved.

use std::cell::{Cell, RefCell};
use std::mem::{size_of, MaybeUninit};

use windows_sys::Win32::System::Memory::{
    VirtualQuery, MEMORY_BASIC_INFORMATION, MEM_COMMIT, PAGE_GUARD, PAGE_NOACCESS,
};

use crate::{read, Vec2};

/// An `EscadraString` longer than this is a bad pointer, not a name.
pub(crate) const STRING_MAX: usize = 256;

/// Stop caching past this many distinct ranges: a linear search over more ranges costs more than
/// the syscall it saves, and a scan that finds this many is looking at a pathological address
/// space, not at bodies.
const PROVED_MAX: usize = 64;

thread_local! {
    /// Address ranges already reported committed and readable, as `[base, end)`, since the last
    /// [`reset_readable_ranges`]. Per thread, because the game calls the scan from its own thread
    /// and nothing here is shared.
    static PROVED: RefCell<Vec<(usize, usize)>> = const { RefCell::new(Vec::new()) };

    /// Real `VirtualQuery` calls on this thread, for the per-shot log line (diagnostics only).
    /// Counted per thread so that it matches [`PROVED`], which is also per thread.
    static QUERIES: Cell<u64> = const { Cell::new(0) };
}

/// Forget every proved range and restart the query count. Called once per shot.
pub(crate) fn reset_readable_ranges() {
    PROVED.with(|proved| {
        let mut proved = proved.borrow_mut();
        if !proved.is_empty() {
            proved.clear();
        }
    });
    QUERIES.with(|queries| queries.set(0));
}

/// How many `VirtualQuery` calls happened since [`reset_readable_ranges`].
pub(crate) fn readable_queries() -> u64 {
    QUERIES.with(|queries| queries.get())
}

/// `VirtualQuery` for the region around `address`, as `[base, end)`, or `None` when the address is
/// not in committed, readable, guard-free memory.
fn query_region(address: usize) -> Option<(usize, usize)> {
    let mut information = MaybeUninit::<MEMORY_BASIC_INFORMATION>::uninit();
    QUERIES.with(|queries| queries.set(queries.get() + 1));
    // SAFETY: VirtualQuery only inspects an address; the buffer is sized and aligned for the struct.
    let queried = unsafe {
        VirtualQuery(
            address as *const _,
            information.as_mut_ptr(),
            size_of::<MEMORY_BASIC_INFORMATION>(),
        )
    };
    if queried != size_of::<MEMORY_BASIC_INFORMATION>() {
        return None;
    }
    // SAFETY: VirtualQuery returned a complete structure.
    let information = unsafe { information.assume_init() };
    if information.State != MEM_COMMIT
        || information.Protect == PAGE_NOACCESS
        || information.Protect & PAGE_GUARD != 0
    {
        return None;
    }
    let base = information.BaseAddress as usize;
    Some((base, base.saturating_add(information.RegionSize)))
}

/// Answer from the cache when the range is already proved, otherwise query and remember it.
fn proved_extent(address: usize) -> Option<usize> {
    if let Some(extent) = PROVED.with(|proved| {
        proved
            .borrow()
            .iter()
            .find_map(|(base, end)| (address >= *base && address < *end).then(|| end - address))
    }) {
        return Some(extent);
    }
    let (base, end) = query_region(address)?;
    PROVED.with(|proved| {
        let mut proved = proved.borrow_mut();
        if proved.len() < PROVED_MAX {
            proved.push((base, end));
        }
    });
    Some(end - address)
}

/// How many bytes (up to `max`) are committed, readable and guard-free from `address`, starting at
/// its current region.
///
/// One `VirtualQuery` per *proved range*, not per address — see the module docs for why that is the
/// difference between a 0.3 ms and a 30 ms scan.
pub(crate) fn readable_extent(address: usize, max: usize) -> usize {
    if address < 0x1_0000 {
        return 0;
    }
    match proved_extent(address) {
        Some(extent) => extent.min(max),
        None => 0,
    }
}

/// True when `size` bytes at `address` sit in a committed, readable, guard-free page.
pub(crate) fn readable(address: usize, size: usize) -> bool {
    readable_extent(address, size) >= size
}

pub(crate) fn u32_at(address: usize) -> Option<u32> {
    readable(address, size_of::<u32>()).then(|| unsafe { read::<u32>(address) })
}

pub(crate) fn i32_at(address: usize) -> Option<i32> {
    readable(address, size_of::<i32>()).then(|| unsafe { read::<i32>(address) })
}

pub(crate) fn usize_at(address: usize) -> Option<usize> {
    readable(address, size_of::<usize>()).then(|| unsafe { read::<usize>(address) })
}

pub(crate) fn vec2_at(address: usize) -> Option<Vec2> {
    readable(address, size_of::<Vec2>()).then(|| unsafe { read::<Vec2>(address) })
}

pub(crate) fn f32_at(address: usize) -> Option<f32> {
    readable(address, size_of::<f32>()).then(|| unsafe { read::<f32>(address) })
}

/// MSVC `std::string` (`EscadraString`): size at `+0x10`, capacity at `+0x18`, inline buffer at
/// `+0` while the capacity is below 16, heap pointer at `+0` otherwise.
pub(crate) fn string_at(field: usize) -> Option<String> {
    let length = usize_at(field + 0x10)?;
    let capacity = usize_at(field + 0x18)?;
    if length == 0 {
        return Some(String::new());
    }
    if length > STRING_MAX {
        return None;
    }
    let base = if capacity >= 16 {
        usize_at(field)?
    } else {
        field
    };
    if base == 0 || !readable(base, length) {
        return None;
    }
    // SAFETY: the range was just proved readable.
    let bytes = unsafe { std::slice::from_raw_parts(base as *const u8, length) };
    Some(String::from_utf8_lossy(bytes).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_string_reader_handles_both_msvc_forms() {
        // Inline ("short") form: capacity < 16, the bytes live in the object itself.
        let mut inline = [0u8; 0x20];
        inline[0..4].copy_from_slice(b"ABCD");
        inline[0x10..0x18].copy_from_slice(&4usize.to_le_bytes());
        inline[0x18..0x20].copy_from_slice(&15usize.to_le_bytes());
        assert_eq!(string_at(inline.as_ptr() as usize).as_deref(), Some("ABCD"));

        // Empty: length 0 is an empty name, not an error.
        let empty = [0u8; 0x20];
        assert_eq!(string_at(empty.as_ptr() as usize).as_deref(), Some(""));

        // Heap form: capacity >= 16, pointer at +0.
        let heap = b"ITEM_AMMO_130MM_AP".to_vec();
        let mut long = [0u8; 0x20];
        long[0..8].copy_from_slice(&(heap.as_ptr() as usize).to_le_bytes());
        long[0x10..0x18].copy_from_slice(&heap.len().to_le_bytes());
        long[0x18..0x20].copy_from_slice(&heap.len().to_le_bytes());
        assert_eq!(
            string_at(long.as_ptr() as usize).as_deref(),
            Some("ITEM_AMMO_130MM_AP")
        );
    }

    #[test]
    fn an_absurd_length_is_a_bad_pointer_not_a_name() {
        let mut field = [0u8; 0x20];
        field[0x10..0x18].copy_from_slice(&(STRING_MAX as usize + 1).to_le_bytes());
        field[0x18..0x20].copy_from_slice(&15usize.to_le_bytes());
        assert_eq!(string_at(field.as_ptr() as usize), None);
    }

    /// The whole point of the range cache: the second body in a proved region costs nothing. If this
    /// ever regresses, a shot goes back to two `VirtualQuery` syscalls per body — 30 ms on the
    /// machine that reported it.
    #[test]
    fn a_proved_range_is_not_queried_again() {
        let buffer = [0u8; 0x1000];
        let address = buffer.as_ptr() as usize;

        reset_readable_ranges();
        assert!(readable(address, 16));
        assert_eq!(readable_queries(), 1, "the first look is one query");

        assert!(readable(address + 8, 16));
        assert!(readable_extent(address, 0x40) >= 0x40);
        assert_eq!(
            readable_queries(),
            1,
            "an address inside a proved range must not be queried again"
        );

        reset_readable_ranges();
        assert_eq!(readable_queries(), 0);
        assert!(readable(address, 16));
        assert_eq!(readable_queries(), 1, "a reset really forgets the range");
    }

    #[test]
    fn an_address_that_cannot_be_mapped_is_not_readable() {
        reset_readable_ranges();
        assert!(!readable(0, 8));
        assert!(!readable(0x10, 8));
        assert!(!readable(usize::MAX - 8, 16));
        assert_eq!(readable_extent(0, 8), 0);
    }
}
