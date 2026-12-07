//! JPEG and PNG images for the embedded engine.
//!
//! A JPEG file goes into the PDF without change, with the `DCTDecode`
//! filter. The engine reads only the frame header, so it does not decode
//! the pixels. A PNG file is decoded, then its color samples and its alpha
//! samples go into the PDF as 8-bit `FlateDecode` streams. An image that the
//! engine cannot read or that is larger than the limits gives a warning,
//! and the PDF shows the alt text instead.

use std::collections::HashMap;
use std::io::{Read, Write as _};

use flate2::Compression;
use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use weavon_archive::fetch::fetch_resource;
use weavon_archive::image::image_size;
use weavon_ast::Attr;
use weavon_core::shared::sha256_hex;
use weavon_core::{Context, Diagnostic, Error};

use crate::{BoxError, PdfResult as Result};
use weavon_vector::{PdfExtGState, Scene, SvgLimits, parse_svg};

use super::image_decode::{self, DecodedImage, check_input_dimensions, target_dimensions};
use super::page_import::ImportedPage;

/// The largest width or height of an image, in pixels.
pub(super) const MAX_DIMENSION: u32 = 8192;
/// The largest decoded size of one image, colour and alpha, in bytes. A
/// larger image is scaled down to fit. 128 MiB holds an A4 page scanned at
/// 600 dpi in RGB (104 MB), a 4813 x 5274 RGB map (76 MB) or an A3 page at
/// 300 dpi in RGBA (70 MB) at full resolution. Only an image of more than
/// about 45 million RGB pixels is scaled down.
pub(super) const MAX_IMAGE_BYTES: usize = 128 << 20;
/// The largest number of different images in one document.
pub(super) const MAX_IMAGES: usize = 256;
/// The largest number of image sources that one document can try to load.
/// A failed source counts too, so many broken images cannot repeat the work.
pub(super) const MAX_ATTEMPTS: usize = 4 * MAX_IMAGES;

// The document limits grow with the size of the image files, so an honest
// document with many large images converts at full resolution, while a
// small file that claims a huge image (a decompression bomb) stops early.
// Memory is not the concern here: each image is packed and its decoded
// buffers freed before the next one loads, and the per-decode limits in
// `image_decode` bound the peak.

/// The image data that every document may store in the PDF, in bytes.
pub(super) const STORED_FLOOR: usize = 256 << 20;
/// How many times the size of the image files the document may store
/// beyond [`STORED_FLOOR`]. Stored data is the zlib-packed samples and
/// alpha, or the JPEG bytes. It is close to the file size for PNG, LZW TIFF
/// and JPEG, and up to about ten times for lossy WebP and CCITT fax images,
/// which store as 8-bit samples.
pub(super) const STORED_PER_INPUT: usize = 16;
/// The decoding work that every document may do, in decoded bytes. A
/// document of small files can decode this much: about a second of work in
/// a release build.
pub(super) const WORK_FLOOR: usize = 512 << 20;
/// How many times the size of the image files the document may decode
/// beyond [`WORK_FLOOR`]. Real images decode to 3 to 100 times their file
/// size (PNG screenshots of flat colour reach a few hundred, which the
/// floors cover); a decompression bomb decodes to thousands of times.
pub(super) const WORK_PER_INPUT: usize = 128;
/// The decoding work that one image may always do, whatever its file size:
/// enough for any image that fits [`MAX_IMAGE_BYTES`] at full size, so an
/// image that is not scaled down is never taken for a bomb. The most work
/// such an image needs is a 16-bit PNG: twice its size in raw scanlines,
/// one filter byte for each of them, and the image itself. Flat images need
/// it from little data: a blank A4 page at 600 dpi in RGB is a 120 KB PNG
/// that decodes 209 MB. Beyond it, an image may decode [`WORK_PER_INPUT`]
/// times its file size. The store checks the pixel count in the image header
/// against this before any decoding, and the PNG decoder its scanline size.
pub(super) const IMAGE_WORK_FLOOR: usize = 3 * MAX_IMAGE_BYTES + (1 << 20);
/// The largest width or height of an image on the page, in points. It is
/// the largest page side.
pub(super) const MAX_POINTS: f64 = 14_400.0;
/// The smallest width or height of an image on the page, in points.
const MIN_POINTS: f64 = 0.5;
/// The largest initial buffer for decompressed PNG data. The buffer grows
/// only when the data is really there.
const INFLATE_RESERVE: usize = 256 * 1024;

/// The color space of the color samples.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ColorSpace {
    Gray,
    Rgb,
    Cmyk,
}

impl ColorSpace {
    pub(super) fn name(self) -> &'static str {
        match self {
            ColorSpace::Gray => "DeviceGray",
            ColorSpace::Rgb => "DeviceRGB",
            ColorSpace::Cmyk => "DeviceCMYK",
        }
    }
}

/// The compression of the color samples.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Filter {
    /// The JPEG bytes without change.
    Dct,
    /// 8-bit samples, compressed with zlib.
    Flate,
}

/// An image that is ready for a PDF image object.
#[derive(Debug)]
pub(super) struct Image {
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) color: ColorSpace,
    pub(super) filter: Filter,
    /// The stream data: JPEG bytes, or compressed 8-bit samples.
    pub(super) data: Vec<u8>,
    /// `true` for an Adobe CMYK JPEG, which stores inverted values. The PDF
    /// then gets `/Decode [1 0 1 0 1 0 1 0]`.
    pub(super) inverted: bool,
    /// Compressed 8-bit alpha samples for a soft mask, if the image has
    /// transparent pixels.
    pub(super) alpha: Option<Vec<u8>>,
    /// The natural width and height in points, from the image resolution.
    pub(super) natural: (f64, f64),
    /// The vector content of an image that is a form XObject.
    pub(super) form: Option<Form>,
}

/// The content of a form XObject image.
#[derive(Debug)]
pub(super) enum Form {
    /// A parsed SVG image before its content stream exists.
    Svg { scene: Box<Scene>, source: String },
    /// A content stream of `width` × `height` units.
    Vector {
        ops: String,
        width: f64,
        height: f64,
        gstates: Vec<PdfExtGState>,
    },
    /// The first page of a PDF file.
    Page(Box<ImportedPage>),
}

impl Image {
    /// The bytes that the image stores in the PDF: its stream data and its
    /// soft mask.
    fn stored_bytes(&self) -> usize {
        self.data
            .len()
            .saturating_add(self.alpha.as_ref().map_or(0, Vec::len))
    }

    /// Returns an image that is a form XObject.
    fn form(form: Form, natural: (f64, f64)) -> Self {
        Image {
            width: 0,
            height: 0,
            color: ColorSpace::Rgb,
            filter: Filter::Flate,
            data: Vec::new(),
            inverted: false,
            alpha: None,
            natural,
            form: Some(form),
        }
    }
}

/// Returns `true` for SVG bytes, from the media type, the file name or the
/// start of the content.
fn is_svg(bytes: &[u8], url: &str, mime: &str) -> bool {
    if mime.eq_ignore_ascii_case("image/svg+xml") {
        return true;
    }
    let path = url.split(['?', '#']).next().unwrap_or(url);
    if path.to_ascii_lowercase().ends_with(".svg") {
        return true;
    }
    let head = String::from_utf8_lossy(&bytes[..bytes.len().min(1024)]).to_ascii_lowercase();
    let head = head.trim_start_matches('\u{FEFF}').trim_start();
    head.starts_with("<svg")
        || (head.starts_with("<?xml") || head.starts_with("<!doctype svg")) && head.contains("<svg")
}

/// Why an image did not load.
pub(super) struct Failure(Box<FailureKind>);

#[cfg(test)]
impl Failure {
    /// The reason of a skipped image, for tests.
    pub(super) fn skip_reason(&self) -> Option<&str> {
        match &*self.0 {
            FailureKind::Skip(reason) => Some(reason),
            _ => None,
        }
    }
}

enum FailureKind {
    /// The conversion must stop, for example at the deadline.
    Stop(BoxError),
    /// Fetching or reading the image file failed (missing file, permissions, sandbox).
    Fetch {
        reason: String,
        sandbox_network: bool,
    },
    /// The PDF shows the alt text in place of the image.
    Skip(String),
    /// A CMYK image under the sRGB output intent of PDF/A that could not be
    /// converted to sRGB: the PDF shows the alt text in place of the image.
    PdfaCmyk,
}

impl From<Error> for Failure {
    #[cold]
    #[inline(never)]
    fn from(error: Error) -> Self {
        Failure(Box::new(FailureKind::Stop(error.into())))
    }
}

impl From<BoxError> for Failure {
    #[cold]
    #[inline(never)]
    fn from(error: BoxError) -> Self {
        Failure(Box::new(FailureKind::Stop(error)))
    }
}

#[cold]
#[inline(never)]
pub(super) fn skip_str(reason: String) -> Failure {
    Failure(Box::new(FailureKind::Skip(reason)))
}

pub(super) fn skip<T>(reason: impl Into<String>) -> std::result::Result<T, Failure> {
    Err(skip_str(reason.into()))
}

#[cold]
#[inline(never)]
fn fetch_fail<T>(
    reason: impl Into<String>,
    sandbox_network: bool,
) -> std::result::Result<T, Failure> {
    Err(Failure(Box::new(FailureKind::Fetch {
        reason: reason.into(),
        sandbox_network,
    })))
}

/// The decoding work, in decoded bytes, that one more image may do.
#[derive(Clone, Copy)]
struct Budget {
    work: usize,
    /// Which limit sets `work`, for the message.
    limit: WorkLimit,
}

#[derive(Clone, Copy)]
enum WorkLimit {
    /// The allowance of the image itself, from the size of its file.
    Image { file: usize },
    /// What is left of the work limit of the document.
    Document { cap: usize },
}

impl Budget {
    /// Returns the budget of an image of `file` bytes when the document has
    /// `left` bytes of work left of `cap`.
    fn new(file: usize, left: usize, cap: usize) -> Self {
        let allowance = IMAGE_WORK_FLOOR.max(file.saturating_mul(WORK_PER_INPUT));
        if allowance <= left {
            Budget {
                work: allowance,
                limit: WorkLimit::Image { file },
            }
        } else {
            Budget {
                work: left,
                limit: WorkLimit::Document { cap },
            }
        }
    }

    fn check(self, cost: usize) -> std::result::Result<(), Failure> {
        if cost > self.work {
            return Err(self.exceeded());
        }
        Ok(())
    }

    #[cold]
    fn exceeded(self) -> Failure {
        skip_str(match self.limit {
            WorkLimit::Image { file } => format!(
                "decoding the image needs more than {} bytes, more than {WORK_PER_INPUT} times its {file}-byte file, so it looks like a decompression bomb",
                self.work
            ),
            WorkLimit::Document { cap } => format!(
                "the images of the document need more than {cap} bytes of decoding, more than {WORK_PER_INPUT} times the size of their files"
            ),
        })
    }
}

/// Returns `floor` or `per_input` times `input`, the larger.
fn input_cap(floor: usize, per_input: usize, input: usize) -> usize {
    floor.max(input.saturating_mul(per_input))
}

/// Cached outcome of compiling and importing one LaTeX fragment: either
/// `(image_index, natural_size_pt)` or the diagnostic failure reason.
pub(super) type FragmentCacheEntry = std::result::Result<(usize, (f64, f64)), String>;

/// The images of one document. Each different image loads one time, and
/// identical image bytes share one PDF object.
#[derive(Default)]
pub(super) struct ImageStore {
    images: Vec<Image>,
    by_digest: HashMap<String, usize>,
    by_url: Vec<(String, Option<usize>)>,
    /// Cached LaTeX fragment imports keyed by `(preamble, source)` digest so
    /// multi-pass layout reuses imported pages without double-counting slots.
    by_fragment: Vec<(String, FragmentCacheEntry)>,
    /// The bytes of the image files that the store loaded.
    input: usize,
    /// The bytes that the images in `images` store in the PDF.
    stored: usize,
    /// The decoded bytes of all images, also the images that failed. An
    /// image that fails counts at least its pixel count from its header.
    work: usize,
    /// The number of sources that the store tried to load.
    attempts: usize,
    /// PDF/A is active: the output intent is sRGB, so a CMYK image does not
    /// show.
    pdfa: bool,
}

impl ImageStore {
    /// Returns an empty store. With `pdfa`, a CMYK image gives
    /// `W_PDF_PDFA_CMYK_IMAGE` and the PDF shows its alt text.
    pub(super) fn new(pdfa: bool) -> Self {
        ImageStore {
            pdfa,
            ..ImageStore::default()
        }
    }

    /// Loads the image at `url` and returns its index. Returns `None` when
    /// the PDF must show the alt text. A failed image gives the warning
    /// `W_PDF_IMAGE_FALLBACK` one time for each URL. Returns an error only
    /// when the conversion must stop.
    pub(super) fn load(&mut self, context: &mut Context, url: &str) -> Result<Option<usize>> {
        // A long data URI keys the cache by its digest, so the cache does
        // not keep a second copy of the image.
        let key = if url.len() > 1024 {
            sha256_hex(url.as_bytes())
        } else {
            url.to_owned()
        };
        if let Ok(i) = self
            .by_url
            .binary_search_by(|(k, _)| k.as_str().cmp(key.as_str()))
        {
            return Ok(self.by_url[i].1);
        }
        context.check_deadline()?;
        if self.attempts >= MAX_ATTEMPTS {
            if self.attempts == MAX_ATTEMPTS {
                context.emit_diagnostic(Diagnostic::warning(
                    "W_PDF_IMAGE_FALLBACK",
                    format!(
                        "The document has more than {MAX_ATTEMPTS} image sources. The PDF shows the alt text for each other image."
                    ),
                ));
            }
            self.attempts = MAX_ATTEMPTS + 1;
            return Ok(None);
        }
        self.attempts += 1;
        let loaded = match self.fetch_and_decode(context, url) {
            Ok(index) => Some(index),
            Err(Failure(kind)) => match *kind {
                FailureKind::Stop(error) => return Err(error),
                FailureKind::PdfaCmyk => {
                    context.emit_diagnostic(
                        Diagnostic::warning(
                            "W_PDF_PDFA_CMYK_IMAGE",
                            format!(
                                "The image {} is a CMYK JPEG, and PDF/A with an sRGB output intent cannot show CMYK colors. The PDF shows the alt text.",
                                short_url(url)
                            ),
                        )
                        .with_help("Convert the image to RGB, or use --pdf-standard=none or ua-1 for a PDF without PDF/A."),
                    );
                    None
                }
                FailureKind::Fetch {
                    reason,
                    sandbox_network,
                } => {
                    let help = if sandbox_network {
                        "Pass a local image file or embed the image as a data URI, or run without --sandbox."
                    } else {
                        "Check that the image path exists and is readable, or pass --resource-path."
                    };
                    context.emit_diagnostic(
                        Diagnostic::warning(
                            "W_PDF_IMAGE_FALLBACK",
                            format!(
                                "The embedded PDF engine cannot show the image {}: {reason}. The PDF shows the alt text.",
                                short_url(url)
                            ),
                        )
                        .with_help(help),
                    );
                    None
                }
                FailureKind::Skip(reason) => {
                    context.emit_diagnostic(
                        Diagnostic::warning(
                            "W_PDF_IMAGE_FALLBACK",
                            format!(
                                "The embedded PDF engine cannot show the image {}: {reason}. The PDF shows the alt text.",
                                short_url(url)
                            ),
                        )
                        .with_help("Use a JPEG, PNG, GIF, WebP, TIFF or SVG image within the size limits."),
                    );
                    None
                }
            },
        };
        match self
            .by_url
            .binary_search_by(|(k, _)| k.as_str().cmp(key.as_str()))
        {
            Ok(i) => self.by_url[i].1 = loaded,
            Err(i) => self.by_url.insert(i, (key, loaded)),
        }
        Ok(loaded)
    }

    fn fetch_and_decode(
        &mut self,
        context: &mut Context,
        url: &str,
    ) -> std::result::Result<usize, Failure> {
        let trimmed = url.trim();
        let lower = trimmed.to_ascii_lowercase();
        let remote = trimmed.starts_with("//")
            || lower.starts_with("http:")
            || lower.starts_with("https:")
            || lower.starts_with("ftp:");
        if remote && context.host().is_sandboxed() {
            return fetch_fail("the sandbox does not allow network access", true);
        }
        let resource_path = context.state.resource_path.clone();
        let limit = context.limits.max_resource_size;
        let (bytes, mime) = match fetch_resource(context, trimmed, &resource_path, &[], limit) {
            Ok(fetched) => fetched,
            Err(error) => return fetch_fail(error.to_string(), false),
        };
        context.check_deadline()?;
        let digest = sha256_hex(&bytes);
        if let Some(&index) = self.by_digest.get(&digest) {
            return Ok(index);
        }
        if self.images.len() >= MAX_IMAGES {
            return skip(format!("the document has more than {MAX_IMAGES} images"));
        }
        self.input = self.input.saturating_add(bytes.len());
        if is_svg(&bytes, trimmed, &mime) {
            let cost = bytes.len();
            self.check_stored(cost)?;
            let limits = SvgLimits {
                max_bytes: usize::try_from(limit).unwrap_or(usize::MAX),
                ..SvgLimits::default()
            };
            let (scene, unsupported) = match parse_svg(&bytes, &limits) {
                Ok(parsed) => parsed,
                Err(error) => return skip(format!("the SVG image does not parse: {error}")),
            };
            let mut seen: Vec<&str> = Vec::new();
            for feature in &unsupported {
                if seen.contains(&feature.feature.as_str()) || seen.len() >= 8 {
                    continue;
                }
                seen.push(&feature.feature);
            }
            if !seen.is_empty() {
                context.emit_diagnostic(
                    Diagnostic::warning(
                        "W_SVG_FEATURE_UNSUPPORTED",
                        format!(
                            "The SVG image {} uses features that the embedded PDF engine does not draw: {}.",
                            short_url(url),
                            seen.join(", ")
                        ),
                    )
                    .with_help("Simplify the SVG image, or convert it to PNG."),
                );
            }
            let (w, h) = (scene.width, scene.height);
            if !(w.is_finite() && h.is_finite() && w > 0.0 && h > 0.0) {
                return skip("the SVG image has no size");
            }
            // One CSS pixel is 0.75 points.
            let natural = (
                (w * 0.75).clamp(MIN_POINTS, MAX_POINTS),
                (h * 0.75).clamp(MIN_POINTS, MAX_POINTS),
            );
            self.stored = self.stored.saturating_add(cost);
            self.images.push(Image::form(
                Form::Svg {
                    scene: Box::new(scene),
                    source: short_url(url),
                },
                natural,
            ));
            let index = self.images.len() - 1;
            self.by_digest.insert(digest, index);
            return Ok(index);
        }
        let work_cap = input_cap(WORK_FLOOR, WORK_PER_INPUT, self.input);
        let budget = Budget::new(bytes.len(), work_cap.saturating_sub(self.work), work_cap);
        // The header gives the pixel count before any decoding: each pixel
        // is decoded to at least one byte and written out as at least one
        // more, so a file that claims more pixels than its budget allows
        // stops here, before the decoder spends any time on it.
        let planned = image_size(&bytes, 72).map_or(0, |size| {
            (size.width as usize)
                .saturating_mul(size.height as usize)
                .saturating_mul(2)
        });
        if planned > budget.work {
            self.work = self.work.saturating_add(budget.work);
            return Err(budget.exceeded());
        }
        let mut used = 0usize;
        let decoded = decode(bytes, self.pdfa, context, budget, &mut used);
        self.work = self.work.saturating_add(used.max(planned));
        let image = decoded?;
        self.check_stored(image.stored_bytes())?;
        self.stored = self.stored.saturating_add(image.stored_bytes());
        self.images.push(image);
        let index = self.images.len() - 1;
        self.by_digest.insert(digest, index);
        Ok(index)
    }

    /// Checks that `cost` more stored bytes fit the document.
    fn check_stored(&self, cost: usize) -> std::result::Result<(), Failure> {
        let cap = input_cap(STORED_FLOOR, STORED_PER_INPUT, self.input);
        if self.stored.saturating_add(cost) > cap {
            return skip(format!(
                "the images of the document need more than {cap} bytes in the PDF, more than {STORED_PER_INPUT} times the size of their files"
            ));
        }
        Ok(())
    }

    pub(super) fn get(&self, index: usize) -> &Image {
        &self.images[index]
    }

    /// Adds a form XObject image, for example an imported page. Returns
    /// `None` when the document has too many images.
    pub(super) fn add_form(&mut self, form: Form, natural: (f64, f64)) -> Option<usize> {
        if self.images.len() >= MAX_IMAGES {
            return None;
        }
        let natural = (
            natural.0.clamp(MIN_POINTS, MAX_POINTS),
            natural.1.clamp(MIN_POINTS, MAX_POINTS),
        );
        self.images.push(Image::form(form, natural));
        Some(self.images.len() - 1)
    }

    /// Looks up a previously compiled/imported LaTeX fragment by content key.
    pub(super) fn fragment_cached(&self, key: &str) -> Option<&FragmentCacheEntry> {
        self.by_fragment
            .binary_search_by(|(k, _)| k.as_str().cmp(key))
            .ok()
            .map(|i| &self.by_fragment[i].1)
    }

    /// Stores a compiled/imported LaTeX fragment result under its content key.
    pub(super) fn cache_fragment(&mut self, key: String, result: FragmentCacheEntry) {
        match self
            .by_fragment
            .binary_search_by(|(k, _)| k.as_str().cmp(key.as_str()))
        {
            Ok(i) => self.by_fragment[i].1 = result,
            Err(i) => self.by_fragment.insert(i, (key, result)),
        }
    }

    pub(super) fn into_images(self) -> Vec<Image> {
        self.images
    }
}

/// Packs decoded samples for the PDF. Returns the image and its decoded
/// size, which counts as decoding work.
fn pack_decoded(
    decoded: DecodedImage,
    orig_width: u32,
    orig_height: u32,
    bytes: &[u8],
    context: &Context,
) -> std::result::Result<(Image, usize), Failure> {
    context.check_deadline()?;
    let cost = decoded
        .color
        .len()
        .saturating_add(decoded.alpha.as_ref().map_or(0, Vec::len));
    let alpha = match decoded.alpha {
        Some(a) if a.iter().any(|&v| v != 255) => Some(zlib(&a)?),
        _ => None,
    };
    let image = Image {
        width: decoded.width,
        height: decoded.height,
        color: decoded.color_space,
        filter: Filter::Flate,
        data: zlib(&decoded.color)?,
        inverted: false,
        alpha,
        natural: natural_size(bytes, orig_width, orig_height),
        form: None,
    };
    Ok((image, cost))
}

/// Decodes JPEG, PNG, GIF, WebP, or TIFF bytes at full resolution, unless
/// the image is larger than [`MAX_IMAGE_BYTES`] or [`MAX_DIMENSION`]. Adds
/// the decoded bytes, the decoding work, to `work`.
fn decode(
    bytes: Vec<u8>,
    pdfa: bool,
    context: &Context,
    budget: Budget,
    work: &mut usize,
) -> std::result::Result<Image, Failure> {
    // Each decoded image is packed and its buffers freed before the next
    // image loads, so every image may use the whole per-image limit.
    let max_bytes = MAX_IMAGE_BYTES;
    let mut decoded = |decoded: DecodedImage, orig_w: u32, orig_h: u32, source: usize| {
        let (packed, cost) = pack_decoded(decoded, orig_w, orig_h, &bytes, context)?;
        let cost = cost.max(source);
        *work = work.saturating_add(cost);
        budget.check(cost)?;
        Ok(packed)
    };
    if bytes.starts_with(&[0xFF, 0xD8]) {
        let mut image = parse_jpeg(&bytes)?;
        let oversized = image.width > MAX_DIMENSION || image.height > MAX_DIMENSION;
        let convert_cmyk = pdfa && image.color == ColorSpace::Cmyk;
        if convert_cmyk || oversized {
            let (orig_w, orig_h) = (image.width, image.height);
            match image_decode::decode_jpeg(&bytes, context, max_bytes) {
                Ok(image) => return decoded(image, orig_w, orig_h, 0),
                Err(err) => {
                    if matches!(*err.0, FailureKind::Stop(_)) {
                        return Err(err);
                    }
                    if convert_cmyk {
                        return Err(Failure(Box::new(FailureKind::PdfaCmyk)));
                    }
                    if oversized {
                        return skip(format!(
                            "the image is {orig_w} x {orig_h} pixels, and the limit is {MAX_DIMENSION} pixels for each side"
                        ));
                    }
                    return Err(err);
                }
            }
        }
        image.natural = natural_size(&bytes, image.width, image.height);
        image.data = bytes;
        return Ok(image);
    }
    if bytes.starts_with(PNG_SIGNATURE) {
        let (mut image, orig_w, orig_h) = decode_png(&bytes, context, budget, work)?;
        image.natural = natural_size(&bytes, orig_w, orig_h);
        return Ok(image);
    }
    if image_decode::is_gif(&bytes) {
        let image = image_decode::decode_gif(&bytes, context, max_bytes)?;
        let (orig_w, orig_h) = (
            u32::from(u16::from_le_bytes([bytes[6], bytes[7]])),
            u32::from(u16::from_le_bytes([bytes[8], bytes[9]])),
        );
        return decoded(image, orig_w, orig_h, 0);
    }
    if image_decode::is_webp(&bytes) {
        let image = image_decode::decode_webp(&bytes, context, max_bytes)?;
        let (orig_w, orig_h) = (image.width, image.height);
        return decoded(image, orig_w, orig_h, 0);
    }
    if image_decode::is_tiff(&bytes) || image_decode::is_bigtiff(&bytes) {
        let (image, orig_w, orig_h) =
            image_decode::decode_tiff(&bytes, context, max_bytes, &|cost| budget.check(cost))?;
        // The TIFF decoder reads every source pixel, also when it scales
        // the image down: count the source size.
        let channels = if image.color_space == ColorSpace::Gray {
            1
        } else {
            3
        };
        let per_pixel = channels + usize::from(image.alpha.is_some());
        let source = (orig_w as usize)
            .saturating_mul(orig_h as usize)
            .saturating_mul(per_pixel);
        return decoded(image, orig_w, orig_h, source);
    }
    skip("the image is not a JPEG, PNG, GIF, WebP, or TIFF file")
}

/// Returns a URL for a message: a data URI shows only its media type.
fn short_url(url: &str) -> String {
    let url = url.trim();
    if url
        .get(..5)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("data:"))
    {
        let header = url.split([',', ';']).next().unwrap_or("data:");
        return format!("<{header} URI>");
    }
    if url.chars().count() > 120 {
        let start: String = url.chars().take(117).collect();
        return format!("{start}...");
    }
    url.to_owned()
}

/// Returns the size in points from the resolution in the file. A file
/// without a resolution has 72 pixels for each inch, so one pixel is one
/// point.
fn natural_size(bytes: &[u8], width: u32, height: u32) -> (f64, f64) {
    let (dpi_x, dpi_y) = image_size(bytes, 72)
        .map(|size| (size.dpi_x, size.dpi_y))
        .unwrap_or((72, 72));
    let points = |pixels: u32, dpi: u32| {
        let dpi = if dpi == 0 { 72.0 } else { f64::from(dpi) };
        f64::from(pixels) * 72.0 / dpi
    };
    (points(width, dpi_x), points(height, dpi_y))
}

fn be16(bytes: &[u8], at: usize) -> Option<u16> {
    let pair = bytes.get(at..at.checked_add(2)?)?;
    Some(u16::from_be_bytes([pair[0], pair[1]]))
}

fn be32(bytes: &[u8], at: usize) -> Option<u32> {
    let quad = bytes.get(at..at.checked_add(4)?)?;
    Some(u32::from_be_bytes([quad[0], quad[1], quad[2], quad[3]]))
}

// JPEG.

/// Reads the frame header of a JPEG file. The pixels stay compressed, and
/// the caller puts the file bytes in [`Image::data`].
fn parse_jpeg(bytes: &[u8]) -> std::result::Result<Image, Failure> {
    let truncated = "the JPEG file is truncated";
    let mut pos = 2;
    let mut frame: Option<(u32, u32, u8)> = None;
    let mut adobe = false;
    let mut scan = false;
    loop {
        if bytes.get(pos) != Some(&0xFF) {
            return skip(if pos >= bytes.len() {
                truncated
            } else {
                "the JPEG file has an invalid marker"
            });
        }
        while bytes.get(pos) == Some(&0xFF) {
            pos += 1;
        }
        let Some(&marker) = bytes.get(pos) else {
            return skip(truncated);
        };
        pos += 1;
        match marker {
            0x01 | 0xD0..=0xD7 => continue,
            0xD8 | 0x00 => return skip("the JPEG file has an invalid marker"),
            0xD9 => break,
            _ => {}
        }
        let Some(length) = be16(bytes, pos).map(usize::from) else {
            return skip(truncated);
        };
        if length < 2 {
            return skip("the JPEG file has an invalid segment length");
        }
        let Some(end) = pos.checked_add(length).filter(|end| *end <= bytes.len()) else {
            return skip(truncated);
        };
        let segment = &bytes[pos + 2..end];
        match marker {
            0xDA => {
                scan = true;
                break;
            }
            0xC0 | 0xC2 => {
                if frame.is_some() {
                    return skip("the JPEG file has more than one frame");
                }
                frame = Some(parse_frame(segment)?);
            }
            0xC1 | 0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF | 0xDE => {
                return skip(
                    "the JPEG file uses a coding process other than baseline or progressive",
                );
            }
            0xEE if segment.len() >= 12 && segment.starts_with(b"Adobe") => adobe = true,
            _ => {}
        }
        pos = end;
    }
    let Some((width, height, components)) = frame else {
        return skip("the JPEG file has no frame header");
    };
    if !scan {
        return skip("the JPEG file has no image data");
    }
    let color = match components {
        1 => ColorSpace::Gray,
        3 => ColorSpace::Rgb,
        4 => ColorSpace::Cmyk,
        _ => return skip(format!("the JPEG file has {components} color components")),
    };
    Ok(Image {
        width,
        height,
        color,
        filter: Filter::Dct,
        data: Vec::new(),
        inverted: color == ColorSpace::Cmyk && adobe,
        alpha: None,
        natural: (0.0, 0.0),
        form: None,
    })
}

/// Reads the precision, the height, the width and the component count of
/// a frame header.
fn parse_frame(segment: &[u8]) -> std::result::Result<(u32, u32, u8), Failure> {
    if segment.len() < 6 {
        return skip("the JPEG frame header is truncated");
    }
    if segment[0] != 8 {
        return skip(format!(
            "the JPEG file has {}-bit samples, and only 8-bit samples are supported",
            segment[0]
        ));
    }
    let height = u32::from(u16::from_be_bytes([segment[1], segment[2]]));
    let width = u32::from(u16::from_be_bytes([segment[3], segment[4]]));
    let components = segment[5];
    if segment.len() < 6 + 3 * usize::from(components) {
        return skip("the JPEG frame header is truncated");
    }
    check_input_dimensions(width, height)?;
    Ok((width, height, components))
}

// PNG.

const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";

struct PngHeader {
    width: u32,
    height: u32,
    depth: u8,
    color_type: u8,
    interlace: u8,
}

impl PngHeader {
    fn channels(&self) -> usize {
        match self.color_type {
            2 => 3,
            4 => 2,
            6 => 4,
            _ => 1,
        }
    }

    fn row_stride(&self, width: usize) -> Option<usize> {
        let bits = self.channels() * usize::from(self.depth);
        width
            .checked_mul(bits)
            .and_then(|row_bits| row_bits.checked_add(7))
            .map(|row_bits| row_bits / 8)
    }
}

const ADAM7_PASSES: [(u8, u8, u8, u8); 7] = [
    (0, 0, 8, 8),
    (4, 0, 8, 8),
    (0, 4, 4, 8),
    (2, 0, 4, 4),
    (0, 2, 2, 4),
    (1, 0, 2, 2),
    (0, 1, 1, 2),
];

/// The buffer sizes of a PNG image, from its header.
struct PngLayout {
    /// Expected total decompressed bytes across all scanlines (with filter bytes).
    raw_len: usize,
    dst_w: u32,
    dst_h: u32,
    out_channels: usize,
    has_alpha: bool,
    color_len: usize,
    alpha_len: usize,
    /// Bytes counted against cumulative decode work budget.
    work_cost: usize,
}

impl PngLayout {
    fn new(
        header: &PngHeader,
        transparency: bool,
        budget: Budget,
    ) -> std::result::Result<Self, Failure> {
        let width = header.width as usize;
        let height = header.height as usize;
        let too_large = || {
            skip_str(format!(
                "the decoded image needs more than {MAX_IMAGE_BYTES} bytes"
            ))
        };
        let raw_len = if header.interlace == 0 {
            let stride = header.row_stride(width).ok_or_else(too_large)?;
            stride
                .checked_add(1)
                .and_then(|row| row.checked_mul(height))
                .ok_or_else(too_large)?
        } else {
            let mut total = 0usize;
            for &(x0, y0, xs, ys) in &ADAM7_PASSES {
                let (x0, y0, xs, ys) = (
                    usize::from(x0),
                    usize::from(y0),
                    usize::from(xs),
                    usize::from(ys),
                );
                let pw = width.saturating_sub(x0).div_ceil(xs);
                let ph = height.saturating_sub(y0).div_ceil(ys);
                if pw == 0 || ph == 0 {
                    continue;
                }
                let pstride = header.row_stride(pw).ok_or_else(too_large)?;
                let pass_bytes = pstride
                    .checked_add(1)
                    .and_then(|row| row.checked_mul(ph))
                    .ok_or_else(too_large)?;
                total = total.checked_add(pass_bytes).ok_or_else(too_large)?;
            }
            total
        };
        budget.check(raw_len)?;
        let out_channels = if matches!(header.color_type, 2 | 3 | 6) {
            3
        } else {
            1
        };
        let has_alpha = matches!(header.color_type, 4 | 6) || transparency;
        let downscale_cap = if header.interlace == 1 {
            // Interlaced downscaling uses u64 accumulators (8x bytes per channel + count).
            MAX_IMAGE_BYTES / 10
        } else {
            MAX_IMAGE_BYTES
        };
        let (dst_w, dst_h) = target_dimensions(
            header.width,
            header.height,
            out_channels,
            has_alpha,
            downscale_cap,
        )?;
        let out_pixels = (dst_w as usize)
            .checked_mul(dst_h as usize)
            .ok_or_else(too_large)?;
        let color_len = out_pixels.checked_mul(out_channels).ok_or_else(too_large)?;
        let alpha_len = if has_alpha { out_pixels } else { 0 };
        let cost = color_len.checked_add(alpha_len).ok_or_else(too_large)?;
        let work_cost = cost.saturating_add(raw_len);
        budget.check(work_cost)?;
        Ok(PngLayout {
            raw_len,
            dst_w,
            dst_h,
            out_channels,
            has_alpha,
            color_len,
            alpha_len,
            work_cost,
        })
    }

    /// The largest compressed size: stored deflate blocks add 5 bytes for
    /// each 65535 bytes, and zlib adds 6 bytes.
    fn max_compressed(&self) -> usize {
        self.raw_len + self.raw_len / 1024 + 1024
    }
}

/// Reads the PNG chunk at `pos`. Returns its type, its data and the
/// position of the next chunk.
fn png_chunk(bytes: &[u8], pos: usize) -> std::result::Result<(&[u8], &[u8], usize), Failure> {
    let truncated = "the PNG file has a truncated chunk";
    let Some(length) = be32(bytes, pos).and_then(|length| usize::try_from(length).ok()) else {
        return skip(truncated);
    };
    let Some(kind) = bytes.get(pos + 4..pos + 8) else {
        return skip(truncated);
    };
    let start = pos + 8;
    let Some(end) = start
        .checked_add(length)
        .filter(|end| end.checked_add(4).is_some_and(|crc| crc <= bytes.len()))
    else {
        return skip(truncated);
    };
    Ok((kind, &bytes[start..end], end + 4))
}

fn read_png_scanline<R: Read>(reader: &mut R, buf: &mut [u8]) -> std::result::Result<(), Failure> {
    let mut filled = 0usize;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]) {
            Ok(0) => return skip("the PNG image data is truncated"),
            Ok(n) => filled += n,
            Err(_) => return skip("the PNG image data is corrupt"),
        }
    }
    Ok(())
}

/// Decodes a non-interlaced or Adam7-interlaced PNG file to 8-bit color and
/// alpha samples, streaming scanlines and safely downscaling oversized images.
fn decode_png(
    bytes: &[u8],
    context: &Context,
    budget: Budget,
    work: &mut usize,
) -> std::result::Result<(Image, u32, u32), Failure> {
    let (kind, data, mut pos) = png_chunk(bytes, PNG_SIGNATURE.len())?;
    if kind != b"IHDR" {
        return skip("the PNG file does not start with a header chunk");
    }
    if data.len() != 13 {
        return skip("the PNG file has an invalid header chunk");
    }
    let header = parse_png_header(data)?;
    let mut palette: Option<&[u8]> = None;
    let mut transparency: Option<&[u8]> = None;
    let mut layout: Option<PngLayout> = None;
    let mut compressed: Vec<u8> = Vec::new();
    let mut chunks = 0usize;
    while pos < bytes.len() {
        if chunks.is_multiple_of(1024) {
            context.check_deadline()?;
        }
        chunks += 1;
        let (kind, data, next) = png_chunk(bytes, pos)?;
        match kind {
            b"IHDR" => return skip("the PNG file has more than one header chunk"),
            b"PLTE" | b"tRNS" if layout.is_some() => {
                return skip(
                    "the PNG file has a palette or transparency chunk after the image data",
                );
            }
            b"PLTE" => {
                if data.is_empty() || !data.len().is_multiple_of(3) || data.len() > 768 {
                    return skip("the PNG file has an invalid palette");
                }
                palette = Some(data);
            }
            b"tRNS" => transparency = Some(data),
            b"IDAT" => {
                let layout = match &mut layout {
                    Some(layout) => layout,
                    None => {
                        let new = PngLayout::new(&header, transparency.is_some(), budget)?;
                        *work = work.saturating_add(new.work_cost);
                        layout.insert(new)
                    }
                };
                if compressed.len() + data.len() > layout.max_compressed() {
                    return skip("the PNG image data is longer than the header allows");
                }
                compressed.extend_from_slice(data);
            }
            b"IEND" => break,
            _ if kind.first().is_some_and(|b| b & 0x20 == 0) => {
                return skip(format!(
                    "the PNG file has the unknown critical chunk {}",
                    String::from_utf8_lossy(kind)
                ));
            }
            _ => {}
        }
        pos = next;
    }
    let Some(layout) = layout else {
        return skip("the PNG file has no image data");
    };
    if header.color_type == 3 && palette.is_none() {
        return skip("the indexed PNG file has no palette");
    }
    let PngLayout {
        raw_len,
        dst_w,
        dst_h,
        out_channels,
        has_alpha,
        color_len,
        alpha_len,
        ..
    } = layout;
    let width = header.width as usize;
    let height = header.height as usize;
    let dw = dst_w as usize;
    let dh = dst_h as usize;
    let bits = header.channels() * usize::from(header.depth);
    let filter_step = (bits / 8).max(1);

    let limit = u64::try_from(raw_len).unwrap_or(u64::MAX).saturating_add(1);
    let mut reader = ZlibDecoder::new(compressed.as_slice()).take(limit);
    let _reserve_hint = inflate_reserve(compressed.len(), raw_len);

    let (color, alpha) = if header.interlace == 0 {
        let stride = header.row_stride(width).unwrap_or(0);
        let mut scanline = vec![0u8; stride + 1];
        let mut prev_row = vec![0u8; stride];
        let mut color = Vec::with_capacity(color_len);
        let mut alpha = Vec::with_capacity(alpha_len);
        if dw == width && dh == height {
            for row in 0..height {
                if row % 64 == 0 {
                    context.check_deadline()?;
                }
                read_png_scanline(&mut reader, &mut scanline)?;
                let filter = scanline[0];
                let current = &mut scanline[1..];
                unfilter(
                    filter,
                    current,
                    (row > 0).then_some(prev_row.as_slice()),
                    filter_step,
                )?;
                convert_row(
                    current,
                    &header,
                    width,
                    palette,
                    transparency,
                    &mut color,
                    has_alpha.then_some(&mut alpha),
                )?;
                prev_row.copy_from_slice(current);
            }
        } else {
            let mut row_color = Vec::with_capacity(width * out_channels);
            let mut row_alpha = Vec::with_capacity(if has_alpha { width } else { 0 });
            let mut acc_c = vec![0u64; dw * out_channels];
            let mut acc_a = vec![0u64; if has_alpha { dw } else { 0 }];
            let mut acc_n = vec![0u64; dw];
            let mut sy = 0usize;
            for dy in 0..dh {
                let y1 = ((dy + 1) * height / dh).max(sy + 1).min(height);
                acc_c.fill(0);
                acc_a.fill(0);
                acc_n.fill(0);
                while sy < y1 {
                    if sy.is_multiple_of(64) {
                        context.check_deadline()?;
                    }
                    read_png_scanline(&mut reader, &mut scanline)?;
                    let filter = scanline[0];
                    let current = &mut scanline[1..];
                    unfilter(
                        filter,
                        current,
                        (sy > 0).then_some(prev_row.as_slice()),
                        filter_step,
                    )?;
                    row_color.clear();
                    row_alpha.clear();
                    convert_row(
                        current,
                        &header,
                        width,
                        palette,
                        transparency,
                        &mut row_color,
                        has_alpha.then_some(&mut row_alpha),
                    )?;
                    prev_row.copy_from_slice(current);
                    for (sx, rgb) in row_color.chunks_exact(out_channels).enumerate().take(width) {
                        let dx = sx * dw / width;
                        let di = dx * out_channels;
                        if has_alpha {
                            let av = u64::from(row_alpha[sx]);
                            acc_a[dx] += av;
                            for (c, &v) in rgb.iter().enumerate() {
                                acc_c[di + c] += u64::from(v) * av;
                            }
                        } else {
                            for (c, &v) in rgb.iter().enumerate() {
                                acc_c[di + c] += u64::from(v);
                            }
                        }
                        acc_n[dx] += 1;
                    }
                    sy += 1;
                }
                for dx in 0..dw {
                    let n = acc_n[dx].max(1);
                    let di = dx * out_channels;
                    if has_alpha {
                        let sum_a = acc_a[dx];
                        for c in 0..out_channels {
                            color
                                .push((acc_c[di + c] + sum_a / 2).checked_div(sum_a).unwrap_or(0)
                                    as u8);
                        }
                        alpha.push(((sum_a + n / 2) / n) as u8);
                    } else {
                        for c in 0..out_channels {
                            color.push(((acc_c[di + c] + n / 2) / n) as u8);
                        }
                    }
                }
            }
        }
        (color, alpha)
    } else if dw == width && dh == height {
        let mut color = vec![0u8; color_len];
        let mut alpha = vec![255u8; alpha_len];
        let mut row_color = Vec::new();
        let mut row_alpha = Vec::new();
        for &(x0, y0, xs, ys) in &ADAM7_PASSES {
            let (x0, y0, xs, ys) = (
                usize::from(x0),
                usize::from(y0),
                usize::from(xs),
                usize::from(ys),
            );
            let pw = width.saturating_sub(x0).div_ceil(xs);
            let ph = height.saturating_sub(y0).div_ceil(ys);
            if pw == 0 || ph == 0 {
                continue;
            }
            let pstride = header.row_stride(pw).unwrap_or(0);
            let mut scanline = vec![0u8; pstride + 1];
            let mut prev_row = vec![0u8; pstride];
            for py in 0..ph {
                if py % 64 == 0 {
                    context.check_deadline()?;
                }
                read_png_scanline(&mut reader, &mut scanline)?;
                let filter = scanline[0];
                let current = &mut scanline[1..];
                unfilter(
                    filter,
                    current,
                    (py > 0).then_some(prev_row.as_slice()),
                    filter_step,
                )?;
                row_color.clear();
                row_alpha.clear();
                convert_row(
                    current,
                    &header,
                    pw,
                    palette,
                    transparency,
                    &mut row_color,
                    has_alpha.then_some(&mut row_alpha),
                )?;
                prev_row.copy_from_slice(current);
                let fy = y0 + py * ys;
                for (px, rgb) in row_color.chunks_exact(out_channels).enumerate().take(pw) {
                    let fx = x0 + px * xs;
                    let dst = fy * width + fx;
                    color[dst * out_channels..dst * out_channels + out_channels]
                        .copy_from_slice(rgb);
                    if has_alpha {
                        alpha[dst] = row_alpha[px];
                    }
                }
            }
        }
        (color, alpha)
    } else {
        let mut acc_c = vec![0u64; dw * dh * out_channels];
        let mut acc_a = vec![0u64; if has_alpha { dw * dh } else { 0 }];
        let mut acc_n = vec![0u64; dw * dh];
        let mut row_color = Vec::new();
        let mut row_alpha = Vec::new();
        for &(x0, y0, xs, ys) in &ADAM7_PASSES {
            let (x0, y0, xs, ys) = (
                usize::from(x0),
                usize::from(y0),
                usize::from(xs),
                usize::from(ys),
            );
            let pw = width.saturating_sub(x0).div_ceil(xs);
            let ph = height.saturating_sub(y0).div_ceil(ys);
            if pw == 0 || ph == 0 {
                continue;
            }
            let pstride = header.row_stride(pw).unwrap_or(0);
            let mut scanline = vec![0u8; pstride + 1];
            let mut prev_row = vec![0u8; pstride];
            for py in 0..ph {
                if py % 64 == 0 {
                    context.check_deadline()?;
                }
                read_png_scanline(&mut reader, &mut scanline)?;
                let filter = scanline[0];
                let current = &mut scanline[1..];
                unfilter(
                    filter,
                    current,
                    (py > 0).then_some(prev_row.as_slice()),
                    filter_step,
                )?;
                row_color.clear();
                row_alpha.clear();
                convert_row(
                    current,
                    &header,
                    pw,
                    palette,
                    transparency,
                    &mut row_color,
                    has_alpha.then_some(&mut row_alpha),
                )?;
                prev_row.copy_from_slice(current);
                let fy = y0 + py * ys;
                let dy = fy * dh / height;
                for (px, rgb) in row_color.chunks_exact(out_channels).enumerate().take(pw) {
                    let fx = x0 + px * xs;
                    let dx = fx * dw / width;
                    let d = dy * dw + dx;
                    if has_alpha {
                        let av = u64::from(row_alpha[px]);
                        acc_a[d] += av;
                        for (c, &v) in rgb.iter().enumerate() {
                            acc_c[d * out_channels + c] += u64::from(v) * av;
                        }
                    } else {
                        for (c, &v) in rgb.iter().enumerate() {
                            acc_c[d * out_channels + c] += u64::from(v);
                        }
                    }
                    acc_n[d] += 1;
                }
            }
        }
        let mut color = Vec::with_capacity(color_len);
        let mut alpha = Vec::with_capacity(alpha_len);
        for d in 0..dw * dh {
            let n = acc_n[d].max(1);
            if has_alpha {
                let sum_a = acc_a[d];
                for c in 0..out_channels {
                    color.push(
                        (acc_c[d * out_channels + c] + sum_a / 2)
                            .checked_div(sum_a)
                            .unwrap_or(0) as u8,
                    );
                }
                alpha.push(((sum_a + n / 2) / n) as u8);
            } else {
                for c in 0..out_channels {
                    color.push(((acc_c[d * out_channels + c] + n / 2) / n) as u8);
                }
            }
        }
        (color, alpha)
    };

    let mut extra = [0u8; 1];
    match reader.read(&mut extra) {
        Ok(0) => {}
        Ok(_) => return skip("the PNG image data is longer than the header allows"),
        Err(_) => return skip("the PNG image data is corrupt"),
    }
    drop(compressed);
    context.check_deadline()?;
    let opaque = alpha.iter().all(|&value| value == 255);
    let alpha = if has_alpha && !opaque {
        Some(zlib(&alpha)?)
    } else {
        None
    };
    let image = Image {
        width: dst_w,
        height: dst_h,
        color: if out_channels == 3 {
            ColorSpace::Rgb
        } else {
            ColorSpace::Gray
        },
        filter: Filter::Flate,
        data: zlib(&color)?,
        inverted: false,
        alpha,
        natural: (0.0, 0.0),
        form: None,
    };
    Ok((image, header.width, header.height))
}

fn parse_png_header(data: &[u8]) -> std::result::Result<PngHeader, Failure> {
    let width = be32(data, 0).unwrap_or(0);
    let height = be32(data, 4).unwrap_or(0);
    let (depth, color_type, compression, filter, interlace) =
        (data[8], data[9], data[10], data[11], data[12]);
    check_input_dimensions(width, height)?;
    if compression != 0 || filter != 0 {
        return skip("the PNG file uses an unknown compression or filter method");
    }
    if interlace > 1 {
        return skip(format!(
            "the PNG file uses an unknown interlace method {interlace}"
        ));
    }
    let valid = match color_type {
        0 => matches!(depth, 1 | 2 | 4 | 8 | 16),
        3 => matches!(depth, 1 | 2 | 4 | 8),
        2 | 4 | 6 => matches!(depth, 8 | 16),
        _ => false,
    };
    if !valid {
        return skip(format!(
            "the PNG file has color type {color_type} with bit depth {depth}"
        ));
    }
    Ok(PngHeader {
        width,
        height,
        depth,
        color_type,
        interlace,
    })
}

/// Returns the initial buffer size for decompressed data. A truncated or
/// corrupt file stops early, so the buffer does not reserve `expected`
/// bytes before the data is there.
fn inflate_reserve(compressed: usize, expected: usize) -> usize {
    expected
        .min(compressed.saturating_mul(4))
        .min(INFLATE_RESERVE)
}

/// Reverses the PNG filter of one row in place.
fn unfilter(
    filter: u8,
    current: &mut [u8],
    previous: Option<&[u8]>,
    step: usize,
) -> std::result::Result<(), Failure> {
    let above = |index: usize| {
        previous
            .and_then(|row| row.get(index).copied())
            .unwrap_or(0)
    };
    match filter {
        0 => {}
        1 => {
            for index in step..current.len() {
                current[index] = current[index].wrapping_add(current[index - step]);
            }
        }
        2 => {
            if let Some(row) = previous {
                for (value, up) in current.iter_mut().zip(row) {
                    *value = value.wrapping_add(*up);
                }
            }
        }
        3 => {
            for index in 0..current.len() {
                let left = if index >= step {
                    current[index - step]
                } else {
                    0
                };
                let mean = (u16::from(left) + u16::from(above(index))) / 2;
                current[index] = current[index].wrapping_add(mean as u8);
            }
        }
        4 => {
            for index in 0..current.len() {
                let (left, corner) = if index >= step {
                    (current[index - step], above(index - step))
                } else {
                    (0, 0)
                };
                current[index] = current[index].wrapping_add(paeth(left, above(index), corner));
            }
        }
        _ => return skip(format!("the PNG file has the unknown row filter {filter}")),
    }
    Ok(())
}

fn paeth(left: u8, above: u8, corner: u8) -> u8 {
    let estimate = i16::from(left) + i16::from(above) - i16::from(corner);
    let to_left = (estimate - i16::from(left)).abs();
    let to_above = (estimate - i16::from(above)).abs();
    let to_corner = (estimate - i16::from(corner)).abs();
    if to_left <= to_above && to_left <= to_corner {
        left
    } else if to_above <= to_corner {
        above
    } else {
        corner
    }
}

/// Returns sample `index` of a row at the bit depth of the file.
fn sample(row: &[u8], index: usize, depth: u8) -> u16 {
    match depth {
        16 => u16::from_be_bytes([
            row.get(2 * index).copied().unwrap_or(0),
            row.get(2 * index + 1).copied().unwrap_or(0),
        ]),
        8 => u16::from(row.get(index).copied().unwrap_or(0)),
        _ => {
            let depth = usize::from(depth);
            let bit = index * depth;
            let shift = 8usize.saturating_sub(depth + bit % 8);
            u16::from((row.get(bit / 8).copied().unwrap_or(0) >> shift) & ((1u8 << depth) - 1))
        }
    }
}

/// Scales a sample to 8 bits.
fn to_8_bits(value: u16, depth: u8) -> u8 {
    match depth {
        16 => (value >> 8) as u8,
        8 => value as u8,
        _ => (u32::from(value) * 255)
            .checked_div((1u32 << depth.min(16)).saturating_sub(1))
            .unwrap_or(0) as u8,
    }
}

/// Appends the 8-bit color samples and the alpha samples of one row.
fn convert_row(
    row: &[u8],
    header: &PngHeader,
    row_width: usize,
    palette: Option<&[u8]>,
    transparency: Option<&[u8]>,
    color: &mut Vec<u8>,
    mut alpha: Option<&mut Vec<u8>>,
) -> std::result::Result<(), Failure> {
    let depth = header.depth;
    let channels = header.channels();
    let key = |offset: usize| transparency.and_then(|data| be16(data, offset));
    for x in 0..row_width {
        let base = x * channels;
        let opacity = match header.color_type {
            0 => {
                let gray = sample(row, base, depth);
                color.push(to_8_bits(gray, depth));
                if key(0) == Some(gray) { 0 } else { 255 }
            }
            2 => {
                let rgb = [0, 1, 2].map(|channel| sample(row, base + channel, depth));
                color.extend(rgb.map(|value| to_8_bits(value, depth)));
                let keys = [key(0), key(2), key(4)];
                if keys.iter().zip(rgb).all(|(key, value)| *key == Some(value)) {
                    0
                } else {
                    255
                }
            }
            3 => {
                let index = usize::from(sample(row, base, depth));
                let entries = palette.unwrap_or_default();
                let Some(entry) = entries.get(index * 3..index * 3 + 3) else {
                    return skip("the PNG file uses a color outside its palette");
                };
                color.extend_from_slice(entry);
                transparency
                    .and_then(|table| table.get(index).copied())
                    .unwrap_or(255)
            }
            4 => {
                color.push(to_8_bits(sample(row, base, depth), depth));
                to_8_bits(sample(row, base + 1, depth), depth)
            }
            _ => {
                let rgb = [0, 1, 2].map(|channel| sample(row, base + channel, depth));
                color.extend(rgb.map(|value| to_8_bits(value, depth)));
                to_8_bits(sample(row, base + 3, depth), depth)
            }
        };
        if let Some(alpha) = alpha.as_deref_mut() {
            alpha.push(opacity);
        }
    }
    Ok(())
}

/// Compresses bytes with zlib. The output depends on the input only.
fn zlib(bytes: &[u8]) -> std::result::Result<Vec<u8>, Failure> {
    deflate(bytes).map_or_else(|_| skip("the image data did not compress"), Ok)
}

/// Compresses bytes with zlib at the default level. The output depends on
/// the input only.
pub(super) fn deflate(bytes: &[u8]) -> std::io::Result<Vec<u8>> {
    let mut encoder = ZlibEncoder::new(
        Vec::with_capacity(bytes.len() / 2 + 64),
        Compression::default(),
    );
    encoder.write_all(bytes)?;
    encoder.finish()
}

// Size.

/// Returns the width and the height that the attributes of an image ask
/// for, in points. `content` is the width and the height of the page
/// content area, for percentages. A missing dimension keeps the aspect
/// ratio, and no dimension gives the natural size. Each side is at most
/// [`MAX_POINTS`], with the same aspect ratio.
pub(super) fn requested_size(attr: &Attr, natural: (f64, f64), content: (f64, f64)) -> (f64, f64) {
    let attribute = |name: &str, whole: f64| {
        attr.attributes
            .iter()
            .find(|(key, _)| key == name)
            .and_then(|(_, value)| attribute_length(value, whole))
    };
    let (natural_w, natural_h) = (natural.0.max(0.01), natural.1.max(0.01));
    let ratio = natural_h / natural_w;
    let size = match (
        attribute("width", content.0),
        attribute("height", content.1),
    ) {
        (Some(w), Some(h)) => (w, h),
        (Some(w), None) => (w, w * ratio),
        (None, Some(h)) => (h / ratio, h),
        (None, None) => (natural_w, natural_h),
    };
    fit(size, MAX_POINTS, MAX_POINTS)
}

/// Reads an image dimension: a length with a unit, a percentage of
/// `whole`, or a number of pixels at 96 pixels for each inch. The result
/// is at most [`MAX_POINTS`].
fn attribute_length(value: &str, whole: f64) -> Option<f64> {
    let value = value.trim();
    let points = if let Some(percent) = value.strip_suffix('%') {
        percent.trim().parse::<f64>().ok()? / 100.0 * whole
    } else if let Ok(pixels) = value.parse::<f64>() {
        pixels * 0.75
    } else {
        super::parse_points(value)?
    };
    (points.is_finite() && points > 0.0).then(|| points.min(MAX_POINTS))
}

/// Scales a size down to fit in `max_w` x `max_h`, with the same aspect
/// ratio. A size that fits stays the same. The result is always finite and
/// at least [`MIN_POINTS`] on each side: a side that is not a positive
/// number counts as [`MIN_POINTS`], and a limit that is not a positive
/// number counts as [`MAX_POINTS`].
pub(super) fn fit((w, h): (f64, f64), max_w: f64, max_h: f64) -> (f64, f64) {
    let positive = |value: f64| value.is_finite() && value > 0.0;
    let side = |value: f64| if positive(value) { value } else { MIN_POINTS };
    let limit = |value: f64| {
        if positive(value) {
            value.min(MAX_POINTS)
        } else {
            MAX_POINTS
        }
    };
    let (w, h) = (side(w), side(h));
    let scale = (limit(max_w) / w).min(limit(max_h) / h).min(1.0);
    ((w * scale).max(MIN_POINTS), (h * scale).max(MIN_POINTS))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unfilters_each_png_filter_type() {
        let previous = [10u8, 20, 30, 40];
        let mut sub = [1u8, 2, 3, 4];
        unfilter(1, &mut sub, Some(&previous), 1).ok();
        assert_eq!(sub, [1, 3, 6, 10]);
        let mut up = [1u8, 2, 3, 4];
        unfilter(2, &mut up, Some(&previous), 1).ok();
        assert_eq!(up, [11, 22, 33, 44]);
        let mut average = [1u8, 2, 3, 4];
        unfilter(3, &mut average, Some(&previous), 1).ok();
        assert_eq!(average, [6, 15, 25, 36]);
        let mut paeth_row = [1u8, 2, 3, 4];
        unfilter(4, &mut paeth_row, Some(&previous), 1).ok();
        assert_eq!(paeth_row, [11, 22, 33, 44]);
        assert!(unfilter(5, &mut [0u8], None, 1).is_err());
        assert_eq!(paeth(10, 20, 15), 15);
    }

    #[test]
    fn reads_samples_at_each_depth() {
        assert_eq!(sample(&[0b1011_0000], 2, 1), 1);
        assert_eq!(sample(&[0b1110_0100], 1, 2), 2);
        assert_eq!(sample(&[0xAB], 1, 4), 0xB);
        assert_eq!(sample(&[0x12, 0x34], 0, 16), 0x1234);
        assert_eq!(to_8_bits(1, 1), 255);
        assert_eq!(to_8_bits(2, 2), 170);
        assert_eq!(to_8_bits(0xABCD, 16), 0xAB);
    }

    #[test]
    fn reads_size_attributes() {
        let attr = |pairs: &[(&str, &str)]| {
            Attr::new(
                "",
                vec![],
                pairs
                    .iter()
                    .map(|(key, value)| ((*key).into(), (*value).into()))
                    .collect(),
            )
        };
        let natural = (200.0, 100.0);
        let content = (400.0, 600.0);
        assert_eq!(requested_size(&attr(&[]), natural, content), (200.0, 100.0));
        assert_eq!(
            requested_size(&attr(&[("width", "1in")]), natural, content),
            (72.0, 36.0)
        );
        assert_eq!(
            requested_size(&attr(&[("height", "50%")]), natural, content),
            (600.0, 300.0)
        );
        assert_eq!(
            requested_size(
                &attr(&[("width", "100"), ("height", "2cm")]),
                natural,
                content
            ),
            (75.0, 72.0 / 2.54 * 2.0)
        );
        assert_eq!(
            requested_size(&attr(&[("width", "huge")]), natural, content),
            natural
        );
        assert_eq!(fit((800.0, 400.0), 400.0, 1000.0), (400.0, 200.0));
        assert_eq!(fit((100.0, 50.0), 400.0, 1000.0), (100.0, 50.0));
    }

    #[test]
    fn extreme_sizes_stay_finite_and_bounded() {
        let attr = |key: &str, value: &str| Attr::new("", vec![], vec![(key.into(), value.into())]);
        let natural = (10.0, 20.0);
        let content = (468.0, 648.0);
        for (key, value) in [
            ("width", "1e308"),
            ("height", "1e308"),
            ("width", "inf"),
            ("width", "-5"),
            ("height", "0"),
            ("width", "NaN"),
            ("width", "1e308%"),
        ] {
            let (w, h) = requested_size(&attr(key, value), natural, content);
            assert!(w.is_finite() && h.is_finite(), "{key}={value}: {w} x {h}");
            assert!((MIN_POINTS..=MAX_POINTS).contains(&w), "{key}={value}: {w}");
            assert!((MIN_POINTS..=MAX_POINTS).contains(&h), "{key}={value}: {h}");
        }
        // A huge width keeps the aspect ratio of the image.
        assert_eq!(
            requested_size(&attr("width", "1e308"), natural, content),
            (7200.0, 14_400.0)
        );
        for size in [
            (f64::INFINITY, 10.0),
            (f64::NAN, f64::NAN),
            (0.0, 0.0),
            (-1.0, 5.0),
            (1e308, 1e308),
        ] {
            let (w, h) = fit(size, 468.0, 648.0);
            assert!(w.is_finite() && h.is_finite() && w >= MIN_POINTS && h >= MIN_POINTS);
            assert!(w <= 468.0 && h <= 648.0, "{size:?}: {w} x {h}");
        }
        let (w, h) = fit((100.0, 50.0), f64::NAN, 0.0);
        assert_eq!((w, h), (100.0, 50.0));
    }

    #[test]
    fn inflate_reserves_little_for_a_short_stream() {
        assert_eq!(inflate_reserve(2, 33_521_664), 8);
        assert_eq!(inflate_reserve(1 << 20, 33_521_664), INFLATE_RESERVE);
        assert_eq!(inflate_reserve(1 << 20, 100), 100);
    }

    #[test]
    fn jpeg_decode_propagates_deadline_stop_instead_of_pdfa_cmyk_or_skip() {
        // Build a valid 4-component CMYK JPEG (with SOF0 + SOS) so `parse_jpeg` succeeds
        // and `decode()` enters `image_decode::decode_jpeg`.
        let mut cmyk = vec![0xFF, 0xD8];
        cmyk.extend_from_slice(&[
            0xFF, 0xC0, 0x00, 0x14, 0x08, 0x00, 0x08, 0x00, 0x08, 0x04, 0x01, 0x11, 0x00, 0x02,
            0x11, 0x00, 0x03, 0x11, 0x00, 0x04, 0x11, 0x00,
        ]);
        cmyk.extend_from_slice(&[
            0xFF, 0xDA, 0x00, 0x0E, 0x04, 0x01, 0x00, 0x02, 0x00, 0x03, 0x00, 0x04, 0x00, 0x00,
            0x3F, 0x00, 0x00, 0xFF, 0xD9,
        ]);
        let mut ctx = Context::pure();
        let cancel = weavon_core::CancelToken::new();
        cancel.cancel();
        ctx.set_cancel_token(Some(cancel));
        let budget = Budget::new(cmyk.len(), WORK_FLOOR, WORK_FLOOR);
        let mut work = 0usize;
        let err = decode(cmyk, true, &ctx, budget, &mut work)
            .expect_err("cancelled context must fail decode");
        assert!(
            matches!(*err.0, FailureKind::Stop(_)),
            "deadline/cancel error from decode_jpeg must propagate FailureKind::Stop"
        );
    }
}
