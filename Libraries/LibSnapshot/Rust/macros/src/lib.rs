/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The derive of libsnapshot_rust's Snapshot and SnapshotField.

use proc_macro::TokenStream;
use proc_macro2::TokenStream as TokenStream2;
use quote::{format_ident, quote};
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
/// `#[snapshot("name")]`.
///
/// Every field has to say what it is, or the type does not compile:
/// - `#[snapshot("[[DateValue]]")]`: the snapshot has it, under that name. With `with = TYPE`, a type that StandsFor the
///   field goes into the record in its place. With `absent_before = "why"`, a file without the field is read, and the
///   field starts out as `init = EXPR`, or as the default of its type.
/// - `#[snapshot(made_again = "why")]`: the snapshot does not have it. It starts out as above.
/// - `#[snapshot(quiet = "Name")]`: a page at rest has nothing here. If it has, it is refused by that name.
/// - `base` and `header` are the cell it extends and the header of the cell.
#[proc_macro_derive(Snapshot, attributes(snapshot))]
pub fn derive_snapshot(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    expand(&input).unwrap_or_else(syn::Error::into_compile_error).into()
}

enum Answer {
    Written {
        name: String,
        with: Option<Box<Type>>,
        absent_before: Option<String>,
    },
    MadeAgain,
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
                "made_again" => {
                    text(input)?;
                    other = Some(Answer::MadeAgain);
                }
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
                 #[snapshot(made_again = \"why\")] leaves it out, and #[snapshot(quiet = \"Name\")] refuses a page in \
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
    let mut infos = Vec::new();
    let mut errors: Option<syn::Error> = None;
    for (index, field) in fields {
        match (field_info(index, field), &mut errors) {
            (Ok(info), _) => infos.push(info),
            (Err(error), Some(errors)) => errors.combine(error),
            (Err(error), None) => errors = Some(error),
        }
    }
    errors.map_or(Ok(infos), Err)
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
        (Data::Struct(data), None) => record(input, &data.fields),
        (Data::Enum(data), None) => choice(input, data),
        _ => Err(syn::Error::new_spanned(name, "the state of a kind is a struct")),
    }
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
                    writer.refuse(#name);
                }
            }),
            Answer::MadeAgain => None,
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
    Ok(quote! {
        // SAFETY: Gives every field that the type and the one it extends do not get from initialize() a value.
        #[allow(unused_variables)]
        unsafe impl #impl_generics ::libsnapshot_rust::Snapshot for #name #type_generics #where_clause {
            const KIND: &'static str = #kind;
            const FIELD_COUNT: usize = #base_count + #count;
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

fn record(input: &DeriveInput, fields: &Fields) -> syn::Result<TokenStream2> {
    let name = &input.ident;
    let (impl_generics, type_generics, where_clause) = input.generics.split_for_impl();
    let infos = field_infos(fields.iter().enumerate())?;
    if let Some(field) = infos.iter().find(|field| {
        matches!(
            &field.answer,
            Answer::Written {
                absent_before: Some(_),
                ..
            }
        )
    }) {
        return Err(syn::Error::new(
            field.ty.span(),
            "only a field of a kind can be absent from a file",
        ));
    }
    let (wires, writes) = (wires(&infos), writes(&infos));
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
    Ok(quote! {
        impl #impl_generics ::libsnapshot_rust::SnapshotField for #name #type_generics #where_clause {
            fn wire() -> ::libsnapshot_rust::Wire {
                ::libsnapshot_rust::Wire::Record(::std::vec![#(#wires),*])
            }

            fn write(&self, writer: &mut ::libsnapshot_rust::Writer<'_>) {
                #(#writes)*
            }

            fn read(
                loader: &mut ::libsnapshot_rust::Loader<'_>,
                wire: &::libsnapshot_rust::Wire,
            ) -> ::core::result::Result<Self, ::libsnapshot_rust::Refusal> {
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
        let members: Vec<Member> = variant.fields.members().collect();
        let mut names: Vec<String> = Vec::new();
        for (field, member) in variant.fields.iter().zip(&members) {
            let mut name = match member {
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
            names.push(name);
        }
        let types: Vec<&Type> = variant.fields.iter().map(|field| &field.ty).collect();
        let bindings: Vec<_> = (0..members.len()).map(|index| format_ident!("field_{index}")).collect();
        let places = 0..members.len();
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
    Ok(quote! {
        impl #impl_generics ::libsnapshot_rust::SnapshotField for #name #type_generics #where_clause {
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
