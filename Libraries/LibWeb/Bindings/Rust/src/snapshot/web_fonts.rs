/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The fonts that the @font-face rules of a document had loaded, https://drafts.csswg.org/css-font-loading/
//!
//! Without them, the first layout of a loaded page would have the text in a fallback font. The faces come back with
//! their style sheets, and one whose font is not in the file loads it again. One whose font could not be loaded, or is
//! installed on the system, loads nothing, so no event tells the page of it a second time.

use ak::Utf16String;
use libgfx_rust::font_data::FontData;
use libjs_rust::api::{CellHeader, Gc};
use libweb_rust::dom::node_class::NodeClassId;
use libweb_rust::dom::node_ref::NodeRef;

use super::groups::{Group, NOTHING, object};
use super::parts::{NodePart, is_document_of_window, part};
use super::prelude::*;
use super::{as_document, name_of_cell};
use crate::css::font_face::{FaceOfRule, FontFace, FontFaceLoadStatus};
use crate::css::font_face_set::SavedFontFaceSet;
use crate::performance_timeline::performance_timeline::PerformanceTimeline;

pub(super) const GROUP: Group = Group {
    node_parts: &[part::<SavedFontFaceSet>(), part::<LoadedFonts>()],
    ..NOTHING
};

/// The most that one font, and all fonts of a document, may add to the file.
const LARGEST_FONT: usize = 8 * 1024 * 1024;
const LARGEST_FONTS_OF_DOCUMENT: usize = 32 * 1024 * 1024;

pub(super) fn is_face_of_rule(cell: Gc<CellHeader>) -> bool {
    name_of_cell(cell) == "FontFace" && object::<FontFace>(cell).is_css_connected()
}

impl NodePart for SavedFontFaceSet {
    const NAME: &'static str = "document.fonts";
    const CLASS: NodeClassId = NodeClassId::Document;

    fn of(writer: &mut Writer<'_>, node: NodeRef) -> Option<Self> {
        if !is_document_of_window(writer, node) {
            return None;
        }
        as_document(node).font_computer().fonts().saved(writer.defer_gc())
    }

    fn restore(self, loader: &mut Loader<'_>, node: NodeRef) -> Result<(), Refusal> {
        after_insertion(loader, Stage::Elements, move |loader| {
            let fonts = as_document(node).font_computer().fonts();
            fonts.restore(loader.vm(), self, loader.defer_gc());
            Ok(())
        });
        Ok(())
    }
}

#[derive(Snapshot)]
struct LoadedFonts {
    #[snapshot("fonts")]
    fonts: Vec<LoadedFont>,
    #[snapshot("faces")]
    faces: Vec<LoadedFace>,
}

#[derive(Snapshot)]
struct LoadedFont {
    #[snapshot("SFNT file")]
    file: SavedBytes,
    /// The loaded page does not fetch these again for the font.
    #[snapshot("fetched URLs")]
    fetched_urls: Vec<Utf16String>,
}

#[derive(Snapshot)]
struct LoadedFace {
    #[snapshot("rule")]
    rule: FaceOfRule,
    #[snapshot("font")]
    font: FontOfFace,
    #[snapshot("in the failure period")]
    is_in_failure_period: bool,
}

#[derive(Snapshot)]
enum FontOfFace {
    #[snapshot("in the file")]
    InTheFile(#[snapshot("place")] u64),
    #[snapshot("installed on the system")]
    Installed,
    #[snapshot("none, as loading failed")]
    None,
}

impl NodePart for LoadedFonts {
    const NAME: &'static str = "loaded fonts of rules";
    const CLASS: NodeClassId = NodeClassId::Document;

    fn of(writer: &mut Writer<'_>, node: NodeRef) -> Option<Self> {
        if !is_document_of_window(writer, node) {
            return None;
        }
        let mut saved = Self {
            fonts: Vec::new(),
            faces: Vec::new(),
        };
        let mut size = 0;
        let mut places = std::collections::HashMap::new();
        let font_computer = as_document(node).font_computer();
        for face in font_computer.fonts().faces_of_rules(writer.defer_gc()) {
            let Some(rule) = face.face_of_rule(writer.vm()) else {
                continue;
            };
            let loaded_font = face.loaded_font();
            let font = match loaded_font.as_ref().map(|font| font.file_of_page()) {
                None if face.load_status() == FontFaceLoadStatus::Error => FontOfFace::None,
                None => continue,
                Some(None) => FontOfFace::Installed,
                Some(Some(_)) if face.font_must_not_be_stored() => {
                    note_loss("a web font that is not in the file and loads again");
                    continue;
                }
                Some(Some(file)) => {
                    // NB: The faces of a font that is loaded once, such as a variable one, lend the same bytes.
                    let place = places.entry(file.as_ptr_range()).or_insert_with(|| {
                        if file.len() > LARGEST_FONT || size + file.len() > LARGEST_FONTS_OF_DOCUMENT {
                            note_loss("a web font that is not in the file and loads again");
                            return None;
                        }
                        size += file.len();
                        saved.fonts.push(LoadedFont {
                            file: SavedBytes(file.to_vec()),
                            fetched_urls: loaded_font
                                .iter()
                                .flat_map(|font| font_computer.urls_fetched_for_font(font))
                                .collect(),
                        });
                        Some(saved.fonts.len() as u64 - 1)
                    });
                    let Some(place) = *place else {
                        continue;
                    };
                    FontOfFace::InTheFile(place)
                }
            };
            saved.faces.push(LoadedFace {
                rule,
                font,
                is_in_failure_period: face.is_in_failure_period(),
            });
        }
        (!saved.faces.is_empty()).then_some(saved)
    }

    fn restore(mut self, loader: &mut Loader<'_>, node: NodeRef) -> Result<(), Refusal> {
        // NB: By then the document has the faces of its style sheets.
        after_insertion(loader, Stage::Interaction, move |loader| {
            let vm = loader.vm();
            let fonts = self
                .fonts
                .iter()
                .map(|font| FontData::unpack(&font.file.0).and_then(|font| font.typeface(0, None)))
                .collect::<Result<Vec<_>, _>>()
                .map_err(Refusal::damaged)?;
            let font_computer = as_document(node).font_computer();
            for (font, saved) in fonts.iter().zip(&self.fonts) {
                font_computer.add_font_of_saved_page(font, saved.fetched_urls.clone());
            }
            let faces = font_computer.fonts().faces_of_rules(loader.defer_gc());
            for face in faces {
                let Some(rule) = face.face_of_rule(vm) else {
                    continue;
                };
                let Some(index) = self.faces.iter().position(|saved| saved.rule == rule) else {
                    continue;
                };
                let saved = self.faces.remove(index);
                let font = match saved.font {
                    FontOfFace::InTheFile(place) => {
                        let font = usize::try_from(place).ok().and_then(|place| fonts.get(place));
                        Some(
                            font.ok_or_else(|| Refusal::damaged("a font face has a font that is none"))?
                                .clone(),
                        )
                    }
                    // NB: Without it, the face loads what its other sources name, as on a new page.
                    FontOfFace::Installed => face.installed_font(),
                    FontOfFace::None => {
                        face.restore_failed_load(vm);
                        None
                    }
                };
                if let Some(font) = font {
                    face.restore_loaded_font(vm, font, saved.is_in_failure_period);
                }
            }
            let realm = loader.realm();
            once_loaded(loader, move |vm, _| {
                let timeline = PerformanceTimeline::of(vm, realm);
                for url in self.fonts.iter().flat_map(|font| &font.fetched_urls) {
                    timeline.forget_resource_that_loads_again_unnoticed(url);
                }
            });
            Ok(())
        });
        Ok(())
    }
}
