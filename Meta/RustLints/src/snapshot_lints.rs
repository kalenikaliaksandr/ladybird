/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Checks that what the state of a page says about snapshots reaches the file of the page.

use rustc_data_structures::fx::FxHashSet;
use rustc_errors::DiagDecorator;
use rustc_hir::def::Res;
use rustc_hir::def_id::{DefId, LOCAL_CRATE};
use rustc_hir::{Expr, ExprKind};
use rustc_lint::{LateContext, LateLintPass, Lint, LintContext as _};
use rustc_middle::mir::interpret::GlobalId;
use rustc_middle::ty::{self, Ty, TyCtxt};
use rustc_session::{declare_lint, impl_lint_pass};

use crate::gc_lints::def_path;

declare_lint! {
    /// A word of `state_bits!` has flags that say `saved`, but no record has the word, so what they say is not true: they
    /// are lost when a page is saved. Or it has flags that say `quiet`, and nothing refuses a page where they are set.
    ///
    /// Give the record of the object a field for it, `with = FlagsOf<Word>` or `with = Word`. Where the file has a flag in
    /// a form of its own, say so with `in_part`. Name a word that has only `quiet` flags in `flags_at_rest!`.
    pub FLAGS_IN_NO_RECORD,
    Deny,
    "flags that say what a snapshot does with them, in no record of a snapshot",
    // The words are made by the macro of another crate.
    report_in_external_macro
}

pub static LINTS: &[&Lint] = &[FLAGS_IN_NO_RECORD];

/// The last crate with records. It sees those of all the others.
const CRATE_WITH_THE_LAST_RECORDS: &str = "libweb_bindings_rust";

#[derive(Default)]
pub struct SnapshotLints {
    /// Types whose form in the file a hand-written record asks for.
    named_in_records_by_hand: FxHashSet<DefId>,
}

impl_lint_pass!(SnapshotLints => [FLAGS_IN_NO_RECORD]);

fn type_of_implementation(tcx: TyCtxt<'_>, implementation: DefId) -> Ty<'_> {
    tcx.type_of(implementation).instantiate_identity().skip_normalization()
}

fn types_in<'tcx>(ty: Ty<'tcx>) -> impl Iterator<Item = DefId> + use<'tcx> {
    let types = ty.walk().filter_map(|argument| argument.as_type());
    types.filter_map(|ty| ty.ty_adt_def()).map(|adt| adt.did())
}

/// The types in the fields of the types that implement a trait, which macros make for these lints to find.
fn types_that_implementors_hold(tcx: TyCtxt<'_>, implemented: DefId) -> impl Iterator<Item = DefId> {
    let holders = tcx
        .all_impls(implemented)
        .filter_map(move |implementation| type_of_implementation(tcx, implementation).ty_adt_def());
    let fields = holders.flat_map(|holder| holder.all_fields());
    fields.flat_map(move |field| types_in(tcx.type_of(field.did).instantiate_identity().skip_normalization()))
}

fn find_trait(tcx: TyCtxt<'_>, path: &str) -> Option<DefId> {
    tcx.all_traits_including_private()
        .find(|&def_id| def_path(tcx, def_id) == path)
}

/// What a constant of `Flags` with a boolean says of the word.
fn has_flags<'tcx>(cx: &LateContext<'tcx>, flags: DefId, word: Ty<'tcx>, name: &str) -> bool {
    let tcx = cx.tcx;
    let constant = tcx
        .associated_items(flags)
        .in_definition_order()
        .find(|item| item.opt_name().is_some_and(|other| other.as_str() == name));
    let Some(constant) = constant else {
        tcx.dcx().fatal(format!(
            "the snapshot lints ask `Flags::{name}`, which no longer exists"
        ));
    };
    let arguments = tcx.mk_args(&[word.into()]);
    let instance = ty::Instance::try_resolve(tcx, cx.typing_env(), constant.def_id, arguments);
    let instance = instance.ok().flatten().expect("a constant of an implementation");
    let global = GlobalId {
        instance,
        promoted: None,
    };
    let value = tcx.const_eval_global_id(cx.typing_env(), global, tcx.def_span(constant.def_id));
    value.is_ok_and(|value| {
        value
            .try_to_scalar_int()
            .is_some_and(|value| value.try_to_bool() == Ok(true))
    })
}

impl<'tcx> LateLintPass<'tcx> for SnapshotLints {
    fn check_expr(&mut self, cx: &LateContext<'tcx>, expression: &'tcx Expr<'tcx>) {
        let tcx = cx.tcx;
        let ExprKind::Path(path) = &expression.kind else {
            return;
        };
        let Res::Def(_, function) = cx.qpath_res(path, expression.hir_id) else {
            return;
        };
        if def_path(tcx, function) != "libsnapshot_rust::field::SnapshotField::wire" {
            return;
        }
        // NB: Each word says what its own form is, which puts it in no record.
        let own_type = tcx
            .trait_impl_of_assoc(expression.hir_id.owner.to_def_id())
            .and_then(|implementation| type_of_implementation(tcx, implementation).ty_adt_def())
            .map(|adt| adt.did());
        let written = cx.typeck_results().node_args(expression.hir_id).type_at(0);
        self.named_in_records_by_hand
            .extend(types_in(written).filter(|&ty| Some(ty) != own_type));
    }

    fn check_crate_post(&mut self, cx: &LateContext<'tcx>) {
        let tcx = cx.tcx;
        let Some(flags) = find_trait(tcx, "libsnapshot_rust::bits::Flags") else {
            return;
        };
        let find = |path| {
            find_trait(tcx, path).unwrap_or_else(|| {
                tcx.dcx()
                    .fatal(format!("the snapshot lints look for `{path}`, which no longer exists"))
            })
        };
        let mut words_in_records = std::mem::take(&mut self.named_in_records_by_hand);
        words_in_records.extend(types_that_implementors_hold(
            tcx,
            find("libsnapshot_rust::field::WrittenTypes"),
        ));
        let words_looked_at: FxHashSet<_> =
            types_that_implementors_hold(tcx, find("libsnapshot_rust::bits::LookedAt")).collect();
        // NB: The word of each kind has the flags that the kinds share, too.
        let shared_by_kinds: FxHashSet<_> = tcx
            .all_impls(find("libsnapshot_rust::bits::KindOf"))
            .flat_map(|implementation| {
                let kind_of = tcx
                    .impl_trait_ref(implementation)
                    .instantiate_identity()
                    .skip_normalization();
                types_in(kind_of.args.type_at(1))
            })
            .collect();
        let is_last_crate = tcx.crate_name(LOCAL_CRATE).as_str() == CRATE_WITH_THE_LAST_RECORDS;
        for implementation in tcx.all_impls(flags) {
            let word = type_of_implementation(tcx, implementation);
            let Some(adt) = word.ty_adt_def() else {
                continue;
            };
            // NB: The record of a word that other crates can name can be in one of them, so the last one judges it.
            let is_judged_here = match tcx.visibility(adt.did()).is_public() {
                true => is_last_crate,
                false => adt.did().is_local(),
            };
            if !is_judged_here || words_in_records.contains(&adt.did()) || shared_by_kinds.contains(&adt.did()) {
                continue;
            }
            let name = tcx.item_name(adt.did());
            let message = if has_flags(cx, flags, word, "HAS_SAVED_FLAGS") {
                format!(
                    "no record has the saved flags of '{name}': give one a field with them, or say what else becomes of them"
                )
            } else if has_flags(cx, flags, word, "HAS_QUIET_FLAGS") && !words_looked_at.contains(&adt.did()) {
                format!("nothing refuses a page with the quiet flags of '{name}': name them in `flags_at_rest!`")
            } else {
                continue;
            };
            let span = tcx.def_span(adt.did());
            let decorate = DiagDecorator(|diag: &mut rustc_errors::Diag<'_, ()>| {
                diag.primary_message(message);
            });
            match adt.did().as_local() {
                Some(word) => {
                    tcx.emit_node_span_lint(FLAGS_IN_NO_RECORD, tcx.local_def_id_to_hir_id(word), span, decorate)
                }
                None => cx.emit_span_lint(FLAGS_IN_NO_RECORD, span, decorate),
            }
        }
    }
}
