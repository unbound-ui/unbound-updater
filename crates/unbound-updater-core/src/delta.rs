use crate::error::{UpdateError, UpdateResult};

pub const DELTA_ALGORITHM_V1: &str = "pengj-delta-v1";

pub const DEFAULT_PATCH_THRESHOLD: f64 = 0.70;

pub const DEFAULT_MAX_OUTPUT_BYTES: usize = 512 * 1024 * 1024;

pub const MAX_INITIAL_OUTPUT_PREALLOC_BYTES: usize = 1024 * 1024;

pub const DEFAULT_MAX_DELTA_OPS: usize = 1_000_000;

const DELTA_MAGIC: &[u8; 8] = b"PJDELTA1";
const DELTA_HEADER_LEN: usize = 25;
const LZ_MAGIC: &[u8; 5] = b"PJLZ1";
const LZ_HEADER_LEN: usize = 13;

const ENCODING_RAW: u8 = 0;
const ENCODING_LZ: u8 = 1;

const OP_COPY: u8 = 0x01;
const OP_INSERT: u8 = 0x02;
const OP_DIFF: u8 = 0x03;

const ANCHOR_LEN: usize = 8;
const MIN_COPY_LEN: usize = 16;
const BUCKET_SLOTS: usize = 4;

pub fn generate_delta(old: &[u8], new: &[u8]) -> UpdateResult<Vec<u8>> {
    let ops = encode_delta_ops(old, new);
    let compressed = lz_encode(&ops);
    let (encoding, payload) = if compressed.len() < ops.len() {
        (ENCODING_LZ, compressed.as_slice())
    } else {
        (ENCODING_RAW, ops.as_slice())
    };

    let mut patch = Vec::with_capacity(DELTA_HEADER_LEN + payload.len());
    patch.extend_from_slice(DELTA_MAGIC);
    patch.extend_from_slice(&(old.len() as u64).to_le_bytes());
    patch.extend_from_slice(&(new.len() as u64).to_le_bytes());
    patch.push(encoding);
    patch.extend_from_slice(payload);
    Ok(patch)
}

pub fn generate_delta_with_threshold(
    old: &[u8],
    new: &[u8],
    reference_size: u64,
    threshold: f64,
) -> UpdateResult<Option<Vec<u8>>> {
    if !threshold.is_finite() || threshold <= 0.0 || threshold > 1.0 {
        return Err(UpdateError::Delta(format!(
            "patch threshold must be within (0.0, 1.0], got {threshold}"
        )));
    }
    let patch = generate_delta(old, new)?;
    if reference_size == 0 {
        return Ok(None);
    }
    let max_bytes = ((reference_size as f64) * threshold).floor() as u64;
    if (patch.len() as u64) > max_bytes {
        Ok(None)
    } else {
        Ok(Some(patch))
    }
}

pub fn apply_delta(old: &[u8], patch: &[u8]) -> UpdateResult<Vec<u8>> {
    apply_delta_with_limit(old, patch, DEFAULT_MAX_OUTPUT_BYTES)
}

pub fn apply_delta_with_limit(
    old: &[u8],
    patch: &[u8],
    max_output_bytes: usize,
) -> UpdateResult<Vec<u8>> {
    if patch.len() < DELTA_HEADER_LEN {
        return Err(UpdateError::Delta(String::from(
            "delta patch is shorter than header",
        )));
    }
    if &patch[0..8] != DELTA_MAGIC {
        return Err(UpdateError::Delta(String::from(
            "invalid delta patch magic header",
        )));
    }

    let expected_old_len = u64::from_le_bytes(patch[8..16].try_into().unwrap_or([0; 8]));
    let target_len_u64 = u64::from_le_bytes(patch[16..24].try_into().unwrap_or([0; 8]));
    if expected_old_len != old.len() as u64 {
        return Err(UpdateError::Delta(format!(
            "baseline size mismatch: patch expects {expected_old_len} bytes, got {}",
            old.len()
        )));
    }

    let target_len = usize::try_from(target_len_u64).map_err(|_| {
        UpdateError::Delta(format!(
            "delta target size {target_len_u64} exceeds platform address space"
        ))
    })?;
    if target_len > max_output_bytes {
        return Err(UpdateError::Delta(format!(
            "delta target size {target_len} exceeds safety limit {max_output_bytes}"
        )));
    }

    let encoding = patch[24];
    let payload = &patch[DELTA_HEADER_LEN..];
    let max_ops_bytes = target_len
        .saturating_mul(3)
        .saturating_add(65_536)
        .min(max_output_bytes.saturating_mul(3).saturating_add(65_536));

    let owned_ops;
    let ops: &[u8] = match encoding {
        ENCODING_RAW => {
            if payload.len() > max_ops_bytes {
                return Err(UpdateError::Delta(String::from(
                    "delta op stream exceeds safety limit",
                )));
            }
            payload
        }
        ENCODING_LZ => {
            owned_ops = lz_decode(payload, max_ops_bytes)?;
            owned_ops.as_slice()
        }
        other => {
            return Err(UpdateError::Delta(format!(
                "unsupported delta encoding flag {other}"
            )));
        }
    };

    let initial_cap = if ops.is_empty() {
        0
    } else {
        target_len.min(MAX_INITIAL_OUTPUT_PREALLOC_BYTES)
    };
    let mut out = Vec::with_capacity(initial_cap);
    let mut cursor = 0usize;
    let mut op_count = 0usize;
    while cursor < ops.len() {
        op_count += 1;
        if op_count > DEFAULT_MAX_DELTA_OPS {
            return Err(UpdateError::Delta(format!(
                "delta op count exceeds safety limit {DEFAULT_MAX_DELTA_OPS}"
            )));
        }
        let op = ops[cursor];
        cursor += 1;
        match op {
            OP_COPY => {
                let offset = read_varint_usize(ops, &mut cursor)?;
                let len = read_varint_usize(ops, &mut cursor)?;
                let end = offset
                    .checked_add(len)
                    .ok_or_else(|| UpdateError::Delta(String::from("copy offset overflow")))?;
                if end > old.len() {
                    return Err(UpdateError::Delta(format!(
                        "copy range {offset}..{end} out of baseline bounds {}",
                        old.len()
                    )));
                }
                let next_out = out
                    .len()
                    .checked_add(len)
                    .ok_or_else(|| UpdateError::Delta(String::from("output length overflow")))?;
                if next_out > target_len {
                    return Err(UpdateError::Delta(String::from(
                        "copy operation exceeds declared target size",
                    )));
                }
                out.extend_from_slice(&old[offset..end]);
            }
            OP_INSERT => {
                let len = read_varint_usize(ops, &mut cursor)?;
                let end = cursor
                    .checked_add(len)
                    .ok_or_else(|| UpdateError::Delta(String::from("insert length overflow")))?;
                if end > ops.len() {
                    return Err(UpdateError::Delta(String::from(
                        "truncated literal bytes in insert operation",
                    )));
                }
                let next_out = out
                    .len()
                    .checked_add(len)
                    .ok_or_else(|| UpdateError::Delta(String::from("output length overflow")))?;
                if next_out > target_len {
                    return Err(UpdateError::Delta(String::from(
                        "insert operation exceeds declared target size",
                    )));
                }
                out.extend_from_slice(&ops[cursor..end]);
                cursor = end;
            }
            OP_DIFF => {
                let offset = read_varint_usize(ops, &mut cursor)?;
                let len = read_varint_usize(ops, &mut cursor)?;
                let old_end = offset
                    .checked_add(len)
                    .ok_or_else(|| UpdateError::Delta(String::from("diff offset overflow")))?;
                if old_end > old.len() {
                    return Err(UpdateError::Delta(format!(
                        "diff range {offset}..{old_end} out of baseline bounds {}",
                        old.len()
                    )));
                }
                let diff_end = cursor
                    .checked_add(len)
                    .ok_or_else(|| UpdateError::Delta(String::from("diff length overflow")))?;
                if diff_end > ops.len() {
                    return Err(UpdateError::Delta(String::from(
                        "truncated diff bytes in diff operation",
                    )));
                }
                let next_out = out
                    .len()
                    .checked_add(len)
                    .ok_or_else(|| UpdateError::Delta(String::from("output length overflow")))?;
                if next_out > target_len {
                    return Err(UpdateError::Delta(String::from(
                        "diff operation exceeds declared target size",
                    )));
                }
                let base_slice = &old[offset..old_end];
                let diff_slice = &ops[cursor..diff_end];
                out.reserve(len);
                for (&b, &d) in base_slice.iter().zip(diff_slice.iter()) {
                    out.push(b.wrapping_add(d));
                }
                cursor = diff_end;
            }
            other => {
                return Err(UpdateError::Delta(format!(
                    "unknown delta opcode 0x{other:02x}"
                )));
            }
        }
    }

    if out.len() != target_len {
        return Err(UpdateError::Delta(format!(
            "reconstructed size {} does not match header target size {target_len}",
            out.len()
        )));
    }
    Ok(out)
}

#[must_use]
pub fn compress_bytes(input: &[u8]) -> Vec<u8> {
    let encoded = lz_encode(input);
    let mut out = Vec::with_capacity(LZ_HEADER_LEN + encoded.len());
    out.extend_from_slice(LZ_MAGIC);
    out.extend_from_slice(&(input.len() as u64).to_le_bytes());
    out.extend_from_slice(&encoded);
    out
}

pub fn decompress_bytes(input: &[u8], max_output_bytes: usize) -> UpdateResult<Vec<u8>> {
    if input.len() < LZ_HEADER_LEN || &input[0..5] != LZ_MAGIC {
        return Err(UpdateError::Delta(String::from(
            "invalid compressed payload magic header",
        )));
    }
    let expected_len_u64 = u64::from_le_bytes(input[5..13].try_into().unwrap_or([0; 8]));
    let expected_len = usize::try_from(expected_len_u64).map_err(|_| {
        UpdateError::Delta(format!(
            "compressed payload declared size {expected_len_u64} exceeds address space"
        ))
    })?;
    if expected_len > max_output_bytes {
        return Err(UpdateError::Delta(format!(
            "compressed payload size {expected_len} exceeds safety limit {max_output_bytes}"
        )));
    }
    let payload = &input[LZ_HEADER_LEN..];
    let max_possible_len = (payload.len() / 2).saturating_mul(67);
    if expected_len > max_possible_len {
        return Err(UpdateError::Delta(format!(
            "compressed payload declared size {expected_len} exceeds maximum possible expansion {max_possible_len}"
        )));
    }
    let decoded = lz_decode(payload, expected_len)?;
    if decoded.len() != expected_len {
        return Err(UpdateError::Delta(format!(
            "decompressed size {} does not match header size {expected_len}",
            decoded.len()
        )));
    }
    Ok(decoded)
}

fn encode_delta_ops(old: &[u8], new: &[u8]) -> Vec<u8> {
    let mut ops = Vec::new();
    if new.is_empty() {
        return ops;
    }
    if old.len() < ANCHOR_LEN || new.len() < ANCHOR_LEN {
        emit_gap(&mut ops, old, new, 0, new.len(), None);
        return ops;
    }

    let table_bits: u32 = if old.len() < 65_536 { 12 } else { 16 };
    let table_size = 1usize << table_bits;
    let table_mask = table_size - 1;
    let mut buckets = vec![[u32::MAX; BUCKET_SLOTS]; table_size];
    let index_step = (old.len() / 2_000_000).max(1);

    let mut idx = 0usize;
    let max_old_anchor = old.len() - ANCHOR_LEN;
    while idx <= max_old_anchor {
        if let Ok(pos_u32) = u32::try_from(idx) {
            let h = hash_anchor(&old[idx..idx + ANCHOR_LEN]) & table_mask;
            let slot = &mut buckets[h];
            slot.rotate_right(1);
            slot[0] = pos_u32;
        }
        idx += index_step;
    }

    let mut pos = 0usize;
    let mut last_emitted = 0usize;
    let mut prev_old_end: Option<usize> = None;

    while pos + ANCHOR_LEN <= new.len() {
        let h = hash_anchor(&new[pos..pos + ANCHOR_LEN]) & table_mask;
        let candidates = buckets[h];

        let mut best_new_start = 0usize;
        let mut best_old_start = 0usize;
        let mut best_len = 0usize;

        for &cand_u32 in &candidates {
            if cand_u32 == u32::MAX {
                break;
            }
            let cand = cand_u32 as usize;
            if old[cand..cand + ANCHOR_LEN] != new[pos..pos + ANCHOR_LEN] {
                continue;
            }

            let mut back = 0usize;
            while pos - back > last_emitted
                && cand - back > 0
                && old[cand - back - 1] == new[pos - back - 1]
            {
                back += 1;
            }
            let new_start = pos - back;
            let old_start = cand - back;

            let mut fwd = ANCHOR_LEN;
            while pos + fwd < new.len()
                && cand + fwd < old.len()
                && old[cand + fwd] == new[pos + fwd]
            {
                fwd += 1;
            }
            let total_len = back + fwd;
            if total_len > best_len {
                best_len = total_len;
                best_new_start = new_start;
                best_old_start = old_start;
            }
        }

        if best_len >= MIN_COPY_LEN {
            if best_new_start > last_emitted {
                emit_gap(
                    &mut ops,
                    old,
                    new,
                    last_emitted,
                    best_new_start,
                    prev_old_end,
                );
            }
            ops.push(OP_COPY);
            write_varint_usize(&mut ops, best_old_start);
            write_varint_usize(&mut ops, best_len);

            last_emitted = best_new_start + best_len;
            pos = last_emitted;
            prev_old_end = Some(best_old_start + best_len);
        } else {
            pos += 1;
        }
    }

    if last_emitted < new.len() {
        emit_gap(&mut ops, old, new, last_emitted, new.len(), prev_old_end);
    }

    ops
}

fn emit_gap(
    ops: &mut Vec<u8>,
    old: &[u8],
    new: &[u8],
    start: usize,
    end: usize,
    hint_old_offset: Option<usize>,
) {
    let gap = &new[start..end];
    if gap.is_empty() {
        return;
    }

    if let Some(old_off) = hint_old_offset
        && let Some(old_end) = old_off.checked_add(gap.len())
        && old_end <= old.len()
    {
        let base = &old[old_off..old_end];
        let equal_bytes = base
            .iter()
            .zip(gap.iter())
            .filter(|&(&a, &b)| a == b)
            .count();
        if equal_bytes * 2 >= gap.len() {
            ops.push(OP_DIFF);
            write_varint_usize(ops, old_off);
            write_varint_usize(ops, gap.len());
            for (&b, &n) in base.iter().zip(gap.iter()) {
                ops.push(n.wrapping_sub(b));
            }
            return;
        }
    }

    ops.push(OP_INSERT);
    write_varint_usize(ops, gap.len());
    ops.extend_from_slice(gap);
}

#[inline]
fn hash_anchor(slice: &[u8]) -> usize {
    let v = u64::from_le_bytes(slice[0..8].try_into().unwrap_or([0; 8]));
    (v.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 48) as usize
}

fn write_varint_usize(out: &mut Vec<u8>, mut value: usize) {
    while value >= 0x80 {
        out.push(((value as u8) & 0x7F) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

fn read_varint_usize(data: &[u8], cursor: &mut usize) -> UpdateResult<usize> {
    let mut result = 0usize;
    let mut shift = 0u32;
    loop {
        let Some(&byte) = data.get(*cursor) else {
            return Err(UpdateError::Delta(String::from(
                "truncated varint in delta",
            )));
        };
        *cursor += 1;
        let low = usize::from(byte & 0x7F);
        let shifted = low
            .checked_shl(shift)
            .ok_or_else(|| UpdateError::Delta(String::from("varint overflow in delta")))?;
        result |= shifted;
        if (byte & 0x80) == 0 {
            return Ok(result);
        }
        shift += 7;
        if shift >= usize::BITS {
            return Err(UpdateError::Delta(String::from(
                "varint exceeds usize bit width",
            )));
        }
    }
}

fn lz_encode(input: &[u8]) -> Vec<u8> {
    const MAX_LIT: usize = 128;
    const MIN_MATCH: usize = 4;
    const MAX_MATCH: usize = 67;
    const MAX_DIST: usize = 65_536;
    const HASH_SIZE: usize = 1 << 14;
    const HASH_MASK: usize = HASH_SIZE - 1;

    let mut out = Vec::with_capacity(input.len() / 2 + 16);
    if input.is_empty() {
        return out;
    }

    let mut head = vec![u32::MAX; HASH_SIZE];
    let mut literals: Vec<u8> = Vec::with_capacity(MAX_LIT);
    let mut pos = 0usize;

    let flush_literals = |lits: &mut Vec<u8>, dst: &mut Vec<u8>| {
        let mut i = 0;
        while i < lits.len() {
            let chunk = (lits.len() - i).min(MAX_LIT);
            dst.push((chunk - 1) as u8);
            dst.extend_from_slice(&lits[i..i + chunk]);
            i += chunk;
        }
        lits.clear();
    };

    while pos < input.len() {
        let byte = input[pos];
        let mut rle_len = 1usize;
        while pos + rle_len < input.len() && rle_len < MAX_MATCH && input[pos + rle_len] == byte {
            rle_len += 1;
        }
        if rle_len >= MIN_MATCH {
            flush_literals(&mut literals, &mut out);
            out.push(0x80 + (rle_len - MIN_MATCH) as u8);
            out.push(byte);
            if pos + 4 <= input.len() {
                let h = hash4(&input[pos..pos + 4]) & HASH_MASK;
                head[h] = pos as u32;
            }
            pos += rle_len;
            continue;
        }

        if pos + MIN_MATCH <= input.len() {
            let h = hash4(&input[pos..pos + 4]) & HASH_MASK;
            let prev = head[h];
            head[h] = pos as u32;
            if prev != u32::MAX {
                let cand = prev as usize;
                let dist = pos - cand;
                if (1..=MAX_DIST).contains(&dist) && input[cand..cand + 4] == input[pos..pos + 4] {
                    let mut mlen = 4usize;
                    while pos + mlen < input.len()
                        && mlen < MAX_MATCH
                        && input[cand + mlen] == input[pos + mlen]
                    {
                        mlen += 1;
                    }
                    flush_literals(&mut literals, &mut out);
                    out.push(0xC0 + (mlen - MIN_MATCH) as u8);
                    out.extend_from_slice(&((dist - 1) as u16).to_le_bytes());
                    pos += mlen;
                    continue;
                }
            }
        }

        literals.push(byte);
        if literals.len() == MAX_LIT {
            flush_literals(&mut literals, &mut out);
        }
        pos += 1;
    }

    flush_literals(&mut literals, &mut out);
    out
}

fn lz_decode(input: &[u8], max_output_bytes: usize) -> UpdateResult<Vec<u8>> {
    let initial_cap = input
        .len()
        .min(max_output_bytes)
        .min(MAX_INITIAL_OUTPUT_PREALLOC_BYTES);
    let mut out = Vec::with_capacity(initial_cap);
    let mut cursor = 0usize;

    while cursor < input.len() {
        let tag = input[cursor];
        cursor += 1;
        if tag < 0x80 {
            let len = usize::from(tag) + 1;
            let end = cursor
                .checked_add(len)
                .ok_or_else(|| UpdateError::Delta(String::from("lz literal length overflow")))?;
            if end > input.len() {
                return Err(UpdateError::Delta(String::from(
                    "truncated literal run in compressed stream",
                )));
            }
            if out.len().saturating_add(len) > max_output_bytes {
                return Err(UpdateError::Delta(String::from(
                    "decompressed stream exceeds safety limit",
                )));
            }
            out.extend_from_slice(&input[cursor..end]);
            cursor = end;
        } else if tag < 0xC0 {
            let len = usize::from(tag - 0x80) + 4;
            let Some(&val) = input.get(cursor) else {
                return Err(UpdateError::Delta(String::from(
                    "truncated RLE byte in compressed stream",
                )));
            };
            cursor += 1;
            if out.len().saturating_add(len) > max_output_bytes {
                return Err(UpdateError::Delta(String::from(
                    "decompressed stream exceeds safety limit",
                )));
            }
            out.resize(out.len() + len, val);
        } else {
            let len = usize::from(tag - 0xC0) + 4;
            if cursor + 2 > input.len() {
                return Err(UpdateError::Delta(String::from(
                    "truncated LZ distance in compressed stream",
                )));
            }
            let dist = usize::from(u16::from_le_bytes([input[cursor], input[cursor + 1]])) + 1;
            cursor += 2;
            if dist > out.len() {
                return Err(UpdateError::Delta(String::from(
                    "invalid LZ backreference distance",
                )));
            }
            if out.len().saturating_add(len) > max_output_bytes {
                return Err(UpdateError::Delta(String::from(
                    "decompressed stream exceeds safety limit",
                )));
            }
            let start = out.len() - dist;
            if dist >= len {
                out.extend_from_within(start..start + len);
            } else {
                for i in 0..len {
                    let b = out[start + i];
                    out.push(b);
                }
            }
        }
    }

    Ok(out)
}

#[inline]
fn hash4(slice: &[u8]) -> usize {
    let v = u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]);
    (v.wrapping_mul(0x9E37_79B1) >> 18) as usize
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delta_roundtrips_shifted_and_patched_binary_with_high_compression() {
        let mut old = Vec::with_capacity(65_536);
        let mut state = 0x1234_5678_9ABC_DEF0u64;
        for _ in 0..65_536 {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
            old.push((state >> 32) as u8);
        }

        let mut new = Vec::with_capacity(old.len() + 256);
        new.extend_from_slice(&old[..20_000]);
        new.extend_from_slice(&[0x90; 256]);
        new.extend_from_slice(&old[20_000..]);
        for k in 0..12 {
            let pos = 5_000 + k * 4_000;
            new[pos] = new[pos].wrapping_add(1);
            new[pos + 1] = new[pos + 1].wrapping_add(3);
        }

        let patch = generate_delta(&old, &new).expect("generate delta");
        assert!(
            patch.len() < new.len() / 10,
            "expected compact patch (<10%), got {} vs {}",
            patch.len(),
            new.len()
        );

        let restored = apply_delta(&old, &patch).expect("apply delta");
        assert_eq!(restored, new);
    }

    #[test]
    fn threshold_omits_low_benefit_delta_on_unrelated_random_data() {
        let mut old = Vec::with_capacity(8192);
        let mut new = Vec::with_capacity(8192);
        let mut s1 = 0xCAFE_BABE_1234_5678u64;
        let mut s2 = 0xDEAD_BEEF_8765_4321u64;
        for _ in 0..8192 {
            s1 = s1.wrapping_mul(6364136223846793005).wrapping_add(1);
            s2 = s2.wrapping_mul(6364136223846793005).wrapping_add(3);
            old.push((s1 >> 32) as u8);
            new.push((s2 >> 32) as u8);
        }

        let maybe_patch =
            generate_delta_with_threshold(&old, &new, new.len() as u64, DEFAULT_PATCH_THRESHOLD)
                .expect("threshold check");
        assert!(maybe_patch.is_none());
    }

    #[test]
    fn apply_delta_enforces_oom_limit_and_rejects_corrupted_header() {
        let old = b"hello world 0123456789abcdef";
        let new = b"hello world 0123456789ABCDEF!";
        let patch = generate_delta(old, new).expect("generate delta");

        let err = apply_delta_with_limit(old, &patch, 8).expect_err("must enforce OOM limit");
        assert!(matches!(err, UpdateError::Delta(_)));

        let mut bad = patch.clone();
        bad[0] ^= 0xFF;
        assert!(matches!(apply_delta(old, &bad), Err(UpdateError::Delta(_))));

        assert!(matches!(
            apply_delta(&old[..5], &patch),
            Err(UpdateError::Delta(_))
        ));
    }

    #[test]
    fn compress_and_decompress_bytes_roundtrip() {
        let mut data = Vec::new();
        for _ in 0..200 {
            data.extend_from_slice(b"pengj-updater-lz-pattern-0123456789");
        }
        let compressed = compress_bytes(&data);
        assert!(compressed.len() < data.len() / 5);
        let restored = decompress_bytes(&compressed, DEFAULT_MAX_OUTPUT_BYTES).expect("decompress");
        assert_eq!(restored, data);

        let empty_compressed = compress_bytes(&[]);
        assert_eq!(
            decompress_bytes(&empty_compressed, DEFAULT_MAX_OUTPUT_BYTES)
                .expect("decompress empty"),
            Vec::<u8>::new()
        );
    }

    #[test]
    fn decompress_bytes_rejects_corrupted_magic_truncated_streams_and_out_of_bounds() {
        assert!(matches!(
            decompress_bytes(b"short", DEFAULT_MAX_OUTPUT_BYTES),
            Err(UpdateError::Delta(_))
        ));
        let mut bad_magic = compress_bytes(b"hello world hello world");
        bad_magic[0] = b'X';
        assert!(matches!(
            decompress_bytes(&bad_magic, DEFAULT_MAX_OUTPUT_BYTES),
            Err(UpdateError::Delta(_))
        ));

        let valid = compress_bytes(b"0123456789abcdef0123456789abcdef");
        assert!(matches!(
            decompress_bytes(&valid, 8),
            Err(UpdateError::Delta(_))
        ));

        let truncated = &valid[..valid.len() - 2];
        assert!(matches!(
            decompress_bytes(truncated, DEFAULT_MAX_OUTPUT_BYTES),
            Err(UpdateError::Delta(_))
        ));

        let mut trunc_lit = Vec::new();
        trunc_lit.extend_from_slice(LZ_MAGIC);
        trunc_lit.extend_from_slice(&10u64.to_le_bytes());
        trunc_lit.push(0x09);
        trunc_lit.extend_from_slice(b"ab");
        assert!(matches!(
            decompress_bytes(&trunc_lit, DEFAULT_MAX_OUTPUT_BYTES),
            Err(UpdateError::Delta(_))
        ));

        let mut trunc_rle = Vec::new();
        trunc_rle.extend_from_slice(LZ_MAGIC);
        trunc_rle.extend_from_slice(&4u64.to_le_bytes());
        trunc_rle.push(0x80);
        assert!(matches!(
            decompress_bytes(&trunc_rle, DEFAULT_MAX_OUTPUT_BYTES),
            Err(UpdateError::Delta(_))
        ));

        let mut trunc_dist = Vec::new();
        trunc_dist.extend_from_slice(LZ_MAGIC);
        trunc_dist.extend_from_slice(&8u64.to_le_bytes());
        trunc_dist.push(0x03);
        trunc_dist.extend_from_slice(b"abcd");
        trunc_dist.push(0xC0);
        trunc_dist.push(0x00);
        assert!(matches!(
            decompress_bytes(&trunc_dist, DEFAULT_MAX_OUTPUT_BYTES),
            Err(UpdateError::Delta(_))
        ));

        let mut oob_dist = Vec::new();
        oob_dist.extend_from_slice(LZ_MAGIC);
        oob_dist.extend_from_slice(&8u64.to_le_bytes());
        oob_dist.push(0x03);
        oob_dist.extend_from_slice(b"abcd");
        oob_dist.push(0xC0);
        oob_dist.extend_from_slice(&99u16.to_le_bytes());
        assert!(matches!(
            decompress_bytes(&oob_dist, DEFAULT_MAX_OUTPUT_BYTES),
            Err(UpdateError::Delta(_))
        ));
    }

    #[test]
    fn apply_delta_with_limit_caps_prealloc_on_malicious_huge_header() {
        let huge_target = 64u64 * 1024 * 1024 * 1024;

        let mut empty_ops_patch = Vec::with_capacity(DELTA_HEADER_LEN);
        empty_ops_patch.extend_from_slice(DELTA_MAGIC);
        empty_ops_patch.extend_from_slice(&0u64.to_le_bytes());
        empty_ops_patch.extend_from_slice(&huge_target.to_le_bytes());
        empty_ops_patch.push(ENCODING_RAW);
        let err = apply_delta_with_limit(&[], &empty_ops_patch, usize::MAX)
            .expect_err("must reject empty ops with huge declared target size");
        assert!(matches!(err, UpdateError::Delta(_)));

        let mut bad_op_patch = empty_ops_patch;
        bad_op_patch.push(0xFF);
        let err = apply_delta_with_limit(&[], &bad_op_patch, usize::MAX)
            .expect_err("must reject invalid opcode with huge declared target size");
        assert!(matches!(err, UpdateError::Delta(_)));
    }

    #[test]
    fn decompress_bytes_caps_prealloc_and_rejects_impossible_header_size() {
        let huge_len = 64u64 * 1024 * 1024 * 1024;

        let mut huge_header = Vec::with_capacity(LZ_HEADER_LEN + 5);
        huge_header.extend_from_slice(LZ_MAGIC);
        huge_header.extend_from_slice(&huge_len.to_le_bytes());
        huge_header.push(0x03);
        huge_header.extend_from_slice(b"abcd");
        let err = decompress_bytes(&huge_header, usize::MAX)
            .expect_err("must reject impossible declared decompressed length");
        assert!(matches!(err, UpdateError::Delta(_)));

        let payload_len = MAX_INITIAL_OUTPUT_PREALLOC_BYTES + 1024;
        let mut oversized_corrupt = Vec::with_capacity(LZ_HEADER_LEN + payload_len);
        oversized_corrupt.extend_from_slice(LZ_MAGIC);
        oversized_corrupt.extend_from_slice(&(payload_len as u64).to_le_bytes());
        oversized_corrupt.push(0xC0);
        oversized_corrupt.extend_from_slice(&0u16.to_le_bytes());
        oversized_corrupt.resize(LZ_HEADER_LEN + payload_len, 0x00);
        let err = decompress_bytes(&oversized_corrupt, DEFAULT_MAX_OUTPUT_BYTES)
            .expect_err("must reject oversized corrupt payload without excessive prealloc");
        assert!(matches!(err, UpdateError::Delta(_)));
    }

    #[test]
    fn apply_delta_with_limit_enforces_max_delta_ops_limit() {
        let old = b"A";
        let op_count = DEFAULT_MAX_DELTA_OPS + 1;
        let mut raw_ops = Vec::with_capacity(op_count * 3);
        for _ in 0..op_count {
            raw_ops.push(OP_COPY);
            raw_ops.push(0);
            raw_ops.push(1);
        }
        let mut patch = Vec::with_capacity(DELTA_HEADER_LEN + raw_ops.len());
        patch.extend_from_slice(DELTA_MAGIC);
        patch.extend_from_slice(&(old.len() as u64).to_le_bytes());
        patch.extend_from_slice(&(op_count as u64).to_le_bytes());
        patch.push(ENCODING_RAW);
        patch.extend_from_slice(&raw_ops);

        let err = apply_delta_with_limit(old, &patch, DEFAULT_MAX_OUTPUT_BYTES)
            .expect_err("must reject delta exceeding max op count");
        assert!(
            matches!(&err, UpdateError::Delta(msg) if msg.contains("delta op count exceeds safety limit")),
            "unexpected error: {err:?}"
        );

        let mut zero_ops = Vec::with_capacity(op_count * 2);
        for _ in 0..op_count {
            zero_ops.push(OP_INSERT);
            zero_ops.push(0);
        }
        let compressed_zero_ops = lz_encode(&zero_ops);
        let mut lz_patch = Vec::with_capacity(DELTA_HEADER_LEN + compressed_zero_ops.len());
        lz_patch.extend_from_slice(DELTA_MAGIC);
        lz_patch.extend_from_slice(&(old.len() as u64).to_le_bytes());
        lz_patch.extend_from_slice(&(op_count as u64).to_le_bytes());
        lz_patch.push(ENCODING_LZ);
        lz_patch.extend_from_slice(&compressed_zero_ops);

        let err = apply_delta_with_limit(old, &lz_patch, DEFAULT_MAX_OUTPUT_BYTES)
            .expect_err("must reject LZ-compressed zero-length op bomb");
        assert!(
            matches!(&err, UpdateError::Delta(msg) if msg.contains("delta op count exceeds safety limit")),
            "unexpected error: {err:?}"
        );
    }
}
