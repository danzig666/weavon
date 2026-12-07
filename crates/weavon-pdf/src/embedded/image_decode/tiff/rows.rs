//! Row sources: each one yields the rows of one TIFF strip or tile, after
//! decompression and before the predictor.

use std::io::Read;

use flate2::read::ZlibDecoder;

use super::super::super::image::{Failure, skip};
use super::ccitt;

pub(super) enum Rows<'a> {
    Bytes(ByteRows<'a>),
    Ccitt(Box<ccitt::Decoder<'a>>),
    /// A JPEG chunk, already decoded to 8-bit grey or RGB rows.
    Decoded {
        data: Vec<u8>,
        row: usize,
        pos: usize,
    },
}

impl Rows<'_> {
    /// Reads the next row into `out`. Returns `false` when the data of the
    /// chunk ended before the row did, and the rest of the row is zero.
    pub(super) fn read_row(&mut self, out: &mut [u8]) -> Result<bool, Failure> {
        match self {
            Rows::Bytes(rows) => rows.read_row(out),
            Rows::Ccitt(decoder) => decoder.read_row(out),
            Rows::Decoded { data, row, pos } => {
                let len = (*row).min(out.len());
                let src = data.get(*pos..*pos + len).unwrap_or(&[]);
                let complete = src.len() == len;
                out[..src.len()].copy_from_slice(src);
                out[src.len()..].fill(0);
                *pos += *row;
                Ok(complete)
            }
        }
    }
}

/// A byte stream of one chunk. A stream that ends early yields zero bytes
/// for the rest of the chunk, as most readers show the part they could
/// decode.
pub(super) enum ByteRows<'a> {
    Raw(&'a [u8]),
    Deflate(Box<ZlibDecoder<&'a [u8]>>),
    PackBits(PackBits<'a>),
    Lzw(Box<Lzw<'a>>),
}

impl ByteRows<'_> {
    fn read_row(&mut self, out: &mut [u8]) -> Result<bool, Failure> {
        let filled = match self {
            ByteRows::Raw(data) => {
                let len = out.len().min(data.len());
                out[..len].copy_from_slice(&data[..len]);
                *data = &data[len..];
                len
            }
            ByteRows::Deflate(decoder) => {
                let mut filled = 0;
                while filled < out.len() {
                    match decoder.read(&mut out[filled..]) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => filled += n,
                    }
                }
                filled
            }
            ByteRows::PackBits(packbits) => packbits.read(out),
            ByteRows::Lzw(lzw) => lzw.read(out)?,
        };
        out[filled..].fill(0);
        Ok(filled == out.len())
    }
}

/// The PackBits run-length decoder of Apple, as TIFF uses it.
pub(super) struct PackBits<'a> {
    data: &'a [u8],
    /// Bytes left of the current literal run.
    literal: usize,
    /// Bytes left of the current repeat run, and its byte.
    repeat: usize,
    byte: u8,
}

impl<'a> PackBits<'a> {
    pub(super) fn new(data: &'a [u8]) -> Self {
        PackBits {
            data,
            literal: 0,
            repeat: 0,
            byte: 0,
        }
    }

    fn read(&mut self, out: &mut [u8]) -> usize {
        let mut filled = 0;
        while filled < out.len() {
            if self.literal > 0 {
                let n = self.literal.min(out.len() - filled).min(self.data.len());
                if n == 0 {
                    break;
                }
                out[filled..filled + n].copy_from_slice(&self.data[..n]);
                self.data = &self.data[n..];
                self.literal -= n;
                filled += n;
            } else if self.repeat > 0 {
                let n = self.repeat.min(out.len() - filled);
                out[filled..filled + n].fill(self.byte);
                self.repeat -= n;
                filled += n;
            } else {
                let Some((&header, rest)) = self.data.split_first() else {
                    break;
                };
                self.data = rest;
                match header {
                    0..=127 => self.literal = usize::from(header) + 1,
                    // 128 is a no-operation code in TIFF PackBits.
                    128 => {}
                    _ => {
                        let Some((&byte, rest)) = self.data.split_first() else {
                            break;
                        };
                        self.data = rest;
                        self.byte = byte;
                        self.repeat = 257 - usize::from(header);
                    }
                }
            }
        }
        filled
    }
}

/// The TIFF LZW decoder: codes are most significant bit first, and the
/// code width grows one code early.
pub(super) struct Lzw<'a> {
    data: &'a [u8],
    bit: usize,
    /// Each code as its prefix code and its last byte.
    table: Vec<(u16, u8)>,
    previous: Option<usize>,
    width: u32,
    /// The bytes of the last code, in reverse order, not yet written.
    pending: Vec<u8>,
    ended: bool,
}

const LZW_CLEAR: usize = 256;
const LZW_END: usize = 257;

impl<'a> Lzw<'a> {
    pub(super) fn new(data: &'a [u8]) -> Result<Self, Failure> {
        // Old-style LZW, from before TIFF 5.0, writes codes least
        // significant bit first. Its first code, a clear code, then starts
        // with the bytes 00 01.
        if data.starts_with(&[0x00, 0x01]) {
            return skip("the TIFF image uses old-style LZW compression, which is not supported");
        }
        let mut table: Vec<(u16, u8)> = (0..=255u8).map(|byte| (u16::MAX, byte)).collect();
        table.extend([(u16::MAX, 0), (u16::MAX, 0)]);
        Ok(Lzw {
            data,
            bit: 0,
            table,
            previous: None,
            width: 9,
            pending: Vec::new(),
            ended: false,
        })
    }

    fn next_code(&mut self) -> Option<usize> {
        let end = self.bit + self.width as usize;
        if end > self.data.len() * 8 {
            return None;
        }
        let mut code = 0usize;
        for i in self.bit..end {
            code = (code << 1) | usize::from((self.data[i / 8] >> (7 - i % 8)) & 1);
        }
        self.bit = end;
        Some(code)
    }

    /// Writes the bytes of `code` to `pending` in reverse order.
    fn expand(&mut self, code: usize) {
        let mut current = code;
        // Each code has fewer than 4096 bytes, as each table entry adds one.
        for _ in 0..4096 {
            let Some(&(prefix, byte)) = self.table.get(current) else {
                break;
            };
            self.pending.push(byte);
            if prefix == u16::MAX {
                break;
            }
            current = usize::from(prefix);
        }
    }

    fn read(&mut self, out: &mut [u8]) -> Result<usize, Failure> {
        let mut filled = 0;
        while filled < out.len() {
            if let Some(byte) = self.pending.pop() {
                out[filled] = byte;
                filled += 1;
                continue;
            }
            if self.ended {
                break;
            }
            let Some(code) = self.next_code() else {
                self.ended = true;
                break;
            };
            if code == LZW_CLEAR {
                self.table.truncate(258);
                self.width = 9;
                self.previous = None;
                continue;
            }
            if code == LZW_END {
                self.ended = true;
                break;
            }
            let first;
            if code < self.table.len() && code != LZW_CLEAR && code != LZW_END {
                self.expand(code);
                first = self.pending.last().copied().unwrap_or(0);
            } else if let Some(previous) = self.previous
                && code == self.table.len()
            {
                self.expand(previous);
                first = self.pending.last().copied().unwrap_or(0);
                self.pending.insert(0, first);
            } else {
                // A code that is not in the table: the data is damaged.
                self.ended = true;
                break;
            }
            if let Some(previous) = self.previous
                && self.table.len() < 4096
            {
                self.table.push((previous as u16, first));
            }
            self.previous = Some(code);
            self.width = match self.table.len() + 1 {
                0..512 => 9,
                512..1024 => 10,
                1024..2048 => 11,
                _ => 12,
            };
        }
        Ok(filled)
    }
}
