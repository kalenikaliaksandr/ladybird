/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The objects by which scripts know the style sheet of an element, its rules, the lists that they are in, their
//! declarations and their media. The sheet makes each of them as script asks for it, so the file has the way to them,
//! such as cssRules, 3, style, and what script has changed about them. A sheet that script has constructed has a record of
//! its own, see constructed_style_sheets, and so only the others are parts of it.

use std::collections::{HashMap, HashSet};

use libjs_rust::api::{CellHeader, Class, Gc, Object, Realm, Vm, class_of};
use libsnapshot_rust::stream::{ByteReader, ByteWriter};
use libsnapshot_rust::{Refusal, SnapshotInParts, Writer};
use libweb_rust::NativeStyleSheetFlag;
use libweb_rust::dom::node_class::NodeClassId;
use libweb_rust::dom::node_ref::NodeRef;

use super::interfaces::object_at;
use super::wrappers::ReferenceToWrapper;
use super::{EMBEDDER, PageLoader, Stage, nodes};
use crate::bindings::interface::{
    Interface, InterfaceCell, Ref, create_wrapper_without_object, give_wrapper_to_object,
};
use crate::bindings::world::{BrandedCallContext, with_call_context};
use crate::css::css_container_rule::CSSContainerRule;
use crate::css::css_counter_style_rule::CSSCounterStyleRule;
use crate::css::css_font_face_descriptors::CSSFontFaceDescriptors;
use crate::css::css_font_face_rule::CSSFontFaceRule;
use crate::css::css_font_feature_values_rule::CSSFontFeatureValuesRule;
use crate::css::css_font_palette_values_rule::CSSFontPaletteValuesRule;
use crate::css::css_function_declarations::CSSFunctionDeclarations;
use crate::css::css_function_descriptors::CSSFunctionDescriptors;
use crate::css::css_function_rule::CSSFunctionRule;
use crate::css::css_keyframe_rule::CSSKeyframeRule;
use crate::css::css_keyframes_rule::CSSKeyframesRule;
use crate::css::css_layer_block_rule::CSSLayerBlockRule;
use crate::css::css_layer_statement_rule::CSSLayerStatementRule;
use crate::css::css_margin_rule::CSSMarginRule;
use crate::css::css_media_rule::CSSMediaRule;
use crate::css::css_namespace_rule::CSSNamespaceRule;
use crate::css::css_nested_declarations::CSSNestedDeclarations;
use crate::css::css_page_descriptors::CSSPageDescriptors;
use crate::css::css_page_rule::CSSPageRule;
use crate::css::css_position_try_descriptors::CSSPositionTryDescriptors;
use crate::css::css_position_try_rule::CSSPositionTryRule;
use crate::css::css_property_rule::CSSPropertyRule;
use crate::css::css_rule::AnyCSSRule;
use crate::css::css_rule_list::CSSRuleList;
use crate::css::css_scope_rule::CSSScopeRule;
use crate::css::css_starting_style_rule::CSSStartingStyleRule;
use crate::css::css_style_properties::CSSStyleProperties;
use crate::css::css_style_rule::CSSStyleRule;
use crate::css::css_style_sheet::CSSStyleSheet;
use crate::css::css_supports_rule::CSSSupportsRule;
use crate::css::link_style::associated_style_sheet;
use crate::css::media_list::MediaList;

static INTERFACES: &[InterfaceOfPart] = &[
    interface::<CSSContainerRule>(),
    interface::<CSSCounterStyleRule>(),
    interface::<CSSFontFaceDescriptors>(),
    interface::<CSSFontFaceRule>(),
    interface::<CSSFontFeatureValuesRule>(),
    interface::<CSSFontPaletteValuesRule>(),
    interface::<CSSFunctionDeclarations>(),
    interface::<CSSFunctionDescriptors>(),
    interface::<CSSFunctionRule>(),
    interface::<CSSKeyframeRule>(),
    interface::<CSSKeyframesRule>(),
    interface::<CSSLayerBlockRule>(),
    interface::<CSSLayerStatementRule>(),
    interface::<CSSMarginRule>(),
    interface::<CSSMediaRule>(),
    interface::<CSSNamespaceRule>(),
    interface::<CSSNestedDeclarations>(),
    interface::<CSSPageDescriptors>(),
    interface::<CSSPageRule>(),
    interface::<CSSPositionTryDescriptors>(),
    interface::<CSSPositionTryRule>(),
    interface::<CSSPropertyRule>(),
    interface::<CSSRuleList>(),
    interface::<CSSScopeRule>(),
    interface::<CSSStartingStyleRule>(),
    interface::<CSSStyleProperties>(),
    interface::<CSSStyleRule>(),
    interface::<CSSStyleSheet>(),
    interface::<CSSSupportsRule>(),
    interface::<MediaList>(),
];

struct InterfaceOfPart {
    name: &'static str,
    class: &'static Class,
    create_wrapper: fn(&Vm, Gc<Realm>) -> Gc<CellHeader>,
    give_wrapper: fn(Gc<CellHeader>, Gc<CellHeader>) -> bool,
    refuse_what_files_lack: fn(Gc<CellHeader>, &mut Writer<'_>),
}

const fn interface<T: Interface + SnapshotInParts>() -> InterfaceOfPart {
    InterfaceOfPart {
        name: T::NAME,
        class: T::CELL_CLASS.class(),
        create_wrapper: |vm, realm| create_wrapper_without_object::<T>(vm, realm).upcast(),
        give_wrapper: |cell, wrapper| {
            let wrapper = wrapper.downcast().expect("create_wrapper() has made it");
            give_wrapper_to_object::<T>(object_at(cell), wrapper)
        },
        refuse_what_files_lack: |cell, writer| T::refuse_what_files_lack(&object_at::<T>(cell), writer),
    }
}

/// From an object to one that it keeps.
#[derive(Clone, Copy)]
enum Step {
    CssRules,
    RuleAt(u32),
    Style,
    Media,
}

mod choice_of_step {
    pub(super) const CSS_RULES: u8 = 0;
    pub(super) const RULE_AT: u8 = 1;
    pub(super) const STYLE: u8 = 2;
    pub(super) const MEDIA: u8 = 3;
}

impl Step {
    fn write(self, output: &mut ByteWriter) {
        match self {
            Self::CssRules => output.byte(choice_of_step::CSS_RULES),
            Self::RuleAt(index) => {
                output.byte(choice_of_step::RULE_AT);
                output.unsigned(index.into());
            }
            Self::Style => output.byte(choice_of_step::STYLE),
            Self::Media => output.byte(choice_of_step::MEDIA),
        }
    }

    fn read(input: &mut ByteReader<'_>) -> Result<Self, Refusal> {
        match input.byte()? {
            choice_of_step::CSS_RULES => Ok(Self::CssRules),
            choice_of_step::RULE_AT => input.index().map(Self::RuleAt),
            choice_of_step::STYLE => Ok(Self::Style),
            choice_of_step::MEDIA => Ok(Self::Media),
            _ => Err(Refusal::unknown_choice()),
        }
    }
}

#[derive(Clone, Copy)]
enum Part {
    Sheet(Ref<CSSStyleSheet>),
    Rules(Ref<CSSRuleList>),
    Rule(AnyCSSRule),
    Declarations(Gc<CellHeader>),
    Media(Ref<MediaList>),
}

impl Part {
    fn cell(self) -> Gc<CellHeader> {
        match self {
            Self::Sheet(sheet) => sheet.upcast(),
            Self::Rules(rules) => rules.upcast(),
            Self::Rule(rule) => rule.cell(),
            Self::Declarations(cell) => cell,
            Self::Media(media) => media.upcast(),
        }
    }

    /// The objects that it keeps already.
    fn parts(self) -> Vec<(Step, Self)> {
        let (rules, declarations, media) = match self {
            Self::Sheet(sheet) => (sheet.existing_rule_list(), None, sheet.existing_media()),
            Self::Rules(rules) => {
                return rules
                    .existing_objects()
                    .map(|(index, rule)| (Step::RuleAt(index), Self::Rule(rule)))
                    .collect();
            }
            Self::Rule(rule) => {
                let media = match rule {
                    AnyCSSRule::CSSMediaRule(rule) => rule.existing_media(),
                    _ => None,
                };
                (rule.existing_child_rules(), rule.existing_declarations(), media)
            }
            Self::Declarations(_) | Self::Media(_) => (None, None, None),
        };
        let rules = rules.map(|rules| (Step::CssRules, Self::Rules(rules)));
        let declarations = declarations.map(|cell| (Step::Style, Self::Declarations(cell)));
        let media = media.map(|media| (Step::Media, Self::Media(media)));
        rules.into_iter().chain(declarations).chain(media).collect()
    }

    /// The object that the step leads to, which is made if there is none yet.
    fn part(self, cx: &BrandedCallContext<'_>, step: Step) -> Option<Self> {
        let vm = cx.vm();
        match (self, step) {
            (Self::Sheet(sheet), Step::CssRules) => Some(Self::Rules(sheet.rule_list(vm))),
            (Self::Sheet(sheet), Step::Media) => sheet.media(cx).ok().map(Self::Media),
            (Self::Rules(rules), Step::RuleAt(index)) => {
                let index = index as usize;
                (index < rules.native_length()).then(|| Self::Rule(rules.rule_at(vm, index)))
            }
            (Self::Rule(rule), Step::CssRules) => rule.child_rules(vm).map(Self::Rules),
            (Self::Rule(rule), Step::Style) => rule.declarations(cx).map(Self::Declarations),
            (Self::Rule(AnyCSSRule::CSSMediaRule(rule)), Step::Media) => rule.media(cx).ok().map(Self::Media),
            _ => None,
        }
    }
}

/// Which of the objects that come from a style sheet an object is.
#[derive(Clone)]
pub(super) struct PlaceInStyleSheet {
    /// The element that has the style sheet, or the CSSStyleSheet that script has constructed.
    pub(super) owner: Gc<CellHeader>,
    interface: &'static InterfaceOfPart,
    way: Vec<Step>,
}

impl PlaceInStyleSheet {
    pub(super) fn write_way(&self, output: &mut ByteWriter) {
        output.name(self.interface.name);
        output.unsigned(self.way.len() as u64);
        for step in &self.way {
            step.write(output);
        }
    }

    pub(super) fn read_way(owner: Gc<CellHeader>, input: &mut ByteReader<'_>) -> Result<Self, Refusal> {
        let name = input.name()?;
        let interface = INTERFACES.iter().find(|interface| interface.name == name);
        let interface = interface.ok_or_else(|| Refusal::damaged("style sheets have no such objects"))?;
        let number_of_steps = input.index()?;
        let way = (0..number_of_steps)
            .map(|_| Step::read(input))
            .collect::<Result<_, _>>()?;
        Ok(Self { owner, interface, way })
    }

    /// The object by which scripts know this. The style sheet is not there yet, so what it is of is only found later.
    pub(super) fn make_wrapper(&self, page: &PageLoader<'_>) -> Gc<Object> {
        let wrapper = (self.interface.create_wrapper)(page.vm, page.realm);
        let place = self.clone();
        page.in_stage(Stage::AfterStyleSheets, move |page| {
            let object = with_call_context(page.vm, page.realm, |cx| place.find(cx));
            match object.is_some_and(|object| (place.interface.give_wrapper)(object, wrapper)) {
                true => Ok(()),
                false => Err(Refusal::damaged(
                    "an object is of something that its style sheet does not have",
                )),
            }
        });
        wrapper.downcast().expect("it is an object")
    }

    fn find(&self, cx: &BrandedCallContext<'_>) -> Option<Gc<CellHeader>> {
        let sheet = match nodes::as_node(self.owner) {
            Some(element) => sheet_of_element(cx, element)?,
            None => self.owner.downcast()?,
        };
        let mut way = self.way.iter();
        let part = way.try_fold(Part::Sheet(sheet), |part, &step| part.part(cx, step))?;
        let is_of_interface = core::ptr::eq(class_of(part.cell()), self.interface.class);
        is_of_interface.then(|| part.cell())
    }
}

fn sheet_of_element(cx: &BrandedCallContext<'_>, element: NodeRef) -> Option<Ref<CSSStyleSheet>> {
    let can_have_sheet = matches!(
        element.class_id(),
        NodeClassId::HTMLStyleElement | NodeClassId::HTMLLinkElement
    );
    can_have_sheet
        .then(|| associated_style_sheet(cx, element.cell()))
        .flatten()
}

/// Those that there are when a page is saved.
pub(super) struct PartsOfStyleSheets {
    places: HashMap<Gc<CellHeader>, PlaceInStyleSheet>,
    of_owners: HashMap<Gc<CellHeader>, Vec<Gc<CellHeader>>>,
}

impl PartsOfStyleSheets {
    pub(super) fn of(vm: &Vm, realm: Gc<Realm>, cells: &[Gc<CellHeader>]) -> Self {
        let mut parts = Self {
            places: HashMap::new(),
            of_owners: HashMap::new(),
        };
        with_call_context(vm, realm, |cx| {
            let cells_with_class = cells.iter().filter(|cell| !(EMBEDDER.has_no_class)(**cell));
            let sheets = cells_with_class.filter_map(|cell| -> Option<Ref<CSSStyleSheet>> { cell.downcast() });
            for sheet in sheets {
                if sheet.native().flag(NativeStyleSheetFlag::Constructed) {
                    parts.add_all_of(sheet.upcast(), sheet);
                } else if let Some(element) = element_with_sheet(cx, sheet) {
                    parts.add_all_of(nodes::cell_of(element.cell()), sheet);
                }
            }
        });
        parts
    }

    fn add_all_of(&mut self, owner: Gc<CellHeader>, sheet: Ref<CSSStyleSheet>) {
        let cells = self.of_owners.entry(owner).or_default();
        let mut rest = vec![(Part::Sheet(sheet), Vec::new())];
        while let Some((part, way)) = rest.pop() {
            for (step, next) in part.parts() {
                rest.push((next, [way.as_slice(), &[step]].concat()));
            }
            let cell = part.cell();
            if cell == owner {
                continue;
            }
            let mut interfaces = INTERFACES.iter();
            // NB: What is of another interface, such as an @import rule, refuses the page as any other unknown object.
            if let Some(interface) = interfaces.find(|interface| core::ptr::eq(interface.class, class_of(cell))) {
                cells.push(cell);
                self.places.insert(cell, PlaceInStyleSheet { owner, interface, way });
            }
        }
    }

    pub(super) fn place_of(&self, cell: Gc<CellHeader>) -> Option<&PlaceInStyleSheet> {
        self.places.get(&cell)
    }

    pub(super) fn wrappers_of(&self, owner: Gc<CellHeader>) -> Vec<ReferenceToWrapper> {
        let cells = self.of_owners.get(&owner).map_or(&[][..], Vec::as_slice);
        cells.iter().filter_map(|&cell| wrapper_of(cell)).collect()
    }

    /// Those that only the engine has asked for. The loaded page makes them as it needs them.
    pub(super) fn without_an_object(&self) -> HashSet<Gc<CellHeader>> {
        let cells = self.places.keys().copied();
        cells.filter(|&cell| wrapper_of(cell).is_none()).collect()
    }

    pub(super) fn refuse_what_files_lack(&self, writer: &mut Writer<'_>) {
        for (cell, place) in &self.places {
            (place.interface.refuse_what_files_lack)(*cell, writer);
        }
    }
}

/// The object by which scripts know the cell, which has to be one of an interface.
pub(super) fn wrapper_of(cell: Gc<CellHeader>) -> Option<ReferenceToWrapper> {
    // SAFETY: The cell is a live object of an interface.
    ReferenceToWrapper::of_interface_cell(unsafe { InterfaceCell::from_raw(cell.as_ptr().cast()) })
}

/// The element that the sheet is of, unless it has lost it.
fn element_with_sheet(cx: &BrandedCallContext<'_>, sheet: Ref<CSSStyleSheet>) -> Option<NodeRef> {
    // SAFETY: Garbage collection is deferred while a page is saved.
    let owner = unsafe { sheet.native().owner_node_cell(cx) }?;
    let owner = nodes::as_node(nodes::cell_of(owner))?;
    (sheet_of_element(cx, owner) == Some(sheet)).then_some(owner)
}
