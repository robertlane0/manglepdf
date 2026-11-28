//! Encoders for the stream filters and sample packing the image fixtures use.
//!
//! Everything here is integer arithmetic, so the bytes come out identical on every platform,
//! and no hash-ordered container is ever iterated. Loops index buffers this file sized
//! itself (as `writer.rs` does), and several walk parallel arrays by position, which an
//! iterator chain would only obscure.
// The single-letter names are the standards' own (x, y, w, h, a0, b1 ...).
#![allow(
    clippy::indexing_slicing,
    clippy::many_single_char_names,
    clippy::needless_range_loop
)]

use std::collections::HashMap;

/// A most-significant-bit-first bit writer, shared by LZW, CCITT and the JBIG2 fixtures.
pub(crate) struct BitsMsb {
    out: Vec<u8>,
    acc: u32,
    n: u32,
}

impl BitsMsb {
    pub(crate) fn new() -> Self {
        Self {
            out: Vec::new(),
            acc: 0,
            n: 0,
        }
    }

    pub(crate) fn put(&mut self, value: u32, count: u32) {
        self.acc = (self.acc << count) | (value & ((1u32 << count) - 1));
        self.n += count;
        while self.n >= 8 {
            self.out.push(((self.acc >> (self.n - 8)) & 0xFF) as u8);
            self.n -= 8;
        }
        self.acc &= (1u32 << self.n) - 1;
    }

    /// Write a code given as a string of `0` and `1` characters.
    pub(crate) fn put_str(&mut self, bits: &str) {
        for ch in bits.bytes() {
            self.put(u32::from(ch == b'1'), 1);
        }
    }

    /// Pad with zero bits up to the next byte boundary.
    pub(crate) fn align(&mut self) {
        if self.n > 0 {
            self.put(0, 8 - self.n);
        }
    }

    pub(crate) fn bit_len(&self) -> usize {
        self.out.len() * 8 + self.n as usize
    }

    pub(crate) fn finish(mut self) -> Vec<u8> {
        self.align();
        self.out
    }
}

/// A small deterministic generator for the noise in the test pictures (xorshift64*).
pub(crate) struct Rng(u64);

impl Rng {
    pub(crate) fn new(seed: u64) -> Self {
        Self(seed | 1)
    }

    pub(crate) fn next_u32(&mut self) -> u32 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        (self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 32) as u32
    }
}

// ---------------------------------------------------------------- Flate

struct BitsLsb {
    out: Vec<u8>,
    acc: u32,
    n: u32,
}

impl BitsLsb {
    fn put(&mut self, value: u32, count: u32) {
        self.acc |= value << self.n;
        self.n += count;
        while self.n >= 8 {
            self.out.push((self.acc & 0xFF) as u8);
            self.acc >>= 8;
            self.n -= 8;
        }
    }

    /// Huffman codes are packed most significant bit first inside a little-endian stream.
    fn put_code(&mut self, code: u32, len: u32) {
        let mut rev = 0;
        for i in 0..len {
            rev |= ((code >> i) & 1) << (len - 1 - i);
        }
        self.put(rev, len);
    }
}

const LEN_BASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];
const LEN_EXTRA: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];
const DIST_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];
const DIST_EXTRA: [u8; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];

fn put_symbol(w: &mut BitsLsb, sym: u32) {
    match sym {
        0..=143 => w.put_code(0x30 + sym, 8),
        144..=255 => w.put_code(0x190 + sym - 144, 9),
        256..=279 => w.put_code(sym - 256, 7),
        _ => w.put_code(0xC0 + sym - 280, 8),
    }
}

fn put_match(w: &mut BitsLsb, len: usize, dist: usize) {
    let mut li = 28;
    for i in 0..29 {
        if usize::from(LEN_BASE[i]) > len {
            li = i - 1;
            break;
        }
    }
    put_symbol(w, 257 + li as u32);
    w.put(
        (len - usize::from(LEN_BASE[li])) as u32,
        u32::from(LEN_EXTRA[li]),
    );
    let mut di = 29;
    for i in 0..30 {
        if usize::from(DIST_BASE[i]) > dist {
            di = i - 1;
            break;
        }
    }
    w.put_code(di as u32, 5);
    w.put(
        (dist - usize::from(DIST_BASE[di])) as u32,
        u32::from(DIST_EXTRA[di]),
    );
}

const HASH_SIZE: usize = 1 << 15;

fn hash3(data: &[u8], i: usize) -> usize {
    ((usize::from(data[i]) << 10) ^ (usize::from(data[i + 1]) << 5) ^ usize::from(data[i + 2]))
        & (HASH_SIZE - 1)
}

fn insert_hash(data: &[u8], head: &mut [usize], prev: &mut [usize], p: usize) {
    if p + 2 < data.len() {
        let h = hash3(data, p);
        prev[p] = head[h];
        head[h] = p;
    }
}

fn adler32(data: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    for &byte in data {
        a = (a + u32::from(byte)) % 65521;
        b = (b + a) % 65521;
    }
    (b << 16) | a
}

/// A zlib stream: one fixed-Huffman block with greedy LZ77 matching. Not small, but real
/// compression, so the decoder's length and distance paths are exercised.
pub(crate) fn zlib(data: &[u8]) -> Vec<u8> {
    let mut w = BitsLsb {
        out: vec![0x78, 0x01],
        acc: 0,
        n: 0,
    };
    w.put(1, 1);
    w.put(1, 2);
    let mut head = vec![usize::MAX; HASH_SIZE];
    let mut prev = vec![usize::MAX; data.len()];
    let mut i = 0;
    while i < data.len() {
        let (mut best_len, mut best_dist) = (0, 0);
        if i + 2 < data.len() {
            let mut cand = head[hash3(data, i)];
            let mut tries = 0;
            while cand != usize::MAX && i - cand <= 32768 && tries < 48 {
                let mut l = 0;
                while l < 258 && i + l < data.len() && data[cand + l] == data[i + l] {
                    l += 1;
                }
                if l > best_len {
                    best_len = l;
                    best_dist = i - cand;
                    if l == 258 {
                        break;
                    }
                }
                cand = prev[cand];
                tries += 1;
            }
        }
        if best_len >= 3 {
            put_match(&mut w, best_len, best_dist);
            for k in 0..best_len {
                insert_hash(data, &mut head, &mut prev, i + k);
            }
            i += best_len;
        } else {
            put_symbol(&mut w, u32::from(data[i]));
            insert_hash(data, &mut head, &mut prev, i);
            i += 1;
        }
    }
    put_symbol(&mut w, 256);
    if w.n > 0 {
        w.out.push((w.acc & 0xFF) as u8);
    }
    let mut out = w.out;
    out.extend_from_slice(&adler32(data).to_be_bytes());
    out
}

// ---------------------------------------------------------------- LZW

/// PDF/TIFF LZW, most significant bit first, codes of 9 to 12 bits. `early_change` is the
/// `/EarlyChange` parameter (1 by default): the code width grows one entry early.
pub(crate) fn lzw(data: &[u8], early_change: u32) -> Vec<u8> {
    let mut w = BitsMsb::new();
    let mut table: HashMap<(u16, u8), u16> = HashMap::new();
    let mut next: u32 = 258;
    let mut width: u32 = 9;
    w.put(256, width);
    let mut cur: Option<u16> = None;
    for &b in data {
        let Some(prefix) = cur else {
            cur = Some(u16::from(b));
            continue;
        };
        if let Some(&code) = table.get(&(prefix, b)) {
            cur = Some(code);
            continue;
        }
        w.put(u32::from(prefix), width);
        table.insert((prefix, b), next as u16);
        next += 1;
        // The encoder runs one table entry ahead of the decoder, hence the `>`.
        if next + early_change > (1 << width) && width < 12 {
            width += 1;
        }
        if next >= 4094 {
            w.put(256, width);
            table.clear();
            next = 258;
            width = 9;
        }
        cur = Some(u16::from(b));
    }
    if let Some(p) = cur {
        w.put(u32::from(p), width);
    }
    // After the last code the decoder has caught up, so the end-of-data code can need one
    // more bit than the lead-by-one rule above gave it.
    if next + early_change >= (1 << width) && width < 12 {
        width += 1;
    }
    w.put(257, width);
    w.finish()
}

// ---------------------------------------------------------------- RunLength, ASCII85

pub(crate) fn run_length(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < data.len() {
        let mut run = 1;
        while i + run < data.len() && data[i + run] == data[i] && run < 128 {
            run += 1;
        }
        if run >= 2 {
            out.push((257 - run) as u8);
            out.push(data[i]);
            i += run;
        } else {
            let start = i;
            let mut j = i;
            while j < data.len() && j - start < 128 {
                if j + 1 < data.len() && data[j] == data[j + 1] {
                    break;
                }
                j += 1;
            }
            if j == start {
                j = start + 1;
            }
            out.push((j - start - 1) as u8);
            out.extend_from_slice(&data[start..j]);
            i = j;
        }
    }
    out.push(128);
    out
}

pub(crate) fn ascii85(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    for chunk in data.chunks(4) {
        let mut v: u32 = 0;
        for k in 0..4 {
            v = (v << 8) | u32::from(chunk.get(k).copied().unwrap_or(0));
        }
        if chunk.len() == 4 && v == 0 {
            out.push(b'z');
            continue;
        }
        let mut digits = [0u8; 5];
        let mut t = v;
        for d in (0..5).rev() {
            digits[d] = (t % 85) as u8 + 33;
            t /= 85;
        }
        out.extend_from_slice(&digits[..=chunk.len()]);
    }
    out.extend_from_slice(b"~>");
    out
}

// ---------------------------------------------------------------- predictors

fn paeth(a: u8, b: u8, c: u8) -> u8 {
    let (ia, ib, ic) = (i32::from(a), i32::from(b), i32::from(c));
    let p = ia + ib - ic;
    let (pa, pb, pc) = ((p - ia).abs(), (p - ib).abs(), (p - ic).abs());
    if pa <= pb && pa <= pc {
        a
    } else if pb <= pc {
        b
    } else {
        c
    }
}

fn filter_row(kind: u8, row: &[u8], prev: &[u8], bpp: usize) -> Vec<u8> {
    (0..row.len())
        .map(|i| {
            let a = if i >= bpp { row[i - bpp] } else { 0 };
            let b = prev[i];
            let c = if i >= bpp { prev[i - bpp] } else { 0 };
            let x = row[i];
            match kind {
                1 => x.wrapping_sub(a),
                2 => x.wrapping_sub(b),
                3 => x.wrapping_sub(u8::midpoint(a, b)),
                4 => x.wrapping_sub(paeth(a, b, c)),
                _ => x,
            }
        })
        .collect()
}

/// PNG predictors 10 to 14 (None, Sub, Up, Average, Paeth) and 15 (the cheapest per row).
pub(crate) fn png_predict(data: &[u8], row_bytes: usize, bpp: usize, predictor: u32) -> Vec<u8> {
    let rows = data.len() / row_bytes;
    let zero = vec![0u8; row_bytes];
    let mut out = Vec::with_capacity(data.len() + rows);
    for r in 0..rows {
        let row = &data[r * row_bytes..(r + 1) * row_bytes];
        let prev: &[u8] = if r == 0 {
            &zero
        } else {
            &data[(r - 1) * row_bytes..r * row_bytes]
        };
        let kind = match predictor {
            10..=14 => (predictor - 10) as u8,
            _ => (0..5u8)
                .min_by_key(|&k| {
                    filter_row(k, row, prev, bpp)
                        .iter()
                        .map(|&b| i32::from(b as i8).abs())
                        .sum::<i32>()
                })
                .unwrap_or(0),
        };
        out.push(kind);
        out.extend(filter_row(kind, row, prev, bpp));
    }
    out
}

/// Pack one row of samples, `bpc` bits each, most significant bit first, zero padded.
pub(crate) fn pack_row(samples: &[u32], bpc: usize) -> Vec<u8> {
    let mut out = vec![0u8; (samples.len() * bpc).div_ceil(8)];
    let mut bit = 0;
    for &s in samples {
        for k in (0..bpc).rev() {
            if (s >> k) & 1 == 1 {
                out[bit / 8] |= 0x80 >> (bit % 8);
            }
            bit += 1;
        }
    }
    out
}

pub(crate) fn unpack_row(row: &[u8], count: usize, bpc: usize) -> Vec<u32> {
    let mut out = Vec::with_capacity(count);
    let mut bit = 0;
    for _ in 0..count {
        let mut v = 0u32;
        for _ in 0..bpc {
            v = (v << 1) | u32::from((row[bit / 8] >> (7 - bit % 8)) & 1);
            bit += 1;
        }
        out.push(v);
    }
    out
}

/// TIFF predictor 2: each sample minus the one `colors` samples to its left.
pub(crate) fn tiff_predict(data: &[u8], columns: usize, colors: usize, bpc: usize) -> Vec<u8> {
    let row_bytes = (columns * colors * bpc).div_ceil(8);
    let mask = (1u32 << bpc) - 1;
    let mut out = Vec::with_capacity(data.len());
    for row in data.chunks(row_bytes) {
        let mut s = unpack_row(row, columns * colors, bpc);
        for i in (colors..s.len()).rev() {
            s[i] = s[i].wrapping_sub(s[i - colors]) & mask;
        }
        out.extend(pack_row(&s, bpc));
    }
    out
}
