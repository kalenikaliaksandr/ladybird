/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Native algorithms that script can retain, or that wait for a promise, a signal, a timer or an answer from another
//! process.
//!
//! Each is a type, whose fields are what the algorithm captures. The list of its crate, native_steps!, gives it the name
//! that files know it by, and says what a page snapshot does with it.

use core::any::Any;

use crate::interpreter::vm::Vm;
use crate::layout::cell::Gc;
use crate::layout::object::Object;
use crate::layout::value::Value;
use crate::runtime::completion::ThrowCompletionOr;
use crate::runtime::function_object::FunctionObject;
use libgc_api::Trace;
pub use libsnapshot_rust::Kind;
use libsnapshot_rust::Obstacle;

/// What becomes of the steps when the page is saved.
pub enum Answer<'a> {
    /// The cell that holds them is one of this kind, whose records have what they capture.
    Written(&'static Kind),
    /// The record of what is named here has them, as one of its fields.
    PartOf(&'static str),
    Lost(&'a dyn Lose),
    MadeAgain(&'static str),
    WaitedFor,
    Refused(&'static str),
}

/// Report the loss to the owner, which supplies the tasks to run after loading.
pub trait Lose {
    fn lose(&self, losses: &mut dyn Losses);
}

pub trait Losses {
    fn add(&mut self, algorithm: &'static str, owner: &dyn Any);
}

/// The part of the list that can be queried through a trait object.
#[diagnostic::on_unimplemented(
    message = "`{Self}` waits, but does not say what a snapshot of the page does with it",
    label = "steps that wait have to be listed",
    note = "add a line for `{Self}` to the native_steps! of its crate: written, part_of, lost, made_again, waited_for or refused"
)]
pub trait Kept: Trace + Any {
    fn name(&self) -> &'static str;
    fn answer(&self) -> Answer<'_>;

    fn owner(&self) -> Option<&str> {
        None
    }
}

#[diagnostic::on_unimplemented(
    message = "`{Self}` waits, but does not say what a snapshot of the page does with it",
    label = "steps that wait have to be listed",
    note = "add a line for `{Self}` to the native_steps! of its crate: written, part_of, lost, made_again, waited_for or refused"
)]
pub trait Listed: Kept {
    const NAME: &'static str;
    const KIND: Option<&'static Kind>;
}

/// The kind of the cells that hold the steps, or why no file has them.
pub fn kind_of_steps(steps: &dyn Kept) -> Result<&'static Kind, Obstacle> {
    let name = steps.name();
    Err(match steps.answer() {
        Answer::Written(kind) => return Ok(kind),
        Answer::PartOf(owner) => format!("{name}: a part of {owner} that something else refers to").into(),
        Answer::Lost(_) => format!("{name}: nothing tells the page yet that this is lost").into(),
        Answer::MadeAgain(owner) => {
            format!("{name}: made again with its {owner}, and something else refers to it").into()
        }
        Answer::WaitedFor => Obstacle::that_passes(format!("{name}: is under way")),
        Answer::Refused(reason) => match steps.owner() {
            Some(owner) => format!("{name} of {owner}: {reason}").into(),
            None => format!("{name}: {reason}").into(),
        },
    })
}

/// Lists native algorithms, each with the name of the algorithm in the standard, which is all that survives a build,
/// its type, and one of these answers:
///
/// - `written HOLDER`: the page's file has what the steps capture, so the type has to derive Snapshot. HOLDER is a
///   `const fn(name) -> Kind`, generic over the type, for the cells that hold such steps: `function` for built-in
///   functions, and others where the crate has other cells for them. A type that one cannot hold does not compile.
/// - `part_of "AbortSignal"`: the same, for steps that are a field of the record of something else.
/// - `lost`: the page is told that what the steps waited for is gone.
/// - `made_again "Document"`: loading makes them again, with what is named here.
/// - `waited_for`: a page at rest has none.
/// - `refused "Name"`: a page that has some is refused by that name.
/// - `answered_by METHOD`: the steps carry out others, which METHOD returns, and whose answer counts.
#[macro_export]
macro_rules! native_steps {
    ($(
        $name:literal = $([$param:ident : $bound:path])? $steps:path:
            $word:ident $($text:literal)? $($how:ident)? $(, owner $owner:ident)?;
    )*) => {
        $(
            impl $(<$param: $bound + 'static>)? $crate::api::native_steps::Listed for $steps {
                const NAME: &'static str = $name;
                const KIND: ::core::option::Option<&'static $crate::api::native_steps::Kind> =
                    $crate::native_steps!(@kind $name, $steps, $word $($text)? $($how)?);
            }

            impl $(<$param: $bound + 'static>)? $crate::api::native_steps::Kept for $steps {
                fn name(&self) -> &'static str {
                    $crate::native_steps!(@name self, $name, $word $($text)? $($how)?)
                }

                fn answer(&self) -> $crate::api::native_steps::Answer<'_> {
                    $crate::native_steps!(@answer self, $word $($text)? $($how)?)
                }

                $(fn owner(&self) -> ::core::option::Option<&str> {
                    ::core::option::Option::Some(self.$owner())
                })?
            }
        )*

        #[allow(dead_code)]
        pub(crate) static KINDS_OF_STEPS: &[::core::option::Option<&'static $crate::api::native_steps::Kind>] =
            &[$($crate::native_steps!(@listed $([$param])? $steps)),*];

        const _: () = $crate::api::native_steps::check_names(&[$($name),*]);
    };

    (@kind $name:literal, $steps:path, written $holder:ident) => {{
        static KIND: $crate::api::native_steps::Kind = $holder::<$steps>($name);
        ::core::option::Option::Some(&KIND)
    }};
    (@kind $name:literal, $steps:path, $($other:tt)*) => { ::core::option::Option::None };

    (@name $self:ident, $name:literal, answered_by $method:ident) => {
        $crate::api::native_steps::Kept::name($self.$method())
    };
    (@name $self:ident, $name:literal, $($other:tt)*) => { $name };

    (@answer $self:ident, written $holder:ident) => {
        $crate::api::native_steps::Answer::Written(
            <Self as $crate::api::native_steps::Listed>::KIND.expect("written steps have a kind"),
        )
    };
    (@answer $self:ident, part_of $owner:literal) => {{
        const fn has_a_form_in_files<T: $crate::snapshot::SnapshotField>() {}
        const { has_a_form_in_files::<Self>() };
        $crate::api::native_steps::Answer::PartOf($owner)
    }};
    (@answer $self:ident, lost) => {
        $crate::api::native_steps::Answer::Lost($self as &dyn $crate::api::native_steps::Lose)
    };
    (@answer $self:ident, made_again $owner:literal) => { $crate::api::native_steps::Answer::MadeAgain($owner) };
    (@answer $self:ident, waited_for) => { $crate::api::native_steps::Answer::WaitedFor };
    (@answer $self:ident, refused $reason:literal) => { $crate::api::native_steps::Answer::Refused($reason) };
    (@answer $self:ident, answered_by $method:ident) => {
        $crate::api::native_steps::Kept::answer($self.$method())
    };

    (@listed [$param:ident] $steps:path) => { ::core::option::Option::None };
    (@listed $steps:path) => { <$steps as $crate::api::native_steps::Listed>::KIND };
}

pub const fn check_names(names: &[&str]) {
    let mut i = 0;
    while i < names.len() {
        let mut j = i + 1;
        while j < names.len() {
            assert!(
                !ak::const_str_eq(names[i], names[j]),
                "two kinds of steps have the same name"
            );
            j += 1;
        }
        i += 1;
    }
}

/// The embedder supplies the context and its value type, including the brand of a wrapper world.
pub trait PromiseContext<V> {
    fn rejected_promise(&self, reason: V) -> V;
}

/// https://webidl.spec.whatwg.org/#dfn-perform-steps-once-promise-is-settled
pub trait PromiseSteps<C: PromiseContext<V>, V, E>: Listed + Copy {
    fn fulfilled(self, _: &C, value: V) -> Result<V, E> {
        Ok(value)
    }

    fn rejected(self, cx: &C, reason: V) -> Result<V, E> {
        Ok(cx.rejected_promise(reason))
    }
}

pub trait OnceSteps: Listed + Clone {
    fn run(self, vm: &Vm);
}

/// The behaviour and the captures of a built-in function that script can retain.
pub trait NativeClosure: Kept {
    fn call(&self, vm: &Vm) -> ThrowCompletionOr<Value>;

    fn has_constructor(&self) -> bool {
        false
    }

    fn construct(&self, _: &Vm, _: Gc<FunctionObject>) -> ThrowCompletionOr<Gc<Object>> {
        unreachable!("this closure has no constructor")
    }
}

pub use crate::runtime::native_function::kind_of_native_function as function;

native_steps! {
    "ecma262/AsyncDisposableStack.prototype.adopt()/closure" = crate::runtime::async_disposable_stack_prototype::DisposeAdoptedAsync: written function;
    "ecma262/AsyncFromSyncIteratorContinuation/closeIterator" = crate::runtime::async_from_sync_iterator_prototype::CloseIterator: written function;
    "ecma262/AsyncFromSyncIteratorContinuation/unwrap" = crate::runtime::async_from_sync_iterator_prototype::Unwrap: written function;
    "ecma262/AsyncGeneratorAwaitReturn/fulfilledClosure" = crate::runtime::async_generator::ReturnAwaited: written function;
    "ecma262/AsyncGeneratorAwaitReturn/rejectedClosure" = crate::runtime::async_generator::ReturnRejected: written function;
    "ecma262/AsyncIteratorPrototype[@@asyncDispose]()/unwrap" = crate::runtime::async_iterator_prototype::UnwrapDisposed: written function;
    "ecma262/Await/fulfilledClosure of DisposeResources" = crate::runtime::async_disposable_stack_prototype::DisposeAwaited: written function;
    "ecma262/Await/rejectedClosure of DisposeResources" = crate::runtime::async_disposable_stack_prototype::DisposeRejected: written function;
    "ecma262/ContinueDynamicImport/fulfilledClosure" = crate::runtime::cyclic_module::DynamicImportEvaluated: written function;
    "ecma262/ContinueDynamicImport/linkAndEvaluateClosure" = crate::runtime::cyclic_module::LinkAndEvaluate: written function;
    "ecma262/ContinueDynamicImport/rejectedClosure" = crate::runtime::cyclic_module::DynamicImportRejected: written function;
    "ecma262/DisposableStack.prototype.adopt()/closure" = crate::runtime::disposable_stack_prototype::DisposeAdopted: written function;
    "ecma262/ExecuteAsyncModule/fulfilledClosure" = crate::runtime::cyclic_module::ModuleExecutionFulfilled: written function;
    "ecma262/ExecuteAsyncModule/rejectedClosure" = crate::runtime::cyclic_module::ModuleExecutionRejected: written function;
    "ecma262/GetDisposeMethod/closure" = crate::runtime::abstract_operations::DisposeSynchronously: written function;
    "ecma262/NewPromiseCapability/executorClosure" = crate::runtime::promise_capability::CapabilitiesExecutor: written function;
    "ecma262/Promise.all()/resolve with the values" = crate::runtime::promise_constructor::ResolveValuesArray: written function;
    "ecma262/Promise.prototype.finally()/catchFinallyClosure" = crate::runtime::promise_prototype::CatchFinally: written function;
    "ecma262/Promise.prototype.finally()/returnValue" = crate::runtime::promise_prototype::ValueThunk: written function;
    "ecma262/Promise.prototype.finally()/thenFinallyClosure" = crate::runtime::promise_prototype::ThenFinally: written function;
    "ecma262/Promise.prototype.finally()/throwReason" = crate::runtime::promise_prototype::Thrower: written function;
    "ecma262/Proxy.revocable()/revokerClosure" = crate::runtime::proxy_constructor::Revoker: written function;
    "ecma262/%ThrowTypeError%" = crate::runtime::intrinsics::ThrowTypeError: made_again "realm";
    "embedder/closure of C++" = crate::embedding::function::HostClosure: refused "CppClosure";
    "function that is being loaded" = crate::runtime::native_function::NotLoaded: refused "Loading";
}
