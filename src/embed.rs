//! Local text embeddings: model2vec static model (potion-base-8M, MIT) with a BERT WordPiece tokenizer.
//! A sentence is the normalised mean of its token vectors, so one embedding costs microseconds on a Pi.
use anyhow::{ensure, Context, Result};
use std::collections::HashMap;
use std::path::Path;
use unicode_normalization::UnicodeNormalization;

pub const DIM: usize = 256;

pub struct Embedder {
    vocab: HashMap<String, u32>,
    w: Vec<f32>,
    unk: u32,
}

fn is_cjk(c: char) -> bool {
    matches!(c as u32, 0x4E00..=0x9FFF | 0x3400..=0x4DBF | 0x20000..=0x2A6DF | 0xF900..=0xFAFF)
}
fn is_punct(c: char) -> bool {
    c.is_ascii_punctuation() || (!c.is_alphanumeric() && !c.is_whitespace() && !c.is_ascii() && matches!(c as u32, 0xA1..=0xBF | 0x2010..=0x2027 | 0x2030..=0x205E | 0x3000..=0x303F))
}
fn is_mark(c: char) -> bool {
    matches!(c as u32, 0x300..=0x36F | 0x1AB0..=0x1AFF | 0x1DC0..=0x1DFF | 0x20D0..=0x20FF | 0xFE20..=0xFE2F)
}

impl Embedder {
    pub fn load(dir: &Path) -> Result<Embedder> {
        let raw = std::fs::read(dir.join("model.safetensors")).context("model.safetensors")?;
        ensure!(raw.len() > 8, "model file too short");
        let n = u64::from_le_bytes(raw[..8].try_into()?) as usize;
        ensure!(raw.len() > 8 + n, "bad header length");
        let head: serde_json::Value = serde_json::from_slice(&raw[8..8 + n])?;
        let e = &head["embeddings"];
        ensure!(e["dtype"] == "F32" && e["shape"][1] == DIM, "unexpected tensor layout {e}");
        let (a, b) = (e["data_offsets"][0].as_u64().context("offset")? as usize, e["data_offsets"][1].as_u64().context("offset")? as usize);
        let data = raw.get(8 + n + a..8 + n + b).context("tensor out of range")?;
        let w: Vec<f32> = data.chunks_exact(4).map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect();
        let tok: serde_json::Value = serde_json::from_slice(&std::fs::read(dir.join("tokenizer.json"))?)?;
        let vocab: HashMap<String, u32> = tok["model"]["vocab"].as_object().context("vocab")?.iter().map(|(k, v)| (k.clone(), v.as_u64().unwrap_or(0) as u32)).collect();
        let unk = *vocab.get("[UNK]").context("[UNK]")?;
        ensure!(vocab.values().all(|&i| (i as usize + 1) * DIM <= w.len()), "vocab larger than matrix");
        Ok(Embedder { vocab, w, unk })
    }

    fn tokens(&self, text: &str) -> Vec<u32> {
        let mut words: Vec<String> = Vec::new();
        let mut cur = String::new();
        for c in text.nfd().filter(|c| !is_mark(*c)).flat_map(|c| c.to_lowercase()) {
            if c.is_whitespace() {
                if !cur.is_empty() {
                    words.push(std::mem::take(&mut cur));
                }
            } else if c.is_control() {
            } else if is_punct(c) || is_cjk(c) {
                if !cur.is_empty() {
                    words.push(std::mem::take(&mut cur));
                }
                words.push(c.to_string());
            } else {
                cur.push(c);
            }
        }
        if !cur.is_empty() {
            words.push(cur);
        }
        let mut out = Vec::new();
        for w in words {
            let ch: Vec<char> = w.chars().collect();
            if ch.len() > 100 {
                continue;
            }
            let (mut i, mut got) = (0, Vec::new());
            while i < ch.len() {
                let mut j = ch.len();
                let hit = loop {
                    if j == i {
                        break None;
                    }
                    let s: String = if i > 0 { "##".chars().chain(ch[i..j].iter().copied()).collect() } else { ch[i..j].iter().collect() };
                    if let Some(&id) = self.vocab.get(&s) {
                        break Some(id);
                    }
                    j -= 1;
                };
                match hit {
                    Some(id) => {
                        got.push(id);
                        i = j;
                    }
                    None => {
                        got.clear();
                        break;
                    }
                }
            }
            out.extend(got.into_iter().filter(|&i| i != self.unk));
        }
        out
    }

    pub fn embed(&self, text: &str) -> [f32; DIM] {
        let mut v = [0f32; DIM];
        let t = self.tokens(text);
        for &id in t.iter().take(512) {
            let row = &self.w[id as usize * DIM..(id as usize + 1) * DIM];
            v.iter_mut().zip(row).for_each(|(a, b)| *a += b);
        }
        let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
        if n > 0.0 {
            v.iter_mut().for_each(|x| *x /= n);
        }
        v
    }

    /// Unit vector scaled to int8. Two quantised unit vectors dot to about 127² × cosine.
    pub fn embed_i8(&self, text: &str) -> [i8; DIM] {
        let v = self.embed(text);
        let mut q = [0i8; DIM];
        q.iter_mut().zip(&v).for_each(|(a, b)| *a = (b * 127.0).round().clamp(-127.0, 127.0) as i8);
        q
    }
}

#[inline]
pub fn dot(a: &[i8; DIM], b: &[i8; DIM]) -> i32 {
    a.iter().zip(b).map(|(x, y)| *x as i32 * *y as i32).sum()
}

#[cfg(test)]
mod tests {
    use super::*;
    /// Compares with vectors produced by the reference Python `model2vec` package (tests/embed_ref.json).
    #[test]
    fn matches_reference_vectors() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let Ok(e) = Embedder::load(&dir.join("model")) else {
            eprintln!("model not downloaded, skipped");
            return;
        };
        let r: Vec<(String, Vec<f32>)> = serde_json::from_str(&std::fs::read_to_string(dir.join("tests/embed_ref.json")).unwrap()).unwrap();
        for (t, want) in r {
            let cos: f32 = e.embed(&t).iter().zip(&want).map(|(a, b)| a * b).sum();
            assert!(cos > 0.9999, "{t}: cosine {cos}");
        }
    }
}
