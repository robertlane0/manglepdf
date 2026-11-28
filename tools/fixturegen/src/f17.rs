//! F17: the bilevel codecs. CCITT Group 3 and Group 4 in the parameter combinations the PDF
//! specification allows, and JBIG2: arithmetic and MMR generic regions, plus a symbol
//! dictionary and text region (made by `jbig2enc`) with its globals stream.
//!
//! The pictures are noisy "document" bitmaps so run lengths are varied, and one bitmap
//! contains every run length the CCITT tables can code.
// The single-letter names are the standards' own (x, y, w, h, a0, b1 ...).
#![allow(
    clippy::indexing_slicing,
    clippy::many_single_char_names,
    clippy::needless_range_loop
)]

use crate::codec::Rng;
use crate::doc::{Doc, Entries, Page, strip_page};
use crate::fax::{self, Fax};
use crate::jbig2::{self, Bitmap, Generic};

type Rows = Vec<Vec<bool>>;
type Img = (Entries, Vec<u8>, usize, usize);

/// A fax-like page made of chunky features: a frame, lines of word-like bars three pixels wide,
/// a thick diagonal, a solid block and a stair. Chunky on purpose: it is drawn six pixels to a
/// sample, so a renderer that places a block a pixel off costs a sliver and not the page, and
/// bars that tall and wide repeat from row to row, which is what typical prediction feeds on.
/// What *decodes* is checked against the oracles' native bitmaps, exactly.
fn doc_rows(w: usize, h: usize, seed: u64) -> Rows {
    let mut rng = Rng::new(seed);
    let mut rows = vec![vec![false; w]; h];
    for x in 0..w {
        for t in 0..2 {
            rows[t][x] = true;
            rows[h - 1 - t][x] = true;
        }
    }
    for row in &mut rows {
        for t in 0..2 {
            row[t] = true;
            row[w - 1 - t] = true;
        }
    }
    let mut y = 8;
    while y + 14 < h - 24 {
        let mut x = 8;
        while x + 30 < w - 8 {
            let word = 10 + (rng.next_u32() % 20) as usize;
            let mut wx = x;
            while wx + 3 <= (x + word).min(w - 8) {
                if rng.next_u32() % 3 != 0 {
                    let top = y + (rng.next_u32() % 3) as usize;
                    let len = 5 + (rng.next_u32() % 5) as usize;
                    for row in rows.iter_mut().take((top + len).min(h - 3)).skip(top) {
                        for cell in row.iter_mut().skip(wx).take(3) {
                            *cell = true;
                        }
                    }
                }
                wx += 4;
            }
            x += word + 6 + (rng.next_u32() % 6) as usize;
        }
        y += 12;
    }
    for x in 10..w - 10 {
        let yy = h - 10 - (x - 10) * (h - 20) / (w - 20);
        for r in yy - 1..=yy + 1 {
            rows[r][x] = true;
        }
    }
    for row in rows.iter_mut().take(h - 12).skip(h - 28) {
        for cell in row.iter_mut().take(w / 2 + 30).skip(w / 2) {
            *cell = true;
        }
    }
    for i in 0..16 {
        for x in (w - 26)..(w - 26 + i) {
            rows[6 + i][x] = true;
        }
    }
    rows
}

/// Every run length the code tables cover, in both colours.
fn runs_rows() -> Rows {
    let w = 2624;
    let mut rows = Vec::new();
    // Terminating codes: row r is r white, 63 - r black, then white to the edge.
    for r in 0..64 {
        let mut row = vec![false; w];
        for cell in row.iter_mut().skip(r).take(63 - r) {
            *cell = true;
        }
        rows.push(row);
    }
    // Black make-up codes 64 .. 2560, after a 3-pixel white run.
    for k in 1..=40 {
        let mut row = vec![false; w];
        for cell in row.iter_mut().skip(3).take(64 * k) {
            *cell = true;
        }
        rows.push(row);
    }
    // White make-up codes 67 .. 2563, then 5 black.
    for k in 1..=40 {
        let mut row = vec![false; w];
        for cell in row.iter_mut().skip(64 * k + 3).take(5) {
            *cell = true;
        }
        rows.push(row);
    }
    rows
}

fn fax_image(rows: &Rows, f: &Fax, extra: &str) -> Img {
    let (w, h) = (rows[0].len(), rows.len());
    let data = fax::encode(rows, w, f).bytes;
    (fax_entries(w, h, f, extra), data, w, h)
}

fn fax_entries(w: usize, h: usize, f: &Fax, extra: &str) -> Entries {
    let mut params = format!("/K {} /Columns {w} /Rows {h}", f.k);
    if f.eol {
        params.push_str(" /EndOfLine true");
    }
    if f.byte_align {
        params.push_str(" /EncodedByteAlign true");
    }
    if !f.end_block {
        params.push_str(" /EndOfBlock false");
    }
    params.push_str(extra);
    Entries::image(w, h)
        .with("ColorSpace", "/DeviceGray")
        .with("BitsPerComponent", "1")
        .with("Filter", "/CCITTFaxDecode")
        .with("DecodeParms", format!("<< {params} >>"))
}

const fn fax(k: i32, eol: bool, byte_align: bool, end_block: bool) -> Fax {
    Fax {
        k,
        eol,
        byte_align,
        end_block,
    }
}

fn polarity(d: &mut Doc, rows: &Rows) {
    let (w, h) = (rows[0].len(), rows.len());
    let mut pg = Page::new(24 + 4 * 792, 24 + 480 + 24);
    pg.rect("0.85 0.90 0.55", (0, 0), (24 + 4 * 792, 24 + 480 + 24));
    let g4 = fax(-1, false, false, true);
    let data = fax::encode(rows, w, &g4).bytes;
    let at = |i: u32| (24 + i * 792, 24);
    let size = (w as u32 * 6, h as u32 * 6);
    let plain = fax_entries(w, h, &g4, " /BlackIs1 true");
    pg.place(d, &plain, &data, at(0), size);
    let fixed = fax_entries(w, h, &g4, " /BlackIs1 true").with("Decode", "[1 0]");
    pg.place(d, &fixed, &data, at(1), size);
    for (i, (extra, decode, fill)) in [
        ("", "", "0.8 0.1 0.1"),
        (" /BlackIs1 true", "[1 0]", "0.1 0.2 0.9"),
    ]
    .into_iter()
    .enumerate()
    {
        pg.raw(&format!("{fill} rg\n"));
        let mut e = Entries::image(w, h)
            .with("ImageMask", "true")
            .with("BitsPerComponent", "1")
            .with("Filter", "/CCITTFaxDecode")
            .with(
                "DecodeParms",
                format!("<< /K -1 /Columns {w} /Rows {h}{extra} >>"),
            );
        if !decode.is_empty() {
            e = e.with("Decode", decode);
        }
        pg.place(d, &e, &data, at(2 + i as u32), size);
    }
    pg.finish(d);
}

fn damaged(d: &mut Doc, rows: &Rows) {
    let (w, h) = (rows[0].len(), rows.len());
    let f = fax(0, true, false, true);
    let good = fax::encode(rows, w, &f);
    let mut bad = fax::encode(rows, w, &f);
    // Flip bits inside row 60's code words; the next end-of-line code resynchronises.
    for off in [5usize, 17, 29] {
        let bit = bad.row_bits[60] + 12 + off;
        bad.bytes[bit / 8] ^= 0x80 >> (bit % 8);
    }
    let e = fax_entries(w, h, &f, "");
    strip_page(
        d,
        &[
            (e, good.bytes, w, h),
            (fax_entries(w, h, &f, ""), bad.bytes, w, h),
        ],
        2500,
        6,
    );
}

fn jb2_entries(w: usize, h: usize) -> Entries {
    Entries::image(w, h)
        .with("ColorSpace", "/DeviceGray")
        .with("BitsPerComponent", "1")
        .with("Filter", "/JBIG2Decode")
}

fn jbig2_arith(d: &mut Doc, rows: &Rows) {
    let (w, h) = (rows[0].len(), rows.len());
    let bm = Bitmap::from_rows(rows);
    let variants = [
        Generic {
            template: 0,
            tpgdon: false,
            at: Generic::default_at(0),
        },
        Generic {
            template: 1,
            tpgdon: false,
            at: Generic::default_at(1),
        },
        Generic {
            template: 2,
            tpgdon: false,
            at: Generic::default_at(2),
        },
        Generic {
            template: 3,
            tpgdon: false,
            at: Generic::default_at(3),
        },
        Generic {
            template: 0,
            tpgdon: true,
            at: [(5, -1), (-4, -1), (3, -2), (-3, -2)],
        },
        Generic {
            template: 3,
            tpgdon: true,
            at: Generic::default_at(3),
        },
    ];
    let imgs: Vec<Img> = variants
        .iter()
        .map(|g| (jb2_entries(w, h), jbig2::generic_stream(&bm, g), w, h))
        .collect();
    strip_page(d, &imgs, 2500, 6);
}

fn jbig2_mmr(d: &mut Doc, rows: &Rows) {
    let (w, h) = (rows[0].len(), rows.len());
    let imgs: Vec<Img> = [true, false]
        .iter()
        .map(|&eofb| (jb2_entries(w, h), jbig2::mmr_stream(rows, eofb), w, h))
        .collect();
    strip_page(d, &imgs, 2500, 6);
}

fn jbig2_symbols(d: &mut Doc) {
    let globals = d.stream(
        &Entries::new(),
        include_bytes!("../assets/jbig2_symbols_globals.jb2"),
    );
    let e = jb2_entries(480, 150).with("DecodeParms", format!("<< /JBIG2Globals {globals} 0 R >>"));
    strip_page(
        d,
        &[(
            e,
            include_bytes!("../assets/jbig2_symbols_page.jb2").to_vec(),
            480,
            150,
        )],
        1100,
        2,
    );
}

pub(crate) fn build(_seed: u64) -> Vec<u8> {
    let mut d = Doc::new();
    let doc = doc_rows(128, 80, 7);
    let g4 = fax(-1, false, false, true);
    // Group 4: plain, byte-aligned rows, and no end-of-block code (the reader stops at /Rows).
    strip_page(
        &mut d,
        &[
            fax_image(&doc, &g4, ""),
            fax_image(&doc, &fax(-1, false, true, true), ""),
            fax_image(&doc, &fax(-1, false, false, false), ""),
        ],
        2500,
        6,
    );
    // Group 3 one-dimensional: with end-of-line codes, bare, and byte-aligned.
    strip_page(
        &mut d,
        &[
            fax_image(&doc, &fax(0, true, false, true), ""),
            fax_image(&doc, &fax(0, false, false, true), ""),
            fax_image(&doc, &fax(0, false, true, true), ""),
        ],
        2500,
        6,
    );
    // Group 3 two-dimensional: every fourth row, and every second row, coded one-dimensionally.
    strip_page(
        &mut d,
        &[
            fax_image(&doc, &fax(4, true, false, true), ""),
            fax_image(&doc, &fax(2, true, false, true), ""),
        ],
        2500,
        6,
    );
    polarity(&mut d, &doc);
    let runs = runs_rows();
    strip_page(
        &mut d,
        &[
            fax_image(&runs, &g4, ""),
            fax_image(&runs, &fax(0, true, false, true), ""),
        ],
        2700,
        1,
    );
    damaged(&mut d, &doc);
    jbig2_arith(&mut d, &doc);
    jbig2_mmr(&mut d, &doc);
    let bm = (runs[0].len(), runs.len());
    strip_page(
        &mut d,
        &[(
            jb2_entries(bm.0, bm.1),
            jbig2::mmr_stream(&runs, true),
            bm.0,
            bm.1,
        )],
        2700,
        1,
    );
    jbig2_symbols(&mut d);
    d.finish()
}
