//! Fonts installed on the computer, found through `fontique`.

use std::collections::HashMap;
use std::sync::Arc;

use fontique::{
    Attributes, Collection, CollectionOptions, FallbackKey, FontStyle, FontWeight, FontWidth,
    GenericFamily, QueryFamily, QueryStatus, SourceCache,
};

use crate::Font;
use crate::library::{FallbackQuery, HanForm, is_cjk, normalized};

/// A font file, the font in it, and the variation settings applied, with values as bits.
type LoadedKey = (u64, u32, Vec<([u8; 4], u32)>);

pub(crate) struct SystemFonts {
    collection: Collection,
    sources: SourceCache,
    /// Family names by their letters and digits, because PDF names have no spaces.
    families: HashMap<String, String>,
    /// Fonts by origin, so that the same one is not loaded twice.
    loaded: HashMap<LoadedKey, Option<Font>>,
}

impl SystemFonts {
    pub(crate) fn new() -> Self {
        let mut collection = Collection::new(CollectionOptions {
            shared: false,
            system_fonts: true,
        });
        let families = collection
            .family_names()
            .map(|name| (normalized(name), name.to_owned()))
            .collect();
        Self {
            collection,
            sources: SourceCache::default(),
            families,
            loaded: HashMap::new(),
        }
    }

    /// Returns a font of the first of these families that is installed.
    pub(crate) fn by_family(&mut self, names: &[&str], query: &FallbackQuery) -> Option<Font> {
        let name = names.iter().find_map(|name| {
            let key = normalized(name);
            let plain = ["psmt", "mt", "ps"]
                .iter()
                .find_map(|suffix| key.strip_suffix(suffix));
            self.families
                .get(&key)
                .or_else(|| self.families.get(plain?))
        })?;
        let name = name.clone();
        self.search(&[QueryFamily::Named(&name)], None, query, None)
    }

    /// Returns a font that has a glyph for `character`.
    pub(crate) fn for_char(
        &mut self,
        character: char,
        script: Option<[u8; 4]>,
        query: &FallbackQuery,
    ) -> Option<Font> {
        let language = query.language.as_deref();
        let key = if is_cjk(character) {
            let form = HanForm::new(query.script.or(script), language);
            let script = script.unwrap_or(*b"Hani");
            FallbackKey::from((script, form.language()))
        } else {
            let primary = language.and_then(|language| language.split(['-', '_']).next());
            FallbackKey::from((script.unwrap_or(*b"Zyyy"), primary.unwrap_or("und")))
        };
        // The fallback of the script comes first, then families that cover signs and pictures.
        self.search(&[], Some(key), query, Some(character))
            .or_else(|| {
                let text = if query.monospace {
                    GenericFamily::Monospace
                } else if query.serif {
                    GenericFamily::Serif
                } else {
                    GenericFamily::SansSerif
                };
                let families = [
                    QueryFamily::Generic(text),
                    QueryFamily::Generic(GenericFamily::SystemUi),
                    QueryFamily::Named("Segoe UI Symbol"),
                    QueryFamily::Named("Apple Symbols"),
                    QueryFamily::Named("Noto Sans Symbols"),
                    QueryFamily::Named("Noto Sans Symbols 2"),
                    QueryFamily::Generic(GenericFamily::Math),
                    QueryFamily::Generic(GenericFamily::Emoji),
                ];
                self.search(&families, None, query, Some(character))
            })
    }

    fn search(
        &mut self,
        families: &[QueryFamily<'_>],
        fallback: Option<FallbackKey>,
        query: &FallbackQuery,
        character: Option<char>,
    ) -> Option<Font> {
        let style = if query.italic {
            FontStyle::Italic
        } else {
            FontStyle::Normal
        };
        let loaded = &mut self.loaded;
        let mut search = self.collection.query(&mut self.sources);
        search.set_attributes(Attributes::new(
            FontWidth::NORMAL,
            style,
            FontWeight::new(f32::from(query.weight)),
        ));
        search.set_families(families.iter().copied());
        if let Some(key) = fallback {
            search.set_fallbacks(key);
        }
        let mut found = None;
        search.matches_with(|candidate| {
            // This check needs no copy of the file, which can be large.
            let covers = |character: char| {
                let charmap = candidate.charmap();
                charmap.is_some_and(|map| map.map(character).is_some_and(|glyph| glyph != 0))
            };
            if !character.is_none_or(covers) {
                return QueryStatus::Continue;
            }
            let settings: Vec<([u8; 4], f32)> = candidate
                .synthesis
                .variation_settings()
                .iter()
                .map(|(tag, value)| (tag.to_be_bytes(), *value))
                .collect();
            let bits = settings.iter().map(|(tag, value)| (*tag, value.to_bits()));
            let key = (candidate.blob.id(), candidate.index, bits.collect());
            let font = loaded.entry(key).or_insert_with(|| {
                // shortcut: a collection is copied once for each of its fonts that is used; share
                // the bytes by file if memory use matters.
                let bytes: Arc<[u8]> = candidate.blob.data().into();
                let font = Font::from_bytes(bytes, candidate.index).ok()?;
                Some(font.with_variations(&settings))
            });
            // Both parsers have to agree that the glyph exists.
            let usable = font.as_ref().filter(|font| {
                character.is_none_or(|character| font.glyph_for_char(character).is_some())
            });
            match usable {
                Some(font) => {
                    found = Some(font.clone());
                    QueryStatus::Stop
                }
                None => QueryStatus::Continue,
            }
        });
        found
    }
}
