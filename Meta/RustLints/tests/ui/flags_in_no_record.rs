/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#![allow(unused, clippy::all)]

use libsnapshot_rust::bits::{FlagsOf, KindOf, LookedAt};
use libsnapshot_rust::field::{SnapshotField, WrittenTypes};
use libsnapshot_rust::state_bits;

state_bits!(struct Saves: MadeAgain, Saved); //~ ERROR no record has the saved flags of 'Saves'
state_bits!(struct Refuses: Quiet); //~ ERROR nothing refuses a page with the quiet flags of 'Refuses'
state_bits!(struct NeedsNeither: MadeAgain, InPart);

state_bits!(struct ByItself: Saved);
state_bits!(struct ByName: Saved, Quiet);
state_bits!(struct InsideOfAnOption: Saved);

const _: () = {
    struct Written(ByItself, FlagsOf<ByName>, Option<InsideOfAnOption>);
    impl WrittenTypes for Written {}
};

state_bits!(struct ByHand: Saved);

fn wire_of_a_record_by_hand() {
    FlagsOf::<ByHand>::wire();
}

state_bits!(struct LookedAtOnly: Quiet);
// To look at a word does not save it.
state_bits!(struct LookedAtButNotSaved: Quiet, Saved); //~ ERROR no record has the saved flags of 'LookedAtButNotSaved'

const _: () = {
    struct Words(LookedAtOnly, LookedAtButNotSaved);
    impl LookedAt for Words {}
};

// Each kind has the flags that all share in its own word.
state_bits!(struct Common: Saved);
state_bits!(struct KindInARecord: Saved);
state_bits!(struct KindInNone: Saved); //~ ERROR no record has the saved flags of 'KindInNone'

impl KindOf<Common> for KindInARecord {}
impl KindOf<Common> for KindInNone {}

const _: () = {
    struct Written(KindInARecord);
    impl WrittenTypes for Written {}
};

// A record of another crate can have it.
state_bits!(pub struct SeenByOthers: Saved);

// What only holds a word writes nothing.
struct Holder {
    flags: Saves,
}
