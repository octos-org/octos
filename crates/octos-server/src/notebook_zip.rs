//! Bounded ZIP central-directory reader and pure-Rust RFC 1951 DEFLATE decompressor
//! for Office XML (`.docx`, `.pptx`, `.xlsx`) notebook source ingestion.

use std::collections::HashMap;

use octos_ui_protocol::RpcError;

pub(crate) const MAX_ZIP_ENTRIES: usize = 2_000;
pub(crate) const MAX_ZIP_TOTAL_OUT_BYTES: usize = 16 * 1024 * 1024;
pub(crate) const MAX_ZIP_ENTRY_OUT_BYTES: usize = 4 * 1024 * 1024;

fn read_u16_le(buf: &[u8], off: usize) -> Option<u16> {
    Some(u16::from_le_bytes(buf.get(off..off + 2)?.try_into().ok()?))
}

fn read_u32_le(buf: &[u8], off: usize) -> Option<u32> {
    Some(u32::from_le_bytes(buf.get(off..off + 4)?.try_into().ok()?))
}

/// Read XML entries from a ZIP archive with strict entry-count and decompression caps.
pub(crate) fn read_zip_entries(raw: &[u8]) -> Result<HashMap<String, Vec<u8>>, RpcError> {
    if raw.len() < 22 || !raw.starts_with(b"PK\x03\x04") {
        return Err(RpcError::invalid_params("invalid Office archive header"));
    }
    let search_start = raw.len().saturating_sub(65_557);
    let mut eocd_off = None;
    for i in (search_start..=raw.len() - 22).rev() {
        if raw[i..i + 4] == [0x50, 0x4B, 0x05, 0x06] {
            eocd_off = Some(i);
            break;
        }
    }
    let eocd = eocd_off.ok_or_else(|| RpcError::invalid_params("corrupt Office ZIP archive"))?;
    let entry_count = read_u16_le(raw, eocd + 10).unwrap_or(0) as usize;
    let cd_offset = read_u32_le(raw, eocd + 16).unwrap_or(0) as usize;
    if entry_count > MAX_ZIP_ENTRIES {
        return Err(RpcError::invalid_params(
            "Office archive exceeds entry limit",
        ));
    }

    let mut entries = HashMap::new();
    let mut total_out = 0usize;
    let mut pos = cd_offset;
    for _ in 0..entry_count {
        if pos + 46 > raw.len() || raw[pos..pos + 4] != [0x50, 0x4B, 0x01, 0x02] {
            break;
        }
        let method = read_u16_le(raw, pos + 10).unwrap_or(0);
        let comp_size = read_u32_le(raw, pos + 20).unwrap_or(0) as usize;
        let uncomp_size = read_u32_le(raw, pos + 24).unwrap_or(0) as usize;
        let name_len = read_u16_le(raw, pos + 28).unwrap_or(0) as usize;
        let extra_len = read_u16_le(raw, pos + 30).unwrap_or(0) as usize;
        let comment_len = read_u16_le(raw, pos + 32).unwrap_or(0) as usize;
        let lfh_offset = read_u32_le(raw, pos + 42).unwrap_or(0) as usize;
        let name_end = pos + 46 + name_len;
        if name_end > raw.len() {
            break;
        }
        let name = String::from_utf8_lossy(&raw[pos + 46..name_end]).to_string();
        pos = name_end + extra_len + comment_len;

        if !name.ends_with(".xml") || uncomp_size > MAX_ZIP_ENTRY_OUT_BYTES {
            continue;
        }
        if lfh_offset + 30 > raw.len()
            || raw[lfh_offset..lfh_offset + 4] != [0x50, 0x4B, 0x03, 0x04]
        {
            continue;
        }
        let l_name_len = read_u16_le(raw, lfh_offset + 26).unwrap_or(0) as usize;
        let l_extra_len = read_u16_le(raw, lfh_offset + 28).unwrap_or(0) as usize;
        let data_start = lfh_offset + 30 + l_name_len + l_extra_len;
        let Some(slice) = raw.get(data_start..data_start.saturating_add(comp_size)) else {
            continue;
        };
        let decoded = match method {
            0 => {
                if slice.len() > MAX_ZIP_ENTRY_OUT_BYTES {
                    return Err(RpcError::invalid_params(
                        "Office archive entry exceeds size limit",
                    ));
                }
                slice.to_vec()
            }
            8 => inflate_raw(slice, MAX_ZIP_ENTRY_OUT_BYTES)
                .map_err(|msg| RpcError::invalid_params(format!("invalid Office stream: {msg}")))?,
            _ => continue,
        };
        total_out = total_out.saturating_add(decoded.len());
        if total_out > MAX_ZIP_TOTAL_OUT_BYTES {
            return Err(RpcError::invalid_params(
                "Office archive exceeds size limit",
            ));
        }
        entries.insert(name, decoded);
    }
    Ok(entries)
}

struct BitReader<'a> {
    data: &'a [u8],
    byte_pos: usize,
    bit_buf: u32,
    bit_count: u8,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            byte_pos: 0,
            bit_buf: 0,
            bit_count: 0,
        }
    }

    fn read_bits(&mut self, n: u8) -> Result<u32, &'static str> {
        while self.bit_count < n {
            let b = *self.data.get(self.byte_pos).ok_or("unexpected EOF")?;
            self.byte_pos += 1;
            self.bit_buf |= u32::from(b) << self.bit_count;
            self.bit_count += 8;
        }
        let val = self.bit_buf & ((1u32 << n) - 1);
        self.bit_buf >>= n;
        self.bit_count -= n;
        Ok(val)
    }

    fn align_byte(&mut self) {
        let drop_bits = self.bit_count % 8;
        self.bit_buf >>= drop_bits;
        self.bit_count -= drop_bits;
    }

    fn read_aligned_u16(&mut self) -> Result<u16, &'static str> {
        let lo = self.read_bits(8)? as u16;
        let hi = self.read_bits(8)? as u16;
        Ok(lo | (hi << 8))
    }
}

struct Huffman {
    counts: [u16; 16],
    symbols: Vec<u16>,
}

impl Huffman {
    fn build(lengths: &[u8]) -> Result<Self, &'static str> {
        let mut counts = [0u16; 16];
        for &len in lengths {
            if len as usize >= 16 {
                return Err("huffman length overflow");
            }
            if len > 0 {
                counts[len as usize] += 1;
            }
        }
        let mut offsets = [0u16; 16];
        let mut total = 0u16;
        for bits in 1..16 {
            offsets[bits] = total;
            total += counts[bits];
        }
        let mut symbols = vec![0u16; total as usize];
        for (sym, &len) in lengths.iter().enumerate() {
            if len > 0 {
                let idx = offsets[len as usize] as usize;
                offsets[len as usize] += 1;
                symbols[idx] = sym as u16;
            }
        }
        Ok(Self { counts, symbols })
    }

    fn decode(&self, br: &mut BitReader<'_>) -> Result<u16, &'static str> {
        let mut code = 0i32;
        let mut first = 0i32;
        let mut index = 0i32;
        for len in 1..16 {
            code |= br.read_bits(1)? as i32;
            let count = i32::from(self.counts[len]);
            if code - count < first {
                return self
                    .symbols
                    .get((index + (code - first)) as usize)
                    .copied()
                    .ok_or("invalid huffman symbol");
            }
            index += count;
            first = (first + count) << 1;
            code <<= 1;
        }
        Err("invalid huffman code")
    }
}

/// Decompress a raw RFC 1951 DEFLATE stream (stored, fixed Huffman, or dynamic Huffman)
/// with a strict output-byte bound to stop zip bombs.
pub(crate) fn inflate_raw(input: &[u8], max_out: usize) -> Result<Vec<u8>, &'static str> {
    const LEN_BASE: [u16; 29] = [
        3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115,
        131, 163, 195, 227, 258,
    ];
    const LEN_EXTRA: [u8; 29] = [
        0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
    ];
    const DIST_BASE: [u16; 30] = [
        1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
        2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
    ];
    const DIST_EXTRA: [u8; 30] = [
        0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12,
        13, 13,
    ];
    const CL_ORDER: [usize; 19] = [
        16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
    ];

    let mut br = BitReader::new(input);
    let mut out = Vec::new();
    loop {
        let bfinal = br.read_bits(1)?;
        let btype = br.read_bits(2)?;
        match btype {
            0 => {
                br.align_byte();
                let len = br.read_aligned_u16()? as usize;
                let nlen = br.read_aligned_u16()?;
                if (len as u16) != !nlen {
                    return Err("stored block mismatch");
                }
                if out.len().saturating_add(len) > max_out {
                    return Err("output limit exceeded");
                }
                for _ in 0..len {
                    out.push(br.read_bits(8)? as u8);
                }
            }
            1 | 2 => {
                let (lit_tree, dist_tree) = if btype == 1 {
                    let mut ll = vec![8u8; 288];
                    for b in &mut ll[144..256] {
                        *b = 9;
                    }
                    for b in &mut ll[256..280] {
                        *b = 7;
                    }
                    (Huffman::build(&ll)?, Huffman::build(&[5u8; 32])?)
                } else {
                    let hlit = br.read_bits(5)? as usize + 257;
                    let hdist = br.read_bits(5)? as usize + 1;
                    let hclen = br.read_bits(4)? as usize + 4;
                    let mut cl = [0u8; 19];
                    for i in 0..hclen {
                        cl[CL_ORDER[i]] = br.read_bits(3)? as u8;
                    }
                    let cl_tree = Huffman::build(&cl)?;
                    let mut lengths = Vec::with_capacity(hlit + hdist);
                    while lengths.len() < hlit + hdist {
                        let sym = cl_tree.decode(&mut br)?;
                        match sym {
                            0..=15 => lengths.push(sym as u8),
                            16 => {
                                let prev = *lengths.last().ok_or("bad repeat")?;
                                let rep = br.read_bits(2)? as usize + 3;
                                lengths.extend(std::iter::repeat_n(prev, rep));
                            }
                            17 => {
                                let rep = br.read_bits(3)? as usize + 3;
                                lengths.extend(std::iter::repeat_n(0, rep));
                            }
                            18 => {
                                let rep = br.read_bits(7)? as usize + 11;
                                lengths.extend(std::iter::repeat_n(0, rep));
                            }
                            _ => return Err("bad code length sym"),
                        }
                    }
                    lengths.truncate(hlit + hdist);
                    (
                        Huffman::build(&lengths[..hlit])?,
                        Huffman::build(&lengths[hlit..])?,
                    )
                };
                loop {
                    let sym = lit_tree.decode(&mut br)?;
                    if sym < 256 {
                        if out.len() >= max_out {
                            return Err("output limit exceeded");
                        }
                        out.push(sym as u8);
                    } else if sym == 256 {
                        break;
                    } else {
                        let li = (sym - 257) as usize;
                        if li >= LEN_BASE.len() {
                            return Err("bad length code");
                        }
                        let length = LEN_BASE[li] as usize + br.read_bits(LEN_EXTRA[li])? as usize;
                        let di = dist_tree.decode(&mut br)? as usize;
                        if di >= DIST_BASE.len() {
                            return Err("bad dist code");
                        }
                        let dist = DIST_BASE[di] as usize + br.read_bits(DIST_EXTRA[di])? as usize;
                        if dist == 0 || dist > out.len() {
                            return Err("bad backreference");
                        }
                        if out.len().saturating_add(length) > max_out {
                            return Err("output limit exceeded");
                        }
                        for _ in 0..length {
                            let b = out[out.len() - dist];
                            out.push(b);
                        }
                    }
                }
            }
            _ => return Err("invalid deflate block type"),
        }
        if bfinal != 0 {
            break;
        }
    }
    Ok(out)
}

#[cfg(test)]
pub(crate) fn build_test_zip(files: &[(&str, u16, &[u8], usize)]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut cd = Vec::new();
    for &(name, method, payload, uncomp_len) in files {
        let lfh_off = out.len() as u32;
        let name_bytes = name.as_bytes();
        out.extend_from_slice(&[0x50, 0x4B, 0x03, 0x04]);
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&method.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&(uncomp_len as u32).to_le_bytes());
        out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(payload);

        cd.extend_from_slice(&[0x50, 0x4B, 0x01, 0x02]);
        cd.extend_from_slice(&20u16.to_le_bytes());
        cd.extend_from_slice(&20u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&method.to_le_bytes());
        cd.extend_from_slice(&0u32.to_le_bytes());
        cd.extend_from_slice(&0u32.to_le_bytes());
        cd.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        cd.extend_from_slice(&(uncomp_len as u32).to_le_bytes());
        cd.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u32.to_le_bytes());
        cd.extend_from_slice(&lfh_off.to_le_bytes());
        cd.extend_from_slice(name_bytes);
    }
    let cd_off = out.len() as u32;
    let cd_len = cd.len() as u32;
    out.extend_from_slice(&cd);
    out.extend_from_slice(&[0x50, 0x4B, 0x05, 0x06]);
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&(files.len() as u16).to_le_bytes());
    out.extend_from_slice(&(files.len() as u16).to_le_bytes());
    out.extend_from_slice(&cd_len.to_le_bytes());
    out.extend_from_slice(&cd_off.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inflate_handles_stored_fixed_dynamic_and_caps_zip_bombs() {
        // 1. Stored block (btype = 0)
        let msg = b"Hello stored DEFLATE!";
        let mut stored = vec![0x01u8];
        let len = msg.len() as u16;
        stored.extend_from_slice(&len.to_le_bytes());
        stored.extend_from_slice(&(!len).to_le_bytes());
        stored.extend_from_slice(msg);
        assert_eq!(inflate_raw(&stored, 1024).unwrap(), msg);

        // 2. Fixed Huffman block (btype = 1)
        let fixed_payload: &[u8] = &[
            115, 205, 43, 73, 45, 42, 40, 202, 44, 78, 85, 8, 52, 86, 112, 12, 10, 82, 40, 74, 77,
            76, 206, 72, 77, 81, 80, 49, 177, 208, 51, 245, 85, 72, 76, 46, 202, 47, 46, 86, 240,
            203, 47, 42, 201, 80, 112, 204, 77, 45, 202, 76, 78, 84, 72, 204, 75, 81, 112, 245,
            117, 117, 212, 83, 112, 29, 213, 63, 170, 127, 8, 235, 7, 0,
        ];
        assert_eq!((fixed_payload[0] >> 1) & 3, 1);
        let expected_fixed =
            "Enterprise Q3 ARR reached $48.5M across North America and EMEA. ".repeat(12);
        assert_eq!(
            inflate_raw(fixed_payload, 4096).unwrap(),
            expected_fixed.as_bytes()
        );

        // 3. Dynamic Huffman block (btype = 2)
        let dynamic_payload: &[u8] = &[
            237, 81, 209, 78, 194, 64, 16, 252, 149, 121, 16, 3, 177, 84, 40, 150, 32, 111, 133,
            64, 66, 16, 193, 182, 33, 225, 241, 188, 110, 234, 133, 246, 174, 185, 187, 18, 235,
            215, 187, 213, 175, 48, 241, 109, 111, 118, 111, 102, 118, 103, 163, 61, 217, 198, 42,
            71, 120, 53, 158, 222, 141, 185, 190, 28, 16, 77, 162, 57, 222, 102, 88, 25, 97, 11,
            100, 109, 93, 11, 219, 45, 145, 104, 221, 138, 10, 41, 201, 214, 90, 165, 75, 174, 110,
            164, 91, 194, 48, 73, 211, 17, 44, 9, 249, 65, 5, 238, 158, 22, 97, 124, 192, 240, 97,
            30, 13, 112, 49, 151, 81, 136, 163, 30, 55, 150, 106, 150, 113, 40, 168, 169, 76, 87,
            147, 246, 184, 41, 129, 196, 73, 210, 5, 158, 167, 147, 85, 132, 99, 146, 157, 192, 44,
            138, 137, 123, 108, 128, 253, 121, 44, 123, 90, 102, 111, 29, 5, 152, 198, 81, 237,
            144, 231, 219, 60, 128, 224, 127, 139, 24, 222, 92, 31, 123, 90, 105, 10, 10, 145, 245,
            238, 148, 239, 32, 141, 246, 214, 84, 110, 137, 236, 184, 142, 144, 119, 13, 97, 183,
            11, 144, 174, 146, 53, 148, 51, 149, 240, 202, 232, 0, 188, 253, 77, 120, 194, 249,
            180, 6, 149, 150, 156, 99, 136, 111, 33, 127, 219, 95, 100, 13, 154, 74, 40, 190, 212,
            167, 135, 35, 105, 201, 163, 50, 165, 11, 177, 167, 174, 7, 250, 65, 150, 153, 134,
            216, 42, 45, 180, 84, 162, 114, 1, 162, 16, 137, 229, 85, 122, 166, 214, 178, 245, 89,
            136, 181, 169, 155, 74, 241, 8, 63, 159, 66, 164, 70, 20, 181, 104, 2, 196, 92, 43,
            119, 229, 131, 150, 202, 113, 34, 184, 199, 65, 121, 85, 254, 88, 100, 161, 205, 127,
            76, 127, 33, 166, 111,
        ];
        assert_eq!((dynamic_payload[0] >> 1) & 3, 2);
        let expected_dyn = concat!(
            "Enterprise NotebookLM 2026 Q3 Board Summary: Annual Recurring Revenue (ARR) reached $48.5M (+62% YoY). ",
            "On-premises deployment via Ascend 910B2 OASP achieved 91% KV-cache reuse, 152ms TTFT, and 85 tok/s decode. ",
            "Security controls: SOC2 Type II, RBAC isolation, private VPC egress protection, zero plaintext secret logs. ",
            "Key sections: 1. Financials, 2. Architecture, 3. Compliance, 4. Roadmap, 5. Risk Register & Mitigations. ",
        )
        .repeat(2);
        assert_eq!(
            inflate_raw(dynamic_payload, 4096).unwrap(),
            expected_dyn.as_bytes()
        );

        // 4. Zip-bomb output cap enforcement
        assert_eq!(
            inflate_raw(dynamic_payload, 128).unwrap_err(),
            "output limit exceeded"
        );

        // 5. ZIP entry-count cap enforcement
        let mut fake_zip = build_test_zip(&[("word/document.xml", 0, b"<w:p/>", 6)]);
        let eocd_pos = fake_zip.len() - 22;
        fake_zip[eocd_pos + 10..eocd_pos + 12]
            .copy_from_slice(&((MAX_ZIP_ENTRIES + 1) as u16).to_le_bytes());
        assert!(read_zip_entries(&fake_zip).is_err());
    }
}
