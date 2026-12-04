//! Font bridge between SVG text and the engine's bundled and document fonts, plus bounded
//! loading of `data:` `@font-face` rules declared inside an SVG's `<style>` elements.

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex};

use resvg::usvg;
use rustyprint_css::ComputedValues;
use rustyprint_css::font_rules::{
    FaceDescriptors, FontFace, FontRules, FontRulesRef, FontSource, SourceSpec, looks_like_font,
};
use rustyprint_css::properties::types::{FamilyName, FontStyle, GenericFamily};
use skrifa::FontRef;
use skrifa::raw::{FileRef, TableProvider};
use usvg::fontdb;

use crate::Font;
use crate::font::Axis;

/// The size of text that sets none, in CSS pixels: `medium`, as in a browser.
pub(super) const MEDIUM_FONT_SIZE: f32 = 16.0;

/// The most `@font-face` sources loaded from a single SVG, matching the host document limit.
const MAX_SVG_FONT_FILES: usize = 64;

/// Hard ceiling on cumulative decoded/decompressed `@font-face` font bytes loaded from one SVG.
const MAX_SVG_FONT_DECODED_BYTES: usize = 16 * 1024 * 1024;

/// Maximum number of faces allowed in a TrueType/OpenType collection (`ttcf`) from an SVG
/// `@font-face` source before handing the bytes to `fontdb`.
const MAX_COLLECTION_FACES: u32 = 32;

/// Maximum number of SFNT/WOFF tables accepted from an untrusted SVG `@font-face` source.
/// Well above any real OpenType font and far below `wuff`'s `u16` `searchRange` overflow at 4096.
const MAX_FONT_TABLES: u16 = 256;

/// Maximum number of distinct font trial outcomes cached per document.
const MAX_CACHED_SUBSET_TRIALS: usize = 256;

/// Callback that checks whether face `index` of decoded SFNT/TTC bytes (`data`) with
/// `num_glyphs` glyphs can be subsetted by the PDF writer at `variations` (empty for the
/// plain subsetting path, non-empty for the variation subsetting path).
pub type SvgFontValidator = fn(&[u8], u32, u16, &[([u8; 4], f32)]) -> bool;

/// Decoded-font byte ceiling for one SVG, scaled from `max_svg_bytes` and hard-capped at
/// [`MAX_SVG_FONT_DECODED_BYTES`].
pub(super) fn max_decoded_bytes(max_svg_bytes: usize) -> usize {
    max_svg_bytes
        .saturating_mul(2)
        .min(MAX_SVG_FONT_DECODED_BYTES)
}

/// Result of reading all active `@font-face` rules in an SVG's `<style>` sheets.
pub(super) struct SvgFontLoad {
    /// Honoured `@font-face` rules with already-decompressed, validated SFNT bytes.
    pub faces: Vec<FontFace>,
    /// True if at least one active `@font-face` rule in the SVG could not be honoured.
    pub ignored: bool,
}

/// Reads active `@font-face` rules from an SVG's `<style>` sheets and loads those whose
/// source is a decodable `data:` URI in a font format the engine accepts, within
/// `max_decoded_bytes` total decoded font bytes.
pub(super) fn load_svg_font_faces(
    sheets: &[String],
    max_decoded_bytes: usize,
    fonts: &Fonts,
) -> SvgFontLoad {
    let mut faces = Vec::new();
    let mut ignored = false;
    let mut remaining_bytes = max_decoded_bytes;
    let mut attempted_files = 0usize;

    for sheet in sheets {
        rustyprint_dom::budget::check_deadline();
        let extracted = rustyprint_css::svg_urls::font_face_rules(sheet);
        if extracted.skipped_conditional {
            ignored = true;
        }
        for rule in extracted.active {
            rustyprint_dom::budget::check_deadline();
            let mut descriptors = FaceDescriptors::default();
            for declaration in &rule.declarations {
                let _ = descriptors.set(&declaration.name, &declaration.value);
            }
            let (Some(family), Some(sources)) = (descriptors.family, descriptors.sources) else {
                ignored = true;
                continue;
            };
            let mut face = descriptors.face;
            face.family = Arc::from(family.as_str());
            for source in sources {
                match source {
                    // Only `data:` URI sources are honoured inside SVG `@font-face` rules (F2).
                    SourceSpec::Local(_) => {}
                    SourceSpec::Url(url) => {
                        if attempted_files >= MAX_SVG_FONT_FILES {
                            break;
                        }
                        let trimmed = url.trim();
                        if !is_data_uri(trimmed) {
                            continue;
                        }
                        attempted_files = attempted_files.saturating_add(1);
                        if let Some(sfnt) = load_data_font(trimmed, remaining_bytes, fonts) {
                            remaining_bytes = remaining_bytes.saturating_sub(sfnt.len());
                            face.sources.push(FontSource::Data(sfnt));
                            break;
                        }
                    }
                }
            }
            if face.sources.is_empty() {
                ignored = true;
            } else {
                faces.push(face);
            }
        }
    }

    SvgFontLoad { faces, ignored }
}

/// Returns a `ComputedValues` whose `font_rules` appends `faces` after `base`'s existing
/// rules without mutating `base` (so SVG file fonts stay isolated and inline `<svg>` keeps
/// host document `@font-face` rules).
pub(super) fn with_svg_faces(
    base: Arc<ComputedValues>,
    faces: Vec<FontFace>,
) -> Arc<ComputedValues> {
    if faces.is_empty() {
        return base;
    }
    let mut rules: FontRules = (*base.font_rules).clone();
    rules.faces.extend(faces);
    let mut merged = (*base).clone();
    merged.font_rules = FontRulesRef(Arc::new(rules));
    Arc::new(merged)
}

fn is_data_uri(url: &str) -> bool {
    url.get(..5)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("data:"))
}

fn read_be_u16(bytes: &[u8], offset: usize) -> Option<u16> {
    let slice = bytes.get(offset..offset.checked_add(2)?)?;
    let arr: [u8; 2] = slice.try_into().ok()?;
    Some(u16::from_be_bytes(arr))
}

fn read_be_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    let slice = bytes.get(offset..offset.checked_add(4)?)?;
    let arr: [u8; 4] = slice.try_into().ok()?;
    Some(u32::from_be_bytes(arr))
}

/// Decodes, boundedly decompresses, and validates a single `data:` URI font source.
/// Returns the decompressed SFNT/TTC bytes on success, or `None` if decoding, bounds, or
/// PDF-subsetter validation fail.
fn load_data_font(url: &str, max_decoded_bytes: usize, fonts: &Fonts) -> Option<Arc<[u8]>> {
    rustyprint_dom::budget::check_deadline();
    let payload = url.get(5..)?;
    let raw = crate::data_url::data_url(payload)?;
    if raw.len() > max_decoded_bytes || !looks_like_font(&raw) {
        return None;
    }
    let sfnt = decompress_within(&raw, max_decoded_bytes)?;
    if sfnt.len() > max_decoded_bytes {
        return None;
    }
    let num_glyphs = check_sfnt_bounds(&sfnt)?;
    let font = Font::new(sfnt.clone(), 0).ok()?;
    if !axes_well_ordered(&font) {
        return None;
    }
    // Confirm `fontdb` (`ttf-parser`) also accepts face 0 so `usvg` outlines and pixel
    // fallbacks never drop text that `Font::new` accepted.
    let mut check_db = fontdb::Database::new();
    let ids = check_db.load_font_source(fontdb::Source::Binary(Arc::new(FontBytes(font.clone()))));
    if ids.is_empty() {
        return None;
    }
    let shared: Arc<[u8]> = Arc::from(sfnt);
    if !fonts.can_subset(&shared, 0, num_glyphs, font.axes()) {
        return None;
    }
    Some(shared)
}

/// Sentinel error used to stop `wuff::decompress_woff2_with_custom_brotli` right after `wuff`
/// parses the header and table directory and reports `uncompressed_size`, before any brotli
/// output buffer is allocated.
#[derive(Debug)]
struct ProbeStop;

impl fmt::Display for ProbeStop {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("woff2 size probe")
    }
}

impl std::error::Error for ProbeStop {}

/// Decompresses WOFF/WOFF2 font data while enforcing `max_bytes` before allocation, or
/// returns raw SFNT/TTC data unchanged.
fn decompress_within(data: &[u8], max_bytes: usize) -> Option<Vec<u8>> {
    rustyprint_dom::budget::check_deadline();
    match data.get(..4) {
        Some(b"wOFF") => {
            check_woff1_bounds(data, max_bytes)?;
            let out = wuff::decompress_woff1(data).ok()?;
            (out.len() <= max_bytes).then_some(out)
        }
        Some(b"wOF2") => {
            check_woff2_bounds(data, max_bytes)?;
            let out = wuff::decompress_woff2(data).ok()?;
            (out.len() <= max_bytes).then_some(out)
        }
        Some(b"\x00\x01\x00\x00" | b"OTTO" | b"true" | b"ttcf") => {
            (data.len() <= max_bytes).then(|| data.to_vec())
        }
        Some(_) | None => None,
    }
}

/// Checks WOFF1 header and table directory sizes before `wuff::decompress_woff1` allocates
/// per-table buffers or concatenates uncompressed slices.
fn check_woff1_bounds(data: &[u8], max_bytes: usize) -> Option<()> {
    let header_len = usize::try_from(read_be_u32(data, 8)?).ok()?;
    if header_len != data.len() {
        return None;
    }
    let num_tables = read_be_u16(data, 12)?;
    if num_tables == 0 || num_tables > MAX_FONT_TABLES {
        return None;
    }
    let total_sfnt = usize::try_from(read_be_u32(data, 16)?).ok()?;
    if total_sfnt == 0 || total_sfnt > max_bytes {
        return None;
    }
    let dir_len = usize::from(num_tables).checked_mul(20)?;
    let dir_end = 44usize.checked_add(dir_len)?;
    let dir = data.get(44..dir_end)?;
    let mut expected = 12usize.checked_add(usize::from(num_tables).checked_mul(16)?)?;
    for entry in dir.as_chunks::<20>().0 {
        rustyprint_dom::budget::check_deadline();
        let offset = usize::try_from(read_be_u32(entry, 4)?).ok()?;
        let comp_len = usize::try_from(read_be_u32(entry, 8)?).ok()?;
        let orig_len = usize::try_from(read_be_u32(entry, 12)?).ok()?;
        if comp_len > orig_len {
            return None;
        }
        if offset
            .checked_add(comp_len)
            .is_none_or(|end| end > data.len())
        {
            return None;
        }
        let padded = orig_len.checked_add(3)? & !3;
        expected = expected.checked_add(padded)?;
        if expected > max_bytes {
            return None;
        }
    }
    Some(())
}

/// Probes a WOFF2 file's uncompressed table size using `wuff`'s own parser before letting
/// `wuff::decompress_woff2` allocate the brotli output buffer or output SFNT buffer.
fn check_woff2_bounds(data: &[u8], max_bytes: usize) -> Option<()> {
    if data.len() < 48 {
        return None;
    }
    // WOFF2 collections (`ttcf`) can declare arbitrary per-face table counts inside the
    // variable-length collection directory that `wuff` reconstructs before returning; raw
    // `ttcf` collections are accepted directly and bounded by `MAX_COLLECTION_FACES`.
    if data.get(4..8) == Some(b"ttcf") {
        return None;
    }
    let num_tables = read_be_u16(data, 12)?;
    if num_tables == 0 || num_tables > MAX_FONT_TABLES {
        return None;
    }
    let total_sfnt = usize::try_from(read_be_u32(data, 16)?).ok()?;
    if total_sfnt == 0 || total_sfnt > max_bytes {
        return None;
    }
    let mut probed: Option<usize> = None;
    let _ = wuff::decompress_woff2_with_custom_brotli(data, &mut |_, expected_size| {
        probed = Some(expected_size);
        Err(Box::new(ProbeStop))
    });
    let uncompressed = probed?;
    // Requiring `uncompressed <= total_sfnt <= max_bytes` also bounds `wuff`'s output buffer
    // `capacity_hint` to at most `max_bytes` regardless of untrusted `origLength` entries.
    (uncompressed <= max_bytes && uncompressed <= total_sfnt).then_some(())
}

/// Enforces pre-allocation collection face and table-directory count bounds and reads
/// face 0's `maxp.num_glyphs` before handing `sfnt` to `fontdb` and the PDF subsetter.
fn check_sfnt_bounds(sfnt: &[u8]) -> Option<u16> {
    let font_ref = match FileRef::new(sfnt).ok()? {
        FileRef::Collection(collection) => {
            if collection.is_empty() || collection.len() > MAX_COLLECTION_FACES {
                return None;
            }
            FontRef::from_index(sfnt, 0).ok()?
        }
        FileRef::Font(font_ref) => font_ref,
    };
    let records = font_ref.table_directory.table_records();
    if records.is_empty() || records.len() > usize::from(MAX_FONT_TABLES) {
        return None;
    }
    let tables_fit = records.iter().all(|rec| {
        usize::try_from(rec.offset())
            .ok()
            .zip(usize::try_from(rec.length()).ok())
            .and_then(|(off, len)| off.checked_add(len))
            .is_some_and(|end| end <= sfnt.len())
    });
    if !tables_fit {
        return None;
    }
    if let Ok(fvar) = font_ref.fvar() {
        fvar.axes().ok()?;
    }
    Some(font_ref.maxp().ok()?.num_glyphs())
}

/// Checks that every `fvar` variation axis record is finite and ordered
/// (`min <= default <= max`), so `Font::with_instance` never panics in `f32::clamp`.
fn axes_well_ordered(font: &Font) -> bool {
    font.axes().iter().all(|axis| {
        axis.min.is_finite()
            && axis.default.is_finite()
            && axis.max.is_finite()
            && axis.min <= axis.default
            && axis.default <= axis.max
    })
}

/// Builds non-default variation instances for a variable font so the subsetter's variation
/// path (`subset_with_variations`) decodes every glyph outline before the font is accepted.
///
/// One instance moves every axis with a range above its default to `max` (or `min` when
/// `default == max`); if any axis spans both sides of its default (`min < default < max`),
/// a second instance moves those axes to `min`. Static fonts return an empty list.
fn variation_trial_instances(axes: &[Axis]) -> Vec<Vec<([u8; 4], f32)>> {
    if axes.is_empty() {
        return Vec::new();
    }
    let high: Vec<([u8; 4], f32)> = axes
        .iter()
        .map(|axis| {
            let value = if axis.max > axis.default {
                axis.max
            } else if axis.min < axis.default {
                axis.min
            } else {
                axis.default
            };
            (axis.tag, value)
        })
        .collect();
    let mut trials = vec![high];
    if axes
        .iter()
        .any(|axis| axis.min < axis.default && axis.max > axis.default)
    {
        let low: Vec<([u8; 4], f32)> = axes
            .iter()
            .map(|axis| {
                let value = if axis.min < axis.default {
                    axis.min
                } else if axis.max > axis.default {
                    axis.max
                } else {
                    axis.default
                };
                (axis.tag, value)
            })
            .collect();
        trials.push(low);
    }
    trials
}

/// The fonts given to the SVGs of one document. Each font is given once, without copying
/// its file, and one that cannot be read is not tried again.
#[derive(Clone, Default)]
pub(crate) struct Fonts {
    set: Arc<Mutex<FontSet>>,
    /// PDF subsetter trial callback and document-wide cache of outcomes by exact SFNT bytes,
    /// shared across `fork()` snapshots so each distinct font is trialled at most once per
    /// document.
    subset_check: Arc<SubsetCheck>,
}

#[derive(Default)]
struct SubsetCheck {
    validator: Option<SvgFontValidator>,
    results: Mutex<HashMap<Arc<[u8]>, bool>>,
}

#[derive(Clone, Default)]
struct FontSet {
    /// Every font given so far.
    database: Arc<fontdb::Database>,
    /// The fonts given, each with its place in the database, or none if it cannot be read.
    loaded: Vec<(Font, Option<fontdb::ID>)>,
}

/// A font's file, as the bytes a font database reads.
struct FontBytes(Font);

impl AsRef<[u8]> for FontBytes {
    fn as_ref(&self) -> &[u8] {
        self.0.data()
    }
}

impl Fonts {
    /// Creates a font set that validates decoded SVG `@font-face` fonts with `validator`.
    pub(crate) fn with_validator(validator: SvgFontValidator) -> Self {
        Self {
            set: Arc::default(),
            subset_check: Arc::new(SubsetCheck {
                validator: Some(validator),
                results: Mutex::default(),
            }),
        }
    }

    /// The database an SVG starts from: every font given so far.
    pub(super) fn database(&self) -> Arc<fontdb::Database> {
        self.set
            .lock()
            .map(|set| set.database.clone())
            .unwrap_or_default()
    }

    /// Creates an isolated snapshot of the current font set with its own `Arc<fontdb::Database>`
    /// so SVG-local `@font-face` faces loaded during one SVG's conversion do not stay in the
    /// document's shared `fontdb`, and so the resulting `usvg::Tree::fontdb()` has a distinct
    /// identity.
    pub(super) fn fork(&self) -> Self {
        let mut snapshot = self.set.lock().map(|set| set.clone()).unwrap_or_default();
        snapshot.database = Arc::new((*snapshot.database).clone());
        Self {
            set: Arc::new(Mutex::new(snapshot)),
            subset_check: self.subset_check.clone(),
        }
    }

    /// Runs the configured PDF-subsetter validator at most once per distinct font per document.
    /// For variable fonts (`!axes.is_empty()`), trials both the plain subsetting path and
    /// non-default variation instances, accepting only if every trial succeeds.
    pub(super) fn can_subset(
        &self,
        sfnt: &Arc<[u8]>,
        index: u32,
        num_glyphs: u16,
        axes: &[Axis],
    ) -> bool {
        let Some(validator) = self.subset_check.validator else {
            return true;
        };
        if let Ok(cache) = self.subset_check.results.lock()
            && let Some(&ok) = cache.get(sfnt.as_ref())
        {
            return ok;
        }
        let mut ok = validator(sfnt, index, num_glyphs, &[]);
        if ok {
            for variations in variation_trial_instances(axes) {
                rustyprint_dom::budget::check_deadline();
                if !validator(sfnt, index, num_glyphs, &variations) {
                    ok = false;
                    break;
                }
            }
        }
        if let Ok(mut cache) = self.subset_check.results.lock()
            && cache.len() < MAX_CACHED_SUBSET_TRIALS
        {
            cache.insert(sfnt.clone(), ok);
        }
        ok
    }

    /// How many fonts have been given.
    #[cfg(test)]
    pub fn given(&self) -> usize {
        self.database().len()
    }

    /// The place of `font` in `database`, which becomes the document's database with the
    /// font in it.
    pub(super) fn load(
        &self,
        font: &Font,
        database: &mut Arc<fontdb::Database>,
    ) -> Option<fontdb::ID> {
        let mut set = self.set.lock().ok()?;
        // The document's database has every font given so far, which one handed down from
        // the start of an SVG may not.
        if !Arc::ptr_eq(database, &set.database) {
            *database = set.database.clone();
        }
        let known = |(known, _): &&(Font, Option<fontdb::ID>)| {
            known.same_file(font) && known.index() == font.index()
        };
        if let Some((_, id)) = set.loaded.iter().find(known) {
            return *id;
        }
        let source = fontdb::Source::Binary(Arc::new(FontBytes(font.clone())));
        let ids = Arc::make_mut(database).load_font_source(source);
        let id = ids.get(font.index() as usize).copied();
        set.loaded.push((font.clone(), id));
        set.database = database.clone();
        id
    }
}

/// The style of page text in the font an SVG asks for, where `style` is the style of the
/// SVG: the engine chooses the font from it as it does for page text.
pub(crate) fn font_style(style: &ComputedValues, font: &usvg::Font) -> ComputedValues {
    let mut wanted = style.clone();
    wanted.font_family = font.families().iter().map(family_name).collect();
    wanted.font_weight = f32::from(font.weight());
    wanted.font_width = match font.stretch() {
        usvg::FontStretch::UltraCondensed => 50.0,
        usvg::FontStretch::ExtraCondensed => 62.5,
        usvg::FontStretch::Condensed => 75.0,
        usvg::FontStretch::SemiCondensed => 87.5,
        usvg::FontStretch::Normal => 100.0,
        usvg::FontStretch::SemiExpanded => 112.5,
        usvg::FontStretch::Expanded => 125.0,
        usvg::FontStretch::ExtraExpanded => 150.0,
        usvg::FontStretch::UltraExpanded => 200.0,
    };
    wanted.font_style = match font.style() {
        usvg::FontStyle::Normal => FontStyle::Normal,
        usvg::FontStyle::Italic => FontStyle::Italic,
        usvg::FontStyle::Oblique => FontStyle::Oblique(14.0),
    };
    wanted
}

/// Chooses the fonts of SVG text as the engine chooses them for page text with `style`:
/// from its `@font-face` rules and the bundled families, with the same fallbacks.
pub(super) fn font_resolver(
    style: Arc<ComputedValues>,
    fonts: Fonts,
) -> usvg::FontResolver<'static> {
    let (select_style, select_fonts) = (style.clone(), fonts.clone());
    let fallbacks_by_id: Arc<Mutex<HashMap<fontdb::ID, Vec<Font>>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let record_fallbacks = fallbacks_by_id.clone();
    usvg::FontResolver {
        select_font: Box::new(move |font, database| {
            let wanted = font_style(&select_style, font);
            let choice = crate::fonts::select(&wanted);
            let id = select_fonts.load(&choice.font, database)?;
            if let Ok(mut map) = record_fallbacks.lock() {
                map.insert(id, choice.fallbacks);
            }
            Some(id)
        }),
        select_fallback: Box::new(move |c, used, database| {
            let span_fallbacks = used
                .first()
                .and_then(|first| fallbacks_by_id.lock().ok()?.get(first).cloned())
                .unwrap_or_default();
            let base = if span_fallbacks.is_empty() {
                crate::fonts::select(&style).fallbacks
            } else {
                span_fallbacks
            };
            base.into_iter()
                .chain(crate::fonts::script_fallback(&style, c))
                .filter(|font| font.covers(c))
                .filter_map(|font| fonts.load(&font, database))
                .find(|id| !used.contains(id))
        }),
    }
}

/// A family of SVG text as a family of page text. A generic family written as a name, as
/// the default family is, is the generic family.
fn family_name(family: &usvg::FontFamily) -> FamilyName {
    FamilyName::Generic(match family {
        usvg::FontFamily::Serif => GenericFamily::Serif,
        usvg::FontFamily::SansSerif => GenericFamily::SansSerif,
        usvg::FontFamily::Cursive => GenericFamily::Cursive,
        usvg::FontFamily::Fantasy => GenericFamily::Fantasy,
        usvg::FontFamily::Monospace => GenericFamily::Monospace,
        usvg::FontFamily::Named(name) => match name.to_ascii_lowercase().as_str() {
            "serif" => GenericFamily::Serif,
            "sans-serif" => GenericFamily::SansSerif,
            "monospace" => GenericFamily::Monospace,
            _ => return FamilyName::Named(name.clone()),
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::svg::{Resources, parse};

    #[test]
    fn fontdb_holds_only_binary_engine_fonts_never_system_fonts() {
        let svg = b"<svg xmlns='http://www.w3.org/2000/svg' width='120' height='40'>\
            <text x='5' y='25' font-family='Arial, Helvetica, Times New Roman, DejaVu Sans, Liberation Sans' font-size='16'>Hello</text>\
            </svg>";
        let fonts = Fonts::default();
        let parsed = parse(
            svg,
            1_000_000,
            Resources {
                fonts: fonts.clone(),
                ..Default::default()
            },
        )
        .expect("parses");
        assert!(parsed.tree.is_some());
        let db = fonts.database();
        assert!(
            !db.is_empty(),
            "expected bundled fallback font to be loaded"
        );
        for face in db.faces() {
            assert!(
                matches!(face.source, fontdb::Source::Binary(_)),
                "fontdb loaded a non-binary font source: {:?}",
                face.source
            );
            assert!(
                face.families
                    .iter()
                    .any(|(name, _)| name.starts_with("Noto")),
                "unexpected non-bundled font in fontdb: {:?}",
                face.families
            );
        }
    }

    #[test]
    fn subset_validator_runs_once_per_distinct_font_across_forks() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static CALLS: AtomicUsize = AtomicUsize::new(0);
        fn counting_validator(
            _data: &[u8],
            _index: u32,
            _num_glyphs: u16,
            _variations: &[([u8; 4], f32)],
        ) -> bool {
            CALLS.fetch_add(1, Ordering::SeqCst);
            true
        }

        CALLS.store(0, Ordering::SeqCst);
        let fonts = Fonts::with_validator(counting_validator);
        let forked = fonts.fork();
        let a: Arc<[u8]> = Arc::from(&b"font-bytes-a"[..]);
        let a_copy: Arc<[u8]> = Arc::from(&b"font-bytes-a"[..]);
        let b: Arc<[u8]> = Arc::from(&b"font-bytes-b"[..]);
        let wght = [Axis {
            tag: *b"wght",
            min: 100.0,
            default: 100.0,
            max: 900.0,
        }];

        assert!(fonts.can_subset(&a, 0, 5, &[]));
        assert!(forked.can_subset(&a_copy, 0, 5, &[]));
        assert_eq!(CALLS.load(Ordering::SeqCst), 1);

        // Variable font runs plain + non-default variation trial once, then serves from cache.
        assert!(forked.can_subset(&b, 0, 5, &wght));
        assert!(fonts.can_subset(&b, 0, 5, &wght));
        assert_eq!(CALLS.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn check_woff1_bounds_rejects_oversized_claims_before_decompression() {
        let valid_woff1 =
            include_bytes!("../../../../tests/fixtures/css-at-rules/assets/simple.woff");
        // Valid WOFF1 passes when the ceiling covers its decoded SFNT size (~832 bytes),
        // and is rejected before decompression when the ceiling is below it.
        assert!(check_woff1_bounds(valid_woff1, 4096).is_some());
        assert!(check_woff1_bounds(valid_woff1, 512).is_none());

        // Single compressed table claiming 32 MiB origLength with an 8-byte dummy payload.
        let total_len: u32 = 44 + 20 + 8;
        let orig_len: u32 = 32 * 1024 * 1024;
        let mut claim = Vec::with_capacity(total_len as usize);
        claim.extend_from_slice(b"wOFF");
        claim.extend_from_slice(&0x0001_0000u32.to_be_bytes());
        claim.extend_from_slice(&total_len.to_be_bytes());
        claim.extend_from_slice(&1u16.to_be_bytes());
        claim.extend_from_slice(&0u16.to_be_bytes());
        claim.extend_from_slice(&(orig_len + 28).to_be_bytes());
        claim.extend_from_slice(&1u16.to_be_bytes());
        claim.extend_from_slice(&0u16.to_be_bytes());
        claim.extend_from_slice(&[0u8; 20]);
        claim.extend_from_slice(b"head");
        claim.extend_from_slice(&64u32.to_be_bytes());
        claim.extend_from_slice(&8u32.to_be_bytes());
        claim.extend_from_slice(&orig_len.to_be_bytes());
        claim.extend_from_slice(&0u32.to_be_bytes());
        claim.extend_from_slice(&[0u8; 8]);
        assert!(check_woff1_bounds(&claim, MAX_SVG_FONT_DECODED_BYTES).is_none());
    }

    #[test]
    fn check_woff2_bounds_rejects_oversized_claims_before_decompression() {
        let valid_woff2 =
            include_bytes!("../../../../tests/fixtures/css-at-rules/assets/simple.woff2");
        // Valid WOFF2 passes when the ceiling covers its decoded SFNT size (~832 bytes),
        // and is rejected before brotli decompression when the ceiling is below it.
        assert!(check_woff2_bounds(valid_woff2, 4096).is_some());
        assert!(check_woff2_bounds(valid_woff2, 512).is_none());

        // WOFF2 directory claiming 24 MiB uncompressed size (above 16 MiB SVG ceiling).
        fn push_u128(out: &mut Vec<u8>, mut val: u32) {
            let mut bytes = vec![(val & 0x7f) as u8];
            val >>= 7;
            while val > 0 {
                bytes.push(((val & 0x7f) as u8) | 0x80);
                val >>= 7;
            }
            bytes.reverse();
            out.extend_from_slice(&bytes);
        }
        let orig_len: u32 = 24 * 1024 * 1024;
        let mut dir = vec![0x01]; // known tag index 1 (`head`), untransformed
        push_u128(&mut dir, orig_len);
        let comp_len: u32 = 16;
        let total_len = ((48 + dir.len() + comp_len as usize) + 3) & !3;
        let mut claim = Vec::with_capacity(total_len);
        claim.extend_from_slice(b"wOF2");
        claim.extend_from_slice(&0x0001_0000u32.to_be_bytes());
        claim.extend_from_slice(&(total_len as u32).to_be_bytes());
        claim.extend_from_slice(&1u16.to_be_bytes());
        claim.extend_from_slice(&0u16.to_be_bytes());
        claim.extend_from_slice(&(orig_len + 28).to_be_bytes());
        claim.extend_from_slice(&comp_len.to_be_bytes());
        claim.extend_from_slice(&1u16.to_be_bytes());
        claim.extend_from_slice(&0u16.to_be_bytes());
        claim.extend_from_slice(&[0u8; 20]);
        claim.extend_from_slice(&dir);
        claim.resize(total_len, 0);
        assert!(check_woff2_bounds(&claim, MAX_SVG_FONT_DECODED_BYTES).is_none());
    }

    #[test]
    fn standalone_fontdb_excludes_host_and_sibling_svg_faces() {
        let simple_ttf: Arc<[u8]> = Arc::from(
            include_bytes!("../../../../tests/fixtures/css-at-rules/assets/simple.ttf").as_slice(),
        );
        let narrow_ttf =
            include_bytes!("../../../../tests/fixtures/css-at-rules/assets/narrow.ttf");

        let shared = Fonts::default();

        // 1) Inline <svg> with a host @font-face (and no local <style> @font-face) selects
        //    the host face ("Test Simple").
        let mut host_face = FaceDescriptors::default().face;
        host_face.family = Arc::from("HostFace");
        host_face.sources.push(FontSource::Data(simple_ttf));
        let mut host_rules = FontRules::default();
        host_rules.faces.push(host_face);
        let mut host_style = ComputedValues::initial();
        host_style.font_rules = FontRulesRef(Arc::new(host_rules));
        let inline_svg = b"<svg xmlns='http://www.w3.org/2000/svg' width='80' height='40'>\
            <text x='5' y='25' font-family='HostFace' font-size='16'>A</text></svg>";
        let inline_parsed = parse(
            inline_svg,
            1_000_000,
            Resources {
                style: Some(Arc::new(host_style)),
                fonts: shared.clone(),
                inline: true,
                viewport: None,
            },
        )
        .expect("inline svg parses");
        assert!(inline_parsed.tree.is_some());

        // 2) Sibling standalone SVG declaring its own local data: @font-face ("Test Narrow").
        let mut b64 = String::new();
        const B64: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        for chunk in narrow_ttf.chunks(3) {
            let b0 = usize::from(chunk[0]);
            let b1 = usize::from(chunk.get(1).copied().unwrap_or(0));
            let b2 = usize::from(chunk.get(2).copied().unwrap_or(0));
            b64.push(char::from(B64[b0 >> 2]));
            b64.push(char::from(B64[((b0 & 3) << 4) | (b1 >> 4)]));
            b64.push(if chunk.len() > 1 {
                char::from(B64[((b1 & 0xf) << 2) | (b2 >> 6)])
            } else {
                '='
            });
            b64.push(if chunk.len() > 2 {
                char::from(B64[b2 & 0x3f])
            } else {
                '='
            });
        }
        let sibling_svg = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='80' height='40'>\
             <style>@font-face {{ font-family: 'SiblingFace'; src: url('data:font/ttf;base64,{b64}'); }}</style>\
             <text x='5' y='25' font-family='SiblingFace' font-size='16'>A</text></svg>"
        );
        let sibling_parsed = parse(
            sibling_svg.as_bytes(),
            1_000_000,
            Resources {
                fonts: shared.clone(),
                ..Default::default()
            },
        )
        .expect("sibling svg parses");
        assert!(sibling_parsed.tree.is_some());

        // 3) Subsequent standalone SVG with no local @font-face must receive a fontdb holding
        //    only bundled fonts — neither the host face nor the sibling SVG's face.
        let standalone_svg = b"<svg xmlns='http://www.w3.org/2000/svg' width='80' height='40'>\
            <text x='5' y='25' font-size='16'>Hello</text></svg>";
        let standalone_parsed = parse(
            standalone_svg,
            1_000_000,
            Resources {
                fonts: shared,
                ..Default::default()
            },
        )
        .expect("standalone svg parses");
        let tree = standalone_parsed.tree.expect("tree");
        let db = tree.fontdb();
        assert!(!db.is_empty());
        let families: Vec<String> = db
            .faces()
            .flat_map(|f| f.families.iter().map(|(name, _)| name.clone()))
            .collect();
        assert!(
            families.iter().all(|name| name.starts_with("Noto")),
            "standalone SVG fontdb leaked non-bundled faces: {families:?}"
        );
    }
}
