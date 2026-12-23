# rustyprint

rustyprint turns HTML and CSS into PDF. It is written in Rust with a layout engine of its own, and needs no browser, no external runtime and no network access.

- **HTML:** the elements of the HTML5 specification, rendered as static, paginated PDF, plus static SVG images (`<img>`, `<object>`, `<embed>`, inline `<svg>`, and CSS images; see [SVG images](#svg-images)).
- **CSS:** the properties, selectors, at-rules and values of the MDN CSS reference that apply to HTML, including flexbox, grid, multi-column, tables, floats, positioning, paged media (`@page`, margin boxes, running headers, page counters), web fonts, variable and color fonts, transforms, filters and masks.
- **Coverage:** of the 1,080 elements and CSS features tracked, 1,049 are complete and the other 31 work in part, with their gaps listed.
- **Deterministic:** the same input always gives a byte-identical PDF.
- **Built for untrusted input:** nothing is fetched from the network unless you allow the host, and every render runs within limits on size, page count and time.

The trackers ([html-elements.md](html-elements.md) and the `css-*.md` files) list the status of every element and CSS feature, with notes on what is missing, and [progress.html](progress.html) summarises them. [plan.md](plan.md) is the plan and records which milestone the work is on.

| Use it as | Get it |
| --- | --- |
| [A command-line tool](#use-the-command-line) | An archive from the [Releases page](https://github.com/vryan95/rustyprint/releases), or `cargo install` |
| [An HTTP service](#run-the-http-service) | `docker run -p 8080:8080 ghcr.io/vryan95/rustyprint-server` |
| [A Ruby gem](#use-it-from-ruby) | `gem install rustyprint` |
| [A NuGet package](#use-it-from-net) | `dotnet add package Rustyprint` |
| [An npm package](#use-it-from-nodejs) | `npm install rustyprint` |
| [A Rust library](#use-it-from-rust) | A Git dependency |
| [A C library](#use-it-from-c) | An archive from the [Releases page](https://github.com/vryan95/rustyprint/releases) |

## Install

Each release on the [Releases page](https://github.com/vryan95/rustyprint/releases) has the program ready to run, for Linux, macOS and Windows on x64 and arm64:

| Platform | Archive |
| --- | --- |
| Linux (glibc 2.17 or newer) | `rustyprint-<version>-x86_64-unknown-linux-gnu.tar.gz`, `…-aarch64-unknown-linux-gnu.tar.gz` |
| Linux, static (Alpine and other musl distributions) | `rustyprint-<version>-x86_64-unknown-linux-musl.tar.gz`, `…-aarch64-unknown-linux-musl.tar.gz` |
| macOS | `rustyprint-<version>-aarch64-apple-darwin.tar.gz` (Apple silicon), `…-x86_64-apple-darwin.tar.gz` (Intel) |
| Windows | `rustyprint-<version>-x86_64-pc-windows-msvc.zip`, `…-aarch64-pc-windows-msvc.zip` |

Each archive holds the program, a single file with the fonts it needs built in, with the README and the licenses. `SHA256SUMS` lists the checksums of every archive.

Or build it from source, with Rust 1.98 or newer ([rustup.rs](https://rustup.rs)):

```sh
git clone https://github.com/vryan95/rustyprint.git
cd rustyprint
cargo build --release
```

The program is `target/release/rustyprint` (`rustyprint.exe` on Windows), a single file with the fonts it needs built in. Copy it anywhere on your `PATH`, or install it into Cargo's bin directory with:

```sh
cargo install --path crates/rustyprint-cli
```

## Use the command line

Render a file:

```sh
rustyprint invoice.html -o invoice.pdf
```

Images, stylesheets and fonts the HTML refers to by relative or root-relative URL are read from the HTML file's directory: `img/logo.png` and `/img/logo.png` are both `img/logo.png` there.

Choose the page and margins, which follow the CSS `margin` shorthand:

```sh
rustyprint report.html -o report.pdf --page-size Letter --landscape --margin "15mm 20mm"
```

Read the HTML from standard input and write the PDF to standard output with `-`:

```sh
cat page.html | rustyprint - -o - > page.pdf
```

HTML from standard input has no directory, so it reads no local files unless you give it some:

```sh
generate-invoice | rustyprint - -o invoice.pdf --assets ./templates --asset logo.png=./brand/logo-2026.png
```

`--asset NAME=FILE` serves a file under the name the HTML uses, such as `<img src="logo.png">`, and can be repeated.

### Options

| Option | What it does |
| --- | --- |
| `-o, --output FILE` | The PDF to write, or `-` for standard output. Required. |
| `--page-size SIZE` | `A3`, `A4`, `A5`, `Letter` or `Legal`. Default `A4`. A document's own `@page { size }` rule takes precedence. |
| `--landscape` | Turns the page so it is wider than it is tall. |
| `--margin MARGIN` | One to four lengths, as in CSS: `2cm`, `15mm 20mm`, `0.5in 1in 0.5in 1in`. Units: `px`, `mm`, `cm`, `in`, `pt`. Default `2cm`. |
| `--title TITLE` | The PDF's title. Defaults to the document's `<title>`. |
| `--css FILE` | A stylesheet applied after the document's own. |
| `--assets DIR` | The directory relative and root-relative URLs resolve against. Defaults to the input file's directory. |
| `--asset NAME=FILE` | A file the document refers to as `NAME`. Repeatable. |
| `--allow-host HOST` | A host that absolute `https` URLs may be fetched from, such as `cdn.example.com` or `*.example.com`. Repeatable. Redirects must stay on allowed hosts. |
| `--allow-http` | Also fetch plain `http` URLs from the allowed hosts. |
| `--svg-vector-only` | Refuse SVG features that require rasterisation (and embedded rasters inside SVGs) with a warning instead of drawing them to pixels. |
| `--report FILE` | Write a JSON report of warnings and SVG pixel fallback totals to `FILE`. |
| `--options FILE` | Options as JSON (below). The other flags override what it sets. |
| `--fail-on-warnings` | Fail, without writing the PDF, if there are any warnings. |

Run `rustyprint --help` for the full list.

### Options as JSON

`--options` takes the same JSON options the HTTP service and the Ruby, .NET and Node.js packages take. [schema/render-options.schema.json](schema/render-options.schema.json) describes every field. All fields are optional:

```json
{
  "page_size": "A4",
  "landscape": false,
  "margin": "15mm",
  "title": "Invoice 42",
  "stylesheet": "body { font-family: sans-serif }",
  "remote": { "allowed_hosts": ["cdn.example.com"] },
  "limits": { "max_pages": 50, "timeout_ms": 10000 }
}
```

`page_size` also takes an exact size, such as `{ "width": "100mm", "height": "150mm" }`.

### Remote images and stylesheets

By default rustyprint never touches the network: absolute `http` and `https` URLs are skipped with a warning. Allow each host to fetch from, including the hosts that redirects lead to:

```sh
rustyprint invoice.html -o invoice.pdf \
  --allow-host app.example.com \
  --allow-host storage.example.net
```

Each fetch is limited to 10 seconds and 10 MB, with at most 5 redirects and 100 fetches per document. The `remote` JSON option changes these limits.

### Limits

Every render runs within limits, so a hostile or broken document cannot run forever or exhaust memory. Change them with the `limits` JSON option. Exceeding a document limit fails the render; exceeding an image or SVG limit skips that image or SVG (or placement) with a warning naming the limit while the rest of the document renders.

| Limit | Default | JSON field |
| --- | --- | --- |
| HTML size | 20 MB | `max_input_bytes` |
| DOM nodes | 500,000 | `max_nodes` |
| Element nesting depth | 512 | `max_depth` |
| Pages | 2,000 | `max_pages` |
| Image size (larger images are skipped with a warning) | 100 megapixels | `max_image_pixels` |
| Cumulative SVG source bytes across distinct SVGs | 8 MiB (8,388,608) | `max_svg_bytes` |
| Nesting depth within a single SVG (hard-capped at 256 internally) | 256 | `max_svg_depth` |
| Cumulative XML elements across distinct SVGs | 100,000 | `max_svg_elements` |
| Cumulative elements instantiated via `<use>` across distinct SVGs | 100,000 | `max_svg_use_elements` |
| Cumulative SVG path segments | 2,000,000 | `max_svg_path_segments` |
| Cumulative SVG glyphs | 500,000 | `max_svg_glyphs` |
| Cumulative pixels drawn for SVGs that fall back to pixels and embedded rasters inside SVGs | 64 megapixels | `max_svg_pixels` |
| Time | 60 seconds | `timeout_ms` (`null` for no limit) |

### Warnings and exit codes

Problems that do not stop the render, such as unknown CSS or an image that cannot be loaded, are printed to standard error as warnings, and the PDF is still written. With `--fail-on-warnings` they fail the run instead.

| Exit code | Meaning |
| --- | --- |
| 0 | The PDF was written |
| 1 | A file could not be read or written |
| 2 | The arguments or options are invalid |
| 3 | The document exceeds a limit |
| 4 | Rendering took longer than the deadline |
| 5 | There were warnings, with `--fail-on-warnings` |
| 70 | An internal error in rustyprint |

## Run the HTTP service

`rustyprint-server` serves the same renderer over HTTP. Each release publishes it as a container image for `linux/amd64` and `linux/arm64`:

```sh
docker run -p 8080:8080 ghcr.io/vryan95/rustyprint-server:latest
```

Send the HTML as JSON, with the same options as `--options` takes, or as `multipart/form-data` with the files it refers to:

```sh
curl -H 'Content-Type: application/json' \
  -d '{"html": "<h1>Hello</h1>", "options": {"page_size": "A4", "margin": "15mm"}}' \
  -o hello.pdf http://localhost:8080/v1/pdf

curl -F index.html=@invoice.html -F img/logo.png=@brand/logo.png -o invoice.pdf http://localhost:8080/v1/pdf
```

The response is the PDF, with the warnings in its headers. [crates/rustyprint-server/README.md](crates/rustyprint-server/README.md) is the API reference: both request formats, the response headers, the errors, the metrics, and the environment variables that configure the server and set what requests may do.

## Use it from Ruby

The `rustyprint` gem, for Ruby 3.2 and newer, with the native library built into a gem for each platform. In Rails it adds `render pdf:` to controllers.

```ruby
output = Rustyprint.render(html, page_size: "A4", margin: "15mm",
                                 assets: { "logo.png" => Pathname("app/assets/images/logo.png") })
File.binwrite("invoice.pdf", output.pdf)
```

Install it with `gem install rustyprint`, or add `gem "rustyprint"` to your Gemfile. [bindings/ruby/README.md](bindings/ruby/README.md) describes the options, errors and Rails support, and [demos/rails](demos/rails) is a Rails app that uses it.

## Use it from .NET

The `Rustyprint` NuGet package, for .NET 8 and newer, with the native library for every platform inside it.

```csharp
var options = new RenderOptions { PageSize = PageSize.A4, Margin = "15mm" };
options.Assets.AddFile("logo.png", "wwwroot/logo.png");
RenderOutput output = await PdfRenderer.RenderAsync(html, options, cancellationToken);
File.WriteAllBytes("invoice.pdf", output.Pdf);
```

Install it with `dotnet add package Rustyprint`. [bindings/dotnet/README.md](bindings/dotnet/README.md) describes the options, errors and use in ASP.NET Core, and [demos/dotnet](demos/dotnet) is an ASP.NET Core app that uses it.

## Use it from Node.js

The `rustyprint` npm package, for Node.js 22 and newer, with the native library in a package for each platform that npm installs along with it. Renders run on worker threads, so the event loop keeps running.

```js
const fs = require('node:fs')
const { render } = require('rustyprint')

const { pdf, warnings } = await render(html, {
  pageSize: 'A4',
  margin: '15mm',
  assets: { 'logo.png': fs.readFileSync('public/logo.png') }
})
fs.writeFileSync('invoice.pdf', pdf)
```

Install it with `npm install rustyprint`. [bindings/node/README.md](bindings/node/README.md) describes the options, errors, threads and platforms, and [demos/node](demos/node) is an Express app that uses it.

## Use it from Rust

The `rustyprint` crate is the engine itself. It is not published on crates.io, so depend on it through Git, at a release's tag:

```toml
[dependencies]
rustyprint = { git = "https://github.com/vryan95/rustyprint", tag = "v1.2.0", features = ["serde"] }
```

The `serde` feature adds `RenderOptions::from_json`, for options as JSON; without it, build `RenderOptions` in code.

```rust
use rustyprint::{RenderOptions, render};

let options = RenderOptions::from_json(r#"{"page_size": "Letter", "margin": "1in"}"#)?; // `serde` feature
let output = render("<h1>Hello</h1>", &options)?;
std::fs::write("hello.pdf", &output.pdf)?;
for warning in &output.warnings {
    eprintln!("warning: {warning}");
}
// output.svg_fallbacks.count and output.svg_fallbacks.pixels report SVG pixel fallbacks.
```

`render` is safe to call from several threads at once. Each render runs on a thread of its own, so deeply nested documents cannot overflow the caller's stack, and a panic inside it comes back as an error.

## Use it from C

`rustyprint-ffi` is rustyprint as a shared library with a C ABI, for C and any language that can call C; the Ruby gem and the NuGet and npm packages are built on it. Each release has it for every platform as `rustyprint-native-<version>-<target>.tar.gz` (`.zip` for Windows), with the header, or build it with `cargo build --release -p rustyprint-ffi`.

```c
rp_request *request = rp_request_new(options_json, strlen(options_json));
rp_request_add_asset(request, "img/logo.png", logo, logo_len);
rp_result *result = NULL;
if (rp_render(request, html, strlen(html), &result) == RP_STATUS_OK) {
    size_t len;
    const uint8_t *pdf = rp_result_pdf(result, &len);
    /* ... */
}
rp_result_free(result);
rp_request_free(request);
```

The options are the same JSON as `--options` takes. [crates/rustyprint-ffi/README.md](crates/rustyprint-ffi/README.md) describes the whole API and how to link it.

## Performance

rustyprint 1.0.4 compared with [WeasyPrint](https://weasyprint.org) 70.0, a widely used HTML-to-PDF converter, rendering the same documents with the same Noto fonts. Each run starts a new process, as a command-line conversion does, so start-up time counts. Times are medians; memory is the most the process was seen to use, sampled every 5 ms.

| Document | Pages | rustyprint | WeasyPrint | |
| --- | --- | --- | --- | --- |
| Invoice ([demos/samples/invoice](demos/samples/invoice/index.html)) | 3 | 33 ms, 21 MB | 1.03 s, 75 MB | 31× faster |
| One-page report ([bench/report-one.html](bench/report-one.html)) | 1 | 17 ms, 18 MB | 0.93 s, 74 MB | 53× faster |
| Long report ([bench/report-long.html](bench/report-long.html)) | 498 / 500 | 1.6 s, 195 MB | 38.2 s, 628 MB | 25× faster |

Used as a library, without starting a process, rendering takes:

| Document | Pages | Time |
| --- | --- | --- |
| Letter | 1 | 4 ms |
| Report | 21 | 38 ms |
| Invoice with a 200-row table | 6 | 30 ms |
| Book of 3,000 paragraphs | 250 | 0.78 s |

Measured on an AMD Ryzen 7 5700U laptop in October 2026: the comparison on Linux in Docker on WSL 2, the library times on Linux on WSL 2. To run the comparison yourself, with WeasyPrint and the Python package `psutil` installed:

```sh
python bench/run.py target/release/rustyprint weasyprint bench-out
```

and the library benchmarks with `cargo bench -p rustyprint --bench render`. CI runs them every night and compares each run with the night before.

## Fonts

rustyprint bundles Noto Sans, Noto Serif and Noto Sans Mono, under the SIL Open Font License ([fonts/OFL.txt](fonts/OFL.txt)): `serif`, the initial font, is Noto Serif. For characters these lack, it falls back to Noto Naskh Arabic (Noto Sans Arabic for sans-serif text) and Noto Sans SC, so Arabic and Chinese text renders without any `@font-face`. Han characters in Japanese or Korean text also use the Simplified Chinese glyphs. Emoji, which none of these cover, fall back to Noto Color Emoji and are drawn in color. Noto Sans SC adds 7.8 MB and Noto Color Emoji 5 MB; building with `--no-default-features` leaves both out, or turn off just the `cjk` or `emoji` feature. Other fonts come from `@font-face` rules, in TrueType, OpenType, WOFF or WOFF2. System fonts are not used, so a document renders the same on every machine.

## SVG images

Static SVG drawings are written as PDF vector graphics with real, searchable text wherever possible, and fall back to a bounded pixel image for effects that PDF vector operators do not express directly. Format detection inspects the image content rather than the file extension alone, so an SVG served under another extension (or a raster image under `.svg`) is handled by what it is. Compressed SVG (SVGZ) is not supported.

### Embedding and sizing

SVG images work in:

- **HTML elements:** `<img src>` (asset files and `data:image/svg+xml` URIs, base64 or percent-encoded), inline `<svg>`, `<object>`, and `<embed>`.
- **CSS image properties:** `background-image`, `list-style-image`, `border-image-source`, `content: url()`, `mask-image`, `mask-border-source`, and `shape-outside` (using the SVG's alpha silhouette). Unhinted `image-set()`, `image(rtl ...)`, `#xywh=` media-fragment crops, and `element()` containing an SVG also work.

**Sizing:** definite `width` and `height` attributes (`px`, unitless, `pt`, `pc`, `mm`, `cm`, `in`, `em`, `ex`) set the intrinsic size; percentage root dimensions resolve per CSS replaced-element rules. With a `viewBox` and no definite size, the intrinsic aspect ratio comes from `viewBox`; with neither, the default object size of 300 × 150 CSS pixels applies (`1em × 1em` for `list-style-image`). `preserveAspectRatio` (all nine alignments with `meet` or `slice`, plus `none`), HTML `width`/`height` attributes, CSS `width`/`height`/`min-*`/`max-*`/`aspect-ratio`/`object-fit`/`object-position`, viewport clipping (`overflow: hidden` by default, `overflow: visible` when set), and atomic pagination behave as for replaced elements. Identical SVG files used multiple times in one document are parsed and prepared once.

### Vector features and text

- **Drawn as PDF vectors:** root and nested `<svg>`, `<g>`, `<defs>`, `<symbol>`, same-document `<use>`, `transform` (`translate`, `scale`, `rotate`, `skewX`, `skewY`, `matrix`, and lists), `display: none`, `visibility: hidden`, and non-rendering attributes (`role`, `aria-*`, `tabindex`, `class`, `id`, `data-*`); `<rect>` (including `rx`/`ry`), `<circle>`, `<ellipse>`, `<line>`, `<polyline>`, `<polygon>`, and `<path>` (every path command including arcs and shorthand curves); solid `fill` and `stroke` colours (named including `rebeccapurple`, 3/4/6/8-digit hex, `rgb()`, `rgba()`, `hsl()`, `hsla()`, `currentColor`, `none`, `transparent`), `fill-rule` and `clip-rule` (`nonzero`, `evenodd`), `stroke-width`, `stroke-linecap`, `stroke-linejoin`, `stroke-miterlimit`, `stroke-dasharray`, `stroke-dashoffset`, `opacity`, `fill-opacity`, `stroke-opacity`, group opacity, `mix-blend-mode`, single-shape `<clipPath>`, `<marker>`, and `paint-order`; `<linearGradient>` and `<radialGradient>` **fills** on shapes with `spreadMethod="pad"` and all stops fully opaque (`objectBoundingBox` and `userSpaceOnUse`, `gradientTransform`, `href` inheritance, `fill-opacity`, and off-centre radial focal points `fx`/`fy`/`fr`) as native PDF shadings. Embedded `data:` raster `<image>` elements (PNG, JPEG, GIF, WebP) inside a vector SVG are embedded as PDF image objects.
- **Written as real, searchable PDF text** (embedded subset fonts, logical reading order): `<text>` and `<tspan>` with single-valued `x`, `y`, `dx`, `dy`; direction-aware `text-anchor` (`start`, `middle`, `end`); `dominant-baseline` (`auto`, `alphabetic`, `middle`, `central`, `hanging`, `text-before-edge`, `text-after-edge`); `font-family` lists, `font-size` (default 16 px), `font-weight`, `font-style`, `font-stretch`/`font-width`, `font-variation-settings`, optical sizing, `fill`, `fill-opacity`; transforms including rotation; SVG white-space collapsing and `xml:space="preserve"`; left-to-right, right-to-left, and mixed-direction text (`direction`, `unicode-bidi`), bundled script fallback, and missing-glyph `.notdef` handling matching HTML text.
- **Drawn as vector outlines** (not searchable text): stroked text, per-glyph `rotate`, multi-valued `x`/`y`/`dx`/`dy`, `letter-spacing`, `word-spacing`, `text-decoration`, `baseline-shift`, `textLength`, `<textPath>`, vertical writing modes, `font-variant: small-caps`, and `font-kerning: none`.
- **Fonts:** `@font-face` rules inside an SVG's `<style>` are honoured when their source is a `data:` URI in TrueType, OpenType (CFF), WOFF, single-face WOFF2, or a TrueType/OpenType collection (`ttcf`), subject to bounds (at most 64 sources, `min(2 × max_svg_bytes, 16 MiB)` decoded bytes per SVG, 256 tables, 32 collection faces, and trial PDF subsetting; OpenType `SVG ` tables are stripped). Inline `<svg>` also uses the host document's fonts and `@font-face` rules; standalone and nested SVGs are isolated from host and sibling fonts. Bundled fonts provide fallback. System fonts are never read. Non-`data:` font sources and SVG fonts (`<font>`, `<glyph>`, `<font-face>`) are ignored with a warning.
- **Static and isolated:** SMIL animations (`<animate>`, `<set>`, `<animateTransform>`, `<animateMotion>`, `<animateColor>`, `<discard>`) and CSS animations, transitions and `@keyframes` are ignored with a warning and drawn in their initial static state (with a second warning if an animated target is hidden unless animated). `<script>` elements and `on*` event handlers are stripped with a warning. `<a>` elements are inert (no PDF link actions are emitted; same-document `<a>` content is drawn without warning, while external/file `<a>` targets are refused with a warning). `<foreignObject>` is not drawn and emits a warning. SVG content has **no network access and no direct file access**: `href`/`xlink:href`, CSS `url()`, `@import`, `@font-face`, and `<?xml-stylesheet?>` allow only same-document `#fragment` targets and permitted `data:` URIs. External DTDs are never fetched, external and parameter entities are refused, and internal entities are bounded.

### Pixel fallback

When an SVG uses a feature that cannot be emitted as PDF vector operators, the **whole SVG** is rendered to a raster image through `resvg` and `tiny-skia`. Text inside an SVG that falls back to pixels is rasterised and **not searchable**.

Features that trigger pixel fallback for the whole SVG:

- `<filter>`, `<mask>`, or `<pattern>`
- `<clipPath>` containing more than one shape, or a `<clipPath>` that is itself clipped, masked or filtered
- Gradients with any transparent or partly transparent stop (`stop-opacity < 1` or translucent `stop-color`), gradient strokes (`stroke="url(#...)"`), `spreadMethod="repeat"` or `"reflect"`, gradients on `<text>`, or gradients whose resolved coordinates or transform exceed the PDF drawable coordinate range
- CSS `#xywh=` media-fragment crops and `image(rtl ...)` flips applied to an SVG

**Resolution rule:** each fallback is rendered at 4 device pixels per CSS pixel of its displayed box (384 DPI at 96 CSS px/in), capped at 4,096 pixels along the longer side. If the unrounded area exceeds `max_image_pixels`, both axes scale proportionally by `sqrt(max_image_pixels / area)`, then round down (`floor`) and clamp to `[1, 4096]`. If `max_image_pixels` is `0` or the rounded integer product still exceeds `max_image_pixels`, the SVG is left blank with a warning naming `max_image_pixels`. Identical SVGs drawn at the same pixel size, fit and crop share one cached raster.

**Reporting:** a pixel fallback that draws within limits is **not a warning**. It is reported by machine across:

- **Rust library:** `Output::svg_fallbacks` (`SvgFallbacks { count, pixels }`), and `Output::report_json()` (with the `serde` feature)
- **CLI:** `--report FILE` writes `{"warnings":[...],"svg_fallbacks":{"count":N,"pixels":P}}`
- **HTTP server:** response headers `X-Rustyprint-Svg-Fallback-Count` and `X-Rustyprint-Svg-Fallback-Pixels`

The reporting unit is the distinct rendered SVG-derived raster image committed to the PDF (both pixel fallbacks and embedded `data:` rasters inside vector SVGs): each rendered image and its pixel area are counted once, however many times it is placed.

**Requiring pure vector output:** set `svg_vector_only` (`--svg-vector-only` on the CLI, `RUSTYPRINT_SVG_VECTOR_ONLY=true` on the server). Any SVG requiring pixel fallback, and any embedded raster `<image>` inside an SVG, is then not drawn and emits a warning naming `svg_vector_only` (which fails the run with exit code 5 under `--fail-on-warnings`).

### SVG options and limits

All seven SVG limits and `svg_vector_only` are exposed consistently across the library, JSON options (`--options`, server requests, and C FFI), CLI, HTTP server, and language bindings. When any SVG limit is exceeded, that SVG (or repeated placement) is left undrawn with a warning naming the limit, tentative cumulative charges on refusal are rolled back, and the rest of the document still renders.

| Option | Default | Scope | Rust / JSON / Ruby | CLI | HTTP server | .NET | Node.js |
| --- | --- | --- | --- | --- | --- | --- | --- |
| SVG bytes | `8,388,608` (8 MiB) | Cumulative per document | `limits.max_svg_bytes` | `--options` | `options.limits` / `RUSTYPRINT_LIMITS` | `Limits.MaxSvgBytes` | `limits.maxSvgBytes` |
| SVG nesting depth | `256` (hard cap `256`) | Per SVG | `limits.max_svg_depth` | `--options` | `options.limits` / `RUSTYPRINT_LIMITS` | `Limits.MaxSvgDepth` | `limits.maxSvgDepth` |
| SVG XML elements | `100,000` | Cumulative per document | `limits.max_svg_elements` | `--options` | `options.limits` / `RUSTYPRINT_LIMITS` | `Limits.MaxSvgElements` | `limits.maxSvgElements` |
| `<use>` expansion | `100,000` | Cumulative per document | `limits.max_svg_use_elements` | `--options` | `options.limits` / `RUSTYPRINT_LIMITS` | `Limits.MaxSvgUseElements` | `limits.maxSvgUseElements` |
| Path segments | `2,000,000` | Cumulative per document | `limits.max_svg_path_segments` | `--options` | `options.limits` / `RUSTYPRINT_LIMITS` | `Limits.MaxSvgPathSegments` | `limits.maxSvgPathSegments` |
| Glyphs | `500,000` | Cumulative per document | `limits.max_svg_glyphs` | `--options` | `options.limits` / `RUSTYPRINT_LIMITS` | `Limits.MaxSvgGlyphs` | `limits.maxSvgGlyphs` |
| Fallback & embedded pixels | `64,000,000` | Cumulative per document | `limits.max_svg_pixels` | `--options` | `options.limits` / `RUSTYPRINT_LIMITS` | `Limits.MaxSvgPixels` | `limits.maxSvgPixels` |
| Pure vector only | `false` | Per document | `svg_vector_only` | `--svg-vector-only` / `--options` | `options.svg_vector_only` / `RUSTYPRINT_SVG_VECTOR_ONLY` | `SvgVectorOnly` | `svgVectorOnly` |
| Fallback report | — | Per render | `Output::svg_fallbacks` | `--report FILE` | `X-Rustyprint-Svg-Fallback-Count`, `X-Rustyprint-Svg-Fallback-Pixels` | — | — |

The server clamps each request's limits to the lower of the request value and `RUSTYPRINT_LIMITS`, and merges `svg_vector_only` with `RUSTYPRINT_SVG_VECTOR_ONLY` (if either is `true`, strict mode is enforced).

### SVG warnings

Anything in an SVG that cannot be drawn, or is refused by a limit or policy, emits a warning (and fails the run under `--fail-on-warnings`). Feature warnings for an SVG that is never painted are suppressed; limit warnings are always reported.

| Warning class | When it is emitted |
| --- | --- |
| Parse, encoding, or DTD error | Non-UTF-8 or non-ASCII declared non-UTF-8 encoding, malformed XML, unreadable DTD, or invalid SVG structure; the SVG is not drawn. |
| Configured limit exceeded | `max_svg_bytes`, `max_svg_depth`, `max_svg_elements`, `max_svg_use_elements`, `max_svg_path_segments`, `max_svg_glyphs`, `max_svg_pixels`, or `max_image_pixels` exceeded; that SVG (or placement) is left blank and the warning names the limit. |
| Internal safety ceiling exceeded | Excessive internal entity expansion, attributes/namespaces, CSS selector matching work, linked effect-chain depth, total shapes (`4,000,000`), pattern tile size, filter parameters/region, or intermediate buffer/render work; that SVG is left blank. |
| `svg_vector_only` refusal | An SVG feature requires rasterisation, or an embedded raster `<image>` is present, while `svg_vector_only` is set. |
| External/file reference, entity, or cycle | Any non-fragment/non-`data:` reference (`<image>`, `<feImage>`, `<use>`, `<a>`, style `url()`, `@import`, `@font-face`, `<?xml-stylesheet?>`), external or parameter entity, non-standard external DTD, or reference cycle. |
| Active or embedded HTML content | `<script>`, `on*` event handler attributes, or `<foreignObject>`; stripped and ignored. |
| Animation | SMIL animation elements or CSS animations/transitions/`@keyframes` ignored (static state drawn), plus a warning if an animated target is hidden in its initial state. |
| Fonts | SVG fonts (`<font>`, `<glyph>`, `<font-face>`) ignored, or an `@font-face` rule whose source is non-`data:`, unsupported, corrupt, over bounds, or fails PDF subsetting. |
| Unsupported or unreadable content | Unknown SVG elements, broken same-document references, unreadable attribute or CSS values (including CSS geometry not read by SVG), CSS style rules skipped by the SVG CSS reader, unsupported filter inputs (`BackgroundImage`, `BackgroundAlpha`, `FillPaint`, `StrokePaint`), filters or patterns that cannot be drawn (empty/out-of-bounds region, zero-pixel tile), closed `<textPath>` with negative `startOffset`, or out-of-range/non-finite coordinates. |
| Embedded images in SVG | Raster in an unsupported format (only PNG, JPEG, GIF and WebP are drawn inside SVG), undecodable `data:` image, or a nested `data:image/svg+xml` `<image>` refused for any reason above. |

### Known limitations: untrusted input

Before doing expensive conversion or rasterisation work, rustyprint screens a set of known costly patterns and refuses matching SVGs with a named warning:

| Area | Pattern screened |
| --- | --- |
| XML | Entity expansion by count (`10,000`), expanded size (`1 MiB`), and declaration name bytes (`4,096`); nesting depth; input size in bytes; element and XML node counts; attributes per element; namespace prefixes; stylesheet matching steps and operations |
| References | `<use>` chains, cycles, and total expansion; self-referencing or deep-chained patterns, masks, clip paths, filters, markers, and gradients |
| Paths | Total path segments, including repetition through `<use>` and patterns |
| Images in SVG | Embedded rasters over `max_image_pixels` or `max_svg_pixels`, checked from the header before decoding; nested `data:image/svg+xml` images counted cumulatively |
| Pixel fallback output | Output pixels per image (`max_image_pixels`, max 4,096 px per side) and per document (`max_svg_pixels`), reserved before allocation |
| Filters | Blur/drop-shadow radius (`256` px), morphology radius (`32` px), convolution matrix (`15×15`, max `81` entries), turbulence octaves (`10`), filter chain/primitive counts (`8` per group, `16` per filter, `64` per SVG), oversized filter regions, and cumulative work budget |
| Layers | Nested isolated groups, masks, and clip paths; layers inside patterns; rotated or skewed filtered groups; nested SVGs (bounded by an intermediate buffer ceiling scaled with pixel limits up to 256 megapixels) |
| Patterns | Oversized tiles (`<= min(max_image_pixels, 16,777,216)`), nested patterns, and tiles re-rendered many times |
| Strokes | Per-contour dash expansion, heavy paths repeated through patterns or clip paths, and stroked curves exceeding `65,536` device pixels (including inline `overflow: visible`) |
| Text | Exact drawn glyph count per document (`max_svg_glyphs`), text multiplied through every reference kind, and any single `<text>` chunk over `40,000` characters |
| Fonts | Container, table, and collection bounds (`64` sources, `16 MiB` decoded, `256` tables, `32` faces), trial PDF subsetting, OpenType `SVG ` table stripping, and pre-conversion glyph-expansion measurement on the document's text in `2,000`-character windows |

These checks are best effort. Time and memory inside the underlying SVG conversion (`usvg`) and rasterisation (`resvg` / `tiny-skia`) libraries are not bounded in-process for input crafted to be expensive. Known cases include:

- **Self-crossing fills with many thousands of vertices:** a 15,000-vertex star polygon renders in roughly 10 s (~125 MiB); 40,000 or more vertices can exceed 25 s in a single rasterisation call.
- **Stroked curves crafted just under the 65,536-pixel cap, or very large non-dashed stroked paths under low pixel limits:** hundreds of large S-curves can spend ~2–13 s and ~0.8–1.4 GiB expanding outlines; 300,000–400,000 round-stroked segments under low pixel limits can spend ~1–2 s and ~0.6–1 GiB.
- **Dash patterns crafted to evade simple per-contour counting** or force heavy curve subdivision inside `tiny-skia`.
- **Fonts crafted to multiply glyphs under conditions not tried by the 2,000-character pre-conversion window** (such as variable-font `FeatureVariations` on optical size or width, hidden `<tspan>` adjacency, or contextual backtrack rules longer than 2,000 characters): conversion can spend ~2–8 s and ~0.6–2.3 GiB before `max_svg_glyphs` refuses output over the limit.
- **Deadline granularity:** `limits.timeout_ms` is checked between stages and loops, not inside a single `usvg` conversion or `resvg` render call (near-ceiling 4,096 × 4,096 filters can run ~4–6 s in one call).

When rendering untrusted SVG, run rustyprint under an OS process memory limit and wall-clock timeout.

### Known differences

- **Whole-SVG pixel fallback:** any feature that triggers pixel fallback rasterises the entire SVG, not just the affected element, so text in that SVG is not searchable.
- **Gradient scope and edge anti-aliasing:** translucent-stop gradients, gradient strokes, `repeat`/`reflect` spread methods, and gradients on `<text>` use the pixel fallback; native PDF shadings and `resvg` may differ by 1–2 px of anti-aliasing along clip or hard-stop boundaries.
- **Embedded image formats inside SVG:** `<image>` inside an SVG supports PNG, JPEG, GIF and WebP only (not BMP, which HTML `<img>` accepts).
- **`image-set()` MIME hints:** `image-set(url("icon.svg") 2x)` works, but `type("image/svg+xml")` pre-filtering is not enabled.
- **Closed `<textPath>` negative `startOffset`:** not wrapped around a closed path; omitted with a warning.
- **CSS in standalone SVG `<style>`:** the SVG CSS reader skips `@media`, `@supports`, and complex selectors (`:not()`, `:nth-child()`, `:lang()`, `:link`), emitting a warning; inline `<svg>` applies carried properties through the host CSS cascade.
- **Deferred unsized SVG files in CSS `image()`:** for an SVG file without `viewBox` or size converted against its drawn box, a conversion-time refusal (such as `svg_vector_only` or `max_svg_glyphs`) leaves the box blank with a warning rather than falling back to a CSS `image()` colour.
- **Sub-pixel degenerate effects:** extreme transforms or filter/mask/clip sub-regions that round to zero device pixels inside `resvg` may draw nothing without a warning.

## Development

The crates in [crates/](crates/):

| Crate | What it does |
| --- | --- |
| `rustyprint-dom` | Parses HTML into a DOM |
| `rustyprint-css` | Parses CSS and computes styles: selectors, the cascade, values |
| `rustyprint-layout` | Box tree, layout, text, pagination and painting |
| `rustyprint-pdf` | Writes the PDF |
| `rustyprint` | The public API: `render(html, options)` |
| `rustyprint-cli` | The `rustyprint` command |
| `rustyprint-server` | The HTTP service |
| `rustyprint-ffi` | The native library: a C ABI over `rustyprint` |
| `rustyprint-tests` | The fixture suite |

`master` is protected: changes arrive through pull requests, which merge once CI passes. CI runs these on every pull request, so run them before you push:

```sh
cargo test --workspace
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo fmt --all --check
cargo deny check
```

and, for the packages, `bundle exec rake` in [bindings/ruby](bindings/ruby) (the tests and the documentation check), `dotnet test` in [bindings/dotnet](bindings/dotnet), and `npm test` and `npm run check-types` in [bindings/node](bindings/node).

The fixture suite has one HTML file in [tests/fixtures/](tests/fixtures/) for every row of the trackers, with its expectations inside it. After changing a tracker or a milestone in the plan, regenerate the progress page with `cargo run -p rustyprint-tests --bin progress`. [CLAUDE.md](CLAUDE.md) has more about how the work is organised.

## License

rustyprint is licensed under either of

- the Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE)), or
- the MIT license ([LICENSE-MIT](LICENSE-MIT)),

at your option. Unless you say otherwise, any contribution you submit for inclusion in rustyprint is licensed as above, without any additional terms or conditions.

The bundled Noto fonts are under the SIL Open Font License ([fonts/OFL.txt](fonts/OFL.txt)). Every package and archive carries the three licenses.
