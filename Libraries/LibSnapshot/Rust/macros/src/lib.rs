/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The derive of libsnapshot_rust's Snapshot and SnapshotField.

use proc_macro::TokenStream;
use proc_macro2::TokenStream as TokenStream2;
use quote::{format_ident, quote};
use syn::ext::IdentExt;
use syn::spanned::Spanned;
use syn::{Data, DeriveInput, Expr, Fields, Index, LitInt, LitStr, Member, Path, Token, Type, parse_macro_input};

/// Says what a page snapshot does with a type, by writing and reading each field under the name that files know it by.
///
/// A type with `#[snapshot(kind = "AbortSignal")]` is the state of a kind of cell. More can follow in it:
/// - `meaning = 2`: a field goes on to mean something else under its old name than it did in files of meaning 1,
/// - `retired("old field", "why nothing is lost")`: files of older builds may still have the field,
/// - `part` instead of a kind: the type is one of those that hold the state of a kind, see Kind::parts,
/// - `after = PATH`: runs `PATH(&Self, &mut Loader) -> Result<(), Refusal>` once every cell has its state.
///
/// Instead of a kind with fields, a type can give the reason why it has no records: `refused = "Name"`,
/// `made_again = "from what"`, `part_of = "what"` or `waited_for = "Name"`.
///
/// A struct without any of these is one field of others, and so is an enum, whose variants go by their own name or by
/// `#[snapshot("name")]`. Such a struct can have `retired` fields too. Its fields are in the file in the order of their
/// names, so that the order in the type means nothing.
///
/// Every field has to say what it is, or the type does not compile:
/// - `#[snapshot("[[DateValue]]")]`: the snapshot has it, under that name. With `with = TYPE`, a type that StandsFor the
///   field goes into the record in its place. With `absent_before = "why"`, a file without the field is read, and the
///   field starts out as `init = EXPR`, or as the default of its type.
/// - `#[snapshot(made_again = "why")]`: the snapshot does not have it. It starts out as above.
/// - `#[snapshot(lost = "what")]`: likewise, and script or the user can tell.
/// - `#[snapshot(quiet = "Name")]`: a page at rest has nothing here. If it has, it is refused by that name.
/// - `base` and `header` are the cell it extends and the header of the cell.
#[proc_macro_derive(Snapshot, attributes(snapshot))]
pub fn derive_snapshot(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    expand(&input).unwrap_or_else(syn::Error::into_compile_error).into()
}

/// Says what becomes of each field of a type that no record has as a whole, as the core of an element, whose state others
/// write piece by piece.
///
/// Every field has to say what it is, or the type does not compile:
/// - `#[snapshot(in_part = "Record: field")]`: this field of this record has it. Meta/Linters/check_state_bits.py looks
///   whether there is such a field.
/// - `#[snapshot(refused = "text")]`: something else refuses a page where it is set, with this text, which the same
///   linter looks for.
/// - `#[snapshot(made_again = "why")]`: a loaded page works it out again.
/// - `#[snapshot(quiet = "Name")]`: a page at rest has nothing here. If it has, it is refused by that name.
/// - `#[snapshot(lost = "what")]`: a loaded page goes on without it, which script or the user could tell.
/// - `#[snapshot(unanswered = "question")]`: nobody knows yet, so a page that has something here is refused.
/// - `#[snapshot(flags = WORD)]`: a word of `state_bits!`, whose flags say it for themselves.
/// - `#[snapshot(flags_by_class = [WORD, WORD])]`: which of these words it is depends on the class of the object, so
///   `flags_at_rest!` has to ask for them.
/// - `#[snapshot(in_parts)]`: the type of the field derives this, too.
#[proc_macro_derive(SnapshotInParts, attributes(snapshot))]
pub fn derive_snapshot_in_parts(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    in_parts(&input).unwrap_or_else(syn::Error::into_compile_error).into()
}

/// The constant with the answers of the fields of a type, by the names that the fields have in the type.
fn constant_with_answers<'a>(answers: impl Iterator<Item = (&'a Member, TokenStream2)>) -> TokenStream2 {
    let answers = answers.map(|(member, answer)| {
        let member = match member {
            Member::Named(name) => name.unraw().to_string(),
            Member::Unnamed(index) => index.index.to_string(),
        };
        quote!((#member, ::libsnapshot_rust::field::FieldAnswer::#answer))
    });
    quote!(const ANSWERS: ::libsnapshot_rust::field::Answers = &[#(#answers),*];)
}

fn constant_with_answers_of_fields(infos: &[FieldInfo]) -> TokenStream2 {
    constant_with_answers(infos.iter().map(|field| {
        let answer = match &field.answer {
            Answer::Written { name, with, .. } => {
                let ty = with.as_deref().unwrap_or(&field.ty);
                quote!(Written(#name, || <#ty as ::libsnapshot_rust::SnapshotField>::ANSWERS))
            }
            Answer::MadeAgain(why) => quote!(MadeAgain(#why)),
            Answer::Lost(what) => quote!(Lost(#what)),
            Answer::Quiet(name) => quote!(Quiet(#name)),
        };
        (&field.member, answer)
    }))
}

struct AnswerInParts {
    member: Member,
    answer: TokenStream2,
    /// Adds the names of what is not at rest.
    check: TokenStream2,
    word_of_flags: Option<Type>,
}

fn answer_in_parts(index: usize, field: &syn::Field) -> syn::Result<AnswerInParts> {
    let member = field
        .ident
        .clone()
        .map_or_else(|| Member::Unnamed(Index::from(index)), Member::Named);
    let refuse_unless_at_rest = |name: &str| {
        quote! {
            if !::libsnapshot_rust::field::AtRest::is_at_rest(&self.#member) {
                names.push(#name);
            }
        }
    };
    let mut answers = Vec::new();
    for_each_item(
        &field.attrs,
        |text| {
            Err(syn::Error::new_spanned(
                text,
                "no record has the type, so say in which part the field is",
            ))
        },
        |word, input| {
            let none = TokenStream2::new;
            let (answer, check, word_of_flags) = match word.to_string().as_str() {
                "in_part" => {
                    let field = text(input)?;
                    (quote!(InPart(#field)), none(), None)
                }
                "refused" => {
                    let refusal = text(input)?;
                    (quote!(Refused(#refusal)), none(), None)
                }
                "made_again" => {
                    let why = text(input)?;
                    (quote!(MadeAgain(#why)), none(), None)
                }
                "lost" => {
                    let what = text(input)?;
                    (quote!(Lost(#what)), none(), None)
                }
                "quiet" => {
                    let name = text(input)?;
                    (quote!(Quiet(#name)), refuse_unless_at_rest(&name), None)
                }
                "unanswered" => {
                    let question = text(input)?;
                    let refusal = format!("unanswered: {question}");
                    (quote!(Unanswered(#question)), refuse_unless_at_rest(&refusal), None)
                }
                "flags" => {
                    input.parse::<Token![=]>()?;
                    let word: Type = input.parse()?;
                    let check = quote!(names.extend(
                        ::libsnapshot_rust::bits::names_of_flags_not_at_rest::<#word>(self.#member.get())););
                    let answer = quote!(Flags(<#word as ::libsnapshot_rust::bits::Flags>::BITS));
                    (answer, check, Some(word))
                }
                "flags_by_class" => {
                    input.parse::<Token![=]>()?;
                    let words;
                    syn::bracketed!(words in input);
                    let words = words.parse_terminated(<Type as syn::parse::Parse>::parse, Token![,])?;
                    let words = words.iter();
                    let answer = quote!(FlagsByClass(&[
                        #((stringify!(#words), <#words as ::libsnapshot_rust::bits::Flags>::BITS)),*
                    ]));
                    (answer, none(), None)
                }
                "in_parts" => {
                    let ty = &field.ty;
                    let trait_name = quote!(::libsnapshot_rust::SnapshotInParts);
                    let check = quote!(#trait_name::name_what_is_not_at_rest(&self.#member, names););
                    (quote!(InParts(|| <#ty as #trait_name>::ANSWERS)), check, None)
                }
                _ => {
                    return Err(syn::Error::new_spanned(
                        word,
                        "this is not one of the answers of a field in parts",
                    ));
                }
            };
            answers.push(AnswerInParts {
                member: member.clone(),
                answer,
                check,
                word_of_flags,
            });
            Ok(())
        },
    )?;
    match (answers.pop(), answers.is_empty()) {
        (Some(answer), true) => Ok(answer),
        _ => Err(syn::Error::new(
            field.span(),
            "say what becomes of this field when a page is saved and loaded, with one of #[snapshot(in_part = \"Record: \
             field\")], refused, made_again, quiet, lost, unanswered, flags, flags_by_class and in_parts",
        )),
    }
}

fn in_parts(input: &DeriveInput) -> syn::Result<TokenStream2> {
    let Data::Struct(data) = &input.data else {
        return Err(syn::Error::new_spanned(&input.ident, "only a struct has parts"));
    };
    let fields = data.fields.iter().enumerate();
    let answers = all_or_errors(fields.map(|(index, field)| answer_in_parts(index, field)))?;
    let checks = answers.iter().map(|answer| &answer.check);
    let words = answers.iter().filter_map(|answer| answer.word_of_flags.as_ref());
    let constant = constant_with_answers(answers.iter().map(|answer| (&answer.member, answer.answer.clone())));
    let name = &input.ident;
    let (impl_generics, type_generics, where_clause) = input.generics.split_for_impl();
    Ok(quote! {
        impl #impl_generics ::libsnapshot_rust::SnapshotInParts for #name #type_generics #where_clause {
            #constant

            #[allow(unused_variables)]
            fn name_what_is_not_at_rest(&self, names: &mut ::std::vec::Vec<&'static str>) {
                #(#checks)*
            }
        }

        #[cfg(ladybird_gc_lints)]
        const _: () = {
            #[allow(dead_code)]
            struct Words(::core::marker::PhantomData<(#(#words,)*)>);
            impl ::libsnapshot_rust::bits::LookedAt for Words {}
        };
    })
}

enum Answer {
    Written {
        name: String,
        with: Option<Box<Type>>,
        absent_before: Option<String>,
    },
    MadeAgain(String),
    Lost(String),
    Quiet(String),
}

struct FieldInfo {
    member: Member,
    ty: Type,
    answer: Answer,
    initial: TokenStream2,
}

#[derive(Default)]
struct TypeInfo {
    kind: Option<String>,
    meaning: Option<u32>,
    after: Option<Path>,
    retired: Vec<TokenStream2>,
    without_records: Option<TokenStream2>,
}

fn text(input: syn::parse::ParseStream<'_>) -> syn::Result<String> {
    input.parse::<Token![=]>()?;
    let text = input.parse::<LitStr>()?;
    if text.value().trim().is_empty() {
        return Err(syn::Error::new_spanned(text, "say why"));
    }
    Ok(text.value())
}

/// Calls `item` with each word of the snapshot attributes, and `name` with a text that stands alone.
fn for_each_item(
    attributes: &[syn::Attribute],
    mut name: impl FnMut(LitStr) -> syn::Result<()>,
    mut item: impl FnMut(&syn::Ident, syn::parse::ParseStream<'_>) -> syn::Result<()>,
) -> syn::Result<()> {
    for attribute in attributes
        .iter()
        .filter(|attribute| attribute.path().is_ident("snapshot"))
    {
        attribute.parse_args_with(|input: syn::parse::ParseStream<'_>| {
            while !input.is_empty() {
                if input.peek(LitStr) {
                    name(input.parse()?)?;
                } else {
                    let word: syn::Ident = input.parse()?;
                    item(&word, input)?;
                }
                if !input.is_empty() {
                    input.parse::<Token![,]>()?;
                }
            }
            Ok(())
        })?;
    }
    Ok(())
}

fn field_info(index: usize, field: &syn::Field) -> syn::Result<FieldInfo> {
    let (mut name, mut with, mut absent_before, mut initial) = (None, None, None, None);
    let mut other = None;
    for_each_item(
        &field.attrs,
        |text| {
            name = Some(text.value());
            Ok(())
        },
        |word, input| {
            match word.to_string().as_str() {
                "with" => {
                    input.parse::<Token![=]>()?;
                    with = Some(Box::new(input.parse()?));
                }
                "init" => {
                    input.parse::<Token![=]>()?;
                    let value = input.parse::<Expr>()?;
                    initial = Some(quote!(#value));
                }
                "absent_before" => absent_before = Some(text(input)?),
                "made_again" => other = Some(Answer::MadeAgain(text(input)?)),
                "lost" => other = Some(Answer::Lost(text(input)?)),
                "quiet" => other = Some(Answer::Quiet(text(input)?)),
                _ => return Err(syn::Error::new_spanned(word, "this is not one of a field's answers")),
            }
            Ok(())
        },
    )?;
    let answer = match (name, other) {
        (Some(name), None) => Answer::Written {
            name,
            with,
            absent_before,
        },
        (None, Some(answer)) => answer,
        _ => {
            return Err(syn::Error::new(
                field.span(),
                "say what a page snapshot does with this field: #[snapshot(\"name\")] writes it, \
                 #[snapshot(made_again = \"why\")] and #[snapshot(lost = \"what\")] leave it out, and #[snapshot(quiet = \"Name\")] refuses a page in \
                 which it is set",
            ));
        }
    };
    Ok(FieldInfo {
        member: field
            .ident
            .clone()
            .map_or_else(|| Member::Unnamed(Index::from(index)), Member::Named),
        ty: field.ty.clone(),
        answer,
        initial: initial.unwrap_or_else(|| quote!(::core::default::Default::default())),
    })
}

fn field_infos<'a>(fields: impl Iterator<Item = (usize, &'a syn::Field)>) -> syn::Result<Vec<FieldInfo>> {
    all_or_errors(fields.map(|(index, field)| field_info(index, field)))
}

/// All values, or all errors as one.
fn all_or_errors<T>(results: impl Iterator<Item = syn::Result<T>>) -> syn::Result<Vec<T>> {
    let mut values = Vec::new();
    let mut errors: Option<syn::Error> = None;
    for result in results {
        match (result, &mut errors) {
            (Ok(value), _) => values.push(value),
            (Err(error), Some(errors)) => errors.combine(error),
            (Err(error), None) => errors = Some(error),
        }
    }
    errors.map_or(Ok(values), Err)
}

fn type_info(input: &DeriveInput) -> syn::Result<TypeInfo> {
    let name = &input.ident;
    let mut info = TypeInfo::default();
    for_each_item(
        &input.attrs,
        |text| Err(syn::Error::new_spanned(text, "say `kind = \"...\"`")),
        |word, input| {
            let without_records = |rule: TokenStream2, input| {
                let text = text(input)?;
                Ok::<_, syn::Error>(Some(quote!(::libsnapshot_rust::Rule::#rule(#text))))
            };
            match word.to_string().as_str() {
                "kind" => info.kind = Some(text(input)?),
                "part" => info.kind = Some(name.to_string()),
                "meaning" => {
                    input.parse::<Token![=]>()?;
                    info.meaning = Some(input.parse::<LitInt>()?.base10_parse()?);
                }
                "after" => {
                    input.parse::<Token![=]>()?;
                    info.after = Some(input.parse()?);
                }
                "retired" => {
                    let content;
                    syn::parenthesized!(content in input);
                    let name = content.parse::<LitStr>()?;
                    content.parse::<Token![,]>()?;
                    let why = content.parse::<LitStr>()?;
                    if name.value().trim().is_empty() || why.value().trim().is_empty() || !content.is_empty() {
                        return Err(syn::Error::new_spanned(
                            why,
                            "a retired field needs a name and a reason",
                        ));
                    }
                    info.retired.push(quote!((#name, #why)));
                }
                "refused" => info.without_records = without_records(quote!(Refused), input)?,
                "made_again" => info.without_records = without_records(quote!(MadeAgain), input)?,
                "part_of" => info.without_records = without_records(quote!(PartOf), input)?,
                "waited_for" => info.without_records = without_records(quote!(WaitedFor), input)?,
                _ => return Err(syn::Error::new_spanned(word, "this is not one of a type's answers")),
            }
            Ok(())
        },
    )?;
    Ok(info)
}

fn expand(input: &DeriveInput) -> syn::Result<TokenStream2> {
    let info = type_info(input)?;
    let name = &input.ident;
    let (impl_generics, type_generics, where_clause) = input.generics.split_for_impl();
    if let Some(rule) = &info.without_records {
        let kind = info.kind.clone().unwrap_or_else(|| name.to_string());
        return Ok(quote! {
            // SAFETY: Nothing makes a value of the type.
            unsafe impl #impl_generics ::libsnapshot_rust::Snapshot for #name #type_generics #where_clause {
                const KIND: &'static str = #kind;
                const WITHOUT_RECORDS: ::core::option::Option<::libsnapshot_rust::Rule> =
                    ::core::option::Option::Some(#rule);
            }
        });
    }
    match (&input.data, &info.kind) {
        (Data::Struct(data), Some(kind)) => state_of_cell(input, &info, kind, &data.fields),
        (Data::Struct(data), None) => {
            if info.meaning.is_some() || info.after.is_some() {
                return Err(syn::Error::new_spanned(
                    name,
                    "only a kind has a meaning and steps after loading",
                ));
            }
            record(input, &info, &data.fields)
        }
        (Data::Enum(data), None) => choice(input, data),
        _ => Err(syn::Error::new_spanned(name, "the state of a kind is a struct")),
    }
}

/// For the lint flags_in_no_record: the types that the records of the type have. Other crates see them in no other way.
fn written_types<'a>(input: &DeriveInput, types: impl Iterator<Item = &'a Type>) -> TokenStream2 {
    let (name, generics) = (&input.ident, &input.generics);
    let (impl_generics, type_generics, where_clause) = generics.split_for_impl();
    quote! {
        #[cfg(ladybird_gc_lints)]
        const _: () = {
            #[allow(dead_code)]
            struct Written #generics (
                ::core::marker::PhantomData<(#(#types,)*)>,
                ::core::marker::PhantomData<#name #type_generics>,
            ) #where_clause;
            impl #impl_generics ::libsnapshot_rust::field::WrittenTypes for Written #type_generics #where_clause {}
        };
    }
}

fn written_types_of_fields(input: &DeriveInput, infos: &[FieldInfo]) -> TokenStream2 {
    let types = infos.iter().filter_map(|field| match &field.answer {
        Answer::Written { with, .. } => Some(with.as_deref().unwrap_or(&field.ty)),
        _ => None,
    });
    written_types(input, types)
}

/// The field, or what stands for it.
fn wire_of(ty: &Type, with: Option<&Type>) -> TokenStream2 {
    let ty = with.unwrap_or(ty);
    quote!(<#ty as ::libsnapshot_rust::SnapshotField>::wire())
}

fn write_of(value: &TokenStream2, with: Option<&Type>) -> TokenStream2 {
    match with {
        Some(with) => quote!(::libsnapshot_rust::SnapshotField::write(
            &<#with as ::libsnapshot_rust::StandsFor<_>>::of(#value, writer), writer);),
        None => quote!(::libsnapshot_rust::SnapshotField::write(#value, writer);),
    }
}

fn read_of(ty: &Type, with: Option<&Type>, wire: &TokenStream2) -> TokenStream2 {
    match with {
        Some(with) => quote!({
            let slot = <#with as ::libsnapshot_rust::SnapshotField>::read(loader, #wire)?;
            <#with as ::libsnapshot_rust::StandsFor<#ty>>::into_field(slot, loader)?
        }),
        None => quote!(<#ty as ::libsnapshot_rust::SnapshotField>::read(loader, #wire)?),
    }
}

/// The names and types of the fields that files have.
fn wires(infos: &[FieldInfo]) -> Vec<TokenStream2> {
    let fields = infos.iter().filter_map(|field| match &field.answer {
        Answer::Written {
            name,
            with,
            absent_before,
        } => {
            let wire = wire_of(&field.ty, with.as_deref());
            let absent_before = absent_before.as_ref().map(|why| quote!(.absent_before(#why)));
            Some(quote!(::libsnapshot_rust::Field::new(#name, #wire) #absent_before))
        }
        _ => None,
    });
    fields.collect()
}

fn writes(infos: &[FieldInfo]) -> Vec<TokenStream2> {
    let writes = infos.iter().filter_map(|field| {
        let member = &field.member;
        match &field.answer {
            Answer::Written { name, with, .. } => {
                let write = write_of(&quote!(&self.#member), with.as_deref());
                Some(quote!(writer.enter_field(#name); #write))
            }
            Answer::Quiet(name) => Some(quote! {
                if !::libsnapshot_rust::field::AtRest::is_at_rest(&self.#member) {
                    writer.refuse_for_now(#name);
                }
            }),
            Answer::MadeAgain(_) | Answer::Lost(_) => None,
        }
    });
    writes.collect()
}

fn state_of_cell(input: &DeriveInput, info: &TypeInfo, kind: &str, fields: &Fields) -> syn::Result<TokenStream2> {
    let name = &input.ident;
    let (impl_generics, type_generics, where_clause) = input.generics.split_for_impl();
    let is_named = |field: &syn::Field, name: &str| field.ident.as_ref().is_some_and(|ident| ident == name);
    let base = fields
        .iter()
        .find(|field| is_named(field, "base"))
        .map(|field| &field.ty);
    let has_header = fields.iter().any(|field| is_named(field, "header"));
    let own = fields.iter().enumerate();
    let infos = field_infos(own.filter(|(_, field)| !is_named(field, "base") && !is_named(field, "header")))?;
    let (wires, writes) = (wires(&infos), writes(&infos));
    let written: Vec<&FieldInfo> = infos
        .iter()
        .filter(|field| matches!(field.answer, Answer::Written { .. }))
        .collect();
    let set = |member: &Member, ty: &Type, value: &TokenStream2| {
        quote!({
            let value: #ty = #value;
            // SAFETY: The caller passes storage of this type, in which the field owns nothing.
            unsafe { (&raw mut (*this).#member).write(value) };
        })
    };
    let count = written.len();
    let reads = written.iter().enumerate().map(|(index, field)| {
        let Answer::Written { with, .. } = &field.answer else {
            unreachable!()
        };
        let read = set(
            &field.member,
            &field.ty,
            &read_of(&field.ty, with.as_deref(), &quote!(wire)),
        );
        quote!(#index => #read)
    });
    let initials = written.iter().enumerate().filter_map(|(index, field)| {
        let Answer::Written { absent_before, .. } = &field.answer else {
            unreachable!()
        };
        absent_before.as_ref()?;
        let set = set(&field.member, &field.ty, &field.initial);
        Some(quote!(#index => #set))
    });
    let made_again = infos
        .iter()
        .filter(|field| !matches!(field.answer, Answer::Written { .. }))
        .map(|field| set(&field.member, &field.ty, &field.initial));
    let base_count = base.map_or(
        quote!(0),
        |base| quote!(<#base as ::libsnapshot_rust::Snapshot>::FIELD_COUNT),
    );
    let of_base = |what: TokenStream2| base.map(|base| quote!(<#base as ::libsnapshot_rust::Snapshot>::#what));
    let base_fields = of_base(quote!(fields(fields);));
    let write_base = of_base(quote!(write_state(&self.base, writer);));
    let make_base = of_base(quote!(initialize(this.cast(), class, loader)))
        // SAFETY: A cell starts with the cell it extends.
        .map(|make| quote!(unsafe { #make };));
    let make_header = has_header.then(|| {
        quote! {
            // SAFETY: A cell starts with its header.
            unsafe { crate::snapshot::initialize_header(this.cast(), class) };
        }
    });
    let for_base = |call: Option<TokenStream2>| {
        call.map(|call| {
            quote! {
                if index < Self::FIELD_COUNT - #count {
                    // SAFETY: A cell starts with the cell it extends.
                    return unsafe { #call };
                }
            }
        })
    };
    let read_base = for_base(of_base(quote!(read_field(this.cast(), index, loader, wire))));
    let initial_of_base = for_base(of_base(quote!(set_initial(this.cast(), index))));
    let meaning = info.meaning.map(|meaning| quote!(const MEANING: u32 = #meaning;));
    let retired = &info.retired;
    let retired = (!retired.is_empty())
        .then(|| quote!(const RETIRED: &'static [(&'static str, &'static str)] = &[#(#retired),*];));
    let after = info.after.as_ref().map(|after| {
        quote! {
            fn after_load(
                &self,
                loader: &mut ::libsnapshot_rust::Loader<'_>,
            ) -> ::core::result::Result<(), ::libsnapshot_rust::Refusal> {
                #after(self, loader)
            }
        }
    });
    let written_types = written_types_of_fields(input, &infos);
    let answers = constant_with_answers_of_fields(&infos);
    Ok(quote! {
        #written_types

        // SAFETY: Gives every field that the type and the one it extends do not get from initialize() a value.
        #[allow(unused_variables)]
        unsafe impl #impl_generics ::libsnapshot_rust::Snapshot for #name #type_generics #where_clause {
            const KIND: &'static str = #kind;
            const FIELD_COUNT: usize = #base_count + #count;
            #answers
            #meaning
            #retired

            fn fields(fields: &mut ::std::vec::Vec<::libsnapshot_rust::Field>) {
                #base_fields
                #(fields.push(#wires);)*
            }

            fn write_state(&self, writer: &mut ::libsnapshot_rust::Writer<'_>) {
                #write_base
                #(#writes)*
            }

            unsafe fn initialize(
                this: *mut Self,
                class: *const ::core::ffi::c_void,
                loader: &mut ::libsnapshot_rust::Loader<'_>,
            ) {
                #make_base
                #make_header
                #(#made_again)*
            }

            unsafe fn read_field(
                this: *mut Self,
                index: usize,
                loader: &mut ::libsnapshot_rust::Loader<'_>,
                wire: &::libsnapshot_rust::Wire,
            ) -> ::core::result::Result<(), ::libsnapshot_rust::Refusal> {
                #read_base
                match index - (Self::FIELD_COUNT - #count) {
                    #(#reads)*
                    _ => unreachable!("the type has the field"),
                }
                #[allow(unreachable_code)]
                ::core::result::Result::Ok(())
            }

            unsafe fn set_initial(this: *mut Self, index: usize) {
                #initial_of_base
                match index - (Self::FIELD_COUNT - #count) {
                    #(#initials)*
                    _ => unreachable!("only a field with a reason can be absent"),
                }
            }

            #after
        }
    })
}

/// The name that files know a field by, or none for one that they do not have.
fn name_in_file(field: &FieldInfo) -> Option<&str> {
    match &field.answer {
        Answer::Written { name, .. } => Some(name),
        _ => None,
    }
}

fn record(input: &DeriveInput, info: &TypeInfo, fields: &Fields) -> syn::Result<TokenStream2> {
    let name = &input.ident;
    let (impl_generics, type_generics, where_clause) = input.generics.split_for_impl();
    let mut infos = field_infos(fields.iter().enumerate())?;
    infos.sort_by(|a, b| name_in_file(a).cmp(&name_in_file(b)));
    let (wires, writes, retired) = (wires(&infos), writes(&infos), &info.retired);
    let mut place = 0_usize;
    let reads = infos.iter().map(|field| {
        let (member, initial) = (&field.member, &field.initial);
        let Answer::Written { with, .. } = &field.answer else {
            return quote!(#member: #initial);
        };
        let index = place;
        place += 1;
        let read = read_of(&field.ty, with.as_deref(), &quote!(&wires[#index].wire));
        quote!(#member: #read)
    });
    let written: Vec<_> = infos.iter().filter(|field| name_in_file(field).is_some()).collect();
    let is_absent_before = |field: &FieldInfo| {
        matches!(
            &field.answer,
            Answer::Written {
                absent_before: Some(_),
                ..
            }
        )
    };
    let reads_other_fields = !retired.is_empty() || written.iter().any(|field| is_absent_before(field));
    let read_by_place = reads_other_fields.then(|| {
        let slots: Vec<_> = (0..written.len()).map(|index| format_ident!("field_{index}")).collect();
        let types = written.iter().map(|field| &field.ty);
        let reads = written.iter().zip(&slots).enumerate().map(|(index, (field, slot))| {
            let Answer::Written { with, .. } = &field.answer else {
                unreachable!()
            };
            let read = read_of(&field.ty, with.as_deref(), &quote!(wire));
            quote!(::core::option::Option::Some(#index) => #slot = ::core::option::Option::Some(#read))
        });
        let mut next = slots.iter();
        let members = infos.iter().map(|field| {
            let (member, initial) = (&field.member, &field.initial);
            if name_in_file(field).is_none() {
                return quote!(#member: #initial);
            }
            let slot = next.next().expect("each written field has a slot");
            let otherwise = if is_absent_before(field) {
                quote!(#initial)
            } else {
                quote!(return ::core::result::Result::Err(::libsnapshot_rust::Refusal::damaged("a field is missing")))
            };
            quote! {
                #member: match #slot {
                    ::core::option::Option::Some(value) => value,
                    ::core::option::Option::None => #otherwise,
                }
            }
        });
        quote! {
            if let ::core::option::Option::Some(fields) = wire.fields_by_place() {
                #(let mut #slots: ::core::option::Option<#types> = ::core::option::Option::None;)*
                for (place, wire) in fields {
                    match place {
                        #(#reads,)*
                        _ => loader.skip(wire)?,
                    }
                }
                return ::core::result::Result::Ok(Self { #(#members),* });
            }
        }
    });
    let retired = retired
        .iter()
        .map(|field| quote!(::libsnapshot_rust::Field::retired #field));
    let written_types = written_types_of_fields(input, &infos);
    let answers = constant_with_answers_of_fields(&infos);
    Ok(quote! {
        #written_types

        impl #impl_generics ::libsnapshot_rust::SnapshotField for #name #type_generics #where_clause {
            #answers

            fn wire() -> ::libsnapshot_rust::Wire {
                ::libsnapshot_rust::Wire::RecordByName(::std::vec![#(#wires,)* #(#retired,)*])
            }

            fn write(&self, writer: &mut ::libsnapshot_rust::Writer<'_>) {
                #(#writes)*
            }

            fn read(
                loader: &mut ::libsnapshot_rust::Loader<'_>,
                wire: &::libsnapshot_rust::Wire,
            ) -> ::core::result::Result<Self, ::libsnapshot_rust::Refusal> {
                #read_by_place
                // NB: plan_for() found the same fields in the same order.
                #[allow(unused_variables)]
                let wires = wire.fields()?;
                ::core::result::Result::Ok(Self { #(#reads),* })
            }
        }
    })
}

fn choice(input: &DeriveInput, data: &syn::DataEnum) -> syn::Result<TokenStream2> {
    let name = &input.ident;
    let (impl_generics, type_generics, where_clause) = input.generics.split_for_impl();
    let (mut wires, mut writes, mut reads) = (Vec::new(), Vec::new(), Vec::new());
    let mut answers = Vec::new();
    for (index, variant) in data.variants.iter().enumerate() {
        let ident = &variant.ident;
        let mut variant_name = ident.to_string();
        for_each_item(
            &variant.attrs,
            |text| {
                variant_name = text.value();
                Ok(())
            },
            |word, _| Err(syn::Error::new_spanned(word, "a variant has a name and nothing else")),
        )?;
        let mut fields = Vec::new();
        for (field, member) in variant.fields.iter().zip(variant.fields.members()) {
            let mut name = match &member {
                Member::Named(ident) => ident.to_string(),
                Member::Unnamed(index) => index.index.to_string(),
            };
            for_each_item(
                &field.attrs,
                |text| {
                    name = text.value();
                    Ok(())
                },
                |word, _| {
                    Err(syn::Error::new_spanned(
                        word,
                        "a field of a variant has a name and nothing else",
                    ))
                },
            )?;
            fields.push((name, member, &field.ty));
        }
        fields.sort_by(|(a, ..), (b, ..)| a.cmp(b));
        let names: Vec<&String> = fields.iter().map(|(name, ..)| name).collect();
        let members: Vec<&Member> = fields.iter().map(|(_, member, _)| member).collect();
        let types: Vec<&Type> = fields.iter().map(|(_, _, ty)| *ty).collect();
        let bindings: Vec<_> = (0..members.len()).map(|index| format_ident!("field_{index}")).collect();
        let places = 0..members.len();
        answers.extend(fields.iter().map(|(name, member, ty)| {
            let member = match member {
                Member::Named(member) => format!("{ident}.{}", member.unraw()),
                Member::Unnamed(index) => format!("{ident}.{}", index.index),
            };
            let name = format!("{variant_name}.{name}");
            quote!((#member, ::libsnapshot_rust::field::FieldAnswer::Written(
                #name, || <#ty as ::libsnapshot_rust::SnapshotField>::ANSWERS)))
        }));
        wires.push(
            quote!(::libsnapshot_rust::Field::new(#variant_name, ::libsnapshot_rust::Wire::Record(
                ::std::vec![#(::libsnapshot_rust::Field::new(
                    #names, <#types as ::libsnapshot_rust::SnapshotField>::wire())),*]
            ))),
        );
        writes.push(quote! {
            Self::#ident { #(#members: #bindings),* } => {
                writer.write_unsigned(#index as u64);
                #(::libsnapshot_rust::SnapshotField::write(#bindings, writer);)*
            }
        });
        reads.push(quote! {
            #variant_name => Self::#ident {
                #(#members: <#types as ::libsnapshot_rust::SnapshotField>::read(loader, &wires[#places].wire)?),*
            }
        });
    }
    let fields = data.variants.iter().flat_map(|variant| &variant.fields);
    let written_types = written_types(input, fields.map(|field| &field.ty));
    Ok(quote! {
        #written_types

        impl #impl_generics ::libsnapshot_rust::SnapshotField for #name #type_generics #where_clause {
            const ANSWERS: ::libsnapshot_rust::field::Answers = &[#(#answers),*];

            fn wire() -> ::libsnapshot_rust::Wire {
                ::libsnapshot_rust::Wire::Choice(::std::vec![#(#wires),*])
            }

            fn write(&self, writer: &mut ::libsnapshot_rust::Writer<'_>) {
                match self { #(#writes)* }
            }

            #[allow(unused_variables)]
            fn read(
                loader: &mut ::libsnapshot_rust::Loader<'_>,
                wire: &::libsnapshot_rust::Wire,
            ) -> ::core::result::Result<Self, ::libsnapshot_rust::Refusal> {
                let index = loader.input.index()?;
                let choice = wire
                    .fields()?
                    .get(index as usize)
                    .ok_or_else(|| ::libsnapshot_rust::Refusal::damaged("a choice is out of bounds"))?;
                let wires = choice.wire.fields()?;
                ::core::result::Result::Ok(match choice.name.as_str() {
                    #(#reads,)*
                    name => return ::core::result::Result::Err(::libsnapshot_rust::Refusal::new(
                        ::std::format!("this build does not have the choice \"{name}\""))),
                })
            }
        }
    })
}
