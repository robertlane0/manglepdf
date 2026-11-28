//! Scaffolding for the image fixtures: a multi-page document builder that works in device
//! pixels at 150 dpi, and a deterministic test card with the sample-packing helpers.
//!
//! Layout is in pixels because 1 px is exactly 0.48 pt at 150 dpi, so an image placed at an
//! integer pixel position and size lands on pixel boundaries in every renderer, and a decode
//! error cannot hide behind a rounding difference at an edge.
// The single-letter names are the standards' own (x, y, w, h, a0, b1 ...).
#![allow(
    clippy::indexing_slicing,
    clippy::many_single_char_names,
    clippy::needless_range_loop
)]

use std::fmt::Write as _;

use crate::codec::pack_row;
use crate::writer::{Builder, Obj};
use crate::{ID0, ID1};

/// A length in device pixels as points, exact to two decimals.
pub(crate) fn pt(px: u32) -> String {
    let v = px * 48;
    format!("{}.{:02}", v / 100, v % 100)
}

/// The entries of one stream dictionary, in order.
pub(crate) struct Entries(Vec<(String, String)>);

impl Entries {
    pub(crate) fn new() -> Self {
        Self(Vec::new())
    }

    pub(crate) fn image(w: usize, h: usize) -> Self {
        Self::new()
            .with("Type", "/XObject")
            .with("Subtype", "/Image")
            .with("Width", w.to_string())
            .with("Height", h.to_string())
    }

    pub(crate) fn with(mut self, key: &str, value: impl Into<String>) -> Self {
        self.0.push((key.to_string(), value.into()));
        self
    }
}

pub(crate) struct Doc {
    objs: Vec<(u32, Obj)>,
    next: u32,
    kids: Vec<u32>,
}

impl Doc {
    pub(crate) fn new() -> Self {
        Self {
            objs: Vec::new(),
            next: 10,
            kids: Vec::new(),
        }
    }

    pub(crate) fn alloc(&mut self) -> u32 {
        let n = self.next;
        self.next += 1;
        n
    }

    pub(crate) fn stream(&mut self, e: &Entries, data: &[u8]) -> u32 {
        let n = self.alloc();
        let pairs: Vec<(&str, &str)> = e.0.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        self.objs.push((n, Obj::stream(n, &pairs, data)));
        n
    }

    pub(crate) fn dict(&mut self, entries: &[(&str, &str)]) -> u32 {
        let n = self.alloc();
        self.objs.push((n, Obj::dict(n, entries)));
        n
    }

    pub(crate) fn finish(mut self) -> Vec<u8> {
        let kids = self.kids.iter().fold(String::new(), |mut s, k| {
            let _ = write!(s, "{k} 0 R ");
            s
        });
        let kids = format!("[{kids}]");
        let count = self.kids.len().to_string();
        self.objs
            .push((1, Obj::dict(1, &[("Type", "/Catalog"), ("Pages", "2 0 R")])));
        self.objs.push((
            2,
            Obj::dict(2, &[("Type", "/Pages"), ("Kids", &kids), ("Count", &count)]),
        ));
        self.objs.sort_by_key(|(n, _)| *n);
        let mut b = Builder::new("1.7");
        for (_, o) in self.objs {
            b.push(o);
        }
        b.build(1, &format!("/ID [{ID0} {ID1}]"))
    }
}

/// One page under construction. Positions and sizes are device pixels at 150 dpi.
pub(crate) struct Page {
    w: u32,
    h: u32,
    content: Vec<u8>,
    xo: Vec<(String, u32)>,
}

impl Page {
    pub(crate) fn new(w: u32, h: u32) -> Self {
        Self {
            w,
            h,
            content: Vec::new(),
            xo: Vec::new(),
        }
    }

    pub(crate) fn raw(&mut self, ops: &str) {
        self.content.extend_from_slice(ops.as_bytes());
    }

    pub(crate) fn raw_bytes(&mut self, bytes: &[u8]) {
        self.content.extend_from_slice(bytes);
    }

    /// A filled rectangle; `color` is the operands of `rg`.
    pub(crate) fn rect(&mut self, color: &str, at: (u32, u32), size: (u32, u32)) {
        let y = self.h - at.1 - size.1;
        let ops = format!(
            "{color} rg {} {} {} {} re f\n",
            pt(at.0),
            pt(y),
            pt(size.0),
            pt(size.1)
        );
        self.raw(&ops);
    }

    pub(crate) fn matrix(&self, at: (u32, u32), size: (u32, u32)) -> String {
        format!(
            "{} 0 0 {} {} {}",
            pt(size.0),
            pt(size.1),
            pt(at.0),
            pt(self.h - at.1 - size.1)
        )
    }

    pub(crate) fn place(
        &mut self,
        d: &mut Doc,
        e: &Entries,
        data: &[u8],
        at: (u32, u32),
        size: (u32, u32),
    ) -> u32 {
        let id = d.stream(e, data);
        self.place_obj(id, at, size);
        id
    }

    pub(crate) fn place_obj(&mut self, id: u32, at: (u32, u32), size: (u32, u32)) {
        let m = self.matrix(at, size);
        self.place_with(id, &m);
    }

    /// Draw an image object under an arbitrary matrix (the six operands of `cm`).
    pub(crate) fn place_with(&mut self, id: u32, matrix: &str) {
        let name = format!("Im{}", self.xo.len());
        self.raw(&format!("q {matrix} cm /{name} Do Q\n"));
        self.xo.push((name, id));
    }

    pub(crate) fn finish(self, d: &mut Doc) {
        let content = d.stream(&Entries::new(), &self.content);
        let xo = self.xo.iter().fold(String::new(), |mut s, (n, o)| {
            let _ = write!(s, "/{n} {o} 0 R ");
            s
        });
        let resources = format!("<< /XObject << {xo}>> >>");
        let media = format!("[0 0 {} {}]", extent(self.w), extent(self.h));
        let contents = format!("{content} 0 R");
        let page = d.dict(&[
            ("Type", "/Page"),
            ("Parent", "2 0 R"),
            ("MediaBox", &media),
            ("Resources", &resources),
            ("Contents", &contents),
        ]);
        d.kids.push(page);
    }
}

/// A page extent in points, 0.01 pt under the exact pixel boundary. `pdftoppm` rounds a page
/// size up and `mutool` rounds it to nearest, so an exact value (768 px = 368.64 pt) can give
/// them different sizes; a hair under gives both the same.
fn extent(px: u32) -> String {
    let v = px * 48 - 1;
    format!("{}.{:02}", v / 100, v % 100)
}

/// Lay images left to right in rows no wider than `max_w`, 24 px apart.
fn layout(sizes: &[(usize, usize)], max_w: u32) -> (Vec<(u32, u32)>, u32, u32) {
    let (mut x, mut y, mut row_h, mut widest) = (24u32, 24u32, 0u32, 0u32);
    let mut pos = Vec::new();
    for &(w, h) in sizes {
        let (w, h) = (w as u32, h as u32);
        if x + w > max_w && x > 24 {
            x = 24;
            y += row_h + 24;
            row_h = 0;
        }
        pos.push((x, y));
        x += w + 24;
        row_h = row_h.max(h);
        widest = widest.max(x);
    }
    (pos, widest, y + row_h + 24)
}

/// One page holding each image with every sample `scale` pixels wide.
pub(crate) fn strip_page(
    d: &mut Doc,
    imgs: &[(Entries, Vec<u8>, usize, usize)],
    max_w: u32,
    scale: u32,
) {
    let s = scale as usize;
    let sizes: Vec<(usize, usize)> = imgs.iter().map(|i| (i.2 * s, i.3 * s)).collect();
    let (pos, pw, ph) = layout(&sizes, max_w);
    let mut pg = Page::new(pw, ph);
    for (img, p) in imgs.iter().zip(pos) {
        pg.place(
            d,
            &img.0,
            &img.1,
            p,
            (img.2 as u32 * scale, img.3 as u32 * scale),
        );
    }
    pg.finish(d);
}

/// A 16-bit test card: smooth ramps, a saturated block in one corner and an asymmetric glyph
/// in another, so a flip, a transpose or a swapped channel cannot go unnoticed.
pub(crate) fn card16(x: usize, y: usize, w: usize, h: usize, c: usize) -> u16 {
    let ramp = |v: usize, n: usize| -> u32 { (v as u32 * 65535) / (n.max(2) as u32 - 1) };
    let mut v = match c % 4 {
        0 => ramp(x, w),
        1 => ramp(y, h),
        2 => ramp(x + y, w + h - 1),
        // The fourth channel (black, when the image is CMYK) stays light, so the picture is
        // not crushed to black and the colour conversion remains visible.
        _ => ramp(y, h) / 3,
    };
    if x < w / 4 && y < h / 3 {
        v = if c % 4 == 0 { 65535 } else { 10_000 };
    }
    let (gx, gy, gw, gh) = (w * 5 / 8, h * 5 / 8, (w / 4).max(3), (h / 3).max(3));
    if x >= gx && x < gx + gw && y >= gy && y < gy + gh {
        let (lx, ly) = (x - gx, y - gy);
        let stem = lx < (gw / 3).max(1);
        let top = ly < (gh / 4).max(1);
        let mid = ly >= gh / 2 && ly < gh / 2 + (gh / 4).max(1) && lx < gw * 3 / 4;
        if stem || top || mid {
            v = 65535 - v;
        }
    }
    v as u16
}

/// Packed rows of the card, `comps` interleaved samples per pixel at `bpc` bits.
pub(crate) fn samples(w: usize, h: usize, comps: usize, bpc: usize) -> Vec<u8> {
    let mut out = Vec::new();
    for y in 0..h {
        let row: Vec<u32> = (0..w * comps)
            .map(|i| u32::from(card16(i / comps, y, w, h, i % comps)) >> (16 - bpc))
            .collect();
        out.extend(pack_row(&row, bpc));
    }
    out
}

/// One 8-bit channel of the card.
pub(crate) fn plane8(w: usize, h: usize, c: usize) -> Vec<u8> {
    (0..w * h)
        .map(|i| (card16(i % w, i / w, w, h, c) >> 8) as u8)
        .collect()
}

/// A 1-bit mask, 0 (paint) inside a circle and 1 (masked out) outside it.
pub(crate) fn circle_mask(w: usize, h: usize) -> Vec<u8> {
    let (cx2, cy2) = (w as i64 - 1, h as i64 - 1);
    let r2 = (w.min(h) as i64 - 1).pow(2);
    let mut out = Vec::new();
    for y in 0..h {
        let row: Vec<u32> = (0..w)
            .map(|x| {
                let (dx, dy) = (2 * x as i64 - cx2, 2 * y as i64 - cy2);
                u32::from(dx * dx + dy * dy > r2)
            })
            .collect();
        out.extend(pack_row(&row, 1));
    }
    out
}

/// A horizontal opacity ramp, 8 bits.
pub(crate) fn alpha_ramp(w: usize, h: usize) -> Vec<u8> {
    (0..w * h)
        .map(|i| ((i % w) * 255 / (w - 1).max(1)) as u8)
        .collect()
}

/// An RGB palette of `n` entries as hex digits.
pub(crate) fn palette_hex(n: usize) -> String {
    let mut s = String::new();
    for i in 0..n {
        let r = i * 255 / (n - 1).max(1);
        let _ = write!(s, "{r:02X}{:02X}{:02X}", 255 - r, (i * 97) % 256);
    }
    s
}
