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
use rustyprint_css::properties::types::{FamilyName, FontOpticalSizing, FontStyle, GenericFamily};
use skrifa::raw::{FileRef, TableProvider};
use skrifa::{FontRef, MetadataProvider};
use usvg::fontdb;

use crate::Font;
use crate::fonts::FontChoice;

use super::error::SvgWarning;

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

/// An SVG-declared variable font loaded from a `data:` `@font-face` rule, kept so every
/// selected variation instance can be checked with the PDF subsetter before use.
#[derive(Clone)]
pub(crate) struct SvgVariableFont {
    pub sfnt: Arc<[u8]>,
    pub num_glyphs: u16,
}

/// Effective style for drawing SVG text together with the metadata needed to validate
/// variation instances of SVG-declared variable fonts at selection time.
#[derive(Clone)]
pub(crate) struct SvgTextStyle {
    pub style: Arc<ComputedValues>,
    /// Index in `style.font_rules.faces` where this SVG's own `@font-face` rules start
    /// (earlier faces belong to the host document and are never filtered here).
    pub svg_face_start: usize,
    /// SVG-declared variable fonts loaded into `style.font_rules.faces[svg_face_start..]`.
    pub variable_fonts: Arc<[SvgVariableFont]>,
}

impl SvgTextStyle {
    /// Wraps a style that has no SVG-local `@font-face` rules.
    pub(crate) fn plain(style: Arc<ComputedValues>) -> Self {
        let svg_face_start = style.font_rules.faces.len();
        Self {
            style,
            svg_face_start,
            variable_fonts: Arc::from([]),
        }
    }
}

/// Result of reading all active `@font-face` rules in an SVG's `<style>` sheets.
pub(super) struct SvgFontLoad {
    /// Honoured `@font-face` rules with already-decompressed, validated SFNT bytes.
    pub faces: Vec<FontFace>,
    /// Variable fonts among `faces`, whose selected instances must pass variation subsetting.
    pub variable_fonts: Vec<SvgVariableFont>,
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
    let mut variable_fonts: Vec<SvgVariableFont> = Vec::new();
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
                        if let Some(loaded) = load_data_font(trimmed, remaining_bytes, fonts) {
                            remaining_bytes = remaining_bytes.saturating_sub(loaded.sfnt.len());
                            if loaded.is_variable
                                && !variable_fonts
                                    .iter()
                                    .any(|vf| vf.sfnt.as_ref() == loaded.sfnt.as_ref())
                            {
                                variable_fonts.push(SvgVariableFont {
                                    sfnt: loaded.sfnt.clone(),
                                    num_glyphs: loaded.num_glyphs,
                                });
                            }
                            face.sources.push(FontSource::Data(loaded.sfnt));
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

    SvgFontLoad {
        faces,
        variable_fonts,
        ignored,
    }
}

/// Returns an [`SvgTextStyle`] whose `font_rules` appends `faces` after `base`'s existing
/// rules without mutating `base` (so SVG file fonts stay isolated and inline `<svg>` keeps
/// host document `@font-face` rules).
pub(super) fn with_svg_faces(
    base: Arc<ComputedValues>,
    faces: Vec<FontFace>,
    variable_fonts: Vec<SvgVariableFont>,
) -> SvgTextStyle {
    if faces.is_empty() {
        return SvgTextStyle::plain(base);
    }
    let svg_face_start = base.font_rules.faces.len();
    let mut rules: FontRules = (*base.font_rules).clone();
    rules.faces.extend(faces);
    let mut merged = (*base).clone();
    merged.font_rules = FontRulesRef(Arc::new(rules));
    SvgTextStyle {
        style: Arc::new(merged),
        svg_face_start,
        variable_fonts: Arc::from(variable_fonts),
    }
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

struct LoadedDataFont {
    sfnt: Arc<[u8]>,
    num_glyphs: u16,
    is_variable: bool,
}

/// Decodes, boundedly decompresses, and validates a single `data:` URI font source.
/// Returns the decompressed SFNT/TTC bytes and metadata on success, or `None` if decoding,
/// bounds, axis-record checks, or plain-path PDF-subsetter validation fail.
fn load_data_font(url: &str, max_decoded_bytes: usize, fonts: &Fonts) -> Option<LoadedDataFont> {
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
    if !fonts.can_subset(&shared, 0, num_glyphs, &[]) {
        return None;
    }
    Some(LoadedDataFont {
        sfnt: shared,
        num_glyphs,
        is_variable: !font.axes().is_empty(),
    })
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

/// Cache key for PDF subsetter trial outcomes: distinct decoded font bytes, face index,
/// and canonicalised variation axis coordinates (empty for the plain subsetting path).
#[derive(PartialEq, Eq, Hash)]
struct SubsetKey {
    sfnt: Arc<[u8]>,
    index: u32,
    variations: Vec<([u8; 4], u32)>,
}

fn subset_key(sfnt: &Arc<[u8]>, index: u32, variations: &[([u8; 4], f32)]) -> SubsetKey {
    SubsetKey {
        sfnt: sfnt.clone(),
        index,
        variations: variations
            .iter()
            .map(|&(tag, value)| (tag, (value + 0.0).to_bits()))
            .collect(),
    }
}

/// The fonts given to the SVGs of one document. Each font is given once, without copying
/// its file, and one that cannot be read is not tried again.
#[derive(Clone, Default)]
pub(crate) struct Fonts {
    set: Arc<Mutex<FontSet>>,
    /// PDF subsetter trial callback and document-wide cache of outcomes by distinct font
    /// bytes and variation instance, shared across `fork()` snapshots so each distinct font
    /// and instance is trialled at most once per document.
    subset_check: Arc<SubsetCheck>,
}

#[derive(Default)]
struct SubsetCheck {
    validator: Option<SvgFontValidator>,
    results: Mutex<HashMap<SubsetKey, bool>>,
}

#[derive(Clone, Default)]
struct FontSet {
    /// Every font given so far.
    database: Arc<fontdb::Database>,
    /// The fonts given, each with its place in the database, or none if it cannot be read.
    loaded: Vec<(Font, Option<fontdb::ID>)>,
    /// `cmap`-masked copies loaded for `unicode-range` outlined/pixel text, keyed by raw
    /// masked SFNT bytes so identical masked faces reuse one `fontdb::ID`.
    masked: Vec<(Arc<[u8]>, Option<fontdb::ID>)>,
}

/// Owned SFNT bytes for a `cmap`-masked copy of a font handed to `fontdb`.
struct MaskedBytes(Arc<[u8]>);

impl AsRef<[u8]> for MaskedBytes {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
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

    /// Runs the configured PDF-subsetter validator at most once per distinct font and
    /// variation instance per document.
    pub(super) fn can_subset(
        &self,
        sfnt: &Arc<[u8]>,
        index: u32,
        num_glyphs: u16,
        variations: &[([u8; 4], f32)],
    ) -> bool {
        let Some(validator) = self.subset_check.validator else {
            return true;
        };
        let key = subset_key(sfnt, index, variations);
        if let Ok(cache) = self.subset_check.results.lock()
            && let Some(&ok) = cache.get(&key)
        {
            return ok;
        }
        rustyprint_dom::budget::check_deadline();
        let ok = validator(sfnt, index, num_glyphs, variations);
        if let Ok(mut cache) = self.subset_check.results.lock()
            && cache.len() < MAX_CACHED_SUBSET_TRIALS
        {
            cache.insert(key, ok);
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
        let id = match has_svg_table(font) {
            Some(false) => {
                let source = fontdb::Source::Binary(Arc::new(FontBytes(font.clone())));
                let ids = Arc::make_mut(database).load_font_source(source);
                ids.get(font.index() as usize).copied()
            }
            Some(true) => strip_svg_table(font).and_then(|stripped| {
                let shared: Arc<[u8]> = Arc::from(stripped);
                let source = fontdb::Source::Binary(Arc::new(MaskedBytes(shared)));
                let ids = Arc::make_mut(database).load_font_source(source);
                ids.first().copied()
            }),
            None => None,
        };
        set.loaded.push((font.clone(), id));
        set.database = database.clone();
        id
    }

    /// Loads `font` into `database` with its `cmap` masked so only codepoints allowed by
    /// `font.instance().unicode_range` and NOT already covered by any font in `excluded`
    /// map to non-`.notdef` glyphs. Used so `usvg` outlined and pixel-fallback text select
    /// declared faces per character by `unicode-range`, matching real PDF text.
    fn load_for_usvg(
        &self,
        font: &Font,
        excluded: &[Font],
        database: &mut Arc<fontdb::Database>,
    ) -> Option<fontdb::ID> {
        let include = &font.instance().unicode_range;
        if include.is_empty() && excluded.is_empty() {
            return self.load(font, database);
        }
        let Some(masked_sfnt) = mask_font_cmap(font, include, excluded) else {
            return self.load(font, database);
        };
        let mut set = self.set.lock().ok()?;
        if !Arc::ptr_eq(database, &set.database) {
            *database = set.database.clone();
        }
        if let Some((_, id)) = set
            .masked
            .iter()
            .find(|(bytes, _)| bytes.as_ref() == masked_sfnt.as_slice())
        {
            return *id;
        }
        let shared: Arc<[u8]> = Arc::from(masked_sfnt);
        let source = fontdb::Source::Binary(Arc::new(MaskedBytes(shared.clone())));
        let ids = Arc::make_mut(database).load_font_source(source);
        let id = ids.first().copied();
        set.masked.push((shared, id));
        set.database = database.clone();
        id
    }

    /// Loads a fresh `fontdb::ID` for `font` (sharing its underlying `Arc` bytes with no copy,
    /// while still masking `unicode-range` and stripping any OpenType `SVG ` table) so two
    /// spans that share a primary face but carry different fallback chains get distinct primary
    /// IDs for `usvg`'s `select_fallback` callback.
    fn load_alias_for_usvg(
        &self,
        font: &Font,
        database: &mut Arc<fontdb::Database>,
    ) -> Option<fontdb::ID> {
        let include = &font.instance().unicode_range;
        let masked_bytes = if include.is_empty() {
            None
        } else {
            mask_font_cmap(font, include, &[])
        };
        let mut set = self.set.lock().ok()?;
        if !Arc::ptr_eq(database, &set.database) {
            *database = set.database.clone();
        }
        let id = if let Some(masked_sfnt) = masked_bytes {
            let shared = set
                .masked
                .iter()
                .find(|(bytes, _)| bytes.as_ref() == masked_sfnt.as_slice())
                .map(|(bytes, _)| bytes.clone())
                .unwrap_or_else(|| Arc::from(masked_sfnt));
            let source = fontdb::Source::Binary(Arc::new(MaskedBytes(shared)));
            let ids = Arc::make_mut(database).load_font_source(source);
            ids.first().copied()
        } else {
            match has_svg_table(font) {
                Some(false) => {
                    let source = fontdb::Source::Binary(Arc::new(FontBytes(font.clone())));
                    let ids = Arc::make_mut(database).load_font_source(source);
                    ids.get(font.index() as usize).copied()
                }
                Some(true) => strip_svg_table(font).and_then(|stripped| {
                    let shared: Arc<[u8]> = Arc::from(stripped);
                    let source = fontdb::Source::Binary(Arc::new(MaskedBytes(shared)));
                    let ids = Arc::make_mut(database).load_font_source(source);
                    ids.first().copied()
                }),
                None => None,
            }
        };
        set.database = database.clone();
        id
    }
}

/// Rebuilds a single-face SFNT copy of `font` whose `cmap` table maps only codepoints that
/// lie in `include` (if non-empty) and are not covered by any face in `excluded`.
fn mask_font_cmap(font: &Font, include: &[(u32, u32)], excluded: &[Font]) -> Option<Vec<u8>> {
    let raw = font.data();
    let font_ref = FontRef::from_index(raw, font.index()).ok()?;
    let mut mappings: Vec<(u32, u32)> = Vec::new();
    for (idx, (cp, gid)) in font_ref.charmap().mappings().enumerate() {
        if idx % 4096 == 0 {
            rustyprint_dom::budget::check_deadline();
        }
        let in_include =
            include.is_empty() || include.iter().any(|&(lo, hi)| (lo..=hi).contains(&cp));
        if !in_include {
            continue;
        }
        if let Some(ch) = char::from_u32(cp)
            && excluded.iter().any(|earlier| earlier.covers(ch))
        {
            continue;
        }
        mappings.push((cp, gid.to_u32()));
    }
    mappings.sort_unstable_by_key(|&(cp, _)| cp);
    mappings.dedup_by_key(|entry| entry.0);

    // Group contiguous `(cp, gid)` runs where both `cp` and `gid` step by +1 (cmap format 12).
    let mut groups: Vec<(u32, u32, u32)> = Vec::new();
    for (cp, gid) in mappings {
        if let Some(last) = groups.last_mut()
            && cp == last.1.saturating_add(1)
            && gid == last.2.saturating_add(last.1 - last.0 + 1)
        {
            last.1 = cp;
        } else {
            groups.push((cp, cp, gid));
        }
    }

    let num_groups = u32::try_from(groups.len()).ok()?;
    let fmt12_len = 16u32.checked_add(num_groups.checked_mul(12)?)?;
    // cmap header (4 bytes) + 2 encoding records (16 bytes) = 20 bytes before format 12 subtable.
    let subtable_off: u32 = 20;
    let mut cmap = Vec::with_capacity(usize::try_from(subtable_off.checked_add(fmt12_len)?).ok()?);
    cmap.extend_from_slice(&0u16.to_be_bytes()); // version
    cmap.extend_from_slice(&2u16.to_be_bytes()); // numTables: Unicode (0,4) + Windows (3,10)
    cmap.extend_from_slice(&0u16.to_be_bytes());
    cmap.extend_from_slice(&4u16.to_be_bytes());
    cmap.extend_from_slice(&subtable_off.to_be_bytes());
    cmap.extend_from_slice(&3u16.to_be_bytes());
    cmap.extend_from_slice(&10u16.to_be_bytes());
    cmap.extend_from_slice(&subtable_off.to_be_bytes());
    // Format 12 subtable header (16 bytes).
    cmap.extend_from_slice(&12u16.to_be_bytes());
    cmap.extend_from_slice(&0u16.to_be_bytes());
    cmap.extend_from_slice(&fmt12_len.to_be_bytes());
    cmap.extend_from_slice(&0u32.to_be_bytes()); // language
    cmap.extend_from_slice(&num_groups.to_be_bytes());
    for (start_cp, end_cp, start_gid) in groups {
        cmap.extend_from_slice(&start_cp.to_be_bytes());
        cmap.extend_from_slice(&end_cp.to_be_bytes());
        cmap.extend_from_slice(&start_gid.to_be_bytes());
    }

    // Reassemble single-face SFNT replacing only the `cmap` table and omitting any OpenType
    // `SVG ` table (which `usvg` would otherwise parse with its default file resolver).
    let records = font_ref.table_directory.table_records();
    let mut tables: Vec<([u8; 4], Vec<u8>)> = Vec::with_capacity(records.len());
    let mut replaced_cmap = false;
    for rec in records {
        let tag = rec.tag().to_be_bytes();
        if &tag == b"SVG " {
            continue;
        }
        if &tag == b"cmap" {
            tables.push((tag, cmap.clone()));
            replaced_cmap = true;
            continue;
        }
        let off = usize::try_from(rec.offset()).ok()?;
        let len = usize::try_from(rec.length()).ok()?;
        let end = off.checked_add(len)?;
        let mut slice = raw.get(off..end)?.to_vec();
        if &tag == b"head"
            && let Some(adj) = slice.get_mut(8..12)
        {
            adj.copy_from_slice(&[0, 0, 0, 0]);
        }
        tables.push((tag, slice));
    }
    if !replaced_cmap {
        tables.push((*b"cmap", cmap));
    }
    assemble_single_face_sfnt(font_ref.table_directory.sfnt_version(), tables)
}

/// Reports whether the selected face of `font` carries an OpenType `SVG ` table.
fn has_svg_table(font: &Font) -> Option<bool> {
    let font_ref = FontRef::from_index(font.data(), font.index()).ok()?;
    Some(
        font_ref
            .table_directory
            .table_records()
            .iter()
            .any(|rec| &rec.tag().to_be_bytes() == b"SVG "),
    )
}

/// Rebuilds a single-face SFNT copy of `font` with any OpenType `SVG ` table removed from its
/// table directory so `usvg` never invokes `Tree::from_data(..., &Options::default())` on font
/// glyph documents (X2).
fn strip_svg_table(font: &Font) -> Option<Vec<u8>> {
    let raw = font.data();
    let font_ref = FontRef::from_index(raw, font.index()).ok()?;
    let records = font_ref.table_directory.table_records();
    let mut tables: Vec<([u8; 4], Vec<u8>)> = Vec::with_capacity(records.len());
    for rec in records {
        let tag = rec.tag().to_be_bytes();
        if &tag == b"SVG " {
            continue;
        }
        let off = usize::try_from(rec.offset()).ok()?;
        let len = usize::try_from(rec.length()).ok()?;
        let end = off.checked_add(len)?;
        let mut slice = raw.get(off..end)?.to_vec();
        if &tag == b"head"
            && let Some(adj) = slice.get_mut(8..12)
        {
            adj.copy_from_slice(&[0, 0, 0, 0]);
        }
        tables.push((tag, slice));
    }
    assemble_single_face_sfnt(font_ref.table_directory.sfnt_version(), tables)
}

/// Assembles a valid single-face SFNT from `tables`, sorting the table directory by tag and
/// recomputing table checksums and `head.checksumAdjustment`.
fn assemble_single_face_sfnt(
    sfnt_version: u32,
    mut tables: Vec<([u8; 4], Vec<u8>)>,
) -> Option<Vec<u8>> {
    tables.sort_by_key(|(tag, _)| *tag);

    let num_tables = u16::try_from(tables.len()).ok()?;
    if num_tables == 0 {
        return None;
    }
    let entry_selector = u16::try_from(num_tables.ilog2()).ok()?;
    let search_range = 16u16.checked_mul(1u16.checked_shl(u32::from(entry_selector))?)?;
    let range_shift = num_tables.checked_mul(16)?.checked_sub(search_range)?;

    let sfnt_checksum = |data: &[u8]| -> u32 {
        let mut sum = 0u32;
        for chunk in data.chunks(4) {
            let mut b = [0u8; 4];
            if let Some(dst) = b.get_mut(..chunk.len()) {
                dst.copy_from_slice(chunk);
            }
            sum = sum.wrapping_add(u32::from_be_bytes(b));
        }
        sum
    };

    let dir_size = 12usize.checked_add(tables.len().checked_mul(16)?)?;
    let mut out = Vec::with_capacity(dir_size);
    out.extend_from_slice(&sfnt_version.to_be_bytes());
    out.extend_from_slice(&num_tables.to_be_bytes());
    out.extend_from_slice(&search_range.to_be_bytes());
    out.extend_from_slice(&entry_selector.to_be_bytes());
    out.extend_from_slice(&range_shift.to_be_bytes());

    let mut offset = dir_size;
    let mut head_offset: Option<usize> = None;
    for (tag, data) in &tables {
        if tag == b"head" {
            head_offset = Some(offset);
        }
        out.extend_from_slice(tag);
        out.extend_from_slice(&sfnt_checksum(data).to_be_bytes());
        out.extend_from_slice(&u32::try_from(offset).ok()?.to_be_bytes());
        out.extend_from_slice(&u32::try_from(data.len()).ok()?.to_be_bytes());
        let padded = data.len().checked_add(3)? & !3;
        offset = offset.checked_add(padded)?;
    }
    for (_, data) in &tables {
        out.extend_from_slice(data);
        while !out.len().is_multiple_of(4) {
            out.push(0);
        }
    }
    if let Some(head_off) = head_offset {
        let adj = 0xB1B0_AFBAu32.wrapping_sub(sfnt_checksum(&out));
        if let Some(slot) = out.get_mut(head_off + 8..head_off + 12) {
            slot.copy_from_slice(&adj.to_be_bytes());
        }
    }
    Some(out)
}

/// The style of page text in the font an SVG asks for, where `style` is the style of the
/// SVG: the engine chooses the font from it as it does for page text.
///
/// When `font_size` / `optical_sizing` are provided (from a resolved `usvg::TextSpan`), they
/// are propagated so variable fonts shape at the span's optical size (`opsz`) on both routes.
pub(crate) fn font_style(
    style: &ComputedValues,
    font: &usvg::Font,
    font_size: Option<f32>,
    optical_sizing: Option<usvg::FontOpticalSizing>,
) -> ComputedValues {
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
    if let Some(size) = font_size {
        wanted.font_size = size;
    }
    if let Some(opt) = optical_sizing {
        wanted.font_optical_sizing = match opt {
            usvg::FontOpticalSizing::Auto => FontOpticalSizing::Auto,
            usvg::FontOpticalSizing::None => FontOpticalSizing::None,
        };
    }
    // Propagate explicit SVG `font-variation-settings` (entries in `font.variations()` beyond
    // `usvg`'s own auto-mapped `wght`/`wdth`/`ital`/`slnt` defaults).
    let mut explicit_vars: Vec<([u8; 4], f32)> = Vec::new();
    for v in font.variations() {
        let is_auto = match &v.tag {
            b"wght" => (v.value - wanted.font_weight).abs() < 1e-4,
            b"wdth" => wanted.font_width != 100.0 && (v.value - wanted.font_width).abs() < 1e-4,
            b"ital" => font.style() == usvg::FontStyle::Italic && (v.value - 1.0).abs() < 1e-4,
            b"slnt" => font.style() == usvg::FontStyle::Oblique && (v.value - (-12.0)).abs() < 1e-4,
            _ => false,
        };
        if !is_auto {
            explicit_vars.retain(|(tag, _)| *tag != v.tag);
            explicit_vars.push((v.tag, v.value));
        }
    }
    if !explicit_vars.is_empty() {
        let mut merged: Vec<([u8; 4], f32)> = wanted.font_variation_settings.to_vec();
        for (tag, val) in explicit_vars {
            merged.retain(|(t, _)| *t != tag);
            merged.push((tag, val));
        }
        wanted.font_variation_settings = merged.into();
    }
    wanted
}

fn face_uses_sfnt(face: &FontFace, sfnt: &[u8]) -> bool {
    face.sources.iter().any(|src| match src {
        FontSource::Data(data) => data.as_ref() == sfnt,
        FontSource::Local(_) => false,
    })
}

/// Selects a [`FontChoice`] for `wanted` and checks any selected instance of an SVG-declared
/// variable font against the PDF subsetter at its exact axis coordinates.
///
/// If a selected instance fails, the SVG's own `@font-face` rules for that font and family
/// are excluded from `wanted` (never touching host `@font-face` rules) and selection is re-run
/// so text falls back as if that font had not matched. Returns `(choice, ignored)`.
pub(crate) fn select_guarded(
    text_style: &SvgTextStyle,
    mut wanted: ComputedValues,
    fonts: &Fonts,
) -> (FontChoice, bool) {
    if text_style.variable_fonts.is_empty() {
        return (crate::fonts::select(&wanted), false);
    }
    let mut ignored = false;
    loop {
        let choice = crate::fonts::select(&wanted);
        let mut rejected: Vec<(Arc<str>, Arc<[u8]>)> = Vec::new();
        for candidate in std::iter::once(&choice.font).chain(&choice.fallbacks) {
            let variations = &candidate.instance().variations;
            if variations.is_empty() || candidate.index() != 0 {
                continue;
            }
            let Some(var_font) = text_style
                .variable_fonts
                .iter()
                .find(|vf| vf.sfnt.as_ref() == candidate.data())
            else {
                continue;
            };
            let family = &candidate.instance().family;
            let from_svg = wanted
                .font_rules
                .faces
                .get(text_style.svg_face_start..)
                .is_some_and(|svg_faces| {
                    svg_faces.iter().any(|face| {
                        face.family.eq_ignore_ascii_case(family)
                            && face_uses_sfnt(face, &var_font.sfnt)
                    })
                });
            if !from_svg {
                continue;
            }
            if !fonts.can_subset(&var_font.sfnt, 0, var_font.num_glyphs, variations) {
                ignored = true;
                let already = rejected.iter().any(|(fam, bytes)| {
                    fam.eq_ignore_ascii_case(family) && bytes.as_ref() == var_font.sfnt.as_ref()
                });
                if !already {
                    rejected.push((family.clone(), var_font.sfnt.clone()));
                }
            }
        }
        if rejected.is_empty() {
            return (choice, ignored);
        }
        let mut rules: FontRules = (*wanted.font_rules).clone();
        let before = rules.faces.len();
        let start = text_style.svg_face_start.min(before);
        let svg_faces = rules.faces.split_off(start);
        rules.faces.extend(svg_faces.into_iter().filter(|face| {
            !rejected.iter().any(|(family, sfnt)| {
                face.family.eq_ignore_ascii_case(family) && face_uses_sfnt(face, sfnt)
            })
        }));
        if rules.faces.len() == before {
            return (choice, ignored);
        }
        wanted.font_rules = FontRulesRef(Arc::new(rules));
    }
}

/// Chooses the fonts of SVG text as the engine chooses them for page text with `style`:
/// from its `@font-face` rules and the bundled families, with the same fallbacks.
pub(super) fn font_resolver(
    style: SvgTextStyle,
    fonts: Fonts,
    warnings: Arc<Mutex<Vec<SvgWarning>>>,
) -> usvg::FontResolver<'static> {
    let (select_style, select_fonts, select_warnings) =
        (style.clone(), fonts.clone(), warnings.clone());
    #[derive(Clone)]
    struct SpanFallbacks {
        wanted: ComputedValues,
        entries: Vec<(Font, Vec<Font>)>,
        claimed: Vec<Font>,
    }
    impl SpanFallbacks {
        fn same_font(a: &Font, b: &Font) -> bool {
            a.same_file(b)
                && a.index() == b.index()
                && a.instance().unicode_range == b.instance().unicode_range
        }

        fn same_font_list(a: &[Font], b: &[Font]) -> bool {
            a.len() == b.len() && a.iter().zip(b).all(|(x, y)| Self::same_font(x, y))
        }

        fn same_chain(&self, other: &Self) -> bool {
            self.wanted.font_family == other.wanted.font_family
                && self.wanted.font_weight.to_bits() == other.wanted.font_weight.to_bits()
                && self.wanted.font_width.to_bits() == other.wanted.font_width.to_bits()
                && self.wanted.font_style == other.wanted.font_style
                && self.entries.len() == other.entries.len()
                && self
                    .entries
                    .iter()
                    .zip(&other.entries)
                    .all(|((fa, xa), (fb, xb))| {
                        Self::same_font(fa, fb) && Self::same_font_list(xa, xb)
                    })
                && Self::same_font_list(&self.claimed, &other.claimed)
        }
    }
    let fallbacks_by_id: Arc<Mutex<HashMap<fontdb::ID, SpanFallbacks>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let aliases_by_base: Arc<Mutex<HashMap<fontdb::ID, Vec<fontdb::ID>>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let record_fallbacks = fallbacks_by_id.clone();
    let record_ignored = |list: &Arc<Mutex<Vec<SvgWarning>>>| {
        if let Ok(mut guard) = list.lock()
            && !guard.contains(&SvgWarning::FontFaceIgnored)
        {
            guard.push(SvgWarning::FontFaceIgnored);
        }
    };
    usvg::FontResolver {
        select_font: Box::new(move |font, database| {
            rustyprint_dom::budget::check_deadline();
            let wanted = font_style(&select_style.style, font, None, None);
            let (choice, ignored) = select_guarded(&select_style, wanted.clone(), &select_fonts);
            if ignored {
                record_ignored(&select_warnings);
            }
            let base_id = select_fonts.load_for_usvg(&choice.font, &[], database)?;
            // Track earlier `unicode-range`-restricted faces so each fallback face in `fontdb`
            // excludes codepoints already claimed by an earlier `unicode-range` face, ensuring
            // `usvg` never lets an unrestricted fallback (including script fallback) clobber a
            // `unicode-range` face.
            let mut claimed: Vec<Font> = Vec::new();
            if !choice.font.instance().unicode_range.is_empty() {
                claimed.push(choice.font.clone());
            }
            let mut entries: Vec<(Font, Vec<Font>)> = Vec::with_capacity(choice.fallbacks.len());
            for fb in choice.fallbacks {
                let excludes = claimed.clone();
                if !fb.instance().unicode_range.is_empty() {
                    claimed.push(fb.clone());
                }
                entries.push((fb, excludes));
            }
            let span_fb = SpanFallbacks {
                wanted,
                entries,
                claimed,
            };
            // Each distinct `(primary, fallback chain)` needs its own `fontdb::ID` because
            // `usvg` resolves every span of a `<text>` before shaping any chunk and passes
            // only `used[0]` (the primary ID) to `select_fallback`.
            let reused_id = if let Ok(mut map) = record_fallbacks.lock() {
                if let Some(existing) = map.get(&base_id) {
                    if existing.same_chain(&span_fb) {
                        Some(base_id)
                    } else {
                        aliases_by_base.lock().ok().and_then(|aliases| {
                            aliases.get(&base_id)?.iter().copied().find(|alias_id| {
                                map.get(alias_id)
                                    .is_some_and(|entry| entry.same_chain(&span_fb))
                            })
                        })
                    }
                } else {
                    map.insert(base_id, span_fb.clone());
                    Some(base_id)
                }
            } else {
                Some(base_id)
            };
            if let Some(id) = reused_id {
                return Some(id);
            }
            let alias_id = select_fonts.load_alias_for_usvg(&choice.font, database)?;
            if let Ok(mut map) = record_fallbacks.lock() {
                map.insert(alias_id, span_fb);
            }
            if let Ok(mut aliases) = aliases_by_base.lock() {
                aliases.entry(base_id).or_default().push(alias_id);
            }
            Some(alias_id)
        }),
        select_fallback: Box::new(move |c, used, database| {
            rustyprint_dom::budget::check_deadline();
            let recorded = used
                .first()
                .and_then(|first| fallbacks_by_id.lock().ok()?.get(first).cloned());
            let SpanFallbacks {
                wanted: script_wanted,
                entries: base,
                claimed: script_excludes,
            } = match recorded {
                Some(span_fb) => span_fb,
                None => {
                    let (choice, ignored) = select_guarded(&style, (*style.style).clone(), &fonts);
                    if ignored {
                        record_ignored(&warnings);
                    }
                    SpanFallbacks {
                        wanted: (*style.style).clone(),
                        entries: choice
                            .fallbacks
                            .into_iter()
                            .map(|f| (f, Vec::new()))
                            .collect(),
                        claimed: Vec::new(),
                    }
                }
            };
            base.into_iter()
                .chain(
                    crate::fonts::script_fallback(&script_wanted, c)
                        .into_iter()
                        .map(|f| (f, script_excludes.clone())),
                )
                .filter(|(font, _)| font.covers(c))
                .filter_map(|(font, excludes)| fonts.load_for_usvg(&font, &excludes, database))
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
        let w400 = [(*b"wght", 400.0)];
        let w700 = [(*b"wght", 700.0)];

        assert!(fonts.can_subset(&a, 0, 5, &[]));
        assert!(forked.can_subset(&a_copy, 0, 5, &[]));
        assert_eq!(CALLS.load(Ordering::SeqCst), 1);

        // Each distinct (font, variation instance) runs once across forks, then serves from cache.
        assert!(forked.can_subset(&b, 0, 5, &w400));
        assert!(fonts.can_subset(&b, 0, 5, &w400));
        assert_eq!(CALLS.load(Ordering::SeqCst), 2);

        assert!(fonts.can_subset(&b, 0, 5, &w700));
        assert!(forked.can_subset(&b, 0, 5, &w700));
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

    #[test]
    fn spans_sharing_primary_font_keep_distinct_outline_fallback_chains() {
        let simple_ttf =
            include_bytes!("../../../../tests/fixtures/css-at-rules/assets/simple.ttf");
        let mut b64 = String::new();
        const B64: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        for chunk in simple_ttf.chunks(3) {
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

        // Helper: return the primary font family name of the first glyph in each layouted span.
        let layouted_families = |svg: &str| -> Vec<String> {
            let parsed = parse(svg.as_bytes(), 1_000_000, Resources::default()).expect("parses");
            let tree = parsed.tree.expect("tree");
            let db = tree.fontdb();
            let mut out = Vec::new();
            for node in tree.root().children() {
                if let usvg::Node::Text(text) = node {
                    for span in text.layouted() {
                        if let Some(g) = span.positioned_glyphs.first() {
                            let fam = db
                                .face(g.font)
                                .and_then(|f| f.families.first())
                                .map(|(name, _)| name.clone())
                                .unwrap_or_default();
                            out.push(fam);
                        }
                    }
                }
            }
            out
        };

        // 1) Declared primary (`simple.ttf`, missing 'i') with two different fallback families
        //    in one <text>: span 1 must resolve to Noto Sans, span 2 to Noto Sans Mono.
        let decl_svg = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='300' height='80'>\
             <style>@font-face {{ font-family: 'OnlyA'; src: url('data:font/ttf;base64,{b64}'); }}</style>\
             <text x='10' y='40' font-size='24' stroke='#000' stroke-width='0.5'>\
               <tspan font-family='OnlyA, sans-serif'>iiii</tspan>\
               <tspan font-family='OnlyA, monospace' x='10' y='70'>iiii</tspan>\
             </text></svg>"
        );
        let decl_fams = layouted_families(&decl_svg);
        assert_eq!(
            decl_fams,
            vec!["Noto Sans".to_string(), "Noto Sans Mono".to_string()],
            "two spans sharing declared primary must keep their own fallback fonts"
        );

        // 2) Same shared primary with `serif` vs `sans-serif` script fallback on Arabic:
        //    span 1 (`OnlyA, serif`) -> Noto Naskh Arabic, span 2 (`OnlyA, sans-serif`) -> Noto Sans Arabic.
        let arabic_svg = format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='300' height='80'>\
             <style>@font-face {{ font-family: 'OnlyA'; src: url('data:font/ttf;base64,{b64}'); }}</style>\
             <text x='10' y='40' font-size='24' stroke='#000' stroke-width='0.5'>\
               <tspan font-family='OnlyA, serif'>العربية</tspan>\
               <tspan font-family='OnlyA, sans-serif' x='10' y='70'>العربية</tspan>\
             </text></svg>"
        );
        let arabic_fams = layouted_families(&arabic_svg);
        assert_eq!(
            arabic_fams,
            vec![
                "Noto Naskh Arabic".to_string(),
                "Noto Sans Arabic".to_string()
            ],
            "two spans sharing primary must keep their own script fallback fonts"
        );
    }
}
