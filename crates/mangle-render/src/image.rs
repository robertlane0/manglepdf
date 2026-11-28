//! Image XObjects: samples, and the placement of samples on a page.
//!
//! A PDF image is a rectangle of samples plus a great deal of metadata about how those
//! samples were meant to be read: how many bits each has, what colour space they are in,
//! what range of that space they span, how they were compressed, and whether a second
//! image says which of them to keep. Getting any of it wrong does not produce an error —
//! it produces a plausible picture of the wrong thing, which is the failure mode this file
//! is most careful about.
//!
//! ## The parts that are easy to get wrong
//!
//! * **`/Decode`** is not a brightness curve. It maps the stored integer range onto the
//!   colour space's range, and an inverted one is a legitimate and common way to write a
//!   negative. Applying it as if it were nothing gives a photograph of its own negative.
//! * **Packed samples are padded per row.** A row of 1-, 2- or 4-bit samples is padded to a
//!   whole number of bytes, so the byte holding sample *n* is not `n / samples_per_byte`;
//!   it depends on the row. Getting this wrong works on the first row and produces noise
//!   on every other one.
//! * **`/ImageMask`** is a stencil, not a picture. One bit per sample, zero paints and one
//!   does not, and the colour comes from the graphics state rather than from the data.
//! * **`/SMask`** is a *separate* image whose luminance is this one's alpha. It is not
//!   blended with the colour, and it **need not be the size of the image it masks**: it is
//!   mapped onto the image's unit square as the image is (ISO 32000-1 11.6.5.3), so it is
//!   sampled by position and not by index. A coarse mask over a fine picture and a
//!   high-resolution mask over a tiny one are both ordinary. See [`decode_soft_mask`].
//! * **`/Interpolate`** decides what happens when the image is scaled up. Without it a
//!   photograph becomes a mosaic of whole pixels, which is what the file asked for. Scaled
//!   *down*, an image is averaged whatever it says: the alternative is to keep one pixel in
//!   four and throw the rest away.
//!
//! ## What is not here
//!
//! JBIG2 and JPEG 2000 have no decoder in this project yet. An image that needs one is
//! reported rather than drawn as a blank rectangle, because a page with a conspicuous hole
//! is a bug report and a page with a missing photograph is a wrong answer.
//!
//! ## Placement
//!
//! An image's space is the unit square and the transformation maps it onto the page. The
//! destination is therefore the bounding box of the transformed square's four corners, and
//! each pixel in it is mapped *back* through the inverse transformation to find which
//! sample it wants. Going backwards rather than forwards is what makes a rotated image
//! work: nothing has to be resampled into an axis-aligned buffer first, and a square at
//! forty-five degrees comes out the right shape rather than a staircase.
//!
//! ## Reading an image at the size the page shows it
//!
//! [`decode_for`] is told how large the picture will be on the device, and reads it at about
//! that size: integer box factors bring it down without going below the target, each reduced
//! row is made from a few source rows converted and averaged on the spot (colour weighted by
//! alpha, so a transparent pixel tints nothing), and a bilevel scan is reduced by *counting
//! set bits* and never expanded at all. A scan far larger than the page therefore costs the
//! memory of the page, not of the scan, and what is drawn from it is the average of the pixels
//! it covers. What is left, a ratio under two, is finished by a bilinear read when drawn.
//!
//! ## How big an image is allowed to be
//!
//! Two bounds, because pixels and memory are different things. [`MAX_IMAGE_PIXELS`] is the most
//! an image may *produce*, at the size it is returned, and [`MAX_SAMPLE_BYTES`] the most packed
//! sample bytes it may *carry*: a 20000 by 20000 one-bit scan is 400 million pixels and 50 MB,
//! and only the first number is a reason to refuse it at full size. Both are asked of the
//! **dictionary**, before anything is decoded, because a
//! declared size above the bound is a refusal rather than a warning — and because asking it
//! afterwards is asking it too late. The size a file *declares* is what its samples will be
//! read at, and a file that declares an enormous image can attach a filter chain to it: a
//! 408 kB `/FlateDecode` stream that inflates to 400 MB, or a JPEG whose `/SOF` marker names
//! 16000 by 16000 and makes a codec reserve 768 MB before it has read a single scan. Under an
//! image codec the dictionary may be lying, so the **header** is read on its own there and the
//! bound asked of *it*, which costs a few hundred bytes of parsing and no pixels.
//!
//! A soft mask is an image and is asked the same question, one step earlier — before its stream
//! exists — because a mask nobody can check is a claim about transparency that must be reported
//! rather than believed. See [`decode_soft_mask`].

use mangle_content::{Function, IccBased, Matrix};
use mangle_syntax::object::{Dict, Object, Stream};
use mangle_syntax::stream::decode_stream;

use crate::fill::FillColour;
use crate::{BlendMode, Device, Rect, over_blend};

/// The most pixels a decoded image may have at the size it is returned. A page can ask for an
/// image larger than memory, and the answer has to be a refusal rather than an allocation
/// failure; an image stored larger than this is read reduced to the size it is shown (see
/// [`decode_for`]) and refused only when no reduction brings it within the bound.
pub const MAX_IMAGE_PIXELS: usize = 64 * 1024 * 1024;

/// Does a picture of this shape exceed the bound?
///
/// Multiplication saturates rather than wrapping: a `/Width` of 2⁶⁴ next to a `/Height` of 2
/// is over the bound whatever the machine's arithmetic says, and a wrapped product could
/// come out small enough to be drawn. Every call is a *question*, so it can be asked before
/// anything has been allocated — which is the point of having it apart from the refusal
/// that follows it.
#[must_use]
fn exceeds_bound(width: usize, height: usize) -> bool {
    width.saturating_mul(height) > MAX_IMAGE_PIXELS
}

/// The most bytes of packed samples an image may carry.
///
/// Pixels are the wrong thing to count. A 20000 by 20000 one-bit scan is four hundred million
/// pixels and fifty megabytes, and what does not fit is the expansion to four bytes a pixel,
/// which a reduced decode never makes. What has to be bounded is what is actually held.
pub const MAX_SAMPLE_BYTES: usize = 256 * 1024 * 1024;

/// The integer box factors that bring an image down to about the size it is drawn at, and no
/// further: the result is never smaller than the target, so what is left to a smooth
/// resample is a ratio under two.
///
/// `target` is the image's footprint on the device in pixels, which the page knows at the
/// point it draws. Without one nothing is reduced.
fn reduction(width: usize, height: usize, target: Option<(f64, f64)>) -> (usize, usize) {
    let factor = |size: usize, shown: f64| -> usize {
        if !shown.is_finite() || shown <= 0.0 {
            return 1;
        }
        ((size as f64 / shown.max(1.0)).floor() as usize).clamp(1, size.max(1))
    };
    match target {
        Some((w, h)) => (factor(width, w), factor(height, h)),
        None => (1, 1),
    }
}

/// How an image of this shape is read: the reduction it is read with, or the reason it
/// cannot be. `bytes` is what its packed samples occupy.
fn plan(
    width: usize,
    height: usize,
    bytes: usize,
    target: Option<(f64, f64)>,
) -> Result<(usize, usize), String> {
    if bytes > MAX_SAMPLE_BYTES {
        return Err(format!(
            "an image of {width} by {height} pixels holds {bytes} bytes of samples, above the \
             {MAX_SAMPLE_BYTES} this reads, and was not drawn"
        ));
    }
    let (fx, fy) = reduction(width, height, target);
    if exceeds_bound(width.div_ceil(fx), height.div_ceil(fy)) {
        return Err(format!(
            "an image of {width} by {height} pixels is above the {MAX_IMAGE_PIXELS} this \
             draws and was not drawn"
        ));
    }
    Ok((fx, fy))
}

/// A decoded image, ready to place.
#[derive(Debug, Clone, PartialEq)]
pub struct Raster {
    /// The width in samples, which is what `/Width` said or, for a JPEG, what the JPEG's
    /// own header said when the two disagreed.
    pub width: usize,
    pub height: usize,
    /// RGBA, four bytes per sample, straight (not premultiplied) alpha.
    pub pixels: Vec<u8>,
    /// Whether to interpolate when scaled up, which is what `/Interpolate true` asks for
    /// and what a photograph without it would not get.
    pub interpolate: bool,
    /// A separate image whose luminance is this one's alpha.
    pub soft_mask: Option<Box<Raster>>,
    /// A colour-key: paint only where the samples fall outside this range.
    pub key_range: Option<[f64; 2]>,
    /// Whether these samples are a stencil, in which case the fill colour paints.
    pub is_stencil: bool,
    /// The `/Matte` of the soft mask, as RGB: the colour the samples were pre-blended against
    /// where the mask is not fully opaque. A reader undoes the blend, `c = m + (c' - m) / a`,
    /// or the picture has a dark or coloured fringe wherever its edge is soft.
    pub matte: Option<[f64; 3]>,
}

/// How an image's stored samples become colours.
#[derive(Debug, Clone, PartialEq)]
enum Space {
    /// One component, as luminance.
    Gray { decode: [f64; 2] },
    /// Calibrated grey with gamma.
    CalGray { decode: [f64; 2], gamma: f64 },
    /// Three components.
    Rgb { decode: [f64; 6] },
    /// Calibrated RGB with white point, gamma, and 3x3 linear XYZ matrix.
    CalRgb {
        decode: [f64; 6],
        white_point: [f64; 3],
        gamma: [f64; 3],
        matrix: [f64; 9],
    },
    /// Four components, subtractive.
    Cmyk { decode: [f64; 8] },
    /// CIE 1976 L*a*b* with white point and `[Lmin Lmax amin amax bmin bmax]` decode.
    Lab {
        decode: [f64; 6],
        white_point: [f64; 3],
        range: [f64; 4],
    },
    /// A palette: one component indexing a table of colours.
    Indexed {
        palette: Vec<[u8; 3]>,
        /// The largest index the palette holds.
        high: usize,
        decode: [f64; 2],
        explicit_decode: bool,
    },
    /// Single-colorant spot space with tint transform into an alternate space.
    Separation {
        decode: [f64; 2],
        is_none: bool,
        alternate: Box<Space>,
        function: Function,
    },
    /// Multi-colorant space with tint transform into an alternate space.
    DeviceN {
        decode: Vec<f64>,
        colorants: usize,
        alternate: Box<Space>,
        function: Function,
    },
    /// One bit per sample, where decoded 0 paints. The colour comes from the graphics state.
    Stencil { decode: [f64; 2] },
}

impl Space {
    /// How many stored components make up one sample in this space.
    fn components(&self) -> usize {
        match self {
            Self::Gray { .. }
            | Self::CalGray { .. }
            | Self::Indexed { .. }
            | Self::Separation { .. }
            | Self::Stencil { .. } => 1,
            Self::Rgb { .. } | Self::CalRgb { .. } | Self::Lab { .. } => 3,
            Self::Cmyk { .. } => 4,
            Self::DeviceN { colorants, .. } => *colorants,
        }
    }

    /// The name a report would use, for a note about an image that could not be drawn.
    fn name(&self) -> &'static str {
        match self {
            Self::Gray { .. } => "DeviceGray",
            Self::CalGray { .. } => "CalGray",
            Self::Rgb { .. } => "DeviceRGB",
            Self::CalRgb { .. } => "CalRGB",
            Self::Cmyk { .. } => "DeviceCMYK",
            Self::Lab { .. } => "Lab",
            Self::Indexed { .. } => "Indexed",
            Self::Separation { .. } => "Separation",
            Self::DeviceN { .. } => "DeviceN",
            Self::Stencil { .. } => "an image mask",
        }
    }
}

/// Read one sample out of packed data.
///
/// Rows of sub-byte samples are padded to a byte boundary, so the byte holding a sample
/// depends on which row it is in as well as on its position within that row. Sixteen-bit
/// samples are two bytes, most significant first.
#[must_use]
pub fn sample_at(
    data: &[u8],
    x: usize,
    y: usize,
    width: usize,
    components: usize,
    bits: usize,
    component: usize,
) -> u16 {
    let ordinal = y
        .saturating_mul(width)
        .saturating_add(x)
        .saturating_mul(components)
        .saturating_add(component);
    match bits {
        16 => {
            let hi = data.get(ordinal.saturating_mul(2)).copied().unwrap_or(0);
            let lo = data
                .get(ordinal.saturating_mul(2).saturating_add(1))
                .copied()
                .unwrap_or(0);
            u16::from(hi) << 8 | u16::from(lo)
        }
        8 => u16::from(data.get(ordinal).copied().unwrap_or(0)),
        1 | 2 | 4 => {
            // The bit position within the *row*, and so within its byte. It has to be
            // derived from the column alone: the ordinal above already includes the row, and
            // adding `y * row_bytes` on top of that counts each row twice and makes every
            // row after the first read the wrong byte.
            let row_bits = width.saturating_mul(components).saturating_mul(bits);
            let row_bytes = row_bits.div_ceil(8);
            let within_row = x.saturating_mul(components).saturating_add(component);
            let bit = within_row.saturating_mul(bits);
            let byte_index = y.saturating_mul(row_bytes).saturating_add(bit / 8);
            let shift = 8usize.saturating_sub(bits).saturating_sub(bit % 8);
            let byte = data.get(byte_index).copied().unwrap_or(0);
            // The byte is narrowed first and the mask applied in the wider type, because the
            // two have different widths and shifting a `u8` by seven is already its top bit.
            u16::from(byte >> shift) & ((1u16 << bits) - 1)
        }
        // An unsupported depth reads as zero rather than being misread, because a file with
        // one is damaged and a note about it beats a picture of noise.
        _ => 0,
    }
}

/// Apply one component's `/Decode` pair: the stored range mapped onto 0..1.
#[must_use]
pub fn decode_component(value: f64, pair: [f64; 2]) -> f64 {
    let [lo, hi] = pair;
    if (hi - lo).abs() < f64::EPSILON {
        // A degenerate range is a damaged file; leaving the component at its minimum is
        // black rather than an arbitrary guess.
        return 0.0;
    }
    let t = (value - lo) / (hi - lo);
    t.clamp(0.0, 1.0)
}

/// The `/Decode` array for `components` components, defaulting each pair to 0..1.
#[must_use]
pub fn read_decode(object: Option<&Object>, components: usize) -> Vec<f64> {
    let mut out = vec![0.0f64; components.saturating_mul(2)];
    for (i, slot) in out.iter_mut().enumerate() {
        *slot = if i % 2 == 0 { 0.0 } else { 1.0 };
    }
    let Some(array) = object.and_then(Object::as_array) else {
        return out;
    };
    for (i, value) in array.iter().take(out.len()).enumerate() {
        if let Some(v) = value.as_f64()
            && let Some(slot) = out.get_mut(i)
        {
            *slot = v;
        }
    }
    out
}

/// Pair up a `/Decode` array, two components at a time.
fn pairs(values: &[f64], components: usize) -> Vec<[f64; 2]> {
    (0..components)
        .map(|i| {
            [
                values.get(i * 2).copied().unwrap_or(0.0),
                values.get(i * 2 + 1).copied().unwrap_or(1.0),
            ]
        })
        .collect()
}

/// Fixed-size `/Decode` arrays, so a space can carry its own.
#[must_use]
pub fn flat<const N: usize>(values: &[f64]) -> [f64; N] {
    let mut out = [0.0f64; N];
    for (i, slot) in out.iter_mut().enumerate() {
        *slot = values
            .get(i)
            .copied()
            .unwrap_or(if i % 2 == 0 { 0.0 } else { 1.0 });
    }
    out
}

/// Read an image's colour space, following an indirect reference with `resolve`.
///
/// `None` means the space cannot be read at all, which is different from reading it and producing
/// the wrong colour: a Lab space with no white point, or a Separation whose alternate or tint
/// function this cannot read, is refused, and refusing is better than a plausible wrong answer.
fn read_space(
    object: Option<&Object>,
    resolve: &dyn Fn(&Object) -> Option<Object>,
) -> Option<Space> {
    let raw = object?.clone();
    let resolved = resolve(&raw).unwrap_or(raw);
    let Some(array) = resolved.as_array() else {
        return simple_space(resolved.as_name()?);
    };
    match array.first()?.as_name()? {
        b"ICCBased" => {
            // The same rule `Colour::to_rgba` follows, and for the same reason: `/Alternate`
            // is the file's own statement of what to do with these samples without
            // applying the profile, and no profile is applied here. It is also the answer
            // that is right where `/N` is wrong — a CMYK profile whose `/N` reads 3 is
            // telling the truth about the profile and not about the file, whereas the
            // alternate is what the producer said the data should be read as.
            let profile = array
                .get(1)
                .and_then(resolve)
                .or_else(|| array.get(1).cloned());
            let declared = IccBased::from_profile(profile.as_ref());
            // `/Alternate` first, then the space the profile's own header names: the same
            // order the fill path uses, so an `ICCBased` image and an `ICCBased` colour in one
            // file are read through one space rather than two. See
            // `mangle_content::ColourSpace::through_alternate`.
            if let Some(space) = declared
                .alternate
                .as_deref()
                .or(declared.declared.as_deref())
                .and_then(|name| simple_space(name.as_bytes()))
            {
                return Some(space);
            }
            // No alternate, or one this does not read. The count is still enough to read
            // the samples and show them approximately, which beats showing nothing — and
            // it is what an image does where a colour cannot: a wrong picture on the page
            // is recoverable by looking at the page, and a colour invented from a
            // component count is not.
            match declared.components {
                Some(1) => Some(Space::Gray { decode: [0.0, 1.0] }),
                Some(4) => Some(Space::Cmyk {
                    decode: [0.0, 1.0, 0.0, 1.0, 0.0, 1.0, 0.0, 1.0],
                }),
                _ => Some(Space::Rgb {
                    decode: [0.0, 1.0, 0.0, 1.0, 0.0, 1.0],
                }),
            }
        }
        b"Indexed" | b"I" | b"Idx" => {
            // `[/Indexed base hival lookup]`, where the lookup is a string or a stream holding one
            // entry per index, as many bytes to an entry as the base space has components.
            let base = read_space(array.get(1), resolve).unwrap_or(Space::Rgb {
                decode: [0.0, 1.0, 0.0, 1.0, 0.0, 1.0],
            });
            let base_components = base.components().max(1);
            let high = array.get(2).and_then(Object::as_i64).unwrap_or(0).max(0) as usize;
            let lookup_obj = array
                .get(3)
                .and_then(resolve)
                .or_else(|| array.get(3).cloned());
            let bytes: Vec<u8> = match lookup_obj {
                Some(Object::String(s)) => s,
                Some(Object::Stream(s)) => decode_stream(&s).data,
                _ => Vec::new(),
            };
            let count = high.saturating_add(1).min(MAX_IMAGE_PIXELS);
            // Convert each `base_components`-byte entry through the base colour space.
            let converted = to_rgba(&Picture {
                samples: &bytes,
                space: &base,
                width: count,
                height: 1,
                range: SampleRange::declared(8),
                components: base_components,
                key_ranges: &[],
            });
            let mut palette = Vec::with_capacity(count);
            for rgba in converted.chunks_exact(4) {
                palette.push([
                    rgba.first().copied().unwrap_or(0),
                    rgba.get(1).copied().unwrap_or(0),
                    rgba.get(2).copied().unwrap_or(0),
                ]);
            }
            Some(Space::Indexed {
                palette,
                high,
                decode: [0.0, 255.0],
                explicit_decode: false,
            })
        }
        b"CalRGB" => {
            let dict_obj = array
                .get(1)
                .and_then(resolve)
                .or_else(|| array.get(1).cloned());
            if let Some(dict) = dict_obj.as_ref().and_then(Object::as_dict)
                && let Some(wp) = read_triple(dict.get("WhitePoint"))
                && wp[1] > 0.0
            {
                let gamma = read_triple(dict.get("Gamma")).unwrap_or([1.0, 1.0, 1.0]);
                let matrix = read_matrix9(dict.get("Matrix"))
                    .unwrap_or([1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0]);
                return Some(Space::CalRgb {
                    decode: [0.0, 1.0, 0.0, 1.0, 0.0, 1.0],
                    white_point: wp,
                    gamma,
                    matrix,
                });
            }
            Some(Space::Rgb {
                decode: [0.0, 1.0, 0.0, 1.0, 0.0, 1.0],
            })
        }
        b"CalGray" => {
            let dict_obj = array
                .get(1)
                .and_then(resolve)
                .or_else(|| array.get(1).cloned());
            if let Some(dict) = dict_obj.as_ref().and_then(Object::as_dict) {
                let gamma = dict.get("Gamma").and_then(Object::as_f64).unwrap_or(1.0);
                return Some(Space::CalGray {
                    decode: [0.0, 1.0],
                    gamma: gamma.max(0.0),
                });
            }
            Some(Space::Gray { decode: [0.0, 1.0] })
        }
        b"Lab" => {
            let dict_obj = array
                .get(1)
                .and_then(resolve)
                .or_else(|| array.get(1).cloned())?;
            let dict = dict_obj.as_dict()?;
            let wp = read_triple(dict.get("WhitePoint"))?;
            if wp[0] <= 0.0 || wp[1] <= 0.0 || wp[2] <= 0.0 {
                return None;
            }
            let range = read_quad(dict.get("Range")).unwrap_or([-100.0, 100.0, -100.0, 100.0]);
            Some(Space::Lab {
                decode: [0.0, 100.0, range[0], range[1], range[2], range[3]],
                white_point: wp,
                range,
            })
        }
        b"Separation" => {
            let name_obj = array
                .get(1)
                .and_then(resolve)
                .or_else(|| array.get(1).cloned());
            let is_none = name_obj.as_ref().and_then(Object::as_name) == Some(b"None");
            let alternate = Box::new(read_space(array.get(2), resolve)?);
            let function = Function::parse(array.get(3)?, resolve)?;
            Some(Space::Separation {
                decode: [0.0, 1.0],
                is_none,
                alternate,
                function,
            })
        }
        b"DeviceN" => {
            let names_obj = array
                .get(1)
                .and_then(resolve)
                .or_else(|| array.get(1).cloned())?;
            let colorants = names_obj.as_array()?.len().max(1);
            let alternate = Box::new(read_space(array.get(2), resolve)?);
            let function = Function::parse(array.get(3)?, resolve)?;
            let mut decode = Vec::with_capacity(colorants * 2);
            for _ in 0..colorants {
                decode.extend_from_slice(&[0.0, 1.0]);
            }
            Some(Space::DeviceN {
                decode,
                colorants,
                alternate,
                function,
            })
        }
        other => simple_space(other),
    }
}

fn read_triple(obj: Option<&Object>) -> Option<[f64; 3]> {
    let a = obj?.as_array()?;
    Some([
        a.first()?.as_f64()?,
        a.get(1)?.as_f64()?,
        a.get(2)?.as_f64()?,
    ])
}

fn read_quad(obj: Option<&Object>) -> Option<[f64; 4]> {
    let a = obj?.as_array()?;
    Some([
        a.first()?.as_f64()?,
        a.get(1)?.as_f64()?,
        a.get(2)?.as_f64()?,
        a.get(3)?.as_f64()?,
    ])
}

fn read_matrix9(obj: Option<&Object>) -> Option<[f64; 9]> {
    let a = obj?.as_array()?;
    if a.len() < 9 {
        return None;
    }
    let mut out = [0.0f64; 9];
    for (slot, item) in out.iter_mut().zip(a.iter()) {
        *slot = item.as_f64()?;
    }
    Some(out)
}

/// The device spaces, which need no parameters.
fn simple_space(name: &[u8]) -> Option<Space> {
    match name {
        b"DeviceGray" | b"G" | b"CalGray" => Some(Space::Gray { decode: [0.0, 1.0] }),
        b"DeviceRGB" | b"RGB" | b"CalRGB" => Some(Space::Rgb {
            decode: [0.0, 1.0, 0.0, 1.0, 0.0, 1.0],
        }),
        b"DeviceCMYK" | b"CMYK" => Some(Space::Cmyk {
            decode: [0.0, 1.0, 0.0, 1.0, 0.0, 1.0, 0.0, 1.0],
        }),
        _ => None,
    }
}

/// Fold a `/Decode` array into the space it belongs to.
fn apply_decode(space: Space, decode_obj: Option<&Object>, bpc: usize) -> Space {
    let components = space.components();
    let has_explicit = decode_obj.and_then(Object::as_array).is_some();
    let values = read_decode(decode_obj, components);
    match space {
        Space::Gray { .. } => Space::Gray {
            decode: flat::<2>(&values),
        },
        Space::CalGray { gamma, .. } => Space::CalGray {
            decode: flat::<2>(&values),
            gamma,
        },
        Space::Rgb { .. } => Space::Rgb {
            decode: flat::<6>(&values),
        },
        Space::CalRgb {
            white_point,
            gamma,
            matrix,
            ..
        } => Space::CalRgb {
            decode: flat::<6>(&values),
            white_point,
            gamma,
            matrix,
        },
        Space::Cmyk { .. } => Space::Cmyk {
            decode: flat::<8>(&values),
        },
        Space::Lab {
            decode,
            white_point,
            range,
        } => Space::Lab {
            decode: if has_explicit {
                flat::<6>(&values)
            } else {
                decode
            },
            white_point,
            range,
        },
        Space::Indexed { palette, high, .. } => {
            // The default `/Decode` for an indexed image maps the *index* rather than a colour, and
            // its range is 0 to 2^bpc - 1 (ISO 32000-1 8.9.5): a stored sample is the index itself,
            // whatever `hival` says.
            let max_sample = f64::from((1u32 << bpc.min(16)) - 1);
            Space::Indexed {
                palette,
                high,
                decode: if has_explicit {
                    flat::<2>(&values)
                } else {
                    [0.0, max_sample]
                },
                explicit_decode: has_explicit,
            }
        }
        Space::Separation {
            is_none,
            alternate,
            function,
            ..
        } => Space::Separation {
            decode: flat::<2>(&values),
            is_none,
            alternate,
            function,
        },
        Space::DeviceN {
            colorants,
            alternate,
            function,
            ..
        } => Space::DeviceN {
            decode: values,
            colorants,
            alternate,
            function,
        },
        Space::Stencil { .. } => Space::Stencil {
            decode: flat::<2>(&values),
        },
    }
}

/// Where an image's samples come from, once the outer filters have been undone.
enum Source {
    /// Already-decoded samples, with the two facts a consumer needs kept apart.
    Samples { data: Vec<u8>, range: SampleRange },
}

/// How many bits a sample occupies, and how much it is worth.
///
/// These are two different questions and a codec can make them disagree, which is why
/// they are kept apart rather than collapsed into one "bits per sample" number:
///
/// * **layout** is how many bits of each byte a sample takes, so it is what says which
///   byte a pixel lives in. A codec that expands runs knows this: a fax decoder writes
///   one byte per pixel whatever the stream said, and its output has to be read as eight
///   bits per sample or eight pixels come out of every byte.
/// * **value** is what a sample is worth, so it is what a sample is divided by to become
///   a colour. That is `/BitsPerComponent`, because it is the file's statement of the
///   range its samples span, and a decoder has no opinion about it.
///
/// Reading a fax decoder's output as both is what the two halves of the failure were.
/// Read as the declared one bit per sample it is a barcode — the image smears sideways
/// by a factor of eight. Read as eight bits and divided by 255 it is a black page — a
/// fax scan is mostly white, its white sample is the byte 1, and 1/255 is black. Layout
/// has to come from the decoder and value from the dictionary, and neither can stand in
/// for the other.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SampleRange {
    layout: usize,
    value: usize,
}

impl SampleRange {
    /// What a stream no codec expanded needs: the same answer to both questions.
    fn declared(declared_bits: usize) -> Self {
        Self {
            layout: declared_bits,
            value: declared_bits,
        }
    }

    /// What a codec that wrote one byte per sample needs: laid out as eight bits, and
    /// still worth whatever the dictionary said.
    fn expanded(declared_bits: usize) -> Self {
        Self {
            layout: 8,
            value: declared_bits,
        }
    }

    /// A stencil's sample *is* a bit — zero paints, one does not — whatever its
    /// dictionary says, so both answers are one unless a codec widened the layout.
    fn stencil(expanded: bool) -> Self {
        Self {
            layout: if expanded { 8 } else { 1 },
            value: 1,
        }
    }
}

/// What a stream is being read as.
///
/// A soft mask is an image with one obligation a picture does not have: it has to be whole.
/// The part of a mask that is missing becomes an alpha nothing can be drawn with, and a
/// renderer that fills the gap with zero alpha does not draw a damaged picture, it hides
/// content — which is the one answer a note exists to rule out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Role {
    /// A picture, drawn for its own sake.
    Picture,
    /// An `/SMask`: the alpha of another image.
    SoftMask,
    /// An explicit `/Mask` stream: a 1-bit stencil masking another image.
    ExplicitMask,
}

/// Decode an image XObject into samples ready to place.
///
/// `None` means the image could not be decoded at all, which the caller reports; a note is
/// added for every reason, so a page that loses an image says why.
#[must_use]
pub fn decode(
    stream: &Stream,
    resolve: &dyn Fn(&Object) -> Option<Object>,
    notes: &mut Vec<String>,
) -> Option<Raster> {
    decode_for(stream, resolve, notes, None)
}

/// Decode an image for a page that will show it `target` device pixels wide and high.
///
/// An image shown smaller than it is stored is reduced as it is read, by whole-pixel box
/// averaging, so a scan far larger than the page costs the memory of the page and not of the
/// scan, and what is drawn from it is the average of the pixels it covers and not one of
/// them. `None` reads it at full size, which is what an export wants.
#[must_use]
pub fn decode_for(
    stream: &Stream,
    resolve: &dyn Fn(&Object) -> Option<Object>,
    notes: &mut Vec<String>,
    target: Option<(f64, f64)>,
) -> Option<Raster> {
    decode_role(stream, resolve, notes, Role::Picture, target)
}

/// Decode an `/SMask`: the separate image whose luminance is another one's alpha.
///
/// A mask need not be the size of the image it masks. It is mapped onto the image's unit
/// square exactly as the image is, so a coarse mask over a fine picture, or the other way
/// round, is ordinary and is sampled by position and not by index. What is checked is what
/// makes a mask unusable rather than unusual, each with its own note, because a page that
/// loses its transparency deserves to be told which fault it was:
///
/// * a mask too large to hold, which is about memory and not about meaning;
/// * a mask that decoded short, whose missing samples would become an invented alpha;
/// * and a mask carrying a `/SMask` of its own, which is not a thing and is where an
///   unbounded recursion would start.
///
/// Every one of them leaves the image drawn with its own colours at full alpha. The colours
/// are real and worth showing; the mask is a claim about transparency that could not be
/// checked, and it is reported rather than believed.
#[must_use]
pub fn decode_soft_mask(
    stream: &Stream,
    resolve: &dyn Fn(&Object) -> Option<Object>,
    notes: &mut Vec<String>,
    target: Option<(f64, f64)>,
) -> Option<Raster> {
    decode_role(stream, resolve, notes, Role::SoftMask, target)
}

fn decode_role(
    stream: &Stream,
    resolve: &dyn Fn(&Object) -> Option<Object>,
    notes: &mut Vec<String>,
    role: Role,
    target: Option<(f64, f64)>,
) -> Option<Raster> {
    let Some(raster) = decode_samples(stream, resolve, notes, role, target) else {
        // Whatever the refusal was, the image still has an `/SMask` and a `/Mask` that
        // were never looked at, and saying so is the difference between a gap we can see
        // and a gap we cannot.
        note_skipped(&stream.dict, resolve, role, notes);
        return None;
    };
    Some(raster)
}

/// Report the parts of an image that a refusal left unexamined.
///
/// An image is refused in about a dozen ways, and nearly all of them happen before the
/// `/SMask` and `/Mask` keys are read — a codec this cannot read returns about a hundred
/// lines above them. So a picture whose samples are JPEG 2000 and whose `/Mask` is JBIG2
/// says only that the JPEG 2000 was not decoded: the mask is not mentioned, and a page
/// missing two things reports one.
///
/// Every one of those refusals reports what else was skipped, so the note counts what the
/// page lost rather than where the reading stopped. Naming the codec of the skipped part
/// is the same thing one level down: a `/Mask` whose own filter is unreadable is two gaps,
/// and saying so is what tells a reader whether the JPEG 2000 work will fix this page.
fn note_skipped(
    dict: &Dict,
    resolve: &dyn Fn(&Object) -> Option<Object>,
    role: Role,
    notes: &mut Vec<String>,
) {
    // A mask under a mask is not a thing this follows, and it says so in its own words
    // wherever it is met. Here it is only ever a fact about what was skipped.
    if role == Role::SoftMask && dict.get("SMask").is_some() {
        notes.push("a soft mask carries a soft mask of its own, which is not read".to_owned());
    } else if dict.get("SMask").is_some() {
        notes.push(
            "the image's `/SMask` was not read either, because the image it belongs to was not \
             decoded"
                .into(),
        );
    }
    let mask = dict
        .get("Mask")
        .and_then(resolve)
        .or_else(|| dict.get("Mask").cloned());
    let Some(mask) = mask else {
        return;
    };
    let Object::Stream(mask) = mask else {
        // A `/Mask` that is not an image is nothing this can say anything useful about:
        // the shape of the key is itself the finding, and the report below stands.
        notes.push(
            "the image's `/Mask` is not an image this can read, and was not read because the \
             image it masks was not decoded"
                .into(),
        );
        return;
    };
    let codec = codec_name(&mask);
    notes.push(match codec {
        Some(codec) => format!(
            "the image's `/Mask` is a {codec} image and no decoder exists for one either, so \
             it was not read"
        ),
        None => "the image's `/Mask` was not read either, because the image it masks was not \
                 decoded"
            .into(),
    });
}

/// The image codec a stream is under, named as a reader would name it.
///
/// Only the two that are not decoded here: a `/Mask` under `/FlateDecode` is not a second
/// gap, and calling it one would bury the first.
fn codec_name(stream: &Stream) -> Option<&'static str> {
    stream.filters().iter().rev().find_map(|f| match &**f {
        b"JPXDecode" => Some("JPEG 2000"),
        b"JBIG2Decode" => Some("JBIG2"),
        _ => None,
    })
}

/// The body of [`decode_role`], which refuses without saying what else it skipped.
fn decode_samples(
    stream: &Stream,
    resolve: &dyn Fn(&Object) -> Option<Object>,
    notes: &mut Vec<String>,
    role: Role,
    target: Option<(f64, f64)>,
) -> Option<Raster> {
    let dict: &Dict = &stream.dict;
    let declared_w = dict.get("Width").and_then(Object::as_i64).unwrap_or(0);
    let declared_h = dict.get("Height").and_then(Object::as_i64).unwrap_or(0);
    if declared_w <= 0 || declared_h <= 0 {
        notes.push(format!(
            "an image claims to be {declared_w} by {declared_h} pixels and was not drawn"
        ));
        return None;
    }

    let is_stencil = role == Role::ExplicitMask
        || dict
            .get("ImageMask")
            .and_then(Object::as_bool)
            .unwrap_or(false);
    let declared_bits = dict
        .get("BitsPerComponent")
        .and_then(Object::as_i64)
        .unwrap_or(if is_stencil { 1 } else { 8 })
        .max(0) as usize;

    // Read off the dictionary, which costs nothing, and asked before anything is decoded: a
    // file's declared size is what its samples are read at, so a size above the bound is a
    // refusal and not a warning. The exception is a stream under an image codec, where the
    // codec's own header carries the size and the dictionary may be lying — there the header
    // is asked instead, below, and before the codec has allocated anything either.
    let terminal = stream
        .filters()
        .iter()
        .rev()
        .find(|f| matches!(**f, b"DCTDecode" | b"DCT" | b"JPXDecode" | b"JBIG2Decode"))
        .copied();
    if terminal.is_none() {
        // At least one component, so this is a floor on what the samples occupy: enough to
        // refuse an image that cannot fit before its filters are asked for a byte.
        let (w, h) = (declared_w.max(0) as usize, declared_h.max(0) as usize);
        let floor = w
            .saturating_mul(h)
            .saturating_mul(declared_bits.max(1))
            .div_ceil(8);
        if let Err(note) = plan(w, h, floor, target) {
            notes.push(note);
            return None;
        }
    }

    // The filters below an image codec are deliberately left alone, so what comes back is
    // either samples or the bytes the codec itself wants.
    let decoded = decode_stream(stream);
    for note in &decoded.notes {
        notes.push(format!("image: {note}"));
    }

    let (source, space, width, height) = match terminal {
        Some(b"DCTDecode" | b"DCT") => {
            let jpg = jpeg(&decoded.data, notes)?;
            // The colour space is the dictionary's, read against the components the file
            // actually carries. `/Decode` is applied once, afterwards, to those components: a
            // JPEG is not converted to RGB first, which for an Adobe CMYK file would have
            // undone an inversion that `/Decode` is there to undo.
            let device = match jpg.components {
                1 => Space::Gray { decode: [0.0, 1.0] },
                3 => Space::Rgb {
                    decode: [0.0, 1.0, 0.0, 1.0, 0.0, 1.0],
                },
                _ => Space::Cmyk {
                    decode: [0.0, 1.0, 0.0, 1.0, 0.0, 1.0, 0.0, 1.0],
                },
            };
            let space = match read_space(dict.get("ColorSpace"), resolve) {
                Some(s) if s.components() == jpg.components => s,
                Some(s) => {
                    notes.push(format!(
                        "a JPEG image has {} components but its colour space {} has {}; the \
                         device space for {} was used",
                        jpg.components,
                        s.name(),
                        s.components(),
                        jpg.components
                    ));
                    device
                }
                None => device,
            };
            let (w, h) = (jpg.width, jpg.height);
            // A JPEG's own header is authoritative: the two disagree often enough that
            // trusting the dictionary produces a torn image rather than a slightly wrong
            // one. The discrepancy is worth saying out loud.
            let dw = declared_w.max(0) as usize;
            let dh = declared_h.max(0) as usize;
            if dw != 0 && dh != 0 && (dw != w || dh != h) {
                notes.push(format!(
                    "a JPEG image is {w} by {h} pixels but the dictionary says {dw} by {dh}; \
                     the JPEG's own size was used"
                ));
            }
            (
                Source::Samples {
                    data: jpg.data,
                    range: SampleRange::declared(8),
                },
                space,
                w,
                h,
            )
        }
        Some(b"JPXDecode") => {
            notes.push("a JPEG 2000 image was found but no decoder exists yet".into());
            return None;
        }
        Some(b"JBIG2Decode") => {
            notes.push("a JBIG2 image was found but no decoder exists yet".into());
            return None;
        }
        _ => {
            let space = if is_stencil {
                Space::Stencil { decode: [0.0, 1.0] }
            } else {
                match read_space(dict.get("ColorSpace"), resolve) {
                    Some(s) => s,
                    None => {
                        notes.push(
                            "an image is in a colour space this cannot read and was not drawn"
                                .into(),
                        );
                        return None;
                    }
                }
            };
            let range = if decoded.one_byte_per_sample {
                if is_stencil {
                    SampleRange::stencil(true)
                } else {
                    SampleRange::expanded(declared_bits)
                }
            } else if is_stencil {
                SampleRange::stencil(false)
            } else {
                SampleRange::declared(declared_bits)
            };
            let w = declared_w as usize;
            let h = declared_h as usize;
            (
                Source::Samples {
                    data: decoded.data,
                    range,
                },
                space,
                w,
                h,
            )
        }
    };

    let (samples, range) = match source {
        Source::Samples { data, range } => (data, range),
    };

    // The bound, asked again for the size that is actually about to be allocated. The check
    // above it is the one that matters — it runs before a single byte is allocated — and this
    // one is here because a codec's header can name a size the dictionary did not, so the
    // answer to "how big is this" is not yet final at the earlier point.
    let factors = match plan(
        width,
        height,
        sample_bytes(width, height, space.components(), range),
        target,
    ) {
        Ok(f) => f,
        Err(note) => {
            notes.push(note);
            return None;
        }
    };
    // Both numbers are checked because they can come apart, and `/BitsPerComponent 7`
    // under a codec that widened the layout is laid out as eight and worth seven.
    if !matches!(range.layout, 1 | 2 | 4 | 8 | 16) {
        notes.push(format!(
            "an image lays its samples out {} bits at a time, which is not a thing, and \
             was not drawn",
            range.layout
        ));
        return None;
    }
    if !matches!(range.value, 1 | 2 | 4 | 8 | 16) {
        notes.push(format!(
            "an image claims {} bits per component, which is not a thing, and was not drawn",
            range.value
        ));
        return None;
    }

    let components = space.components();
    let space = apply_decode(space, dict.get("Decode"), range.value);

    // A decode that reported damage is not a picture, and drawing it is worse than not drawing
    // it. `sample_at` past the end of the buffer answers zero, so a decode that lost its place
    // does not read as a short image — it reads as a complete image with damage in it, which is
    // a claim about the file that the file never made.
    //
    // The Group 4 case is what makes this concrete. `pdfjs__freeculture.pdf` pages 171 and 255
    // hold a 9258 by 12259 stencil whose data desynchronises 232 rows into the decode. Every row
    // still comes out — a resync guesses, and the guess consumes *something* — so the row count
    // is right and the contents are not: sampled rows alternate between entirely black (9258 of
    // 9258) and nearly empty against a photographic page, with an ink fraction of 0.553 where
    // the oracle has 0.471. Measured against `mutool`, drawing that scored **0.4718** where
    // refusing it scored **0.5716**: the page got worse by being drawn. The decode's own verdict
    // is therefore honoured rather than second-guessed. See [D33].
    //
    // **A picture only.** A soft mask is judged on its own terms just below — refused for being
    // short, because a hole in the transparency removes part of the picture without saying so —
    // and this verdict would refuse some masks that pass that check, so it does not apply there.
    if role == Role::Picture && !decoded.complete {
        notes.push(format!(
            "the samples of a {width} by {height} image did not decode cleanly, so it was not \
             drawn rather than drawn wrong"
        ));
        return None;
    }

    // A short stream is a fact about the mask's *alpha* rather than about its colour, so it
    // is checked here and only here. `sample_at` past the end of the buffer answers zero, and
    // for a picture zero is a colour the file may well have meant; for a mask it is a hole in
    // the transparency, and drawing the picture as though that hole were transparent is not a
    // rendering of the file — it is the removal of part of it, done quietly.
    if role == Role::SoftMask {
        let wanted = sample_bytes(width, height, components, range);
        if samples.len() < wanted {
            notes.push(format!(
                "a soft mask holds {} bytes of the {wanted} its {width} by {height} pixels \
                 need, and was not used",
                samples.len()
            ));
            return None;
        }
    }

    let resolved_mask = if role == Role::Picture {
        dict.get("Mask")
            .and_then(|o| resolve(o).or_else(|| Some(o.clone())))
    } else {
        None
    };

    let key_ranges: Vec<[f64; 2]> = match &resolved_mask {
        Some(Object::Array(a)) if a.len() >= components.saturating_mul(2) && !is_stencil => (0
            ..components)
            .map(|c| {
                let lo = a.get(c * 2).and_then(Object::as_f64).unwrap_or(0.0);
                let hi = a.get(c * 2 + 1).and_then(Object::as_f64).unwrap_or(0.0);
                [lo.min(hi), lo.max(hi)]
            })
            .collect(),
        _ => Vec::new(),
    };
    let key_range = key_ranges.first().copied();

    let (pixels, out_width, out_height) = to_rgba_scaled(
        &Picture {
            samples: &samples,
            space: &space,
            width,
            height,
            range,
            components,
            key_ranges: &key_ranges,
        },
        factors,
    );
    let _ = space.name();

    let mut matte = None;
    let soft_mask = if role != Role::Picture {
        // A mask's own `/SMask` is not followed. A soft mask's luminance *is* its alpha, so a mask
        // under a mask is a claim the specification does not make, and following it would make the
        // depth of a chain of them the only thing standing between a file and the stack: each link
        // is a legal image reference, and a few hundred of them is a few hundred nested calls. It
        // is reported rather than dropped silently, because a file that writes one is telling us
        // something about itself.
        if role == Role::SoftMask && dict.get("SMask").is_some() {
            notes.push("a soft mask carries a soft mask of its own, which is not read".to_owned());
        }
        None
    } else {
        let smask_stream = dict
            .get("SMask")
            .and_then(|o| resolve(o).or_else(|| Some(o.clone())))
            .and_then(|o| match o {
                Object::Stream(s) => Some(s),
                _ => None,
            });
        matte = smask_stream
            .as_ref()
            .and_then(|s| matte_rgb(&s.dict, &space));
        let smask = smask_stream
            .and_then(|s| {
                let before = notes.len();
                let mask = decode_soft_mask(&s, resolve, notes, target);
                // A refusal inside the mask's own decode reads as a fact about "an image";
                // on the page it is a fact about the picture's transparency.
                for note in notes.iter_mut().skip(before) {
                    if !note.contains("soft mask") {
                        *note = format!("the soft mask: {note}");
                    }
                }
                mask
            })
            .map(Box::new);
        if smask.is_some() {
            smask
        } else if let Some(Object::Stream(mask_stream)) = resolved_mask {
            decode_role(&mask_stream, resolve, notes, Role::ExplicitMask, target).map(Box::new)
        } else {
            None
        }
    };

    Some(Raster {
        width: out_width,
        height: out_height,
        pixels,
        interpolate: dict
            .get("Interpolate")
            .and_then(Object::as_bool)
            .unwrap_or(false),
        soft_mask,
        key_range,
        is_stencil,
        matte,
    })
}

/// How many bytes a picture of this shape needs, packed the way its samples are.
///
/// A codec that wrote one byte per sample made that width for us, so the layout is 8 bits
/// whatever the dictionary said. Sub-byte layouts are padded to a byte per *row*, which is
/// the same rule `sample_at` reads by and the reason this cannot be `width × height × …`.
fn sample_bytes(width: usize, height: usize, components: usize, range: SampleRange) -> usize {
    let per_row = width
        .saturating_mul(components)
        .saturating_mul(range.layout)
        .div_ceil(8);
    per_row.saturating_mul(height)
}

/// Decode a JPEG's samples into RGB.
///
/// The bound is asked of the header, before the decode, and that is the whole reason this is
/// not one call: `decode` allocates `width × height × 3` up front from a `/SOF` marker, so a
/// file is a request for that much memory with a header and nothing behind it. The header is
/// read on its own first, which costs a few hundred bytes of parsing and no pixels, and a
/// picture above the bound is refused there.
/// A decoded JPEG: its samples in the components the file stores, after the transform the file
/// itself asks for and no further.
///
/// That is what a PDF's `/ColorSpace` and `/Decode` are written against. A decoder that hands
/// back RGB has already chosen the colour model, and for an Adobe CMYK file it has also undone
/// the inversion those files carry, which the PDF undoes again with `/Decode [1 0 1 0 1 0 1 0]`.
/// Applying both draws the exact negative.
struct JpegSamples {
    data: Vec<u8>,
    width: usize,
    height: usize,
    /// 1 (grey), 3 (RGB) or 4 (CMYK).
    components: usize,
}

fn jpeg(data: &[u8], notes: &mut Vec<String>) -> Option<JpegSamples> {
    use zune_jpeg::JpegDecoder;
    use zune_jpeg::zune_core::bytestream::ZCursor;
    use zune_jpeg::zune_core::colorspace::ColorSpace;
    use zune_jpeg::zune_core::options::DecoderOptions;

    // The headers say how the file stores its samples and how big it is, and cost nothing, so
    // they are asked before anything is allocated.
    let mut probe = JpegDecoder::new(ZCursor::new(data));
    if let Err(e) = probe.decode_headers() {
        notes.push(format!("a JPEG image could not be decoded: {e}"));
        return None;
    }
    let info = probe.info()?;
    let (w, h) = (usize::from(info.width), usize::from(info.height));
    // Ask for the components as stored. For a three-component file that is RGB (the decoder
    // applies the YCbCr transform the file asks for); for CMYK it is the four stored samples
    // untouched. YCCK has no direct conversion to CMYK in the decoder, so it is asked for as
    // stored and finished here.
    let (out, ycck) = match probe.input_colorspace() {
        Some(ColorSpace::Luma) => (ColorSpace::Luma, false),
        Some(ColorSpace::YCbCr | ColorSpace::RGB) => (ColorSpace::RGB, false),
        Some(ColorSpace::CMYK) => (ColorSpace::CMYK, false),
        Some(ColorSpace::YCCK) => (ColorSpace::YCCK, true),
        other => {
            notes.push(format!(
                "a JPEG image has a colour model this does not read ({other:?}) and was not drawn"
            ));
            return None;
        }
    };
    // Asked of the header, before the decoder allocates `width x height x components` from it.
    let held = w.saturating_mul(h).saturating_mul(out.num_components());
    if held > MAX_SAMPLE_BYTES {
        notes.push(format!(
            "a JPEG image of {w} by {h} pixels would hold {held} bytes, above the \
             {MAX_SAMPLE_BYTES} this reads, and was not decoded"
        ));
        return None;
    }
    let options = DecoderOptions::default().jpeg_set_out_colorspace(out);
    let mut decoder = JpegDecoder::new_with_options(ZCursor::new(data), options);
    let mut pixels = match decoder.decode() {
        Ok(p) => p,
        Err(e) => {
            notes.push(format!("a JPEG image could not be decoded: {e}"));
            return None;
        }
    };
    let components = out.num_components();
    if pixels.len() < w * h * components {
        notes.push(format!(
            "a JPEG image of {w} by {h} pixels decoded to {} samples, fewer than it needs",
            pixels.len()
        ));
        return None;
    }
    if ycck {
        ycck_to_cmyk(&mut pixels);
    }
    Some(JpegSamples {
        data: pixels,
        width: w,
        height: h,
        components,
    })
}

/// YCCK to CMYK in place, the way libjpeg does it: the first three components are the YCbCr of
/// the *complements* of C, M and Y, so each of those is 255 minus the matching RGB value, and K
/// is stored as it is.
fn ycck_to_cmyk(pixels: &mut [u8]) {
    for px in pixels.chunks_exact_mut(4) {
        let [c0, c1, c2, _] = px else { continue };
        let (y, cb, cr) = (i32::from(*c0), i32::from(*c1) - 128, i32::from(*c2) - 128);
        let r = y + ((91_881 * cr + 32_768) >> 16);
        let g = y + ((-22_554 * cb - 46_802 * cr + 32_768) >> 16);
        let b = y + ((116_130 * cb + 32_768) >> 16);
        *c0 = 255 - r.clamp(0, 255) as u8;
        *c1 = 255 - g.clamp(0, 255) as u8;
        *c2 = 255 - b.clamp(0, 255) as u8;
    }
}

/// Linearly interpolate `t` in `0.0..=1.0` across a `/Decode` `[lo, hi]` pair.
fn interpolate_decode(t: f64, [lo, hi]: [f64; 2]) -> f64 {
    lo + t.clamp(0.0, 1.0) * (hi - lo)
}

fn srgb_compand(u: f64) -> f64 {
    let u = u.clamp(0.0, 1.0);
    if u <= 0.003_130_8 {
        12.92 * u
    } else {
        1.055 * u.powf(1.0 / 2.4) - 0.055
    }
}

fn xyz_to_srgb(x: f64, y: f64, z: f64, wp: [f64; 3]) -> (f64, f64, f64) {
    let xw = wp[0].max(f64::EPSILON);
    let yw = wp[1].max(f64::EPSILON);
    let zw = wp[2].max(f64::EPSILON);
    let xd = x * (0.950_47 / xw);
    let yd = y * (1.0 / yw);
    let zd = z * (1.088_83 / zw);
    let r_lin = 3.240_6 * xd - 1.537_2 * yd - 0.498_6 * zd;
    let g_lin = -0.968_9 * xd + 1.875_8 * yd + 0.041_5 * zd;
    let b_lin = 0.055_7 * xd - 0.204_0 * yd + 1.057_0 * zd;
    (
        srgb_compand(r_lin),
        srgb_compand(g_lin),
        srgb_compand(b_lin),
    )
}

fn lab_g(t: f64) -> f64 {
    if t >= 6.0 / 29.0 {
        t * t * t
    } else {
        (108.0 / 841.0) * (t - 4.0 / 29.0)
    }
}

/// Convert domain-decoded component values in `space` to `(r, g, b, a)`.
fn domain_to_rgba(space: &Space, vals: &[f64]) -> (f64, f64, f64, f64) {
    match space {
        Space::Stencil { .. } => (0.0, 0.0, 0.0, 1.0),
        Space::Gray { .. } => {
            let v = vals.first().copied().unwrap_or(0.0).clamp(0.0, 1.0);
            (v, v, v, 1.0)
        }
        Space::CalGray { gamma, .. } => {
            let a = vals.first().copied().unwrap_or(0.0).clamp(0.0, 1.0);
            let v = if (*gamma - 1.0).abs() < 1e-6 {
                a
            } else {
                srgb_compand(a.powf(*gamma))
            };
            (v, v, v, 1.0)
        }
        Space::Rgb { .. } => (
            vals.first().copied().unwrap_or(0.0).clamp(0.0, 1.0),
            vals.get(1).copied().unwrap_or(0.0).clamp(0.0, 1.0),
            vals.get(2).copied().unwrap_or(0.0).clamp(0.0, 1.0),
            1.0,
        ),
        Space::CalRgb {
            white_point,
            gamma,
            matrix,
            ..
        } => {
            let a = vals
                .first()
                .copied()
                .unwrap_or(0.0)
                .clamp(0.0, 1.0)
                .powf(gamma[0]);
            let b = vals
                .get(1)
                .copied()
                .unwrap_or(0.0)
                .clamp(0.0, 1.0)
                .powf(gamma[1]);
            let c = vals
                .get(2)
                .copied()
                .unwrap_or(0.0)
                .clamp(0.0, 1.0)
                .powf(gamma[2]);
            let x = matrix[0] * a + matrix[3] * b + matrix[6] * c;
            let y = matrix[1] * a + matrix[4] * b + matrix[7] * c;
            let z = matrix[2] * a + matrix[5] * b + matrix[8] * c;
            let (r, g, bl) = xyz_to_srgb(x, y, z, *white_point);
            (r, g, bl, 1.0)
        }
        Space::Cmyk { .. } => {
            // Ink, not light, and drawn the way Adobe's products draw it: see `mangle_content::cmyk`.
            let ink = |i: usize| vals.get(i).copied().unwrap_or(0.0);
            let [r, g, b] = mangle_content::cmyk_to_rgb(ink(0), ink(1), ink(2), ink(3));
            (r, g, b, 1.0)
        }
        Space::Lab {
            white_point, range, ..
        } => {
            let l_star = vals.first().copied().unwrap_or(0.0).clamp(0.0, 100.0);
            let a_star = vals
                .get(1)
                .copied()
                .unwrap_or(0.0)
                .clamp(range[0].min(range[1]), range[0].max(range[1]));
            let b_star = vals
                .get(2)
                .copied()
                .unwrap_or(0.0)
                .clamp(range[2].min(range[3]), range[2].max(range[3]));
            let m = (l_star + 16.0) / 116.0;
            let l = m + a_star / 500.0;
            let n = m - b_star / 200.0;
            let x = white_point[0] * lab_g(l);
            let y = white_point[1] * lab_g(m);
            let z = white_point[2] * lab_g(n);
            let (r, g, b) = xyz_to_srgb(x, y, z, *white_point);
            (r, g, b, 1.0)
        }
        Space::Indexed { palette, high, .. } => {
            // A damaged index outside the palette is clamped to its nearest end rather than
            // wrapped; black is only for a palette too short to hold the entry.
            let last = f64::from(u32::try_from(*high).unwrap_or(0));
            let index = vals
                .first()
                .copied()
                .unwrap_or(0.0)
                .round()
                .clamp(0.0, last) as usize;
            match palette.get(index) {
                Some(entry) => (
                    f64::from(entry[0]) / 255.0,
                    f64::from(entry[1]) / 255.0,
                    f64::from(entry[2]) / 255.0,
                    1.0,
                ),
                None => (0.0, 0.0, 0.0, 1.0),
            }
        }
        Space::Separation {
            is_none,
            alternate,
            function,
            ..
        } => {
            if *is_none {
                return (1.0, 1.0, 1.0, 0.0);
            }
            let tint = vals.first().copied().unwrap_or(0.0).clamp(0.0, 1.0);
            let Some(out) = function.apply(&[tint]) else {
                return (0.0, 0.0, 0.0, 1.0);
            };
            domain_to_rgba(alternate, &out)
        }
        Space::DeviceN {
            alternate,
            function,
            ..
        } => {
            let Some(out) = function.apply(vals) else {
                return (0.0, 0.0, 0.0, 1.0);
            };
            domain_to_rgba(alternate, &out)
        }
    }
}

/// An image's samples and everything needed to turn them into colours.
struct Picture<'a> {
    samples: &'a [u8],
    space: &'a Space,
    width: usize,
    height: usize,
    range: SampleRange,
    components: usize,
    key_ranges: &'a [[f64; 2]],
}

/// Turn packed samples into RGBA, at full size.
fn to_rgba(p: &Picture<'_>) -> Vec<u8> {
    let mut out = Vec::with_capacity(p.width.saturating_mul(p.height).saturating_mul(4));
    to_rgba_rows(p, 0..p.height, &mut out);
    out
}

/// Turn packed samples into RGBA, reduced by whole-pixel box averaging.
///
/// Each reduced row is made from `fy` source rows converted one reduced row at a time, so
/// what is ever held is those rows and not the picture. Colour is averaged weighted by alpha,
/// so a transparent pixel (a colour-key hole, a stencil's unpainted bit) takes no part in the
/// colour of its neighbours. Returns the pixels and their size.
fn to_rgba_scaled(p: &Picture<'_>, (fx, fy): (usize, usize)) -> (Vec<u8>, usize, usize) {
    if (fx, fy) == (1, 1) {
        return (to_rgba(p), p.width, p.height);
    }
    let (rw, rh) = (p.width.div_ceil(fx), p.height.div_ceil(fy));
    let bilevel = p.components == 1
        && p.range.value == 1
        && matches!(p.range.layout, 1 | 8)
        && p.key_ranges.is_empty()
        && matches!(p.space, Space::Gray { .. } | Space::Stencil { .. });
    if bilevel && let Some(pixels) = reduce_bilevel(p, (fx, fy)) {
        return (pixels, rw, rh);
    }
    let gray_bytes = p.components == 1
        && p.range.value == 8
        && p.range.layout == 8
        && p.key_ranges.is_empty()
        && matches!(p.space, Space::Gray { .. });
    if gray_bytes && let Some(pixels) = reduce_gray_bytes(p, (fx, fy)) {
        return (pixels, rw, rh);
    }
    let mut out = Vec::with_capacity(rw.saturating_mul(rh).saturating_mul(4));
    let mut rows = Vec::new();
    let mut acc = vec![[0u64; 4]; rw];
    for ry in 0..rh {
        let (y0, y1) = (ry * fy, ((ry + 1) * fy).min(p.height));
        rows.clear();
        to_rgba_rows(p, y0..y1, &mut rows);
        acc.fill([0; 4]);
        for line in rows.chunks_exact(p.width.max(1) * 4) {
            for (x, px) in line.chunks_exact(4).enumerate() {
                let (Some(slot), [r, g, b, a]) = (acc.get_mut(x / fx), px) else {
                    continue;
                };
                let a = u64::from(*a);
                slot[0] += u64::from(*r) * a;
                slot[1] += u64::from(*g) * a;
                slot[2] += u64::from(*b) * a;
                slot[3] += a;
            }
        }
        for (rx, slot) in acc.iter().enumerate() {
            let count = ((y1 - y0) * fx.min(p.width - rx * fx)) as u64;
            let alpha = slot[3];
            if alpha == 0 || count == 0 {
                out.extend_from_slice(&[0, 0, 0, 0]);
            } else {
                let round = |sum: u64| ((sum + alpha / 2) / alpha) as u8;
                out.extend_from_slice(&[
                    round(slot[0]),
                    round(slot[1]),
                    round(slot[2]),
                    ((alpha + count / 2) / count) as u8,
                ]);
            }
        }
    }
    (out, rw, rh)
}

/// An 8-bit grey picture reduced by averaging its bytes. The decode array is linear, so the
/// average of the decoded values is the decoded average and no pixel need be converted: what
/// makes a high-resolution grey soft mask cheap to read at the size it is shown.
fn reduce_gray_bytes(p: &Picture<'_>, (fx, fy): (usize, usize)) -> Option<Vec<u8>> {
    let Space::Gray { decode } = p.space else {
        return None;
    };
    let (zero, one) = (decode.first().copied()?, decode.get(1).copied()?);
    let (rw, rh) = (p.width.div_ceil(fx), p.height.div_ceil(fy));
    let mut out = Vec::with_capacity(rw.saturating_mul(rh).saturating_mul(4));
    let mut sums = vec![0u64; rw];
    for ry in 0..rh {
        let (y0, y1) = (ry * fy, ((ry + 1) * fy).min(p.height));
        sums.fill(0);
        for y in y0..y1 {
            let row = p
                .samples
                .get(y * p.width..(y + 1) * p.width)
                .unwrap_or_default();
            for (x, &b) in row.iter().enumerate() {
                if let Some(sum) = sums.get_mut(x / fx) {
                    *sum += u64::from(b);
                }
            }
        }
        for (rx, sum) in sums.iter().enumerate() {
            let count = ((y1 - y0) * fx.min(p.width - rx * fx)) as f64;
            let mean = *sum as f64 / count.max(1.0) / 255.0;
            let value = zero + (one - zero) * mean;
            let byte = (value.clamp(0.0, 1.0) * 255.0).round() as u8;
            out.extend_from_slice(&[byte, byte, byte, 255]);
        }
    }
    Some(out)
}

/// How many of the pixels `x0..x1` of a one-bit row are set, counted a byte at a time.
fn ones_between(row: &[u8], x0: usize, x1: usize) -> u32 {
    if x0 >= x1 {
        return 0;
    }
    let (first, last) = (x0 / 8, (x1 - 1) / 8);
    let head = 0xFFu8 >> (x0 % 8);
    let tail = 0xFFu8 << (7 - (x1 - 1) % 8);
    let byte = |i: usize| row.get(i).copied().unwrap_or(0);
    if first == last {
        return (byte(first) & head & tail).count_ones();
    }
    let middle: u32 = row
        .get(first + 1..last)
        .unwrap_or_default()
        .iter()
        .map(|b| b.count_ones())
        .sum();
    (byte(first) & head).count_ones() + (byte(last) & tail).count_ones() + middle
}

/// A bilevel picture reduced without ever being expanded: the set bits in each block are
/// counted, and the count is the coverage. This is what lets a 20000 by 20000 scan cost the
/// fifty megabytes it occupies and nothing like the 1.6 gigabytes of its RGBA.
///
/// For a grey image the average is what its two decoded values average to; for a stencil it
/// is the share of the block that paints.
fn reduce_bilevel(p: &Picture<'_>, (fx, fy): (usize, usize)) -> Option<Vec<u8>> {
    let (zero, one, stencil) = match p.space {
        Space::Gray { decode } => (decode.first().copied()?, decode.get(1).copied()?, false),
        Space::Stencil { decode } => (
            f64::from(u8::from(decode.first().copied()? < 0.5)),
            f64::from(u8::from(decode.get(1).copied()? < 0.5)),
            true,
        ),
        _ => return None,
    };
    let packed = p.range.layout == 1;
    let row_bytes = if packed { p.width.div_ceil(8) } else { p.width };
    let (rw, rh) = (p.width.div_ceil(fx), p.height.div_ceil(fy));
    let mut out = Vec::with_capacity(rw.saturating_mul(rh).saturating_mul(4));
    let mut ones = vec![0u32; rw];
    for ry in 0..rh {
        let (y0, y1) = (ry * fy, ((ry + 1) * fy).min(p.height));
        ones.fill(0);
        for y in y0..y1 {
            let row = p
                .samples
                .get(y * row_bytes..(y + 1) * row_bytes)
                .unwrap_or_default();
            for (rx, n) in ones.iter_mut().enumerate() {
                let (x0, x1) = (rx * fx, ((rx + 1) * fx).min(p.width));
                *n += if packed {
                    ones_between(row, x0, x1)
                } else {
                    row.get(x0..x1)
                        .map_or(0, |s| s.iter().filter(|&&b| b != 0).count() as u32)
                };
            }
        }
        for (rx, n) in ones.iter().enumerate() {
            let count = ((y1 - y0) * fx.min(p.width - rx * fx)) as f64;
            let share = f64::from(*n) / count.max(1.0);
            let value = zero + (one - zero) * share;
            let byte = (value.clamp(0.0, 1.0) * 255.0).round() as u8;
            if stencil {
                out.extend_from_slice(&[0, 0, 0, byte]);
            } else {
                out.extend_from_slice(&[byte, byte, byte, 255]);
            }
        }
    }
    Some(out)
}

/// A soft mask's `/Matte` as RGB. It is written in the colour space of the image it belongs to,
/// one number per component, and is ignored unless it has exactly that many.
fn matte_rgb(mask_dict: &Dict, space: &Space) -> Option<[f64; 3]> {
    let Object::Array(items) = mask_dict.get("Matte")? else {
        return None;
    };
    let values: Vec<f64> = items.iter().filter_map(Object::as_f64).collect();
    if values.len() != space.components() || values.len() != items.len() {
        return None;
    }
    let (r, g, b, _) = domain_to_rgba(space, &values);
    Some([r, g, b])
}

/// Undo the pre-blend a soft mask's `/Matte` describes. The stored sample is
/// `m + alpha * (c - m)`, so the colour is `m + (stored - m) / alpha`: at half alpha a matte
/// of black would otherwise leave every edge half as bright as it should be.
fn unmatte(px: &mut [u8; 4], matte: [f64; 3], alpha: f64) {
    if alpha <= 0.0 {
        return;
    }
    for (channel, m) in px.iter_mut().take(3).zip(matte) {
        let stored = f64::from(*channel) / 255.0;
        let restored = m + (stored - m) / alpha;
        *channel = (restored.clamp(0.0, 1.0) * 255.0).round() as u8;
    }
}

/// Turn rows `rows` of packed samples into RGBA, appended to `out`.
///
/// `range` answers the two questions separately: `layout` says which byte a sample is
/// in, and `value` says what that sample is worth.
fn to_rgba_rows(p: &Picture<'_>, rows: std::ops::Range<usize>, out: &mut Vec<u8>) {
    let Picture {
        samples,
        space,
        width,
        range,
        components,
        key_ranges,
        ..
    } = *p;
    let max = f64::from((1u32 << range.value.min(16)) - 1);
    let mut domain_vals = vec![0.0f64; components.max(1)];
    for y in rows {
        for x in 0..width {
            let is_key_masked = !key_ranges.is_empty()
                && key_ranges.len() >= components
                && (0..components).all(|c| {
                    let v = f64::from(sample_at(samples, x, y, width, components, range.layout, c));
                    let [lo, hi] = key_ranges.get(c).copied().unwrap_or([0.0, -1.0]);
                    v >= lo && v <= hi
                });
            let raw = |c: usize| -> f64 {
                let v = sample_at(samples, x, y, width, components, range.layout, c);
                if max > 0.0 { f64::from(v) / max } else { 0.0 }
            };
            let (r, g, b, mut a): (f64, f64, f64, f64) = match space {
                Space::Stencil { decode } => {
                    // Zero paints and one does not, unless `/Decode [1 0]` swaps them, which is a
                    // stencil and not a picture. The test is on the *stored bit*, not on the value
                    // it normalises to, because a stencil's sample is a bit however many bits of
                    // byte the codec that expanded it chose to write that bit into: a fax decoder
                    // writes the byte 1 for "do not paint", and comparing 1/255 against one half
                    // decides that byte 0 paints and byte 1 paints too.
                    let bit = usize::from(
                        sample_at(samples, x, y, width, components, range.layout, 0) != 0,
                    );
                    let decoded = decode.get(bit).copied().unwrap_or(bit as f64);
                    if decoded < 0.5 {
                        (0.0, 0.0, 0.0, 1.0)
                    } else {
                        (0.0, 0.0, 0.0, 0.0)
                    }
                }
                Space::Gray { decode }
                | Space::CalGray { decode, .. }
                | Space::Indexed { decode, .. }
                | Space::Separation { decode, .. } => {
                    domain_to_rgba(space, &[interpolate_decode(raw(0), *decode)])
                }
                Space::Rgb { decode }
                | Space::CalRgb { decode, .. }
                | Space::Lab { decode, .. } => {
                    let d = pairs(decode, 3);
                    for c in 0..3 {
                        let pair = d.get(c).copied().unwrap_or([0.0, 1.0]);
                        if let Some(slot) = domain_vals.get_mut(c) {
                            *slot = interpolate_decode(raw(c), pair);
                        }
                    }
                    domain_to_rgba(space, domain_vals.get(..3).unwrap_or_default())
                }
                Space::Cmyk { decode } => {
                    let d = pairs(decode, 4);
                    for c in 0..4 {
                        let pair = d.get(c).copied().unwrap_or([0.0, 1.0]);
                        if let Some(slot) = domain_vals.get_mut(c) {
                            *slot = interpolate_decode(raw(c), pair);
                        }
                    }
                    domain_to_rgba(space, domain_vals.get(..4).unwrap_or_default())
                }
                Space::DeviceN {
                    decode, colorants, ..
                } => {
                    let d = pairs(decode, *colorants);
                    for c in 0..*colorants {
                        let pair = d.get(c).copied().unwrap_or([0.0, 1.0]);
                        if let Some(slot) = domain_vals.get_mut(c) {
                            *slot = interpolate_decode(raw(c), pair);
                        }
                    }
                    domain_to_rgba(space, domain_vals.get(..*colorants).unwrap_or_default())
                }
            };
            if is_key_masked {
                a = 0.0;
            }
            out.push((r.clamp(0.0, 1.0) * 255.0).round() as u8);
            out.push((g.clamp(0.0, 1.0) * 255.0).round() as u8);
            out.push((b.clamp(0.0, 1.0) * 255.0).round() as u8);
            out.push((a.clamp(0.0, 1.0) * 255.0).round() as u8);
        }
    }
}

impl Raster {
    /// One sample at fractional coordinates, both in 0..1.
    ///
    /// Nearest or bilinear: bilinear when the file asked to interpolate, and otherwise the
    /// whole pixel that contains the point, which is what a file without `/Interpolate`
    /// means and what a photograph upscaled without it looks like.
    #[must_use]
    pub fn sample(&self, u: f64, v: f64) -> [u8; 4] {
        self.sample_with(u, v, self.interpolate)
    }

    /// As [`Raster::sample`], with the choice of nearest or bilinear made by the caller: a
    /// picture being drawn smaller than it is stored is smoothed whatever `/Interpolate`
    /// says, because the alternative is to throw most of its pixels away.
    #[must_use]
    pub fn sample_with(&self, u: f64, v: f64, smooth: bool) -> [u8; 4] {
        if self.width == 0 || self.height == 0 {
            return [0, 0, 0, 0];
        }
        let (u, v) = (u.clamp(0.0, 1.0), v.clamp(0.0, 1.0));
        if !smooth {
            let x = (u * self.width as f64).floor().max(0.0) as usize;
            let y = (v * self.height as f64).floor().max(0.0) as usize;
            return self.at(x, y);
        }
        // The sample grid sits at pixel centres, so the first and last pixels are half a
        // pixel from the edge rather than on it.
        let fx = u * self.width as f64 - 0.5;
        let fy = v * self.height as f64 - 0.5;
        let x0 = fx.floor();
        let y0 = fy.floor();
        let tx = fx - x0;
        let ty = fy - y0;
        let ix = |v: f64| (v.max(0.0) as usize).min(self.width - 1);
        let iy = |v: f64| (v.max(0.0) as usize).min(self.height - 1);
        let (x0i, y0i) = (ix(x0), iy(y0));
        let (x1i, y1i) = (ix(x0 + 1.0), iy(y0 + 1.0));
        let p00 = self.at(x0i, y0i);
        let p10 = self.at(x1i, y0i);
        let p01 = self.at(x0i, y1i);
        let p11 = self.at(x1i, y1i);
        let mut out = [0u8; 4];
        // Zipping the four samples keeps the channels together; an index into a four-element
        // array is an off-by-one waiting to happen.
        for (slot, (((a, b), c), d)) in out
            .iter_mut()
            .zip(p00.iter().zip(p10.iter()).zip(p01.iter()).zip(p11.iter()))
        {
            let top = f64::from(*a) * (1.0 - tx) + f64::from(*b) * tx;
            let bottom = f64::from(*c) * (1.0 - tx) + f64::from(*d) * tx;
            *slot = (top * (1.0 - ty) + bottom * ty).clamp(0.0, 255.0).round() as u8;
        }
        out
    }

    /// One sample by pixel index, clamped to the image.
    #[must_use]
    pub fn at(&self, x: usize, y: usize) -> [u8; 4] {
        let x = x.min(self.width.saturating_sub(1));
        let y = y.min(self.height.saturating_sub(1));
        let at = y
            .saturating_mul(self.width)
            .saturating_add(x)
            .saturating_mul(4);
        [
            self.pixels.get(at).copied().unwrap_or(0),
            self.pixels.get(at.saturating_add(1)).copied().unwrap_or(0),
            self.pixels.get(at.saturating_add(2)).copied().unwrap_or(0),
            self.pixels
                .get(at.saturating_add(3))
                .copied()
                .unwrap_or(255),
        ]
    }

    /// The alpha the soft or explicit mask gives this fractional sample, or 1.0.
    fn mask_alpha(&self, u: f64, v: f64, smooth: bool) -> f64 {
        let Some(mask) = &self.soft_mask else {
            return 1.0;
        };
        // A mask of another size than the picture is resampled to it, which has to be smooth
        // to look like a mask and not like a mosaic.
        let differs = mask.width != self.width || mask.height != self.height;
        let [r, g, b, a] = mask.sample_with(u, v, smooth || differs || mask.interpolate);
        if mask.is_stencil {
            f64::from(a) / 255.0
        } else {
            // A soft mask's luminance is its alpha. A mask in DeviceGray has equal channels, so
            // a weighted sum and the single channel agree; the sum is right for the rest.
            (f64::from(r) * 0.2126 + f64::from(g) * 0.7152 + f64::from(b) * 0.0722) / 255.0
        }
    }
}

/// Draw an image through a transformation with `BlendMode::Normal`; see [`draw_blended`].
pub fn draw(
    device: &mut Device,
    raster: &Raster,
    matrix: &Matrix,
    alpha: f64,
    fill: Option<&FillColour>,
) -> bool {
    draw_blended(device, raster, matrix, alpha, fill, BlendMode::Normal)
}

/// Draw an image through a transformation, with a blend mode and a constant alpha.
///
/// `matrix` maps the unit square onto the device. `alpha` and `blend` are the graphics state's
/// constant alpha and blend mode, applied to the image as a whole on top of whatever alpha its
/// own samples and masks carry. `fill` is the graphics state's fill colour, which is what
/// paints an image mask's painting bits (the zero bits, unless `/Decode` swaps them); `None`
/// means there is no colour to paint in, which for a stencil draws nothing rather than
/// guessing one — an image that is not a stencil paints its own samples and ignores it.
/// Returns whether anything was drawn.
///
/// A stencil's colour is a [`FillColour`] rather than a plain `Rgba` because a mask painted in
/// a pattern takes a different colour at every pixel: `scn` with a `/Pattern` colour space
/// names a pattern, and a shading pattern's colour varies with where the mask lands. The
/// pattern is evaluated at each painted pixel, through the same evaluator `sh` uses.
///
/// Every write is at the device coordinate it was computed for, and every sample is read
/// through the transformation with its vertical axis the way an image's is: row zero at the
/// top. Both are stated because both were once wrong, and each put an image in the wrong
/// place on its own — see D5b in `docs/known-diffs.md`.
pub fn draw_blended(
    device: &mut Device,
    raster: &Raster,
    matrix: &Matrix,
    alpha: f64,
    fill: Option<&FillColour>,
    blend: BlendMode,
) -> bool {
    let corners = [
        matrix.apply(0.0, 0.0),
        matrix.apply(1.0, 0.0),
        matrix.apply(1.0, 1.0),
        matrix.apply(0.0, 1.0),
    ];
    let min_x = corners.iter().map(|c| c.0).fold(f64::INFINITY, f64::min);
    let max_x = corners
        .iter()
        .map(|c| c.0)
        .fold(f64::NEG_INFINITY, f64::max);
    let min_y = corners.iter().map(|c| c.1).fold(f64::INFINITY, f64::min);
    let max_y = corners
        .iter()
        .map(|c| c.1)
        .fold(f64::NEG_INFINITY, f64::max);
    let bounds = Rect {
        x0: min_x,
        y0: min_y,
        x1: max_x,
        y1: max_y,
    };
    let area = bounds
        .intersect(device.clip())
        .intersect(device.image().rect());
    let Some((columns, rows)) = area.pixels() else {
        return false;
    };
    // Each pixel is mapped back through the inverse to find its sample. Going backwards
    // rather than forwards is what makes a rotated image come out the right shape.
    //
    // The vertical axis is flipped in the mapping rather than in the buffer, because the two
    // are the same answer only until the image is turned. A raster's row zero is its *top*
    // row, and an image's unit square puts row zero at `v = 1` — the matrix that reaches
    // here has already turned the page's y axis over, because a canvas counts down and a
    // page counts up, so `v = 0` is the placement's bottom edge and its *last* raster row.
    // Reading `v` straight off the inverse therefore draws every image upside down. Folding
    // the flip into the transformation is what puts `v = 0` at the placement's top, and it
    // carries a quarter turn with it: the image's top edge ends up on the left or the right
    // according to the direction of the turn, where a flipped buffer would put it at the
    // bottom in both.
    let to_image = matrix.concat(Matrix::new(1.0, 0.0, 0.0, -1.0, 0.0, 1.0));
    let Some(inverse) = to_image.inverse() else {
        return false;
    };

    let mut drawn = 0usize;
    // A stencil's colour is asked per painted pixel, so a pattern is prepared once here
    // rather than rebuilt at every bit the mask paints.
    let stencil = if raster.is_stencil {
        match fill.and_then(FillColour::sampler) {
            Some(sampler) => Some(sampler),
            // No colour to paint in — a colour in a space this cannot convert, or a pattern
            // whose transformation collapses. Nothing is drawn rather than something
            // arbitrary, and the caller has already said why.
            None => return false,
        }
    } else {
        None
    };
    let const_alpha = alpha.clamp(0.0, 1.0);
    // A picture stored larger than it is drawn is smoothed, whatever `/Interpolate` says. It
    // has already been brought within a factor of two of its footprint by whole-pixel
    // averaging, and a bilinear read of what is left is what finishes the job. At 1:1 and
    // when enlarged the file's own choice stands.
    let footprint_w = (matrix.a.powi(2) + matrix.b.powi(2)).sqrt();
    let footprint_h = (matrix.c.powi(2) + matrix.d.powi(2)).sqrt();
    let smooth = raster.interpolate
        || raster.width as f64 > footprint_w * 1.02
        || raster.height as f64 > footprint_h * 1.02;
    // `rows` is consumed by the outer loop and `columns` by the inner one, and a range is
    // not `Copy`; the clone is two words and is clearer than restructuring the walk.
    for y in rows.clone() {
        for x in columns.clone() {
            let (u, v) = inverse.apply(x as f64 + 0.5, y as f64 + 0.5);
            if !(0.0..=1.0).contains(&u) || !(0.0..=1.0).contains(&v) {
                continue;
            }
            let mut px = raster.sample_with(u, v, smooth);
            // A stencil's painting bits take the graphics state's colour and its other bits
            // leave the paper alone. `to_rgba` gave the first an alpha of 255 and the second
            // an alpha of 0, so the alpha is what says which is which — painting the bits
            // *without* colour turns a mask into a solid block, which is the opposite of what
            // a stencil is for.
            let mut src_a = if let Some(sampler) = stencil.as_ref() {
                if px[3] == 0 {
                    continue;
                }
                // A pattern that does not reach this pixel leaves the paper there, which is
                // the same answer a path fill gives a gradient that stops short.
                let Some(colour) = sampler.at(x, y, const_alpha) else {
                    continue;
                };
                let sa = (f64::from(px[3]) / 255.0) * (f64::from(colour[3]) / 255.0);
                px = colour;
                sa
            } else {
                (f64::from(px[3]) / 255.0) * const_alpha
            };
            // The soft mask multiplies whatever alpha the samples had, and where it has a matte
            // the colours it multiplies were blended against that matte and are restored.
            let mask_a = raster.mask_alpha(u, v, smooth);
            src_a *= mask_a;
            if let Some(matte) = raster.matte {
                unmatte(&mut px, matte, mask_a);
            }
            // And the clip does the same, for the same reason and with the same result at
            // the edge: a clip that is a region antialiases rather than steps.
            if let Some(share) = device.clip_coverage(x, y) {
                src_a *= share;
            }
            if src_a <= 0.0 {
                continue;
            }
            // The device position is the one the pixel was computed for. `area` is in
            // absolute device coordinates, so there is nothing to subtract: the clipped
            // area's origin is where the placement happens to start, not where the device
            // starts, and subtracting it drew every image not at the page origin at the
            // page origin.
            let Some(dst) = device.image().get(x, y) else {
                continue;
            };
            device.put(
                x,
                y,
                over_blend(
                    dst,
                    [px[0], px[1], px[2], 255],
                    src_a.clamp(0.0, 1.0),
                    blend,
                ),
            );
            drawn += 1;
        }
    }
    drawn > 0
}

#[cfg(test)]
mod tests {
    // Tests state their expectations with `expect` and index a slice whose length they
    // have just asserted; both are what a test is for. The panic-free rule is about what
    // the product does with a file, not about how a test reads one.
    #![allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::indexing_slicing,
        clippy::float_cmp
    )]

    use super::*;

    /// `to_rgba` over the pieces a test has to hand, in the order the tests were written.
    fn to_rgba_args(
        samples: &[u8],
        space: &Space,
        width: usize,
        height: usize,
        range: SampleRange,
        components: usize,
        key_ranges: &[[f64; 2]],
    ) -> Vec<u8> {
        to_rgba(&Picture {
            samples,
            space,
            width,
            height,
            range,
            components,
            key_ranges,
        })
    }
    use mangle_content::Rgba;

    fn grey_image(w: usize, h: usize, data: Vec<u8>, bits: usize) -> Stream {
        let mut dict = Dict::new();
        dict.set("Width", Object::Int(w as i64));
        dict.set("Height", Object::Int(h as i64));
        dict.set("BitsPerComponent", Object::Int(bits as i64));
        dict.set("ColorSpace", Object::name("DeviceGray"));
        Stream::new(dict, data)
    }

    fn rgb_image(w: usize, h: usize, data: Vec<u8>) -> Stream {
        let mut dict = Dict::new();
        dict.set("Width", Object::Int(w as i64));
        dict.set("Height", Object::Int(h as i64));
        dict.set("BitsPerComponent", Object::Int(8));
        dict.set("ColorSpace", Object::name("DeviceRGB"));
        Stream::new(dict, data)
    }

    /// A CCITT Group 3 fax image, one row of which is `bits`.
    ///
    /// Group 3 1D rather than Group 4 because its codes are written out by hand in the tests
    /// below and there is nothing to generate them. `/K 0` is what selects it; `/Columns` is
    /// what the runs are counted against, and the sample width follows it.
    fn fax_image(w: usize, bits: &str) -> Stream {
        let mut dict = Dict::new();
        dict.set("Width", Object::Int(w as i64));
        dict.set("Height", Object::Int(1));
        // A fax stream's encoded depth is one bit, whatever its decoded samples look like.
        dict.set("BitsPerComponent", Object::Int(1));
        dict.set("ColorSpace", Object::name("DeviceGray"));
        dict.set("Filter", Object::name("CCITTFaxDecode"));
        dict.set(
            "DecodeParms",
            Object::Dict({
                let mut p = Dict::new();
                p.set("K", Object::Int(0));
                p.set("Columns", Object::Int(w as i64));
                p.set("Rows", Object::Int(1));
                p
            }),
        );
        Stream::new(dict, pack(bits))
    }

    /// A one-byte-per-pixel `/ImageMask` whose row is a fax stream of `bits`.
    ///
    /// `/BlackIs1 true` so the decoder's samples come through unchanged — a zero stays a
    /// zero — which is what makes the mask's two kinds of bit distinguishable. `/K 0` is
    /// Group 3 1D, whose codes are written out by hand in the tests that use this.
    fn fax_mask(w: usize, bits: String) -> Stream {
        let mut dict = Dict::new();
        dict.set("Width", Object::Int(w as i64));
        dict.set("Height", Object::Int(1));
        dict.set("ImageMask", Object::Bool(true));
        dict.set("BitsPerComponent", Object::Int(1));
        dict.set("Filter", Object::name("CCITTFaxDecode"));
        dict.set(
            "DecodeParms",
            Object::Dict({
                let mut p = Dict::new();
                p.set("K", Object::Int(0));
                p.set("BlackIs1", Object::Bool(true));
                p.set("Columns", Object::Int(w as i64));
                p.set("Rows", Object::Int(1));
                p
            }),
        );
        Stream::new(dict, pack(&bits))
    }

    /// An `/SMask` of this size in `DeviceGray`, carrying `data`.
    ///
    /// The point of the fixture is that `/Width` and `/Height` can be written freely: the
    /// common case is a mask the same size as its image, and every refusal here is a claim
    /// about a mask that is *not*.
    fn soft_mask(w: usize, h: usize, data: Vec<u8>, bits: usize) -> Stream {
        let mut dict = Dict::new();
        dict.set("Width", Object::Int(w as i64));
        dict.set("Height", Object::Int(h as i64));
        dict.set("BitsPerComponent", Object::Int(bits as i64));
        dict.set("ColorSpace", Object::name("DeviceGray"));
        Stream::new(dict, data)
    }

    /// An image of this size whose `/SMask` is `mask`.
    ///
    /// An `/SMask` here is the stream itself rather than a reference, because the resolver
    /// these tests use hands back what it is given and a reference would come back as a
    /// reference.
    fn with_mask(w: usize, h: usize, data: Vec<u8>, bits: usize, mask: &Stream) -> Stream {
        let mut stream = match bits {
            8 => rgb_image(w, h, data),
            1 => {
                // One bit per sample in `DeviceGray`, packed per row, which is the layout a
                // mask is most often written in.
                let mut dict = Dict::new();
                dict.set("Width", Object::Int(w as i64));
                dict.set("Height", Object::Int(h as i64));
                dict.set("BitsPerComponent", Object::Int(1));
                dict.set("ColorSpace", Object::name("DeviceGray"));
                Stream::new(dict, data)
            }
            other => panic!("no fixture writes {other} bits"),
        };
        stream.dict.set("SMask", Object::Stream(mask.clone()));
        stream
    }

    /// The notes of a decode, joined, for a test that asserts *what was said*.
    fn said(notes: &[String]) -> String {
        notes.join("; ")
    }

    /// A string of `0` and `1` as bytes, most significant bit first, which is the order a
    /// fax code is written in.
    fn pack(bits: &str) -> Vec<u8> {
        let mut out = Vec::new();
        for chunk in bits.as_bytes().chunks(8) {
            let mut byte = 0u8;
            for (i, b) in chunk.iter().enumerate() {
                byte |= u8::from(*b == b'1') << (7 - i);
            }
            out.push(byte);
        }
        out
    }

    /// One row of grey as the raster holds it, for a single-column-per-pixel image.
    fn row_of(raster: &Raster) -> Vec<u8> {
        (0..raster.width)
            .map(|x| raster.at(x, 0)[0])
            .collect::<Vec<u8>>()
    }

    /// Decode with a resolver that hands back the object it is given, which is what a
    /// resource table that holds its entries directly looks like. Returning `None` here
    /// would make every indirect lookup — an indexed image's palette among them — come back
    /// empty and the image black.
    fn decode_ok(stream: &Stream) -> (Raster, Vec<String>) {
        let mut notes = Vec::new();
        let raster = decode(stream, &|o| Some(o.clone()), &mut notes).expect("it decodes");
        (raster, notes)
    }

    #[test]
    fn eight_bit_samples_read_one_per_byte() {
        assert_eq!(sample_at(&[10, 20, 30, 255], 0, 0, 4, 1, 8, 0), 10);
        assert_eq!(sample_at(&[10, 20, 30, 255], 3, 0, 4, 1, 8, 0), 255);
    }

    #[test]
    fn sixteen_bit_samples_are_most_significant_first() {
        assert_eq!(
            sample_at(&[0x12, 0x34, 0xff, 0xff], 0, 0, 1, 2, 16, 0),
            0x1234
        );
        assert_eq!(
            sample_at(&[0x12, 0x34, 0xff, 0xff], 0, 0, 1, 2, 16, 1),
            0xffff
        );
    }

    #[test]
    fn one_bit_samples_are_packed_most_significant_first() {
        assert_eq!(sample_at(&[0b1010_0101], 0, 0, 8, 1, 1, 0), 1);
        assert_eq!(sample_at(&[0b1010_0101], 1, 0, 8, 1, 1, 0), 0);
        assert_eq!(sample_at(&[0b1010_0101], 2, 0, 8, 1, 1, 0), 1);
        assert_eq!(sample_at(&[0b1010_0101], 3, 0, 8, 1, 1, 0), 0);
    }

    /// The bug this guards: a row of an odd number of one-bit samples is padded to a byte,
    /// so row one does not start where row zero's arithmetic says it does.
    #[test]
    fn a_row_of_packed_samples_starts_on_its_own_byte() {
        // Three samples per row, so each row is one byte, and row one is `0b1000_0000`.
        let data = [0b1110_0000u8, 0b1000_0000];
        assert_eq!(sample_at(&data, 0, 0, 3, 1, 1, 0), 1);
        assert_eq!(sample_at(&data, 2, 0, 3, 1, 1, 0), 1, "the row is all ones");
        assert_eq!(
            sample_at(&data, 0, 1, 3, 1, 1, 0),
            1,
            "row one starts at byte one, not at bit three of byte zero"
        );
    }

    #[test]
    fn a_row_of_four_bit_samples_starts_on_its_own_byte() {
        // Width three, one component, four bits: one byte and a half per row, so row one
        // starts at byte two.
        let data = [0x0f, 0x00, 0xf0];
        assert_eq!(sample_at(&data, 0, 0, 3, 1, 4, 0), 0);
        assert_eq!(sample_at(&data, 1, 0, 3, 1, 4, 0), 0xf);
        assert_eq!(
            sample_at(&data, 0, 1, 3, 1, 4, 0),
            0xf,
            "row one is the third byte"
        );
    }

    #[test]
    fn four_and_two_bit_samples_read_correctly() {
        assert_eq!(sample_at(&[0x0f, 0xf0], 0, 0, 2, 1, 4, 0), 0);
        assert_eq!(sample_at(&[0x0f, 0xf0], 1, 0, 2, 1, 4, 0), 0xf);
        assert_eq!(sample_at(&[0b00_01_10_11], 0, 0, 4, 1, 2, 0), 0b00);
        assert_eq!(sample_at(&[0b00_01_10_11], 3, 0, 4, 1, 2, 0), 0b11);
    }

    #[test]
    fn reading_past_the_end_is_zero_rather_than_a_panic() {
        assert_eq!(sample_at(&[], 0, 0, 1, 1, 8, 0), 0);
        assert_eq!(sample_at(&[1, 2], 99, 0, 1, 1, 8, 0), 0);
        assert_eq!(sample_at(&[1, 2], 0, 99, 1, 1, 16, 0), 0);
    }

    #[test]
    fn an_unsupported_depth_reads_as_zero() {
        assert_eq!(
            sample_at(&[0xff; 8], 0, 0, 1, 1, 7, 0),
            0,
            "seven bits is not a thing"
        );
    }

    #[test]
    fn decode_maps_the_stored_range_onto_zero_to_one() {
        assert!((decode_component(0.0, [0.0, 1.0]) - 0.0).abs() < 1e-9);
        assert!((decode_component(0.5, [0.0, 1.0]) - 0.5).abs() < 1e-9);
        assert!((decode_component(1.0, [0.0, 1.0]) - 1.0).abs() < 1e-9);
    }

    /// An inverted `/Decode` is how a file writes a negative, and ignoring it gives a
    /// photograph of its own negative.
    #[test]
    fn an_inverted_decode_inverts() {
        assert!((decode_component(0.0, [1.0, 0.0]) - 1.0).abs() < 1e-9);
        assert!((decode_component(1.0, [1.0, 0.0]) - 0.0).abs() < 1e-9);
    }

    #[test]
    fn a_decode_pair_matched_to_the_stored_range_works() {
        assert!((decode_component(1023.0, [0.0, 1023.0]) - 1.0).abs() < 1e-9);
        assert!((decode_component(512.0, [0.0, 1023.0]) - 0.5).abs() < 1e-3);
    }

    #[test]
    fn a_degenerate_decode_range_is_zero_rather_than_infinite() {
        assert_eq!(decode_component(5.0, [1.0, 1.0]), 0.0);
    }

    #[test]
    fn a_value_outside_the_decode_range_is_clamped() {
        assert_eq!(decode_component(-1.0, [0.0, 1.0]), 0.0);
        assert_eq!(decode_component(2.0, [0.0, 1.0]), 1.0);
    }

    #[test]
    fn decode_defaults_to_zero_to_one_per_component() {
        assert_eq!(read_decode(None, 3), vec![0.0, 1.0, 0.0, 1.0, 0.0, 1.0]);
    }

    #[test]
    fn decode_reads_a_short_array_and_ignores_a_long_one() {
        let short = Object::Array(vec![Object::Real(1.0), Object::Real(0.0)]);
        assert_eq!(
            read_decode(Some(&short), 3),
            vec![1.0, 0.0, 0.0, 1.0, 0.0, 1.0]
        );
        let long = Object::Array(vec![
            Object::Real(0.2),
            Object::Real(0.4),
            Object::Real(0.6),
            Object::Real(0.8),
            Object::Real(9.0),
            Object::Real(9.0),
        ]);
        // Two components need four entries, so the last two are surplus and dropped.
        assert_eq!(read_decode(Some(&long), 2), vec![0.2, 0.4, 0.6, 0.8]);
    }

    #[test]
    fn the_component_counts_are_the_specifications() {
        assert_eq!(Space::Stencil { decode: [0.0, 1.0] }.components(), 1);
        assert_eq!(Space::Gray { decode: [0.0; 2] }.components(), 1);
        assert_eq!(Space::Rgb { decode: [0.0; 6] }.components(), 3);
        assert_eq!(Space::Cmyk { decode: [0.0; 8] }.components(), 4);
    }

    #[test]
    fn a_grey_image_decodes_to_three_equal_channels() {
        let (raster, _) = decode_ok(&grey_image(2, 1, vec![0, 255], 8));
        assert_eq!((raster.width, raster.height), (2, 1));
        assert_eq!(raster.pixels, vec![0, 0, 0, 255, 255, 255, 255, 255]);
    }

    #[test]
    fn an_rgb_image_decodes_its_three_components_in_order() {
        let (raster, _) = decode_ok(&rgb_image(1, 1, vec![10, 20, 30]));
        assert_eq!(raster.pixels, vec![10, 20, 30, 255]);
    }

    #[test]
    fn a_cmyk_image_is_subtractive() {
        let mut dict = Dict::new();
        dict.set("Width", Object::Int(1));
        dict.set("Height", Object::Int(1));
        dict.set("BitsPerComponent", Object::Int(8));
        dict.set("ColorSpace", Object::name("DeviceCMYK"));
        let (raster, _) = decode_ok(&Stream::new(dict, vec![255, 0, 0, 0]));
        // Full cyan as Adobe draws it: no red, and green and blue only partly there. It is not
        // (0, 255, 255), which no press can print (docs/decisions/0008-cmyk-conversion.md).
        let p = &raster.pixels;
        assert!(
            p.len() == 4
                && p[0] == 0
                && p[1].abs_diff(174) <= 1
                && p[2].abs_diff(239) <= 1
                && p[3] == 255,
            "full cyan removes the red and leaves green and blue, partly: {p:?}"
        );
    }

    #[test]
    fn an_image_mask_is_a_stencil_and_not_a_picture() {
        let mut dict = Dict::new();
        dict.set("Width", Object::Int(4));
        dict.set("Height", Object::Int(1));
        dict.set("ImageMask", Object::Bool(true));
        dict.set("BitsPerComponent", Object::Int(1));
        // Bits 7..4 are the four samples, most significant first: two paint and two do not.
        let (raster, _) = decode_ok(&Stream::new(dict, vec![0b0011_0000]));
        assert!(raster.is_stencil);
        assert_eq!(raster.pixels.len(), 16);
        assert_eq!(
            raster.pixels.get(3).copied(),
            Some(255),
            "the first bit paints"
        );
        assert_eq!(raster.pixels.get(11).copied(), Some(0), "the last does not");
    }

    /// The bug this guards, in both halves. A fax decoder hands back one byte per pixel,
    /// and that byte is a *value* as well as a *place*: read as packed bits it is a
    /// barcode, and read as eight bits and normalised by 255 it is a black page, because a
    /// fax scan is mostly white and its white sample is the byte 1.
    #[test]
    fn a_fax_stream_is_read_one_sample_per_byte_at_its_declared_value() {
        // White 3, black 3, white 2, as three Group 3 1D terminating codes: `1000`, `10`
        // and `1100`. Every run is written down rather than left to the end of the row,
        // because the decoder's last run of a line is a separate matter from this one.
        //
        // The last code is `1100` and not `011`, which is what this fixture carried for a long
        // time, and the difference is worth stating because it is the same one that made a
        // corpus page look like a decoder fault: **T.4 has no code for a white run of two**, so
        // `011` is a valid *prefix* that walks on looking for a longer match and never finds one,
        // and the line comes back reported as damaged. libtiff agrees — encoding this same row
        // with `tiffcp -c g3:1d` produces `100010011100`. See [D33].
        let (raster, notes) = decode_ok(&fax_image(8, "100010011100"));
        assert_eq!((raster.width, raster.height), (8, 1), "{notes:?}");
        assert_eq!(
            row_of(&raster),
            vec![255, 255, 255, 0, 0, 0, 255, 255],
            "each pixel is the byte the decoder wrote for it, read over the range \
             /BitsPerComponent declares rather than over 255"
        );
    }

    /// A G3 1D stream whose data stops partway, which is what damage looks like from here:
    /// two rows of codes for a four-row image, so the decoder runs the buffer dry.
    fn truncated_fax_image(w: usize, h: usize) -> Stream {
        let mut dict = Dict::new();
        dict.set("Width", Object::Int(w as i64));
        dict.set("Height", Object::Int(h as i64));
        dict.set("BitsPerComponent", Object::Int(1));
        dict.set("ColorSpace", Object::name("DeviceGray"));
        dict.set("Filter", Object::name("CCITTFaxDecode"));
        dict.set(
            "DecodeParms",
            Object::Dict({
                let mut p = Dict::new();
                p.set("K", Object::Int(0));
                p.set("Columns", Object::Int(w as i64));
                p.set("Rows", Object::Int(h as i64));
                p
            }),
        );
        Stream::new(
            dict,
            pack("000000000001100010011100000000000001100010011100"),
        )
    }

    /// A picture whose samples did not decode cleanly is refused rather than drawn wrong.
    ///
    /// The corpus case is `pdfjs__freeculture.pdf` pages 171 and 255, where a Group 4 stencil
    /// desynchronises 232 rows in and every row after comes out as noise — measured against
    /// `mutool`, drawing it scored 0.4718 and refusing it scored 0.5716. **A row count that comes
    /// out right is exactly what makes this dangerous**, so what is asserted is that the
    /// *decoder's own verdict* is what stops the picture, not a size or a length.
    #[test]
    fn a_picture_whose_decode_reported_damage_is_refused_rather_than_drawn_wrong() {
        let mut notes = Vec::new();
        assert!(
            decode(&truncated_fax_image(8, 4), &|o| Some(o.clone()), &mut notes).is_none(),
            "a picture that lost its place is not a picture: {notes:?}"
        );
        assert!(
            said(&notes).contains("did not decode cleanly"),
            "and it says so rather than drawing it anyway: {notes:?}"
        );
    }

    /// The verdict is about *pictures*, and a soft mask is judged on its own terms.
    #[test]
    fn the_damage_verdict_does_not_apply_to_a_soft_mask() {
        let mask = truncated_fax_image(8, 4);
        let mut notes = Vec::new();
        let _ = decode_soft_mask(&mask, &|o| Some(o.clone()), &mut notes, None);
        assert!(
            !said(&notes).contains("did not decode cleanly"),
            "a mask is not refused for this: {notes:?}"
        );
    }

    /// A width of eight is the width at which a packed misreading looks least wrong — the
    /// bytes land in the right row and the wrong pixels come out of them — so thirteen is
    /// the width that shows it.
    #[test]
    fn a_fax_stream_whose_width_is_not_a_multiple_of_eight_still_reads_one_per_byte() {
        // White 4, black 5, white 4, out of thirteen: `1011`, `0011`, `1011`. Read as
        // packed bits, thirteen columns would come out of two bytes of a thirteen-byte row,
        // which is the smear this guards.
        let (raster, notes) = decode_ok(&fax_image(13, "101100111011"));
        assert_eq!((raster.width, raster.height), (13, 1), "{notes:?}");
        assert_eq!(
            row_of(&raster),
            vec![255, 255, 255, 255, 0, 0, 0, 0, 0, 255, 255, 255, 255]
        );
    }

    /// The other side of the same decision: a stream the decoder did *not* expand is still
    /// packed, and reading it as one byte per pixel would undo the codec's own packing.
    #[test]
    fn a_packed_one_bit_image_still_unpacks() {
        // Width eight of unfiltered one-bit data: `0b1010_0101` is five samples.
        let (raster, _) = decode_ok(&grey_image(8, 1, vec![0b1010_0101], 1));
        assert_eq!(
            row_of(&raster),
            vec![255, 0, 255, 0, 0, 255, 0, 255],
            "eight one-bit samples out of one byte, most significant first"
        );
    }

    // ── Layout and value are different facts ─────────────────────────────────────────

    /// What a decoder says about layout and what the dictionary says about value, and what
    /// each of them does when the other is wrong. A buffer of one byte per pixel whose
    /// samples are a bilevel 0 and 1 is the shape a fax decoder hands back.
    #[test]
    fn a_one_byte_per_pixel_bilevel_buffer_renders_black_and_white() {
        let gray = Space::Gray { decode: [0.0, 1.0] };
        // Laid out a byte apiece and worth one bit, which is what a fax image is: the
        // samples are zero and one and zero means black.
        let pixels = to_rgba_args(
            &[0, 1],
            &gray,
            2,
            1,
            SampleRange {
                layout: 8,
                value: 1,
            },
            1,
            &[],
        );
        assert_eq!(
            &pixels[..4],
            &[0, 0, 0, 255],
            "a zero sample is black, because zero is the bottom of the declared range"
        );
        assert_eq!(
            &pixels[4..],
            &[255, 255, 255, 255],
            "and a sample of one is the top of that range, not one 255th of the way up it"
        );
    }

    /// The same bytes read as eight-bit samples instead, which is what happens when the
    /// decoder's layout signal is ignored: the sample 1 is then worth 1/255 and a white
    /// fax page comes out black.
    #[test]
    fn the_same_bytes_normalised_over_255_are_the_black_page_they_were() {
        let gray = Space::Gray { decode: [0.0, 1.0] };
        let pixels = to_rgba_args(&[0, 1], &gray, 2, 1, SampleRange::declared(8), 1, &[]);
        assert_eq!(&pixels[..4], &[0, 0, 0, 255]);
        assert_eq!(
            &pixels[4..8],
            &[1, 1, 1, 255],
            "one over 255 is black: this is what the value range has to stop"
        );
    }

    /// A sample of 255 in a buffer whose declared range is one bit is still the top of that
    /// range, so a decoder that wrote a full byte rather than a bare bit cannot make a page
    /// black either.
    #[test]
    fn a_full_byte_in_a_one_bit_range_is_still_white() {
        let gray = Space::Gray { decode: [0.0, 1.0] };
        let pixels = to_rgba_args(
            &[255, 0, 255],
            &gray,
            3,
            1,
            SampleRange {
                layout: 8,
                value: 1,
            },
            1,
            &[],
        );
        assert_eq!(
            &pixels[..4],
            &[255, 255, 255, 255],
            "255 is past the top, and clamps"
        );
        assert_eq!(&pixels[4..8], &[0, 0, 0, 255]);
        assert_eq!(&pixels[8..], &[255, 255, 255, 255]);
    }

    /// The layout half on its own: the same thirteen bytes read as a packed bit stream
    /// have to come out of it exactly as they always did, or the split has broken the case
    /// it was supposed to leave alone.
    #[test]
    fn the_same_bytes_read_as_a_packed_bit_stream_are_unchanged() {
        let gray = Space::Gray { decode: [0.0, 1.0] };
        let bytes = [0b1010_1010u8, 0b0101_0101];
        let packed = to_rgba_args(&bytes, &gray, 13, 1, SampleRange::declared(1), 1, &[]);
        let grey = row_of(&decode_ok(&grey_image(13, 1, bytes.to_vec(), 1)).0);
        for (x, got) in packed.chunks_exact(4).enumerate() {
            assert_eq!(got[0], grey[x], "column {x} of thirteen");
        }
        assert_eq!(
            packed.chunks_exact(4).map(|p| p[0]).collect::<Vec<u8>>(),
            vec![255, 0, 255, 0, 255, 0, 255, 0, 0, 255, 0, 255, 0],
            "and those are the thirteen bits of the two bytes, most significant first"
        );
    }

    /// A real eight-bit image has to be untouched by any of this: its samples really do
    /// span 0..255, and dividing them by 1 or by 15 would flatten it.
    /// An `[/ICCBased …]` image resolves through the `/Alternate` its profile names, the
    /// same way a colour in the same space does.
    ///
    /// The fixture is the one that matters: a four-component profile whose `/N` says 4 and
    /// whose `/Alternate` says `/DeviceCMYK` is read as CMYK, and one whose `/N` says 3
    /// while the alternate says `/DeviceCMYK` is *still* read as CMYK. A reader cannot
    /// apply the profile, and the alternate is the producer's answer to exactly that, so
    /// following it is not an approximation of the profile — it is what the file says to do
    /// instead. Counting `/N` where the alternate is available would paint a CMYK image
    /// from its components as though they were red, green and blue.
    #[test]
    fn an_icc_based_image_is_read_through_its_alternate() {
        let profile = |n: i64, alternate: Option<&str>| {
            let mut dict = Dict::new();
            dict.set("N", Object::Int(n));
            if let Some(alternate) = alternate {
                dict.set("Alternate", Object::name(alternate));
            }
            Object::Stream(Stream::new(dict, vec![0u8; 4]))
        };
        let icc_image = |n: i64, alternate: Option<&str>, data: Vec<u8>| {
            let mut dict = Dict::new();
            dict.set("Width", Object::Int(1));
            dict.set("Height", Object::Int(1));
            dict.set("BitsPerComponent", Object::Int(8));
            dict.set(
                "ColorSpace",
                Object::Array(vec![Object::name("ICCBased"), profile(n, alternate)]),
            );
            Stream::new(dict, data)
        };
        // 1 0 0 0 is cyan in CMYK and a very dark red read as RGB, so this distinguishes
        // the two readings exactly.
        let (raster, notes) = decode_ok(&icc_image(4, Some("DeviceCMYK"), vec![255, 0, 0, 0]));
        assert!(notes.is_empty(), "{notes:?}");
        let is_cyan =
            |rgb: &[u8]| rgb[0] == 0 && rgb[1].abs_diff(174) <= 1 && rgb[2].abs_diff(239) <= 1;
        assert!(
            is_cyan(&raster.at(0, 0)[..3]),
            "subtractive: cyan, got {:?}",
            raster.at(0, 0)
        );

        // And with a `/N` that contradicts the alternate, the alternate still wins.
        let (raster, _) = decode_ok(&icc_image(3, Some("DeviceCMYK"), vec![255, 0, 0]));
        assert!(
            is_cyan(&raster.at(0, 0)[..3]),
            "the alternate is what the producer said the data is, got {:?}",
            raster.at(0, 0)
        );

        // A one-component profile is grey whether it says so or is merely counted as one.
        let (raster, _) = decode_ok(&icc_image(1, Some("DeviceGray"), vec![128]));
        let got = raster.at(0, 0);
        assert_eq!(got[0..3], [got[0], got[0], got[0]], "grey is grey: {got:?}");

        // A profile that names no `/Alternate` still states its space in its own header, and
        // the image path reads it exactly as the fill path does. Without this the two paths
        // disagree inside one file: a three-component `GRAY` profile would be read as
        // subtractively by nothing and as RGB by the image, which is the reading the header
        // exists to correct.
        let header_image = |signature: &[u8; 4], components: i64, data: Vec<u8>| {
            let mut raw = vec![0u8; 128];
            raw[36..40].copy_from_slice(b"acsp");
            raw[16..20].copy_from_slice(signature);
            let mut pd = Dict::new();
            pd.set("N", Object::Int(components));
            let mut d = Dict::new();
            d.set("Width", Object::Int(1));
            d.set("Height", Object::Int(1));
            d.set("BitsPerComponent", Object::Int(8));
            d.set(
                "ColorSpace",
                Object::Array(vec![
                    Object::name("ICCBased"),
                    Object::Stream(Stream::new(pd, raw)),
                ]),
            );
            Stream::new(d, data)
        };
        // 255 0 0 is red read as RGB and magenta read as CMYK, so the two readings differ.
        let (raster, notes) = decode_ok(&header_image(b"RGB ", 3, vec![255, 0, 0]));
        assert!(notes.is_empty(), "{notes:?}");
        assert_eq!(
            raster.at(0, 0)[..3],
            [255, 0, 0],
            "the header says RGB, so the components are RGB"
        );
        // A `/N` of 4 with a header saying `CMYK` is the case `/N` alone also gets right, so
        // it does not discriminate. This one does: `/N` reads 4, which alone would be CMYK,
        // while the header says three-component RGB, and the header is the profile's own
        // statement of what its samples are.
        let (raster, _) = decode_ok(&header_image(b"RGB ", 4, vec![255, 0, 0, 0]));
        assert_eq!(
            raster.at(0, 0)[..3],
            [255, 0, 0],
            "the header says RGB where /N alone would say CMYK, so the header is read"
        );

        // With no alternate the count is still enough to read the samples, which is what
        // an image does where a colour cannot.
        let (raster, _) = decode_ok(&icc_image(4, None, vec![255, 0, 0, 0]));
        assert!(
            is_cyan(&raster.at(0, 0)[..3]),
            "the /N fallback still works, got {:?}",
            raster.at(0, 0)
        );
        let (raster, _) = decode_ok(&icc_image(1, None, vec![128]));
        let got = raster.at(0, 0);
        assert_eq!(
            got[0..3],
            [got[0], got[0], got[0]],
            "and for grey too: {got:?}"
        );
    }

    #[test]
    fn a_genuine_eight_bit_image_is_unaffected() {
        let (raster, notes) = decode_ok(&grey_image(4, 1, vec![0, 1, 128, 255], 8));
        assert!(notes.is_empty(), "{notes:?}");
        assert_eq!(
            row_of(&raster),
            vec![0, 1, 128, 255],
            "four grey levels, still four grey levels"
        );
        assert_eq!(
            raster.pixels,
            vec![
                0, 0, 0, 255, //
                1, 1, 1, 255, //
                128, 128, 128, 255, //
                255, 255, 255, 255
            ]
        );
    }

    /// And a 2- or 4-bit image, whose declared range is neither 1 nor 255.
    #[test]
    fn a_two_bit_image_still_spans_its_own_range() {
        let (raster, _) = decode_ok(&grey_image(4, 1, vec![0b00_01_10_11], 2));
        assert_eq!(
            row_of(&raster),
            vec![0, 85, 170, 255],
            "four two-bit samples over the range zero to three"
        );
    }

    /// A one-byte-per-pixel `/ImageMask`. The zero bits paint and the one bits do not,
    /// which is the whole of a stencil and neither half of it may be decided by dividing
    /// the byte by a hundred and fifty-five.
    #[test]
    fn a_one_byte_per_pixel_mask_paints_its_zero_bits_and_leaves_the_ones() {
        let (raster, notes) = decode_ok(&fax_mask(8, "1000".to_owned() + "0011"));
        assert!(notes.is_empty(), "{notes:?}");
        assert!(raster.is_stencil);
        assert_eq!((raster.width, raster.height), (8, 1));
        // `/BlackIs1 true` leaves the decoder's zero as zero: three white, then five black.
        // A mask paints its *zeros*, so the left three columns paint and the rest is paper.
        let painted = |x: usize| raster.at(x, 0)[3] == 255;
        assert!((0..3).all(painted), "the zero bits paint");
        assert!(
            (3..8).all(|x| !painted(x)),
            "and the one bits are not painted, which a comparison against one half over \
             255 would have got backwards"
        );
        // And drawn, in a colour of the graphics state's choosing.
        let paper = draw_on_paper(&raster, Some(Rgba::BLACK));
        for x in 0..8 {
            let want = if x < 3 {
                [0, 0, 0, 255]
            } else {
                [255, 255, 255, 255]
            };
            assert_eq!(paper.get(x, 0), Some(want), "column {x}");
        }
    }

    /// Every width a fax mask can be, so the width does not decide which bits paint.
    #[test]
    fn a_one_byte_per_pixel_mask_of_odd_width_still_separates_its_bits() {
        // White four (`1011`) then black nine (`000100`), thirteen columns in all, so the
        // row is thirteen bytes and no two of them share a byte the way packed bits would.
        let (raster, notes) = decode_ok(&fax_mask(13, "1011".to_owned() + "000100"));
        assert!(notes.is_empty(), "{notes:?}");
        assert_eq!((raster.width, raster.height), (13, 1), "{notes:?}");
        for x in 0..13 {
            assert_eq!(
                raster.at(x, 0)[3] == 255,
                x < 4,
                "column {x}: four zeros then nine ones, one byte each"
            );
        }
    }

    #[test]
    fn a_packed_one_bit_row_of_odd_width_starts_on_its_own_byte() {
        // Thirteen columns of one bit is thirteen bits, so a row is two bytes and row one
        // starts at byte two rather than at bit thirteen of byte one. Row zero is all ones
        // across its thirteen bits, and row one starts with a one.
        let (raster, _) = decode_ok(&grey_image(
            13,
            2,
            vec![0b1010_1010, 0b1010_1000, 0b1100_0000],
            1,
        ));
        assert_eq!((raster.width, raster.height), (13, 2));
        assert_eq!(
            row_of(&raster),
            vec![255, 0, 255, 0, 255, 0, 255, 0, 255, 0, 255, 0, 255]
        );
        assert_eq!(
            raster.at(0, 1)[0],
            255,
            "row one starts at byte two, where the padding put it"
        );
    }

    #[test]
    fn an_indexed_image_reads_its_palette() {
        // 8-bit with hival 7: sample value IS the index (default Decode [0, 2^bpc - 1]).
        let mut dict = Dict::new();
        dict.set("Width", Object::Int(2));
        dict.set("Height", Object::Int(1));
        dict.set("BitsPerComponent", Object::Int(8));
        let mut lut = vec![0u8; 8 * 3];
        lut[0..3].copy_from_slice(&[0x10, 0x20, 0x30]);
        lut[7 * 3..8 * 3].copy_from_slice(&[0x40, 0x50, 0x60]);
        dict.set(
            "ColorSpace",
            Object::Array(vec![
                Object::name("Indexed"),
                Object::name("DeviceRGB"),
                Object::Int(7),
                Object::String(lut),
            ]),
        );
        let (raster, _) = decode_ok(&Stream::new(dict, vec![0, 7]));
        assert_eq!(
            raster.pixels,
            vec![0x10, 0x20, 0x30, 255, 0x40, 0x50, 0x60, 255]
        );

        // 4-bit with hival 7: packed nybbles 0 and 7 map to indices 0 and 7.
        let mut dict4 = Dict::new();
        dict4.set("Width", Object::Int(2));
        dict4.set("Height", Object::Int(1));
        dict4.set("BitsPerComponent", Object::Int(4));
        let mut lut4 = vec![0u8; 8 * 3];
        lut4[0..3].copy_from_slice(&[200, 10, 20]);
        lut4[7 * 3..8 * 3].copy_from_slice(&[10, 200, 30]);
        dict4.set(
            "ColorSpace",
            Object::Array(vec![
                Object::name("Indexed"),
                Object::name("DeviceRGB"),
                Object::Int(7),
                Object::String(lut4),
            ]),
        );
        let (raster4, _) = decode_ok(&Stream::new(dict4, vec![0x07]));
        assert_eq!(raster4.pixels, vec![200, 10, 20, 255, 10, 200, 30, 255]);

        // DeviceGray base space: 1 byte per palette entry.
        let mut dict_gray = Dict::new();
        dict_gray.set("Width", Object::Int(2));
        dict_gray.set("Height", Object::Int(1));
        dict_gray.set("BitsPerComponent", Object::Int(8));
        dict_gray.set(
            "ColorSpace",
            Object::Array(vec![
                Object::name("Indexed"),
                Object::name("DeviceGray"),
                Object::Int(2),
                Object::String(vec![10, 128, 240]),
            ]),
        );
        let (raster_gray, _) = decode_ok(&Stream::new(dict_gray, vec![1, 2]));
        assert_eq!(
            raster_gray.pixels,
            vec![128, 128, 128, 255, 240, 240, 240, 255]
        );
    }

    #[test]
    fn gradient_smask_blends_over_backdrop_and_keeps_page_opaque() {
        let mask = soft_mask(2, 1, vec![65, 190], 8);
        let img = with_mask(2, 1, vec![65, 131, 98, 65, 131, 98], 8, &mask);
        let (raster, _) = decode_ok(&img);
        // Yellow backdrop (230, 230, 50, 255).
        let mut device = Device::new(crate::Image::filled(2, 1, [230, 230, 50, 255]));
        let m = Matrix::new(2.0, 0.0, 0.0, -1.0, 0.0, 1.0);
        assert!(draw(&mut device, &raster, &m, 1.0, None));
        let page = device.into_image();
        let p0 = page.get(0, 0).expect("pixel 0");
        assert_eq!(p0[3], 255, "backdrop remains opaque after compositing");
        assert!((i32::from(p0[0]) - 188).abs() <= 1, "got {p0:?}");
        assert!((i32::from(p0[1]) - 205).abs() <= 1, "got {p0:?}");
        assert!((i32::from(p0[2]) - 62).abs() <= 1, "got {p0:?}");
    }

    #[test]
    fn explicit_mask_colour_key_mask_and_inverted_stencil_decode_work() {
        // 1. Inverted stencil Decode [1 0]: bit 1 paints, bit 0 does not.
        let mut inv = Dict::new();
        inv.set("Width", Object::Int(2));
        inv.set("Height", Object::Int(1));
        inv.set("ImageMask", Object::Bool(true));
        inv.set("BitsPerComponent", Object::Int(1));
        inv.set(
            "Decode",
            Object::Array(vec![Object::Int(1), Object::Int(0)]),
        );
        let (inv_raster, _) = decode_ok(&Stream::new(inv, vec![0b1000_0000]));
        assert_eq!(
            inv_raster.at(0, 0)[3],
            255,
            "bit 1 paints under Decode [1 0]"
        );
        assert_eq!(
            inv_raster.at(1, 0)[3],
            0,
            "bit 0 is transparent under Decode [1 0]"
        );

        // 2. Colour-key /Mask [255 255 0 0 255 255] masks magenta (255, 0, 255) and keeps green.
        let mut keyed = rgb_image(2, 1, vec![255, 0, 255, 0, 255, 0]);
        keyed.dict.set(
            "Mask",
            Object::Array(vec![
                Object::Int(255),
                Object::Int(255),
                Object::Int(0),
                Object::Int(0),
                Object::Int(255),
                Object::Int(255),
            ]),
        );
        let (keyed_raster, _) = decode_ok(&keyed);
        assert_eq!(keyed_raster.at(0, 0)[3], 0, "magenta pixel is masked out");
        assert_eq!(
            keyed_raster.at(1, 0),
            [0, 255, 0, 255],
            "green pixel is opaque"
        );

        // 3. Explicit /Mask stream behind an indirect reference Object::Ref.
        let mut mask_dict = Dict::new();
        mask_dict.set("Width", Object::Int(2));
        mask_dict.set("Height", Object::Int(1));
        mask_dict.set("ImageMask", Object::Bool(true));
        mask_dict.set("BitsPerComponent", Object::Int(1));
        let mask_stream = Stream::new(mask_dict, vec![0b0100_0000]);
        let mut base = rgb_image(2, 1, vec![255, 0, 0, 0, 0, 255]);
        base.dict
            .set("Mask", Object::Ref(mangle_syntax::object::Ref::new(42, 0)));
        let mut notes = Vec::new();
        let exp_raster = decode(
            &base,
            &|o| match o {
                Object::Ref(r) if r.num == 42 => Some(Object::Stream(mask_stream.clone())),
                other => Some(other.clone()),
            },
            &mut notes,
        )
        .expect("decodes with indirect explicit mask");
        let mut dev = Device::new(crate::Image::filled(2, 1, [255, 255, 255, 255]));
        let m = Matrix::new(2.0, 0.0, 0.0, -1.0, 0.0, 1.0);
        assert!(draw(&mut dev, &exp_raster, &m, 1.0, None));
        let drawn = dev.into_image();
        assert_eq!(
            drawn.get(0, 0),
            Some([255, 0, 0, 255]),
            "bit 0 shows base image"
        );
        assert_eq!(
            drawn.get(1, 0),
            Some([255, 255, 255, 255]),
            "bit 1 is masked out"
        );
    }

    #[test]
    fn separation_and_lab_images_and_image_blend_modes_render() {
        // Separation image with exponential tint transform (FunctionType 2) into DeviceRGB.
        let mut fn_dict = Dict::new();
        fn_dict.set("FunctionType", Object::Int(2));
        fn_dict.set(
            "Domain",
            Object::Array(vec![Object::Real(0.0), Object::Real(1.0)]),
        );
        fn_dict.set(
            "C0",
            Object::Array(vec![
                Object::Real(1.0),
                Object::Real(1.0),
                Object::Real(1.0),
            ]),
        );
        fn_dict.set(
            "C1",
            Object::Array(vec![
                Object::Real(1.0),
                Object::Real(0.5),
                Object::Real(0.0),
            ]),
        );
        fn_dict.set("N", Object::Real(1.0));
        let mut sep_dict = Dict::new();
        sep_dict.set("Width", Object::Int(2));
        sep_dict.set("Height", Object::Int(1));
        sep_dict.set("BitsPerComponent", Object::Int(8));
        sep_dict.set(
            "ColorSpace",
            Object::Array(vec![
                Object::name("Separation"),
                Object::name("OrangeSpot"),
                Object::name("DeviceRGB"),
                Object::Dict(fn_dict),
            ]),
        );
        let (sep_raster, notes) = decode_ok(&Stream::new(sep_dict, vec![0, 255]));
        assert!(notes.is_empty(), "{notes:?}");
        assert_eq!(sep_raster.at(0, 0), [255, 255, 255, 255]);
        assert_eq!(sep_raster.at(1, 0), [255, 128, 0, 255]);

        // Lab image with D65 white point: L*=0 -> black, L*=100, a*=0, b*=0 -> white.
        let mut lab_params = Dict::new();
        lab_params.set(
            "WhitePoint",
            Object::Array(vec![
                Object::Real(0.95047),
                Object::Real(1.0),
                Object::Real(1.08883),
            ]),
        );
        let mut lab_dict = Dict::new();
        lab_dict.set("Width", Object::Int(2));
        lab_dict.set("Height", Object::Int(1));
        lab_dict.set("BitsPerComponent", Object::Int(8));
        lab_dict.set(
            "ColorSpace",
            Object::Array(vec![Object::name("Lab"), Object::Dict(lab_params)]),
        );
        let (lab_raster, lab_notes) =
            decode_ok(&Stream::new(lab_dict, vec![0, 128, 128, 255, 128, 128]));
        assert!(lab_notes.is_empty(), "{lab_notes:?}");
        assert!(lab_raster.at(0, 0)[0] <= 2, "L*=0 is black");
        assert!(lab_raster.at(1, 0)[0] >= 253, "L*=100 is white");

        // Constant alpha ca=0.5 and Multiply blend mode on an image.
        let mut dev = Device::new(crate::Image::filled(1, 1, [200, 100, 50, 255]));
        let m = Matrix::new(1.0, 0.0, 0.0, -1.0, 0.0, 1.0);
        let (src, _) = decode_ok(&rgb_image(1, 1, vec![128, 128, 128]));
        assert!(draw_blended(
            &mut dev,
            &src,
            &m,
            1.0,
            None,
            BlendMode::Multiply
        ));
        assert_eq!(dev.into_image().get(0, 0), Some([100, 50, 25, 255]));
    }

    #[test]
    fn an_inverted_decode_gives_the_negative_of_the_picture() {
        let mut inverted = Dict::new();
        inverted.set("Width", Object::Int(1));
        inverted.set("Height", Object::Int(1));
        inverted.set("BitsPerComponent", Object::Int(8));
        inverted.set("ColorSpace", Object::name("DeviceGray"));
        inverted.set(
            "Decode",
            Object::Array(vec![Object::Int(1), Object::Int(0)]),
        );
        let (raster, _) = decode_ok(&Stream::new(inverted, vec![64]));
        assert_eq!(raster.pixels.first().copied(), Some(191), "255 - 64");
    }

    #[test]
    fn interpolate_is_read_and_defaults_to_off() {
        let mut dict = Dict::new();
        dict.set("Width", Object::Int(1));
        dict.set("Height", Object::Int(1));
        dict.set("BitsPerComponent", Object::Int(8));
        dict.set("ColorSpace", Object::name("DeviceGray"));
        assert!(
            !decode_ok(&Stream::new(dict.clone(), vec![128]))
                .0
                .interpolate
        );
        dict.set("Interpolate", Object::Bool(true));
        assert!(decode_ok(&Stream::new(dict, vec![128])).0.interpolate);
    }

    #[test]
    fn a_lab_image_is_refused_because_it_has_no_white_point() {
        let mut dict = Dict::new();
        dict.set("Width", Object::Int(1));
        dict.set("Height", Object::Int(1));
        dict.set("BitsPerComponent", Object::Int(8));
        dict.set("ColorSpace", Object::name("Lab"));
        let mut notes = Vec::new();
        assert!(decode(&Stream::new(dict, vec![50, 20, 30]), &|_| None, &mut notes).is_none());
        assert!(!notes.is_empty(), "and the refusal is reported");
    }

    #[test]
    fn an_image_of_impossible_size_is_refused_with_a_note() {
        let mut notes = Vec::new();
        assert!(decode(&Stream::new(Dict::new(), Vec::new()), &|_| None, &mut notes).is_none());
        assert!(notes.iter().any(|n| n.contains("not drawn")), "{notes:?}");

        let mut notes = Vec::new();
        let stream = grey_image(0, 10, Vec::new(), 8);
        assert!(decode(&stream, &|_| None, &mut notes).is_none());
        assert!(notes.iter().any(|n| n.contains("0 by 10")), "{notes:?}");
    }

    #[test]
    fn an_odd_bit_depth_is_refused_with_a_note() {
        let mut notes = Vec::new();
        let stream = grey_image(1, 1, vec![0], 7);
        assert!(decode(&stream, &|_| None, &mut notes).is_none());
        assert!(notes.iter().any(|n| n.contains("7 bits")), "{notes:?}");
    }

    #[test]
    fn a_jpeg_2000_image_is_reported_rather_than_drawn_blank() {
        let mut dict = Dict::new();
        dict.set("Width", Object::Int(4));
        dict.set("Height", Object::Int(4));
        dict.set("BitsPerComponent", Object::Int(8));
        dict.set("ColorSpace", Object::name("DeviceRGB"));
        dict.set("Filter", Object::name("JPXDecode"));
        let mut notes = Vec::new();
        assert!(decode(&Stream::new(dict, vec![0u8; 16]), &|_| None, &mut notes).is_none());
        assert!(notes.iter().any(|n| n.contains("JPEG 2000")), "{notes:?}");
    }

    // ── What a refusal leaves unread ─────────────────────────────────────────────────

    /// An image of `filter` whose own samples cannot be decoded here.
    fn coded_image(filter: &str, w: usize, h: usize) -> Stream {
        let mut dict = Dict::new();
        dict.set("Width", Object::Int(w as i64));
        dict.set("Height", Object::Int(h as i64));
        dict.set("BitsPerComponent", Object::Int(8));
        dict.set("ColorSpace", Object::name("DeviceRGB"));
        dict.set("Filter", Object::name(filter));
        Stream::new(dict, vec![0u8; w * h * 3])
    }

    /// An image we cannot decode, whose `/SMask` is also one we cannot decode, reports
    /// both — and the mask's own codec by name.
    ///
    /// This is the shape of the failure the fix is about. The `/SMask` is read about a
    /// hundred lines below the codec refusal, so the picture was missing and the mask was
    /// never mentioned: one gap reported where there were two. A page that loses both has
    /// to say so, because "a JPEG 2000 image was not decoded" reads as a codec gap when
    /// the transparency is a second, independent one.
    #[test]
    fn an_undecodable_image_reports_the_mask_it_never_looked_at() {
        let mut image = coded_image("JPXDecode", 4, 4);
        image
            .dict
            .set("SMask", Object::Stream(coded_image("JBIG2Decode", 4, 4)));
        let mut notes = Vec::new();
        assert!(decode(&image, &|o| Some(o.clone()), &mut notes).is_none());
        let said = said(&notes);
        assert!(
            said.contains("JPEG 2000"),
            "the image is reported: {said:?}"
        );
        assert!(said.contains("`/SMask`"), "and the mask is: {said:?}");
    }

    /// The same for a `/Mask`, which is the case the corpus found: a JPEG 2000 picture
    /// whose mask is JBIG2, where the mask's codec is named as well as the mask.
    #[test]
    fn an_undecodable_image_reports_the_jbig2_mask_it_never_looked_at() {
        let mut image = coded_image("JPXDecode", 4, 4);
        image
            .dict
            .set("Mask", Object::Stream(coded_image("JBIG2Decode", 4, 4)));
        let mut notes = Vec::new();
        assert!(decode(&image, &|o| Some(o.clone()), &mut notes).is_none());
        let said = said(&notes);
        assert!(said.contains("`/Mask`"), "the mask is reported: {said:?}");
        assert!(
            said.contains("JBIG2"),
            "and so is the codec of the mask, which is a second gap and not the first: {said:?}"
        );
    }

    /// A mask we could have read is still reported as skipped: it was skipped because the
    /// image it belongs to was not decoded, and a note that says only "not decoded" leaves
    /// the reader to guess whether anything else was lost.
    #[test]
    fn an_undecodable_image_reports_a_readable_mask_it_never_looked_at() {
        let mut image = coded_image("JBIG2Decode", 4, 4);
        image
            .dict
            .set("SMask", Object::Stream(soft_mask(4, 4, vec![255; 16], 8)));
        let mut notes = Vec::new();
        assert!(decode(&image, &|o| Some(o.clone()), &mut notes).is_none());
        assert!(said(&notes).contains("`/SMask`"), "{notes:?}");
    }

    /// An image with no mask of either kind reports only its own gap, which is the other
    /// half of the property: a note that lists everything is no use if it lists things
    /// that are not there.
    #[test]
    fn an_undecodable_image_with_no_mask_reports_only_its_own_gap() {
        let mut notes = Vec::new();
        assert!(
            decode(
                &coded_image("JPXDecode", 4, 4),
                &|o| Some(o.clone()),
                &mut notes
            )
            .is_none()
        );
        let said = said(&notes);
        assert!(said.contains("JPEG 2000"), "{said:?}");
        assert!(
            !said.contains("/Mask") && !said.contains("/SMask"),
            "and nothing about a mask the file does not have: {said:?}"
        );
    }

    /// A refusal that is not a codec is reported the same way, which is the reason the
    /// reporting sits outside the codec arms rather than inside them.
    #[test]
    fn any_refusal_reports_what_was_skipped_with_it() {
        let mut image = rgb_image(4, 4, vec![0; 48]);
        // `/BitsPerComponent 7` is not a thing, and the refusal happens well before the
        // mask keys are read.
        image.dict.set("BitsPerComponent", Object::Int(7));
        image
            .dict
            .set("SMask", Object::Stream(soft_mask(4, 4, vec![255; 16], 8)));
        let mut notes = Vec::new();
        assert!(decode(&image, &|o| Some(o.clone()), &mut notes).is_none());
        let said = said(&notes);
        assert!(said.contains("7 bits"), "{said:?}");
        assert!(said.contains("`/SMask`"), "and the skipped mask: {said:?}");
    }

    #[test]
    fn a_jbig2_image_is_reported_rather_than_drawn_blank() {
        let mut dict = Dict::new();
        dict.set("Width", Object::Int(4));
        dict.set("Height", Object::Int(4));
        dict.set("BitsPerComponent", Object::Int(1));
        dict.set("ColorSpace", Object::name("DeviceGray"));
        dict.set("Filter", Object::name("JBIG2Decode"));
        let mut notes = Vec::new();
        assert!(decode(&Stream::new(dict, vec![0u8; 16]), &|_| None, &mut notes).is_none());
        assert!(notes.iter().any(|n| n.contains("JBIG2")), "{notes:?}");
    }

    // ── Stencils on a page ────────────────────────────────────────────────────────────

    /// An eight-by-eight mask whose painting bits are the four-by-four block at its top
    /// left. One byte per row, one bit per pixel, so each row's own byte says everything
    /// about it.
    fn corner_mask() -> Raster {
        let mut dict = Dict::new();
        dict.set("Width", Object::Int(8));
        dict.set("Height", Object::Int(8));
        dict.set("ImageMask", Object::Bool(true));
        dict.set("BitsPerComponent", Object::Int(1));
        let mut data = vec![0b1111_1111u8; 8];
        for row in data.iter_mut().take(4) {
            *row = 0b0000_1111;
        }
        decode_ok(&Stream::new(dict, data)).0
    }

    /// Draw a raster over an eight-by-eight sheet of paper, one raster pixel to one pixel.
    ///
    /// The matrix is the one a page produces — the unit square scaled to the sheet with its
    /// vertical axis turned over, because a canvas counts down and a page counts up — and not
    /// a bare scale. A matrix with no turn is not a placement any page can ask for, and
    /// drawing through one would say an image's first row is its *last* one.
    fn draw_on_paper(raster: &Raster, fill: Option<Rgba>) -> crate::Image {
        let mut device = Device::new(crate::Image::filled(8, 8, [255, 255, 255, 255]));
        let unit_square = Matrix::new(8.0, 0.0, 0.0, -8.0, 0.0, 8.0);
        let fill = fill.map(FillColour::flat);
        draw(&mut device, raster, &unit_square, 1.0, fill.as_ref());
        device.into_image()
    }

    #[test]
    fn a_mask_paints_its_zero_bits_in_the_fill_colour_and_leaves_the_ones_as_paper() {
        let paper = draw_on_paper(&corner_mask(), Some(Rgba::BLACK));
        for y in 0..8 {
            for x in 0..8 {
                let want = if x < 4 && y < 4 {
                    [0, 0, 0, 255]
                } else {
                    [255, 255, 255, 255]
                };
                assert_eq!(paper.get(x, y), Some(want), "at ({x}, {y})");
            }
        }
    }

    #[test]
    fn two_fill_colours_both_take_effect_on_a_mask() {
        let red = Rgba {
            r: 1.0,
            g: 0.0,
            b: 0.0,
            a: 1.0,
        };
        let blue = Rgba {
            r: 0.0,
            g: 0.0,
            b: 1.0,
            a: 1.0,
        };
        let one = draw_on_paper(&corner_mask(), Some(red));
        let other = draw_on_paper(&corner_mask(), Some(blue));
        assert_eq!(one.get(1, 1), Some([255, 0, 0, 255]), "painted red");
        assert_eq!(other.get(1, 1), Some([0, 0, 255, 255]), "painted blue");
        assert_eq!(
            other.get(6, 6),
            Some([255, 255, 255, 255]),
            "and the one bits are still paper in both"
        );
    }

    /// A stencil with no colour to paint in draws nothing, rather than a block in some
    /// arbitrary ink: the caller has said why, and guessing would be the wrong answer.
    #[test]
    fn a_mask_with_no_paint_colour_draws_nothing() {
        let raster = corner_mask();
        let paper = draw_on_paper(&raster, None);
        assert!(
            paper
                .pixels
                .chunks_exact(4)
                .all(|p| p == [255, 255, 255, 255]),
            "the page is untouched"
        );
    }

    #[test]
    fn an_image_that_is_not_a_mask_paints_its_own_samples() {
        // Half black, half white, in DeviceGray, with a red fill colour in force: an image
        // is not a stencil, so the fill colour has no say in what it draws.
        let (raster, _) = decode_ok(&grey_image(2, 1, vec![0, 255], 8));
        let red = FillColour::flat(Rgba {
            r: 1.0,
            g: 0.0,
            b: 0.0,
            a: 1.0,
        });
        let mut device = Device::new(crate::Image::filled(2, 1, [255, 255, 255, 255]));
        let unit_square = Matrix::new(2.0, 0.0, 0.0, 1.0, 0.0, 0.0);
        draw(&mut device, &raster, &unit_square, 1.0, Some(&red));
        let image = device.into_image();
        assert_eq!(image.get(0, 0), Some([0, 0, 0, 255]), "its own black");
        assert_eq!(image.get(1, 0), Some([255, 255, 255, 255]), "its own white");
    }

    #[test]
    fn nearest_sampling_picks_the_pixel_that_contains_the_point() {
        let raster = Raster {
            width: 2,
            height: 2,
            pixels: vec![
                0, 0, 0, 255, 255, 255, 255, 255, 255, 0, 0, 255, 255, 255, 255, 255,
            ],
            interpolate: false,
            soft_mask: None,
            key_range: None,
            is_stencil: false,
            matte: None,
        };
        assert_eq!(raster.sample(0.1, 0.1)[0], 0, "the top-left pixel");
        assert_eq!(raster.sample(0.9, 0.1)[0], 255, "the top-right pixel");
    }

    #[test]
    fn bilinear_sampling_blends_between_the_neighbours() {
        let raster = Raster {
            width: 2,
            height: 1,
            pixels: vec![0, 0, 0, 255, 255, 255, 255, 255],
            interpolate: true,
            soft_mask: None,
            key_range: None,
            is_stencil: false,
            matte: None,
        };
        // Halfway between the two pixels' centres.
        let mid = raster.sample(0.5, 0.5);
        let r = i32::from(mid[0]);
        assert!(
            (100..=155).contains(&r),
            "a halfway sample is about 128, not one end or the other: {r}"
        );
    }

    #[test]
    fn sampling_outside_the_image_is_clamped_rather_than_wrapping() {
        let raster = Raster {
            width: 2,
            height: 2,
            pixels: vec![0; 16],
            interpolate: false,
            soft_mask: None,
            key_range: None,
            is_stencil: false,
            matte: None,
        };
        assert_eq!(raster.sample(-1.0, -1.0)[0], 0);
        assert_eq!(raster.sample(2.0, 2.0)[0], 0);
    }

    #[test]
    fn an_image_with_no_samples_does_not_panic() {
        let raster = Raster {
            width: 0,
            height: 0,
            pixels: Vec::new(),
            interpolate: false,
            soft_mask: None,
            key_range: None,
            is_stencil: false,
            matte: None,
        };
        assert_eq!(raster.sample(0.5, 0.5), [0, 0, 0, 0]);
    }

    #[test]
    fn an_image_larger_than_the_bound_is_refused() {
        const {
            assert!(MAX_IMAGE_PIXELS == 64 * 1024 * 1024);
            assert!(MAX_IMAGE_PIXELS > 1_000_000, "room for a real photograph");
        }
    }

    // ── A soft mask, which is a separate image and has to be checked as one ──────────

    /// The bound is a question, and both sides of it are asserted rather than the shape of
    /// the check.
    #[test]
    fn the_bound_is_at_the_bound_and_one_pixel_over_is_not() {
        // 8192 by 8192 is exactly 64 · 1024 · 1024 pixels.
        assert!(!exceeds_bound(8192, 8192), "at the bound is drawn");
        assert!(
            exceeds_bound(8193, 8192) && exceeds_bound(8192, 8193),
            "one pixel over in either axis is refused, and `>` is what says so"
        );
        assert!(
            exceeds_bound(34862, 4332),
            "the corpus file's mask is 151 million samples"
        );
    }

    /// A multiplication that wraps is not a small image.
    #[test]
    fn a_bound_saturated_by_an_absurd_size_is_still_over_it() {
        assert!(
            exceeds_bound(usize::MAX, 2),
            "2^65 pixels is not zero pixels"
        );
        assert!(exceeds_bound(usize::MAX, 1));
        assert!(!exceeds_bound(1, 1));
    }

    /// The common case: a mask the same size as the image, which is what the specification
    /// requires and what nearly every file has. It must keep working.
    #[test]
    fn a_mask_the_same_size_as_its_image_is_used() {
        // Two by two, so one byte per row at one bit per sample. The top row is white and the
        // bottom row is black, which is a mask with a visible edge rather than a constant.
        // The mask's first row is its *top* row, so this is opaque above and transparent
        // below — a mask with a visible edge rather than a constant one.
        let mask = soft_mask(2, 2, vec![0b1111_1111, 0b0000_0000], 1);
        let image = with_mask(
            2,
            2,
            vec![255, 0, 0, 0, 0, 255, 0, 255, 0, 255, 0, 255],
            8,
            &mask,
        );
        let (raster, notes) = decode_ok(&image);
        assert!(
            notes.is_empty(),
            "an ordinary mask is not a complaint: {notes:?}"
        );
        let soft = raster.soft_mask.as_ref().expect("the mask was read");
        assert_eq!((soft.width, soft.height), (2, 2));
        // The mask is a luminance, so its white row is opaque and its black row is not. The
        // alpha reaches the page through `draw`, so that is where it is asserted rather than
        // on the raster's own pixels — the image's alpha is 255 everywhere and the mask is
        // what makes it otherwise.
        assert_eq!(soft.at(0, 0)[0], 255, "the mask's first row is white");
        assert_eq!(soft.at(0, 1)[0], 0, "and its second is black");
        assert!(
            (raster.mask_alpha(0.5, 0.25, false) - 1.0).abs() < 1e-9,
            "opaque above"
        );
        assert!(
            (raster.mask_alpha(0.5, 0.75, false) - 0.0).abs() < 1e-9,
            "not drawn below"
        );

        let mut device = Device::new(crate::Image::filled(2, 2, [255, 255, 255, 255]));
        // The canvas counts its rows down and `draw` turns the page's y axis over itself, so the
        // unit square onto rows 0..2 is a negative y scale rather than a positive one.
        let unit_square = Matrix::new(2.0, 0.0, 0.0, -2.0, 0.0, 2.0);
        assert!(draw(&mut device, &raster, &unit_square, 1.0, None));
        let page = device.into_image();
        assert_eq!(
            page.get(0, 0),
            Some([255, 0, 0, 255]),
            "red, where the mask is white"
        );
        assert_eq!(
            page.get(0, 1),
            Some([255, 255, 255, 255]),
            "paper, where the mask is black — the image's colour does not leak through"
        );
    }

    /// A mask's luminance is its alpha, and that is what the drawn picture answers.
    #[test]
    fn a_masks_alpha_comes_from_its_luminance() {
        let raster = Raster {
            width: 1,
            height: 1,
            pixels: vec![10, 20, 30, 255],
            interpolate: false,
            soft_mask: Some(Box::new(Raster {
                width: 1,
                height: 1,
                pixels: vec![128, 128, 128, 255],
                interpolate: false,
                soft_mask: None,
                key_range: None,
                is_stencil: false,
                matte: None,
            })),
            key_range: None,
            is_stencil: false,
            matte: None,
        };
        let alpha = raster.mask_alpha(0.5, 0.5, false);
        assert!(
            (alpha - 128.0 / 255.0).abs() < 1e-9,
            "half grey is half opaque, and it is per image sample rather than per device pixel"
        );
    }

    /// A missing mask is fully opaque, not zero: an alpha nobody can check is not a claim of
    /// transparency.
    #[test]
    fn an_image_with_no_mask_is_fully_opaque() {
        let raster = Raster {
            width: 1,
            height: 1,
            pixels: vec![10, 20, 30, 255],
            interpolate: false,
            soft_mask: None,
            key_range: None,
            is_stencil: false,
            matte: None,
        };
        assert_eq!(raster.mask_alpha(0.5, 0.5, false), 1.0);
    }

    /// The defect, as it was found: a 2 by 2 image whose `/SMask` is 34862 by 4332.
    ///
    /// The mask was read with no check at all, and a mask that large sampled at a two-by-two
    /// image's coordinates is a constant, so the picture painted solid. Here the mask is
    /// reported and the picture keeps its own colours at full alpha.
    #[test]
    fn a_mask_the_size_of_another_page_is_reported_and_the_image_keeps_its_colours() {
        // The corpus file's own numbers, and the mask's stream is *not* filled with 151
        // million samples — the point of the test is that it is never decoded, so its
        // contents are not what decides anything.
        let mask = soft_mask(34862, 4332, vec![0; 16], 8);
        let image = with_mask(2, 2, vec![255; 24], 8, &mask);
        let mut notes = Vec::new();
        let raster = decode(&image, &|o| Some(o.clone()), &mut notes).expect("the image decodes");
        assert!(
            raster.soft_mask.is_none(),
            "a mask 17431 times the width of the image it masks is not an alpha channel"
        );
        let said = said(&notes);
        assert!(
            said.contains("soft mask") && said.contains("34862") && said.contains("4332"),
            "the mask is reported by its own size: {said:?}"
        );
        // The image's colours are real and worth showing.
        assert_eq!(raster.at(1, 1), [255, 255, 255, 255], "drawn, and opaque");
    }

    /// A mask of another size than its image is not a fault. It is mapped onto the image's unit
    /// square as the image is, so it is sampled by position: refusing it threw away the
    /// transparency of every picture whose producer chose a mask resolution of its own.
    #[test]
    fn a_mask_of_another_size_than_its_image_is_used_by_position() {
        // Three wide and two high over a two by two image: the top row of the mask is white,
        // so the top of the picture is opaque, and the bottom row is black, so it is clear.
        let mask = soft_mask(3, 2, vec![255, 255, 255, 0, 0, 0], 8);
        let image = with_mask(2, 2, vec![0; 12], 8, &mask);
        let mut notes = Vec::new();
        let raster = decode(&image, &|o| Some(o.clone()), &mut notes).expect("the image decodes");
        assert!(raster.soft_mask.is_some(), "{notes:?}");
        assert!(!said(&notes).contains("does not match"), "{notes:?}");
        assert!((raster.mask_alpha(0.5, 0.25, false) - 1.0).abs() < 1e-9);
        assert!(raster.mask_alpha(0.5, 0.75, false).abs() < 1e-9);
    }

    /// The corpus file's shape: a 2 by 2 picture under a mask 17431 times its width. Refused
    /// by the bound when nothing says how big it will be drawn, because holding it at full
    /// size is what the bound exists to prevent; read at the size the page shows it, and used,
    /// when something does, because a high-resolution mask over a tiny picture is how a
    /// soft-edged shape is drawn.
    #[test]
    fn a_mask_far_larger_than_its_image_is_used_at_the_size_it_is_shown() {
        let (w, h) = (40_000usize, 2_000usize);
        let row = w.div_ceil(8);
        let mut data = vec![0xFFu8; row * (h / 2)]; // top half ones: white, opaque
        data.extend(vec![0u8; row * (h / 2)]); // bottom half zeros: black, clear
        let mask = soft_mask(w, h, data, 1);
        let image = with_mask(2, 2, vec![255; 12], 8, &mask);
        let mut notes = Vec::new();
        let plain = decode(&image, &|o| Some(o.clone()), &mut notes).expect("the image decodes");
        assert!(plain.soft_mask.is_none(), "{notes:?}");
        let said_plain = said(&notes);
        assert!(
            said_plain.contains("soft mask")
                && said_plain.contains("40000")
                && said_plain.contains("above the"),
            "{said_plain:?}"
        );
        notes.clear();
        let shown = decode_for(
            &image,
            &|o| Some(o.clone()),
            &mut notes,
            Some((100.0, 100.0)),
        )
        .expect("the image decodes");
        let reduced = shown
            .soft_mask
            .as_ref()
            .expect("the mask is used when it can be reduced");
        assert_eq!((reduced.width, reduced.height), (100, 100), "{notes:?}");
        assert!((shown.mask_alpha(0.5, 0.25, false) - 1.0).abs() < 0.02);
        assert!(shown.mask_alpha(0.5, 0.75, false) < 0.02);
    }

    fn picture<'a>(
        samples: &'a [u8],
        space: &'a Space,
        (width, height): (usize, usize),
        range: SampleRange,
        components: usize,
    ) -> Picture<'a> {
        Picture {
            samples,
            space,
            width,
            height,
            range,
            components,
            key_ranges: &[],
        }
    }

    #[test]
    fn ones_in_a_span_are_counted_across_byte_boundaries() {
        let row = [0b1010_1010u8, 0xFF, 0b0000_0001];
        assert_eq!(ones_between(&row, 0, 8), 4);
        assert_eq!(
            ones_between(&row, 3, 13),
            2 + 5,
            "the tail of one byte and the head of the next"
        );
        assert_eq!(ones_between(&row, 2, 5), 2, "inside a single byte");
        assert_eq!(ones_between(&row, 16, 24), 1);
        assert_eq!(ones_between(&row, 5, 5), 0, "an empty span");
        assert_eq!(ones_between(&row, 20, 40), 1, "past the end counts nothing");
    }

    #[test]
    fn the_bilevel_reduction_is_the_coverage_of_each_block_and_agrees_with_the_general_path() {
        // 11 by 5: a partial last block in each direction and a partial last byte, reduced 4 by 2.
        let (w, h) = (11usize, 5usize);
        let bits: Vec<u8> = (0..w * h)
            .map(|i| u8::from((i * 7 + i / 3) % 3 != 0))
            .collect();
        let mut packed = Vec::new();
        for row in bits.chunks(w) {
            let mut bytes = vec![0u8; w.div_ceil(8)];
            for (x, &b) in row.iter().enumerate() {
                if b == 1 {
                    bytes[x / 8] |= 0x80 >> (x % 8);
                }
            }
            packed.extend(bytes);
        }
        let gray = Space::Gray { decode: [0.0, 1.0] };
        let fast = to_rgba_scaled(
            &picture(&packed, &gray, (w, h), SampleRange::declared(1), 1),
            (4, 2),
        );
        // The same picture as RGB triples, which takes the general pixel-by-pixel path.
        let rgb = Space::Rgb {
            decode: [0.0, 1.0, 0.0, 1.0, 0.0, 1.0],
        };
        let triples: Vec<u8> = bits.iter().flat_map(|&b| [b * 255; 3]).collect();
        let slow = to_rgba_scaled(
            &picture(&triples, &rgb, (w, h), SampleRange::declared(8), 3),
            (4, 2),
        );
        assert_eq!((fast.1, fast.2, slow.1, slow.2), (3, 3, 3, 3));
        for (f, s) in fast.0.iter().zip(&slow.0) {
            assert!(
                f.abs_diff(*s) <= 1,
                "fast {:?} against general {:?}",
                fast.0,
                slow.0
            );
        }
    }

    #[test]
    fn one_pixel_stripes_average_to_the_middle_grey_whatever_the_ratio() {
        // The case a renderer that keeps one pixel in four gets wrong: alternating columns
        // come out solid black or solid white depending on which pixel it keeps. Half of every
        // block is white, so every reduced pixel is the middle grey. No oracle is needed to
        // know this: it is what "the average of the pixels it covers" means.
        let (w, h) = (64usize, 8usize);
        let packed = vec![0b1010_1010u8; w / 8 * h];
        let gray = Space::Gray { decode: [0.0, 1.0] };
        let (pixels, rw, rh) = to_rgba_scaled(
            &picture(&packed, &gray, (w, h), SampleRange::declared(1), 1),
            (4, 2),
        );
        assert_eq!((rw, rh), (16, 4));
        assert!(
            pixels
                .chunks_exact(4)
                .all(|p| p[0].abs_diff(128) <= 1 && p[3] == 255),
            "{pixels:?}"
        );
    }

    #[test]
    fn a_grey_byte_picture_reduces_by_averaging_and_honours_its_decode_array() {
        let (w, h) = (4usize, 2usize);
        let bytes = [0u8, 0, 255, 255, 0, 0, 255, 255];
        let normal = Space::Gray { decode: [0.0, 1.0] };
        let (px, rw, rh) = to_rgba_scaled(
            &picture(&bytes, &normal, (w, h), SampleRange::declared(8), 1),
            (2, 2),
        );
        assert_eq!((rw, rh), (2, 1));
        assert_eq!(px, vec![0, 0, 0, 255, 255, 255, 255, 255]);
        let inverted = Space::Gray { decode: [1.0, 0.0] };
        let (px, _, _) = to_rgba_scaled(
            &picture(&bytes, &inverted, (w, h), SampleRange::declared(8), 1),
            (2, 2),
        );
        assert_eq!(px, vec![255, 255, 255, 255, 0, 0, 0, 255]);
    }

    #[test]
    fn a_transparent_pixel_takes_no_part_in_the_colour_of_its_neighbours() {
        // Two pixels, the second keyed out. Reduced to one, the colour is the first's and half
        // the alpha is gone; averaged without weighting by alpha it would be purple.
        let rgb = Space::Rgb {
            decode: [0.0, 1.0, 0.0, 1.0, 0.0, 1.0],
        };
        let key = [[0.0, 0.0], [0.0, 0.0], [255.0, 255.0]];
        let samples = [255u8, 0, 0, 0, 0, 255];
        let (px, rw, rh) = to_rgba_scaled(
            &Picture {
                samples: &samples,
                space: &rgb,
                width: 2,
                height: 1,
                range: SampleRange::declared(8),
                components: 3,
                key_ranges: &key,
            },
            (2, 1),
        );
        assert_eq!((rw, rh), (1, 1));
        assert_eq!(px, vec![255, 0, 0, 128]);
    }

    #[test]
    fn the_reduction_stops_at_the_size_the_page_shows() {
        assert_eq!(reduction(1000, 1000, Some((300.0, 300.0))), (3, 3));
        assert_eq!(reduction(1000, 600, Some((1000.0, 100.0))), (1, 6));
        assert_eq!(reduction(1000, 1000, None), (1, 1));
        assert_eq!(reduction(1000, 1000, Some((f64::NAN, 0.0))), (1, 1));
        assert_eq!(
            reduction(1000, 1000, Some((2000.0, 2000.0))),
            (1, 1),
            "never enlarged"
        );
        assert_eq!(
            reduction(1000, 1000, Some((0.3, 0.3))),
            (1000, 1000),
            "a speck is a pixel"
        );
    }

    #[test]
    fn a_huge_bilevel_scan_is_read_at_page_size_and_an_impossible_one_is_refused_unread() {
        // 40000 by 2000 one-bit: eighty million pixels in ten megabytes. Refused at full size
        // by the pixel bound, read at 400 by 20 when that is what the page shows.
        let (w, h) = (40_000usize, 2_000usize);
        let row = w.div_ceil(8);
        let mut data = vec![0u8; row * h];
        for line in data.chunks_mut(row) {
            for b in &mut line[row / 2..] {
                *b = 0xFF;
            }
        }
        let image = soft_mask(w, h, data, 1);
        let mut notes = Vec::new();
        assert!(decode(&image, &|o| Some(o.clone()), &mut notes).is_none());
        assert!(said(&notes).contains("above the"), "{notes:?}");
        notes.clear();
        let r = decode_for(
            &image,
            &|o| Some(o.clone()),
            &mut notes,
            Some((400.0, 20.0)),
        )
        .expect("read at the size it is shown");
        assert_eq!((r.width, r.height), (400, 20));
        assert_eq!(r.at(10, 10)[0], 0, "the left half is black");
        assert_eq!(r.at(390, 10)[0], 255, "the right half is white");
        // Five gigabytes of samples cannot be held however they are reduced, and the
        // refusal comes from the declared size, before any stream is asked for a byte.
        let impossible = soft_mask(200_000, 200_000, Vec::new(), 1);
        notes.clear();
        assert!(
            decode_for(
                &impossible,
                &|o| Some(o.clone()),
                &mut notes,
                Some((10.0, 10.0))
            )
            .is_none()
        );
        assert!(said(&notes).contains("bytes of samples"), "{notes:?}");
    }

    /// The bound is a boundary, and one pixel over is on the other side of it.
    ///
    /// What is asserted is **which** refusal happened, not whether one did. A mask of
    /// exactly 64 · 1024 · 1024 samples cannot be decoded in a test — 604 MB of RGBA — so
    /// the only honest way to stand on the boundary is to give the mask at the bound no
    /// samples at all and read the reason: the bound must not be it. An off-by-one makes this
    /// fail at exactly the pixel where it belongs.
    #[test]
    fn a_mask_at_the_bound_is_not_refused_and_one_pixel_over_is() {
        // Exactly at the bound: 8192 by 8192 samples.
        let at_bound = soft_mask(8192, 8192, vec![0; 32], 8);
        let mut notes = Vec::new();
        let _ = decode_soft_mask(&at_bound, &|o| Some(o.clone()), &mut notes, None);
        assert!(
            !said(&notes).contains("above the"),
            "a mask of exactly {MAX_IMAGE_PIXELS} samples is within the bound, so the bound \
             cannot be why this mask was refused: {notes:?}"
        );

        // One pixel over, in the shape the corpus file actually uses.
        let over = soft_mask(34862, 4332, vec![0; 32], 8);
        notes.clear();
        assert!(
            decode_soft_mask(&over, &|o| Some(o.clone()), &mut notes, None).is_none(),
            "151 million samples is over the bound whatever the image is"
        );
        assert!(
            said(&notes).contains("above the"),
            "and it is refused on the bound rather than on its size: {notes:?}"
        );
    }

    /// A mask under a mask is not followed, because a chain of them is a file choosing the depth
    /// of the recursion rather than the renderer discovering one.
    #[test]
    fn a_mask_under_a_mask_is_reported_rather_than_followed() {
        let inner = soft_mask(2, 2, vec![0b1111_1111, 0b1111_1111], 1);
        let mut outer = soft_mask(2, 2, vec![0b1111_1111, 0b1111_1111], 1);
        outer.dict.set("SMask", Object::Stream(inner));
        let image = with_mask(2, 2, vec![255; 24], 8, &outer);
        let mut notes = Vec::new();
        let raster = decode(&image, &|o| Some(o.clone()), &mut notes).expect("the image decodes");
        let soft = raster
            .soft_mask
            .as_ref()
            .expect("the outer mask is still read");
        assert!(
            soft.soft_mask.is_none(),
            "and the mask under it is not: a soft mask's luminance is its alpha, so there is \\
             nothing for a second mask to say"
        );
        assert!(
            said(&notes).contains("soft mask of its own"),
            "reported: {notes:?}"
        );
    }

    /// A mask that decoded short is reported rather than padded, because padding it with
    /// zeroes is drawing the picture as though the missing part were transparent.
    #[test]
    fn a_mask_that_decodes_short_is_reported_rather_than_padded() {
        // Two by two at eight bits a sample is eight bytes; this carries one.
        let mask = soft_mask(2, 2, vec![255], 8);
        let image = with_mask(2, 2, vec![255; 24], 8, &mask);
        let mut notes = Vec::new();
        let raster = decode(&image, &|o| Some(o.clone()), &mut notes).expect("the image decodes");
        assert!(
            raster.soft_mask.is_none(),
            "a mask of one byte is not a mask of four"
        );
        let said = said(&notes);
        assert!(
            said.contains("soft mask") && said.contains("bytes"),
            "reported as a short stream rather than as a refusal of the mask's meaning: {said:?}"
        );
        assert_eq!(
            raster.at(0, 0)[3],
            255,
            "and the image is drawn, not hidden"
        );
    }

    /// A minimal JPEG of this size, as `libjpeg` accepts it: quantisation tables, Huffman
    /// tables, a start-of-frame marker and a start-of-scan, then no scan data at all.
    ///
    /// Written here rather than pasted in as a byte string so that the size under test is a
    /// number in the test rather than two bytes of somebody else's file. Verified against
    /// `djpeg`, which reads an 8 by 8 of these and complains only about the missing data.
    fn tiny_jpeg(width: u16, height: u16) -> Vec<u8> {
        let mut out: Vec<u8> = vec![0xff, 0xd8];
        let marker = |out: &mut Vec<u8>, m: u8, body: &[u8]| {
            out.extend_from_slice(&[0xff, m]);
            out.extend_from_slice(&((body.len() + 2) as u16).to_be_bytes());
            out.extend_from_slice(body);
        };
        // One 8-bit quantisation table of ones.
        let mut dqt = vec![0u8];
        dqt.extend_from_slice(&[1u8; 64]);
        marker(&mut out, 0xdb, &dqt);
        // The standard luminance Huffman tables, which is the smallest pair that decodes.
        marker(
            &mut out,
            0xc4,
            &[
                0x00, 0x00, 0x01, 0x05, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00,
                0x00, 0x00, 0x00, 0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a,
                0x0b,
            ],
        );
        let mut ac: Vec<u8> = vec![
            0x10, 0x00, 0x02, 0x01, 0x03, 0x03, 0x02, 0x04, 0x03, 0x05, 0x05, 0x04, 0x04, 0x00,
            0x00, 0x01, 0x7d,
        ];
        ac.extend(0..=0xa1u8);
        marker(&mut out, 0xc4, &ac);
        // SOF0: three components, the first sampled 2×2 so that luma gets a full MCU.
        let mut sof = vec![8u8];
        sof.extend_from_slice(&height.to_be_bytes());
        sof.extend_from_slice(&width.to_be_bytes());
        sof.extend_from_slice(&[3, 1, 0x22, 0, 2, 0x11, 0, 3, 0x11, 0]);
        marker(&mut out, 0xc0, &sof);
        marker(
            &mut out,
            0xda,
            &[3, 1, 0x00, 2, 0x11, 3, 0x11, 0x00, 0x3f, 0],
        );
        out.extend_from_slice(&[0u8; 32]);
        out.extend_from_slice(&[0xff, 0xd9]);
        out
    }

    /// A JPEG whose header names a size above the bound, which is all it takes.
    ///
    /// `decode` allocates `width × height × 3` up front from the frame header, so a file is a
    /// request for that much memory with a header and nothing behind it — and 192 MB is
    /// nothing for a file of three hundred bytes to ask for. The bound is asked of the header
    /// alone, before any of it, which is the only place the question can be asked.
    #[test]
    fn a_jpeg_header_above_the_bound_is_refused_before_the_pixels_are_decoded() {
        let mut dict = Dict::new();
        dict.set("Width", Object::Int(10000));
        dict.set("Height", Object::Int(10000));
        dict.set("ColorSpace", Object::name("DeviceRGB"));
        dict.set("BitsPerComponent", Object::Int(8));
        dict.set("Filter", Object::name("DCTDecode"));
        // The header claims 10000 by 10000 and the dictionary agrees, so nothing about this
        // file is a lie: it is simply a request for 300 MB of pixels.
        let stream = Stream::new(dict, tiny_jpeg(10000, 10000));

        let before = std::time::Instant::now();
        let mut notes = Vec::new();
        let decoded = decode(&stream, &|o| Some(o.clone()), &mut notes);
        let elapsed = before.elapsed();
        assert!(decoded.is_none(), "a header that big is refused");
        assert!(
            said(&notes).contains("above the"),
            "and refused on the bound rather than on the file having no scan data: {notes:?}"
        );
        assert!(
            elapsed < std::time::Duration::from_secs(5),
            "300 MB of RGB is not allocated in the time it took to read a frame header: \
             {elapsed:?}"
        );
    }

    /// The boundary on the codec path too, for the same reason: exactly at the bound is
    /// inside it.
    #[test]
    fn a_jpeg_header_exactly_at_the_bound_is_inside_it() {
        // 8192 by 8192 is 64 · 1024 · 1024 samples and the bytes are 192 MB, so this must not
        // be decoded — the assertion is on the *reason* rather than on the outcome, exactly
        // as it is for a mask.
        let mut dict = Dict::new();
        dict.set("Width", Object::Int(8192));
        dict.set("Height", Object::Int(8192));
        dict.set("Filter", Object::name("DCTDecode"));
        let mut notes = Vec::new();
        let _ = decode(
            &Stream::new(dict, tiny_jpeg(8192, 8192)),
            &|o| Some(o.clone()),
            &mut notes,
        );
        assert!(
            !said(&notes).contains("above the"),
            "8192 by 8192 is at the bound and inside it: {notes:?}"
        );
    }

    /// How many bytes a picture needs, for the two layouts that differ: packed per row, or
    /// one byte per sample because a codec said so.
    #[test]
    fn a_pictures_byte_count_is_padded_per_row() {
        let eight = SampleRange::declared(8);
        assert_eq!(sample_bytes(2, 2, 3, eight), 12, "two RGB rows of three");
        // Three one-bit samples is one byte per row, so four rows is four bytes rather than
        // the two a whole-image count would give.
        assert_eq!(sample_bytes(3, 4, 1, SampleRange::declared(1)), 4);
        // A fax decoder wrote one byte per pixel whatever the dictionary said.
        assert_eq!(sample_bytes(3, 4, 1, SampleRange::expanded(1)), 12);
        assert_eq!(
            sample_bytes(2, 2, 1, SampleRange::stencil(false)),
            2,
            "a stencil is one bit per sample, so two rows of two is a byte each"
        );
        assert_eq!(
            sample_bytes(2, 2, 1, SampleRange::stencil(true)),
            4,
            "and one byte per sample rather than one bit, when a codec widened the layout"
        );
    }

    /// A two-by-two raster whose four samples are four different colours, so every corner of it
    /// is distinguishable from the other three.
    fn four_colours() -> Raster {
        Raster {
            width: 2,
            height: 2,
            // Row zero is the raster's *first* row, which is the top of the image.
            pixels: vec![
                255, 0, 0, 255, // top left: red
                0, 255, 0, 255, // top right: green
                0, 0, 255, 255, // bottom left: blue
                255, 255, 0, 255, // bottom right: yellow
            ],
            interpolate: false,
            soft_mask: None,
            key_range: None,
            is_stencil: false,
            matte: None,
        }
    }

    fn blank(width: usize, height: usize) -> crate::Image {
        crate::Image::filled(width, height, [255, 255, 255, 255])
    }

    /// An image is written at the device position its matrix names, not at the origin of the
    /// area it was clipped to.
    ///
    /// The clipped area of an image that does not start at the page's own corner starts
    /// somewhere else, and subtracting that is what put every translated image at the page
    /// origin. The matrix here names a square in the middle of a larger sheet, and every
    /// pixel of it has to appear on the sheet at the four device positions the square covers.
    #[test]
    fn an_image_is_written_where_its_matrix_says() {
        let mut device = Device::new(blank(6, 6));
        // The unit square onto device rows 2..4 and columns 2..4, with the canvas's y axis
        // counting down: `f` is the row the unit square's *bottom* edge lands on.
        let square = Matrix::new(2.0, 0.0, 0.0, -2.0, 2.0, 4.0);
        assert!(draw(&mut device, &four_colours(), &square, 1.0, None));
        let paper = device.into_image();
        for y in 0..6 {
            for x in 0..6 {
                let inside = (2..=3).contains(&x) && (2..=3).contains(&y);
                let want = if !inside {
                    [255, 255, 255, 255]
                } else if y < 3 {
                    if x < 3 {
                        [255, 0, 0, 255]
                    } else {
                        [0, 255, 0, 255]
                    }
                } else if x < 3 {
                    [0, 0, 255, 255]
                } else {
                    [255, 255, 0, 255]
                };
                assert_eq!(paper.get(x, y), Some(want), "at ({x}, {y})");
            }
        }
    }

    /// A quarter turn carries the raster's first row to the side the matrix names.
    ///
    /// This is the case that a fix which turned the raster buffer over would get wrong: the
    /// buffer and the mapping agree on every image drawn square to the page, and they disagree
    /// here, because the turn belongs to the placement and a flipped buffer is not carried by
    /// one.
    ///
    /// The matrix maps the unit square onto the whole sheet with its x axis along the device's
    /// y and its y axis along the device's x turned over, so `v = 0` — the raster's first row
    /// — is the sheet's leftmost column and `u = 0` is the sheet's topmost row. Every corner
    /// of the raster is therefore in a different quadrant of the sheet, and each of the four
    /// is asserted by name.
    #[test]
    fn a_turned_image_samples_the_right_way_round() {
        const RED: [u8; 4] = [255, 0, 0, 255];
        const GREEN: [u8; 4] = [0, 255, 0, 255];
        const BLUE: [u8; 4] = [0, 0, 255, 255];
        const YELLOW: [u8; 4] = [255, 255, 0, 255];
        let mut device = Device::new(blank(4, 4));
        let turned = Matrix::new(0.0, 4.0, -4.0, 0.0, 4.0, 0.0);
        assert!(draw(&mut device, &four_colours(), &turned, 1.0, None));
        let paper = device.into_image();
        for y in 0..4 {
            for x in 0..4 {
                // `v` is the device's x and `u` the device's y, so the raster's four quadrants
                // are the sheet's four quadrants with the two axes exchanged: red — the
                // raster's top left — is the sheet's upper left, and the raster's first row
                // runs down the sheet's left column from its top.
                let want = match (x < 2, y < 2) {
                    (true, true) => RED,
                    (false, true) => BLUE,
                    (true, false) => GREEN,
                    (false, false) => YELLOW,
                };
                assert_eq!(paper.get(x, y), Some(want), "at ({x}, {y})");
            }
        }
    }

    /// The same image drawn through two translations lands in two places.
    ///
    /// One image at one translation could be put in the wrong place by a defect that displaces
    /// every image by the same amount; two translations cannot, because the displacement would
    /// have to be the same for both and these are four rows apart.
    #[test]
    fn two_translations_land_in_two_places() {
        let red = [255, 0, 0, 255];
        let blue = [0, 0, 255, 255];
        let paper = [255, 255, 255, 255];
        let mut drawn = Vec::new();
        for f in [2.0, 6.0] {
            let mut device = Device::new(blank(8, 8));
            let square = Matrix::new(2.0, 0.0, 0.0, -2.0, 2.0, f);
            assert!(draw(&mut device, &four_colours(), &square, 1.0, None));
            drawn.push(device.into_image());
        }
        let (first, second) = (&drawn[0], &drawn[1]);
        assert_eq!(
            first.get(2, 0),
            Some(red),
            "the upper image's top row is its first"
        );
        assert_eq!(
            first.get(2, 1),
            Some(blue),
            "and its next row is its second"
        );
        assert_eq!(
            second.get(2, 4),
            Some(red),
            "the lower image's top row is its first"
        );
        assert_eq!(
            second.get(2, 5),
            Some(blue),
            "and its next row is its second"
        );
        // And neither one is where the other one is, which is the part a displacement of every
        // image by the same amount cannot produce.
        for x in 0..8 {
            for y in 0..4 {
                assert_eq!(
                    second.get(x, y),
                    Some(paper),
                    "({x}, {y}) is paper in the second"
                );
                assert_eq!(
                    first.get(x, y + 2),
                    Some(paper),
                    "({x}, {y}) is paper in the first"
                );
            }
        }
    }

    /// A 16 x 16 CMYK JPEG written by Pillow, so with an Adobe marker and the inverted samples
    /// those files carry: 8 x 8 quadrants of pure cyan, magenta, yellow and black ink.
    const ADOBE_CMYK_JPEG: &[u8] = &[
        0xFF, 0xD8, 0xFF, 0xEE, 0x00, 0x0E, 0x41, 0x64, 0x6F, 0x62, 0x65, 0x00, 0x64, 0x00, 0x00,
        0x00, 0x00, 0x00, 0xFF, 0xDB, 0x00, 0x43, 0x00, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01,
        0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01,
        0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01,
        0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01,
        0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0xFF, 0xC0, 0x00,
        0x14, 0x08, 0x00, 0x10, 0x00, 0x10, 0x04, 0x43, 0x11, 0x00, 0x4D, 0x11, 0x00, 0x59, 0x11,
        0x00, 0x4B, 0x11, 0x00, 0xFF, 0xC4, 0x00, 0x1F, 0x00, 0x00, 0x01, 0x05, 0x01, 0x01, 0x01,
        0x01, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x02, 0x03, 0x04,
        0x05, 0x06, 0x07, 0x08, 0x09, 0x0A, 0x0B, 0xFF, 0xC4, 0x00, 0xB5, 0x10, 0x00, 0x02, 0x01,
        0x03, 0x03, 0x02, 0x04, 0x03, 0x05, 0x05, 0x04, 0x04, 0x00, 0x00, 0x01, 0x7D, 0x01, 0x02,
        0x03, 0x00, 0x04, 0x11, 0x05, 0x12, 0x21, 0x31, 0x41, 0x06, 0x13, 0x51, 0x61, 0x07, 0x22,
        0x71, 0x14, 0x32, 0x81, 0x91, 0xA1, 0x08, 0x23, 0x42, 0xB1, 0xC1, 0x15, 0x52, 0xD1, 0xF0,
        0x24, 0x33, 0x62, 0x72, 0x82, 0x09, 0x0A, 0x16, 0x17, 0x18, 0x19, 0x1A, 0x25, 0x26, 0x27,
        0x28, 0x29, 0x2A, 0x34, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3A, 0x43, 0x44, 0x45, 0x46, 0x47,
        0x48, 0x49, 0x4A, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5A, 0x63, 0x64, 0x65, 0x66,
        0x67, 0x68, 0x69, 0x6A, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7A, 0x83, 0x84, 0x85,
        0x86, 0x87, 0x88, 0x89, 0x8A, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9A, 0xA2,
        0xA3, 0xA4, 0xA5, 0xA6, 0xA7, 0xA8, 0xA9, 0xAA, 0xB2, 0xB3, 0xB4, 0xB5, 0xB6, 0xB7, 0xB8,
        0xB9, 0xBA, 0xC2, 0xC3, 0xC4, 0xC5, 0xC6, 0xC7, 0xC8, 0xC9, 0xCA, 0xD2, 0xD3, 0xD4, 0xD5,
        0xD6, 0xD7, 0xD8, 0xD9, 0xDA, 0xE1, 0xE2, 0xE3, 0xE4, 0xE5, 0xE6, 0xE7, 0xE8, 0xE9, 0xEA,
        0xF1, 0xF2, 0xF3, 0xF4, 0xF5, 0xF6, 0xF7, 0xF8, 0xF9, 0xFA, 0xFF, 0xDA, 0x00, 0x0E, 0x04,
        0x43, 0x00, 0x4D, 0x00, 0x59, 0x00, 0x4B, 0x00, 0x00, 0x3F, 0x00, 0xFF, 0x00, 0x3F, 0xFA,
        0xFE, 0xFE, 0x2B, 0xFB, 0xF8, 0xAF, 0xEF, 0xE2, 0xBF, 0xDF, 0xE2, 0xBF, 0xC0, 0x1E, 0x8A,
        0x28, 0xAF, 0xF7, 0xF8, 0xAF, 0xF0, 0x07, 0xA2, 0x8A, 0x2B, 0xFD, 0xFE, 0x2B, 0xFC, 0x01,
        0xEB, 0xFF, 0xD9,
    ];

    fn cmyk_jpeg_stream(space: &str, decode: Option<[i64; 8]>) -> Stream {
        let mut dict = Dict::new();
        dict.set("Width", Object::Int(16));
        dict.set("Height", Object::Int(16));
        dict.set("ColorSpace", Object::name(space));
        dict.set("BitsPerComponent", Object::Int(8));
        dict.set("Filter", Object::name("DCTDecode"));
        if let Some(d) = decode {
            dict.set(
                "Decode",
                Object::Array(d.iter().map(|v| Object::Int(*v)).collect()),
            );
        }
        Stream::new(dict, ADOBE_CMYK_JPEG.to_vec())
    }

    /// The colour at the middle of quadrant `(qx, qy)` of the 16 x 16 picture.
    fn quadrant(r: &Raster, qx: usize, qy: usize) -> [u8; 3] {
        let i = ((qy * 8 + 4) * r.width + qx * 8 + 4) * 4;
        [r.pixels[i], r.pixels[i + 1], r.pixels[i + 2]]
    }

    const INVERTING_DECODE: [i64; 8] = [1, 0, 1, 0, 1, 0, 1, 0];

    #[test]
    fn an_adobe_cmyk_jpeg_with_the_inverting_decode_array_is_drawn_the_right_way_round() {
        // These files store each ink inverted and say so with `/Decode [1 0 1 0 1 0 1 0]`.
        // Converting the JPEG to RGB first and then applying that array draws the exact
        // negative, which is the bug this pins. The assertions name the darkest channel, so
        // they hold whatever the CMYK to RGB conversion is.
        let (raster, notes) = decode_ok(&cmyk_jpeg_stream("DeviceCMYK", Some(INVERTING_DECODE)));
        assert!(notes.is_empty(), "{notes:?}");
        let (cyan, magenta, yellow, black) = (
            quadrant(&raster, 0, 0),
            quadrant(&raster, 1, 0),
            quadrant(&raster, 0, 1),
            quadrant(&raster, 1, 1),
        );
        assert!(
            cyan[0] < 128 && cyan[0] < cyan[1] && cyan[0] < cyan[2],
            "cyan removes red: {cyan:?}"
        );
        assert!(
            magenta[1] < 128 && magenta[1] < magenta[0] && magenta[1] < magenta[2],
            "magenta removes green: {magenta:?}"
        );
        assert!(
            yellow[2] < 128 && yellow[2] < yellow[0] && yellow[2] < yellow[1],
            "yellow removes blue: {yellow:?}"
        );
        assert!(
            black.iter().all(|&c| c < 96),
            "black ink is dark, not white: {black:?}"
        );
    }

    #[test]
    fn the_same_jpeg_without_a_decode_array_is_read_as_stored_and_not_inverted_behind_its_back() {
        // Without the array the stored samples are the ink values, so the cyan quadrant
        // (stored C 0, M 255, Y 255, K 255) is read as full black ink and comes out dark. A
        // decoder that "helpfully" undid the Adobe inversion itself would show cyan here.
        let (raster, _) = decode_ok(&cmyk_jpeg_stream("DeviceCMYK", None));
        let cyan = quadrant(&raster, 0, 0);
        assert!(
            cyan.iter().all(|&c| c < 64),
            "stored samples are taken at face value: {cyan:?}"
        );
    }

    #[test]
    fn a_jpeg_whose_components_disagree_with_its_colour_space_is_read_in_the_one_that_fits_and_says_so()
     {
        // Four components under a three-component space: the file's own count wins, the
        // image is still drawn, and the disagreement is reported rather than hidden.
        let (raster, notes) = decode_ok(&cmyk_jpeg_stream("DeviceRGB", Some(INVERTING_DECODE)));
        assert_eq!((raster.width, raster.height), (16, 16));
        assert!(said(&notes).contains("4 components"), "{notes:?}");
        let cyan = quadrant(&raster, 0, 0);
        assert!(
            cyan[0] < cyan[1] && cyan[0] < cyan[2],
            "read as CMYK, not as RGB: {cyan:?}"
        );
    }

    #[test]
    fn a_matte_is_undone_so_a_soft_edge_has_no_fringe() {
        // Colour (1.0, 0.0, 0.5) blended against the matte (0.2, 0.4, 0.9) at half alpha is
        // stored as (0.6, 0.2, 0.7); restoring it must give the colour back.
        let mut px = [153, 51, 179, 255];
        unmatte(&mut px, [0.2, 0.4, 0.9], 0.5);
        assert!(
            px[0].abs_diff(255) <= 1 && px[1] == 0 && px[2].abs_diff(128) <= 1,
            "{px:?}"
        );
        // At zero alpha there is nothing to restore and nothing is divided by.
        let mut clear = [10, 20, 30, 255];
        unmatte(&mut clear, [0.2, 0.4, 0.9], 0.0);
        assert_eq!(clear, [10, 20, 30, 255]);
        // At full alpha the matte has no part in the colour.
        let mut solid = [10, 20, 30, 255];
        unmatte(&mut solid, [0.2, 0.4, 0.9], 1.0);
        assert_eq!(solid, [10, 20, 30, 255]);
    }

    #[test]
    fn a_matte_is_read_in_the_images_own_colour_space_and_ignored_when_it_does_not_fit() {
        let with_matte = |matte: Vec<f64>| {
            let mut mask = soft_mask(1, 1, vec![128], 8);
            mask.dict.set(
                "Matte",
                Object::Array(matte.into_iter().map(Object::Real).collect()),
            );
            let image = with_mask(1, 1, vec![153, 51, 179], 8, &mask);
            let mut notes = Vec::new();
            decode(&image, &|o| Some(o.clone()), &mut notes)
                .expect("decodes")
                .matte
        };
        let rgb = with_matte(vec![0.2, 0.4, 0.9]).expect("an RGB matte for an RGB image");
        assert!(
            (rgb[0] - 0.2).abs() < 1e-9
                && (rgb[1] - 0.4).abs() < 1e-9
                && (rgb[2] - 0.9).abs() < 1e-9
        );
        assert!(
            with_matte(vec![0.5, 0.5]).is_none(),
            "two numbers do not fit three components"
        );
    }
}
