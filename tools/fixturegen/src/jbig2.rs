//! A JBIG2 generic-region encoder, written from ITU T.88.
//!
//! It makes arithmetic-coded regions (all four templates, adaptive pixels, typical
//! prediction) and MMR regions, wrapped in the segment framing PDF embeds. Symbol
//! dictionaries, text regions and halftones are made by an independent encoder
//! (`jbig2enc`) and pinned as assets, which is what `FINISH.md` allows for them.
// The single-letter names are the standards' own (x, y, w, h, a0, b1 ...).
#![allow(
    clippy::indexing_slicing,
    clippy::many_single_char_names,
    clippy::needless_range_loop
)]

use crate::fax;

pub(crate) struct Bitmap {
    pub(crate) w: usize,
    pub(crate) h: usize,
    px: Vec<bool>,
}

impl Bitmap {
    pub(crate) fn from_rows(rows: &[Vec<bool>]) -> Self {
        let h = rows.len();
        let w = rows.first().map_or(0, Vec::len);
        Self {
            w,
            h,
            px: rows.iter().flatten().copied().collect(),
        }
    }

    fn get(&self, x: i32, y: i32) -> usize {
        if x < 0 || y < 0 || x as usize >= self.w || y as usize >= self.h {
            0
        } else {
            usize::from(self.px[y as usize * self.w + x as usize])
        }
    }
}

// Qe, next-if-MPS, next-if-LPS, switch (T.88 table E.1; the same coder JPEG 2000 uses).
const QE: [(u32, u8, u8, u8); 47] = [
    (0x5601, 1, 1, 1),
    (0x3401, 2, 6, 0),
    (0x1801, 3, 9, 0),
    (0x0AC1, 4, 12, 0),
    (0x0521, 5, 29, 0),
    (0x0221, 38, 33, 0),
    (0x5601, 7, 6, 1),
    (0x5401, 8, 14, 0),
    (0x4801, 9, 14, 0),
    (0x3801, 10, 14, 0),
    (0x3001, 11, 17, 0),
    (0x2401, 12, 18, 0),
    (0x1C01, 13, 20, 0),
    (0x1601, 29, 21, 0),
    (0x5601, 15, 14, 1),
    (0x5401, 16, 14, 0),
    (0x5101, 17, 15, 0),
    (0x4801, 18, 16, 0),
    (0x3801, 19, 17, 0),
    (0x3401, 20, 18, 0),
    (0x3001, 21, 19, 0),
    (0x2801, 22, 19, 0),
    (0x2401, 23, 20, 0),
    (0x2201, 24, 21, 0),
    (0x1C01, 25, 22, 0),
    (0x1801, 26, 23, 0),
    (0x1601, 27, 24, 0),
    (0x1401, 28, 25, 0),
    (0x1201, 29, 26, 0),
    (0x1101, 30, 27, 0),
    (0x0AC1, 31, 28, 0),
    (0x09C1, 32, 29, 0),
    (0x08A1, 33, 30, 0),
    (0x0521, 34, 31, 0),
    (0x0441, 35, 32, 0),
    (0x02A1, 36, 33, 0),
    (0x0221, 37, 34, 0),
    (0x0141, 38, 35, 0),
    (0x0111, 39, 36, 0),
    (0x0085, 40, 37, 0),
    (0x0049, 41, 38, 0),
    (0x0025, 42, 39, 0),
    (0x0015, 43, 40, 0),
    (0x0009, 44, 41, 0),
    (0x0005, 45, 42, 0),
    (0x0001, 45, 43, 0),
    (0x5601, 46, 46, 0),
];

/// The MQ arithmetic encoder. `out` starts with a dummy byte the algorithm may carry into.
struct Mq {
    a: u32,
    c: u32,
    ct: u32,
    out: Vec<u8>,
    /// (state index, MPS) per context.
    cx: Vec<(u8, u8)>,
}

impl Mq {
    fn new(contexts: usize) -> Self {
        Self {
            a: 0x8000,
            c: 0,
            ct: 12,
            out: vec![0],
            cx: vec![(0, 0); contexts],
        }
    }

    fn byte_out(&mut self) {
        let last = self.out.len() - 1;
        if self.out[last] == 0xFF {
            self.out.push((self.c >> 20) as u8);
            self.c &= 0xF_FFFF;
            self.ct = 7;
        } else if self.c & 0x800_0000 == 0 {
            self.out.push((self.c >> 19) as u8);
            self.c &= 0x7_FFFF;
            self.ct = 8;
        } else {
            self.out[last] += 1;
            if self.out[last] == 0xFF {
                self.c &= 0x7FF_FFFF;
                self.out.push((self.c >> 20) as u8);
                self.c &= 0xF_FFFF;
                self.ct = 7;
            } else {
                self.out.push((self.c >> 19) as u8);
                self.c &= 0x7_FFFF;
                self.ct = 8;
            }
        }
    }

    fn renorm(&mut self) {
        loop {
            self.a <<= 1;
            self.c <<= 1;
            self.ct -= 1;
            if self.ct == 0 {
                self.byte_out();
            }
            if self.a & 0x8000 != 0 {
                break;
            }
        }
    }

    fn encode(&mut self, ctx: usize, bit: u8) {
        let (i, mps) = self.cx[ctx];
        let (qe, nmps, nlps, switch) = QE[usize::from(i)];
        self.a -= qe;
        if bit == mps {
            if self.a & 0x8000 == 0 {
                if self.a < qe {
                    self.a = qe;
                } else {
                    self.c += qe;
                }
                self.cx[ctx].0 = nmps;
                self.renorm();
            } else {
                self.c += qe;
            }
        } else {
            if self.a < qe {
                self.c += qe;
            } else {
                self.a = qe;
            }
            if switch == 1 {
                self.cx[ctx].1 = 1 - mps;
            }
            self.cx[ctx].0 = nlps;
            self.renorm();
        }
    }

    /// FLUSH, then the 0xFF 0xAC marker JBIG2 ends arithmetic data with.
    fn finish(mut self) -> Vec<u8> {
        let temp = self.c + self.a;
        self.c |= 0xFFFF;
        if self.c >= temp {
            self.c -= 0x8000;
        }
        self.c <<= self.ct;
        self.byte_out();
        self.c <<= self.ct;
        self.byte_out();
        if self.out.last() == Some(&0xFF) {
            self.out.pop();
        }
        self.out.remove(0);
        self.out.extend_from_slice(&[0xFF, 0xAC]);
        self.out
    }
}

pub(crate) struct Generic {
    pub(crate) template: u8,
    pub(crate) tpgdon: bool,
    /// Adaptive pixel offsets (x, y); template 0 uses all four, the others the first.
    pub(crate) at: [(i8, i8); 4],
}

impl Generic {
    pub(crate) fn default_at(template: u8) -> [(i8, i8); 4] {
        match template {
            0 => [(3, -1), (-3, -1), (2, -2), (-2, -2)],
            1 => [(3, -1), (0, 0), (0, 0), (0, 0)],
            _ => [(2, -1), (0, 0), (0, 0), (0, 0)],
        }
    }
}

fn context(bm: &Bitmap, x: i32, y: i32, g: &Generic) -> usize {
    let p = |dx: i32, dy: i32| bm.get(x + dx, y + dy);
    let a = |i: usize| p(i32::from(g.at[i].0), i32::from(g.at[i].1));
    match g.template {
        0 => {
            p(-1, 0)
                | (p(-2, 0) << 1)
                | (p(-3, 0) << 2)
                | (p(-4, 0) << 3)
                | (a(0) << 4)
                | (p(2, -1) << 5)
                | (p(1, -1) << 6)
                | (p(0, -1) << 7)
                | (p(-1, -1) << 8)
                | (p(-2, -1) << 9)
                | (a(1) << 10)
                | (a(2) << 11)
                | (p(1, -2) << 12)
                | (p(0, -2) << 13)
                | (p(-1, -2) << 14)
                | (a(3) << 15)
        }
        1 => {
            p(-1, 0)
                | (p(-2, 0) << 1)
                | (p(-3, 0) << 2)
                | (a(0) << 3)
                | (p(2, -1) << 4)
                | (p(1, -1) << 5)
                | (p(0, -1) << 6)
                | (p(-1, -1) << 7)
                | (p(-2, -1) << 8)
                | (p(2, -2) << 9)
                | (p(1, -2) << 10)
                | (p(0, -2) << 11)
                | (p(-1, -2) << 12)
        }
        2 => {
            p(-1, 0)
                | (p(-2, 0) << 1)
                | (a(0) << 2)
                | (p(1, -1) << 3)
                | (p(0, -1) << 4)
                | (p(-1, -1) << 5)
                | (p(-2, -1) << 6)
                | (p(1, -2) << 7)
                | (p(0, -2) << 8)
                | (p(-1, -2) << 9)
        }
        _ => {
            p(-1, 0)
                | (p(-2, 0) << 1)
                | (p(-3, 0) << 2)
                | (p(-4, 0) << 3)
                | (a(0) << 4)
                | (p(1, -1) << 5)
                | (p(0, -1) << 6)
                | (p(-1, -1) << 7)
                | (p(-2, -1) << 8)
                | (p(-3, -1) << 9)
        }
    }
}

/// The arithmetic-coded data of a generic region.
pub(crate) fn encode_generic(bm: &Bitmap, g: &Generic) -> Vec<u8> {
    let mut mq = Mq::new(1 << 16);
    let sltp = match g.template {
        0 => 0x9B25,
        1 => 0x0795,
        2 => 0x00E5,
        _ => 0x0195,
    };
    let mut ltp = 0u8;
    for y in 0..bm.h {
        if g.tpgdon {
            let same =
                (0..bm.w).all(|x| bm.get(x as i32, y as i32) == bm.get(x as i32, y as i32 - 1));
            let new_ltp = u8::from(same);
            mq.encode(sltp, new_ltp ^ ltp);
            ltp = new_ltp;
            if ltp == 1 {
                continue;
            }
        }
        for x in 0..bm.w {
            let ctx = context(bm, x as i32, y as i32, g);
            mq.encode(ctx, bm.get(x as i32, y as i32) as u8);
        }
    }
    mq.finish()
}

/// One segment: header and data, with the page association in one byte.
pub(crate) fn segment(number: u32, kind: u8, referred: &[u32], page: u8, data: &[u8]) -> Vec<u8> {
    let mut s = Vec::new();
    s.extend_from_slice(&number.to_be_bytes());
    s.push(kind);
    let count = referred.len() as u8;
    s.push((count << 5) | ((1u8 << (count + 1)) - 1));
    for &r in referred {
        s.push(r as u8);
    }
    s.push(page);
    s.extend_from_slice(&(data.len() as u32).to_be_bytes());
    s.extend_from_slice(data);
    s
}

fn page_info(w: usize, h: usize) -> Vec<u8> {
    let mut d = Vec::new();
    d.extend_from_slice(&(w as u32).to_be_bytes());
    d.extend_from_slice(&(h as u32).to_be_bytes());
    d.extend_from_slice(&[0; 8]);
    d.push(0);
    d.extend_from_slice(&[0, 0]);
    d
}

fn region_info(w: usize, h: usize) -> Vec<u8> {
    let mut d = Vec::new();
    d.extend_from_slice(&(w as u32).to_be_bytes());
    d.extend_from_slice(&(h as u32).to_be_bytes());
    d.extend_from_slice(&[0; 8]);
    d.push(0);
    d
}

/// A one-page embedded stream whose only region is an arithmetic-coded generic region.
pub(crate) fn generic_stream(bm: &Bitmap, g: &Generic) -> Vec<u8> {
    let mut region = region_info(bm.w, bm.h);
    region.push((g.template << 1) | (u8::from(g.tpgdon) << 3));
    let pairs = if g.template == 0 { 4 } else { 1 };
    for &(x, y) in &g.at[..pairs] {
        region.push(x as u8);
        region.push(y as u8);
    }
    region.extend_from_slice(&encode_generic(bm, g));
    let mut out = segment(0, 48, &[], 1, &page_info(bm.w, bm.h));
    out.extend(segment(1, 38, &[], 1, &region));
    out
}

/// The same, with the region MMR-coded (Group 4), with or without a trailing EOFB.
pub(crate) fn mmr_stream(rows: &[Vec<bool>], eofb: bool) -> Vec<u8> {
    let bm = Bitmap::from_rows(rows);
    let mut region = region_info(bm.w, bm.h);
    region.push(1);
    let f = fax::Fax {
        k: -1,
        eol: false,
        byte_align: false,
        end_block: eofb,
    };
    region.extend_from_slice(&fax::encode(rows, bm.w, &f).bytes);
    let mut out = segment(0, 48, &[], 1, &page_info(bm.w, bm.h));
    out.extend(segment(1, 38, &[], 1, &region));
    out
}
