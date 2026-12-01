//! Cold-tier lossless and quantized page compression codecs with `#![no_std]` support.
//!
//! Built strictly with `#![forbid(unsafe_code)]`, providing:
//! - Pure `#![no_std]` bit-width, frame-of-reference, and symmetric quantization math helpers
//!   (always available even without `alloc`).
//! - [`BitPackedU64Page`] (`alloc`): Frame-of-reference (`min_val`) + minimal `bit_width`
//!   (`0..=64`) bit-packing with 100% lossless roundtrip and O(1) random element access.
//! - [`LosslessFloatPage`] & [`LosslessFloat32Page`] (`alloc`): Gorilla-style XOR residual +
//!   leading/trailing-zero compression over IEEE-754 `to_bits()`/`from_bits()`, preserving every
//!   bit pattern identically (`+0.0` vs `-0.0`, subnormals, `+/-Inf`, quiet & signaling NaN
//!   payloads).
//! - [`QuantizedKvPage`] (`alloc`): Deterministic zero-heuristic symmetric INT4 (nibble-packed,
//!   2 values per byte) and INT8 per-page KV-cache quantization (`scale = max_abs / qmax`) with
//!   exact reconstruction and theoretical worst-case bound `max_abs_error_bound() == scale / 2`.
//! - [`ColdTierStore`] (`alloc`): Key-value cold-tier adapter holding compressed pages for
//!   `DualCacheFF` victims with exact byte accounting and compression ratio metrics.

#[cfg(feature = "alloc")]
use alloc::vec;
#[cfg(feature = "alloc")]
use alloc::vec::Vec;
#[cfg(feature = "alloc")]
use core::hash::Hash;
#[cfg(feature = "alloc")]
use core::marker::PhantomData;
#[cfg(feature = "alloc")]
use core::sync::atomic::{AtomicU64, Ordering};

/// Deterministic fixed seeds for `#![no_std]` `ColdTierStore` hashing.
#[cfg(feature = "alloc")]
const COLD_HASH_K0: u64 = 0x243F_6A88_85A3_08D3;
#[cfg(feature = "alloc")]
const COLD_HASH_K1: u64 = 0x1319_8A2E_0370_7344;
#[cfg(feature = "alloc")]
const COLD_HASH_K2: u64 = 0xA409_3822_299F_31D0;
#[cfg(feature = "alloc")]
const COLD_HASH_K3: u64 = 0x082E_FA98_EC4E_6C89;

// ---------------------------------------------------------------------------
// Pure bare-metal #![no_std] math & bit-packing primitives (no alloc needed)
// ---------------------------------------------------------------------------

/// Returns the minimal bit width (`0..=64`) required to represent `delta`.
#[inline(always)]
pub const fn minimal_bit_width(delta: u64) -> u8 {
    if delta == 0 {
        0
    } else {
        (64 - delta.leading_zeros()) as u8
    }
}

/// Returns the exact number of packed bytes needed to store `len` elements of `bit_width` bits.
#[inline(always)]
pub const fn bit_packed_byte_len(len: usize, bit_width: u8) -> usize {
    let total_bits = (len as u128) * (bit_width as u128);
    total_bits.div_ceil(8) as usize
}

/// Computes `(min, max)` of a `u64` slice in `O(n)` without allocation, or `None` if empty.
#[inline]
pub const fn slice_min_max_u64(values: &[u64]) -> Option<(u64, u64)> {
    if values.is_empty() {
        return None;
    }
    let mut min_v = values[0];
    let mut max_v = values[0];
    let mut i = 1;
    while i < values.len() {
        let v = values[i];
        if v < min_v {
            min_v = v;
        }
        if v > max_v {
            max_v = v;
        }
        i += 1;
    }
    Some((min_v, max_v))
}

/// Computes `(min_val, bit_width)` for frame-of-reference packing of `values`.
#[inline]
pub const fn frame_of_reference_width(values: &[u64]) -> (u64, u8) {
    match slice_min_max_u64(values) {
        None => (0, 0),
        Some((min_v, max_v)) => (min_v, minimal_bit_width(max_v - min_v)),
    }
}

/// Decodes a single element at `idx` from a packed byte buffer in `O(1)` without allocation.
#[inline]
pub const fn unpack_u64_from_bytes(packed: &[u8], min_val: u64, bit_width: u8, idx: usize) -> u64 {
    if bit_width == 0 {
        return min_val;
    }
    let bw = bit_width as u32;
    let bit_offset = idx * (bit_width as usize);
    let byte_idx = bit_offset / 8;
    let bit_in_byte = (bit_offset % 8) as u32;
    let bytes_needed = ((bit_in_byte + bw) as usize).div_ceil(8);

    let mut le = [0u8; 8];
    let limit = if bytes_needed < 8 { bytes_needed } else { 8 };
    let mut b = 0;
    while b < limit {
        if byte_idx + b < packed.len() {
            le[b] = packed[byte_idx + b];
        }
        b += 1;
    }

    let mut val = u64::from_le_bytes(le) >> bit_in_byte;
    if bytes_needed == 9 && byte_idx + 8 < packed.len() {
        val |= (packed[byte_idx + 8] as u64) << (64 - bit_in_byte);
    }

    let mask = if bit_width >= 64 {
        u64::MAX
    } else {
        (1u64 << bw) - 1
    };
    min_val.wrapping_add(val & mask)
}

/// Supported symmetric KV-cache quantization bit widths.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum QuantBits {
    /// Symmetric signed 4-bit quantization (`qmax = 7`, range `[-7, +7]`, 2 values per byte).
    Int4 = 4,
    /// Symmetric signed 8-bit quantization (`qmax = 127`, range `[-127, +127]`, 1 value per byte).
    Int8 = 8,
}

impl QuantBits {
    /// Maximum positive quantized magnitude (`7` for INT4, `127` for INT8).
    #[inline(always)]
    pub const fn qmax(self) -> i8 {
        match self {
            Self::Int4 => 7,
            Self::Int8 => 127,
        }
    }

    /// Bit width (`4` or `8`).
    #[inline(always)]
    pub const fn bits(self) -> u8 {
        self as u8
    }
}

/// Bit-level `|x|` in pure `#![no_std]` (`core`), preserving finite magnitudes without `std`.
#[inline(always)]
pub const fn abs_f32(x: f32) -> f32 {
    f32::from_bits(x.to_bits() & 0x7FFF_FFFF)
}

/// Returns the maximum finite absolute value in `values` (`0.0` if empty or all zeros).
#[inline]
pub fn slice_max_abs_f32(values: &[f32]) -> f32 {
    let mut max_abs = 0.0_f32;
    for &x in values {
        let ax = abs_f32(x);
        if ax.is_finite() && ax > max_abs {
            max_abs = ax;
        }
    }
    max_abs
}

/// Computes symmetric per-page quantization scale `max_abs / qmax` (`0.0` for all-zero inputs).
#[inline]
pub fn quantize_scale(max_abs: f32, bits: QuantBits) -> f32 {
    if !max_abs.is_finite() || max_abs <= 0.0 {
        return 0.0;
    }
    let s = max_abs / (bits.qmax() as f32);
    if s == 0.0 {
        // Subnormal guard: prevent underflow to 0.0 when max_abs > 0.0.
        max_abs
    } else {
        s
    }
}

/// Rounds a finite `f32` in `[-128.0, 128.0]` to nearest integer (ties away from zero) in `core`.
#[inline]
pub fn round_nearest_ties_away_i32(v: f32) -> i32 {
    let neg = v < 0.0;
    let abs_v = abs_f32(v);
    let trunc = abs_v as i32;
    let frac = abs_v - (trunc as f32);
    let rounded = if frac >= 0.5 { trunc + 1 } else { trunc };
    if neg { -rounded } else { rounded }
}

/// Quantizes a single `f32` symmetrically into `[-qmax, qmax]`.
#[inline]
pub fn quantize_scalar_sym(x: f32, scale: f32, qmax: i8) -> i8 {
    if scale <= 0.0 || !scale.is_finite() || !x.is_finite() {
        return 0;
    }
    let ratio = x / scale;
    let qmax_f = qmax as f32;
    let abs_r = abs_f32(ratio);
    if !abs_r.is_finite() || abs_r >= qmax_f {
        return if ratio < 0.0 { -qmax } else { qmax };
    }
    let q = round_nearest_ties_away_i32(ratio);
    let qmax_i = qmax as i32;
    q.clamp(-qmax_i, qmax_i) as i8
}

/// Dequantizes a symmetric quantized integer `q` back to `f32`.
#[inline]
pub fn dequantize_scalar_sym(q: i8, scale: f32) -> f32 {
    let val = (q as f32) * scale;
    if val.is_finite() {
        val
    } else if q < 0 {
        -f32::MAX
    } else {
        f32::MAX
    }
}

/// Theoretical worst-case absolute quantization error bound: `scale / 2.0`.
#[inline(always)]
pub const fn quantize_error_bound(scale: f32) -> f32 {
    scale * 0.5
}

// ---------------------------------------------------------------------------
// Heap-backed compressed cold pages (#[cfg(feature = "alloc")])
// ---------------------------------------------------------------------------

#[cfg(feature = "alloc")]
mod alloc_pages {
    use super::*;

    /// Compact serialized metadata size for `BitPackedU64Page`: `min_val (8B) + len (8B) + bit_width (1B)`.
    const BITPACKED_HEADER_BYTES: usize = 17;
    /// Compact serialized metadata size for `LosslessFloatPage`: `first_bits (8B) + len (8B)`.
    const FLOAT64_HEADER_BYTES: usize = 16;
    /// Compact serialized metadata size for `LosslessFloat32Page`: `first_bits (4B) + len (8B)`.
    const FLOAT32_HEADER_BYTES: usize = 12;
    /// Compact serialized metadata size for `QuantizedKvPage`: `scale (4B) + len (8B) + bits (1B)`.
    const QUANTIZED_HEADER_BYTES: usize = 13;

    /// Frame-of-reference + minimal `bit_width` (`0..=64`) bit-packed `u64` page.
    ///
    /// Supports 100% lossless roundtrip (`decode_all`) and `O(1)` random element access (`get`)
    /// without decompressing the page.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct BitPackedU64Page {
        min_val: u64,
        len: usize,
        bit_width: u8,
        packed: Vec<u8>,
    }

    impl BitPackedU64Page {
        /// Encodes `values` into a lossless frame-of-reference bit-packed page.
        pub fn encode(values: &[u64]) -> Self {
            if values.is_empty() {
                return Self {
                    min_val: 0,
                    len: 0,
                    bit_width: 0,
                    packed: Vec::new(),
                };
            }

            let (min_val, bit_width) = frame_of_reference_width(values);
            if bit_width == 0 {
                return Self {
                    min_val,
                    len: values.len(),
                    bit_width: 0,
                    packed: Vec::new(),
                };
            }

            let total_bytes = bit_packed_byte_len(values.len(), bit_width);
            let mut packed = vec![0u8; total_bytes];
            let bw = bit_width as u32;

            for (i, &v) in values.iter().enumerate() {
                let delta = v - min_val;
                let bit_offset = i * (bit_width as usize);
                let byte_idx = bit_offset / 8;
                let bit_in_byte = (bit_offset % 8) as u32;
                let bytes_needed = ((bit_in_byte + bw) as usize).div_ceil(8);

                let low_le = (delta << bit_in_byte).to_le_bytes();
                let limit = bytes_needed.min(8);
                for b in 0..limit {
                    packed[byte_idx + b] |= low_le[b];
                }
                if bytes_needed == 9 {
                    packed[byte_idx + 8] |= (delta >> (64 - bit_in_byte)) as u8;
                }
            }

            Self {
                min_val,
                len: values.len(),
                bit_width,
                packed,
            }
        }

        /// O(1) random element access without decoding the rest of the page.
        #[inline]
        pub fn get(&self, idx: usize) -> Option<u64> {
            if idx >= self.len {
                return None;
            }
            Some(unpack_u64_from_bytes(
                &self.packed,
                self.min_val,
                self.bit_width,
                idx,
            ))
        }

        /// Decodes every `u64` element in the page losslessly.
        pub fn decode_all(&self) -> Vec<u64> {
            let mut out = Vec::with_capacity(self.len);
            if self.bit_width == 0 {
                out.resize(self.len, self.min_val);
                return out;
            }
            for idx in 0..self.len {
                out.push(unpack_u64_from_bytes(
                    &self.packed,
                    self.min_val,
                    self.bit_width,
                    idx,
                ));
            }
            out
        }

        /// Frame-of-reference minimum baseline value.
        #[inline(always)]
        pub const fn min_val(&self) -> u64 {
            self.min_val
        }

        /// Minimal bit width (`0..=64`) used per element delta.
        #[inline(always)]
        pub const fn bit_width(&self) -> u8 {
            self.bit_width
        }

        /// Number of `u64` elements in this page.
        #[inline(always)]
        pub const fn len(&self) -> usize {
            self.len
        }

        /// Returns `true` if the page holds zero elements.
        #[inline(always)]
        pub const fn is_empty(&self) -> bool {
            self.len == 0
        }

        /// Uncompressed size of the original `u64` slice in bytes.
        #[inline(always)]
        pub const fn raw_bytes(&self) -> usize {
            self.len * core::mem::size_of::<u64>()
        }

        /// Packed bit-payload size in bytes (excluding page header metadata).
        #[inline(always)]
        pub fn payload_bytes(&self) -> usize {
            self.packed.len()
        }

        /// Total compressed page size in bytes (header metadata + packed payload).
        #[inline(always)]
        pub fn compressed_bytes(&self) -> usize {
            if self.len == 0 {
                0
            } else {
                BITPACKED_HEADER_BYTES + self.packed.len()
            }
        }

        /// Compression ratio (`raw_bytes / compressed_bytes`). Returns `1.0` when empty.
        #[inline]
        pub fn compression_ratio(&self) -> f64 {
            let comp = self.compressed_bytes();
            if comp == 0 {
                1.0
            } else {
                self.raw_bytes() as f64 / comp as f64
            }
        }
    }

    struct BitWriter {
        bytes: Vec<u8>,
        cur_byte: u8,
        bit_len: u32,
    }

    impl BitWriter {
        fn new() -> Self {
            Self {
                bytes: Vec::new(),
                cur_byte: 0,
                bit_len: 0,
            }
        }

        #[inline]
        fn write_bits(&mut self, value: u64, count: u32) {
            if count == 0 {
                return;
            }
            let mask = if count >= 64 {
                u64::MAX
            } else {
                (1u64 << count) - 1
            };
            let mut cur = value & mask;
            let mut rem = count;
            while rem > 0 {
                let space = 8 - self.bit_len;
                let take = rem.min(space);
                let take_mask = ((1u16 << take) - 1) as u8;
                self.cur_byte |= ((cur as u8) & take_mask) << self.bit_len;
                self.bit_len += take;
                cur >>= take;
                rem -= take;
                if self.bit_len == 8 {
                    self.bytes.push(self.cur_byte);
                    self.cur_byte = 0;
                    self.bit_len = 0;
                }
            }
        }

        fn finish(mut self) -> Vec<u8> {
            if self.bit_len > 0 {
                self.bytes.push(self.cur_byte);
            }
            self.bytes
        }
    }

    struct BitReader<'a> {
        bytes: &'a [u8],
        byte_idx: usize,
        bit_pos: u32,
    }

    impl<'a> BitReader<'a> {
        fn new(bytes: &'a [u8]) -> Self {
            Self {
                bytes,
                byte_idx: 0,
                bit_pos: 0,
            }
        }

        #[inline]
        fn read_bits(&mut self, count: u32) -> u64 {
            if count == 0 {
                return 0;
            }
            let mut out = 0u64;
            let mut written = 0u32;
            let mut rem = count;
            while rem > 0 && self.byte_idx < self.bytes.len() {
                let avail = 8 - self.bit_pos;
                let take = rem.min(avail);
                let mask = ((1u16 << take) - 1) as u8;
                let chunk = (self.bytes[self.byte_idx] >> self.bit_pos) & mask;
                out |= (chunk as u64) << written;
                written += take;
                rem -= take;
                self.bit_pos += take;
                if self.bit_pos == 8 {
                    self.byte_idx += 1;
                    self.bit_pos = 0;
                }
            }
            out
        }
    }

    /// Bit-exact lossless IEEE-754 `f64` page using Gorilla-style XOR residual and
    /// leading/trailing-zero window compression over `to_bits()`/`from_bits()`.
    ///
    /// Preserves every 64-bit IEEE-754 pattern identically (`+0.0` vs `-0.0`, subnormals,
    /// `+Inf`/`-Inf`, quiet NaN, and arbitrary signaling NaN payloads).
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct LosslessFloatPage {
        first_bits: u64,
        len: usize,
        data: Vec<u8>,
    }

    impl LosslessFloatPage {
        /// Encodes `values` losslessly into a bit-exact XOR-compressed `f64` page.
        pub fn encode(values: &[f64]) -> Self {
            if values.is_empty() {
                return Self {
                    first_bits: 0,
                    len: 0,
                    data: Vec::new(),
                };
            }

            let first_bits = values[0].to_bits();
            let mut prev = first_bits;
            let mut prev_lz = 0u8;
            let mut prev_tz = 0u8;
            let mut has_window = false;
            let mut writer = BitWriter::new();

            for &v in &values[1..] {
                let cur = v.to_bits();
                let xor = cur ^ prev;
                if xor == 0 {
                    writer.write_bits(0, 1);
                } else {
                    writer.write_bits(1, 1);
                    let lz = xor.leading_zeros() as u8;
                    let tz = xor.trailing_zeros() as u8;
                    if has_window && lz >= prev_lz && tz >= prev_tz {
                        writer.write_bits(0, 1);
                        let win_len = (64 - prev_lz - prev_tz) as u32;
                        writer.write_bits(xor >> prev_tz, win_len);
                    } else {
                        writer.write_bits(1, 1);
                        let meaningful_len = 64 - lz - tz;
                        writer.write_bits(lz as u64, 6);
                        writer.write_bits((meaningful_len - 1) as u64, 6);
                        writer.write_bits(xor >> tz, meaningful_len as u32);
                        prev_lz = lz;
                        prev_tz = tz;
                        has_window = true;
                    }
                }
                prev = cur;
            }

            Self {
                first_bits,
                len: values.len(),
                data: writer.finish(),
            }
        }

        /// Decodes all `f64` values with 100% `to_bits()` equality.
        pub fn decode_all(&self) -> Vec<f64> {
            let mut out = Vec::with_capacity(self.len);
            if self.len == 0 {
                return out;
            }

            let mut prev = self.first_bits;
            out.push(f64::from_bits(prev));
            let mut prev_lz = 0u8;
            let mut prev_tz = 0u8;
            let mut reader = BitReader::new(&self.data);

            for _ in 1..self.len {
                let changed = reader.read_bits(1);
                let cur = if changed == 0 {
                    prev
                } else {
                    let new_win = reader.read_bits(1);
                    let xor = if new_win == 0 {
                        let win_len = (64 - prev_lz - prev_tz) as u32;
                        reader.read_bits(win_len) << prev_tz
                    } else {
                        let lz = reader.read_bits(6) as u8;
                        let len_minus_1 = reader.read_bits(6) as u8;
                        let meaningful_len = len_minus_1 + 1;
                        let tz = 64u8.saturating_sub(lz + meaningful_len);
                        let shifted = reader.read_bits(meaningful_len as u32);
                        prev_lz = lz;
                        prev_tz = tz;
                        shifted << tz
                    };
                    prev ^ xor
                };
                out.push(f64::from_bits(cur));
                prev = cur;
            }

            out
        }

        /// Decodes the element at `idx` with 100% `to_bits()` equality, returning `None` if out of bounds.
        pub fn get(&self, idx: usize) -> Option<f64> {
            if idx >= self.len {
                return None;
            }
            let mut prev = self.first_bits;
            if idx == 0 {
                return Some(f64::from_bits(prev));
            }
            let mut prev_lz = 0u8;
            let mut prev_tz = 0u8;
            let mut reader = BitReader::new(&self.data);

            for i in 1..=idx {
                let changed = reader.read_bits(1);
                let cur = if changed == 0 {
                    prev
                } else {
                    let new_win = reader.read_bits(1);
                    let xor = if new_win == 0 {
                        let win_len = (64 - prev_lz - prev_tz) as u32;
                        reader.read_bits(win_len) << prev_tz
                    } else {
                        let lz = reader.read_bits(6) as u8;
                        let len_minus_1 = reader.read_bits(6) as u8;
                        let meaningful_len = len_minus_1 + 1;
                        let tz = 64u8.saturating_sub(lz + meaningful_len);
                        let shifted = reader.read_bits(meaningful_len as u32);
                        prev_lz = lz;
                        prev_tz = tz;
                        shifted << tz
                    };
                    prev ^ xor
                };
                if i == idx {
                    return Some(f64::from_bits(cur));
                }
                prev = cur;
            }
            None
        }

        /// Number of `f64` elements in this page.
        #[inline(always)]
        pub const fn len(&self) -> usize {
            self.len
        }

        /// Returns `true` if the page holds zero elements.
        #[inline(always)]
        pub const fn is_empty(&self) -> bool {
            self.len == 0
        }

        /// Uncompressed size of the original `f64` slice in bytes.
        #[inline(always)]
        pub const fn raw_bytes(&self) -> usize {
            self.len * core::mem::size_of::<f64>()
        }

        /// Compressed XOR bitstream payload size in bytes.
        #[inline(always)]
        pub fn payload_bytes(&self) -> usize {
            self.data.len()
        }

        /// Total compressed page size in bytes (header metadata + bitstream payload).
        #[inline(always)]
        pub fn compressed_bytes(&self) -> usize {
            if self.len == 0 {
                0
            } else {
                FLOAT64_HEADER_BYTES + self.data.len()
            }
        }

        /// Compression ratio (`raw_bytes / compressed_bytes`). Returns `1.0` when empty.
        #[inline]
        pub fn compression_ratio(&self) -> f64 {
            let comp = self.compressed_bytes();
            if comp == 0 {
                1.0
            } else {
                self.raw_bytes() as f64 / comp as f64
            }
        }
    }

    /// Bit-exact lossless IEEE-754 `f32` page using Gorilla-style XOR residual and
    /// leading/trailing-zero window compression over `to_bits()`/`from_bits()`.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct LosslessFloat32Page {
        first_bits: u32,
        len: usize,
        data: Vec<u8>,
    }

    impl LosslessFloat32Page {
        /// Encodes `values` losslessly into a bit-exact XOR-compressed `f32` page.
        pub fn encode(values: &[f32]) -> Self {
            if values.is_empty() {
                return Self {
                    first_bits: 0,
                    len: 0,
                    data: Vec::new(),
                };
            }

            let first_bits = values[0].to_bits();
            let mut prev = first_bits;
            let mut prev_lz = 0u8;
            let mut prev_tz = 0u8;
            let mut has_window = false;
            let mut writer = BitWriter::new();

            for &v in &values[1..] {
                let cur = v.to_bits();
                let xor = cur ^ prev;
                if xor == 0 {
                    writer.write_bits(0, 1);
                } else {
                    writer.write_bits(1, 1);
                    let lz = xor.leading_zeros() as u8;
                    let tz = xor.trailing_zeros() as u8;
                    if has_window && lz >= prev_lz && tz >= prev_tz {
                        writer.write_bits(0, 1);
                        let win_len = (32 - prev_lz - prev_tz) as u32;
                        writer.write_bits((xor >> prev_tz) as u64, win_len);
                    } else {
                        writer.write_bits(1, 1);
                        let meaningful_len = 32 - lz - tz;
                        writer.write_bits(lz as u64, 5);
                        writer.write_bits((meaningful_len - 1) as u64, 5);
                        writer.write_bits((xor >> tz) as u64, meaningful_len as u32);
                        prev_lz = lz;
                        prev_tz = tz;
                        has_window = true;
                    }
                }
                prev = cur;
            }

            Self {
                first_bits,
                len: values.len(),
                data: writer.finish(),
            }
        }

        /// Decodes all `f32` values with 100% `to_bits()` equality.
        pub fn decode_all(&self) -> Vec<f32> {
            let mut out = Vec::with_capacity(self.len);
            if self.len == 0 {
                return out;
            }

            let mut prev = self.first_bits;
            out.push(f32::from_bits(prev));
            let mut prev_lz = 0u8;
            let mut prev_tz = 0u8;
            let mut reader = BitReader::new(&self.data);

            for _ in 1..self.len {
                let changed = reader.read_bits(1);
                let cur = if changed == 0 {
                    prev
                } else {
                    let new_win = reader.read_bits(1);
                    let xor = if new_win == 0 {
                        let win_len = (32 - prev_lz - prev_tz) as u32;
                        (reader.read_bits(win_len) as u32) << prev_tz
                    } else {
                        let lz = reader.read_bits(5) as u8;
                        let len_minus_1 = reader.read_bits(5) as u8;
                        let meaningful_len = len_minus_1 + 1;
                        let tz = 32u8.saturating_sub(lz + meaningful_len);
                        let shifted = reader.read_bits(meaningful_len as u32) as u32;
                        prev_lz = lz;
                        prev_tz = tz;
                        shifted << tz
                    };
                    prev ^ xor
                };
                out.push(f32::from_bits(cur));
                prev = cur;
            }

            out
        }

        /// Decodes the element at `idx` with 100% `to_bits()` equality, returning `None` if out of bounds.
        pub fn get(&self, idx: usize) -> Option<f32> {
            if idx >= self.len {
                return None;
            }
            let mut prev = self.first_bits;
            if idx == 0 {
                return Some(f32::from_bits(prev));
            }
            let mut prev_lz = 0u8;
            let mut prev_tz = 0u8;
            let mut reader = BitReader::new(&self.data);

            for i in 1..=idx {
                let changed = reader.read_bits(1);
                let cur = if changed == 0 {
                    prev
                } else {
                    let new_win = reader.read_bits(1);
                    let xor = if new_win == 0 {
                        let win_len = (32 - prev_lz - prev_tz) as u32;
                        (reader.read_bits(win_len) as u32) << prev_tz
                    } else {
                        let lz = reader.read_bits(5) as u8;
                        let len_minus_1 = reader.read_bits(5) as u8;
                        let meaningful_len = len_minus_1 + 1;
                        let tz = 32u8.saturating_sub(lz + meaningful_len);
                        let shifted = reader.read_bits(meaningful_len as u32) as u32;
                        prev_lz = lz;
                        prev_tz = tz;
                        shifted << tz
                    };
                    prev ^ xor
                };
                if i == idx {
                    return Some(f32::from_bits(cur));
                }
                prev = cur;
            }
            None
        }

        /// Number of `f32` elements in this page.
        #[inline(always)]
        pub const fn len(&self) -> usize {
            self.len
        }

        /// Returns `true` if the page holds zero elements.
        #[inline(always)]
        pub const fn is_empty(&self) -> bool {
            self.len == 0
        }

        /// Uncompressed size of the original `f32` slice in bytes.
        #[inline(always)]
        pub const fn raw_bytes(&self) -> usize {
            self.len * core::mem::size_of::<f32>()
        }

        /// Compressed XOR bitstream payload size in bytes.
        #[inline(always)]
        pub fn payload_bytes(&self) -> usize {
            self.data.len()
        }

        /// Total compressed page size in bytes (header metadata + bitstream payload).
        #[inline(always)]
        pub fn compressed_bytes(&self) -> usize {
            if self.len == 0 {
                0
            } else {
                FLOAT32_HEADER_BYTES + self.data.len()
            }
        }

        /// Compression ratio (`raw_bytes / compressed_bytes`). Returns `1.0` when empty.
        #[inline]
        pub fn compression_ratio(&self) -> f64 {
            let comp = self.compressed_bytes();
            if comp == 0 {
                1.0
            } else {
                self.raw_bytes() as f64 / comp as f64
            }
        }
    }

    /// Deterministic zero-heuristic symmetric per-page KV-cache quantizer (`INT4` & `INT8`).
    ///
    /// - `QuantBits::Int4`: nibble-packed (2 values per byte) with `qmax = 7` (`~4x-8x` compression).
    /// - `QuantBits::Int8`: byte-packed with `qmax = 127` (`~4x` compression).
    #[derive(Clone, Debug, PartialEq)]
    pub struct QuantizedKvPage {
        scale: f32,
        len: usize,
        bits: QuantBits,
        packed: Vec<u8>,
    }

    impl QuantizedKvPage {
        /// Encodes `values` symmetrically using `bits` (`QuantBits::Int4` or `QuantBits::Int8`).
        pub fn encode(values: &[f32], bits: QuantBits) -> Self {
            if values.is_empty() {
                return Self {
                    scale: 0.0,
                    len: 0,
                    bits,
                    packed: Vec::new(),
                };
            }

            let max_abs = slice_max_abs_f32(values);
            let scale = quantize_scale(max_abs, bits);
            let qmax = bits.qmax();

            let packed = match bits {
                QuantBits::Int4 => {
                    let mut buf = vec![0u8; values.len().div_ceil(2)];
                    for (i, &x) in values.iter().enumerate() {
                        let q = quantize_scalar_sym(x, scale, qmax);
                        let nibble = (q as u8) & 0x0F;
                        if (i & 1) == 0 {
                            buf[i >> 1] |= nibble;
                        } else {
                            buf[i >> 1] |= nibble << 4;
                        }
                    }
                    buf
                }
                QuantBits::Int8 => {
                    let mut buf = Vec::with_capacity(values.len());
                    for &x in values {
                        let q = quantize_scalar_sym(x, scale, qmax);
                        buf.push(q as u8);
                    }
                    buf
                }
            };

            Self {
                scale,
                len: values.len(),
                bits,
                packed,
            }
        }

        /// Convenience constructor for symmetric INT4 (nibble-packed) KV-cache quantization.
        #[inline]
        pub fn encode_int4(values: &[f32]) -> Self {
            Self::encode(values, QuantBits::Int4)
        }

        /// Convenience constructor for symmetric INT8 KV-cache quantization.
        #[inline]
        pub fn encode_int8(values: &[f32]) -> Self {
            Self::encode(values, QuantBits::Int8)
        }

        #[inline]
        fn read_quantized_i8(&self, idx: usize) -> i8 {
            match self.bits {
                QuantBits::Int4 => {
                    let byte = self.packed[idx >> 1];
                    let raw = if (idx & 1) == 0 {
                        byte & 0x0F
                    } else {
                        (byte >> 4) & 0x0F
                    };
                    if (raw & 0x08) != 0 {
                        (raw | 0xF0) as i8
                    } else {
                        raw as i8
                    }
                }
                QuantBits::Int8 => self.packed[idx] as i8,
            }
        }

        /// O(1) random element dequantization without reconstructing the full page.
        #[inline]
        pub fn get(&self, idx: usize) -> Option<f32> {
            if idx >= self.len {
                return None;
            }
            let q = self.read_quantized_i8(idx);
            Some(dequantize_scalar_sym(q, self.scale))
        }

        /// Reconstructs all quantized entries back to `Vec<f32>`.
        pub fn reconstruct_f32(&self) -> Vec<f32> {
            let mut out = Vec::with_capacity(self.len);
            match self.bits {
                QuantBits::Int4 => {
                    for idx in 0..self.len {
                        let q = self.read_quantized_i8(idx);
                        out.push(dequantize_scalar_sym(q, self.scale));
                    }
                }
                QuantBits::Int8 => {
                    for &b in &self.packed {
                        out.push(dequantize_scalar_sym(b as i8, self.scale));
                    }
                }
            }
            out
        }

        /// Theoretical worst-case elementwise absolute error bound: `scale / 2.0`.
        #[inline(always)]
        pub const fn max_abs_error_bound(&self) -> f32 {
            quantize_error_bound(self.scale)
        }

        /// Per-page symmetric quantization scale (`max_abs / qmax`).
        #[inline(always)]
        pub const fn scale(&self) -> f32 {
            self.scale
        }

        /// Quantization precision (`QuantBits::Int4` or `QuantBits::Int8`).
        #[inline(always)]
        pub const fn bits(&self) -> QuantBits {
            self.bits
        }

        /// Number of quantized `f32` elements in this page.
        #[inline(always)]
        pub const fn len(&self) -> usize {
            self.len
        }

        /// Returns `true` if the page holds zero elements.
        #[inline(always)]
        pub const fn is_empty(&self) -> bool {
            self.len == 0
        }

        /// Uncompressed size of the original `f32` slice in bytes.
        #[inline(always)]
        pub const fn raw_bytes(&self) -> usize {
            self.len * core::mem::size_of::<f32>()
        }

        /// Packed quantized payload size in bytes (excluding scale/length header).
        #[inline(always)]
        pub fn payload_bytes(&self) -> usize {
            self.packed.len()
        }

        /// Total compressed page size in bytes (header metadata + packed payload).
        #[inline(always)]
        pub fn compressed_bytes(&self) -> usize {
            if self.len == 0 {
                0
            } else {
                QUANTIZED_HEADER_BYTES + self.packed.len()
            }
        }

        /// Compression ratio (`raw_bytes / compressed_bytes`). Returns `1.0` when empty.
        #[inline]
        pub fn compression_ratio(&self) -> f64 {
            let comp = self.compressed_bytes();
            if comp == 0 {
                1.0
            } else {
                self.raw_bytes() as f64 / comp as f64
            }
        }
    }

    /// Unified compressed cold page stored inside [`ColdTierStore`].
    #[derive(Clone, Debug, PartialEq)]
    pub enum ColdPage {
        BitPackedU64(BitPackedU64Page),
        LosslessF64(LosslessFloatPage),
        LosslessF32(LosslessFloat32Page),
        QuantizedKv(QuantizedKvPage),
        Raw(Vec<u8>),
    }

    impl ColdPage {
        /// Original uncompressed size in bytes.
        #[inline]
        pub fn raw_bytes(&self) -> usize {
            match self {
                Self::BitPackedU64(p) => p.raw_bytes(),
                Self::LosslessF64(p) => p.raw_bytes(),
                Self::LosslessF32(p) => p.raw_bytes(),
                Self::QuantizedKv(p) => p.raw_bytes(),
                Self::Raw(b) => b.len(),
            }
        }

        /// Payload size in bytes excluding page header metadata.
        #[inline]
        pub fn payload_bytes(&self) -> usize {
            match self {
                Self::BitPackedU64(p) => p.payload_bytes(),
                Self::LosslessF64(p) => p.payload_bytes(),
                Self::LosslessF32(p) => p.payload_bytes(),
                Self::QuantizedKv(p) => p.payload_bytes(),
                Self::Raw(b) => b.len(),
            }
        }

        /// Total compressed size in bytes including page header metadata.
        #[inline]
        pub fn compressed_bytes(&self) -> usize {
            match self {
                Self::BitPackedU64(p) => p.compressed_bytes(),
                Self::LosslessF64(p) => p.compressed_bytes(),
                Self::LosslessF32(p) => p.compressed_bytes(),
                Self::QuantizedKv(p) => p.compressed_bytes(),
                Self::Raw(b) => b.len(),
            }
        }

        /// Compression ratio (`raw_bytes / compressed_bytes`).
        #[inline]
        pub fn compression_ratio(&self) -> f64 {
            let comp = self.compressed_bytes();
            if comp == 0 {
                1.0
            } else {
                self.raw_bytes() as f64 / comp as f64
            }
        }
    }

    /// Wrapper storing `Vec<f32>` in [`ColdTierStore`] using symmetric INT4 quantization.
    #[derive(Clone, Debug, PartialEq)]
    pub struct KvInt4PageData(pub Vec<f32>);

    /// Wrapper storing `Vec<f32>` in [`ColdTierStore`] using symmetric INT8 quantization.
    #[derive(Clone, Debug, PartialEq)]
    pub struct KvInt8PageData(pub Vec<f32>);

    /// Trait enabling automatic cold compression/decompression for [`ColdTierStore<K, V>`] values.
    pub trait ColdValue: Sized {
        fn encode_cold(&self) -> ColdPage;
        fn decode_cold(page: &ColdPage) -> Option<Self>;
        fn raw_bytes_of(&self) -> usize;
    }

    impl ColdValue for Vec<u64> {
        fn encode_cold(&self) -> ColdPage {
            ColdPage::BitPackedU64(BitPackedU64Page::encode(self))
        }

        fn decode_cold(page: &ColdPage) -> Option<Self> {
            match page {
                ColdPage::BitPackedU64(p) => Some(p.decode_all()),
                _ => None,
            }
        }

        fn raw_bytes_of(&self) -> usize {
            self.len() * core::mem::size_of::<u64>()
        }
    }

    impl ColdValue for Vec<f64> {
        fn encode_cold(&self) -> ColdPage {
            ColdPage::LosslessF64(LosslessFloatPage::encode(self))
        }

        fn decode_cold(page: &ColdPage) -> Option<Self> {
            match page {
                ColdPage::LosslessF64(p) => Some(p.decode_all()),
                _ => None,
            }
        }

        fn raw_bytes_of(&self) -> usize {
            self.len() * core::mem::size_of::<f64>()
        }
    }

    impl ColdValue for Vec<f32> {
        fn encode_cold(&self) -> ColdPage {
            ColdPage::LosslessF32(LosslessFloat32Page::encode(self))
        }

        fn decode_cold(page: &ColdPage) -> Option<Self> {
            match page {
                ColdPage::LosslessF32(p) => Some(p.decode_all()),
                ColdPage::QuantizedKv(p) => Some(p.reconstruct_f32()),
                _ => None,
            }
        }

        fn raw_bytes_of(&self) -> usize {
            self.len() * core::mem::size_of::<f32>()
        }
    }

    impl ColdValue for KvInt4PageData {
        fn encode_cold(&self) -> ColdPage {
            ColdPage::QuantizedKv(QuantizedKvPage::encode_int4(&self.0))
        }

        fn decode_cold(page: &ColdPage) -> Option<Self> {
            match page {
                ColdPage::QuantizedKv(p) if p.bits() == QuantBits::Int4 => {
                    Some(Self(p.reconstruct_f32()))
                }
                _ => None,
            }
        }

        fn raw_bytes_of(&self) -> usize {
            self.0.len() * core::mem::size_of::<f32>()
        }
    }

    impl ColdValue for KvInt8PageData {
        fn encode_cold(&self) -> ColdPage {
            ColdPage::QuantizedKv(QuantizedKvPage::encode_int8(&self.0))
        }

        fn decode_cold(page: &ColdPage) -> Option<Self> {
            match page {
                ColdPage::QuantizedKv(p) if p.bits() == QuantBits::Int8 => {
                    Some(Self(p.reconstruct_f32()))
                }
                _ => None,
            }
        }

        fn raw_bytes_of(&self) -> usize {
            self.0.len() * core::mem::size_of::<f32>()
        }
    }

    impl ColdValue for Vec<u8> {
        fn encode_cold(&self) -> ColdPage {
            ColdPage::Raw(self.clone())
        }

        fn decode_cold(page: &ColdPage) -> Option<Self> {
            match page {
                ColdPage::Raw(b) => Some(b.clone()),
                _ => None,
            }
        }

        fn raw_bytes_of(&self) -> usize {
            self.len()
        }
    }

    impl ColdValue for ColdPage {
        fn encode_cold(&self) -> ColdPage {
            self.clone()
        }

        fn decode_cold(page: &ColdPage) -> Option<Self> {
            Some(page.clone())
        }

        fn raw_bytes_of(&self) -> usize {
            self.raw_bytes()
        }
    }

    /// Aggregate compression and byte-accounting metrics for [`ColdTierStore`].
    #[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
    pub struct ColdTierStats {
        pub pages: usize,
        pub raw_bytes: u64,
        pub compressed_bytes: u64,
        pub payload_bytes: u64,
        pub demotions: u64,
        pub promotions: u64,
        pub hits: u64,
        pub misses: u64,
    }

    impl ColdTierStats {
        /// Aggregate compression ratio (`raw_bytes / compressed_bytes`). Returns `1.0` if empty.
        #[inline]
        pub fn compression_ratio(&self) -> f64 {
            if self.compressed_bytes == 0 {
                1.0
            } else {
                self.raw_bytes as f64 / self.compressed_bytes as f64
            }
        }

        /// Net memory saved (`raw_bytes - compressed_bytes`, saturating at `0`).
        #[inline]
        pub const fn bytes_saved(&self) -> u64 {
            self.raw_bytes.saturating_sub(self.compressed_bytes)
        }

        /// Fractional memory savings in `[0.0, 1.0)` (`1 - compressed_bytes / raw_bytes`).
        #[inline]
        pub fn space_savings_ratio(&self) -> f64 {
            if self.raw_bytes == 0 {
                0.0
            } else {
                1.0 - (self.compressed_bytes as f64 / self.raw_bytes as f64)
            }
        }
    }

    struct ColdBucketMap<K> {
        buckets: Vec<Vec<(u64, K, ColdPage)>>,
        len: usize,
        hash_builder: ahash::RandomState,
    }

    impl<K: Eq + Hash> ColdBucketMap<K> {
        fn new() -> Self {
            Self {
                buckets: Vec::new(),
                len: 0,
                hash_builder: ahash::RandomState::with_seeds(
                    COLD_HASH_K0,
                    COLD_HASH_K1,
                    COLD_HASH_K2,
                    COLD_HASH_K3,
                ),
            }
        }

        #[inline]
        fn hash_key(&self, key: &K) -> u64 {
            self.hash_builder.hash_one(key)
        }

        fn ensure_capacity(&mut self) {
            if self.buckets.is_empty() {
                self.buckets = (0..16).map(|_| Vec::new()).collect();
                return;
            }
            if self.len >= self.buckets.len() {
                let new_cap = self.buckets.len() * 2;
                let mut new_buckets: Vec<Vec<(u64, K, ColdPage)>> =
                    (0..new_cap).map(|_| Vec::new()).collect();
                let mask = new_cap - 1;
                for bucket in self.buckets.drain(..) {
                    for entry in bucket {
                        let idx = (entry.0 as usize) & mask;
                        new_buckets[idx].push(entry);
                    }
                }
                self.buckets = new_buckets;
            }
        }

        fn insert(&mut self, key: K, page: ColdPage) -> Option<ColdPage> {
            self.ensure_capacity();
            let hash = self.hash_key(&key);
            let mask = self.buckets.len() - 1;
            let bucket = &mut self.buckets[(hash as usize) & mask];
            for (h, k, existing) in bucket.iter_mut() {
                if *h == hash && *k == key {
                    return Some(core::mem::replace(existing, page));
                }
            }
            bucket.push((hash, key, page));
            self.len += 1;
            None
        }

        fn get(&self, key: &K) -> Option<&ColdPage> {
            if self.buckets.is_empty() {
                return None;
            }
            let hash = self.hash_key(key);
            let mask = self.buckets.len() - 1;
            let bucket = &self.buckets[(hash as usize) & mask];
            for (h, k, page) in bucket {
                if *h == hash && *k == *key {
                    return Some(page);
                }
            }
            None
        }

        fn remove(&mut self, key: &K) -> Option<ColdPage> {
            if self.buckets.is_empty() {
                return None;
            }
            let hash = self.hash_key(key);
            let mask = self.buckets.len() - 1;
            let bucket = &mut self.buckets[(hash as usize) & mask];
            if let Some(pos) = bucket.iter().position(|(h, k, _)| *h == hash && *k == *key) {
                let (_, _, page) = bucket.swap_remove(pos);
                self.len -= 1;
                Some(page)
            } else {
                None
            }
        }

        fn clear(&mut self) {
            for bucket in &mut self.buckets {
                bucket.clear();
            }
            self.len = 0;
        }
    }

    /// Cold-tier adapter holding compressed cold pages keyed by `K` for `DualCacheFF` victims,
    /// maintaining exact raw/compressed byte accounting and hit/promotion/demotion metrics.
    pub struct ColdTierStore<K, V> {
        map: ColdBucketMap<K>,
        raw_bytes: u64,
        compressed_bytes: u64,
        payload_bytes: u64,
        demotions: u64,
        promotions: u64,
        hits: AtomicU64,
        misses: AtomicU64,
        _marker: PhantomData<fn() -> V>,
    }

    impl<K: Eq + Hash, V> Default for ColdTierStore<K, V> {
        fn default() -> Self {
            Self::new()
        }
    }

    impl<K: Eq + Hash, V> ColdTierStore<K, V> {
        /// Creates an empty [`ColdTierStore`].
        pub fn new() -> Self {
            Self {
                map: ColdBucketMap::new(),
                raw_bytes: 0,
                compressed_bytes: 0,
                payload_bytes: 0,
                demotions: 0,
                promotions: 0,
                hits: AtomicU64::new(0),
                misses: AtomicU64::new(0),
                _marker: PhantomData,
            }
        }

        /// Compresses and stores `value` under `key` using `V`'s [`ColdValue`] codec.
        pub fn insert(&mut self, key: K, value: &V) -> Option<ColdPage>
        where
            V: ColdValue,
        {
            let page = value.encode_cold();
            self.insert_page(key, page)
        }

        /// Demotes an evicted `DualCacheFF` victim `(key, value)` into the compressed cold tier.
        #[inline]
        pub fn demote(&mut self, key: K, value: &V) -> Option<ColdPage>
        where
            V: ColdValue,
        {
            self.insert(key, value)
        }

        /// Decompresses and returns a copy of the cold entry for `key`, updating hit/miss counters.
        pub fn get(&self, key: &K) -> Option<V>
        where
            V: ColdValue,
        {
            if let Some(page) = self.map.get(key)
                && let Some(val) = V::decode_cold(page)
            {
                self.hits.fetch_add(1, Ordering::Relaxed);
                return Some(val);
            }
            self.misses.fetch_add(1, Ordering::Relaxed);
            None
        }

        /// Removes and decompresses a cold entry so it can be promoted back into `DualCacheFF`.
        pub fn promote(&mut self, key: &K) -> Option<V>
        where
            V: ColdValue,
        {
            let val = if let Some(page) = self.map.get(key) {
                V::decode_cold(page)
            } else {
                None
            };
            if let Some(decoded) = val {
                let _ = self.remove(key);
                self.promotions += 1;
                Some(decoded)
            } else {
                self.misses.fetch_add(1, Ordering::Relaxed);
                None
            }
        }

        /// Inserts an already-encoded [`ColdPage`] under `key`, updating exact byte accounting.
        pub fn insert_page(&mut self, key: K, page: ColdPage) -> Option<ColdPage> {
            let new_raw = page.raw_bytes() as u64;
            let new_comp = page.compressed_bytes() as u64;
            let new_pay = page.payload_bytes() as u64;

            self.demotions += 1;
            let old = self.map.insert(key, page);
            if let Some(ref prev) = old {
                self.raw_bytes -= prev.raw_bytes() as u64;
                self.compressed_bytes -= prev.compressed_bytes() as u64;
                self.payload_bytes -= prev.payload_bytes() as u64;
            }
            self.raw_bytes += new_raw;
            self.compressed_bytes += new_comp;
            self.payload_bytes += new_pay;
            old
        }

        /// Quantizes and stores a KV-cache `f32` page under `key` with the requested [`QuantBits`].
        #[inline]
        pub fn insert_quantized_kv(
            &mut self,
            key: K,
            values: &[f32],
            bits: QuantBits,
        ) -> Option<ColdPage> {
            self.insert_page(key, ColdPage::QuantizedKv(QuantizedKvPage::encode(values, bits)))
        }

        /// Returns a reference to the raw compressed [`ColdPage`] for `key`.
        pub fn get_page(&self, key: &K) -> Option<&ColdPage> {
            if let Some(page) = self.map.get(key) {
                self.hits.fetch_add(1, Ordering::Relaxed);
                Some(page)
            } else {
                self.misses.fetch_add(1, Ordering::Relaxed);
                None
            }
        }

        /// Removes `key` from the cold store and subtracts its bytes from accounting metrics.
        pub fn remove(&mut self, key: &K) -> Option<ColdPage> {
            let removed = self.map.remove(key);
            if let Some(ref prev) = removed {
                self.raw_bytes -= prev.raw_bytes() as u64;
                self.compressed_bytes -= prev.compressed_bytes() as u64;
                self.payload_bytes -= prev.payload_bytes() as u64;
            }
            removed
        }

        /// Returns `true` if `key` is currently stored in the cold tier.
        #[inline]
        pub fn contains_key(&self, key: &K) -> bool {
            self.map.get(key).is_some()
        }

        /// Number of compressed cold pages currently resident.
        #[inline]
        pub fn len(&self) -> usize {
            self.map.len
        }

        /// Returns `true` when zero cold pages are stored.
        #[inline]
        pub fn is_empty(&self) -> bool {
            self.map.len == 0
        }

        /// Clears all cold pages and resets resident byte counters.
        pub fn clear(&mut self) {
            self.map.clear();
            self.raw_bytes = 0;
            self.compressed_bytes = 0;
            self.payload_bytes = 0;
        }

        /// Returns current compression ratio and byte accounting metrics.
        pub fn stats(&self) -> ColdTierStats {
            ColdTierStats {
                pages: self.map.len,
                raw_bytes: self.raw_bytes,
                compressed_bytes: self.compressed_bytes,
                payload_bytes: self.payload_bytes,
                demotions: self.demotions,
                promotions: self.promotions,
                hits: self.hits.load(Ordering::Relaxed),
                misses: self.misses.load(Ordering::Relaxed),
            }
        }
    }
}

#[cfg(feature = "alloc")]
pub use alloc_pages::{
    BitPackedU64Page, ColdPage, ColdTierStats, ColdTierStore, ColdValue, KvInt4PageData,
    KvInt8PageData, LosslessFloat32Page, LosslessFloatPage, QuantizedKvPage,
};
