/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! What a file has of where a style sheet came from, which the URLs in it are relative to.

use ak::Utf16String;
use libsnapshot_rust::{Refusal, Snapshot};
use liburl_rust::{BasicParseOptions, Url, basic_parse};
use libwebcommon_rust::referrer_policy::ReferrerPolicy;

use crate::css::style_sheet::StyleSheetSource;

#[derive(Snapshot)]
pub(crate) struct SavedStyleSheetSource {
    #[snapshot("location")]
    pub(crate) location: Option<String>,
    #[snapshot("base URL")]
    pub(crate) base_url: Option<String>,
    #[snapshot("referrer policy of its response")]
    pub(crate) fetched_referrer_policy: Option<String>,
}

impl SavedStyleSheetSource {
    pub(super) fn of(source: &StyleSheetSource) -> Self {
        let text_of_url = |url: &Url| url.as_str().to_owned();
        Self {
            location: source.location.as_ref().map(text_of_url),
            base_url: source.base_url.as_ref().map(text_of_url),
            fetched_referrer_policy: source.fetched_referrer_policy.map(|policy| policy.keyword().to_owned()),
        }
    }

    pub(super) fn make(&self) -> Result<StyleSheetSource, Refusal> {
        let parse = |url: &Option<String>| match url {
            Some(url) => basic_parse(url, BasicParseOptions::default())
                .map(Some)
                .ok_or_else(|| Refusal::damaged("no style sheet has this URL")),
            None => Ok(None),
        };
        let parse_policy = |keyword: &String| match keyword.as_str() {
            "" => Ok(ReferrerPolicy::EmptyString),
            _ => ReferrerPolicy::from_keyword(Utf16String::from_utf8(keyword).as_units())
                .ok_or_else(|| Refusal::damaged("no response has this referrer policy")),
        };
        Ok(StyleSheetSource {
            location: parse(&self.location)?,
            base_url: parse(&self.base_url)?,
            fetched_referrer_policy: self.fetched_referrer_policy.as_ref().map(parse_policy).transpose()?,
        })
    }
}
