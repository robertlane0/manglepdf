//! G3.1: our render of each Tier-A render fixture against two independent oracles, 150 dpi.
//!
//! `FINISH.md` sets the bar: per page, SSIM of at least 0.95 against the better of the two
//! oracles (where `mutool` and `pdftoppm` disagree with each other, no renderer can be right
//! about both), and a median of at least 0.985 over the lot.
//!
//! The corpus half of the gate (Tier B) lives in `wild_corpus.rs`. This is the half that runs
//! on fixtures built to isolate one feature each, so a failing page names its cause.
//!
//! A page below the bar must be listed in `KNOWN_GAPS` with the reason. The test fails if an
//! unlisted page falls below the bar, and also if a listed page has recovered, so the list
//! can neither hide a regression nor outlive its cause. The median is asserted once the
//! list is empty, which is when the gate is meant to be met.
//!
//! Skipped, loudly, when either oracle is absent: a gate that passes without measuring is
//! worse than none.
//!
//! It is `#[ignore]`d, and named on the sanctioned list in `xtask/src/policy.rs`, for the
//! same reason the corpus run is: SSIM over some thirty megapixels of oracle output costs
//! minutes, and about fifty microseconds a pixel unoptimised. Run it deliberately:
//!
//! ```text
//! cargo test --release -p mangle-render --test oracle_gate -- --ignored --nocapture
//! ```
//!
//! The plumbing it stands on (the PPM reader, the cropping, the fixture selection) is tested
//! below without the oracles, in the ordinary suite.

#![forbid(unsafe_code)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::float_cmp,
    clippy::many_single_char_names,
    clippy::too_many_lines
)]

use std::path::{Path, PathBuf};
use std::process::Command;

use mangle_content::Resources;
use mangle_doc::PageTree;
use mangle_render::{Image, RenderOptions, SsimOptions, compare, render_page};
use mangle_syntax::{Document, Object, OpenOptions};
use mangle_testkit::{fixtures_dir, flatten_rgba_onto_paper, pam_to_rgba, read_pam};

const DPI: f64 = 150.0;
const PAGE_FLOOR: f64 = 0.95;
const MEDIAN_FLOOR: f64 = 0.985;

/// Fixtures the gate covers: F12 to F22 and F31, whichever exist.
fn in_gate(name: &str) -> bool {
    let Some(rest) = name.strip_prefix('F') else {
        return false;
    };
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    let is_pdf = Path::new(name)
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("pdf"));
    matches!(digits.parse::<u32>(), Ok(12..=22 | 31)) && is_pdf
}

/// Pages below the bar today: (fixture id, 1-based page, why).
const KNOWN_GAPS: &[(&str, usize, &str)] = &[
    (
        "F17",
        1,
        "D39: exact decode, but mutool shifts upscaled bilevel edges a pixel and poppler smooths them",
    ),
    ("F17", 2, "D39: as page 1"),
    ("F17", 3, "D39: as page 1"),
    ("F17", 4, "D39: as page 1"),
    (
        "F17",
        6,
        "D40: damaged rows; the oracles disagree with each other (0.80) and the picture is not drawn (D33)",
    ),
    (
        "F17",
        7,
        "D34: no JBIG2 decoder (generic regions, arithmetic)",
    ),
    ("F17", 8, "D34: no JBIG2 decoder (generic regions, MMR)"),
    (
        "F17",
        9,
        "D34: no JBIG2 decoder (MMR, every CCITT run length)",
    ),
    (
        "F17",
        10,
        "D34: no JBIG2 decoder (symbol dictionary and text region, with globals)",
    ),
    ("F18", 1, "D22: no JPEG 2000 decoder (raw codestreams)"),
    ("F18", 2, "D22: no JPEG 2000 decoder (JP2 files)"),
    ("F18", 3, "D22: no JPEG 2000 decoder (palette)"),
    (
        "F18",
        4,
        "D22: no JPEG 2000 decoder (alpha ignored; mutool also applies it, so this page is two defects)",
    ),
    (
        "F18",
        5,
        "D22: no JPEG 2000 decoder (/SMaskInData 1; poppler draws garbage for it)",
    ),
    ("F18", 6, "D22: no JPEG 2000 decoder (CMYK)"),
];

fn tool_present(tool: &str, arg: &str) -> bool {
    Command::new(tool).arg(arg).output().is_ok()
}

fn flatten(image: &Image) -> Image {
    Image {
        width: image.width,
        height: image.height,
        pixels: flatten_rgba_onto_paper(&image.pixels),
    }
}

fn crop(image: &Image, w: usize, h: usize) -> Image {
    let mut out = Image::new(w, h);
    for y in 0..h {
        for x in 0..w {
            if let Some(p) = image.get(x, y) {
                out.put(x, y, p);
            }
        }
    }
    out
}

/// A binary PPM (`P6`), which is what `pdftoppm` writes by default.
fn read_ppm(data: &[u8]) -> Option<Image> {
    let mut pos = 2;
    let mut tokens = Vec::new();
    while tokens.len() < 3 {
        while data.get(pos)?.is_ascii_whitespace() {
            pos += 1;
        }
        let start = pos;
        while !data.get(pos)?.is_ascii_whitespace() {
            pos += 1;
        }
        tokens.push(
            std::str::from_utf8(&data[start..pos])
                .ok()?
                .parse::<usize>()
                .ok()?,
        );
    }
    pos += 1;
    let (w, h) = (tokens[0], tokens[1]);
    let body = data.get(pos..pos + w * h * 3)?;
    let mut image = Image::new(w, h);
    for (i, px) in body.chunks_exact(3).enumerate() {
        image.put(i % w, i / w, [px[0], px[1], px[2], 255]);
    }
    Some(image)
}

fn pages_of(doc: &Document) -> Vec<mangle_doc::pages::Page> {
    let catalog = doc.catalog().expect("catalogue");
    let root = catalog
        .get("Pages")
        .and_then(Object::as_ref_id)
        .expect("/Pages");
    PageTree::build(doc, root)
        .expect("page tree")
        .pages()
        .to_vec()
}

fn resources_for(doc: &Document, page: &mangle_doc::pages::Page) -> Resources {
    page.inherited
        .resources
        .as_ref()
        .and_then(|o| doc.resolve_object(o))
        .and_then(|o| o.as_dict().cloned())
        .map(|d| Resources::from_dict(&d, &|o| doc.resolve_object(o)))
        .unwrap_or_default()
}

fn ssim(a: &Image, b: &Image) -> f64 {
    let (w, h) = (a.width.min(b.width), a.height.min(b.height));
    let c = compare(&crop(a, w, h), &crop(b, w, h), &SsimOptions::default());
    if c.refused.is_some() {
        0.0
    } else {
        c.metrics.ssim
    }
}

struct Row {
    id: String,
    page: usize,
    mutool: f64,
    poppler: f64,
}

impl Row {
    fn best(&self) -> f64 {
        self.mutool.max(self.poppler)
    }
}

fn measure(pdf: &Path, scratch: &Path) -> Vec<Row> {
    let id = pdf
        .file_name()
        .unwrap()
        .to_string_lossy()
        .split('_')
        .next()
        .unwrap()
        .to_string();
    let bytes = std::fs::read(pdf).unwrap();
    let doc = Document::open(bytes, OpenOptions::default()).expect("fixture opens");
    let pages = pages_of(&doc);

    let pattern = scratch.join(format!("{id}-mu-%d.pam"));
    let _ = Command::new("mutool")
        .args(["draw", "-q", "-r", &format!("{DPI:.0}"), "-F", "pam", "-o"])
        .arg(&pattern)
        .arg(pdf)
        .output();

    let mut rows = Vec::new();
    for (i, page) in pages.iter().enumerate() {
        let number = i + 1;
        let ours = flatten(
            &render_page(
                &doc,
                page,
                &resources_for(&doc, page),
                RenderOptions {
                    scale: DPI / 72.0,
                    ..RenderOptions::default()
                },
            )
            .image,
        );
        let mu = std::fs::read(scratch.join(format!("{id}-mu-{number}.pam")))
            .ok()
            .and_then(|d| read_pam(&d))
            .map(|(w, h, depth, body)| {
                flatten(&Image {
                    width: w,
                    height: h,
                    pixels: pam_to_rgba(w, h, depth, &body),
                })
            });
        let stem = scratch.join(format!("{id}-pp-{number}"));
        let _ = Command::new("pdftoppm")
            .args([
                "-r",
                &format!("{DPI:.0}"),
                "-f",
                &number.to_string(),
                "-l",
                &number.to_string(),
                "-singlefile",
            ])
            .arg(pdf)
            .arg(&stem)
            .output();
        let pp = std::fs::read(stem.with_extension("ppm"))
            .ok()
            .and_then(|d| read_ppm(&d));
        rows.push(Row {
            id: id.clone(),
            page: number,
            mutool: mu.map_or(0.0, |m| ssim(&ours, &m)),
            poppler: pp.map_or(0.0, |p| ssim(&ours, &p)),
        });
    }
    rows
}

#[test]
#[ignore = "G3.1 over the fixtures costs minutes: cargo test --release -p mangle-render --test oracle_gate -- --ignored --nocapture"]
fn the_render_fixtures_meet_the_oracle_gate_at_150_dpi() {
    if !(tool_present("mutool", "-v") && tool_present("pdftoppm", "-v")) {
        eprintln!("SKIPPED: the oracle gate needs both `mutool` and `pdftoppm` on PATH");
        return;
    }
    let Some(dir) = fixtures_dir() else {
        eprintln!("SKIPPED: no fixtures directory");
        return;
    };
    let mut files: Vec<PathBuf> = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.file_name().is_some_and(|n| in_gate(&n.to_string_lossy())))
        .collect();
    files.sort();
    assert!(
        !files.is_empty(),
        "no gate fixtures found in {}",
        dir.display()
    );

    let scratch = std::env::temp_dir().join(format!("oracle-gate-{}", std::process::id()));
    std::fs::create_dir_all(&scratch).unwrap();
    let mut rows = Vec::new();
    for pdf in &files {
        let started = std::time::Instant::now();
        let measured = measure(pdf, &scratch);
        eprintln!(
            "{}: {} pages in {:.1}s",
            pdf.display(),
            measured.len(),
            started.elapsed().as_secs_f64()
        );
        rows.extend(measured);
    }
    let _ = std::fs::remove_dir_all(&scratch);

    println!(
        "\n{:<5} {:>4} {:>8} {:>8} {:>8}",
        "id", "page", "mutool", "poppler", "best"
    );
    let mut failures = Vec::new();
    for r in &rows {
        let known = KNOWN_GAPS
            .iter()
            .find(|(id, p, _)| *id == r.id && *p == r.page);
        let below = r.best() < PAGE_FLOOR;
        let note = match (below, known) {
            (true, Some((_, _, why))) => format!("  known gap: {why}"),
            (true, None) => {
                failures.push(format!(
                    "{} page {} is at {:.4}, below {PAGE_FLOOR}",
                    r.id,
                    r.page,
                    r.best()
                ));
                "  BELOW THE BAR".to_string()
            }
            (false, Some(_)) => {
                failures.push(format!(
                    "{} page {} has recovered ({:.4}): remove it from KNOWN_GAPS",
                    r.id,
                    r.page,
                    r.best()
                ));
                "  recovered".to_string()
            }
            (false, None) => String::new(),
        };
        println!(
            "{:<5} {:>4} {:>8.4} {:>8.4} {:>8.4}{note}",
            r.id,
            r.page,
            r.mutool,
            r.poppler,
            r.best()
        );
    }
    let mut bests: Vec<f64> = rows.iter().map(Row::best).collect();
    bests.sort_by(f64::total_cmp);
    let median = bests[bests.len() / 2];
    let below = bests.iter().filter(|&&b| b < PAGE_FLOOR).count();
    println!(
        "{} pages, median {median:.4}, {below} below {PAGE_FLOOR}",
        rows.len()
    );
    if KNOWN_GAPS.is_empty() && median < MEDIAN_FLOOR {
        failures.push(format!("the median {median:.4} is below {MEDIAN_FLOOR}"));
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn the_gate_covers_f12_to_f22_and_f31_and_nothing_else() {
    for name in [
        "F12_render_paths_clip.pdf",
        "F16_render_images.pdf",
        "F22_x.pdf",
        "F31_y.pdf",
    ] {
        assert!(in_gate(name), "{name} should be in the gate");
    }
    for name in [
        "F11_x.pdf",
        "F23_annots_foreign.pdf",
        "F30_x.pdf",
        "F16_render_images.txt",
        "MANIFEST.toml",
    ] {
        assert!(!in_gate(name), "{name} should not be in the gate");
    }
}

#[test]
fn a_ppm_is_read_the_way_pdftoppm_writes_it() {
    let mut data = b"P6\n3 2\n255\n".to_vec();
    data.extend_from_slice(&[
        255, 0, 0, 0, 255, 0, 0, 0, 255, 10, 20, 30, 40, 50, 60, 70, 80, 90,
    ]);
    let image = read_ppm(&data).expect("a valid PPM");
    assert_eq!((image.width, image.height), (3, 2));
    assert_eq!(image.get(1, 0), Some([0, 255, 0, 255]));
    assert_eq!(image.get(2, 1), Some([70, 80, 90, 255]));
    assert!(
        read_ppm(&data[..data.len() - 1]).is_none(),
        "a truncated body is refused"
    );
}

#[test]
fn comparison_crops_to_the_common_area_and_identical_images_score_one() {
    let a = Image::filled(40, 30, [200, 100, 50, 255]);
    let b = Image::filled(41, 30, [200, 100, 50, 255]);
    assert!(
        (ssim(&a, &b) - 1.0).abs() < 1e-9,
        "a one-pixel size difference is cropped, not scored as a failure"
    );
    let c = Image::filled(40, 30, [0, 0, 0, 255]);
    assert!(ssim(&a, &c) < 0.5, "different images do not score as alike");
}
