//! Pure-Rust image decoders for CMYK/oversized JPEG, GIF, WebP, and TIFF.

mod gif;
mod jpeg;
mod scale;
mod tiff;
mod webp;
mod webp_vp8;
mod webp_vp8_tables;
mod webp_vp8l;

use super::image::{ColorSpace, Failure, MAX_IMAGE_BYTES, skip};

pub(super) use gif::{decode_gif, is_gif};
pub(super) use jpeg::decode_jpeg;
pub(super) use scale::target_dimensions;
pub(super) use tiff::{decode_tiff, is_bigtiff, is_tiff};
pub(super) use webp::{decode_webp, is_webp};

pub(super) const MAX_INPUT_DIMENSION: u32 = 32_768;
pub(super) const MAX_INPUT_PIXELS: usize = 256_000_000;
/// Hard ceiling on peak working source-buffer memory during a single decode
/// (GIF, lossless WebP, lossy WebP, JPEG, or TIFF) before any allocation
/// happens. It is twice [`MAX_IMAGE_BYTES`]: a full-size source buffer and
/// its scaled output, or the coefficients of a large CMYK JPEG.
pub(super) const MAX_SOURCE_DECODE_BYTES: usize = 2 * MAX_IMAGE_BYTES;

pub(super) struct DecodedImage {
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) color_space: ColorSpace,
    pub(super) color: Vec<u8>,
    pub(super) alpha: Option<Vec<u8>>,
}

pub(super) fn check_input_dimensions(width: u32, height: u32) -> Result<(), Failure> {
    if width == 0 || height == 0 {
        return skip("the image has no pixels");
    }
    if width > MAX_INPUT_DIMENSION || height > MAX_INPUT_DIMENSION {
        return skip(format!(
            "the image is {width} x {height} pixels, and the limit is {MAX_INPUT_DIMENSION} pixels for each side"
        ));
    }
    let pixels = (width as usize).checked_mul(height as usize);
    if pixels.is_none_or(|p| p > MAX_INPUT_PIXELS) {
        return skip(format!(
            "the image is {width} x {height} pixels, exceeding the {MAX_INPUT_PIXELS}-pixel input limit"
        ));
    }
    Ok(())
}

/// Returns the peak working-memory cap for one source decode, bounded by both
/// the caller's remaining image budget and [`MAX_SOURCE_DECODE_BYTES`].
pub(super) fn source_decode_budget(max_bytes: usize) -> usize {
    max_bytes
        .min(MAX_IMAGE_BYTES)
        .saturating_mul(2)
        .min(MAX_SOURCE_DECODE_BYTES)
}

/// Checks that a planned allocation total fits within `max_peak` before
/// allocating any pixel or coefficient buffers.
pub(super) fn check_source_budget(
    needed_bytes: Option<usize>,
    max_peak: usize,
) -> Result<(), Failure> {
    if needed_bytes.is_none_or(|bytes| bytes > max_peak) {
        return skip(format!(
            "the image exceeds the {max_peak}-byte decode working memory limit"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use scale::downscale_buffers;
    use weavon_core::Context;

    fn build_minimal_jpeg(
        sof_marker: u8,
        width: u16,
        height: u16,
        comps: u8,
        adobe_transform: Option<u8>,
        dc_symbol: u8,
        scan_bits: &[u8],
    ) -> Vec<u8> {
        let mut out = vec![0xFF, 0xD8];
        if let Some(transform) = adobe_transform {
            out.extend_from_slice(&[
                0xFF, 0xEE, 0x00, 0x0E, b'A', b'd', b'o', b'b', b'e', 0x00, 0x64, 0x00, 0x00, 0x00,
                0x00, transform,
            ]);
        }
        // DQT table 0 (all 1s).
        out.extend_from_slice(&[0xFF, 0xDB, 0x00, 0x43, 0x00]);
        out.extend_from_slice(&[1u8; 64]);
        // SOF0 or SOF2.
        let sof_len = 8u16 + u16::from(comps) * 3;
        out.extend_from_slice(&[0xFF, sof_marker]);
        out.extend_from_slice(&sof_len.to_be_bytes());
        out.push(8);
        out.extend_from_slice(&height.to_be_bytes());
        out.extend_from_slice(&width.to_be_bytes());
        out.push(comps);
        for id in 1..=comps {
            out.extend_from_slice(&[id, 0x11, 0x00]);
        }
        // DHT DC table 0: 1-bit code 0 -> dc_symbol.
        out.extend_from_slice(&[
            0xFF, 0xC4, 0x00, 0x14, 0x00, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, dc_symbol,
        ]);
        // DHT AC table 0: 1-bit code 0 -> 0x00 (EOB).
        out.extend_from_slice(&[
            0xFF, 0xC4, 0x00, 0x14, 0x10, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x00,
        ]);
        // SOS header.
        let sos_len = 6u16 + u16::from(comps) * 2;
        out.extend_from_slice(&[0xFF, 0xDA]);
        out.extend_from_slice(&sos_len.to_be_bytes());
        out.push(comps);
        for id in 1..=comps {
            out.extend_from_slice(&[id, 0x00]);
        }
        let (ss, se) = if sof_marker == 0xC2 { (0, 0) } else { (0, 63) };
        out.extend_from_slice(&[ss, se, 0x00]);
        out.extend_from_slice(scan_bits);
        out.extend_from_slice(&[0xFF, 0xD9]);
        out
    }

    fn build_webp_container(fourcc: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        let padded = payload.len() + (payload.len() & 1);
        out.extend_from_slice(&((12 + padded) as u32).to_le_bytes());
        out.extend_from_slice(b"WEBP");
        out.extend_from_slice(fourcc);
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(payload);
        if payload.len() & 1 == 1 {
            out.push(0);
        }
        out
    }

    #[test]
    fn rejects_huge_gif_webp_and_jpeg_headers_before_allocating() {
        let ctx = Context::pure();
        let cap = MAX_IMAGE_BYTES;

        // 1. 16000x16000 GIF header (would need ~1 GB canvas).
        let mut huge_gif = Vec::new();
        huge_gif.extend_from_slice(b"GIF89a");
        huge_gif.extend_from_slice(&16000u16.to_le_bytes());
        huge_gif.extend_from_slice(&16000u16.to_le_bytes());
        huge_gif.extend_from_slice(&[0x80, 0, 0, 0, 0, 0, 255, 255, 255, 0x3B]);
        assert!(decode_gif(&huge_gif, &ctx, cap).is_err());

        // 2. 16000x16000 lossless WebP VP8L header (would need ~2 GB).
        let w_m1: u32 = 16000 - 1;
        let h_m1: u32 = 16000 - 1;
        let hdr = w_m1 | (h_m1 << 14);
        let mut vp8l = vec![0x2F];
        vp8l.extend_from_slice(&hdr.to_le_bytes());
        let huge_vp8l = build_webp_container(b"VP8L", &vp8l);
        assert!(decode_webp(&huge_vp8l, &ctx, cap).is_err());

        // 3. 16000x16000 lossy WebP VP8 keyframe header (would need ~1.1 GB).
        let mut vp8 = vec![0x00, 0x00, 0x00, 0x9D, 0x01, 0x2A];
        vp8.extend_from_slice(&16000u16.to_le_bytes());
        vp8.extend_from_slice(&16000u16.to_le_bytes());
        let huge_vp8 = build_webp_container(b"VP8 ", &vp8);
        assert!(decode_webp(&huge_vp8, &ctx, cap).is_err());

        // 4. 16000x16000 JPEG SOF0 header (would need >1 GB of coefficients + planes + RGB).
        let huge_jpeg = build_minimal_jpeg(0xC0, 16000, 16000, 3, None, 0x00, &[0x00]);
        assert!(decode_jpeg(&huge_jpeg, &ctx, cap).is_err());
    }

    #[test]
    fn jpeg_rejects_out_of_range_huffman_shift_counts_without_panicking() {
        let ctx = Context::pure();
        for sof in [0xC0u8, 0xC2u8] {
            for bad_sym in [16u8, 32u8, 0xFFu8] {
                let jpg = build_minimal_jpeg(sof, 8, 8, 1, None, bad_sym, &[0x00, 0x00]);
                assert!(
                    decode_jpeg(&jpg, &ctx, MAX_IMAGE_BYTES).is_err(),
                    "SOF 0x{sof:02X} with DC symbol {bad_sym} must error cleanly"
                );
            }
        }
    }

    #[test]
    fn vp8l_rejects_distance_symbol_ge_40_without_shift_panic() {
        let ctx = Context::pure();
        // Build a 2x1 VP8L bitstream whose distance tree is a simple 1-symbol tree with symbol 255
        // (>= 40 alphabet size).
        struct BitWriter {
            buf: u64,
            bits: u32,
            out: Vec<u8>,
        }
        impl BitWriter {
            fn write(&mut self, val: u32, n: u32) {
                self.buf |= u64::from(val) << self.bits;
                self.bits += n;
                while self.bits >= 8 {
                    self.out.push((self.buf & 0xFF) as u8);
                    self.buf >>= 8;
                    self.bits -= 8;
                }
            }
            fn finish(mut self) -> Vec<u8> {
                if self.bits > 0 {
                    self.out.push((self.buf & 0xFF) as u8);
                }
                self.out
            }
        }
        let mut bw = BitWriter {
            buf: 0,
            bits: 0,
            out: vec![0x2F],
        };
        bw.write(1, 14); // width = 2
        bw.write(0, 14); // height = 1
        bw.write(0, 1); // alpha_used = 0
        bw.write(0, 3); // version = 0
        bw.write(0, 1); // no transforms
        bw.write(0, 1); // no color cache
        bw.write(0, 1); // no meta huffman
        // Green tree: simple, 2 symbols: 0 (literal) and 256 (length prefix) — wait, simple 8-bit
        // only encodes 0..255; use simple 1-symbol = 0 for g, r, b, a, and simple 1-symbol = 255 for d!
        for sym in [0u32, 0, 0, 0, 255] {
            bw.write(1, 1); // is_simple = 1
            bw.write(0, 1); // num_symbols - 1 = 0 (1 symbol)
            bw.write(1, 1); // is_first_8bits = 1
            bw.write(sym, 8);
        }
        let webp = build_webp_container(b"VP8L", &bw.finish());
        assert!(
            decode_webp(&webp, &ctx, MAX_IMAGE_BYTES).is_err(),
            "VP8L distance tree with symbol 255 (>= 40) must fail cleanly without shift panic"
        );
    }

    #[test]
    fn vp8_lossy_high_quantizer_widens_to_i32_without_overflow_panic() {
        let ctx = Context::pure();
        // Build a minimal 16x16 VP8 keyframe whose bool header reads y_ac_qi = 127 (all 1s)
        // so VP8_AC_QLOOKUP[127] * 155 = 1328 * 155 = 205_840 > i16::MAX.
        // We supply a partition 0 filled with 0xFF bytes so read_lit(7) yields 127 and
        // read_flag() yields true for deltas, exercising line q_y2ac cleanly.
        let part0 = vec![0xFFu8; 64];
        let tag = ((part0.len() as u32) << 5) | (1 << 4);
        let mut vp8 = vec![
            (tag & 0xFF) as u8,
            ((tag >> 8) & 0xFF) as u8,
            ((tag >> 16) & 0xFF) as u8,
            0x9D,
            0x01,
            0x2A,
        ];
        vp8.extend_from_slice(&16u16.to_le_bytes());
        vp8.extend_from_slice(&16u16.to_le_bytes());
        vp8.extend_from_slice(&part0);
        // Token partition table: all-0xFF header reads log2_parts = 3 (8 partitions),
        // so provide 7 x 3-byte partition lengths (4 bytes each) plus payload bytes.
        for _ in 0..7 {
            vp8.extend_from_slice(&[4, 0, 0]);
        }
        vp8.extend_from_slice(&[0u8; 64]);
        let webp = build_webp_container(b"VP8 ", &vp8);
        let decoded = decode_webp(&webp, &ctx, MAX_IMAGE_BYTES)
            .ok()
            .expect("high-quantizer VP8 frame must decode without i16 overflow panic");
        assert_eq!((decoded.width, decoded.height), (16, 16));
    }

    #[test]
    fn adobe_ycck_inverts_cmy_channels_before_k_scaling() {
        let ctx = Context::pure();
        // Encode a 4-component 8x8 Adobe YCCK (APP14 transform = 2) JPEG where every pixel has
        // Y=0, Cb=128, Cr=128, K=255 (which encodes pure white: C_ink=0, M_ink=0, Y_ink=0, K_inv=255).
        // With 8x8 DCT + DC shift (+128):
        //   Y=0   -> DC coeff = -1024 (category 11, diff = -1024 -> bits = 0b011_1111_1111 = 1023)
        //   Cb=128 -> DC coeff = 0
        //   Cr=128 -> DC coeff = 0
        //   K=255 -> DC coeff = +1016 (category 10, diff = +1016 -> bits = 0b11_1111_1000)
        // Even simpler: use DC=0 for all 4 channels -> Y=128, Cb=128, Cr=128, K=128!
        //   ycbcr_to_rgb(128, 128, 128) = (128, 128, 128) -> inverted = (127, 127, 127).
        // Better yet: test a non-symmetric case! Set Y=0, Cb=128, Cr=128, K=255 using a tiny bitstream.
        let mut out = vec![0xFF, 0xD8];
        // APP14 Adobe transform = 2 (YCCK).
        out.extend_from_slice(&[
            0xFF, 0xEE, 0x00, 0x0E, b'A', b'd', b'o', b'b', b'e', 0x00, 0x64, 0x00, 0x00, 0x00,
            0x00, 0x02,
        ]);
        // DQT table 0: all 1s.
        out.extend_from_slice(&[0xFF, 0xDB, 0x00, 0x43, 0x00]);
        out.extend_from_slice(&[1u8; 64]);
        // SOF0: 8x8, 4 components.
        out.extend_from_slice(&[
            0xFF, 0xC0, 0x00, 0x14, 0x08, 0x00, 0x08, 0x00, 0x08, 0x04, 0x01, 0x11, 0x00, 0x02,
            0x11, 0x00, 0x03, 0x11, 0x00, 0x04, 0x11, 0x00,
        ]);
        // DHT DC table 0: 1-bit `0` -> cat 0, 2-bit `10` -> cat 10, 3-bit `110` -> cat 11.
        out.extend_from_slice(&[
            0xFF, 0xC4, 0x00, 0x16, 0x00, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 10, 11,
        ]);
        // DHT AC table 0: 1-bit `0` -> EOB (0x00).
        out.extend_from_slice(&[
            0xFF, 0xC4, 0x00, 0x14, 0x10, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x00,
        ]);
        // SOS: 4 components.
        out.extend_from_slice(&[
            0xFF, 0xDA, 0x00, 0x0E, 0x04, 0x01, 0x00, 0x02, 0x00, 0x03, 0x00, 0x04, 0x00, 0x00,
            0x3F, 0x00,
        ]);
        // Pack MSB-first bits for the 4 blocks (with 0xFF byte stuffing):
        // Block 1 (Y=0 -> DC=-1024): cat 11 (`110`), value 1023 (`01111111111`), EOB (`0`)
        // Block 2 (Cb=128 -> DC=0): cat 0 (`0`), EOB (`0`)
        // Block 3 (Cr=128 -> DC=0): cat 0 (`0`), EOB (`0`)
        // Block 4 (K=255 -> DC=+1016): cat 10 (`10`), value 1016 (`1111111000`), EOB (`0`)
        let bit_str = "11001111111111000001011111110000";
        let mut cur = 0u8;
        let mut nbits = 0u8;
        for ch in bit_str.bytes() {
            cur = (cur << 1) | u8::from(ch == b'1');
            nbits += 1;
            if nbits == 8 {
                out.push(cur);
                if cur == 0xFF {
                    out.push(0x00);
                }
                cur = 0;
                nbits = 0;
            }
        }
        if nbits > 0 {
            cur <<= 8 - nbits;
            out.push(cur);
            if cur == 0xFF {
                out.push(0x00);
            }
        }
        out.extend_from_slice(&[0xFF, 0xD9]);

        let decoded = decode_jpeg(&out, &ctx, MAX_IMAGE_BYTES)
            .ok()
            .expect("valid Adobe YCCK JPEG");
        assert_eq!((decoded.width, decoded.height), (8, 8));
        // Pure white (Y=0, Cb=128, Cr=128, K=255) must decode to ~(255, 255, 255), NOT (0, 0, 0)!
        let (r, g, b) = (decoded.color[0], decoded.color[1], decoded.color[2]);
        assert!(
            r >= 250 && g >= 250 && b >= 250,
            "Adobe YCCK white decoded as ({r}, {g}, {b}) instead of ~(255, 255, 255)"
        );
    }

    #[test]
    fn downscale_premultiplies_rgb_by_alpha_to_prevent_transparent_edge_tinting() {
        // 2x1 RGBA image: left pixel is opaque red (255, 0, 0, 255),
        // right pixel is fully transparent black (0, 0, 0, 0).
        let color = vec![255, 0, 0, 0, 0, 0];
        let alpha = Some(vec![255, 0]);
        let (out_c, out_a) = downscale_buffers(2, 1, 3, color, alpha, 1, 1);
        assert_eq!(
            out_c,
            vec![255, 0, 0],
            "transparent black must not darken red"
        );
        assert_eq!(out_a, Some(vec![128]));
    }

    #[test]
    fn gif_subrect_opaque_first_frame_leaves_uncovered_canvas_transparent() {
        let ctx = Context::pure();
        // 2x2 logical screen, GCT with index 0 = black, index 1 = red (255, 0, 0).
        // No GCE transparency! First frame covers only (left=1, top=1, w=1, h=1) with index 1.
        let mut gif = Vec::new();
        gif.extend_from_slice(b"GIF89a");
        gif.extend_from_slice(&2u16.to_le_bytes()); // screen w = 2
        gif.extend_from_slice(&2u16.to_le_bytes()); // screen h = 2
        gif.extend_from_slice(&[0x80, 0, 0]); // GCT of 2 entries
        gif.extend_from_slice(&[0, 0, 0, 255, 0, 0]); // entry 0 = black, entry 1 = red
        // Image descriptor: left=1, top=1, w=1, h=1, no LCT, not interlaced.
        gif.push(0x2C);
        gif.extend_from_slice(&1u16.to_le_bytes());
        gif.extend_from_slice(&1u16.to_le_bytes());
        gif.extend_from_slice(&1u16.to_le_bytes());
        gif.extend_from_slice(&1u16.to_le_bytes());
        gif.push(0x00);
        // LZW min_code_size = 2; codes (3-bit): clear(4), pixel(1), eoi(5)
        // Bits LSB-first: 100 | 001 | 101 => 0b1_0100_1100 = [0x4C, 0x01].
        gif.extend_from_slice(&[2, 2, 0x4C, 0x01, 0x00, 0x3B]);

        let decoded = decode_gif(&gif, &ctx, MAX_IMAGE_BYTES)
            .ok()
            .expect("sub-rect GIF must decode");
        assert_eq!((decoded.width, decoded.height), (2, 2));
        let alpha = decoded
            .alpha
            .expect("uncovered canvas outside sub-rectangle must be transparent");
        assert_eq!(alpha, vec![0, 0, 0, 255]);
        assert_eq!(&decoded.color[9..12], &[255, 0, 0]);
    }

    #[test]
    fn vp8l_subtract_green_wraps_channels_without_debug_overflow() {
        // Every channel at 0xFF overflows unchecked u32 addition (*px + g) in debug builds.
        assert_eq!(webp_vp8l::add_green(0xFFFF_FFFF), 0xFFFE_FFFE);
        assert_eq!(webp_vp8l::add_green(0xFF80_8080), 0xFF00_8000);

        let ctx = Context::pure();
        struct BitWriter {
            buf: u64,
            bits: u32,
            out: Vec<u8>,
        }
        impl BitWriter {
            fn write(&mut self, val: u32, n: u32) {
                self.buf |= u64::from(val) << self.bits;
                self.bits += n;
                while self.bits >= 8 {
                    self.out.push((self.buf & 0xFF) as u8);
                    self.buf >>= 8;
                    self.bits -= 8;
                }
            }
            fn finish(mut self) -> Vec<u8> {
                if self.bits > 0 {
                    self.out.push((self.buf & 0xFF) as u8);
                }
                self.out
            }
        }
        let mut bw = BitWriter {
            buf: 0,
            bits: 0,
            out: vec![0x2F],
        };
        bw.write(0, 14); // width = 1
        bw.write(0, 14); // height = 1
        bw.write(1, 1); // alpha_used = 1
        bw.write(0, 3); // version = 0
        bw.write(1, 1); // has_transform = 1
        bw.write(2, 2); // SubtractGreen transform
        bw.write(0, 1); // no more transforms
        bw.write(0, 1); // no color cache
        bw.write(0, 1); // no meta huffman
        // Five simple 1-symbol Huffman trees with g=255, r=255, b=255, a=255, dist=0.
        for sym in [255u32, 255, 255, 255, 0] {
            bw.write(1, 1); // is_simple = 1
            bw.write(0, 1); // 1 symbol
            bw.write(1, 1); // 8-bit symbol
            bw.write(sym, 8);
        }
        let webp = build_webp_container(b"VP8L", &bw.finish());
        let decoded = decode_webp(&webp, &ctx, MAX_IMAGE_BYTES)
            .ok()
            .expect("VP8L subtract-green wrap-around must decode cleanly");
        assert_eq!((decoded.width, decoded.height), (1, 1));
        assert_eq!(decoded.color, vec![254, 255, 254]);
    }

    #[test]
    fn gif_peak_memory_budget_accounts_for_downscale_and_lzw_payload() {
        let ctx = Context::pure();

        // 1. Canvas alone fits within the 256 MiB peak cap, and canvas + frame indices fit too,
        // but canvas + concurrent downscale output buffer exceeds 256 MiB.
        // A 7000 x 7000 transparent frame needs a 187 MiB canvas plus a 128 MiB downscale buffer.
        let mut downscale_gif = Vec::new();
        downscale_gif.extend_from_slice(b"GIF89a");
        downscale_gif.extend_from_slice(&7000u16.to_le_bytes());
        downscale_gif.extend_from_slice(&7000u16.to_le_bytes());
        downscale_gif.extend_from_slice(&[0x80, 0, 0, 0, 0, 0, 255, 0, 0]);
        // Graphics Control Extension with transparency flag enabled.
        downscale_gif.extend_from_slice(&[0x21, 0xF9, 0x04, 0x01, 0, 0, 0, 0x00]);
        // Frame covering the full 7000x7000 screen.
        downscale_gif.push(0x2C);
        downscale_gif.extend_from_slice(&0u16.to_le_bytes());
        downscale_gif.extend_from_slice(&0u16.to_le_bytes());
        downscale_gif.extend_from_slice(&7000u16.to_le_bytes());
        downscale_gif.extend_from_slice(&7000u16.to_le_bytes());
        downscale_gif.push(0x00);
        downscale_gif.extend_from_slice(&[2, 2, 0x4C, 0x01, 0x00, 0x3B]);
        let refused = decode_gif(&downscale_gif, &ctx, MAX_IMAGE_BYTES)
            .err()
            .and_then(|failure| failure.skip_reason().map(str::to_owned));
        assert!(
            refused
                .as_deref()
                .is_some_and(|reason| reason.contains("decode working memory limit")),
            "GIF exceeding 256 MiB when including concurrent downscale buffer must be rejected: {refused:?}"
        );

        // 2. Tiny 2x2 canvas with copied LZW sub-block payload exceeding max_peak (2 * max_bytes).
        let mut lzw_heavy_gif = Vec::new();
        lzw_heavy_gif.extend_from_slice(b"GIF89a");
        lzw_heavy_gif.extend_from_slice(&2u16.to_le_bytes());
        lzw_heavy_gif.extend_from_slice(&2u16.to_le_bytes());
        lzw_heavy_gif.extend_from_slice(&[0x80, 0, 0, 0, 0, 0, 255, 0, 0]);
        lzw_heavy_gif.push(0x2C);
        lzw_heavy_gif.extend_from_slice(&0u16.to_le_bytes());
        lzw_heavy_gif.extend_from_slice(&0u16.to_le_bytes());
        lzw_heavy_gif.extend_from_slice(&2u16.to_le_bytes());
        lzw_heavy_gif.extend_from_slice(&2u16.to_le_bytes());
        lzw_heavy_gif.push(0x00);
        lzw_heavy_gif.push(2); // min_code_size
        // Append 10 sub-blocks of 200 bytes each (2000 bytes total) against max_bytes = 512 (peak 1024).
        for _ in 0..10 {
            lzw_heavy_gif.push(200);
            lzw_heavy_gif.extend_from_slice(&[0u8; 200]);
        }
        lzw_heavy_gif.extend_from_slice(&[0x00, 0x3B]);
        assert!(
            decode_gif(&lzw_heavy_gif, &ctx, 512).is_err(),
            "GIF whose copied compressed LZW payload exceeds decode budget must be rejected"
        );
    }
}
