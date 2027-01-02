/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Rules without their contents, the declarations and the rules in them: as a text that parses to the same rule again,
//! where CSSOM has one that only looks the same.

use std::rc::Rc;

use ak::Utf16String;

use super::{NativeRule, NativeRuleList, NativeRuleType, RulePayload};
use crate::css::css_string::CssString;
use crate::css::declaration_block::{DeclarationBlock, SharedDeclarationBlock};
use crate::css::descriptor_block::FfiDescriptorBlock;
use crate::css::parser::query_parser::serialized_query_condition;
use crate::css::parser::syntax_parser::{parse_one_native_rule, serialized_page_selectors};
use crate::css::parser::value_parser::ParseContext;
use crate::css::selector_parser::RustParsedSelectorList;
use crate::css::selector_serialization::serialize_a_group_of_selectors;
use crate::css::serialize::{
    SerializationMode, StringUnits, TextSink, serialize_a_number, serialize_a_string, serialize_an_identifier,
    serialize_style_value,
};
use crate::css::style_value_arc::StyleValueArc;

struct RuleText(TextSink);

impl RuleText {
    fn ascii(&mut self, text: &str) -> &mut Self {
        self.0.push_ascii(text);
        self
    }

    fn string(&mut self, text: &Utf16String) -> &mut Self {
        self.0.push_string(text);
        self
    }

    fn identifier(&mut self, name: &CssString) -> &mut Self {
        serialize_an_identifier(&mut self.0, &StringUnits::Utf16(name.units()));
        self
    }

    fn quoted(&mut self, string: &CssString) -> &mut Self {
        serialize_a_string(&mut self.0, &StringUnits::Utf16(string.units()));
        self
    }

    fn value(&mut self, value: &StyleValueArc) -> &mut Self {
        serialize_style_value(&mut self.0, value, SerializationMode::AsWritten);
        self
    }

    fn descriptors(&mut self, block: &FfiDescriptorBlock) -> &mut Self {
        for descriptor in &block.data().descriptors {
            self.identifier(&descriptor.name).ascii(": ").value(&descriptor.value);
            self.ascii(if descriptor.important { " !important; " } else { "; " });
        }
        self
    }

    fn selectors(&mut self, list: &RustParsedSelectorList, sheet_rules: &NativeRuleList) -> &mut Self {
        self.string(&serialize_a_group_of_selectors(list, Some(sheet_rules)))
    }
}

impl NativeRule {
    /// A text that parses to the rule without its contents, in a sheet with `sheet_rules`. It is empty for declarations
    /// that are nested in another rule. None for a kind of rule that nothing writes this way.
    pub fn text_without_contents(&self, sheet_rules: &NativeRuleList) -> Option<Utf16String> {
        let mut rule = RuleText(TextSink::new());
        let text = &mut rule;
        match &self.payload {
            RulePayload::Style(style) => text.selectors(&style.selectors(), sheet_rules).ascii(" {}"),
            RulePayload::NestedDeclarations(_) => text,
            RulePayload::Media { list } => text.ascii("@media ").string(&list.text_for_reparse()).ascii(" {}"),
            RulePayload::Supports(condition) => text
                .ascii("@supports ")
                .string(&serialized_query_condition(condition, SerializationMode::AsWritten))
                .ascii(" {}"),
            RulePayload::Container(container) => {
                for (index, condition) in container.conditions.iter().enumerate() {
                    text.ascii(if index == 0 { "@container " } else { ", " });
                    if let Some(name) = &condition.name {
                        text.identifier(name).ascii(" ");
                    }
                    if let Some(query) = &condition.query {
                        text.string(&serialized_query_condition(query, SerializationMode::AsWritten));
                    }
                }
                text.ascii(" {}")
            }
            RulePayload::LayerNames(layers) => {
                text.ascii("@layer ");
                for (index, name) in layers.names.iter().enumerate() {
                    text.ascii(if index == 0 { "" } else { ", " })
                        .string(&Utf16String::from_utf16(name.units()));
                }
                text.ascii(match self.rule_type {
                    NativeRuleType::LayerBlock => " {}",
                    _ => ";",
                })
            }
            RulePayload::Scope(scope) => {
                let scope = scope.borrow();
                text.ascii("@scope");
                if let Some(start) = &scope.start {
                    text.ascii(" (").selectors(start, sheet_rules).ascii(")");
                }
                if let Some(end) = &scope.end {
                    text.ascii(" to (").selectors(end, sheet_rules).ascii(")");
                }
                text.ascii(" {}")
            }
            RulePayload::StartingStyle => text.ascii("@starting-style {}"),
            RulePayload::Keyframes(name) => text.ascii("@keyframes ").quoted(&name.borrow()).ascii(" {}"),
            RulePayload::Keyframe(keyframe) => {
                for (index, key) in keyframe.keys().iter().enumerate() {
                    text.ascii(if index == 0 { "" } else { ", " });
                    if let Some(range_name) = key.range_name() {
                        text.ascii(range_name).ascii(" ");
                    }
                    serialize_a_number(&mut text.0, key.percentage, SerializationMode::AsWritten);
                    text.ascii("%");
                }
                text.ascii(" {}")
            }
            RulePayload::PositionTry { name, .. } => text.ascii("@position-try ").identifier(name).ascii(" {}"),
            RulePayload::Margin { name, .. } => text.ascii("@").identifier(name).ascii(" {}"),
            RulePayload::Page { selectors, descriptors } => text
                .ascii("@page ")
                .string(&serialized_page_selectors(&selectors.borrow()))
                .ascii(" { ")
                .descriptors(descriptors)
                .ascii("}"),
            RulePayload::FontFace(descriptors) => text.ascii("@font-face { ").descriptors(descriptors).ascii("}"),
            RulePayload::CounterStyle(style) => text
                .ascii("@counter-style ")
                .identifier(&style.name())
                .ascii(" { ")
                .descriptors(style.descriptor_block())
                .ascii("}"),
            RulePayload::FontPaletteValues(palette) => text
                .ascii("@font-palette-values ")
                .identifier(&palette.name())
                .ascii(" { ")
                .descriptors(palette.descriptor_block())
                .ascii("}"),
            RulePayload::Namespace(namespace) => {
                text.ascii("@namespace ");
                if !namespace.prefix.units().is_empty() {
                    text.identifier(&namespace.prefix).ascii(" ");
                }
                text.quoted(&namespace.uri).ascii(";")
            }
            RulePayload::Property(property) => {
                text.ascii("@property ")
                    .identifier(&property.name)
                    .ascii(" { syntax: ")
                    .quoted(&property.syntax_source)
                    .ascii(if property.inherits {
                        "; inherits: true; "
                    } else {
                        "; inherits: false; "
                    });
                if let Some(initial_value) = &property.initial_value {
                    text.ascii("initial-value: ").value(initial_value).ascii("; ");
                }
                text.ascii("}")
            }
            RulePayload::Import { .. }
            | RulePayload::FontFeatureValues(_)
            | RulePayload::Function(_)
            | RulePayload::FunctionDeclarations(_) => return None,
        };
        Some(rule.0.into_utf16_string())
    }

    /// The rule that text_without_contents() has the text of, for a place in rules of `ancestors`, outermost first.
    pub fn parse_without_contents(
        text: &Utf16String,
        ancestors: &[NativeRuleType],
        sheet_rules: &NativeRuleList,
    ) -> Option<Rc<Self>> {
        if text.is_empty() {
            let declarations = Box::new(DeclarationBlock::new(SharedDeclarationBlock::default()));
            let payload = RulePayload::NestedDeclarations(declarations);
            return Some(Self::new(NativeRuleType::NestedDeclarations, payload, None, None));
        }
        let contexts = super::cssom::rule_contexts_of(ancestors)?;
        let is_nested = !matches!(ancestors, [] | [NativeRuleType::Keyframes]);
        let namespaces = sheet_rules.namespace_context();
        let context = ParseContext {
            declared_namespaces: namespaces.as_deref(),
            ..ParseContext::default()
        };
        parse_one_native_rule(text.as_units().into(), contexts, is_nested, &context)
            .filter(|rule| rule.rule_type != NativeRuleType::Import)
    }

    /// Whether the rules, and all that is in them, are the same but for where they come from.
    pub fn is_same_as(&self, other: &Self) -> bool {
        let children = |rule: &Self| rule.children.get().filter(|children| !children.is_empty()).cloned();
        self.rule_type == other.rule_type
            && payloads_are_the_same(&self.payload, &other.payload)
            && match (children(self), children(other)) {
                (Some(children), Some(others)) => children.has_the_rules_of(&others),
                (children, others) => children.is_none() && others.is_none(),
            }
    }
}

impl NativeRuleList {
    pub fn has_the_rules_of(&self, other: &Self) -> bool {
        self.len() == other.len() && (0..self.len()).all(|index| self.rule_at(index).is_same_as(&other.rule_at(index)))
    }
}

fn payloads_are_the_same(a: &RulePayload, b: &RulePayload) -> bool {
    use RulePayload::*;
    let declarations = |a: &DeclarationBlock, b: &DeclarationBlock| a.data().declares_the_same_as(&b.data());
    let descriptors = |a: &FfiDescriptorBlock, b: &FfiDescriptorBlock| {
        let (a, b) = (a.data(), b.data());
        a.descriptors.len() == b.descriptors.len()
            && a.descriptors
                .iter()
                .zip(&b.descriptors)
                .all(|(a, b)| (a.id, a.important, &a.name, &a.value) == (b.id, b.important, &b.name, &b.value))
    };
    // NB: What each `&` names is up to the rules around these.
    let selectors = |a: &RustParsedSelectorList, b: &RustParsedSelectorList| {
        a.selectors.view().to_tree() == b.selectors.view().to_tree()
    };
    let optional_selectors = |a: &Option<RustParsedSelectorList>, b: &Option<RustParsedSelectorList>| match (a, b) {
        (Some(a), Some(b)) => selectors(a, b),
        (a, b) => a.is_none() && b.is_none(),
    };
    match (a, b) {
        (Style(a), Style(b)) => {
            selectors(&a.selectors(), &b.selectors()) && declarations(&a.declarations, &b.declarations)
        }
        (NestedDeclarations(a), NestedDeclarations(b)) => declarations(a, b),
        (Media { list: a }, Media { list: b }) => a.has_the_queries_of(b),
        (Supports(a), Supports(b)) => a == b,
        (Container(a), Container(b)) => {
            let a = a.conditions.iter().map(|condition| (&condition.name, &condition.query));
            a.eq(b.conditions.iter().map(|condition| (&condition.name, &condition.query)))
        }
        (LayerNames(a), LayerNames(b)) => a.names.iter().eq(b.names.iter()),
        (Scope(a), Scope(b)) => {
            let (a, b) = (a.borrow(), b.borrow());
            optional_selectors(&a.start, &b.start) && optional_selectors(&a.end, &b.end)
        }
        (StartingStyle, StartingStyle) => true,
        (Keyframes(a), Keyframes(b)) => *a.borrow() == *b.borrow(),
        (Keyframe(a), Keyframe(b)) => {
            a.keys() == b.keys() && declarations(a.declaration_block(), b.declaration_block())
        }
        (
            PositionTry {
                name: a,
                declarations: a_block,
            },
            PositionTry {
                name: b,
                declarations: b_block,
            },
        )
        | (
            Margin {
                name: a,
                declarations: a_block,
            },
            Margin {
                name: b,
                declarations: b_block,
            },
        ) => a == b && declarations(a_block, b_block),
        (
            Page {
                selectors: a,
                descriptors: a_block,
            },
            Page {
                selectors: b,
                descriptors: b_block,
            },
        ) => *a.borrow() == *b.borrow() && descriptors(a_block, b_block),
        (FontFace(a), FontFace(b)) | (FunctionDeclarations(a), FunctionDeclarations(b)) => descriptors(a, b),
        (CounterStyle(a), CounterStyle(b)) => {
            a.name() == b.name() && descriptors(a.descriptor_block(), b.descriptor_block())
        }
        (FontPaletteValues(a), FontPaletteValues(b)) => {
            a.name() == b.name() && descriptors(a.descriptor_block(), b.descriptor_block())
        }
        (Namespace(a), Namespace(b)) => a.prefix == b.prefix && a.uri == b.uri,
        (Property(a), Property(b)) => {
            (&a.name, &a.syntax_source, a.inherits, &a.initial_value)
                == (&b.name, &b.syntax_source, b.inherits, &b.initial_value)
        }
        (FontFeatureValues(a), FontFeatureValues(b)) => {
            a.families_text() == b.families_text()
                && super::cssom::FONT_FEATURE_VALUES_KINDS
                    .iter()
                    .all(|(kind, _)| a.entries_of(*kind) == b.entries_of(*kind))
        }
        // NB: Nothing changes these, so the text says what they are.
        (Function(a), Function(b)) => a == b,
        _ => false,
    }
}
