/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Capability-scoped font discovery for Silica.
//!
//! Fonts are discovered exclusively from `/bundle/fonts/` (backed by the app's
//! read-only `bundle` directory capability; zero ambient `/usr/share/fonts` or
//! `fontconfig` access).

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use log::warn;
use read_fonts::{FileRef, FontRef, TableProvider};
use servo_base::text::UnicodeBlockMethod;
use skrifa::{GlyphId, MetadataProvider};
use style::Atom;
use style::values::computed::font::GenericFontFamily;
use style::values::computed::{
    FontStyle as StyleFontStyle, FontWeight as StyleFontWeight, FontWidth as StyleFontWidth,
};

use crate::{
    FallbackFontSelectionOptions, FontIdentifier, FontTemplate, FontTemplateDescriptor,
    LocalFontIdentifier, LowercaseFontFamilyName,
};

const BUNDLE_FONTS_DIR: &str = "/bundle/fonts";
const UNICODE_BLOCK_SET_WORDS: usize = 6;

static FONT_LIST: LazyLock<FontList> = LazyLock::new(FontList::scan);

#[derive(Clone, Copy, Debug, Default)]
struct UnicodeBlockSet([u64; UNICODE_BLOCK_SET_WORDS]);

impl UnicodeBlockSet {
    fn insert(&mut self, index: usize) {
        let word = index / 64;
        if word < UNICODE_BLOCK_SET_WORDS {
            self.0[word] |= 1u64 << (index % 64);
        }
    }

    fn contains(&self, index: usize) -> bool {
        let word = index / 64;
        word < UNICODE_BLOCK_SET_WORDS && (self.0[word] & (1u64 << (index % 64))) != 0
    }
}

#[derive(Clone, Debug)]
struct FontEntry {
    filepath: String,
    face_index: u16,
    weight: f32,
    italic: bool,
    width: StyleFontWidth,
    unicode_blocks: UnicodeBlockSet,
}

#[derive(Clone, Debug)]
struct FontFamily {
    name: String,
    fonts: Vec<FontEntry>,
}

struct FontList {
    families: Vec<FontFamily>,
    sans_serif: String,
    serif: String,
    monospace: String,
}

fn scan_font_files(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return files;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_file() {
            let is_font = path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|ext| {
                    ext.eq_ignore_ascii_case("ttf") ||
                        ext.eq_ignore_ascii_case("otf") ||
                        ext.eq_ignore_ascii_case("ttc")
                });
            if is_font {
                files.push(path);
            }
        }
    }
    files.sort();
    files
}

fn parse_face(font_ref: &FontRef<'_>, face_index: u16, path: &str) -> Option<(String, FontEntry)> {
    let name_table = font_ref.name().ok()?;
    let family_name = name_table
        .name_record()
        .iter()
        .filter(|r| r.name_id().to_u16() == 1)
        .find_map(|r| r.string(name_table.string_data()).ok().map(|s| s.to_string()))?;

    let italic = font_ref
        .post()
        .map(|p| p.italic_angle() != 0i32.into())
        .unwrap_or(false);

    let (weight, width) = match font_ref.os2() {
        Ok(os2) => {
            let w = os2.us_weight_class().clamp(100, 900) as f32;
            let wd = match os2.us_width_class() {
                1..=4 => StyleFontWidth::CONDENSED,
                6..=9 => StyleFontWidth::EXPANDED,
                _ => StyleFontWidth::NORMAL,
            };
            (w, wd)
        },
        Err(_) => (400.0, StyleFontWidth::NORMAL),
    };

    let mut unicode_blocks = UnicodeBlockSet::default();
    for (cp, glyph) in font_ref.charmap().mappings() {
        if glyph == GlyphId::NOTDEF {
            continue;
        }
        if let Some(block) = char::from_u32(cp).and_then(|c| c.block()) {
            unicode_blocks.insert(block as usize);
        }
    }

    Some((
        family_name,
        FontEntry {
            filepath: path.to_owned(),
            face_index,
            weight,
            italic,
            width,
            unicode_blocks,
        },
    ))
}

impl FontList {
    fn scan() -> Self {
        let mut by_family: HashMap<String, Vec<FontEntry>> = HashMap::new();
        for path in scan_font_files(Path::new(BUNDLE_FONTS_DIR)) {
            let Some(path_str) = path.to_str() else {
                continue;
            };
            let Ok(bytes) = fs::read(&path) else {
                warn!("Failed to read bundled font {path_str}");
                continue;
            };
            let Ok(file_ref) = FileRef::new(&bytes) else {
                warn!("Invalid font file {path_str}");
                continue;
            };
            match file_ref {
                FileRef::Font(font) => {
                    if let Some((fam, entry)) = parse_face(&font, 0, path_str) {
                        by_family.entry(fam).or_default().push(entry);
                    }
                },
                FileRef::Collection(coll) => {
                    for (idx, font) in coll.iter().enumerate() {
                        if let Ok(font) = font &&
                            idx <= u16::MAX as usize &&
                            let Some((fam, entry)) = parse_face(&font, idx as u16, path_str)
                        {
                            by_family.entry(fam).or_default().push(entry);
                        }
                    }
                },
            }
        }

        let mut families: Vec<FontFamily> = by_family
            .into_iter()
            .map(|(name, fonts)| FontFamily { name, fonts })
            .collect();
        families.sort_by(|a, b| a.name.cmp(&b.name));

        let pick = |needles: &[&str]| -> String {
            for needle in needles {
                if let Some(f) = families
                    .iter()
                    .find(|f| f.name.to_ascii_lowercase().contains(needle))
                {
                    return f.name.clone();
                }
            }
            families
                .first()
                .map(|f| f.name.clone())
                .unwrap_or_else(|| "DejaVu Sans".to_owned())
        };

        let sans_serif = pick(&["sans", "inter", "noto sans", "liberation sans", "dejavu sans"]);
        let serif = pick(&["serif", "noto serif", "liberation serif", "dejavu serif"]);
        let monospace = pick(&["mono", "jetbrains", "dejavu sans mono", "liberation mono"]);

        Self {
            families,
            sans_serif,
            serif,
            monospace,
        }
    }

    fn find_family(&self, name: &str) -> Option<&FontFamily> {
        if let Some(f) = self
            .families
            .iter()
            .find(|f| f.name.eq_ignore_ascii_case(name))
        {
            return Some(f);
        }
        let target = match name.to_ascii_lowercase().as_str() {
            "sans-serif" | "system-ui" | "ui-sans-serif" | "arial" | "helvetica" | "segoe ui" => {
                &self.sans_serif
            },
            "serif" | "ui-serif" | "times" | "times new roman" | "georgia" => &self.serif,
            "monospace" | "ui-monospace" | "courier" | "courier new" | "consolas" => {
                &self.monospace
            },
            _ => return None,
        };
        self.families
            .iter()
            .find(|f| f.name.eq_ignore_ascii_case(target))
    }
}

pub(crate) fn for_each_available_family<F>(mut callback: F)
where
    F: FnMut(&str),
{
    for family in &FONT_LIST.families {
        callback(&family.name);
    }
    for alias in [
        "sans-serif",
        "serif",
        "monospace",
        "system-ui",
        "ui-sans-serif",
        "ui-serif",
        "ui-monospace",
    ] {
        callback(alias);
    }
}

pub(crate) fn for_each_variation<F>(family_name: &str, mut callback: F)
where
    F: FnMut(FontTemplate),
{
    let Some(family) = FONT_LIST.find_family(family_name) else {
        return;
    };
    for font in &family.fonts {
        let local_font_identifier = LocalFontIdentifier {
            path: Atom::from(font.filepath.clone()),
            face_index: font.face_index,
            named_instance_index: 0,
        };
        let descriptor = FontTemplateDescriptor::new(
            StyleFontWeight::from_float(font.weight),
            font.width,
            if font.italic {
                StyleFontStyle::ITALIC
            } else {
                StyleFontStyle::NORMAL
            },
        );
        callback(FontTemplate::new(
            FontIdentifier::Local(local_font_identifier),
            descriptor,
            None,
        ));
    }
}

pub fn fallback_font_families(options: FallbackFontSelectionOptions) -> Vec<&'static str> {
    let mut result = Vec::new();
    if let Some(block) = options.character.block() {
        let index = block as usize;
        for family in &FONT_LIST.families {
            if family.fonts.iter().any(|f| f.unicode_blocks.contains(index)) {
                result.push(family.name.as_str());
            }
        }
    }
    if result.is_empty() {
        for family in &FONT_LIST.families {
            result.push(family.name.as_str());
        }
    }
    result
}

pub(crate) fn default_system_generic_font_family(
    generic: GenericFontFamily,
) -> LowercaseFontFamilyName {
    match generic {
        GenericFontFamily::Serif => FONT_LIST.serif.clone().into(),
        GenericFontFamily::Monospace => FONT_LIST.monospace.clone().into(),
        _ => FONT_LIST.sans_serif.clone().into(),
    }
}
