//! Pure-Rust GGUF v2/v3 reader and Q8_0 / F16 / F32 tensor loader.
//!
//! Reads only the header and requested tensors — large token embedding tables
//! stay on disk and are fetched row-by-row via positional file reads so resident
//! memory stays around ~115 MiB for EmbeddingGemma-300M Q8_0.

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufReader, Read, Seek};
use std::path::Path;

use eyre::{Result, WrapErr, bail, eyre};

const GGUF_MAGIC: &[u8; 4] = b"GGUF";
const Q8_0_BLOCK_ELEMS: usize = 32;
const Q8_0_BLOCK_BYTES: usize = 34; // 2-byte f16 scale + 32 x i8

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GgmlType {
    F32 = 0,
    F16 = 1,
    Q8_0 = 8,
}

impl GgmlType {
    fn from_u32(v: u32) -> Result<Self> {
        match v {
            0 => Ok(Self::F32),
            1 => Ok(Self::F16),
            8 => Ok(Self::Q8_0),
            other => bail!("unsupported GGML tensor type {other} (supported: F32, F16, Q8_0)"),
        }
    }

    pub(crate) fn row_bytes(self, cols: usize) -> Result<usize> {
        match self {
            Self::F32 => Ok(cols * 4),
            Self::F16 => Ok(cols * 2),
            Self::Q8_0 => {
                if !cols.is_multiple_of(Q8_0_BLOCK_ELEMS) {
                    bail!("Q8_0 row width {cols} is not a multiple of {Q8_0_BLOCK_ELEMS}");
                }
                Ok((cols / Q8_0_BLOCK_ELEMS) * Q8_0_BLOCK_BYTES)
            }
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) enum MetaValue {
    U32(u32),
    I32(i32),
    F32(f32),
    Bool(bool),
    String(String),
    StringArray(Vec<String>),
    F32Array(Vec<f32>),
    I32Array(Vec<i32>),
    Other,
}

#[derive(Debug, Clone)]
pub(crate) struct TensorInfo {
    pub(crate) dims: Vec<usize>,
    pub(crate) dtype: GgmlType,
    pub(crate) offset: u64,
}

/// Compact 2D weight matrix stored as Q8_0 blocks (`rows` output features × `cols` input features).
///
/// Storing pre-decoded `f32` block scales (`1` per `32` weights) avoids repeated
/// `f16 -> f32` bit decoding inside inner loops while keeping weights ~3.5×
/// smaller than `f32`.
pub(crate) struct Q8Matrix {
    pub(crate) rows: usize,
    pub(crate) cols: usize,
    pub(crate) blocks_per_row: usize,
    pub(crate) scales: Vec<f32>,
    pub(crate) quants: Vec<i8>,
}

pub(crate) struct GgufFile {
    pub(crate) metadata: HashMap<String, MetaValue>,
    pub(crate) tensors: HashMap<String, TensorInfo>,
    pub(crate) data_start: u64,
}

impl GgufFile {
    pub(crate) fn parse(path: &Path) -> Result<(Self, File)> {
        let file =
            File::open(path).wrap_err_with(|| format!("failed to open GGUF {}", path.display()))?;
        let mut r = BufReader::with_capacity(256 * 1024, &file);

        let mut magic = [0u8; 4];
        r.read_exact(&mut magic).wrap_err("truncated GGUF magic")?;
        if &magic != GGUF_MAGIC {
            bail!("not a GGUF file (bad magic {:?})", magic);
        }
        let version = read_u32(&mut r)?;
        if !(2..=3).contains(&version) {
            bail!("unsupported GGUF version {version} (expected 2 or 3)");
        }
        let n_tensors = read_u64(&mut r)? as usize;
        let n_kv = read_u64(&mut r)? as usize;

        let mut metadata = HashMap::with_capacity(n_kv);
        for _ in 0..n_kv {
            let key = read_string(&mut r)?;
            let vtype = read_u32(&mut r)?;
            let val = read_meta_value(&mut r, vtype, &key)?;
            metadata.insert(key, val);
        }

        let mut tensors = HashMap::with_capacity(n_tensors);
        for _ in 0..n_tensors {
            let name = read_string(&mut r)?;
            let ndims = read_u32(&mut r)? as usize;
            let mut dims = Vec::with_capacity(ndims);
            for _ in 0..ndims {
                dims.push(read_u64(&mut r)? as usize);
            }
            let dtype = GgmlType::from_u32(read_u32(&mut r)?)?;
            let offset = read_u64(&mut r)?;
            tensors.insert(
                name,
                TensorInfo {
                    dims,
                    dtype,
                    offset,
                },
            );
        }

        let alignment = match metadata.get("general.alignment") {
            Some(MetaValue::U32(a)) if *a > 0 => *a as u64,
            _ => 32,
        };
        let pos = r.stream_position()?;
        let data_start = pos.div_ceil(alignment) * alignment;

        Ok((
            Self {
                metadata,
                tensors,
                data_start,
            },
            file,
        ))
    }

    pub(crate) fn meta_u32(&self, key: &str) -> Option<u32> {
        match self.metadata.get(key) {
            Some(MetaValue::U32(v)) => Some(*v),
            Some(MetaValue::I32(v)) if *v >= 0 => Some(*v as u32),
            _ => None,
        }
    }

    pub(crate) fn meta_f32(&self, key: &str) -> Option<f32> {
        match self.metadata.get(key) {
            Some(MetaValue::F32(v)) => Some(*v),
            _ => None,
        }
    }

    pub(crate) fn meta_bool(&self, key: &str) -> Option<bool> {
        match self.metadata.get(key) {
            Some(MetaValue::Bool(v)) => Some(*v),
            _ => None,
        }
    }

    pub(crate) fn meta_str(&self, key: &str) -> Option<&str> {
        match self.metadata.get(key) {
            Some(MetaValue::String(s)) => Some(s.as_str()),
            _ => None,
        }
    }

    pub(crate) fn tensor(&self, name: &str) -> Result<&TensorInfo> {
        self.tensors
            .get(name)
            .ok_or_else(|| eyre!("missing GGUF tensor `{name}`"))
    }

    pub(crate) fn read_f32_vec(
        &self,
        file: &File,
        name: &str,
        expected_len: usize,
    ) -> Result<Vec<f32>> {
        let info = self.tensor(name)?;
        let count: usize = info.dims.iter().product();
        if count != expected_len {
            bail!("tensor `{name}` has {count} elements, expected {expected_len}");
        }
        let abs_offset = self.data_start + info.offset;
        match info.dtype {
            GgmlType::F32 => {
                let mut raw = vec![0u8; count * 4];
                read_exact_at(file, abs_offset, &mut raw)?;
                let mut out = Vec::with_capacity(count);
                for chunk in raw.chunks_exact(4) {
                    out.push(f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
                }
                Ok(out)
            }
            GgmlType::F16 => {
                let mut raw = vec![0u8; count * 2];
                read_exact_at(file, abs_offset, &mut raw)?;
                let mut out = Vec::with_capacity(count);
                for chunk in raw.chunks_exact(2) {
                    out.push(f16_to_f32(u16::from_le_bytes([chunk[0], chunk[1]])));
                }
                Ok(out)
            }
            GgmlType::Q8_0 => {
                let row_bytes = info.dtype.row_bytes(count)?;
                let mut raw = vec![0u8; row_bytes];
                read_exact_at(file, abs_offset, &mut raw)?;
                let mut out = vec![0.0f32; count];
                dequant_q8_0_row(&raw, &mut out);
                Ok(out)
            }
        }
    }

    /// Read a 2D GGML matrix `(ne0 = in_dim, ne1 = out_dim)` into a compact [`Q8Matrix`].
    pub(crate) fn read_q8_matrix(
        &self,
        file: &File,
        name: &str,
        expected_in: usize,
        expected_out: usize,
    ) -> Result<Q8Matrix> {
        let info = self.tensor(name)?;
        if info.dims.len() != 2 || info.dims[0] != expected_in || info.dims[1] != expected_out {
            bail!(
                "tensor `{name}` has dims {:?}, expected [{expected_in}, {expected_out}]",
                info.dims
            );
        }
        if !expected_in.is_multiple_of(Q8_0_BLOCK_ELEMS) {
            bail!(
                "matrix `{name}` input dim {expected_in} must be divisible by {Q8_0_BLOCK_ELEMS}"
            );
        }
        let cols = expected_in;
        let rows = expected_out;
        let blocks_per_row = cols / Q8_0_BLOCK_ELEMS;
        let total_blocks = rows * blocks_per_row;
        let abs_offset = self.data_start + info.offset;

        let mut scales = Vec::with_capacity(total_blocks);
        let mut quants = Vec::with_capacity(rows * cols);

        match info.dtype {
            GgmlType::Q8_0 => {
                let mut raw = vec![0u8; total_blocks * Q8_0_BLOCK_BYTES];
                read_exact_at(file, abs_offset, &mut raw)?;
                for blk in raw.chunks_exact(Q8_0_BLOCK_BYTES) {
                    scales.push(f16_to_f32(u16::from_le_bytes([blk[0], blk[1]])));
                    for &b in &blk[2..] {
                        quants.push(b as i8);
                    }
                }
            }
            GgmlType::F16 | GgmlType::F32 => {
                let row_bytes = info.dtype.row_bytes(cols)?;
                let mut raw = vec![0u8; rows * row_bytes];
                read_exact_at(file, abs_offset, &mut raw)?;
                let mut row_f32 = vec![0.0f32; cols];
                for r in 0..rows {
                    let slice = &raw[r * row_bytes..(r + 1) * row_bytes];
                    if info.dtype == GgmlType::F32 {
                        for (dst, c) in row_f32.iter_mut().zip(slice.chunks_exact(4)) {
                            *dst = f32::from_le_bytes([c[0], c[1], c[2], c[3]]);
                        }
                    } else {
                        for (dst, c) in row_f32.iter_mut().zip(slice.chunks_exact(2)) {
                            *dst = f16_to_f32(u16::from_le_bytes([c[0], c[1]]));
                        }
                    }
                    quantize_f32_to_q8_row(&row_f32, &mut scales, &mut quants);
                }
            }
        }

        Ok(Q8Matrix {
            rows,
            cols,
            blocks_per_row,
            scales,
            quants,
        })
    }

    /// Read one row (`token_id`) from a 2D embedding table directly off disk.
    pub(crate) fn read_embedding_row(
        &self,
        file: &File,
        info: &TensorInfo,
        token_id: usize,
        out: &mut [f32],
    ) -> Result<()> {
        let cols = out.len();
        let row_bytes = info.dtype.row_bytes(cols)?;
        let abs_offset = self.data_start + info.offset + (token_id as u64) * (row_bytes as u64);
        let mut raw = vec![0u8; row_bytes];
        read_exact_at(file, abs_offset, &mut raw)?;
        match info.dtype {
            GgmlType::Q8_0 => dequant_q8_0_row(&raw, out),
            GgmlType::F16 => {
                for (dst, c) in out.iter_mut().zip(raw.chunks_exact(2)) {
                    *dst = f16_to_f32(u16::from_le_bytes([c[0], c[1]]));
                }
            }
            GgmlType::F32 => {
                for (dst, c) in out.iter_mut().zip(raw.chunks_exact(4)) {
                    *dst = f32::from_le_bytes([c[0], c[1], c[2], c[3]]);
                }
            }
        }
        Ok(())
    }
}

pub(crate) fn dequant_q8_0_row(raw: &[u8], out: &mut [f32]) {
    for (blk, dst) in raw
        .chunks_exact(Q8_0_BLOCK_BYTES)
        .zip(out.chunks_exact_mut(Q8_0_BLOCK_ELEMS))
    {
        let scale = f16_to_f32(u16::from_le_bytes([blk[0], blk[1]]));
        for (d, &q) in dst.iter_mut().zip(&blk[2..]) {
            *d = (q as i8) as f32 * scale;
        }
    }
}

pub(crate) fn quantize_f32_to_q8_row(src: &[f32], scales: &mut Vec<f32>, quants: &mut Vec<i8>) {
    for block in src.chunks_exact(Q8_0_BLOCK_ELEMS) {
        let mut amax = 0.0f32;
        for &v in block {
            let a = v.abs();
            if a > amax {
                amax = a;
            }
        }
        let scale = amax / 127.0;
        let inv = if scale > 0.0 { 1.0 / scale } else { 0.0 };
        scales.push(scale);
        for &v in block {
            let q = (v * inv).round().clamp(-127.0, 127.0) as i8;
            quants.push(q);
        }
    }
}

/// Exact IEEE 754 binary16 -> binary32 conversion in pure Rust (zero dependencies).
#[inline]
pub(crate) fn f16_to_f32(bits: u16) -> f32 {
    let sign = ((bits as u32) & 0x8000) << 16;
    let exp = ((bits >> 10) & 0x1F) as u32;
    let frac = (bits & 0x03FF) as u32;
    if exp == 0 {
        if frac == 0 {
            f32::from_bits(sign)
        } else {
            // Subnormal: (-1)^s * 2^-14 * (frac / 2^10) = (-1)^s * frac * 2^-24
            let mut val = (frac as f32) * f32::from_bits(0x3380_0000); // 2^-24
            if sign != 0 {
                val = -val;
            }
            val
        }
    } else if exp == 31 {
        let f_bits = sign | 0x7F80_0000 | (frac << 13);
        f32::from_bits(f_bits)
    } else {
        let f_exp = (exp + 112) << 23;
        f32::from_bits(sign | f_exp | (frac << 13))
    }
}

#[cfg(unix)]
fn read_exact_at(file: &File, offset: u64, buf: &mut [u8]) -> Result<()> {
    use std::os::unix::fs::FileExt;
    file.read_exact_at(buf, offset)
        .wrap_err_with(|| format!("failed reading {} bytes at offset {offset}", buf.len()))
}

#[cfg(windows)]
fn read_exact_at(file: &File, mut offset: u64, mut buf: &mut [u8]) -> Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        let n = file.seek_read(buf, offset)?;
        if n == 0 {
            bail!("unexpected EOF reading GGUF at offset {offset}");
        }
        offset += n as u64;
        buf = &mut buf[n..];
    }
    Ok(())
}

#[cfg(not(any(unix, windows)))]
fn read_exact_at(file: &File, offset: u64, buf: &mut [u8]) -> Result<()> {
    let mut cloned = file.try_clone()?;
    cloned.seek(SeekFrom::Start(offset))?;
    cloned.read_exact(buf)?;
    Ok(())
}

fn read_u8(r: &mut impl Read) -> Result<u8> {
    let mut b = [0u8; 1];
    r.read_exact(&mut b)?;
    Ok(b[0])
}

fn read_u16(r: &mut impl Read) -> Result<u16> {
    let mut b = [0u8; 2];
    r.read_exact(&mut b)?;
    Ok(u16::from_le_bytes(b))
}

fn read_u32(r: &mut impl Read) -> Result<u32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b)?;
    Ok(u32::from_le_bytes(b))
}

fn read_i32(r: &mut impl Read) -> Result<i32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b)?;
    Ok(i32::from_le_bytes(b))
}

fn read_f32(r: &mut impl Read) -> Result<f32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b)?;
    Ok(f32::from_le_bytes(b))
}

fn read_u64(r: &mut impl Read) -> Result<u64> {
    let mut b = [0u8; 8];
    r.read_exact(&mut b)?;
    Ok(u64::from_le_bytes(b))
}

fn read_string(r: &mut impl Read) -> Result<String> {
    let len = read_u64(r)? as usize;
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf)?;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

fn skip_scalar(r: &mut impl Read, vtype: u32) -> Result<()> {
    match vtype {
        0 | 1 | 7 => {
            let _ = read_u8(r)?;
        }
        2 | 3 => {
            let _ = read_u16(r)?;
        }
        4..=6 => {
            let _ = read_u32(r)?;
        }
        8 => {
            let _ = read_string(r)?;
        }
        10..=12 => {
            let _ = read_u64(r)?;
        }
        other => bail!("unsupported GGUF value type {other}"),
    }
    Ok(())
}

fn read_meta_value(r: &mut impl Read, vtype: u32, key: &str) -> Result<MetaValue> {
    Ok(match vtype {
        0 | 1 => {
            let _ = read_u8(r)?;
            MetaValue::Other
        }
        2 | 3 => {
            let _ = read_u16(r)?;
            MetaValue::Other
        }
        4 => MetaValue::U32(read_u32(r)?),
        5 => MetaValue::I32(read_i32(r)?),
        6 => MetaValue::F32(read_f32(r)?),
        7 => MetaValue::Bool(read_u8(r)? != 0),
        8 => MetaValue::String(read_string(r)?),
        9 => {
            let elem_type = read_u32(r)?;
            let count = read_u64(r)? as usize;
            // Retain tokenizer arrays directly; skip unused metadata arrays cleanly.
            match (key, elem_type) {
                ("tokenizer.ggml.tokens", 8) => {
                    let mut out = Vec::with_capacity(count);
                    for _ in 0..count {
                        out.push(read_string(r)?);
                    }
                    MetaValue::StringArray(out)
                }
                ("tokenizer.ggml.scores", 6) => {
                    let mut out = Vec::with_capacity(count);
                    for _ in 0..count {
                        out.push(read_f32(r)?);
                    }
                    MetaValue::F32Array(out)
                }
                ("tokenizer.ggml.token_type", 5) => {
                    let mut out = Vec::with_capacity(count);
                    for _ in 0..count {
                        out.push(read_i32(r)?);
                    }
                    MetaValue::I32Array(out)
                }
                _ => {
                    for _ in 0..count {
                        if elem_type == 9 {
                            let _ = read_meta_value(r, 9, "")?;
                        } else {
                            skip_scalar(r, elem_type)?;
                        }
                    }
                    MetaValue::Other
                }
            }
        }
        10..=12 => {
            let _ = read_u64(r)?;
            MetaValue::Other
        }
        other => bail!("unsupported GGUF metadata type {other} for key `{key}`"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn f16_conversion_matches_ieee754() {
        assert_eq!(f16_to_f32(0x0000), 0.0);
        assert_eq!(f16_to_f32(0x3C00), 1.0);
        assert_eq!(f16_to_f32(0xBC00), -1.0);
        assert_eq!(f16_to_f32(0x4000), 2.0);
        assert_eq!(f16_to_f32(0x3800), 0.5);
        assert!((f16_to_f32(0x0001) - 5.9604645e-8).abs() < 1e-12);
    }

    #[test]
    fn q8_roundtrip_preserves_values_within_quantization_step() {
        let src: Vec<f32> = (0..64).map(|i| (i as f32 - 32.0) * 0.03125).collect();
        let mut scales = Vec::new();
        let mut quants = Vec::new();
        quantize_f32_to_q8_row(&src, &mut scales, &mut quants);
        assert_eq!(scales.len(), 2);
        assert_eq!(quants.len(), 64);
        for (i, &orig) in src.iter().enumerate() {
            let rec = (quants[i] as f32) * scales[i / 32];
            assert!((orig - rec).abs() < 0.015, "idx {i}: {orig} vs {rec}");
        }
    }
}
