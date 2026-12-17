/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Native Silica OS font discovery over `/fonts` (`fonts:ro` signed OS font bundle).
//!
//! Parses TrueType/OpenType/TTC metadata directly with `read-fonts` and `skrifa` —
//! zero `fontconfig` or external C XML parsers.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io;
use std::os::silica::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use log::{debug, warn};
use read_fonts::{FontRef, TableProvider};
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

/// The tables of a font that say what it is called, how it looks and which
/// characters it has.
const DESCRIBING_TABLES: [&[u8; 4]; 6] = [b"OS/2", b"cmap", b"head", b"maxp", b"name", b"post"];

fn read_exact_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<()> {
    let mut done = 0;
    while done < buf.len() {
        match file.read_at(&mut buf[done..], offset + done as u64)? {
            0 => return Err(io::ErrorKind::UnexpectedEof.into()),
            n => done += n,
        }
    }
    Ok(())
}

fn be_u32(bytes: &[u8], at: usize) -> u32 {
    u32::from_be_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

/// Where each font of `file` starts: a collection holds several.
fn face_offsets(file: &File) -> io::Result<Vec<u64>> {
    let mut header = [0; 12];
    read_exact_at(file, &mut header, 0)?;
    if &header[..4] != b"ttcf" {
        return Ok(vec![0]);
    }
    // A face is told apart by 16 bits.
    let count = be_u32(&header, 8).min(u16::MAX as u32) as usize;
    let mut offsets = vec![0; count * 4];
    read_exact_at(file, &mut offsets, 12)?;
    Ok((0..count)
        .map(|i| be_u32(&offsets, i * 4) as u64)
        .collect())
}

/// The font at `start` of `file` with nothing but its [`DESCRIBING_TABLES`].
/// The outlines, which are nearly all of a file, are read when the font is
/// used, not by every process that asks which fonts there are.
fn read_description(file: &File, start: u64) -> io::Result<Vec<u8>> {
    const HEADER: usize = 12;
    const RECORD: usize = 16;
    let length = file.metadata()?.len();

    let mut header = [0; HEADER];
    read_exact_at(file, &mut header, start)?;
    let mut records = vec![0; u16::from_be_bytes([header[4], header[5]]) as usize * RECORD];
    read_exact_at(file, &mut records, start + HEADER as u64)?;
    let wanted: Vec<&[u8]> = records
        .chunks_exact(RECORD)
        .filter(|record| DESCRIBING_TABLES.iter().any(|tag| record[..4] == tag[..]))
        .collect();

    header[4..6].copy_from_slice(&(wanted.len() as u16).to_be_bytes());
    let mut font = header.to_vec();
    font.resize(HEADER + wanted.len() * RECORD, 0);
    for (i, record) in wanted.into_iter().enumerate() {
        let (offset, size) = (be_u32(record, 8) as u64, be_u32(record, 12) as u64);
        if offset + size > length {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        let at = font.len();
        font.resize(at + size as usize, 0);
        read_exact_at(file, &mut font[at..], offset)?;
        font.resize(font.len().next_multiple_of(4), 0);
        let to = &mut font[HEADER + i * RECORD..][..RECORD];
        to.copy_from_slice(record);
        to[8..12].copy_from_slice(&(at as u32).to_be_bytes());
    }
    Ok(font)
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
            let Some(path_str) = path.to_str() else {
                continue;
            };
            let faces = File::open(path).and_then(|file| Ok((face_offsets(&file)?, file)));
            let (offsets, file) = match faces {
                Ok(faces) => faces,
                Err(error) => {
                    warn!("silica fonts: {path_str}: {error}");
                    continue;
                },
            };
            for (index, start) in offsets.into_iter().enumerate() {
                let font = match read_description(&file, start) {
                    Ok(font) => font,
                    Err(error) => {
                        warn!("silica fonts: {path_str}, face {index}: {error}");
                        continue;
                    },
                };
                let Ok(font) = FontRef::new(&font) else {
                    continue;
                };
                let (name, entry) = extract_font_entry(&font, index as u16, path_str);
                debug!("silica fonts: indexed {name} ({path_str})");
                family_map.entry(name).or_default().push(entry);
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
