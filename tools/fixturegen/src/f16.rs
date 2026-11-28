//! F16: every way the renderer has to read an image.
//!
//! Eight pages: sample depths, `/Decode` arrays, every mask kind, JPEG variants, filter and
//! predictor chains, inline images, a 20000 x 20000 bilevel image, and downscaling probes.
//! Each picture is the same asymmetric test card, so any two renderers disagree visibly.
// The single-letter names are the standards' own (x, y, w, h, a0, b1 ...).
#![allow(
    clippy::indexing_slicing,
    clippy::many_single_char_names,
    clippy::needless_range_loop
)]

use std::fmt::Write as _;

use crate::codec::{ascii85, lzw, png_predict, run_length, tiff_predict, zlib};
use crate::doc::{
    Doc, Entries, Page, alpha_ramp, card16, circle_mask, palette_hex, plane8, samples,
};
use crate::{hex, jpeg};

/// How many pixels wide each sample of the small test pictures is drawn.
///
/// This is chosen for what the gate can resolve, not for the look of the page. Drawn 4 pixels
/// wide, the blocks of a 32 x 24 picture are mostly edge, and two correct renderers that round
/// or place them a pixel differently disagree about nearly all of it: measured against each
/// other the two oracles agree to 0.95 there, and to 0.97 at 12 pixels. A fixture the oracles
/// cannot agree on cannot certify a renderer.
const SCALE: u32 = 12;
/// One 32 x 24 cell and its gap, in pixels.
const CELL_W: u32 = 32 * SCALE + 24;
const CELL_H: u32 = 24 * SCALE + 24;
/// The size a 32 x 24 picture is drawn at.
const DRAWN: (u32, u32) = (32 * SCALE, 24 * SCALE);

/// How one card image is described.
struct Kind<'a> {
    cs: &'a str,
    comps: usize,
    bpc: usize,
    extra: &'a [(&'a str, &'a str)],
}

/// Place a `w` x `h` card image at `(x, y)`, each sample `scale` pixels wide.
fn put(
    pg: &mut Page,
    d: &mut Doc,
    k: &Kind<'_>,
    at: (u32, u32),
    wh: (usize, usize),
    scale: u32,
) -> u32 {
    let mut e = Entries::image(wh.0, wh.1)
        .with("ColorSpace", k.cs)
        .with("BitsPerComponent", k.bpc.to_string());
    for (key, value) in k.extra {
        e = e.with(key, *value);
    }
    let data = samples(wh.0, wh.1, k.comps, k.bpc);
    pg.place(d, &e, &data, at, (wh.0 as u32 * scale, wh.1 as u32 * scale))
}

const fn gray(bpc: usize) -> Kind<'static> {
    Kind {
        cs: "/DeviceGray",
        comps: 1,
        bpc,
        extra: &[],
    }
}

const fn rgb(bpc: usize) -> Kind<'static> {
    Kind {
        cs: "/DeviceRGB",
        comps: 3,
        bpc,
        extra: &[],
    }
}

fn depths(d: &mut Doc) {
    let mut pg = Page::new(20 + 5 * CELL_W, 20 + 4 * CELL_H);
    for (i, bpc) in [1usize, 2, 4, 8, 16].into_iter().enumerate() {
        put(
            &mut pg,
            d,
            &gray(bpc),
            (20 + i as u32 * CELL_W, 20),
            (32, 24),
            4,
        );
    }
    for (i, bpc) in [2usize, 4, 8, 16].into_iter().enumerate() {
        put(
            &mut pg,
            d,
            &rgb(bpc),
            (20 + i as u32 * CELL_W, 140),
            (32, 24),
            4,
        );
    }
    let cmyk = Kind {
        cs: "/DeviceCMYK",
        comps: 4,
        bpc: 8,
        extra: &[],
    };
    put(
        &mut pg,
        d,
        &cmyk,
        (20 + 4 * CELL_W, 20 + CELL_H),
        (32, 24),
        SCALE,
    );
    for (i, bpc) in [1usize, 2, 4, 8].into_iter().enumerate() {
        let n = 1usize << bpc;
        let cs = format!("[/Indexed /DeviceRGB {} <{}>]", n - 1, palette_hex(n));
        let k = Kind {
            cs: &cs,
            comps: 1,
            bpc,
            extra: &[],
        };
        put(
            &mut pg,
            d,
            &k,
            (20 + i as u32 * CELL_W, 20 + 2 * CELL_H),
            (32, 24),
            SCALE,
        );
    }
    let pal: String = (0..16usize).fold(String::new(), |mut s, i| {
        let _ = write!(
            s,
            "{:02X}{:02X}{:02X}{:02X}",
            i * 17,
            255 - i * 17,
            (i * 53) % 256,
            (i % 4) * 40
        );
        s
    });
    let cs = format!("[/Indexed /DeviceCMYK 15 <{pal}>]");
    put(
        &mut pg,
        d,
        &Kind {
            cs: &cs,
            comps: 1,
            bpc: 4,
            extra: &[],
        },
        (20 + 4 * CELL_W, 260),
        (32, 24),
        4,
    );
    // Widths that leave a partial last byte on every row.
    for (i, bpc) in [1usize, 2, 4].into_iter().enumerate() {
        put(
            &mut pg,
            d,
            &gray(bpc),
            (20 + i as u32 * CELL_W, 380),
            (31, 23),
            4,
        );
    }
    put(&mut pg, d, &rgb(4), (20 + 3 * CELL_W, 380), (29, 21), SCALE);
    put(
        &mut pg,
        d,
        &gray(16),
        (20 + 4 * CELL_W, 380),
        (31, 23),
        SCALE,
    );
    pg.finish(d);
}

fn decode_arrays(d: &mut Doc) {
    let mut pg = Page::new(20 + 5 * CELL_W, 20 + 3 * CELL_H);
    let g8 = |dec: &'static [(&'static str, &'static str)]| Kind {
        cs: "/DeviceGray",
        comps: 1,
        bpc: 8,
        extra: dec,
    };
    let row_a: [Kind<'_>; 5] = [
        g8(&[]),
        g8(&[("Decode", "[1 0]")]),
        g8(&[("Decode", "[0.25 0.75]")]),
        g8(&[("Decode", "[0 0.5]")]),
        Kind {
            cs: "/DeviceGray",
            comps: 1,
            bpc: 1,
            extra: &[("Decode", "[1 0]")],
        },
    ];
    for (i, k) in row_a.iter().enumerate() {
        put(&mut pg, d, k, (20 + i as u32 * CELL_W, 20), (32, 24), SCALE);
    }
    let rgbk = |bpc, dec: &'static [(&'static str, &'static str)]| Kind {
        cs: "/DeviceRGB",
        comps: 3,
        bpc,
        extra: dec,
    };
    let row_b: [Kind<'_>; 5] = [
        rgbk(8, &[]),
        rgbk(8, &[("Decode", "[1 0 1 0 1 0]")]),
        rgbk(8, &[("Decode", "[0 1 1 0 0 1]")]),
        rgbk(8, &[("Decode", "[0.5 1 0 1 0 0.5]")]),
        rgbk(16, &[("Decode", "[1 0 1 0 1 0]")]),
    ];
    for (i, k) in row_b.iter().enumerate() {
        put(
            &mut pg,
            d,
            k,
            (20 + i as u32 * CELL_W, 20 + CELL_H),
            (32, 24),
            SCALE,
        );
    }
    let cs = format!("[/Indexed /DeviceRGB 15 <{}>]", palette_hex(16));
    put(
        &mut pg,
        d,
        &Kind {
            cs: &cs,
            comps: 1,
            bpc: 4,
            extra: &[],
        },
        (20, 260),
        (32, 24),
        4,
    );
    put(
        &mut pg,
        d,
        &Kind {
            cs: &cs,
            comps: 1,
            bpc: 4,
            extra: &[("Decode", "[15 0]")],
        },
        (20 + CELL_W, 260),
        (32, 24),
        4,
    );
    for (i, (dec, fill)) in [("[0 1]", "0.8 0.1 0.1"), ("[1 0]", "0.1 0.2 0.9")]
        .into_iter()
        .enumerate()
    {
        pg.raw(&format!("{fill} rg\n"));
        let e = Entries::image(32, 24)
            .with("ImageMask", "true")
            .with("BitsPerComponent", "1")
            .with("Decode", dec);
        pg.place(
            d,
            &e,
            &samples(32, 24, 1, 1),
            (20 + (2 + i as u32) * CELL_W, 20 + 2 * CELL_H),
            DRAWN,
        );
    }
    let cmyk = Kind {
        cs: "/DeviceCMYK",
        comps: 4,
        bpc: 8,
        extra: &[("Decode", "[1 0 1 0 1 0 1 0]")],
    };
    put(
        &mut pg,
        d,
        &cmyk,
        (20 + 4 * CELL_W, 20 + 2 * CELL_H),
        (32, 24),
        SCALE,
    );
    pg.finish(d);
}

fn background(pg: &mut Page, w: u32, h: u32) {
    pg.rect("0.85 0.90 0.55", (0, 0), (w, h));
    let mut x = 0;
    while x < w {
        pg.rect("0.30 0.45 0.80", (x, 0), (18, h));
        x += 36;
    }
}

/// Image samples pre-blended against `matte` (8-bit) by `alpha`, as `/Matte` describes.
fn preblended(w: usize, h: usize, matte: [u32; 3], alpha: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    for i in 0..w * h {
        let a = u32::from(alpha[i]);
        for (c, m) in matte.iter().enumerate() {
            let s = u32::from(card16(i % w, i / w, w, h, c) >> 8);
            out.push(((m * (255 - a) + s * a + 127) / 255) as u8);
        }
    }
    out
}

fn masks(d: &mut Doc) {
    let (page_w, page_h) = (20 + 5 * CELL_W, 20 + 4 * CELL_H);
    let mut pg = Page::new(page_w, page_h);
    background(&mut pg, page_w, page_h);
    let at = |col: u32, row: u32| (20 + col * CELL_W, 20 + row * CELL_H);
    // Row 0: stencil masks and colour-key masks.
    for (i, (dec, fill)) in [("[0 1]", "0.8 0.1 0.1"), ("[1 0]", "0.1 0.2 0.9")]
        .into_iter()
        .enumerate()
    {
        pg.raw(&format!("{fill} rg\n"));
        let e = Entries::image(32, 24)
            .with("ImageMask", "true")
            .with("BitsPerComponent", "1")
            .with("Decode", dec);
        pg.place(d, &e, &samples(32, 24, 1, 1), at(i as u32, 0), DRAWN);
    }
    put(
        &mut pg,
        d,
        &Kind {
            cs: "/DeviceRGB",
            comps: 3,
            bpc: 8,
            extra: &[("Mask", "[250 255 30 50 30 50]")],
        },
        at(2, 0),
        (32, 24),
        4,
    );
    put(
        &mut pg,
        d,
        &Kind {
            cs: "/DeviceGray",
            comps: 1,
            bpc: 8,
            extra: &[("Mask", "[250 255]")],
        },
        at(3, 0),
        (32, 24),
        4,
    );
    let cs = format!("[/Indexed /DeviceRGB 15 <{}>]", palette_hex(16));
    put(
        &mut pg,
        d,
        &Kind {
            cs: &cs,
            comps: 1,
            bpc: 4,
            extra: &[("Mask", "[15 15]")],
        },
        at(4, 0),
        (32, 24),
        4,
    );
    // Row 1: explicit masks (same size, double resolution, inverted by /Decode, on grey).
    let mask = |d: &mut Doc, w: usize, h: usize, decode: bool| {
        let mut e = Entries::image(w, h)
            .with("ImageMask", "true")
            .with("BitsPerComponent", "1");
        if decode {
            e = e.with("Decode", "[1 0]");
        }
        d.stream(&e, &circle_mask(w, h))
    };
    let (m1, m2, m3) = (
        mask(d, 32, 24, false),
        mask(d, 64, 48, false),
        mask(d, 32, 24, true),
    );
    for (i, (m, cs)) in [
        (m1, "/DeviceRGB"),
        (m2, "/DeviceRGB"),
        (m3, "/DeviceRGB"),
        (m1, "/DeviceGray"),
    ]
    .into_iter()
    .enumerate()
    {
        let comps = if cs == "/DeviceRGB" { 3 } else { 1 };
        let mref = format!("{m} 0 R");
        let k = Kind {
            cs,
            comps,
            bpc: 8,
            extra: &[("Mask", &mref)],
        };
        put(&mut pg, d, &k, at(i as u32, 1), (32, 24), SCALE);
    }
    // Row 2: soft masks (same size, smaller, larger, inverted by /Decode, on grey).
    let smask = |d: &mut Doc, w: usize, h: usize, decode: bool| {
        let mut e = Entries::image(w, h)
            .with("ColorSpace", "/DeviceGray")
            .with("BitsPerComponent", "8");
        if decode {
            e = e.with("Decode", "[1 0]");
        }
        d.stream(&e, &alpha_ramp(w, h))
    };
    let (s1, s2, s3, s4) = (
        smask(d, 32, 24, false),
        smask(d, 16, 12, false),
        smask(d, 64, 48, false),
        smask(d, 32, 24, true),
    );
    for (i, (m, cs)) in [
        (s1, "/DeviceRGB"),
        (s2, "/DeviceRGB"),
        (s3, "/DeviceRGB"),
        (s4, "/DeviceRGB"),
        (s1, "/DeviceGray"),
    ]
    .into_iter()
    .enumerate()
    {
        let comps = if cs == "/DeviceRGB" { 3 } else { 1 };
        let mref = format!("{m} 0 R");
        let k = Kind {
            cs,
            comps,
            bpc: 8,
            extra: &[("SMask", &mref)],
        };
        put(&mut pg, d, &k, at(i as u32, 2), (32, 24), SCALE);
    }
    // Row 3: /Matte. The samples are pre-blended against the matte colour; a correct reader
    // undoes that, so these should look like the soft-mask row, not like a halo.
    let alpha = alpha_ramp(32, 24);
    for (i, (matte, decl)) in [
        ([51u32, 102, 230], "[0.2 0.4 0.9]"),
        ([0, 0, 0], "[0 0 0]"),
        ([255, 255, 255], "[1 1 1]"),
    ]
    .into_iter()
    .enumerate()
    {
        let e = Entries::image(32, 24)
            .with("ColorSpace", "/DeviceGray")
            .with("BitsPerComponent", "8")
            .with("Matte", decl);
        let _ = e;
        let sm = Entries::image(32, 24)
            .with("ColorSpace", "/DeviceGray")
            .with("BitsPerComponent", "8")
            .with("Matte", decl);
        let smask = d.stream(&sm, &alpha);
        let e = Entries::image(32, 24)
            .with("ColorSpace", "/DeviceRGB")
            .with("BitsPerComponent", "8")
            .with("SMask", format!("{smask} 0 R"));
        pg.place(
            d,
            &e,
            &preblended(32, 24, matte, &alpha),
            at(i as u32, 3),
            DRAWN,
        );
    }
    pg.finish(d);
}

fn jpeg_variants(d: &mut Doc) {
    const N: usize = 64;
    let mut pg = Page::new(20 + 5 * CELL_W, 20 + 2 * CELL_W);
    let planes: Vec<Vec<u8>> = (0..4).map(|c| plane8(N, N, c)).collect();
    let ycc: Vec<(u8, u8, u8)> = (0..N * N)
        .map(|i| jpeg::rgb_to_ycc(planes[0][i], planes[1][i], planes[2][i]))
        .collect();
    let (y, cb, cr): (Vec<u8>, Vec<u8>, Vec<u8>) = (
        ycc.iter().map(|p| p.0).collect(),
        ycc.iter().map(|p| p.1).collect(),
        ycc.iter().map(|p| p.2).collect(),
    );
    let invert = |p: &Vec<u8>| -> Vec<u8> { p.iter().map(|v| 255 - v).collect() };
    let spec = |planes: &[Vec<u8>],
                ids: &[u8],
                subsample: bool,
                adobe: Option<u8>,
                jfif: bool,
                chroma: bool| {
        jpeg::encode(&jpeg::Spec {
            width: N,
            height: N,
            planes,
            subsample_chroma: subsample,
            adobe,
            jfif,
            ids,
            chroma_tables: chroma,
            quality: 92,
        })
    };
    let dct = |cs: &str, decode: Option<&str>| {
        let mut e = Entries::image(N, N)
            .with("ColorSpace", cs)
            .with("BitsPerComponent", "8")
            .with("Filter", "/DCTDecode");
        if let Some(dec) = decode {
            e = e.with("Decode", dec);
        }
        e
    };
    let at = |col: u32, row: u32| (20 + col * CELL_W, 20 + row * CELL_W);
    let size = (64 * 6, 64 * 6);
    let gray_plane = vec![planes[2].clone()];
    let rgb_planes = vec![planes[0].clone(), planes[1].clone(), planes[2].clone()];
    let ycc_planes = vec![y.clone(), cb.clone(), cr.clone()];
    // The Adobe CMYK convention: samples are stored inverted, and `/Decode [1 0 ...]` undoes it.
    let cmyk_inverted: Vec<Vec<u8>> = planes.iter().map(invert).collect();
    // YCCK: the first three components are YCbCr of the *ink* values read as RGB, and the
    // fourth is the inverted black.
    let ycck: Vec<Vec<u8>> = vec![y.clone(), cb.clone(), cr.clone(), invert(&planes[3])];
    let items: Vec<(Entries, Vec<u8>)> = vec![
        (
            dct("/DeviceGray", None),
            spec(&gray_plane, &[1], false, None, true, false),
        ),
        (
            dct("/DeviceRGB", None),
            spec(&ycc_planes, &[1, 2, 3], false, None, true, true),
        ),
        (
            dct("/DeviceRGB", None),
            spec(&ycc_planes, &[1, 2, 3], true, None, true, true),
        ),
        (
            dct("/DeviceRGB", None),
            spec(&rgb_planes, b"RGB", false, Some(0), false, false),
        ),
        (
            dct("/DeviceGray", Some("[1 0]")),
            spec(&gray_plane, &[1], false, None, true, false),
        ),
        (
            dct("/DeviceCMYK", Some("[1 0 1 0 1 0 1 0]")),
            spec(&cmyk_inverted, &[1, 2, 3, 4], false, Some(0), false, false),
        ),
        (
            dct("/DeviceCMYK", Some("[1 0 1 0 1 0 1 0]")),
            spec(&ycck, &[1, 2, 3, 4], false, Some(2), false, true),
        ),
        (
            dct("/DeviceCMYK", None),
            spec(&planes, &[1, 2, 3, 4], false, None, false, false),
        ),
        (
            dct("/DeviceRGB", None),
            include_bytes!("../assets/jpeg_progressive_rgb.jpg").to_vec(),
        ),
    ];
    for (i, (e, data)) in items.iter().enumerate() {
        pg.place(d, e, data, at(i as u32 % 5, i as u32 / 5), size);
    }
    pg.finish(d);
}

fn filters(d: &mut Doc) {
    let (w, h) = (24usize, 16usize);
    let raw = samples(w, h, 3, 8);
    let raw16 = samples(w, h, 1, 16);
    let png = |p: u32| zlib(&png_predict(&raw, w * 3, 3, p));
    let params =
        |p: u32| format!("<< /Predictor {p} /Colors 3 /BitsPerComponent 8 /Columns {w} >>");
    let rgb = |e: Entries| {
        e.with("ColorSpace", "/DeviceRGB")
            .with("BitsPerComponent", "8")
    };
    let base = || Entries::image(w, h);
    let mut items: Vec<(Entries, Vec<u8>)> =
        vec![(rgb(base()).with("Filter", "/FlateDecode"), zlib(&raw))];
    for p in 10..=15 {
        items.push((
            rgb(base())
                .with("Filter", "/FlateDecode")
                .with("DecodeParms", params(p)),
            png(p),
        ));
    }
    items.push((
        rgb(base()).with("Filter", "/FlateDecode").with(
            "DecodeParms",
            format!("<< /Predictor 2 /Colors 3 /BitsPerComponent 8 /Columns {w} >>"),
        ),
        zlib(&tiff_predict(&raw, w, 3, 8)),
    ));
    items.push((
        base()
            .with("ColorSpace", "/DeviceGray")
            .with("BitsPerComponent", "16")
            .with("Filter", "/FlateDecode")
            .with(
                "DecodeParms",
                format!("<< /Predictor 2 /Colors 1 /BitsPerComponent 16 /Columns {w} >>"),
            ),
        zlib(&tiff_predict(&raw16, w, 1, 16)),
    ));
    items.push((rgb(base()).with("Filter", "/LZWDecode"), lzw(&raw, 1)));
    items.push((
        rgb(base())
            .with("Filter", "/LZWDecode")
            .with("DecodeParms", "<< /EarlyChange 0 >>"),
        lzw(&raw, 0),
    ));
    items.push((
        rgb(base())
            .with("Filter", "/LZWDecode")
            .with("DecodeParms", params(12)),
        lzw(&png_predict(&raw, w * 3, 3, 12), 1),
    ));
    items.push((
        rgb(base()).with("Filter", "/RunLengthDecode"),
        run_length(&raw),
    ));
    items.push((
        rgb(base()).with("Filter", "[/ASCII85Decode /FlateDecode]"),
        ascii85(&zlib(&raw)),
    ));
    items.push((
        rgb(base()).with("Filter", "[/ASCIIHexDecode /LZWDecode]"),
        hex(&lzw(&raw, 1)),
    ));
    items.push((
        rgb(base()).with("Filter", "[/ASCII85Decode /RunLengthDecode]"),
        ascii85(&run_length(&raw)),
    ));
    let mut pg = Page::new(20 + 4 * CELL_W, 20 + 4 * (16 * 16 + 24));
    for (i, (e, data)) in items.iter().enumerate() {
        let (col, row) = (i as u32 % 4, i as u32 / 4);
        pg.place(
            d,
            e,
            data,
            (20 + col * CELL_W, 20 + row * (16 * 16 + 24)),
            (24 * 16, 16 * 16),
        );
    }
    pg.finish(d);
}

/// One inline image: its dictionary entries and the encoded data that follows `ID`.
fn inline_image(pg: &mut Page, at: (u32, u32), size: (u32, u32), dict: &str, data: &[u8]) {
    let m = pg.matrix(at, size);
    pg.raw(&format!("q {m} cm\nBI {dict} ID\n"));
    pg.raw_bytes(data);
    pg.raw("\nEI Q\n");
}

fn inline(d: &mut Doc) {
    let mut pg = Page::new(20 + 5 * CELL_W, 20 + 3 * CELL_W);
    let rgb16 = samples(16, 16, 3, 8);
    let gray16 = samples(16, 16, 1, 8);
    let bits = samples(16, 16, 1, 1);
    let two = samples(16, 16, 1, 2);
    let cmyk = samples(16, 16, 4, 8);
    let items: Vec<(&str, Vec<u8>)> = vec![
        ("/W 16 /H 16 /CS /RGB /BPC 8 /F /AHx", hex(&rgb16)),
        ("/W 16 /H 16 /CS /G /BPC 8 /F /A85", ascii85(&gray16)),
        (
            "/W 16 /H 16 /CS /RGB /BPC 8 /F [/AHx /Fl]",
            hex(&zlib(&rgb16)),
        ),
        ("/W 16 /H 16 /CS /G /BPC 1 /D [1 0] /F /AHx", hex(&bits)),
        ("/W 16 /H 16 /IM true /BPC 1 /D [1 0] /F /AHx", hex(&bits)),
        (
            "/W 16 /H 16 /CS [/I /RGB 3 <FF0000 00FF00 0000FF FFFF00>] /BPC 2 /F /AHx",
            hex(&two),
        ),
        ("/W 16 /H 16 /CS /CMYK /BPC 8 /F /AHx", hex(&cmyk)),
        (
            "/W 16 /H 16 /CS /RGB /BPC 8 /F [/AHx /RL]",
            hex(&run_length(&rgb16)),
        ),
        (
            "/W 16 /H 16 /CS /RGB /BPC 8 /F [/A85 /LZW]",
            ascii85(&lzw(&rgb16, 1)),
        ),
        (
            "/W 4 /H 4 /CS /G /BPC 8 /I true /F /AHx",
            hex(&samples(4, 4, 1, 8)),
        ),
        // Unfiltered and binary: the reader must count bytes, not scan for the end marker.
        (
            "/W 8 /H 8 /IM true /BPC 1",
            vec![0x3C, 0x42, 0x99, 0xA5, 0xA5, 0x99, 0x42, 0x3C],
        ),
    ];
    for (i, (dict, data)) in items.iter().enumerate() {
        if dict.contains("/IM") {
            pg.raw("0.8 0.1 0.1 rg\n");
        }
        let (col, row) = (i as u32 % 5, i as u32 / 5);
        inline_image(
            &mut pg,
            (20 + col * CELL_W, 20 + row * CELL_W),
            (16 * 24, 16 * 24),
            dict,
            data,
        );
    }
    pg.finish(d);
}

/// What one 1000 x 1000 cell of the big image holds.
fn big_cell(cx: usize, cy: usize) -> u8 {
    let r = |lo: usize, hi: usize, v: usize| v >= lo && v <= hi;
    if (r(3, 6, cx) && r(3, 16, cy))
        || (r(3, 6, cy) && r(3, 14, cx))
        || (r(9, 11, cy) && r(3, 11, cx))
    {
        return 1; // the letter F, solid black
    }
    if r(12, 17, cx) && r(12, 14, cy) {
        return 2; // one-pixel vertical stripes
    }
    if r(12, 17, cx) && r(15, 16, cy) {
        return 3; // one-pixel horizontal stripes
    }
    if r(12, 17, cx) && r(17, 18, cy) {
        return 4; // one-pixel checkerboard
    }
    if r(0, 1, cx) && r(1, 18, cy) {
        return 5; // four-pixel vertical stripes
    }
    0
}

fn big_row(y: usize) -> Vec<u8> {
    let mut row = Vec::with_capacity(2500);
    for cx in 0..20 {
        let byte = match big_cell(cx, y / 1000) {
            1 => 0x00,
            2 => 0xAA,
            3 => {
                if y % 2 == 0 {
                    0x00
                } else {
                    0xFF
                }
            }
            4 => {
                if y % 2 == 0 {
                    0xAA
                } else {
                    0x55
                }
            }
            5 => 0xF0,
            _ => 0xFF,
        };
        row.extend(std::iter::repeat_n(byte, 125));
    }
    row
}

fn big_bilevel(d: &mut Doc) {
    // 20000 x 20000 bits is 50 MB. RunLength then Flate shrinks it to a few kilobytes and
    // makes the filter chain part of the test.
    let mut rle = Vec::new();
    for y in 0..20_000 {
        let mut r = run_length(&big_row(y));
        r.pop();
        rle.extend(r);
    }
    rle.push(128);
    let e = Entries::image(20_000, 20_000)
        .with("ColorSpace", "/DeviceGray")
        .with("BitsPerComponent", "1")
        .with("Filter", "[/FlateDecode /RunLengthDecode]");
    let mut pg = Page::new(750, 750);
    pg.place(d, &e, &zlib(&rle), (25, 25), (700, 700));
    pg.finish(d);
}

/// 8-bit grey that looks like content rather than a test of aliasing: a ramp, sharp-edged
/// blocks, a band of 12-row bars like ruled text, and 16-pixel diagonal hatching. Both
/// reference renderers resolve all of it at the sizes used here, so they can be compared.
fn photo_gray(w: usize, h: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(w * h);
    for y in 0..h {
        for x in 0..w {
            let mut v = 60 + x * 120 / (w - 1) + y * 60 / (h - 1);
            if (100..500).contains(&x) && (120..320).contains(&y) {
                v = 30;
            }
            if (700..1100).contains(&x) && (200..420).contains(&y) {
                v = 225;
            }
            if (100..1100).contains(&x) && (480..680).contains(&y) && (y / 12) % 2 == 0 {
                v = 20;
            }
            if (100..700).contains(&x) && (720..860).contains(&y) && ((x + y) / 8) % 2 == 0 {
                v = 240;
            }
            out.push(v.min(255) as u8);
        }
    }
    out
}

/// A page of glyph-like blocks as a 600-dpi-style 1-bit scan: 0 is ink, strokes 6 px wide.
fn scan_page(w: usize, h: usize) -> Vec<u8> {
    let glyph = |g: usize, lx: usize, ly: usize| -> bool {
        match g {
            0 => !(3..11).contains(&lx) || !(3..19).contains(&ly),
            1 => (5..8).contains(&lx),
            2 => (2..5).contains(&ly) || (17..20).contains(&ly),
            3 => (lx * 22 / 14).abs_diff(ly) < 3,
            4 => (5..8).contains(&lx) || (9..12).contains(&ly),
            5 => {
                let (dx, dy) = (lx as i64 - 7, ly as i64 - 11);
                dx * dx + dy * dy < 40
            }
            6 => (2..5).contains(&lx) || (9..12).contains(&lx),
            _ => lx < 4 || ly >= 18,
        }
    };
    let mut out = Vec::new();
    for y in 0..h {
        let mut row = vec![1u32; w];
        let (line, ly) = (y / 96, y % 96);
        if ly < 44 && (1..h / 96).contains(&line) {
            for x in 200..w - 200 {
                let (cell, lx) = ((x - 200) / 32, (x - 200) % 32);
                if lx < 28
                    && glyph((cell * 7 + line * 13) % 8, lx / 2, ly / 2)
                    && (cell + line) % 9 != 0
                {
                    row[x] = 0;
                }
            }
        }
        out.extend(crate::codec::pack_row(&row, 1));
    }
    out
}

fn downscale(d: &mut Doc) {
    let mut pg = Page::new(1000, 900);
    let (w, h) = (1200, 900);
    let e = Entries::image(w, h)
        .with("ColorSpace", "/DeviceGray")
        .with("BitsPerComponent", "8")
        .with("Filter", "/FlateDecode")
        .with(
            "DecodeParms",
            format!("<< /Predictor 12 /Colors 1 /BitsPerComponent 8 /Columns {w} >>"),
        );
    pg.place(
        d,
        &e,
        &zlib(&png_predict(&photo_gray(w, h), w, 1, 12)),
        (25, 25),
        (560, 420),
    );
    let (sw, sh) = (2400, 1600);
    let e = Entries::image(sw, sh)
        .with("ColorSpace", "/DeviceGray")
        .with("BitsPerComponent", "1")
        .with("Filter", "/FlateDecode");
    pg.place(d, &e, &zlib(&scan_page(sw, sh)), (25, 470), (600, 400));
    // The same kind of picture under a rotation, where there is no pixel grid to line up with.
    let (rw, rh) = (800usize, 800usize);
    let stripes: Vec<u8> = (0..rw * rh)
        .map(|i| {
            if ((i % rw) + (i / rw)) % 16 < 8 {
                255
            } else {
                0
            }
        })
        .collect();
    let e = Entries::image(rw, rh)
        .with("ColorSpace", "/DeviceGray")
        .with("BitsPerComponent", "8")
        .with("Filter", "/FlateDecode");
    let id = d.stream(&e, &zlib(&stripes));
    // 144 pt square turned 30 degrees about its lower-left corner, with room for the swing.
    let (c, s) = (0.866_025_4_f64, 0.5_f64);
    let side = 144.0;
    pg.place_with(
        id,
        &format!(
            "{:.3} {:.3} {:.3} {:.3} {:.2} {:.2}",
            c * side,
            s * side,
            -s * side,
            c * side,
            520.0 * 0.48 + 72.0,
            100.0
        ),
    );
    pg.finish(d);
}

pub(crate) fn build(_seed: u64) -> Vec<u8> {
    let mut d = Doc::new();
    depths(&mut d);
    decode_arrays(&mut d);
    masks(&mut d);
    jpeg_variants(&mut d);
    filters(&mut d);
    inline(&mut d);
    big_bilevel(&mut d);
    downscale(&mut d);
    d.finish()
}
