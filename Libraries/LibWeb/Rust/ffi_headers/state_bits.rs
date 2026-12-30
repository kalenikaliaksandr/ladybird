/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! cbindgen reads source without expanding macros. Give it the same constants and enums as Rust.

use std::fs;
use std::path::{Path, PathBuf};

use quote::{ToTokens, quote};
use syn::parse::ParseStream;
use syn::{Attribute, Expr, Ident, Item, LitStr, Token, Visibility, braced};

fn declarations(input: ParseStream<'_>) -> syn::Result<Vec<Item>> {
    let mut declarations = Vec::new();
    let mut word = None;
    while !input.is_empty() {
        let attributes = input.call(Attribute::parse_outer)?;
        let visibility: Visibility = input.parse()?;
        let is_enum = input.peek(Token![enum]);
        if is_enum {
            input.parse::<Token![enum]>()?;
        } else {
            input.parse::<Token![struct]>()?;
        }
        let name: Ident = input.parse()?;
        if input.peek(Token![:]) {
            input.parse::<Token![:]>()?;
            word = Some(input.parse::<Ident>()?);
        }
        let flags;
        braced!(flags in input);
        let mut variants = Vec::new();
        while !flags.is_empty() {
            let docs = flags.call(Attribute::parse_outer)?;
            let access: Visibility = flags.parse()?;
            let flag: Ident = flags.parse()?;
            flags.parse::<Token![=]>()?;
            let value: Expr = flags.parse()?;
            flags.parse::<Token![,]>()?;
            flags.parse::<Ident>()?;
            flags.parse::<LitStr>()?;
            if flags.peek(Token![,]) {
                flags.parse::<Token![,]>()?;
                flags.parse::<Ident>()?;
                flags.parse::<LitStr>()?;
            }
            flags.parse::<Token![;]>()?;
            if is_enum {
                variants.push(quote! { #(#docs)* #flag = #value });
            } else {
                declarations.push(syn::parse_quote! { #(#docs)* #access const #flag: #word = 1 << #value; });
            }
        }
        if is_enum {
            declarations.push(syn::parse_quote! { #(#attributes)* #visibility enum #name { #(#variants,)* } });
        }
    }
    Ok(declarations)
}

pub fn expand(path: &Path, root: &Path, out_dir: &Path) -> PathBuf {
    let Ok(relative) = path.strip_prefix(root.join("src")) else {
        return path.to_owned();
    };
    let source = fs::read_to_string(path).expect("read the header source");
    if !source.contains("state_bits") {
        return path.to_owned();
    }
    let mut file = syn::parse_file(&source).expect("parse the header source");
    let mut items = Vec::new();
    for item in file.items {
        if let Item::Macro(call) = &item
            && call
                .mac
                .path
                .segments
                .last()
                .is_some_and(|segment| segment.ident == "state_bits")
        {
            items.extend(call.mac.parse_body_with(declarations).expect("parse state_bits!"));
        } else {
            items.push(item);
        }
    }
    file.items = items;
    let expanded = out_dir.join("cbindgen").join(relative);
    fs::create_dir_all(expanded.parent().expect("a source directory")).expect("create the cbindgen directory");
    fs::write(&expanded, file.into_token_stream().to_string()).expect("write the header source");
    expanded
}
