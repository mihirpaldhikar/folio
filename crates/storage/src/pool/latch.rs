/*
 * Copyright (c) Mihir Paldhikar
 *
 * Permission is hereby granted, free of charge, to any person obtaining a copy
 * of this software and associated documentation files (the “Software”), to deal
 * in the Software without restriction, including without limitation the rights
 * to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
 * copies of the Software, and to permit persons to whom the Software is
 * furnished to do so, subject to the following conditions:
 *
 * The above copyright notice and this permission notice shall be included in all
 * copies or substantial portions of the Software.
 *
 * THE SOFTWARE IS PROVIDED “AS IS”, WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
 * IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
 * FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
 * AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
 * LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
 * OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
 * SOFTWARE.
 */
use std::sync::atomic::{AtomicU64, Ordering};

const READERS_MASK: u64 = 0xFFFF;
const EXCL_BIT: u64 = 1 << 16;
const VERSION_SHIFT: u64 = 17;
const VERSION_INC: u64 = 1 << VERSION_SHIFT;

/// Hybrid Latch layout in a single `AtomicU64`:
/// - Bits 0..16: shared reader count (max 65,535)
/// - Bit 16: exclusive lock bit
/// - Bits 17..64: version counter (incremented on every exclusive unlock)
pub struct HybridLatch {
    state: AtomicU64,
}

impl HybridLatch {
    pub const fn new() -> Self {
        Self {
            state: AtomicU64::new(0),
        }
    }

    /// Snapshot version for optimistic validation (spins only if exclusively locked).
    #[inline]
    pub fn optimistic_begin(&self) -> u64 {
        loop {
            let s = self.state.load(Ordering::Acquire);
            if (s & EXCL_BIT) == 0 {
                return s >> VERSION_SHIFT;
            }
            std::hint::spin_loop();
        }
    }

    #[inline]
    pub fn optimistic_validate(&self, version: u64) -> bool {
        let s = self.state.load(Ordering::Acquire);
        (s & EXCL_BIT) == 0 && (s >> VERSION_SHIFT) == version
    }

    pub fn lock_shared(&self) {
        loop {
            let s = self.state.load(Ordering::Relaxed);
            if (s & EXCL_BIT) == 0 && (s & READERS_MASK) < READERS_MASK {
                if self
                    .state
                    .compare_exchange_weak(s, s + 1, Ordering::Acquire, Ordering::Relaxed)
                    .is_ok()
                {
                    return;
                }
            } else {
                std::hint::spin_loop();
            }
        }
    }

    pub fn unlock_shared(&self) {
        let prev = self.state.fetch_sub(1, Ordering::Release);
        debug_assert!((prev & READERS_MASK) > 0);
    }

    pub fn lock_exclusive(&self) {
        loop {
            let s = self.state.load(Ordering::Relaxed);
            if (s & (EXCL_BIT | READERS_MASK)) == 0 {
                if self
                    .state
                    .compare_exchange_weak(s, s | EXCL_BIT, Ordering::Acquire, Ordering::Relaxed)
                    .is_ok()
                {
                    return;
                }
            } else {
                std::hint::spin_loop();
            }
        }
    }

    pub fn try_lock_exclusive(&self) -> bool {
        let s = self.state.load(Ordering::Relaxed);
        if (s & (EXCL_BIT | READERS_MASK)) != 0 {
            return false;
        }
        self.state
            .compare_exchange(s, s | EXCL_BIT, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
    }

    pub fn unlock_exclusive(&self) {
        let s = self.state.load(Ordering::Relaxed);
        debug_assert!((s & EXCL_BIT) != 0 && (s & READERS_MASK) == 0);
        let next = (s & !EXCL_BIT).wrapping_add(VERSION_INC);
        self.state.store(next, Ordering::Release);
    }

    #[inline]
    pub fn try_upgrade(&self) -> bool {
        let s = self.state.load(Ordering::Relaxed);
        debug_assert!((s & EXCL_BIT) == 0 && (s & READERS_MASK) >= 1);
        if (s & READERS_MASK) != 1 {
            return false;
        }
        let next = (s - 1) | EXCL_BIT;
        self.state
            .compare_exchange(s, next, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
    }

    #[inline]
    pub fn downgrade(&self) {
        let s = self.state.load(Ordering::Relaxed);
        debug_assert!((s & EXCL_BIT) != 0 && (s & READERS_MASK) == 0);
        let next = ((s & !EXCL_BIT) + 1).wrapping_add(VERSION_INC);
        self.state.store(next, Ordering::Release);
    }
}
