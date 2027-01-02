/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The font faces of a document, https://drafts.csswg.org/css-font-loading/. The style sheets of a loaded page make those
//! of @font-face rules again, which then get the fonts that they had. A page that comes back fetches none of them, as it
//! would have its text in another font until then, and as an address may have another font by now.

use std::collections::{HashMap, HashSet};

use libjs_rust::api::{CellHeader, Gc, Object, Vm};
use libsnapshot_rust::{Refusal, Snapshot, SnapshotInParts, Writer};

use super::parts_of_style_sheets::wrapper_of;
use super::wrappers::ReferenceToWrapper;
use super::{PageLoader, PageWriter, Stage};
use crate::bindings::interface::{Ref, create_wrapper_without_object, give_wrapper_to_object};
use crate::bindings::world::StoredPromise;
use crate::css::font_face::{FontFace, SavedFontLoad};
use crate::css::font_face_set::FontFaceSet;
use crate::dom::document::CppDocument;

/// The faces of @font-face rules when a page is saved, with the number of the rule in the document.
pub(super) struct FacesOfRules(HashMap<Gc<CellHeader>, u32>);

impl FacesOfRules {
    pub(super) fn of(vm: &Vm, document: &CppDocument) -> Self {
        let mut faces = HashMap::new();
        document.font_computer().for_each_face_of_rule(vm, &mut |number, face| {
            faces.insert(face.upcast(), number);
        });
        Self(faces)
    }

    /// The number of the rule, if the object is the face of one.
    pub(super) fn number_of(&self, face: Gc<CellHeader>) -> Option<u32> {
        self.0.get(&face).copied()
    }

    pub(super) fn without_an_object(&self) -> HashSet<Gc<CellHeader>> {
        let faces = self.0.keys().copied();
        faces.filter(|&face| wrapper_of(face).is_none()).collect()
    }
}

fn face_at(cell: Gc<CellHeader>) -> Ref<FontFace> {
    cell.downcast().expect("it is a font face")
}

/// The object by which scripts know the face of a rule, which is there once the style sheets are back.
pub(super) fn make_wrapper_of_face(page: &PageLoader<'_>, number: u32) -> Gc<Object> {
    let wrapper = create_wrapper_without_object::<FontFace>(page.vm, page.realm);
    page.in_stage(Stage::FontFaces, move |page| {
        let face = page.document.font_computer().connect_face_of_rule(page.vm, number);
        match face.is_some_and(|face| give_wrapper_to_object(face, wrapper)) {
            true => Ok(()),
            false => Err(Refusal::damaged(
                "a font face is of a rule that the document does not have",
            )),
        }
    });
    wrapper.upcast()
}

#[derive(Snapshot)]
pub(super) struct SavedFonts {
    #[snapshot("faces of rules")]
    faces_of_rules: Vec<SavedFaceOfRule>,
    #[snapshot("set")]
    set: SavedFontFaceSet,
}

#[derive(Snapshot)]
struct SavedFaceOfRule {
    #[snapshot("number of its rule")]
    number: u32,
    #[snapshot("load")]
    load: SavedFontLoad,
    #[snapshot("wrapper")]
    wrapper: Option<ReferenceToWrapper>,
}

/// What a file has of document.fonts.
#[derive(Snapshot)]
pub(crate) struct SavedFontFaceSet {
    /// The faces of rules come before these.
    #[snapshot("faces that script added")]
    pub(crate) faces_of_script: Vec<Ref<FontFace>>,
    #[snapshot("ready promise")]
    pub(crate) ready_promise: StoredPromise,
    #[snapshot("is ready")]
    pub(crate) ready_promise_is_resolved: bool,
}

impl SavedFontFaceSet {
    fn of(set: &FontFaceSet) -> Self {
        let mut faces_of_script = Vec::new();
        set.for_each_face_that_script_added(&mut |face| faces_of_script.push(face));
        Self {
            faces_of_script,
            ready_promise: set.ready_promise(),
            ready_promise_is_resolved: set.ready_promise_is_resolved(),
        }
    }

    /// For the set of a document that is loaded, which has the faces of the rules by now.
    fn restore(self, vm: &Vm, set: &FontFaceSet) {
        for face in self.faces_of_script {
            set.add_css_connected_font(vm, face);
        }
        set.synchronize_css_connected_font_order(vm);
        set.set_ready_promise(self.ready_promise, self.ready_promise_is_resolved);
    }
}

impl SavedFonts {
    pub(super) fn of(page: &PageWriter<'_>) -> Self {
        let mut faces: Vec<_> = page.faces_of_rules.0.iter().collect();
        faces.sort_by_key(|(_, number)| **number);
        let mut fonts = Vec::new();
        Self {
            faces_of_rules: faces
                .into_iter()
                .map(|(&face, &number)| SavedFaceOfRule {
                    number,
                    load: SavedFontLoad::of(&face_at(face), &mut fonts),
                    wrapper: wrapper_of(face),
                })
                .collect(),
            set: SavedFontFaceSet::of(&page.document.font_computer().fonts()),
        }
    }

    pub(super) fn refuse_what_files_lack(page: &PageWriter<'_>, writer: &mut Writer<'_>) {
        let font_computer = page.document.font_computer();
        font_computer.refuse_what_files_lack(writer);
        FontFaceSet::refuse_what_files_lack(&font_computer.fonts(), writer);
        for &face in page.faces_of_rules.0.keys() {
            FontFace::refuse_what_files_lack(&face_at(face), writer);
        }
    }

    pub(super) fn restore(self, page: &PageLoader<'_>) {
        page.in_stage(Stage::FontFaces, move |page| {
            let font_computer = page.document.font_computer();
            let mut fonts = Vec::new();
            for saved in self.faces_of_rules {
                let face = font_computer.connect_face_of_rule(page.vm, saved.number);
                let face =
                    face.ok_or_else(|| Refusal::damaged("a font is of a rule that the document does not have"))?;
                saved.load.restore(page.vm, &face, &mut fonts)?;
            }
            self.set.restore(page.vm, &font_computer.fonts());
            Ok(())
        });
    }
}
