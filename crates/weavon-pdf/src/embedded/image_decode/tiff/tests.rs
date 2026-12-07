//! Tests of the TIFF decoder.

use std::path::Path;

use std::io::Read as _;

use flate2::read::ZlibDecoder;
use weavon_core::Context;

use super::super::super::image::ColorSpace;
use super::{Ifd, Layout, decode_tiff};

/// Decodes each `.tif` file in `dir` and compares it with the pixels in
/// its `.ref.z` file, from an independent decoder (libtiff). The file is
/// zlib data: `width height channels has_alpha`, a newline, the colour
/// samples, then the alpha samples. Returns the failures and the files
/// that the decoder skipped.
fn compare_dir(dir: &Path) -> (Vec<String>, Vec<String>) {
    let ctx = Context::pure();
    let mut paths: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| path.extension().is_some_and(|ext| ext == "tif"))
        .collect();
    paths.sort();
    assert!(!paths.is_empty(), "no TIFF files in {}", dir.display());
    let (mut failures, mut skipped) = (Vec::new(), Vec::new());
    for path in paths {
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        let bytes = std::fs::read(&path).unwrap();
        let decoded = match decode_tiff(&bytes, &ctx, 32 << 20, &|_| Ok(())) {
            Ok((decoded, _, _)) => decoded,
            Err(err) => {
                skipped.push(format!(
                    "{name}: {}",
                    err.skip_reason().unwrap_or("stopped")
                ));
                continue;
            }
        };
        let Ok(compressed) = std::fs::read(path.with_extension("ref.z")) else {
            failures.push(format!("{name}: no reference"));
            continue;
        };
        let mut reference = Vec::new();
        ZlibDecoder::new(&compressed[..])
            .read_to_end(&mut reference)
            .unwrap();
        let newline = reference.iter().position(|&b| b == b'\n').unwrap();
        let header = String::from_utf8_lossy(&reference[..newline]).into_owned();
        let nums: Vec<usize> = header.split(' ').map(|n| n.parse().unwrap()).collect();
        let (w, h, ch, has_alpha) = (nums[0], nums[1], nums[2], nums[3] == 1);
        let (color, alpha) = reference[newline + 1..].split_at(w * h * ch);
        let channels = if decoded.color_space == ColorSpace::Gray {
            1
        } else {
            3
        };
        if (decoded.width as usize, decoded.height as usize) != (w, h) {
            failures.push(format!(
                "{name}: size {}x{}, expected {w}x{h}",
                decoded.width, decoded.height
            ));
            continue;
        }
        if channels != ch {
            failures.push(format!("{name}: {channels} channels, expected {ch}"));
            continue;
        }
        // Two JPEG decoders round and upsample chroma differently, and the reference
        // rounds float halves to even.
        let tolerance = if name.contains("jpeg") {
            6
        } else if name.contains("float") {
            1
        } else {
            0
        };
        let max_diff = color
            .iter()
            .zip(&decoded.color)
            .map(|(a, b)| a.abs_diff(*b))
            .max()
            .unwrap_or(0);
        let alpha_ok = match &decoded.alpha {
            Some(decoded) => has_alpha && decoded.as_slice() == alpha,
            None => !has_alpha || alpha.iter().all(|&a| a == 255),
        };
        if max_diff > tolerance || !alpha_ok {
            failures.push(format!(
                "{name}: colour differs by up to {max_diff}, alpha matches: {alpha_ok}"
            ));
        }
    }
    (failures, skipped)
}

#[test]
fn fixtures_match_libtiff() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/tiff");
    let (failures, skipped) = compare_dir(&dir);
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    assert!(skipped.is_empty(), "{}", skipped.join("\n"));
}

/// Builds a little-endian TIFF file from directory entries
/// `(tag, type, count, value)` and the bytes after the directory.
fn build(entries: &[(u16, u16, u32, u32)], tail: &[u8]) -> Vec<u8> {
    let mut file = b"II*\x00\x08\x00\x00\x00".to_vec();
    file.extend((entries.len() as u16).to_le_bytes());
    for &(tag, kind, count, value) in entries {
        file.extend(tag.to_le_bytes());
        file.extend(kind.to_le_bytes());
        file.extend(count.to_le_bytes());
        file.extend(value.to_le_bytes());
    }
    file.extend([0; 4]);
    file.extend(tail);
    file
}

fn reason(bytes: &[u8]) -> String {
    match decode_tiff(bytes, &Context::pure(), 32 << 20, &|_| Ok(())) {
        Ok(_) => "decoded".to_owned(),
        Err(err) => err.skip_reason().unwrap_or("stopped").to_owned(),
    }
}

#[test]
fn rejects_broken_headers() {
    assert!(reason(b"II*\x00").contains("truncated"));
    assert!(reason(b"II*\x00\xFF\xFF\x00\x00").contains("outside the file"));
    assert!(reason(b"MM\x00+\x00\x08\x00\x00").contains("BigTIFF"));
    assert!(reason(&build(&[], &[])).contains("no width or height"));
    // Too large, no strips, and a strip count that overflows the file.
    let size = |w, h| [(256, 4, 1, w), (257, 4, 1, h)];
    assert!(reason(&build(&size(40_000, 10), &[])).contains("40000 x 10"));
    assert!(reason(&build(&size(4, 4), &[])).contains("no strip or tile offsets"));
    let huge_count = [(256, 4, 1, 4), (257, 4, 1, 4), (273, 4, u32::MAX, 8)];
    assert!(reason(&build(&huge_count, &[])).contains("no strip or tile offsets"));
    let zero_rows = [
        (256, 4, 1, 4),
        (257, 4, 1, 4),
        (273, 4, 1, 8),
        (278, 4, 1, 0),
    ];
    assert!(reason(&build(&zero_rows, &[])).contains("invalid strip or tile size"));
    let palette = [
        (256, 4, 1, 1),
        (257, 4, 1, 1),
        (262, 3, 1, 3),
        (273, 4, 1, 8),
    ];
    assert!(reason(&build(&palette, &[])).contains("color map"));
    let ycbcr = [
        (256, 4, 1, 1),
        (257, 4, 1, 1),
        (262, 3, 1, 6),
        (277, 3, 1, 3),
    ];
    assert!(reason(&build(&ycbcr, &[])).contains("YCbCr"));
    let old_jpeg = [(256, 4, 1, 1), (257, 4, 1, 1), (259, 3, 1, 6)];
    assert!(reason(&build(&old_jpeg, &[])).contains("old-style JPEG"));
}

#[test]
fn short_or_missing_strip_data_reads_as_zero() {
    // An 8 x 2 grey image whose strip starts past the end of the file,
    // and one whose LZW data is garbage: both decode without panic.
    let entries = [
        (256, 4, 1, 8),
        (257, 4, 1, 2),
        (258, 3, 1, 8),
        (262, 3, 1, 1),
        (273, 4, 1, 10_000),
        (279, 4, 1, 16),
    ];
    assert_eq!(reason(&build(&entries, &[])), "decoded");
    let mut lzw = entries.to_vec();
    lzw.push((259, 3, 1, 5));
    lzw[4].3 = 8 + 2 + 7 * 12 + 4;
    assert_eq!(reason(&build(&lzw, &[0xFF; 16])), "decoded");
}

#[test]
fn mostly_missing_strip_data_stops_the_decoder() {
    // A 64 x 200 grey image in 8-row strips. The strips whose offset is past
    // the end of the file have no data.
    let image = |strips_with_data: u32| {
        let strips = 25u32;
        let ifd_len = 2 + 9 * 12 + 4;
        let offsets_at = 8 + ifd_len;
        let counts_at = offsets_at + strips * 4;
        let data_at = counts_at + strips * 4;
        let entries = [
            (256, 4, 1, 64),
            (257, 4, 1, 200),
            (258, 3, 1, 8),
            (259, 3, 1, 1),
            (262, 3, 1, 1),
            (273, 4, strips, offsets_at),
            (277, 3, 1, 1),
            (278, 4, 1, 8),
            (279, 4, strips, counts_at),
        ];
        let mut tail = Vec::new();
        for strip in 0..strips {
            let offset = if strip < strips_with_data {
                data_at + strip * 512
            } else {
                1_000_000
            };
            tail.extend(offset.to_le_bytes());
        }
        for _ in 0..strips {
            tail.extend(512u32.to_le_bytes());
        }
        tail.resize(tail.len() + strips_with_data as usize * 512, 0x80);
        build(&entries, &tail)
    };
    // 2 strips (16 rows) missing: within the 200 / 8 + 16 rows allowed.
    assert_eq!(reason(&image(23)), "decoded");
    // 6 strips (48 rows) missing: too many.
    assert!(
        reason(&image(19)).contains("ends early"),
        "{}",
        reason(&image(19))
    );
    assert!(reason(&image(0)).contains("ends early"));
}

/// Mutates each fixture many times: the decoder must never panic.
#[test]
fn survives_mutated_fixtures() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/tiff");
    let ctx = Context::pure();
    let mut seed = 0x9E37_79B9_7F4A_7C15u64;
    let mut next = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_none_or(|ext| ext != "tif") {
            continue;
        }
        let original = std::fs::read(&path).unwrap();
        for round in 0..150 {
            let mut bytes = original.clone();
            if round % 10 == 0 {
                bytes.truncate((next() as usize) % bytes.len());
            }
            // Most changes go to the header and directory.
            for _ in 0..1 + next() % 4 {
                let span = if next() % 4 == 0 {
                    bytes.len()
                } else {
                    bytes.len().min(256)
                };
                if span > 0 {
                    let at = (next() as usize) % span;
                    bytes[at] = next() as u8;
                }
            }
            // Keep the test fast: skip images that claim a huge size.
            if let Ok(ifd) = Ifd::first(&bytes)
                && let Ok(layout) = Layout::new(&ifd)
                && u64::from(layout.width) * u64::from(layout.height) > 1 << 20
            {
                continue;
            }
            let _ = decode_tiff(&bytes, &ctx, 1 << 20, &|_| Ok(()));
        }
    }
}

/// Compares a larger corpus in `$WEAVON_TIFF_CORPUS`, made the same way.
/// Run with `cargo test -p weavon-pdf tiff_corpus -- --ignored`.
#[test]
#[ignore = "needs a corpus in $WEAVON_TIFF_CORPUS"]
fn tiff_corpus() {
    let Ok(dir) = std::env::var("WEAVON_TIFF_CORPUS") else {
        return;
    };
    let (failures, skipped) = compare_dir(Path::new(&dir));
    for skip in &skipped {
        println!("skipped {skip}");
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
