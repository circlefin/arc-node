// Copyright 2026 Circle Internet Group, Inc. All rights reserved.
//
// SPDX-License-Identifier: Apache-2.0
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//      http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Byte-counting global allocator for tests that bound how much a code path allocates.
//!
//! A final binary can have only one `#[global_allocator]`, and the node binaries already install
//! their own. This module therefore never installs [`CountingAllocator`] itself: it provides the
//! type and [`install_counting_allocator!`](crate::install_counting_allocator!), and each test
//! binary that wants counting opts in by invoking the macro exactly once.
//!
//! The counter is thread-local, so concurrent tests on other threads do not affect a measurement.
//! Allocations performed by threads spawned inside the measured closure are not counted; measured
//! code paths are expected to run synchronously on the calling thread.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

thread_local! {
    static ALLOCATED_BYTES: Cell<usize> = const { Cell::new(0) };
}

fn record(bytes: usize) {
    // Thread-exit allocations may occur after TLS teardown; `try_with` skips them without
    // panicking.
    let _ = ALLOCATED_BYTES.try_with(|count| count.set(count.get().saturating_add(bytes)));
}

fn allocated() -> usize {
    ALLOCATED_BYTES.with(Cell::get)
}

/// A `GlobalAlloc` that forwards every call to `System` unchanged and counts requested bytes.
pub struct CountingAllocator;

// SAFETY: every call is forwarded to `System` with the caller's arguments unchanged; the counter
// is a thread-local integer and never touches the allocation itself.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        record(layout.size());
        // SAFETY: same contract as this function's caller.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: same contract as this function's caller.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        record(new_size);
        // SAFETY: same contract as this function's caller.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

/// Bytes requested from the allocator while `f` runs.
///
/// Only counts allocations on the calling thread and panics unless the test binary installs
/// [`CountingAllocator`] (see [`install_counting_allocator!`](crate::install_counting_allocator!)).
pub fn bytes_allocated_by(f: impl FnOnce()) -> usize {
    let before_probe = allocated();
    std::hint::black_box(Box::new(0u8));
    assert!(
        allocated() > before_probe,
        "CountingAllocator is not installed; invoke install_counting_allocator! once in the test \
         binary"
    );

    let before = allocated();
    f();
    allocated().saturating_sub(before)
}

/// Installs [`CountingAllocator`] as the global allocator of the calling crate's test binary.
///
/// Invoke it once, inside a `#[cfg(test)]` module, so it never reaches a binary that installs
/// its own allocator.
///
/// [`CountingAllocator`]: crate::alloc_counter::CountingAllocator
#[macro_export]
macro_rules! install_counting_allocator {
    () => {
        #[global_allocator]
        static COUNTING_ALLOCATOR: $crate::alloc_counter::CountingAllocator =
            $crate::alloc_counter::CountingAllocator;
    };
}

#[cfg(test)]
mod tests {
    use super::bytes_allocated_by;

    crate::install_counting_allocator!();

    #[test]
    fn counts_bytes_requested_inside_closure() {
        const LEN: usize = 1 << 20;
        let allocated = bytes_allocated_by(|| {
            std::hint::black_box(Vec::<u8>::with_capacity(LEN));
        });
        assert!(
            allocated >= LEN,
            "counted {allocated} bytes, expected >= {LEN}"
        );
    }
}
