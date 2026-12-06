//! Opt-in SIMD distance kernels with one-time runtime CPU dispatch.
//!
//! This is the *only* module in `takyonic-index` that contains `unsafe`. Each
//! low-level kernel carries a narrow `#[allow(unsafe_code)]`; every other file
//! stays safe Rust. The crate root applies `deny(unsafe_code)` when `simd` is
//! enabled, so the allows below are the sole exceptions.
// AVX-512 intrinsics stabilized in Rust 1.89; this opt-in module is not part
// of the workspace's 1.74 default build.
#![allow(clippy::incompatible_msrv)]

use std::sync::OnceLock;

const SCALAR: u8 = 0;
const AVX512: u8 = 1;
const AVX2_FMA: u8 = 2;
const NEON: u8 = 3;

static BACKEND: OnceLock<u8> = OnceLock::new();

fn backend() -> u8 {
    *BACKEND.get_or_init(|| {
        #[cfg(target_arch = "x86_64")]
        {
            if std::arch::is_x86_feature_detected!("avx512f") {
                return AVX512;
            }
            if std::arch::is_x86_feature_detected!("avx2")
                && std::arch::is_x86_feature_detected!("fma")
            {
                return AVX2_FMA;
            }
        }
        #[cfg(target_arch = "aarch64")]
        {
            if std::arch::is_aarch64_feature_detected!("neon") {
                return NEON;
            }
        }
        SCALAR
    })
}

/// Name of the runtime-selected distance backend.
#[must_use]
pub fn active_simd_backend() -> &'static str {
    match backend() {
        AVX512 => "avx512f",
        AVX2_FMA => "avx2+fma",
        NEON => "neon",
        _ => "scalar",
    }
}

#[cfg(target_arch = "x86_64")]
#[allow(unsafe_code)]
fn dispatch_l2_avx512(left: &[f32], right: &[f32]) -> f64 {
    // SAFETY: `backend()` detected AVX-512F on this CPU before selecting this
    // arm; both slices are valid for the full kernel duration.
    unsafe { l2_avx512(left, right) }
}

#[cfg(target_arch = "x86_64")]
#[allow(unsafe_code)]
fn dispatch_dot_avx512(left: &[f32], right: &[f32]) -> (f64, f64, f64) {
    // SAFETY: AVX-512F support was detected before dispatch; slices are valid.
    unsafe { dot_avx512(left, right) }
}

#[cfg(target_arch = "x86_64")]
#[allow(unsafe_code)]
fn dispatch_l2_avx2(left: &[f32], right: &[f32]) -> f64 {
    // SAFETY: AVX2+FMA support was detected before dispatch; slices are valid.
    unsafe { l2_avx2(left, right) }
}

#[cfg(target_arch = "x86_64")]
#[allow(unsafe_code)]
fn dispatch_dot_avx2(left: &[f32], right: &[f32]) -> (f64, f64, f64) {
    // SAFETY: AVX2+FMA support was detected before dispatch; slices are valid.
    unsafe { dot_avx2(left, right) }
}

#[cfg(target_arch = "aarch64")]
#[allow(unsafe_code)]
fn dispatch_l2_neon(left: &[f32], right: &[f32]) -> f64 {
    // SAFETY: NEON support was detected before dispatch; slices are valid.
    unsafe { l2_neon(left, right) }
}

#[cfg(target_arch = "aarch64")]
#[allow(unsafe_code)]
fn dispatch_dot_neon(left: &[f32], right: &[f32]) -> (f64, f64, f64) {
    // SAFETY: NEON support was detected before dispatch; slices are valid.
    unsafe { dot_neon(left, right) }
}

/// L2 squared distance via the selected backend.
pub fn l2_distance(left: &[f32], right: &[f32]) -> f64 {
    match backend() {
        #[cfg(target_arch = "x86_64")]
        AVX512 => dispatch_l2_avx512(left, right),
        #[cfg(target_arch = "x86_64")]
        AVX2_FMA => dispatch_l2_avx2(left, right),
        #[cfg(target_arch = "aarch64")]
        NEON => dispatch_l2_neon(left, right),
        _ => crate::hnsw::l2_distance_scalar(left, right),
    }
}

/// `(dot, left_norm, right_norm)` via the selected backend.
pub fn dot_product(left: &[f32], right: &[f32]) -> (f64, f64, f64) {
    match backend() {
        #[cfg(target_arch = "x86_64")]
        AVX512 => dispatch_dot_avx512(left, right),
        #[cfg(target_arch = "x86_64")]
        AVX2_FMA => dispatch_dot_avx2(left, right),
        #[cfg(target_arch = "aarch64")]
        NEON => dispatch_dot_neon(left, right),
        _ => crate::hnsw::dot_scalar(left, right),
    }
}

#[cfg(target_arch = "x86_64")]
#[inline]
#[allow(unsafe_code)]
fn sum_256(vector: std::arch::x86_64::__m256) -> f64 {
    use std::arch::x86_64::*;
    let mut lanes = [0.0_f32; 8];
    // SAFETY: `lanes` is an initialized 8-element f32 array, exactly 32 bytes;
    // an unaligned 256-bit store writes within it.
    unsafe { _mm256_storeu_ps(lanes.as_mut_ptr(), vector) };
    lanes.iter().map(|value| f64::from(*value)).sum()
}

// ---------------------------------------------------------------------------
// x86_64 AVX-512 (16 f32 lanes)
// ---------------------------------------------------------------------------

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f")]
#[allow(unsafe_code)]
fn l2_avx512(left: &[f32], right: &[f32]) -> f64 {
    use std::arch::x86_64::*;
    let mut acc = _mm512_setzero_ps();
    let left_chunks = left.chunks_exact(16);
    let right_chunks = right.chunks_exact(16);
    // SAFETY: both slices came from `chunks_exact(16)`; each pointer addresses
    // at least 16 valid, contiguous f32 values, and `_mm512_loadu_ps` performs
    // an unaligned 64-byte read strictly inside that range. The AVX-512F
    // target-feature precondition is satisfied by runtime detection.
    for (l, r) in left_chunks.clone().zip(right_chunks.clone()) {
        let lv = unsafe { _mm512_loadu_ps(l.as_ptr()) };
        let rv = unsafe { _mm512_loadu_ps(r.as_ptr()) };
        let delta = _mm512_sub_ps(lv, rv);
        acc = _mm512_fmadd_ps(delta, delta, acc);
    }
    let mut lanes = [0.0_f32; 16];
    // SAFETY: 16 f32 values = 64 bytes, exactly the width of a 512-bit store.
    unsafe { _mm512_storeu_ps(lanes.as_mut_ptr(), acc) };
    let mut total: f64 = lanes.iter().map(|value| f64::from(*value)).sum();
    let (lt, rt) = (left_chunks.remainder(), right_chunks.remainder());
    for index in 0..lt.len() {
        let delta = f64::from(lt[index]) - f64::from(rt[index]);
        total += delta * delta;
    }
    total.sqrt()
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f")]
#[allow(unsafe_code)]
fn dot_avx512(left: &[f32], right: &[f32]) -> (f64, f64, f64) {
    use std::arch::x86_64::*;
    let (mut dots, mut left_norms, mut right_norms) = (
        _mm512_setzero_ps(),
        _mm512_setzero_ps(),
        _mm512_setzero_ps(),
    );
    let left_chunks = left.chunks_exact(16);
    let right_chunks = right.chunks_exact(16);
    // SAFETY: see `l2_avx512` — 16-element chunks bound every unaligned load
    // to initialized f32 memory; AVX-512F is checked before dispatch.
    for (l, r) in left_chunks.clone().zip(right_chunks.clone()) {
        let lv = unsafe { _mm512_loadu_ps(l.as_ptr()) };
        let rv = unsafe { _mm512_loadu_ps(r.as_ptr()) };
        dots = _mm512_fmadd_ps(lv, rv, dots);
        left_norms = _mm512_fmadd_ps(lv, lv, left_norms);
        right_norms = _mm512_fmadd_ps(rv, rv, right_norms);
    }
    let mut dot_lanes = [0.0_f32; 16];
    let mut left_lanes = [0.0_f32; 16];
    let mut right_lanes = [0.0_f32; 16];
    // SAFETY: each array holds exactly 16 f32 values (64 bytes).
    unsafe {
        _mm512_storeu_ps(dot_lanes.as_mut_ptr(), dots);
        _mm512_storeu_ps(left_lanes.as_mut_ptr(), left_norms);
        _mm512_storeu_ps(right_lanes.as_mut_ptr(), right_norms);
    }
    let mut dot: f64 = dot_lanes.iter().map(|value| f64::from(*value)).sum();
    let mut left_norm: f64 = left_lanes.iter().map(|value| f64::from(*value)).sum();
    let mut right_norm: f64 = right_lanes.iter().map(|value| f64::from(*value)).sum();
    let (lt, rt) = (left_chunks.remainder(), right_chunks.remainder());
    for index in 0..lt.len() {
        let l = f64::from(lt[index]);
        let r = f64::from(rt[index]);
        dot += l * r;
        left_norm += l * l;
        right_norm += r * r;
    }
    (dot, left_norm, right_norm)
}

// ---------------------------------------------------------------------------
// x86_64 AVX2 + FMA (8 f32 lanes)
// ---------------------------------------------------------------------------

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
#[allow(unsafe_code)]
fn l2_avx2(left: &[f32], right: &[f32]) -> f64 {
    use std::arch::x86_64::*;
    let mut acc = _mm256_setzero_ps();
    let left_chunks = left.chunks_exact(8);
    let right_chunks = right.chunks_exact(8);
    // SAFETY: `chunks_exact(8)` guarantees at least 8 readable f32 values per
    // pointer; `_mm256_loadu_ps` reads 32 unaligned bytes within the slice.
    // AVX2 and FMA availability is checked by runtime detection.
    for (l, r) in left_chunks.clone().zip(right_chunks.clone()) {
        let lv = unsafe { _mm256_loadu_ps(l.as_ptr()) };
        let rv = unsafe { _mm256_loadu_ps(r.as_ptr()) };
        let delta = _mm256_sub_ps(lv, rv);
        acc = _mm256_fmadd_ps(delta, delta, acc);
    }
    let mut total = sum_256(acc);
    let (lt, rt) = (left_chunks.remainder(), right_chunks.remainder());
    for index in 0..lt.len() {
        let delta = f64::from(lt[index]) - f64::from(rt[index]);
        total += delta * delta;
    }
    total.sqrt()
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
#[allow(unsafe_code)]
fn dot_avx2(left: &[f32], right: &[f32]) -> (f64, f64, f64) {
    use std::arch::x86_64::*;
    let (mut dots, mut left_norms, mut right_norms) = (
        _mm256_setzero_ps(),
        _mm256_setzero_ps(),
        _mm256_setzero_ps(),
    );
    let left_chunks = left.chunks_exact(8);
    let right_chunks = right.chunks_exact(8);
    // SAFETY: 8-element chunks bound every unaligned 256-bit load to live
    // memory; the AVX2/FMA target-feature precondition is checked at dispatch.
    for (l, r) in left_chunks.clone().zip(right_chunks.clone()) {
        let lv = unsafe { _mm256_loadu_ps(l.as_ptr()) };
        let rv = unsafe { _mm256_loadu_ps(r.as_ptr()) };
        dots = _mm256_fmadd_ps(lv, rv, dots);
        left_norms = _mm256_fmadd_ps(lv, lv, left_norms);
        right_norms = _mm256_fmadd_ps(rv, rv, right_norms);
    }
    let mut dot = sum_256(dots);
    let mut left_norm = sum_256(left_norms);
    let mut right_norm = sum_256(right_norms);
    let (lt, rt) = (left_chunks.remainder(), right_chunks.remainder());
    for index in 0..lt.len() {
        let l = f64::from(lt[index]);
        let r = f64::from(rt[index]);
        dot += l * r;
        left_norm += l * l;
        right_norm += r * r;
    }
    (dot, left_norm, right_norm)
}

// ---------------------------------------------------------------------------
// aarch64 NEON (4 f32 lanes)
// ---------------------------------------------------------------------------

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
#[allow(unsafe_code)]
fn l2_neon(left: &[f32], right: &[f32]) -> f64 {
    use std::arch::aarch64::*;
    let mut acc = vdupq_n_f32(0.0);
    let left_chunks = left.chunks_exact(4);
    let right_chunks = right.chunks_exact(4);
    // SAFETY: each `chunks_exact(4)` slice has 4 readable f32 values;
    // `vld1q_f32` performs one unaligned 16-byte load within that slice.
    for (l, r) in left_chunks.clone().zip(right_chunks.clone()) {
        let lv = unsafe { vld1q_f32(l.as_ptr()) };
        let rv = unsafe { vld1q_f32(r.as_ptr()) };
        let delta = vsubq_f32(lv, rv);
        acc = vfmaq_f32(acc, delta, delta);
    }
    let mut total = vaddvq_f32(acc) as f64;
    let (lt, rt) = (left_chunks.remainder(), right_chunks.remainder());
    for index in 0..lt.len() {
        let delta = f64::from(lt[index]) - f64::from(rt[index]);
        total += delta * delta;
    }
    total.sqrt()
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
#[allow(unsafe_code)]
fn dot_neon(left: &[f32], right: &[f32]) -> (f64, f64, f64) {
    use std::arch::aarch64::*;
    let (mut dots, mut left_norms, mut right_norms) =
        (vdupq_n_f32(0.0), vdupq_n_f32(0.0), vdupq_n_f32(0.0));
    let left_chunks = left.chunks_exact(4);
    let right_chunks = right.chunks_exact(4);
    // SAFETY: 4-element chunks bound every 128-bit load to initialized f32
    // memory; NEON availability is checked once by `is_aarch64_feature_detected`.
    for (l, r) in left_chunks.clone().zip(right_chunks.clone()) {
        let lv = unsafe { vld1q_f32(l.as_ptr()) };
        let rv = unsafe { vld1q_f32(r.as_ptr()) };
        dots = vfmaq_f32(dots, lv, rv);
        left_norms = vfmaq_f32(left_norms, lv, lv);
        right_norms = vfmaq_f32(right_norms, rv, rv);
    }
    let mut dot = vaddvq_f32(dots) as f64;
    let mut left_norm = vaddvq_f32(left_norms) as f64;
    let mut right_norm = vaddvq_f32(right_norms) as f64;
    let (lt, rt) = (left_chunks.remainder(), right_chunks.remainder());
    for index in 0..lt.len() {
        let l = f64::from(lt[index]);
        let r = f64::from(rt[index]);
        dot += l * r;
        left_norm += l * l;
        right_norm += r * r;
    }
    (dot, left_norm, right_norm)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backend_name_is_stable() {
        let name = active_simd_backend();
        assert!(matches!(name, "avx512f" | "avx2+fma" | "neon" | "scalar"));
        assert_eq!(name, active_simd_backend());
    }
}
