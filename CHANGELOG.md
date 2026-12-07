# Changelog

This file records each notable change to Weavon. The version numbers follow
[Semantic Versioning](https://semver.org/).

## [Unreleased]

### Embedded PDF engine

- A TIFF image with more than an eighth of its rows without data falls back
  to the alt text with `W_PDF_IMAGE_FALLBACK` instead of showing a mostly
  blank image, and the TIFF decoder checks the size of its source data
  against the decoding budget of the image before it decodes. A small file
  that only claims a large image now stops early.
- Read the colors of a TIFF palette image whose color map has more entries
  than its bit depth needs, as tifffile writes for 4-bit images, the way
  Pillow reads them.

## [0.3.1-tiff.1] - 2026-12-07

A prerelease of the fork danzig666/weavon.

### Embedded PDF engine

- Show TIFF images, such as the scans and macOS screenshots that Word files
  often hold, instead of their alt text. The engine reads the first page of
  a TIFF file: strips or tiles, chunky or planar samples, both byte orders,
  uncompressed, LZW, Deflate, PackBits, CCITT (Modified Huffman, T.4 and
  T.6) and JPEG data, the horizontal and floating-point predictors, and
  bilevel, grey, palette, RGB and CMYK images with 1 to 16 bits or 32-bit
  float samples and straight or premultiplied alpha. BigTIFF, old-style
  JPEG, uncompressed YCbCr and CIE Lab TIFF images still fall back to the
  alt text with `W_PDF_IMAGE_FALLBACK`.
- Show every image of a document with many large images at full
  resolution. The image limits of a document now grow with the size of its
  image files and count the data stored in the PDF rather than the decoded
  pixels, and one image may hold 128 MiB of pixels before it is scaled down
  (32 MiB before). A small file that claims a huge image, a decompression
  bomb, still falls back with `W_PDF_IMAGE_FALLBACK`.

## [0.3.0] - 2026-12-07

This release moves compatibility mode to Pandoc 3.14, adds major embedded PDF,
PDF reading, document workflow, and legacy filter features, hardens
multilingual, CLI, and security behavior, lowers the minimum Rust version to
1.88, and finishes with faster conversions and a smaller single binary.
Measured results are in [the benchmark tables](docs/BENCHMARKS.md#weavon-v030).

### Pandoc 3.14 compatibility

- Target Pandoc 3.14 in compatibility mode. `pandoc --version` prints
  `pandoc 3.14`, and `PANDOC_VERSION` is 3.14. `--compat=pandoc-3.13` stays
  as an alias of `--compat=pandoc-3.14`, so v0.2.0 scripts keep working.
- Match 66,073 of 66,119 non-skipped baseline units of Pandoc 3.14
  (99.93%). Of these, 65,958 units are byte-identical. The other 46 units
  differ on purpose, and the conformance harness shows 0 regressions.
- Support the `PANDOC_DATA_DIRS` lookup order for templates, filters,
  defaults, metadata, reference documents, and CSL styles.
- Follow the Pandoc 3.14 changes in readers, writers, and highlighting. Some
  examples are deferred LaTeX footnotes in tables and captions, CommonMark
  math comments, XLSX number formats and rich text, PPTX groups and SmartArt,
  and CSV syntax highlighting.
- Support the TeX math commands `\less`, `\greater`, and `\tag*{...}` (matching
  Pandoc 3.14 in MathML, OMML, and HTML, and rendering unparenthesized equation
  numbers in `--docx-live-fields` labeled `#eq:` blocks). The embedded PDF engine
  draws `\cdot` with a fallback glyph when the font has none.
- Match Pandoc 3.14 across chained Markdown abbreviations (`vs. Mr. Jones`),
  smart quotes after abbreviations (`C.E.O.'s`), trailing two-space hard line
  breaks in tight list items, all 39 DocBook raw HTML block tags, pipe table
  math/HTML preservation, and nested strikeout/subscript runs.
- Match Pandoc 3.14 in RST nested emphasis (`*a **b** c*`), standalone LaTeX
  `babel` `provide=*` across all 41 Babel-provided languages (including `ja`,
  `zh`, `ko`, `ar`, `he`, `ru`, and `uk`), Haskell and JavaScript/TypeScript
  syntax highlighting classes, Japanese DOCX `<w:t>` run splitting, AsciiDoc
  table width rounding and example lists, Org headerless tables, and `man` /
  MediaWiki raw-inline spacing.
- Match Pandoc in the DOCX reader so that a heading and a leading metadata
  paragraph keep their edge spaces and line breaks, and an empty heading
  stays. An empty heading takes an identifier, so the identifiers of later
  headings and the links to them now match. Native mode still trims them.
- Keep DOCX code blocks and block quotes inside list items, and continue a
  list correctly after them.

### Embedded PDF

- Support CSS Paged Media with `@page`, `break-inside`, `target-counter`,
  and flexbox.
- Break lines with the Knuth-Plass algorithm, hyphenate words, and apply
  microtypography.
- Read TrueType and OpenType font collections (`.ttc`, `.otc`, `ttcf`
  versions 1.0 and 2.0) in `weavon-font`. `Collection` lists the faces and
  selects a face by weight, slope and width. `Face::parse_index` and
  `FaceData::new_index` read one face. `Face::standalone_sfnt` extracts one
  face as a standalone font, with valid table checksums and
  `head.checkSumAdjustment`. `Face::cid_system_info` reads the `ROS`
  (Registry, Ordering and Supplement) of a CID-keyed CFF font. A damaged
  `ttcf` 2.0 header or CFF charset range gives an error.
- Accept font collections for `mainfont`, `monofont`, `CJKmainfont` and
  `pdf-font`. Add `#N` to a path to select face N, for example
  `-V mainfont=/fonts/msyh.ttc#1`. Without an index, `mainfont` uses the
  regular face and the real bold face of the collection.
- Embed CID-keyed CFF fonts (for example Hiragino and Noto Sans CJK). The
  glyphs go into the PDF by CID, from the charset of the font. The
  `/CIDSystemInfo` of the PDF gives the `ROS` of the font. A bold face comes
  only from the file of the selected `mainfont`.
- Permit the font files that the command line names under `--sandbox`. This
  includes a `-V` or `-M` value (also from a defaults file) of `mainfont`,
  `monofont`, `CJKmainfont`, or `pdf-font`, and the font packs of the user
  data folder. A font path in the metadata of the document stays blocked.
  Only the font loader reads these files through `Host::read_font`, so an
  image or an include that names one stays blocked. A font pack reads only
  when it stays in the font pack folder after resolving links.
- Add PDF assembly with `--pdf-prepend` and `--pdf-append`, watermarks with
  `--pdf-watermark`, and Bates numbers with `--pdf-bates`.
- Add `weavon redact --verify`, which checks that the redacted text is gone.
- Run built-in structural compliance checks for PDF/A-2u and PDF/UA-1 with
  `--pdf-check` (does not replace external validators such as veraPDF).
- Accept `-V pdf-max-pages=N`, with a cap of 10,000 pages.
- Fix tables with code, lists, and row spans, the table of contents,
  numbering, abstracts, captions, landscape pages, paper sizes, SVG
  clipping, and Typst table cell placement.
- Render colored syntax highlighting inside embedded PDF code blocks using the
  active highlight style and custom `--syntax-definition` files (while
  respecting `--no-highlight` and `monochrome` styles, PDF/A-2u color spaces,
  and PDF/UA-1 tagging).
- Harden SVG `<text>` and `<tspan>` rendering in embedded PDF with multi-span
  horizontal positioning, `text-anchor` alignment, whitespace preservation, and
  selectable Unicode text extraction.
- Propagate PDF/UA `/O /Layout /WritingMode` (`/RlTb` and `/LrTb`) between the
  embedded PDF writer and PDF reader so mixed RTL and LTR paragraphs keep exact
  logical reading order regardless of CSS text alignment.
- Read untagged and academic PDF files by their layout, with headings,
  columns, lists, tables, and footnotes.

### Document workflows

- Write live Word citation and cross-reference fields with
  `--docx-live-fields`. Round trip CriticMarkup between Markdown and Word
  tracked changes and comments.
- Import pages exported from Notion and Confluence, and normalize Google Docs
  HTML. Optimize build assets with `--optimize-assets`.
- Draw native data charts with `x_charts`. Add Mermaid ER, class, state, and
  Gantt diagrams to `x_diagrams`.
- Add `weavon merge` for mail merge from a template and rows of data.
- Add structured loss reports with `--loss-report` and `weavon audit`.
- Keep a persistent `.weavon-cache` for incremental builds, and scroll the
  editor and `weavon preview` together in both directions.
- Record the source span of each block and of key inlines (links, images,
  code, math, emphasis) in the Markdown, CommonMark, LaTeX, HTML and Typst
  readers. The spans are in a side table, so the AST, its JSON form and
  conversions without spans do not change. `weavon lint` and `weavon lsp`
  use the spans for exact ranges of findings, the outline, definitions and
  hover, in each of these formats.
- A `W005` or `W009` finding has the range of the link destination or the
  citation key, so the LSP quick fix replaces only that text.
- Support `syntax-definitions` in `weavon.yaml` book configs, include syntax
  highlighting CSS and responsive `.columns` / `.column` flexbox CSS in HTML
  books, resolve cross-chapter `@sec:` and `#id` targets in multi-file and
  book-project `weavon lint` runs, and format Markdown grid tables containing
  code blocks cleanly in `weavon fmt` and `weavon fmt --check`.
- In native mode, read the output of a JSON filter that uses
  `pandoc-api-version` 1.22 by removing `Null` blocks and converting
  implicit figures into `Figure` blocks. Pass `--filter-api=1.22` (or set
  `filter-api` in `weavon.yaml`) to also write `pandoc-api-version` 1.22.2.1
  JSON to external, WebAssembly, and Lua `run_json_filter` filters,
  downgrading every `Figure` block across the document and exposing
  `PANDOC_API_VERSION=1.22.2.1` and `PANDOC_VERSION=2.19.2`. Give a clear
  error for another unsupported version, hint `--filter-api=1.22` when a
  filter fails with a version mismatch, and give a filter the
  `PANDOC_API_VERSION` variable. Explain a failed `must_be_at_least` check
  of a Lua filter. Compatibility mode keeps the messages and options of
  Pandoc.

### C ABI, bindings, and distribution

- Add `weavon_convert_ex` with the `WeavonConvertOptions` struct. Initialize
  the struct with `weavon_convert_options_default`.
- Add cancel tokens (`weavon_cancel_token_new`, `weavon_cancel_token_cancel`,
  `weavon_cancel_token_is_cancelled`, `weavon_cancel_token_free`), timeouts
  with `timeout_ms`, and the status codes 5 (`WEAVON_ERR_CANCELLED`) and 6
  (`WEAVON_ERR_TIMEOUT`). Add `weavon_list_input_formats` and
  `weavon_list_output_formats`.
- End a text fragment with one trailing newline in each interface, as the
  command line does.
- Add `timeout_ms` to the Python package, with `WeavonCancelledError` and
  `WeavonTimeoutError` in both the `ctypes` and the PyO3 backends.
- Add `ResultCode.CANCELLED` (5) and `ResultCode.TIMEOUT` (6) to the Node.js
  package, and export the AST types and builders as `weavon/ast`.
- Expose the structured Pandoc warning log in WebAssembly and Node.js through
  the additive `weavon_wasm_convert_with_log` / `convertWithLog` API (leaving
  existing `convert()` output unchanged), and wire common Pandoc options
  (`html_math_method`, `toc`, `number_sections`, `shift_heading_level_by`,
  `wrap`, `metadata`, `variables`, `highlight_style`, and related writer flags)
  into `weavon-wasm` and `bindings/node`.
- Build Linux PyPI wheels against `manylinux_2_28` (for RHEL/Rocky/Alma 9 and
  Amazon Linux 2023 compatibility) alongside a source distribution (`sdist`).
- Publish prebuilt static Linux musl binaries (`x86_64-unknown-linux-musl`
  and `aarch64-unknown-linux-musl`) and prebuilt C ABI library archives.
- Publish the workspace crates on crates.io, so `cargo install weavon-cli`
  works. Source installs skip Zopfli compression unless `WEAVON_ZOPFLI=1` is
  set, so they build fast.
- Lower the minimum supported Rust version (MSRV) from 1.99 to 1.88 across
  all 61 workspace crates, WebAssembly, and Python and Node.js native
  bindings.

### Command line

- Group the commands in `weavon --help`. `weavon help convert` and
  `weavon convert --help` explain the conversion options, and
  `weavon --help-all` prints every native and Pandoc option.
- Suggest the nearest command, option, format, or extension after a typing
  error.
- Write `weavon build` output into `dist/` when no `--output-dir` is given.
  The input walk skips the output folder, earlier Weavon output folders, and
  the `dist`, `target`, and `node_modules` folders, so `weavon build .` never
  reads its own output.
- Read `pdf-css` from the book subfolder and accept `--toc=false` in book
  builds.
- Add proxy support and `--from DIR` offline installation for
  `weavon setup --fonts`.
- Pandoc compatibility mode stays unchanged by these changes.

### Security, multilingual support, and bug fixes

- Harden multilingual and complex-script handling across CJK, Korean NFC and
  NFD, Arabic, Persian, Urdu, and Hebrew RTL, Thai, Devanagari, Vietnamese,
  Romanian, Cyrillic, Greek, and emoji ZWJ sequences across readers, writers,
  font shaping, and embedded PDF layout.
- Enforce `--sandbox` for Typst `#include`, `#import`, and `#read`, and for
  Org `#+INCLUDE:`.
- Fix a crash in `weavon lsp` and `weavon mcp` on an unfinished `.bib`
  entry.
- Fix a panic in the RST reader on a trailing backslash.
- Reject deeply nested Org and RST lists quickly, instead of a scan that
  takes quadratic time.
- Handle macOS APFS `ENOATTR` errors cleanly when reading compressed system
  files.
- Validate the arguments of `weavon mcp` tools strictly, and log the root
  folder and the authentication state of `weavon mcp --http`.
- Detect short lossless `VP8L` WebP images under 30 bytes in `weavon-archive`
  (#23), update cached PPTX media entries when native mode rasterizes reused
  SVG slides to PNG (#24), and project PDF linear gradient bands in gradient
  space under non-conformal transforms (#25).
- Close gaps in `weavon redact`, configuration trust, server binding,
  diagnostics, and `weavon merge` that a security review found.

### Speed and binary size

- Make the hot paths faster in the Markdown, CommonMark, HTML, and LaTeX
  readers and writers, the Pandoc JSON codec, the syntax highlighter, and
  the DOCX reader. JSON input that is already canonical passes through with
  one validation pass.
- Reduce the stripped macOS ARM64 `dist` binary from 9,256,784 bytes
  (9.26 MB) in v0.2.0 to 8,995,752 bytes (9.00 MB), a 2.8% drop even after
  adding embedded PDF syntax highlighting, SVG text hardening, and WebAssembly
  log support.
- Split hot code and cold code into 10 internal crates, so that the hot code
  compiles for speed and the cold code compiles for size. The
  [architecture decision record](docs/ARCHITECTURE.md#adr-hot-and-cold-split-crates)
  explains the split and the plan to remove it.
- Compact cold tables, share one sort routine for cold call sites, discard
  unused unwind data on Linux, and use smaller linker settings on Windows.

### Contributors

Thanks to @MedicV2 (PRs #9 to #19), @Felix2180 (PR #20), @OnurrUgur
(PRs #23 to #25), and @tomscytale (PR #1) for their pull requests in this
release, and thanks to everyone who reported issues.

## [0.2.0] - 2026-12-04

### Wave 2. Compatibility and shared code

- Reuse Unicode general category tables across the workspace. Use Weavon's
  own XML and ZIP parsers in document conversion and its JSON codec in the
  CLI paths that used `serde_json`.
- Match more Pandoc 3.13 cases for defaults files, structured logs, metadata,
  Markdown tables, and EPUB chapter templates. See the
  [closed cases](docs/ISSUES.md).
- Route sandboxed Lua file access through the host and bound Lua
  execution. Add `Host::fetch` for bounded HTTP requests and support
  extraction of the main article from a web page.

### Wave 3. Embedded PDF and Office files

- Extend `--pdf-engine=embedded` with subset Unicode fonts, line breaking,
  bidirectional text, math, and vector images. The engine writes tagged PDF
  and can declare PDF/A-2u and PDF/UA-1 in its metadata.
- Add the `weavon-font` and `weavon-vector` crates. Render supported SVG
  artwork in PDF and rasterize SVG where the output format requires pixels.
- Warn when the embedded engine cannot render a raw LaTeX construct. Use
  `--pdf-fallback=document` to report that the document needs an external
  engine. Convert with an external engine for content such as TikZ.
- Preserve source package parts during native DOCX-to-DOCX and
  PPTX-to-PPTX conversions. Unchanged packages can make a lossless round
  trip. Edited parts can require regeneration.
- Improve reading order and table recovery in born-digital PDFs.

### Wave 4. Filters and native bindings

- Accept `--filter FILE.wasm` in native mode. `weavon-wasm-filter` runs
  reactor modules and WASI Preview 1 command modules with limits on memory,
  instructions, and output. The interpreter blocks access to host files
  and sockets.
- Add PyO3 and Node-API modules for in-process conversion and document tree
  filters. The native modules have their own Cargo manifests. The registry
  workflows build Python wheels with the C library and bundle WebAssembly
  for npm.
- Allow explicitly configured native HTTP services to run sandboxed Lua
  filters. Keep filter limits in the conversion context.

### Wave 5. Editor and publishing tools

- Add `weavon mcp` for the Model Context Protocol, `weavon lsp` for the
  Language Server Protocol, and `weavon preview` for a local server that
  reloads the document when it changes.
- Add `weavon extract` for Markdown, JSON, or chunks. Connect an external
  optical character recognition tool to extract text from scanned PDF pages.
- Add `weavon redact` for selected sensitive data and metadata.
  Add `weavon git-setup` to configure text diffs for Office and PDF files.
- Include tables from CSV, TSV, XLSX, and JSON through `x_include`.
  Select columns, ranges, or JSON values at build time.
- Build PDF, EPUB, DOCX, and HTML books from one project file. Optionally
  write an HTML search index. Reuse compiled templates across book builds.
- Add starter templates for papers, résumés, books, slides, invoices,
  and reports.

### Wave 6. Conversion performance and release

- Load abbreviations and translations only when the conversion needs them.
  Reduce work in the DOCX reader and the syntax highlighter.
- On Apple Silicon ARM64 with macOS, the stripped `dist` binary is
  9,256,784 bytes (9.26 MB, 8.83 MiB). It is 120,736 bytes smaller than
  the v0.1.0 binary in this comparison. It links only to
  `/usr/lib/libSystem.B.dylib` on macOS.
- On the quiet 1 MB workloads, median conversion times are 15.3x to 49.7x
  as fast as Pandoc 3.13. See [the benchmark tables](docs/BENCHMARKS.md#weavon-v020)
  for times, memory use, and the v0.1.0 comparison.
- Match 65,891 of 65,937 Pandoc 3.13 baseline units (99.93%). The other
  46 units differ on purpose.
- Set the project site to [weavon.org](https://weavon.org/). Install with
  `curl -fsSL https://weavon.org/install.sh | sh`. The workspace, bindings,
  package manifests, and VS Code extension use version `0.2.0`.

## [0.1.0] - 2026-12-02

This is the first release of Weavon, a Rust document converter that is
compatible with Pandoc 3.13. Every result in this section is a measured
result of `v0.1.0`.

### Project name

The project changed its name from Randoc to Weavon before the first release.
The crates, the program, the C, WebAssembly, Python, and Node interfaces, the
configuration files, and the environment variables now use the names
`weavon`, `Weavon`, and `WEAVON_*`. The repository is
<https://github.com/weavon/weavon>.

### Installation and distribution

- On macOS and Linux, one command installs Weavon.
  `curl -fsSL https://weavon.org/install.sh | sh` detects the
  operating system and the processor, downloads the matching archive from
  the GitHub Release, checks its SHA-256 checksum, and installs `weavon`
  into `~/.local/bin`. With `--as-pandoc` the script also makes a `pandoc`
  link to `weavon`, and `--uninstall` removes both.
- On Windows, `irm https://weavon.org/install.ps1 | iex` does
  the same job. The script works in Windows PowerShell 5.1 and in
  PowerShell 7, checks the SHA-256 checksum, installs `weavon.exe`, and
  adds its folder to the user `PATH` one time.
- Rust users can install with
  `cargo binstall --git https://github.com/weavon/weavon weavon-cli`,
  because the crate metadata points to the release archives.
- GitHub Actions users can install Weavon on Linux, macOS, and Windows
  runners with `weavon/weavon@v0.1.0` and optional `as-pandoc: true`.
- Each GitHub Release has archives for 5 targets, a `.sha256` file for each
  archive, and a `SHA256SUMS.txt` file that holds all the checksums. The
  `publish.yml` workflow publishes the Python package, the npm package, the
  crates, and the VS Code extension as separate opt-in jobs using Trusted
  Publishing where supported.
- The published container image (`ghcr.io/weavon/weavon`) copies the `dist`
  release binary (`panic = "abort"`, exit code 62 on an internal error, so
  run long-lived servers with `--restart` or behind a supervisor). Building
  from source with `docker build --build-arg WEAVON_SOURCE=source .` uses
  `--profile dist-lib` (`panic = "unwind"`) so `weavon server` catches
  unexpected panics in process and returns HTTP 500 without restarting.

### Command-line tools

- `weavon init` writes a starter `weavon.yaml` with three profiles named
  `web`, `pdf`, and `llm`. If a `weavon.yaml` is already present, the
  command leaves it alone unless you add `--force`.
- `weavon setup` turns on drop-in mode. With `--as-pandoc` it makes a
  `pandoc` link to `weavon`, and on Windows that link is a hard link or a
  copy. With `--unlink` it removes the `pandoc` link, but only when the
  link points to `weavon`. With no flag it prints the drop-in status and
  the commands for drop-in mode and shell completions.
- Compat mode reads `init` and `setup` as input file names, as Pandoc does,
  so `pandoc init` still converts a file called `init`.
- `weavon completions bash|zsh|fish|powershell` prints a completion script
  for the subcommands, the options, the input and output formats, and the
  PDF engines. Weavon builds these scripts from its own option tables, and
  `weavon completions --help` shows the install command for each shell.
- `weavon doctor` reports on the `pandoc` program on the `PATH`. It tells
  you whether `pandoc` is Weavon in drop-in mode, another program, or
  missing, and it gives a hint for each case. `weavon doctor --json` adds
  the fields `pandoc_on_path` and `pandoc_is_weavon`.
- `weavon --help` starts with quick start examples and a list of the
  commands. `weavon --compat=pandoc-3.13 --help` and `pandoc --help` keep
  the help text of Pandoc 3.13.

### Formats and features

- Weavon reads all 52 input formats and writes all 77 output formats of
  Pandoc 3.13, with all 90 extensions.
- Lua 5.4.8 filters, custom readers, and custom writers run with LPeg 1.1.0,
  and all 468 names of the Pandoc 3.13 Lua interface are available.
- JSON filters work.
- Citations follow CSL 1.0.2. Weavon includes its own default style and
  locales, so `--citeproc` works without `--csl`.
- PDF output goes through the 15 external engines of `--pdf-engine`.
- `--embed-resources` and `--self-contained` embed resources in HTML output.
- Code highlighting covers all 194 of 194 Pandoc 3.13 built-in languages,
  combining 62 KDE language definitions (plus the shared Alerts helper) and
  132 original Rust definitions embedded in `clean-syntaxes.zlib`, with 0
  differences across 13,986 replay cases.
- The conversion server runs as `weavon server`, `weavon-server`, or
  `pandoc-server`, over HTTP or as a CGI program (`pandoc-server.cgi`).
- Weavon runs as `pandoc` through a link, and the first line of `--version`
  is then `pandoc 3.13`.

### Native mode and developer workflows

These features follow [ADR 34](docs/ADR.md#adr-34-developer-wishlist-native-extensions-spanned-diagnostics-llmrag-ingestion-and-semantic-diff).
Each feature that a user can see is active only in native mode. Compat mode,
which `--compat=pandoc-3.13` or the program name `pandoc` selects, keeps the
behavior of Pandoc 3.13.

- Weavon has two modes. `CompatMode` selects compat mode or native mode
  before Weavon reads a defaults file, and each extension that exists only
  in native mode has the prefix `x_`.
- The AST and core crates hold the foundations, which are the Myers
  semantic diff, `SourceMap` and `SpanTable` source spans, SARIF 2.1.0
  diagnostics, `CancelToken`, the input format sniffer, and
  `weavon::Pipeline`.
- Native subcommands cover `weavon init`, `weavon setup`, `weavon build`,
  `weavon watch`, `weavon chunk`, `weavon diff`, `weavon lint`,
  `weavon fmt`, `weavon inspect`, `weavon doctor`, `weavon completions`,
  and `weavon server`.
- Weavon finds the project configuration in `weavon.yaml` and applies named
  profiles with `--profile`. `--print-config` prints each value and where it
  came from. Keys that run programs or write files need `--trust-config`.
- Batch conversion runs in parallel (`weavon build`, `--output-dir`, `-j`).
  Weavon also sniffs the format of standard input, gives "did you mean?"
  hints, and supports `--diagnostics=human|json|sarif`.
- LLM and RAG ingestion uses `--main-content`, `--clean`, `--base-url`,
  `-t llm-markdown`, `weavon chunk`, and `--emit-llms-txt`.
- `weavon diff` writes DOCX redlines as native `<w:ins>` and `<w:del>`
  tracked changes, and it also writes CriticMarkup, HTML, Markdown, JSON, or
  PDF redlines.
- The `-f obsidian` preset turns on `x_callouts`, `x_alerts`, `x_embeds`,
  `x_block_refs`, and `x_tags`. Callouts become canonical HTML5 and DOCX
  callouts, and 5 static site writers are new (`docusaurus-mdx` with
  `x_mdx_safe`, `mkdocs-md`, `hugo-md`, `starlight-md`, and `myst-md`).
- `x_include` transcludes files. It stays inside the project root and stops
  at cycles and at a size budget.
- `x_crossref` numbers figures, tables, equations, listings, and sections
  before `--citeproc` runs.
- `x_diagrams` draws Mermaid flowcharts and sequence diagrams, Graphviz DOT,
  and D2 as SVG with pure-Rust renderers and a content-hash cache.
- Citation lockfiles are new.
  `--resolve-citations=off|lockfile|update` resolves `doi:`, `arxiv:`,
  `pmid:`, and `isbn:` keys through `weavon-citations.lock.json`, and the
  `lockfile` mode makes no network request.
- DOCX, EPUB, ODT, and PPTX output is byte-identical on each run when
  `SOURCE_DATE_EPOCH` is set.
- `--preserve-yaml-types` keeps the source text of a YAML scalar, so `3.10`
  stays `3.10`.
- Native mode handles more XLSX and PPTX input. The XLSX reader
  resolves absolute part paths (from `openpyxl` and `pandas`) and joins
  rich-text runs, and the PPTX reader reads the shapes inside group shapes.
- `weavon watch` converts again when a file that the conversion reads
  changes. With `--sandbox` it watches only the input files and
  `weavon.yaml`. It writes the output to a new temporary file and then
  renames that file.

### Embedding, sandbox, and limits

These features start Phase 3 of [`docs/VISION.md`](docs/VISION.md).

- The `weavon-c` crate provides a C ABI (`cdylib` and `staticlib`) with the
  header `include/weavon.h`. Its functions are `weavon_convert`,
  `weavon_diff`, `weavon_chunk`, `weavon_lint`, `weavon_result_free`, and a
  version function. Each call runs with `PureHost::sandboxed()` (no files, no
  network, and no processes), with 64 MiB input and output limits, on its own
  thread with an 8 MiB stack. A panic gives `WEAVON_ERR_PANIC`.
  `weavon_result_free` takes a pointer to the result and clears it, so a
  second call does nothing.
- The `weavon` crate has Cargo features. The default feature `all-formats`
  turns on `format-markdown`, `format-html`, `format-latex`,
  `format-office`, `format-epub`, `format-xml`, `format-academic`,
  `format-wiki`, `format-markup`, and `citeproc`.
- The workers of `weavon build` share file bytes and parsed bibliographies
  through `weavon::cache::BatchCache`. The cache keeps only regular files, at
  most 16 MiB for each file and 512 MiB in total. Each worker has its own
  working directory and environment (`ScopedNativeHost`).
- `PolicyHost` in `weavon-core` lets an embedder limit a host to read roots,
  write roots, a URL host allow list, and a process allow list.
- Lua filters have a deadline and a cancel hook.
- `Limits::max_macro_expansions` limits LaTeX macro expansion. The default
  stays 1,000,000, and the error code is `E_LATEX_MACRO_LIMIT`.
- `x_diagrams` SVGs go into the media bag for DOCX, ODT, PPTX, and EPUB
  output, and text writers keep `data:` URI images.

### Embedded PDF engine and native server

These features start Phase 4 of [`docs/VISION.md`](docs/VISION.md).

- An embedded PDF 1.7 engine in pure Rust is available as
  `--pdf-engine=embedded` in native mode. It writes the PDF directly from
  the document tree. Because it needs no TeX Live and runs no external
  program, it works with `--sandbox` and with an empty `PATH`. The crate has
  `#![forbid(unsafe_code)]`. The engine writes `/Outlines` bookmarks,
  internal and external links, tables with repeated header rows, code
  blocks, callouts, footnotes, and page numbers. It uses the standard PDF
  fonts Helvetica and Courier with the WinAnsi encoding, so it embeds no
  font data. With `SOURCE_DATE_EPOCH` set, the PDF bytes are the same on
  each run. Raw LaTeX gives the warning `W_PDF_UNSUPPORTED_RAW_LATEX`.
- `weavon diff old.md new.md -o redline.pdf` writes a PDF redline that draws
  insertions and deletions as colored, underlined, and struck-through text.
- `weavon-server` and `weavon-c` write PDF inside the process. In native
  mode, `weavon_convert` with the output format `pdf` uses the embedded
  engine.
- `weavon server` and `weavon-server` have native routes. `GET /healthz`
  gives the health state, and `GET /metrics` gives Prometheus counters
  (`weavon_requests_total`, `weavon_conversions_total`,
  `weavon_errors_total`, `weavon_timeouts_total`, and `weavon_in_flight`).
  `POST /v1/convert`, `/v1/diff`, `/v1/chunk`, and `/v1/lint` take the raw
  request body, with no JSON wrapper and no Base64, and give the raw output
  bytes. `/v1/convert?to=pdf` and `/v1/diff` with `"to": "pdf"` write PDF.
  Each error has a JSON body, and `weavon server --help` lists these routes.
  `--compat=pandoc-3.13` turns them off.
- Server conversions stop cooperatively. Each conversion job has a
  `CancelToken`, which the server cancels when the request deadline passes
  or when the server stops. The long loops in the PDF layout, the semantic
  diff, and the chunker check the token.
- `pandoc-server`, `pandoc-server.cgi`, and `--compat=pandoc-3.13` keep the
  routes, the bytes, and the help text of Pandoc 3.13.

### Images, accessible PDF, SVG math, and WebAssembly

These features continue Phase 4 of [`docs/VISION.md`](docs/VISION.md).

- The embedded PDF engine compresses its content streams with Flate. The
  compressed bytes depend only on the input, so `SOURCE_DATE_EPOCH` output
  stays the same on each run.
- The embedded PDF engine embeds images. A JPEG file goes into the PDF
  without change. A PNG file is decoded, and its transparent pixels go into
  a `/SMask` soft mask. The `width` and `height` attributes set the size. An
  image that the engine cannot read gives the warning
  `W_PDF_IMAGE_FALLBACK`, and the PDF shows the alt text instead. Limits on
  pixels, decoded bytes, image count, and decode attempts keep broken or
  very large images from using too much memory.
- Each embedded PDF carries `PDF/UA` tags for accessibility. The file has a
  structure tree with headings, paragraphs, lists, tables, links, notes, and
  figures with alt text, an XMP metadata stream, and the document language.
  Page numbers, rules, and repeated table headers are artifacts.
- In native mode, HTML conversion can turn TeX math into SVG, so the HTML
  needs no MathJax. You can ask for it with `--math-svg`,
  `--math-method=svg` (with `mathsvg` as an alias), `html-math-method: svg`
  (or `mathsvg`) in a defaults file, `math=svg` on the server, or
  `"math": "svg"` in WASM. `--compat=pandoc-3.13` refuses these options.
- The WebAssembly crate `weavon-wasm` comes with an ESM wrapper
  (`crates/weavon-wasm/js/weavon.mjs`, with TypeScript types) that gives
  `convert`, `convertBytes`, `diff`, `chunk`, `lint`, and `sniffFormat`.
  Each call runs in a sandbox with no files, no network, and no processes.
  With the tuned `dist` profile, the core bundle for Markdown and HTML is
  4,415,781 bytes raw (4.21 MiB) and 1,952,445 bytes (1.86 MiB) gzipped,
  converting 100 KB Markdown to HTML in 9.62 ms and 100 KB CommonMark to
  HTML in 6.48 ms in Node.js v22.23.2. Adding `--features pdf` (PDF writer
  and PDF reader) gives 4,899,614 bytes raw (4.67 MiB) and 2,133,909 bytes
  (2.04 MiB) gzipped. The `dist-wasm` profile shrinks the core bundle to
  1,798,658 bytes (1.72 MiB) gzipped at 1.42x slower speed, so the website
  playground and Node bindings keep `dist`.

### PDF input, bindings, and editor plugins

- The opt-in Cargo feature `reader-pdf` reads born-digital PDF files
  (`weavon_pdf::read_pdf`). The reader parses PDF 1.0 to 1.7, with classic
  cross-reference tables, cross-reference streams, and object streams. A
  tagged PDF gives its blocks from the structure tree, and an untagged page
  gives headings, paragraphs, lists, tables, and code blocks from the
  layout.
- A page with images and no text can go to an OCR engine through the
  `PdfPageFallback` hook (`read_pdf_with_fallback`). With no hook, the page
  gives the warning `W_PDF_SCANNED_PAGE_NEEDS_OCR`.
- The PDF reader limits its work on hostile input on each surface, even when
  the caller sets no deadline. Budgets for each document limit the content
  tokens, the lexed content bytes, the form XObject runs, the kept text, the
  text runs, the decoded stream bytes, the parse work, the font work, and
  the text of the `/ToUnicode` CMaps. A page or a document above a budget
  gives the warning `W_PDF_PAGE_TRUNCATED`, and the reader keeps the text
  before the limit.
- PDF input is a native feature. `--compat=pandoc-3.13` gives the error of
  Pandoc 3.13 for `-f pdf`, `-f PDF`, and `-f pdf+smart` on the command
  line, the server, the C ABI, WASM, Python, and Node.
- The Python package in `bindings/python` calls the C ABI through `ctypes`,
  with no subprocess and no dependency. It gives `convert`, `diff`, `chunk`,
  `lint`, a typed Pandoc AST, `walk` for filters written in Python, and a
  drop-in `pypandoc` module, and each error that it raises is a
  `WeavonError`.
- The Node package in `bindings/node` runs the `dist` WebAssembly module
  inside the process, with no subprocess and no npm dependency. It gives the
  same operations, a typed AST with builders, `walk`, `transform`,
  TypeScript types, and the `weavon/vite` plugin for Vite and Rollup. A
  panic traps inside the WebAssembly instance while the Node process
  continues, and the Vite plugin resets automatically.
- Editor and repository integrations ship in `plugins/vscode` (VS Code
  extension), `plugins/weavon.nvim` (Neovim plugin), and `.pre-commit-hooks.yaml`
  (`weavon-lint`, `weavon-fmt`, and `weavon-fmt-write`).
- CI tests the installers, the ecosystem suites, the Python package with
  `weavon-c`, both WASM bundles, the Node package and Vite plugin, and the
  VS Code extension.

### Panics, binary size, and performance

All size and speed optimizations keep `--compat=pandoc-3.13` output
byte-equal to Pandoc 3.13.

- The `dist` CLI profile sets `panic = "abort"`, removes unwind tables and
  landing pads (saving about 2.2 MB), tunes `opt-level = "s"` on the 11 hot
  crates with `opt-level = 3` on `zlib-rs`, and targets
  `MACOSX_DEPLOYMENT_TARGET=12.0` on macOS. The panic hook prints a
  diagnostic and exits with code 62 on an internal error, while Lua errors
  never unwind Rust frames.
- The `dist-lib` profile inherits `dist` and keeps `panic = "unwind"` for
  the C ABI (`weavon-c`), Python bindings (`bindings/python`), and
  source-built Docker images (`docker build --build-arg WEAVON_SOURCE=source .`),
  and can also be used for `weavon server` builds that prefer in-process
  `catch_unwind` HTTP 500 recovery over supervisor restarts (see
  [`docs/SERVER.md`](docs/SERVER.md)).
- The stripped ARM64 `dist` binary is 9,377,504 bytes (8.94 MiB, 9.38 MB),
  and the shipped ARM64 binary before `strip` is 9,432,128 bytes (9.43 MB).
  The stripped binary is 20.8 times smaller than Pandoc 3.13 (195.35 MB),
  18.6% smaller than Carta 0.0.16 binary alone (11.52 MB), and 42.7% smaller
  than Carta plus its required `syntax/` directory (16.37 MB).
- Compact 32-byte AST nodes using `CompactString` cut allocation overhead
  and peak memory across readers and writers. Embedded syntax definitions,
  CSL styles, CSL locales, and templates stay compressed in the binary and
  decompress on first use.
- On a quiet Apple M1 (21 interleaved `posix_spawn` runs, all 11 outputs
  byte-equal to Pandoc 3.13), Weavon beats Pandoc 3.13 by 16.8x to 46.1x in
  wall time and 4.2x to 17.5x in peak RSS, beats Carta 0.0.16 on all 11
  cases in speed (1.13x to 1.77x faster default, 1.22x to 1.67x with
  `--mathml`) and peak RSS (1.04x to 3.66x lower), and beats ferrodoc 1.0.1
  on all 10 supported cases in speed (1.20x to 3.82x faster) and peak RSS
  (1.04x to 3.00x lower). Cold start (`--version`) takes 2.65 ms and
  2.5 MiB RSS. Five-run interleaved peak RSS medians confirm Weavon uses the
  least memory on the three tightest cases as well.
- [`docs/BENCHMARKS.md`](docs/BENCHMARKS.md) gives the method, medians,
  instruction counts, commands, and raw data.

### Compatibility results

- In the conformance harness, 65,891 of 65,937 units are equal (99.93%), with
  0 regressions.
- In the Pandoc 3.13 test suite, 2,228 of 2,231 tests pass. The 3 failures are
  the GPL shell completion scripts.
- In the real-document corpus, 690 of 690 units are equal.
- In the server parity suite, 25 of 25 groups are equal over HTTP and CGI
  (50 of 50 checks).
- In the full server matrix, 67,813 of 67,828 units are equal over HTTP and
  CGI (99.98%). The 15 other units differ on purpose, as rows I-JSON-01,
  I-SERVER-04, and I-CLI-09 of `docs/ISSUES.md` explain.

### Known differences

Some formats, options, and default data give different results from Pandoc
3.13. The [README](README.md) lists the differences that users can see, and
[`docs/ISSUES.md`](docs/ISSUES.md) lists all known differences.

[0.3.1-tiff.1]: https://github.com/danzig666/weavon/releases/tag/v0.3.1-tiff.1
[0.3.0]: https://github.com/weavon/weavon/releases/tag/v0.3.0
[0.2.0]: https://github.com/weavon/weavon/releases/tag/v0.2.0
[0.1.0]: https://github.com/weavon/weavon/releases/tag/v0.1.0
