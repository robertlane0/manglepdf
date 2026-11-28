//! F18: JPEG 2000. The codestreams come from OpenJPEG (`opj_compress`) and are pinned as
//! assets; this file wraps them: raw codestreams that need the PDF to say what they are, JP2
//! files that say so themselves, and the JP2 boxes (palette, channel definitions, enumerated
//! colour spaces) built here by hand from ITU T.800 Annex I.
// The single-letter names are the standards' own (x, y, w, h, a0, b1 ...).
#![allow(
    clippy::indexing_slicing,
    clippy::many_single_char_names,
    clippy::needless_range_loop
)]

use crate::doc::{Doc, Entries, Page, palette_hex};

const RGB8: &[u8] = include_bytes!("../assets/jpx_rgb8.j2k");
const RGB8_LOSSY: &[u8] = include_bytes!("../assets/jpx_rgb8_lossy.j2k");
const RGB8_JP2: &[u8] = include_bytes!("../assets/jpx_rgb8.jp2");
const TILES: &[u8] = include_bytes!("../assets/jpx_rgb8_tiles.j2k");
const GRAY16: &[u8] = include_bytes!("../assets/jpx_gray16.j2k");
const GRAY8_JP2: &[u8] = include_bytes!("../assets/jpx_gray8.jp2");
const INDEX8: &[u8] = include_bytes!("../assets/jpx_index8.j2k");
const RGBA8: &[u8] = include_bytes!("../assets/jpx_rgba8.j2k");
const CMYK8: &[u8] = include_bytes!("../assets/jpx_cmyk8.j2k");

fn boxed(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut b = ((payload.len() + 8) as u32).to_be_bytes().to_vec();
    b.extend_from_slice(kind);
    b.extend_from_slice(payload);
    b
}

/// A JP2 file around `codestream`: signature, file type, a header with the image header and
/// an enumerated colour space, `extra` header boxes, then the codestream.
fn jp2(
    codestream: &[u8],
    size: (u32, u32),
    comps: u16,
    bpc: u8,
    enum_cs: u32,
    extra: &[Vec<u8>],
) -> Vec<u8> {
    let mut out = boxed(b"jP  ", &[0x0D, 0x0A, 0x87, 0x0A]);
    out.extend(boxed(b"ftyp", b"jp2 \0\0\0\0jp2 "));
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&size.1.to_be_bytes());
    ihdr.extend_from_slice(&size.0.to_be_bytes());
    ihdr.extend_from_slice(&comps.to_be_bytes());
    ihdr.extend_from_slice(&[bpc - 1, 7, 0, 0]);
    let mut header = boxed(b"ihdr", &ihdr);
    let mut colr = vec![1, 0, 0];
    colr.extend_from_slice(&enum_cs.to_be_bytes());
    header.extend(boxed(b"colr", &colr));
    for b in extra {
        header.extend_from_slice(b);
    }
    out.extend(boxed(b"jp2h", &header));
    out.extend(boxed(b"jp2c", codestream));
    out
}

/// A palette of 16 RGB entries and the component mapping that applies it.
fn palette_boxes() -> Vec<Vec<u8>> {
    let mut pclr = vec![0, 16, 3, 7, 7, 7];
    for i in 0..16usize {
        let r = i * 255 / 15;
        pclr.extend_from_slice(&[r as u8, (255 - r) as u8, ((i * 97) % 256) as u8]);
    }
    let cmap: Vec<u8> = (0..3u8).flat_map(|c| [0, 0, 1, c]).collect();
    vec![boxed(b"pclr", &pclr), boxed(b"cmap", &cmap)]
}

/// Channel definitions: colour channels 1 to 3 and an opacity channel for the whole image.
fn alpha_box() -> Vec<u8> {
    let mut cdef = vec![0, 4];
    for (n, typ, assoc) in [(0u16, 0u16, 1u16), (1, 0, 2), (2, 0, 3), (3, 1, 0)] {
        for v in [n, typ, assoc] {
            cdef.extend_from_slice(&v.to_be_bytes());
        }
    }
    boxed(b"cdef", &cdef)
}

fn jpx(w: usize, h: usize) -> Entries {
    Entries::image(w, h).with("Filter", "/JPXDecode")
}

/// Images in a row, each sample `scale` pixels wide, on a page with an optional background.
fn row_page(d: &mut Doc, imgs: &[(Entries, &[u8], usize, usize)], scale: u32, stripes: bool) {
    let width = 24 + imgs.iter().map(|i| i.2 as u32 * scale + 24).sum::<u32>();
    let height = 48 + imgs.iter().map(|i| i.3 as u32 * scale).max().unwrap_or(0);
    let mut pg = Page::new(width, height);
    if stripes {
        pg.rect("0.85 0.90 0.55", (0, 0), (width, height));
        let mut x = 0;
        while x < width {
            pg.rect("0.30 0.45 0.80", (x, 0), (18, height));
            x += 36;
        }
    }
    let mut x = 24;
    for (e, data, w, h) in imgs {
        pg.place(d, e, data, (x, 24), (*w as u32 * scale, *h as u32 * scale));
        x += *w as u32 * scale + 24;
    }
    pg.finish(d);
}

pub(crate) fn build(_seed: u64) -> Vec<u8> {
    let mut d = Doc::new();
    let rgb = |w, h| jpx(w, h).with("ColorSpace", "/DeviceRGB");
    // Raw codestreams: reversible 5/3, irreversible 9/7, and 2 x 2 tiles.
    row_page(
        &mut d,
        &[
            (rgb(64, 48), RGB8, 64, 48),
            (rgb(64, 48), RGB8_LOSSY, 64, 48),
            (rgb(96, 64), TILES, 96, 64),
        ],
        3,
        false,
    );
    // JP2 files that carry their own colour space, and a raw 16-bit grey codestream.
    row_page(
        &mut d,
        &[
            (jpx(64, 48), RGB8_JP2, 64, 48),
            (jpx(64, 48), GRAY8_JP2, 64, 48),
            (
                jpx(64, 48).with("ColorSpace", "/DeviceGray"),
                GRAY16,
                64,
                48,
            ),
        ],
        3,
        false,
    );
    // A palette in the JP2 itself, and one given by the PDF over a raw index codestream.
    let pal = jp2(INDEX8, (64, 48), 1, 8, 16, &palette_boxes());
    let indexed = format!("[/Indexed /DeviceRGB 15 <{}>]", palette_hex(16));
    row_page(
        &mut d,
        &[
            (jpx(64, 48), &pal, 64, 48),
            (jpx(64, 48).with("ColorSpace", indexed), INDEX8, 64, 48),
        ],
        3,
        false,
    );
    // A fourth channel that is opacity. The two oracles disagree about this feature (mutool
    // always applies it; poppler draws garbage when /SMaskInData asks for it), so each
    // reading gets its own page, where a correct renderer can match whichever oracle is right.
    // /SMaskInData 2 (premultiplied) is left to an analytic test: no oracle handles it.
    let rgba = jp2(RGBA8, (64, 48), 4, 8, 16, &[alpha_box()]);
    row_page(&mut d, &[(jpx(64, 48), &rgba, 64, 48)], 3, true);
    row_page(
        &mut d,
        &[(jpx(64, 48).with("SMaskInData", "1"), &rgba, 64, 48)],
        3,
        true,
    );
    // Four components as CMYK, named by the PDF and by the JP2.
    let cmyk = jp2(CMYK8, (64, 48), 4, 8, 12, &[]);
    row_page(
        &mut d,
        &[
            (jpx(64, 48).with("ColorSpace", "/DeviceCMYK"), CMYK8, 64, 48),
            (jpx(64, 48), &cmyk, 64, 48),
        ],
        3,
        false,
    );
    d.finish()
}
