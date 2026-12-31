/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! CSSStyleSheet, https://drafts.csswg.org/cssom/#the-cssstylesheet-interface

use std::rc::Rc;

use ak::Utf16String;
use libjs_rust::api::{GcRefCell, Trace, Vm};
use libweb_rust::dom::bindings::OnMainThread;
use libweb_rust::fonts::ScopeSheet;
use libweb_rust::{
    NativeMediaList, NativeRuleList, NativeRuleType, NativeStyleSheet, NativeStyleSheetFlag, StyleSheetSource, domurl,
};
use libweb_rust::{while_serializing_each_longhand_without_loss, while_serializing_without_loss};

use super::css_grouping_rule::{insertion_error, validate_rule_removal};
use super::css_import_rule::CSSImportRule;
use super::css_rule::{AnyCSSRule, RuleText, on_main_thread};
use super::css_rule_list::CSSRuleList;
use super::font_computer::disconnect_font_faces_in_sheet;
use super::media_list::MediaList;
use super::style_sheet::StyleSheet;
use crate::bindings::conversions::UsvString;
use crate::bindings::global_object::{realm_window_associated_document, window_from_global_object};
use crate::bindings::interface::{
    Ref, Wrappable, allocate, inherits, interface_cell, interface_object_ref, realm_of_node_document,
    with_temporary_execution_context_and_callbacks,
};
use crate::bindings::promise::deferred_invoke;
use crate::bindings::world::BrandedCallContext;
use crate::bindings::world::StoredPromise;
use crate::bindings::{Exception, WebIdlResult};
use crate::css::link_style::sheet_of;
use crate::dom::document::CppDocument;
use crate::fetch::request::ReferrerPolicy;
use crate::snapshot::prelude::*;
use libsnapshot_rust::bits::FlagsOf;
use libweb_rust::dom::node_ref::NodeRef;
use libweb_rust::dom::page_snapshot::{self as dom_snapshot, SavedSheet};

/// The union (MediaList or DOMString) of CSSStyleSheetInit.
pub(crate) enum MediaListOrDOMString {
    MediaList(Ref<MediaList>),
    DOMString(Utf16String),
}

// https://drafts.csswg.org/cssom/#dictdef-cssstylesheetinit
pub(crate) struct CSSStyleSheetInit {
    pub(crate) base_url: Option<Utf16String>,
    pub(crate) media: MediaListOrDOMString,
    pub(crate) disabled: bool,
}

#[derive(Trace)]
#[repr(C)]
pub(crate) struct CSSStyleSheet {
    style_sheet: StyleSheet,
    /// The object itself, which its rules refer to.
    object: GcRefCell<Option<Ref<CSSStyleSheet>>>,
    rules: GcRefCell<Option<Ref<CSSRuleList>>>,
}

impl Wrappable for CSSStyleSheet {
    const TRACED_ON_OWNER_THREAD_ONLY: bool = true;
    const OWNS_EXTERNAL_MEMORY: bool = true;

    fn external_memory_size(&self) -> usize {
        let size = self.native().external_memory_size();
        // NB: The list of the rules reports them, once there is one.
        if self.rules.borrow().is_some() {
            return size;
        }
        size.saturating_add(self.native_rules().cssom_external_memory_size())
    }
}

inherits!(CSSStyleSheet, StyleSheet, style_sheet);

impl CSSStyleSheet {
    /// The object of `sheet`, which the first call creates.
    pub(crate) fn of_native(vm: &Vm, sheet: &NativeStyleSheet) -> Ref<Self> {
        let object = sheet.cssom_sheet(|| interface_object_ref(Self::create(vm, sheet)));
        interface_cell(&object).object()
    }

    fn create(vm: &Vm, sheet: &NativeStyleSheet) -> Ref<Self> {
        let parent_style_sheet = sheet.with_parent(|parent| Self::of_native(vm, parent));
        let owner_rule = sheet.with_owner_import(|import| CSSImportRule::of_import(vm, import));
        let object = allocate(vm, |_| Self {
            style_sheet: StyleSheet::new(ScopeSheet::new(sheet), parent_style_sheet, owner_rule),
            object: GcRefCell::new(None),
            rules: GcRefCell::new(None),
        });
        *object.object.borrow_mut(vm) = Some(object);
        object
    }

    /// The list of the rules, which the first call creates.
    pub(crate) fn rule_list(&self, vm: &Vm) -> Ref<CSSRuleList> {
        if let Some(rules) = *self.rules.borrow() {
            return rules;
        }
        let object = self.object.borrow().expect("a sheet knows its object");
        let rules = CSSRuleList::create_for_sheet(vm, object);
        *self.rules.borrow_mut(vm) = Some(rules);
        rules
    }

    pub(crate) fn native_rules(&self) -> Rc<NativeRuleList> {
        self.style_sheet.native_rules()
    }

    pub(crate) fn native(&self) -> &NativeStyleSheet {
        self.style_sheet.native()
    }

    // https://drafts.csswg.org/cssom/#dom-cssstylesheet-cssstylesheet
    pub(crate) fn construct(cx: &BrandedCallContext<'_>, options: CSSStyleSheetInit) -> WebIdlResult<Ref<Self>> {
        let window = window_from_global_object(cx.realm().global_object()).expect("CSSStyleSheet is only in windows");
        Self::create_constructed(cx, &window.associated_document(), options)
    }

    /// The steps of https://drafts.csswg.org/cssom/#dom-cssstylesheet-cssstylesheet, given `document`, the associated
    /// Document for the current principal global object.
    pub(crate) fn create_constructed(
        cx: impl OnMainThread,
        document: &CppDocument,
        options: CSSStyleSheetInit,
    ) -> WebIdlResult<Ref<Self>> {
        // 1. Construct a new CSSStyleSheet object sheet.
        // NB: The sheet is made below, once what it is made of is known.

        // 2. Set sheet’s location to the base URL of the associated Document for the current principal global object.
        let location = document.base_url();

        // 3. Set sheet’s stylesheet base URL to the baseURL attribute value from options.
        let base_url = match &options.base_url {
            // AD-HOC: This isn't explicitly mentioned in the specification, but multiple modern browsers do this.
            Some(base_url) => Some(
                domurl::parse(base_url.as_units(), Some(location.as_url_ref()), None).ok_or_else(|| {
                    Exception::dom("NotAllowedError", "Constructed style sheets must have a valid base URL")
                })?,
            ),
            None => None,
        };

        // 12. If the media attribute of options is a string, create a MediaList object from the string and assign it as
        //     sheet’s media. Otherwise, serialize a media query list from the attribute and then create a MediaList
        //     object from the resulting string and set it as sheet’s media.
        let media = match options.media {
            MediaListOrDOMString::MediaList(list) => list.share_media(),
            MediaListOrDOMString::DOMString(text) => NativeMediaList::from_text(text.as_units()),
        };
        let source = StyleSheetSource {
            location: Some(location),
            base_url,
            ..StyleSheetSource::default()
        };

        // 11. Set sheet’s Constructor document to the associated Document for the current global object.
        let sheet = Self::of_native(
            Vm::of_this_thread(),
            &ScopeSheet::create_constructed(cx, document.cell(), media, source),
        );

        // 4. Set sheet’s parent CSS style sheet to null.
        // 5. Set sheet’s owner node to null.
        // 6. Set sheet’s owner CSS rule to null.
        // 7. Set sheet’s title to the empty string.
        // 8. Unset sheet’s alternate flag.
        // 9. Set sheet’s origin-clean flag.
        // NB: A new sheet is all of these.

        // 10. Set sheet’s constructed flag.
        sheet.native().set_flag(NativeStyleSheetFlag::Constructed, true);

        // 13. If the disabled attribute of options is true, set sheet’s disabled flag.
        if options.disabled {
            libweb_rust::sheet_input::set_disabled(cx, sheet.native(), true);
        }

        // 14. Return sheet
        Ok(sheet)
    }

    // https://drafts.csswg.org/cssom/#dom-cssstylesheet-ownerrule
    pub(crate) fn owner_rule(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<Option<AnyCSSRule>> {
        // The ownerRule attribute must return the owner CSS rule.
        Ok(self.style_sheet.owner_css_rule().map(AnyCSSRule::CSSImportRule))
    }

    // https://drafts.csswg.org/cssom/#dom-cssstylesheet-cssrules
    pub(crate) fn css_rules(&self, cx: &BrandedCallContext<'_>) -> WebIdlResult<Ref<CSSRuleList>> {
        // 1. If the origin-clean flag is unset, throw a SecurityError exception.
        if !self.style_sheet.flag(NativeStyleSheetFlag::OriginClean) {
            return Err(Exception::dom(
                "SecurityError",
                "Can't access the rules of cross-origin stylesheets.",
            ));
        }

        // 2. Return a read-only, live CSSRuleList object representing the CSS rules.
        Ok(self.rule_list(cx.vm()))
    }

    // https://drafts.csswg.org/cssom/#dom-cssstylesheet-rules
    pub(crate) fn rules(&self, cx: &BrandedCallContext<'_>) -> WebIdlResult<Ref<CSSRuleList>> {
        // The rules attribute must follow the same steps as cssRules, and return the same object cssRules would return.
        self.css_rules(cx)
    }

    // https://drafts.csswg.org/cssom/#dom-cssstylesheet-insertrule
    pub(crate) fn insert_rule(&self, cx: &BrandedCallContext<'_>, rule: Utf16String, index: u32) -> WebIdlResult<u32> {
        // 1. If the origin-clean flag is unset, throw a SecurityError exception.
        if !self.style_sheet.flag(NativeStyleSheetFlag::OriginClean) {
            return Err(Exception::dom(
                "SecurityError",
                "Can't call insert_rule() on cross-origin stylesheets.",
            ));
        }

        // 2. If the disallow modification flag is set, throw a NotAllowedError DOMException.
        if self.style_sheet.flag(NativeStyleSheetFlag::DisallowModification) {
            return Err(Exception::dom(
                "NotAllowedError",
                "Can't call insert_rule() on non-modifiable stylesheets.",
            ));
        }

        // 3. Let parsed rule be the return value of invoking parse a rule with rule.
        // 4. If parsed rule is a syntax error, throw a SyntaxError DOMException.
        let Some(parsed_rule) = self.native().parse_rule(cx, rule.as_units().into()) else {
            return Err(Exception::dom("SyntaxError", "Unable to parse CSS rule."));
        };

        // 5. If parsed rule is an @import rule, and the constructed flag is set, throw a SyntaxError DOMException.
        if self.style_sheet.flag(NativeStyleSheetFlag::Constructed)
            && parsed_rule.cssom_type() == NativeRuleType::Import
        {
            return Err(Exception::dom(
                "SyntaxError",
                "Can't insert @import rules into a constructed stylesheet.",
            ));
        }

        // 6. Return the result of invoking insert a CSS rule rule in the CSS rules at index.
        insertion_error(
            self.native_rules()
                .cssom_insert_rule(index as usize, Rc::clone(&parsed_rule), false),
        )?;

        libweb_rust::sheet_input::rule_inserted(cx, self.native(), index as usize, &parsed_rule);
        Ok(index)
    }

    // https://drafts.csswg.org/cssom/#dom-cssstylesheet-deleterule
    pub(crate) fn delete_rule(&self, cx: &BrandedCallContext<'_>, index: u32) -> WebIdlResult<()> {
        // 1. If the origin-clean flag is unset, throw a SecurityError exception.
        if !self.style_sheet.flag(NativeStyleSheetFlag::OriginClean) {
            return Err(Exception::dom(
                "SecurityError",
                "Can't call delete_rule() on cross-origin stylesheets.",
            ));
        }

        // 2. If the disallow modification flag is set, throw a NotAllowedError DOMException.
        if self.style_sheet.flag(NativeStyleSheetFlag::DisallowModification) {
            return Err(Exception::dom(
                "NotAllowedError",
                "Can't call delete_rule() on non-modifiable stylesheets.",
            ));
        }

        // 3. Remove a CSS rule in the CSS rules at index.
        let index = index as usize;
        let rules = self.native_rules();
        validate_rule_removal(rules.cssom_validate_removal(index))?;
        let removed_rule = rules.cssom_rule_at(index);
        // NB: Kept alive, as the sheet lets go of the import with the rule.
        #[cfg_attr(
            ladybird_gc_lints,
            expect(
                gc_container_on_stack,
                reason = "the owners of an imported sheet are those of this sheet, which is live"
            )
        )]
        let detached_import = self.native().loaded_import(&removed_rule);
        self.rule_list(cx.vm())
            .remove_a_css_rule_without_validation(cx.vm(), index);
        libweb_rust::sheet_input::rule_removed(cx, self.native(), index, &removed_rule, detached_import.as_deref());
        Ok(())
    }

    // https://drafts.csswg.org/cssom/#dom-cssstylesheet-replace
    pub(crate) fn replace(
        &self,
        cx: &BrandedCallContext<'_>,
        promise: StoredPromise,
        text: UsvString,
    ) -> WebIdlResult<()> {
        // 1. Let promise be a promise.
        // NB: The bindings create it in the realm of the call, which is that of the world of the caller.
        // 2. If the constructed flag is not set, or the disallow modification flag is set, reject promise with a
        //    NotAllowedError DOMException and return promise.
        // NB: The bindings reject a new promise with what this returns, as a sheet that is not constructed may have no
        //     owner node to find a realm through.
        if !self.style_sheet.flag(NativeStyleSheetFlag::Constructed) {
            return Err(Exception::dom(
                "NotAllowedError",
                "Can't call replace() on non-constructed stylesheets",
            ));
        }
        if self.style_sheet.flag(NativeStyleSheetFlag::DisallowModification) {
            return Err(Exception::dom(
                "NotAllowedError",
                "Can't call replace() on non-modifiable stylesheets",
            ));
        }

        // 3. Set the disallow modification flag.
        self.native().set_flag(NativeStyleSheetFlag::DisallowModification, true);

        // 4. In parallel, do these steps:
        let document = self
            .native()
            .constructor_document_cell(cx)
            .expect("a constructed sheet remembers the document whose realm created it");
        let realm = realm_of_node_document(document);
        let object = self.object.borrow().expect("a sheet knows its object");
        deferred_invoke(
            cx.vm(),
            (object, realm, promise, text.into_utf16_string()),
            |vm, (sheet, realm, promise, text)| {
                with_temporary_execution_context_and_callbacks(realm, || {
                    // 1. Let rules be the result of running parse a stylesheet’s contents from text.
                    // 2. If rules contains one or more @import rules, remove those rules from rules.
                    // 3. Set sheet’s CSS rules to rules.
                    sheet.set_rules_from_text(vm, on_main_thread(), text);

                    // 4. Unset sheet’s disallow modification flag.
                    sheet
                        .native()
                        .set_flag(NativeStyleSheetFlag::DisallowModification, false);

                    // 5. Resolve promise with sheet.
                    promise.resolve(vm, sheet);
                });
            },
        );

        // 5. Return promise.
        Ok(())
    }

    fn set_rules_from_text(&self, vm: &Vm, cx: impl OnMainThread, text: Utf16String) {
        let rules = self.native().parse_rules(cx, text.as_units().into());
        rules.cssom_remove_imports();

        // https://drafts.csswg.org/css-font-loading/#font-face-css-connection
        // If a @font-face rule is removed from the document, its corresponding FontFace object is no longer
        // CSS-connected. The connection is not restorable by any means (but adding the @font-face back to the
        // stylesheet will create a brand new FontFace object which is CSS-connected).
        disconnect_font_faces_in_sheet(vm, self.native());
        self.rule_list(vm).set_rules(vm, &rules);

        libweb_rust::sheet_input::rules_replaced(cx, self.native());
    }

    /// https://drafts.csswg.org/cssom/#synchronously-replace-the-rules-of-a-cssstylesheet
    pub(crate) fn synchronously_replace_the_rules(
        &self,
        vm: &Vm,
        cx: impl OnMainThread,
        text: Utf16String,
    ) -> WebIdlResult<()> {
        // 1. If the constructed flag is not set, or the disallow modification flag is set, throw a NotAllowedError
        //    DOMException.
        if !self.style_sheet.flag(NativeStyleSheetFlag::Constructed) {
            return Err(Exception::dom(
                "NotAllowedError",
                "Can't call replaceSync() on non-constructed stylesheets",
            ));
        }
        if self.style_sheet.flag(NativeStyleSheetFlag::DisallowModification) {
            return Err(Exception::dom(
                "NotAllowedError",
                "Can't call replaceSync() on non-modifiable stylesheets",
            ));
        }

        // 2. Let rules be the result of running parse a stylesheet’s contents from text.
        // 3. If rules contains one or more @import rules, remove those rules from rules.
        // 4. Set sheet’s CSS rules to rules.
        self.set_rules_from_text(vm, cx, text);
        Ok(())
    }

    // https://drafts.csswg.org/cssom/#dom-cssstylesheet-replacesync
    pub(crate) fn replace_sync(&self, cx: &BrandedCallContext<'_>, text: UsvString) -> WebIdlResult<()> {
        // The replaceSync(text) method must run the steps to synchronously replace the rules of a CSSStyleSheet on this
        // CSSStyleSheet given text.
        self.synchronously_replace_the_rules(cx.vm(), cx, text.into_utf16_string())
    }

    // https://drafts.csswg.org/cssom/#dom-cssstylesheet-addrule
    pub(crate) fn add_rule(
        &self,
        cx: &BrandedCallContext<'_>,
        selector: Utf16String,
        style: Utf16String,
        index: Option<u32>,
    ) -> WebIdlResult<i32> {
        // 1. Let rule be an empty string.
        // 2. Append selector to rule.
        let mut rule = RuleText::default();
        rule.push(&selector);

        // 3. Append " { " to rule.
        rule.push_str(" { ");

        // 4. If block is not empty, append block, followed by a space, to rule.
        if !style.is_empty() {
            rule.push(&style);
            rule.push_str(" ");
        }

        // 5. Append "}" to rule
        rule.push_str("}");

        // 6. Let index be optionalIndex if provided, or the number of CSS rules in the stylesheet otherwise.
        let index = index.unwrap_or_else(|| {
            u32::try_from(self.native_rules().cssom_length()).expect("a sheet has fewer than 2^32 rules")
        });

        // 7. Call insertRule(), with rule and index as arguments.
        self.insert_rule(cx, rule.finish(), index)?;

        // 8. Return -1.
        Ok(-1)
    }

    // https://drafts.csswg.org/cssom/#dom-cssstylesheet-removerule
    pub(crate) fn remove_rule(&self, cx: &BrandedCallContext<'_>, index: Option<u32>) -> WebIdlResult<()> {
        // The removeRule(index) method must run the same steps as deleteRule().
        self.delete_rule(cx, index.unwrap_or(0))
    }
}

impl CSSStyleSheet {
    /// A text that the rules of the sheet can be parsed from: the source text, or what the rules serialize to if script
    /// changed them.
    pub(crate) fn text_for_snapshot(&self, writer: &mut Writer<'_>) -> Utf16String {
        if let Some(text) = self.native().unchanged_source_text() {
            return text;
        }
        let vm = writer.vm();
        let texts = |sheet: &Self| -> Vec<Utf16String> {
            let rules = sheet.rule_list(vm);
            let texts = (0..rules.native_length()).map(|index| rules.rule_at(vm, index).serialized(vm));
            texts.collect()
        };
        let joined = |rules: &[Utf16String]| {
            let mut text = RuleText::default();
            for rule in rules {
                text.push(rule);
                text.push_str("\n");
            }
            text.finish()
        };
        let document = realm_window_associated_document(writer.realm());
        let rules_with_each_longhand = while_serializing_each_longhand_without_loss(|| texts(self));
        let makes_the_same_rules = |text: &Utf16String| {
            let options = CSSStyleSheetInit {
                base_url: None,
                media: MediaListOrDOMString::DOMString(Utf16String::default()),
                disabled: false,
            };
            Self::create_constructed(on_main_thread(), &document, options).is_ok_and(|copy| {
                copy.set_rules_from_text(vm, on_main_thread(), text.clone());
                while_serializing_each_longhand_without_loss(|| texts(&copy)) == rules_with_each_longhand
                    && texts(&copy) == texts(self)
            })
        };
        let text = joined(&while_serializing_without_loss(|| texts(self)));
        if makes_the_same_rules(&text) {
            return text;
        }
        let text = joined(&rules_with_each_longhand);
        if !makes_the_same_rules(&text) {
            writer.refuse("a style sheet changed by script whose rules do not survive their serialization");
        }
        text
    }

    /// The node that the sheet is the sheet of.
    pub(crate) fn owner_of_snapshot(&self) -> Option<NodeRef> {
        // SAFETY: The sheet keeps its owner alive.
        let owner = unsafe { self.style_sheet.owner_node_of_snapshot(on_main_thread()) }?;
        crate::snapshot::as_node(crate::snapshot::cell_of(owner))
    }
}

/// Whether a number in a @counter-style rule can depend on the viewport. The parser drops descriptors whose numbers are
/// in the wrong order, and a sheet of a saved page is parsed before its viewport has a size.
fn has_counter_style_with_a_calculation(text: &Utf16String) -> bool {
    let text = text.to_utf8().to_ascii_lowercase();
    text.split("@counter-style")
        .skip(1)
        .any(|rest| rest.split('}').next().is_some_and(|rule| rule.contains('(')))
}

/// Style sheets, all of whose state is in the head, as what is about a sheet needs one when it is made.
pub(crate) struct StyleSheetKind;

#[derive(Snapshot)]
struct StyleSheetHead {
    #[snapshot("ownerNode")]
    owner: Option<SavedNodeRef>,
    /// Of a constructed sheet. The rules are parsed as the mode of the document says.
    #[snapshot("constructor document")]
    constructor_document: Option<SavedDocumentRef>,
    #[snapshot("location")]
    location: Option<Utf16String>,
    #[snapshot("constructor base URL")]
    base_url: Option<Utf16String>,
    /// Of the response that the sheet was fetched from.
    #[snapshot(
        "referrer policy",
        absent_before = "what such a sheet names loads with the policy of the page"
    )]
    fetched_referrer_policy: Option<ReferrerPolicy>,
    #[snapshot("media")]
    media_text: Utf16String,
    #[snapshot("flags")]
    flags: FlagsOf<NativeStyleSheetFlag>,
    /// None if it is the text of the owner.
    #[snapshot("CSS rules")]
    text: Option<Utf16String>,
}

impl KindByHand for StyleSheetKind {
    const NAME: &'static str = "CSSStyleSheet";
    const FIELD_COUNT: usize = 0;

    fn head() -> Wire {
        StyleSheetHead::wire()
    }

    fn fields(_: &mut Vec<Field>) {}

    fn write(writer: &mut Writer<'_>, cell: Gc<CellHeader>) {
        // SAFETY: The kind is that of style sheets.
        let sheet: Ref<CSSStyleSheet> = unsafe { cell.cast_unchecked() };
        let native = sheet.native();
        let is_constructed = native.flag(NativeStyleSheetFlag::Constructed);
        let owner = if is_constructed {
            None
        } else {
            sheet.owner_of_snapshot()
        };
        let is_sheet_of_owner = |owner: NodeRef| sheet_of(on_main_thread(), owner.cell()) == Some(sheet);
        if !is_constructed && !owner.is_some_and(is_sheet_of_owner) {
            writer.refuse("CSSStyleSheet: one that its element has no more, or that a rule imports");
        }
        if native.flag(NativeStyleSheetFlag::DisallowModification) {
            writer.refuse_for_now("CSSStyleSheet: replace() is still under way");
        }
        refer_to_wrappers(sheet, writer);
        let constructor_document = is_constructed.then(|| {
            let document = realm_window_associated_document(writer.realm());
            SavedDocumentRef::from(SavedNodeRef::of_node(document.cell()))
        });
        if writer.is_searching() {
            let document = constructor_document.as_ref().map(|document| document.0);
            for (name, node) in [("ownerNode", owner), ("constructor document", document)] {
                writer.enter_field(name);
                writer.write_optional_reference(node.map(|node| crate::snapshot::cell_of(node.cell())));
            }
            return;
        }
        let SavedSheet {
            location,
            base_url,
            fetched_referrer_policy,
            media_text,
            flags,
        } = match dom_snapshot::saved_sheet(native) {
            Ok(saved) => saved,
            Err(what) => {
                writer.refuse(what);
                return;
            }
        };
        let text = sheet.text_for_snapshot(writer);
        if has_counter_style_with_a_calculation(&text) {
            writer.refuse("a counter style with a calculation, which the size of the viewport can make invalid");
        }
        let is_text_of_owner = location.is_none()
            && owner.is_some_and(|owner| dom_snapshot::child_text(on_main_thread(), owner.cell()) == text);
        let head = StyleSheetHead {
            owner: owner.map(SavedNodeRef),
            constructor_document,
            location,
            base_url,
            fetched_referrer_policy: fetched_referrer_policy.map(ReferrerPolicy::from_record),
            media_text,
            flags,
            text: (!is_text_of_owner).then_some(text),
        };
        writer.write_head(|writer| head.write(writer));
    }

    fn make(loader: &mut Loader<'_>) -> Result<Gc<CellHeader>, Refusal> {
        let wire = loader.head_wire();
        let StyleSheetHead {
            owner,
            constructor_document: _,
            location,
            base_url,
            fetched_referrer_policy,
            media_text,
            flags,
            text,
        } = StyleSheetHead::read(loader, &wire)?;
        let saved = SavedSheet {
            location,
            base_url,
            fetched_referrer_policy: fetched_referrer_policy.map(ReferrerPolicy::to_record),
            media_text,
            flags,
        };
        let bad_url = || Refusal::damaged("the URL of a style sheet is none");
        let Some(owner) = owner else {
            let document = realm_window_associated_document(loader.realm());
            let sheet =
                dom_snapshot::make_constructed_sheet(on_main_thread(), document.cell(), &saved).ok_or_else(bad_url)?;
            let sheet = CSSStyleSheet::of_native(loader.vm(), &sheet);
            sheet.set_rules_from_text(loader.vm(), on_main_thread(), text.unwrap_or_default());
            return Ok(sheet.upcast());
        };
        let SavedNodeRef(owner) = owner;
        let text = text.unwrap_or_else(|| dom_snapshot::child_text(on_main_thread(), owner.cell()));
        let sheet = dom_snapshot::make_sheet(on_main_thread(), owner.cell(), &saved, &text).ok_or_else(bad_url)?;
        Ok(CSSStyleSheet::of_native(loader.vm(), &sheet).upcast())
    }

    fn read_field(_: Gc<CellHeader>, _: usize, _: &mut Loader<'_>, _: &Wire) -> Result<(), Refusal> {
        Ok(())
    }
}
