//! Vector storage helpers for the Recall tier: Matryoshka truncation and
//! symmetric int8 quantisation (ADR "personal memory — three tiers by trust,
//! one index").
//!
//! A 256-d int8 vector costs 256 B + 6 B header at rest instead of 6 KB for
//! a 1536-d f32 one. Vectors are L2-normalised before quantisation so the
//! per-vector scale is the only float that survives; cosine similarity on the
//! dequantised vector is within ~1e-2 of the f32 original, which is far
//! below the score gaps that matter for ranking.

/// Keep the first `out` components and re-normalise (Matryoshka models are
/// trained so prefixes stay meaningful). Vectors already shorter than `out`
/// pass through unchanged.
pub fn mrl_truncate(v: &[f32], out: usize) -> Vec<f32> {
    let head = &v[..out.min(v.len())];
    let norm = head.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm < f32::EPSILON {
        return head.to_vec();
    }
    head.iter().map(|x| x / norm).collect()
}

/// An int8 vector with its dequantisation scale.
#[derive(Debug, Clone, PartialEq)]
pub struct QuantizedVector {
    pub scale: f32,
    pub data: Vec<i8>,
}

impl QuantizedVector {
    /// Quantise symmetrically around zero with a per-vector absmax scale.
    pub(crate) fn from_f32(v: &[f32]) -> Self {
        let absmax = v.iter().fold(0.0f32, |m, x| m.max(x.abs()));
        if absmax < f32::EPSILON {
            return Self {
                scale: 0.0,
                data: vec![0; v.len()],
            };
        }
        let scale = absmax / 127.0;
        let inv = 1.0 / scale;
        Self {
            scale,
            data: v
                .iter()
                .map(|x| (x * inv).round().clamp(-127.0, 127.0) as i8)
                .collect(),
        }
    }

    pub(crate) fn to_f32(&self) -> Vec<f32> {
        self.data.iter().map(|&q| q as f32 * self.scale).collect()
    }

    pub fn dimension(&self) -> usize {
        self.data.len()
    }

    /// Zero-allocation header validation: returns the encoded dimension when
    /// `bytes` has a valid `[dim: u16 LE][scale: f32 LE][int8 × dim]` layout.
    pub(crate) fn header_dim(bytes: &[u8]) -> Option<usize> {
        if bytes.len() < 6 {
            return None;
        }
        let dim = u16::from_le_bytes([bytes[0], bytes[1]]) as usize;
        (bytes.len() - 6 == dim).then_some(dim)
    }

    /// Compact on-disk form: `[dim: u16 LE][scale: f32 LE][int8 × dim]`.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(6 + self.data.len());
        out.extend_from_slice(&(self.data.len() as u16).to_le_bytes());
        out.extend_from_slice(&self.scale.to_le_bytes());
        out.extend(self.data.iter().map(|&q| q as u8));
        out
    }

    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        Self::header_dim(bytes)?;
        let scale = f32::from_le_bytes([bytes[2], bytes[3], bytes[4], bytes[5]]);
        Some(Self {
            scale,
            data: bytes[6..].iter().map(|&b| b as i8).collect(),
        })
    }
}
