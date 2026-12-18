//! Bounds-checked loads and stores of 128-bit WebAssembly SIMD vectors (built only for
//! `wasm32` with `+simd128`). LLVM does not reliably merge lane-by-lane vector construction
//! into a single `v128.load`, so the hot loops load and store through these helpers.

use core::arch::wasm32::*;

/// Plain integer lane types: every bit pattern is valid and there is no padding.
pub trait Lane: Copy {}
impl Lane for u8 {}
impl Lane for u16 {}
impl Lane for u32 {}
impl Lane for i32 {}

/// Loads the first 16 bytes of `s`. Panics if `s` is shorter.
#[inline(always)]
pub fn load<T: Lane>(s: &[T]) -> v128 {
    assert!(core::mem::size_of_val(s) >= 16);
    // SAFETY: `s` holds at least 16 initialized bytes; `v128.load` has no alignment requirement.
    unsafe { v128_load(s.as_ptr().cast()) }
}

/// Loads the first 8 bytes of `s` into the low half (high half zero). Panics if `s` is shorter.
#[inline(always)]
pub fn load64<T: Lane>(s: &[T]) -> v128 {
    assert!(core::mem::size_of_val(s) >= 8);
    // SAFETY: `s` holds at least 8 initialized bytes; `v128.load64_zero` has no alignment
    // requirement.
    unsafe { v128_load64_zero(s.as_ptr().cast()) }
}

/// Stores `v` into the first 16 bytes of `s`. Panics if `s` is shorter.
#[inline(always)]
pub fn store<T: Lane>(s: &mut [T], v: v128) {
    assert!(core::mem::size_of_val(s) >= 16);
    // SAFETY: `s` has room for 16 bytes and any bit pattern is a valid `T`; `v128.store` has
    // no alignment requirement.
    unsafe { v128_store(s.as_mut_ptr().cast(), v) }
}

/// Stores the low 8 bytes of `v` into `s`. Panics if `s` is shorter.
#[inline(always)]
pub fn store64<T: Lane>(s: &mut [T], v: v128) {
    assert!(core::mem::size_of_val(s) >= 8);
    // SAFETY: as for `store`, with 8 bytes.
    unsafe { v128_store64_lane::<0>(v, s.as_mut_ptr().cast()) }
}
