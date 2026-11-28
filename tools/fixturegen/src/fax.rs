//! A CCITT Group 3 / Group 4 encoder, written from ITU T.4 and T.6.
//!
//! The code tables are the standard's; the fixtures that use them are decoded by two
//! independent readers (`mutool`, `pdftoppm`), and one of those fixtures is a bitmap that
//! contains every run length the tables cover, so a mistyped entry cannot hide.
// The single-letter names are the standards' own (x, y, w, h, a0, b1 ...).
#![allow(
    clippy::indexing_slicing,
    clippy::many_single_char_names,
    clippy::needless_range_loop
)]

use crate::codec::BitsMsb;

pub(crate) struct Fax {
    /// `/K`: negative is Group 4, zero Group 3 one-dimensional, positive mixed.
    pub(crate) k: i32,
    /// Put an end-of-line code before each row.
    pub(crate) eol: bool,
    /// Start every row on a byte boundary.
    pub(crate) byte_align: bool,
    /// End with EOFB (Group 4) or RTC (Group 3).
    pub(crate) end_block: bool,
}

pub(crate) struct Encoded {
    pub(crate) bytes: Vec<u8>,
    /// The bit offset at which each row's coding starts, for the damaged-row fixture.
    pub(crate) row_bits: Vec<usize>,
}

const WHITE_TERM: [&str; 64] = [
    "00110101", "000111", "0111", "1000", "1011", "1100", "1110", "1111", "10011", "10100",
    "00111", "01000", "001000", "000011", "110100", "110101", "101010", "101011", "0100111",
    "0001100", "0001000", "0010111", "0000011", "0000100", "0101000", "0101011", "0010011",
    "0100100", "0011000", "00000010", "00000011", "00011010", "00011011", "00010010", "00010011",
    "00010100", "00010101", "00010110", "00010111", "00101000", "00101001", "00101010", "00101011",
    "00101100", "00101101", "00000100", "00000101", "00001010", "00001011", "01010010", "01010011",
    "01010100", "01010101", "00100100", "00100101", "01011000", "01011001", "01011010", "01011011",
    "01001010", "01001011", "00110010", "00110011", "00110100",
];
const BLACK_TERM: [&str; 64] = [
    "0000110111",
    "010",
    "11",
    "10",
    "011",
    "0011",
    "0010",
    "00011",
    "000101",
    "000100",
    "0000100",
    "0000101",
    "0000111",
    "00000100",
    "00000111",
    "000011000",
    "0000010111",
    "0000011000",
    "0000001000",
    "00001100111",
    "00001101000",
    "00001101100",
    "00000110111",
    "00000101000",
    "00000010111",
    "00000011000",
    "000011001010",
    "000011001011",
    "000011001100",
    "000011001101",
    "000001101000",
    "000001101001",
    "000001101010",
    "000001101011",
    "000011010010",
    "000011010011",
    "000011010100",
    "000011010101",
    "000011010110",
    "000011010111",
    "000001101100",
    "000001101101",
    "000011011010",
    "000011011011",
    "000001010100",
    "000001010101",
    "000001010110",
    "000001010111",
    "000001100100",
    "000001100101",
    "000001010010",
    "000001010011",
    "000000100100",
    "000000110111",
    "000000111000",
    "000000100111",
    "000000101000",
    "000001011000",
    "000001011001",
    "000000101011",
    "000000101100",
    "000001011010",
    "000001100110",
    "000001100111",
];
/// Make-up codes for runs of 64, 128, ... 1728.
const WHITE_MAKEUP: [&str; 27] = [
    "11011",
    "10010",
    "010111",
    "0110111",
    "00110110",
    "00110111",
    "01100100",
    "01100101",
    "01101000",
    "01100111",
    "011001100",
    "011001101",
    "011010010",
    "011010011",
    "011010100",
    "011010101",
    "011010110",
    "011010111",
    "011011000",
    "011011001",
    "011011010",
    "011011011",
    "010011000",
    "010011001",
    "010011010",
    "011000",
    "010011011",
];
const BLACK_MAKEUP: [&str; 27] = [
    "0000001111",
    "000011001000",
    "000011001001",
    "000001011011",
    "000000110011",
    "000000110100",
    "000000110101",
    "0000001101100",
    "0000001101101",
    "0000001001010",
    "0000001001011",
    "0000001001100",
    "0000001001101",
    "0000001110010",
    "0000001110011",
    "0000001110100",
    "0000001110101",
    "0000001110110",
    "0000001110111",
    "0000001010010",
    "0000001010011",
    "0000001010100",
    "0000001010101",
    "0000001011010",
    "0000001011011",
    "0000001100100",
    "0000001100101",
];
/// Make-up codes shared by both colours for runs of 1792, 1856, ... 2560.
const EXT_MAKEUP: [&str; 13] = [
    "00000001000",
    "00000001100",
    "00000001101",
    "000000010010",
    "000000010011",
    "000000010100",
    "000000010101",
    "000000010110",
    "000000010111",
    "000000011100",
    "000000011101",
    "000000011110",
    "000000011111",
];

fn put_run(w: &mut BitsMsb, mut run: usize, black: bool) {
    while run > 2623 {
        w.put_str(EXT_MAKEUP[12]);
        run -= 2560;
    }
    let makeup = run / 64 * 64;
    if makeup >= 1792 {
        w.put_str(EXT_MAKEUP[(makeup - 1792) / 64]);
    } else if makeup >= 64 {
        let table = if black { &BLACK_MAKEUP } else { &WHITE_MAKEUP };
        w.put_str(table[makeup / 64 - 1]);
    }
    let rest = run - makeup;
    w.put_str(if black {
        BLACK_TERM[rest]
    } else {
        WHITE_TERM[rest]
    });
}

fn code_1d(w: &mut BitsMsb, row: &[bool], cols: usize) {
    let (mut x, mut black) = (0, false);
    while x < cols {
        let start = x;
        while x < cols && row[x] == black {
            x += 1;
        }
        put_run(w, x - start, black);
        black = !black;
    }
}

fn code_2d(w: &mut BitsMsb, line: &[bool], refr: &[bool], cols: usize) {
    let mut a0: isize = -1;
    let mut color = false;
    while a0 < cols as isize {
        let mut a1 = (a0 + 1) as usize;
        while a1 < cols && line[a1] == color {
            a1 += 1;
        }
        let mut b1 = (a0 + 1) as usize;
        while b1 < cols {
            let prev = if b1 == 0 { false } else { refr[b1 - 1] };
            if refr[b1] != color && prev == color {
                break;
            }
            b1 += 1;
        }
        let mut b2 = b1;
        if b1 < cols {
            b2 = b1 + 1;
            while b2 < cols && refr[b2] == refr[b1] {
                b2 += 1;
            }
        }
        if b2 < a1 {
            w.put_str("0001");
            a0 = b2 as isize;
            continue;
        }
        let d = a1 as isize - b1 as isize;
        if d.abs() <= 3 {
            w.put_str(match d {
                0 => "1",
                1 => "011",
                2 => "000011",
                3 => "0000011",
                -1 => "010",
                -2 => "000010",
                _ => "0000010",
            });
            a0 = a1 as isize;
            color = !color;
            continue;
        }
        let mut a2 = cols;
        if a1 < cols {
            a2 = a1 + 1;
            while a2 < cols && line[a2] != color {
                a2 += 1;
            }
        }
        w.put_str("001");
        put_run(w, a1 - a0.max(0) as usize, color);
        put_run(w, a2 - a1, !color);
        a0 = a2 as isize;
    }
}

/// Encode `rows` (true is a black pixel).
pub(crate) fn encode(rows: &[Vec<bool>], columns: usize, f: &Fax) -> Encoded {
    let mut w = BitsMsb::new();
    let mut starts = Vec::new();
    let mut refr = vec![false; columns];
    for (r, row) in rows.iter().enumerate() {
        let two_d = f.k < 0 || (f.k > 0 && r % (f.k as usize) != 0);
        if f.byte_align {
            w.align();
        }
        starts.push(w.bit_len());
        if f.eol {
            w.put_str("000000000001");
            if f.k > 0 {
                w.put(u32::from(!two_d), 1);
            }
        }
        if two_d {
            code_2d(&mut w, row, &refr, columns);
        } else {
            code_1d(&mut w, row, columns);
        }
        refr.clone_from(row);
    }
    if f.end_block {
        if f.k < 0 {
            w.put_str("000000000001000000000001");
        } else {
            for _ in 0..6 {
                w.put_str("000000000001");
                if f.k > 0 {
                    w.put(1, 1);
                }
            }
        }
    }
    Encoded {
        bytes: w.finish(),
        row_bits: starts,
    }
}
