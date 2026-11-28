//! DeviceCMYK to RGB, the way Adobe's products draw it rather than the way arithmetic would.
//!
//! Subtracting each ink from white, `(1 - c) * (1 - k)`, draws pure cyan as (0, 255, 255), a
//! colour no press can print and no Adobe product shows. Acrobat draws it as (0, 174, 239), and
//! black ink as the dark grey (35, 31, 32) rather than zero. This conversion reproduces that: a
//! multilinear interpolation between the sixteen corners of the CMYK cube.
//!
//! The corner values were *measured*, not copied. Ghostscript and Poppler are independent
//! engines, and at all sixteen corners they draw the same colour to within one level (and the
//! familiar Adobe swatch values among them); the table is their average. Poppler also
//! interpolates between the corners in this way, and the model reproduces it to under one level
//! over three hundred random colours. `MuPDF` draws `1 - min(1, c + k)` instead, which is the
//! one place this deliberately differs from it. See `docs/decisions/0008-cmyk-conversion.md`.

/// The colour at each corner of the cube, in 0..=255. The index is `c * 8 + m * 4 + y * 2 + k`,
/// each of those 0 or 1.
const CORNERS: [[f64; 3]; 16] = [
    [255.0, 255.0, 255.0], // paper
    [35.0, 31.0, 32.0],    // K
    [255.0, 242.0, 0.0],   // Y
    [27.5, 26.0, 0.0],     // Y K
    [236.0, 0.0, 140.0],   // M
    [35.5, 0.0, 0.0],      // M K
    [237.0, 28.0, 36.0],   // M Y
    [34.0, 0.0, 0.0],      // M Y K
    [0.0, 173.5, 239.0],   // C
    [0.0, 14.5, 35.5],     // C K
    [0.0, 166.0, 80.0],    // C Y
    [0.0, 18.5, 0.0],      // C Y K
    [46.0, 48.5, 146.0],   // C M
    [0.0, 0.0, 1.5],       // C M K
    [54.0, 54.0, 57.0],    // C M Y
    [0.0, 0.0, 0.0],       // C M Y K
];

/// Convert CMYK, each in 0..=1, to RGB in 0..=1. Inputs outside the range are clamped.
#[must_use]
pub fn cmyk_to_rgb(c: f64, m: f64, y: f64, k: f64) -> [f64; 3] {
    let ink = [c, m, y, k].map(|v| v.clamp(0.0, 1.0));
    let mut out = [0.0; 3];
    for (index, corner) in CORNERS.iter().enumerate() {
        let mut weight = 1.0;
        for (axis, &v) in ink.iter().enumerate() {
            weight *= if (index >> (3 - axis)) & 1 == 1 {
                v
            } else {
                1.0 - v
            };
        }
        for (o, &channel) in out.iter_mut().zip(corner) {
            *o += weight * channel;
        }
    }
    out.map(|v| (v / 255.0).clamp(0.0, 1.0))
}

#[cfg(test)]
mod tests {
    use super::cmyk_to_rgb;

    fn rgb8(c: f64, m: f64, y: f64, k: f64) -> [i32; 3] {
        cmyk_to_rgb(c, m, y, k).map(|v| (v * 255.0).round() as i32)
    }

    fn near(got: [i32; 3], want: [i32; 3], tolerance: i32) -> bool {
        got.iter()
            .zip(want)
            .all(|(g, w)| (g - w).abs() <= tolerance)
    }

    #[test]
    fn the_primaries_are_the_colours_adobe_draws_and_not_the_saturated_ones_arithmetic_gives() {
        assert!(
            near(rgb8(1.0, 0.0, 0.0, 0.0), [0, 174, 239], 1),
            "{:?}",
            rgb8(1.0, 0.0, 0.0, 0.0)
        );
        assert!(near(rgb8(0.0, 1.0, 0.0, 0.0), [236, 0, 140], 1));
        assert!(near(rgb8(0.0, 0.0, 1.0, 0.0), [255, 242, 0], 1));
        assert!(
            near(rgb8(0.0, 0.0, 0.0, 1.0), [35, 31, 32], 1),
            "black ink is not pure black"
        );
        assert!(near(rgb8(0.0, 1.0, 1.0, 0.0), [237, 28, 36], 1), "red");
        assert!(near(rgb8(1.0, 0.0, 1.0, 0.0), [0, 166, 80], 1), "green");
        assert!(near(rgb8(1.0, 1.0, 0.0, 0.0), [46, 49, 146], 1), "blue");
    }

    #[test]
    fn no_ink_is_paper_and_all_the_ink_is_black() {
        assert_eq!(rgb8(0.0, 0.0, 0.0, 0.0), [255, 255, 255]);
        assert_eq!(rgb8(1.0, 1.0, 1.0, 1.0), [0, 0, 0]);
    }

    #[test]
    fn mid_tones_match_what_poppler_draws() {
        // Colours and the RGB `pdftoppm` drew for them, which the corner interpolation
        // reproduces. A model that merely got the corners right would not.
        for (cmyk, want) in MEASURED {
            let got = rgb8(cmyk[0], cmyk[1], cmyk[2], cmyk[3]);
            assert!(
                near(got, want, 2),
                "{cmyk:?}: got {got:?}, poppler drew {want:?}"
            );
        }
    }

    #[test]
    fn more_black_never_lightens_any_channel_and_the_input_is_clamped() {
        // Black is the one ink for which this holds everywhere: at every corner of the cube,
        // adding K lowers every channel. (It does not hold for the other inks: cyan on top of
        // magenta raises blue, because the cyan corner has more blue than the magenta one.)
        for (c, m, y) in [
            (0.0, 0.0, 0.0),
            (0.3, 0.6, 0.1),
            (1.0, 0.0, 1.0),
            (0.5, 0.5, 0.5),
            (1.0, 1.0, 0.0),
        ] {
            let mut previous = cmyk_to_rgb(c, m, y, 0.0);
            for step in 1..=10 {
                let next = cmyk_to_rgb(c, m, y, f64::from(step) / 10.0);
                assert!(
                    previous.iter().zip(next).all(|(p, n)| n <= *p + 1e-9),
                    "more black lightened ({c}, {m}, {y}): {previous:?} -> {next:?}"
                );
                previous = next;
            }
        }
        assert_eq!(
            cmyk_to_rgb(-3.0, 2.0, 0.5, 0.0),
            cmyk_to_rgb(0.0, 1.0, 0.5, 0.0)
        );
    }

    const MEASURED: [([f64; 4], [i32; 3]); 5] = [
        ([1.0, 0.6, 0.75, 1.0], [0, 7, 4]),
        ([0.6, 0.75, 0.9, 0.25], [94, 62, 46]),
        ([0.1, 0.9, 0.1, 0.5], [125, 17, 72]),
        ([0.9, 0.25, 0.4, 0.25], [28, 112, 122]),
        ([0.75, 0.25, 1.0, 0.5], [40, 83, 29]),
    ];
}
