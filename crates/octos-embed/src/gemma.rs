//! Pure-Rust `gemma-embedding` (EmbeddingGemma-300M) bidirectional Transformer engine.
//!
//! Matches `llama.cpp/src/models/gemma-embedding.cpp` layer-for-layer:
//! - On-demand `token_embd` row reads from disk (keeps resident RAM ~115 MiB)
//! - Input scaling by `sqrt(embed_dim)`
//! - 24 interleaved sliding-window (512, RoPE base 10k) and full-attention
//!   (every 6th layer: 5, 11, 17, 23; RoPE base 1M) bidirectional GQA blocks
//! - Per-head Q/K RMSNorm, NeoX split-half RoPE, `1/sqrt(head_dim)` attention scale
//! - Pre- and post-attention/FFN RMSNorms with tanh-GELU GeGLU MLP
//! - `output_norm` -> Mean Pooling -> linear `dense_2` (`768->3072`) -> linear `dense_3` (`3072->768`)
//! - L2 normalization + optional Matryoshka (MRL) truncation.

use std::fs::File;
use std::path::Path;

use eyre::{Result, bail};

use crate::gguf::{GgufFile, Q8Matrix, TensorInfo, quantize_f32_to_q8_row};
use crate::tokenizer::SpmTokenizer;

const Q8_BLOCK: usize = 32;

struct GemmaConfig {
    context_len: usize,
    embed_dim: usize,
    ffn_dim: usize,
    n_heads: usize,
    n_kv_heads: usize,
    head_dim: usize,
    sliding_window: usize,
    rms_eps: f32,
    rope_freq_base: f32,
    rope_freq_base_swa: f32,
    dense_2_out: usize,
}

struct GemmaLayer {
    attn_norm: Vec<f32>,
    attn_q: Q8Matrix,
    attn_k: Q8Matrix,
    attn_v: Q8Matrix,
    attn_q_norm: Vec<f32>,
    attn_k_norm: Vec<f32>,
    attn_output: Q8Matrix,
    post_attn_norm: Vec<f32>,
    ffn_norm: Vec<f32>,
    ffn_gate: Q8Matrix,
    ffn_up: Q8Matrix,
    ffn_down: Q8Matrix,
    post_ffw_norm: Vec<f32>,
    is_swa: bool,
}

pub(crate) struct GemmaEmbeddingModel {
    cfg: GemmaConfig,
    tokenizer: SpmTokenizer,
    gguf: GgufFile,
    file: File,
    token_embd_info: TensorInfo,
    layers: Vec<GemmaLayer>,
    output_norm: Vec<f32>,
    dense_2: Option<Q8Matrix>,
    dense_3: Option<Q8Matrix>,
    num_threads: usize,
}

impl GemmaEmbeddingModel {
    pub(crate) fn load(path: &Path) -> Result<Self> {
        let (gguf, file) = GgufFile::parse(path)?;
        let arch = gguf.meta_str("general.architecture").unwrap_or("");
        if arch != "gemma-embedding" {
            bail!(
                "unsupported GGUF architecture `{arch}` in {} (expected `gemma-embedding`)",
                path.display()
            );
        }

        let n_layers = gguf.meta_u32("gemma-embedding.block_count").unwrap_or(24) as usize;
        let context_len = gguf
            .meta_u32("gemma-embedding.context_length")
            .unwrap_or(2048) as usize;
        let embed_dim = gguf
            .meta_u32("gemma-embedding.embedding_length")
            .unwrap_or(768) as usize;
        let ffn_dim = gguf
            .meta_u32("gemma-embedding.feed_forward_length")
            .unwrap_or(1152) as usize;
        let n_heads = gguf
            .meta_u32("gemma-embedding.attention.head_count")
            .unwrap_or(3) as usize;
        let n_kv_heads = gguf
            .meta_u32("gemma-embedding.attention.head_count_kv")
            .unwrap_or(1) as usize;
        let head_dim = gguf
            .meta_u32("gemma-embedding.attention.key_length")
            .unwrap_or((embed_dim / n_heads) as u32) as usize;
        let sliding_window = gguf
            .meta_u32("gemma-embedding.attention.sliding_window")
            .unwrap_or(512) as usize;
        let rms_eps = gguf
            .meta_f32("gemma-embedding.attention.layer_norm_rms_epsilon")
            .unwrap_or(1e-6);
        let rope_freq_base = gguf
            .meta_f32("gemma-embedding.rope.freq_base")
            .unwrap_or(1_000_000.0);
        let rope_freq_base_swa = gguf
            .meta_f32("gemma-embedding.rope.freq_base_swa")
            .unwrap_or(10_000.0);
        let swa_pattern = gguf
            .meta_u32("gemma-embedding.attention.sliding_window_pattern")
            .unwrap_or(6) as usize;
        let dense_2_out = gguf
            .meta_u32("gemma-embedding.dense_2_feat_out")
            .unwrap_or(0) as usize;

        if n_heads == 0 || n_kv_heads == 0 || !n_heads.is_multiple_of(n_kv_heads) {
            bail!("invalid GQA head config: n_heads={n_heads}, n_kv_heads={n_kv_heads}");
        }

        let cfg = GemmaConfig {
            context_len,
            embed_dim,
            ffn_dim,
            n_heads,
            n_kv_heads,
            head_dim,
            sliding_window,
            rms_eps,
            rope_freq_base,
            rope_freq_base_swa,
            dense_2_out,
        };

        let tokenizer = SpmTokenizer::from_gguf(&gguf)?;
        let token_embd_info = gguf.tensor("token_embd.weight")?.clone();
        let output_norm = gguf.read_f32_vec(&file, "output_norm.weight", embed_dim)?;

        let (dense_2, dense_3) = if dense_2_out > 0 && gguf.tensors.contains_key("dense_2.weight") {
            let d2 = gguf.read_q8_matrix(&file, "dense_2.weight", embed_dim, dense_2_out)?;
            let d3 = gguf.read_q8_matrix(&file, "dense_3.weight", dense_2_out, embed_dim)?;
            (Some(d2), Some(d3))
        } else {
            (None, None)
        };

        let q_dim = n_heads * head_dim;
        let kv_dim = n_kv_heads * head_dim;
        let mut layers = Vec::with_capacity(n_layers);
        for il in 0..n_layers {
            let p = format!("blk.{il}");
            let is_swa = swa_pattern == 0 || (il % swa_pattern < swa_pattern - 1);
            layers.push(GemmaLayer {
                attn_norm: gguf.read_f32_vec(&file, &format!("{p}.attn_norm.weight"), embed_dim)?,
                attn_q: gguf.read_q8_matrix(
                    &file,
                    &format!("{p}.attn_q.weight"),
                    embed_dim,
                    q_dim,
                )?,
                attn_k: gguf.read_q8_matrix(
                    &file,
                    &format!("{p}.attn_k.weight"),
                    embed_dim,
                    kv_dim,
                )?,
                attn_v: gguf.read_q8_matrix(
                    &file,
                    &format!("{p}.attn_v.weight"),
                    embed_dim,
                    kv_dim,
                )?,
                attn_q_norm: gguf.read_f32_vec(
                    &file,
                    &format!("{p}.attn_q_norm.weight"),
                    head_dim,
                )?,
                attn_k_norm: gguf.read_f32_vec(
                    &file,
                    &format!("{p}.attn_k_norm.weight"),
                    head_dim,
                )?,
                attn_output: gguf.read_q8_matrix(
                    &file,
                    &format!("{p}.attn_output.weight"),
                    q_dim,
                    embed_dim,
                )?,
                post_attn_norm: gguf.read_f32_vec(
                    &file,
                    &format!("{p}.post_attention_norm.weight"),
                    embed_dim,
                )?,
                ffn_norm: gguf.read_f32_vec(&file, &format!("{p}.ffn_norm.weight"), embed_dim)?,
                ffn_gate: gguf.read_q8_matrix(
                    &file,
                    &format!("{p}.ffn_gate.weight"),
                    embed_dim,
                    ffn_dim,
                )?,
                ffn_up: gguf.read_q8_matrix(
                    &file,
                    &format!("{p}.ffn_up.weight"),
                    embed_dim,
                    ffn_dim,
                )?,
                ffn_down: gguf.read_q8_matrix(
                    &file,
                    &format!("{p}.ffn_down.weight"),
                    ffn_dim,
                    embed_dim,
                )?,
                post_ffw_norm: gguf.read_f32_vec(
                    &file,
                    &format!("{p}.post_ffw_norm.weight"),
                    embed_dim,
                )?,
                is_swa,
            });
        }

        let num_threads = std::thread::available_parallelism()
            .map(|n| n.get().clamp(1, 8))
            .unwrap_or(4);

        Ok(Self {
            cfg,
            tokenizer,
            gguf,
            file,
            token_embd_info,
            layers,
            output_norm,
            dense_2,
            dense_3,
            num_threads,
        })
    }

    pub(crate) fn native_dim(&self) -> usize {
        self.cfg.embed_dim
    }

    /// Embed one already-prefixed prompt string into a normalized `output_dim`-dim vector.
    pub(crate) fn embed_one(&self, prompted_text: &str, output_dim: usize) -> Result<Vec<f32>> {
        let tokens = self.tokenizer.encode(prompted_text, self.cfg.context_len);
        if tokens.is_empty() {
            bail!("input tokenized to zero tokens");
        }
        let seq_len = tokens.len();
        let d = self.cfg.embed_dim;
        let q_dim = self.cfg.n_heads * self.cfg.head_dim;
        let kv_dim = self.cfg.n_kv_heads * self.cfg.head_dim;
        let ffn = self.cfg.ffn_dim;
        let scale_embd = (d as f32).sqrt();

        // 1. Token embeddings read on demand + Gemma sqrt(embed_dim) scaling.
        let mut x = vec![0.0f32; seq_len * d];
        for (pos, &tok) in tokens.iter().enumerate() {
            let row = &mut x[pos * d..(pos + 1) * d];
            self.gguf
                .read_embedding_row(&self.file, &self.token_embd_info, tok as usize, row)?;
            for v in row.iter_mut() {
                *v *= scale_embd;
            }
        }

        // Precompute RoPE sin/cos tables for both local (SWA) and global layers once per call.
        let rope_swa = RopeTable::new(seq_len, self.cfg.head_dim, self.cfg.rope_freq_base_swa);
        let rope_full = RopeTable::new(seq_len, self.cfg.head_dim, self.cfg.rope_freq_base);
        let attn_scale = 1.0 / (self.cfg.head_dim as f32).sqrt();

        // Reusable scratch buffers (zero per-layer heap churn).
        let mut norm_buf = vec![0.0f32; seq_len * d];
        let mut q_buf = vec![0.0f32; seq_len * q_dim];
        let mut k_buf = vec![0.0f32; seq_len * kv_dim];
        let mut v_buf = vec![0.0f32; seq_len * kv_dim];
        let mut ctx_buf = vec![0.0f32; seq_len * q_dim];
        let mut proj_buf = vec![0.0f32; seq_len * d];
        let mut gate_buf = vec![0.0f32; seq_len * ffn];
        let mut up_buf = vec![0.0f32; seq_len * ffn];
        let mut scores = vec![0.0f32; seq_len];
        let mut act_q8 = Q8Activations::new(seq_len, d.max(q_dim).max(ffn));

        for layer in &self.layers {
            // --- Self-Attention ---
            rms_norm_rows(&x, &layer.attn_norm, self.cfg.rms_eps, d, &mut norm_buf);
            act_q8.quantize(&norm_buf, seq_len, d);
            matmul_q8(&act_q8, &layer.attn_q, &mut q_buf, self.num_threads);
            matmul_q8(&act_q8, &layer.attn_k, &mut k_buf, self.num_threads);
            matmul_q8(&act_q8, &layer.attn_v, &mut v_buf, self.num_threads);

            let rope = if layer.is_swa { &rope_swa } else { &rope_full };
            apply_qk_norm_and_rope(
                &mut q_buf,
                seq_len,
                self.cfg.n_heads,
                self.cfg.head_dim,
                &layer.attn_q_norm,
                self.cfg.rms_eps,
                rope,
                attn_scale,
            );
            apply_qk_norm_and_rope(
                &mut k_buf,
                seq_len,
                self.cfg.n_kv_heads,
                self.cfg.head_dim,
                &layer.attn_k_norm,
                self.cfg.rms_eps,
                rope,
                1.0,
            );

            bidirectional_gqa_attention(
                &q_buf,
                &k_buf,
                &v_buf,
                seq_len,
                self.cfg.n_heads,
                self.cfg.n_kv_heads,
                self.cfg.head_dim,
                layer.is_swa.then_some(self.cfg.sliding_window),
                &mut scores,
                &mut ctx_buf,
            );

            act_q8.quantize(&ctx_buf, seq_len, q_dim);
            matmul_q8(&act_q8, &layer.attn_output, &mut proj_buf, self.num_threads);
            rms_norm_add_residual(
                &proj_buf,
                &layer.post_attn_norm,
                self.cfg.rms_eps,
                d,
                &mut x,
            );

            // --- GeGLU FFN ---
            rms_norm_rows(&x, &layer.ffn_norm, self.cfg.rms_eps, d, &mut norm_buf);
            act_q8.quantize(&norm_buf, seq_len, d);
            matmul_q8(&act_q8, &layer.ffn_gate, &mut gate_buf, self.num_threads);
            matmul_q8(&act_q8, &layer.ffn_up, &mut up_buf, self.num_threads);
            for (g, &u) in gate_buf.iter_mut().zip(up_buf.iter()) {
                *g = gelu_tanh(*g) * u;
            }
            act_q8.quantize(&gate_buf, seq_len, ffn);
            matmul_q8(&act_q8, &layer.ffn_down, &mut proj_buf, self.num_threads);
            rms_norm_add_residual(&proj_buf, &layer.post_ffw_norm, self.cfg.rms_eps, d, &mut x);
        }

        // 2. Final output_norm + Mean pooling across all sequence tokens.
        rms_norm_rows(&x, &self.output_norm, self.cfg.rms_eps, d, &mut norm_buf);
        let mut pooled = vec![0.0f32; d];
        let inv_seq = 1.0 / (seq_len as f32);
        for pos in 0..seq_len {
            let row = &norm_buf[pos * d..(pos + 1) * d];
            for (p, &v) in pooled.iter_mut().zip(row.iter()) {
                *p += v;
            }
        }
        for p in pooled.iter_mut() {
            *p *= inv_seq;
        }

        // 3. SentenceTransformers linear projection heads (dense_2 -> dense_3).
        let mut out = if let (Some(d2), Some(d3)) = (&self.dense_2, &self.dense_3) {
            let mut mid = vec![0.0f32; self.cfg.dense_2_out];
            let mut single_act = Q8Activations::new(1, d.max(self.cfg.dense_2_out));
            single_act.quantize(&pooled, 1, d);
            matmul_q8(&single_act, d2, &mut mid, self.num_threads);
            let mut projected = vec![0.0f32; d];
            single_act.quantize(&mid, 1, self.cfg.dense_2_out);
            matmul_q8(&single_act, d3, &mut projected, self.num_threads);
            projected
        } else {
            pooled
        };

        // 4. L2 normalize + Matryoshka truncation.
        crate::l2_normalize(&mut out);
        Ok(crate::mrl_truncate(out, output_dim))
    }
}

struct RopeTable {
    half: usize,
    cos: Vec<f32>,
    sin: Vec<f32>,
}

impl RopeTable {
    fn new(seq_len: usize, head_dim: usize, freq_base: f32) -> Self {
        let half = head_dim / 2;
        let inv_freqs: Vec<f32> = (0..half)
            .map(|i| freq_base.powf(-2.0 * (i as f32) / (head_dim as f32)))
            .collect();
        let mut cos = Vec::with_capacity(seq_len * half);
        let mut sin = Vec::with_capacity(seq_len * half);
        for pos in 0..seq_len {
            let p = pos as f32;
            for &inv_f in &inv_freqs {
                let angle = p * inv_f;
                let (s, c) = angle.sin_cos();
                cos.push(c);
                sin.push(s);
            }
        }
        Self { half, cos, sin }
    }
}

#[inline]
fn gelu_tanh(x: f32) -> f32 {
    const SQRT_2_OVER_PI: f32 = 0.797_884_6;
    0.5 * x * (1.0 + (SQRT_2_OVER_PI * (x + 0.044_715 * x * x * x)).tanh())
}

fn rms_norm_rows(src: &[f32], weight: &[f32], eps: f32, dim: usize, dst: &mut [f32]) {
    let inv_dim = 1.0 / (dim as f32);
    for (s_row, d_row) in src.chunks_exact(dim).zip(dst.chunks_exact_mut(dim)) {
        let mut ss = 0.0f32;
        for &v in s_row {
            ss += v * v;
        }
        let scale = 1.0 / (ss * inv_dim + eps).sqrt();
        for ((d, &s), &w) in d_row.iter_mut().zip(s_row.iter()).zip(weight.iter()) {
            *d = s * scale * w;
        }
    }
}

fn rms_norm_add_residual(src: &[f32], weight: &[f32], eps: f32, dim: usize, residual: &mut [f32]) {
    let inv_dim = 1.0 / (dim as f32);
    for (s_row, r_row) in src.chunks_exact(dim).zip(residual.chunks_exact_mut(dim)) {
        let mut ss = 0.0f32;
        for &v in s_row {
            ss += v * v;
        }
        let scale = 1.0 / (ss * inv_dim + eps).sqrt();
        for ((r, &s), &w) in r_row.iter_mut().zip(s_row.iter()).zip(weight.iter()) {
            *r += s * scale * w;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_qk_norm_and_rope(
    buf: &mut [f32],
    seq_len: usize,
    n_heads: usize,
    head_dim: usize,
    norm_w: &[f32],
    eps: f32,
    rope: &RopeTable,
    post_scale: f32,
) {
    let inv_hd = 1.0 / (head_dim as f32);
    let half = rope.half;
    for pos in 0..seq_len {
        let cos = &rope.cos[pos * half..(pos + 1) * half];
        let sin = &rope.sin[pos * half..(pos + 1) * half];
        for h in 0..n_heads {
            let base = (pos * n_heads + h) * head_dim;
            let head = &mut buf[base..base + head_dim];
            let mut ss = 0.0f32;
            for &v in head.iter() {
                ss += v * v;
            }
            let rms = 1.0 / (ss * inv_hd + eps).sqrt();
            for (v, &w) in head.iter_mut().zip(norm_w.iter()) {
                *v = *v * rms * w;
            }
            // NeoX split-half rotation + optional attention scale.
            for i in 0..half {
                let x0 = head[i];
                let x1 = head[i + half];
                let c = cos[i];
                let s = sin[i];
                head[i] = (x0 * c - x1 * s) * post_scale;
                head[i + half] = (x0 * s + x1 * c) * post_scale;
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn bidirectional_gqa_attention(
    q: &[f32],
    k: &[f32],
    v: &[f32],
    seq_len: usize,
    n_heads: usize,
    n_kv_heads: usize,
    head_dim: usize,
    sliding_window: Option<usize>,
    scores: &mut [f32],
    out: &mut [f32],
) {
    let heads_per_kv = n_heads / n_kv_heads;
    out.fill(0.0);

    for pos_q in 0..seq_len {
        let (win_start, win_end) = match sliding_window {
            Some(win) => (
                pos_q.saturating_sub(win.saturating_sub(1)),
                (pos_q + win).min(seq_len),
            ),
            None => (0, seq_len),
        };
        for h in 0..n_heads {
            let kv_h = h / heads_per_kv;
            let q_vec = &q[(pos_q * n_heads + h) * head_dim..(pos_q * n_heads + h + 1) * head_dim];

            let mut max_score = f32::NEG_INFINITY;
            for pos_k in win_start..win_end {
                let k_vec = &k[(pos_k * n_kv_heads + kv_h) * head_dim
                    ..(pos_k * n_kv_heads + kv_h + 1) * head_dim];
                let mut dot = 0.0f32;
                for (&a, &b) in q_vec.iter().zip(k_vec.iter()) {
                    dot += a * b;
                }
                scores[pos_k] = dot;
                if dot > max_score {
                    max_score = dot;
                }
            }

            let mut sum_exp = 0.0f32;
            for score in &mut scores[win_start..win_end] {
                let e = (*score - max_score).exp();
                *score = e;
                sum_exp += e;
            }
            let inv_sum = if sum_exp > 0.0 { 1.0 / sum_exp } else { 0.0 };

            let o_vec =
                &mut out[(pos_q * n_heads + h) * head_dim..(pos_q * n_heads + h + 1) * head_dim];
            for pos_k in win_start..win_end {
                let prob = scores[pos_k] * inv_sum;
                let v_vec = &v[(pos_k * n_kv_heads + kv_h) * head_dim
                    ..(pos_k * n_kv_heads + kv_h + 1) * head_dim];
                for (o, &vv) in o_vec.iter_mut().zip(v_vec.iter()) {
                    *o += prob * vv;
                }
            }
        }
    }
}

struct Q8Activations {
    rows: usize,
    cols: usize,
    blocks_per_row: usize,
    scales: Vec<f32>,
    quants: Vec<i8>,
}

impl Q8Activations {
    fn new(max_rows: usize, max_cols: usize) -> Self {
        Self {
            rows: 0,
            cols: 0,
            blocks_per_row: 0,
            scales: Vec::with_capacity(max_rows * (max_cols / Q8_BLOCK)),
            quants: Vec::with_capacity(max_rows * max_cols),
        }
    }

    fn quantize(&mut self, src: &[f32], rows: usize, cols: usize) {
        self.rows = rows;
        self.cols = cols;
        self.blocks_per_row = cols / Q8_BLOCK;
        self.scales.clear();
        self.quants.clear();
        for row in src[..rows * cols].chunks_exact(cols) {
            quantize_f32_to_q8_row(row, &mut self.scales, &mut self.quants);
        }
    }
}

/// Fixed-width 32-element `i8 × i8 -> i32` dot product that LLVM auto-vectorizes
/// into NEON `smlal`/`sdot` and x86 AVX2 instructions without `unsafe`.
#[inline(always)]
fn dot_q8_block(a: &[i8], b: &[i8]) -> i32 {
    let a: &[i8; Q8_BLOCK] = a.try_into().expect("32-elem Q8 block");
    let b: &[i8; Q8_BLOCK] = b.try_into().expect("32-elem Q8 block");
    let mut acc = 0i32;
    for i in 0..Q8_BLOCK {
        acc += (a[i] as i32) * (b[i] as i32);
    }
    acc
}

/// Compute `out [T, N] = act [T, K] @ w^T [N, K]` using quantized Q8_0 blocks.
fn matmul_q8(act: &Q8Activations, w: &Q8Matrix, out: &mut [f32], num_threads: usize) {
    let t = act.rows;
    let n = w.rows;
    let k = w.cols;
    let bpr = w.blocks_per_row;
    debug_assert_eq!(act.cols, k);
    debug_assert_eq!(out.len(), t * n);

    let total_work = t * n * k;
    let workers = if num_threads <= 1 || t <= 1 || total_work < 2_000_000 {
        1
    } else {
        num_threads.min(t)
    };

    if workers == 1 {
        matmul_q8_token_slice(act, w, 0, t, out);
        return;
    }

    let chunk_tokens = t.div_ceil(workers);
    std::thread::scope(|s| {
        let mut remaining = out;
        let mut start = 0usize;
        while start < t {
            let end = (start + chunk_tokens).min(t);
            let count = end - start;
            let (slice, rest) = remaining.split_at_mut(count * n);
            remaining = rest;
            s.spawn(move || {
                matmul_q8_token_slice(act, w, start, end, slice);
            });
            start = end;
        }
    });
    let _ = bpr;
}

fn matmul_q8_token_slice(
    act: &Q8Activations,
    w: &Q8Matrix,
    tok_start: usize,
    tok_end: usize,
    out_slice: &mut [f32],
) {
    let n = w.rows;
    let k = w.cols;
    let bpr = w.blocks_per_row;

    // 4-output-row tiled kernel reuses each loaded activation row 4× in registers.
    for (local_t, tok) in (tok_start..tok_end).enumerate() {
        let aq = &act.quants[tok * k..(tok + 1) * k];
        let asc = &act.scales[tok * bpr..(tok + 1) * bpr];
        let out_row = &mut out_slice[local_t * n..(local_t + 1) * n];

        let mut r = 0usize;
        while r + 4 <= n {
            let wq0 = &w.quants[r * k..(r + 1) * k];
            let wq1 = &w.quants[(r + 1) * k..(r + 2) * k];
            let wq2 = &w.quants[(r + 2) * k..(r + 3) * k];
            let wq3 = &w.quants[(r + 3) * k..(r + 4) * k];
            let ws0 = &w.scales[r * bpr..(r + 1) * bpr];
            let ws1 = &w.scales[(r + 1) * bpr..(r + 2) * bpr];
            let ws2 = &w.scales[(r + 2) * bpr..(r + 3) * bpr];
            let ws3 = &w.scales[(r + 3) * bpr..(r + 4) * bpr];

            let (mut s0, mut s1, mut s2, mut s3) = (0.0f32, 0.0f32, 0.0f32, 0.0f32);
            for b in 0..bpr {
                let off = b * Q8_BLOCK;
                let a_blk = &aq[off..off + Q8_BLOCK];
                let a_sc = asc[b];
                s0 += (dot_q8_block(a_blk, &wq0[off..off + Q8_BLOCK]) as f32) * a_sc * ws0[b];
                s1 += (dot_q8_block(a_blk, &wq1[off..off + Q8_BLOCK]) as f32) * a_sc * ws1[b];
                s2 += (dot_q8_block(a_blk, &wq2[off..off + Q8_BLOCK]) as f32) * a_sc * ws2[b];
                s3 += (dot_q8_block(a_blk, &wq3[off..off + Q8_BLOCK]) as f32) * a_sc * ws3[b];
            }
            out_row[r] = s0;
            out_row[r + 1] = s1;
            out_row[r + 2] = s2;
            out_row[r + 3] = s3;
            r += 4;
        }
        while r < n {
            let wq = &w.quants[r * k..(r + 1) * k];
            let ws = &w.scales[r * bpr..(r + 1) * bpr];
            let mut sum = 0.0f32;
            for b in 0..bpr {
                let off = b * Q8_BLOCK;
                sum += (dot_q8_block(&aq[off..off + Q8_BLOCK], &wq[off..off + Q8_BLOCK]) as f32)
                    * asc[b]
                    * ws[b];
            }
            out_row[r] = sum;
            r += 1;
        }
    }
}
