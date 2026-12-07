//! CCITT bilevel decoding for TIFF: Modified Huffman (TIFF compression 2),
//! T.4 one- and two-dimensional coding (compression 3) and T.6 coding
//! (compression 4), after ITU-T T.4 and T.6.
//!
//! The decoder keeps each row as its list of changing elements: the
//! columns where the colour changes, the first one from white to black.
//! It writes rows as packed 1-bit samples.

use std::sync::OnceLock;

use super::super::super::image::{Failure, skip};

/// The coding scheme of one CCITT strip or tile.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Scheme {
    /// TIFF compression 2: one-dimensional rows, each starting on a byte.
    ModifiedHuffman,
    /// TIFF compression 3: T.4 rows with optional EOL codes. With `two_d`
    /// each row has a tag bit that selects one- or two-dimensional coding.
    T4 { two_d: bool },
    /// TIFF compression 4: two-dimensional rows with no EOL codes.
    T6,
}

/// Terminating and make-up codes for white runs: `(code, run length)`.
const WHITE: &[(&str, u16)] = &[
    ("00110101", 0),
    ("000111", 1),
    ("0111", 2),
    ("1000", 3),
    ("1011", 4),
    ("1100", 5),
    ("1110", 6),
    ("1111", 7),
    ("10011", 8),
    ("10100", 9),
    ("00111", 10),
    ("01000", 11),
    ("001000", 12),
    ("000011", 13),
    ("110100", 14),
    ("110101", 15),
    ("101010", 16),
    ("101011", 17),
    ("0100111", 18),
    ("0001100", 19),
    ("0001000", 20),
    ("0010111", 21),
    ("0000011", 22),
    ("0000100", 23),
    ("0101000", 24),
    ("0101011", 25),
    ("0010011", 26),
    ("0100100", 27),
    ("0011000", 28),
    ("00000010", 29),
    ("00000011", 30),
    ("00011010", 31),
    ("00011011", 32),
    ("00010010", 33),
    ("00010011", 34),
    ("00010100", 35),
    ("00010101", 36),
    ("00010110", 37),
    ("00010111", 38),
    ("00101000", 39),
    ("00101001", 40),
    ("00101010", 41),
    ("00101011", 42),
    ("00101100", 43),
    ("00101101", 44),
    ("00000100", 45),
    ("00000101", 46),
    ("00001010", 47),
    ("00001011", 48),
    ("01010010", 49),
    ("01010011", 50),
    ("01010100", 51),
    ("01010101", 52),
    ("00100100", 53),
    ("00100101", 54),
    ("01011000", 55),
    ("01011001", 56),
    ("01011010", 57),
    ("01011011", 58),
    ("01001010", 59),
    ("01001011", 60),
    ("00110010", 61),
    ("00110011", 62),
    ("00110100", 63),
    ("11011", 64),
    ("10010", 128),
    ("010111", 192),
    ("0110111", 256),
    ("00110110", 320),
    ("00110111", 384),
    ("01100100", 448),
    ("01100101", 512),
    ("01101000", 576),
    ("01100111", 640),
    ("011001100", 704),
    ("011001101", 768),
    ("011010010", 832),
    ("011010011", 896),
    ("011010100", 960),
    ("011010101", 1024),
    ("011010110", 1088),
    ("011010111", 1152),
    ("011011000", 1216),
    ("011011001", 1280),
    ("011011010", 1344),
    ("011011011", 1408),
    ("010011000", 1472),
    ("010011001", 1536),
    ("010011010", 1600),
    ("011000", 1664),
    ("010011011", 1728),
];

/// Terminating and make-up codes for black runs.
const BLACK: &[(&str, u16)] = &[
    ("0000110111", 0),
    ("010", 1),
    ("11", 2),
    ("10", 3),
    ("011", 4),
    ("0011", 5),
    ("0010", 6),
    ("00011", 7),
    ("000101", 8),
    ("000100", 9),
    ("0000100", 10),
    ("0000101", 11),
    ("0000111", 12),
    ("00000100", 13),
    ("00000111", 14),
    ("000011000", 15),
    ("0000010111", 16),
    ("0000011000", 17),
    ("0000001000", 18),
    ("00001100111", 19),
    ("00001101000", 20),
    ("00001101100", 21),
    ("00000110111", 22),
    ("00000101000", 23),
    ("00000010111", 24),
    ("00000011000", 25),
    ("000011001010", 26),
    ("000011001011", 27),
    ("000011001100", 28),
    ("000011001101", 29),
    ("000001101000", 30),
    ("000001101001", 31),
    ("000001101010", 32),
    ("000001101011", 33),
    ("000011010010", 34),
    ("000011010011", 35),
    ("000011010100", 36),
    ("000011010101", 37),
    ("000011010110", 38),
    ("000011010111", 39),
    ("000001101100", 40),
    ("000001101101", 41),
    ("000011011010", 42),
    ("000011011011", 43),
    ("000001010100", 44),
    ("000001010101", 45),
    ("000001010110", 46),
    ("000001010111", 47),
    ("000001100100", 48),
    ("000001100101", 49),
    ("000001010010", 50),
    ("000001010011", 51),
    ("000000100100", 52),
    ("000000110111", 53),
    ("000000111000", 54),
    ("000000100111", 55),
    ("000000101000", 56),
    ("000001011000", 57),
    ("000001011001", 58),
    ("000000101011", 59),
    ("000000101100", 60),
    ("000001011010", 61),
    ("000001100110", 62),
    ("000001100111", 63),
    ("0000001111", 64),
    ("000011001000", 128),
    ("000011001001", 192),
    ("000001011011", 256),
    ("000000110011", 320),
    ("000000110100", 384),
    ("000000110101", 448),
    ("0000001101100", 512),
    ("0000001101101", 576),
    ("0000001001010", 640),
    ("0000001001011", 704),
    ("0000001001100", 768),
    ("0000001001101", 832),
    ("0000001110010", 896),
    ("0000001110011", 960),
    ("0000001110100", 1024),
    ("0000001110101", 1088),
    ("0000001110110", 1152),
    ("0000001110111", 1216),
    ("0000001010010", 1280),
    ("0000001010011", 1344),
    ("0000001010100", 1408),
    ("0000001010101", 1472),
    ("0000001011010", 1536),
    ("0000001011011", 1600),
    ("0000001100100", 1664),
    ("0000001100101", 1728),
];

/// Make-up codes that white and black runs share.
const EXTENDED: &[(&str, u16)] = &[
    ("00000001000", 1792),
    ("00000001100", 1856),
    ("00000001101", 1920),
    ("000000010010", 1984),
    ("000000010011", 2048),
    ("000000010100", 2112),
    ("000000010101", 2176),
    ("000000010110", 2240),
    ("000000010111", 2304),
    ("000000011100", 2368),
    ("000000011101", 2432),
    ("000000011110", 2496),
    ("000000011111", 2560),
];

/// The modes of two-dimensional coding.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mode {
    Pass,
    Horizontal,
    /// Vertical mode: `a1` is `b1` plus this offset.
    Vertical(i8),
}

const MODES: &[(&str, Mode)] = &[
    ("1", Mode::Vertical(0)),
    ("011", Mode::Vertical(1)),
    ("000011", Mode::Vertical(2)),
    ("0000011", Mode::Vertical(3)),
    ("010", Mode::Vertical(-1)),
    ("000010", Mode::Vertical(-2)),
    ("0000010", Mode::Vertical(-3)),
    ("0001", Mode::Pass),
    ("001", Mode::Horizontal),
];

/// The longest run code, in bits.
const RUN_BITS: u32 = 13;
/// The longest mode code, in bits.
const MODE_BITS: u32 = 7;

/// Lookup tables indexed by the next [`RUN_BITS`] or [`MODE_BITS`] bits.
/// Each entry is `(code length, value)`; length 0 marks an invalid code.
struct Tables {
    white: Vec<(u8, u16)>,
    black: Vec<(u8, u16)>,
    modes: Vec<(u8, Option<Mode>)>,
}

fn tables() -> &'static Tables {
    static TABLES: OnceLock<Tables> = OnceLock::new();
    TABLES.get_or_init(|| {
        let runs = |codes: &[(&str, u16)]| {
            let mut table = vec![(0u8, 0u16); 1 << RUN_BITS];
            for &(code, run) in codes.iter().chain(EXTENDED) {
                fill(&mut table, RUN_BITS, code, run);
            }
            table
        };
        let mut modes = vec![(0u8, None); 1 << MODE_BITS];
        for &(code, mode) in MODES {
            fill(&mut modes, MODE_BITS, code, Some(mode));
        }
        Tables {
            white: runs(WHITE),
            black: runs(BLACK),
            modes,
        }
    })
}

fn fill<T: Copy>(table: &mut [(u8, T)], bits: u32, code: &str, value: T) {
    let len = code.len() as u32;
    let value_bits = code
        .bytes()
        .fold(0usize, |acc, bit| (acc << 1) | usize::from(bit == b'1'));
    let shift = bits - len;
    let start = value_bits << shift;
    for slot in &mut table[start..start + (1 << shift)] {
        *slot = (len as u8, value);
    }
}

/// Reads bits from the most significant bit of each byte. Past the end of
/// the data it reads zero bits and sets `overrun`.
struct Bits<'a> {
    data: &'a [u8],
    pos: usize,
}

impl Bits<'_> {
    fn peek(&self, count: u32) -> usize {
        let mut value = 0usize;
        for i in 0..count as usize {
            let at = self.pos + i;
            let bit = self
                .data
                .get(at / 8)
                .map_or(0, |byte| (byte >> (7 - at % 8)) & 1);
            value = (value << 1) | usize::from(bit);
        }
        value
    }

    fn consume(&mut self, count: u32) {
        self.pos = self.pos.saturating_add(count as usize);
    }

    fn exhausted(&self) -> bool {
        self.pos >= self.data.len().saturating_mul(8)
    }

    fn align(&mut self) {
        self.pos = self.pos.div_ceil(8) * 8;
    }

    /// Skips an EOL code with any zero fill bits before it. No run or mode
    /// code starts with more than seven zero bits, so eleven zeros and a
    /// one can only be an EOL.
    fn skip_eol(&mut self) -> bool {
        let mut zeros = 0usize;
        while zeros < 64 && !self.exhausted() && self.peek(1) == 0 {
            // Look ahead without consuming until the EOL is certain.
            zeros += 1;
            self.pos += 1;
        }
        if zeros >= 11 && self.peek(1) == 1 {
            self.consume(1);
            return true;
        }
        self.pos -= zeros;
        false
    }
}

/// Decodes the rows of one CCITT strip or tile.
pub(super) struct Decoder<'a> {
    bits: Bits<'a>,
    scheme: Scheme,
    width: u32,
    reference: Vec<u32>,
    current: Vec<u32>,
    rows: usize,
    /// The data ended or broke: the remaining rows are white.
    ended: bool,
}

impl<'a> Decoder<'a> {
    /// White runs give 0 bits and black runs 1 bits, as TIFF stores CCITT
    /// data; the photometric interpretation then says which is white.
    pub(super) fn new(data: &'a [u8], scheme: Scheme, width: u32) -> Self {
        Decoder {
            bits: Bits { data, pos: 0 },
            scheme,
            width,
            reference: Vec::new(),
            current: Vec::new(),
            rows: 0,
            ended: false,
        }
    }

    /// Writes the next row as packed 1-bit samples into `out`, which holds
    /// at least `width.div_ceil(8)` bytes.
    /// Reads the next row into `out`. Returns `false` when the data ended
    /// or broke before the row, which is then white.
    pub(super) fn read_row(&mut self, out: &mut [u8]) -> Result<bool, Failure> {
        self.current.clear();
        if !self.ended && self.decode_row().is_err() {
            // A damaged or short strip keeps the rows before the damage,
            // as most readers do. The rest of the strip is white.
            self.ended = true;
            self.current.clear();
        }
        self.rows += 1;
        self.render(out);
        std::mem::swap(&mut self.reference, &mut self.current);
        Ok(!self.ended)
    }

    fn render(&self, out: &mut [u8]) {
        let row_bytes = (self.width as usize).div_ceil(8);
        let Some(out) = out.get_mut(..row_bytes) else {
            return;
        };
        out.fill(0);
        for pair in self.current.chunks(2) {
            let start = pair[0] as usize;
            let end = pair.get(1).map_or(self.width, |&end| end) as usize;
            for x in start..end.min(self.width as usize) {
                out[x / 8] ^= 0x80 >> (x % 8);
            }
        }
    }

    fn decode_row(&mut self) -> Result<(), ()> {
        if self.bits.exhausted() {
            return Err(());
        }
        let two_d = match self.scheme {
            Scheme::ModifiedHuffman => {
                if self.rows > 0 {
                    self.bits.align();
                }
                false
            }
            Scheme::T4 { two_d } => {
                self.bits.skip_eol();
                if two_d {
                    let tag = self.bits.peek(1);
                    self.bits.consume(1);
                    tag == 0
                } else {
                    false
                }
            }
            Scheme::T6 => true,
        };
        if two_d {
            self.decode_2d()
        } else {
            self.decode_1d()
        }
    }

    /// Reads one run of the given colour: make-up codes, then a
    /// terminating code.
    fn run(&mut self, black: bool) -> Result<u32, ()> {
        let tables = tables();
        let table = if black { &tables.black } else { &tables.white };
        let mut total = 0u32;
        loop {
            if self.bits.exhausted() {
                return Err(());
            }
            let (len, run) = table[self.bits.peek(RUN_BITS)];
            if len == 0 {
                return Err(());
            }
            self.bits.consume(u32::from(len));
            total = total.saturating_add(u32::from(run));
            if run < 64 {
                return Ok(total);
            }
            if total > self.width.saturating_add(2560) {
                return Err(());
            }
        }
    }

    fn push(&mut self, at: u32) -> Result<(), ()> {
        let at = at.min(self.width);
        if self.current.last().is_some_and(|&last| at < last) {
            return Err(());
        }
        self.current.push(at);
        Ok(())
    }

    fn decode_1d(&mut self) -> Result<(), ()> {
        let mut pos = 0u32;
        let mut black = false;
        while pos < self.width {
            pos = pos.saturating_add(self.run(black)?);
            if pos < self.width {
                self.push(pos)?;
            }
            black = !black;
        }
        Ok(())
    }

    fn decode_2d(&mut self) -> Result<(), ()> {
        let width = self.width;
        let mut reference = std::mem::take(&mut self.reference);
        let base = reference.len();
        reference.extend([width, width, width]);
        let result = self.decode_2d_with(&reference);
        reference.truncate(base);
        self.reference = reference;
        result
    }

    fn decode_2d_with(&mut self, reference: &[u32]) -> Result<(), ()> {
        let width = i64::from(self.width);
        let mut a0: i64 = -1;
        let mut black = false;
        let mut bi = 0usize;
        while a0 < width {
            // b1: the first changing element on the reference row right of
            // a0 whose colour is opposite to the colour at a0. Changes at
            // even indexes start black, those at odd indexes start white.
            while bi > 0 && i64::from(reference[bi - 1]) > a0 {
                bi -= 1;
            }
            while bi < reference.len() - 2
                && (i64::from(reference[bi]) <= a0 || (bi % 2 == 1) != black)
            {
                bi += 1;
            }
            let b1 = i64::from(reference[bi]);
            let b2 = i64::from(reference[bi + 1]);
            if self.bits.exhausted() {
                return Err(());
            }
            let (len, mode) = tables().modes[self.bits.peek(MODE_BITS)];
            let Some(mode) = mode else {
                return Err(());
            };
            self.bits.consume(u32::from(len));
            match mode {
                Mode::Pass => a0 = b2,
                Mode::Horizontal => {
                    let start = a0.max(0);
                    let first = i64::from(self.run(black)?);
                    let second = i64::from(self.run(!black)?);
                    let a1 = (start + first).min(width);
                    let a2 = (a1 + second).min(width);
                    self.push(a1 as u32)?;
                    self.push(a2 as u32)?;
                    a0 = a2;
                }
                Mode::Vertical(offset) => {
                    let a1 = b1 + i64::from(offset);
                    if a1 < 0 || a1 < a0 {
                        return Err(());
                    }
                    let a1 = a1.min(width);
                    self.push(a1 as u32)?;
                    a0 = a1;
                    black = !black;
                }
            }
        }
        Ok(())
    }
}

/// Checks the T.4 options of a compression 3 image.
pub(super) fn t4_scheme(options: u32) -> Result<Scheme, Failure> {
    if options & 2 != 0 {
        return skip("the TIFF image uses CCITT uncompressed mode, which is not supported");
    }
    Ok(Scheme::T4 {
        two_d: options & 1 != 0,
    })
}

/// Checks the T.6 options of a compression 4 image.
pub(super) fn t6_scheme(options: u32) -> Result<Scheme, Failure> {
    if options & 2 != 0 {
        return skip("the TIFF image uses CCITT uncompressed mode, which is not supported");
    }
    Ok(Scheme::T6)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Packs a string of `0` and `1` characters into bytes.
    fn pack(bits: &str) -> Vec<u8> {
        let bits: Vec<u8> = bits.bytes().filter(|b| *b == b'0' || *b == b'1').collect();
        bits.chunks(8)
            .map(|chunk| {
                chunk
                    .iter()
                    .enumerate()
                    .fold(0u8, |acc, (i, &b)| acc | (u8::from(b == b'1') << (7 - i)))
            })
            .collect()
    }

    fn rows(data: &[u8], scheme: Scheme, width: u32, count: usize) -> Vec<Vec<u8>> {
        let mut decoder = Decoder::new(data, scheme, width);
        (0..count)
            .map(|_| {
                let mut row = vec![0u8; (width as usize).div_ceil(8)];
                decoder.read_row(&mut row).ok();
                row
            })
            .collect()
    }

    #[test]
    fn code_tables_are_prefix_free() {
        for codes in [WHITE, BLACK] {
            let all: Vec<&str> = codes.iter().chain(EXTENDED).map(|(c, _)| *c).collect();
            for (i, a) in all.iter().enumerate() {
                for (j, b) in all.iter().enumerate() {
                    assert!(i == j || !b.starts_with(a), "{a} is a prefix of {b}");
                }
            }
        }
    }

    #[test]
    fn modified_huffman_row() {
        // Width 16: white 3, black 2, white 11.
        let data = pack("1000 11 01000");
        let out = rows(&data, Scheme::ModifiedHuffman, 16, 1);
        assert_eq!(out[0], [0b0001_1000, 0]);
    }

    #[test]
    fn t6_vertical_and_horizontal_rows() {
        // Row 1: horizontal mode, white 2, black 3, then V0 to the end
        // (the imaginary reference row is white, so b1 = width).
        // Row 2: V0, V0 (same changes as row 1), then V0 at the end.
        let data = pack("001 0111 10 1   1 1 1");
        let out = rows(&data, Scheme::T6, 8, 2);
        assert_eq!(out[0], [0b0011_1000]);
        assert_eq!(out[1], [0b0011_1000]);
    }

    #[test]
    fn broken_data_leaves_the_rest_white() {
        let out = rows(&[0, 0, 0], Scheme::T6, 8, 2);
        assert_eq!(out, [vec![0], vec![0]]);
    }

    #[test]
    fn t4_skips_eol_and_fill() {
        // Fill bits, EOL, tag bit 1 (1D), white 3, black 2, white 3.
        let data = pack("0000 000000000001 1 1000 11 1000");
        let out = rows(&data, Scheme::T4 { two_d: true }, 8, 1);
        assert_eq!(out[0], [0b0001_1000]);
    }
}
