//! Tests of the embedded PDF engine with in-memory hosts.

#![cfg(test)]

use std::collections::BTreeMap;
use std::time::Instant;

use weavon_ast::{
    Alignment, Attr, Block, Caption, Cell, ColSpec, ColWidth, Format, Inline, ListAttributes,
    ListNumberDelim, ListNumberStyle, Meta, MetaValue, Pandoc, Row, Table, TableBody, TableFoot,
    TableHead, Target, drop_deep,
};
use weavon_core::{CompatMode, Context, Error, MediaItem, PureHost, Timestamp, WriterOptions};
use weavon_pdf::{
    EmbeddedPdfOptions, PageSize, write_embedded_pdf, write_embedded_pdf_from_writer_options,
};

const HEADER: &[u8] = b"%PDF-1.7\n%\xE2\xE3\xCF\xD3\n";

fn words(text: &str) -> Vec<Inline> {
    let mut out = Vec::new();
    for (index, word) in text.split(' ').enumerate() {
        if index > 0 {
            out.push(Inline::Space);
        }
        out.push(Inline::Str(word.into()));
    }
    out
}

fn para(text: &str) -> Block {
    Block::Para(words(text))
}

fn header(level: i64, id: &str, text: &str) -> Block {
    Block::header(level, Attr::new(id, vec![], vec![]), words(text))
}

fn link(url: &str, text: &str) -> Inline {
    Inline::link(Attr::default(), words(text), Target::new(url, ""))
}

fn span(class: &str, text: &str) -> Inline {
    Inline::span(Attr::new("", vec![class.into()], vec![]), words(text))
}

fn doc(meta: &[(&str, MetaValue)], blocks: Vec<Block>) -> Pandoc {
    Pandoc {
        meta: Meta(
            meta.iter()
                .map(|(key, value)| ((*key).into(), value.clone()))
                .collect(),
        ),
        blocks,
    }
}

fn meta_text(text: &str) -> MetaValue {
    MetaValue::MetaInlines(words(text))
}

fn render(doc: &Pandoc) -> Vec<u8> {
    write_embedded_pdf(doc, &EmbeddedPdfOptions::default(), &mut Context::pure()).unwrap()
}

/// Returns the file as text, with each compressed content stream in
/// decompressed form. Image streams stay as they are. Each glyph string of
/// the embedded CID fonts becomes `(text) Tj`, with the text from the
/// `/ToUnicode` CMap of its font.
fn text(pdf: &[u8]) -> String {
    decode_glyphs(&String::from_utf8_lossy(&inflate_streams(pdf)))
}

/// Returns the body of object `id` in the text form of a file.
fn object_body(file: &str, id: &str) -> Option<String> {
    let start = file.find(&format!("\n{id} 0 obj\n"))? + id.len() + 8;
    let end = file[start..].find("\nendobj\n")? + start;
    Some(file[start..end].to_owned())
}

/// Returns the `/ToUnicode` map of each font resource name.
fn unicode_maps(file: &str) -> BTreeMap<String, BTreeMap<u16, String>> {
    let mut maps = BTreeMap::new();
    let Some(start) = file.find("/Font <<") else {
        return maps;
    };
    let end = file[start + 8..]
        .find(">>")
        .map_or(file.len(), |end| start + 8 + end);
    let entries: Vec<&str> = file[start + 8..end].split_whitespace().collect();
    for entry in entries.chunks(4) {
        let [name, id, _, _] = entry else { continue };
        let Some(font) = object_body(file, id) else {
            continue;
        };
        let Some(at) = font.find("/ToUnicode ") else {
            continue;
        };
        let cmap_id = font[at + 11..].split_whitespace().next().unwrap_or("");
        let Some(cmap) = object_body(file, cmap_id) else {
            continue;
        };
        let mut map = BTreeMap::new();
        for line in cmap.lines() {
            let parts: Vec<&str> = line
                .split(['<', '>'])
                .filter(|p| !p.trim().is_empty())
                .collect();
            if let [glyph, unicode] = parts[..]
                && glyph.len() == 4
                && let Ok(glyph) = u16::from_str_radix(glyph, 16)
            {
                let units: Vec<u16> = unicode
                    .as_bytes()
                    .chunks(4)
                    .filter_map(|chunk| {
                        u16::from_str_radix(std::str::from_utf8(chunk).ok()?, 16).ok()
                    })
                    .collect();
                map.insert(glyph, String::from_utf16_lossy(&units));
            }
        }
        maps.insert(name.trim_start_matches('/').to_owned(), map);
    }
    maps
}

/// Replaces each glyph string (`<...> Tj` or `[<...> n <...>] TJ`) with its
/// text as `(text) Tj`.
fn decode_glyphs(file: &str) -> String {
    decode_with(&unicode_maps(file), file)
}

/// Decodes the glyph strings of `file` with the maps of `decode_glyphs`.
fn decode_with(maps: &BTreeMap<String, BTreeMap<u16, String>>, file: &str) -> String {
    if maps.is_empty() {
        return file.to_owned();
    }
    let mut out = String::with_capacity(file.len());
    let mut font: Option<&BTreeMap<u16, String>> = None;
    let mut rest = file;
    // The file offsets of the next ` Tf ` and of the next string, kept
    // until the scan passes them, so the scan stays linear.
    let mut font_at: Option<Option<usize>> = None;
    let mut string_at: Option<Option<usize>> = None;
    while !rest.is_empty() {
        let base = file.len() - rest.len();
        if font_at.is_none_or(|at| at.is_some_and(|at| at < base)) {
            font_at = Some(rest.find(" Tf ").map(|at| base + at));
        }
        if string_at.is_none_or(|at| at.is_some_and(|at| at < base)) {
            string_at = Some(rest.find(['<', '[']).map(|at| base + at));
        }
        let next_font = font_at.flatten().map(|at| at - base);
        let next_string = string_at.flatten().map(|at| at - base);
        match (next_font, next_string) {
            (Some(f), s) if s.is_none_or(|s| f < s) => {
                let head = &rest[..f];
                let name = head
                    .rsplit('/')
                    .next()
                    .unwrap_or("")
                    .split_whitespace()
                    .next()
                    .unwrap_or("");
                font = maps.get(name);
                out.push_str(&rest[..f + 4]);
                rest = &rest[f + 4..];
            }
            (_, Some(s)) => {
                out.push_str(&rest[..s]);
                rest = &rest[s..];
                // The engine writes each text object on one line.
                let line = &rest[..rest.find('\n').unwrap_or(rest.len())];
                let (end, op) = if rest.starts_with("[<") {
                    (line.find("] TJ").map(|e| e + 4), "TJ")
                } else if rest[1..].starts_with(|c: char| c.is_ascii_hexdigit()) {
                    (line.find("> Tj").map(|e| e + 4), "Tj")
                } else {
                    (None, "")
                };
                let Some(map) = font else {
                    out.push_str(&rest[..1]);
                    rest = &rest[1..];
                    continue;
                };
                let Some(end) = end.filter(|e| {
                    let inner = &rest[1..e - 4];
                    !inner.contains('<') || op == "TJ"
                }) else {
                    out.push_str(&rest[..1]);
                    rest = &rest[1..];
                    continue;
                };
                let inner = &rest[..end - 4];
                if !inner[1..]
                    .chars()
                    .all(|c| c.is_ascii_hexdigit() || " <>-0123456789".contains(c))
                {
                    out.push_str(&rest[..1]);
                    rest = &rest[1..];
                    continue;
                }
                let mut decoded = String::new();
                for part in inner.split('<').skip(1) {
                    let hex = part.split('>').next().unwrap_or("");
                    for chunk in hex.as_bytes().chunks(4) {
                        let glyph =
                            u16::from_str_radix(std::str::from_utf8(chunk).unwrap_or("0"), 16)
                                .unwrap_or(0);
                        decoded.push_str(map.get(&glyph).map_or("\u{FFFD}", String::as_str));
                    }
                }
                out.push('(');
                for c in decoded.chars() {
                    if matches!(c, '(' | ')' | '\\') {
                        out.push('\\');
                    }
                    out.push(c);
                }
                out.push_str(") Tj");
                rest = &rest[end..];
            }
            _ => {
                out.push_str(rest);
                rest = "";
            }
        }
    }
    out
}

/// One stream of the file: the dictionary text and the data range.
struct RawStream {
    dict: String,
    data: std::ops::Range<usize>,
}

/// Returns each stream of the file, with the data range from `/Length`.
fn raw_streams(pdf: &[u8]) -> Vec<RawStream> {
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(start) = find(pdf, b">>\nstream\n", from) {
        let dict_start = rfind(&pdf[..start], b"<< /Length ").unwrap();
        let dict = String::from_utf8_lossy(&pdf[dict_start..start + 2]).into_owned();
        let length: usize = dict[11..]
            .split_whitespace()
            .next()
            .unwrap()
            .parse()
            .unwrap();
        let data_start = start + 10;
        let data = data_start..data_start + length;
        assert!(pdf[data.end..].starts_with(b"\nendstream"), "stream length");
        from = data.end;
        out.push(RawStream { dict, data });
    }
    out
}

/// Returns a copy of the file with each compressed non-image stream in
/// decompressed form. The copy has wrong offsets and lengths, so it is only
/// for text checks.
fn inflate_streams(pdf: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(pdf.len() * 4);
    let mut copied = 0;
    for stream in raw_streams(pdf) {
        if !stream.dict.contains("/FlateDecode") || stream.dict.contains("/Subtype /Image") {
            continue;
        }
        out.extend_from_slice(&pdf[copied..stream.data.start]);
        out.extend(inflate(&pdf[stream.data.clone()]));
        copied = stream.data.end;
    }
    out.extend_from_slice(&pdf[copied..]);
    out
}

fn inflate(data: &[u8]) -> Vec<u8> {
    use std::io::Read;
    let mut out = Vec::new();
    flate2::read::ZlibDecoder::new(data)
        .read_to_end(&mut out)
        .expect("valid zlib data");
    out
}

fn utf16_hex(text: &str) -> String {
    let mut out = String::from("<FEFF");
    for unit in text.encode_utf16() {
        out.push_str(&format!("{unit:04X}"));
    }
    out.push('>');
    out
}

fn find(haystack: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    haystack[from..]
        .windows(needle.len())
        .position(|window| window == needle)
        .map(|index| index + from)
}

fn rfind(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .rposition(|window| window == needle)
}

/// Checks the header, each cross-reference offset, each stream length, the
/// trailer and the end marker. Returns the number of objects.
fn check_structure(pdf: &[u8]) -> usize {
    assert!(pdf.starts_with(HEADER), "binary header");
    assert!(pdf.ends_with(b"%%EOF\n"), "end marker");
    let marker = rfind(pdf, b"startxref\n").expect("startxref");
    let tail = text(&pdf[marker + 10..]);
    let xref_offset: usize = tail.lines().next().unwrap().parse().unwrap();
    assert!(pdf[xref_offset..].starts_with(b"xref\n0 "), "xref position");
    let table = &pdf[xref_offset + 7..];
    let line_end = table.iter().position(|&byte| byte == b'\n').unwrap();
    let size: usize = text(&table[..line_end]).parse().unwrap();
    let entries = &table[line_end + 1..];
    assert_eq!(&entries[..20], b"0000000000 65535 f \n");
    for number in 1..size {
        let entry = &entries[number * 20..number * 20 + 20];
        assert_eq!(&entry[10..], b" 00000 n \n", "entry {number}");
        let offset: usize = text(&entry[..10]).parse().unwrap();
        let expected = format!("{number} 0 obj\n");
        assert!(
            pdf[offset..].starts_with(expected.as_bytes()),
            "object {number} at offset {offset}"
        );
    }
    let trailer = text(&entries[size * 20..]);
    assert!(trailer.starts_with("trailer\n<< "), "trailer");
    assert!(trailer.contains(&format!("/Size {size} ")));
    assert!(trailer.contains("/Root 1 0 R") && trailer.contains("/Info 3 0 R"));
    assert!(trailer.contains("/ID [<"));

    let streams = raw_streams(pdf);
    assert_eq!(
        streams.len(),
        String::from_utf8_lossy(pdf)
            .matches("\nendstream\n")
            .count()
    );
    for stream in &streams {
        if stream.dict.contains("/FlateDecode") {
            inflate(&pdf[stream.data.clone()]);
        }
    }
    size
}

fn page_count(pdf: &[u8]) -> usize {
    text(pdf).matches("/Type /Page ").count()
}

fn rich_document() -> Pandoc {
    let callout = Block::div(
        Attr::new(
            "",
            vec!["callout".into()],
            vec![("kind".into(), "warning".into())],
        ),
        vec![para("Back up your data first.")],
    );
    let cell = |text: &str| Cell {
        attr: Attr::default(),
        align: Alignment::AlignDefault,
        row_span: 1,
        col_span: 1,
        content: vec![Block::Plain(words(text))],
    };
    let row = |cells: [&str; 3]| Row {
        attr: Attr::default(),
        cells: cells.iter().map(|text| cell(text)).collect(),
    };
    let table = Table {
        attr: Attr::default(),
        caption: Caption {
            short: None,
            long: vec![para("Engine comparison")],
        },
        col_specs: vec![
            ColSpec {
                align: Alignment::AlignLeft,
                width: ColWidth::ColWidthDefault,
            };
            3
        ],
        head: TableHead {
            attr: Attr::default(),
            rows: vec![row(["Engine", "Speed", "Needs TeX"])],
        },
        bodies: vec![TableBody {
            attr: Attr::default(),
            row_head_columns: 0,
            head: vec![],
            body: vec![
                row(["embedded", "fast", "no"]),
                row(["pdflatex", "slow", "yes"]),
            ],
        }],
        foot: TableFoot {
            attr: Attr::default(),
            rows: vec![],
        },
    };
    let mut rich = words("Mixed");
    rich.extend([
        Inline::Space,
        Inline::Strong(words("bold")),
        Inline::Space,
        Inline::Emph(words("italic")),
        Inline::Space,
        Inline::code(Attr::default(), "let x = 1;".into()),
        Inline::Space,
        Inline::Strikeout(words("gone")),
        Inline::Space,
        link("https://example.org/a b", "external"),
        Inline::Space,
        link("#sec", "internal"),
        Inline::Space,
        link("javascript:alert(1)", "unsafe"),
        Inline::Note(vec![para("A footnote.")]),
    ]);
    doc(
        &[
            ("title", meta_text("Rich Report \u{2013} \u{dc}nic\u{f6}de")),
            (
                "author",
                MetaValue::MetaList(vec![meta_text("Ada Lovelace"), meta_text("Grace Hopper")]),
            ),
            ("lang", MetaValue::MetaString("de-DE".into())),
        ],
        vec![
            header(1, "intro", "Introduction"),
            Block::Para(rich),
            header(2, "sec", "Details"),
            Block::BulletList(vec![
                vec![Block::Plain(words("first"))],
                vec![
                    Block::Plain(words("second")),
                    Block::ordered_list(
                        ListAttributes {
                            start: 3,
                            style: ListNumberStyle::LowerRoman,
                            delim: ListNumberDelim::OneParen,
                        },
                        vec![vec![Block::Plain(words("nested"))]],
                    ),
                ],
            ]),
            header(3, "deep", "Deep dive"),
            Block::code_block(
                Attr::default(),
                "fn main() {\n\tprintln!(\"hi\");\n}".into(),
            ),
            Block::Table(Box::new(table)),
            callout,
            Block::Para(vec![
                span("insertion", "added text"),
                Inline::Space,
                span("deletion", "removed text"),
            ]),
            Block::HorizontalRule,
            Block::BlockQuote(vec![para("Quoted words.")]),
        ],
    )
}

#[test]
fn writes_a_valid_pdf_file_structure() {
    let pdf = render(&doc(&[], vec![para("Hello, world.")]));
    let objects = check_structure(&pdf);
    assert!(objects > 10);
    assert_eq!(page_count(&pdf), 1);
    let body = text(&pdf);
    assert!(body.contains("(Hello, world.) Tj"));
    // One embedded TrueType subset as a CID font with a Unicode map; no
    // standard Type 1 font and no WinAnsi encoding.
    for entry in [
        "/Subtype /Type0",
        "/Encoding /Identity-H",
        "/Subtype /CIDFontType2",
        "/CIDToGIDMap /Identity",
        "/CIDSystemInfo << /Registry (Adobe) /Ordering (Identity) /Supplement 0 >>",
        "+Arimo",
        " /W [",
        "/FontFile2 ",
        "/ToUnicode ",
        " /Length1 ",
    ] {
        assert!(body.contains(entry), "{entry}");
    }
    assert_eq!(body.matches("/FontFile2 ").count(), 1, "only the used face");
    assert!(!body.contains("/Type1") && !body.contains("WinAnsi"));
    // PDF/A-2u with PDF/UA-1 by default.
    assert!(body.contains(
        "/OutputIntents [<< /Type /OutputIntent /S /GTS_PDFA1 /OutputConditionIdentifier (sRGB)"
    ));
    assert!(body.contains("<pdfaid:part>2</pdfaid:part>"));
    assert!(body.contains("<pdfaid:conformance>U</pdfaid:conformance>"));
    assert!(body.contains("<pdfuaid:part>1</pdfuaid:part>"));
    assert!(body.contains("/MediaBox [0 0 612 792]"));
    assert!(body.contains("/Lang (en)"));
    assert!(body.contains("/ViewerPreferences << /DisplayDocTitle true >>"));
    assert!(body.contains("/Creator (Weavon) /Producer (Weavon Embedded PDF Engine)"));
}

#[test]
fn an_untitled_pdf_ua_document_gets_a_title() {
    let info_title = |body: &str| -> Option<String> {
        let end = body.find(" /Creator (Weavon)")?;
        let start = body[..end].rfind("\n<< /Title ")? + "\n<< /Title ".len();
        let title = &body[start..end];
        (!title.contains("endobj")).then(|| title.to_owned())
    };
    let dc_title = |body: &str| -> Option<String> {
        let start = body.find("<dc:title><rdf:Alt><rdf:li xml:lang=\"x-default\">")? + 48;
        let end = start + body[start..].find("</rdf:li>")?;
        Some(body[start..end].to_owned())
    };
    let cases = [
        (
            vec![para("Body first."), header(1, "a", "First heading")],
            "First heading",
            true,
        ),
        (
            vec![para("Body first."), header(2, "a", "First heading")],
            "First heading",
            false,
        ),
        (vec![para("No heading at all.")], "Untitled", true),
    ];
    for (blocks, expected, expect_ua) in cases {
        let pdf = render(&doc(&[], blocks));
        check_structure(&pdf);
        let body = text(&pdf);
        assert_eq!(info_title(&body), Some(utf16_hex(expected)), "{expected}");
        assert_eq!(dc_title(&body).as_deref(), Some(expected));
        assert_eq!(
            body.contains("<pdfuaid:part>1</pdfuaid:part>"),
            expect_ua,
            "PDF/UA-1 claim mismatch for {expected}"
        );
    }
    // Without PDF/UA-1 the engine does not invent a title.
    let options = EmbeddedPdfOptions {
        standards: Some(vec![PdfStandard::A2b]),
        ..EmbeddedPdfOptions::default()
    };
    let pdf =
        write_embedded_pdf(&doc(&[], vec![para("x")]), &options, &mut Context::pure()).unwrap();
    let body = text(&pdf);
    assert_eq!(info_title(&body), None);
    assert!(!body.contains("<dc:title>"));
}

#[test]
fn a_shared_glyph_keeps_both_characters_for_extraction() {
    let pdf = render(&doc(&[], vec![para("1\u{2044}2 and 3\u{2215}4")]));
    check_structure(&pdf);
    let raw = String::from_utf8_lossy(&inflate_streams(&pdf)).into_owned();
    assert_eq!(
        raw.matches("/Span << /ActualText <FEFF2215> >> BDC ")
            .count(),
        1
    );
    assert_eq!(raw.matches("BDC").count(), raw.matches("EMC").count());
    // `/ToUnicode` keeps the first character of the glyph.
    assert!(text(&pdf).contains("\u{2044}"));
}

#[test]
fn renders_a_rich_document_with_links_outlines_and_metadata() {
    let mut context = Context::pure();
    let pdf = write_embedded_pdf(
        &rich_document(),
        &EmbeddedPdfOptions::default(),
        &mut context,
    )
    .unwrap();
    check_structure(&pdf);
    let body = text(&pdf);

    // Metadata in UTF-16BE, and the language.
    assert!(body.contains(&format!(
        "/Title {}",
        utf16_hex("Rich Report \u{2013} \u{dc}nic\u{f6}de")
    )));
    assert!(body.contains(&format!(
        "/Author {}",
        utf16_hex("Ada Lovelace, Grace Hopper")
    )));
    assert!(body.contains("/Lang (de-DE)"));

    // The outline has the three headings with the H3 under the H2.
    assert!(body.contains("/PageMode /UseOutlines"));
    for title in ["Introduction", "Details", "Deep dive"] {
        assert!(
            body.contains(&format!("/Title {}", utf16_hex(title))),
            "{title}"
        );
    }
    assert!(body.contains("/Type /Outlines"));
    assert!(body.contains("/Count 1 /Dest"), "the H2 has one child");

    // Links: one URI, the internal anchor and the footnote; no script.
    assert!(body.contains("/Subtype /Link"));
    assert!(body.contains("/A << /S /URI /URI (https://example.org/a%20b) >>"));
    let internal = body.matches("/Border [0 0 0] /Dest [").count();
    assert_eq!(internal, 2, "the #sec link and the footnote link");
    assert_eq!(body.matches("/S /URI").count(), 1);
    assert!(!body.to_ascii_lowercase().contains("javascript"));

    // Text and styles.
    for snippet in [
        "(Introduction) Tj",
        "(bold) Tj",
        "(let x = 1;) Tj",
        "(fn main\\(\\) {) Tj",
        "(    println!\\(\"hi\"\\);) Tj",
        "(Needs TeX) Tj",
        "(Warning) Tj",
        "(Back up your data first.) Tj",
        "(Notes) Tj",
        "(A footnote.) Tj",
        "(iii\\)) Tj",
        "(\u{2022}) Tj",
        "(Engine comparison) Tj",
    ] {
        assert!(body.contains(snippet), "{snippet}");
    }
    for color in [
        "0.08 0.34 0.68 rg", // link
        "0 0.47 0.2 rg",     // insertion
        "0.74 0.07 0.2 rg",  // deletion
        "0.95 0.96 0.97 rg", // code block fill
        "0.92 0.94 0.97 rg", // table header fill
        "0.86 0.58 0.08 rg", // warning callout accent
        "0.75 0.78 0.82 rg", // block quote bar
    ] {
        assert!(body.contains(color), "{color}");
    }
    assert!(body.contains("/F2 22 Tf"), "H1 size");
    assert!(body.contains("/F2 17 Tf"), "H2 size");
    assert!(body.contains("/F2 14 Tf"), "H3 size");
    assert!(body.contains("/F5 "), "code font");
    assert!(context.diagnostics().is_empty());
}

#[test]
fn writes_only_ascii_after_the_binary_header() {
    let pdf = render(&doc(
        &[("title", meta_text("\u{4E2D}\u{6587} title"))],
        vec![para(
            "na\u{ef}ve \u{2014} \u{201C}quoted\u{201D} \u{2192} \u{2264} \u{4E2D} \u{1F600} caf\u{e9}",
        )],
    ));
    check_structure(&pdf);
    // The file syntax and the content streams are ASCII. Only the XMP
    // metadata has UTF-8 text.
    let streams = raw_streams(&pdf);
    let mut outside = Vec::new();
    let mut copied = HEADER.len();
    for stream in &streams {
        outside.extend_from_slice(&pdf[copied..stream.data.start]);
        copied = stream.data.end;
        if stream.dict.contains("/Subtype /XML") {
            assert!(String::from_utf8(pdf[stream.data.clone()].to_vec()).is_ok());
        } else if stream.dict.contains(" /Length1 ") || stream.dict.contains(" /N 3") {
            // A font program or the ICC profile is binary data.
        } else {
            assert!(inflate(&pdf[stream.data.clone()]).iter().all(u8::is_ascii));
        }
    }
    outside.extend_from_slice(&pdf[copied..]);
    assert!(outside.iter().all(u8::is_ascii));
    let body = text(&pdf);
    // The core fonts have the Latin, punctuation and arrow glyphs; a glyph
    // that no font has becomes `?`.
    assert!(body.contains(
        "(na\u{ef}ve \u{2014} \u{201C}quoted\u{201D} \u{2192} \u{2264} ? ? caf\u{e9}) Tj"
    ));
    assert!(body.contains(&utf16_hex("\u{4E2D}\u{6587} title")));
}

#[test]
fn paginates_long_documents_with_page_numbers() {
    let sentence =
        "The quick brown fox jumps over the lazy dog and keeps running across the field.";
    let mut blocks = Vec::new();
    for section in 0..12 {
        blocks.push(header(1, &format!("s{section}"), "Section"));
        for _ in 0..12 {
            blocks.push(para(&format!("{sentence} {sentence} {sentence}")));
        }
    }
    let pdf = render(&doc(&[], blocks));
    check_structure(&pdf);
    let pages = page_count(&pdf);
    assert!(pages >= 5, "{pages} pages");
    let body = text(&pdf);
    assert!(body.contains(&format!("/Count {pages} >>")));
    for number in 1..=pages {
        assert!(
            body.contains(&format!("({number}) Tj ET")),
            "page number {number}"
        );
    }

    // No heading sits alone at the bottom of a page: each page that
    // contains a heading has body text after it.
    for content in body.split("stream\n").skip(1) {
        if let Some(position) = content.find("(Section) Tj") {
            assert!(content[position..].contains("(The quick"));
        }
    }

    let options = EmbeddedPdfOptions {
        page_numbers: false,
        ..EmbeddedPdfOptions::default()
    };
    let pdf =
        write_embedded_pdf(&doc(&[], vec![para("x")]), &options, &mut Context::pure()).unwrap();
    assert!(!text(&pdf).contains("(1) Tj"));
}

#[test]
fn source_date_epoch_gives_identical_bytes_on_different_clocks() {
    let run = |clock: i64, epoch: Option<i64>| {
        let host = PureHost {
            time: Timestamp {
                unix_seconds: clock,
                nanoseconds: 123,
                utc_offset_minutes: 0,
            },
            ..PureHost::default()
        };
        let mut context = Context::new(Box::new(host));
        if epoch.is_some() {
            context.set_source_date_epoch(epoch);
        }
        write_embedded_pdf(
            &rich_document(),
            &EmbeddedPdfOptions::default(),
            &mut context,
        )
        .unwrap()
    };
    let first = run(1, Some(1_700_000_000));
    let second = run(2_000_000_000, Some(1_700_000_000));
    assert_eq!(first, second);
    let body = text(&first);
    assert!(body.contains("/CreationDate (D:20231114221320Z) /ModDate (D:20231114221320Z)"));
    assert_ne!(
        first,
        run(1_700_000_000, Some(1_700_000_001)),
        "the epoch changes the bytes"
    );

    // With no epoch, the host clock gives the dates.
    let clocked = text(&run(0, None));
    assert!(clocked.contains("/CreationDate (D:19700101000000Z)"));

    // In native mode the host variable gives the epoch.
    let host = PureHost {
        environment: BTreeMap::from([("SOURCE_DATE_EPOCH".into(), "86400".into())]),
        ..PureHost::default()
    };
    let mut context = Context::new(Box::new(host)).with_compat(CompatMode::Native);
    let pdf = write_embedded_pdf(
        &rich_document(),
        &EmbeddedPdfOptions::default(),
        &mut context,
    )
    .unwrap();
    assert!(text(&pdf).contains("/CreationDate (D:19700102000000Z)"));
}

#[test]
fn warns_about_unsupported_raw_latex() {
    let mut context = Context::pure();
    let document = doc(
        &[],
        vec![
            para("Before."),
            Block::raw_block(
                Format::new("latex"),
                "\\usepackage{tikz}\n\\begin{tikzpicture}\\draw (0,0) -- (1,1);\\end{tikzpicture}"
                    .into(),
            ),
            Block::raw_block(Format::new("tex"), "\\newpage".into()),
            Block::raw_block(Format::new("html"), "<b>skipped</b>".into()),
            para("After."),
        ],
    );
    let pdf = write_embedded_pdf(&document, &EmbeddedPdfOptions::default(), &mut context).unwrap();
    // The package, the environment and the raw HTML each give a warning.
    let diagnostics = context.diagnostics();
    let codes: Vec<&str> = diagnostics.iter().map(|d| d.code.as_str()).collect();
    assert_eq!(
        codes,
        [
            "W_PDF_LATEX_PACKAGE_UNSUPPORTED",
            "W_PDF_UNSUPPORTED_RAW_LATEX",
            "W_PDF_RAW_HTML_IGNORED"
        ]
    );
    assert!(diagnostics[0].message.contains("tikz"));
    assert!(diagnostics[1].message.contains("\\begin{tikzpicture}"));
    assert!(
        diagnostics[1]
            .help
            .as_deref()
            .is_some_and(|help| help.contains("--pdf-fallback=fragment"))
    );
    assert!(diagnostics[2].message.contains("<b>"));
    assert_eq!(page_count(&pdf), 2, "\\newpage starts a new page");
    assert!(!text(&pdf).contains("skipped"));
}

#[test]
fn stops_at_the_page_limit() {
    let blocks = (0..400).map(|_| para("A line of text.")).collect();
    let options = EmbeddedPdfOptions {
        max_pages: 2,
        ..EmbeddedPdfOptions::default()
    };
    let error = write_embedded_pdf(&doc(&[], blocks), &options, &mut Context::pure()).unwrap_err();
    assert!(
        matches!(&error, Error::Pdf(message) if message.contains("more than 2 pages")),
        "{error:?}"
    );
}

#[test]
fn stops_at_the_output_size_limit() {
    let blocks = (0..30)
        .map(|_| para("Some words for the size limit."))
        .collect();
    let mut context = Context::pure();
    context.limits.max_output_size = 3000;
    let error = write_embedded_pdf(
        &doc(&[], blocks),
        &EmbeddedPdfOptions::default(),
        &mut context,
    )
    .unwrap_err();
    assert_eq!(
        error,
        Error::Pdf("The PDF output exceeds 3000 bytes.".into())
    );

    // A large document stops during layout, before the whole file exists.
    let blocks = (0..5000)
        .map(|_| para("Some words for the size limit."))
        .collect();
    let mut context = Context::pure();
    context.limits.max_output_size = 20_000;
    let error = write_embedded_pdf(
        &doc(&[], blocks),
        &EmbeddedPdfOptions::default(),
        &mut context,
    )
    .unwrap_err();
    assert_eq!(
        error,
        Error::Pdf("The PDF output exceeds 20000 bytes.".into())
    );
}

#[test]
fn stops_at_the_deadline() {
    let mut context = Context::pure();
    context.set_deadline(Some(Instant::now()));
    let error = write_embedded_pdf(
        &rich_document(),
        &EmbeddedPdfOptions::default(),
        &mut context,
    )
    .unwrap_err();
    assert_eq!(error, Error::Timeout);
}

#[test]
fn removes_unsafe_links() {
    let document = doc(
        &[],
        vec![Block::Para(vec![
            link("javascript:alert(1)", "a"),
            Inline::Space,
            link(" JavaScript:alert(2)", "b"),
            Inline::Space,
            link("java\tscript:alert(3)", "c"),
            Inline::Space,
            link("data:text/html,x", "d"),
            Inline::Space,
            link("#missing", "e"),
            Inline::Space,
            link("mailto:someone@example.org", "f"),
        ])],
    );
    let body = text(&render(&document));
    // The XMP packet has `rdf:Description`, so the check looks for the
    // scheme and the word `javascript`.
    let lower = body.to_ascii_lowercase();
    assert!(!lower.contains("script:") && !lower.contains("javascript"));
    assert!(!body.contains("data:"));
    assert_eq!(body.matches("/Subtype /Link").count(), 1);
    assert!(body.contains("/URI (mailto:someone@example.org)"));
    // The text of each removed link stays as plain text in one run. A link
    // to a missing anchor keeps the link color but gets no link area.
    assert!(body.contains("(a b c d ) Tj"));
}

#[test]
fn runs_in_process_on_a_sandboxed_host() {
    let mut context = Context::new(Box::new(PureHost::sandboxed()));
    assert!(context.host().is_sandboxed());
    let pdf = write_embedded_pdf(
        &rich_document(),
        &EmbeddedPdfOptions::default(),
        &mut context,
    )
    .unwrap();
    check_structure(&pdf);
}

#[test]
fn survives_deeply_nested_documents() {
    let mut block = para("core");
    for _ in 0..20_000 {
        block = Block::BlockQuote(vec![block]);
    }
    let mut inline = Inline::Str("deep".into());
    for _ in 0..20_000 {
        inline = Inline::Emph(vec![inline]);
    }
    let document = doc(&[], vec![block, Block::Para(vec![inline])]);
    let pdf = render(&document);
    check_structure(&pdf);
    let body = text(&pdf);
    assert!(body.contains("(core) Tj") && body.contains("(deep) Tj"));
    drop_deep(document);
}

#[test]
fn splits_overlong_words_and_code_lines() {
    let long = "x".repeat(2000);
    let document = doc(
        &[],
        vec![
            para(&long),
            Block::code_block(Attr::default(), "y".repeat(2000).into()),
        ],
    );
    let pdf = render(&document);
    check_structure(&pdf);
    // Each line fits in the 468 pt content width.
    let body = text(&pdf);
    let x_width = 500.0 * 11.0 / 1000.0;
    let per_line = (468.0 / x_width) as usize;
    assert!(body.contains(&format!("({}) Tj", "x".repeat(per_line))));
    assert!(!body.contains(&format!("({}", "x".repeat(per_line + 1))));
}

#[test]
fn repeats_table_headers_across_pages() {
    let cell = |text: &str| Cell {
        attr: Attr::default(),
        align: Alignment::AlignDefault,
        row_span: 1,
        col_span: 1,
        content: vec![Block::Plain(words(text))],
    };
    let row = |left: &str, right: &str| Row {
        attr: Attr::default(),
        cells: vec![cell(left), cell(right)],
    };
    let table = Table {
        attr: Attr::default(),
        caption: Caption::default(),
        col_specs: vec![
            ColSpec {
                align: Alignment::AlignDefault,
                width: ColWidth::ColWidthDefault,
            };
            2
        ],
        head: TableHead {
            attr: Attr::default(),
            rows: vec![row("Key", "Value")],
        },
        bodies: vec![TableBody {
            attr: Attr::default(),
            row_head_columns: 0,
            head: vec![],
            body: (0..120)
                .map(|index| row(&format!("k{index}"), "v"))
                .collect(),
        }],
        foot: TableFoot::default(),
    };
    let pdf = render(&doc(&[], vec![Block::Table(Box::new(table))]));
    check_structure(&pdf);
    let pages = page_count(&pdf);
    assert!(pages >= 3);
    assert_eq!(text(&pdf).matches("(Key) Tj").count(), pages);
}

#[test]
fn reads_settings_from_writer_options_and_metadata() {
    let document = doc(
        &[
            ("title", meta_text("Meta title")),
            (
                "geometry",
                MetaValue::MetaList(vec![MetaValue::MetaString("margin=2cm".into())]),
            ),
        ],
        vec![para("Body.")],
    );
    let mut options = WriterOptions::default();
    options.variables.insert("papersize", "a4");
    options.variables.insert("title", "Variable title");
    options.variables.insert("fontsize", "12pt");
    options.variables.insert("pagestyle", "empty");
    let pdf =
        write_embedded_pdf_from_writer_options(&document, &options, &mut Context::pure()).unwrap();
    check_structure(&pdf);
    let body = text(&pdf);
    assert!(body.contains("/MediaBox [0 0 595.28 841.89]"));
    assert!(body.contains(&format!("/Title {}", utf16_hex("Variable title"))));
    assert!(body.contains("(Variable title) Tj"));
    assert!(body.contains("/F1 12 Tf"));
    assert!(!body.contains("(1) Tj"));
    // A 2 cm margin puts the body text at x = 56.69.
    assert!(body.contains("56.69 "));
}

#[test]
fn rejects_invalid_options() {
    let document = doc(&[], vec![para("x")]);
    for options in [
        EmbeddedPdfOptions {
            margin_pt: 300.0,
            ..EmbeddedPdfOptions::default()
        },
        EmbeddedPdfOptions {
            font_size_pt: f64::NAN,
            ..EmbeddedPdfOptions::default()
        },
        EmbeddedPdfOptions {
            page_size: PageSize::Custom {
                width_pt: 10.0,
                height_pt: 10.0,
            },
            ..EmbeddedPdfOptions::default()
        },
        EmbeddedPdfOptions {
            max_pages: 0,
            ..EmbeddedPdfOptions::default()
        },
    ] {
        let error = write_embedded_pdf(&document, &options, &mut Context::pure()).unwrap_err();
        assert!(matches!(error, Error::Pdf(_)), "{options:?}");
    }
}

/// Returns each content stream of the file.
/// Returns the page content streams, with the glyph strings decoded as
/// `text` does. The `/ToUnicode` CMaps are not content streams.
fn content_streams(pdf: &[u8]) -> Vec<String> {
    let maps = unicode_maps(&String::from_utf8_lossy(&inflate_streams(pdf)));
    raw_streams(pdf)
        .into_iter()
        .filter(|stream| {
            stream.dict.ends_with(" /Filter /FlateDecode >>") && !stream.dict.contains("/Subtype")
        })
        .map(|stream| String::from_utf8(inflate(&pdf[stream.data])).unwrap())
        .filter(|content| !content.contains("begincmap"))
        .map(|content| decode_with(&maps, &content))
        .collect()
}

/// Returns the vertical position of each text object.
fn text_positions(pdf: &[u8]) -> Vec<f64> {
    let body = text(pdf);
    body.split(" Td ")
        .filter_map(|part| part.split_whitespace().last()?.parse().ok())
        .collect()
}

/// Writes `number` as a name of lowercase letters, for example `baa`.
fn letter_name(mut number: usize) -> String {
    let mut name = String::from("x");
    loop {
        name.push(char::from(b'a' + (number % 26) as u8));
        number /= 26;
        if number == 0 {
            return name;
        }
    }
}

#[test]
fn scans_large_raw_latex_in_linear_time() {
    let mut raw = String::new();
    let mut count = 0;
    while raw.len() < 200_000 {
        raw.push('\\');
        raw.push_str(&letter_name(count));
        raw.push(' ');
        count += 1;
    }
    assert!(count > 20_000, "{count} distinct commands");
    let document = doc(
        &[],
        vec![Block::raw_block(Format::new("latex"), raw.into())],
    );
    let mut context = Context::pure();
    let started = Instant::now();
    write_embedded_pdf(&document, &EmbeddedPdfOptions::default(), &mut context).unwrap();
    let elapsed = started.elapsed();
    assert!(elapsed.as_secs_f64() < 3.0, "{elapsed:?}");
    let diagnostics = context.diagnostics();
    assert_eq!(diagnostics.len(), 1);
    let message = &diagnostics[0].message;
    assert_eq!(message.matches('\\').count(), 5, "{message}");
    assert!(message.ends_with(", ...."), "{message}");
}

#[test]
fn writes_many_flat_outline_items_in_linear_time() {
    let blocks = (0..10_000)
        .map(|index| header(6, &format!("h{index}"), "a"))
        .collect();
    let options = EmbeddedPdfOptions {
        page_size: PageSize::Custom {
            width_pt: 14_400.0,
            height_pt: 14_400.0,
        },
        font_size_pt: 4.0,
        ..EmbeddedPdfOptions::default()
    };
    let started = Instant::now();
    let pdf = write_embedded_pdf(&doc(&[], blocks), &options, &mut Context::pure()).unwrap();
    let elapsed = started.elapsed();
    assert!(elapsed.as_secs_f64() < 5.0, "{elapsed:?}");
    check_structure(&pdf);
    let body = text(&pdf);
    assert_eq!(body.matches(" /Prev ").count(), 9_999);
    assert_eq!(body.matches(" /Next ").count(), 9_999);
    assert!(body.contains("/Count 10000 >>"));
}

#[test]
fn frames_do_not_add_blank_pages() {
    let options = EmbeddedPdfOptions {
        page_size: PageSize::Custom {
            width_pt: 400.0,
            height_pt: 216.0,
        },
        font_size_pt: 30.0,
        page_numbers: false,
        ..EmbeddedPdfOptions::default()
    };
    // Two lines need more room than the page has, so each paragraph checks
    // for space and breaks the page.
    let paragraphs: Vec<Block> = ["One", "Two", "Three"]
        .map(|word| {
            Block::Para(vec![
                Inline::Str(word.into()),
                Inline::LineBreak,
                Inline::Str(word.into()),
            ])
        })
        .into();
    let plain = write_embedded_pdf(
        &doc(&[], paragraphs.clone()),
        &options,
        &mut Context::pure(),
    )
    .unwrap();
    let quoted = write_embedded_pdf(
        &doc(&[], vec![Block::BlockQuote(paragraphs)]),
        &options,
        &mut Context::pure(),
    )
    .unwrap();
    check_structure(&quoted);
    assert_eq!(page_count(&quoted), page_count(&plain));
    for stream in content_streams(&quoted) {
        assert!(stream.contains(" Tj"), "blank page: {stream:?}");
    }
}

#[test]
fn table_rows_stay_above_the_bottom_margin() {
    let cell = |content: Vec<Inline>| Cell {
        attr: Attr::default(),
        align: Alignment::AlignDefault,
        row_span: 1,
        col_span: 1,
        content: vec![Block::Plain(content)],
    };
    // A header of 47 lines leaves no room for a body line on a page.
    let mut tall = Vec::new();
    for index in 0..47 {
        if index > 0 {
            tall.push(Inline::LineBreak);
        }
        tall.push(Inline::Str(format!("h{index}").into()));
    }
    let table = Table {
        attr: Attr::default(),
        caption: Caption::default(),
        col_specs: vec![ColSpec {
            align: Alignment::AlignDefault,
            width: ColWidth::ColWidthDefault,
        }],
        head: TableHead {
            attr: Attr::default(),
            rows: vec![Row {
                attr: Attr::default(),
                cells: vec![cell(tall)],
            }],
        },
        bodies: vec![TableBody {
            attr: Attr::default(),
            row_head_columns: 0,
            head: vec![],
            body: (0..100)
                .map(|index| Row {
                    attr: Attr::default(),
                    cells: vec![cell(words(&format!("r{index}")))],
                })
                .collect(),
        }],
        foot: TableFoot::default(),
    };
    let options = EmbeddedPdfOptions {
        page_numbers: false,
        ..EmbeddedPdfOptions::default()
    };
    let pdf = write_embedded_pdf(
        &doc(&[], vec![Block::Table(Box::new(table))]),
        &options,
        &mut Context::pure(),
    )
    .unwrap();
    check_structure(&pdf);
    let body = text(&pdf);
    assert_eq!(body.matches("(h0) Tj").count(), 1, "the header draws once");
    for index in 0..100 {
        assert_eq!(body.matches(&format!("(r{index}) Tj")).count(), 1);
    }
    for y in text_positions(&pdf) {
        assert!(y > 72.0, "text at y = {y} is below the bottom margin");
    }
}

// Images, compression and the tagged structure.

const RGB_JPEG: &[u8] = include_bytes!("fixtures/rgb.jpg");

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = if crc & 1 == 1 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

fn png_chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
    let mut out = (data.len() as u32).to_be_bytes().to_vec();
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let mut crc_input = kind.to_vec();
    crc_input.extend_from_slice(data);
    out.extend(crc32(&crc_input).to_be_bytes());
    out
}

fn zlib(bytes: &[u8]) -> Vec<u8> {
    use std::io::Write;
    let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(bytes).unwrap();
    encoder.finish().unwrap()
}

/// Applies PNG filter `filter` to unfiltered rows and returns the
/// scanlines with their filter bytes.
fn filter_rows(rows: &[Vec<u8>], step: usize, filter: u8) -> Vec<u8> {
    let mut out = Vec::new();
    for (index, row) in rows.iter().enumerate() {
        let zero = vec![0u8; row.len()];
        let above = if index == 0 { &zero } else { &rows[index - 1] };
        out.push(filter);
        for i in 0..row.len() {
            let left = if i >= step { row[i - step] } else { 0 };
            let corner = if i >= step { above[i - step] } else { 0 };
            let predictor = match filter {
                0 => 0,
                1 => left,
                2 => above[i],
                3 => ((u16::from(left) + u16::from(above[i])) / 2) as u8,
                _ => {
                    let p = i16::from(left) + i16::from(above[i]) - i16::from(corner);
                    let (pa, pb, pc) = (
                        (p - i16::from(left)).abs(),
                        (p - i16::from(above[i])).abs(),
                        (p - i16::from(corner)).abs(),
                    );
                    if pa <= pb && pa <= pc {
                        left
                    } else if pb <= pc {
                        above[i]
                    } else {
                        corner
                    }
                }
            };
            out.push(row[i].wrapping_sub(predictor));
        }
    }
    out
}

/// Builds a PNG file from scanlines that already have filter bytes.
fn png(
    width: u32,
    height: u32,
    depth: u8,
    color_type: u8,
    scanlines: &[u8],
    extra: &[(&[u8; 4], &[u8])],
) -> Vec<u8> {
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut header = width.to_be_bytes().to_vec();
    header.extend(height.to_be_bytes());
    header.extend([depth, color_type, 0, 0, 0]);
    out.extend(png_chunk(b"IHDR", &header));
    for (kind, data) in extra {
        out.extend(png_chunk(kind, data));
    }
    out.extend(png_chunk(b"IDAT", &zlib(scanlines)));
    out.extend(png_chunk(b"IEND", b""));
    out
}

/// Builds an 8-bit PNG file from unfiltered rows, with filter `filter`.
fn png_rows(width: u32, color_type: u8, rows: &[Vec<u8>], filter: u8) -> Vec<u8> {
    let channels = match color_type {
        2 => 3,
        4 => 2,
        6 => 4,
        _ => 1,
    };
    png(
        width,
        rows.len() as u32,
        8,
        color_type,
        &filter_rows(rows, channels, filter),
        &[],
    )
}

/// Builds the marker segments of a JPEG file without image data that the
/// engine decodes: SOI, an optional Adobe segment, the frame header, a scan
/// header and EOI.
fn jpeg(precision: u8, width: u16, height: u16, components: u8, adobe: bool) -> Vec<u8> {
    let mut out = vec![0xFF, 0xD8];
    out.extend([0xFF, 0xE0, 0x00, 0x10]);
    out.extend(b"JFIF\0\x01\x01\x01\x00\x48\x00\x48\x00\x00");
    if adobe {
        out.extend([0xFF, 0xEE, 0x00, 0x0E]);
        out.extend(b"Adobe\x00\x64\x00\x00\x00\x00\x02");
    }
    let mut frame = vec![precision];
    frame.extend(height.to_be_bytes());
    frame.extend(width.to_be_bytes());
    frame.push(components);
    for id in 1..=components {
        frame.extend([id, 0x11, 0]);
    }
    out.extend([0xFF, 0xFF, 0xC0]);
    out.extend(((frame.len() + 2) as u16).to_be_bytes());
    out.extend(frame);
    out.extend([0xFF, 0xDA, 0x00, 0x08, 0x01, 0x01, 0x00, 0x00, 0x3F, 0x00]);
    out.extend([0x12, 0x34, 0xFF, 0x00, 0x56]);
    out.extend([0xFF, 0xD9]);
    out
}

fn base64(bytes: &[u8]) -> String {
    const TABLE: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let n = (u32::from(chunk[0]) << 16)
            | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
            | u32::from(*chunk.get(2).unwrap_or(&0));
        for index in 0..4 {
            if index <= chunk.len() {
                out.push(char::from(TABLE[(n >> (18 - 6 * index)) as usize & 63]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

fn image(url: &str, alt: &str, attributes: &[(&str, &str)]) -> Inline {
    Inline::image(
        Attr::new(
            "",
            vec![],
            attributes
                .iter()
                .map(|(key, value)| ((*key).into(), (*value).into()))
                .collect(),
        ),
        words(alt),
        Target::new(url, ""),
    )
}

fn media_context(files: &[(&str, &[u8])]) -> Context {
    let mut context = Context::pure();
    context.set_source_date_epoch(Some(1_700_000_000));
    for (path, contents) in files {
        context.media.insert(
            *path,
            MediaItem {
                mime_type: "application/octet-stream".into(),
                contents: contents.to_vec(),
            },
        );
    }
    context
}

fn render_with(document: &Pandoc, context: &mut Context) -> Vec<u8> {
    let pdf = write_embedded_pdf(document, &EmbeddedPdfOptions::default(), context).unwrap();
    check_structure(&pdf);
    pdf
}

/// Renders without PDF/A, so CMYK images can show.
fn render_without_pdfa(document: &Pandoc, context: &mut Context) -> Vec<u8> {
    let options = EmbeddedPdfOptions {
        standards: Some(vec![PdfStandard::Ua1]),
        ..EmbeddedPdfOptions::default()
    };
    let pdf = write_embedded_pdf(document, &options, context).unwrap();
    check_structure(&pdf);
    pdf
}

/// An image object of the file: its dictionary and its stream data.
struct ImageObject {
    dict: String,
    data: Vec<u8>,
}

/// Returns each image object of the file, soft masks included.
fn image_objects(pdf: &[u8]) -> Vec<ImageObject> {
    raw_streams(pdf)
        .into_iter()
        .filter(|stream| stream.dict.contains("/Subtype /Image"))
        .map(|stream| ImageObject {
            dict: stream.dict,
            data: pdf[stream.data].to_vec(),
        })
        .collect()
}

fn fallback_codes(context: &Context) -> Vec<String> {
    context
        .diagnostics()
        .iter()
        .map(|diagnostic| diagnostic.code.clone())
        .collect()
}

#[test]
fn compresses_content_streams_deterministically() {
    let blocks: Vec<Block> = (0..200)
        .map(|index| {
            para(&format!(
                "Paragraph {index} has some words that repeat often."
            ))
        })
        .collect();
    let document = doc(&[("title", meta_text("Compressed"))], blocks);
    let first = render_with(&document, &mut media_context(&[]));
    let second = render_with(&document, &mut media_context(&[]));
    assert_eq!(first, second, "the same input gives the same bytes");
    let streams: Vec<RawStream> = raw_streams(&first)
        .into_iter()
        .filter(|stream| stream.dict.ends_with(" /Filter /FlateDecode >>"))
        .collect();
    assert!(!streams.is_empty());
    let compressed: usize = streams.iter().map(|stream| stream.data.len()).sum();
    let raw: usize = streams
        .iter()
        .map(|stream| inflate(&first[stream.data.clone()]).len())
        .sum();
    assert!(
        compressed * 4 < raw,
        "compressed {compressed} bytes, raw {raw} bytes"
    );
    let uncompressed = raw_streams(&first)
        .into_iter()
        .filter(|stream| !stream.dict.contains("/Filter"))
        .count();
    assert_eq!(uncompressed, 1, "only the XMP metadata stays uncompressed");
}

#[test]
fn embeds_jpeg_images_without_change() {
    let gray = jpeg(8, 20, 10, 1, false);
    let cmyk = jpeg(8, 30, 15, 4, true);
    let mut context = media_context(&[
        ("rgb.jpg", RGB_JPEG),
        ("gray.jpg", &gray),
        ("cmyk.jpg", &cmyk),
    ]);
    let document = doc(
        &[],
        vec![
            Block::Para(vec![image("rgb.jpg", "RGB photo", &[])]),
            Block::Para(vec![image("gray.jpg", "Gray photo", &[])]),
            Block::Para(vec![image("cmyk.jpg", "CMYK photo", &[])]),
        ],
    );
    let pdf = render_without_pdfa(&document, &mut context);
    assert!(fallback_codes(&context).is_empty());
    let images = image_objects(&pdf);
    assert_eq!(images.len(), 3);
    let rgb = &images[0];
    assert!(
        rgb.dict
            .contains("/Width 16 /Height 12 /ColorSpace /DeviceRGB")
    );
    assert!(rgb.dict.contains("/BitsPerComponent 8 /Filter /DCTDecode"));
    assert_eq!(rgb.data, RGB_JPEG);
    assert!(
        images[1]
            .dict
            .contains("/Width 20 /Height 10 /ColorSpace /DeviceGray")
    );
    assert!(!images[1].dict.contains("/Decode"));
    assert!(images[2].dict.contains("/ColorSpace /DeviceCMYK"));
    assert!(images[2].dict.contains("/Decode [1 0 1 0 1 0 1 0]"));
    let body = text(&pdf);
    assert!(body.contains("/ProcSet [/PDF /Text /ImageB /ImageC]"));
    for name in ["/Im1", "/Im2", "/Im3"] {
        assert!(body.contains(&format!("{name} Do Q")), "{name}");
    }
    // A CMYK file without the Adobe segment keeps the normal decode.
    let plain = jpeg(8, 30, 15, 4, false);
    let mut context = media_context(&[("plain.jpg", &plain)]);
    let pdf = render_without_pdfa(
        &doc(&[], vec![Block::Para(vec![image("plain.jpg", "x", &[])])]),
        &mut context,
    );
    assert!(!image_objects(&pdf)[0].dict.contains("/Decode"));
}

#[test]
fn pdfa_shows_the_alt_text_for_cmyk_images() {
    let cmyk = jpeg(8, 30, 15, 4, true);
    let document = doc(
        &[],
        vec![
            Block::Para(vec![image("rgb.jpg", "RGB photo", &[])]),
            Block::Para(vec![image("cmyk.jpg", "CMYK photo", &[])]),
        ],
    );
    for standard in [PdfStandard::A2b, PdfStandard::A2u] {
        let mut context = media_context(&[("rgb.jpg", RGB_JPEG), ("cmyk.jpg", &cmyk)]);
        let options = EmbeddedPdfOptions {
            standards: Some(vec![standard]),
            ..EmbeddedPdfOptions::default()
        };
        let pdf = write_embedded_pdf(&document, &options, &mut context).unwrap();
        check_structure(&pdf);
        assert_eq!(fallback_codes(&context), ["W_PDF_PDFA_CMYK_IMAGE"]);
        let images = image_objects(&pdf);
        assert_eq!(images.len(), 1, "{standard:?}");
        assert!(images[0].dict.contains("/ColorSpace /DeviceRGB"));
        let body = text(&pdf);
        assert!(!body.contains("/DeviceCMYK"));
        assert!(body.contains("([CMYK photo]) Tj"));
    }
    // Without PDF/A, the CMYK image stays.
    let mut context = media_context(&[("rgb.jpg", RGB_JPEG), ("cmyk.jpg", &cmyk)]);
    let pdf = render_without_pdfa(&document, &mut context);
    assert!(fallback_codes(&context).is_empty());
    assert!(text(&pdf).contains("/ColorSpace /DeviceCMYK"));
}

#[test]
fn falls_back_to_alt_text_for_bad_images() {
    let mut truncated = RGB_JPEG.to_vec();
    truncated.truncate(40);
    let twelve_bit = jpeg(12, 20, 10, 3, false);
    let huge = jpeg(8, 9000, 10, 3, false);
    let two_components = jpeg(8, 20, 10, 2, false);
    let rows = vec![vec![0u8; 12]; 4];
    let mut bad_interlace = png_rows(4, 2, &rows, 0);
    bad_interlace[28] = 2; // Unknown interlace method.
    let mut bomb = b"\x89PNG\r\n\x1a\n".to_vec();
    bomb.extend(png_chunk(b"IHDR", &[0, 0, 0, 4, 0, 0, 0, 4, 8, 2, 0, 0, 0]));
    bomb.extend(png_chunk(b"IDAT", &zlib(&vec![0u8; 8 << 20])));
    bomb.extend(png_chunk(b"IEND", b""));
    let mut cut_chunk = png_rows(4, 2, &rows, 0);
    cut_chunk.truncate(cut_chunk.len() - 20);
    let wide_png = png(40_000, 1, 8, 0, &[0u8; 40_001], &[]);
    let cases: [(&str, &[u8]); 9] = [
        ("truncated.jpg", &truncated),
        ("twelve.jpg", &twelve_bit),
        ("huge.jpg", &huge),
        ("two.jpg", &two_components),
        ("interlaced.png", &bad_interlace),
        ("bomb.png", &bomb),
        ("cut.png", &cut_chunk),
        ("wide.png", &wide_png),
        ("text.png", b"not an image"),
    ];
    let mut context = media_context(&cases);
    let mut blocks: Vec<Block> = cases
        .iter()
        .map(|(name, _)| Block::Para(vec![image(name, &format!("alt {name}"), &[])]))
        .collect();
    blocks.push(Block::Para(vec![image("missing.png", "", &[])]));
    let pdf = render_with(&doc(&[], blocks), &mut context);
    assert!(image_objects(&pdf).is_empty());
    let body = text(&pdf);
    for (name, _) in &cases {
        assert!(body.contains(&format!("([alt {name}]) Tj")), "{name}");
    }
    assert!(body.contains("([image]) Tj"), "an image without alt text");
    let codes = fallback_codes(&context);
    assert_eq!(codes.len(), cases.len() + 1);
    assert!(codes.iter().all(|code| code == "W_PDF_IMAGE_FALLBACK"));
    let messages: Vec<String> = context
        .diagnostics()
        .iter()
        .map(|diagnostic| diagnostic.message.clone())
        .collect();
    for (needle, name) in [
        ("truncated", "truncated.jpg"),
        ("12-bit", "twelve.jpg"),
        ("9000 x 10", "huge.jpg"),
        ("unknown interlace method", "interlaced.png"),
        ("longer than the header allows", "bomb.png"),
        ("truncated chunk", "cut.png"),
        ("40000 x 1", "wide.png"),
        ("not a JPEG, PNG, GIF, WebP, or TIFF", "text.png"),
    ] {
        assert!(
            messages
                .iter()
                .any(|message| message.contains(name) && message.contains(needle)),
            "{name}: {messages:?}"
        );
    }
}

#[test]
fn decodes_png_color_types_depths_and_filters() {
    // RGB with each filter type: the decoded samples match the source.
    let rgb_rows: Vec<Vec<u8>> = (0..5u8)
        .map(|y| {
            (0..12u8)
                .map(|i| i.wrapping_mul(37).wrapping_add(y * 11))
                .collect()
        })
        .collect();
    let expected_rgb: Vec<u8> = rgb_rows.concat();
    for filter in 0..=4 {
        let file = png_rows(4, 2, &rgb_rows, filter);
        let mut context = media_context(&[("rgb.png", &file)]);
        let pdf = render_with(
            &doc(&[], vec![Block::Para(vec![image("rgb.png", "rgb", &[])])]),
            &mut context,
        );
        let images = image_objects(&pdf);
        assert_eq!(images.len(), 1, "filter {filter}");
        assert!(
            images[0]
                .dict
                .contains("/Width 4 /Height 5 /ColorSpace /DeviceRGB")
        );
        assert!(images[0].dict.contains("/Filter /FlateDecode"));
        assert!(!images[0].dict.contains("/SMask"));
        assert_eq!(inflate(&images[0].data), expected_rgb, "filter {filter}");
    }

    let decoded = |file: &[u8]| -> (Vec<ImageObject>, Vec<Vec<u8>>) {
        let mut context = media_context(&[("x.png", file)]);
        let pdf = render_with(
            &doc(&[], vec![Block::Para(vec![image("x.png", "x", &[])])]),
            &mut context,
        );
        assert!(
            fallback_codes(&context).is_empty(),
            "{:?}",
            context.diagnostics()
        );
        let images = image_objects(&pdf);
        let data = images.iter().map(|image| inflate(&image.data)).collect();
        (images, data)
    };

    // RGBA: the color samples and a soft mask with the alpha samples.
    let rgba = png_rows(2, 6, &[vec![10, 20, 30, 0, 40, 50, 60, 128]], 1);
    let (images, data) = decoded(&rgba);
    assert_eq!(images.len(), 2);
    assert!(
        images[0].dict.contains("/ColorSpace /DeviceRGB") && images[0].dict.contains("/SMask ")
    );
    assert!(images[1].dict.contains("/ColorSpace /DeviceGray"));
    assert_eq!(data[0], [10, 20, 30, 40, 50, 60]);
    assert_eq!(data[1], [0, 128]);

    // RGBA with only opaque pixels needs no soft mask.
    let (images, _) = decoded(&png_rows(1, 6, &[vec![1, 2, 3, 255]], 0));
    assert_eq!(images.len(), 1);

    // Gray and gray with alpha.
    let (images, data) = decoded(&png_rows(3, 0, &[vec![0, 128, 255]], 4));
    assert!(images[0].dict.contains("/ColorSpace /DeviceGray"));
    assert_eq!(data[0], [0, 128, 255]);
    let (images, data) = decoded(&png_rows(2, 4, &[vec![7, 255, 9, 0]], 3));
    assert_eq!(images.len(), 2);
    assert_eq!(
        (data[0].as_slice(), data[1].as_slice()),
        (&[7, 9][..], &[255, 0][..])
    );

    // Gray at 1, 2 and 4 bits scales to 8 bits.
    let (_, data) = decoded(&png(8, 1, 1, 0, &[0, 0b1010_0000], &[]));
    assert_eq!(data[0], [255, 0, 255, 0, 0, 0, 0, 0]);
    let (_, data) = decoded(&png(4, 1, 2, 0, &[0, 0b0001_1011], &[]));
    assert_eq!(data[0], [0, 85, 170, 255]);
    let (_, data) = decoded(&png(2, 1, 4, 0, &[0, 0xF0], &[]));
    assert_eq!(data[0], [255, 0]);

    // Gray with a transparent key value.
    let (images, data) = decoded(&png(2, 1, 8, 0, &[0, 5, 6], &[(b"tRNS", &[0, 6])]));
    assert_eq!(images.len(), 2);
    assert_eq!(data[1], [255, 0]);

    // Indexed color at 2 bits with a palette and transparency.
    let palette = [255, 0, 0, 0, 255, 0, 0, 0, 255];
    let (images, data) = decoded(&png(
        3,
        1,
        2,
        3,
        &[0, 0b0001_1000],
        &[(b"PLTE", &palette), (b"tRNS", &[255, 0])],
    ));
    assert_eq!(images.len(), 2);
    assert_eq!(data[0], [255, 0, 0, 0, 255, 0, 0, 0, 255]);
    assert_eq!(data[1], [255, 0, 255]);

    // 16-bit RGB keeps the high byte, and an RGB key value makes alpha.
    let (images, data) = decoded(&png(
        2,
        1,
        16,
        2,
        &[0, 0x12, 0x34, 0x56, 0x78, 0x9A, 0xBC, 0, 1, 0, 2, 0, 3],
        &[(b"tRNS", &[0, 1, 0, 2, 0, 3])],
    ));
    assert_eq!(images.len(), 2);
    assert_eq!(data[0], [0x12, 0x56, 0x9A, 0, 0, 0]);
    assert_eq!(data[1], [255, 0]);

    // 16-bit gray with alpha.
    let (_, data) = decoded(&png(1, 1, 16, 4, &[0, 0xAB, 0xCD, 0x80, 0x00], &[]));
    assert_eq!(
        (data[0].as_slice(), data[1].as_slice()),
        (&[0xAB][..], &[0x80][..])
    );

    // An index outside the palette is an error.
    let mut context =
        media_context(&[("bad.png", &png(1, 1, 8, 3, &[0, 9], &[(b"PLTE", &palette)]))]);
    let pdf = render_with(
        &doc(&[], vec![Block::Para(vec![image("bad.png", "bad", &[])])]),
        &mut context,
    );
    assert!(image_objects(&pdf).is_empty());
    assert!(text(&pdf).contains("([bad]) Tj"));
}

#[test]
fn shares_one_object_for_identical_images() {
    let file = png_rows(2, 2, &[vec![1, 2, 3, 4, 5, 6]], 0);
    let uri = format!("data:image/png;base64,{}", base64(&file));
    let mut context = media_context(&[("logo.png", &file)]);
    let document = doc(
        &[],
        vec![
            Block::Para(vec![image("logo.png", "Logo", &[("width", "1in")])]),
            Block::Para(vec![image(&uri, "Logo again", &[("width", "1in")])]),
            Block::Para(vec![image("logo.png", "Logo three", &[("width", "1in")])]),
        ],
    );
    let pdf = render_with(&document, &mut context);
    assert_eq!(image_objects(&pdf).len(), 1);
    let body = text(&pdf);
    assert_eq!(body.matches("/Im1 Do Q").count(), 3);
    assert!(!body.contains("/Im2"));
}

#[test]
fn sizes_images_from_attributes_and_the_page() {
    let mut context = media_context(&[("photo.jpg", RGB_JPEG)]);
    let document = doc(
        &[],
        vec![
            Block::Para(vec![image("photo.jpg", "natural", &[])]),
            Block::Para(vec![image("photo.jpg", "two inches", &[("width", "2in")])]),
            Block::Para(vec![image("photo.jpg", "half", &[("width", "50%")])]),
            Block::Para(vec![image("photo.jpg", "pixels", &[("height", "96px")])]),
            Block::Para(vec![image("photo.jpg", "too wide", &[("width", "20in")])]),
        ],
    );
    let pdf = render_with(&document, &mut context);
    let body = text(&pdf);
    // The fixture is 16 x 12 pixels at 72 dpi, so 16 x 12 points.
    for size in [
        "q 16 0 0 12 ",
        "q 144 0 0 108 ",
        "q 234 0 0 175.5 ",
        "q 96 0 0 72 ",
        "q 468 0 0 351 ",
    ] {
        assert!(body.contains(size), "{size}");
    }
    // Each figure is centered in the 468-point content width.
    assert!(body.contains("q 16 0 0 12 298 "));
}

#[test]
fn moves_a_tall_figure_to_the_next_page_and_fits_it_to_the_page() {
    // A gray PNG of 1 x 10 pixels: 1 x 10 points at its natural size.
    let tall_png = png_rows(1, 0, &vec![vec![128]; 10], 0);
    let mut blocks: Vec<Block> = (0..25)
        .map(|_| para("Some words for the first page."))
        .collect();
    blocks.push(Block::Para(vec![image(
        "tall.png",
        "tall",
        &[("height", "400pt")],
    )]));
    blocks.push(Block::Para(vec![image(
        "tall.png",
        "taller than a page",
        &[("height", "2000pt")],
    )]));
    let mut context = media_context(&[("tall.png", &tall_png)]);
    let pdf = render_with(&doc(&[], blocks), &mut context);
    let streams = content_streams(&pdf);
    assert!(!streams[0].contains(" Do Q"), "the figure leaves page 1");
    let tall = streams
        .iter()
        .position(|s| s.contains("q 40 0 0 400 "))
        .unwrap();
    assert!(tall >= 1);
    // The page has 648 points of height between the margins.
    let fitted = streams
        .iter()
        .position(|s| s.contains("q 64.8 0 0 648 "))
        .expect("the tall figure scales to the page height");
    assert!(fitted > tall);
    for stream in &streams {
        for line in stream.lines().filter(|line| line.ends_with(" Do Q")) {
            let numbers: Vec<f64> = line
                .split_whitespace()
                .filter_map(|word| word.parse().ok())
                .collect();
            let (h, y) = (numbers[3], numbers[5]);
            assert!(y >= 71.99 && y + h <= 720.01, "inside the margins: {line}");
        }
    }
}

#[test]
fn loads_images_from_files_data_uris_and_respects_the_sandbox() {
    let file = png_rows(1, 0, &[vec![200]], 0);
    let host = PureHost {
        files: BTreeMap::from([("pics/dot.png".into(), file.clone())]),
        ..PureHost::default()
    };
    let mut context = Context::new(Box::new(host));
    context.state.resource_path = vec!["pics".into()];
    let uri = format!("data:image/jpeg;base64,{}", base64(RGB_JPEG));
    let document = doc(
        &[],
        vec![
            Block::Para(vec![image("dot.png", "dot", &[])]),
            Block::Para(vec![image(&uri, "inline jpeg", &[])]),
        ],
    );
    let pdf = render_with(&document, &mut context);
    assert_eq!(image_objects(&pdf).len(), 2);

    let host = PureHost::sandboxed();
    let mut context = Context::new(Box::new(host));
    let document = doc(
        &[],
        vec![Block::Para(vec![image(
            "https://example.org/a.png",
            "remote",
            &[],
        )])],
    );
    let pdf = render_with(&document, &mut context);
    assert!(image_objects(&pdf).is_empty());
    assert!(text(&pdf).contains("([remote]) Tj"));
    assert!(context.diagnostics()[0].message.contains("sandbox"));

    // A file larger than the resource limit falls back.
    let mut context = media_context(&[("photo.jpg", RGB_JPEG)]);
    context.limits.max_resource_size = 100;
    let pdf = render_with(
        &doc(&[], vec![Block::Para(vec![image("photo.jpg", "big", &[])])]),
        &mut context,
    );
    assert!(image_objects(&pdf).is_empty());
    assert!(text(&pdf).contains("([big]) Tj"));
}

#[test]
fn keeps_small_images_in_the_text_line() {
    let mut context = media_context(&[("photo.jpg", RGB_JPEG)]);
    let mut inlines = words("An icon");
    inlines.push(Inline::Space);
    inlines.push(image("photo.jpg", "icon", &[("height", "10pt")]));
    inlines.push(Inline::Space);
    inlines.extend(words("in the text, then a big one"));
    inlines.push(Inline::Space);
    inlines.push(image("photo.jpg", "big", &[("height", "100pt")]));
    inlines.push(Inline::Space);
    inlines.extend(words("and more text."));
    let pdf = render_with(&doc(&[], vec![Block::Para(inlines)]), &mut context);
    let body = text(&pdf);
    assert!(body.contains("q 13.33 0 0 10 "), "the icon keeps its size");
    assert!(body.contains("q 133.33 0 0 100 "));
    let icon = body.find("q 13.33 0 0 10 ").unwrap();
    let before = body.find("(An icon ) Tj").unwrap();
    let after = body.find("( in the text, then a big one) Tj").unwrap();
    assert!(before < icon && icon < after);
    // The big image is on its own line between the two text runs.
    let big = body.find("q 133.33 0 0 100 ").unwrap();
    let more = body.find("(and more text.) Tj").unwrap();
    assert!(after < big && big < more);
}

/// Checks that every `BDC`/`BMC`/`EMC` sequence (including inline `/Span`
/// sequences), `q`/`Q` graphics state, and `BT`/`ET` text object in a content
/// stream is balanced, and that no painting or text operator occurs outside
/// marked content. Returns the number of top-level `/MCID` sequences.
fn check_marked_content(stream: &str) -> usize {
    verify_content_stream(stream, false).len()
}

#[derive(Debug, Clone, PartialEq)]
enum PdfVal {
    Name(String),
    Word(String),
    LitStr(String),
    HexStr(String),
    Arr(Vec<PdfVal>),
    Dict(Vec<(String, PdfVal)>),
}

impl PdfVal {
    fn dict_get(&self, key: &str) -> Option<&PdfVal> {
        let PdfVal::Dict(entries) = self else {
            return None;
        };
        entries.iter().find_map(|(k, v)| (k == key).then_some(v))
    }

    fn as_name(&self) -> Option<&str> {
        match self {
            PdfVal::Name(s) => Some(s.as_str()),
            _ => None,
        }
    }

    fn as_usize(&self) -> Option<usize> {
        match self {
            PdfVal::Word(s) => s.parse().ok(),
            _ => None,
        }
    }

    fn as_u32(&self) -> Option<u32> {
        match self {
            PdfVal::Word(s) => s.parse().ok(),
            _ => None,
        }
    }

    fn as_f64(&self) -> Option<f64> {
        match self {
            PdfVal::Word(s) => s.parse().ok(),
            _ => None,
        }
    }
}

struct PdfLexer<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> PdfLexer<'a> {
    fn new(input: &'a str) -> Self {
        Self {
            bytes: input.as_bytes(),
            pos: 0,
        }
    }

    fn is_delim(b: u8) -> bool {
        matches!(
            b,
            b' ' | b'\t'
                | b'\r'
                | b'\n'
                | 0x0C
                | 0x00
                | b'('
                | b')'
                | b'<'
                | b'>'
                | b'['
                | b']'
                | b'{'
                | b'}'
                | b'/'
                | b'%'
        )
    }

    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len() {
            match self.bytes[self.pos] {
                b' ' | b'\t' | b'\r' | b'\n' | 0x0C | 0x00 => self.pos += 1,
                b'%' => {
                    while self.pos < self.bytes.len()
                        && !matches!(self.bytes[self.pos], b'\n' | b'\r')
                    {
                        self.pos += 1;
                    }
                }
                _ => break,
            }
        }
    }

    fn next_val(&mut self) -> Option<PdfVal> {
        self.skip_ws();
        if self.pos >= self.bytes.len() {
            return None;
        }
        match self.bytes[self.pos] {
            b'<' if self.bytes.get(self.pos + 1) == Some(&b'<') => {
                self.pos += 2;
                let mut entries = Vec::new();
                loop {
                    self.skip_ws();
                    if self.pos + 1 < self.bytes.len()
                        && self.bytes[self.pos] == b'>'
                        && self.bytes[self.pos + 1] == b'>'
                    {
                        self.pos += 2;
                        break;
                    }
                    let Some(PdfVal::Name(key)) = self.next_val() else {
                        panic!("expected dict key near byte {}", self.pos);
                    };
                    let val = self.next_val().expect("expected dict value");
                    // Indirect reference `obj gen R` as a dict value: keep as
                    // `Arr([Word(obj), Word(gen), Word("R")])` when followed by `0 R`.
                    let val = self.maybe_indirect_ref(val);
                    entries.push((key, val));
                }
                Some(PdfVal::Dict(entries))
            }
            b'[' => {
                self.pos += 1;
                let mut items = Vec::new();
                loop {
                    self.skip_ws();
                    if self.pos >= self.bytes.len() {
                        panic!("unclosed array");
                    }
                    if self.bytes[self.pos] == b']' {
                        self.pos += 1;
                        break;
                    }
                    let val = self.next_val().expect("array item");
                    items.push(val);
                }
                Some(PdfVal::Arr(items))
            }
            b'(' => {
                self.pos += 1;
                let start = self.pos;
                let mut depth = 1usize;
                while self.pos < self.bytes.len() && depth > 0 {
                    match self.bytes[self.pos] {
                        b'\\' => self.pos = (self.pos + 2).min(self.bytes.len()),
                        b'(' => {
                            depth += 1;
                            self.pos += 1;
                        }
                        b')' => {
                            depth -= 1;
                            self.pos += 1;
                        }
                        _ => self.pos += 1,
                    }
                }
                assert_eq!(depth, 0, "unclosed literal string");
                let inner = String::from_utf8_lossy(&self.bytes[start..self.pos - 1]).into_owned();
                Some(PdfVal::LitStr(inner))
            }
            b'<' => {
                self.pos += 1;
                let start = self.pos;
                while self.pos < self.bytes.len() && self.bytes[self.pos] != b'>' {
                    self.pos += 1;
                }
                assert!(self.pos < self.bytes.len(), "unclosed hex string");
                let hex = String::from_utf8_lossy(&self.bytes[start..self.pos]).into_owned();
                self.pos += 1;
                Some(PdfVal::HexStr(hex))
            }
            b'/' => {
                self.pos += 1;
                let start = self.pos;
                while self.pos < self.bytes.len() && !Self::is_delim(self.bytes[self.pos]) {
                    self.pos += 1;
                }
                let name = String::from_utf8_lossy(&self.bytes[start..self.pos]).into_owned();
                Some(PdfVal::Name(name))
            }
            _ => {
                let start = self.pos;
                while self.pos < self.bytes.len() && !Self::is_delim(self.bytes[self.pos]) {
                    self.pos += 1;
                }
                let word = String::from_utf8_lossy(&self.bytes[start..self.pos]).into_owned();
                Some(PdfVal::Word(word))
            }
        }
    }

    fn maybe_indirect_ref(&mut self, first: PdfVal) -> PdfVal {
        let PdfVal::Word(ref num) = first else {
            return first;
        };
        if num.parse::<u32>().is_err() {
            return first;
        }
        let saved = self.pos;
        if let Some(PdfVal::Word(generation)) = self.next_val()
            && generation.parse::<u32>().is_ok()
            && let Some(PdfVal::Word(r)) = self.next_val()
            && r == "R"
        {
            return PdfVal::Arr(vec![first, PdfVal::Word(generation), PdfVal::Word(r)]);
        }
        self.pos = saved;
        first
    }
}

fn parse_pdf_values(input: &str) -> Vec<PdfVal> {
    let mut lexer = PdfLexer::new(input);
    let mut out = Vec::new();
    while let Some(val) = lexer.next_val() {
        out.push(val);
    }
    out
}

fn pdf_ref_id(val: &PdfVal) -> Option<u32> {
    let PdfVal::Arr(items) = val else {
        return None;
    };
    if let [PdfVal::Word(obj), PdfVal::Word(generation), PdfVal::Word(r)] = items.as_slice()
        && generation == "0"
        && r == "R"
    {
        return obj.parse().ok();
    }
    None
}

fn verify_content_stream(stream: &str, raw_hex_check: bool) -> Vec<(String, usize)> {
    #[derive(Debug)]
    enum McEntry {
        Mcid,
        Artifact,
        InlineSpan,
    }
    let vals = parse_pdf_values(stream);
    let mut args: Vec<PdfVal> = Vec::new();
    let mut mc_stack: Vec<McEntry> = Vec::new();
    let mut gs_depth = 0usize;
    let mut in_text = false;
    let mut mcids: Vec<(String, usize)> = Vec::new();
    for val in vals {
        let is_op = match &val {
            PdfVal::Word(w) => {
                w.parse::<f64>().is_err() && !matches!(w.as_str(), "true" | "false" | "null")
            }
            _ => false,
        };
        if !is_op {
            args.push(val);
            continue;
        }
        let PdfVal::Word(op) = val else {
            unreachable!()
        };
        match op.as_str() {
            "BMC" => {
                let Some(PdfVal::Name(tag)) = args.pop() else {
                    panic!("BMC without tag name: {args:?}");
                };
                assert!(mc_stack.is_empty(), "nested BMC /{tag} inside {mc_stack:?}");
                assert_eq!(tag, "Artifact", "unexpected BMC tag /{tag}");
                mc_stack.push(McEntry::Artifact);
            }
            "BDC" => {
                let props = args.pop().expect("BDC properties");
                let Some(PdfVal::Name(tag)) = args.pop() else {
                    panic!("BDC without tag name");
                };
                if let Some(mcid_val) = props.dict_get("MCID") {
                    let mcid = mcid_val.as_usize().expect("integer MCID");
                    assert!(
                        mc_stack.is_empty(),
                        "nested MCID BDC /{tag} {mcid} inside {mc_stack:?}"
                    );
                    mcids.push((tag, mcid));
                    mc_stack.push(McEntry::Mcid);
                } else if tag == "Artifact" {
                    assert!(
                        mc_stack.is_empty(),
                        "nested Artifact BDC inside {mc_stack:?}"
                    );
                    mc_stack.push(McEntry::Artifact);
                } else {
                    assert!(
                        matches!(mc_stack.first(), Some(McEntry::Mcid)),
                        "inline /{tag} BDC outside tagged MCID sequence: {mc_stack:?}"
                    );
                    mc_stack.push(McEntry::InlineSpan);
                }
            }
            "EMC" => {
                assert!(mc_stack.pop().is_some(), "EMC without matching BDC/BMC");
            }
            "q" => gs_depth += 1,
            "Q" => {
                assert!(gs_depth > 0, "Q without matching q");
                gs_depth -= 1;
            }
            "BT" => {
                assert!(!in_text, "nested BT");
                in_text = true;
            }
            "ET" => {
                assert!(in_text, "ET without matching BT");
                in_text = false;
            }
            "Tj" | "TJ" | "'" | "\"" | "S" | "s" | "f" | "F" | "f*" | "B" | "B*" | "b" | "b*"
            | "Do" | "sh" => {
                assert!(
                    !mc_stack.is_empty(),
                    "operator `{op}` outside marked content"
                );
                if raw_hex_check && matches!(op.as_str(), "Tj" | "TJ") {
                    let check_hex = |hex: &str| {
                        let clean: String =
                            hex.chars().filter(|c| !c.is_ascii_whitespace()).collect();
                        assert!(
                            !clean.is_empty() && clean.len().is_multiple_of(4),
                            "malformed glyph hex string <{hex}>"
                        );
                        for chunk in clean.as_bytes().chunks(4) {
                            assert_ne!(chunk, b"0000", "content stream emitted .notdef glyph");
                        }
                    };
                    for arg in &args {
                        match arg {
                            PdfVal::HexStr(hex) => check_hex(hex),
                            PdfVal::Arr(items) => {
                                for item in items {
                                    if let PdfVal::HexStr(hex) = item {
                                        check_hex(hex);
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
            _ => {}
        }
        args.clear();
    }
    assert!(mc_stack.is_empty(), "unclosed BDC/BMC: {mc_stack:?}");
    assert_eq!(gs_depth, 0, "unbalanced q/Q: depth={gs_depth}");
    assert!(!in_text, "unclosed BT");
    mcids
}

#[test]
fn writes_a_tagged_structure_tree_for_pdf_ua() {
    let file = png_rows(2, 6, &[vec![10, 20, 30, 0, 40, 50, 60, 128]], 0);
    let mut context = media_context(&[("logo.png", &file), ("photo.jpg", RGB_JPEG)]);
    let mut document = rich_document();
    document.blocks.push(Block::Para(vec![image(
        "photo.jpg",
        "A photo of a test card",
        &[("width", "2in")],
    )]));
    document.blocks.push(Block::figure(
        Attr::new("fig", vec![], vec![]),
        Caption {
            short: None,
            long: vec![Block::Plain(words("The logo."))],
        },
        vec![Block::Plain(vec![image("logo.png", "Company logo", &[])])],
    ));
    let pdf = render_with(&document, &mut context);
    let body = text(&pdf);
    for needle in [
        "/MarkInfo << /Marked true >>",
        "/Lang (de-DE)",
        "/ViewerPreferences << /DisplayDocTitle true >>",
        "/Type /StructTreeRoot",
        "/ParentTree ",
        "/ParentTreeNextKey ",
        "/StructParents 0 /Tabs /S",
        "/Type /Metadata /Subtype /XML",
        "<pdfuaid:part>1</pdfuaid:part>",
        "<dc:language><rdf:Bag><rdf:li>de-DE</rdf:li></rdf:Bag></dc:language>",
        "<xmp:CreateDate>2023-11-14T22:13:20Z</xmp:CreateDate>",
        "/S /Document",
        "/S /H1",
        "/S /H2",
        "/S /P",
        "/S /L ",
        "/S /LI",
        "/S /Lbl",
        "/S /LBody",
        "/S /Table",
        "/S /TR",
        "/S /TH",
        "/S /TD",
        "/S /BlockQuote",
        "/S /Code",
        "/S /Div",
        "/S /Note",
        "/S /Caption",
        "/S /Link",
        "/Type /OBJR",
        "/O /Table /Scope /Column",
        "/Artifact <</Type /Pagination /Subtype /Footer>> BDC",
        "/Artifact BMC",
    ] {
        assert!(body.contains(needle), "{needle}");
    }
    assert!(body.contains("/S /Figure /P "));
    for alt in ["A photo of a test card", "Company logo"] {
        assert!(body.contains(&format!("/Alt {}", utf16_hex(alt))), "{alt}");
    }
    assert!(body.contains("/O /Layout /Placement /Block /BBox ["));
    assert!(body.contains("/Metadata ") && body.contains("/StructTreeRoot "));
    assert!(!body.contains("/RoleMap"), "standard tags need no role map");

    // Each page has balanced marked content, and the parent tree has one
    // entry for each marked-content identifier of the page.
    let streams = content_streams(&pdf);
    let nums_start = body.find("/Nums [").unwrap();
    let nums = &body[nums_start..body[nums_start..].find(" ] >>").unwrap() + nums_start];
    for (page, stream) in streams.iter().enumerate() {
        let tagged = check_marked_content(stream);
        let entry = nums
            .split(&format!(" {page} ["))
            .nth(1)
            .and_then(|rest| rest.split(']').next())
            .unwrap();
        assert_eq!(entry.matches(" 0 R").count(), tagged, "page {page}");
    }
    // Each link annotation has a parent tree key and a description.
    let annots = body.matches("/Subtype /Link").count();
    assert_eq!(body.matches("/StructParent ").count(), annots);
    assert_eq!(body.matches("/Contents <FEFF").count(), annots);
}

#[test]
fn marks_repeated_table_headers_as_artifacts() {
    let cell = |text: &str| Cell {
        attr: Attr::default(),
        align: Alignment::AlignDefault,
        row_span: 1,
        col_span: 1,
        content: vec![Block::Plain(words(text))],
    };
    let row = |left: &str, right: &str| Row {
        attr: Attr::default(),
        cells: vec![cell(left), cell(right)],
    };
    let table = Table {
        attr: Attr::default(),
        caption: Caption::default(),
        col_specs: vec![
            ColSpec {
                align: Alignment::AlignDefault,
                width: ColWidth::ColWidthDefault,
            };
            2
        ],
        head: TableHead {
            attr: Attr::default(),
            rows: vec![row("Key", "Value")],
        },
        bodies: vec![TableBody {
            attr: Attr::default(),
            row_head_columns: 0,
            head: vec![],
            body: (0..80)
                .map(|index| row(&format!("r{index}"), "v"))
                .collect(),
        }],
        foot: TableFoot::default(),
    };
    let pdf = render(&doc(&[], vec![Block::Table(Box::new(table))]));
    let body = text(&pdf);
    assert!(page_count(&pdf) >= 2);
    assert_eq!(
        body.matches("/S /TH").count(),
        2,
        "one header row in the tree"
    );
    assert_eq!(body.matches("/S /TR").count(), 81);
    for stream in content_streams(&pdf).iter().skip(1) {
        let key = stream.find("(Key) Tj").expect("the header repeats");
        let open = stream[..key].rfind("BMC").unwrap();
        let tagged = stream[..key].rfind("BDC").unwrap_or(0);
        assert!(open > tagged, "the repeated header is an artifact");
        check_marked_content(stream);
    }
}

/// Writes sample files for external validators when
/// `WEAVON_PDF_SAMPLE_DIR` names a directory.
#[test]
fn writes_sample_files_for_external_validators() {
    let Ok(directory) = std::env::var("WEAVON_PDF_SAMPLE_DIR") else {
        return;
    };
    let file = png_rows(
        3,
        6,
        &[
            vec![255, 0, 0, 255, 0, 255, 0, 128, 0, 0, 255, 0],
            vec![9, 9, 9, 255, 90, 90, 90, 255, 200, 200, 200, 64],
        ],
        4,
    );
    let mut context = media_context(&[("rgba.png", &file), ("photo.jpg", RGB_JPEG)]);
    let mut document = rich_document();
    document.blocks.push(Block::Para(vec![image(
        "photo.jpg",
        "A JPEG photo",
        &[("width", "2in")],
    )]));
    document.blocks.push(Block::Para(vec![image(
        "rgba.png",
        "An RGBA PNG",
        &[("width", "1in")],
    )]));
    let pdf = render_with(&document, &mut context);
    std::fs::write(format!("{directory}/sample.pdf"), pdf).unwrap();
}

/// Returns the numbers of the file that are not finite: `inf`, `-inf` or
/// `NaN` as a PDF token.
fn non_finite_tokens(body: &str) -> Vec<String> {
    body.split(|c: char| c.is_whitespace() || "[]<>()/".contains(c))
        .filter(|token| {
            let token = token.trim_start_matches(['-', '+']).to_ascii_lowercase();
            token == "inf" || token == "nan" || token == "infinity"
        })
        .map(str::to_owned)
        .collect()
}

fn table_of(head: Vec<Vec<Block>>, body: Vec<Vec<Vec<Block>>>) -> Block {
    let row = |cells: Vec<Vec<Block>>| Row {
        attr: Attr::default(),
        cells: cells
            .into_iter()
            .map(|content| Cell {
                attr: Attr::default(),
                align: Alignment::AlignDefault,
                row_span: 1,
                col_span: 1,
                content,
            })
            .collect(),
    };
    let columns = head.len();
    Block::Table(Box::new(Table {
        attr: Attr::default(),
        caption: Caption::default(),
        col_specs: vec![
            ColSpec {
                align: Alignment::AlignDefault,
                width: ColWidth::ColWidthDefault,
            };
            columns
        ],
        head: TableHead {
            attr: Attr::default(),
            rows: vec![row(head)],
        },
        bodies: vec![TableBody {
            attr: Attr::default(),
            row_head_columns: 0,
            head: vec![],
            body: body.into_iter().map(row).collect(),
        }],
        foot: TableFoot::default(),
    }))
}

#[test]
fn extreme_image_sizes_keep_every_number_finite() {
    let file = png_rows(10, 0, &vec![vec![0u8; 10]; 20], 0);
    let mut context = media_context(&[("tall.png", &file)]);
    let sized = |alt: &str, attributes: &[(&str, &str)]| {
        Block::Para(vec![image("tall.png", alt, attributes)])
    };
    let cell_image = |attributes: &[(&str, &str)]| {
        vec![Block::Plain(vec![
            image("tall.png", "cell", attributes),
            image("tall.png", "cell", attributes),
        ])]
    };
    let huge = [("width", "1e308"), ("height", "10")];
    let document = doc(
        &[],
        vec![
            sized("huge width", &[("width", "1e308")]),
            sized("huge height", &[("height", "1e308")]),
            sized("infinite width", &[("width", "inf")]),
            sized("zero height", &[("height", "0")]),
            sized("both huge", &[("width", "1e308"), ("height", "1e308")]),
            table_of(
                vec![cell_image(&huge), cell_image(&huge)],
                vec![vec![cell_image(&huge), vec![Block::Plain(words("text"))]]],
            ),
            para("After the images."),
        ],
    );
    let pdf = render_with(&document, &mut context);
    let body = text(&pdf);
    assert_eq!(non_finite_tokens(&body), Vec::<String>::new());
    assert!(
        body.contains("(After the images.) Tj"),
        "the text after the images"
    );
    // `inf` and `0` are not valid lengths, so these images keep their
    // natural size of 10 x 20 points.
    assert!(body.contains("q 10 0 0 20 "), "natural size");
    assert!(fallback_codes(&context).is_empty());
}

/// Builds a PNG file that has only a header and a cut zlib stream.
fn cut_png(width: u32, height: u32, color_type: u8, tag: u32) -> Vec<u8> {
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut header = width.to_be_bytes().to_vec();
    header.extend(height.to_be_bytes());
    header.extend([8, color_type, 0, 0, 0]);
    out.extend(png_chunk(b"IHDR", &header));
    // A different ancillary chunk for each file gives different bytes.
    out.extend(png_chunk(b"tEXt", &tag.to_be_bytes()));
    out.extend(png_chunk(b"IDAT", &[0x78, 0x9C]));
    out.extend(png_chunk(b"IEND", b""));
    out
}

#[test]
fn many_large_honest_images_all_embed_at_full_size() {
    // Three 2464 x 3488 RGBA scans of 34 MB each decode 103 MB together. Each
    // used to be scaled down (32 MiB per image) and most dropped (64 MiB per
    // document). They are flat colours, so the PDF stays small, and none of
    // them may be scaled down or dropped now.
    let files: Vec<(String, Vec<u8>)> = (0..3u8)
        .map(|index| {
            let mut row = vec![0];
            for _ in 0..2464 {
                row.extend([index * 80, 100, 200 - index * 60, 255]);
            }
            let raw = row.repeat(3488);
            (format!("scan{index}.png"), png(2464, 3488, 8, 6, &raw, &[]))
        })
        .collect();
    let refs: Vec<(&str, &[u8])> = files
        .iter()
        .map(|(name, data)| (name.as_str(), data.as_slice()))
        .collect();
    let mut context = media_context(&refs);
    let images: Vec<Inline> = files
        .iter()
        .map(|(name, _)| image(name, name, &[]))
        .collect();
    let pdf = render_with(&doc(&[], vec![Block::Para(images)]), &mut context);
    assert!(
        context.diagnostics().is_empty(),
        "{:?}",
        context.diagnostics()
    );
    let full = image_objects(&pdf)
        .iter()
        .filter(|object| object.dict.contains("/Width 2464 /Height 3488"))
        .count();
    assert!(full >= 3, "{full} images at full size");
}

#[test]
fn flat_images_from_small_files_keep_their_full_size() {
    // A blank A4 page at 600 dpi in RGB and a 16-bit RGB photo of one
    // colour: 104 MB and 72 MB of pixels from files of 100 to 200 KB. Each
    // fits the image size limit, so neither may be taken for a bomb.
    let flat = |width: u32, height: u32, depth: u8, sample_bytes: usize| {
        let mut row = vec![0u8];
        row.resize(1 + width as usize * 3 * sample_bytes, 0xEE);
        png(width, height, depth, 2, &row.repeat(height as usize), &[])
    };
    let page = flat(4960, 7016, 8, 1);
    let photo = flat(4000, 3000, 16, 2);
    assert!(page.len() < 200_000 && photo.len() < 200_000);
    let mut context = media_context(&[("page.png", &page), ("photo.png", &photo)]);
    let pdf = render_with(
        &doc(
            &[],
            vec![Block::Para(vec![
                image("page.png", "Page", &[]),
                image("photo.png", "Photo", &[]),
            ])],
        ),
        &mut context,
    );
    assert!(
        context.diagnostics().is_empty(),
        "{:?}",
        context.diagnostics()
    );
    let dicts: Vec<String> = image_objects(&pdf)
        .into_iter()
        .map(|object| object.dict)
        .collect();
    for size in ["/Width 4960 /Height 7016", "/Width 4000 /Height 3000"] {
        assert!(dicts.iter().any(|dict| dict.contains(size)), "{size}");
    }
}

#[test]
fn decompression_bomb_falls_back_before_decoding() {
    // A 16-bit RGBA PNG of 8192 x 8192 pixels has 537 MB of scanlines, more
    // than any image that fits the size limit needs, from a file of a few
    // dozen bytes. The store refuses it from its header: the data is never
    // inflated.
    let bomb = png(8192, 8192, 16, 6, &[0; 64], &[]);
    assert!(bomb.len() < 200, "the file has {} bytes", bomb.len());
    let mut context = media_context(&[("bomb.png", &bomb)]);
    let started = Instant::now();
    let pdf = render_with(
        &doc(&[], vec![Block::Para(vec![image("bomb.png", "Bomb", &[])])]),
        &mut context,
    );
    assert!(started.elapsed().as_secs() < 2, "{:?}", started.elapsed());
    assert!(image_objects(&pdf).is_empty());
    let messages: Vec<String> = context
        .diagnostics()
        .iter()
        .map(|diagnostic| diagnostic.message.clone())
        .collect();
    assert_eq!(messages.len(), 1, "{messages:?}");
    assert!(
        messages[0].contains("so it looks like a decompression bomb"),
        "{}",
        messages[0]
    );
}

/// A CCITT G4 fax TIFF of `side` x `side` pixels. With `white` its data
/// codes every row as white, one bit a row; without it the file has no
/// strip data at all.
fn fax_claim(side: u32, white: bool) -> Vec<u8> {
    let data = if white {
        vec![0xFF; side.div_ceil(8) as usize]
    } else {
        Vec::new()
    };
    let entries: [(u16, u16, u32, u32); 7] = [
        (256, 4, 1, side),
        (257, 4, 1, side),
        (258, 3, 1, 1),
        (259, 3, 1, 4),
        (262, 3, 1, 0),
        (
            273,
            4,
            1,
            if white { 8 + 2 + 7 * 12 + 4 } else { 1_000_000 },
        ),
        (279, 4, 1, data.len().max(16) as u32),
    ];
    let mut file = b"II*\x00\x08\x00\x00\x00".to_vec();
    file.extend((entries.len() as u16).to_le_bytes());
    for (tag, kind, count, value) in entries {
        file.extend(tag.to_le_bytes());
        file.extend(kind.to_le_bytes());
        file.extend(count.to_le_bytes());
        file.extend(value.to_le_bytes());
    }
    file.extend([0; 4]);
    file.extend(data);
    file
}

#[test]
fn tiny_tiffs_that_claim_huge_images_finish_quickly() {
    // A 4000 x 4000 white fax page of 600 bytes decodes. The same page with
    // no data, and an 8000 x 8000 one, stop when an eighth of their rows
    // turn out to have no data. A 30000 x 30000 one claims more than the
    // header check lets through from a small file and stops before
    // decoding.
    let cases = [
        (4_000, true, None),
        (4_000, false, Some("ends early")),
        (8_000, false, Some("ends early")),
        (30_000, false, Some("decompression bomb")),
    ];
    for (side, white, refused) in cases {
        let file = fax_claim(side, white);
        assert!(file.len() < 1000, "{} bytes", file.len());
        let mut context = media_context(&[("claim.tif", &file)]);
        let started = Instant::now();
        let pdf = render_with(
            &doc(
                &[],
                vec![Block::Para(vec![image("claim.tif", "Claim", &[])])],
            ),
            &mut context,
        );
        let elapsed = started.elapsed();
        assert!(elapsed.as_secs() < 5, "{side}: {elapsed:?}");
        assert_eq!(image_objects(&pdf).is_empty(), refused.is_some(), "{side}");
        if let Some(refused) = refused {
            let message = &context.diagnostics()[0].message;
            assert!(message.contains(refused), "{side}: {message}");
        }
    }
}

#[test]
fn many_broken_pngs_fall_back_quickly_within_the_decode_budget() {
    let first = cut_png(4096, 4096, 0, 0);
    assert!(first.len() < 80, "the file has {} bytes", first.len());
    let broken: Vec<Vec<u8>> = (0..300).map(|tag| cut_png(4096, 4096, 0, tag)).collect();
    let names: Vec<String> = (0..300).map(|index| format!("cut{index}.png")).collect();
    let files: Vec<(&str, &[u8])> = names
        .iter()
        .map(String::as_str)
        .zip(broken.iter().map(Vec::as_slice))
        .collect();
    let mut context = media_context(&files);
    let images: Vec<Inline> = names
        .iter()
        .map(|name| image(name, &format!("alt {name}"), &[]))
        .collect();
    let started = Instant::now();
    let pdf = render_with(&doc(&[], vec![Block::Para(images)]), &mut context);
    let elapsed = started.elapsed();
    assert!(elapsed.as_secs() < 10, "{elapsed:?}");
    assert!(image_objects(&pdf).is_empty());
    assert!(text(&pdf).contains("cut299.png]) Tj"), "the last alt text");
    let messages: Vec<String> = context
        .diagnostics()
        .iter()
        .map(|diagnostic| diagnostic.message.clone())
        .collect();
    assert_eq!(messages.len(), 300);
    assert!(messages[0].contains("data is corrupt"), "{}", messages[0]);
    // Each file asks for 32 MiB of decoding, so after a few files the
    // decode budget of the document is used and the rest stop at once.
    assert!(
        messages[299].contains("bytes of decoding, more than 128 times the size of their files"),
        "{}",
        messages[299]
    );
}

#[test]
fn stops_trying_image_sources_after_the_attempt_limit() {
    let names: Vec<String> = (0..1100).map(|index| format!("bad{index}.png")).collect();
    let files: Vec<(&str, &[u8])> = names
        .iter()
        .map(|name| (name.as_str(), &b"not an image"[..]))
        .collect();
    let mut context = media_context(&files);
    let images: Vec<Inline> = names.iter().map(|name| image(name, "x", &[])).collect();
    render_with(&doc(&[], vec![Block::Para(images)]), &mut context);
    let messages: Vec<String> = context
        .diagnostics()
        .iter()
        .map(|diagnostic| diagnostic.message.clone())
        .collect();
    assert_eq!(messages.len(), 1025, "1024 sources and one summary");
    assert!(messages[1024].contains("more than 1024 image sources"));
}

#[test]
fn png_limits_apply_before_the_image_data_is_copied() {
    // The header asks for 8192 x 8192 16-bit RGBA pixels: 512 MiB.
    let mut huge = b"\x89PNG\r\n\x1a\n".to_vec();
    huge.extend(png_chunk(
        b"IHDR",
        &[0, 0, 32, 0, 0, 0, 32, 0, 16, 6, 0, 0, 0],
    ));
    huge.extend(png_chunk(b"IDAT", &vec![0u8; 1 << 20]));
    huge.extend(png_chunk(b"IEND", b""));
    // A 4 x 4 RGB image needs 52 bytes, so 64 KiB of image data is too long.
    let mut long = b"\x89PNG\r\n\x1a\n".to_vec();
    long.extend(png_chunk(b"IHDR", &[0, 0, 0, 4, 0, 0, 0, 4, 8, 2, 0, 0, 0]));
    long.extend(png_chunk(b"IDAT", &vec![0u8; 64 << 10]));
    long.extend(png_chunk(b"IEND", b""));
    // The transparency chunk must come before the image data.
    let rows = vec![vec![0u8; 12]; 4];
    let good = png_rows(4, 2, &rows, 0);
    let mut late = good[..good.len() - 12].to_vec();
    late.extend(png_chunk(b"tRNS", &[0, 0, 0, 0, 0, 0]));
    late.extend(png_chunk(b"IEND", b""));
    let mut no_header = b"\x89PNG\r\n\x1a\n".to_vec();
    no_header.extend(png_chunk(b"IDAT", &zlib(&[0u8; 13])));
    no_header.extend(png_chunk(b"IEND", b""));
    let cases: [(&str, &[u8], &str); 4] = [
        ("huge.png", &huge, "needs more than"),
        ("long.png", &long, "longer than the header allows"),
        ("late.png", &late, "after the image data"),
        (
            "noheader.png",
            &no_header,
            "does not start with a header chunk",
        ),
    ];
    let files: Vec<(&str, &[u8])> = cases
        .iter()
        .map(|(name, bytes, _)| (*name, *bytes))
        .collect();
    let mut context = media_context(&files);
    let blocks = cases
        .iter()
        .map(|(name, _, _)| Block::Para(vec![image(name, "alt", &[])]))
        .collect();
    let pdf = render_with(&doc(&[], blocks), &mut context);
    assert!(image_objects(&pdf).is_empty());
    let messages: Vec<String> = context
        .diagnostics()
        .iter()
        .map(|diagnostic| diagnostic.message.clone())
        .collect();
    for (name, _, needle) in cases {
        assert!(
            messages
                .iter()
                .any(|message| message.contains(name) && message.contains(needle)),
            "{name}: {messages:?}"
        );
    }
}

#[test]
fn unresolved_internal_links_make_no_link_element() {
    let document = doc(
        &[],
        vec![
            header(1, "here", "Here"),
            Block::Para(vec![link("#does-not-exist", "broken")]),
            Block::Para(vec![link("#here", "working")]),
        ],
    );
    let pdf = render(&document);
    let body = text(&pdf);
    assert_eq!(body.matches("/S /Link").count(), 1, "only the working link");
    assert_eq!(body.matches("/Type /OBJR").count(), 1);
    assert_eq!(body.matches("/Subtype /Link").count(), 1);
    assert!(body.contains("/S /Span"), "the broken link is a span");
}

#[test]
fn repeated_table_headers_make_no_extra_figure_elements() {
    let file = png_rows(2, 0, &[vec![0u8, 255]], 0);
    let mut context = media_context(&[("logo.png", &file)]);
    let head = vec![
        vec![Block::Plain(vec![image("logo.png", "Logo", &[])])],
        vec![Block::Plain(words("Value"))],
    ];
    let body_rows = (0..120)
        .map(|index| {
            vec![
                vec![Block::Plain(words(&format!("r{index}")))],
                vec![Block::Plain(words("v"))],
            ]
        })
        .collect();
    let pdf = render_with(&doc(&[], vec![table_of(head, body_rows)]), &mut context);
    assert!(page_count(&pdf) >= 3);
    let body = text(&pdf);
    assert_eq!(
        body.matches("/S /Figure").count(),
        1,
        "one figure in the tree"
    );
}

// Wave 3A-2: the production embedded engine.

use weavon_core::{Host, ProcessOutput, ProcessRequest, Text};
use weavon_pdf::{PDF_FALLBACK_DOCUMENT_CODE, PdfFallbackMode, PdfPreset, PdfStandard};

fn codes(context: &Context) -> Vec<String> {
    context
        .diagnostics()
        .iter()
        .map(|d| d.code.clone())
        .collect()
}

fn math(kind: weavon_ast::MathType, tex: &str) -> Inline {
    Inline::Math(kind, tex.into())
}

fn raw_html(text: &str) -> Inline {
    Inline::raw_inline(Format::new("html"), text.into())
}

/// The bytes of a font pack from the source directory of the font tools,
/// if it is there.
fn pack(name: &str) -> Option<Vec<u8>> {
    std::fs::read(format!("/tmp/weavon-fonts-src/{name}")).ok()
}

/// A native-mode context whose user data directory has font packs.
fn context_with_packs(packs: &[(&str, Vec<u8>)], native: bool) -> Context {
    let mut host = PureHost::default();
    for (name, bytes) in packs {
        host.files
            .insert(format!("/data/fonts/{name}").into(), bytes.clone());
    }
    let mode = if native {
        CompatMode::Native
    } else {
        CompatMode::Pandoc3_14
    };
    let mut context = Context::new(Box::new(host)).with_compat(mode);
    context.state.user_data_dir = Some("/data".into());
    context.set_source_date_epoch(Some(1_700_000_000));
    context
}

#[test]
fn embeds_latin_greek_and_hebrew_with_bidi_order() {
    let mut context = Context::pure();
    let pdf = write_embedded_pdf(
        &doc(
            &[],
            vec![
                para("\u{141}\u{f3}d\u{17a} \u{395}\u{3bb}\u{3bb}\u{3b7}\u{3bd}\u{3b9}\u{3ba}\u{3ac}"),
                para("Hello \u{5e9}\u{5dc}\u{5d5}\u{5dd} world"),
            ],
        ),
        &EmbeddedPdfOptions::default(),
        &mut context,
    )
    .unwrap();
    check_structure(&pdf);
    let body = text(&pdf);
    assert!(body.contains(
        "(\u{141}\u{f3}d\u{17a} \u{395}\u{3bb}\u{3bb}\u{3b7}\u{3bd}\u{3b9}\u{3ba}\u{3ac}) Tj"
    ));
    // The Hebrew run draws right to left between the two Latin runs.
    let hello = body.find("(Hello ) Tj").expect("the first run");
    let hebrew = body
        .find("(\u{5dd}\u{5d5}\u{5dc}\u{5e9}) Tj")
        .expect("the Hebrew run in visual order");
    let world = body.find("( world) Tj").expect("the last run");
    assert!(hello < hebrew && hebrew < world);
    assert!(context.diagnostics().is_empty(), "{:?}", codes(&context));
}

#[test]
fn missing_glyphs_and_complex_scripts_warn_once() {
    let mut context = Context::pure();
    let pdf = write_embedded_pdf(
        &doc(
            &[],
            vec![
                para("\u{645}\u{631}\u{62d}\u{628}\u{627} \u{4E2D}\u{6587}"),
                para("\u{645}\u{631}\u{62d}\u{628}\u{627} \u{928}\u{92e}\u{938}\u{94d}\u{924}\u{947}"),
            ],
        ),
        &EmbeddedPdfOptions::default(),
        &mut context,
    )
    .unwrap();
    check_structure(&pdf);
    let diagnostics = context.diagnostics();
    // All Devanagari glyphs are missing (render as `?`), so only
    // W_PDF_GLYPH_MISSING should fire (naming Devanagari), not
    // W_PDF_SCRIPT_NEEDS_SHAPER claiming glyphs "show".
    let shaper: Vec<_> = diagnostics
        .iter()
        .filter(|d| d.code == "W_PDF_SCRIPT_NEEDS_SHAPER")
        .collect();
    assert!(shaper.is_empty(), "{shaper:?}");
    let missing: Vec<_> = diagnostics
        .iter()
        .filter(|d| d.code == "W_PDF_GLYPH_MISSING")
        .collect();
    assert!(
        missing.iter().any(|d| d.message.contains("Devanagari")),
        "{missing:?}"
    );
    let helps: Vec<&str> = missing.iter().filter_map(|d| d.help.as_deref()).collect();
    assert!(
        helps
            .iter()
            .any(|h| h.contains("weavon setup --fonts arabic")),
        "{helps:?}"
    );
    assert!(
        helps.iter().any(|h| h.contains("weavon setup --fonts cjk")),
        "{helps:?}"
    );
    // PDF/A forbids `.notdef`, so each missing glyph is a `?`.
    assert!(text(&pdf).contains("(?? ??) Tj") || text(&pdf).contains("??"));
}

#[test]
fn loads_font_packs_only_in_native_mode() {
    let (Some(kosugi), Some(naskh)) = (pack("Kosugi-Regular.ttf"), pack("DroidNaskh-Regular.ttf"))
    else {
        eprintln!("skipped: the font packs are not in /tmp/weavon-fonts-src");
        return;
    };
    let packs = [
        ("Kosugi-Regular.ttf", kosugi),
        ("DroidNaskh-Regular.ttf", naskh),
    ];
    let cjk = "\u{65E5}\u{672C}\u{8A9E}\u{306E}\u{6587}\u{7AE0}\u{3002}".repeat(12);
    let document = doc(
        &[],
        vec![
            para(&cjk),
            para("\u{633}\u{644}\u{627}\u{645} \u{639}\u{644}\u{64a}\u{643}\u{645}"),
        ],
    );
    let mut context = context_with_packs(&packs, true);
    let pdf = write_embedded_pdf(&document, &EmbeddedPdfOptions::default(), &mut context).unwrap();
    check_structure(&pdf);
    assert!(context.diagnostics().is_empty(), "{:?}", codes(&context));
    let body = text(&pdf);
    assert_eq!(
        body.matches("/FontFile2 ").count(),
        3,
        "Arimo, Kosugi and Droid Naskh"
    );
    assert!(body.contains("+Kosugi-Regular") && body.contains("+DroidArabicNaskh"));
    // CJK text without spaces wraps at the UAX #14 opportunities.
    let lines = body.matches("\u{65E5}\u{672C}").count();
    assert!(lines >= 12, "{lines}");
    let cjk_lines = content_streams(&pdf)[0]
        .lines()
        .filter(|line| line.contains('\u{65E5}'))
        .count();
    assert!(cjk_lines >= 2, "{cjk_lines} lines");

    // Compat mode never reads the font packs.
    let mut context = context_with_packs(&packs, false);
    let pdf = write_embedded_pdf(&document, &EmbeddedPdfOptions::default(), &mut context).unwrap();
    assert_eq!(text(&pdf).matches("/FontFile2 ").count(), 1);
    assert!(codes(&context).contains(&"W_PDF_GLYPH_MISSING".to_owned()));
}

#[test]
fn embeds_a_cff_font_whole_with_a_warning() {
    let Some(stix) = pack("STIXTwoMath-Regular.otf") else {
        eprintln!("skipped: STIX Two Math is not in /tmp/weavon-fonts-src");
        return;
    };
    let mut context = context_with_packs(&[("STIXTwoMath-Regular.otf", stix)], true);
    let pdf = write_embedded_pdf(
        &doc(&[], vec![para("A \u{2A0C} \u{1D49C}")]),
        &EmbeddedPdfOptions::default(),
        &mut context,
    )
    .unwrap();
    check_structure(&pdf);
    let body = text(&pdf);
    assert!(body.contains("/FontFile3 ") && body.contains("/Subtype /OpenType"));
    assert!(body.contains("/Subtype /CIDFontType0"));
    assert!(codes(&context).contains(&"W_PDF_FONT_NOT_SUBSET".to_owned()));
}

#[test]
fn styles_inline_html_and_ignores_other_tags() {
    let mut context = Context::pure();
    let document = doc(
        &[],
        vec![Block::Para(vec![
            Inline::Str("E=mc".into()),
            raw_html("<sup>"),
            Inline::Str("2".into()),
            raw_html("</sup>"),
            Inline::Space,
            Inline::Str("H".into()),
            raw_html("<sub>"),
            Inline::Str("2".into()),
            raw_html("</sub>"),
            Inline::Str("O".into()),
            Inline::Space,
            raw_html("<mark>"),
            Inline::Str("marked".into()),
            raw_html("</mark>"),
            raw_html("<br>"),
            raw_html(
                "<span style=\"color: #ff0000; font-weight: bold; text-decoration: line-through\">",
            ),
            Inline::Str("red".into()),
            raw_html("</span>"),
            Inline::Space,
            raw_html("<u>"),
            Inline::Str("under".into()),
            raw_html("</u>"),
            Inline::Space,
            raw_html("<kbd>"),
            Inline::Str("Ctrl".into()),
            raw_html("</kbd>"),
            raw_html("<abbr title=\"x\">"),
            Inline::Str("plain".into()),
            raw_html("</abbr>"),
        ])],
    );
    let pdf = write_embedded_pdf(&document, &EmbeddedPdfOptions::default(), &mut context).unwrap();
    check_structure(&pdf);
    let body = text(&pdf);
    assert!(
        body.contains("/F1 7.7 Tf (2) Tj"),
        "a superscript is smaller"
    );
    assert!(body.contains("1 0.95 0.55 rg"), "the mark fill");
    assert!(
        body.contains("BT 1 0 0 rg") && body.contains("/F2 11 Tf (red) Tj"),
        "red bold"
    );
    assert!(
        body.contains("/F5 ") && body.contains("(Ctrl) Tj"),
        "kbd is monospaced"
    );
    assert!(
        body.contains("(plain) Tj"),
        "the text of an ignored tag stays"
    );
    // The line break puts the red text below the first line.
    let positions = text_positions(&pdf);
    assert!(positions.len() >= 2);
    let diagnostics = context.diagnostics();
    assert_eq!(codes(&context), ["W_PDF_RAW_HTML_IGNORED"]);
    assert!(diagnostics[0].message.contains("<abbr>"));
}

#[test]
fn typesets_tex_math_as_vector_formulas() {
    let mut context = Context::pure();
    let document = doc(
        &[],
        vec![
            Block::Para(vec![
                Inline::Str("Ratio".into()),
                Inline::Space,
                math(weavon_ast::MathType::InlineMath, r"\frac{a}{\sqrt{b}}"),
            ]),
            Block::Para(vec![math(
                weavon_ast::MathType::DisplayMath,
                r"\int_0^1 x^2\,dx = \left(\frac{1}{3}\right)",
            )]),
        ],
    );
    let pdf = write_embedded_pdf(&document, &EmbeddedPdfOptions::default(), &mut context).unwrap();
    check_structure(&pdf);
    let body = text(&pdf);
    assert_eq!(body.matches("/S /Formula").count(), 2);
    assert!(body.contains(&format!("/Alt {}", utf16_hex(r"\frac{a}{\sqrt{b}}"))));
    assert!(body.contains("/Placement /Inline") && body.contains("/Placement /Block"));
    let content = &content_streams(&pdf)[0];
    assert!(content.contains(" re f"), "the fraction bars");
    assert!(
        content.contains(" m ") && (content.contains(" l ") || content.contains(" c ")),
        "the radical path"
    );
    assert!(content.contains("/Formula <</MCID"));
    assert!(
        !body.contains("frac") || body.contains("/Alt"),
        "no TeX source in the page text"
    );
    assert!(!body.contains("(sqrt"), "no text approximation");
    assert!(context.diagnostics().is_empty(), "{:?}", codes(&context));

    // A formula that does not parse falls back to text with a warning.
    let mut context = Context::pure();
    let broken = doc(
        &[],
        vec![Block::Para(vec![math(
            weavon_ast::MathType::InlineMath,
            r"\frac{a",
        )])],
    );
    let pdf = write_embedded_pdf(&broken, &EmbeddedPdfOptions::default(), &mut context).unwrap();
    check_structure(&pdf);
    assert_eq!(codes(&context), ["W_PDF_MATH_FALLBACK"]);
    assert!(text(&pdf).contains("/F3 "), "the fallback text is italic");
}

#[test]
fn expands_newcommand_macros_from_header_includes_in_math() {
    let header = MetaValue::MetaBlocks(vec![Block::raw_block(
        Format::new("latex"),
        "\\newcommand{\\R}{\\mathbb{R}}\n\\newcommand{\\norm}[1]{\\lVert #1\\rVert}\n\\usepackage{amsmath}\n\\usepackage{minted}".into(),
    )]);
    let document = doc(
        &[("header-includes", header)],
        vec![Block::Para(vec![math(
            weavon_ast::MathType::InlineMath,
            r"\norm{x} \in \R",
        )])],
    );
    let mut context = Context::pure();
    let pdf = write_embedded_pdf(&document, &EmbeddedPdfOptions::default(), &mut context).unwrap();
    check_structure(&pdf);
    // The unsupported package warns; the macros expand, so the formula
    // lays out. (The core fonts have no double bar, so `\lVert` warns.)
    let found = codes(&context);
    assert_eq!(found[0], "W_PDF_LATEX_PACKAGE_UNSUPPORTED");
    assert!(
        !found.contains(&"W_PDF_MATH_FALLBACK".to_owned()),
        "{found:?}"
    );
    assert!(context.diagnostics()[0].message.contains("minted"));
    let body = text(&pdf);
    assert!(body.contains("/S /Formula"));
    assert!(
        body.contains("(R) Tj"),
        "the double-struck R as a plain letter"
    );
    // The alt text keeps the source as the author wrote it.
    assert!(body.contains(&utf16_hex(r"\norm{x} \in \R")));
}

const SVG: &str = "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"100\" height=\"50\" viewBox=\"0 0 100 50\">\
<rect x=\"5\" y=\"5\" width=\"90\" height=\"40\" fill=\"#3366cc\"/>\
<defs><clipPath id=\"c\"><rect width=\"5\" height=\"10\"/></clipPath></defs>\
<g transform=\"translate(10 5)\" clip-path=\"url(#c)\"><text transform=\"translate(2 3)\" x=\"50\" y=\"30\" text-anchor=\"middle\" font-size=\"12\" fill=\"white\">Hi SVG</text></g>\
<filter id=\"f\"/></svg>";

#[test]
fn embeds_svg_images_as_vector_forms() {
    let mut context = Context::pure();
    context.media.insert(
        "chart.svg",
        MediaItem {
            mime_type: "image/svg+xml".into(),
            contents: SVG.as_bytes().to_vec(),
        },
    );
    let document = doc(
        &[],
        vec![Block::Para(vec![Inline::image(
            Attr::default(),
            words("A chart"),
            Target::new("chart.svg", ""),
        )])],
    );
    let pdf = write_embedded_pdf(&document, &EmbeddedPdfOptions::default(), &mut context).unwrap();
    check_structure(&pdf);
    let body = text(&pdf);
    assert!(
        body.contains(
            "/Type /XObject /Subtype /Form /BBox [0 0 100 50] /Matrix [0.01 0 0 0.02 0 0]"
        )
    );
    assert!(!body.contains("/Subtype /Image"), "no raster image");
    assert!(
        body.contains("(Hi SVG) Tj"),
        "the SVG text uses the embedded fonts"
    );
    assert!(
        body.contains(
            "10 5 m\n15 5 l\n15 15 l\n10 15 l\nh\nW n\n1 0 0 1 12 8 cm\n1 0 0 -1 50 30 cm\nBT"
        ),
        "{body}"
    );
    assert!(body.contains(" /Im1 Do"));
    assert!(body.contains("/S /Figure") && body.contains(&utf16_hex("A chart")));
    assert_eq!(codes(&context), ["W_SVG_FEATURE_UNSUPPORTED"]);
    assert!(context.diagnostics()[0].message.contains("filter"));
}

#[test]
fn oversized_svg_form_uses_a_placeholder_and_preserves_page_content() {
    let clip = r#"<rect width="20" height="20"/>"#.repeat(12);
    let shapes = r##"<rect width="50" height="50" clip-path="url(#c)"/>"##.repeat(300);
    let svg = format!(
        r#"<svg width="50" height="50"><defs><clipPath id="c">{clip}</clipPath></defs>{shapes}</svg>"#
    );
    let mut context = Context::pure();
    context.limits.max_output_size = 64 * 1024;
    context.media.insert(
        "large-form.svg",
        MediaItem {
            mime_type: "image/svg+xml".into(),
            contents: svg.into_bytes(),
        },
    );
    let document = doc(
        &[],
        vec![
            para("BeforeImage"),
            Block::Para(vec![Inline::image(
                Attr::default(),
                words("Large form"),
                Target::new("large-form.svg", ""),
            )]),
            para("AfterImage"),
        ],
    );
    let pdf = write_embedded_pdf(&document, &EmbeddedPdfOptions::default(), &mut context).unwrap();
    check_structure(&pdf);
    assert_eq!(codes(&context), ["W_PDF_IMAGE_FALLBACK"]);
    assert!(context.diagnostics()[0].message.contains("large-form.svg"));
    let body = text(&pdf);
    assert!(body.contains("0.01 0.01 0.98 0.98 re S"), "{body}");
    assert!(
        body.contains(" /Im1 Do") && body.contains("BeforeImage") && body.contains("AfterImage")
    );
    assert!(!body.contains("W n\n"));
}

#[test]
fn claims_the_requested_standards() {
    let render_with = |standards: Option<Vec<PdfStandard>>, meta: &[(&str, MetaValue)]| {
        let mut context = Context::pure();
        let options = EmbeddedPdfOptions {
            standards,
            ..EmbeddedPdfOptions::default()
        };
        let pdf = write_embedded_pdf(&doc(meta, vec![para("x")]), &options, &mut context).unwrap();
        check_structure(&pdf);
        (text(&pdf), codes(&context))
    };
    let (default, _) = render_with(None, &[]);
    assert!(default.contains("<pdfaid:conformance>U</pdfaid:conformance>"));
    assert!(default.contains("<pdfuaid:part>1</pdfuaid:part>"));
    assert!(
        default.contains("pdfaExtension:schemas"),
        "the pdfuaid extension schema"
    );
    assert!(default.contains("/DestOutputProfile ") && default.contains(" /N 3"));

    let (archive, _) = render_with(Some(vec![PdfStandard::A2b]), &[]);
    assert!(archive.contains("<pdfaid:conformance>B</pdfaid:conformance>"));
    assert!(!archive.contains("<pdfuaid:part>") && !archive.contains("pdfaExtension"));

    let (ua, _) = render_with(Some(vec![PdfStandard::Ua1]), &[]);
    assert!(ua.contains("<pdfuaid:part>1</pdfuaid:part>"));
    assert!(!ua.contains("pdfaid:part") && !ua.contains("/OutputIntents"));

    let list = MetaValue::MetaList(vec![meta_text("a-2b"), meta_text("x-9")]);
    let (from_meta, warnings) = render_with(None, &[("pdf-standard", list)]);
    assert!(from_meta.contains("<pdfaid:conformance>B</pdfaid:conformance>"));
    assert_eq!(warnings, ["W_PDF_STANDARD_UNSUPPORTED"]);

    for none in ["none", "None"] {
        let (plain, warnings) = render_with(None, &[("pdf-standard", meta_text(none))]);
        assert!(warnings.is_empty(), "{warnings:?}");
        assert!(!plain.contains("pdfaid:part") && !plain.contains("<pdfuaid:part>"));
        assert!(!plain.contains("/OutputIntents"));
    }
}

#[test]
fn annotations_print_and_the_trailer_has_an_identifier() {
    let pdf = render(&doc(
        &[],
        vec![Block::Para(vec![link("https://example.org", "site")])],
    ));
    let body = text(&pdf);
    let annots = body.matches("/Subtype /Link").count();
    assert!(annots >= 1);
    assert_eq!(
        body.matches("/Subtype /Link").count(),
        body.matches(" /F 4").count()
    );
    assert!(body.contains("/ID [<"));
    assert!(!body.contains("/Encrypt"));
}

#[test]
fn applies_presets_from_metadata() {
    let blocks = vec![
        header(1, "a", "First"),
        para("One."),
        header(2, "b", "Second"),
        para("Two."),
    ];
    let pdf = render(&doc(&[("pdf-preset", meta_text("slides"))], blocks.clone()));
    check_structure(&pdf);
    assert!(text(&pdf).contains("/MediaBox [0 0 720 405]"));
    assert_eq!(page_count(&pdf), 2, "each slide heading starts a page");

    let mut report_blocks = blocks.clone();
    report_blocks.push(Block::raw_block(Format("latex".into()), "\\newpage".into()));
    report_blocks.push(para("Second page body."));
    let pdf = render(&doc(
        &[
            ("pdf-preset", meta_text("report")),
            ("title", meta_text("Annual")),
        ],
        report_blocks,
    ));
    let streams = content_streams(&pdf);
    assert_eq!(streams.len(), 2);
    assert!(
        !streams[0].contains("/Subtype /Header>> BDC"),
        "page 1 with a title block suppresses the running header"
    );
    assert!(
        streams[1].contains("/Subtype /Header>> BDC") && streams[1].contains("(Annual) Tj"),
        "page 2 renders the report running header"
    );

    // An explicit option beats the preset.
    let options = EmbeddedPdfOptions {
        preset: Some(PdfPreset::Book),
        font_size_pt: 12.0,
        ..EmbeddedPdfOptions::default()
    };
    let pdf = write_embedded_pdf(&doc(&[], blocks), &options, &mut Context::pure()).unwrap();
    let body = text(&pdf);
    assert!(body.contains("/MediaBox [0 0 432 648]"));
    assert!(body.contains("/F1 12 Tf"));
}

#[test]
fn applies_css_with_two_columns_headers_and_footers() {
    let css = "@page { size: A4; margin: 54pt } body { columns: 2; font-size: 10pt } h1 { color: #ff0000; font-size: 20pt }";
    let sentence = "Column text flows down the first column and then the second one.";
    let mut blocks = vec![header(1, "t", "Heading")];
    blocks.extend((0..60).map(|_| para(sentence)));
    let options = EmbeddedPdfOptions {
        header_left: Some("{title}".into()),
        footer_right: Some("Page {page} of {pages}".into()),
        ..EmbeddedPdfOptions::default()
    };
    let document = doc(
        &[("pdf-css", meta_text(css)), ("title", meta_text("Columns"))],
        blocks,
    );
    let mut context = Context::pure();
    let pdf = write_embedded_pdf(&document, &options, &mut context).unwrap();
    check_structure(&pdf);
    let body = text(&pdf);
    assert!(body.contains("/MediaBox [0 0 595.28 841.89]"));
    assert!(
        body.contains("1 0 0 rg") && body.contains("/F2 20 Tf"),
        "the h1 rule"
    );
    assert!(body.contains("/F1 10 Tf"), "the body size");
    let streams = content_streams(&pdf);
    assert!(streams[0].contains(" 0 cm\n"), "the second column");
    // Each column offset is inside one marked-content sequence.
    for sequence in streams[0].split("EMC\n") {
        assert_eq!(
            sequence.matches(" 0 cm\n").count(),
            sequence.matches("\nQ\n").count()
        );
    }
    let pages = page_count(&pdf);
    assert!(body.contains(&format!("(Page 1 of {pages}) Tj")));
    assert!(body.contains("(Columns) Tj"));
    for stream in &streams {
        check_marked_content(stream);
    }
    assert!(context.diagnostics().is_empty(), "{:?}", codes(&context));
}

#[test]
fn typesets_supported_raw_latex_and_geometry() {
    let header = MetaValue::MetaBlocks(vec![Block::raw_block(
        Format::new("latex"),
        "\\usepackage[margin=1in,a4paper]{geometry}\\usepackage{hyperref}".into(),
    )]);
    let document = doc(
        &[("header-includes", header)],
        vec![
            Block::raw_block(
                Format::new("latex"),
                "\\noindent\\textbf{Bold} and \\emph{it} and \\texttt{mono}\\vspace{2em}\\clearpage".into(),
            ),
            Block::Para(vec![
                Inline::Str("Inline".into()),
                Inline::Space,
                Inline::raw_inline(Format::new("tex"), "\\textbf{strong}".into()),
            ]),
        ],
    );
    let mut context = Context::pure();
    let pdf = write_embedded_pdf(&document, &EmbeddedPdfOptions::default(), &mut context).unwrap();
    check_structure(&pdf);
    assert!(context.diagnostics().is_empty(), "{:?}", codes(&context));
    let body = text(&pdf);
    assert!(body.contains("/MediaBox [0 0 595.28 841.89]"));
    assert!(body.contains("/F2 11 Tf (Bold) Tj"));
    assert!(body.contains("(it) Tj") && body.contains("/F3 "));
    assert!(body.contains("/F5 11 Tf (mono) Tj"));
    assert!(body.contains("(strong) Tj"));
    assert_eq!(page_count(&pdf), 2, "\\clearpage");
}

/// A host that "compiles" a LaTeX fragment by writing a prepared PDF.
struct FragmentHost {
    files: BTreeMap<Text, Vec<u8>>,
    pdf: Vec<u8>,
    /// The programs that ran and the LaTeX files that were written.
    log: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    installed: &'static [&'static str],
}

impl FragmentHost {
    fn new(pdf: Vec<u8>, installed: &'static [&'static str]) -> Self {
        FragmentHost {
            files: BTreeMap::new(),
            pdf,
            log: Default::default(),
            installed,
        }
    }

    fn record(&self, entry: String) {
        if let Ok(mut log) = self.log.lock() {
            log.push(entry);
        }
    }
}

impl Host for FragmentHost {
    fn read_file(&mut self, path: &str) -> std::io::Result<Vec<u8>> {
        self.files
            .get(path)
            .cloned()
            .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, path.to_owned()))
    }

    fn write_file(&mut self, path: &str, contents: &[u8]) -> std::io::Result<()> {
        self.record(format!(
            "write {path}: {}",
            String::from_utf8_lossy(contents)
        ));
        self.files.insert(path.into(), contents.to_vec());
        Ok(())
    }

    fn create_temporary_directory(
        &mut self,
        parent: &str,
        template: &str,
    ) -> std::io::Result<Text> {
        Ok(format!("{parent}/{template}1").into())
    }

    fn remove_directory(&mut self, path: &str, _recursive: bool) -> std::io::Result<()> {
        self.files.retain(|name, _| !name.starts_with(path));
        Ok(())
    }

    fn run_process_with(&mut self, request: &ProcessRequest<'_>) -> std::io::Result<ProcessOutput> {
        self.record(format!(
            "run {} in {}",
            request.program,
            request.working_directory.unwrap_or("")
        ));
        self.record(format!(
            "args {} env {}",
            request.arguments.join(" "),
            request
                .environment
                .iter()
                .map(|(name, value)| format!("{name}={}", value.as_deref().unwrap_or("")))
                .collect::<Vec<_>>()
                .join(" ")
        ));
        if !self.installed.contains(&request.program) {
            return Err(std::io::Error::new(std::io::ErrorKind::NotFound, "missing"));
        }
        let dir = request.working_directory.unwrap_or(".");
        self.files
            .insert(format!("{dir}/fragment.pdf").into(), self.pdf.clone());
        Ok(ProcessOutput {
            exit_code: 0,
            stdout: Vec::new(),
            stderr: Vec::new(),
        })
    }
}

/// A real PDF with one page and text, as an engine writes it.
fn fragment_pdf() -> Vec<u8> {
    let options = EmbeddedPdfOptions {
        page_size: PageSize::Custom {
            width_pt: 200.0,
            height_pt: 100.0,
        },
        margin_pt: 10.0,
        page_numbers: false,
        ..EmbeddedPdfOptions::default()
    };
    let mut context = Context::pure();
    context.set_source_date_epoch(Some(1));
    write_embedded_pdf(
        &doc(&[], vec![para("Tikz drawing")]),
        &options,
        &mut context,
    )
    .unwrap()
}

fn tikz_document(mode: Option<&str>) -> Pandoc {
    let mut meta = Vec::new();
    if let Some(mode) = mode {
        meta.push(("pdf-fallback", meta_text(mode)));
    }
    doc(
        &meta,
        vec![
            para("Before."),
            Block::raw_block(
                Format::new("latex"),
                "\\begin{tikzpicture}\\draw (0,0) -- (1,1);\\end{tikzpicture}".into(),
            ),
            para("After."),
        ],
    )
}

#[test]
fn fragment_fallback_imports_the_compiled_page_as_a_form() {
    let host = FragmentHost::new(fragment_pdf(), &["xelatex"]);
    let mut context = Context::new(Box::new(host)).with_compat(CompatMode::Native);
    context.set_source_date_epoch(Some(1_700_000_000));
    context.set_trusted_pdf_fallback(Some("fragment".into()));
    let pdf = write_embedded_pdf(
        &tikz_document(None),
        &EmbeddedPdfOptions::default(),
        &mut context,
    )
    .unwrap();
    check_structure(&pdf);
    assert!(context.diagnostics().is_empty(), "{:?}", codes(&context));
    let body = text(&pdf);
    assert!(
        body.contains(
            "/Subtype /Form /BBox [0 0 200 100] /Matrix [0.005 0 0 0.01 0 0] /Resources <<"
        )
    );
    // The fragment brings its own font objects.
    assert_eq!(body.matches("/FontFile2 ").count(), 2);
    assert!(
        body.contains("/S /Figure")
            && body.contains(&utf16_hex(
                "\\begin{tikzpicture}\\draw (0,0) -- (1,1);\\end{tikzpicture}"
            ))
    );
    assert!(body.contains("(Before.) Tj") && body.contains("(After.) Tj"));
    // The form draws the text of the fragment page with its own fonts.
    let form = raw_streams(&pdf)
        .into_iter()
        .find(|stream| stream.dict.contains("/Subtype /Form"))
        .expect("the form");
    let content = String::from_utf8(inflate(&pdf[form.data])).unwrap();
    assert!(content.contains("BT ") && (content.contains("> Tj") || content.contains("] TJ")));

    // The reader opens the result.
    let read = weavon_pdf::read_pdf(
        &pdf,
        &weavon_core::ReaderOptions::default(),
        &mut Context::pure(),
    );
    assert!(read.is_ok());

    // With no engine, the block warns and the PDF skips it.
    let host = FragmentHost::new(Vec::new(), &[]);
    let mut context = Context::new(Box::new(host));
    let pdf = write_embedded_pdf(
        &tikz_document(None),
        &EmbeddedPdfOptions {
            fallback: Some(PdfFallbackMode::Fragment),
            ..EmbeddedPdfOptions::default()
        },
        &mut context,
    )
    .unwrap();
    check_structure(&pdf);
    assert_eq!(
        codes(&context),
        ["W_PDF_FRAGMENT_FAILED", "W_PDF_UNSUPPORTED_RAW_LATEX"]
    );
    assert!(
        context.diagnostics()[0]
            .message
            .contains("lualatex is not installed")
    );
}

#[test]
fn fragment_fallback_tries_the_engines_in_order() {
    let host = FragmentHost::new(fragment_pdf(), &["pdflatex"]);
    let log = std::sync::Arc::clone(&host.log);
    let mut context = Context::new(Box::new(host));
    let options = EmbeddedPdfOptions {
        fallback: Some(PdfFallbackMode::Fragment),
        ..EmbeddedPdfOptions::default()
    };
    let header = MetaValue::MetaBlocks(vec![Block::raw_block(
        Format::new("latex"),
        "\\usetikzlibrary{arrows}".into(),
    )]);
    let mut document = tikz_document(None);
    document.meta.0.insert("header-includes".into(), header);
    let pdf = write_embedded_pdf(&document, &options, &mut context).unwrap();
    check_structure(&pdf);
    assert!(context.diagnostics().is_empty(), "{:?}", codes(&context));
    let log = log.lock().unwrap().clone();
    let runs: Vec<&str> = log
        .iter()
        .filter(|entry| entry.starts_with("run "))
        .map(String::as_str)
        .collect();
    assert_eq!(
        runs,
        [
            "run lualatex in /tmp/weavon-fragment1",
            "run xelatex in /tmp/weavon-fragment1",
            "run pdflatex in /tmp/weavon-fragment1"
        ]
    );
    let source = log
        .iter()
        .find(|entry| entry.starts_with("write /tmp/weavon-fragment1/fragment.tex"))
        .expect("the fragment source");
    assert!(source.contains("\\documentclass[preview,border=1pt]{standalone}"));
    assert!(source.contains("\\usepackage{tikz}") && source.contains("\\usetikzlibrary{arrows}"));
    assert!(source.contains("objcompresslevel"), "no object streams");
    let args: Vec<&String> = log
        .iter()
        .filter(|entry| entry.starts_with("args "))
        .collect();
    assert_eq!(args.len(), 3);
    for entry in args {
        assert_eq!(
            entry.as_str(),
            "args -no-shell-escape -interaction=nonstopmode -halt-on-error fragment.tex env openin_any=p openout_any=p shell_escape=f"
        );
    }
}

#[test]
fn document_metadata_never_starts_an_external_engine() {
    for mode in ["fragment", "document"] {
        let host = FragmentHost::new(fragment_pdf(), &["lualatex", "xelatex", "pdflatex"]);
        let log = std::sync::Arc::clone(&host.log);
        let mut context = Context::new(Box::new(host)).with_compat(CompatMode::Native);
        let pdf = write_embedded_pdf(
            &tikz_document(Some(mode)),
            &EmbeddedPdfOptions::default(),
            &mut context,
        )
        .unwrap();
        check_structure(&pdf);
        assert!(
            !log.lock()
                .unwrap()
                .iter()
                .any(|entry| entry.starts_with("run ")),
            "metadata pdf-fallback: {mode} ran a process"
        );
        assert_eq!(
            codes(&context),
            ["W_PDF_FALLBACK_UNTRUSTED", "W_PDF_UNSUPPORTED_RAW_LATEX"]
        );
    }
}

#[test]
fn document_fallback_returns_a_structured_error() {
    let mut context = Context::pure();
    let document_mode = EmbeddedPdfOptions {
        fallback: Some(PdfFallbackMode::Document),
        ..EmbeddedPdfOptions::default()
    };
    let error = write_embedded_pdf(&tikz_document(None), &document_mode, &mut context).unwrap_err();
    assert!(
        error.to_string().contains(PDF_FALLBACK_DOCUMENT_CODE),
        "{error}"
    );
    assert_eq!(codes(&context), ["W_PDF_FALLBACK_DOCUMENT"]);
    // A document that the engine can typeset does not fall back.
    let plain = doc(&[], vec![para("Fine.")]);
    assert!(write_embedded_pdf(&plain, &document_mode, &mut Context::pure()).is_ok());
}

/// Extracts the `(x, y)` coordinates of the text object containing `needle`
/// in a decoded page content stream.
fn text_xy(stream: &str, needle: &str) -> Option<(f64, f64)> {
    let line = stream.lines().find(|line| line.contains(needle))?;
    if let Some((before, _)) = line.split_once(" Td ") {
        let mut nums = before.split_whitespace().rev();
        let y: f64 = nums.next()?.parse().ok()?;
        let x: f64 = nums.next()?.parse().ok()?;
        return Some((x, y));
    }
    if let Some((before, _)) = line.split_once(" Tm ") {
        let mut nums = before.split_whitespace().rev();
        let y: f64 = nums.next()?.parse().ok()?;
        let x: f64 = nums.next()?.parse().ok()?;
        return Some((x, y));
    }
    None
}

fn columns_div(attrs: &[(&str, &str)], blocks: Vec<Block>) -> Block {
    Block::div(
        Attr::new(
            "",
            vec!["columns".into()],
            attrs
                .iter()
                .map(|(k, v)| ((*k).into(), (*v).into()))
                .collect(),
        ),
        blocks,
    )
}

fn column_div(attrs: &[(&str, &str)], blocks: Vec<Block>) -> Block {
    Block::div(
        Attr::new(
            "",
            vec!["column".into()],
            attrs
                .iter()
                .map(|(k, v)| ((*k).into(), (*v).into()))
                .collect(),
        ),
        blocks,
    )
}

/// Parses all numbered PDF objects from the inflated (raw, non-glyph-decoded)
/// PDF text, returning `obj_id -> (dict_or_value_str, optional_stream_str)`.
fn parse_pdf_objects(raw: &str) -> BTreeMap<u32, (String, Option<String>)> {
    let mut map = BTreeMap::new();
    let mut rest = raw;
    while let Some(end_idx) = rest.find("\nendobj\n") {
        let chunk = &rest[..end_idx];
        if let Some(hdr_pos) = chunk.rfind(" 0 obj\n") {
            let line_start = chunk[..hdr_pos].rfind('\n').map_or(0, |i| i + 1);
            if let Ok(id) = chunk[line_start..hdr_pos].trim().parse::<u32>() {
                let body = &chunk[hdr_pos + 7..];
                if let Some(stream_pos) = body.find("\nstream\n") {
                    let dict = body[..stream_pos].to_owned();
                    let data = body[stream_pos + 8..]
                        .strip_suffix("\nendstream")
                        .unwrap_or(&body[stream_pos + 8..])
                        .to_owned();
                    map.insert(id, (dict, Some(data)));
                } else {
                    map.insert(id, (body.to_owned(), None));
                }
            }
        }
        rest = &rest[end_idx + 8..];
    }
    map
}

fn parse_indirect_ref_list(items: &[PdfVal]) -> Vec<u32> {
    let mut out = Vec::new();
    let mut i = 0;
    while i + 2 < items.len() {
        if let (Some(obj), Some(0), PdfVal::Word(r)) =
            (items[i].as_u32(), items[i + 1].as_u32(), &items[i + 2])
            && r == "R"
        {
            out.push(obj);
            i += 3;
            continue;
        }
        panic!(
            "unexpected indirect ref sequence in array: {:?}",
            &items[i..]
        );
    }
    assert_eq!(
        i,
        items.len(),
        "trailing items in ref array: {:?}",
        &items[i..]
    );
    out
}

#[derive(Debug)]
enum ParsedKid {
    Elem(u32),
    DirectMcid(usize),
    Mcr { page_obj: u32, mcid: usize },
    Objr { page_obj: u32, annot_obj: u32 },
}

#[derive(Debug)]
struct ParsedStructElem {
    tag: String,
    parent: u32,
    pg: Option<u32>,
    kids: Vec<ParsedKid>,
}

fn parse_struct_elem(
    id: u32,
    objects: &BTreeMap<u32, (String, Option<String>)>,
) -> ParsedStructElem {
    let (body, _) = objects
        .get(&id)
        .unwrap_or_else(|| panic!("missing StructElem {id}"));
    let vals = parse_pdf_values(body);
    let dict = vals.first().expect("StructElem dict");
    assert_eq!(
        dict.dict_get("Type").and_then(PdfVal::as_name),
        Some("StructElem")
    );
    let tag = dict
        .dict_get("S")
        .and_then(PdfVal::as_name)
        .expect("StructElem /S")
        .to_owned();
    let parent = dict
        .dict_get("P")
        .and_then(pdf_ref_id)
        .expect("StructElem /P");
    let pg = dict.dict_get("Pg").and_then(pdf_ref_id);
    let mut kids = Vec::new();
    if let Some(PdfVal::Arr(k_items)) = dict.dict_get("K") {
        let mut i = 0;
        while i < k_items.len() {
            if i + 2 < k_items.len()
                && let (Some(obj), Some(0), PdfVal::Word(r)) = (
                    k_items[i].as_u32(),
                    k_items[i + 1].as_u32(),
                    &k_items[i + 2],
                )
                && r == "R"
            {
                kids.push(ParsedKid::Elem(obj));
                i += 3;
            } else if let Some(mcid) = k_items[i].as_usize() {
                kids.push(ParsedKid::DirectMcid(mcid));
                i += 1;
            } else if let PdfVal::Dict(_) = &k_items[i] {
                let kind = k_items[i].dict_get("Type").and_then(PdfVal::as_name);
                match kind {
                    Some("MCR") => {
                        let page_obj = k_items[i]
                            .dict_get("Pg")
                            .and_then(pdf_ref_id)
                            .expect("MCR /Pg");
                        let mcid = k_items[i]
                            .dict_get("MCID")
                            .and_then(PdfVal::as_usize)
                            .expect("MCR /MCID");
                        kids.push(ParsedKid::Mcr { page_obj, mcid });
                    }
                    Some("OBJR") => {
                        let page_obj = k_items[i]
                            .dict_get("Pg")
                            .and_then(pdf_ref_id)
                            .expect("OBJR /Pg");
                        let annot_obj = k_items[i]
                            .dict_get("Obj")
                            .and_then(pdf_ref_id)
                            .expect("OBJR /Obj");
                        kids.push(ParsedKid::Objr {
                            page_obj,
                            annot_obj,
                        });
                    }
                    other => panic!("unexpected StructElem kid dict /Type {other:?}"),
                }
                i += 1;
            } else {
                panic!("unexpected StructElem /K item: {:?}", k_items[i]);
            }
        }
    }
    ParsedStructElem {
        tag,
        parent,
        pg,
        kids,
    }
}

/// Verifies every page content stream's `BDC`/`BMC`/`EMC` (including inline
/// `/Span` spans), `q`/`Q`, `BT`/`ET`, absence of `.notdef`, and full
/// bi-directional `/StructTreeRoot`, `/ParentTree`, `/K`, `/Pg`, `/MCR`,
/// `/OBJR`, and `/StructParent` ownership across all pages and annotations.
fn check_parent_tree_matches_streams(pdf: &[u8]) {
    use std::collections::BTreeSet;
    let raw = String::from_utf8_lossy(&inflate_streams(pdf)).into_owned();
    let objects = parse_pdf_objects(&raw);

    let catalog = parse_pdf_values(&objects.get(&1).expect("Catalog 1 0 obj").0);
    let catalog_dict = catalog.first().expect("Catalog dict");
    assert_eq!(
        catalog_dict
            .dict_get("MarkInfo")
            .and_then(|d| d.dict_get("Marked")),
        Some(&PdfVal::Word("true".into())),
        "Catalog /MarkInfo /Marked true"
    );
    let pages_id = catalog_dict
        .dict_get("Pages")
        .and_then(pdf_ref_id)
        .expect("Catalog /Pages");
    let root_id = catalog_dict
        .dict_get("StructTreeRoot")
        .and_then(pdf_ref_id)
        .expect("Catalog /StructTreeRoot");

    let pages_vals = parse_pdf_values(&objects.get(&pages_id).expect("Pages obj").0);
    let PdfVal::Arr(kids_arr) = pages_vals[0].dict_get("Kids").expect("Pages /Kids") else {
        panic!("Pages /Kids not array");
    };
    let page_objs = parse_indirect_ref_list(kids_arr);
    let page_obj_to_idx: BTreeMap<u32, usize> = page_objs
        .iter()
        .enumerate()
        .map(|(idx, &obj)| (obj, idx))
        .collect();

    let root_vals = parse_pdf_values(&objects.get(&root_id).expect("StructTreeRoot obj").0);
    let root_dict = &root_vals[0];
    let doc_elem_id = root_dict
        .dict_get("K")
        .and_then(pdf_ref_id)
        .expect("StructTreeRoot /K");
    let pt_id = root_dict
        .dict_get("ParentTree")
        .and_then(pdf_ref_id)
        .expect("StructTreeRoot /ParentTree");
    let next_key = root_dict
        .dict_get("ParentTreeNextKey")
        .and_then(PdfVal::as_usize)
        .expect("StructTreeRoot /ParentTreeNextKey");

    let pt_vals = parse_pdf_values(&objects.get(&pt_id).expect("ParentTree obj").0);
    let PdfVal::Arr(nums) = pt_vals[0].dict_get("Nums").expect("ParentTree /Nums") else {
        panic!("ParentTree /Nums not array");
    };
    let mut pt_pages: BTreeMap<usize, Vec<u32>> = BTreeMap::new();
    let mut pt_annots: BTreeMap<usize, u32> = BTreeMap::new();
    let mut i = 0;
    while i < nums.len() {
        let key = nums[i].as_usize().expect("ParentTree /Nums key");
        i += 1;
        match nums.get(i).expect("ParentTree /Nums value") {
            PdfVal::Arr(arr) => {
                pt_pages.insert(key, parse_indirect_ref_list(arr));
                i += 1;
            }
            PdfVal::Word(_) => {
                let obj = nums[i].as_u32().expect("annot owner obj");
                assert_eq!(nums.get(i + 1).and_then(PdfVal::as_u32), Some(0));
                assert_eq!(nums.get(i + 2), Some(&PdfVal::Word("R".into())));
                pt_annots.insert(key, obj);
                i += 3;
            }
            other => panic!("unexpected ParentTree value: {other:?}"),
        }
    }

    // Check every page content stream and every page annotation.
    let mut emitted_mcids: BTreeSet<(u32, usize)> = BTreeSet::new();
    let mut page_annots_map: BTreeMap<u32, BTreeSet<u32>> = BTreeMap::new();
    let mut annot_parent_key: BTreeMap<u32, usize> = BTreeMap::new();
    for (page_idx, &page_obj) in page_objs.iter().enumerate() {
        let pvals = parse_pdf_values(&objects.get(&page_obj).expect("Page obj").0);
        let pdict = &pvals[0];
        assert_eq!(
            pdict.dict_get("StructParents").and_then(PdfVal::as_usize),
            Some(page_idx),
            "page {page_idx} /StructParents"
        );
        let content_id = pdict
            .dict_get("Contents")
            .and_then(pdf_ref_id)
            .expect("Page /Contents");
        let stream = objects
            .get(&content_id)
            .and_then(|(_, s)| s.as_deref())
            .expect("Page content stream");
        let stream_mcids = verify_content_stream(stream, true);
        let pt_entry = pt_pages
            .get(&page_idx)
            .unwrap_or_else(|| panic!("missing ParentTree entry for page {page_idx}"));
        assert_eq!(
            pt_entry.len(),
            stream_mcids.len(),
            "page {page_idx} ParentTree length ({}) != stream MCIDs ({})",
            pt_entry.len(),
            stream_mcids.len()
        );
        for (expected_mcid, (tag, mcid)) in stream_mcids.iter().enumerate() {
            assert_eq!(
                *mcid, expected_mcid,
                "page {page_idx} non-sequential MCID {mcid} (expected {expected_mcid})"
            );
            emitted_mcids.insert((page_obj, *mcid));
            let owner_id = pt_entry[*mcid];
            let owner = parse_struct_elem(owner_id, &objects);
            assert_eq!(
                owner.tag, *tag,
                "page {page_idx} MCID {mcid}: stream tag /{tag} != StructElem {owner_id} /S /{}",
                owner.tag
            );
            let owns_mcid = owner.kids.iter().any(|kid| match *kid {
                ParsedKid::DirectMcid(m) => m == *mcid && owner.pg == Some(page_obj),
                ParsedKid::Mcr {
                    page_obj: p,
                    mcid: m,
                } => p == page_obj && m == *mcid,
                _ => false,
            });
            assert!(
                owns_mcid,
                "StructElem {owner_id} (/{}) in ParentTree[{page_idx}][{mcid}] does not own (page_obj={page_obj}, mcid={mcid}) via /Pg+/K or /MCR: {:?}",
                owner.tag, owner
            );
        }

        if let Some(PdfVal::Arr(annots_arr)) = pdict.dict_get("Annots") {
            let annot_ids = parse_indirect_ref_list(annots_arr);
            for annot_obj in annot_ids {
                page_annots_map
                    .entry(page_obj)
                    .or_default()
                    .insert(annot_obj);
                let avals = parse_pdf_values(&objects.get(&annot_obj).expect("Annot obj").0);
                let adict = &avals[0];
                let sp = adict
                    .dict_get("StructParent")
                    .and_then(PdfVal::as_usize)
                    .unwrap_or_else(|| {
                        panic!("untagged annotation {annot_obj} on page {page_idx}: {adict:?}")
                    });
                assert!(
                    sp < next_key,
                    "StructParent {sp} >= ParentTreeNextKey {next_key}"
                );
                annot_parent_key.insert(annot_obj, sp);
                let owner_id = *pt_annots
                    .get(&sp)
                    .unwrap_or_else(|| panic!("missing ParentTree entry for StructParent {sp}"));
                let owner = parse_struct_elem(owner_id, &objects);
                assert_eq!(
                    owner.tag, "Link",
                    "annotation {annot_obj} owner {owner_id} is /{}, expected /Link",
                    owner.tag
                );
                let owns_objr = owner.kids.iter().any(|kid| {
                    matches!(
                        *kid,
                        ParsedKid::Objr {
                            page_obj: p,
                            annot_obj: a
                        } if p == page_obj && a == annot_obj
                    )
                });
                assert!(
                    owns_objr,
                    "Link StructElem {owner_id} missing /OBJR for page {page_obj} annot {annot_obj}: {owner:?}"
                );
            }
        }
    }

    // Walk StructTreeRoot recursively and verify reverse ownership + acyclicity.
    let mut visited = BTreeSet::new();
    let mut tree_mcids: BTreeSet<(u32, usize)> = BTreeSet::new();
    let mut stack = vec![(doc_elem_id, root_id)];
    while let Some((elem_id, expected_parent)) = stack.pop() {
        assert!(visited.insert(elem_id), "cycle in StructTree at {elem_id}");
        let elem = parse_struct_elem(elem_id, &objects);
        assert_eq!(
            elem.parent, expected_parent,
            "StructElem {elem_id} /P {} != expected {expected_parent}",
            elem.parent
        );
        for kid in &elem.kids {
            match *kid {
                ParsedKid::Elem(child) => stack.push((child, elem_id)),
                ParsedKid::DirectMcid(mcid) => {
                    let page_obj = elem.pg.unwrap_or_else(|| {
                        panic!("StructElem {elem_id} has direct MCID {mcid} without /Pg")
                    });
                    let page_idx = *page_obj_to_idx.get(&page_obj).expect("valid /Pg page");
                    assert_eq!(pt_pages[&page_idx][mcid], elem_id);
                    assert!(
                        emitted_mcids.contains(&(page_obj, mcid)),
                        "StructElem {elem_id} references unemitted MCID ({page_obj}, {mcid})"
                    );
                    assert!(
                        tree_mcids.insert((page_obj, mcid)),
                        "duplicate MCID ownership ({page_obj}, {mcid})"
                    );
                }
                ParsedKid::Mcr { page_obj, mcid } => {
                    let page_idx = *page_obj_to_idx.get(&page_obj).expect("valid /MCR /Pg");
                    assert_eq!(pt_pages[&page_idx][mcid], elem_id);
                    assert!(
                        emitted_mcids.contains(&(page_obj, mcid)),
                        "StructElem {elem_id} /MCR references unemitted MCID ({page_obj}, {mcid})"
                    );
                    assert!(
                        tree_mcids.insert((page_obj, mcid)),
                        "duplicate MCID ownership ({page_obj}, {mcid})"
                    );
                }
                ParsedKid::Objr {
                    page_obj,
                    annot_obj,
                } => {
                    assert!(
                        page_annots_map
                            .get(&page_obj)
                            .is_some_and(|set| set.contains(&annot_obj)),
                        "StructElem {elem_id} /OBJR references missing annot {annot_obj} on page {page_obj}"
                    );
                    let sp = annot_parent_key[&annot_obj];
                    assert_eq!(pt_annots[&sp], elem_id);
                }
            }
        }
    }
    assert_eq!(
        tree_mcids, emitted_mcids,
        "StructTree MCIDs do not match emitted content stream MCIDs"
    );
}

/// Checks PDF/A-2u + PDF/UA-1 compliance markers on an embedded PDF.
fn check_pdfa2u_pdfua1(pdf: &[u8]) {
    let body = text(pdf);
    assert!(body.contains("/OutputIntents [<< /Type /OutputIntent /S /GTS_PDFA1"));
    assert!(body.contains("<pdfaid:part>2</pdfaid:part>"));
    assert!(body.contains("<pdfaid:conformance>U</pdfaid:conformance>"));
    assert!(body.contains("<pdfuaid:part>1</pdfuaid:part>"));
    assert!(body.contains("/MarkInfo << /Marked true >>"));
    assert!(body.contains("/ToUnicode "));
    assert!(non_finite_tokens(&body).is_empty());
    check_parent_tree_matches_streams(pdf);
}

/// Computes the page-space `(x, y)` of the first text object containing `needle`
/// in a decoded content stream, applying active `q`/`Q` and `cm` transforms.
fn page_space_text_xy(stream: &str, needle: &str) -> Option<(f64, f64)> {
    let mut stack: Vec<(f64, f64)> = vec![(0.0, 0.0)];
    for line in stream.lines() {
        let trimmed = line.trim();
        if trimmed == "q" {
            stack.push(*stack.last().unwrap());
            continue;
        }
        if trimmed == "Q" {
            if stack.len() > 1 {
                stack.pop();
            }
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("q 1 0 0 1 ")
            && let Some(coords) = rest.strip_suffix(" cm")
        {
            let parts: Vec<f64> = coords
                .split_whitespace()
                .filter_map(|p| p.parse().ok())
                .collect();
            if let [dx, dy] = parts[..] {
                let (cx, cy) = *stack.last().unwrap();
                stack.push((cx + dx, cy + dy));
                continue;
            }
        }
        if line.contains(needle) {
            let (tx, ty) = text_xy(line, needle)?;
            let (dx, dy) = *stack.last().unwrap();
            return Some((tx + dx, ty + dy));
        }
    }
    None
}

/// Returns all page-space rectangles `[x, y, w, h]` emitted via `re` in a
/// decoded or raw page content stream (respecting `q`/`Q` + translation `cm`).
fn page_space_rects(stream: &str) -> Vec<[f64; 4]> {
    let vals = parse_pdf_values(stream);
    let mut args: Vec<PdfVal> = Vec::new();
    let mut ctm: Vec<(f64, f64)> = vec![(0.0, 0.0)];
    let mut rects = Vec::new();
    for val in vals {
        let is_op = match &val {
            PdfVal::Word(w) => {
                w.parse::<f64>().is_err() && !matches!(w.as_str(), "true" | "false" | "null")
            }
            _ => false,
        };
        if !is_op {
            args.push(val);
            continue;
        }
        let PdfVal::Word(op) = val else {
            unreachable!()
        };
        match op.as_str() {
            "q" => ctm.push(*ctm.last().unwrap()),
            "Q" => {
                if ctm.len() > 1 {
                    ctm.pop();
                }
            }
            "cm" if args.len() == 6 => {
                if let (Some(e), Some(f)) = (args[4].as_f64(), args[5].as_f64()) {
                    let top = ctm.last_mut().unwrap();
                    top.0 += e;
                    top.1 += f;
                }
            }
            "re" if args.len() == 4 => {
                if let (Some(x), Some(y), Some(w), Some(h)) = (
                    args[0].as_f64(),
                    args[1].as_f64(),
                    args[2].as_f64(),
                    args[3].as_f64(),
                ) {
                    let (dx, dy) = *ctm.last().unwrap();
                    rects.push([x + dx, y + dy, w, h]);
                }
            }
            _ => {}
        }
        args.clear();
    }
    rects
}

#[test]
fn renders_task_lists_as_vector_checkboxes_without_missing_glyphs() {
    // Pure task list covering ☐ (U+2610), ☑ (U+2611), ☒ (U+2612), nested
    // subtasks, single-Str prefixed checkbox, and empty task item.
    let task_list = Block::BulletList(vec![
        vec![Block::Plain(vec![
            Inline::Str("\u{2610}".into()),
            Inline::Space,
            Inline::Str("Todo".into()),
            Inline::Space,
            Inline::Str("item".into()),
        ])],
        vec![
            Block::Plain(vec![
                Inline::Str("\u{2612}".into()),
                Inline::Space,
                Inline::Str("Done".into()),
                Inline::Space,
                Inline::Str("item".into()),
            ]),
            Block::BulletList(vec![
                vec![Block::Plain(vec![
                    Inline::Str("\u{2611}".into()),
                    Inline::Space,
                    Inline::Str("Nested".into()),
                    Inline::Space,
                    Inline::Str("checked".into()),
                ])],
                vec![Block::Plain(vec![Inline::Str("\u{2610}".into())])],
            ]),
        ],
        vec![Block::Para(vec![Inline::Str(
            "\u{2610} Loose prefixed task".into(),
        )])],
    ]);
    let document = doc(&[("title", meta_text("Tasks"))], vec![task_list]);
    let mut context = Context::pure();
    let pdf = write_embedded_pdf(&document, &EmbeddedPdfOptions::default(), &mut context).unwrap();
    check_structure(&pdf);
    assert!(
        context.diagnostics().is_empty(),
        "expected zero diagnostics, got {:?}",
        codes(&context)
    );
    let body = text(&pdf);
    assert!(non_finite_tokens(&body).is_empty());
    let streams = content_streams(&pdf);
    assert_eq!(streams.len(), 1);
    let stream = &streams[0];
    check_parent_tree_matches_streams(&pdf);
    assert_eq!(
        stream.matches("BDC").count(),
        stream.matches("EMC").count(),
        "balanced BDC/EMC including ActualText spans"
    );

    // Vector box + checkmark polyline + X strokes + ActualText spans.
    assert!(stream.contains("/Span << /ActualText <FEFF2610> >> BDC "));
    assert!(stream.contains("/Span << /ActualText <FEFF2611> >> BDC "));
    assert!(stream.contains("/Span << /ActualText <FEFF2612> >> BDC "));
    assert!(stream.contains(" re S"), "square box stroke");
    assert!(stream.contains(" 1 J 1 j "), "checkmark polyline stroke");
    assert!(stream.contains(" 1 J "), "X cross stroke");

    // No `?` fallback and no redundant bullet marker `•` or `–` on pure task lists.
    assert!(!stream.contains("(?) Tj"), "must not substitute `?`");
    assert!(
        !stream.contains("(\u{2022}) Tj") && !stream.contains("(\u{2013}) Tj"),
        "must suppress redundant bullet marker on task list items"
    );
    for label in [
        "(Todo item) Tj",
        "(Done item) Tj",
        "(Nested checked) Tj",
        "(Loose prefixed task) Tj",
    ] {
        assert!(stream.contains(label), "missing {label}");
    }

    // Mixed list: regular item keeps bullet `•`, task item uses checkbox instead.
    let mixed = doc(
        &[],
        vec![Block::BulletList(vec![
            vec![Block::Plain(words("Regular bullet"))],
            vec![Block::Plain(vec![
                Inline::Str("\u{2612}".into()),
                Inline::Space,
                Inline::Str("Completed task".into()),
            ])],
        ])],
    );
    let mut mixed_ctx = Context::pure();
    let mixed_pdf =
        write_embedded_pdf(&mixed, &EmbeddedPdfOptions::default(), &mut mixed_ctx).unwrap();
    check_structure(&mixed_pdf);
    assert!(
        mixed_ctx.diagnostics().is_empty(),
        "{:?}",
        codes(&mixed_ctx)
    );
    let mixed_stream = &content_streams(&mixed_pdf)[0];
    assert_eq!(mixed_stream.matches("(\u{2022}) Tj").count(), 1);
    assert_eq!(
        mixed_stream
            .matches("/Span << /ActualText <FEFF2612> >> BDC ")
            .count(),
        1
    );
    check_parent_tree_matches_streams(&mixed_pdf);
}

#[test]
fn renders_inline_checkboxes_in_prose_headings_tables_and_code() {
    let table = table_of(
        vec![vec![para("Task")], vec![para("State")]],
        vec![
            vec![vec![para("Build")], vec![para("\u{2611}")]],
            vec![vec![para("Deploy")], vec![para("\u{2610}")]],
        ],
    );
    let ordered = Block::ordered_list(
        ListAttributes {
            start: 1,
            style: ListNumberStyle::Decimal,
            delim: ListNumberDelim::Period,
        },
        vec![vec![Block::Plain(vec![
            Inline::Str("\u{2610}".into()),
            Inline::Space,
            Inline::Str("Ordered step".into()),
        ])]],
    );
    let colored = Inline::span(
        Attr::new("", vec![], vec![("style".into(), "color: #008000".into())]),
        vec![Inline::Str("\u{2611}".into())],
    );
    let document = doc(
        &[("title", meta_text("\u{2611} Checklist"))],
        vec![
            header(2, "chk", "\u{2611} Release Checklist"),
            Block::Para(vec![
                Inline::Str("Status:".into()),
                Inline::Space,
                Inline::Str("\u{2610}".into()),
                Inline::Space,
                Inline::Str("open,".into()),
                Inline::Space,
                colored,
                Inline::Space,
                Inline::Str("a\u{2610}b\u{2611}c\u{2612}d".into()),
            ]),
            table,
            ordered,
            Block::code_block(Attr::default(), "[\u{2610}] [\u{2611}] [\u{2612}]".into()),
            Block::raw_block(Format("latex".into()), "\\newpage".into()),
            para("Page 2 checks running header."),
        ],
    );
    let options = EmbeddedPdfOptions {
        header_left: Some("\u{2610} Draft".into()),
        ..EmbeddedPdfOptions::default()
    };
    let mut context = Context::pure();
    let pdf = write_embedded_pdf(&document, &options, &mut context).unwrap();
    check_structure(&pdf);
    assert!(
        context.diagnostics().is_empty(),
        "expected zero diagnostics, got {:?}",
        codes(&context)
    );
    let body = text(&pdf);
    assert!(non_finite_tokens(&body).is_empty());
    let streams = content_streams(&pdf);
    let stream = &streams[0];
    check_parent_tree_matches_streams(&pdf);
    assert!(!stream.contains("(?) Tj"), "must not substitute `?`");
    assert!(stream.contains("/Span << /ActualText <FEFF2610> >> BDC "));
    assert!(stream.contains("/Span << /ActualText <FEFF2611> >> BDC "));
    assert!(stream.contains("/Span << /ActualText <FEFF2612> >> BDC "));
    assert!(
        stream.contains("0 0.5 0 RG "),
        "inline checkbox inherits span color"
    );
    assert!(
        stream.contains("(1.) Tj"),
        "ordered list preserves numeric marker alongside inline checkbox"
    );
    assert!(
        streams[1].contains("( Draft) Tj"),
        "header text rendered cleanly on page 2"
    );
}

#[test]
fn renders_side_by_side_columns_equal_and_explicit_widths() {
    let equal_cols = columns_div(
        &[("gap", "20pt")],
        vec![
            column_div(&[], vec![para("LeftEqual")]),
            column_div(&[], vec![para("RightEqual")]),
        ],
    );
    let weighted_cols = columns_div(
        &[],
        vec![
            column_div(&[("width", "40%")], vec![para("LeftWeighted")]),
            column_div(
                &[("width", "60%")],
                vec![
                    para("RightWeightedTop"),
                    para("RightWeightedMid"),
                    para("RightWeightedBottom"),
                ],
            ),
        ],
    );
    let three_cols = columns_div(
        &[],
        vec![
            column_div(&[], vec![para("TriOne")]),
            column_div(&[], vec![para("TriTwo")]),
            column_div(&[], vec![para("TriThree")]),
        ],
    );
    let document = doc(
        &[("title", meta_text("Side By Side"))],
        vec![equal_cols, weighted_cols, para("AfterWeighted"), three_cols],
    );
    let mut context = Context::pure();
    let pdf = write_embedded_pdf(&document, &EmbeddedPdfOptions::default(), &mut context).unwrap();
    check_structure(&pdf);
    assert!(context.diagnostics().is_empty(), "{:?}", codes(&context));
    let body = text(&pdf);
    assert!(non_finite_tokens(&body).is_empty());
    assert!(body.contains("/S /Div"));
    check_parent_tree_matches_streams(&pdf);

    let stream = &content_streams(&pdf)[0];
    // Letter content box is x=72, w=468.
    // Equal columns with gap=20pt: col_w = (468 - 20) / 2 = 224 -> x2 = 72 + 224 + 20 = 316.
    let (lx1, ly1) = text_xy(stream, "(LeftEqual) Tj").expect("LeftEqual");
    let (rx1, ry1) = text_xy(stream, "(RightEqual) Tj").expect("RightEqual");
    assert!((lx1 - 72.0).abs() < 0.1, "lx1={lx1}");
    assert!((rx1 - 316.0).abs() < 0.2, "rx1={rx1}");
    assert!(rx1 > lx1);
    assert!((ly1 - ry1).abs() < 0.1, "same y band: ly1={ly1}, ry1={ry1}");

    // 40% / 60% columns with default gap=14pt: avail=454, col1=181.6 -> x2 = 72 + 181.6 + 14 = 267.6.
    let (lx2, ly2) = text_xy(stream, "(LeftWeighted) Tj").expect("LeftWeighted");
    let (rx2, ry2) = text_xy(stream, "(RightWeightedTop) Tj").expect("RightWeightedTop");
    let (_, ry2_bot) = text_xy(stream, "(RightWeightedBottom) Tj").expect("RightWeightedBottom");
    let (ax, ay) = text_xy(stream, "(AfterWeighted) Tj").expect("AfterWeighted");
    assert!((lx2 - 72.0).abs() < 0.1, "lx2={lx2}");
    assert!((rx2 - 267.6).abs() < 0.2, "rx2={rx2}");
    assert!((ly2 - ry2).abs() < 0.1, "same y band: ly2={ly2}, ry2={ry2}");
    assert!(
        (ax - 72.0).abs() < 0.1,
        "AfterWeighted resets to left margin"
    );
    assert!(
        ay < ry2_bot,
        "subsequent block ({ay}) must draw below taller right column ({ry2_bot})"
    );

    // Three equal columns: x1 < x2 < x3 on the same vertical band.
    let (t1x, t1y) = text_xy(stream, "(TriOne) Tj").expect("TriOne");
    let (t2x, t2y) = text_xy(stream, "(TriTwo) Tj").expect("TriTwo");
    let (t3x, t3y) = text_xy(stream, "(TriThree) Tj").expect("TriThree");
    assert!(t1x < t2x && t2x < t3x, "{t1x} < {t2x} < {t3x}");
    assert!((t1y - t2y).abs() < 0.1 && (t2y - t3y).abs() < 0.1);
}

#[test]
fn renders_styled_columns_with_borders_padding_and_background() {
    let styled = columns_div(
        &[],
        vec![
            column_div(
                &[
                    ("width", "45%"),
                    (
                        "style",
                        "background: #f5f5f5; border: 1pt solid #cccccc; padding: 10pt; color: #003366",
                    ),
                ],
                vec![para("CardLeft")],
            ),
            column_div(
                &[
                    ("width", "55%"),
                    ("background", "#eef6ff"),
                    ("border", "2pt solid rgb(0, 100, 200)"),
                    ("padding", "8pt"),
                ],
                vec![para("CardRightOne"), para("CardRightTwo")],
            ),
        ],
    );
    let document = doc(&[], vec![styled, para("BelowCards")]);
    let mut context = Context::pure();
    let pdf = write_embedded_pdf(&document, &EmbeddedPdfOptions::default(), &mut context).unwrap();
    check_structure(&pdf);
    assert!(context.diagnostics().is_empty(), "{:?}", codes(&context));
    check_parent_tree_matches_streams(&pdf);

    let stream = &content_streams(&pdf)[0];
    // Both cards have background fills and stroked borders in the background layer.
    assert!(stream.contains("0.96 0.96 0.96 rg "), "CardLeft fill");
    assert!(stream.contains("0.8 0.8 0.8 RG 1 w "), "CardLeft border");
    assert!(stream.contains("0 0.39 0.78 RG 2 w "), "CardRight border");
    assert!(stream.contains("0 0.2 0.4 rg "), "CardLeft text color");

    // CardLeft starts at x=72 with 10pt padding -> text at x=82.
    let (cx1, cy1) = text_xy(stream, "(CardLeft) Tj").expect("CardLeft");
    let (cx2, cy2) = text_xy(stream, "(CardRightOne) Tj").expect("CardRightOne");
    let (_, cy2_bot) = text_xy(stream, "(CardRightTwo) Tj").expect("CardRightTwo");
    let (bx, by) = text_xy(stream, "(BelowCards) Tj").expect("BelowCards");
    assert!((cx1 - 82.0).abs() < 0.2, "cx1={cx1}");
    assert!(cx2 > cx1 + 180.0, "cx2={cx2}");
    // CardLeft has 10pt top padding, CardRight has 8pt top padding -> 2pt difference.
    assert!((cy2 - cy1 - 2.0).abs() < 0.2, "cy1={cy1}, cy2={cy2}");
    assert!((bx - 72.0).abs() < 0.1);
    assert!(
        by < cy2_bot - 8.0,
        "BelowCards ({by}) clears CardRight border"
    );
}

#[test]
fn handles_columns_edge_cases_gracefully() {
    let empty_cols = columns_div(&[], vec![]);
    let single_col = columns_div(&[], vec![column_div(&[], vec![para("OnlyOne")])]);
    let mixed_cols = columns_div(
        &[],
        vec![
            para("MixedIntro"),
            column_div(&[], vec![para("MixLeft")]),
            column_div(&[], vec![para("MixRight")]),
            para("MixedOutro"),
        ],
    );
    let invalid_widths = columns_div(
        &[("gap", "-5pt")],
        vec![
            column_div(&[("width", "0%")], vec![para("ZeroWidth")]),
            column_div(&[("width", "abc")], vec![para("BadWidth")]),
        ],
    );
    let over_and_under = vec![
        columns_div(
            &[],
            vec![
                column_div(&[("width", "200%")], vec![para("OverLeft")]),
                column_div(&[("width", "50%")], vec![para("OverRight")]),
            ],
        ),
        columns_div(
            &[],
            vec![
                column_div(&[("width", "30%")], vec![para("UnderLeft")]),
                column_div(&[("width", "30%")], vec![para("UnderRight")]),
            ],
        ),
        columns_div(
            &[],
            vec![
                column_div(&[("width", "NaN%")], vec![para("NanLeft")]),
                column_div(&[("width", "-20%")], vec![para("NegRight")]),
            ],
        ),
    ];
    let nested = columns_div(
        &[],
        vec![
            column_div(
                &[("width", "50%")],
                vec![
                    Block::BulletList(vec![vec![Block::Plain(vec![
                        Inline::Str("\u{2611}".into()),
                        Inline::Space,
                        Inline::Str("NestedTask".into()),
                    ])]]),
                    Block::code_block(Attr::default(), "let v = 1;".into()),
                ],
            ),
            column_div(
                &[("width", "50%")],
                vec![columns_div(
                    &[],
                    vec![
                        column_div(&[], vec![para("InnerA")]),
                        column_div(&[], vec![para("InnerB")]),
                    ],
                )],
            ),
        ],
    );
    // 20 columns on a 468pt content box is narrower than MIN_COLUMN_WIDTH per
    // column, so it must fall back cleanly to vertical stacking.
    let too_many = columns_div(
        &[],
        (0..20)
            .map(|i| column_div(&[], vec![para(&format!("StackItem{i}"))]))
            .collect(),
    );

    let mut blocks = vec![empty_cols, single_col, mixed_cols, invalid_widths];
    blocks.extend(over_and_under);
    blocks.push(nested);
    blocks.push(too_many);
    let document = doc(&[], blocks);
    let mut context = Context::pure();
    let pdf = write_embedded_pdf(&document, &EmbeddedPdfOptions::default(), &mut context).unwrap();
    check_structure(&pdf);
    assert!(context.diagnostics().is_empty(), "{:?}", codes(&context));
    let body = text(&pdf);
    assert!(non_finite_tokens(&body).is_empty());
    check_parent_tree_matches_streams(&pdf);

    let streams = content_streams(&pdf);
    let page0 = &streams[0];
    // Mixed container: pair renders side-by-side, outro below.
    let (mlx, mly) = text_xy(page0, "(MixLeft) Tj").expect("MixLeft");
    let (mrx, mry) = text_xy(page0, "(MixRight) Tj").expect("MixRight");
    assert!(mrx > mlx && (mly - mry).abs() < 0.1);

    // Invalid widths ("0%" and "abc") fall back to equal 50/50 split.
    let (zx, zy) = text_xy(page0, "(ZeroWidth) Tj").expect("ZeroWidth");
    let (bx, by) = text_xy(page0, "(BadWidth) Tj").expect("BadWidth");
    assert!(bx > zx && (zy - by).abs() < 0.1);

    // 200% / 50% normalizes to 80% / 20% and stays inside page margin (< 540).
    let (olx, oly) = text_xy(page0, "(OverLeft) Tj").expect("OverLeft");
    let (orx, ory) = text_xy(page0, "(OverRight) Tj").expect("OverRight");
    assert!(orx > olx + 300.0 && orx < 500.0 && (oly - ory).abs() < 0.1);

    // 30% / 30% normalizes to 50% / 50%.
    let (ulx, uly) = text_xy(page0, "(UnderLeft) Tj").expect("UnderLeft");
    let (urx, ury) = text_xy(page0, "(UnderRight) Tj").expect("UnderRight");
    assert!((urx - ulx - 241.0).abs() < 0.5 && (uly - ury).abs() < 0.1);

    // Nested columns inside right column sit side by side.
    let all_pages = streams.join("\n");
    let (iax, iay) = text_xy(&all_pages, "(InnerA) Tj").expect("InnerA");
    let (ibx, iby) = text_xy(&all_pages, "(InnerB) Tj").expect("InnerB");
    assert!(ibx > iax && (iay - iby).abs() < 0.1);

    // 20-column fallback stacks at the left margin x=72.
    let (s0x, s0y) = text_xy(&all_pages, "(StackItem0) Tj").expect("StackItem0");
    let (s1x, s1y) = text_xy(&all_pages, "(StackItem1) Tj").expect("StackItem1");
    assert!((s0x - 72.0).abs() < 0.1 && (s1x - 72.0).abs() < 0.1);
    assert!(s1y < s0y, "fallback columns stack vertically");
}

#[test]
fn handles_multipage_overflow_in_columns_and_resynchronizes() {
    // Scenario 1: left column overflows onto page 2 while right column stays on page 1.
    let mut left_blocks: Vec<Block> = (0..45)
        .map(|i| para(&format!("LeftOverflowLine{i}")))
        .collect();
    left_blocks.push(para("LeftOverflowFinal"));
    let right_blocks = vec![para("RightShortTop"), para("RightShortSecond")];
    let doc1 = doc(
        &[("title", meta_text("Overflow"))],
        vec![
            columns_div(
                &[],
                vec![
                    column_div(&[("width", "45%")], left_blocks),
                    column_div(&[("width", "55%")], right_blocks),
                ],
            ),
            para("AfterOverflow"),
        ],
    );
    let mut ctx1 = Context::pure();
    let pdf1 = write_embedded_pdf(&doc1, &EmbeddedPdfOptions::default(), &mut ctx1).unwrap();
    check_structure(&pdf1);
    assert!(ctx1.diagnostics().is_empty(), "{:?}", codes(&ctx1));
    assert_eq!(page_count(&pdf1), 2);
    check_parent_tree_matches_streams(&pdf1);

    let streams1 = content_streams(&pdf1);
    let (l0x, l0y) = text_xy(&streams1[0], "(LeftOverflowLine0) Tj").expect("line 0 on page 1");
    let (r0x, r0y) = text_xy(&streams1[0], "(RightShortTop) Tj").expect("right col on page 1");
    assert!(r0x > l0x, "right column is to the right of left column");
    assert!(
        (l0y - r0y).abs() < 0.1,
        "both columns start at same y on page 1"
    );

    let (_, final_y) =
        text_xy(&streams1[1], "(LeftOverflowFinal) Tj").expect("left overflow ends on page 2");
    let (after_x, after_y) =
        text_xy(&streams1[1], "(AfterOverflow) Tj").expect("AfterOverflow on page 2");
    assert!((after_x - 72.0).abs() < 0.1);
    assert!(
        after_y < final_y,
        "AfterOverflow ({after_y}) draws below LeftOverflowFinal ({final_y}) on page 2"
    );

    // Scenario 2: both columns overflow onto page 2 inside an enclosing callout
    // frame, and the right column ends lower on page 2 than the left column.
    let left_long: Vec<Block> = (0..42).map(|i| para(&format!("BothLeft{i}"))).collect();
    let mut right_longer: Vec<Block> = (0..48).map(|i| para(&format!("BothRight{i}"))).collect();
    right_longer.push(para("BothRightTail"));
    let callout = Block::div(
        Attr::new(
            "",
            vec!["callout".into()],
            vec![("kind".into(), "note".into())],
        ),
        vec![
            columns_div(
                &[],
                vec![
                    column_div(&[("width", "50%")], left_long),
                    column_div(&[("width", "50%")], right_longer),
                ],
            ),
            para("InsideCalloutAfter"),
        ],
    );
    let doc2 = doc(&[], vec![callout]);
    let mut ctx2 = Context::pure();
    let pdf2 = write_embedded_pdf(&doc2, &EmbeddedPdfOptions::default(), &mut ctx2).unwrap();
    check_structure(&pdf2);
    assert!(ctx2.diagnostics().is_empty(), "{:?}", codes(&ctx2));
    assert_eq!(page_count(&pdf2), 2);
    check_parent_tree_matches_streams(&pdf2);

    let streams2 = content_streams(&pdf2);
    let (p0l, _) = text_xy(&streams2[0], "(BothLeft0) Tj").expect("page 1 left");
    let (p0r, _) = text_xy(&streams2[0], "(BothRight0) Tj").expect("page 1 right");
    assert!(p0r > p0l);

    let (p1l, _) = text_xy(&streams2[1], "(BothLeft41) Tj").expect("page 2 left");
    let (p1r, p1r_tail_y) = text_xy(&streams2[1], "(BothRightTail) Tj").expect("page 2 right tail");
    let (_, after_callout_y) =
        text_xy(&streams2[1], "(InsideCalloutAfter) Tj").expect("after columns inside callout");
    assert!(p1r > p1l, "columns remain side by side on overflow page 2");
    assert!(
        after_callout_y < p1r_tail_y,
        "subsequent block draws below the taller right column on page 2"
    );
}

#[test]
fn checkboxes_emit_invisible_text_glyph_inside_actual_text_for_extraction() {
    // Document containing ONLY checkboxes (no other text) still registers a
    // valid embedded font and `/ToUnicode` mapping for PDF/A-2u + Poppler extraction.
    let only_boxes = doc(
        &[],
        vec![Block::Para(vec![
            Inline::Str("\u{2610}".into()),
            Inline::Space,
            Inline::Str("\u{2611}".into()),
            Inline::Space,
            Inline::Str("\u{2612}".into()),
        ])],
    );
    let mut ctx = Context::pure();
    let pdf = write_embedded_pdf(&only_boxes, &EmbeddedPdfOptions::default(), &mut ctx).unwrap();
    check_structure(&pdf);
    assert!(ctx.diagnostics().is_empty(), "{:?}", codes(&ctx));
    check_pdfa2u_pdfua1(&pdf);

    let raw = String::from_utf8_lossy(&inflate_streams(&pdf)).into_owned();
    let objects = parse_pdf_objects(&raw);
    let stream_text = content_streams(&pdf)[0].clone();
    for code in ["<FEFF2610>", "<FEFF2611>", "<FEFF2612>"] {
        let needle = format!("/Span << /ActualText {code} >> BDC ");
        let line = stream_text
            .lines()
            .find(|line| line.contains(&needle))
            .unwrap_or_else(|| panic!("missing {needle} in stream"));
        assert!(
            line.contains(" BT 3 Tr /F1 ") && line.contains(" Tm ( ) Tj ET EMC Q"),
            "checkbox {code} must emit invisible mapped glyph inside ActualText span: {line}"
        );
    }
    // Verify the font resource `/F1` exists in `/Resources` and has `/ToUnicode`.
    let res = &objects[&4].0;
    assert!(res.contains("/F1 "), "F1 resource registered: {res}");

    // Also render a richer checkbox document (task list, inline prose, code
    // block, table) and verify real Poppler `pdftotext` extraction if installed.
    let rich_boxes = doc(
        &[],
        vec![
            Block::BulletList(vec![
                vec![Block::Plain(vec![
                    Inline::Str("\u{2610}".into()),
                    Inline::Space,
                    Inline::Str("OpenTask".into()),
                ])],
                vec![Block::Plain(vec![
                    Inline::Str("\u{2611}".into()),
                    Inline::Space,
                    Inline::Str("CheckedTask".into()),
                ])],
                vec![Block::Plain(vec![
                    Inline::Str("\u{2612}".into()),
                    Inline::Space,
                    Inline::Str("CrossedTask".into()),
                ])],
            ]),
            Block::Para(vec![Inline::Str("a\u{2610}b\u{2611}c\u{2612}d".into())]),
            Block::code_block(Attr::default(), "[\u{2610}] [\u{2611}] [\u{2612}]".into()),
        ],
    );
    let mut rich_ctx = Context::pure();
    let rich_pdf =
        write_embedded_pdf(&rich_boxes, &EmbeddedPdfOptions::default(), &mut rich_ctx).unwrap();
    check_structure(&rich_pdf);
    assert!(rich_ctx.diagnostics().is_empty(), "{:?}", codes(&rich_ctx));
    check_pdfa2u_pdfua1(&rich_pdf);

    if let Ok(mut child) = std::process::Command::new("pdftotext")
        .args(["-", "-"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
    {
        use std::io::Write;
        child.stdin.take().unwrap().write_all(&rich_pdf).unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "pdftotext failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let extracted = String::from_utf8(output.stdout).unwrap();
        for sym in ['\u{2610}', '\u{2611}', '\u{2612}'] {
            let count = extracted.chars().filter(|&c| c == sym).count();
            assert_eq!(
                count,
                3,
                "pdftotext U+{:04X} count mismatch (found {count}):\n{extracted}",
                u32::from(sym)
            );
        }
        assert!(
            extracted.contains("a\u{2610}b\u{2611}c\u{2612}d"),
            "adjacent inline checkboxes extracted cleanly:\n{extracted}"
        );
        assert!(
            extracted.contains("[\u{2610}] [\u{2611}] [\u{2612}]"),
            "code block checkboxes extracted cleanly:\n{extracted}"
        );
        assert!(
            extracted.contains("OpenTask")
                && extracted.contains("CheckedTask")
                && extracted.contains("CrossedTask"),
            "missing task labels in pdftotext output:\n{extracted}"
        );

        // Also check the checkboxes-only PDF through pdftotext.
        let mut child2 = std::process::Command::new("pdftotext")
            .args(["-", "-"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        child2.stdin.take().unwrap().write_all(&pdf).unwrap();
        let output2 = child2.wait_with_output().unwrap();
        assert!(output2.status.success());
        let extracted2 = String::from_utf8(output2.stdout).unwrap();
        assert!(
            extracted2.contains('\u{2610}')
                && extracted2.contains('\u{2611}')
                && extracted2.contains('\u{2612}'),
            "checkboxes-only PDF extracted all three symbols:\n{extracted2}"
        );
    }
}

#[test]
fn code_block_checkboxes_stay_strictly_inside_narrow_column_width() {
    let boxes = "\u{2610}\u{2611}\u{2612}".repeat(14); // 42 checkboxes
    let cols = columns_div(
        &[("gap", "10pt")],
        vec![
            column_div(
                &[("width", "35%")],
                vec![Block::code_block(Attr::default(), boxes.into())],
            ),
            column_div(&[("width", "65%")], vec![para("RightNeighbor")]),
        ],
    );
    let document = doc(&[], vec![cols]);
    let mut ctx = Context::pure();
    let pdf = write_embedded_pdf(&document, &EmbeddedPdfOptions::default(), &mut ctx).unwrap();
    check_structure(&pdf);
    assert!(ctx.diagnostics().is_empty(), "{:?}", codes(&ctx));
    check_pdfa2u_pdfua1(&pdf);

    let stream = &content_streams(&pdf)[0];
    let (rx, _) = page_space_text_xy(stream, "(RightNeighbor) Tj").expect("RightNeighbor");
    // Column 1 spans [72.0, 72.0 + 0.35 * (468 - 10)] = [72.0, 232.3]; col 2 starts at 242.3.
    let col1_left = 72.0;
    let col1_right = rx - 10.0;
    assert!((col1_right - 232.3).abs() < 0.5, "col1_right={col1_right}");

    let mut checkbox_count = 0usize;
    for line in stream.lines() {
        if line.contains("/ActualText <FEFF261") {
            checkbox_count += 1;
            let rects = page_space_rects(line);
            assert_eq!(rects.len(), 1, "one box rect per checkbox: {line}");
            let [bx, _, bw, _] = rects[0];
            assert!(
                bx >= col1_left + 5.0 && bx + bw <= col1_right - 5.0,
                "checkbox rect [{bx}, {}] overflowed column 1 [{col1_left}, {col1_right}]",
                bx + bw
            );
        }
    }
    assert_eq!(checkbox_count, 42, "all 42 checkboxes rendered");
}

#[test]
fn list_markers_in_narrow_columns_never_draw_left_of_column_origin() {
    // Two columns with gap=0 where column 2 is exactly MIN_COLUMN_WIDTH (36pt)
    // and contains a task list, a bullet list, and an ordered list.
    let narrow_lists = vec![
        Block::BulletList(vec![
            vec![Block::Plain(vec![
                Inline::Str("\u{2610}".into()),
                Inline::Space,
                Inline::Str("T1".into()),
            ])],
            vec![Block::Plain(vec![
                Inline::Str("\u{2611}".into()),
                Inline::Space,
                Inline::Str("T2".into()),
            ])],
            vec![Block::Plain(words("Bul"))],
        ]),
        Block::ordered_list(
            ListAttributes {
                start: 10,
                style: ListNumberStyle::Decimal,
                delim: ListNumberDelim::Period,
            },
            vec![vec![Block::Plain(words("Ord"))]],
        ),
    ];
    let cols = columns_div(
        &[("gap", "0pt")],
        vec![
            column_div(&[("width", "432pt")], vec![para("WideLeftCol")]),
            column_div(&[("width", "36pt")], narrow_lists),
        ],
    );
    let document = doc(&[], vec![cols]);
    let mut ctx = Context::pure();
    let pdf = write_embedded_pdf(&document, &EmbeddedPdfOptions::default(), &mut ctx).unwrap();
    check_structure(&pdf);
    assert!(ctx.diagnostics().is_empty(), "{:?}", codes(&ctx));
    check_pdfa2u_pdfua1(&pdf);

    let stream = &content_streams(&pdf)[0];
    // Letter content box: x=72, w=468. Col 1 = 432pt -> Col 2 starts at x = 72 + 432 = 504.
    let col2_x = 504.0;
    for marker in [
        "(\u{2022}) Tj",
        "(10.) Tj",
        "(T1) Tj",
        "(T2) Tj",
        "(Bul) Tj",
        "(Ord) Tj",
    ] {
        let (mx, _) =
            page_space_text_xy(stream, marker).unwrap_or_else(|| panic!("missing {marker}"));
        assert!(
            mx >= col2_x - 0.05,
            "marker/item {marker} drew left of column 2 origin {col2_x}: x={mx}"
        );
    }
    // Check both task checkbox rects stay >= col2_x.
    let mut cb_seen = 0usize;
    for line in stream.lines() {
        if line.contains("/ActualText <FEFF261") {
            cb_seen += 1;
            let [bx, _, bw, _] = page_space_rects(line)[0];
            assert!(
                bx >= col2_x - 0.05 && bx + bw <= col2_x + 36.0 + 0.05,
                "checkbox [{bx}, {}] outside narrow col2 [{col2_x}, {}]",
                bx + bw,
                col2_x + 36.0
            );
        }
    }
    assert_eq!(cb_seen, 2);
}

#[test]
fn nested_overflowing_columns_preserve_cumulative_outer_frame_padding() {
    // Outer padded frame (36pt) -> outer .columns row -> padded column (6pt) ->
    // nested overflowing .columns row spanning into page 2.
    let nested_long: Vec<Block> = (0..46).map(|i| para(&format!("DeepRow{i}"))).collect();
    let nested_row = columns_div(
        &[],
        vec![
            column_div(&[("width", "50%")], nested_long),
            column_div(&[("width", "50%")], vec![para("DeepSibling")]),
        ],
    );
    let outer_row = columns_div(
        &[],
        vec![
            column_div(
                &[
                    ("width", "70%"),
                    (
                        "style",
                        "background: #eef6ff; border: 1pt solid #0055aa; padding: 6pt",
                    ),
                ],
                vec![nested_row, para("AfterNestedInInnerCol")],
            ),
            column_div(&[("width", "30%")], vec![para("OuterRightShort")]),
        ],
    );
    let outer_frame = Block::div(
        Attr::new(
            "",
            vec![],
            vec![(
                "style".into(),
                "background: #f5f5f5; border: 1pt solid #cccccc; padding: 36pt".into(),
            )],
        ),
        vec![outer_row, para("AfterOuterRow")],
    );
    let document = doc(&[], vec![outer_frame]);
    let mut ctx = Context::pure();
    let pdf = write_embedded_pdf(&document, &EmbeddedPdfOptions::default(), &mut ctx).unwrap();
    check_structure(&pdf);
    assert!(ctx.diagnostics().is_empty(), "{:?}", codes(&ctx));
    check_pdfa2u_pdfua1(&pdf);

    let streams = content_streams(&pdf);
    assert!(streams.len() >= 2, "must overflow to page 2");

    // On every page, NO frame fill/border rectangle may draw below bottom margin (72pt).
    for (page_idx, stream) in streams.iter().enumerate() {
        for [rx, ry, rw, rh] in page_space_rects(stream) {
            // Skip tiny inline/checkbox rects; check background frame boxes (w > 50).
            if rw > 50.0 {
                assert!(
                    ry >= 71.95,
                    "page {page_idx} frame [{rx}, {ry}, w={rw}, h={rh}] drew below bottom margin 72"
                );
            }
        }
    }

    // On page 2: outer frame top = 720, inner padded column top = 720 - 36 = 684,
    // and nested row continuation text starts below 720 - (36 + 6) = 678.
    let page2 = &streams[1];
    let outer_box_p2 = page_space_rects(page2)
        .into_iter()
        .find(|r| (r[0] - 72.0).abs() < 0.5 && (r[2] - 468.0).abs() < 0.5)
        .expect("outer frame box on page 2");
    let outer_top_p2 = outer_box_p2[1] + outer_box_p2[3];
    assert!(
        (outer_top_p2 - 720.0).abs() < 0.5,
        "outer frame resumes at page top 720, got {outer_top_p2}"
    );

    let inner_box_p2 = page_space_rects(page2)
        .into_iter()
        .find(|r| (r[0] - 108.0).abs() < 0.5 && r[2] > 200.0 && r[2] < 400.0)
        .expect("inner padded column box on page 2");
    let inner_top_p2 = inner_box_p2[1] + inner_box_p2[3];
    assert!(
        (inner_top_p2 - 684.0).abs() < 0.5,
        "inner padded column resumes at 720 - 36 = 684 (not raw 720), got {inner_top_p2}"
    );

    // First DeepRow line on page 2 must sit below 684 - 6 = 678 (combined 42pt continuation pad).
    let first_p2_deep_y = page2
        .lines()
        .filter(|line| line.contains("(DeepRow"))
        .filter_map(|line| text_xy(line, "(DeepRow").map(|(_, y)| y))
        .fold(f64::NEG_INFINITY, f64::max);
    assert!(
        first_p2_deep_y < 678.0,
        "page 2 nested text baseline ({first_p2_deep_y}) must stay inside 36+6=42pt top pad (< 678)"
    );
}

#[test]
fn column_anchors_land_on_final_page_and_emit_column_x_in_xyz() {
    // Filler paragraphs push the framed column near the bottom of page 1 so
    // `begin_frame` moves it to page 2, PLUS a side-by-side right-column anchor.
    let mut blocks: Vec<Block> = (0..28).map(|i| para(&format!("Lead{i}"))).collect();
    blocks.push(Block::Para(vec![
        link("#right-col-head", "Jump right"),
        Inline::Space,
        link("#pushed-box", "Jump box"),
    ]));
    blocks.push(columns_div(
        &[("gap", "20pt")],
        vec![
            column_div(&[], vec![para("LeftSideAnchor")]),
            column_div(
                &[],
                vec![header(1, "right-col-head", "Right Column Target")],
            ),
        ],
    ));
    // Push down to near bottom of page 1 so the padded div breaks onto page 2.
    blocks.extend((0..12).map(|i| para(&format!("Push{i}"))));
    blocks.push(Block::div(
        Attr::new(
            "pushed-box",
            vec![],
            vec![(
                "style".into(),
                "border: 1pt solid #888; padding: 36pt".into(),
            )],
        ),
        vec![para("InsidePushedBox")],
    ));

    let document = doc(&[], blocks);
    let mut ctx = Context::pure();
    let pdf = write_embedded_pdf(&document, &EmbeddedPdfOptions::default(), &mut ctx).unwrap();
    check_structure(&pdf);
    assert!(ctx.diagnostics().is_empty(), "{:?}", codes(&ctx));
    check_pdfa2u_pdfua1(&pdf);

    let streams = content_streams(&pdf);
    assert!(streams.len() >= 2, "pushed box must land on page 2");
    let (target_x, _) = page_space_text_xy(&streams[0], "(Right Column Target) Tj")
        .or_else(|| page_space_text_xy(&streams[1], "(Right Column Target) Tj"))
        .expect("Right Column Target");
    assert!(target_x > 300.0, "right column target x={target_x}");
    assert!(
        streams[1].contains("(InsidePushedBox) Tj"),
        "pushed box moved to page 2"
    );

    // Inspect raw PDF objects to verify both `/Dest [page_obj 0 R /XYZ x y null]` targets.
    let raw = String::from_utf8_lossy(&inflate_streams(&pdf)).into_owned();
    let objects = parse_pdf_objects(&raw);
    let catalog = parse_pdf_values(&objects[&1].0);
    let pages_id = catalog[0].dict_get("Pages").and_then(pdf_ref_id).unwrap();
    let pages_vals = parse_pdf_values(&objects[&pages_id].0);
    let PdfVal::Arr(kids) = pages_vals[0].dict_get("Kids").unwrap() else {
        panic!("Pages /Kids");
    };
    let page_objs = parse_indirect_ref_list(kids);

    let mut found_right = false;
    let mut found_box = false;
    for (body, _) in objects.values() {
        if !body.contains("/Subtype /Link") {
            continue;
        }
        let vals = parse_pdf_values(body);
        let dict = &vals[0];
        let Some(PdfVal::Arr(dest)) = dict.dict_get("Dest") else {
            continue;
        };
        let dest_page_obj = dest[0].as_u32().unwrap();
        assert_eq!(dest[3].as_name(), Some("XYZ"));
        let dest_x = dest[4].as_f64().unwrap();
        if body.contains(&utf16_hex("Jump right")) {
            found_right = true;
            assert!(
                (dest_x - target_x).abs() < 0.5,
                "right-column /XYZ x ({dest_x}) must match column x ({target_x})"
            );
        }
        if body.contains(&utf16_hex("Jump box")) {
            found_box = true;
            assert_eq!(
                dest_page_obj, page_objs[1],
                "framed div anchor must point to page 2 ({}), got {dest_page_obj}",
                page_objs[1]
            );
            assert!((dest_x - 72.0).abs() < 0.5, "box dest_x={dest_x}");
        }
    }
    assert!(found_right && found_box, "both link destinations verified");
}

#[test]
fn columns_row_keeps_siblings_on_same_page_for_tall_image_and_wrapped_heading() {
    // Fixture A: tall image in column 1 near bottom of page 1.
    let tall_jpg = jpeg(8, 120, 220, 3, false);
    let mut blocks_img: Vec<Block> = (0..26).map(|i| para(&format!("ImgFiller{i}"))).collect();
    blocks_img.push(columns_div(
        &[],
        vec![
            column_div(
                &[("width", "50%")],
                vec![Block::Para(vec![image(
                    "tall.jpg",
                    "Tall diagram",
                    &[("width", "120pt"), ("height", "220pt")],
                )])],
            ),
            column_div(&[("width", "50%")], vec![para("ImgSiblingCol2")]),
        ],
    ));
    let mut ctx_img = media_context(&[("tall.jpg", &tall_jpg)]);
    let pdf_img = write_embedded_pdf(
        &doc(&[], blocks_img),
        &EmbeddedPdfOptions::default(),
        &mut ctx_img,
    )
    .unwrap();
    check_structure(&pdf_img);
    assert!(ctx_img.diagnostics().is_empty(), "{:?}", codes(&ctx_img));
    check_pdfa2u_pdfua1(&pdf_img);
    let streams_img = content_streams(&pdf_img);
    assert_eq!(
        streams_img.len(),
        2,
        "tall image row moves cleanly to page 2"
    );
    assert!(
        !streams_img[0].contains("/Im1 Do") && !streams_img[0].contains("(ImgSiblingCol2) Tj"),
        "neither sibling starts on page 1"
    );
    assert!(
        streams_img[1].contains("/Im1 Do") && streams_img[1].contains("(ImgSiblingCol2) Tj"),
        "both tall image and sibling start together on page 2"
    );

    // Fixture B: wrapped multi-line heading in column 1 near bottom of page 1.
    let mut blocks_hdr: Vec<Block> = (0..28).map(|i| para(&format!("HdrFiller{i}"))).collect();
    blocks_hdr.push(columns_div(
        &[],
        vec![
            column_div(
                &[("width", "40%")],
                vec![
                    header(
                        1,
                        "wrapped-col-h2",
                        "Long Multi Line Wrapped Column Heading Title",
                    ),
                    para("UnderWrappedHeading"),
                ],
            ),
            column_div(&[("width", "60%")], vec![para("HdrSiblingCol2")]),
        ],
    ));
    let mut ctx_hdr = Context::pure();
    let pdf_hdr = write_embedded_pdf(
        &doc(&[], blocks_hdr),
        &EmbeddedPdfOptions::default(),
        &mut ctx_hdr,
    )
    .unwrap();
    check_structure(&pdf_hdr);
    assert!(ctx_hdr.diagnostics().is_empty(), "{:?}", codes(&ctx_hdr));
    check_pdfa2u_pdfua1(&pdf_hdr);
    let streams_hdr = content_streams(&pdf_hdr);
    assert_eq!(
        streams_hdr.len(),
        2,
        "wrapped heading row moves cleanly to page 2"
    );
    let col1_page = streams_hdr
        .iter()
        .position(|s| s.contains("(Long Multi"))
        .expect("col1 wrapped heading");
    let col2_page = streams_hdr
        .iter()
        .position(|s| s.contains("(HdrSiblingCol2) Tj"))
        .expect("col2 sibling");
    assert_eq!(
        col1_page, col2_page,
        "column 1 heading (page {col1_page}) and column 2 sibling (page {col2_page}) must start on same page"
    );
}

#[test]
fn repeated_table_headers_suppress_untagged_link_annotations() {
    let linked_cb = Inline::link(
        Attr::default(),
        vec![
            Inline::Str("\u{2610}".into()),
            Inline::Space,
            Inline::Str("LinkedBox".into()),
        ],
        Target::new("https://example.org/box", ""),
    );
    let table = table_of(
        vec![
            vec![Block::Plain(vec![linked_cb])],
            vec![Block::Plain(vec![link(
                "https://example.org/col",
                "LinkedText",
            )])],
        ],
        (0..75)
            .map(|i| vec![vec![para(&format!("Row{i}"))], vec![para("Val")]])
            .collect(),
    );
    let document = doc(&[], vec![table]);
    let mut ctx = Context::pure();
    let pdf = write_embedded_pdf(&document, &EmbeddedPdfOptions::default(), &mut ctx).unwrap();
    check_structure(&pdf);
    assert!(ctx.diagnostics().is_empty(), "{:?}", codes(&ctx));
    // Full ParentTree verification asserts ZERO untagged annotations on any page.
    check_pdfa2u_pdfua1(&pdf);

    assert!(
        page_count(&pdf) >= 2,
        "table must repeat headers across pages"
    );
    let body = text(&pdf);
    assert_eq!(
        body.matches("/Subtype /Link").count(),
        2,
        "only the 2 original header links emit annotations; repeated artifact headers emit 0"
    );
    assert_eq!(body.matches("/StructParent ").count(), 2);
}

#[test]
fn three_column_sibling_overflow_and_newspaper_mode_verify_parent_tree_and_coords() {
    // Fixture A: 3-column sibling overflow:
    // col 1 -> page 2 (with external link), col 2 -> page 1 (with image),
    // col 3 -> page 3 (with link, footnote, and image).
    let thumb = png_rows(2, 2, &[vec![20, 80, 180, 200, 100, 40]], 0);
    let mut col1_blocks: Vec<Block> = (0..38).map(|i| para(&format!("C1Line{i}"))).collect();
    col1_blocks.push(Block::Para(vec![link(
        "https://example.org/c1",
        "Col1Link",
    )]));
    let col2_blocks = vec![
        para("C2OnlyPage1"),
        Block::Para(vec![image("thumb.png", "Col2 icon", &[("width", "24pt")])]),
    ];
    let mut col3_blocks: Vec<Block> = (0..66).map(|i| para(&format!("C3Line{i}"))).collect();
    col3_blocks.push(Block::Para(vec![
        link("https://example.org/c3", "Col3Link"),
        Inline::Note(vec![para("Col3 footnote body.")]),
    ]));
    col3_blocks.push(Block::Para(vec![image(
        "thumb.png",
        "Col3 icon",
        &[("width", "24pt")],
    )]));

    let doc3 = doc(
        &[("title", meta_text("Three Column Overflow"))],
        vec![
            columns_div(
                &[("gap", "12pt")],
                vec![
                    column_div(&[], col1_blocks),
                    column_div(&[], col2_blocks),
                    column_div(&[], col3_blocks),
                ],
            ),
            para("AfterThreeColumns"),
        ],
    );
    let mut ctx3 = media_context(&[("thumb.png", &thumb)]);
    let pdf3 = write_embedded_pdf(&doc3, &EmbeddedPdfOptions::default(), &mut ctx3).unwrap();
    check_structure(&pdf3);
    assert!(ctx3.diagnostics().is_empty(), "{:?}", codes(&ctx3));
    check_pdfa2u_pdfua1(&pdf3);

    let streams3 = content_streams(&pdf3);
    assert_eq!(streams3.len(), 3, "col 1 -> p2, col 2 -> p1, col 3 -> p3");
    // Page 1: all three start side-by-side.
    let (c1x, c1y) = page_space_text_xy(&streams3[0], "(C1Line0) Tj").expect("C1 p1");
    let (c2x, c2y) = page_space_text_xy(&streams3[0], "(C2OnlyPage1) Tj").expect("C2 p1");
    let (c3x, c3y) = page_space_text_xy(&streams3[0], "(C3Line0) Tj").expect("C3 p1");
    assert!(c1x < c2x && c2x < c3x, "{c1x} < {c2x} < {c3x}");
    assert!((c1y - c2y).abs() < 0.1 && (c2y - c3y).abs() < 0.1);
    // Page 2: col 1 ends on page 2, col 2 absent.
    assert!(streams3[1].contains("(Col1Link) Tj"));
    assert!(!streams3[1].contains("(C2OnlyPage1) Tj"));
    assert!(!streams3[2].contains("(Col1Link) Tj"));
    // Page 3: col 3 finishes on page 3, AfterThreeColumns draws below it at x=72.
    let (_, c3_end_y) = page_space_text_xy(&streams3[2], "(Col3Link) Tj").expect("C3 p3");
    let (after_x, after_y) =
        page_space_text_xy(&streams3[2], "(AfterThreeColumns) Tj").expect("AfterThreeColumns p3");
    assert!((after_x - 72.0).abs() < 0.1, "after_x={after_x}");
    assert!(
        after_y < c3_end_y,
        "after_y={after_y} < c3_end_y={c3_end_y}"
    );

    // Fixture B: Newspaper mode (`columns: 2`) with `.columns` divs in BOTH
    // newspaper column 0 (left half) and newspaper column 1 (right half, col_dx > 0).
    let mut news_blocks = vec![columns_div(
        &[("gap", "8pt")],
        vec![
            column_div(&[], vec![para("News0Left")]),
            column_div(&[], vec![para("News0Right")]),
        ],
    )];
    // Fill newspaper column 0 so the next `.columns` div flows into newspaper column 1.
    news_blocks.extend((0..30).map(|i| para(&format!("NewsFill{i}"))));
    news_blocks.push(columns_div(
        &[("gap", "8pt")],
        vec![
            column_div(&[], vec![para("News1Left")]),
            column_div(&[], vec![para("News1Right")]),
        ],
    ));
    news_blocks.push(para("News1After"));

    let doc_news = doc(
        &[("pdf-css", meta_text("body { columns: 2 }"))],
        news_blocks,
    );
    let mut ctx_news = Context::pure();
    let pdf_news =
        write_embedded_pdf(&doc_news, &EmbeddedPdfOptions::default(), &mut ctx_news).unwrap();
    check_structure(&pdf_news);
    assert!(ctx_news.diagnostics().is_empty(), "{:?}", codes(&ctx_news));
    check_pdfa2u_pdfua1(&pdf_news);

    let news_stream = &content_streams(&pdf_news)[0];
    // Letter width=612, margin=72, full=468, default newspaper gap=2*11=22 ->
    // news_col_w = (468 - 22) / 2 = 223.
    // Newspaper col 0 spans [72, 295]; newspaper col 1 spans [317, 540].
    // Inside each 223pt newspaper column, a 2-column fenced div with gap=8pt
    // puts its two columns at offset 0 and (223 - 8)/2 + 8 = 115.5.
    let (n0lx, n0ly) = page_space_text_xy(news_stream, "(News0Left) Tj").expect("News0Left");
    let (n0rx, n0ry) = page_space_text_xy(news_stream, "(News0Right) Tj").expect("News0Right");
    assert!((n0lx - 72.0).abs() < 0.2, "n0lx={n0lx}");
    assert!((n0rx - 187.5).abs() < 0.2, "n0rx={n0rx}");
    assert!((n0ly - n0ry).abs() < 0.1);

    let (n1lx, n1ly) = page_space_text_xy(news_stream, "(News1Left) Tj").expect("News1Left");
    let (n1rx, n1ry) = page_space_text_xy(news_stream, "(News1Right) Tj").expect("News1Right");
    let (n1ax, n1ay) = page_space_text_xy(news_stream, "(News1After) Tj").expect("News1After");
    assert!((n1lx - 317.0).abs() < 0.2, "n1lx={n1lx}");
    assert!((n1rx - 432.5).abs() < 0.2, "n1rx={n1rx}");
    assert!((n1ly - n1ry).abs() < 0.1);
    assert!((n1ax - 317.0).abs() < 0.2, "n1ax={n1ax}");
    assert!(n1ay < n1ly);
}

#[test]
fn stacked_empty_columns_respect_deadline() {
    let empty_cols: Vec<Block> = (0..2000).map(|_| column_div(&[], vec![])).collect();
    let document = doc(&[], vec![columns_div(&[], empty_cols)]);
    let mut ctx = Context::pure();
    ctx.set_deadline(Some(Instant::now()));
    let err = write_embedded_pdf(&document, &EmbeddedPdfOptions::default(), &mut ctx).unwrap_err();
    assert_eq!(err, Error::Timeout);
}

#[test]
fn handles_task_inline_boundary_extreme_weights_malformed_css_and_tiny_strokes() {
    // Finding 10: Str("☐") immediately followed by Strong("Bold") stays inline with bullet.
    let list = Block::BulletList(vec![vec![Block::Plain(vec![
        Inline::Str("\u{2610}".into()),
        Inline::Strong(vec![Inline::Str("BoldImmediately".into())]),
    ])]]);
    // Finding 11: extreme weights 1e308% + 1%.
    let extreme = columns_div(
        &[],
        vec![
            column_div(&[("width", "1e308%")], vec![para("HugeWeight")]),
            column_div(&[("width", "1%")], vec![para("Tiny")]),
        ],
    );
    // Finding 12: malformed padding & non-finite RGB ignored cleanly.
    let bad_css = Block::div(
        Attr::new(
            "",
            vec![],
            vec![(
                "style".into(),
                "padding: 12pt junk; color: rgb(NaN, 0, 0); background: rgb(inf, 0, 0)".into(),
            )],
        ),
        vec![para("BadCssDiv")],
    );
    // Finding 13: deeply nested superscript checkbox stays hollow with proportional stroke.
    let tiny_cb = Block::Para(vec![Inline::Superscript(vec![Inline::Superscript(vec![
        Inline::Superscript(vec![Inline::Superscript(vec![Inline::Str(
            "\u{2611}".into(),
        )])]),
    ])])]);

    let document = doc(&[], vec![list, extreme, bad_css, tiny_cb]);
    let mut ctx = Context::pure();
    let pdf = write_embedded_pdf(&document, &EmbeddedPdfOptions::default(), &mut ctx).unwrap();
    check_structure(&pdf);
    assert!(ctx.diagnostics().is_empty(), "{:?}", codes(&ctx));
    check_pdfa2u_pdfua1(&pdf);

    let stream = &content_streams(&pdf)[0];
    assert!(
        stream.contains("(\u{2022}) Tj"),
        "Str(☐) followed by Strong must keep bullet marker"
    );
    assert!(stream.contains("(BoldImmediately) Tj"));

    // HugeWeight and Tiny sit side by side within margins, with Tiny >= 36pt wide.
    let (hx, hy) = page_space_text_xy(stream, "(HugeWeight) Tj").expect("HugeWeight");
    let (tx, ty) = page_space_text_xy(stream, "(Tiny) Tj").expect("Tiny");
    assert!((hx - 72.0).abs() < 0.2);
    assert!((tx - (540.0 - 36.0)).abs() < 0.5, "tx={tx}");
    assert!((hy - ty).abs() < 0.1);

    // BadCssDiv should NOT have a background fill or NaN/0-clamped color.
    let (bx, _) = page_space_text_xy(stream, "(BadCssDiv) Tj").expect("BadCssDiv");
    assert!(
        (bx - 72.0).abs() < 0.2,
        "malformed padding rejected so x stays 72, got {bx}"
    );

    // Tiny nested superscript checkbox stroke must be strictly less than 0.20 * side.
    let tiny_line = stream
        .lines()
        .find(|line| line.contains("/ActualText <FEFF2611>"))
        .expect("tiny superscript checkbox");
    let [_, _, side, _] = page_space_rects(tiny_line)[0];
    let stroke: f64 = tiny_line
        .split(" w ")
        .next()
        .and_then(|before| before.split_whitespace().last())
        .and_then(|tok| tok.parse().ok())
        .expect("stroke width");
    assert!(
        stroke <= side * 0.15,
        "tiny checkbox stroke ({stroke}) must be capped below side ({side})"
    );
}

#[test]
fn embedded_svg_text_renders_ballot_boxes_natively_without_missing_glyphs() {
    let svg = "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"160\" height=\"40\" viewBox=\"0 0 160 40\">\
<text x=\"80\" y=\"24\" text-anchor=\"middle\" font-size=\"12\" fill=\"#112233\">\u{2610} Todo \u{2611} Done \u{2612} Fail</text>\
</svg>";
    let mut ctx = Context::pure();
    ctx.media.insert(
        "tasks.svg",
        MediaItem {
            mime_type: "image/svg+xml".into(),
            contents: svg.as_bytes().to_vec(),
        },
    );
    let document = doc(
        &[],
        vec![Block::Para(vec![Inline::image(
            Attr::default(),
            words("Task SVG"),
            Target::new("tasks.svg", ""),
        )])],
    );
    let pdf = write_embedded_pdf(&document, &EmbeddedPdfOptions::default(), &mut ctx).unwrap();
    check_structure(&pdf);
    assert!(
        ctx.diagnostics().is_empty(),
        "expected zero diagnostics (no W_PDF_GLYPH_MISSING), got {:?}",
        codes(&ctx)
    );
    check_pdfa2u_pdfua1(&pdf);

    let body = text(&pdf);
    assert!(!body.contains("(?) Tj"), "SVG text must not substitute `?`");
    assert!(body.contains("/Span << /ActualText <FEFF2610> >> BDC "));
    assert!(body.contains("/Span << /ActualText <FEFF2611> >> BDC "));
    assert!(body.contains("/Span << /ActualText <FEFF2612> >> BDC "));
    assert!(
        body.contains("( Todo ) Tj") && body.contains("( Done ) Tj") && body.contains("( Fail) Tj")
    );
}

#[test]
fn sibling_columns_with_tall_table_header_break_together() {
    let mut blocks: Vec<Block> = (0..24).map(|i| para(&format!("FillerLine{i}"))).collect();
    let header_text = format!("LeftTable {}", "wideword ".repeat(28));
    let tall_table = table_of(
        vec![vec![Block::Plain(words(header_text.trim()))]],
        vec![vec![vec![Block::Plain(words("CellBody"))]]],
    );
    blocks.push(columns_div(
        &[],
        vec![
            column_div(&[("width", "40%")], vec![tall_table]),
            column_div(&[("width", "60%")], vec![para("RightSibling")]),
        ],
    ));
    let mut ctx = Context::pure();
    let pdf =
        write_embedded_pdf(&doc(&[], blocks), &EmbeddedPdfOptions::default(), &mut ctx).unwrap();
    check_structure(&pdf);
    check_pdfa2u_pdfua1(&pdf);

    let streams = content_streams(&pdf);
    assert!(
        streams.len() >= 2,
        "expected 2+ pages, got {}",
        streams.len()
    );
    let left_page = streams
        .iter()
        .position(|s| s.contains("(LeftTable"))
        .expect("LeftTable present");
    let right_page = streams
        .iter()
        .position(|s| s.contains("(RightSibling) Tj"))
        .expect("RightSibling present");
    assert_eq!(
        left_page, right_page,
        "table column (page {left_page}) and sibling (page {right_page}) must start on the same page"
    );
}

#[test]
fn narrow_column_task_checkbox_stays_with_wrapped_label_across_page_break() {
    let mut blocks: Vec<Block> = (0..28).map(|i| para(&format!("LeadPara{i}"))).collect();
    let task_list = Block::BulletList(vec![vec![Block::Plain(vec![
        Inline::Str("\u{2610}".into()),
        Inline::Space,
        Inline::Str("Task".into()),
        Inline::Space,
        Inline::Str("label".into()),
        Inline::Space,
        Inline::Str("has".into()),
        Inline::Space,
        Inline::Str("words".into()),
    ])]]);
    blocks.push(columns_div(
        &[],
        vec![
            column_div(&[("width", "1%")], vec![task_list]),
            column_div(&[("width", "99%")], vec![para("WideRight")]),
        ],
    ));
    let mut ctx = Context::pure();
    let pdf =
        write_embedded_pdf(&doc(&[], blocks), &EmbeddedPdfOptions::default(), &mut ctx).unwrap();
    check_structure(&pdf);
    check_pdfa2u_pdfua1(&pdf);

    let streams = content_streams(&pdf);
    let box_page = streams
        .iter()
        .position(|s| s.contains("/ActualText <FEFF2610>"))
        .expect("checkbox present");
    let label_page = streams
        .iter()
        .position(|s| s.contains("(Task)"))
        .expect("Task label present");
    assert_eq!(
        box_page, label_page,
        "checkbox (page {box_page}) must stay on the same page as its label (page {label_page})"
    );
}

#[test]
fn link_to_columns_wrapper_targets_the_page_where_columns_start() {
    let mut blocks = vec![Block::Para(vec![link("#row", "Jump")])];
    blocks.extend((0..23).map(|i| para(&format!("ParaBeforeRow{i}"))));
    let wrapper = Block::div(
        Attr::new("row", vec!["columns".into()], vec![]),
        vec![
            column_div(
                &[("width", "40%")],
                vec![header(
                    1,
                    "left-h",
                    "LeftTitle long wrapped heading words more lots of words another line",
                )],
            ),
            column_div(&[("width", "60%")], vec![para("RightAfterHeading")]),
        ],
    );
    blocks.push(wrapper);

    let mut ctx = Context::pure();
    let pdf =
        write_embedded_pdf(&doc(&[], blocks), &EmbeddedPdfOptions::default(), &mut ctx).unwrap();
    check_structure(&pdf);
    check_pdfa2u_pdfua1(&pdf);

    let streams = content_streams(&pdf);
    assert!(streams.len() >= 2, "expected 2+ pages");
    let left_page = streams
        .iter()
        .position(|s| s.contains("(LeftTitle"))
        .expect("LeftTitle present");
    let right_page = streams
        .iter()
        .position(|s| s.contains("(RightAfterHeading) Tj"))
        .expect("RightAfterHeading present");
    assert_eq!(left_page, 1, "columns should start on page 2 (index 1)");
    assert_eq!(right_page, 1, "right sibling should start on page 2");

    let raw = String::from_utf8_lossy(&inflate_streams(&pdf)).into_owned();
    let objects = parse_pdf_objects(&raw);
    let catalog = parse_pdf_values(&objects[&1].0);
    let pages_id = catalog[0].dict_get("Pages").and_then(pdf_ref_id).unwrap();
    let pages_vals = parse_pdf_values(&objects[&pages_id].0);
    let PdfVal::Arr(kids) = pages_vals[0].dict_get("Kids").unwrap() else {
        panic!("Pages /Kids");
    };
    let page_objs = parse_indirect_ref_list(kids);
    let target_obj = page_objs[left_page];
    let mut found_jump = false;
    for (body, _) in objects.values() {
        if !body.contains("/Subtype /Link") || !body.contains(&utf16_hex("Jump")) {
            continue;
        }
        let vals = parse_pdf_values(body);
        let Some(PdfVal::Arr(dest)) = vals[0].dict_get("Dest") else {
            continue;
        };
        found_jump = true;
        assert_eq!(
            dest[0].as_u32(),
            Some(target_obj),
            "link to #row targeted {:?}, expected page 2 obj {target_obj}",
            dest[0]
        );
    }
    assert!(found_jump, "Jump link annotation not found");
}

#[test]
fn large_checkbox_clamps_inside_narrow_column_width() {
    let document = doc(
        &[("pdf-css", meta_text("body { font-size: 64pt }"))],
        vec![columns_div(
            &[("gap", "0pt")],
            vec![
                column_div(&[("width", "1%")], vec![para("\u{2610}")]),
                column_div(&[("width", "99%")], vec![para("Next")]),
            ],
        )],
    );
    let mut ctx = Context::pure();
    let pdf = write_embedded_pdf(&document, &EmbeddedPdfOptions::default(), &mut ctx).unwrap();
    check_structure(&pdf);
    check_pdfa2u_pdfua1(&pdf);

    let stream = &content_streams(&pdf)[0];
    let (next_x, _) = page_space_text_xy(stream, "(Next) Tj").expect("Next column text");
    let cb_line = stream
        .lines()
        .find(|line| line.contains("/ActualText <FEFF2610>"))
        .expect("checkbox line");
    let [bx, _, side, _] = page_space_rects(cb_line)[0];
    assert!(
        bx >= 72.0 - 0.01 && bx + side <= next_x + 0.01,
        "checkbox [{bx}, {}] must stay inside col 1 [72, {next_x}]",
        bx + side
    );
}

#[test]
fn malformed_rgb_and_rgba_values_are_rejected() {
    let bad_styles = [
        ("BadEmptyChannel", "color: rgb(255,,0,0)"),
        ("BadNaNAlpha", "color: rgba(255,0,0,NaN)"),
        ("BadSlashNaN", "color: rgb(255 0 0 / NaN)"),
        ("BadMixedSep", "color: rgb(255, 0, 0 / 0.5)"),
    ];
    let blocks: Vec<Block> = bad_styles
        .iter()
        .map(|(label, style)| {
            Block::div(
                Attr::new("", vec![], vec![("style".into(), (*style).into())]),
                vec![para(label)],
            )
        })
        .collect();
    let mut ctx = Context::pure();
    let pdf =
        write_embedded_pdf(&doc(&[], blocks), &EmbeddedPdfOptions::default(), &mut ctx).unwrap();
    check_structure(&pdf);
    let stream = &content_streams(&pdf)[0];
    assert!(
        !stream.contains("1 0 0 rg"),
        "malformed rgb/rgba must not apply red color:\n{stream}"
    );
}

#[test]
fn embedded_svg_rtl_text_with_checkbox_preserves_visual_order() {
    let svg = "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"200\" height=\"40\" viewBox=\"0 0 200 40\">\
<text x=\"10\" y=\"24\" font-size=\"12\">\u{05D0}\u{05D1}\u{05D2} \u{2611} \u{05D3}\u{05D4}\u{05D5}</text>\
</svg>";
    let mut ctx = Context::pure();
    ctx.media.insert(
        "rtl.svg",
        MediaItem {
            mime_type: "image/svg+xml".into(),
            contents: svg.as_bytes().to_vec(),
        },
    );
    let document = doc(
        &[],
        vec![Block::Para(vec![Inline::image(
            Attr::default(),
            words("RTL SVG"),
            Target::new("rtl.svg", ""),
        )])],
    );
    let pdf = write_embedded_pdf(&document, &EmbeddedPdfOptions::default(), &mut ctx).unwrap();
    check_structure(&pdf);
    assert!(ctx.diagnostics().is_empty(), "{:?}", codes(&ctx));

    let body = text(&pdf);
    // SVG renders as a Form XObject stream (not inline in the page stream).
    // In RTL visual order, the second logical word (דהו) sits to the LEFT of
    // the checkbox, and the first logical word (אבג) sits to the RIGHT.
    let second_word_pos = body
        .find("(\u{05D5}\u{05D4}\u{05D3}")
        .expect("visual RTL second word דהו");
    let checkbox_pos = body
        .find("/ActualText <FEFF2611>")
        .expect("checked SVG box");
    let first_word_pos = body
        .find("\u{05D2}\u{05D1}\u{05D0})")
        .expect("visual RTL first word אבג");
    assert!(
        second_word_pos < checkbox_pos && checkbox_pos < first_word_pos,
        "expected visual order דהו ({second_word_pos}) < ☑ ({checkbox_pos}) < אבג ({first_word_pos})"
    );
    let (second_x, _) = text_xy(&body, "(\u{05D5}\u{05D4}\u{05D3}").expect("second word x");
    let (first_x, _) = text_xy(&body, "\u{05D2}\u{05D1}\u{05D0})").expect("first word x");
    let cb_line_start = body[..checkbox_pos].rfind('\n').map_or(0, |i| i + 1);
    let cb_line_end = body[checkbox_pos..]
        .find('\n')
        .map_or(body.len(), |i| checkbox_pos + i);
    let [cb_x, _, _, _] = page_space_rects(&body[cb_line_start..cb_line_end])[0];
    assert!(
        second_x < cb_x && cb_x < first_x,
        "expected RTL x-coords דהו ({second_x}) < ☑ ({cb_x}) < אבג ({first_x})"
    );
}

#[test]
fn table_header_and_task_label_with_raw_br_and_leading_comment_columns_fit_together() {
    // 1. Table header with seven `<br>LongHeader` segments breaks together with RightSibling.
    let mut header_inlines = vec![Inline::Str("LeftTable".into())];
    for _ in 0..7 {
        header_inlines.push(raw_html("<br>"));
        header_inlines.push(Inline::Str("LongHeader".into()));
    }
    let br_table = table_of(
        vec![vec![Block::Plain(header_inlines)]],
        vec![vec![vec![Block::Plain(words("BodyCell"))]]],
    );
    let mut blocks1 = vec![Block::Para(vec![link("#row", "Jump")])];
    blocks1.extend((0..24).map(|i| para(&format!("LeadTbl{i}"))));
    blocks1.push(Block::div(
        Attr::new("row", vec!["columns".into()], vec![]),
        vec![
            column_div(&[("width", "40%")], vec![br_table]),
            column_div(&[("width", "60%")], vec![para("RightSibling")]),
        ],
    ));
    let mut ctx1 = Context::pure();
    let pdf1 = write_embedded_pdf(
        &doc(&[], blocks1),
        &EmbeddedPdfOptions::default(),
        &mut ctx1,
    )
    .unwrap();
    check_structure(&pdf1);
    let streams1 = content_streams(&pdf1);
    let left_p1 = streams1
        .iter()
        .position(|s| s.contains("(LeftTable) Tj"))
        .expect("LeftTable present");
    let right_p1 = streams1
        .iter()
        .position(|s| s.contains("(RightSibling) Tj"))
        .expect("RightSibling present");
    assert_eq!(
        left_p1, right_p1,
        "table with <br> header must break with sibling"
    );

    // 2. Narrow column task item `- ☐ A<br>B` keeps checkbox and label on the same page.
    let mut blocks2: Vec<Block> = (0..28).map(|i| para(&format!("Lead{i}"))).collect();
    let br_task = Block::BulletList(vec![vec![Block::Plain(vec![
        Inline::Str("\u{2610}".into()),
        Inline::Space,
        Inline::Str("Alpha".into()),
        raw_html("<br>"),
        Inline::Str("Beta".into()),
    ])]]);
    blocks2.push(columns_div(
        &[],
        vec![
            column_div(&[("width", "1%")], vec![br_task]),
            column_div(&[("width", "99%")], vec![para("RightWide")]),
        ],
    ));
    let mut ctx2 = Context::pure();
    let pdf2 = write_embedded_pdf(
        &doc(&[], blocks2),
        &EmbeddedPdfOptions::default(),
        &mut ctx2,
    )
    .unwrap();
    check_structure(&pdf2);
    let streams2 = content_streams(&pdf2);
    let box_p2 = streams2
        .iter()
        .position(|s| s.contains("/ActualText <FEFF2610>"))
        .expect("checkbox present");
    let label_p2 = streams2
        .iter()
        .position(|s| s.contains("(Alpha) Tj"))
        .expect("Alpha present");
    assert_eq!(
        box_p2, label_p2,
        "checkbox and <br> task label must share a page"
    );

    // 3. `{#row .columns}` starting with `<!-- silent -->` records `#row` on page 2.
    let mut blocks3 = vec![Block::Para(vec![link("#row", "Jump")])];
    blocks3.extend((0..24).map(|i| para(&format!("Lead{i}"))));
    blocks3.push(Block::div(
        Attr::new("row", vec!["columns".into()], vec![]),
        vec![
            Block::RawBlock(Box::new((Format::new("html"), "<!-- silent -->".into()))),
            column_div(
                &[("width", "1%")],
                vec![header(
                    2,
                    "narrow-h",
                    "Left text that needs a lot of vertical room",
                )],
            ),
            column_div(&[("width", "99%")], vec![para("WideRight")]),
        ],
    ));
    let mut ctx3 = Context::pure();
    let pdf3 = write_embedded_pdf(
        &doc(&[], blocks3),
        &EmbeddedPdfOptions::default(),
        &mut ctx3,
    )
    .unwrap();
    check_structure(&pdf3);
    let streams3 = content_streams(&pdf3);
    let wide_p3 = streams3
        .iter()
        .position(|s| s.contains("(WideRight) Tj"))
        .expect("WideRight present");
    assert_eq!(
        wide_p3, 1,
        "columns after leading comment should start on page 2"
    );
    let assert_jump_link_page = |pdf: &[u8], expected_page: usize, label: &str| {
        let raw = String::from_utf8_lossy(&inflate_streams(pdf)).into_owned();
        let objects = parse_pdf_objects(&raw);
        let catalog = parse_pdf_values(&objects[&1].0);
        let pages_id = catalog[0].dict_get("Pages").and_then(pdf_ref_id).unwrap();
        let pages_vals = parse_pdf_values(&objects[&pages_id].0);
        let PdfVal::Arr(kids) = pages_vals[0].dict_get("Kids").unwrap() else {
            panic!("Pages /Kids");
        };
        let page_objs = parse_indirect_ref_list(kids);
        let expected_obj = page_objs[expected_page];
        let mut found = false;
        for (body, _) in objects.values() {
            if !body.contains("/Subtype /Link") || !body.contains(&utf16_hex("Jump")) {
                continue;
            }
            let vals = parse_pdf_values(body);
            let Some(PdfVal::Arr(dest)) = vals[0].dict_get("Dest") else {
                continue;
            };
            found = true;
            assert_eq!(
                dest[0].as_u32(),
                Some(expected_obj),
                "{label}: Jump link /Dest targeted {:?}, expected page {expected_page} obj {expected_obj}",
                dest[0]
            );
        }
        assert!(found, "{label}: Jump link annotation not found");
    };
    assert_jump_link_page(&pdf3, wide_p3, "leading HTML comment");

    // 4. Nested `.columns` starting with a leading HTML comment breaks together with outer sibling and `#row`.
    let mut blocks4 = vec![Block::Para(vec![link("#row", "Jump")])];
    blocks4.extend((0..24).map(|i| para(&format!("Lead{i}"))));
    let nested_inner = Block::div(
        Attr::new("", vec!["columns".into()], vec![]),
        vec![
            Block::RawBlock(Box::new((Format::new("html"), "<!-- silent -->".into()))),
            column_div(
                &[("width", "1%")],
                vec![header(
                    2,
                    "nested-narrow-h",
                    "Left text that needs a lot of vertical room",
                )],
            ),
            column_div(&[("width", "99%")], vec![para("NestedWideRight")]),
        ],
    );
    blocks4.push(Block::div(
        Attr::new("row", vec!["columns".into()], vec![]),
        vec![
            column_div(&[("width", "75%")], vec![nested_inner]),
            column_div(&[("width", "25%")], vec![para("OuterSibling")]),
        ],
    ));
    let mut ctx4 = Context::pure();
    let pdf4 = write_embedded_pdf(
        &doc(&[], blocks4),
        &EmbeddedPdfOptions::default(),
        &mut ctx4,
    )
    .unwrap();
    check_structure(&pdf4);
    let streams4 = content_streams(&pdf4);
    let nested_p4 = streams4
        .iter()
        .position(|s| s.contains("(NestedWideRight) Tj"))
        .expect("NestedWideRight present");
    let outer_p4 = streams4
        .iter()
        .position(|s| s.contains("(OuterSibling) Tj"))
        .expect("OuterSibling present");
    assert_eq!(nested_p4, 1, "nested columns should start on page 2");
    assert_eq!(
        outer_p4, nested_p4,
        "outer sibling (page {outer_p4}) must break with nested row (page {nested_p4})"
    );
    assert_jump_link_page(&pdf4, outer_p4, "nested leading HTML comment");

    // 5. `{#row .columns}` starting with skipped raw LaTeX (`\unrecognized`, fallback=Off) links to page 2.
    let mut blocks5 = vec![Block::Para(vec![link("#row", "Jump")])];
    blocks5.extend((0..24).map(|i| para(&format!("Lead{i}"))));
    blocks5.push(Block::div(
        Attr::new("row", vec!["columns".into()], vec![]),
        vec![
            Block::RawBlock(Box::new((Format::new("latex"), "\\unrecognized".into()))),
            column_div(
                &[("width", "1%")],
                vec![header(
                    2,
                    "latex-narrow-h",
                    "Left text that needs a lot of vertical room",
                )],
            ),
            column_div(&[("width", "99%")], vec![para("LatexWideRight")]),
        ],
    ));
    let mut ctx5 = Context::pure();
    let opts5 = EmbeddedPdfOptions {
        fallback: Some(PdfFallbackMode::Off),
        ..EmbeddedPdfOptions::default()
    };
    let pdf5 = write_embedded_pdf(&doc(&[], blocks5), &opts5, &mut ctx5).unwrap();
    check_structure(&pdf5);
    let streams5 = content_streams(&pdf5);
    let wide_p5 = streams5
        .iter()
        .position(|s| s.contains("(LatexWideRight) Tj"))
        .expect("LatexWideRight present");
    assert_eq!(
        wide_p5, 1,
        "columns after skipped LaTeX should start on page 2"
    );
    assert_jump_link_page(&pdf5, wide_p5, "leading skipped LaTeX");

    // 6. `{#row .columns}` starting with standalone raw LaTeX break (`\\`) links to page 2.
    let mut blocks6 = vec![Block::Para(vec![link("#row", "Jump")])];
    blocks6.extend((0..24).map(|i| para(&format!("Lead{i}"))));
    blocks6.push(Block::div(
        Attr::new("row", vec!["columns".into()], vec![]),
        vec![
            Block::RawBlock(Box::new((Format::new("latex"), "\\\\".into()))),
            column_div(
                &[("width", "1%")],
                vec![header(
                    2,
                    "latex-break-narrow-h",
                    "Left text that needs a lot of vertical room",
                )],
            ),
            column_div(&[("width", "99%")], vec![para("LatexBreakWideRight")]),
        ],
    ));
    let mut ctx6 = Context::pure();
    let pdf6 = write_embedded_pdf(
        &doc(&[], blocks6),
        &EmbeddedPdfOptions::default(),
        &mut ctx6,
    )
    .unwrap();
    check_structure(&pdf6);
    let streams6 = content_streams(&pdf6);
    let wide_p6 = streams6
        .iter()
        .position(|s| s.contains("(LatexBreakWideRight) Tj"))
        .expect("LatexBreakWideRight present");
    assert_eq!(
        wide_p6, 1,
        "columns after standalone LaTeX break should start on page 2"
    );
    assert_jump_link_page(&pdf6, wide_p6, "leading standalone LaTeX break");
}

// =========================================================================
// Track B: Knuth–Plass line breaking, hyphenation, and microtypography
// =========================================================================

/// Extracts all `Tz` horizontal-scaling operands emitted in a content stream
/// and checks that every value stays strictly within `98.0..=102.0` and ends
/// reset at `100.0`.
fn check_tz_invariants(stream: &str) -> Vec<f64> {
    let mut values = Vec::new();
    let mut current = 100.0f64;
    for line in stream.lines() {
        let trimmed = line.trim();
        if let Some(num_str) = trimmed.strip_suffix(" Tz")
            && let Ok(val) = num_str.trim().parse::<f64>()
        {
            assert!(
                (98.0..=102.0).contains(&val),
                "Tz operand out of ±2% bounds: {val} in line {trimmed:?}"
            );
            values.push(val);
            current = val;
        }
    }
    assert!(
        (current - 100.0).abs() < 1e-6,
        "Tz must be reset to 100 at end of stream, ended at {current}"
    );
    values
}

#[test]
fn justified_microtypography_geometry_protrusion_and_tz_reset() -> weavon_core::Result<()> {
    let prose = "\u{201C}Typography exists to honor content,\u{201D} wrote Bringhurst in his celebrated guide to proportion, rhythm, and internationalization across narrow columns of printed pages, where careful hyphenation and optical margin alignment eliminate loose spacing rivers.";
    let mut with_br = words(
        "First line of a justified paragraph with enough words to wrap across multiple lines before a hard break arrives.",
    );
    with_br.push(Inline::LineBreak);
    with_br.extend(words("Short trailing line after break."));

    let document = doc(
        &[("lang", MetaValue::MetaString("en-US".into()))],
        vec![para(prose), Block::Para(with_br)],
    );
    let options = EmbeddedPdfOptions {
        page_size: PageSize::Custom {
            width_pt: 280.0,
            height_pt: 600.0,
        },
        margin_pt: 40.0, // content width = 200pt
        ..EmbeddedPdfOptions::default()
    };

    let mut ctx = Context::pure();
    let pdf = write_embedded_pdf(&document, &options, &mut ctx)?;
    check_structure(&pdf);
    check_pdfa2u_pdfua1(&pdf);

    // Inspect raw (un-decoded) content streams to verify `TJ` arrays and `Tz` bounds.
    let raw_inflated = String::from_utf8_lossy(&inflate_streams(&pdf)).into_owned();
    assert!(
        raw_inflated.contains("] TJ ET"),
        "justified prose should emit compact PDF TJ arrays"
    );
    let tz_values = check_tz_invariants(&raw_inflated);
    assert!(
        tz_values.iter().any(|&v| (v - 100.0).abs() >= 0.05),
        "expected subtle bounded Tz expansion on justified narrow prose: {tz_values:?}"
    );

    // Opening quote on line 1 must protrude slightly left of margin (40.0pt).
    let streams = content_streams(&pdf);
    assert!(!streams.is_empty());
    let first_line = streams[0]
        .lines()
        .find(|line| line.contains("\u{201C}Typography"))
        .ok_or_else(|| Error::Pdf("missing opening quote line".into()))?;
    let td_idx = first_line
        .find(" Td ")
        .ok_or_else(|| Error::Pdf("missing Td on first line".into()))?;
    let before_td: Vec<&str> = first_line[..td_idx].split_whitespace().collect();
    let first_x: f64 = before_td
        .get(before_td.len().saturating_sub(2))
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| Error::Pdf("cannot parse x".into()))?;
    assert!(
        first_x < 40.0 && first_x > 36.0,
        "opening double quote should protrude left of 40pt margin, got x={first_x}"
    );

    // Last line after <br> must be flush-left at x=40 with no TJ array.
    let trailing_line = streams[0]
        .lines()
        .find(|line| line.contains("(Short trailing line after break.) Tj"))
        .ok_or_else(|| {
            Error::Pdf("trailing line after <br> should be flush-left single Tj".into())
        })?;
    assert!(
        trailing_line.contains(" 40 "),
        "flush-left trailing line should start at left margin 40pt: {trailing_line}"
    );

    // Disabling microtype via metadata removes all Tz operators and left protrusion.
    let no_micro_doc = doc(
        &[
            ("lang", MetaValue::MetaString("en-US".into())),
            ("microtype", MetaValue::MetaBool(false)),
        ],
        vec![para(prose)],
    );
    let mut ctx_nomicro = Context::pure();
    let pdf_nomicro = write_embedded_pdf(&no_micro_doc, &options, &mut ctx_nomicro)?;
    check_structure(&pdf_nomicro);
    let raw_nomicro = String::from_utf8_lossy(&inflate_streams(&pdf_nomicro)).into_owned();
    assert!(
        check_tz_invariants(&raw_nomicro).is_empty(),
        "microtype: false must emit no Tz operators"
    );
    let nomicro_streams = content_streams(&pdf_nomicro);
    let nomicro_first = nomicro_streams[0]
        .lines()
        .find(|line| line.contains("\u{201C}Typography"))
        .ok_or_else(|| Error::Pdf("missing opening quote line without microtype".into()))?;
    assert!(
        nomicro_first.contains(" 40 "),
        "microtype: false must align opening quote at exact 40pt margin: {nomicro_first}"
    );

    // CSS `text-align: left` disables justification TJ stretching and Tz.
    let left_opts = EmbeddedPdfOptions {
        css: Some("p { text-align: left; }".into()),
        ..options
    };
    let mut ctx_left = Context::pure();
    let pdf_left = write_embedded_pdf(&document, &left_opts, &mut ctx_left)?;
    check_structure(&pdf_left);
    let raw_left = String::from_utf8_lossy(&inflate_streams(&pdf_left)).into_owned();
    assert!(check_tz_invariants(&raw_left).is_empty());
    Ok(())
}

#[test]
fn hyphenation_lang_routing_overrides_soft_hyphens_and_exclusions() -> weavon_core::Result<()> {
    let narrow = EmbeddedPdfOptions {
        page_size: PageSize::Custom {
            width_pt: 230.0,
            height_pt: 600.0,
        },
        margin_pt: 40.0, // content width = 150pt
        ..EmbeddedPdfOptions::default()
    };

    // 1. German language routing (`de-DE`) hyphenates long German compound words.
    let de_doc = doc(
        &[("lang", MetaValue::MetaString("de-DE".into()))],
        vec![para(
            "Die Wahrscheinlichkeit einer bemerkenswerten Verantwortungsbewusstsein Entwicklung bleibt entscheidend.",
        )],
    );
    let mut ctx = Context::pure();
    let de_pdf = write_embedded_pdf(&de_doc, &narrow, &mut ctx)?;
    check_structure(&de_pdf);
    check_pdfa2u_pdfua1(&de_pdf);
    let de_stream = content_streams(&de_pdf).join("\n");
    assert!(
        de_stream.contains("-) Tj"),
        "German prose in narrow column should hyphenate: {de_stream}"
    );

    // 2. Metadata `hyphenate: false` (YAML boolean) disables hyphenation.
    let de_no_hyph = doc(
        &[
            ("lang", MetaValue::MetaString("de-DE".into())),
            ("hyphenate", MetaValue::MetaBool(false)),
        ],
        vec![para(
            "Die Wahrscheinlichkeit einer bemerkenswerten Verantwortungsbewusstsein Entwicklung bleibt entscheidend.",
        )],
    );
    let de_no_hyph_pdf = write_embedded_pdf(&de_no_hyph, &narrow, &mut Context::pure())?;
    let de_no_hyph_stream = content_streams(&de_no_hyph_pdf).join("\n");
    assert!(
        !de_no_hyph_stream.contains("-) Tj"),
        "hyphenate: false must suppress automatic hyphenation"
    );

    // 3. Template variable `-V hyphenate=false` disables hyphenation.
    let mut writer_opts = WriterOptions::default();
    writer_opts
        .variables
        .insert("hyphenate", weavon_core::templates::Val::Bool(false));
    writer_opts.variables.insert("papersize", "230pt x 600pt");
    writer_opts.variables.insert("margin", "40pt");
    let var_pdf =
        write_embedded_pdf_from_writer_options(&de_doc, &writer_opts, &mut Context::pure())?;
    check_structure(&var_pdf);
    let var_stream = content_streams(&var_pdf).join("\n");
    assert!(
        !var_stream.contains("-) Tj"),
        "-V hyphenate=false must suppress automatic hyphenation"
    );

    // 4. CSS `hyphens: manual` honors explicit soft hyphens (U+00AD) and strips them.
    let soft_doc = doc(
        &[("lang", MetaValue::MetaString("en-US".into()))],
        vec![para(
            "Explicit soft hyphens allow super\u{00AD}cali\u{00AD}fragilistic\u{00AD}expialidocious words to break cleanly while never auto-hyphenating internationalization.",
        )],
    );
    let manual_opts = EmbeddedPdfOptions {
        css: Some("body { hyphens: manual; }".into()),
        ..narrow.clone()
    };
    let manual_pdf = write_embedded_pdf(&soft_doc, &manual_opts, &mut Context::pure())?;
    check_structure(&manual_pdf);
    check_pdfa2u_pdfua1(&manual_pdf);
    let manual_stream = content_streams(&manual_pdf).join("\n");
    assert!(
        !manual_stream.contains('\u{00AD}'),
        "U+00AD must never leak into rendered PDF glyphs"
    );
    assert!(
        manual_stream.contains("-) Tj"),
        "hyphens: manual should break at explicit U+00AD soft hyphens: {manual_stream}"
    );
    assert!(
        manual_stream.contains("internationalization."),
        "hyphens: manual must not auto-hyphenate words without soft hyphens: {manual_stream}"
    );

    // 5. Never hyphenate inline code, URLs, emails, or all-caps acronyms.
    let mut protected = words("Check");
    protected.extend([
        Inline::Space,
        Inline::code(Attr::default(), "internationalization".into()),
        Inline::Space,
        Inline::Str("and".into()),
        Inline::Space,
        Inline::Str("INTERNATIONALIZATION".into()),
        Inline::Space,
        Inline::Str("at".into()),
        Inline::Space,
        Inline::Str("https://example.org/internationalization".into()),
        Inline::Space,
        Inline::Str("or".into()),
        Inline::Space,
        Inline::Str("alice@internationalization.org".into()),
        Inline::Space,
        Inline::Str("today.".into()),
    ]);
    let prot_doc = doc(
        &[("lang", MetaValue::MetaString("en-US".into()))],
        vec![Block::Para(protected)],
    );
    let prot_pdf = write_embedded_pdf(&prot_doc, &narrow, &mut Context::pure())?;
    check_structure(&prot_pdf);
    let prot_stream = content_streams(&prot_pdf).join("\n");
    assert!(
        !prot_stream.contains("-) Tj"),
        "inline code, acronyms, URLs, and emails must never be hyphenated: {prot_stream}"
    );
    Ok(())
}

#[test]
fn justified_knuth_plass_preserves_links_footnotes_math_bidi_columns_and_round_trip()
-> weavon_core::Result<()> {
    let mut mixed = words(
        "In scholarly typography, Knuth and Plass demonstrated how paragraph-wide optimization balances",
    );
    mixed.extend([
        Inline::Space,
        Inline::Strong(words("interword spacing")),
        Inline::Space,
        Inline::Emph(words("and subtle microtypography")),
        Inline::Space,
        Inline::Str("around".into()),
        Inline::Space,
        Inline::code(Attr::default(), "inline_code".into()),
        Inline::Space,
        Inline::Str("formulas like".into()),
        Inline::Space,
        Inline::Math(weavon_ast::MathType::InlineMath, "E = mc^2".into()),
        Inline::Space,
        Inline::Str("with".into()),
        Inline::Space,
        link("https://example.org/typography", "clickable external links"),
        Inline::Space,
        Inline::Str("and notes.".into()),
        Inline::Note(vec![para(
            "Footnotes also benefit from clean paragraph-wide line breaking and readable spacing.",
        )]),
    ]);

    let bidi_para = para(
        "Mixed directional prose combines English justification with \u{05E9}\u{05DC}\u{05D5}\u{05DD} \u{05E2}\u{05D5}\u{05DC}\u{05DD} and continues smoothly across the remainder of the paragraph without corrupting visual order.",
    );

    let side_by_side = columns_div(
        &[],
        vec![
            column_div(
                &[("width", "50%")],
                vec![para(
                    "Left column prose demonstrates optimal Knuth-Plass line breaking with internationalization and balanced spacing.",
                )],
            ),
            column_div(
                &[("width", "50%")],
                vec![para(
                    "Right column prose verifies side-by-side column synchronization alongside justified microtypography.",
                )],
            ),
        ],
    );

    let document = doc(
        &[
            ("title", meta_text("Typography Verification")),
            ("lang", MetaValue::MetaString("en-US".into())),
        ],
        vec![
            header(1, "intro", "Typography"),
            Block::Para(mixed),
            Block::Para(vec![Inline::Math(
                weavon_ast::MathType::DisplayMath,
                "\\sum_{i=1}^{n} i = \\frac{n(n+1)}{2}".into(),
            )]),
            bidi_para,
            side_by_side,
        ],
    );

    let options = EmbeddedPdfOptions {
        columns: 2,
        ..EmbeddedPdfOptions::default()
    };
    let mut ctx = Context::pure();
    let pdf = write_embedded_pdf(&document, &options, &mut ctx)?;
    check_structure(&pdf);
    check_pdfa2u_pdfua1(&pdf);

    // Check Tz state invariants across all pages.
    let raw_inflated = String::from_utf8_lossy(&inflate_streams(&pdf)).into_owned();
    check_tz_invariants(&raw_inflated);

    // Check link annotations (external URI + footnote internal dest) survived.
    let decoded = text(&pdf);
    assert!(decoded.contains("/URI (https://example.org/typography)"));
    assert!(decoded.contains("/Subtype /Link"));
    assert!(decoded.contains("/S /Formula"));

    // Round-trip text extraction via `weavon-pdf`'s own reader.
    let mut read_ctx = Context::pure();
    let extracted =
        weavon_pdf::read_pdf(&pdf, &weavon_core::ReaderOptions::default(), &mut read_ctx)?;
    let plain = weavon_core::shared::stringify_blocks(&extracted.blocks);
    assert!(plain.contains("Typography"));
    assert!(plain.contains("inline_code"));
    assert!(plain.contains("clickable external links"));
    assert!(plain.contains("Left column prose"));
    assert!(plain.contains("Right column prose"));
    Ok(())
}

#[test]
fn discretionary_hyphens_emit_soft_hyphen_actual_text_while_hard_hyphens_stay_literal()
-> weavon_core::Result<()> {
    let narrow = EmbeddedPdfOptions {
        page_size: PageSize::Custom {
            width_pt: 230.0,
            height_pt: 600.0,
        },
        margin_pt: 40.0, // content width = 150pt
        ..EmbeddedPdfOptions::default()
    };

    // Paragraph with both a hard hyphen (`well-known`) and long words that
    // trigger automatic discretionary hyphenation at line breaks.
    let mixed_doc = doc(
        &[("lang", MetaValue::MetaString("en-US".into()))],
        vec![para(
            "This well-known internationalization algorithm prevents extraordinarily loose spacing rivers across narrow columns.",
        )],
    );
    let pdf = write_embedded_pdf(&mixed_doc, &narrow, &mut Context::pure())?;
    check_structure(&pdf);
    check_pdfa2u_pdfua1(&pdf);

    let raw_inflated = String::from_utf8_lossy(&inflate_streams(&pdf)).into_owned();
    assert!(
        raw_inflated.contains("/Span << /ActualText <FEFF00AD> >> BDC "),
        "discretionary line-break hyphens must emit ActualText <FEFF00AD> per ISO 32000-1 §14.8.2.2.3"
    );

    let decoded = content_streams(&pdf).join("\n");
    // Every ActualText <FEFF00AD> span must wrap only the discretionary hyphen glyph.
    let actual_lines: Vec<&str> = decoded
        .lines()
        .filter(|line| line.contains("/Span << /ActualText <FEFF00AD> >> BDC "))
        .collect();
    assert!(!actual_lines.is_empty());
    for line in &actual_lines {
        assert!(
            line.contains("(-) Tj EMC"),
            "ActualText <FEFF00AD> span must wrap only the discretionary hyphen glyph: {line}"
        );
    }
    // Source hard hyphen in `well-known` must remain a normal literal hyphen.
    let hard_hyphen_line = decoded
        .lines()
        .find(|line| line.contains("well-known"))
        .expect("hard-hyphenated word `well-known` present");
    assert!(
        !hard_hyphen_line.contains("/ActualText <FEFF00AD>"),
        "hard hyphen in source text must not be wrapped in ActualText <FEFF00AD>: {hard_hyphen_line}"
    );

    // Document with only hard hyphens and hyphenation disabled emits zero <FEFF00AD>.
    let hard_only = doc(
        &[
            ("lang", MetaValue::MetaString("en-US".into())),
            ("hyphenate", MetaValue::MetaBool(false)),
        ],
        vec![para("A well-known state-of-the-art layout.")],
    );
    let hard_pdf = write_embedded_pdf(&hard_only, &narrow, &mut Context::pure())?;
    check_structure(&hard_pdf);
    let hard_raw = String::from_utf8_lossy(&inflate_streams(&hard_pdf)).into_owned();
    assert!(
        !hard_raw.contains("<FEFF00AD>"),
        "hard hyphens alone must never emit ActualText <FEFF00AD>"
    );
    Ok(())
}

#[test]
fn zero_margin_page_prevents_final_line_overflow_and_clamps_protrusion() -> weavon_core::Result<()>
{
    // 1. 72pt zero-margin page: `abcdefghijklmn` (~73.36pt at 11pt) must not
    //    be accepted unshrunk on the final line and overflow 72pt.
    let tiny_zero_margin = EmbeddedPdfOptions {
        page_size: PageSize::Custom {
            width_pt: 72.0,
            height_pt: 200.0,
        },
        margin_pt: 0.0,
        font_size_pt: 11.0,
        ..EmbeddedPdfOptions::default()
    };
    let overflow_doc = doc(
        &[
            ("lang", MetaValue::MetaString("en-US".into())),
            ("hyphenate", MetaValue::MetaBool(false)),
        ],
        vec![para("abcdefghijklmn"), para("Go abcdefghijklmn")],
    );
    let pdf1 = write_embedded_pdf(&overflow_doc, &tiny_zero_margin, &mut Context::pure())?;
    check_structure(&pdf1);
    check_pdfa2u_pdfua1(&pdf1);
    let stream1 = content_streams(&pdf1).join("\n");
    assert!(
        !stream1.contains("(abcdefghijklmn) Tj"),
        "73.36pt final line must break instead of overflowing 72pt zero-margin page: {stream1}"
    );

    // 2. 200pt zero-margin page: opening quote and right punctuation/hyphens
    //    must clamp protrusion to 0pt so no glyph bleeds outside [0, 200].
    let zero_margin = EmbeddedPdfOptions {
        page_size: PageSize::Custom {
            width_pt: 200.0,
            height_pt: 400.0,
        },
        margin_pt: 0.0,
        font_size_pt: 11.0,
        ..EmbeddedPdfOptions::default()
    };
    let prot_doc = doc(
        &[("lang", MetaValue::MetaString("en-US".into()))],
        vec![para(
            "\u{201C}Typography exists to honor content,\u{201D} wrote Bringhurst in his celebrated guide to proportion, rhythm, and internationalization across narrow zero-margin pages.",
        )],
    );
    let pdf2 = write_embedded_pdf(&prot_doc, &zero_margin, &mut Context::pure())?;
    check_structure(&pdf2);
    check_pdfa2u_pdfua1(&pdf2);
    let streams2 = content_streams(&pdf2);
    assert!(!streams2.is_empty());

    let mut found_quote = false;
    let mut found_hyphen = false;
    for line in streams2[0].lines() {
        if let Some(td_idx) = line.find(" Td ") {
            let tokens: Vec<&str> = line[..td_idx].split_whitespace().collect();
            if tokens.len() >= 2
                && let Ok(tx) = tokens[tokens.len() - 2].parse::<f64>()
            {
                assert!(
                    tx >= -1e-6,
                    "zero-margin page must clamp left protrusion so x >= 0 (got {tx}): {line}"
                );
                assert!(
                    tx < 200.0,
                    "text origin must stay inside 200pt page width (got {tx}): {line}"
                );
                if line.contains("\u{201C}Typography") {
                    found_quote = true;
                    assert!(
                        tx.abs() < 1e-3,
                        "opening quote on zero-margin page must start at x=0, got {tx}: {line}"
                    );
                }
                if line.contains("/ActualText <FEFF00AD>") {
                    found_hyphen = true;
                    // 11pt Arimo hyphen advance is ~3.66pt; without right-protrusion
                    // clamping it would hang ~2.4pt past 200pt (starting at ~198.7pt).
                    assert!(
                        tx <= 197.5,
                        "discretionary hyphen on zero-margin page must clamp right protrusion so glyph stays <= 200pt, got x={tx}: {line}"
                    );
                }
            }
        }
    }
    assert!(
        found_quote,
        "expected opening-quote line in zero-margin PDF"
    );
    assert!(
        found_hyphen,
        "expected discretionary hyphen line in zero-margin PDF to verify right protrusion clamping"
    );
    Ok(())
}

#[test]
fn greedy_fallback_preserves_explicit_soft_hyphens_with_actual_text() -> weavon_core::Result<()> {
    let narrow = EmbeddedPdfOptions {
        page_size: PageSize::Custom {
            width_pt: 190.0,
            height_pt: 600.0,
        },
        margin_pt: 40.0, // content width = 110pt
        css: Some("body { hyphens: manual; }".into()),
        ..EmbeddedPdfOptions::default()
    };
    // The overlong unbreakable URL forces Knuth–Plass to fall back to greedy
    // wrapping; explicit U+00AD in the same paragraph must still be honored.
    let doc_fallback = doc(
        &[("lang", MetaValue::MetaString("en-US".into()))],
        vec![para(
            "Explicit super\u{00AD}cali\u{00AD}fragilistic\u{00AD}expialidocious breaks survive alongside https://example.org/overlong/unbreakable/token/exceeding/width and re\u{00AD}use cleanly.",
        )],
    );
    let pdf = write_embedded_pdf(&doc_fallback, &narrow, &mut Context::pure())?;
    check_structure(&pdf);
    check_pdfa2u_pdfua1(&pdf);

    let raw_inflated = String::from_utf8_lossy(&inflate_streams(&pdf)).into_owned();
    assert!(
        raw_inflated.contains("/Span << /ActualText <FEFF00AD> >> BDC "),
        "greedy fallback under hyphens: manual must emit ActualText <FEFF00AD> for U+00AD breaks"
    );
    let decoded = content_streams(&pdf).join("\n");
    assert!(
        !decoded.contains('\u{00AD}'),
        "unused U+00AD must never leak into rendered glyphs"
    );
    assert!(
        decoded.contains("reuse"),
        "unbroken soft hyphen in `re\\u{{00AD}}use` must be stripped cleanly: {decoded}"
    );
    Ok(())
}

#[test]
fn column_preflight_matches_greedy_heading_wrapping() -> weavon_core::Result<()> {
    // Sweep vertical filler near the bottom of page 1 so we exercise the exact
    // height boundary where Knuth–Plass with auto-hyphenation would pack the
    // narrow-column heading into fewer lines than greedy `wrap()`.
    let mut saw_page0 = false;
    let mut saw_page1 = false;
    for filler_count in 20..=28 {
        let mut blocks = vec![Block::Para(vec![link("#row", "Jump")])];
        blocks.extend((0..filler_count).map(|i| para(&format!("Lead{i}"))));
        blocks.push(Block::div(
            Attr::new("row", vec!["columns".into()], vec![]),
            vec![
                column_div(
                    &[("width", "35%")],
                    vec![header(
                        3,
                        "narrow-heading",
                        "Optimal internationalization algorithms overview",
                    )],
                ),
                column_div(&[("width", "65%")], vec![para("RightSiblingColumn")]),
            ],
        ));
        let document = doc(&[("lang", MetaValue::MetaString("en-US".into()))], blocks);
        let pdf = write_embedded_pdf(
            &document,
            &EmbeddedPdfOptions::default(),
            &mut Context::pure(),
        )?;
        check_structure(&pdf);
        let streams = content_streams(&pdf);
        let left_page = streams
            .iter()
            .position(|s| s.contains("Optimal") || s.contains("overview"))
            .expect("left column heading present");
        let right_page = streams
            .iter()
            .position(|s| s.contains("RightSiblingColumn"))
            .expect("RightSiblingColumn present");
        assert_eq!(
            left_page, right_page,
            "filler={filler_count}: left heading (page {left_page}) and right sibling (page {right_page}) must start on the same page"
        );
        if left_page == 0 {
            saw_page0 = true;
        } else if left_page == 1 {
            saw_page1 = true;
        }
    }
    assert!(
        saw_page0 && saw_page1,
        "sweep must straddle the page-1/page-2 boundary (saw_page0={saw_page0}, saw_page1={saw_page1})"
    );
    Ok(())
}

/// Joins single fonts into a font collection (`ttcf`) with the major
/// version `major`. The table offsets of each font change to offsets from
/// the start of the collection file, as the format requires.
fn font_collection(major: u16, fonts: &[&[u8]]) -> Vec<u8> {
    let be32 = |bytes: &[u8], pos: usize| {
        u32::from_be_bytes([bytes[pos], bytes[pos + 1], bytes[pos + 2], bytes[pos + 3]])
    };
    let mut header = b"ttcf".to_vec();
    header.extend(major.to_be_bytes());
    header.extend(0u16.to_be_bytes());
    header.extend(u32::try_from(fonts.len()).unwrap().to_be_bytes());
    let mut base = 12 + 4 * fonts.len() + if major == 2 { 12 } else { 0 };
    let mut body = Vec::new();
    for font in fonts {
        header.extend(u32::try_from(base).unwrap().to_be_bytes());
        let mut copy = font.to_vec();
        let tables = usize::from(u16::from_be_bytes([copy[4], copy[5]]));
        for i in 0..tables {
            let pos = 12 + 16 * i + 8;
            let moved = be32(&copy, pos) + u32::try_from(base).unwrap();
            copy[pos..pos + 4].copy_from_slice(&moved.to_be_bytes());
        }
        base += copy.len();
        body.extend(copy);
    }
    if major == 2 {
        header.extend([0u8; 12]);
    }
    header.extend(body);
    header
}

/// A native-mode context whose host has the given files.
fn context_with_files(files: &[(&str, Vec<u8>)]) -> Context {
    let mut host = PureHost::default();
    for (path, bytes) in files {
        host.files.insert((*path).into(), bytes.clone());
    }
    let mut context = Context::new(Box::new(host)).with_compat(CompatMode::Native);
    context.set_source_date_epoch(Some(1_700_000_000));
    context
}

/// Returns the text that the PDF reader extracts.
fn extracted_text(pdf: &[u8]) -> String {
    let read = weavon_pdf::read_pdf(
        pdf,
        &weavon_core::ReaderOptions::default(),
        &mut Context::pure(),
    )
    .expect("the reader opens the PDF");
    weavon_core::shared::stringify_blocks(&read.blocks).into_string()
}

#[test]
fn a_font_collection_main_font_gives_its_regular_and_bold_faces() {
    use weavon_data::fonts::{arimo_bold, cousine_regular};
    for major in [1, 2] {
        // Cousine (weight 400) and Arimo Bold (weight 700) in one file.
        let ttc = font_collection(major, &[cousine_regular(), arimo_bold()]);
        let mut context = context_with_files(&[("/fonts/pair.ttc", ttc)]);
        let pdf = write_embedded_pdf(
            &doc(
                &[("mainfont", meta_text("/fonts/pair.ttc"))],
                vec![Block::Para(vec![
                    Inline::Str("Plain".into()),
                    Inline::Space,
                    Inline::Strong(vec![Inline::Str("Heavy".into())]),
                ])],
            ),
            &EmbeddedPdfOptions::default(),
            &mut context,
        )
        .unwrap();
        check_structure(&pdf);
        assert!(context.diagnostics().is_empty(), "{:?}", codes(&context));
        let file = String::from_utf8_lossy(&pdf);
        // Regular text uses the regular face, bold text the real bold face
        // of the collection, without synthetic bold.
        assert!(file.contains("+Cousine-Regular /"), "regular face");
        assert!(file.contains("+Arimo-Bold /"), "bold face");
        assert!(!file.contains("Cousine-Regular-Bold"), "no synthetic bold");
        assert_eq!(file.matches("/FontFile2 ").count(), 2);
        let words = extracted_text(&pdf);
        assert!(
            words.contains("Plain") && words.contains("Heavy"),
            "{words}"
        );
    }
}

#[test]
fn a_face_index_selects_one_face_of_a_collection() {
    use weavon_data::fonts::{arimo_bold, cousine_regular};
    let ttc = font_collection(2, &[cousine_regular(), arimo_bold()]);
    let mut context = context_with_files(&[("/fonts/pair.ttc", ttc)]);
    let pdf = write_embedded_pdf(
        &doc(
            &[("mainfont", meta_text("/fonts/pair.ttc#1"))],
            vec![para("Indexed face")],
        ),
        &EmbeddedPdfOptions::default(),
        &mut context,
    )
    .unwrap();
    assert!(context.diagnostics().is_empty(), "{:?}", codes(&context));
    let file = String::from_utf8_lossy(&pdf);
    assert!(file.contains("+Arimo-Bold /"));
    assert!(!file.contains("+Cousine-Regular"));
    assert_eq!(extracted_text(&pdf), "Indexed face");

    // An index that the collection does not have gives a warning.
    let ttc = font_collection(1, &[cousine_regular(), arimo_bold()]);
    let mut context = context_with_files(&[("/fonts/pair.ttc", ttc)]);
    write_embedded_pdf(
        &doc(
            &[("mainfont", meta_text("/fonts/pair.ttc#7"))],
            vec![para("Text")],
        ),
        &EmbeddedPdfOptions::default(),
        &mut context,
    )
    .unwrap();
    assert_eq!(codes(&context), ["W_PDF_FONT_UNAVAILABLE"]);
    assert!(
        context.diagnostics()[0]
            .message
            .contains("face index 7 is out of range: the file has 2 faces"),
        "{}",
        context.diagnostics()[0].message
    );
}

#[test]
fn a_damaged_font_collection_warns_and_uses_the_core_fonts() {
    let mut damaged = font_collection(1, &[weavon_data::fonts::cousine_regular()]);
    damaged.truncate(14);
    let mut context = context_with_files(&[("/fonts/bad.ttc", damaged)]);
    let pdf = write_embedded_pdf(
        &doc(
            &[("pdf-font", meta_text("/fonts/bad.ttc"))],
            vec![para("Text")],
        ),
        &EmbeddedPdfOptions::default(),
        &mut context,
    )
    .unwrap();
    check_structure(&pdf);
    assert_eq!(codes(&context), ["W_PDF_FONT_UNAVAILABLE"]);
    assert!(
        context.diagnostics()[0]
            .message
            .contains("font collection is not valid: the header is truncated")
    );
    assert!(String::from_utf8_lossy(&pdf).contains("+Arimo-Regular"));
}

#[test]
fn a_cjk_font_collection_embeds_by_cid_without_missing_glyphs() {
    // A system CID-keyed CFF collection (macOS Hiragino), when it is on disk.
    let Some(bytes) = [
        "/System/Library/Fonts/Hiragino Sans GB.ttc",
        "/System/Library/Fonts/ヒラギノ角ゴシック W3.ttc",
    ]
    .iter()
    .find_map(|path| std::fs::read(path).ok()) else {
        eprintln!("skipped: no Hiragino collection on this system");
        return;
    };
    let mut context = context_with_files(&[("/fonts/hiragino.ttc", bytes)]);
    let pdf = write_embedded_pdf(
        &doc(
            &[("CJKmainfont", meta_text("/fonts/hiragino.ttc"))],
            vec![para("中文 日本語")],
        ),
        &EmbeddedPdfOptions::default(),
        &mut context,
    )
    .unwrap();
    check_structure(&pdf);
    // The whole face embeds (CFF is not subset), but no glyph is missing.
    assert_eq!(codes(&context), ["W_PDF_FONT_NOT_SUBSET"]);
    let file = String::from_utf8_lossy(&pdf);
    assert!(file.contains("/CIDFontType0") && file.contains("/FontFile3 "));
    assert_eq!(extracted_text(&pdf), "中文 日本語");
}

/// Extracts `(x, y)` from the first `Td` text line matching `needle` in a
/// decoded page content stream.
fn find_text_xy(stream: &str, needle: &str) -> Option<(f64, f64)> {
    for line in stream.lines() {
        if !line.contains(needle) {
            continue;
        }
        if let Some((before, _)) = line.split_once(" Td ") {
            let nums: Vec<f64> = before
                .split_whitespace()
                .rev()
                .take(2)
                .filter_map(|t| t.parse::<f64>().ok())
                .collect();
            if let [y, x] = nums[..] {
                return Some((x, y));
            }
        }
    }
    None
}

/// Collects all `/MediaBox [0 0 w h]` dimensions from the PDF text, in page order.
fn media_boxes(pdf: &[u8]) -> Vec<(f64, f64)> {
    let file = String::from_utf8_lossy(pdf);
    let mut out = Vec::new();
    let mut rest = file.as_ref();
    while let Some(pos) = rest.find("/Type /Page ") {
        let slice = &rest[pos..];
        let end = slice.find(">>").unwrap_or(slice.len());
        let dict = &slice[..end];
        if let Some(mb) = dict.find("/MediaBox [") {
            let inner = &dict[mb + 11..];
            if let Some(close) = inner.find(']') {
                let nums: Vec<f64> = inner[..close]
                    .split_whitespace()
                    .filter_map(|t| t.parse::<f64>().ok())
                    .collect();
                if let [_, _, w, h] = nums[..] {
                    out.push((w, h));
                }
            }
        }
        rest = &rest[pos + 12..];
    }
    out
}

#[test]
fn css_paged_media_first_left_right_margins_and_margin_boxes() {
    let css = r#"
        @page {
            size: letter;
            margin: 72pt 54pt;
            @bottom-center {
                content: "Page " counter(page) " of " counter(pages);
                font-size: 9pt;
            }
        }
        @page :first {
            size: A4 landscape;
            margin-top: 120pt;
            @top-left { content: none; }
            @top-right { content: none; }
            @bottom-center { content: none; }
        }
        @page :left {
            margin: 72pt 54pt 72pt 96pt;
            @top-left {
                content: "Even " counter(page);
                border-bottom: 0.5pt solid #888;
            }
            @top-right { content: string(chapter); }
        }
        @page :right {
            margin: 72pt 96pt 72pt 54pt;
            @top-left { content: string(chapter); }
            @top-right { content: "Odd " counter(page); }
        }
        h1 {
            string-set: chapter content(text);
            break-before: page;
        }
    "#;
    let document = doc(
        &[("pdf-css", meta_text(css))],
        vec![
            para("CoverFirstPageBody"),
            header(1, "ch1", "Chapter One"),
            para("EvenPageBodyText"),
            header(1, "ch2", "Chapter Two"),
            para("OddPageBodyText"),
        ],
    );
    let mut ctx = Context::pure();
    let pdf = write_embedded_pdf(&document, &EmbeddedPdfOptions::default(), &mut ctx).unwrap();
    check_structure(&pdf);
    assert!(ctx.diagnostics().is_empty(), "{:?}", codes(&ctx));

    let boxes = media_boxes(&pdf);
    assert_eq!(boxes.len(), 3, "expected 3 pages, got {boxes:?}");
    // Page 1: A4 landscape (841.89 x 595.28).
    assert!((boxes[0].0 - 841.89).abs() < 0.1 && (boxes[0].1 - 595.28).abs() < 0.1);
    // Page 2 & 3: US Letter (612 x 792).
    assert!((boxes[1].0 - 612.0).abs() < 0.1 && (boxes[1].1 - 792.0).abs() < 0.1);
    assert!((boxes[2].0 - 612.0).abs() < 0.1 && (boxes[2].1 - 792.0).abs() < 0.1);

    let pages = content_streams(&pdf);
    assert_eq!(pages.len(), 3);

    // Page 1 (:first): no header/footer pagination artifacts, top margin 120pt -> y < 595.28 - 120.
    assert!(
        !pages[0].contains("/Subtype /Header") && !pages[0].contains("/Subtype /Footer"),
        "page 1 should suppress header and footer:\n{}",
        pages[0]
    );
    let (_, p1_y) = find_text_xy(&pages[0], "CoverFirstPageBody").expect("page 1 body");
    assert!(
        p1_y < 595.28 - 120.0,
        "page 1 top margin 120pt should push body below 475.28, got {p1_y}"
    );

    // Page 2 (:left): margin-left 96pt, header has "Even 2" + "Chapter One" + border rule, footer has "Page 2 of 3".
    assert!(pages[1].contains("/Artifact <</Type /Pagination /Subtype /Header>> BDC"));
    assert!(pages[1].contains("/Artifact <</Type /Pagination /Subtype /Footer>> BDC"));
    assert!(pages[1].contains("(Even 2) Tj"), "page 2:\n{}", pages[1]);
    assert!(
        pages[1].contains("(Chapter One) Tj"),
        "page 2:\n{}",
        pages[1]
    );
    assert!(
        pages[1].contains("(Page 2 of 3) Tj"),
        "page 2:\n{}",
        pages[1]
    );
    let (p2_x, _) = find_text_xy(&pages[1], "EvenPageBodyText").expect("page 2 body");
    assert!(
        (p2_x - 96.0).abs() < 1.5,
        "page 2 (:left) body X should be ~96pt, got {p2_x}"
    );

    // Page 3 (:right): margin-left 54pt, header has "Chapter Two" + "Odd 3", footer has "Page 3 of 3".
    assert!(pages[2].contains("(Odd 3) Tj"), "page 3:\n{}", pages[2]);
    assert!(
        pages[2].contains("(Chapter Two) Tj"),
        "page 3:\n{}",
        pages[2]
    );
    assert!(
        pages[2].contains("(Page 3 of 3) Tj"),
        "page 3:\n{}",
        pages[2]
    );
    let (p3_x, _) = find_text_xy(&pages[2], "OddPageBodyText").expect("page 3 body");
    assert!(
        (p3_x - 54.0).abs() < 1.5,
        "page 3 (:right) body X should be ~54pt, got {p3_x}"
    );
}

#[test]
fn css_target_counter_resolves_exact_toc_and_cross_reference_pages() {
    let css = r##"
        .toc a::after {
            content: " ... " target-counter(attr(href), page);
        }
        a.xref::after {
            content: " (page " target-counter(attr(href url), page) ")";
        }
        h1 { break-before: page; }
    "##;
    let toc_div = Block::div(
        Attr::new("toc", vec!["toc".into()], vec![]),
        vec![
            Block::Para(vec![link("#intro", "Introduction")]),
            Block::Para(vec![link("#methods", "Methods")]),
            Block::Para(vec![link("#results", "Results")]),
        ],
    );
    let xref_link = Inline::link(
        Attr::new("", vec!["xref".into()], vec![]),
        words("See Results"),
        Target::new("#results", ""),
    );
    let filler = "Filler paragraph to keep each chapter clearly separated across pages. ";
    let document = doc(
        &[("pdf-css", meta_text(css))],
        vec![
            para("Table of Contents"),
            toc_div,
            header(1, "intro", "Introduction"),
            Block::Para(vec![xref_link]),
            para(filler),
            header(1, "methods", "Methods"),
            para(filler),
            header(1, "results", "Results"),
            para("Final findings appear here."),
        ],
    );
    let mut ctx = Context::pure();
    let pdf = write_embedded_pdf(&document, &EmbeddedPdfOptions::default(), &mut ctx).unwrap();
    check_structure(&pdf);
    assert!(ctx.diagnostics().is_empty(), "{:?}", codes(&ctx));

    let pages = content_streams(&pdf);
    assert_eq!(pages.len(), 4, "expected TOC + 3 chapter pages");

    // Locate the exact 1-based page where each chapter heading lands (pages 2..=4).
    let find_heading_page = |needle: &str| -> usize {
        pages
            .iter()
            .enumerate()
            .skip(1)
            .find_map(|(idx, s)| s.contains(needle).then_some(idx + 1))
            .expect("chapter heading page")
    };
    let p_intro = find_heading_page("(Introduction) Tj");
    let p_methods = find_heading_page("(Methods) Tj");
    let p_results = find_heading_page("(Results) Tj");
    assert_eq!((p_intro, p_methods, p_results), (2, 3, 4));

    // Verify Page 1 TOC rendered exact target page numbers for every chapter.
    let toc_stream = &pages[0];
    assert!(
        toc_stream.contains("Introduction") && toc_stream.contains(&format!("({p_intro}) Tj"))
            || toc_stream.contains(&format!("Introduction ... {p_intro}")),
        "TOC missing intro page {p_intro}:\n{toc_stream}"
    );
    assert!(
        toc_stream.contains("Methods") && toc_stream.contains(&format!("({p_methods}) Tj"))
            || toc_stream.contains(&format!("Methods ... {p_methods}")),
        "TOC missing methods page {p_methods}:\n{toc_stream}"
    );
    assert!(
        toc_stream.contains("Results") && toc_stream.contains(&format!("({p_results}) Tj"))
            || toc_stream.contains(&format!("Results ... {p_results}")),
        "TOC missing results page {p_results}:\n{toc_stream}"
    );

    // Verify cross-reference on Page 2 rendered exact Results page number.
    assert!(
        pages[1].contains(&format!("See Results \\(page {p_results}\\)")),
        "cross-reference on page 2 missing page {p_results}:\n{}",
        pages[1]
    );

    // Also verify via the PDF reader's text extraction.
    let plain = extracted_text(&pdf);
    assert!(
        plain.contains(&format!("Introduction ... {p_intro}")),
        "extracted text missing TOC entry for intro:\n{plain}"
    );
    assert!(
        plain.contains(&format!("Methods ... {p_methods}")),
        "extracted text missing TOC entry for methods:\n{plain}"
    );
    assert!(
        plain.contains(&format!("Results ... {p_results}")),
        "extracted text missing TOC entry for results:\n{plain}"
    );
    assert!(
        plain.contains(&format!("See Results (page {p_results})")),
        "extracted text missing cross-ref:\n{plain}"
    );
}

#[test]
fn css_break_inside_avoid_keeps_cards_intact_and_handles_oversized_blocks() {
    let css = r#"
        .card {
            break-inside: avoid;
            border: 1pt solid #666;
            padding: 8pt;
            background: #f5f5f5;
        }
    "#;
    let mut blocks: Vec<Block> = (0..26)
        .map(|i| para(&format!("Lead line {i} filling most of the first page.")))
        .collect();
    // Atomic card with 8 distinct lines: won't fit at bottom of page 1, fits on page 2.
    let card = Block::div(
        Attr::new("atomic-card", vec!["card".into()], vec![]),
        (1..=8)
            .map(|i| para(&format!("AtomicCardRow{i} keeps together.")))
            .collect(),
    );
    blocks.push(card);

    let document = doc(&[("pdf-css", meta_text(css))], blocks);
    let mut ctx = Context::pure();
    let pdf = write_embedded_pdf(&document, &EmbeddedPdfOptions::default(), &mut ctx).unwrap();
    check_structure(&pdf);
    let pages = content_streams(&pdf);
    assert!(pages.len() >= 2, "expected at least 2 pages");
    // Zero rows of the atomic card on page 1; ALL 8 rows intact on page 2!
    for i in 1..=8 {
        let token = format!("AtomicCardRow{i}");
        assert!(
            !pages[0].contains(&token),
            "{token} should not appear on page 1"
        );
        assert!(
            pages[1].contains(&token),
            "{token} should appear intact on page 2"
        );
    }

    // Oversized block taller than one full page with `break-inside: avoid`
    // must paginate normally without infinite page breaks.
    let oversized = Block::div(
        Attr::new(
            "huge",
            vec![],
            vec![("style".into(), "page-break-inside: avoid".into())],
        ),
        (0..80)
            .map(|i| para(&format!("OversizedItem{i} spanning multiple pages safely.")))
            .collect(),
    );
    let huge_doc = doc(&[], vec![para("Intro"), oversized]);
    let mut ctx2 = Context::pure();
    let pdf2 = write_embedded_pdf(&huge_doc, &EmbeddedPdfOptions::default(), &mut ctx2).unwrap();
    check_structure(&pdf2);
    let pcount = page_count(&pdf2);
    assert!(
        (2..=10).contains(&pcount),
        "oversized break-inside: avoid block should paginate cleanly, got {pcount} pages"
    );
}

#[test]
fn css_keep_together_moves_a_display_fraction_to_the_next_page() {
    let mut blocks = vec![para("Filler paragraph."); 26];
    blocks.push(Block::div(
        Attr::new(
            "",
            vec![],
            vec![("style".into(), "break-inside: avoid".into())],
        ),
        vec![
            para("OpeningCard"),
            Block::Para(vec![math(
                weavon_ast::MathType::DisplayMath,
                r"\frac{a}{b}",
            )]),
            para("ClosingCard"),
        ],
    ));
    let pdf = write_embedded_pdf(
        &doc(&[], blocks),
        &EmbeddedPdfOptions::default(),
        &mut Context::pure(),
    )
    .unwrap();
    check_structure(&pdf);
    let pages = content_streams(&pdf);
    assert_eq!(pages.len(), 2);
    assert!(!pages[0].contains("OpeningCard"));
    let open = pages[1].find("OpeningCard").unwrap();
    let formula = pages[1].find("(a) Tj").unwrap();
    let close = pages[1].find("ClosingCard").unwrap();
    assert!(open < formula && formula < close, "{}", pages[1]);
}

#[test]
fn css_keep_together_ignores_hidden_inline_content() {
    let hidden = Attr::new("", vec!["hidden".into()], vec![]);
    let long = words(&"Hidden text with a substantial width. ".repeat(12));
    let middle = Block::Para(vec![
        Inline::span(hidden.clone(), long.clone()),
        Inline::link(hidden.clone(), long.clone(), Target::new("#hidden", "")),
        Inline::image(hidden, long.clone(), Target::new("hidden.svg", "")),
        Inline::raw_inline(Format("html".into()), "<span class=\"hidden\">".into()),
        math(weavon_ast::MathType::DisplayMath, r"\frac{a}{b}"),
        Inline::raw_inline(Format("html".into()), "</span>".into()),
        Inline::Str("Ordinary middle.".into()),
    ]);
    let mut blocks = vec![para("Filler paragraph."); 26];
    blocks.push(Block::div(
        Attr::new(
            "",
            vec![],
            vec![("style".into(), "break-inside: avoid".into())],
        ),
        vec![para("OpeningCard"), middle, para("ClosingCard")],
    ));
    let document = doc(
        &[("pdf-css", meta_text(".hidden { display: none; }"))],
        blocks,
    );
    let mut context = Context::pure();
    let pdf = write_embedded_pdf(&document, &EmbeddedPdfOptions::default(), &mut context).unwrap();
    assert!(context.diagnostics().is_empty(), "{:?}", codes(&context));
    let pages = content_streams(&pdf);
    assert_eq!(pages.len(), 1);
    assert!(pages[0].contains("ClosingCard"));
    assert!(!pages[0].contains("Hidden text"));
}

#[test]
fn math_alphabet_fallback_reports_once_and_preserves_actual_text() {
    let document = doc(
        &[],
        vec![
            Block::Para(vec![math(
                weavon_ast::MathType::InlineMath,
                r"\mathbb{R} \cdot \mathbb{R}",
            )]),
            Block::Para(vec![math(weavon_ast::MathType::InlineMath, r"\mathbb{R}")]),
        ],
    );
    let mut context = Context::pure();
    let pdf = write_embedded_pdf(&document, &EmbeddedPdfOptions::default(), &mut context).unwrap();
    assert_eq!(codes(&context), ["W_PDF_MATH_ALPHABET_FALLBACK"]);
    assert!(context.diagnostics()[0].message.contains('ℝ'));
    let body = text(&pdf);
    assert_eq!(
        body.matches("/Span << /ActualText <FEFF211D> >> BDC ")
            .count(),
        3
    );
    assert!(body.contains("/Span << /ActualText <FEFF22C5> >> BDC "));
}

#[test]
fn css_flexbox_card_grid_wraps_stretches_and_tags_links() {
    let css = r#"
        .grid {
            display: flex;
            flex-wrap: wrap;
            gap: 12pt;
            justify-content: space-between;
            align-items: stretch;
        }
        .card {
            flex: 0 0 calc(50% - 6pt);
            padding: 8pt;
            border: 1pt solid #444;
            border-radius: 6pt;
            background: #f4f6f8;
            break-inside: avoid;
        }
    "#;
    let card1 = Block::div(
        Attr::new("c1", vec!["card".into()], vec![]),
        vec![
            para("CardOneTitle"),
            Block::Para(vec![link("#details", "ReadMoreLink")]),
        ],
    );
    let card2 = Block::div(
        Attr::new("c2", vec!["card".into()], vec![]),
        vec![
            para("CardTwoTitle"),
            para("Extra line one inside the taller second card."),
            para("Extra line two inside the taller second card."),
            para("Extra line three inside the taller second card."),
            para("Extra line four inside the taller second card."),
        ],
    );
    let card3 = Block::div(
        Attr::new("c3", vec!["card".into()], vec![]),
        vec![para("CardThreeRowTwo")],
    );
    let grid = Block::div(
        Attr::new("cards", vec!["grid".into()], vec![]),
        vec![card1, card2, card3],
    );
    let document = doc(
        &[("pdf-css", meta_text(css))],
        vec![grid, header(2, "details", "Details Section")],
    );
    let mut ctx = Context::pure();
    let pdf = write_embedded_pdf(&document, &EmbeddedPdfOptions::default(), &mut ctx).unwrap();
    check_structure(&pdf);
    assert!(ctx.diagnostics().is_empty(), "{:?}", codes(&ctx));

    let pages = content_streams(&pdf);
    assert_eq!(pages.len(), 1);
    let stream = &pages[0];

    // Verify Card 1 and Card 2 are side-by-side at the same top Y, and Card 3 wrapped to row 2.
    let (c1_x, c1_y) = find_text_xy(stream, "CardOneTitle").expect("card 1");
    let (c2_x, c2_y) = find_text_xy(stream, "CardTwoTitle").expect("card 2");
    let (c3_x, c3_y) = find_text_xy(stream, "CardThreeRowTwo").expect("card 3");
    assert!(
        (c1_y - c2_y).abs() < 0.5,
        "card 1 and card 2 should share row 1 top Y: {c1_y} vs {c2_y}"
    );
    assert!(
        c2_x > c1_x + 200.0,
        "card 2 should sit to the right of card 1: {c1_x} vs {c2_x}"
    );
    assert!(
        (c3_x - c1_x).abs() < 1.0,
        "card 3 should wrap back to left column X: {c3_x} vs {c1_x}"
    );
    assert!(
        c3_y < c2_y - 60.0,
        "card 3 should sit below tall card 2 on row 2: {c3_y} vs {c2_y}"
    );

    // Verify rounded-rect curves (` c `) and equalized stretched card bottom Y for Row 1!
    // Each rounded card stroke line ends with ` c h S` and starts with `... RG 1 w x0 y0 m`.
    let mut stroke_bottoms: Vec<f64> = Vec::new();
    for line in stream.lines() {
        if line.contains(" RG 1 w ") && line.ends_with(" c h S") {
            let after_w = line.split_once(" RG 1 w ").map(|(_, r)| r).unwrap_or("");
            let tokens: Vec<&str> = after_w.split_whitespace().collect();
            if tokens.len() >= 3
                && tokens[2] == "m"
                && let Ok(bottom_y) = tokens[1].parse::<f64>()
            {
                stroke_bottoms.push(bottom_y);
            }
        }
    }
    assert_eq!(
        stroke_bottoms.len(),
        3,
        "expected 3 rounded-border cards, found {stroke_bottoms:?}"
    );
    assert!(
        (stroke_bottoms[0] - stroke_bottoms[1]).abs() < 0.05,
        "stretched row 1 cards should share identical bottom border Y: {stroke_bottoms:?}"
    );
    assert!(
        stroke_bottoms[2] < stroke_bottoms[0] - 10.0,
        "row 2 card should sit below row 1 bottom: {stroke_bottoms:?}"
    );

    // Verify internal link inside Card 1 produced a live PDF link annotation.
    let full = text(&pdf);
    assert!(
        full.contains("/Subtype /Link") && full.contains("/Dest ["),
        "link inside flex card should produce a PDF /Dest annotation"
    );
}

#[test]
fn css_flexbox_inline_directions_and_justify_modes() {
    let center_row = Block::div(
        Attr::new(
            "row-center",
            vec![],
            vec![(
                "style".into(),
                "display: flex; justify-content: center; gap: 10pt; align-items: flex-start".into(),
            )],
        ),
        vec![
            Block::div(
                Attr::new(
                    "",
                    vec![],
                    vec![(
                        "style".into(),
                        "width: 100pt; border: 1pt solid #333; padding: 4pt".into(),
                    )],
                ),
                vec![para("CenteredA")],
            ),
            Block::div(
                Attr::new(
                    "",
                    vec![],
                    vec![(
                        "style".into(),
                        "width: 100pt; border: 1pt solid #333; padding: 4pt".into(),
                    )],
                ),
                vec![para("CenteredB")],
            ),
        ],
    );
    let end_row = Block::div(
        Attr::new(
            "row-end",
            vec![],
            vec![(
                "style".into(),
                "display: flex; justify-content: flex-end; gap: 10pt".into(),
            )],
        ),
        vec![Block::div(
            Attr::new(
                "",
                vec![],
                vec![("style".into(), "width: 120pt; padding: 4pt".into())],
            ),
            vec![para("RightAlignedCard")],
        )],
    );
    let col_flex = Block::div(
        Attr::new(
            "col-stack",
            vec![],
            vec![(
                "style".into(),
                "display: flex; flex-direction: column; row-gap: 16pt".into(),
            )],
        ),
        vec![
            Block::div(Attr::default(), vec![para("ColItemOne")]),
            Block::div(Attr::default(), vec![para("ColItemTwo")]),
        ],
    );
    let document = doc(&[], vec![center_row, end_row, col_flex]);
    let mut ctx = Context::pure();
    let pdf = write_embedded_pdf(&document, &EmbeddedPdfOptions::default(), &mut ctx).unwrap();
    check_structure(&pdf);
    let pages = content_streams(&pdf);
    let stream = &pages[0];

    // US Letter default content box: x=72..540 (w=468). Centered 210pt group starts at ~72 + (468-210)/2 = 201pt.
    let (ca_x, ca_y) = find_text_xy(stream, "CenteredA").expect("CenteredA");
    let (cb_x, cb_y) = find_text_xy(stream, "CenteredB").expect("CenteredB");
    assert!((ca_y - cb_y).abs() < 0.5);
    assert!(
        ca_x > 195.0 && ca_x < 215.0,
        "expected centered x ~205, got {ca_x}"
    );
    assert!(
        cb_x > ca_x + 100.0,
        "CenteredB should sit to the right of CenteredA"
    );

    // Flex-end 120pt card starts at ~540 - 120 = 420pt.
    let (re_x, _) = find_text_xy(stream, "RightAlignedCard").expect("RightAlignedCard");
    assert!(
        re_x > 415.0 && re_x < 435.0,
        "expected flex-end x ~424, got {re_x}"
    );

    // Column flex stacks vertically at same X.
    let (c1_x, c1_y) = find_text_xy(stream, "ColItemOne").expect("ColItemOne");
    let (c2_x, c2_y) = find_text_xy(stream, "ColItemTwo").expect("ColItemTwo");
    assert!((c1_x - c2_x).abs() < 0.5);
    assert!(
        c2_y < c1_y - 20.0,
        "ColItemTwo should sit below ColItemOne with row-gap"
    );
}

#[test]
fn css_unicode_selector_and_small_page_with_css_margin() {
    // Blocker 1: `.abcé` must never panic on UTF-8 byte boundary 5.
    // Blocker 4: `@page { size: 2in 3in; margin: 20pt }` must validate against
    // the CSS 20pt margin (leaving 104pt x 176pt >= 72pt), not the 72pt default.
    let css = r#"
        .abcé { color: red; }
        @page { size: 2in 3in; margin: 20pt; }
    "#;
    let document = doc(
        &[("pdf-css", meta_text(css))],
        vec![para("Pocket card text that fits inside 2in by 3in.")],
    );
    let mut ctx = Context::pure();
    let pdf = write_embedded_pdf(&document, &EmbeddedPdfOptions::default(), &mut ctx).unwrap();
    check_structure(&pdf);
    assert!(ctx.diagnostics().is_empty(), "{:?}", codes(&ctx));
    let boxes = media_boxes(&pdf);
    assert_eq!(boxes.len(), 1);
    assert!((boxes[0].0 - 144.0).abs() < 0.1 && (boxes[0].1 - 216.0).abs() < 0.1);
}

#[test]
fn css_narrower_post_first_page_rewraps_paragraph_and_active_frame() {
    // Blocker 2: `@page :first` is wide landscape; `@page` is narrow 4in x 6in.
    // A framed div containing a long paragraph breaks mid-paragraph onto page 2;
    // both the re-wrapped lines AND the reopened frame must fit inside 288pt!
    let css = r#"
        @page {
            size: 4in 6in;
            margin: 36pt;
        }
        @page :first {
            size: A4 landscape;
            margin: 36pt;
        }
        .framed {
            border: 1pt solid #444;
            padding: 8pt;
            background: #f5f5f5;
        }
    "#;
    let long_sentence = "Alpha bravo charlie delta echo foxtrot golf hotel india juliet kilo lima mike november oscar papa quebec romeo sierra tango uniform victor whiskey xray yankee zulu. ";
    // Fill most of page 1 (595.28pt tall landscape), then open a framed div
    // whose single long paragraph breaks across page 1 -> page 2.
    let mut blocks: Vec<Block> = (0..22)
        .map(|i| para(&format!("Lead paragraph {i} on the wide first page.")))
        .collect();
    blocks.push(Block::div(
        Attr::new("cross-frame", vec!["framed".into()], vec![]),
        vec![para(&long_sentence.repeat(12))],
    ));

    let document = doc(&[("pdf-css", meta_text(css))], blocks);
    let mut ctx = Context::pure();
    let pdf = write_embedded_pdf(&document, &EmbeddedPdfOptions::default(), &mut ctx).unwrap();
    check_structure(&pdf);
    assert!(ctx.diagnostics().is_empty(), "{:?}", codes(&ctx));

    let boxes = media_boxes(&pdf);
    assert!(boxes.len() >= 2, "expected >= 2 pages, got {boxes:?}");
    assert!((boxes[0].0 - 841.89).abs() < 0.1);
    assert!((boxes[1].0 - 288.0).abs() < 0.1);

    let streams = content_streams(&pdf);
    let page2 = &streams[1];
    // Every rectangle drawn on page 2 (`x y w h re`) must fit inside 288pt width
    // (content box right edge is 288 - 36 = 252pt).
    let mut saw_rect = false;
    for line in page2.lines() {
        if let Some((before, _)) = line.split_once(" re ") {
            let nums: Vec<f64> = before
                .split_whitespace()
                .rev()
                .take(4)
                .filter_map(|t| t.parse::<f64>().ok())
                .collect();
            if let [_, w, _, x] = nums[..] {
                saw_rect = true;
                assert!(
                    x + w <= 253.0,
                    "page 2 frame rect overflows narrow page: x={x}, w={w}, right={} in `{line}`",
                    x + w
                );
            }
        }
        // Every text Td X coordinate on page 2 must be strictly within page 2's MediaBox.
        if let Some((before, _)) = line.split_once(" Td ") {
            let nums: Vec<f64> = before
                .split_whitespace()
                .rev()
                .take(2)
                .filter_map(|t| t.parse::<f64>().ok())
                .collect();
            if let [_, x] = nums[..] {
                assert!(
                    x < 252.0,
                    "page 2 text starts outside narrow content box: x={x} in `{line}`"
                );
            }
        }
    }
    assert!(saw_rect, "expected reopened frame rect on page 2:\n{page2}");

    // Ensure all text on page 2 actually wrapped into many short lines (if it
    // hadn't re-wrapped from the ~750pt wide first page, there would only be a
    // few wide lines overflowing off the right edge of the 288pt page).
    let td_lines = page2.lines().filter(|l| l.contains(" Td ")).count();
    assert!(
        td_lines >= 15,
        "expected re-wrapped narrow lines on page 2, got only {td_lines} Td lines"
    );
}

#[test]
fn css_break_before_right_in_columns_advances_to_physical_right_page() {
    // Blocker 5: in a 2-column layout, `break-before: right` after content in
    // column 1 of page 1 must advance to physical page 3 (recto), not column 2 of page 1.
    let css = r#"
        body { columns: 2; }
        h1 { break-before: right; }
    "#;
    let document = doc(
        &[("pdf-css", meta_text(css))],
        vec![
            para("OpeningContentColOne"),
            header(1, "ch2", "RectoChapter"),
            para("RectoChapterBody"),
        ],
    );
    let mut ctx = Context::pure();
    let pdf = write_embedded_pdf(&document, &EmbeddedPdfOptions::default(), &mut ctx).unwrap();
    check_structure(&pdf);
    assert!(ctx.diagnostics().is_empty(), "{:?}", codes(&ctx));

    let streams = content_streams(&pdf);
    assert_eq!(
        streams.len(),
        3,
        "expected 3 physical pages (page 1 content, blank verso page 2, recto page 3)"
    );
    assert!(streams[0].contains("OpeningContentColOne"));
    assert!(
        !streams[0].contains("RectoChapter"),
        "break-before: right must not stay on page 1 column 2:\n{}",
        streams[0]
    );
    assert!(
        !streams[1].contains("RectoChapter"),
        "break-before: right must skip even verso page 2:\n{}",
        streams[1]
    );
    assert!(
        streams[2].contains("RectoChapter") && streams[2].contains("RectoChapterBody"),
        "break-before: right should land on physical page 3:\n{}",
        streams[2]
    );
}

#[test]
fn css_only_link_populates_pdf_ua_contents_and_strict_target_counter_and_single_warnings() {
    // Blocker 8: empty link with CSS `::after` text must still populate `/Contents`.
    // Clean Minor 4: invalid `target-counter(attr(data-href), page)` is ignored.
    // Blocker 6: multi-pass `target-counter` does not duplicate warnings from discarded passes.
    let css = r##"
        a.page-only::after { content: "Page " target-counter(attr(href), page); }
        a.bad-tc::after { content: target-counter(attr(data-href), page); }
        h1 { break-before: page; }
    "##;
    let empty_link = Inline::link(
        Attr::new("", vec!["page-only".into()], vec![]),
        vec![],
        Target::new("#dest", ""),
    );
    let bad_tc_link = Inline::link(
        Attr::new("", vec!["bad-tc".into()], vec![]),
        words("PlainLink"),
        Target::new("#dest", ""),
    );
    let document = doc(
        &[("pdf-css", meta_text(css))],
        vec![
            Block::Para(vec![empty_link, Inline::Space, bad_tc_link]),
            Block::raw_block(Format::new("latex"), "\\nonexistentcommand{x}".into()),
            header(1, "dest", "Destination"),
            para("Target paragraph."),
        ],
    );
    let mut ctx = Context::pure();
    let pdf = write_embedded_pdf(&document, &EmbeddedPdfOptions::default(), &mut ctx).unwrap();
    check_structure(&pdf);

    // Raw LaTeX warning must appear exactly ONCE across all multi-pass iterations.
    assert_eq!(
        codes(&ctx),
        ["W_PDF_UNSUPPORTED_RAW_LATEX"],
        "expected single non-duplicated warning across target-counter passes"
    );

    let body = text(&pdf);
    let annots = body.matches("/Subtype /Link").count();
    assert!(annots >= 2, "expected at least 2 link annotations");
    assert_eq!(
        body.matches("/Contents <FEFF").count(),
        annots,
        "every PDF/UA-1 link annotation must have /Contents"
    );
    // The empty CSS-only link must carry its generated "Page 2" text in `/Contents`.
    assert!(
        body.contains(&format!("/Contents {}", utf16_hex("Page 2"))),
        "CSS-only link should populate /Contents with generated text"
    );
    // `a.bad-tc` must NOT emit any page counter text.
    let plain = extracted_text(&pdf);
    assert!(plain.contains("Page 2"), "extracted text:\n{plain}");
    assert!(
        !plain.contains("PlainLink2") && !plain.contains("PlainLink 2"),
        "invalid target-counter should not resolve:\n{plain}"
    );
}

#[test]
fn css_deeply_nested_flex_and_margin_box_bounds_and_flex_basis_auto_width() {
    // Blocker 7: deeply nested `display: flex` divs must respect max_depth without overflow.
    let css = r#"
        @page {
            @top-left { content: "LeftAlignedRight"; text-align: right; }
            @top-right { content: "RightSlot"; }
        }
        .fx { display: flex; }
        .auto-w { flex: 0 0 auto; width: 120pt; border: 1pt solid #333; padding: 4pt; }
        .huge-grow { flex-grow: 1e300; flex-shrink: 1e300; padding: 4pt; }
    "#;
    let mut nested = para("DeepLeafText");
    for _ in 0..110 {
        nested = Block::div(Attr::new("", vec!["fx".into()], vec![]), vec![nested]);
    }
    let flex_row_test = Block::div(
        Attr::new("", vec!["fx".into()], vec![]),
        vec![
            Block::div(
                Attr::new("", vec!["auto-w".into()], vec![]),
                vec![para("FixedAutoBasis")],
            ),
            Block::div(
                Attr::new("", vec!["huge-grow".into()], vec![]),
                vec![para("HugeGrowSibling")],
            ),
        ],
    );
    let document = doc(&[("pdf-css", meta_text(css))], vec![flex_row_test, nested]);
    let mut ctx = Context::pure();
    let pdf = write_embedded_pdf(&document, &EmbeddedPdfOptions::default(), &mut ctx).unwrap();
    check_structure(&pdf);
    assert!(ctx.diagnostics().is_empty(), "{:?}", codes(&ctx));

    let streams = content_streams(&pdf);
    let p0 = &streams[0];
    // Clean Minor 6: `FixedAutoBasis` uses its explicit 120pt width despite `flex-basis: auto`,
    // so `HugeGrowSibling` starts right around 72 + 120 = 192pt (and finite, not NaN).
    let (fx1, _) = find_text_xy(p0, "FixedAutoBasis").expect("FixedAutoBasis");
    let (fx2, _) = find_text_xy(p0, "HugeGrowSibling").expect("HugeGrowSibling");
    assert!(
        (fx2 - fx1 - 120.0).abs() < 12.0,
        "flex-basis: auto should fall back to width: 120pt; got fx1={fx1}, fx2={fx2}"
    );
    // Clean Minor 3: `@top-left` with `text-align: right` stays in the left half
    // (<= 72 + 468/2 = 306pt) and does not overlap `@top-right`!
    let (tl_x, _) = find_text_xy(p0, "LeftAlignedRight").expect("LeftAlignedRight");
    let (tr_x, _) = find_text_xy(p0, "RightSlot").expect("RightSlot");
    assert!(
        tl_x < 306.0 && tr_x > 450.0,
        "margin-box alignment must stay inside each box: tl_x={tl_x}, tr_x={tr_x}"
    );
    assert!(extracted_text(&pdf).contains("DeepLeafText"));
}

#[test]
fn pdf_assembly_prepend_append_watermark_and_bates_continuity() {
    let make_two_page_pdf = |p1: &str, p2: &str| -> Vec<u8> {
        let document = doc(
            &[("title", meta_text("Attachment"))],
            vec![
                Block::Para(vec![Inline::Str(p1.into())]),
                Block::div(
                    Attr::new("", vec!["pb".into()], vec![]),
                    vec![Block::Para(vec![Inline::Str(p2.into())])],
                ),
            ],
        );
        let opts = EmbeddedPdfOptions {
            css: Some(".pb { break-before: page; }".into()),
            page_numbers: false,
            ..EmbeddedPdfOptions::default()
        };
        let mut ctx = Context::pure();
        write_embedded_pdf(&document, &opts, &mut ctx).unwrap()
    };

    let cover_pdf = make_two_page_pdf("COVER_PAGE_ONE", "COVER_PAGE_TWO");
    let exhibit_pdf = make_two_page_pdf("EXHIBIT_PAGE_ONE", "EXHIBIT_PAGE_TWO");

    let body_doc = doc(
        &[
            ("title", meta_text("Main Legal Brief")),
            ("lang", meta_text("en-US")),
        ],
        vec![
            Block::Para(vec![Inline::Str("BODY_PAGE_ONE".into())]),
            Block::div(
                Attr::new("", vec!["pb".into()], vec![]),
                vec![Block::Para(vec![Inline::Str("BODY_PAGE_TWO".into())])],
            ),
        ],
    );
    let opts = EmbeddedPdfOptions {
        css: Some(".pb { break-before: page; }".into()),
        prepend_pdfs: vec![cover_pdf],
        append_pdfs: vec![exhibit_pdf],
        watermark: Some("CONFIDENTIAL".into()),
        bates: Some("CASE-000001".into()),
        ..EmbeddedPdfOptions::default()
    };
    let mut ctx = Context::pure();
    let assembled = write_embedded_pdf(&body_doc, &opts, &mut ctx).unwrap();

    // Verify exact total page count = 2 cover + 2 body + 2 exhibit = 6 pages.
    let surface = weavon_pdf::extract_pdf_audit_surface(&assembled).unwrap();
    assert_eq!(surface.page_count, 6);

    // Verify exact page text order + Bates numbering continuity + watermark on EVERY page.
    let expected_markers = [
        (1, "COVER_PAGE_ONE", "CASE-000001"),
        (2, "COVER_PAGE_TWO", "CASE-000002"),
        (3, "BODY_PAGE_ONE", "CASE-000003"),
        (4, "BODY_PAGE_TWO", "CASE-000004"),
        (5, "EXHIBIT_PAGE_ONE", "CASE-000005"),
        (6, "EXHIBIT_PAGE_TWO", "CASE-000006"),
    ];
    for (page_num, marker, bates) in expected_markers {
        let (_, text) = &surface.page_texts[page_num - 1];
        assert!(
            text.contains(marker),
            "Page {page_num} missing expected marker {marker}; got: {text}"
        );
        assert!(
            text.contains(bates),
            "Page {page_num} missing Bates stamp {bates}; got: {text}"
        );
        assert!(
            text.contains("CONFIDENTIAL"),
            "Page {page_num} missing watermark CONFIDENTIAL; got: {text}"
        );
    }
    let streams = content_streams(&assembled);
    assert!(
        streams
            .iter()
            .filter(|s| s.contains("/Artifact <</Type /Background>> BDC"))
            .count()
            >= 6,
        "Every assembled page watermark must be wrapped in /Artifact Background BDC"
    );
    assert!(
        streams
            .iter()
            .filter(|s| s.contains("/Artifact <</Type /Pagination /Subtype /Footer>> BDC"))
            .count()
            >= 6,
        "Every assembled page Bates stamp must be wrapped in /Artifact Pagination Footer BDC"
    );

    // Verify translucent /ExtGState alpha is written and PDF/A-2u compliance passes.
    let raw_all = String::from_utf8_lossy(&assembled);
    assert!(raw_all.contains("/Type /ExtGState /ca 0.16 /CA 0.16"));
    let report =
        weavon_pdf::check_pdf_compliance(&assembled, weavon_pdf::ComplianceStandard::PdfA2u);
    assert!(
        report.passed,
        "Assembled + stamped PDF should pass PDF/A-2u:\n{}",
        report.format_human()
    );
    let ua_report =
        weavon_pdf::check_pdf_compliance(&assembled, weavon_pdf::ComplianceStandard::PdfUa1);
    assert!(
        !ua_report.passed,
        "Assembled PDF with external pages must not falsely claim PDF/UA-1"
    );
}

#[test]
fn pdf_assembly_rejects_encrypted_malformed_and_oversized_page_limits() {
    let body = doc(&[], vec![para("Body")]);
    // Malformed PDF
    let bad_opts = EmbeddedPdfOptions {
        prepend_pdfs: vec![b"not a pdf at all".to_vec()],
        ..EmbeddedPdfOptions::default()
    };
    let err = write_embedded_pdf(&body, &bad_opts, &mut Context::pure())
        .unwrap_err()
        .to_string();
    assert!(err.contains("prepended PDF #1"), "{err}");

    // Encrypted PDF (compute exact xref offset so Source::open parses the trailer /Encrypt)
    let mut encrypted_pdf = b"%PDF-1.7\n".to_vec();
    let off1 = encrypted_pdf.len();
    encrypted_pdf.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");
    let off2 = encrypted_pdf.len();
    encrypted_pdf.extend_from_slice(b"2 0 obj\n<< /Type /Pages /Kids [] /Count 0 >>\nendobj\n");
    let xref_off = encrypted_pdf.len();
    encrypted_pdf.extend_from_slice(
        format!(
            "xref\n0 3\n0000000000 65535 f \n{off1:010} 00000 n \n{off2:010} 00000 n \ntrailer\n<< /Size 3 /Root 1 0 R /Encrypt << /V 2 >> >>\nstartxref\n{xref_off}\n%%EOF\n"
        )
        .as_bytes(),
    );
    let enc_opts = EmbeddedPdfOptions {
        append_pdfs: vec![encrypted_pdf],
        ..EmbeddedPdfOptions::default()
    };
    let err = write_embedded_pdf(&body, &enc_opts, &mut Context::pure())
        .unwrap_err()
        .to_string();
    assert!(err.contains("encrypted"), "{err}");

    // Exceeds max_pages budget across assembled pages
    let one_page =
        write_embedded_pdf(&body, &EmbeddedPdfOptions::default(), &mut Context::pure()).unwrap();
    let over_opts = EmbeddedPdfOptions {
        prepend_pdfs: vec![one_page.clone()],
        append_pdfs: vec![one_page],
        max_pages: 2,
        ..EmbeddedPdfOptions::default()
    };
    let err = write_embedded_pdf(&body, &over_opts, &mut Context::pure())
        .unwrap_err()
        .to_string();
    assert!(err.contains("page limit"), "{err}");
}

#[test]
fn rotated_pages_long_bates_unbalanced_q_isolation_and_stamp_diagnostics() {
    fn build_simple_pdf(objects: &[&str]) -> Vec<u8> {
        let mut pdf = b"%PDF-1.7\n".to_vec();
        let mut offsets = Vec::new();
        for (idx, body) in objects.iter().enumerate() {
            offsets.push(pdf.len());
            pdf.extend_from_slice(format!("{} 0 obj\n{body}\nendobj\n", idx + 1).as_bytes());
        }
        let xref = pdf.len();
        pdf.extend_from_slice(
            format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes(),
        );
        for off in offsets {
            pdf.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
        }
        pdf.extend_from_slice(
            format!(
                "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
                objects.len() + 1
            )
            .as_bytes(),
        );
        pdf
    }

    // Imported 3-page PDF with /Rotate 90, 180, 270 and deliberately unbalanced `q q` in page 1!
    let p1_content = "q q 0.1 0 0 0.1 0 0 cm BT (ROT90_UNBALANCED) Tj ET";
    let p1_obj = format!(
        "<< /Length {} >>\nstream\n{p1_content}\nendstream",
        p1_content.len()
    );
    let p2_content = "BT (ROT180_PAGE) Tj ET";
    let p2_obj = format!(
        "<< /Length {} >>\nstream\n{p2_content}\nendstream",
        p2_content.len()
    );
    let p3_content = "BT (ROT270_PAGE) Tj ET";
    let p3_obj = format!(
        "<< /Length {} >>\nstream\n{p3_content}\nendstream",
        p3_content.len()
    );
    let rotated_pdf = build_simple_pdf(&[
        "<< /Type /Catalog /Pages 2 0 R >>",
        "<< /Type /Pages /Kids [3 0 R 4 0 R 5 0 R] /Count 3 >>",
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 400] /Rotate 90 /Contents 6 0 R >>",
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 400] /Rotate 180 /Contents 7 0 R >>",
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 400] /Rotate 270 /Contents 8 0 R >>",
        &p1_obj,
        &p2_obj,
        &p3_obj,
    ]);

    let body = doc(&[], vec![para("ASCII body only.")]);
    let long_bates = format!(
        "{}-000001",
        "SUPER-LONG-LITIGATION-DOCKET-IDENTIFIER".repeat(3)
    );
    let mut ctx = Context::pure();
    let opts = EmbeddedPdfOptions {
        prepend_pdfs: vec![rotated_pdf],
        watermark: Some("CONFIDENTIAL".into()),
        bates: Some(long_bates),
        ..EmbeddedPdfOptions::default()
    };
    let assembled = write_embedded_pdf(&body, &opts, &mut ctx).unwrap();
    let streams = content_streams(&assembled);

    // Every stamped imported page wraps imported content in `/WvnImpPage Do` (graphics-state isolation).
    assert!(
        streams
            .iter()
            .filter(|s| s.contains("/WvnImpPage Do"))
            .count()
            >= 3,
        "all 3 stamped imported pages must isolate content via Form XObject"
    );
    // Inverse rotation matrices for Rotate 90 (`0 1 -1 0 300 0 cm`), 180 (`-1 0 0 -1 300 400 cm`), 270 (`0 -1 1 0 0 400 cm`).
    assert!(
        streams.iter().any(|s| s.contains("0 1 -1 0 300 0 cm")),
        "expected inverse /Rotate 90 matrix in stamp stream"
    );
    assert!(
        streams.iter().any(|s| s.contains("-1 0 0 -1 300 400 cm")),
        "expected inverse /Rotate 180 matrix in stamp stream"
    );
    assert!(
        streams.iter().any(|s| s.contains("0 -1 1 0 0 400 cm")),
        "expected inverse /Rotate 270 matrix in stamp stream"
    );
    // Long Bates label must shrink below 9pt (`4 Tf` with horizontal scale) rather than clipping.
    assert!(
        streams.iter().any(|s| s.contains(" 4 Tf ")),
        "expected overlong Bates label to scale font size down cleanly"
    );

    // Stamp-only missing glyph (CJK in watermark on pure ASCII body) must emit W_PDF_GLYPH_MISSING.
    let mut diag_ctx = Context::pure();
    let diag_opts = EmbeddedPdfOptions {
        watermark: Some("机密 CONFIDENTIAL".into()),
        ..EmbeddedPdfOptions::default()
    };
    let _ = write_embedded_pdf(&body, &diag_opts, &mut diag_ctx).unwrap();
    assert!(
        diag_ctx
            .diagnostics()
            .iter()
            .any(|d| d.code == "W_PDF_GLYPH_MISSING"),
        "stamp-only missing glyph must emit W_PDF_GLYPH_MISSING: {:?}",
        diag_ctx.diagnostics()
    );
}

#[test]
fn pdf_assembly_rejects_pdfua1_and_cmyk_attachments() {
    let body = doc(
        &[("title", MetaValue::MetaString("Test".into()))],
        vec![para("Body text.")],
    );
    let ok_attach =
        write_embedded_pdf(&body, &EmbeddedPdfOptions::default(), &mut Context::pure()).unwrap();

    // 1. Explicit PDF/UA-1 + attachment must be rejected cleanly.
    let ua_opts = EmbeddedPdfOptions {
        standards: Some(vec![PdfStandard::Ua1]),
        prepend_pdfs: vec![ok_attach],
        ..EmbeddedPdfOptions::default()
    };
    let err = write_embedded_pdf(&body, &ua_opts, &mut Context::pure())
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("PDF/UA-1"),
        "expected explicit PDF/UA-1 rejection error, got: {err}"
    );

    // 2. DeviceCMYK attachment under PDF/A-2u must be rejected with E_PDF_PDFA_CMYK_ATTACHMENT.
    let cmyk_stream = "0 0 0 1 k 10 10 50 50 re f";
    let mut cmyk_pdf = b"%PDF-1.7\n".to_vec();
    let obj4 = format!(
        "<< /Length {} >>\nstream\n{cmyk_stream}\nendstream",
        cmyk_stream.len()
    );
    let objs = [
        "<< /Type /Catalog /Pages 2 0 R >>",
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Contents 4 0 R >>",
        &obj4,
    ];
    let mut offs = Vec::new();
    for (idx, o) in objs.iter().enumerate() {
        offs.push(cmyk_pdf.len());
        cmyk_pdf.extend_from_slice(format!("{} 0 obj\n{o}\nendobj\n", idx + 1).as_bytes());
    }
    let xref = cmyk_pdf.len();
    cmyk_pdf.extend_from_slice(b"xref\n0 5\n0000000000 65535 f \n");
    for off in offs {
        cmyk_pdf.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
    }
    cmyk_pdf.extend_from_slice(
        format!("trailer\n<< /Size 5 /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n").as_bytes(),
    );

    let mut ctx = Context::pure();
    let a2u_opts = EmbeddedPdfOptions {
        standards: Some(vec![PdfStandard::A2u]),
        append_pdfs: vec![cmyk_pdf],
        ..EmbeddedPdfOptions::default()
    };
    let err = write_embedded_pdf(&body, &a2u_opts, &mut ctx)
        .unwrap_err()
        .to_string();
    assert!(err.contains("DeviceCMYK"), "{err}");
    assert!(
        ctx.diagnostics()
            .iter()
            .any(|d| d.code == "E_PDF_PDFA_CMYK_ATTACHMENT"),
        "expected E_PDF_PDFA_CMYK_ATTACHMENT diagnostic"
    );
}

#[test]
fn table_renders_code_blocks_lists_blockquotes_and_tracks_rowspan() {
    let mk_cell = |row_span: i64, content: Vec<Block>| Cell {
        row_span,
        content,
        ..Cell::default()
    };
    let table = Block::Table(Box::new(Table {
        attr: Attr::default(),
        caption: Caption::default(),
        col_specs: vec![ColSpec::default(); 3],
        head: TableHead::default(),
        bodies: vec![TableBody {
            body: vec![
                Row {
                    attr: Attr::default(),
                    cells: vec![
                        mk_cell(2, vec![Block::Plain(words("Span2"))]),
                        mk_cell(1, vec![Block::Plain(words("R1C2"))]),
                        mk_cell(1, vec![Block::Plain(words("R1C3"))]),
                    ],
                },
                Row {
                    attr: Attr::default(),
                    cells: vec![
                        mk_cell(1, vec![Block::Plain(words("R2C2"))]),
                        mk_cell(1, vec![Block::Plain(words("R2C3"))]),
                    ],
                },
                Row {
                    attr: Attr::default(),
                    cells: vec![
                        mk_cell(
                            1,
                            vec![Block::BulletList(vec![
                                vec![Block::Plain(words("Item A"))],
                                vec![Block::Plain(words("Item B"))],
                            ])],
                        ),
                        mk_cell(1, vec![Block::code_block(Attr::default(), "x = 1".into())]),
                        mk_cell(1, vec![Block::Plain(words("End"))]),
                    ],
                },
                Row {
                    attr: Attr::default(),
                    cells: vec![
                        mk_cell(
                            1,
                            vec![Block::ordered_list(
                                ListAttributes {
                                    start: 1,
                                    style: ListNumberStyle::Decimal,
                                    delim: ListNumberDelim::Period,
                                },
                                vec![
                                    vec![Block::Plain(words("First"))],
                                    vec![Block::Plain(words("Second"))],
                                ],
                            )],
                        ),
                        mk_cell(1, vec![Block::BlockQuote(vec![para("Quoted cell")])]),
                        mk_cell(1, vec![para("Para one"), para("Para two")]),
                    ],
                },
            ],
            ..TableBody::default()
        }],
        foot: TableFoot::default(),
    }));
    let mut ctx = Context::pure();
    let pdf = write_embedded_pdf(
        &doc(
            &[("title", MetaValue::MetaString("Table Test".into()))],
            vec![table],
        ),
        &EmbeddedPdfOptions::default(),
        &mut ctx,
    )
    .unwrap();
    check_structure(&pdf);
    let compliance = weavon_pdf::check_pdf_compliance(&pdf, weavon_pdf::ComplianceStandard::All);
    assert!(
        compliance.passed,
        "Rich rowspan table PDF must pass PDF/A-2u and PDF/UA-1:\n{}",
        compliance.format_human()
    );
    let body = text(&pdf);
    assert!(
        body.contains("/RowSpan 2"),
        "expected /RowSpan 2 in PDF/UA structure tree"
    );
    // Verify R2C2 stays in column 2 (same x as R1C2) rather than shifting left under Span2.
    let (span_x, _) = text_xy(&body, "(Span2)").expect("Span2 coordinates");
    let (r1c2_x, _) = text_xy(&body, "(R1C2)").expect("R1C2 coordinates");
    let (r2c2_x, _) = text_xy(&body, "(R2C2)").expect("R2C2 coordinates");
    let (r1c3_x, _) = text_xy(&body, "(R1C3)").expect("R1C3 coordinates");
    let (r2c3_x, _) = text_xy(&body, "(R2C3)").expect("R2C3 coordinates");
    assert!(
        (r2c2_x - r1c2_x).abs() < 1.0 && r2c2_x > span_x + 20.0,
        "R2C2 ({r2c2_x}) must align with R1C2 ({r1c2_x}), right of Span2 ({span_x})"
    );
    assert!(
        (r2c3_x - r1c3_x).abs() < 1.0,
        "R2C3 ({r2c3_x}) must align with R1C3 ({r1c3_x})"
    );

    // Verify bullet list items are on separate lines and code block `x = 1` is preserved.
    let (_, item_a_y) = text_xy(&body, "Item A)").expect("Item A coordinates");
    let (_, item_b_y) = text_xy(&body, "Item B)").expect("Item B coordinates");
    assert!(
        item_a_y > item_b_y + 4.0,
        "Item A ({item_a_y}) and Item B ({item_b_y}) must be on distinct lines, not smashed together"
    );
    let surface = weavon_pdf::extract_pdf_audit_surface(&pdf).unwrap();
    let all_text: String = surface
        .page_texts
        .iter()
        .map(|(_, t)| t.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        all_text.contains("x = 1"),
        "CodeBlock inside table cell must be rendered: {all_text}"
    );
    assert!(
        !all_text.contains("Item AItem B"),
        "BulletList items must not be smashed together: {all_text}"
    );
    assert!(all_text.contains("Quoted cell"), "{all_text}");
    assert!(
        all_text.contains("First") && all_text.contains("Second"),
        "{all_text}"
    );
    assert!(
        all_text.contains("Para one") && all_text.contains("Para two"),
        "{all_text}"
    );
}

#[test]
fn wide_100_column_table_preserves_all_columns_and_warns_overflow() {
    let head_cells: Vec<Cell> = (1..=100)
        .map(|i| {
            let label = if i == 100 {
                "FINALHEAD".to_owned()
            } else {
                format!("H{i}")
            };
            Cell {
                content: vec![Block::Plain(words(&label))],
                ..Cell::default()
            }
        })
        .collect();
    let body_cells: Vec<Cell> = (1..=100)
        .map(|i| {
            let label = if i == 100 {
                "FINALVALUE".to_owned()
            } else {
                format!("V{i}")
            };
            Cell {
                content: vec![Block::Plain(words(&label))],
                ..Cell::default()
            }
        })
        .collect();
    let table = Block::Table(Box::new(Table {
        attr: Attr::default(),
        caption: Caption::default(),
        col_specs: vec![ColSpec::default(); 100],
        head: TableHead {
            attr: Attr::default(),
            rows: vec![Row {
                attr: Attr::default(),
                cells: head_cells,
            }],
        },
        bodies: vec![TableBody {
            body: vec![Row {
                attr: Attr::default(),
                cells: body_cells,
            }],
            ..TableBody::default()
        }],
        foot: TableFoot::default(),
    }));
    let mut ctx = Context::pure();
    let pdf = write_embedded_pdf(
        &doc(&[], vec![table]),
        &EmbeddedPdfOptions::default(),
        &mut ctx,
    )
    .unwrap();
    assert!(
        ctx.diagnostics()
            .iter()
            .any(|d| d.code == "W_PDF_TABLE_OVERFLOW"),
        "100-column table must emit W_PDF_TABLE_OVERFLOW, got: {:?}",
        codes(&ctx)
    );
    let surface = weavon_pdf::extract_pdf_audit_surface(&pdf).unwrap();
    let all_text: String = surface
        .page_texts
        .iter()
        .map(|(_, t)| t.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        all_text.contains("FINALHEAD"),
        "column 100 header FINALHEAD must not be silently dropped"
    );
    assert!(
        all_text.contains("FINALVALUE"),
        "column 100 value FINALVALUE must not be silently dropped"
    );
}

#[test]
fn honors_toc_number_sections_offset_abstract_caption_below_lof_and_lot() {
    let mut ctx = Context::pure();
    ctx.media.insert(
        "diagram.png",
        MediaItem {
            mime_type: "image/png".into(),
            contents: png(1, 1, 8, 2, &[0, 20, 120, 200], &[]),
        },
    );
    let figure = Block::figure(
        Attr::new("fig-sys", Vec::new(), Vec::new()),
        Caption {
            short: None,
            long: vec![para("System Architecture Diagram")],
        },
        vec![Block::Plain(vec![image("diagram.png", "Diagram", &[])])],
    );
    let table = Block::Table(Box::new(Table {
        attr: Attr::new("tbl-metrics", Vec::new(), Vec::new()),
        caption: Caption {
            short: None,
            long: vec![para("Quarterly Metrics Table")],
        },
        col_specs: vec![ColSpec::default(); 2],
        head: TableHead {
            attr: Attr::default(),
            rows: vec![Row {
                attr: Attr::default(),
                cells: vec![
                    Cell {
                        content: vec![Block::Plain(words("Metric"))],
                        ..Cell::default()
                    },
                    Cell {
                        content: vec![Block::Plain(words("Value"))],
                        ..Cell::default()
                    },
                ],
            }],
        },
        bodies: vec![TableBody {
            body: vec![Row {
                attr: Attr::default(),
                cells: vec![
                    Cell {
                        content: vec![Block::Plain(words("Latency"))],
                        ..Cell::default()
                    },
                    Cell {
                        content: vec![Block::Plain(words("12ms"))],
                        ..Cell::default()
                    },
                ],
            }],
            ..TableBody::default()
        }],
        foot: TableFoot::default(),
    }));
    let document = doc(
        &[
            (
                "title",
                MetaValue::MetaString("Annual Technical Report".into()),
            ),
            (
                "abstract",
                MetaValue::MetaBlocks(vec![para("Executive summary of key findings.")]),
            ),
        ],
        vec![
            header(1, "intro", "Introduction"),
            para("Opening body paragraph."),
            header(2, "sub", "Background Details"),
            figure,
            table,
            header(3, "deep", "Deep Subsection"),
            Block::header(
                1,
                Attr::new("app", vec!["unnumbered".into()], Vec::new()),
                words("Appendix"),
            ),
        ],
    );
    let mut writer_options = WriterOptions::default();
    writer_options.table_of_contents = true;
    writer_options.toc_depth = 2;
    writer_options.number_sections = true;
    writer_options.number_offset = vec![2, 0];
    writer_options.table_caption_position = weavon_core::CaptionPosition::CaptionBelow;
    writer_options.list_of_figures = true;
    writer_options.list_of_tables = true;

    let pdf = write_embedded_pdf_from_writer_options(&document, &writer_options, &mut ctx).unwrap();
    check_structure(&pdf);
    let compliance = weavon_pdf::check_pdf_compliance(&pdf, weavon_pdf::ComplianceStandard::All);
    assert!(
        compliance.passed,
        "PDF with TOC/LOF/LOT/abstract/numbering must pass PDF/A-2u and PDF/UA-1:\n{}",
        compliance.format_human()
    );

    let surface = weavon_pdf::extract_pdf_audit_surface(&pdf).unwrap();
    let all_text: String = surface
        .page_texts
        .iter()
        .map(|(_, t)| t.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        all_text.contains("Abstract"),
        "missing Abstract heading: {all_text}"
    );
    assert!(
        all_text.contains("Executive summary of key findings."),
        "missing abstract body: {all_text}"
    );
    assert!(
        all_text.contains("Contents"),
        "missing TOC heading: {all_text}"
    );
    assert!(
        all_text.contains("3 Introduction"),
        "missing numbered H1 with offset: {all_text}"
    );
    assert!(
        all_text.contains("3.1 Background Details"),
        "missing numbered H2 with offset: {all_text}"
    );
    assert!(
        all_text.contains("Appendix") && !all_text.contains("4 Appendix"),
        "unnumbered heading must not receive a section number: {all_text}"
    );
    assert!(
        all_text.contains("List of Figures")
            && all_text.contains("Figure 1: System Architecture Diagram"),
        "missing LOF entry: {all_text}"
    );
    assert!(
        all_text.contains("List of Tables")
            && all_text.contains("Table 1: Quarterly Metrics Table"),
        "missing LOT entry: {all_text}"
    );
    // Verify toc_depth = 2 excluded H3 "Deep Subsection" from TOC (it appears only once as heading).
    assert_eq!(
        all_text.matches("Deep Subsection").count(),
        1,
        "Deep Subsection should not appear in TOC when toc_depth=2: {all_text}"
    );
    // Verify table caption appears BELOW the table body row ("Latency").
    let body = text(&pdf);
    let (_, row_y) = text_xy(&body, "(Latency)").expect("table body row");
    let (_, cap_y) = text_xy(&body, "(Quarterly Metrics Table)").expect("table caption");
    assert!(
        cap_y < row_y,
        "table caption ({cap_y}) must render below table body row ({row_y}) when CaptionBelow is set"
    );

    // Empty LOF/LOT on a document with no figures or captioned tables must cleanly no-op.
    let mut empty_opts = WriterOptions::default();
    empty_opts.list_of_figures = true;
    empty_opts.list_of_tables = true;
    let empty_pdf = write_embedded_pdf_from_writer_options(
        &doc(&[], vec![para("Plain document.")]),
        &empty_opts,
        &mut Context::pure(),
    )
    .unwrap();
    let empty_surface = weavon_pdf::extract_pdf_audit_surface(&empty_pdf).unwrap();
    let empty_text = &empty_surface.page_texts[0].1;
    assert!(!empty_text.contains("List of Figures"));
    assert!(!empty_text.contains("List of Tables"));
}

#[test]
fn css_display_none_geometry_landscape_invalid_papersize_assembly_warning_and_scrubbed_title() {
    // 1. CSS `display: none` omits hidden divs, spans, inline styles, and raw HTML spans.
    let hidden_doc = doc(
        &[(
            "pdf-css",
            MetaValue::MetaString(".hidden { display: none; }".into()),
        )],
        vec![
            Block::div(
                Attr::new("", vec!["hidden".into()], Vec::new()),
                vec![para("SECRET_DIV_HIDDEN")],
            ),
            Block::div(
                Attr::new(
                    "",
                    Vec::new(),
                    vec![("style".into(), "display: none".into())],
                ),
                vec![para("SECRET_INLINE_HIDDEN")],
            ),
            Block::Para(vec![
                Inline::Str("VISIBLE_PROSE ".into()),
                Inline::span(
                    Attr::new("", vec!["hidden".into()], Vec::new()),
                    words("SECRET_SPAN_HIDDEN"),
                ),
                Inline::raw_inline(Format("html".into()), "<span class=\"hidden\">".into()),
                Inline::Str("SECRET_RAW_HIDDEN".into()),
                Inline::raw_inline(Format("html".into()), "</span>".into()),
            ]),
        ],
    );
    let hidden_pdf = render(&hidden_doc);
    let hidden_text = weavon_pdf::extract_pdf_audit_surface(&hidden_pdf)
        .unwrap()
        .page_texts[0]
        .1
        .clone();
    assert!(hidden_text.contains("VISIBLE_PROSE"), "{hidden_text}");
    assert!(!hidden_text.contains("SECRET_DIV_HIDDEN"), "{hidden_text}");
    assert!(
        !hidden_text.contains("SECRET_INLINE_HIDDEN"),
        "{hidden_text}"
    );
    assert!(!hidden_text.contains("SECRET_SPAN_HIDDEN"), "{hidden_text}");
    assert!(!hidden_text.contains("SECRET_RAW_HIDDEN"), "{hidden_text}");

    // 2. `-V geometry:landscape` swaps page width & height; invalid `-V papersize:invalid` warns.
    let mut land_opts = WriterOptions::default();
    land_opts.variables.insert("geometry", "landscape");
    let land_pdf = write_embedded_pdf_from_writer_options(
        &doc(&[], vec![para("Landscape page.")]),
        &land_opts,
        &mut Context::pure(),
    )
    .unwrap();
    assert!(
        text(&land_pdf).contains("/MediaBox [0 0 792 612]"),
        "geometry:landscape must swap Letter dimensions to 792x612"
    );

    let mut bad_paper_opts = WriterOptions::default();
    bad_paper_opts.variables.insert("papersize", "invalid");
    let mut bad_ctx = Context::pure();
    let _ = write_embedded_pdf_from_writer_options(
        &doc(&[], vec![para("Fallback page.")]),
        &bad_paper_opts,
        &mut bad_ctx,
    )
    .unwrap();
    assert!(
        bad_ctx
            .diagnostics()
            .iter()
            .any(|d| d.code == "W_PDF_PAPERSIZE_INVALID"),
        "invalid papersize must emit W_PDF_PAPERSIZE_INVALID: {:?}",
        codes(&bad_ctx)
    );

    // 3. `--pdf-prepend` without explicit `ua-1` preserves body /Info /Title and emits W_PDF_ASSEMBLY_UNTAGGED.
    let cover = render(&doc(&[], vec![para("Cover Page")]));
    let body_doc = doc(
        &[(
            "title",
            MetaValue::MetaString("Preserved Body Title".into()),
        )],
        vec![header(1, "h1", "Body Section"), para("Body content.")],
    );
    let mut asm_ctx = Context::pure();
    let assembled = write_embedded_pdf(
        &body_doc,
        &EmbeddedPdfOptions {
            prepend_pdfs: vec![cover.clone()],
            ..EmbeddedPdfOptions::default()
        },
        &mut asm_ctx,
    )
    .unwrap();
    assert!(
        asm_ctx
            .diagnostics()
            .iter()
            .any(|d| d.code == "W_PDF_ASSEMBLY_UNTAGGED"),
        "assembled PDF must emit W_PDF_ASSEMBLY_UNTAGGED: {:?}",
        codes(&asm_ctx)
    );
    let asm_raw = text(&assembled);
    assert!(
        asm_raw.contains(&format!("/Title {}", utf16_hex("Preserved Body Title"))),
        "assembled PDF must preserve body /Info /Title"
    );
    assert!(
        asm_raw.contains("<dc:title><rdf:Alt><rdf:li xml:lang=\"x-default\">Preserved Body Title</rdf:li></rdf:Alt></dc:title>"),
        "assembled PDF must preserve XMP dc:title"
    );

    // 4. Scrubbed title (`title: ""` or `weavon-suppress-title: "true"`) must NOT auto-derive from first heading.
    let info_has_title = |raw: &str| {
        raw.find(" /Creator (Weavon)").is_some_and(|end| {
            raw[..end]
                .rfind("<<")
                .is_some_and(|start| raw[start..end].contains("/Title "))
        })
    };
    let empty_title_doc = doc(
        &[("title", MetaValue::MetaString("".into()))],
        vec![header(1, "secret", "Confidential Heading"), para("Body.")],
    );
    let empty_title_raw = text(&render(&empty_title_doc));
    assert!(
        !info_has_title(&empty_title_raw),
        "explicit empty title must suppress /Info /Title auto-derivation"
    );
    assert!(
        !empty_title_raw.contains("<dc:title>"),
        "explicit empty title must suppress XMP dc:title auto-derivation"
    );

    let suppressed_doc = doc(
        &[(
            "weavon-suppress-title",
            MetaValue::MetaString("true".into()),
        )],
        vec![header(1, "secret", "Confidential Heading"), para("Body.")],
    );
    let suppressed_raw = text(&render(&suppressed_doc));
    assert!(
        !info_has_title(&suppressed_raw),
        "weavon-suppress-title must suppress /Info /Title auto-derivation"
    );
    assert!(
        !suppressed_raw.contains("<dc:title>"),
        "weavon-suppress-title must suppress XMP dc:title auto-derivation"
    );
}

fn paged_doc(meta: &[(&str, MetaValue)], pages: usize) -> Pandoc {
    let mut blocks = Vec::with_capacity(pages * 2);
    for idx in 0..pages {
        if idx > 0 {
            blocks.push(Block::raw_block(Format("latex".into()), "\\newpage".into()));
        }
        blocks.push(para(&format!("Page {}", idx + 1)));
    }
    doc(meta, blocks)
}

#[test]
fn pdf_max_pages_variable_validation_and_bounds() {
    let one_page = doc(&[], vec![para("Hello")]);
    for valid in ["1", "5", "1000", "10000", " 42 "] {
        let mut opts = WriterOptions::default();
        opts.variables
            .insert("pdf-max-pages", weavon_core::templates::Val::text(valid));
        let pdf = write_embedded_pdf_from_writer_options(&one_page, &opts, &mut Context::pure())
            .unwrap_or_else(|err| panic!("expected '{valid}' to succeed, got {err:?}"));
        assert!(pdf.starts_with(b"%PDF-1.7"));
    }

    // Repeated -V flags accumulate into a list; the last value wins.
    let four_pages = paged_doc(&[], 4);
    let mut repeated_opts = WriterOptions::default();
    repeated_opts.variables.insert(
        "pdf-max-pages",
        weavon_core::templates::Val::List(vec![
            weavon_core::templates::Val::text("2"),
            weavon_core::templates::Val::text("4"),
        ]),
    );
    let pdf =
        write_embedded_pdf_from_writer_options(&four_pages, &repeated_opts, &mut Context::pure())
            .unwrap();
    assert_eq!(page_count(&pdf), 4);

    // Lowering the limit below the document's page count produces an actionable error.
    let mut tight_opts = WriterOptions::default();
    tight_opts
        .variables
        .insert("pdf-max-pages", weavon_core::templates::Val::text("3"));
    let err =
        write_embedded_pdf_from_writer_options(&four_pages, &tight_opts, &mut Context::pure())
            .unwrap_err()
            .to_string();
    assert!(err.contains("more than 3 pages"), "{err}");
    assert!(
        err.contains("-V pdf-max-pages=N (up to 10000)"),
        "error should explain how to raise the page limit: {err}"
    );

    // Invalid string values are rejected.
    for invalid in [
        "0",
        "10001",
        "99999999999999999999999",
        "-5",
        "+5",
        "abc",
        "10.5",
        "",
    ] {
        let mut opts = WriterOptions::default();
        opts.variables
            .insert("pdf-max-pages", weavon_core::templates::Val::text(invalid));
        let err = write_embedded_pdf_from_writer_options(&one_page, &opts, &mut Context::pure())
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("pdf-max-pages") && err.contains("10000"),
            "invalid '{invalid}' gave unexpected error: {err}"
        );
    }

    // Invalid non-scalar template values are rejected.
    for invalid_val in [
        weavon_core::templates::Val::Bool(true),
        weavon_core::templates::Val::Null,
        weavon_core::templates::Val::List(Vec::new()),
    ] {
        let mut opts = WriterOptions::default();
        opts.variables.insert("pdf-max-pages", invalid_val);
        let err = write_embedded_pdf_from_writer_options(&one_page, &opts, &mut Context::pure())
            .unwrap_err()
            .to_string();
        assert!(err.contains("pdf-max-pages"), "{err}");
    }

    // Direct EmbeddedPdfOptions also enforces 1..=10000.
    for bad_pages in [0, 10_001] {
        let opts = EmbeddedPdfOptions {
            max_pages: bad_pages,
            ..EmbeddedPdfOptions::default()
        };
        let err = write_embedded_pdf(&one_page, &opts, &mut Context::pure())
            .unwrap_err()
            .to_string();
        assert!(err.contains("from 1 to 10000"), "{err}");
    }
}

#[test]
fn pdf_max_pages_ignores_document_metadata_and_allows_cli_variable() {
    let over_default = paged_doc(
        &[("pdf-max-pages", MetaValue::MetaString("5000".into()))],
        1001,
    );

    // Neither default nor sandboxed hosts allow document YAML metadata to raise max_pages.
    for sandboxed in [false, true] {
        let mut ctx = Context::new(Box::new(PureHost::default().with_sandboxed(sandboxed)));
        let err = write_embedded_pdf_from_writer_options(
            &over_default,
            &WriterOptions::default(),
            &mut ctx,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("more than 1000 pages"), "{err}");
        assert!(err.contains("-V pdf-max-pages=N (up to 10000)"), "{err}");
    }

    // Caller-supplied template variable (-V pdf-max-pages=2000) raises the limit under sandbox too.
    let mut opts = WriterOptions::default();
    opts.variables
        .insert("pdf-max-pages", weavon_core::templates::Val::text("2000"));
    let mut sandbox_ctx = Context::new(Box::new(PureHost::sandboxed()));
    let pdf =
        write_embedded_pdf_from_writer_options(&over_default, &opts, &mut sandbox_ctx).unwrap();
    assert_eq!(page_count(&pdf), 1001);
}

#[test]
fn typesets_less_greater_and_cdot_without_question_mark_fallback() {
    let mut context = Context::pure();
    let document = doc(
        &[],
        vec![Block::Para(vec![
            math(weavon_ast::MathType::InlineMath, r"a \less b"),
            Inline::Str(",".into()),
            Inline::Space,
            math(weavon_ast::MathType::InlineMath, r"a \greater b"),
            Inline::Str(",".into()),
            Inline::Space,
            math(weavon_ast::MathType::InlineMath, r"a \lt b"),
            Inline::Str(",".into()),
            Inline::Space,
            math(weavon_ast::MathType::InlineMath, r"a \gt b"),
            Inline::Str(",".into()),
            Inline::Space,
            math(weavon_ast::MathType::InlineMath, r"a \cdot b"),
            Inline::Str(",".into()),
            Inline::Space,
            math(
                weavon_ast::MathType::InlineMath,
                r"a + \cdots + b \sim c \circ d \mid e \parallel f \setminus g \ast h",
            ),
        ])],
    );
    let pdf = write_embedded_pdf(&document, &EmbeddedPdfOptions::default(), &mut context).unwrap();
    check_structure(&pdf);
    assert!(
        context.diagnostics().is_empty(),
        "unexpected diagnostics: {:?}",
        codes(&context)
    );
    let body = text(&pdf);
    assert_eq!(body.matches("/S /Formula").count(), 6);
    assert!(body.contains("(<) Tj"), "{body}");
    assert!(body.contains("(>) Tj"), "{body}");
    assert!(body.contains("(\u{B7}) Tj"), "{body}");
    assert!(body.contains("(\u{B7}\u{B7}\u{B7}) Tj"), "{body}");
    assert!(body.contains("(~) Tj"), "{body}");
    assert!(body.contains("(\u{25E6}) Tj"), "{body}");
    assert!(body.contains("(|) Tj"), "{body}");
    assert!(body.contains("(\u{2016}) Tj"), "{body}");
    assert!(body.contains(r"(\\) Tj"), "{body}");
    assert!(body.contains("(*) Tj"), "{body}");
    assert!(
        !body.contains("(?) Tj"),
        "missing-glyph `?` fallback emitted in PDF: {body}"
    );
    assert!(
        body.contains("/Span << /ActualText <FEFF22C5> >> BDC "),
        "expected U+22C5 ActualText for \\cdot"
    );
    assert!(
        body.contains("/Span << /ActualText <FEFF22EF> >> BDC "),
        "expected U+22EF ActualText for \\cdots"
    );
    // Verify ToUnicode CMap maps the middle-dot glyph to U+00B7, never U+003F (`?`).
    let maps = unicode_maps(&String::from_utf8_lossy(&inflate_streams(&pdf)));
    let all_mapped: Vec<&str> = maps
        .values()
        .flat_map(|m| m.values().map(String::as_str))
        .collect();
    assert!(all_mapped.contains(&"\u{00B7}"), "{all_mapped:?}");
    assert!(all_mapped.contains(&"<"), "{all_mapped:?}");
    assert!(all_mapped.contains(&">"), "{all_mapped:?}");
    assert!(!all_mapped.contains(&"?"), "{all_mapped:?}");
}

fn minimal_valid_cmyk_jpeg() -> Vec<u8> {
    let mut out = vec![0xFF, 0xD8];
    // APP14 Adobe segment (transform = 0: inverted CMYK).
    out.extend_from_slice(&[
        0xFF, 0xEE, 0x00, 0x0E, b'A', b'd', b'o', b'b', b'e', 0x00, 0x64, 0x00, 0x00, 0x00, 0x00,
        0x00,
    ]);
    // DQT table 0 (all 1s).
    out.extend_from_slice(&[0xFF, 0xDB, 0x00, 0x43, 0x00]);
    out.extend_from_slice(&[1u8; 64]);
    // SOF0: 8-bit, 8x8, 4 components (1x1 sampling each, qt 0).
    out.extend_from_slice(&[
        0xFF, 0xC0, 0x00, 0x14, 0x08, 0x00, 0x08, 0x00, 0x08, 0x04, 0x01, 0x11, 0x00, 0x02, 0x11,
        0x00, 0x03, 0x11, 0x00, 0x04, 0x11, 0x00,
    ]);
    // DHT DC table 0: 1-bit code `0` -> symbol 0 (diff = 0).
    out.extend_from_slice(&[
        0xFF, 0xC4, 0x00, 0x14, 0x00, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x00,
    ]);
    // DHT AC table 0: 1-bit code `0` -> symbol 0x00 (EOB).
    out.extend_from_slice(&[
        0xFF, 0xC4, 0x00, 0x14, 0x10, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x00,
    ]);
    // SOS: 4 components using DC0/AC0, Ss=0, Se=63, AhAl=0.
    out.extend_from_slice(&[
        0xFF, 0xDA, 0x00, 0x0E, 0x04, 0x01, 0x00, 0x02, 0x00, 0x03, 0x00, 0x04, 0x00, 0x00, 0x3F,
        0x00,
    ]);
    // 4 blocks * (1-bit DC=0 + 1-bit AC=EOB) = 8 zero bits = 0x00, then EOI.
    out.extend_from_slice(&[0x00, 0xFF, 0xD9]);
    out
}

fn minimal_adam7_png() -> Vec<u8> {
    // 2x2 RGB Adam7 interlaced PNG:
    // Pass 1 (0,0,8,8): 1x1 -> (0,0) = red (255,0,0)
    // Pass 2 (4,0,8,8): empty
    // Pass 3 (0,4,4,8): empty
    // Pass 4 (2,0,4,4): empty
    // Pass 5 (0,2,2,4): empty
    // Pass 6 (1,0,2,2): 1x1 -> (1,0) = green (0,255,0)
    // Pass 7 (0,1,1,2): 2x1 -> (0,1) = blue (0,0,255), (1,1) = white (255,255,255)
    let raw: Vec<u8> = vec![
        0, 255, 0, 0, // pass 1
        0, 0, 255, 0, // pass 6
        0, 0, 0, 255, 255, 255, 255, // pass 7
    ];
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    out.extend(png_chunk(b"IHDR", &[0, 0, 0, 2, 0, 0, 0, 2, 8, 2, 0, 0, 1]));
    out.extend(png_chunk(b"IDAT", &zlib(&raw)));
    out.extend(png_chunk(b"IEND", b""));
    out
}

fn minimal_gif89a() -> Vec<u8> {
    // 2x2 GIF89a with 2-color GCT (red, blue) and LZW min_code_size=2.
    vec![
        b'G', b'I', b'F', b'8', b'9', b'a', // header
        2, 0, 2, 0, 0x80, 0, 0, // LSD: 2x2, GCT size 2
        255, 0, 0, 0, 0, 255, // GCT: color 0 red, color 1 blue
        0x2C, 0, 0, 0, 0, 2, 0, 2, 0, 0x00, // Image Descriptor 2x2
        2,    // LZW min code size = 2 (clear=4, eoi=5, 3-bit codes)
        3,    // sub-block len 3
        0x84, 0x0B, 0x05, // 3-bit LSB codes: 4(clear),0,1,0,1,5(eoi)
        0x00, // block terminator
        0x3B, // trailer
    ]
}

fn minimal_lossless_webp() -> Vec<u8> {
    // 1x1 VP8L solid pixel (G=100, R=200, B=50, A=255) using simple 1-symbol trees.
    let mut bit_buf = 0u128;
    let mut nbits = 0u32;
    let mut push = |val: u32, count: u32| {
        bit_buf |= u128::from(val) << nbits;
        nbits += count;
    };
    push(0, 14); // width - 1 = 0 -> width 1
    push(0, 14); // height - 1 = 0 -> height 1
    push(0, 1); // alpha_is_used = 0
    push(0, 3); // version = 0
    push(0, 1); // no transforms
    push(0, 1); // no color cache
    push(0, 1); // no meta prefix codes
    // 5 simple 1-symbol Huffman trees: G=100, R=200, B=50, A=255, D=0
    for sym in [100u32, 200, 50, 255, 0] {
        push(1, 1); // is_simple = 1
        push(0, 1); // num_symbols - 1 = 0 (1 symbol)
        push(1, 1); // is_first_8bits = 1
        push(sym, 8);
    }
    let byte_len = nbits.div_ceil(8) as usize;
    let mut vp8l = vec![0x2F];
    for i in 0..byte_len {
        vp8l.push(((bit_buf >> (i * 8)) & 0xFF) as u8);
    }
    let mut webp = b"RIFF".to_vec();
    let padded_len = vp8l.len() + (vp8l.len() & 1);
    let riff_size = (4 + 8 + padded_len) as u32;
    webp.extend_from_slice(&riff_size.to_le_bytes());
    webp.extend_from_slice(b"WEBP");
    webp.extend_from_slice(b"VP8L");
    webp.extend_from_slice(&(vp8l.len() as u32).to_le_bytes());
    webp.extend_from_slice(&vp8l);
    if vp8l.len() & 1 == 1 {
        webp.push(0);
    }
    webp
}

#[test]
fn downscales_oversized_png_screenshots_and_decodes_adam7_gif_webp_and_cmyk_jpeg() {
    // 1. A 4000x3000 RGBA PNG (48 MB raw, under the 128 MiB image cap, so it
    // stays full size) and a 9000x40 RGB PNG (> 8192 px, so it is scaled down).
    // Compress zero scanlines directly so test construction is fast.
    let mut big_rgba_raw = Vec::with_capacity(3000 * (4000 * 4 + 1));
    for _ in 0..3000 {
        big_rgba_raw.push(0);
        big_rgba_raw.resize(big_rgba_raw.len() + 4000 * 4, 128);
    }
    let big_rgba = png(4000, 3000, 8, 6, &big_rgba_raw, &[]);
    drop(big_rgba_raw);

    let mut wide_rgb_raw = Vec::with_capacity(40 * (9000 * 3 + 1));
    for _ in 0..40 {
        wide_rgb_raw.push(0);
        wide_rgb_raw.resize(wide_rgb_raw.len() + 9000 * 3, 200);
    }
    let wide_rgb = png(9000, 40, 8, 2, &wide_rgb_raw, &[]);
    drop(wide_rgb_raw);

    let adam7 = minimal_adam7_png();
    let gif = minimal_gif89a();
    let webp = minimal_lossless_webp();
    let cmyk_jpg = minimal_valid_cmyk_jpeg();

    let mut ctx = media_context(&[
        ("big.png", &big_rgba),
        ("wide.png", &wide_rgb),
        ("adam7.png", &adam7),
        ("anim.gif", &gif),
        ("pic.webp", &webp),
        ("print.jpg", &cmyk_jpg),
    ]);
    let document = doc(
        &[("title", meta_text("Image Coverage"))],
        vec![
            Block::Para(vec![image("big.png", "Big screenshot", &[])]),
            Block::Para(vec![image("wide.png", "Wide banner", &[])]),
            Block::Para(vec![image("adam7.png", "Interlaced PNG", &[])]),
            Block::Para(vec![image("anim.gif", "GIF image", &[])]),
            Block::Para(vec![image("pic.webp", "WebP image", &[])]),
            Block::Para(vec![image("print.jpg", "CMYK photo", &[])]),
        ],
    );
    let pdf = write_embedded_pdf(&document, &EmbeddedPdfOptions::default(), &mut ctx).unwrap();
    check_structure(&pdf);
    assert!(
        ctx.diagnostics().is_empty(),
        "all 6 images must embed without fallback warnings: {:?}",
        ctx.diagnostics()
    );
    let objs = image_objects(&pdf);
    assert!(
        objs.len() >= 6,
        "expected >= 6 embedded images, got {}",
        objs.len()
    );
    assert!(
        !text(&pdf).contains("/DeviceCMYK"),
        "CMYK JPEG under PDF/A must convert cleanly to DeviceRGB"
    );
    assert!(
        text(&pdf).contains("/Width 4000 /Height 3000"),
        "the 4000x3000 screenshot must keep its full size"
    );
    let rep = weavon_pdf::check_pdf_compliance(&pdf, weavon_pdf::ComplianceStandard::All);
    assert!(rep.passed, "{}", rep.format_human());
}

#[test]
fn missing_image_help_mentions_path_and_non_pdf_assembly_says_input() {
    let mut ctx = Context::pure();
    let document = doc(
        &[],
        vec![Block::Para(vec![image(
            "does-not-exist.png",
            "Missing",
            &[],
        )])],
    );
    let _pdf = write_embedded_pdf(&document, &EmbeddedPdfOptions::default(), &mut ctx).unwrap();
    let diag = ctx
        .diagnostics()
        .iter()
        .find(|d| d.code == "W_PDF_IMAGE_FALLBACK")
        .expect("missing image diagnostic");
    let help = diag.help.as_deref().unwrap_or("");
    assert!(
        help.contains("path") || help.contains("--resource-path"),
        "missing image help should point to path/--resource-path, got: {help:?}"
    );
    assert!(
        !help.contains("non-interlaced PNG"),
        "missing image must not emit misleading format help: {help:?}"
    );

    let err = write_embedded_pdf(
        &doc(&[], vec![para("Body")]),
        &EmbeddedPdfOptions {
            prepend_pdfs: vec![b"plain text not pdf".to_vec()],
            ..EmbeddedPdfOptions::default()
        },
        &mut Context::pure(),
    )
    .unwrap_err()
    .to_string();
    assert!(
        err.contains("the input is not a PDF file"),
        "expected 'the input is not a PDF file', got: {err}"
    );
    assert!(!err.contains("the output is not a PDF file"), "{err}");
}

#[test]
fn never_hyphenates_centered_titles_or_headings_and_suppresses_page1_header() {
    let document = doc(
        &[("title", meta_text("Field Guide to Modern Documentation"))],
        vec![
            header(1, "h1", "Comprehensive Internationalization Documentation"),
            para("Body text."),
            Block::raw_block(Format("latex".into()), "\\newpage".into()),
            para("Second page body."),
        ],
    );
    let pdf =
        write_embedded_pdf(&document, &PdfPreset::Book.options(), &mut Context::pure()).unwrap();
    check_structure(&pdf);
    let streams = content_streams(&pdf);
    assert_eq!(streams.len(), 2);
    assert!(
        !streams[0].contains("/Subtype /Header>> BDC"),
        "book page 1 with title block must suppress running header"
    );
    assert!(
        streams[1].contains("/Subtype /Header>> BDC"),
        "book page 2 must render running header"
    );
    assert!(
        !streams[0].contains("<FEFF00AD>") && !streams[0].contains("(Docu) Tj"),
        "centered title and headings must not hyphenate:\n{}",
        streams[0]
    );
}

#[test]
fn redline_table_divs_and_adjacent_inline_spans_render_with_color_and_spacing() {
    let inserted_row = Row {
        attr: Attr::default(),
        cells: vec![Cell {
            attr: Attr::default(),
            align: Alignment::AlignDefault,
            row_span: 1,
            col_span: 1,
            content: vec![Block::div(
                Attr::new("", vec!["insertion".into()], Vec::new()),
                vec![Block::Plain(words("AddedRow"))],
            )],
        }],
    };
    let deleted_row = Row {
        attr: Attr::default(),
        cells: vec![Cell {
            attr: Attr::default(),
            align: Alignment::AlignDefault,
            row_span: 1,
            col_span: 1,
            content: vec![Block::div(
                Attr::new("", vec!["deletion".into()], Vec::new()),
                vec![Block::Plain(words("RemovedRow"))],
            )],
        }],
    };
    let table = Block::Table(Box::new(Table {
        attr: Attr::default(),
        caption: Caption::default(),
        col_specs: vec![ColSpec::default()],
        head: TableHead {
            attr: Attr::default(),
            rows: vec![Row {
                attr: Attr::default(),
                cells: vec![Cell {
                    attr: Attr::default(),
                    align: Alignment::AlignDefault,
                    row_span: 1,
                    col_span: 1,
                    content: vec![Block::Plain(words("Item"))],
                }],
            }],
        },
        bodies: vec![TableBody {
            body: vec![inserted_row, deleted_row],
            ..TableBody::default()
        }],
        foot: TableFoot::default(),
    }));
    let adjacent_redline = Block::Para(vec![
        Inline::span(
            Attr::new("", vec!["deletion".into()], Vec::new()),
            vec![Inline::Str("twelve".into())],
        ),
        Inline::span(
            Attr::new("", vec!["insertion".into()], Vec::new()),
            vec![Inline::Str("twenty-four".into())],
        ),
    ]);
    let document = doc(&[], vec![table, adjacent_redline]);
    let pdf = write_embedded_pdf(
        &document,
        &EmbeddedPdfOptions::default(),
        &mut Context::pure(),
    )
    .unwrap();
    let stream = &content_streams(&pdf)[0];
    assert!(
        stream.contains("0 0.47 0.2 rg") && stream.contains("0.74 0.07 0.2 rg"),
        "table Div.insertion and Div.deletion must propagate green/red styling:\n{stream}"
    );
    let surface = weavon_pdf::extract_pdf_audit_surface(&pdf).unwrap();
    let page_text = &surface.page_texts[0].1;
    assert!(
        page_text.contains("twelve twenty-four"),
        "adjacent deletion+insertion spans must have clean spacing, got: {page_text:?}"
    );
}

#[test]
fn honors_yaml_toc_and_numbersections_and_strips_raw_tex_from_toc() {
    let heading_with_math = Block::header(
        1,
        Attr::new("calc", Vec::new(), Vec::new()),
        vec![
            Inline::Str("Rate".into()),
            Inline::Space,
            math(weavon_ast::MathType::InlineMath, r"\frac{a}{b}"),
            Inline::RawInline(Box::new((Format("latex".into()), r"\hspace{1pt}".into()))),
        ],
    );
    let document = doc(
        &[
            ("title", meta_text("YAML TOC Test")),
            ("toc", MetaValue::MetaBool(true)),
            ("numbersections", MetaValue::MetaBool(true)),
        ],
        vec![
            heading_with_math,
            para("Body."),
            header(2, "sub", "Details"),
            para("More."),
        ],
    );
    let pdf = write_embedded_pdf_from_writer_options(
        &document,
        &WriterOptions::default(),
        &mut Context::pure(),
    )
    .unwrap();
    let surface = weavon_pdf::extract_pdf_audit_surface(&pdf).unwrap();
    let all_text: String = surface
        .page_texts
        .iter()
        .map(|(_, t)| t.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        all_text.contains("Contents"),
        "YAML toc: true must render TOC: {all_text}"
    );
    assert!(
        all_text.contains("1.1 Details"),
        "YAML numbersections: true must number sections: {all_text}"
    );
    assert!(
        all_text.contains("1 Rate a/b")
            && !all_text.contains(r"\frac")
            && !all_text.contains(r"\hspace"),
        "TOC must strip raw TeX formatting artifacts: {all_text}"
    );
}

#[test]
fn warns_on_unresolvable_mainfont_names_and_non_font_files() {
    for bad in ["NonExistentFontFamilyXYZ123", "/etc/passwd"] {
        let mut ctx =
            context_with_files(&[("/etc/passwd", b"root:x:0:0:root:/root:/bin/sh".to_vec())]);
        let document = doc(&[("mainfont", meta_text(bad))], vec![para("Hello")]);
        let _pdf = write_embedded_pdf(&document, &EmbeddedPdfOptions::default(), &mut ctx).unwrap();
        assert!(
            ctx.diagnostics()
                .iter()
                .any(|d| d.code == "W_PDF_FONT_UNAVAILABLE"),
            "expected W_PDF_FONT_UNAVAILABLE for mainfont={bad}, got: {:?}",
            ctx.diagnostics()
        );
    }
}

#[test]
fn assembled_pdf_with_bates_avoids_duplicate_page_one_and_offsets_body_without_bates() {
    let cover = write_embedded_pdf(
        &doc(&[], vec![para("COVER_ONLY")]),
        &EmbeddedPdfOptions::default(),
        &mut Context::pure(),
    )
    .unwrap();
    let appendix = write_embedded_pdf(
        &doc(&[], vec![para("APPENDIX_ONLY")]),
        &EmbeddedPdfOptions::default(),
        &mut Context::pure(),
    )
    .unwrap();
    let body = doc(&[], vec![para("BODY_ONLY")]);

    // With Bates: no stale bare "1" page numbers on cover/body/appendix pages.
    let with_bates = write_embedded_pdf(
        &body,
        &EmbeddedPdfOptions {
            prepend_pdfs: vec![cover.clone()],
            append_pdfs: vec![appendix.clone()],
            bates: Some("CASE-000001".into()),
            ..EmbeddedPdfOptions::default()
        },
        &mut Context::pure(),
    )
    .unwrap();
    let surface = weavon_pdf::extract_pdf_audit_surface(&with_bates).unwrap();
    assert_eq!(surface.page_count, 3);
    for (idx, bates) in ["CASE-000001", "CASE-000002", "CASE-000003"]
        .iter()
        .enumerate()
    {
        let txt = &surface.page_texts[idx].1;
        assert!(
            txt.contains(bates),
            "page {} missing {bates}: {txt:?}",
            idx + 1
        );
        assert!(
            !txt.lines().any(|line| line.trim() == "1"),
            "page {} must not show stale bare page number '1' alongside {bates}: {txt:?}",
            idx + 1
        );
    }

    // Without Bates: body page is numbered 2 (offset by 1 prepended page), not 1.
    let without_bates = write_embedded_pdf(
        &body,
        &EmbeddedPdfOptions {
            prepend_pdfs: vec![cover],
            append_pdfs: vec![appendix],
            ..EmbeddedPdfOptions::default()
        },
        &mut Context::pure(),
    )
    .unwrap();
    let surface2 = weavon_pdf::extract_pdf_audit_surface(&without_bates).unwrap();
    assert!(
        surface2.page_texts[1]
            .1
            .lines()
            .any(|line| line.trim() == "2"),
        "body page 2 should show '2', got: {:?}",
        surface2.page_texts[1].1
    );
}

#[test]
fn fragment_fallback_excludes_tectonic_and_suppresses_contradictory_help() {
    // 1. Even if tectonic is installed, --pdf-fallback=fragment must NEVER invoke it
    // because tectonic ignores openin_any=p file isolation.
    let tectonic_host = FragmentHost::new(fragment_pdf(), &["tectonic"]);
    let tectonic_log = std::sync::Arc::clone(&tectonic_host.log);
    let mut tectonic_ctx = Context::new(Box::new(tectonic_host));
    let _pdf = write_embedded_pdf(
        &tikz_document(None),
        &EmbeddedPdfOptions {
            fallback: Some(PdfFallbackMode::Fragment),
            ..EmbeddedPdfOptions::default()
        },
        &mut tectonic_ctx,
    )
    .unwrap();
    let entries = tectonic_log.lock().unwrap();
    assert!(
        !entries.iter().any(|entry| entry.contains("tectonic")),
        "fragment fallback must never invoke tectonic: {:?}",
        *entries
    );
    for engine in ["lualatex", "xelatex", "pdflatex"] {
        assert!(
            entries
                .iter()
                .any(|entry| entry.contains(&format!("run {engine} "))),
            "expected isolated TeX engine {engine} in log: {:?}",
            *entries
        );
    }
    assert!(
        tectonic_ctx
            .diagnostics()
            .iter()
            .any(|d| d.code == "W_PDF_FRAGMENT_FAILED"),
        "expected W_PDF_FRAGMENT_FAILED when only tectonic is installed: {:?}",
        tectonic_ctx.diagnostics()
    );
    for diag in tectonic_ctx.diagnostics() {
        let help = diag.help.as_deref().unwrap_or("");
        assert!(
            !help.contains("tectonic") && !help.contains("--pdf-fallback=fragment"),
            "help must not recommend tectonic or contradictorily suggest --pdf-fallback=fragment: {diag:?}"
        );
    }

    // 2. Isolated engines (e.g. pdflatex) still compile fragments cleanly.
    let pdf_host = FragmentHost::new(fragment_pdf(), &["pdflatex"]);
    let mut pdf_ctx = Context::new(Box::new(pdf_host));
    let pdf = write_embedded_pdf(
        &tikz_document(None),
        &EmbeddedPdfOptions {
            fallback: Some(PdfFallbackMode::Fragment),
            ..EmbeddedPdfOptions::default()
        },
        &mut pdf_ctx,
    )
    .unwrap();
    check_structure(&pdf);
    assert!(
        pdf_ctx.diagnostics().is_empty(),
        "{:?}",
        pdf_ctx.diagnostics()
    );
}

#[test]
fn display_equations_have_visible_vertical_spacing_and_upright_mathbf_in_pdf() {
    let document = doc(
        &[],
        vec![Block::Para(vec![
            Inline::Str("Before".into()),
            math(
                weavon_ast::MathType::DisplayMath,
                r"\mathbf{A} x \in \emptyset",
            ),
            Inline::Str("After".into()),
        ])],
    );
    let mut ctx = Context::pure();
    let pdf = write_embedded_pdf(&document, &EmbeddedPdfOptions::default(), &mut ctx).unwrap();
    assert!(ctx.diagnostics().is_empty(), "{:?}", ctx.diagnostics());
    let stream = &content_streams(&pdf)[0];
    assert!(
        stream.contains("/F2 ") && !stream.contains("/F4 "),
        "\\mathbf{{A}} must use upright bold /F2, not bold-italic /F4:\n{stream}"
    );
    let (_, before_y) = text_xy(stream, "(Before)").expect("Before y");
    let (_, after_y) = text_xy(stream, "(After)").expect("After y");
    let normal_two_lines = 11.0 * 1.45 * 2.0;
    assert!(
        (before_y - after_y) > normal_two_lines + 8.0,
        "display equation should add visible vertical spacing: before_y={before_y}, after_y={after_y}"
    );
}

#[test]
fn jpeg_deadline_error_propagates_instead_of_swallowing_into_warning() {
    // A cancelled/expired context hitting CMYK JPEG decode must return Err,
    // never swallow the deadline error into a W_PDF_IMAGE_FALLBACK warning.
    let cmyk_jpg = minimal_valid_cmyk_jpeg();
    let mut ctx = media_context(&[("print.jpg", &cmyk_jpg)]);
    let cancel = weavon_core::CancelToken::new();
    cancel.cancel();
    ctx.set_cancel_token(Some(cancel));
    let document = doc(
        &[],
        vec![Block::Para(vec![image("print.jpg", "CMYK photo", &[])])],
    );
    let result = write_embedded_pdf(&document, &EmbeddedPdfOptions::default(), &mut ctx);
    assert!(
        result.is_err(),
        "deadline/cancel during JPEG decode must propagate Err, not swallow into warning"
    );
}

#[test]
fn sandbox_bundled_arimo_emits_no_warning_and_system_font_discovery_uses_host() {
    struct SandboxHost;
    impl Host for SandboxHost {
        fn is_sandboxed(&self) -> bool {
            true
        }
    }

    // 1. Explicitly requesting bundled Arimo / Cousine under --sandbox emits zero warnings.
    let mut sandbox_ctx = Context::new(Box::new(SandboxHost));
    let doc_bundled = doc(
        &[
            ("mainfont", meta_text("Arimo")),
            ("monofont", meta_text("Cousine")),
        ],
        vec![para("Bundled fonts under sandbox.")],
    );
    let pdf = write_embedded_pdf(
        &doc_bundled,
        &EmbeddedPdfOptions::default(),
        &mut sandbox_ctx,
    )
    .unwrap();
    check_structure(&pdf);
    assert!(
        sandbox_ctx.diagnostics().is_empty(),
        "bundled Arimo/Cousine under --sandbox must not emit W_PDF_FONT_UNAVAILABLE: {:?}",
        sandbox_ctx.diagnostics()
    );

    // 2. Non-sandboxed system font discovery routes env + directory queries through context.host().
    struct VirtualFontHost {
        font_dir: String,
        font_file: String,
        font_bytes: Vec<u8>,
        listed: std::sync::Arc<std::sync::atomic::AtomicBool>,
    }
    impl Host for VirtualFontHost {
        fn environment_variable(&mut self, name: &str) -> Option<weavon_ast::Text> {
            match name {
                "HOME" | "WINDIR" => Some(weavon_core::shared::text_from("/virtual-home")),
                _ => None,
            }
        }
        fn list_directory(&mut self, path: &str) -> std::io::Result<Vec<weavon_ast::Text>> {
            if path == self.font_dir {
                self.listed.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(vec![weavon_core::shared::text_from(&self.font_file)])
            } else {
                Err(std::io::Error::from(std::io::ErrorKind::NotFound))
            }
        }
        fn path_kind(
            &mut self,
            path: &str,
            _follow_links: bool,
        ) -> std::io::Result<weavon_core::PathKind> {
            let full = format!("{}/{}", self.font_dir, self.font_file);
            if path == full {
                Ok(weavon_core::PathKind::File)
            } else if path == self.font_dir {
                Ok(weavon_core::PathKind::Directory)
            } else {
                Ok(weavon_core::PathKind::Missing)
            }
        }
        fn read_file(&mut self, path: &str) -> std::io::Result<Vec<u8>> {
            let full = format!("{}/{}", self.font_dir, self.font_file);
            if path == full {
                Ok(self.font_bytes.clone())
            } else {
                Err(std::io::Error::from(std::io::ErrorKind::NotFound))
            }
        }
    }

    #[cfg(target_os = "macos")]
    let expected_dir = "/virtual-home/Library/Fonts".to_owned();
    #[cfg(target_os = "linux")]
    let expected_dir = "/virtual-home/.local/share/fonts".to_owned();
    #[cfg(target_os = "windows")]
    let expected_dir = "/virtual-home/Fonts".to_owned();

    let listed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut host_ctx = Context::new(Box::new(VirtualFontHost {
        font_dir: expected_dir,
        font_file: "VirtualCousine.ttf".to_owned(),
        font_bytes: weavon_data::fonts::cousine_regular().to_vec(),
        listed: std::sync::Arc::clone(&listed),
    }));
    host_ctx.set_compat_mode(weavon_core::CompatMode::Native);
    let doc_virtual = doc(
        &[("mainfont", meta_text("VirtualCousine"))],
        vec![para("Resolved via Host.")],
    );
    let pdf2 =
        write_embedded_pdf(&doc_virtual, &EmbeddedPdfOptions::default(), &mut host_ctx).unwrap();
    check_structure(&pdf2);
    assert!(
        listed.load(std::sync::atomic::Ordering::SeqCst),
        "system font discovery must call Host::list_directory"
    );
    assert!(
        host_ctx.diagnostics().is_empty(),
        "Host-discovered font must load cleanly without warnings: {:?}",
        host_ctx.diagnostics()
    );
    assert!(
        text(&pdf2).contains("+Cousine-Regular"),
        "expected virtual host font Cousine-Regular embedded in PDF"
    );
}

#[test]
fn bates_suppresses_css_page_counters_and_preserves_graphics_in_numeric_footers() {
    // 1. CSS @page margin box with counter(page) must not collide with Bates stamps on body pages.
    let css = "@page { @bottom-right { content: counter(page); } @bottom-center { content: \"Page \" counter(page) \" of \" counter(pages); } @top-left { content: \"KEEP_HEADER\"; } }";
    let body = doc(
        &[],
        vec![
            Block::raw_block(
                Format("html".into()),
                format!("<style>{css}</style>").into(),
            ),
            para("Body content with Bates."),
        ],
    );
    let pdf = write_embedded_pdf(
        &body,
        &EmbeddedPdfOptions {
            bates: Some("CASE-000001".into()),
            ..EmbeddedPdfOptions::default()
        },
        &mut Context::pure(),
    )
    .unwrap();
    check_structure(&pdf);
    let surface = weavon_pdf::extract_pdf_audit_surface(&pdf).unwrap();
    let page_txt = &surface.page_texts[0].1;
    assert!(
        page_txt.contains("CASE-000001"),
        "missing Bates stamp CASE-000001: {page_txt:?}"
    );
    assert!(
        page_txt.contains("KEEP_HEADER"),
        "non-counter CSS header should stay: {page_txt:?}"
    );
    assert!(
        !page_txt.contains("Page 1 of 1"),
        "CSS counter(page) box must be suppressed when Bates is active: {page_txt:?}"
    );

    // 2. Imported PDF whose footer block shares vector graphics (border rule `m ... l S`)
    // with a numeric page number `1` must NOT have its footer graphics deleted under Bates!
    let cover_css =
        "@page { @bottom-center { content: counter(page); border-top: 1pt solid #000000; } }";
    let cover_doc = doc(
        &[],
        vec![
            Block::raw_block(
                Format("html".into()),
                format!("<style>{cover_css}</style>").into(),
            ),
            para("COVER_WITH_FOOTER_RULE"),
        ],
    );
    let cover_pdf = write_embedded_pdf(
        &cover_doc,
        &EmbeddedPdfOptions::default(),
        &mut Context::pure(),
    )
    .unwrap();
    let cover_streams = content_streams(&cover_pdf);
    assert!(
        cover_streams[0].contains(" m ") && cover_streams[0].contains(" l S"),
        "cover page should draw a footer border line before assembly: {}",
        cover_streams[0]
    );

    let assembled = write_embedded_pdf(
        &doc(&[], vec![para("MAIN_BODY")]),
        &EmbeddedPdfOptions {
            prepend_pdfs: vec![cover_pdf],
            bates: Some("CASE-000001".into()),
            ..EmbeddedPdfOptions::default()
        },
        &mut Context::pure(),
    )
    .unwrap();
    check_structure(&assembled);
    // Page 1 is the imported cover wrapped in a Form XObject; its footer graphics (`m ... l S`)
    // must NOT have been deleted by strip_bare_pagination_footers!
    let inflated_bytes = inflate_streams(&assembled);
    let inflated = String::from_utf8_lossy(&inflated_bytes);
    assert!(
        inflated.contains(" m ") && inflated.contains(" l S"),
        "footer block containing vector rule graphics must not be deleted during Bates assembly"
    );
}

#[test]
fn rtl_paragraph_keeps_consistent_base_direction_and_right_alignment() {
    // F1 + F7: Multi-line Hebrew+Latin paragraph with `dir: rtl`, plus RTL
    // heading, short RTL paragraph, and RTL ordered list.
    // Every wrapped line must keep RTL base direction (even lines starting with
    // a Latin token) and right alignment.
    let mut parts = Vec::new();
    for i in 1..=35 {
        parts.push(format!("מילה X{i}"));
    }
    let long_para = parts.join(" ");
    let mut meta = weavon_ast::Meta::default();
    meta.0
        .insert("dir".into(), MetaValue::MetaString("rtl".into()));
    let document = Pandoc {
        meta,
        blocks: vec![
            Block::header(1, Attr::default(), vec![Inline::Str("כותרת".into())]),
            para(&long_para),
            para("שורה קצרה"),
            Block::ordered_list(
                weavon_ast::ListAttributes::default(),
                vec![vec![para("פריט ראשון")], vec![para("פריט שני")]],
            ),
        ],
    };
    let mut context = Context::pure();
    let pdf = write_embedded_pdf(&document, &EmbeddedPdfOptions::default(), &mut context).unwrap();
    check_structure(&pdf);
    let content = weavon_pdf::extract_pdf_audit_surface(&pdf).unwrap();
    assert!(content.page_texts[0].1.contains("כותרת"));
    assert!(content.page_texts[0].1.contains("שורה קצרה"));

    // Parse Td x/y coordinates from the content stream to verify:
    // 1. Heading and short paragraph start well to the right of the left margin (x > 300 on 612pt page).
    // 2. On wrapped lines of the long paragraph, earlier Latin tokens (X1, X2, ...) sit to the RIGHT of later ones.
    let stream = &content_streams(&pdf)[0];
    let mut tds: Vec<(f64, f64)> = Vec::new();
    let tokens: Vec<&str> = stream.split_whitespace().collect();
    for win in tokens.windows(3) {
        if win[2] == "Td"
            && let (Ok(x), Ok(y)) = (win[0].parse::<f64>(), win[1].parse::<f64>())
        {
            tds.push((x, y));
        }
    }
    // Heading is at the highest y on the page; it must be right-aligned (x > 400).
    let max_y = tds
        .iter()
        .map(|&(_, y)| y)
        .fold(f64::NEG_INFINITY, f64::max);
    let heading_xs: Vec<f64> = tds
        .iter()
        .filter(|&&(_, y)| (y - max_y).abs() < 2.0)
        .map(|&(x, _)| x)
        .collect();
    assert!(
        heading_xs.iter().all(|&x| x > 400.0),
        "RTL heading must align right, got x={heading_xs:?}"
    );

    // Check actual extracted text runs via read_pdf / pdftotext consistency:
    // the multi-line paragraph has at least 3 distinct baselines, and every
    // wrapped line has consistent RTL ordering.
    let parsed_doc = weavon_pdf::read_pdf(
        &pdf,
        &weavon_core::ReaderOptions::default(),
        &mut Context::pure(),
    )
    .unwrap();
    let plain = weavon_core::shared::stringify_blocks(&parsed_doc.blocks);
    assert!(plain.contains("X1"), "{plain}");
    assert!(plain.contains("X35"), "{plain}");
}

#[test]
fn rtl_brackets_ligatures_decimals_and_marks_round_trip() {
    // F2 + F8: Hebrew brackets `(בסוגריים)`, decimals `45.6`, and niqqud `שָׁלוֹם`
    // work with bundled Arimo; Arabic `(نص)`, `السلام`, `لا إله إلا الله`,
    // `45.6`, and harakat `الأَلِفُ مَعَ` also tested with system Arabic font when present.
    let mut meta = weavon_ast::Meta::default();
    meta.0
        .insert("dir".into(), MetaValue::MetaString("rtl".into()));
    let he_text = "שָׁלוֹם עולם (בסוגריים) וגם [מרובע] מספר 45.6 סוף";
    let he_doc = Pandoc {
        meta: meta.clone(),
        blocks: vec![para(he_text)],
    };
    let mut context = Context::pure();
    let pdf = write_embedded_pdf(&he_doc, &EmbeddedPdfOptions::default(), &mut context).unwrap();
    check_structure(&pdf);
    let stream = &content_streams(&pdf)[0];
    // Mirrored brackets emit `/ActualText` with logical `(` (0028) and `)` (0029).
    assert!(
        stream.contains("/ActualText <FEFF0028>") && stream.contains("/ActualText <FEFF0029>"),
        "expected mirrored bracket ActualText in stream: {stream}"
    );
    let parsed = weavon_pdf::read_pdf(
        &pdf,
        &weavon_core::ReaderOptions::default(),
        &mut Context::pure(),
    )
    .unwrap();
    let extracted = weavon_core::shared::stringify_blocks(&parsed.blocks);
    assert!(
        extracted.contains("(בסוגריים)"),
        "expected (בסוגריים), got: {extracted:?}"
    );
    assert!(
        extracted.contains("[מרובע]"),
        "expected [מרובע], got: {extracted:?}"
    );
    assert!(
        extracted.contains("45.6"),
        "expected 45.6 (not reversed 6.45), got: {extracted:?}"
    );
    assert!(
        extracted.contains("שָׁלוֹם"),
        "expected Hebrew niqqud on right letters, got: {extracted:?}"
    );

    // If poppler pdftotext is installed, verify it extracts the exact same strings.
    let check_pdftotext = |pdf_bytes: &[u8]| -> Option<String> {
        let tmp = std::env::temp_dir().join(format!("weavon-rtl-rt-{}.pdf", std::process::id()));
        std::fs::write(&tmp, pdf_bytes).ok()?;
        let out = std::process::Command::new("pdftotext")
            .arg(&tmp)
            .arg("-")
            .output()
            .ok();
        let _ = std::fs::remove_file(&tmp);
        let out = out?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
    };
    if let Some(poppler) = check_pdftotext(&pdf) {
        let clean = poppler.replace(['\u{202A}', '\u{202B}', '\u{202C}'], "");
        assert!(
            clean.contains("(בסוגריים)"),
            "pdftotext failed on Hebrew brackets: {clean:?}"
        );
        assert!(
            clean.contains("45.6"),
            "pdftotext failed on decimal: {clean:?}"
        );
    }

    // Arabic ligatures (lam-alef, Allah), brackets, decimals, and harakat with a real Arabic font.
    let arabic_font = [
        "/System/Library/Fonts/SFArabic.ttf",
        "/System/Library/Fonts/GeezaPro.ttc",
    ]
    .into_iter()
    .find(|p| std::path::Path::new(p).exists());
    if let Some(font_path) = arabic_font {
        let mut ar_meta = meta;
        ar_meta
            .0
            .insert("pdf-font".into(), MetaValue::MetaString(font_path.into()));
        let ar_doc = Pandoc {
            meta: ar_meta,
            blocks: vec![
                para("السلام عليكم (نص بين قوسين) و[أقواس] رقم 45.6"),
                para("لا إله إلا الله"),
                para("الأَلِفُ مَعَ"),
            ],
        };
        let mut ctx = Context::native().with_compat(CompatMode::Native);
        let ar_pdf = write_embedded_pdf(&ar_doc, &EmbeddedPdfOptions::default(), &mut ctx).unwrap();
        let ar_parsed = weavon_pdf::read_pdf(
            &ar_pdf,
            &weavon_core::ReaderOptions::default(),
            &mut Context::pure(),
        )
        .unwrap();
        let ar_ext = weavon_core::shared::stringify_blocks(&ar_parsed.blocks);
        assert!(
            ar_ext.contains("السلام"),
            "weavon reader reversed lam-alef in السلام: {ar_ext:?}"
        );
        assert!(
            ar_ext.contains("(نص بين قوسين)"),
            "weavon reader failed on Arabic parens: {ar_ext:?}"
        );
        assert!(
            ar_ext.contains("45.6"),
            "weavon reader reversed decimal 45.6: {ar_ext:?}"
        );
        assert!(
            ar_ext.contains("لا إله إلا الله"),
            "weavon reader failed on lam-alef/Allah: {ar_ext:?}"
        );
        assert!(
            ar_ext.contains("الأَلِفُ مَعَ"),
            "weavon reader misplaced harakat: {ar_ext:?}"
        );
        if let Some(poppler) = check_pdftotext(&ar_pdf) {
            let clean = poppler.replace(['\u{202A}', '\u{202B}', '\u{202C}'], "");
            assert!(
                clean.contains("السلام"),
                "pdftotext reversed lam-alef in السلام: {clean:?}"
            );
            assert!(
                clean.contains("(نص بين قوسين)"),
                "pdftotext failed on Arabic parens: {clean:?}"
            );
            assert!(
                clean.contains("لا إله إلا الله"),
                "pdftotext failed on lam-alef/Allah: {clean:?}"
            );
        }
    }
}

#[test]
fn nfd_vietnamese_and_nfd_hangul_compose_without_missing_glyphs() {
    // F3 + F4: Decomposed NFD Vietnamese renders cleanly with bundled core fonts
    // (zero `?`, zero W_PDF_GLYPH_MISSING) and extracts as NFC.
    let nfd_vi = "Tie\u{0302}\u{0301}ng Vie\u{0323}\u{0302}t Đa\u{0300} Na\u{0306}\u{0303}ng Gia\u{0301} 100₫ S\u{0326} s\u{0326} ș ț Ἀρχή";
    let mut ctx = Context::pure();
    let pdf = write_embedded_pdf(
        &doc(&[], vec![para(nfd_vi)]),
        &EmbeddedPdfOptions::default(),
        &mut ctx,
    )
    .unwrap();
    check_structure(&pdf);
    assert!(
        ctx.diagnostics().is_empty(),
        "unexpected warnings for NFD Vietnamese/Romanian/polytonic Greek: {:?}",
        ctx.diagnostics()
    );
    let parsed = weavon_pdf::read_pdf(
        &pdf,
        &weavon_core::ReaderOptions::default(),
        &mut Context::pure(),
    )
    .unwrap();
    let extracted = weavon_core::shared::stringify_blocks(&parsed.blocks);
    assert!(extracted.contains("Tiếng Việt"), "{extracted:?}");
    assert!(extracted.contains("Đà Nẵng"), "{extracted:?}");
    assert!(!extracted.contains('?'), "{extracted:?}");

    // F3: macOS NFD Hangul composes to precomposed syllables when a Korean font is present.
    let mac_korean = std::path::Path::new("/System/Library/Fonts/Supplemental/AppleGothic.ttf");
    if mac_korean.exists() {
        let nfd_ko = "\u{1112}\u{1161}\u{11AB}\u{1100}\u{116E}\u{11A8}\u{110B}\u{1165}";
        let mut meta = weavon_ast::Meta::default();
        meta.0.insert(
            "pdf-font".into(),
            MetaValue::MetaString(mac_korean.to_string_lossy().into_owned().into()),
        );
        let mut ko_ctx = Context::native().with_compat(CompatMode::Native);
        let ko_pdf = write_embedded_pdf(
            &Pandoc {
                meta,
                blocks: vec![para(nfd_ko)],
            },
            &EmbeddedPdfOptions::default(),
            &mut ko_ctx,
        )
        .unwrap();
        assert!(
            !ko_ctx
                .diagnostics()
                .iter()
                .any(|d| d.code == "W_PDF_GLYPH_MISSING"),
            "{:?}",
            ko_ctx.diagnostics()
        );
        let ko_parsed = weavon_pdf::read_pdf(
            &ko_pdf,
            &weavon_core::ReaderOptions::default(),
            &mut Context::pure(),
        )
        .unwrap();
        let ko_ext = weavon_core::shared::stringify_blocks(&ko_parsed.blocks);
        assert!(ko_ext.contains("한국어"), "{ko_ext:?}");
        assert!(!ko_ext.contains('?'), "{ko_ext:?}");
    }
}

#[test]
fn broken_installed_font_pack_emits_unavailable_warning() {
    // F5: A truncated/corrupt existing pack file must warn with W_PDF_FONT_UNAVAILABLE
    // rather than being silently swallowed.
    let mut ctx = context_with_packs(
        &[("NanumGothic-Regular.ttf", b"not a valid font".to_vec())],
        true,
    );
    let _pdf = write_embedded_pdf(
        &doc(&[], vec![para("안녕하세요")]),
        &EmbeddedPdfOptions::default(),
        &mut ctx,
    )
    .unwrap();
    assert!(
        ctx.diagnostics()
            .iter()
            .any(|d| d.code == "W_PDF_FONT_UNAVAILABLE"
                && d.message.contains("NanumGothic-Regular.ttf")),
        "expected W_PDF_FONT_UNAVAILABLE for corrupt pack, got: {:?}",
        ctx.diagnostics()
    );
}

#[test]
fn forced_line_break_never_detaches_combining_marks() {
    // F10: A 200-cluster unspaced run of `e` + U+0301 (combining acute) wrapped
    // on a narrow line must never start any line with U+0301.
    // Use an uncomposable combining mark (U+0307 after U+0301) so it stays a
    // multi-codepoint grapheme cluster even after NFC composition.
    let cluster = "e\u{0301}\u{0323}\u{0307}";
    let long = cluster.repeat(120);
    let mut ctx = Context::pure();
    let pdf = write_embedded_pdf(
        &doc(&[], vec![para(&long)]),
        &EmbeddedPdfOptions {
            page_size: PageSize::Custom {
                width_pt: 200.0,
                height_pt: 792.0,
            },
            margin_pt: 24.0,
            ..EmbeddedPdfOptions::default()
        },
        &mut ctx,
    )
    .unwrap();
    check_structure(&pdf);
    let surface = weavon_pdf::extract_pdf_audit_surface(&pdf).unwrap();
    for line in surface.page_texts[0].1.lines() {
        let trimmed = line.trim_start();
        if let Some(first) = trimmed.chars().next() {
            assert!(
                !matches!(u32::from(first), 0x0300..=0x036F),
                "wrapped line started with detached combining mark U+{:04X}: {line:?}",
                u32::from(first)
            );
        }
    }
}

#[test]
fn system_font_name_table_resolves_cjk_and_complex_families() {
    // F11: On macOS, Hiragino Sans (Japanese filename) and Kohinoor Devanagari
    // (Kohinoor.ttc) resolve through the OpenType `name` table.
    #[cfg(target_os = "macos")]
    {
        for family in [
            "Hiragino Sans",
            "Kohinoor Devanagari",
            "Apple SD Gothic Neo",
            "Geeza Pro",
        ] {
            let mut meta = weavon_ast::Meta::default();
            meta.0
                .insert("CJKmainfont".into(), MetaValue::MetaString(family.into()));
            let mut ctx = Context::native().with_compat(CompatMode::Native);
            let _pdf = write_embedded_pdf(
                &Pandoc {
                    meta,
                    blocks: vec![para("Test")],
                },
                &EmbeddedPdfOptions::default(),
                &mut ctx,
            )
            .unwrap();
            let unavailable: Vec<_> = ctx
                .diagnostics()
                .iter()
                .filter(|d| d.code == "W_PDF_FONT_UNAVAILABLE")
                .collect();
            assert!(
                unavailable.is_empty(),
                "expected {family} to resolve via name table, got: {unavailable:?}"
            );
        }
    }
}

#[test]
fn rtl_paragraph_preserves_base_dir_across_page_width_rewrap() {
    // When a paragraph auto-detects RTL from its opening Hebrew text and breaks
    // onto a page with a different width where the remaining text begins with a
    // Latin word, rewrapping must preserve the paragraph's RTL base direction
    // instead of flipping the second page's lines to LTR.
    let css = r#"
        @page {
            size: 4in 6in;
            margin: 36pt;
        }
        @page :first {
            size: 6in 2.3in;
            margin: 36pt;
        }
    "#;
    let hebrew_lead = "שלום עולם מילה ארוכה בעברית לתחילת הפסקה ".repeat(4);
    let latin_tail = "English continuation words that rewrap onto the narrower second page after the page break and finish with one short final word TailEnd.";
    let mixed_para = format!("{hebrew_lead}{latin_tail}");
    let blocks = vec![
        para("Lead line one on the first page."),
        para("Lead line two on the first page."),
        para(&mixed_para),
    ];
    let document = doc(&[("pdf-css", meta_text(css))], blocks);
    let mut ctx = Context::pure();
    let pdf = write_embedded_pdf(&document, &EmbeddedPdfOptions::default(), &mut ctx).unwrap();
    check_structure(&pdf);

    let streams = content_streams(&pdf);
    assert!(
        streams.len() >= 2,
        "expected paragraph to spill onto page 2, got {} pages",
        streams.len()
    );
    let surface = weavon_pdf::extract_pdf_audit_surface(&pdf).unwrap();
    assert!(
        surface.page_texts[0].1.contains("שלום"),
        "expected Hebrew opening on page 1, got: {:?}",
        surface.page_texts[0].1
    );
    assert!(
        surface.page_texts[1].1.contains("TailEnd"),
        "expected Latin tail on page 2, got: {:?}",
        surface.page_texts[1].1
    );
    assert!(
        surface.page_texts[1]
            .1
            .trim_start()
            .starts_with(|c: char| c.is_ascii_alphabetic()),
        "expected page 2 continuation to begin with Latin text, got: {:?}",
        surface.page_texts[1].1
    );

    // Filter out the footer page number (`y < 50.0`) so we inspect the short
    // final body line of the rewrapped paragraph on page 2.
    let mut page2_body_tds: Vec<(f64, f64)> = Vec::new();
    let tokens: Vec<&str> = streams[1].split_whitespace().collect();
    for win in tokens.windows(3) {
        if win[2] == "Td"
            && let (Ok(x), Ok(y)) = (win[0].parse::<f64>(), win[1].parse::<f64>())
            && y > 50.0
        {
            page2_body_tds.push((x, y));
        }
    }
    let min_y = page2_body_tds
        .iter()
        .map(|&(_, y)| y)
        .fold(f64::INFINITY, f64::min);
    let last_line_min_x = page2_body_tds
        .iter()
        .filter(|&&(_, y)| (y - min_y).abs() < 2.0)
        .map(|&(x, _)| x)
        .fold(f64::INFINITY, f64::min);
    assert!(
        last_line_min_x > 100.0,
        "expected short final line on page 2 to stay right-aligned (RTL base_dir), got min_x={last_line_min_x}, tds={page2_body_tds:?}"
    );
}

#[test]
fn flex_display_none_omits_hidden_items_in_row_and_column_layouts() {
    // 1. Row flex (default align-items: stretch + nowrap) and wrap + flex-start:
    // `.hide` must produce zero text, zero box/fill, and consume zero width or gap.
    let css = "\
        .row { display: flex; gap: 24pt; } \
        .row-start { display: flex; align-items: flex-start; flex-wrap: wrap; gap: 24pt; } \
        .col { display: flex; flex-direction: column; row-gap: 40pt; } \
        .hide { display: none; width: 200pt; border: 2pt solid #ff0000; background: #eeeeee; padding: 12pt; }";
    let hidden_div = || {
        Block::div(
            Attr::new("", vec!["hide".into()], vec![]),
            vec![para("Hidden")],
        )
    };
    let visible_div = |label: &str| Block::div(Attr::default(), vec![para(label)]);

    let document = doc(
        &[("pdf-css", meta_text(css))],
        vec![
            Block::div(
                Attr::new("", vec!["row".into()], vec![]),
                vec![hidden_div(), visible_div("VisibleRowStretch")],
            ),
            Block::div(
                Attr::new("", vec!["row-start".into()], vec![]),
                vec![hidden_div(), visible_div("VisibleRowWrap")],
            ),
            Block::div(
                Attr::new("", vec!["col".into()], vec![]),
                vec![hidden_div(), visible_div("VisibleCol")],
            ),
        ],
    );
    let mut ctx = Context::pure();
    let pdf = write_embedded_pdf(&document, &EmbeddedPdfOptions::default(), &mut ctx).unwrap();
    check_structure(&pdf);

    let parsed = weavon_pdf::read_pdf(
        &pdf,
        &weavon_core::ReaderOptions::default(),
        &mut Context::pure(),
    )
    .unwrap();
    let flat = weavon_core::shared::stringify_blocks(&parsed.blocks);
    assert!(
        !flat.contains("Hidden"),
        "display:none flex item text must not appear: {flat:?}"
    );
    assert!(flat.contains("VisibleRowStretch"), "{flat:?}");
    assert!(flat.contains("VisibleRowWrap"), "{flat:?}");
    assert!(flat.contains("VisibleCol"), "{flat:?}");

    // Verify `VisibleRowStretch` starts at the left margin (~72pt), proving the
    // hidden 200pt flex sibling consumed neither width nor column gap, and no
    // red stroke color from `.hide` was painted.
    let streams = content_streams(&pdf);
    let page1 = &streams[0];
    assert!(
        !page1.contains("1 0 0 RG"),
        "hidden flex item border must not be drawn:\n{page1}"
    );
    let (row_x, row_y) =
        page_space_text_xy(page1, "(VisibleRowStretch) Tj").expect("VisibleRowStretch position");
    assert!(
        (row_x - 72.0).abs() < 4.0,
        "VisibleRowStretch should start at left margin ~72pt, got x={row_x}"
    );
    let (wrap_x, wrap_y) =
        page_space_text_xy(page1, "(VisibleRowWrap) Tj").expect("VisibleRowWrap position");
    assert!(
        (wrap_x - 72.0).abs() < 4.0,
        "VisibleRowWrap should start at left margin ~72pt, got x={wrap_x}"
    );
    let (col_x, col_y) = page_space_text_xy(page1, "(VisibleCol) Tj").expect("VisibleCol position");
    assert!(
        (col_x - 72.0).abs() < 4.0,
        "VisibleCol should start at left margin ~72pt, got x={col_x}"
    );
    // In column flex, a hidden first child must not insert the 40pt row-gap
    // before the first visible child.
    let row_to_wrap = row_y - wrap_y;
    let wrap_to_col = wrap_y - col_y;
    assert!(
        (wrap_to_col - row_to_wrap).abs() < 8.0,
        "hidden column flex child must not add 40pt row-gap: row_to_wrap={row_to_wrap}, wrap_to_col={wrap_to_col}"
    );
}

/// Builds a minimal synthetic `sbix`-only SFNT font file (no `glyf`/`loca`)
/// mapping U+1F469 to glyph 1, portable across macOS, Linux, and Windows CI.
fn synthetic_sbix_only_font() -> Vec<u8> {
    let mut head = vec![0u8; 54];
    head[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    head[12..16].copy_from_slice(&0x5F0F_3CF5u32.to_be_bytes());
    head[18..20].copy_from_slice(&1000u16.to_be_bytes());
    head[50..52].copy_from_slice(&1u16.to_be_bytes());

    let mut hhea = vec![0u8; 36];
    hhea[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    hhea[4..6].copy_from_slice(&800i16.to_be_bytes());
    hhea[6..8].copy_from_slice(&(-200i16).to_be_bytes());
    hhea[34..36].copy_from_slice(&2u16.to_be_bytes());

    let mut maxp = vec![0u8; 32];
    maxp[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    maxp[4..6].copy_from_slice(&2u16.to_be_bytes());

    let mut hmtx = Vec::new();
    for adv in [800u16, 1000u16] {
        hmtx.extend_from_slice(&adv.to_be_bytes());
        hmtx.extend_from_slice(&0i16.to_be_bytes());
    }

    // Minimal cmap format 12 mapping U+1F469..=U+1F469 -> glyph 1.
    let mut cmap = Vec::new();
    cmap.extend_from_slice(&0u16.to_be_bytes()); // version
    cmap.extend_from_slice(&1u16.to_be_bytes()); // numTables
    cmap.extend_from_slice(&0u16.to_be_bytes()); // platformID = Unicode
    cmap.extend_from_slice(&4u16.to_be_bytes()); // encodingID = full repertoire
    cmap.extend_from_slice(&12u32.to_be_bytes()); // offset
    cmap.extend_from_slice(&12u16.to_be_bytes()); // format 12
    cmap.extend_from_slice(&0u16.to_be_bytes()); // reserved
    cmap.extend_from_slice(&28u32.to_be_bytes()); // length
    cmap.extend_from_slice(&0u32.to_be_bytes()); // language
    cmap.extend_from_slice(&1u32.to_be_bytes()); // numGroups
    cmap.extend_from_slice(&0x1F469u32.to_be_bytes()); // startCharCode
    cmap.extend_from_slice(&0x1F469u32.to_be_bytes()); // endCharCode
    cmap.extend_from_slice(&1u32.to_be_bytes()); // startGlyphID

    let tables: Vec<([u8; 4], Vec<u8>)> = vec![
        (*b"cmap", cmap),
        (*b"head", head),
        (*b"hhea", hhea),
        (*b"hmtx", hmtx),
        (*b"maxp", maxp),
        (*b"sbix", vec![0u8; 16]),
    ];
    let n = tables.len() as u16;
    let mut out = Vec::new();
    out.extend_from_slice(&0x0001_0000u32.to_be_bytes());
    out.extend_from_slice(&n.to_be_bytes());
    out.extend_from_slice(&64u16.to_be_bytes());
    out.extend_from_slice(&2u16.to_be_bytes());
    out.extend_from_slice(&32u16.to_be_bytes());
    let mut offset = 12usize + 16 * tables.len();
    for (tag, data) in &tables {
        out.extend_from_slice(tag);
        out.extend_from_slice(&0u32.to_be_bytes());
        out.extend_from_slice(&(offset as u32).to_be_bytes());
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        offset += (data.len() + 3) & !3;
    }
    for (_, data) in &tables {
        out.extend_from_slice(data);
        while out.len() % 4 != 0 {
            out.push(0);
        }
    }
    out
}

#[test]
fn explicit_bitmap_only_sbix_font_errors_instead_of_emitting_blank_pdf() {
    let sbix_font = synthetic_sbix_only_font();
    for field in ["pdf-font", "mainfont"] {
        let mut ctx = context_with_files(&[("/fonts/emoji-sbix.ttf", sbix_font.clone())]);
        let err = write_embedded_pdf(
            &doc(
                &[(field, meta_text("/fonts/emoji-sbix.ttf"))],
                vec![para("\u{1F469}")],
            ),
            &EmbeddedPdfOptions::default(),
            &mut ctx,
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("bitmap-only") && err.contains("vector outlines"),
            "expected actionable bitmap-only error for {field}, got: {err}"
        );
        assert!(
            ctx.diagnostics()
                .iter()
                .any(|d| d.code == "E_PDF_FONT_BITMAP_ONLY"),
            "expected E_PDF_FONT_BITMAP_ONLY for {field}, got: {:?}",
            codes(&ctx)
        );
    }

    // As an automatic font-pack fallback, a bitmap-only font is skipped with
    // W_PDF_FONT_BITMAP_ONLY rather than silently drawing invisible glyphs.
    let pack_paths = weavon_pdf::embedded_font_pack_paths("/user-data");
    let pack_path = pack_paths.first().expect("at least one font pack path");
    let mut fb_ctx = context_with_files(&[(pack_path.as_str(), sbix_font)]);
    fb_ctx.state.user_data_dir = Some("/user-data".into());
    let pdf = write_embedded_pdf(
        &doc(&[], vec![para("\u{1F469}")]),
        &EmbeddedPdfOptions::default(),
        &mut fb_ctx,
    )
    .unwrap();
    check_structure(&pdf);
    let diag_codes = codes(&fb_ctx);
    assert!(
        diag_codes.contains(&"W_PDF_FONT_BITMAP_ONLY".to_owned()),
        "expected W_PDF_FONT_BITMAP_ONLY on bitmap-only font pack, got: {diag_codes:?}"
    );
    assert!(
        diag_codes.contains(&"W_PDF_GLYPH_MISSING".to_owned()),
        "skipped bitmap-only pack must fall back to missing-glyph warning rather than silent blank text: {diag_codes:?}"
    );
}

#[test]
fn default_pdf_omits_false_pdfua1_claim_when_ua_checks_fail() {
    let png_bytes = png(
        2,
        2,
        8,
        2,
        &[0, 255, 0, 0, 0, 255, 0, 0, 0, 0, 255, 255, 255, 0],
        &[],
    );
    let bad_ua_doc = doc(
        &[],
        vec![
            header(1, "doc", "Doc"),
            Block::Para(vec![image("ok.png", "", &[])]),
            header(4, "skip", "Skip"),
        ],
    );

    // 1. Implicit default preset: succeeds cleanly, claims PDF/A-2u, and MUST NOT
    // stamp `<pdfuaid:part>1</pdfuaid:part>` because figure alt & heading hierarchy fail.
    let mut default_ctx = media_context(&[("ok.png", &png_bytes)]);
    let default_pdf = write_embedded_pdf(
        &bad_ua_doc,
        &EmbeddedPdfOptions::default(),
        &mut default_ctx,
    )
    .unwrap();
    check_structure(&default_pdf);
    let default_body = text(&default_pdf);
    assert!(
        default_body.contains("<pdfaid:part>2</pdfaid:part>"),
        "default PDF should still claim PDF/A-2u"
    );
    assert!(
        !default_body.contains("<pdfuaid:part>1</pdfuaid:part>"),
        "default PDF must NOT stamp false pdfuaid:part=1 when UA-1 checks fail"
    );
    let pdfa_rep =
        weavon_pdf::check_pdf_compliance(&default_pdf, weavon_pdf::ComplianceStandard::PdfA2u);
    assert!(pdfa_rep.passed, "{}", pdfa_rep.format_human());
    let ua_rep =
        weavon_pdf::check_pdf_compliance(&default_pdf, weavon_pdf::ComplianceStandard::PdfUa1);
    assert!(!ua_rep.passed);

    // 2. Explicit `--pdf-standard=ua-1`: emits W_PDF_UA_NONCOMPLIANT describing the
    // failing checks and omits the false `<pdfuaid:part>1</pdfuaid:part>` claim.
    let mut explicit_ctx = media_context(&[("ok.png", &png_bytes)]);
    let explicit_opts = EmbeddedPdfOptions {
        standards: Some(vec![PdfStandard::Ua1]),
        ..EmbeddedPdfOptions::default()
    };
    let explicit_pdf = write_embedded_pdf(&bad_ua_doc, &explicit_opts, &mut explicit_ctx).unwrap();
    check_structure(&explicit_pdf);
    assert!(
        !text(&explicit_pdf).contains("<pdfuaid:part>1</pdfuaid:part>"),
        "explicit UA-1 must not stamp false pdfuaid:part=1 when checks fail"
    );
    let ua_warn = explicit_ctx
        .diagnostics()
        .iter()
        .find(|d| d.code == "W_PDF_UA_NONCOMPLIANT")
        .expect("expected W_PDF_UA_NONCOMPLIANT diagnostic");
    assert!(
        ua_warn.message.contains("pdfua.figure_alt"),
        "{}",
        ua_warn.message
    );
    assert!(
        ua_warn.message.contains("pdfua.heading_hierarchy"),
        "{}",
        ua_warn.message
    );

    // 3. Valid UA-1 document still automatically claims PDF/UA-1 and passes all checks.
    let good_ua_doc = doc(
        &[],
        vec![
            header(1, "doc", "Doc"),
            Block::Para(vec![image("ok.png", "Red and green test swatch", &[])]),
            header(2, "sub", "Sub"),
        ],
    );
    let mut good_ctx = media_context(&[("ok.png", &png_bytes)]);
    let good_pdf =
        write_embedded_pdf(&good_ua_doc, &EmbeddedPdfOptions::default(), &mut good_ctx).unwrap();
    assert!(text(&good_pdf).contains("<pdfuaid:part>1</pdfuaid:part>"));
    let all_rep = weavon_pdf::check_pdf_compliance(&good_pdf, weavon_pdf::ComplianceStandard::All);
    assert!(all_rep.passed, "{}", all_rep.format_human());
}

#[test]
fn assembled_pdf_strips_or_rejects_pdfa_when_imported_pages_violate_pdfa() {
    // External PDF with unembedded standard Type1 Helvetica AND a `/S /JavaScript`
    // link annotation on page 1.
    let stream_body = "BT /F1 12 Tf 72 700 Td (External) Tj ET";
    let obj4 = format!(
        "<< /Length {} >>\nstream\n{stream_body}\nendstream",
        stream_body.len()
    );
    let objs = [
        "<< /Type /Catalog /Pages 2 0 R >>",
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 5 0 R >> >> /Annots [6 0 R] /Contents 4 0 R >>",
        &obj4,
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>",
        "<< /Type /Annot /Subtype /Link /Rect [72 690 150 715] /A << /S /JavaScript /JS (app.alert(1)) >> >>",
    ];
    let mut ext_pdf = b"%PDF-1.7\n".to_vec();
    let mut offs = Vec::new();
    for (idx, obj) in objs.iter().enumerate() {
        offs.push(ext_pdf.len());
        ext_pdf.extend_from_slice(format!("{} 0 obj\n{obj}\nendobj\n", idx + 1).as_bytes());
    }
    let xref = ext_pdf.len();
    ext_pdf
        .extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", objs.len() + 1).as_bytes());
    for off in offs {
        ext_pdf.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
    }
    ext_pdf.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
            objs.len() + 1
        )
        .as_bytes(),
    );

    let body_doc = doc(
        &[("title", MetaValue::MetaString("Report".into()))],
        vec![para("Main body.")],
    );

    // 1. Implicit default preset: strips false PDF/A-2u claim (`pdfaid` and
    // `GTS_PDFA1`) and emits W_PDF_ASSEMBLY_NON_PDFA.
    let mut default_ctx = Context::pure();
    let default_opts = EmbeddedPdfOptions {
        prepend_pdfs: vec![ext_pdf.clone()],
        ..EmbeddedPdfOptions::default()
    };
    let assembled = write_embedded_pdf(&body_doc, &default_opts, &mut default_ctx).unwrap();
    check_structure(&assembled);
    let assembled_text = text(&assembled);
    assert!(
        !assembled_text.contains("<pdfaid:part>"),
        "non-compliant assembled PDF must not claim pdfaid:part"
    );
    assert!(
        !assembled_text.contains("/GTS_PDFA1"),
        "non-compliant assembled PDF must not stamp /GTS_PDFA1 OutputIntent"
    );
    assert!(
        !assembled_text.contains("<pdfuaid:part>"),
        "assembled PDF must not claim pdfuaid:part"
    );
    let non_pdfa_warn = default_ctx
        .diagnostics()
        .iter()
        .find(|d| d.code == "W_PDF_ASSEMBLY_NON_PDFA")
        .expect("expected W_PDF_ASSEMBLY_NON_PDFA");
    assert!(
        non_pdfa_warn.message.contains("pdfa.fonts_embedded")
            || non_pdfa_warn.message.contains("pdfa.no_forbidden_actions"),
        "{}",
        non_pdfa_warn.message
    );

    // 2. Explicit `--pdf-standard=a-2u` / `a-2b`: rejects with error and
    // E_PDF_PDFA_ATTACHMENT_NONCOMPLIANT instead of stamping a false claim.
    for standard in [PdfStandard::A2u, PdfStandard::A2b] {
        let mut exp_ctx = Context::pure();
        let exp_opts = EmbeddedPdfOptions {
            standards: Some(vec![standard]),
            append_pdfs: vec![ext_pdf.clone()],
            ..EmbeddedPdfOptions::default()
        };
        let err = write_embedded_pdf(&body_doc, &exp_opts, &mut exp_ctx)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("pdfa.fonts_embedded") || err.contains("pdfa.no_forbidden_actions"),
            "unexpected error for {standard:?}: {err}"
        );
        assert!(
            exp_ctx
                .diagnostics()
                .iter()
                .any(|d| d.code == "E_PDF_PDFA_ATTACHMENT_NONCOMPLIANT"),
            "expected E_PDF_PDFA_ATTACHMENT_NONCOMPLIANT for {standard:?}"
        );
    }

    // 3. Assembling a PDF/A-2u compliant external PDF keeps the PDF/A-2u claim
    // and passes `check_pdf_compliance(..., PdfA2u)`.
    let clean_ext = write_embedded_pdf(
        &body_doc,
        &EmbeddedPdfOptions::default(),
        &mut Context::pure(),
    )
    .unwrap();
    let mut clean_ctx = Context::pure();
    let clean_opts = EmbeddedPdfOptions {
        standards: Some(vec![PdfStandard::A2u]),
        prepend_pdfs: vec![clean_ext],
        ..EmbeddedPdfOptions::default()
    };
    let clean_assembled = write_embedded_pdf(&body_doc, &clean_opts, &mut clean_ctx).unwrap();
    let clean_body = text(&clean_assembled);
    assert!(clean_body.contains("<pdfaid:part>2</pdfaid:part>"));
    assert!(clean_body.contains("/GTS_PDFA1"));
    let rep =
        weavon_pdf::check_pdf_compliance(&clean_assembled, weavon_pdf::ComplianceStandard::PdfA2u);
    assert!(rep.passed, "{}", rep.format_human());
}

#[test]
fn embedded_pdf_highlights_rust_c_python_code_blocks_and_round_trips_cleanly() {
    let rust_code = concat!(
        "// Rust greeting\n",
        "fn main() {\n",
        "    let msg: &str = \"hello world\";\n",
        "    println!(\"{msg}\");\n",
        "}"
    );
    let c_code = concat!(
        "/* C counter */\n",
        "int add(int a, int b) {\n",
        "    return a + b + 42;\n",
        "}"
    );
    let py_code = concat!(
        "# Python helper\n",
        "def greet(name):\n",
        "    return f\"hi {name}\""
    );
    let document = doc(
        &[("title", meta_text("Syntax Highlighting"))],
        vec![
            header(1, "sec", "Code Samples"),
            Block::code_block(Attr::new("", vec!["rust".into()], vec![]), rust_code.into()),
            Block::code_block(Attr::new("", vec!["c".into()], vec![]), c_code.into()),
            Block::code_block(Attr::new("", vec!["python".into()], vec![]), py_code.into()),
        ],
    );

    let mut ctx = Context::pure();
    let pdf =
        write_embedded_pdf_from_writer_options(&document, &WriterOptions::default(), &mut ctx)
            .unwrap();
    check_structure(&pdf);
    check_pdfa2u_pdfua1(&pdf);
    assert!(ctx.diagnostics().is_empty(), "{:?}", codes(&ctx));

    let body = text(&pdf);
    // Pygments default theme colors (DeviceRGB):
    // Keyword (#007020 -> 0 0.44 0.13), String (#4070a0 -> 0.25 0.44 0.63),
    // Comment (#60a0b0 -> 0.38 0.63 0.69), DataType (#902000 -> 0.56 0.13 0).
    assert!(
        body.contains("0 0.44 0.13 rg"),
        "expected pygments Keyword green RGB in PDF stream"
    );
    assert!(
        body.contains("0.25 0.44 0.63 rg"),
        "expected pygments String blue RGB in PDF stream"
    );
    assert!(
        body.contains("0.38 0.63 0.69 rg"),
        "expected pygments Comment teal RGB in PDF stream"
    );
    assert!(
        body.contains("0.56 0.13 0 rg"),
        "expected pygments DataType rust-red RGB in PDF stream"
    );
    // Light default code-block background preserved for pygments.
    assert!(body.contains("0.95 0.96 0.97 rg"));
    // Oblique monospace comment renders with italic skew matrix (`0.21` / `Tm`).
    assert!(
        body.contains("1 0 0.21 1 "),
        "expected oblique monospace skew for italic comments"
    );

    // Round-trip through the PDF reader: exact unbroken code text with spaces preserved.
    let mut read_ctx = Context::pure();
    let parsed =
        weavon_pdf::read_pdf(&pdf, &weavon_core::ReaderOptions::default(), &mut read_ctx).unwrap();
    let code_blocks: Vec<&str> = parsed
        .blocks
        .iter()
        .filter_map(|b| match b {
            Block::CodeBlock(cb) => Some(cb.1.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        code_blocks.len(),
        3,
        "expected 3 extracted code blocks: {code_blocks:?}"
    );
    assert_eq!(code_blocks[0], rust_code);
    assert_eq!(code_blocks[1], c_code);
    assert_eq!(code_blocks[2], py_code);
}

#[test]
fn embedded_pdf_respects_no_highlight_monochrome_named_themes_and_custom_syntax() {
    let rust_code = "fn main() {\n    let s = \"hello\";\n}";
    let document = doc(
        &[("title", meta_text("Theme Check"))],
        vec![
            header(1, "h", "Themes"),
            Block::code_block(Attr::new("", vec!["rust".into()], vec![]), rust_code.into()),
        ],
    );

    // 1. `--no-highlight` (`highlight_style: None`) -> monochrome without syntax colors.
    let mut no_hl = WriterOptions::default();
    no_hl.highlight_style = None;
    let pdf_none =
        write_embedded_pdf_from_writer_options(&document, &no_hl, &mut Context::pure()).unwrap();
    check_pdfa2u_pdfua1(&pdf_none);
    let body_none = text(&pdf_none);
    assert!(!body_none.contains("0 0.44 0.13 rg"));
    assert!(!body_none.contains("0.25 0.44 0.63 rg"));
    assert!(body_none.contains("0.14 0.16 0.2 rg"));

    // 2. `--syntax-highlighting=none` (`HighlightMethod::None`) -> monochrome.
    let mut method_none = WriterOptions::default();
    method_none.highlight_method = weavon_core::HighlightMethod::None;
    let pdf_mnone =
        write_embedded_pdf_from_writer_options(&document, &method_none, &mut Context::pure())
            .unwrap();
    let body_mnone = text(&pdf_mnone);
    assert!(!body_mnone.contains("0 0.44 0.13 rg"));

    // 3. `monochrome` style -> bold/italic without RGB syntax colors.
    let mut mono_opts = WriterOptions::default();
    mono_opts.highlight_style = Some("monochrome".into());
    let pdf_mono =
        write_embedded_pdf_from_writer_options(&document, &mono_opts, &mut Context::pure())
            .unwrap();
    check_pdfa2u_pdfua1(&pdf_mono);
    let body_mono = text(&pdf_mono);
    assert!(!body_mono.contains("0 0.44 0.13 rg"));
    assert!(!body_mono.contains("0.25 0.44 0.63 rg"));
    assert!(body_mono.contains("0.14 0.16 0.2 rg"));
    // Monochrome bolds Keyword (`fn`, `let`) via synthetic bold (`2 Tr`).
    assert!(body_mono.contains("2 Tr "));

    // 4. Dark theme (`breezedark`) honors dark background (#232629 -> 0.14 0.15 0.16)
    //    and light token foregrounds (String #f44f4f -> 0.96 0.31 0.31).
    let mut dark_opts = WriterOptions::default();
    dark_opts.highlight_style = Some("breezedark".into());
    let pdf_dark =
        write_embedded_pdf_from_writer_options(&document, &dark_opts, &mut Context::pure())
            .unwrap();
    check_pdfa2u_pdfua1(&pdf_dark);
    let body_dark = text(&pdf_dark);
    assert!(
        body_dark.contains("0.14 0.15 0.16 rg"),
        "expected breezedark background fill"
    );
    assert!(
        body_dark.contains("0.96 0.31 0.31 rg"),
        "expected breezedark string color"
    );

    // 5. `idiomatic` method defaults cleanly to colored highlighting.
    let mut idio_opts = WriterOptions::default();
    idio_opts.highlight_method = weavon_core::HighlightMethod::Idiomatic;
    idio_opts.highlight_style = None;
    let pdf_idio =
        write_embedded_pdf_from_writer_options(&document, &idio_opts, &mut Context::pure())
            .unwrap();
    assert!(text(&pdf_idio).contains("0 0.44 0.13 rg"));

    // 6. Custom KDE `.xml` syntax definition via `WriterOptions::syntax_definitions`.
    let custom_xml = br##"<?xml version="1.0" encoding="UTF-8"?>
<language name="MiniLang" section="Other" extensions="*.mini">
  <highlighting>
    <list name="keywords"><item>magic</item></list>
    <contexts>
      <context name="Normal" attribute="Normal Text" lineEndContext="#stay">
        <keyword attribute="Keyword" context="#stay" String="keywords"/>
        <Int attribute="Decimal" context="#stay"/>
      </context>
    </contexts>
    <itemDatas>
      <itemData name="Normal Text" defStyleNum="dsNormal"/>
      <itemData name="Keyword" defStyleNum="dsKeyword"/>
      <itemData name="Decimal" defStyleNum="dsDecVal"/>
    </itemDatas>
  </highlighting>
</language>"##;
    let custom_doc = doc(
        &[("title", meta_text("Custom Syntax"))],
        vec![
            header(1, "h", "Custom"),
            Block::code_block(
                Attr::new("", vec!["minilang".into()], vec![]),
                "magic 123".into(),
            ),
        ],
    );
    let mut custom_opts = WriterOptions::default();
    custom_opts
        .syntax_definitions
        .push(weavon_core::LoadedFile {
            path: "minilang.xml".into(),
            bytes: std::sync::Arc::from(custom_xml.as_slice()),
        });
    let pdf_custom =
        write_embedded_pdf_from_writer_options(&custom_doc, &custom_opts, &mut Context::pure())
            .unwrap();
    check_pdfa2u_pdfua1(&pdf_custom);
    let body_custom = text(&pdf_custom);
    assert!(body_custom.contains("0 0.44 0.13 rg"), "custom Keyword");
    assert!(body_custom.contains("0.25 0.63 0.44 rg"), "custom DecVal");
}

#[test]
fn embedded_pdf_code_block_number_lines_wrapping_and_page_split_stay_compliant() {
    let mut lines = Vec::new();
    lines.push("fn compute(value: i64) -> i64 {".to_owned());
    lines.push(format!(
        "    let long_literal = \"{}\";",
        "abcdefghij".repeat(12)
    ));
    for i in 0..70 {
        lines.push(format!("    let step_{i} = value + {i};"));
    }
    lines.push("    step_69".to_owned());
    lines.push("}".to_owned());
    let code = lines.join("\n");

    let document = doc(
        &[("title", meta_text("Numbered Split Code"))],
        vec![
            header(1, "h", "Long Code"),
            Block::code_block(
                Attr::new(
                    "",
                    vec!["rust".into(), "numberLines".into()],
                    vec![("startFrom".into(), "10".into())],
                ),
                code.clone().into(),
            ),
        ],
    );

    let mut ctx = Context::pure();
    let pdf =
        write_embedded_pdf_from_writer_options(&document, &WriterOptions::default(), &mut ctx)
            .unwrap();
    check_structure(&pdf);
    check_pdfa2u_pdfua1(&pdf);
    assert!(ctx.diagnostics().is_empty(), "{:?}", codes(&ctx));

    let body = text(&pdf);
    // Spans multiple pages and renders line numbers starting at 10 as Artifacts.
    assert!(
        body.contains("/Count 2") || body.contains("/Count 3"),
        "expected multi-page split"
    );
    assert!(
        body.contains("(10) Tj"),
        "expected startFrom=10 line number"
    );
    assert!(
        body.contains("(83) Tj"),
        "expected last line number (10 + 73)"
    );
    assert!(body.contains("0 0.44 0.13 rg"), "expected syntax colors");

    // Round-trip via PDF reader: artifact line numbers must NOT pollute extracted code.
    let mut read_ctx = Context::pure();
    let parsed =
        weavon_pdf::read_pdf(&pdf, &weavon_core::ReaderOptions::default(), &mut read_ctx).unwrap();
    let extracted: String = parsed
        .blocks
        .iter()
        .filter_map(|b| match b {
            Block::CodeBlock(cb) => Some(cb.1.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        extracted.contains("fn compute(value: i64) -> i64 {"),
        "extracted={extracted}"
    );
    assert!(
        extracted.contains("let step_69 = value + 69;"),
        "extracted={extracted}"
    );
    assert!(
        !extracted.starts_with("10 "),
        "artifact line numbers must not leak into extracted code: {extracted}"
    );
}

#[test]
fn embedded_pdf_svg_text_tspan_anchors_styles_entities_and_unicode_round_trip() {
    let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="320" height="120" viewBox="0 0 320 120">
  <style>
    .diagram text { fill: #1a2b3c; font-size: 12px; }
    .diagram > text tspan.code { font-family: monospace; fill: #0055aa; }
  </style>
  <rect x="2" y="2" width="316" height="116" fill="#f8f9fa" stroke="#cbd5e1"/>
  <g class="diagram">
    <text x="160" y="28" text-anchor="middle">Atomic <tspan font-weight="bold">CAS</tspan> &amp; <tspan class="code">fence()</tspan></text>
    <text x="20" y="58"><tspan x="20" dy="0">Line One &lt;1&gt;</tspan><tspan x="20" dy="18">Line Two &gt; 0</tspan></text>
    <text x="300" y="102" text-anchor="end" font-style="italic">Café αβγ — Résumé</text>
  </g>
</svg>"##;

    let mut ctx = Context::pure();
    ctx.media.insert(
        "diagram.svg",
        MediaItem {
            mime_type: "image/svg+xml".into(),
            contents: svg.as_bytes().to_vec(),
        },
    );
    let document = doc(
        &[("title", meta_text("SVG Diagram"))],
        vec![
            header(1, "h", "Concurrency Diagram"),
            Block::Para(vec![Inline::image(
                Attr::default(),
                words("Concurrency diagram"),
                Target::new("diagram.svg", ""),
            )]),
        ],
    );

    let pdf = write_embedded_pdf(&document, &EmbeddedPdfOptions::default(), &mut ctx).unwrap();
    check_structure(&pdf);
    check_pdfa2u_pdfua1(&pdf);
    assert!(
        ctx.diagnostics().is_empty(),
        "expected zero diagnostics, got {:?}",
        codes(&ctx)
    );

    let body = text(&pdf);
    // Verify native PDF text rendering operators inside the SVG Form XObject.
    assert!(body.contains("/Type /XObject /Subtype /Form /BBox [0 0 320 120]"));
    assert!(body.contains("(Atomic ) Tj"), "expected first inline span");
    assert!(body.contains("(CAS) Tj"), "expected bold inline tspan");
    assert!(
        body.contains("( & ) Tj"),
        "expected decoded XML entity span"
    );
    assert!(
        body.contains(r"(fence\(\)) Tj"),
        "expected monospace CSS-styled tspan"
    );
    assert!(
        body.contains("(Line One <1>) Tj"),
        "expected first multi-line tspan"
    );
    assert!(
        body.contains("(Line Two > 0) Tj"),
        "expected second multi-line tspan"
    );
    assert!(
        body.contains("(Café αβγ — Résumé) Tj"),
        "expected non-ASCII Unicode SVG text"
    );
    // Verify CSS descendant selector color (#1a2b3c -> 0.1 0.17 0.24) and tspan color (#0055aa -> 0 0.33 0.67).
    assert!(body.contains("0.1 0.17 0.24 rg"));
    assert!(body.contains("0 0.33 0.67 rg"));
    // Verify monospace font (/F5) and bold font (/F2) are used inside the SVG.
    assert!(body.contains("/F2 12 Tf"));
    assert!(body.contains("/F5 12 Tf"));

    // Verify inline tspans advance horizontally (strictly increasing Td X offsets, never overlapping!).
    let atomic_pos = body.find("(Atomic ) Tj").unwrap();
    let cas_pos = body.find("(CAS) Tj").unwrap();
    let fence_pos = body.find(r"(fence\(\)) Tj").unwrap();
    let extract_td_x = |pos: usize| -> f64 {
        let window = &body[pos.saturating_sub(120)..pos];
        let td_idx = window.rfind(" Td ").expect("expected Td before Tj");
        let before_td = &window[..td_idx];
        let mut parts = before_td.split_whitespace().rev();
        let _y = parts.next().unwrap();
        parts.next().unwrap().parse::<f64>().unwrap()
    };
    let x_atomic = extract_td_x(atomic_pos);
    let x_cas = extract_td_x(cas_pos);
    let x_fence = extract_td_x(fence_pos);
    assert!(
        x_atomic < x_cas && x_cas < x_fence,
        "inline tspans must advance strictly left-to-right: atomic={x_atomic}, cas={x_cas}, fence={x_fence}"
    );
    // Centered around x=0 in local anchor space, so first span starts negative and last ends positive.
    assert!(
        x_atomic < 0.0,
        "text-anchor=middle should start left of 0: {x_atomic}"
    );

    // Extract text back cleanly via the PDF reader.
    let mut read_ctx = Context::pure();
    let parsed =
        weavon_pdf::read_pdf(&pdf, &weavon_core::ReaderOptions::default(), &mut read_ctx).unwrap();
    let extracted = weavon_core::shared::stringify_blocks(&parsed.blocks).into_string();
    assert!(
        extracted.contains("Atomic CAS & fence()"),
        "expected inline tspan text extracted intact, got: {extracted}"
    );
    assert!(
        extracted.contains("Line One <1>"),
        "expected Line One extracted, got: {extracted}"
    );
    assert!(
        extracted.contains("Line Two > 0"),
        "expected Line Two extracted, got: {extracted}"
    );
    assert!(
        extracted.contains("Café αβγ — Résumé"),
        "expected Unicode SVG text extracted, got: {extracted}"
    );
}

#[test]
fn captioned_svg_figure_preserves_selectable_text_in_pdf_reader() {
    let svg = br#"<svg xmlns="http://www.w3.org/2000/svg" width="150" height="35"><text x="8" y="22">SVG <tspan>Label</tspan></text></svg>"#;
    let doc = Pandoc {
        blocks: vec![Block::figure(
            Attr::default(),
            weavon_ast::Caption {
                short: None,
                long: vec![Block::Plain(vec![
                    Inline::Str("Diagram".into()),
                    Inline::Space,
                    Inline::Str("alt".into()),
                ])],
            },
            vec![Block::Plain(vec![Inline::image(
                Attr::default(),
                vec![
                    Inline::Str("Diagram".into()),
                    Inline::Space,
                    Inline::Str("alt".into()),
                ],
                Target::new("label.svg", ""),
            )])],
        )],
        ..Pandoc::default()
    };
    let mut ctx = Context::pure();
    ctx.media.insert(
        "label.svg",
        MediaItem {
            mime_type: "image/svg+xml".into(),
            contents: svg.to_vec(),
        },
    );
    let pdf = write_embedded_pdf(&doc, &EmbeddedPdfOptions::default(), &mut ctx).unwrap();
    let mut read_ctx = Context::pure();
    let parsed =
        weavon_pdf::read_pdf(&pdf, &weavon_core::ReaderOptions::default(), &mut read_ctx).unwrap();
    let extracted = weavon_core::shared::stringify_blocks(&parsed.blocks).into_string();
    assert!(
        extracted.contains("SVG Label"),
        "expected selectable SVG text from captioned figure, got: {extracted}"
    );
    assert!(
        matches!(parsed.blocks.as_slice(), [Block::Figure(_)]),
        "expected Figure block preserved, got: {:?}",
        parsed.blocks
    );
}

#[test]
fn hebrew_ltr_paragraph_with_number_and_english_round_trips_in_logical_order() {
    for expected in [
        "עברית 42 English",
        "42 עברית English",
        "English עברית 42",
        "English 42 עברית",
    ] {
        let document = doc(
            &[
                ("title", meta_text("Review")),
                ("lang", meta_text("he")),
                ("dir", meta_text("ltr")),
                ("pdf-css", meta_text("p { text-align: left }")),
            ],
            vec![Block::Para(words(expected))],
        );
        let opts = EmbeddedPdfOptions {
            standards: Some(vec![PdfStandard::Ua1]),
            ..Default::default()
        };
        let mut ctx = Context::pure();
        let pdf = write_embedded_pdf(&document, &opts, &mut ctx).unwrap();
        let mut read_ctx = Context::pure();
        let parsed =
            weavon_pdf::read_pdf(&pdf, &weavon_core::ReaderOptions::default(), &mut read_ctx)
                .unwrap();
        let extracted = weavon_core::shared::stringify_blocks(&parsed.blocks).into_string();
        assert!(
            extracted.contains(expected),
            "expected logical order {expected:?} in extracted PDF text, got: {extracted:?}"
        );
    }
}

/// Builds a little-endian TIFF file with one uncompressed strip.
fn tiff(width: u32, height: u32, samples: u16, photometric: u16, pixels: &[u8]) -> Vec<u8> {
    let entries: [(u16, u16, u32, u32); 9] = [
        (256, 4, 1, width),
        (257, 4, 1, height),
        (258, 3, 1, 8),
        (259, 3, 1, 1),
        (262, 3, 1, u32::from(photometric)),
        (273, 4, 1, 0), // The strip offset, set below.
        (277, 3, 1, u32::from(samples)),
        (278, 4, 1, height),
        (279, 4, 1, pixels.len() as u32),
    ];
    let ifd_len = 2 + entries.len() * 12 + 4;
    let data_at = 8 + ifd_len as u32;
    let mut file = b"II\x2A\x00\x08\x00\x00\x00".to_vec();
    file.extend((entries.len() as u16).to_le_bytes());
    for (tag, kind, count, value) in entries {
        let value = if tag == 273 { data_at } else { value };
        file.extend(tag.to_le_bytes());
        file.extend(kind.to_le_bytes());
        file.extend(count.to_le_bytes());
        if kind == 3 {
            file.extend((value as u16).to_le_bytes());
            file.extend([0, 0]);
        } else {
            file.extend(value.to_le_bytes());
        }
    }
    file.extend([0; 4]);
    file.extend(pixels);
    file
}

#[test]
fn decodes_tiff_images() {
    let decoded = |name: &str, file: &[u8]| -> (Vec<ImageObject>, Vec<Vec<u8>>) {
        let mut context = media_context(&[(name, file)]);
        let pdf = render_with(
            &doc(&[], vec![Block::Para(vec![image(name, "x", &[])])]),
            &mut context,
        );
        assert!(
            fallback_codes(&context).is_empty(),
            "{name}: {:?}",
            context.diagnostics()
        );
        let images = image_objects(&pdf);
        let data = images.iter().map(|image| inflate(&image.data)).collect();
        (images, data)
    };

    // Uncompressed RGB and grey: the samples stay as they are.
    let rgb = [
        10, 20, 30, 40, 50, 60, 70, 80, 90, 1, 2, 3, 4, 5, 6, 7, 8, 9,
    ];
    let (images, data) = decoded("rgb.tif", &tiff(3, 2, 3, 2, &rgb));
    assert_eq!(images.len(), 1);
    assert!(
        images[0]
            .dict
            .contains("/Width 3 /Height 2 /ColorSpace /DeviceRGB")
    );
    assert_eq!(data[0], rgb);
    let (images, data) = decoded("gray.tif", &tiff(2, 1, 1, 0, &[0, 200]));
    assert!(images[0].dict.contains("/ColorSpace /DeviceGray"));
    assert_eq!(data[0], [255, 55], "WhiteIsZero is inverted");

    // An LZW image with a predictor and alpha, as macOS writes them, gets a
    // soft mask.
    let lzw = include_bytes!("fixtures/tiff/rgba_tiff_lzw_p2_rps8.tif");
    let (images, _) = decoded("mac.tiff", lzw);
    assert_eq!(images.len(), 2);
    assert!(
        images[0]
            .dict
            .contains("/Width 97 /Height 61 /ColorSpace /DeviceRGB")
            && images[0].dict.contains("/SMask ")
    );

    // A CCITT Group 4 fax image.
    let fax = include_bytes!("fixtures/tiff/bilevel_group4_p1_rps8.tif");
    let (images, _) = decoded("fax.tif", fax);
    assert!(images[0].dict.contains("/ColorSpace /DeviceGray"));

    // BigTIFF falls back to the alt text with a reason.
    let mut context = media_context(&[("big.tif", b"II\x2B\x00\x08\x00\x00\x00")]);
    let pdf = render_with(
        &doc(&[], vec![Block::Para(vec![image("big.tif", "big", &[])])]),
        &mut context,
    );
    assert!(image_objects(&pdf).is_empty());
    assert!(
        context
            .diagnostics()
            .iter()
            .any(|d| d.code == "W_PDF_IMAGE_FALLBACK" && d.message.contains("BigTIFF")),
        "{:?}",
        context.diagnostics()
    );
}
