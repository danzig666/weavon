//! The embedded PDF engine (ADR 31).
//!
//! The engine writes PDF 1.7 directly from the AST. It needs no TeX
//! installation, so it also works with a sandboxed host. It embeds subsets
//! of the TrueType fonts Arimo and Cousine (metric-compatible with
//! Helvetica and Courier) as CID fonts with Unicode maps, so each script
//! that a font has shows correctly. In native mode, the font packs and the
//! font files that the metadata names extend the fonts.
//!
//! The page content streams are compressed with zlib. JPEG and PNG images
//! go into the file as image objects, and SVG images as vector form
//! XObjects. TeX math is laid out with the embedded fonts and drawn as
//! glyphs, rules and paths. The file is tagged for PDF/UA-1 and by default
//! claims PDF/A-2u: it has a structure tree, marked content, the document
//! language, the sRGB output intent and XMP metadata.

mod css;
pub(crate) mod font;
mod hyphen;
mod image;
mod image_decode;
mod inline_html;
mod knuth_plass;
mod latex_boundary;
mod layout;
mod math;
mod pack_coverage;
mod page_import;
mod pdf;
mod presets;
mod tags;

use std::fmt::Write as _;

use weavon_ast::{Block, Meta, MetaValue, Pandoc};
use weavon_core::shared::{stringify, stringify_meta};
use weavon_core::templates::Val;
use weavon_core::{
    CaptionPosition, Context, Diagnostic, HighlightMethod, LoadedFile, Result, WriterOptions,
};
use weavon_font::{Direction, reorder_bidi};
use weavon_highlight::{MAX_THEME_BYTES, Registry, Style as HighlightStyle};

pub use presets::{PdfFallbackMode, PdfPreset, PdfStandard};

use font::{Font, FontFile, Fonts, Role};
use latex_boundary::Macros;

/// Maximum cumulative indirect objects copied across all external prepended/appended PDFs.
const MAX_ASSEMBLY_OBJECTS: usize = 65_536;

/// Maximum byte budget (64 MiB) allowed for external prepended/appended PDFs and standalone compliance checks.
pub const MAX_ASSEMBLY_BYTES: usize = 64 << 20;

/// Default maximum page count of the embedded PDF engine.
pub const DEFAULT_EMBEDDED_MAX_PAGES: usize = 1000;

/// Hard upper bound on the embedded PDF page limit (`-V pdf-max-pages=N`).
pub const MAX_EMBEDDED_MAX_PAGES: usize = 10_000;

/// Legal Bates page numbering specification (prefix + zero-padded starting integer).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BatesSpec {
    /// Text before the numeric sequence (for example `"CASE-"`).
    pub prefix: String,
    /// Starting page number (for example `1` for `"CASE-000001"`).
    pub start: u64,
    /// Minimum zero-padded digit width (for example `6` for `"CASE-000001"`).
    pub width: usize,
}

impl BatesSpec {
    /// Parses a Bates specification such as `"CASE-000001"` or `"EXH-0001"`.
    ///
    /// Requires at least one trailing ASCII digit. Returns `None` if the text
    /// has no trailing digits or overflows `u64`.
    pub fn parse(spec: &str) -> Option<Self> {
        let trimmed = spec.trim();
        if trimmed.is_empty() {
            return None;
        }
        let digit_start = trimmed
            .bytes()
            .rposition(|b| !b.is_ascii_digit())
            .map_or(0, |pos| pos + 1);
        let digits = &trimmed[digit_start..];
        if digits.is_empty() {
            return None;
        }
        let start = digits.parse::<u64>().ok()?;
        Some(BatesSpec {
            prefix: trimmed[..digit_start].to_owned(),
            start,
            width: digits.len(),
        })
    }

    /// Formats the Bates stamp for the 0-based `page_index`.
    pub fn format_page(&self, page_index: usize) -> Option<String> {
        let num = self.start.checked_add(page_index as u64)?;
        Some(format!(
            "{}{:0width$}",
            self.prefix,
            num,
            width = self.width
        ))
    }
}

/// The error code of [`PdfFallbackMode::Document`]: the document has raw
/// LaTeX that only an external engine can typeset.
pub const PDF_FALLBACK_DOCUMENT_CODE: &str = "E_PDF_FALLBACK_DOCUMENT";

/// The size of each page.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum PageSize {
    /// US Letter, 612 x 792 points.
    #[default]
    Letter,
    /// ISO A4, 595.28 x 841.89 points.
    A4,
    /// A width and a height in points (1/72 inch).
    Custom {
        /// The page width in points.
        width_pt: f64,
        /// The page height in points.
        height_pt: f64,
    },
}

impl PageSize {
    /// Reads a page size name or two lengths.
    ///
    /// The names are `letter`, `a4`, `a3`, `a5` and `legal`, with an
    /// optional `paper` suffix, for example `a4paper`. Two lengths make a
    /// custom size, for example `210mm x 297mm` or `6in,9in`. The units are
    /// `pt`, `bp`, `mm`, `cm`, `in` and `px`. A length with no unit is in
    /// points. Returns `None` for other text.
    pub fn parse(text: &str) -> Option<Self> {
        let name = text.trim().to_ascii_lowercase();
        let name = name.strip_suffix("paper").unwrap_or(&name);
        match name {
            "letter" | "us-letter" | "usletter" => return Some(PageSize::Letter),
            "a4" => return Some(PageSize::A4),
            "a3" => return Some(custom(841.89, 1190.55)),
            "a5" => return Some(custom(419.53, 595.28)),
            "legal" => return Some(custom(612.0, 1008.0)),
            _ => {}
        }
        let compact: String = name.chars().filter(|c| !c.is_whitespace()).collect();
        let (width, height) = compact
            .split_once(',')
            .or_else(|| compact.split_once('*'))
            .or_else(|| compact.split_once('x'))?;
        let width_pt = parse_length(width)?;
        let height_pt = parse_length(height)?;
        Some(PageSize::Custom {
            width_pt,
            height_pt,
        })
    }

    /// Returns the width and the height in points.
    pub fn dimensions(&self) -> (f64, f64) {
        match *self {
            PageSize::Letter => (612.0, 792.0),
            PageSize::A4 => (595.28, 841.89),
            PageSize::Custom {
                width_pt,
                height_pt,
            } => (width_pt, height_pt),
        }
    }

    /// Returns a landscape orientation of this page size (width >= height).
    pub fn landscape(self) -> Self {
        let (w, h) = self.dimensions();
        if w < h {
            PageSize::Custom {
                width_pt: h,
                height_pt: w,
            }
        } else {
            self
        }
    }
}

fn custom(width_pt: f64, height_pt: f64) -> PageSize {
    PageSize::Custom {
        width_pt,
        height_pt,
    }
}

/// Reads a length such as `1in`, `2.5cm` or `11pt` and returns points.
fn parse_length(text: &str) -> Option<f64> {
    parse_points(text).filter(|points| *points > 0.0)
}

/// Reads a margin. A margin can be zero, for example `0` or `0pt`.
fn parse_margin(text: &str) -> Option<f64> {
    parse_points(text).filter(|points| *points >= 0.0)
}

fn parse_points(text: &str) -> Option<f64> {
    let text = text.trim();
    let split = text
        .find(|c: char| c.is_ascii_alphabetic())
        .unwrap_or(text.len());
    let (number, unit) = text.split_at(split);
    let number: f64 = number.trim().parse().ok()?;
    let factor = match unit.trim() {
        "" | "pt" | "bp" => 1.0,
        "mm" => 72.0 / 25.4,
        "cm" => 72.0 / 2.54,
        "in" => 72.0,
        "px" => 0.75,
        _ => return None,
    };
    let points = number * factor;
    points.is_finite().then_some(points)
}

/// The settings of the embedded PDF engine.
#[derive(Clone, Debug, PartialEq)]
pub struct EmbeddedPdfOptions {
    /// The page size. The default is [`PageSize::Letter`].
    pub page_size: PageSize,
    /// The margin on each side of the page, in points. The default is 72
    /// (one inch).
    pub margin_pt: f64,
    /// The body font size in points. The default is 11.
    pub font_size_pt: f64,
    /// The distance between two baselines, as a multiple of the font size.
    /// The default is 1.4.
    pub line_height: f64,
    /// Whether each page shows its number at the bottom. The default is
    /// `true`.
    pub page_numbers: bool,
    /// The largest number of pages (`1..=10000`). A longer document gives an
    /// error. The default is 1000.
    pub max_pages: usize,
    /// A preset for the settings that keep their default value. `None`
    /// uses the `pdf-preset` metadata field, if any.
    pub preset: Option<PdfPreset>,
    /// The standards that the PDF claims. `None` uses the `pdf-standard`
    /// metadata field, or else PDF/A-2u and PDF/UA-1.
    pub standards: Option<Vec<PdfStandard>>,
    /// What to do with raw LaTeX that the engine cannot typeset. `None`
    /// uses the trusted mode of the context
    /// ([`Context::trusted_pdf_fallback`]), or else
    /// [`PdfFallbackMode::Off`]. The `pdf-fallback` metadata field never
    /// enables an external engine.
    pub fallback: Option<PdfFallbackMode>,
    /// The number of body columns: 1 or 2. The default is 1.
    pub columns: usize,
    /// The text at the left of the page header. `{page}`, `{pages}` and
    /// `{title}` become the page number, the page count and the title.
    pub header_left: Option<String>,
    /// The text at the right of the page header.
    pub header_right: Option<String>,
    /// The text at the left of the page footer.
    pub footer_left: Option<String>,
    /// The text at the right of the page footer.
    pub footer_right: Option<String>,
    /// A style sheet (see the `css` module of the engine). `None` uses the
    /// `pdf-css` metadata field: CSS text, or in native mode the path of a
    /// `.css` file.
    pub css: Option<String>,
    /// External PDF byte buffers to prepend BEFORE the generated body pages.
    pub prepend_pdfs: Vec<Vec<u8>>,
    /// External PDF byte buffers to append AFTER the generated body pages.
    pub append_pdfs: Vec<Vec<u8>>,
    /// Diagonal translucent watermark text stamped across every page.
    pub watermark: Option<String>,
    /// Legal Bates numbering specification (e.g. `"CASE-000001"`).
    pub bates: Option<String>,
    /// Whether to render a Table of Contents block. The default is `false`.
    pub table_of_contents: bool,
    /// Maximum heading depth included in the Table of Contents (1..=6). The default is 3.
    pub toc_depth: usize,
    /// Whether to prefix headings with section numbers. The default is `false`.
    pub number_sections: bool,
    /// Starting offsets for section numbering levels (e.g. `[2, 1]`).
    pub number_offset: Vec<i64>,
    /// Position of table captions (`CaptionAbove` or `CaptionBelow`).
    pub table_caption_position: CaptionPosition,
    /// Position of figure captions (`CaptionAbove` or `CaptionBelow`).
    pub figure_caption_position: CaptionPosition,
    /// Whether to render a List of Figures when figures exist. The default is `false`.
    pub list_of_figures: bool,
    /// Whether to render a List of Tables when captioned tables exist. The default is `false`.
    pub list_of_tables: bool,
    /// Syntax highlighting style name (`"pygments"`, `"tango"`, `"kate"`,
    /// `"monochrome"`, `"zenburn"`, `"breezedark"`, `"espresso"`, `"haddock"`,
    /// or a KDE `.theme` path). `None` disables syntax highlighting.
    pub highlight_style: Option<String>,
    /// Pre-loaded KDE `.theme` file bytes when `highlight_style` names a theme file.
    pub highlight_theme: Option<LoadedFile>,
    /// Additional KDE XML syntax definition files for code block highlighting.
    pub syntax_definitions: Vec<LoadedFile>,
}

impl Default for EmbeddedPdfOptions {
    fn default() -> Self {
        EmbeddedPdfOptions {
            page_size: PageSize::Letter,
            margin_pt: 72.0,
            font_size_pt: 11.0,
            line_height: 1.4,
            page_numbers: true,
            max_pages: DEFAULT_EMBEDDED_MAX_PAGES,
            preset: None,
            standards: None,
            fallback: None,
            columns: 1,
            header_left: None,
            header_right: None,
            footer_left: None,
            footer_right: None,
            css: None,
            prepend_pdfs: Vec::new(),
            append_pdfs: Vec::new(),
            watermark: None,
            bates: None,
            table_of_contents: false,
            toc_depth: 3,
            number_sections: false,
            number_offset: Vec::new(),
            table_caption_position: CaptionPosition::CaptionAbove,
            figure_caption_position: CaptionPosition::CaptionBelow,
            list_of_figures: false,
            list_of_tables: false,
            highlight_style: Some("pygments".to_owned()),
            highlight_theme: None,
            syntax_definitions: Vec::new(),
        }
    }
}

impl EmbeddedPdfOptions {
    /// Returns the preset settings with each setting of `self` that is
    /// not the default on top.
    fn over_preset(&self, preset: PdfPreset) -> Self {
        let base = EmbeddedPdfOptions::default();
        let mut out = preset.options();
        macro_rules! keep {
            ($($field:ident),*) => {
                $(if self.$field != base.$field {
                    out.$field = self.$field.clone();
                })*
            };
        }
        keep!(
            page_size,
            margin_pt,
            font_size_pt,
            line_height,
            page_numbers,
            max_pages,
            standards,
            fallback,
            columns,
            header_left,
            header_right,
            footer_left,
            footer_right,
            css,
            prepend_pdfs,
            append_pdfs,
            watermark,
            bates,
            table_of_contents,
            toc_depth,
            number_sections,
            number_offset,
            table_caption_position,
            figure_caption_position,
            list_of_figures,
            list_of_tables,
            highlight_style,
            highlight_theme,
            syntax_definitions
        );
        out
    }
}

/// The document data for the title block and the PDF metadata.
#[derive(Clone, Debug, Default)]
struct DocInfo {
    title: Option<String>,
    subtitle: Option<String>,
    authors: Vec<String>,
    date: Option<String>,
    lang: String,
    abstract_override: Option<String>,
    abstract_title: Option<String>,
    toc_title: Option<String>,
}

impl DocInfo {
    fn from_meta(meta: &Meta) -> Self {
        let first = |name: &str| meta_texts(meta, name).into_iter().next();
        DocInfo {
            title: first("title"),
            subtitle: first("subtitle"),
            authors: meta_texts(meta, "author"),
            date: first("date"),
            lang: first("lang").unwrap_or_else(|| "en".to_owned()),
            abstract_override: None,
            abstract_title: first("abstract-title"),
            toc_title: first("toc-title"),
        }
    }
}

/// Returns the text of each value of a metadata field. Empty text does not
/// count.
fn meta_texts(meta: &Meta, name: &str) -> Vec<String> {
    let texts = match meta.0.get(name) {
        None | Some(MetaValue::MetaBool(_)) => Vec::new(),
        Some(MetaValue::MetaList(items)) => items
            .iter()
            .map(|item| stringify_meta(item).into_string())
            .collect(),
        Some(value) => vec![stringify_meta(value).into_string()],
    };
    clean_texts(texts)
}

/// Returns a metadata field as a string, including YAML booleans (`true`/`false`).
fn meta_flag(meta: &Meta, name: &str) -> Option<String> {
    match meta.0.get(name)? {
        MetaValue::MetaBool(flag) => Some(if *flag { "true" } else { "false" }.to_owned()),
        other => clean_texts(vec![stringify_meta(other).into_string()])
            .into_iter()
            .next(),
    }
}

/// Returns the text of each value of a template variable.
fn variable_texts(options: &WriterOptions, name: &str) -> Vec<String> {
    let simple = |value: &Val| match value {
        Val::Simple(doc) => Some(doc.render(None)),
        _ => None,
    };
    let texts = match options.variables.get(name) {
        Some(Val::List(items)) => items.iter().filter_map(simple).collect(),
        Some(value) => simple(value).into_iter().collect(),
        None => Vec::new(),
    };
    clean_texts(texts)
}

/// Returns a template variable as a string, including booleans (`true`/`false`).
fn variable_flag(options: &WriterOptions, name: &str) -> Option<String> {
    match options.variables.get(name)? {
        Val::Bool(flag) => Some(if *flag { "true" } else { "false" }.to_owned()),
        Val::Simple(doc) => clean_texts(vec![doc.render(None)]).into_iter().next(),
        _ => None,
    }
}

fn clean_texts(texts: Vec<String>) -> Vec<String> {
    texts
        .into_iter()
        .map(|text| text.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|text| !text.is_empty())
        .collect()
}

use crate::{PdfResult, pdf_err};

#[cold]
#[inline(never)]
fn warn_help(context: &mut Context, code: &str, message: String, help: &str) {
    context.emit_diagnostic(Diagnostic::warning(code, message).with_help(help));
}

#[cold]
#[inline(never)]
fn warn_help_str(context: &mut Context, code: &str, message: &str, help: &str) {
    warn_help(context, code, message.to_owned(), help);
}

#[cold]
#[inline(never)]
fn invalid_max_pages_err() -> crate::BoxError {
    pdf_err(format!(
        "Invalid pdf-max-pages value: expected an integer from 1 to {MAX_EMBEDDED_MAX_PAGES}."
    ))
}

/// Parses and validates a `pdf-max-pages` value (`1..=MAX_EMBEDDED_MAX_PAGES`).
fn parse_pdf_max_pages(raw: &str) -> PdfResult<usize> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return Err(pdf_err(format!(
            "Invalid pdf-max-pages value '{trimmed}': expected an integer from 1 to {MAX_EMBEDDED_MAX_PAGES}."
        )));
    }
    trimmed
        .parse::<usize>()
        .ok()
        .filter(|pages| (1..=MAX_EMBEDDED_MAX_PAGES).contains(pages))
        .ok_or_else(|| {
            pdf_err(format!(
                "Invalid pdf-max-pages value '{trimmed}': must be from 1 to {MAX_EMBEDDED_MAX_PAGES}."
            ))
        })
}

/// Parses the caller-supplied `pdf-max-pages` template variable.
///
/// Repeated `-V pdf-max-pages=...` flags accumulate as a [`Val::List`], so the
/// last value wins.
fn parse_pdf_max_pages_val(value: &Val) -> PdfResult<usize> {
    match value {
        Val::Simple(doc) => parse_pdf_max_pages(&doc.render(None)),
        Val::List(items) => match items.last() {
            Some(Val::Simple(doc)) => parse_pdf_max_pages(&doc.render(None)),
            _ => Err(invalid_max_pages_err()),
        },
        _ => Err(invalid_max_pages_err()),
    }
}

/// Writes a document as PDF with the embedded engine.
///
/// The title block and the PDF metadata come from the `title`, `subtitle`,
/// `author`, `date` and `lang` metadata fields. When
/// [`Context::source_date_epoch`] gives a time, the dates and the file
/// identifier come from that time and the content only, so two runs give
/// the same bytes.
///
/// The function returns an error for invalid options, when the document
/// needs more than `max_pages` pages, when the output is larger than
/// `context.limits.max_output_size`, and when the conversion deadline
/// passes. A raw LaTeX block with commands that the engine cannot typeset
/// gives the diagnostic `W_PDF_UNSUPPORTED_RAW_LATEX`, or with
/// [`PdfFallbackMode::Fragment`] compiles with an external LaTeX engine
/// and imports as a vector figure. [`PdfFallbackMode::Document`] gives an
/// error with the code [`PDF_FALLBACK_DOCUMENT_CODE`] instead.
///
/// The metadata field `pdf-fallback` gives the warning
/// `W_PDF_FALLBACK_UNTRUSTED` and has no effect: only
/// [`EmbeddedPdfOptions::fallback`] and [`Context::trusted_pdf_fallback`]
/// enable an external LaTeX engine. The metadata fields `pdf-preset`,
/// `pdf-standard`, `pdf-css`, `pdf-columns` and `header-includes` (geometry, packages and
/// `\newcommand` macros) apply when the options leave them open. In native
/// mode, `mainfont`, `monofont`, `CJKmainfont` and `pdf-font` paths of
/// `.ttf`, `.otf`, `.ttc` and `.otc` files (with an optional `#N` face index
/// for a collection) and the font packs of the user data directory extend
/// the fonts. A
/// glyph that no font has gives `W_PDF_GLYPH_MISSING`, a script that needs
/// a complex shaper gives `W_PDF_SCRIPT_NEEDS_SHAPER`, a formula that does
/// not lay out gives `W_PDF_MATH_FALLBACK`, and raw HTML that the engine
/// does not style gives `W_PDF_RAW_HTML_IGNORED`.
///
/// Images load from the media bag, from `data:` URIs and through the host,
/// with the resource path and `context.limits.max_resource_size`. A
/// sandboxed host gets no network images. An image that does not load, or
/// that is not a JPEG, PNG, GIF, WebP or TIFF image the engine reads, gives
/// the diagnostic `W_PDF_IMAGE_FALLBACK`, and the PDF shows its alt text.
/// TIFF images show their first page; BigTIFF, old-style JPEG, uncompressed
/// YCbCr and CIE Lab TIFF images are not read.
/// An SVG image becomes a vector form XObject; an SVG feature that the
/// engine does not draw gives `W_SVG_FEATURE_UNSUPPORTED`.
/// The limits are 8192 pixels for each side and 128 MiB of decoded data for
/// each image (a larger image is scaled down), and 256 different images.
/// The images of a document may store 256 MiB, or 16 times the size of
/// their files, in the PDF, and decode 512 MiB, or 128 times the size of
/// their files. One image may decode 385 MiB, enough for any image within
/// the size limit, or 128 times the size of its file: a small file that
/// claims a huge image, a decompression bomb, falls back before it decodes. The `width` and `height` attributes set the image
/// size. An image without them has its natural size at its own resolution,
/// or at 72 dpi.
///
/// ```
/// use weavon_ast::{Block, Inline, Pandoc};
/// use weavon_core::Context;
/// use weavon_pdf::{EmbeddedPdfOptions, write_embedded_pdf};
///
/// let doc = Pandoc {
///     meta: Default::default(),
///     blocks: vec![Block::Para(vec![Inline::Str("Hello".into())])],
/// };
/// let pdf = write_embedded_pdf(&doc, &EmbeddedPdfOptions::default(), &mut Context::pure())?;
/// assert!(pdf.starts_with(b"%PDF-1.7"));
/// # Ok::<(), weavon_core::Error>(())
/// ```
pub fn write_embedded_pdf(
    doc: &Pandoc,
    options: &EmbeddedPdfOptions,
    context: &mut Context,
) -> Result<Vec<u8>> {
    let lookup = |name: &str| meta_texts(&doc.meta, name);
    let flag = |name: &str| meta_flag(&doc.meta, name);
    let preset = options.preset.or_else(|| {
        lookup("pdf-preset")
            .first()
            .and_then(|text| PdfPreset::parse(text))
    });
    let options = match preset {
        Some(preset) => options.over_preset(preset),
        None => options.clone(),
    };
    let header = header_includes(doc, None);
    Ok(render(
        doc,
        &options,
        preset,
        &DocInfo::from_meta(&doc.meta),
        &lookup,
        &flag,
        &header,
        context,
    )?)
}

/// Writes a document as PDF with the embedded engine and settings from the
/// writer options.
///
/// The settings come from the template variables first and then from the
/// metadata: `pdf-preset`, `papersize`, `margin` (or a `margin=` entry of `geometry`),
/// `fontsize`, `pagestyle` (`empty` removes the page numbers), `title`,
/// `subtitle`, `author`, `date` and `lang`. A value that the engine cannot
/// read, for example `fontsize: big`, keeps the default. A value that the
/// engine reads but that is out of range, for example `fontsize: 2pt` or a
/// margin that leaves less than 72 points for the content, returns an error.
/// The `pdf-max-pages` template variable (`-V pdf-max-pages=N`, `1..=10000`)
/// overrides `max_pages` from caller-supplied variables only; document
/// metadata never overrides `max_pages`.
/// See [`write_embedded_pdf`] for the errors.
pub fn write_embedded_pdf_from_writer_options(
    doc: &Pandoc,
    writer_options: &WriterOptions,
    context: &mut Context,
) -> Result<Vec<u8>> {
    write_embedded_pdf_from_writer_options_with_assembly(
        doc,
        writer_options,
        Vec::new(),
        Vec::new(),
        context,
    )
}

/// Writes a document as PDF with the embedded engine, settings from the
/// writer options, and caller-supplied external PDF byte buffers to prepend
/// before and append after the generated body pages.
///
/// External PDF bytes are passed explicitly by the caller rather than read
/// from document metadata, preserving sandbox isolation.
pub fn write_embedded_pdf_from_writer_options_with_assembly(
    doc: &Pandoc,
    writer_options: &WriterOptions,
    prepend_pdfs: Vec<Vec<u8>>,
    append_pdfs: Vec<Vec<u8>>,
    context: &mut Context,
) -> Result<Vec<u8>> {
    let all = |name: &str| {
        let variables = variable_texts(writer_options, name);
        if variables.is_empty() {
            meta_texts(&doc.meta, name)
        } else {
            variables
        }
    };
    let first = |name: &str| all(name).into_iter().next();

    let preset = first("pdf-preset").and_then(|text| PdfPreset::parse(&text));
    let mut options = preset.map_or_else(EmbeddedPdfOptions::default, PdfPreset::options);
    options.prepend_pdfs = prepend_pdfs;
    options.append_pdfs = append_pdfs;
    options.table_of_contents = writer_options.table_of_contents;
    options.toc_depth = usize::try_from(writer_options.toc_depth.clamp(1, 6)).unwrap_or(3);
    options.number_sections = writer_options.number_sections;
    options.number_offset = writer_options.number_offset.clone();
    options.table_caption_position = writer_options.table_caption_position;
    options.figure_caption_position = writer_options.figure_caption_position;
    options.list_of_figures = writer_options.list_of_figures;
    options.list_of_tables = writer_options.list_of_tables;
    options.highlight_theme = writer_options.highlight_theme.clone();
    options.syntax_definitions = writer_options.syntax_definitions.clone();
    options.highlight_style = match &writer_options.highlight_method {
        HighlightMethod::None => None,
        HighlightMethod::Idiomatic => Some(
            writer_options
                .highlight_style
                .as_deref()
                .unwrap_or("pygments")
                .to_owned(),
        ),
        HighlightMethod::Style(style) => Some(style.as_str().to_owned()),
        HighlightMethod::Default => writer_options.highlight_style.as_deref().map(str::to_owned),
    };
    let mut explicit_papersize = false;
    if let Some(size_text) = first("papersize") {
        if let Some(size) = PageSize::parse(&size_text) {
            options.page_size = size;
            explicit_papersize = true;
        } else {
            warn_help(
                context,
                "W_PDF_PAPERSIZE_INVALID",
                format!(
                    "The embedded PDF engine does not recognize the papersize '{size_text}' and falls back to Letter."
                ),
                "Use letter, a4, a3, a5, legal, or two dimensions such as 210mm x 297mm.",
            );
        }
    }
    let mut geometry_margin = None;
    let mut geometry_landscape = false;
    for entry in all("geometry") {
        for part in entry.split(',') {
            let part = part.trim();
            if part.is_empty() {
                continue;
            }
            if let Some(margin) = part.strip_prefix("margin=").and_then(parse_margin) {
                if geometry_margin.is_none() {
                    geometry_margin = Some(margin);
                }
            } else if part.eq_ignore_ascii_case("landscape") {
                geometry_landscape = true;
            } else if part.eq_ignore_ascii_case("portrait") {
                geometry_landscape = false;
            } else if !explicit_papersize && let Some(size) = PageSize::parse(part) {
                options.page_size = size;
            }
        }
    }
    if geometry_landscape {
        options.page_size = options.page_size.landscape();
    }
    if let Some(margin) = first("margin")
        .and_then(|text| parse_margin(&text))
        .or(geometry_margin)
    {
        options.margin_pt = margin;
    }
    if let Some(size) = first("fontsize").and_then(|text| parse_length(&text)) {
        options.font_size_pt = size;
    }
    if first("pagestyle").as_deref() == Some("empty") {
        options.page_numbers = false;
    }
    if let Some(watermark) = first("pdf-watermark") {
        options.watermark = Some(watermark);
    }
    if let Some(bates) = first("pdf-bates") {
        options.bates = Some(bates);
    }
    // `pdf-max-pages` is a resource limit, so only caller-supplied template
    // variables (`-V pdf-max-pages=N`) may override it — never document YAML
    // metadata. This preserves sandbox isolation and keeps untrusted documents
    // within the default 1,000-page safety cap.
    if let Some(raw_max_pages) = writer_options.variables.get("pdf-max-pages") {
        options.max_pages = parse_pdf_max_pages_val(raw_max_pages)?;
    }

    let mut info = DocInfo::from_meta(&doc.meta);
    for (name, field) in [
        ("title", &mut info.title),
        ("subtitle", &mut info.subtitle),
        ("date", &mut info.date),
        ("abstract-title", &mut info.abstract_title),
        ("toc-title", &mut info.toc_title),
    ] {
        if let Some(text) = variable_texts(writer_options, name).into_iter().next() {
            *field = Some(text);
        }
    }
    if let Some(abs) = variable_texts(writer_options, "abstract")
        .into_iter()
        .next()
    {
        info.abstract_override = Some(abs);
    }
    let authors = variable_texts(writer_options, "author");
    if !authors.is_empty() {
        info.authors = authors;
    }
    if let Some(lang) = variable_texts(writer_options, "lang").into_iter().next() {
        info.lang = lang;
    }
    let flag =
        |name: &str| variable_flag(writer_options, name).or_else(|| meta_flag(&doc.meta, name));
    let header = header_includes(doc, Some(writer_options));
    Ok(render(
        doc, &options, preset, &info, &all, &flag, &header, context,
    )?)
}

/// Returns the LaTeX of the `header-includes` variable or metadata field.
fn header_includes(doc: &Pandoc, writer_options: Option<&WriterOptions>) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(options) = writer_options {
        let simple = |value: &Val| match value {
            Val::Simple(doc) => Some(doc.render(None)),
            _ => None,
        };
        match options.variables.get("header-includes") {
            Some(Val::List(items)) => out.extend(items.iter().filter_map(simple)),
            Some(value) => out.extend(simple(value)),
            None => {}
        }
    }
    if out.is_empty()
        && let Some(value) = doc.meta.0.get("header-includes")
    {
        latex_boundary::header_texts(value, &mut out);
    }
    out
}

/// Returns `true` for a path of a TrueType or OpenType font file.
/// The template variables and metadata fields that name font files for the
/// embedded engine, in the order of the fallback chain: `mainfont` (the
/// main face; a collection also gives its bold face), `monofont` (the
/// monospaced face), `CJKmainfont` and `pdf-font` (fallback faces).
pub const EMBEDDED_FONT_FIELDS: [&str; 4] = ["mainfont", "monofont", "CJKmainfont", "pdf-font"];

/// The font file extensions that the embedded engine reads.
const FONT_EXTENSIONS: [&str; 4] = [".ttf", ".otf", ".ttc", ".otc"];

/// Reads a font file value: a path that ends with `.ttf`, `.otf`, `.ttc`
/// or `.otc` (in any case), and for a collection an optional `#N` face
/// index, for example `msyh.ttc#1`. A value without such an extension, for
/// example the font name `Noto Serif`, is not a file.
fn font_file(value: &str) -> Option<FontFile> {
    let is_font = |path: &str| {
        let lower = path.to_ascii_lowercase();
        FONT_EXTENSIONS.iter().any(|ext| lower.ends_with(ext))
    };
    if let Some((path, index)) = value.rsplit_once('#')
        && !index.is_empty()
        && index.len() <= 5
        && index.bytes().all(|b| b.is_ascii_digit())
        && is_font(path)
        && let Ok(index) = index.parse()
    {
        return Some(FontFile {
            path: path.to_owned(),
            index: Some(index),
        });
    }
    is_font(value).then(|| FontFile {
        path: value.to_owned(),
        index: None,
    })
}

/// Returns the path of the font file that a value of one of
/// [`EMBEDDED_FONT_FIELDS`] names, as the embedded engine reads it: the
/// spaces are normalized and a `#N` face index is removed. Returns `None`
/// for a value that is not a font file, for example a font name.
///
/// A host that limits file access, such as the `--sandbox` host of the
/// command line, uses this function to permit the font files that the
/// caller names.
///
/// ```
/// use weavon_pdf::embedded_font_path;
///
/// assert_eq!(embedded_font_path("/fonts/msyh.ttc#1").as_deref(), Some("/fonts/msyh.ttc"));
/// assert_eq!(embedded_font_path("Noto Serif"), None);
/// ```
pub fn embedded_font_path(value: &str) -> Option<String> {
    let clean = clean_texts(vec![value.to_owned()]).into_iter().next()?;
    font_file(&clean).map(|file| file.path)
}

/// Returns the paths of the font packs that the embedded engine reads from
/// the user data folder (`<dir>/fonts/<pack>`), in fallback order.
pub fn embedded_font_pack_paths(user_data_dir: &str) -> Vec<String> {
    font::font_pack_paths(user_data_dir)
}

/// Reads the metadata settings of the new features and renders.
#[expect(
    clippy::too_many_arguments,
    reason = "render carries metadata and flag lookups separately"
)]
fn render(
    doc: &Pandoc,
    options: &EmbeddedPdfOptions,
    preset: Option<PdfPreset>,
    info: &DocInfo,
    lookup: &dyn Fn(&str) -> Vec<String>,
    flag: &dyn Fn(&str) -> Option<String>,
    header: &[String],
    context: &mut Context,
) -> PdfResult<Vec<u8>> {
    let mut options = options.clone();
    let native = context.compat_mode().is_native();
    let (mut standards, explicit_standards) = match &options.standards {
        Some(standards) => (standards.clone(), true),
        None => {
            let names = lookup("pdf-standard");
            let parsed: Vec<PdfStandard> = names
                .iter()
                .flat_map(|text| {
                    text.split([',', ' '])
                        .map(str::to_owned)
                        .collect::<Vec<_>>()
                })
                .filter(|name| !name.is_empty() && !name.eq_ignore_ascii_case("none"))
                .filter_map(|name| {
                    let standard = PdfStandard::parse(&name);
                    if standard.is_none() {
                        warn_help(
                            context,
                            "W_PDF_STANDARD_UNSUPPORTED",
                            format!(
                                "The embedded PDF engine does not support the standard {name}."
                            ),
                            "Use a-2b, a-2u or ua-1.",
                        );
                    }
                    standard
                })
                .collect();
            if names.is_empty() {
                (PdfStandard::defaults(), false)
            } else {
                (parsed, true)
            }
        }
    };
    let has_attachments = !options.prepend_pdfs.is_empty() || !options.append_pdfs.is_empty();
    if has_attachments {
        if explicit_standards && standards.contains(&PdfStandard::Ua1) {
            return Err(pdf_err(
                "PDF/UA-1 (--pdf-standard=ua-1) cannot be combined with --pdf-prepend or --pdf-append because imported pages do not preserve full /StructTreeRoot and /ParentTree remapping.",
            ));
        }
        if !explicit_standards {
            // Do not emit an invalid PDF/UA-1 claim when external pages are assembled.
            standards.retain(|std| *std != PdfStandard::Ua1);
        }
        warn_help_str(
            context,
            "W_PDF_ASSEMBLY_UNTAGGED",
            "PDF/UA-1 structure tags are omitted on assembled PDFs (--pdf-prepend/--pdf-append) because imported pages do not preserve full /StructTreeRoot remapping.",
            "Remove --pdf-prepend/--pdf-append when a tagged PDF/UA-1 document is required.",
        );
    }
    let fallback = options
        .fallback
        .or_else(|| {
            context
                .trusted_pdf_fallback()
                .and_then(PdfFallbackMode::parse)
        })
        .unwrap_or_else(|| {
            if !lookup("pdf-fallback").is_empty() {
                warn_help_str(
                    context,
                    "W_PDF_FALLBACK_UNTRUSTED",
                    "Document metadata cannot enable the external LaTeX fallback, so the engine ignores pdf-fallback.",
                    "Use --pdf-fallback=fragment or --pdf-fallback=document, or put pdf-fallback in a project config with --trust-config.",
                );
            }
            PdfFallbackMode::Off
        });

    let preamble = latex_boundary::preamble(header, doc, options.font_size_pt);
    for name in &preamble.unsupported {
        warn_help(
            context,
            "W_PDF_LATEX_PACKAGE_UNSUPPORTED",
            format!(
                "The embedded PDF engine does not support the LaTeX package {name} and skips it."
            ),
            "Use --pdf-fallback=document or an external engine, for example --pdf-engine=lualatex.",
        );
    }
    if fallback == PdfFallbackMode::Document && latex_boundary::needs_engine(doc, &preamble) {
        warn_help_str(
            context,
            "W_PDF_FALLBACK_DOCUMENT",
            "The document has raw LaTeX that the embedded PDF engine cannot typeset, so it needs an external LaTeX engine.",
            "Convert the document with --pdf-engine=lualatex, xelatex or pdflatex.",
        );
        return Err(pdf_err(format!(
            "{PDF_FALLBACK_DOCUMENT_CODE}: the document needs an external LaTeX engine."
        )));
    }
    let defaults = EmbeddedPdfOptions::default();
    if options.margin_pt == defaults.margin_pt
        && let Some(margin) = preamble.margin
    {
        options.margin_pt = margin;
    }
    if options.page_size == defaults.page_size
        && let Some(size) = preamble.page_size
    {
        options.page_size = size;
    }
    if preamble.landscape {
        options.page_size = options.page_size.landscape();
    }

    let mut css = options
        .css
        .clone()
        .or_else(|| lookup("pdf-css").into_iter().next())
        .unwrap_or_default();
    if native && !css.contains('{') && css.trim().to_ascii_lowercase().ends_with(".css") {
        let path = css.trim().to_owned();
        css = match context.read_file_limited(&path, 1 << 20) {
            Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
            Err(_) => {
                context.emit_diagnostic(Diagnostic::warning(
                    "W_PDF_CSS_UNAVAILABLE",
                    format!("The embedded PDF engine cannot read the style sheet {path}."),
                ));
                String::new()
            }
        };
    }
    for block in &doc.blocks {
        if let Block::RawBlock(b) = block
            && inline_html::is_html(&b.0.0)
            && let Some(start) = b.1.find("<style")
            && let Some(open) = b.1.get(start..).and_then(|s| s.find('>'))
            && let Some(end) = b.1.find("</style>")
            && let Some(inner) = b.1.get(start + open + 1..end)
        {
            css.push('\n');
            css.push_str(inner);
        }
    }
    let sheet = css::parse_sheet(&css);
    if let Some(size) = sheet.page_size {
        let (w, h) = size.dimensions();
        if w.is_finite()
            && (72.0..=14_400.0).contains(&w)
            && h.is_finite()
            && (72.0..=14_400.0).contains(&h)
        {
            options.page_size = size;
        }
    }
    if let Some(size) = sheet.body.font_size {
        options.font_size_pt = size.resolve(options.font_size_pt);
    }
    if let Some(height) = sheet.body.line_height {
        options.line_height = height;
    }
    if let Some(columns) = sheet.body.columns {
        options.columns = columns;
    }
    if let Some(columns) = lookup("pdf-columns")
        .into_iter()
        .chain(lookup("columns"))
        .find_map(|text| text.trim().parse::<usize>().ok())
    {
        options.columns = columns;
    }

    if !options.table_of_contents
        && flag("toc")
            .or_else(|| flag("table-of-contents"))
            .and_then(|v| css::parse_bool_flag(&v))
            == Some(true)
    {
        options.table_of_contents = true;
    }
    if !options.number_sections
        && flag("numbersections")
            .or_else(|| flag("number-sections"))
            .and_then(|v| css::parse_bool_flag(&v))
            == Some(true)
    {
        options.number_sections = true;
    }
    if let Some(depth) = lookup("toc-depth")
        .into_iter()
        .find_map(|text| text.trim().parse::<usize>().ok())
    {
        options.toc_depth = depth.clamp(1, 6);
    }

    let mut settings = settings(&options, &sheet.page.default)?;
    settings.highlight_style = load_highlight_style(
        options.highlight_style.as_deref(),
        options.highlight_theme.as_ref(),
        context,
    )?;
    if settings.highlight_style.is_some() && !options.syntax_definitions.is_empty() {
        let mut registry = Registry::embedded().clone();
        registry
            .add_definitions(
                options
                    .syntax_definitions
                    .iter()
                    .map(|file| (file.path.as_str(), &*file.bytes)),
            )
            .map_err(pdf_err)?;
        settings.highlight_registry = Some(registry);
    }
    settings.heading_break = preset.map_or(0, PdfPreset::heading_break);
    settings.fallback = fallback;
    settings.pdfa = standards
        .iter()
        .any(|standard| matches!(standard, PdfStandard::A2b | PdfStandard::A2u));
    settings.macros = preamble.macros.clone();
    settings.preamble = preamble.source.clone();
    settings.lang = hyphen::HyphenLang::from_bcp47(&info.lang);
    settings.dir = flag("dir")
        .as_deref()
        .and_then(css::parse_direction)
        .or(sheet.para.direction)
        .or(sheet.body.direction);
    settings.text_align = preset.map_or(layout::Align::Justify, PdfPreset::text_align);
    settings.hyphens = preset.map_or(hyphen::Hyphens::Auto, PdfPreset::hyphens);
    let default_microtype = preset.is_none_or(PdfPreset::microtype);
    settings.protrusion = default_microtype;
    settings.expansion = default_microtype;
    if let Some(align) = sheet.para.text_align.or(sheet.body.text_align) {
        settings.text_align = align;
    }
    if let Some(hyphens) = sheet.para.hyphens.or(sheet.body.hyphens) {
        settings.hyphens = hyphens;
    }
    if let Some(protrusion) = sheet.para.protrusion.or(sheet.body.protrusion) {
        settings.protrusion = protrusion;
    }
    if let Some(expansion) = sheet.para.expansion.or(sheet.body.expansion) {
        settings.expansion = expansion;
    }
    if let Some(align) = flag("text-align")
        .or_else(|| flag("pdf-align"))
        .and_then(|v| layout::Align::parse(&v))
    {
        settings.text_align = align;
    }
    if let Some(hyphens) = flag("hyphens")
        .or_else(|| flag("hyphenate"))
        .and_then(|v| hyphen::Hyphens::parse(&v))
    {
        settings.hyphens = hyphens;
    }
    if let Some(microtype) = flag("microtype")
        .or_else(|| flag("pdf-microtype"))
        .and_then(|v| css::parse_bool_flag(&v))
    {
        settings.protrusion = microtype;
        settings.expansion = microtype;
    }
    if let Some(protrusion) = flag("hanging-punctuation")
        .or_else(|| flag("protrusion"))
        .and_then(|v| css::parse_bool_flag(&v))
    {
        settings.protrusion = protrusion;
    }
    if let Some(expansion) = flag("font-expansion")
        .or_else(|| flag("expansion"))
        .and_then(|v| css::parse_bool_flag(&v))
    {
        settings.expansion = expansion;
    }
    if let Some(color) = sheet.body.color {
        settings.color = color;
    }
    for (style, rule) in settings.headings.iter_mut().zip(&sheet.headings) {
        let base = options.font_size_pt;
        if let Some(size) = rule.font_size {
            style.size = size.resolve(base);
            style.before = style.size * 0.9;
            style.after = style.size * 0.45;
        }
        if let Some(height) = rule.line_height {
            style.line_height = height;
        }
        if let Some(top) = rule.margin_top {
            style.before = top.resolve(style.size);
        }
        if let Some(bottom) = rule.margin_bottom {
            style.after = bottom.resolve(style.size);
        }
        if let Some(color) = rule.color {
            style.color = color;
        }
        if let Some(mono) = rule.mono {
            style.mono = mono;
        }
        if let Some(align) = rule.text_align {
            style.align = match align {
                layout::Align::Justify => layout::Align::Start,
                other => other,
            };
        }
        style.break_before = rule.break_before;
        style.break_after = rule.break_after;
        style.string_set = rule.string_set.clone();
    }
    settings.sheet = sheet;
    let title = info.title.clone().unwrap_or_default();
    let running = |text: &Option<String>| text.as_ref().map(|text| text.replace("{title}", &title));
    settings.header = [
        running(&options.header_left),
        running(&options.header_right),
    ];
    settings.footer = [
        running(&options.footer_left),
        running(&options.footer_right),
    ];

    let mut explicit = Vec::new();
    for name in EMBEDDED_FONT_FIELDS {
        let role = match name {
            "mainfont" => Role::Main,
            "monofont" => Role::Mono,
            _ => Role::Fallback,
        };
        for value in lookup(name) {
            if let Some(file) = font_file(&value) {
                explicit.push((role, file));
            } else if value.contains('/') || value.contains('\\') || value.starts_with('.') {
                explicit.push((
                    role,
                    FontFile {
                        path: value,
                        index: None,
                    },
                ));
            } else if font::is_bundled_core_family(role, &value) {
                // Already bundled as the engine's core font for this role (works under --sandbox).
            } else if let Some(resolved) = font::resolve_system_font_family(context, &value) {
                explicit.push((role, resolved));
            } else if native {
                let help = if context.host().is_sandboxed() {
                    "With --sandbox, pass a TrueType or OpenType font file path (for example `-V mainfont=/path/font.ttf`)."
                } else {
                    "Install the font or pass a TrueType/OpenType font file path (.ttf, .otf, .ttc, .otc)."
                };
                warn_help(
                    context,
                    "W_PDF_FONT_UNAVAILABLE",
                    format!(
                        "The embedded PDF engine cannot resolve {name}='{value}'. It uses the core fonts."
                    ),
                    help,
                );
            }
        }
    }
    let watermark = options
        .watermark
        .clone()
        .or_else(|| lookup("pdf-watermark").into_iter().next())
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty());
    let bates_raw = options
        .bates
        .clone()
        .or_else(|| lookup("pdf-bates").into_iter().next())
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty());
    let bates = match bates_raw {
        Some(raw) => Some(BatesSpec::parse(&raw).ok_or_else(|| {
            pdf_err(format!(
                "Invalid pdf-bates specification '{raw}': expected a trailing integer such as CASE-000001."
            ))
        })?),
        None => None,
    };

    let mut attachments = pdf::AssemblyDocs::default();
    let max_import_bytes = usize::try_from(context.limits.max_input_size)
        .unwrap_or(MAX_ASSEMBLY_BYTES)
        .min(MAX_ASSEMBLY_BYTES);
    let mut remaining_raw_bytes = max_import_bytes;
    let mut remaining_import_bytes = max_import_bytes;
    let mut remaining_objects = MAX_ASSEMBLY_OBJECTS;
    let mut attached_pages = 0usize;
    for (kind, list, target) in [
        ("prepended", &options.prepend_pdfs, &mut attachments.prepend),
        ("appended", &options.append_pdfs, &mut attachments.append),
    ] {
        for (index, pdf_bytes) in list.iter().enumerate() {
            context.check_deadline()?;
            if pdf_bytes.len() > remaining_raw_bytes {
                return Err(pdf_err(format!(
                    "The {kind} PDF #{} exceeds the {max_import_bytes}-byte cumulative assembly import limit.",
                    index + 1
                )));
            }
            remaining_raw_bytes = remaining_raw_bytes.saturating_sub(pdf_bytes.len());
            let remaining_pages = options.max_pages.saturating_sub(attached_pages);
            if remaining_pages == 0 {
                return Err(pdf_err(format!(
                    "The assembled PDF exceeds the {}-page limit. Increase the limit with -V pdf-max-pages=N (up to {MAX_EMBEDDED_MAX_PAGES}) or shorten the document.",
                    options.max_pages
                )));
            }
            if remaining_objects == 0 {
                return Err(pdf_err(format!(
                    "The assembled PDF exceeds the {MAX_ASSEMBLY_OBJECTS}-object import limit."
                )));
            }
            let imported = page_import::import_all_pages(
                pdf_bytes,
                remaining_pages,
                remaining_objects,
                remaining_import_bytes,
            )
            .map_err(|reason| {
                pdf_err(format!(
                    "Cannot import {kind} PDF #{}: {reason}.",
                    index + 1
                ))
            })?;
            attached_pages = attached_pages.saturating_add(imported.pages.len());
            remaining_objects = remaining_objects.saturating_sub(imported.objects.len());
            remaining_import_bytes = remaining_import_bytes.saturating_sub(imported.bytes_used);
            target.push(imported);
        }
    }
    let prepend_pages: usize = attachments.prepend.iter().map(|d| d.pages.len()).sum();
    let append_pages: usize = attachments.append.iter().map(|d| d.pages.len()).sum();
    settings.prepend_pages = prepend_pages;
    settings.append_pages = append_pages;
    settings.has_bates = bates.is_some();
    if has_attachments && bates.is_some() {
        settings.page_numbers = false;
        for doc_in in &mut attachments.prepend {
            doc_in.strip_bare_pagination_footers();
        }
        for doc_in in &mut attachments.append {
            doc_in.strip_bare_pagination_footers();
        }
    }

    let explicit_suppress = flag("weavon-suppress-title")
        .as_deref()
        .and_then(css::parse_bool_flag)
        == Some(true);
    let explicit_empty_title = doc.meta.0.contains_key("title") && info.title.is_none();
    let suppress_title = explicit_suppress || explicit_empty_title;
    let mut effective_info = info.clone();
    if explicit_suppress {
        effective_info.title = None;
    }

    let fonts = Fonts::load(context, &explicit, &info.lang)?;

    context.check_deadline()?;
    let mut rendered = layout::render(doc, &effective_info, &settings, fonts, context)?;
    let total_pages = attached_pages.saturating_add(rendered.pages.len());
    if total_pages > options.max_pages {
        return Err(pdf_err(format!(
            "The assembled PDF has {total_pages} pages, exceeding the {}-page limit. Increase the limit with -V pdf-max-pages=N (up to {MAX_EMBEDDED_MAX_PAGES}) or shorten the document.",
            options.max_pages
        )));
    }

    let stamps = build_page_stamps(
        &mut rendered,
        &attachments,
        watermark.as_deref(),
        bates.as_ref(),
    )?;
    rendered.fonts.report(context);

    let stamp = match context.source_date_epoch() {
        Some(seconds) => pdf::Stamp {
            seconds,
            salt: seconds.to_string().into_bytes(),
        },
        None => {
            let time = context.host().current_time();
            pdf::Stamp {
                seconds: time.unix_seconds,
                salt: format!("{}.{:09}", time.unix_seconds, time.nanoseconds).into_bytes(),
            }
        }
    };
    let archive = if standards.contains(&PdfStandard::A2u) {
        Some('U')
    } else if standards.contains(&PdfStandard::A2b) {
        Some('B')
    } else {
        None
    };
    let profile = pdf::Profile {
        archive,
        ua: standards.contains(&PdfStandard::Ua1),
    };
    if !suppress_title && !effective_info.title.as_deref().is_some_and(has_xml_text) {
        if profile.ua || profile.archive == Some('U') {
            effective_info.title = Some(fallback_title(&doc.blocks));
        } else if has_attachments && let Some(heading_title) = first_heading_title(&doc.blocks) {
            effective_info.title = Some(heading_title);
        }
    }
    let bytes = pdf::assemble(
        &rendered,
        &effective_info,
        &stamp,
        profile,
        &attachments,
        &stamps,
        context,
    )?;

    let mut next_profile = profile;
    if profile.ua {
        let report =
            crate::compliance::check_pdf_compliance(&bytes, crate::ComplianceStandard::PdfUa1);
        if !report.passed {
            next_profile.ua = false;
            if explicit_standards {
                let reasons: Vec<String> = report
                    .checks
                    .iter()
                    .filter(|c| !c.passed)
                    .map(|c| format!("{}: {}", c.id, c.message))
                    .collect();
                warn_help(
                    context,
                    "W_PDF_UA_NONCOMPLIANT",
                    format!(
                        "The document does not satisfy PDF/UA-1 checks ({}); omitting the PDF/UA-1 claim from XMP metadata.",
                        reasons.join("; ")
                    ),
                    "Start headings at H1 without skipping levels, provide alt text for figures, and verify with --pdf-check=ua-1.",
                );
            }
        }
    }
    if has_attachments && let Some(level) = profile.archive {
        let std = if level == 'B' {
            crate::ComplianceStandard::PdfA2b
        } else {
            crate::ComplianceStandard::PdfA2u
        };
        let report = crate::compliance::check_pdf_compliance(&bytes, std);
        if !report.passed {
            let reasons: Vec<String> = report
                .checks
                .iter()
                .filter(|c| !c.passed)
                .map(|c| format!("{}: {}", c.id, c.message))
                .collect();
            let detail = reasons.join("; ");
            if explicit_standards {
                let message = format!(
                    "Cannot claim {} on assembled PDF (--pdf-prepend/--pdf-append): imported pages fail compliance checks ({detail}).",
                    std.as_str()
                );
                context.emit_diagnostic(Diagnostic::error(
                    "E_PDF_PDFA_ATTACHMENT_NONCOMPLIANT",
                    message.clone(),
                ));
                return Err(pdf_err(message));
            }
            next_profile.archive = None;
            warn_help(
                context,
                "W_PDF_ASSEMBLY_NON_PDFA",
                format!(
                    "Omitting the {} compliance claim on assembled PDF because imported pages fail PDF/A checks ({detail}).",
                    std.as_str()
                ),
                "Use PDF/A-2u compliant input PDFs or pass --pdf-standard=none.",
            );
        }
    }
    if next_profile != profile {
        let mut scratch = Context::pure();
        scratch.limits = context.limits;
        return pdf::assemble(
            &rendered,
            &effective_info,
            &stamp,
            next_profile,
            &attachments,
            &stamps,
            &mut scratch,
        );
    }
    Ok(bytes)
}

/// Measures stamp text at size 1 using direction-aware BiDi shaping.
fn measure_stamp_text(fonts: &mut Fonts, text: &str, font: Font) -> f64 {
    if !text.chars().any(layout::is_rtl) {
        return fonts.measure(text, font);
    }
    reorder_bidi(text, None)
        .into_iter()
        .map(|run| fonts.measure_with_dir(text.get(run.range).unwrap_or(""), font, run.direction))
        .sum()
}

/// Emits PDF drawing operators for stamp text with direction-aware BiDi shaping.
fn show_stamp_text(
    fonts: &mut Fonts,
    ops: &mut String,
    text: &str,
    font: Font,
    size: f64,
    color: [f64; 3],
    origin: (f64, f64),
) {
    if !text.chars().any(layout::is_rtl) {
        fonts.show(ops, text, font, size, color, origin, Direction::Ltr, 1.0);
        return;
    }
    let mut cursor = origin.0;
    for run in reorder_bidi(text, None) {
        let slice = text.get(run.range).unwrap_or("");
        fonts.show(
            ops,
            slice,
            font,
            size,
            color,
            (cursor, origin.1),
            run.direction,
            1.0,
        );
        cursor += fonts.measure_with_dir(slice, font, run.direction) * size;
    }
}

/// Returns `(displayed_width, displayed_height, display_to_user_cm)` mapping
/// displayed (post-`/Rotate`) coordinates `(u, v)` with `(0, 0)` at bottom-left
/// back into the page's unrotated PDF user space `[x1, y1, x2, y2]`.
fn display_to_user_transform([x1, y1, x2, y2]: [f64; 4], rotate: i64) -> (f64, f64, [f64; 6]) {
    let w = (x2 - x1).max(72.0);
    let h = (y2 - y1).max(72.0);
    match rotate.rem_euclid(360) {
        90 => (h, w, [0.0, 1.0, -1.0, 0.0, x2, y1]),
        180 => (w, h, [-1.0, 0.0, 0.0, -1.0, x2, y2]),
        270 => (h, w, [0.0, -1.0, 1.0, 0.0, x1, y2]),
        _ => (w, h, [1.0, 0.0, 0.0, 1.0, x1, y1]),
    }
}

/// Builds per-page diagonal watermark and legal Bates stamp overlays for every
/// page across the assembled PDF (prepended, body, and appended), recording all
/// required glyphs in `rendered.fonts` before font subsetting.
fn build_page_stamps(
    rendered: &mut layout::Rendered,
    attachments: &pdf::AssemblyDocs,
    watermark: Option<&str>,
    bates: Option<&BatesSpec>,
) -> PdfResult<pdf::PageStamps> {
    if watermark.is_none() && bates.is_none() {
        return Ok(pdf::PageStamps::default());
    }
    let mut boxes: Vec<([f64; 4], i64)> = Vec::new();
    for doc in &attachments.prepend {
        for page in &doc.pages {
            boxes.push((
                page.crop_box.unwrap_or(page.media_box),
                page.rotate.unwrap_or(0),
            ));
        }
    }
    for index in 0..rendered.pages.len() {
        let (pw, ph) = rendered
            .page_sizes
            .get(index)
            .copied()
            .unwrap_or((rendered.width, rendered.height));
        boxes.push(([0.0, 0.0, pw, ph], 0));
    }
    for doc in &attachments.append {
        for page in &doc.pages {
            boxes.push((
                page.crop_box.unwrap_or(page.media_box),
                page.rotate.unwrap_or(0),
            ));
        }
    }

    let mut overlays = Vec::with_capacity(boxes.len());
    let wm_unit_width =
        watermark.map(|text| measure_stamp_text(&mut rendered.fonts, text, Font::Bold));
    for (global_idx, (rect, rotate)) in boxes.into_iter().enumerate() {
        let mut ops = String::new();
        let (disp_w, disp_h, [a, b, c, d, e, f]) = display_to_user_transform(rect, rotate);
        let needs_cm = rotate.rem_euclid(360) != 0 || e != 0.0 || f != 0.0;
        if let (Some(text), Some(unit_w)) = (watermark, wm_unit_width) {
            let target_w = disp_w.min(disp_h) * 0.72;
            let font_size = if unit_w > 0.01 {
                (target_w / unit_w).clamp(18.0, 72.0)
            } else {
                48.0
            };
            let text_w = unit_w * font_size;
            let cx = disp_w * 0.5;
            let cy = disp_h * 0.5;
            let cos45 = std::f64::consts::FRAC_1_SQRT_2;
            ops.push_str("/Artifact <</Type /Background>> BDC\nq\n");
            if needs_cm {
                let _ = writeln!(
                    ops,
                    "{} {} {} {} {} {} cm",
                    pdf::Num(a),
                    pdf::Num(b),
                    pdf::Num(c),
                    pdf::Num(d),
                    pdf::Num(e),
                    pdf::Num(f),
                );
            }
            let _ = writeln!(
                ops,
                "/{} gs\n{cos45:.6} {cos45:.6} -{cos45:.6} {cos45:.6} {} {} cm",
                pdf::WATERMARK_GS_NAME,
                pdf::Num(cx),
                pdf::Num(cy),
            );
            show_stamp_text(
                &mut rendered.fonts,
                &mut ops,
                text,
                Font::Bold,
                font_size,
                [0.45, 0.45, 0.48],
                (-text_w * 0.5, -font_size * 0.35),
            );
            ops.push_str("Q\nEMC\n");
        }
        if let Some(spec) = bates {
            let label = spec
                .format_page(global_idx)
                .ok_or_else(|| pdf_err("The Bates page counter overflowed u64."))?;
            let unit_w = measure_stamp_text(&mut rendered.fonts, &label, Font::Mono);
            let margin_l = 18.0_f64.min(disp_w * 0.05);
            let margin_r = 36.0_f64.min(disp_w * 0.1);
            let max_w = (disp_w - margin_l - margin_r).max(36.0);
            let size = if unit_w * 9.0 > max_w && unit_w > 0.01 {
                (max_w / unit_w).clamp(4.0, 9.0)
            } else {
                9.0
            };
            let text_w = unit_w * size;
            if text_w * 0.1 > max_w {
                return Err(pdf_err(format!(
                    "The Bates label `{label}` is too wide to fit on the page."
                )));
            }
            let scale_x = if text_w > max_w && text_w > 0.01 {
                (max_w / text_w).clamp(0.1, 1.0)
            } else {
                1.0
            };
            let rendered_w = text_w * scale_x;
            let bx = (disp_w - margin_r - rendered_w).max(margin_l);
            let by = 22.0_f64.min(disp_h * 0.15);
            ops.push_str("/Artifact <</Type /Pagination /Subtype /Footer>> BDC\nq\n");
            if needs_cm {
                let _ = writeln!(
                    ops,
                    "{} {} {} {} {} {} cm",
                    pdf::Num(a),
                    pdf::Num(b),
                    pdf::Num(c),
                    pdf::Num(d),
                    pdf::Num(e),
                    pdf::Num(f),
                );
            }
            if scale_x < 0.9999 {
                let _ = writeln!(
                    ops,
                    "{scale_x:.6} 0 0 1 {} {} cm",
                    pdf::Num(bx),
                    pdf::Num(by)
                );
                show_stamp_text(
                    &mut rendered.fonts,
                    &mut ops,
                    &label,
                    Font::Mono,
                    size,
                    [0.25, 0.25, 0.28],
                    (0.0, 0.0),
                );
            } else {
                show_stamp_text(
                    &mut rendered.fonts,
                    &mut ops,
                    &label,
                    Font::Mono,
                    size,
                    [0.25, 0.25, 0.28],
                    (bx, by),
                );
            }
            ops.push_str("Q\nEMC\n");
        }
        overlays.push(ops);
    }

    Ok(pdf::PageStamps {
        overlays,
        has_watermark: watermark.is_some(),
    })
}

/// Returns `true` when `text` still has non-whitespace content after XML 1.0
/// control-character stripping.
fn has_xml_text(text: &str) -> bool {
    text.chars()
        .any(|c| !c.is_whitespace() && !c.is_control() && !matches!(c, '\u{FFFE}' | '\u{FFFF}'))
}

/// Returns the text of the first heading with XML-valid text, if any.
fn first_heading_title(blocks: &[Block]) -> Option<String> {
    blocks.iter().find_map(|block| match block {
        Block::Header(header) => clean_texts(vec![stringify(&header.2).into_string()])
            .into_iter()
            .find(|title| has_xml_text(title)),
        _ => None,
    })
}

/// Returns the text of the first heading with XML-valid text, or `Untitled`.
fn fallback_title(blocks: &[Block]) -> String {
    first_heading_title(blocks).unwrap_or_else(|| "Untitled".to_owned())
}

fn settings(
    options: &EmbeddedPdfOptions,
    default_page: &css::PageRule,
) -> PdfResult<layout::Settings> {
    let invalid = |message: &str| Err(pdf_err(message));
    let (width, height) = options.page_size.dimensions();
    let in_range =
        |value: f64, low: f64, high: f64| value.is_finite() && (low..=high).contains(&value);
    if !in_range(width, 72.0, 14_400.0) || !in_range(height, 72.0, 14_400.0) {
        return invalid("The page width and height must be from 72 to 14400 points.");
    }
    let margin = options.margin_pt;
    if !margin.is_finite() || margin < 0.0 {
        return invalid(
            "The margins must leave at least 72 points of width and height for the content.",
        );
    }
    let top = default_page.margin_top.unwrap_or(margin);
    let right = default_page.margin_right.unwrap_or(margin);
    let bottom = default_page.margin_bottom.unwrap_or(margin);
    let left = default_page.margin_left.unwrap_or(margin);
    if !top.is_finite()
        || !right.is_finite()
        || !bottom.is_finite()
        || !left.is_finite()
        || top < 0.0
        || right < 0.0
        || bottom < 0.0
        || left < 0.0
        || width - left - right < 72.0
        || height - top - bottom < 72.0
    {
        return invalid(
            "The margins must leave at least 72 points of width and height for the content.",
        );
    }
    if !in_range(options.font_size_pt, 4.0, 96.0) {
        return invalid("The font size must be from 4 to 96 points.");
    }
    if !in_range(options.line_height, 1.0, 3.0) {
        return invalid("The line height must be from 1.0 to 3.0.");
    }
    if !(1..=MAX_EMBEDDED_MAX_PAGES).contains(&options.max_pages) {
        return Err(pdf_err(format!(
            "The page limit must be from 1 to {MAX_EMBEDDED_MAX_PAGES}."
        )));
    }
    if !(1..=2).contains(&options.columns) {
        return invalid("The column count must be 1 or 2.");
    }
    let headings = std::array::from_fn(|index| {
        let size = layout::HEADING_SIZES[index] * options.font_size_pt / 11.0;
        layout::HeadingStyle {
            size,
            line_height: 1.25,
            before: size * 0.9,
            after: size * 0.45,
            color: layout::HEADING,
            mono: false,
            align: layout::Align::Start,
            break_before: None,
            break_after: None,
            string_set: None,
        }
    });
    Ok(layout::Settings {
        width,
        height,
        margin,
        font_size: options.font_size_pt,
        line_height: options.line_height,
        page_numbers: options.page_numbers,
        max_pages: options.max_pages,
        columns: options.columns,
        header: [None, None],
        footer: [None, None],
        headings,
        color: layout::TEXT,
        heading_break: 0,
        fallback: PdfFallbackMode::Off,
        macros: Macros::default(),
        preamble: String::new(),
        pdfa: false,
        text_align: layout::Align::Justify,
        dir: None,
        hyphens: hyphen::Hyphens::Auto,
        lang: Some(hyphen::HyphenLang::EnUs),
        protrusion: true,
        expansion: true,
        sheet: css::Sheet::default(),
        table_of_contents: options.table_of_contents,
        toc_depth: options.toc_depth.clamp(1, 6),
        number_sections: options.number_sections,
        number_offset: options.number_offset.clone(),
        table_caption_position: options.table_caption_position,
        figure_caption_position: options.figure_caption_position,
        list_of_figures: options.list_of_figures,
        list_of_tables: options.list_of_tables,
        prepend_pages: 0,
        append_pages: 0,
        has_bates: false,
        highlight_style: None,
        highlight_registry: None,
    })
}

/// Resolves the requested highlight style name or KDE `.theme` JSON file.
fn load_highlight_style(
    name: Option<&str>,
    preloaded: Option<&LoadedFile>,
    context: &mut Context,
) -> PdfResult<Option<HighlightStyle>> {
    let Some(raw) = name else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("none") {
        return Ok(None);
    }
    if trimmed.eq_ignore_ascii_case("default") || trimmed.eq_ignore_ascii_case("idiomatic") {
        return Ok(HighlightStyle::builtin("pygments"));
    }
    if let Some(style) = HighlightStyle::builtin(trimmed) {
        return Ok(Some(style));
    }
    let owned;
    let bytes: &[u8] = if let Some(file) = preloaded
        && file.path == trimmed
    {
        &file.bytes
    } else {
        owned = context
            .read_file_limited(trimmed, MAX_THEME_BYTES)
            .map_err(|_| pdf_err(format!("Could not read highlighting theme {trimmed}.")))?;
        &owned
    };
    let text = std::str::from_utf8(bytes)
        .map_err(|_| pdf_err(format!("Could not read highlighting theme {trimmed}.")))?;
    HighlightStyle::from_json(text)
        .map(Some)
        .map_err(|_| pdf_err(format!("Could not read highlighting theme {trimmed}.")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_page_sizes_and_lengths() {
        assert_eq!(PageSize::parse("A4paper"), Some(PageSize::A4));
        assert_eq!(PageSize::parse(" letter "), Some(PageSize::Letter));
        assert_eq!(PageSize::A4.dimensions(), (595.28, 841.89));
        assert_eq!(PageSize::Letter.landscape().dimensions(), (792.0, 612.0));
        assert_eq!(PageSize::A4.landscape().dimensions(), (841.89, 595.28));
        assert_eq!(PageSize::parse("6in x 9in"), Some(custom(432.0, 648.0)));
        assert_eq!(PageSize::parse("100,200"), Some(custom(100.0, 200.0)));
        assert_eq!(PageSize::parse("tabloid"), None);
        assert_eq!(parse_length("2.54cm"), Some(72.0));
        assert_eq!(parse_length("-1in"), None);
        assert_eq!(parse_length("1furlong"), None);
        assert_eq!(parse_length("0pt"), None);
        assert_eq!(parse_margin("0"), Some(0.0));
        assert_eq!(parse_margin("0pt"), Some(0.0));
        assert_eq!(parse_margin("-1pt"), None);
    }
}
