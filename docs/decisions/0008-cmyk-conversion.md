# ADR-0008: DeviceCMYK is drawn the way Adobe's products draw it

**Status:** accepted

## Context

`GOAL.md` asks for "a CMYK→RGB conversion that looks like Acrobat's rather than naive 1−c−k". The
renderer converted with `(1 − c)(1 − k)` per channel, in three places (the colour state used by
fills and strokes, image samples, shading colours). That draws pure cyan as (0, 255, 255), a colour
no press can print and no Adobe product shows, and black ink as zero.

The two reference renderers disagree about what to draw, so "match the oracle" has no single
answer. Measured, with sixteen patches at the corners of the ink cube and three hundred random
colours (`pdftoppm` 24.02, `mutool` 1.23.10, Ghostscript 10.02):

| ink | mutool | poppler | ghostscript |
|---|---|---|---|
| C | 0, 255, 255 | 0, 173, 239 | 0, 174, 239 |
| M | 255, 0, 255 | 236, 0, 140 | 236, 0, 140 |
| Y | 255, 255, 0 | 255, 242, 0 | 255, 242, 0 |
| K | 0, 0, 0 | 35, 31, 32 | 35, 31, 32 |
| M+Y | 255, 0, 0 | 237, 28, 36 | 237, 28, 36 |
| C+Y | 0, 255, 0 | 0, 166, 80 | 0, 166, 80 |
| C+M | 0, 0, 255 | 46, 49, 146 | 46, 48, 146 |

Poppler and Ghostscript, two independent engines, agree at all sixteen corners to within one level,
and the values are the familiar Adobe swatches. `mutool` draws `1 − min(1, c + k)` (0.22 mean error
over the random colours). The formula the project used matched neither: 16.9 mean (max 64) from
`mutool` and 14.6 (max 100) from poppler. It agreed with `mutool` only on single inks, which is
what an earlier "matches MuPDF exactly" measurement used.

## Decision

Convert by multilinear interpolation between the sixteen corner colours, in
`mangle-content::cmyk::cmyk_to_rgb`, and route all three call sites through it. The corner values
are the average of what Ghostscript and Poppler draw, so they are observed behaviour and not
copied from any implementation. Poppler interpolates between the corners the same way, and this
model reproduces it to 0.25 mean and 0.9 max over three hundred random colours; Ghostscript uses
the same corners but interpolates differently (7.2 mean from poppler).

## Consequences

- Against `pdftoppm`, every CMYK path now agrees to within 0.9 to 2.5 levels: direct 8-bit images,
  indexed images over CMYK, `/Decode`d images, Adobe CMYK and YCCK JPEGs, plain CMYK JPEGs and
  inline images. Against `mutool` it is about 28 levels, which is how far the two oracles differ
  from each other.
- Black ink alone is (35, 31, 32), not black, as in Acrobat. A document that wants pure black uses
  DeviceGray or all four inks.
- G3.1 scores a page against the better of the two oracles, so a CMYK page can reach the bar by
  matching either. This decision picks the Adobe-like one because it is what `GOAL.md` asks for.
- **Not done:** ICC profiles are still not evaluated. An ICCBased space is drawn through its
  alternate, which is DeviceCMYK for `/N 4`, so a press profile's gamut is not reproduced.
- Colour recolouring in `mangle-edit` converts the other way (`cmyk_of`) with its own arithmetic
  and is not affected; a round trip through it no longer returns the colour it started from.
