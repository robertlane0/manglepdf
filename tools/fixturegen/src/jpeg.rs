//! A baseline JPEG encoder, for the fixtures. Written from ITU T.81.
//!
//! It makes what the decoder tests need and nothing more: 1, 3 or 4 components, optional
//! 4:2:0 subsampling of the first component's complement, and the Adobe APP14 marker with
//! any transform flag, which is how CMYK and YCCK files say what they hold.
//!
//! The DCT is an exact integer matrix product and the Huffman tables are a flat code (4 bits
//! for DC, 8 for AC), so the output is the same on every platform and the file is simple to
//! reason about. A flat table is a legal table; it is only larger.
// The single-letter names are the standards' own (x, y, w, h, a0, b1 ...).
#![allow(
    clippy::indexing_slicing,
    clippy::many_single_char_names,
    clippy::needless_range_loop
)]

use std::f64::consts::{FRAC_1_SQRT_2, PI};

pub(crate) struct Spec<'a> {
    pub(crate) width: usize,
    pub(crate) height: usize,
    /// One full-resolution plane per component, in the colour space the file stores.
    pub(crate) planes: &'a [Vec<u8>],
    /// Subsample components 1 and 2 by two in both directions (4:2:0).
    pub(crate) subsample_chroma: bool,
    /// The Adobe APP14 transform flag, if the marker is written.
    pub(crate) adobe: Option<u8>,
    pub(crate) jfif: bool,
    pub(crate) ids: &'a [u8],
    /// Use the chrominance quantisation table for components 1 and 2.
    pub(crate) chroma_tables: bool,
    pub(crate) quality: u32,
}

const LUMA_Q: [u8; 64] = [
    16, 11, 10, 16, 24, 40, 51, 61, 12, 12, 14, 19, 26, 58, 60, 55, 14, 13, 16, 24, 40, 57, 69, 56,
    14, 17, 22, 29, 51, 87, 80, 62, 18, 22, 37, 56, 68, 109, 103, 77, 24, 35, 55, 64, 81, 104, 113,
    92, 49, 64, 78, 87, 103, 121, 120, 101, 72, 92, 95, 98, 112, 100, 103, 99,
];
const CHROMA_Q: [u8; 64] = [
    17, 18, 24, 47, 99, 99, 99, 99, 18, 21, 26, 66, 99, 99, 99, 99, 24, 26, 56, 99, 99, 99, 99, 99,
    47, 66, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99,
    99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99,
];
const ZIGZAG: [usize; 64] = [
    0, 1, 8, 16, 9, 2, 3, 10, 17, 24, 32, 25, 18, 11, 4, 5, 12, 19, 26, 33, 40, 48, 41, 34, 27, 20,
    13, 6, 7, 14, 21, 28, 35, 42, 49, 56, 57, 50, 43, 36, 29, 22, 15, 23, 30, 37, 44, 51, 58, 59,
    52, 45, 38, 31, 39, 46, 53, 60, 61, 54, 47, 55, 62, 63,
];

/// Full-range JFIF RGB to YCbCr, in fixed point.
pub(crate) fn rgb_to_ycc(r: u8, g: u8, b: u8) -> (u8, u8, u8) {
    let (r, g, b) = (i32::from(r), i32::from(g), i32::from(b));
    let y = (77 * r + 150 * g + 29 * b + 128) >> 8;
    let cb = ((-43 * r - 85 * g + 128 * b + 128) >> 8) + 128;
    let cr = ((128 * r - 107 * g - 21 * b + 128) >> 8) + 128;
    (
        y.clamp(0, 255) as u8,
        cb.clamp(0, 255) as u8,
        cr.clamp(0, 255) as u8,
    )
}

fn dct_matrix() -> [[i64; 8]; 8] {
    let mut m = [[0i64; 8]; 8];
    for u in 0..8 {
        for x in 0..8 {
            let c = if u == 0 { FRAC_1_SQRT_2 } else { 1.0 };
            let v = 0.5 * c * ((2 * x + 1) as f64 * u as f64 * PI / 16.0).cos();
            m[u][x] = (v * 8192.0).round() as i64;
        }
    }
    m
}

fn fdct(block: &[i64; 64], m: &[[i64; 8]; 8]) -> [i64; 64] {
    let mut t = [[0i64; 8]; 8];
    for u in 0..8 {
        for x in 0..8 {
            let mut s = 0;
            for y in 0..8 {
                s += m[u][y] * block[y * 8 + x];
            }
            t[u][x] = s;
        }
    }
    let mut out = [0i64; 64];
    for u in 0..8 {
        for v in 0..8 {
            let mut s = 0;
            for x in 0..8 {
                s += t[u][x] * m[v][x];
            }
            out[u * 8 + v] = (s + (1 << 25)) >> 26;
        }
    }
    out
}

fn quantise(v: i64, q: i64) -> i32 {
    let r = if v >= 0 {
        (v + q / 2) / q
    } else {
        -((-v + q / 2) / q)
    };
    r.clamp(-2047, 2047) as i32
}

struct Bits {
    out: Vec<u8>,
    acc: u32,
    n: u32,
}

impl Bits {
    fn put(&mut self, code: u32, len: u32) {
        self.acc = (self.acc << len) | (code & ((1u32 << len) - 1));
        self.n += len;
        while self.n >= 8 {
            let b = ((self.acc >> (self.n - 8)) & 0xFF) as u8;
            self.out.push(b);
            if b == 0xFF {
                self.out.push(0);
            }
            self.n -= 8;
        }
        self.acc &= (1u32 << self.n) - 1;
    }

    fn flush(&mut self) {
        if self.n > 0 {
            let pad = 8 - self.n;
            self.put((1 << pad) - 1, pad);
        }
    }
}

fn nbits(v: u32) -> u32 {
    32 - v.leading_zeros()
}

fn put_value(w: &mut Bits, v: i32, size: u32) {
    if size == 0 {
        return;
    }
    let bits = if v >= 0 { v as u32 } else { (v - 1) as u32 };
    w.put(bits, size);
}

fn segment(out: &mut Vec<u8>, marker: u8, payload: &[u8]) {
    out.extend_from_slice(&[0xFF, marker]);
    out.extend_from_slice(&((payload.len() + 2) as u16).to_be_bytes());
    out.extend_from_slice(payload);
}

/// The 162 AC symbols a baseline scan can use, in ascending order: end of block, the
/// 16-zero run, and every run/size pair for sizes 1 to 10.
fn ac_symbols() -> Vec<u8> {
    let mut syms = vec![0x00u8];
    for run in 0..16u8 {
        for size in 1..=10u8 {
            syms.push((run << 4) | size);
        }
    }
    syms.push(0xF0);
    syms.sort_unstable();
    syms
}

pub(crate) fn encode(s: &Spec<'_>) -> Vec<u8> {
    let n = s.planes.len();
    let (maxh, maxv) = if s.subsample_chroma && n >= 3 {
        (2usize, 2usize)
    } else {
        (1, 1)
    };
    // Component 0 carries the 2x2 sampling factor; the others are the subsampled ones.
    let samp: Vec<(usize, usize)> = (0..n)
        .map(|c| if maxh == 2 && c == 0 { (2, 2) } else { (1, 1) })
        .collect();
    let mcus_x = s.width.div_ceil(8 * maxh);
    let mcus_y = s.height.div_ceil(8 * maxv);

    let mut comp: Vec<(Vec<i32>, usize)> = Vec::new();
    for c in 0..n {
        let (h, v) = samp[c];
        let (cw, ch) = (mcus_x * h * 8, mcus_y * v * 8);
        let (fx, fy) = (maxh / h, maxv / v);
        let mut buf = vec![0i32; cw * ch];
        for y in 0..ch {
            for x in 0..cw {
                let mut sum = 0;
                for dy in 0..fy {
                    for dx in 0..fx {
                        let sx = (x * fx + dx).min(s.width - 1);
                        let sy = (y * fy + dy).min(s.height - 1);
                        sum += i32::from(s.planes[c][sy * s.width + sx]);
                    }
                }
                buf[y * cw + x] = (sum + (fx * fy / 2) as i32) / (fx * fy) as i32;
            }
        }
        comp.push((buf, cw));
    }

    let scale = if s.quality < 50 {
        5000 / s.quality
    } else {
        200 - 2 * s.quality
    };
    let scaled = |base: &[u8; 64]| -> [i64; 64] {
        std::array::from_fn(|i| ((i64::from(base[i]) * i64::from(scale) + 50) / 100).clamp(1, 255))
    };
    let (q_luma, q_chroma) = (scaled(&LUMA_Q), scaled(&CHROMA_Q));
    let table_of = |c: usize| usize::from(s.chroma_tables && (c == 1 || c == 2));

    let ac_syms = ac_symbols();
    let mut ac_code = [0u32; 256];
    for (i, &sym) in ac_syms.iter().enumerate() {
        ac_code[usize::from(sym)] = i as u32;
    }

    let mut out = vec![0xFF, 0xD8];
    if s.jfif {
        segment(
            &mut out,
            0xE0,
            b"JFIF\0\x01\x01\x00\x00\x01\x00\x01\x00\x00",
        );
    }
    if let Some(t) = s.adobe {
        segment(
            &mut out,
            0xEE,
            &[b'A', b'd', b'o', b'b', b'e', 0, 100, 0, 0, 0, 0, t],
        );
    }
    for (id, q) in [(0u8, &q_luma), (1u8, &q_chroma)] {
        if id == 1 && !(0..n).any(|c| table_of(c) == 1) {
            continue;
        }
        let mut p = vec![id];
        p.extend((0..64).map(|k| q[ZIGZAG[k]] as u8));
        segment(&mut out, 0xDB, &p);
    }
    let mut sof = vec![8];
    sof.extend_from_slice(&(s.height as u16).to_be_bytes());
    sof.extend_from_slice(&(s.width as u16).to_be_bytes());
    sof.push(n as u8);
    for c in 0..n {
        sof.extend_from_slice(&[
            s.ids[c],
            ((samp[c].0 << 4) | samp[c].1) as u8,
            table_of(c) as u8,
        ]);
    }
    segment(&mut out, 0xC0, &sof);
    let mut dc = vec![0x00];
    dc.extend((1..=16).map(|len| if len == 4 { 12u8 } else { 0 }));
    dc.extend(0..12u8);
    segment(&mut out, 0xC4, &dc);
    let mut ac = vec![0x10];
    ac.extend((1..=16).map(|len| if len == 8 { ac_syms.len() as u8 } else { 0 }));
    ac.extend_from_slice(&ac_syms);
    segment(&mut out, 0xC4, &ac);
    let mut sos = vec![n as u8];
    for c in 0..n {
        sos.extend_from_slice(&[s.ids[c], 0x00]);
    }
    sos.extend_from_slice(&[0, 63, 0]);
    segment(&mut out, 0xDA, &sos);

    let m = dct_matrix();
    let mut bits = Bits {
        out: Vec::new(),
        acc: 0,
        n: 0,
    };
    let mut pred = vec![0i32; n];
    for my in 0..mcus_y {
        for mx in 0..mcus_x {
            for c in 0..n {
                let (h, v) = samp[c];
                let q = if table_of(c) == 0 { &q_luma } else { &q_chroma };
                for by in 0..v {
                    for bx in 0..h {
                        let (x0, y0) = ((mx * h + bx) * 8, (my * v + by) * 8);
                        let (buf, stride) = &comp[c];
                        let block: [i64; 64] = std::array::from_fn(|i| {
                            i64::from(buf[(y0 + i / 8) * stride + x0 + i % 8]) - 128
                        });
                        let coef = fdct(&block, &m);
                        let zz: [i32; 64] =
                            std::array::from_fn(|k| quantise(coef[ZIGZAG[k]], q[ZIGZAG[k]]));
                        let diff = zz[0] - pred[c];
                        pred[c] = zz[0];
                        let size = nbits(diff.unsigned_abs());
                        bits.put(size, 4);
                        put_value(&mut bits, diff, size);
                        let mut run = 0u32;
                        for k in 1..64 {
                            if zz[k] == 0 {
                                run += 1;
                                continue;
                            }
                            while run >= 16 {
                                bits.put(ac_code[0xF0], 8);
                                run -= 16;
                            }
                            let size = nbits(zz[k].unsigned_abs()).min(10);
                            bits.put(ac_code[((run << 4) | size) as usize], 8);
                            put_value(&mut bits, zz[k].clamp(-1023, 1023), size);
                            run = 0;
                        }
                        if run > 0 {
                            bits.put(ac_code[0x00], 8);
                        }
                    }
                }
            }
        }
    }
    bits.flush();
    out.extend_from_slice(&bits.out);
    out.extend_from_slice(&[0xFF, 0xD9]);
    out
}
