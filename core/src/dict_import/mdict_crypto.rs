//! MDict decryption and binary parsing helpers.

use super::*;

/// MDict's `_fast_decrypt` (the old Java `ByteUtils._fast_decrypt`).
pub(super) fn fast_decrypt(data: &[u8], key: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    let mut previous = 0x36u8;
    for (i, &byte) in data.iter().enumerate() {
        let swapped = byte.rotate_left(4);
        let k = key[i % key.len()];
        out.push(swapped ^ previous ^ (i as u8) ^ k);
        previous = byte;
    }
    out
}

/// Decrypt an `Encrypted="2"` key block info block. The first eight bytes
/// (compression type and checksum) stay readable; the payload is encrypted
/// with a key derived from bytes 4..8 and the MDict constant 0x3695.
pub(super) fn mdx_decrypt(comp: &[u8]) -> Result<Vec<u8>, String> {
    if comp.len() < 8 {
        return Err("MDX 加密块过短".to_string());
    }
    let mut material = Vec::with_capacity(8);
    material.extend_from_slice(&comp[4..8]);
    material.extend_from_slice(&0x3695u32.to_le_bytes());
    let key = ripemd128(&material);
    let mut out = Vec::with_capacity(comp.len());
    out.extend_from_slice(&comp[..8]);
    out.extend_from_slice(&fast_decrypt(&comp[8..], &key));
    Ok(out)
}

pub(super) fn ripemd128(message: &[u8]) -> [u8; 16] {
    const R: [usize; 64] = [
        0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 7, 4, 13, 1, 10, 6, 15, 3, 12, 0, 9,
        5, 2, 14, 11, 8, 3, 10, 14, 4, 9, 15, 8, 1, 2, 7, 0, 6, 13, 11, 5, 12, 1, 9, 11, 10, 0, 8,
        12, 4, 13, 3, 7, 15, 14, 5, 6, 2,
    ];
    const RR: [usize; 64] = [
        5, 14, 7, 0, 9, 2, 11, 4, 13, 6, 15, 8, 1, 10, 3, 12, 6, 11, 3, 7, 0, 13, 5, 10, 14, 15, 8,
        12, 4, 9, 1, 2, 15, 5, 1, 3, 7, 14, 6, 9, 11, 8, 12, 2, 10, 0, 4, 13, 8, 6, 4, 1, 3, 11,
        15, 0, 5, 12, 2, 13, 9, 7, 10, 14,
    ];
    const S: [u32; 64] = [
        11, 14, 15, 12, 5, 8, 7, 9, 11, 13, 14, 15, 6, 7, 9, 8, 7, 6, 8, 13, 11, 9, 7, 15, 7, 12,
        15, 9, 11, 7, 13, 12, 11, 13, 6, 7, 14, 9, 13, 15, 14, 8, 13, 6, 5, 12, 7, 5, 11, 12, 14,
        15, 14, 15, 9, 8, 9, 14, 5, 6, 8, 6, 5, 12,
    ];
    const SS: [u32; 64] = [
        8, 9, 9, 11, 13, 15, 15, 5, 7, 7, 8, 11, 14, 14, 12, 6, 9, 13, 15, 7, 12, 8, 9, 11, 7, 7,
        12, 7, 6, 15, 13, 11, 9, 7, 15, 11, 8, 6, 6, 14, 12, 13, 5, 14, 13, 13, 7, 5, 15, 5, 8, 11,
        14, 14, 6, 14, 6, 9, 12, 9, 12, 5, 15, 8,
    ];
    const K: [u32; 4] = [0x0000_0000, 0x5a82_7999, 0x6ed9_eba1, 0x8f1b_bcdc];
    const KK: [u32; 4] = [0x50a2_8be6, 0x5c4d_d124, 0x6d70_3ef3, 0x0000_0000];

    let mut msg = message.to_vec();
    let bit_len = (message.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_le_bytes());
    let mut h = [0x6745_2301u32, 0xefcd_ab89, 0x98ba_dcfe, 0x1032_5476];
    for chunk in msg.as_chunks::<64>().0 {
        let mut x = [0u32; 16];
        for (i, w) in x.iter_mut().enumerate() {
            *w = u32::from_le_bytes(chunk[i * 4..i * 4 + 4].try_into().unwrap());
        }
        let (mut a1, mut b1, mut c1, mut d1) = (h[0], h[1], h[2], h[3]);
        let (mut a2, mut b2, mut c2, mut d2) = (h[0], h[1], h[2], h[3]);
        for i in 0..64 {
            let j = i / 16;
            let f = match j {
                0 => b1 ^ c1 ^ d1,
                1 => (b1 & c1) | (!b1 & d1),
                2 => (b1 | !c1) ^ d1,
                _ => (b1 & d1) | (c1 & !d1),
            };
            let t = a1
                .wrapping_add(f)
                .wrapping_add(x[R[i]])
                .wrapping_add(K[j])
                .rotate_left(S[i]);
            a1 = d1;
            d1 = c1;
            c1 = b1;
            b1 = t;
            let f = match j {
                0 => (b2 & d2) | (c2 & !d2),
                1 => (b2 | !c2) ^ d2,
                2 => (b2 & c2) | (!b2 & d2),
                _ => b2 ^ c2 ^ d2,
            };
            let t = a2
                .wrapping_add(f)
                .wrapping_add(x[RR[i]])
                .wrapping_add(KK[j])
                .rotate_left(SS[i]);
            a2 = d2;
            d2 = c2;
            c2 = b2;
            b2 = t;
        }
        let t = h[1].wrapping_add(c1).wrapping_add(d2);
        h[1] = h[2].wrapping_add(d1).wrapping_add(a2);
        h[2] = h[3].wrapping_add(a1).wrapping_add(b2);
        h[3] = h[0].wrapping_add(b1).wrapping_add(c2);
        h[0] = t;
    }
    let mut out = [0u8; 16];
    for (i, v) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
    }
    out
}

// -------------------------------------------------------------- binary help

pub(super) fn be_u16(data: &[u8], pos: usize) -> Result<u16, String> {
    data.get(pos..pos + 2)
        .map(|b| u16::from_be_bytes([b[0], b[1]]))
        .ok_or_else(|| "MDX 数据意外结束".to_string())
}

pub(super) fn be_u32(data: &[u8], pos: usize) -> Result<u32, String> {
    data.get(pos..pos + 4)
        .map(|b| u32::from_be_bytes(b.try_into().unwrap()))
        .ok_or_else(|| "MDX 数据意外结束".to_string())
}

pub(super) fn be_u64(data: &[u8], pos: usize) -> Result<u64, String> {
    data.get(pos..pos + 8)
        .map(|b| u64::from_be_bytes(b.try_into().unwrap()))
        .ok_or_else(|| "MDX 数据意外结束".to_string())
}

pub(super) fn decompress_block(block: &[u8]) -> Result<Vec<u8>, String> {
    const MAX_BLOCK_BYTES: u64 = 64 * 1024 * 1024;
    if block.len() < 8 {
        return Err("MDX 压缩块过短".to_string());
    }
    let kind = u32::from_le_bytes(block[0..4].try_into().unwrap());
    let payload = &block[8..];
    match kind {
        0 => {
            if payload.len() as u64 > MAX_BLOCK_BYTES {
                return Err("MDX 数据块超过大小上限".to_string());
            }
            Ok(payload.to_vec())
        }
        2 => {
            let mut decoder = flate2::read::ZlibDecoder::new(payload);
            let mut out = Vec::new();
            std::io::Read::by_ref(&mut decoder)
                .take(MAX_BLOCK_BYTES + 1)
                .read_to_end(&mut out)
                .map_err(|e| format!("MDX 解压失败: {e}"))?;
            if out.len() as u64 > MAX_BLOCK_BYTES {
                return Err("MDX 解压块超过大小上限".to_string());
            }
            Ok(out)
        }
        1 => Err("这个 MDX 使用 LZO 压缩，暂不支持".to_string()),
        other => Err(format!("未知的 MDX 压缩方式 {other}")),
    }
}

pub(super) fn parse_header_attrs(header: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let mut rest = header;
    while let Some(eq) = rest.find("=\"") {
        let before = &rest[..eq];
        let key_start = before
            .rfind(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .map(|p| p + 1)
            .unwrap_or(0);
        let key = &before[key_start..];
        let after = &rest[eq + 2..];
        let Some(end) = after.find('"') else { break };
        if !key.is_empty() {
            map.insert(key.to_string(), after[..end].to_string());
        }
        rest = &after[end + 1..];
    }
    map
}
