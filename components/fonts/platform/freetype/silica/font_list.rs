/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Native Silica OS font discovery over `/fonts` (`fonts:ro` signed OS font bundle).
//!
//! Parses TrueType/OpenType/TTC metadata directly with `read-fonts` and `skrifa` —
//! zero `fontconfig` or external C XML parsers.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use log::debug;
use read_fonts::FileRef::{Collection, Font as SingleFont};
use read_fonts::{FileRef, FontRef, TableProvider};
use servo_base::text::UnicodeBlockMethod;
use skrifa::string::StringId;
use skrifa::{GlyphId, MetadataProvider};
use style::Atom;
use style::values::computed::font::GenericFontFamily;
use style::values::computed::{
    FontStyle as StyleFontStyle, FontWeight as StyleFontWeight, FontWidth as StyleFontWidth,
};

use crate::platform::add_noto_fallback_families;
use crate::{
    EmojiPresentationPreference, FallbackFontSelectionOptions, FontIdentifier, FontTemplate,
    FontTemplateDescriptor, LocalFontIdentifier, LowercaseFontFamilyName,
};

const SILICA_FONTS_DIR: &str = "/fonts";
const UNICODE_BLOCK_SET_WORDS: usize = 6;

static FONT_LIST: LazyLock<FontList> = LazyLock::new(FontList::scan);

#[derive(Clone, Copy, Debug, Default)]
struct UnicodeBlockSet([u64; UNICODE_BLOCK_SET_WORDS]);

impl UnicodeBlockSet {
    fn insert(&mut self, index: usize) {
        let word = index / 64;
        if word < self.0.len() {
            self.0[word] |= 1u64 << (index % 64);
        }
    }

    fn contains(&self, index: usize) -> bool {
        let word = index / 64;
        word < self.0.len() && (self.0[word] & (1u64 << (index % 64))) != 0
    }
}

#[derive(Clone, Debug)]
struct FontEntry {
    filepath: String,
    face_index: u16,
    weight: f32,
    width: StyleFontWidth,
    italic: bool,
    unicode_range: UnicodeBlockSet,
}

#[derive(Clone, Debug)]
struct FontFamily {
    name: String,
    fonts: Vec<FontEntry>,
}

#[derive(Clone, Debug)]
struct FontAlias {
    from: &'static str,
    to: &'static str,
}

struct FontList {
    families: Vec<FontFamily>,
    aliases: Vec<FontAlias>,
}

fn collect_font_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            collect_font_files(&path, out);
        } else if let Some(ext) = path.extension().and_then(OsStr::to_str) {
            if ext.eq_ignore_ascii_case("ttf")
                || ext.eq_ignore_ascii_case("otf")
                || ext.eq_ignore_ascii_case("ttc")
            {
                out.push(path);
            }
        }
    }
}

fn extract_family_name(font: &FontRef<'_>) -> Option<String> {
    // Prefer Typographic Family (16), then standard Family Name (1).
    for id in [StringId::TYPOGRAPHIC_FAMILY_NAME, StringId::FAMILY_NAME] {
        let mut iter = font.localized_strings(id);
        let english = iter
            .clone()
            .english_or_first()
            .map(|s| s.to_string())
            .filter(|s| !s.is_empty());
        if english.is_some() {
            return english;
        }
        if let Some(first) = iter.next().map(|s| s.to_string()).filter(|s| !s.is_empty()) {
            return Some(first);
        }
    }
    None
}

fn extract_font_entry(font: &FontRef<'_>, face_index: u16, filepath: &str) -> (String, FontEntry) {
    let family = extract_family_name(font).unwrap_or_else(|| "Noto Sans".to_string());
    let weight = font
        .os2()
        .map(|os2| os2.us_weight_class() as f32)
        .unwrap_or(400.0);
    let width = font
        .os2()
        .map(|os2| match os2.us_width_class() {
            1 => StyleFontWidth::ULTRA_CONDENSED,
            2 => StyleFontWidth::EXTRA_CONDENSED,
            3 => StyleFontWidth::CONDENSED,
            4 => StyleFontWidth::SEMI_CONDENSED,
            6 => StyleFontWidth::SEMI_EXPANDED,
            7 => StyleFontWidth::EXPANDED,
            8 => StyleFontWidth::EXTRA_EXPANDED,
            9 => StyleFontWidth::ULTRA_EXPANDED,
            _ => StyleFontWidth::NORMAL,
        })
        .unwrap_or(StyleFontWidth::NORMAL);
    let italic = font
        .post()
        .map(|p| p.italic_angle() != 0i32.into())
        .unwrap_or(false)
        || font
            .os2()
            .map(|os2| (os2.fs_selection().bits() & 0x01) != 0)
            .unwrap_or(false);

    let mut unicode_range = UnicodeBlockSet::default();
    for (cp, glyph) in font.charmap().mappings() {
        if glyph == GlyphId::NOTDEF {
            continue;
        }
        if let Some(block) = char::from_u32(cp).and_then(|c| c.block()) {
            unicode_range.insert(block as usize);
        }
    }

    (
        family,
        FontEntry {
            filepath: filepath.to_string(),
            face_index,
            weight,
            width,
            italic,
            unicode_range,
        },
    )
}

impl FontList {
    fn scan() -> Self {
        let mut files = Vec::new();
        collect_font_files(Path::new(SILICA_FONTS_DIR), &mut files);
        files.sort();

        let mut family_map: HashMap<String, Vec<FontEntry>> = HashMap::new();
        for path in &files {
            let Ok(bytes) = fs::read(path) else {
                continue;
            };
            let Some(path_str) = path.to_str() else {
                continue;
            };
            let Ok(file_ref) = FileRef::new(&bytes) else {
                continue;
            };
            match file_ref {
                SingleFont(font) => {
                    let (name, entry) = extract_font_entry(&font, 0, path_str);
                    debug!("silica fonts: indexed {} ({})", name, path_str);
                    family_map.entry(name).or_default().push(entry);
                },
                Collection(ttc) => {
                    for (idx, font_res) in ttc.iter().enumerate() {
                        if let Ok(font) = font_res {
                            let (name, entry) = extract_font_entry(&font, idx as u16, path_str);
                            family_map.entry(name).or_default().push(entry);
                        }
                    }
                },
            }
        }

        let mut families: Vec<FontFamily> = family_map
            .into_iter()
            .map(|(name, fonts)| FontFamily { name, fonts })
            .collect();
        families.sort_by(|a, b| a.name.cmp(&b.name));

        let aliases = vec![
            FontAlias { from: "sans-serif", to: "Noto Sans" },
            FontAlias { from: "system-ui", to: "Noto Sans" },
            FontAlias { from: "ui-sans-serif", to: "Noto Sans" },
            FontAlias { from: "Arial", to: "Noto Sans" },
            FontAlias { from: "Helvetica", to: "Noto Sans" },
            FontAlias { from: "Helvetica Neue", to: "Noto Sans" },
            FontAlias { from: "DejaVu Sans", to: "Noto Sans" },
            FontAlias { from: "Liberation Sans", to: "Noto Sans" },
            FontAlias { from: "Segoe UI", to: "Noto Sans" },
            FontAlias { from: "Roboto", to: "Noto Sans" },
            FontAlias { from: "serif", to: "Noto Serif" },
            FontAlias { from: "ui-serif", to: "Noto Serif" },
            FontAlias { from: "Times New Roman", to: "Noto Serif" },
            FontAlias { from: "Times", to: "Noto Serif" },
            FontAlias { from: "Georgia", to: "Noto Serif" },
            FontAlias { from: "monospace", to: "Noto Sans Mono" },
            FontAlias { from: "ui-monospace", to: "Noto Sans Mono" },
            FontAlias { from: "Courier New", to: "Noto Sans Mono" },
            FontAlias { from: "Courier", to: "Noto Sans Mono" },
            FontAlias { from: "Consolas", to: "Noto Sans Mono" },
            FontAlias { from: "DejaVu Sans Mono", to: "Noto Sans Mono" },
            FontAlias { from: "Liberation Mono", to: "Noto Sans Mono" },
            FontAlias { from: "emoji", to: "Noto Color Emoji" },
        ];

        Self { families, aliases }
    }

    fn find_family(&self, name: &str) -> Option<&FontFamily> {
        self.families
            .iter()
            .find(|f| f.name.eq_ignore_ascii_case(name))
    }

    fn find_alias(&self, name: &str) -> Option<&FontAlias> {
        self.aliases
            .iter()
            .find(|a| a.from.eq_ignore_ascii_case(name))
    }
}

pub(crate) fn for_each_available_family<F>(mut callback: F)
where
    F: FnMut(&str),
{
    for family in &FONT_LIST.families {
        callback(&family.name);
    }
    for alias in &FONT_LIST.aliases {
        callback(alias.from);
    }
}

pub(crate) fn for_each_variation<F>(family_name: &str, mut callback: F)
where
    F: FnMut(FontTemplate),
{
    let mut emit = |entry: &FontEntry| {
        let local_font_identifier = LocalFontIdentifier {
            path: Atom::from(entry.filepath.clone()),
            face_index: entry.face_index,
            named_instance_index: 0,
        };
        let style = if entry.italic {
            StyleFontStyle::ITALIC
        } else {
            StyleFontStyle::NORMAL
        };
        let descriptor = FontTemplateDescriptor::new(
            StyleFontWeight::from_float(entry.weight),
            entry.width,
            style,
        );
        callback(FontTemplate::new(
            FontIdentifier::Local(local_font_identifier),
            descriptor,
            None,
        ));
    };

    if let Some(family) = FONT_LIST.find_family(family_name) {
        for entry in &family.fonts {
            emit(entry);
        }
        return;
    }

    if let Some(alias) = FONT_LIST.find_alias(family_name) {
        let resolved = FONT_LIST
            .find_family(alias.to)
            .or_else(|| FONT_LIST.find_family("Noto Sans"))
            .or_else(|| FONT_LIST.families.first());
        if let Some(family) = resolved {
            for entry in &family.fonts {
                emit(entry);
            }
        }
    }
}

pub fn fallback_font_families(options: FallbackFontSelectionOptions) -> Vec<&'static str> {
    let mut families = Vec::new();
    let character = options.character;
    if options.presentation_preference == EmojiPresentationPreference::Emoji {
        families.push("Noto Color Emoji");
    }
    add_noto_fallback_families(options, &mut families);

    if let Some(block) = character.block() {
        let idx = block as usize;
        for family in &FONT_LIST.families {
            if family.fonts.iter().any(|f| f.unicode_range.contains(idx)) {
                families.push(family.name.as_str());
            }
        }
    } else {
        for family in &FONT_LIST.families {
            families.push(family.name.as_str());
        }
    }

    families.push("Noto Sans");
    families
}

pub(crate) fn default_system_generic_font_family(
    generic: GenericFontFamily,
) -> LowercaseFontFamilyName {
    match generic {
        GenericFontFamily::Monospace => {
            if FONT_LIST.find_family("Noto Sans Mono").is_some() {
                "Noto Sans Mono".into()
            } else {
                "Noto Sans".into()
            }
        },
        GenericFontFamily::Serif => {
            if FONT_LIST.find_family("Noto Serif").is_some() {
                "Noto Serif".into()
            } else {
                "Noto Sans".into()
            }
        },
        _ => "Noto Sans".into(),
    }
}
