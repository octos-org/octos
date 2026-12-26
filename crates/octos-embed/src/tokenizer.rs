//! Pure-Rust SentencePiece BPE tokenizer matching llama.cpp `llm_tokenizer_spm_session`.
//!
//! Reads `tokenizer.ggml.{tokens,scores,token_type}` directly from the GGUF header,
//! replaces ASCII spaces with `▁` (U+2581), merges adjacent symbols by highest
//! score via a priority queue, and falls back to `<0xHH>` byte tokens for unknown
//! UTF-8 sequences.

use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap};

use eyre::{Result, bail};

use crate::gguf::{GgufFile, MetaValue};

const TOKEN_TYPE_BYTE: i32 = 6;
const TOKEN_TYPE_CONTROL: i32 = 3;
const SPIECE_UNDERLINE: &str = "\u{2581}";

pub(crate) struct SpmTokenizer {
    /// Normal/user token text -> (token_id, score).
    vocab: HashMap<String, (u32, f32)>,
    /// UTF-8 byte fallback table `<0x00>`..`<0xFF>` -> token_id.
    byte_tokens: [Option<u32>; 256],
    bos_id: u32,
    eos_id: u32,
    unk_id: u32,
    add_bos: bool,
    add_eos: bool,
    add_space_prefix: bool,
}

#[derive(Clone, Copy)]
struct Symbol {
    start: usize,
    len: usize,
    prev: Option<usize>,
    next: Option<usize>,
}

#[derive(Clone, Copy)]
struct Bigram {
    left: usize,
    right: usize,
    size: usize,
    score: f32,
}

impl PartialEq for Bigram {
    fn eq(&self, other: &Self) -> bool {
        self.score.to_bits() == other.score.to_bits() && self.left == other.left
    }
}

impl Eq for Bigram {}

impl PartialOrd for Bigram {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Bigram {
    fn cmp(&self, other: &Self) -> Ordering {
        // Higher score wins; ties broken by leftmost symbol index (matches llama.cpp).
        self.score
            .total_cmp(&other.score)
            .then_with(|| other.left.cmp(&self.left))
    }
}

impl SpmTokenizer {
    pub(crate) fn from_gguf(gguf: &GgufFile) -> Result<Self> {
        let tokens = match gguf.metadata.get("tokenizer.ggml.tokens") {
            Some(MetaValue::StringArray(v)) => v,
            _ => bail!("GGUF missing tokenizer.ggml.tokens"),
        };
        let scores = match gguf.metadata.get("tokenizer.ggml.scores") {
            Some(MetaValue::F32Array(v)) => v,
            _ => bail!("GGUF missing tokenizer.ggml.scores"),
        };
        let types = match gguf.metadata.get("tokenizer.ggml.token_type") {
            Some(MetaValue::I32Array(v)) => Some(v.as_slice()),
            _ => None,
        };
        if tokens.len() != scores.len() {
            bail!(
                "tokenizer tokens ({}) and scores ({}) length mismatch",
                tokens.len(),
                scores.len()
            );
        }

        let mut vocab = HashMap::with_capacity(tokens.len());
        let mut byte_tokens = [None; 256];
        for (idx, (tok, &score)) in tokens.iter().zip(scores.iter()).enumerate() {
            let id = idx as u32;
            let ttype = types.and_then(|t| t.get(idx).copied()).unwrap_or(1);
            if ttype == TOKEN_TYPE_BYTE {
                if let Some(byte) = parse_byte_token(tok) {
                    byte_tokens[byte as usize] = Some(id);
                }
                continue;
            }
            if ttype == TOKEN_TYPE_CONTROL {
                continue;
            }
            vocab.entry(tok.clone()).or_insert((id, score));
        }

        let bos_id = gguf.meta_u32("tokenizer.ggml.bos_token_id").unwrap_or(2);
        let eos_id = gguf.meta_u32("tokenizer.ggml.eos_token_id").unwrap_or(1);
        let unk_id = gguf
            .meta_u32("tokenizer.ggml.unknown_token_id")
            .unwrap_or(3);
        let add_bos = gguf
            .meta_bool("tokenizer.ggml.add_bos_token")
            .unwrap_or(true);
        let add_eos = gguf
            .meta_bool("tokenizer.ggml.add_eos_token")
            .unwrap_or(false);
        let add_space_prefix = gguf
            .meta_bool("tokenizer.ggml.add_space_prefix")
            .unwrap_or(false);

        Ok(Self {
            vocab,
            byte_tokens,
            bos_id,
            eos_id,
            unk_id,
            add_bos,
            add_eos,
            add_space_prefix,
        })
    }

    /// Encode plain text into token ids, applying BOS/EOS per GGUF metadata and
    /// truncating cleanly to `max_tokens`.
    pub(crate) fn encode(&self, text: &str, max_tokens: usize) -> Vec<u32> {
        let mut out = Vec::with_capacity(text.len() / 2 + 4);
        if self.add_bos {
            out.push(self.bos_id);
        }

        if !text.is_empty() {
            let mut normalized = String::with_capacity(text.len() + 8);
            if self.add_space_prefix && !text.starts_with(' ') {
                normalized.push_str(SPIECE_UNDERLINE);
            }
            for ch in text.chars() {
                if ch == ' ' {
                    normalized.push_str(SPIECE_UNDERLINE);
                } else {
                    normalized.push(ch);
                }
            }
            self.encode_spm_chunk(&normalized, &mut out);
        }

        if self.add_eos {
            if max_tokens > 0 && out.len() >= max_tokens {
                out.truncate(max_tokens - 1);
            }
            out.push(self.eos_id);
        } else if max_tokens > 0 && out.len() > max_tokens {
            out.truncate(max_tokens);
        }

        out
    }

    fn encode_spm_chunk(&self, text: &str, out: &mut Vec<u32>) {
        let mut symbols = Vec::with_capacity(text.chars().count());
        for (start, ch) in text.char_indices() {
            let idx = symbols.len();
            symbols.push(Symbol {
                start,
                len: ch.len_utf8(),
                prev: idx.checked_sub(1),
                next: None,
            });
            if idx > 0 {
                symbols[idx - 1].next = Some(idx);
            }
        }
        if symbols.is_empty() {
            return;
        }

        let mut heap: BinaryHeap<Bigram> = BinaryHeap::new();
        let try_push =
            |left: usize, right: usize, symbols: &[Symbol], heap: &mut BinaryHeap<Bigram>| {
                let ls = symbols[left];
                let rs = symbols[right];
                if ls.len == 0 || rs.len == 0 {
                    return;
                }
                let size = ls.len + rs.len;
                let piece = &text[ls.start..ls.start + size];
                if let Some(&(_, score)) = self.vocab.get(piece) {
                    heap.push(Bigram {
                        left,
                        right,
                        size,
                        score,
                    });
                }
            };

        for i in 1..symbols.len() {
            try_push(i - 1, i, &symbols, &mut heap);
        }

        while let Some(bg) = heap.pop() {
            let ls = symbols[bg.left];
            let rs = symbols[bg.right];
            if ls.len == 0 || rs.len == 0 || ls.len + rs.len != bg.size {
                continue;
            }
            symbols[bg.left].len += rs.len;
            symbols[bg.right].len = 0;
            symbols[bg.left].next = rs.next;
            if let Some(rn) = rs.next {
                symbols[rn].prev = Some(bg.left);
            }
            if let Some(lp) = symbols[bg.left].prev {
                try_push(lp, bg.left, &symbols, &mut heap);
            }
            if let Some(rn) = symbols[bg.left].next {
                try_push(bg.left, rn, &symbols, &mut heap);
            }
        }

        let mut cur = Some(0usize);
        while let Some(idx) = cur {
            let sym = symbols[idx];
            let piece = &text[sym.start..sym.start + sym.len];
            if let Some(&(id, _)) = self.vocab.get(piece) {
                out.push(id);
            } else {
                for &b in piece.as_bytes() {
                    out.push(self.byte_tokens[b as usize].unwrap_or(self.unk_id));
                }
            }
            cur = sym.next;
        }
    }
}

fn parse_byte_token(tok: &str) -> Option<u8> {
    let hex = tok.strip_prefix("<0x")?.strip_suffix('>')?;
    if hex.len() != 2 {
        return None;
    }
    u8::from_str_radix(hex, 16).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spm_bpe_merges_by_highest_score_and_falls_back_to_bytes() {
        let mut vocab = HashMap::new();
        vocab.insert("a".into(), (10, -100.0));
        vocab.insert("b".into(), (11, -100.0));
        vocab.insert("c".into(), (12, -100.0));
        vocab.insert("ab".into(), (20, -5.0));
        vocab.insert("bc".into(), (21, -2.0)); // higher score -> merges first
        vocab.insert("abc".into(), (22, -1.0));
        let mut byte_tokens = [None; 256];
        for b in 0..=255u8 {
            byte_tokens[b as usize] = Some(1000 + b as u32);
        }
        let tok = SpmTokenizer {
            vocab,
            byte_tokens,
            bos_id: 2,
            eos_id: 1,
            unk_id: 3,
            add_bos: true,
            add_eos: true,
            add_space_prefix: false,
        };
        assert_eq!(tok.encode("abc", 16), vec![2, 22, 1]);
        assert_eq!(tok.encode("z", 16), vec![2, 1000 + b'z' as u32, 1]);
        assert_eq!(tok.encode("abc", 2), vec![2, 1]);
    }
}
