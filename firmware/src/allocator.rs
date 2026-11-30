//! A bump allocator: enough for the handful of `Box`/`Vec` allocations the
//! loader and one instance make, and no allocator dependency at all.

use core::alloc::{GlobalAlloc, Layout};
use core::ptr;
use core::sync::atomic::{AtomicUsize, Ordering};

const ARENA_LEN: usize = 64 * 1024;

#[repr(align(16))]
struct Arena([u8; ARENA_LEN]);

static mut ARENA: Arena = Arena([0; ARENA_LEN]);
static USED: AtomicUsize = AtomicUsize::new(0);

struct Bump;

/// Round `addr` up to `align`, or `None` if that would overflow.
///
/// `align` is a power of two because it comes from [`Layout`].
fn align_up(addr: usize, align: usize) -> Option<usize> {
    addr.checked_add(align - 1).map(|end| end & !(align - 1))
}

unsafe impl GlobalAlloc for Bump {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let align = layout.align();
        let base = unsafe { ptr::addr_of_mut!(ARENA.0) }.cast::<u8>() as usize;
        let mut used = USED.load(Ordering::Relaxed);

        loop {
            let Some(at) = base.checked_add(used) else {
                return ptr::null_mut();
            };
            let Some(aligned) = align_up(at, align) else {
                return ptr::null_mut();
            };
            let start = aligned - base;
            let Some(end) = start.checked_add(layout.size()) else {
                return ptr::null_mut();
            };
            if end > ARENA_LEN {
                return ptr::null_mut();
            }

            match USED.compare_exchange_weak(used, end, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => return (base + start) as *mut u8,
                Err(current) => used = current,
            }
        }
    }

    unsafe fn dealloc(&self, _ptr: *mut u8, _layout: Layout) {}
}

#[global_allocator]
static ALLOCATOR: Bump = Bump;
