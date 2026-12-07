//! TIFF decoder for the first image of a TIFF file.
//!
//! It reads the TIFF variants that the Windows imaging codec reads, which
//! cover the TIFF images that Word files usually hold: both byte orders;
//! strips and tiles; chunky and planar samples;
//! uncompressed, LZW, Deflate, PackBits, CCITT (Modified Huffman, T.4 and
//! T.6) and JPEG compression; the horizontal and floating-point
//! predictors; bilevel, grey, palette, RGB and CMYK images with 1 to 16
//! bits per sample or 32-bit float samples; and straight or premultiplied
//! alpha. It does not read BigTIFF, old-style JPEG, uncompressed YCbCr or
//! CIE Lab images.
//!
//! The decoder converts each row as it reads it and scales it straight into
//! the output buffers, so a large single-strip image never needs a second
//! full-size buffer.

use flate2::read::ZlibDecoder;
use weavon_core::Context;

use super::super::image::{ColorSpace, Failure, skip};
use super::jpeg::decode_jpeg;
use super::scale::{RowScaler, target_dimensions};

mod ccitt;
mod rows;
#[cfg(test)]
mod tests;

use super::{DecodedImage, check_input_dimensions, check_source_budget, source_decode_budget};
use ccitt::Scheme;
use rows::{ByteRows, Lzw, PackBits, Rows};

const IMAGE_WIDTH: u16 = 256;
const IMAGE_LENGTH: u16 = 257;
const BITS_PER_SAMPLE: u16 = 258;
const COMPRESSION: u16 = 259;
const PHOTOMETRIC: u16 = 262;
const FILL_ORDER: u16 = 266;
const STRIP_OFFSETS: u16 = 273;
const SAMPLES_PER_PIXEL: u16 = 277;
const ROWS_PER_STRIP: u16 = 278;
const STRIP_BYTE_COUNTS: u16 = 279;
const PLANAR_CONFIGURATION: u16 = 284;
const T4_OPTIONS: u16 = 292;
const T6_OPTIONS: u16 = 293;
const PREDICTOR: u16 = 317;
const COLOR_MAP: u16 = 320;
const TILE_WIDTH: u16 = 322;
const TILE_LENGTH: u16 = 323;
const TILE_OFFSETS: u16 = 324;
const TILE_BYTE_COUNTS: u16 = 325;
const EXTRA_SAMPLES: u16 = 338;
const SAMPLE_FORMAT: u16 = 339;
const JPEG_TABLES: u16 = 347;

/// The most samples per pixel the decoder reads.
const MAX_SAMPLES: usize = 16;
/// The most rows between two deadline checks.
const DEADLINE_ROWS: usize = 64;
/// The decoder stops when more than one row in this many, plus
/// [`MISSING_ROWS_SLACK`], has no data.
const MISSING_ROWS_DIVISOR: usize = 8;
/// Rows without data that every image may have, such as a last strip that
/// a writer cut short.
const MISSING_ROWS_SLACK: usize = 16;

/// Returns `true` for the header of a classic TIFF file in either byte
/// order. BigTIFF files have a different version number.
pub(in super::super) fn is_tiff(bytes: &[u8]) -> bool {
    bytes.starts_with(b"II\x2A\x00") || bytes.starts_with(b"MM\x00\x2A")
}

/// Returns `true` for the header of a BigTIFF file.
pub(in super::super) fn is_bigtiff(bytes: &[u8]) -> bool {
    bytes.starts_with(b"II\x2B\x00") || bytes.starts_with(b"MM\x00\x2B")
}

/// Decodes the first image of a TIFF file. Returns the image, scaled down
/// to fit `max_bytes` when needed, and the original width and height.
/// Before it decodes, it passes the bytes the decode reads and writes to
/// `check`, which can refuse them.
pub(in super::super) fn decode_tiff(
    bytes: &[u8],
    context: &Context,
    max_bytes: usize,
    check: &dyn Fn(usize) -> Result<(), Failure>,
) -> Result<(DecodedImage, u32, u32), Failure> {
    let ifd = Ifd::first(bytes)?;
    let layout = Layout::new(&ifd)?;
    let decoded = decode_layout(&layout, context, max_bytes, check)?;
    Ok((decoded, layout.width, layout.height))
}

// Image file directory.

#[derive(Clone, Copy)]
struct Order {
    little: bool,
}

impl Order {
    fn u16(self, bytes: &[u8], at: usize) -> Option<u16> {
        let pair: [u8; 2] = bytes.get(at..at.checked_add(2)?)?.try_into().ok()?;
        Some(if self.little {
            u16::from_le_bytes(pair)
        } else {
            u16::from_be_bytes(pair)
        })
    }

    fn u32(self, bytes: &[u8], at: usize) -> Option<u32> {
        let quad: [u8; 4] = bytes.get(at..at.checked_add(4)?)?.try_into().ok()?;
        Some(if self.little {
            u32::from_le_bytes(quad)
        } else {
            u32::from_be_bytes(quad)
        })
    }
}

/// One directory entry: the tag type, the value count and where the value
/// starts in the file.
#[derive(Clone, Copy)]
struct Entry {
    tag: u16,
    kind: u16,
    count: usize,
    at: usize,
}

struct Ifd<'a> {
    bytes: &'a [u8],
    order: Order,
    entries: Vec<Entry>,
}

fn type_size(kind: u16) -> Option<usize> {
    match kind {
        1 | 2 | 6 | 7 => Some(1),
        3 | 8 => Some(2),
        4 | 9 | 11 | 13 => Some(4),
        5 | 10 | 12 => Some(8),
        _ => None,
    }
}

impl<'a> Ifd<'a> {
    fn first(bytes: &'a [u8]) -> Result<Self, Failure> {
        if is_bigtiff(bytes) {
            return skip("the image is a BigTIFF file, which is not supported");
        }
        if !is_tiff(bytes) {
            return skip("the TIFF header is invalid");
        }
        let order = Order {
            little: bytes[0] == b'I',
        };
        let Some(offset) = order.u32(bytes, 4) else {
            return skip("the TIFF header is truncated");
        };
        let offset = offset as usize;
        let Some(count) = order.u16(bytes, offset) else {
            return skip("the TIFF image directory is outside the file");
        };
        let mut entries = Vec::with_capacity(usize::from(count));
        for index in 0..usize::from(count) {
            let at = offset.saturating_add(2 + index * 12);
            let (Some(tag), Some(kind), Some(n)) = (
                order.u16(bytes, at),
                order.u16(bytes, at + 2),
                order.u32(bytes, at + 4),
            ) else {
                return skip("the TIFF image directory is truncated");
            };
            let Some(size) = type_size(kind) else {
                continue;
            };
            let count = n as usize;
            let total = count.saturating_mul(size);
            let value_at = if total <= 4 {
                at + 8
            } else {
                match order.u32(bytes, at + 8) {
                    Some(pointer) => pointer as usize,
                    None => return skip("the TIFF image directory is truncated"),
                }
            };
            if value_at
                .checked_add(total)
                .is_none_or(|end| end > bytes.len())
            {
                // An entry whose value lies outside the file is ignored,
                // as other readers do; a required tag is then missing.
                continue;
            }
            entries.push(Entry {
                tag,
                kind,
                count,
                at: value_at,
            });
        }
        Ok(Ifd {
            bytes,
            order,
            entries,
        })
    }

    fn entry(&self, tag: u16) -> Option<Entry> {
        self.entries.iter().find(|entry| entry.tag == tag).copied()
    }

    /// Returns the unsigned integer values of a tag.
    fn ints(&self, tag: u16) -> Option<Vec<u64>> {
        let entry = self.entry(tag)?;
        let size = type_size(entry.kind)?;
        (0..entry.count)
            .map(|index| {
                let at = entry.at + index * size;
                match entry.kind {
                    1 | 7 => self.bytes.get(at).map(|&b| u64::from(b)),
                    3 => self.order.u16(self.bytes, at).map(u64::from),
                    4 | 13 => self.order.u32(self.bytes, at).map(u64::from),
                    _ => None,
                }
            })
            .collect()
    }

    fn int(&self, tag: u16) -> Option<u64> {
        self.ints(tag)?.first().copied()
    }

    fn raw(&self, tag: u16) -> Option<&'a [u8]> {
        let entry = self.entry(tag)?;
        let size = type_size(entry.kind)?;
        self.bytes.get(entry.at..entry.at + entry.count * size)
    }
}

// Layout.

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Compression {
    None,
    Ccitt(Scheme),
    Lzw,
    Deflate,
    PackBits,
    Jpeg,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Photometric {
    WhiteIsZero,
    BlackIsZero,
    Rgb,
    Palette,
    Cmyk,
    /// YCbCr, which the decoder reads only inside JPEG data.
    YCbCr,
}

impl Photometric {
    fn color_samples(self) -> usize {
        match self {
            Photometric::WhiteIsZero | Photometric::BlackIsZero | Photometric::Palette => 1,
            Photometric::Rgb | Photometric::YCbCr => 3,
            Photometric::Cmyk => 4,
        }
    }

    fn output(self) -> ColorSpace {
        match self {
            Photometric::WhiteIsZero | Photometric::BlackIsZero => ColorSpace::Gray,
            _ => ColorSpace::Rgb,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Alpha {
    Straight,
    Premultiplied,
}

struct Layout<'a> {
    data: &'a [u8],
    little: bool,
    width: u32,
    height: u32,
    bits: u16,
    samples: usize,
    photometric: Photometric,
    compression: Compression,
    predictor: u16,
    planar: bool,
    lsb_first: bool,
    alpha: Option<Alpha>,
    color_map: Option<Vec<u16>>,
    jpeg_tables: Option<&'a [u8]>,
    chunk_width: u32,
    chunk_height: u32,
    across: usize,
    down: usize,
    offsets: Vec<u64>,
    counts: Vec<u64>,
}

impl<'a> Layout<'a> {
    fn new(ifd: &Ifd<'a>) -> Result<Self, Failure> {
        let (Some(width), Some(height)) = (ifd.int(IMAGE_WIDTH), ifd.int(IMAGE_LENGTH)) else {
            return skip("the TIFF image has no width or height");
        };
        let width = u32::try_from(width).unwrap_or(u32::MAX);
        let height = u32::try_from(height).unwrap_or(u32::MAX);
        check_input_dimensions(width, height)?;

        let compression = match ifd.int(COMPRESSION).unwrap_or(1) {
            1 => Compression::None,
            2 => Compression::Ccitt(Scheme::ModifiedHuffman),
            3 => Compression::Ccitt(ccitt::t4_scheme(ifd.int(T4_OPTIONS).unwrap_or(0) as u32)?),
            4 => Compression::Ccitt(ccitt::t6_scheme(ifd.int(T6_OPTIONS).unwrap_or(0) as u32)?),
            5 => Compression::Lzw,
            6 => {
                return skip(
                    "the TIFF image uses old-style JPEG compression, which is not supported",
                );
            }
            7 => Compression::Jpeg,
            8 | 32946 => Compression::Deflate,
            32773 => Compression::PackBits,
            other => {
                return skip(format!(
                    "the TIFF image uses compression {other}, which is not supported"
                ));
            }
        };
        let ccitt = matches!(compression, Compression::Ccitt(_));

        let samples = ifd.int(SAMPLES_PER_PIXEL).unwrap_or(1) as usize;
        if !(1..=MAX_SAMPLES).contains(&samples) {
            return skip(format!("the TIFF image has {samples} samples per pixel"));
        }
        let bits_list = ifd.ints(BITS_PER_SAMPLE).unwrap_or_else(|| vec![1]);
        let bits = bits_list.first().copied().unwrap_or(1);
        if bits_list.iter().any(|&b| b != bits) {
            return skip("the TIFF image has samples of different sizes");
        }
        let format = ifd.int(SAMPLE_FORMAT).unwrap_or(1);
        let float = match (format, bits) {
            (1, 1 | 2 | 4 | 8 | 16) => false,
            (3, 32) => true,
            _ => {
                return skip(format!(
                    "the TIFF image has {bits}-bit samples of format {format}, which are not supported"
                ));
            }
        };
        let bits = bits as u16;

        let photometric = match ifd.int(PHOTOMETRIC) {
            Some(0) => Photometric::WhiteIsZero,
            Some(1) => Photometric::BlackIsZero,
            // Fax images often leave out the tag; WhiteIsZero is their default.
            None if ccitt => Photometric::WhiteIsZero,
            None if samples >= 3 => Photometric::Rgb,
            None => Photometric::BlackIsZero,
            Some(2) => Photometric::Rgb,
            Some(3) => Photometric::Palette,
            Some(5) => Photometric::Cmyk,
            Some(6) if compression == Compression::Jpeg => Photometric::YCbCr,
            Some(6) => {
                return skip(
                    "the TIFF image has uncompressed YCbCr samples, which are not supported",
                );
            }
            Some(other) => {
                return skip(format!(
                    "the TIFF image has photometric interpretation {other}, which is not supported"
                ));
            }
        };
        if samples < photometric.color_samples() {
            return skip("the TIFF image has too few samples per pixel");
        }
        if ccitt && (bits != 1 || samples != 1) {
            return skip("the CCITT-compressed TIFF image is not a bilevel image");
        }
        if compression == Compression::Jpeg && (bits != 8 || samples != photometric.color_samples())
        {
            return skip("the JPEG-compressed TIFF image has an unsupported sample layout");
        }
        if photometric == Photometric::Palette && (float || bits > 8) {
            return skip("the TIFF palette image has more than 8 bits per sample");
        }

        let color_map = if photometric == Photometric::Palette {
            let entries = 3usize << bits;
            match ifd.ints(COLOR_MAP) {
                Some(map) if map.len() >= entries => {
                    Some(map.iter().map(|&v| v as u16).collect::<Vec<u16>>())
                }
                _ => return skip("the TIFF palette image has no valid color map"),
            }
        } else {
            None
        };

        let extra = samples - photometric.color_samples();
        let alpha = match ifd.int(EXTRA_SAMPLES) {
            Some(1) if extra > 0 => Some(Alpha::Premultiplied),
            Some(2) if extra > 0 => Some(Alpha::Straight),
            _ => None,
        };

        let planar = ifd.int(PLANAR_CONFIGURATION).unwrap_or(1) == 2 && samples > 1;
        if planar && compression == Compression::Jpeg {
            return skip(
                "the JPEG-compressed TIFF image has planar samples, which are not supported",
            );
        }
        let predictor = ifd.int(PREDICTOR).unwrap_or(1) as u16;
        match (predictor, compression) {
            (1, _) | (_, Compression::Jpeg | Compression::Ccitt(_)) => {}
            (2, _) if !float && bits >= 8 => {}
            (3, _) if float => {}
            _ => {
                return skip(format!(
                    "the TIFF image uses predictor {predictor} with {bits}-bit samples, which is not supported"
                ));
            }
        }
        let predictor = if matches!(compression, Compression::Jpeg | Compression::Ccitt(_)) {
            1
        } else {
            predictor
        };

        let tiled = ifd.entry(TILE_WIDTH).is_some();
        let (chunk_width, chunk_height, offsets_tag, counts_tag) = if tiled {
            let (Some(tw), Some(th)) = (ifd.int(TILE_WIDTH), ifd.int(TILE_LENGTH)) else {
                return skip("the tiled TIFF image has no tile size");
            };
            (tw, th, TILE_OFFSETS, TILE_BYTE_COUNTS)
        } else {
            let rows = ifd.int(ROWS_PER_STRIP).unwrap_or(u64::from(height));
            (
                u64::from(width),
                rows.min(u64::from(height)),
                STRIP_OFFSETS,
                STRIP_BYTE_COUNTS,
            )
        };
        if chunk_width == 0
            || chunk_height == 0
            || chunk_width > u64::from(super::MAX_INPUT_DIMENSION)
            || chunk_height > u64::from(super::MAX_INPUT_DIMENSION)
        {
            return skip("the TIFF image has an invalid strip or tile size");
        }
        let (chunk_width, chunk_height) = (chunk_width as u32, chunk_height as u32);
        let across = width.div_ceil(chunk_width) as usize;
        let down = height.div_ceil(chunk_height) as usize;
        let planes = if planar { samples } else { 1 };
        let Some(chunks) = across
            .checked_mul(down)
            .and_then(|chunks| chunks.checked_mul(planes))
        else {
            return skip("the TIFF image has too many strips or tiles");
        };

        let Some(offsets) = ifd.ints(offsets_tag) else {
            return skip("the TIFF image has no strip or tile offsets");
        };
        let counts = match ifd.ints(counts_tag) {
            Some(counts) => counts,
            None if compression == Compression::None && chunks == 1 => {
                let start = offsets.first().copied().unwrap_or(0);
                vec![(ifd.bytes.len() as u64).saturating_sub(start)]
            }
            None => return skip("the TIFF image has no strip or tile byte counts"),
        };
        if offsets.len() < chunks || counts.len() < chunks {
            return skip("the TIFF image has too few strips or tiles");
        }

        Ok(Layout {
            data: ifd.bytes,
            little: ifd.order.little,
            width,
            height,
            bits,
            samples,
            photometric,
            compression,
            predictor,
            planar,
            lsb_first: ifd.int(FILL_ORDER) == Some(2),
            alpha,
            color_map,
            jpeg_tables: ifd.raw(JPEG_TABLES),
            chunk_width,
            chunk_height,
            across,
            down,
            offsets,
            counts,
        })
    }

    /// Samples in each pixel of one chunk.
    fn chunk_samples(&self) -> usize {
        if self.planar { 1 } else { self.samples }
    }

    /// Bytes in one row of one chunk, before conversion.
    fn row_bytes(&self) -> usize {
        (self.chunk_width as usize * self.chunk_samples() * usize::from(self.bits)).div_ceil(8)
    }

    /// The compressed bytes of chunk `index`. Data that runs past the end
    /// of the file is cut at the end.
    fn chunk(&self, index: usize) -> &'a [u8] {
        let start = usize::try_from(self.offsets[index]).unwrap_or(usize::MAX);
        let len = usize::try_from(self.counts[index]).unwrap_or(usize::MAX);
        let end = start.saturating_add(len).min(self.data.len());
        self.data.get(start..end).unwrap_or(&[])
    }

    fn chunk_index(&self, plane: usize, band: usize, column: usize) -> usize {
        plane * self.across * self.down + band * self.across + column
    }
}

// Decoding.

/// Rows decoded from one JPEG chunk, and their width in samples.
struct JpegChunk {
    data: Vec<u8>,
    width: usize,
    height: usize,
    channels: usize,
}

fn decode_jpeg_chunk(
    layout: &Layout<'_>,
    data: &[u8],
    context: &Context,
    max_bytes: usize,
) -> Result<JpegChunk, Failure> {
    let stream = jpeg_stream(layout, data)?;
    let decoded = decode_jpeg(&stream, context, max_bytes)?;
    let channels = match decoded.color_space {
        ColorSpace::Gray => 1,
        _ => 3,
    };
    Ok(JpegChunk {
        data: decoded.color,
        width: decoded.width as usize,
        height: decoded.height as usize,
        channels,
    })
}

/// Builds a complete JPEG stream from the shared tables and the chunk.
fn jpeg_stream(layout: &Layout<'_>, data: &[u8]) -> Result<Vec<u8>, Failure> {
    let Some(body) = data.strip_prefix(&[0xFF, 0xD8]) else {
        return skip("the JPEG data in the TIFF image is invalid");
    };
    let mut stream = Vec::with_capacity(data.len() + 64);
    stream.extend_from_slice(&[0xFF, 0xD8]);
    // The JPEG data of an RGB TIFF image holds RGB samples, not YCbCr. An
    // Adobe marker with transform 0 tells the JPEG decoder so.
    if layout.photometric == Photometric::Rgb {
        stream.extend_from_slice(&[
            0xFF, 0xEE, 0x00, 0x0E, b'A', b'd', b'o', b'b', b'e', 0x00, 0x64, 0x00, 0x00, 0x00,
            0x00, 0x00,
        ]);
    }
    if let Some(tables) = layout.jpeg_tables
        && let Some(tables) = tables.strip_prefix(&[0xFF, 0xD8])
    {
        let tables = tables.strip_suffix(&[0xFF, 0xD9]).unwrap_or(tables);
        stream.extend_from_slice(tables);
    }
    stream.extend_from_slice(body);
    Ok(stream)
}

fn open_rows<'b>(layout: &Layout<'_>, data: &'b [u8]) -> Result<Rows<'b>, Failure> {
    let bytes = match layout.compression {
        Compression::None => ByteRows::Raw(data),
        Compression::Deflate => ByteRows::Deflate(Box::new(ZlibDecoder::new(data))),
        Compression::PackBits => ByteRows::PackBits(PackBits::new(data)),
        Compression::Lzw => ByteRows::Lzw(Box::new(Lzw::new(data)?)),
        Compression::Ccitt(scheme) => {
            return Ok(Rows::Ccitt(Box::new(ccitt::Decoder::new(
                data,
                scheme,
                layout.chunk_width,
            ))));
        }
        Compression::Jpeg => {
            return skip("the JPEG data in the TIFF image could not be read");
        }
    };
    Ok(Rows::Bytes(bytes))
}

/// Reverses the bit order of each byte, for FillOrder 2.
fn reverse_bits(data: &[u8]) -> Vec<u8> {
    data.iter().map(|byte| byte.reverse_bits()).collect()
}

fn decode_layout(
    layout: &Layout<'_>,
    context: &Context,
    max_bytes: usize,
    check: &dyn Fn(usize) -> Result<(), Failure>,
) -> Result<DecodedImage, Failure> {
    let (width, height) = (layout.width, layout.height);
    let jpeg = layout.compression == Compression::Jpeg;
    let invert_jpeg = jpeg && layout.photometric == Photometric::WhiteIsZero;
    let color = layout.photometric.output();
    let channels = if color == ColorSpace::Gray { 1 } else { 3 };
    let has_alpha = layout.alpha.is_some();

    // The work: every decompressed sample (JPEG data decodes to 8-bit
    // pixels), then the image at its full size, or the largest size that
    // the decoder scales it to.
    let pixels = (width as usize).saturating_mul(height as usize);
    let source = if jpeg {
        pixels.saturating_mul(channels)
    } else {
        let planes = if layout.planar { layout.samples } else { 1 };
        layout
            .row_bytes()
            .saturating_mul(layout.across)
            .saturating_mul(planes)
            .saturating_mul(height as usize)
    };
    let output = pixels
        .saturating_mul(channels + usize::from(has_alpha))
        .min(max_bytes);
    check(source.saturating_add(output))?;

    // One JPEG chunk that covers the image is the whole image: the JPEG
    // decoder scales it itself.
    if jpeg
        && layout.across * layout.down == 1
        && (layout.chunk_width, layout.chunk_height) == (width, height)
    {
        let stream = jpeg_stream(layout, layout.chunk(0))?;
        let mut decoded = decode_jpeg(&stream, context, max_bytes)?;
        if invert_jpeg {
            decoded.color.iter_mut().for_each(|v| *v = 255 - *v);
        }
        return Ok(decoded);
    }

    let (dst_w, dst_h) = target_dimensions(width, height, channels, has_alpha, max_bytes)?;
    let mut sink = RowScaler::new(width, height, dst_w, dst_h, channels, has_alpha);

    // The peak memory: the output, the row buffers, and one band of
    // decoded JPEG chunks.
    let w = width as usize;
    let planes = if layout.planar { layout.samples } else { 1 };
    let jpeg_band = if jpeg {
        (layout.chunk_width as usize * channels)
            .checked_mul(layout.chunk_height as usize)
            .and_then(|bytes| bytes.checked_mul(layout.across))
    } else {
        Some(0)
    };
    let row_buffers = w
        .checked_mul(layout.samples + channels + 1)
        .and_then(|bytes| bytes.checked_add(layout.row_bytes() * 2));
    // Each open strip or tile holds a decompressor: Deflate keeps its
    // window and buffers, LZW its table.
    let source_state = match layout.compression {
        Compression::Deflate => 96 << 10,
        Compression::Lzw => 16 << 10,
        _ => 64,
    };
    let sources = (layout.across * planes).checked_mul(source_state);
    let peak = [Some(sink.bytes()), jpeg_band, row_buffers, sources]
        .into_iter()
        .try_fold(0usize, |sum, part| sum.checked_add(part?));
    check_source_budget(peak, source_decode_budget(max_bytes))?;

    let mut samples = vec![0u8; w * layout.samples.max(channels)];
    let mut pixels = vec![0u8; w * channels];
    let mut alphas = vec![255u8; if has_alpha { w } else { 0 }];
    let mut raw = vec![0u8; layout.row_bytes()];
    let mut scratch = Vec::new();
    let reverse = layout.lsb_first && !jpeg;
    // Rows whose data ends early read as zero, as most readers show the
    // part of a damaged file that they can decode. When too many rows have
    // no data, the file is broken (or a small file that claims a large
    // image), and the decoder stops instead of drawing a blank image.
    let max_missing = height as usize / MISSING_ROWS_DIVISOR + MISSING_ROWS_SLACK;
    let mut missing = 0usize;

    for band in 0..layout.down {
        let y0 = band * layout.chunk_height as usize;
        let rows = (layout.chunk_height as usize).min(height as usize - y0);
        let mut owned: Vec<Vec<u8>> = Vec::new();
        if reverse {
            for plane in 0..planes {
                for column in 0..layout.across {
                    owned.push(reverse_bits(
                        layout.chunk(layout.chunk_index(plane, band, column)),
                    ));
                }
            }
        }
        // The row sources of the band: one for each column and plane.
        let mut sources: Vec<(usize, usize, Rows<'_>)> = Vec::new();
        for plane in 0..planes {
            for column in 0..layout.across {
                context.check_deadline()?;
                let index = layout.chunk_index(plane, band, column);
                let source = if jpeg {
                    let chunk = decode_jpeg_chunk(layout, layout.chunk(index), context, max_bytes)?;
                    let cw =
                        (layout.chunk_width as usize).min(w - column * layout.chunk_width as usize);
                    if chunk.width < cw || chunk.height < rows || chunk.channels != channels {
                        return skip(
                            "the JPEG data in the TIFF image does not match its strip or tile size",
                        );
                    }
                    Rows::Decoded {
                        row: chunk.width * chunk.channels,
                        data: chunk.data,
                        pos: 0,
                    }
                } else if reverse {
                    open_rows(layout, &owned[plane * layout.across + column])?
                } else {
                    open_rows(layout, layout.chunk(index))?
                };
                sources.push((plane, column, source));
            }
        }
        for row in 0..rows {
            if (y0 + row).is_multiple_of(DEADLINE_ROWS) {
                context.check_deadline()?;
            }
            let mut complete = true;
            for (plane, column, source) in &mut sources {
                let x0 = *column * layout.chunk_width as usize;
                let cw = (layout.chunk_width as usize).min(w - x0);
                if jpeg {
                    if let Rows::Decoded { row, .. } = source {
                        raw.resize(*row, 0);
                    }
                    complete &= source.read_row(&mut raw)?;
                    samples[x0 * channels..(x0 + cw) * channels]
                        .copy_from_slice(&raw[..cw * channels]);
                    continue;
                }
                complete &= source.read_row(&mut raw)?;
                undo_predictor(layout, &mut raw, &mut scratch);
                unpack(
                    layout,
                    &raw,
                    cw,
                    *plane,
                    &mut samples[x0 * layout.samples..],
                );
            }
            if jpeg {
                pixels.copy_from_slice(&samples[..w * channels]);
                if invert_jpeg {
                    pixels.iter_mut().for_each(|v| *v = 255 - *v);
                }
            } else {
                convert(layout, &samples, &mut pixels, &mut alphas);
            }
            sink.push_row(&pixels, has_alpha.then_some(&alphas[..]));
            if !complete {
                missing += 1;
                if missing > max_missing {
                    return skip("the TIFF image data ends early: many of its rows are missing");
                }
            }
        }
    }
    let (color_bytes, alpha) = sink.finish();
    Ok(DecodedImage {
        width: dst_w,
        height: dst_h,
        color_space: color,
        color: color_bytes,
        alpha,
    })
}

/// Reverses the predictor of one row of one chunk.
fn undo_predictor(layout: &Layout<'_>, raw: &mut [u8], scratch: &mut Vec<u8>) {
    let stride = layout.chunk_samples();
    let count = layout.chunk_width as usize * stride;
    match (layout.predictor, layout.bits) {
        (2, 8) => {
            for i in stride..count.min(raw.len()) {
                raw[i] = raw[i].wrapping_add(raw[i - stride]);
            }
        }
        (2, 16) => {
            let read = |raw: &[u8], i: usize| {
                let pair = [raw[2 * i], raw[2 * i + 1]];
                if layout.little {
                    u16::from_le_bytes(pair)
                } else {
                    u16::from_be_bytes(pair)
                }
            };
            for i in stride..count.min(raw.len() / 2) {
                let value = read(raw, i).wrapping_add(read(raw, i - stride));
                let pair = if layout.little {
                    value.to_le_bytes()
                } else {
                    value.to_be_bytes()
                };
                raw[2 * i..2 * i + 2].copy_from_slice(&pair);
            }
        }
        (3, 32) => {
            // The floating-point predictor: bytes are differenced across
            // the row, and each value's bytes are stored as planes from
            // the most significant byte.
            let len = (count * 4).min(raw.len());
            for i in stride..len {
                raw[i] = raw[i].wrapping_add(raw[i - stride]);
            }
            scratch.clear();
            scratch.extend_from_slice(&raw[..len]);
            for k in 0..count {
                for byte in 0..4 {
                    let Some(&value) = scratch.get(byte * count + k) else {
                        return;
                    };
                    let at = if layout.little { 3 - byte } else { byte };
                    raw[k * 4 + at] = value;
                }
            }
        }
        _ => {}
    }
}

/// Reads sample `index` of a row as an 8-bit value. Palette indexes keep
/// their value; other samples scale to 0-255.
fn sample(layout: &Layout<'_>, raw: &[u8], index: usize) -> u8 {
    match layout.bits {
        8 => raw.get(index).copied().unwrap_or(0),
        16 => {
            let at = index * 2;
            let Some(pair) = raw.get(at..at + 2) else {
                return 0;
            };
            if layout.little { pair[1] } else { pair[0] }
        }
        32 => {
            let at = index * 4;
            let Some(quad) = raw
                .get(at..at + 4)
                .and_then(|q| <[u8; 4]>::try_from(q).ok())
            else {
                return 0;
            };
            let value = if layout.little {
                f32::from_le_bytes(quad)
            } else {
                f32::from_be_bytes(quad)
            };
            if value.is_nan() {
                0
            } else {
                (value.clamp(0.0, 1.0) * 255.0).round() as u8
            }
        }
        bits => {
            let bits = usize::from(bits);
            let bit = index * bits;
            let byte = raw.get(bit / 8).copied().unwrap_or(0);
            let mask = (1u8 << bits) - 1;
            let value = (byte >> (8 - bits - bit % 8)) & mask;
            if layout.photometric == Photometric::Palette {
                value
            } else {
                (u16::from(value) * 255 / u16::from(mask)) as u8
            }
        }
    }
}

/// Unpacks one row of one chunk, `count` pixels wide, into 8-bit samples.
fn unpack(layout: &Layout<'_>, raw: &[u8], count: usize, plane: usize, out: &mut [u8]) {
    let samples = layout.samples;
    if layout.planar {
        for x in 0..count {
            out[x * samples + plane] = sample(layout, raw, x);
        }
    } else {
        for (i, slot) in out[..count * samples].iter_mut().enumerate() {
            *slot = sample(layout, raw, i);
        }
    }
}

/// Converts one row of 8-bit samples to grey or RGB values and alpha.
fn convert(layout: &Layout<'_>, samples: &[u8], pixels: &mut [u8], alphas: &mut [u8]) {
    let spp = layout.samples;
    let base = layout.photometric.color_samples();
    let channels = if layout.photometric.output() == ColorSpace::Gray {
        1
    } else {
        3
    };
    // The red, green and blue tables each fill a third of the color map. A
    // map can be longer than the 2^bits entries it needs: tifffile writes
    // 256 entries for 4-bit images, and Pillow reads the thirds as well.
    let map_len = layout.color_map.as_ref().map_or(0, |map| map.len() / 3);
    for (x, pixel) in pixels.chunks_exact_mut(channels).enumerate() {
        let s = &samples[x * spp..(x + 1) * spp];
        match layout.photometric {
            Photometric::WhiteIsZero => pixel[0] = 255 - s[0],
            Photometric::BlackIsZero => pixel[0] = s[0],
            Photometric::Rgb | Photometric::YCbCr => pixel.copy_from_slice(&s[..3]),
            Photometric::Palette => {
                let index = usize::from(s[0]);
                let map = layout.color_map.as_deref().unwrap_or(&[]);
                for (c, slot) in pixel.iter_mut().enumerate() {
                    *slot = (map.get(c * map_len + index).copied().unwrap_or(0) >> 8) as u8;
                }
            }
            Photometric::Cmyk => {
                let k = 255 - u16::from(s[3]);
                for (c, slot) in pixel.iter_mut().enumerate() {
                    *slot = ((255 - u16::from(s[c])) * k / 255) as u8;
                }
            }
        }
        if let Some(alpha) = layout.alpha {
            let a = s[base];
            alphas[x] = a;
            if alpha == Alpha::Premultiplied {
                for slot in pixel.iter_mut() {
                    *slot = if a == 0 {
                        0
                    } else {
                        (u16::from(*slot) * 255 / u16::from(a)).min(255) as u8
                    };
                }
            }
        }
    }
}
