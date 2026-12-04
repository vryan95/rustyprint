//! Font bridge between SVG text and the engine's bundled and document fonts.

use std::sync::{Arc, Mutex};

use resvg::usvg;
use rustyprint_css::ComputedValues;
use rustyprint_css::properties::types::{FamilyName, FontStyle, GenericFamily};
use usvg::fontdb;

use crate::Font;

/// The size of text that sets none, in CSS pixels: `medium`, as in a browser.
pub(super) const MEDIUM_FONT_SIZE: f32 = 16.0;

/// The fonts given to the SVGs of one document. Each font is given once, without copying
/// its file, and one that cannot be read is not tried again.
#[derive(Clone, Default)]
pub(crate) struct Fonts(Arc<Mutex<FontSet>>);

#[derive(Default)]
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
    /// The database an SVG starts from: every font given so far.
    pub(super) fn database(&self) -> Arc<fontdb::Database> {
        self.0
            .lock()
            .map(|set| set.database.clone())
            .unwrap_or_default()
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
        let mut set = self.0.lock().ok()?;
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
    usvg::FontResolver {
        select_font: Box::new(move |font, database| {
            let wanted = font_style(&select_style, font);
            select_fonts.load(&crate::fonts::select(&wanted).font, database)
        }),
        select_fallback: Box::new(move |c, used, database| {
            let choice = crate::fonts::select(&style);
            choice
                .fallbacks
                .into_iter()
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
}
