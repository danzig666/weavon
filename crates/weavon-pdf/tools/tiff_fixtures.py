#!/usr/bin/env python3
"""Writes the TIFF test fixtures of the embedded PDF engine and their pixels.

Writes `crates/weavon-pdf/tests/fixtures/tiff/NAME.tif` and, for each one,
`NAME.ref.z`: the zlib-compressed pixels that `fixtures_match_libtiff` in
`src/embedded/image_decode/tiff/tests.rs` compares the decoder with. A
reference file is a line `WIDTH HEIGHT CHANNELS HAS_ALPHA`, then the 8-bit
grey or RGB samples, then the alpha samples if there are any.

The pixels come from an independent reader: Pillow, which reads TIFF with
libtiff, or tifffile for the 32-bit float image. The low-bit and FillOrder 2
images come from the array they were written from, after tifffile has read
them back the same.

Needs numpy, Pillow (with libtiff, as in its wheels), tifffile and
imagecodecs:

    python -m pip install numpy pillow tifffile imagecodecs
    python crates/weavon-pdf/tools/tiff_fixtures.py

Other versions of the libraries can write other bytes for the same image;
the test then still passes, as the pixels stay the same.
"""

from __future__ import annotations

import pathlib
import struct
import sys
import zlib

import numpy as np
import tifffile
from PIL import Image, TiffImagePlugin

TiffImagePlugin.WRITE_LIBTIFF = True

OUT = pathlib.Path(__file__).resolve().parents[1] / "tests" / "fixtures" / "tiff"


def gradient(width: int, height: int):
    """Returns a horizontal ramp, a vertical ramp and an RGB image of both."""
    x = np.linspace(0, 255, width)[None, :].repeat(height, 0)
    y = np.linspace(0, 255, height)[:, None].repeat(width, 1)
    rgb = np.stack([x, y, 255 - x], 2).astype(np.uint8)
    return x, y, rgb


def random_bilevel(width: int, height: int) -> np.ndarray:
    """Returns rows of random black and white runs, short and long, so the
    CCITT data uses every kind of run code."""
    rng = np.random.default_rng(7)
    bits = np.zeros((height, width), bool)
    for row in range(height):
        x, colour = 0, False
        while x < width:
            run = int(rng.choice([rng.integers(0, 70), rng.integers(60, 3000)]))
            bits[row, x : x + run] = colour
            x += run
            colour = not colour
    return bits


def write_lsb_gray(path: pathlib.Path, array: np.ndarray, bits: int) -> None:
    """Writes an uncompressed grey TIFF with FillOrder 2: the samples are
    packed from the most significant bit, then the bits of each byte are
    reversed. tifffile does not write the FillOrder tag."""
    height, width = array.shape
    rows = []
    for row in array:
        value, filled, packed = 0, 0, bytearray()
        for sample in row:
            value = (value << bits) | int(sample)
            filled += bits
            if filled == 8:
                packed.append(value)
                value, filled = 0, 0
        if filled:
            packed.append(value << (8 - filled))
        rows.append(bytes(packed))
    table = bytes(int(f"{b:08b}"[::-1], 2) for b in range(256))
    data = b"".join(rows).translate(table)
    tags = [
        (256, 4, width), (257, 4, height), (258, 3, bits), (259, 3, 1),
        (262, 3, 1), (266, 3, 2), (273, 4, 0), (277, 3, 1),
        (278, 4, height), (279, 4, len(data)),
    ]
    data_at = 8 + 2 + len(tags) * 12 + 4
    ifd = struct.pack("<H", len(tags))
    for tag, kind, value in tags:
        value = data_at if tag == 273 else value
        packed = struct.pack("<H", value) + b"\0\0" if kind == 3 else struct.pack("<I", value)
        ifd += struct.pack("<HHI", tag, kind, 1) + packed
    path.write_bytes(b"II*\0" + struct.pack("<I", 8) + ifd + b"\0" * 4 + data)


def write_reference(path: pathlib.Path, colour: np.ndarray, alpha=None) -> None:
    height, width, channels = colour.shape
    body = f"{width} {height} {channels} {0 if alpha is None else 1}\n".encode()
    body += colour.astype(np.uint8).tobytes()
    if alpha is not None:
        body += alpha.astype(np.uint8).tobytes()
    path.with_suffix(".ref.z").write_bytes(zlib.compress(body, 9))


def reference_from_readers(path: pathlib.Path) -> None:
    """Writes the reference pixels of `path` as Pillow (or tifffile) reads it."""
    try:
        image = Image.open(path)
        image.load()
        mode = image.mode
    except Exception:
        array = tifffile.TiffFile(path).pages[0].asarray()
        assert array.dtype == np.float32 and array.ndim == 2, path
        colour = np.round(np.clip(array, 0, 1) * 255)[..., None]
        write_reference(path, colour)
        return
    alpha = None
    if mode in ("1", "L"):
        colour = np.asarray(image.convert("L"))[..., None]
    elif mode == "F":
        colour = np.round(np.clip(np.asarray(image), 0, 1) * 255)[..., None]
    elif mode.startswith("I;16"):
        colour = (np.asarray(image).astype(np.uint32) >> 8)[..., None]
    elif mode == "LA":
        array = np.asarray(image)
        colour, alpha = array[..., :1], array[..., 1]
    elif mode == "CMYK":
        cmyk = np.asarray(image).astype(np.uint32)
        k = 255 - cmyk[..., 3]
        colour = (255 - cmyk[..., :3]) * k[..., None] // 255
    elif mode in ("RGBA", "RGBa"):
        array = np.asarray(image.convert("RGBA") if mode == "RGBa" else image)
        colour, alpha = array[..., :3], array[..., 3]
    else:
        colour = np.asarray(image.convert("RGB"))
    write_reference(path, colour, alpha)


def main() -> int:
    OUT.mkdir(parents=True, exist_ok=True)
    x, y, rgb = gradient(97, 61)
    height, width = x.shape
    alpha = ((x + y) / 2).astype(np.uint8)
    pil = {
        "rgba": Image.fromarray(np.dstack([rgb, alpha]), "RGBA"),
        "palette": Image.fromarray(rgb, "RGB").quantize(16),
        "bilevel": Image.fromarray((x + y) % 64 < 32).convert("1"),
        "cmyk": Image.fromarray(rgb, "RGB").convert("CMYK"),
        "ycbcr": Image.fromarray(rgb, "RGB").convert("YCbCr"),
        "gray16": Image.fromarray((x * 257).astype(np.uint16)),
        "la": Image.fromarray(np.dstack([x.astype(np.uint8), alpha]), "LA"),
        "rgb": Image.fromarray(rgb, "RGB"),
    }
    fax = Image.fromarray(random_bilevel(3001, 23)).convert("1")
    written: list[pathlib.Path] = []

    def save(name: str, image: Image.Image, compression: str, tags=None) -> None:
        path = OUT / f"{name}.tif"
        image.save(path, compression=compression, tiffinfo=tags or {})
        written.append(path)

    def write(name: str, array: np.ndarray, **options) -> None:
        path = OUT / f"{name}.tif"
        tifffile.imwrite(path, array, **options)
        written.append(path)

    # Pillow with libtiff writes these.
    save("rgba_tiff_lzw_p2_rps8", pil["rgba"], "tiff_lzw", {317: 2, 278: 8})
    save("palette_packbits_p1", pil["palette"], "packbits")
    save("bilevel_group4_p1_rps8", pil["bilevel"], "group4", {278: 8})
    save("rand_bilevel_group3_2d", fax, "group3", {292: 1})
    save("rand_bilevel_group4_lsb", fax, "group4", {266: 2})
    save("rand_bilevel_ccittrle", fax, "tiff_ccitt")
    save("cmyk_jpeg_p1", pil["cmyk"], "jpeg")
    save("ycbcr_jpeg_p1", pil["ycbcr"], "jpeg")
    save("gray16_tiff_lzw_p2", pil["gray16"], "tiff_lzw", {317: 2})
    save("la_tiff_adobe_deflate_p2", pil["la"], "tiff_adobe_deflate", {317: 2})
    save("rgb_jpeg_rps16", pil["rgb"], "jpeg", {278: 16})
    # libtiff reverses the bits of the LZW data for FillOrder 2.
    save("gray_tiff_lzw_lsb", Image.fromarray(x.astype(np.uint8), "L"), "tiff_lzw", {266: 2})

    # tifffile writes these.
    write("rgb16_zip_p2", rgb.astype(np.uint16) * 257, photometric="rgb",
          compression="zlib", predictor=True)
    write("rgb_be_zip_p2", rgb, byteorder=">", photometric="rgb",
          compression="zlib", predictor=True)
    write("rgb_planar_zip", rgb.transpose(2, 0, 1), planarconfig="separate",
          photometric="rgb", compression="zlib")
    write("rgb_tiled_zip_small", rgb, tile=(16, 32), compression="zlib",
          photometric="rgb")
    write("float_gray_p3", (x / 255).astype(np.float32), compression="zlib",
          predictor=3)
    write("rgba_assoc_zip", np.dstack([rgb // 2, np.full((height, width), 128, np.uint8)]),
          photometric="rgb", extrasamples=[1], compression="zlib")
    # JPEG tiles whose size divides the image: two JPEG decoders upsample
    # chroma differently against the padding of a cut tile.
    _, _, tile_rgb = gradient(96, 64)
    write("rgb_tiled_jpeg", tile_rgb, tile=(16, 32), compression="jpeg",
          photometric="rgb")

    for path in written:
        reference_from_readers(path)

    # 2 and 4 bits a sample, and FillOrder 2 in uncompressed data. tifffile
    # writes low-bit samples only uncompressed. Their pixels come from the
    # arrays, after tifffile reads them back the same.
    gray4 = (x // 16).astype(np.uint8)
    gray2 = (y // 64).astype(np.uint8)
    # tifffile wants a colormap of 256 entries for 8-bit data; a 4-bit
    # file stores the first 16.
    levels = np.arange(256, dtype=np.uint32) % 16
    colormap = np.stack([levels * 4369, (15 - levels) * 4369, levels * 2184]).astype(np.uint16)
    palette4 = ((x + y) // 32 % 16).astype(np.uint8)
    lowbit = [
        ("gray4_raw", gray4, dict(bitspersample=4, photometric="minisblack"),
         (gray4 * 17)[..., None]),
        ("gray2_raw", gray2, dict(bitspersample=2, photometric="minisblack"),
         (gray2 * 85)[..., None]),
        ("palette4_raw", palette4, dict(bitspersample=4, photometric="palette",
                                        colormap=colormap),
         (colormap[:, palette4] >> 8).transpose(1, 2, 0)),
    ]
    for name, array, options, colour in lowbit:
        path = OUT / f"{name}.tif"
        tifffile.imwrite(path, array, **options)
        read = tifffile.TiffFile(path).pages[0].asarray()
        if not np.array_equal(read, array):
            sys.exit(f"tifffile reads {name} differently from the array")
        write_reference(path, colour)
    path = OUT / "gray4_raw_lsb.tif"
    write_lsb_gray(path, gray4, 4)
    if not np.array_equal(tifffile.TiffFile(path).pages[0].asarray(), gray4):
        sys.exit("tifffile reads gray4_raw_lsb differently from the array")
    write_reference(path, (gray4 * 17)[..., None])
    print(f"wrote {len(written) + len(lowbit) + 1} fixtures to {OUT}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
