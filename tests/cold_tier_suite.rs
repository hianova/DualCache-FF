#![forbid(unsafe_code)]

use dualcache_ff::cold_tier::{
    BitPackedU64Page, ColdPage, ColdTierStore, KvInt4PageData, KvInt8PageData,
    LosslessFloat32Page, LosslessFloatPage, QuantBits, QuantizedKvPage, abs_f32,
    bit_packed_byte_len, dequantize_scalar_sym, frame_of_reference_width, minimal_bit_width,
    quantize_error_bound, quantize_scale, quantize_scalar_sym, slice_max_abs_f32,
    unpack_u64_from_bytes,
};
use dualcache_ff::{DualCacheFF, KvBlockKey};

fn deterministic_rng(state: &mut u64) -> u64 {
    let mut x = *state;
    x ^= x >> 12;
    x ^= x << 25;
    x ^= x >> 27;
    *state = x;
    x.wrapping_mul(0x2545_F491_4F6C_DD1D)
}

#[test]
fn pure_no_std_math_helpers() {
    assert_eq!(minimal_bit_width(0), 0);
    assert_eq!(minimal_bit_width(1), 1);
    assert_eq!(minimal_bit_width(2), 2);
    assert_eq!(minimal_bit_width(255), 8);
    assert_eq!(minimal_bit_width(256), 9);
    assert_eq!(minimal_bit_width(u64::MAX), 64);

    assert_eq!(bit_packed_byte_len(0, 0), 0);
    assert_eq!(bit_packed_byte_len(10, 0), 0);
    assert_eq!(bit_packed_byte_len(1, 1), 1);
    assert_eq!(bit_packed_byte_len(8, 1), 1);
    assert_eq!(bit_packed_byte_len(9, 1), 2);
    assert_eq!(bit_packed_byte_len(10, 64), 80);

    assert_eq!(frame_of_reference_width(&[]), (0, 0));
    assert_eq!(frame_of_reference_width(&[77, 77, 77]), (77, 0));
    assert_eq!(frame_of_reference_width(&[100, 107]), (100, 3));

    assert_eq!(abs_f32(-0.0).to_bits(), 0.0_f32.to_bits());
    assert_eq!(abs_f32(-3.5), 3.5);
    assert_eq!(slice_max_abs_f32(&[]), 0.0);
    assert_eq!(slice_max_abs_f32(&[-12.5, 4.0, 9.25]), 12.5);

    let scale = quantize_scale(14.0, QuantBits::Int4);
    assert!((scale - 2.0).abs() < 1e-6);
    assert_eq!(quantize_error_bound(scale), 1.0);
    assert_eq!(quantize_scalar_sym(14.0, scale, 7), 7);
    assert_eq!(quantize_scalar_sym(-14.0, scale, 7), -7);
    assert_eq!(dequantize_scalar_sym(7, scale), 14.0);
}

#[test]
fn bit_packed_u64_empty_single_constant_and_o1_get_parity() {
    // Empty page
    let empty = BitPackedU64Page::encode(&[]);
    assert!(empty.is_empty());
    assert_eq!(empty.len(), 0);
    assert_eq!(empty.bit_width(), 0);
    assert_eq!(empty.raw_bytes(), 0);
    assert_eq!(empty.compressed_bytes(), 0);
    assert_eq!(empty.decode_all(), Vec::<u64>::new());
    assert_eq!(empty.get(0), None);

    // 1-element page
    for &single_val in &[0u64, 42, u64::MAX] {
        let single = BitPackedU64Page::encode(&[single_val]);
        assert_eq!(single.len(), 1);
        assert_eq!(single.bit_width(), 0);
        assert_eq!(single.min_val(), single_val);
        assert_eq!(single.payload_bytes(), 0);
        assert_eq!(single.get(0), Some(single_val));
        assert_eq!(single.get(1), None);
        assert_eq!(single.decode_all(), vec![single_val]);
    }

    // Constant page (512 elements)
    let constant_vals = vec![0xDEAD_BEEF_CAFE_BABEu64; 512];
    let constant_page = BitPackedU64Page::encode(&constant_vals);
    assert_eq!(constant_page.bit_width(), 0);
    assert_eq!(constant_page.payload_bytes(), 0);
    assert!(constant_page.compressed_bytes() < constant_page.raw_bytes());
    assert!(constant_page.compression_ratio() > 100.0);
    for (i, &expected) in constant_vals.iter().enumerate() {
        assert_eq!(constant_page.get(i), Some(expected));
    }
    assert_eq!(constant_page.decode_all(), constant_vals);
}

#[test]
fn bit_packed_u64_all_widths_and_worst_case_64b() {
    let mut seed = 0x1234_5678_9ABC_DEF1u64;

    // Test bit widths from 1 to 63, checking arbitrary base offset and O(1) get() parity.
    for bw in [1u8, 2, 3, 5, 7, 8, 9, 13, 16, 17, 24, 31, 32, 33, 47, 55, 63] {
        let mask = (1u64 << bw) - 1;
        let base = 1_000_000_000_000u64;
        let mut vals = Vec::with_capacity(137);
        vals.push(base);
        vals.push(base + mask);
        for _ in 2..137 {
            let delta = deterministic_rng(&mut seed) & mask;
            vals.push(base + delta);
        }

        let page = BitPackedU64Page::encode(&vals);
        assert_eq!(page.bit_width(), bw);
        assert_eq!(page.min_val(), base);
        assert_eq!(page.raw_bytes(), vals.len() * 8);
        assert_eq!(
            page.payload_bytes(),
            bit_packed_byte_len(vals.len(), bw)
        );
        if bw <= 56 {
            assert!(page.compressed_bytes() < page.raw_bytes());
        }

        for (i, &expected) in vals.iter().enumerate() {
            assert_eq!(page.get(i), Some(expected), "O(1) get mismatch at bw={bw} idx={i}");
        }
        assert_eq!(page.get(vals.len()), None);
        assert_eq!(page.decode_all(), vals);
    }

    // Worst-case 64-bit span: both base == 0 and base > 0 with delta reaching bit 63.
    let worst_zero_base = vec![
        0u64,
        u64::MAX,
        1,
        u64::MAX - 1,
        1u64 << 63,
        (1u64 << 63) - 1,
        0xAAAA_5555_AAAA_5555,
    ];
    let page64_a = BitPackedU64Page::encode(&worst_zero_base);
    assert_eq!(page64_a.bit_width(), 64);
    assert_eq!(page64_a.decode_all(), worst_zero_base);
    for (i, &v) in worst_zero_base.iter().enumerate() {
        assert_eq!(page64_a.get(i), Some(v));
    }

    let worst_nonzero_base = vec![100u64, u64::MAX, 100 + (1u64 << 63), 999_999];
    let page64_b = BitPackedU64Page::encode(&worst_nonzero_base);
    assert_eq!(page64_b.bit_width(), 64);
    assert_eq!(page64_b.min_val(), 100);
    assert_eq!(page64_b.decode_all(), worst_nonzero_base);
    for (i, &v) in worst_nonzero_base.iter().enumerate() {
        assert_eq!(page64_b.get(i), Some(v));
    }

    // Direct bare-metal unpack helper parity
    let sample = [10u64, 15, 12, 17, 11];
    let (min_v, bw) = frame_of_reference_width(&sample);
    assert_eq!(min_v, 10);
    assert_eq!(bw, 3);
    let page = BitPackedU64Page::encode(&sample);
    assert_eq!(unpack_u64_from_bytes(&[], 42, 0, 3), 42);
    for (i, &v) in sample.iter().enumerate() {
        assert_eq!(page.get(i), Some(v));
    }
}

#[test]
fn lossless_float_page_bit_exact_ieee754_all_patterns() {
    // Empty
    let empty = LosslessFloatPage::encode(&[]);
    assert!(empty.is_empty());
    assert_eq!(empty.raw_bytes(), 0);
    assert_eq!(empty.compressed_bytes(), 0);
    assert_eq!(empty.decode_all(), Vec::<f64>::new());
    assert_eq!(empty.get(0), None);

    // Exhaustive IEEE-754 edge bit patterns:
    // +0.0 vs -0.0, subnormals, normal extremes, +Inf/-Inf, quiet NaNs, signaling NaNs with payloads.
    let special_bits: Vec<u64> = vec![
        0x0000_0000_0000_0000, // +0.0
        0x8000_0000_0000_0000, // -0.0
        0x0000_0000_0000_0000, // repeat +0.0
        0x0000_0000_0000_0001, // smallest positive subnormal
        0x8000_0000_0000_0001, // smallest negative subnormal
        0x000F_FFFF_FFFF_FFFF, // largest positive subnormal
        0x800F_FFFF_FFFF_FFFF, // largest negative subnormal
        f64::MIN_POSITIVE.to_bits(),
        (-f64::MIN_POSITIVE).to_bits(),
        f64::MAX.to_bits(),
        f64::MIN.to_bits(),
        0x7FF0_0000_0000_0000, // +Inf
        0xFFF0_0000_0000_0000, // -Inf
        0x7FF8_0000_0000_0000, // canonical quiet NaN
        0xFFF8_1234_5678_9ABC, // negative quiet NaN with payload
        0x7FFF_FFFF_FFFF_FFFF, // all-ones quiet NaN
        0x7FF0_0000_0000_0001, // signaling NaN payload 1
        0x7FF0_DEAD_BEEF_CAFE, // signaling NaN custom payload
        0xFFF0_0000_0000_0001, // negative signaling NaN payload 1
        0xFFF7_FFFF_FFFF_FFFF, // negative signaling NaN max payload
        1.0_f64.to_bits(),
        1.000_000_1_f64.to_bits(),
        1.000_000_2_f64.to_bits(),
        1.000_000_2_f64.to_bits(), // exact repeat
        (-core::f64::consts::PI).to_bits(),
    ];

    let inputs: Vec<f64> = special_bits.iter().map(|&b| f64::from_bits(b)).collect();
    let page = LosslessFloatPage::encode(&inputs);
    assert_eq!(page.len(), inputs.len());
    assert_eq!(page.raw_bytes(), inputs.len() * 8);

    let decoded = page.decode_all();
    assert_eq!(decoded.len(), special_bits.len());
    for (i, (&expected_bits, &dec_val)) in special_bits.iter().zip(decoded.iter()).enumerate() {
        assert_eq!(
            dec_val.to_bits(),
            expected_bits,
            "bit pattern mismatch at index {i}: got {:#018x}, expected {:#018x}",
            dec_val.to_bits(),
            expected_bits
        );
        assert_eq!(page.get(i).unwrap().to_bits(), expected_bits);
    }
    assert_eq!(page.get(inputs.len()), None);

    // Smooth / repeated float stream compresses strongly.
    let mut smooth = Vec::with_capacity(512);
    for i in 0..512 {
        let base = if i < 256 { 1.5_f64 } else { 1.5_f64 + ((i & 7) as f64) * 1e-9 };
        smooth.push(base);
    }
    let smooth_page = LosslessFloatPage::encode(&smooth);
    assert!(smooth_page.compressed_bytes() < smooth_page.raw_bytes() / 4);
    assert!(smooth_page.compression_ratio() > 4.0);
    for (a, b) in smooth.iter().zip(smooth_page.decode_all().iter()) {
        assert_eq!(a.to_bits(), b.to_bits());
    }

    // f32 bit-exact codec across +0.0/-0.0/subnormals/Inf/qNaN/sNaN
    let f32_bits: Vec<u32> = vec![
        0x0000_0000, // +0.0
        0x8000_0000, // -0.0
        0x0000_0001, // min pos subnormal
        0x8000_0001, // min neg subnormal
        0x007F_FFFF, // max pos subnormal
        0x7F80_0000, // +Inf
        0xFF80_0000, // -Inf
        0x7FC0_0000, // qNaN
        0x7F80_0001, // sNaN payload 1
        0x7FBF_CAFE, // sNaN payload
        0xFF80_1337, // negative sNaN
        (-42.125_f32).to_bits(),
    ];
    let f32_in: Vec<f32> = f32_bits.iter().map(|&b| f32::from_bits(b)).collect();
    let page32 = LosslessFloat32Page::encode(&f32_in);
    let dec32 = page32.decode_all();
    for (i, (&exp, &got)) in f32_bits.iter().zip(dec32.iter()).enumerate() {
        assert_eq!(got.to_bits(), exp, "f32 bit mismatch at {i}");
        assert_eq!(page32.get(i).unwrap().to_bits(), exp);
    }
}

#[test]
fn quantized_kv_page_int4_and_int8_bounds_and_compression() {
    // Empty & all-zero pages
    let empty4 = QuantizedKvPage::encode_int4(&[]);
    assert!(empty4.is_empty());
    assert_eq!(empty4.max_abs_error_bound(), 0.0);
    assert_eq!(empty4.reconstruct_f32(), Vec::<f32>::new());
    assert_eq!(empty4.get(0), None);

    let zeros = vec![0.0_f32, -0.0_f32, 0.0_f32, -0.0_f32, 0.0_f32];
    let zero_page = QuantizedKvPage::encode_int4(&zeros);
    assert_eq!(zero_page.scale(), 0.0);
    assert_eq!(zero_page.max_abs_error_bound(), 0.0);
    for (i, &v) in zero_page.reconstruct_f32().iter().enumerate() {
        assert_eq!(v, 0.0);
        assert_eq!(zero_page.get(i), Some(0.0));
    }

    // Odd-length subnormal guard
    let tiny = [f32::from_bits(1), -f32::from_bits(2), f32::from_bits(1)];
    let tiny_q = QuantizedKvPage::encode_int8(&tiny);
    for (&orig, &rec) in tiny.iter().zip(tiny_q.reconstruct_f32().iter()) {
        assert!(abs_f32(orig - rec) <= tiny_q.max_abs_error_bound());
    }

    // Realistic KV-cache activation page (257 elements: tests odd nibble tail too!)
    let mut kv = Vec::with_capacity(257);
    let mut rng = 0xCAFE_BABE_1234_5678u64;
    for i in 0..257 {
        let r = (deterministic_rng(&mut rng) >> 40) as f32 / ((1u32 << 24) as f32); // [0, 1)
        let signed = (r * 2.0 - 1.0) * 14.75;
        kv.push(if i == 17 { 14.75 } else if i == 99 { -14.75 } else { signed });
    }

    let q4 = QuantizedKvPage::encode_int4(&kv);
    assert_eq!(q4.bits(), QuantBits::Int4);
    assert_eq!(q4.len(), kv.len());
    assert_eq!(q4.raw_bytes(), kv.len() * 4);
    assert_eq!(q4.payload_bytes(), kv.len().div_ceil(2));
    // Verify >4x INT4 memory savings (header + nibble-packed payload vs raw f32)
    assert!(
        q4.compression_ratio() > 4.0,
        "expected >4x INT4 compression, got {:.2}x",
        q4.compression_ratio()
    );
    assert!(q4.compressed_bytes() * 4 < q4.raw_bytes());

    let rec4 = q4.reconstruct_f32();
    let bound4 = q4.max_abs_error_bound();
    assert!((bound4 - q4.scale() * 0.5).abs() <= f32::EPSILON * q4.scale().max(1.0));
    let ulp_margin4 = 4.0 * f32::EPSILON * 14.75;
    for (i, (&orig, &rec)) in kv.iter().zip(rec4.iter()).enumerate() {
        let err = abs_f32(orig - rec);
        assert!(
            err <= bound4 + ulp_margin4,
            "INT4 error {err} exceeded bound {bound4} at idx {i}"
        );
        assert_eq!(q4.get(i).unwrap().to_bits(), rec.to_bits());
    }
    assert_eq!(q4.get(kv.len()), None);

    // INT8 comparison: tight error bound (~18x smaller than INT4) and ~3.8x compression
    let q8 = QuantizedKvPage::encode_int8(&kv);
    assert_eq!(q8.bits(), QuantBits::Int8);
    assert_eq!(q8.payload_bytes(), kv.len());
    assert!(q8.compression_ratio() > 3.5);

    let rec8 = q8.reconstruct_f32();
    let bound8 = q8.max_abs_error_bound();
    assert!(bound8 < bound4 / 15.0);
    let ulp_margin8 = 4.0 * f32::EPSILON * 14.75;
    for (i, (&orig, &rec)) in kv.iter().zip(rec8.iter()).enumerate() {
        let err = abs_f32(orig - rec);
        assert!(
            err <= bound8 + ulp_margin8,
            "INT8 error {err} exceeded bound {bound8} at idx {i}"
        );
        assert_eq!(q8.get(i).unwrap().to_bits(), rec.to_bits());
    }
}

#[test]
fn cold_tier_store_roundtrip_accounting_and_dualcache_ff_adapter() {
    // 1. Direct ColdTierStore byte accounting & overwrite/remove/promote checks
    let mut kv_store: ColdTierStore<KvBlockKey, KvInt4PageData> = ColdTierStore::new();
    assert!(kv_store.is_empty());

    let k1 = KvBlockKey::new(0x1111, 0, 0);
    let k2 = KvBlockKey::new(0x2222, 1, 3);
    let p1 = KvInt4PageData((0..256).map(|i| (i as f32 - 128.0) * 0.125).collect());
    let p2 = KvInt4PageData((0..512).map(|i| ((i % 32) as f32) * 0.5 - 8.0).collect());

    assert!(kv_store.demote(k1, &p1).is_none());
    assert!(kv_store.demote(k2, &p2).is_none());
    assert_eq!(kv_store.len(), 2);

    let s1 = kv_store.stats();
    assert_eq!(s1.pages, 2);
    assert_eq!(s1.raw_bytes, (256 + 512) * 4);
    assert!(s1.compressed_bytes < s1.raw_bytes / 4);
    assert!(s1.compression_ratio() > 4.0);
    assert_eq!(s1.bytes_saved(), s1.raw_bytes - s1.compressed_bytes);
    assert_eq!(s1.demotions, 2);

    // Overwrite k1 with a smaller page and verify exact byte accounting update.
    let p1_small = KvInt4PageData(vec![1.0_f32; 64]);
    let old = kv_store.insert(k1, &p1_small).unwrap();
    assert_eq!(old.raw_bytes(), 256 * 4);
    let s2 = kv_store.stats();
    assert_eq!(s2.pages, 2);
    assert_eq!(s2.raw_bytes, (64 + 512) * 4);
    assert_eq!(s2.demotions, 3);

    // Miss & hit accounting
    let missing = KvBlockKey::new(0x9999, 9, 9);
    assert!(kv_store.get(&missing).is_none());
    assert!(kv_store.get(&k2).is_some());
    let promoted = kv_store.promote(&k2).unwrap();
    assert_eq!(promoted.0.len(), 512);
    assert!(!kv_store.contains_key(&k2));

    let s3 = kv_store.stats();
    assert_eq!(s3.pages, 1);
    assert_eq!(s3.raw_bytes, 64 * 4);
    assert_eq!(s3.hits, 1);
    assert_eq!(s3.misses, 1);
    assert_eq!(s3.promotions, 1);

    // 2. End-to-end DualCacheFF <-> ColdTierStore victim demotion & promotion roundtrip
    let hot: DualCacheFF<u64, Vec<u64>, 1, 4, 16, 64, 4> = DualCacheFF::new();
    let handle = hot.register_thread();
    let mut cold: ColdTierStore<u64, Vec<u64>> = ColdTierStore::new();

    // Insert 4 pages into a 1-set 4-way DualCacheFF.
    let mut pages = Vec::new();
    for k in 0u64..4 {
        let page: Vec<u64> = (0..128).map(|i| (k * 10_000) + i * 3).collect();
        hot.insert(k, page.clone(), &handle);
        pages.push(page);
    }

    // Demote victim key 0 & 1 from DualCacheFF to ColdTierStore before admitting keys 4 & 5.
    for victim_key in [0u64, 1u64] {
        let victim_val = hot.get_consistent(&victim_key, &handle).unwrap();
        assert!(cold.demote(victim_key, &victim_val).is_none());
        assert!(hot.remove(&victim_key, &handle));
    }
    assert_eq!(hot.get_consistent(&0, &handle), None);
    assert_eq!(hot.get_consistent(&1, &handle), None);

    hot.insert(4, vec![999; 128], &handle);
    hot.insert(5, vec![888; 128], &handle);

    // Cold store holds compressed lossless pages with strong compression ratio.
    let cold_stats = cold.stats();
    assert_eq!(cold_stats.pages, 2);
    assert_eq!(cold_stats.raw_bytes, 2 * 128 * 8);
    assert!(cold_stats.compression_ratio() > 6.0);

    // On hot miss for key 0, promote back from ColdTierStore into DualCacheFF losslessly.
    assert!(hot.get(&0, &handle).is_none());
    let restored0 = cold.promote(&0).unwrap();
    assert_eq!(restored0, pages[0]);
    hot.insert(0, restored0, &handle);
    assert_eq!(hot.get(&0, &handle), Some(pages[0].clone()));

    // Lossless f64 ColdTierStore roundtrip including -0.0 and signaling NaN
    let mut float_cold: ColdTierStore<u64, Vec<f64>> = ColdTierStore::new();
    let f64_vec = vec![
        f64::from_bits(0x8000_0000_0000_0000),
        f64::from_bits(0x7FF0_DEAD_BEEF_CAFE),
        core::f64::consts::LN_2,
    ];
    float_cold.insert(42, &f64_vec);
    let rec_f64 = float_cold.get(&42).unwrap();
    for (a, b) in f64_vec.iter().zip(rec_f64.iter()) {
        assert_eq!(a.to_bits(), b.to_bits());
    }

    // Raw ColdPage / KvInt8PageData roundtrip
    let mut mixed: ColdTierStore<u64, ColdPage> = ColdTierStore::new();
    mixed.insert_quantized_kv(7, &[1.0, -2.0, 3.0, -4.0], QuantBits::Int8);
    assert!(matches!(mixed.get_page(&7), Some(ColdPage::QuantizedKv(_))));
    let mut int8_store: ColdTierStore<u64, KvInt8PageData> = ColdTierStore::new();
    let int8_in = KvInt8PageData(vec![0.5, -1.5, 2.5, -3.5]);
    int8_store.insert(1, &int8_in);
    let int8_out = int8_store.get(&1).unwrap();
    assert_eq!(int8_out.0.len(), 4);

    cold.clear();
    assert!(cold.is_empty());
    assert_eq!(cold.stats().raw_bytes, 0);
    assert_eq!(cold.stats().compressed_bytes, 0);
    let _ = hot.reclaim();
}
