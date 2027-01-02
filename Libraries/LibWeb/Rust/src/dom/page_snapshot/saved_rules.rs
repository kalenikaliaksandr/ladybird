/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! What a file has of the rules of a style sheet that script has changed, besides the text that the sheet came from.

use std::rc::Rc;
use std::slice::Iter;

use ak::Utf16String;
use libsnapshot_rust::Snapshot;

use crate::css::declaration_block::DeclarationBlock;
use crate::css::rule::{NativeRule, NativeRuleList, NativeRuleType};
use crate::css::style::sheet_parsing::parse_the_rules_of_a_style_sheet;
use crate::dom::node_ref::NodeRef;
use crate::dom::page_snapshot::saved_inline_style::{SavedDeclaration, make_declarations};

/// Each rule comes before those in it.
#[derive(Snapshot)]
pub struct SavedRules {
    #[snapshot("number of rules of the text")]
    number_of_rules_of_text: u32,
    #[snapshot("rules")]
    rules: Vec<SavedRule>,
}

#[derive(Snapshot)]
enum SavedRule {
    /// A rule that is as the text has it, with this index there.
    #[snapshot("of the text")]
    OfText(u32),
    #[snapshot("of script")]
    OfScript(RuleOfScript),
}

#[derive(Snapshot)]
struct RuleOfScript {
    #[snapshot("text without declarations and rules")]
    text: Utf16String,
    #[snapshot("declarations")]
    declarations: Vec<SavedDeclaration>,
    #[snapshot("number of rules in it")]
    number_of_rules: u32,
}

/// No page nests rules like this, and nothing here or in the sheet has to be ready for more.
const GREATEST_DEPTH_OF_RULES: usize = 100;

/// Why no file has the rules of a sheet.
pub struct RulesThatNoFileHas;

impl SavedRules {
    /// None if the rules are those that `text` parses to.
    pub(super) fn of(
        rules: &NativeRuleList,
        text: &Utf16String,
        document: NodeRef,
    ) -> Result<Option<Self>, RulesThatNoFileHas> {
        // NB: Nothing has changed rules that are shared, which they are until script asks for one of them.
        if rules.shared_contents().is_some() {
            return Ok(None);
        }
        let rules_of_text = parse(text, document);
        if rules.has_the_rules_of(&rules_of_text) {
            return Ok(None);
        }
        let mut saved = Self {
            number_of_rules_of_text: rules_of_text.len() as u32,
            rules: Vec::new(),
        };
        let mut next_rule_of_text = 0;
        for index in 0..rules.len() {
            let rule = rules.rule_at(index);
            // NB: The rules of the text keep their order, whatever script puts between them and takes away.
            let index_in_text = rules.position_in_source_text(&rule).and_then(|position| {
                (next_rule_of_text..rules_of_text.len()).find(|&index| {
                    rules_of_text.position_in_source_text(&rules_of_text.rule_at(index)) == Some(position)
                })
            });
            match index_in_text {
                Some(index) if rules_of_text.rule_at(index).is_same_as(&rule) => {
                    next_rule_of_text = index + 1;
                    saved.rules.push(SavedRule::OfText(index as u32));
                }
                _ => saved.add_rule_of_script(&rule, rules, 0)?,
            }
        }
        let is_complete = saved
            .make(text, document)
            .is_some_and(|made_again| made_again.has_the_rules_of(rules));
        match is_complete {
            true => Ok(Some(saved)),
            false => Err(RulesThatNoFileHas),
        }
    }

    fn add_rule_of_script(
        &mut self,
        rule: &NativeRule,
        sheet_rules: &NativeRuleList,
        depth: usize,
    ) -> Result<(), RulesThatNoFileHas> {
        let text = rule.text_without_contents(sheet_rules).ok_or(RulesThatNoFileHas)?;
        let children = rule.children.get();
        let number_of_rules = children.map_or(0, |children| children.len());
        if depth == GREATEST_DEPTH_OF_RULES {
            return Err(RulesThatNoFileHas);
        }
        self.rules.push(SavedRule::OfScript(RuleOfScript {
            text,
            declarations: rule
                .declaration_block()
                .map_or_else(Vec::new, |block| SavedDeclaration::all_of(&block.data())),
            number_of_rules: number_of_rules as u32,
        }));
        (0..number_of_rules).try_for_each(|index| {
            let children = children.expect("there are some");
            self.add_rule_of_script(&children.rule_at(index), sheet_rules, depth + 1)
        })
    }

    /// The rules of a sheet of `document` that came from `text`. None if no sheet of this build has them.
    pub(super) fn make(&self, text: &Utf16String, document: NodeRef) -> Option<Rc<NativeRuleList>> {
        let sheet_rules = parse(text, document);
        let mut rules_of_text: Vec<_> = sheet_rules.materialized_rules().iter().cloned().map(Some).collect();
        if rules_of_text.len() != self.number_of_rules_of_text as usize {
            return None;
        }
        sheet_rules.clear();
        let mut builder = RuleBuilder {
            in_quirks_mode: document.document_core().in_quirks_mode(),
            sheet_rules: &sheet_rules,
            rest: self.rules.iter(),
            ancestors: Vec::new(),
        };
        while let Some(rule) = builder.rest.next() {
            match rule {
                SavedRule::OfText(index) => {
                    let rule = rules_of_text.get_mut(*index as usize)?.take()?;
                    sheet_rules.insert(sheet_rules.len(), rule);
                }
                SavedRule::OfScript(rule) => builder.append_to(&sheet_rules, rule)?,
            }
        }
        Some(sheet_rules)
    }
}

pub(super) fn parse(text: &Utf16String, document: NodeRef) -> Rc<NativeRuleList> {
    parse_the_rules_of_a_style_sheet(Some(document), text.as_units().into(), false)
}

struct RuleBuilder<'a> {
    in_quirks_mode: bool,
    sheet_rules: &'a NativeRuleList,
    rest: Iter<'a, SavedRule>,
    ancestors: Vec<NativeRuleType>,
}

impl RuleBuilder<'_> {
    fn append_to(&mut self, list: &NativeRuleList, saved: &RuleOfScript) -> Option<()> {
        if self.ancestors.len() == GREATEST_DEPTH_OF_RULES {
            return None;
        }
        let rule = NativeRule::parse_without_contents(&saved.text, &self.ancestors, self.sheet_rules)?;
        list.insert(list.len(), rule.clone());
        if !saved.declarations.is_empty() {
            let declarations = make_declarations(&saved.declarations, self.in_quirks_mode)?;
            rule.declaration_block()?.replace(&DeclarationBlock::new(declarations));
        }
        if saved.number_of_rules == 0 {
            return Some(());
        }
        self.ancestors.push(rule.rule_type);
        for _ in 0..saved.number_of_rules {
            let SavedRule::OfScript(child) = self.rest.next()? else {
                return None;
            };
            self.append_to(rule.child_rules()?, child)?;
        }
        self.ancestors.pop();
        Some(())
    }
}
