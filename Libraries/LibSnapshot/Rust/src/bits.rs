/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Words of flags. A word is one field with many meanings, so each flag says for itself what a snapshot does with it.

use core::cell::Cell;
use core::marker::PhantomData;

use crate::field::{Answers, FieldAnswer, SnapshotField, StandsFor};
use crate::kind::Refusal;
use crate::loader::Loader;
use crate::wire::{Field, Wire};
use crate::writer::Writer;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// The snapshot has the flag, by its name.
    Saved,
    /// Loading works it out again, for the reason given.
    MadeAgain,
    /// It is not set in a page at rest. One that is set refuses the page, by the name given.
    Quiet,
    /// The file says it in a form of its own, in the record and the field given as "Record: field".
    InPart,
    /// What looks at the object as a whole refuses a page where it is set, with the text given.
    Refused,
    /// A loaded page goes on without it, although script or the user could tell. The text says what is lost.
    Lost,
}

pub struct Bit {
    pub mask: u64,
    pub verdict: Verdict,
    /// The name or the reason that goes with the verdict.
    pub text: &'static str,
    pub absent_before: Option<&'static str>,
}

/// What state_bits! defines. FlagsOf<Self> is the word of such flags in a record.
pub trait Flags: Sized {
    type Word: Copy + Into<u64> + TryFrom<u64>;
    const BITS: &'static [Bit];
    /// Whether the word has to be in a record, for the lint flags_in_no_record.
    #[cfg(ladybird_gc_lints)]
    const HAS_SAVED_FLAGS: bool = has(Self::BITS, Verdict::Saved);
    /// Whether a record or flags_at_rest! has to look at the word, for the same lint.
    #[cfg(ladybird_gc_lints)]
    const HAS_QUIET_FLAGS: bool = has(Self::BITS, Verdict::Quiet);
}

#[cfg(ladybird_gc_lints)]
const fn has(bits: &[Bit], verdict: Verdict) -> bool {
    let mut i = 0;
    while i < bits.len() {
        if bits[i].verdict as u8 == verdict as u8 {
            return true;
        }
        i += 1;
    }
    false
}

/// What a kind of object adds to the flags of a word that several kinds share.
#[cfg(ladybird_gc_lints)]
pub trait KindOf<Common> {}

/// The words that flags_at_rest! looks at.
#[cfg(ladybird_gc_lints)]
pub trait LookedAt {}

/// A word of flags as a record has it: `#[snapshot("flags", with = FlagsOf<DocumentLifecycleFlag>)]`. A struct of flags
/// stands for its word by itself: `with = ScriptFlags`.
pub struct FlagsOf<F: Flags> {
    pub word: F::Word,
    of: PhantomData<F>,
}

impl<F: Flags> FlagsOf<F> {
    pub fn new(word: F::Word) -> Self {
        Self { word, of: PhantomData }
    }

    /// Gives a word the flags that a file has, as they are here, and leaves its other flags alone.
    pub fn put_into(&self, word: &Cell<F::Word>) {
        let saved = saved_bits(F::BITS).fold(0, |saved, bit| saved | bit.mask);
        let merged = word.get().into() & !saved | self.word.into() & saved;
        word.set(F::Word::try_from(merged).unwrap_or_else(|_| unreachable!("both are words of the type")));
    }
}

impl<F: Flags> SnapshotField for FlagsOf<F> {
    const ANSWERS: Answers = &[("flags", FieldAnswer::Flags(F::BITS))];

    fn wire() -> Wire {
        wire_of(F::BITS)
    }

    fn write(&self, writer: &mut Writer<'_>) {
        write_bits::<F>(self.word, writer);
    }

    fn read(loader: &mut Loader<'_>, wire: &Wire) -> Result<Self, Refusal> {
        let word = F::Word::try_from(read_bits(F::BITS, loader, wire)?);
        Ok(Self::new(
            word.unwrap_or_else(|_| unreachable!("the flags are those of the word")),
        ))
    }
}

impl<F: Flags> StandsFor<Cell<F::Word>> for FlagsOf<F> {
    fn of(field: &Cell<F::Word>, _: &Writer<'_>) -> Self {
        Self::new(field.get())
    }

    fn into_field(self, _: &mut Loader<'_>) -> Result<Cell<F::Word>, Refusal> {
        Ok(Cell::new(self.word))
    }
}

const fn same_name(a: &str, b: &str) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut i = 0;
    while i < a.len() {
        if a.as_bytes()[i] != b.as_bytes()[i] {
            return false;
        }
        i += 1;
    }
    true
}

#[doc(hidden)]
pub const fn check(bits: &[Bit]) {
    let mut used = 0;
    let mut i = 0;
    while i < bits.len() {
        let bit = &bits[i];
        assert!(bit.mask.is_power_of_two(), "a flag must be one bit");
        assert!(used & bit.mask == 0, "two flags share a bit");
        used |= bit.mask;
        assert!(!bit.text.is_empty(), "a flag needs a name or a reason");
        if let Some(why) = bit.absent_before {
            assert!(!why.is_empty(), "absent_before needs a reason");
        }
        if matches!(bit.verdict, Verdict::Saved) {
            let mut j = 0;
            while j < i {
                let other = &bits[j];
                if matches!(other.verdict, Verdict::Saved) {
                    assert!(!same_name(bit.text, other.text), "two saved flags share a name");
                }
                j += 1;
            }
        }
        i += 1;
    }
}

pub fn saved_bits(bits: &'static [Bit]) -> impl Iterator<Item = &'static Bit> {
    bits.iter().filter(|bit| matches!(bit.verdict, Verdict::Saved))
}

pub fn wire_of(bits: &'static [Bit]) -> Wire {
    let fields = saved_bits(bits).map(|bit| Field {
        absent_before: bit.absent_before,
        ..Field::new(bit.text, Wire::Boolean)
    });
    Wire::Bits(fields.collect())
}

/// The names that a page is refused by for the flags of the word that are not set at rest.
pub fn names_of_flags_not_at_rest<F: Flags>(word: F::Word) -> impl Iterator<Item = &'static str> {
    let word = word.into();
    let quiet = F::BITS.iter().filter(|bit| matches!(bit.verdict, Verdict::Quiet));
    quiet.filter(move |bit| word & bit.mask != 0).map(|bit| bit.text)
}

/// Makes a function that names what refuses a page for the `quiet` flags of words that are in no record. The words are
/// options, as not every object has each of them.
#[macro_export]
macro_rules! flags_at_rest {
    ($(#[$meta:meta])* $vis:vis fn $name:ident($object:ident: $object_type:ty) {
        $($flags:ty: $word:expr,)*
    }) => {
        $(#[$meta])*
        $vis fn $name($object: $object_type) -> ::std::vec::Vec<&'static str> {
            let mut names = ::std::vec::Vec::new();
            $(if let Some(word) = $word {
                names.extend($crate::bits::names_of_flags_not_at_rest::<$flags>(word));
            })*
            names
        }

        #[cfg(ladybird_gc_lints)]
        const _: () = {
            #[allow(dead_code)]
            struct Words(::core::marker::PhantomData<($($flags,)*)>);
            impl $crate::bits::LookedAt for Words {}
        };
    };
}

pub fn write_bits<F: Flags>(word: F::Word, writer: &mut Writer<'_>) {
    names_of_flags_not_at_rest::<F>(word).for_each(|name| writer.refuse(name));
    let (bits, word) = (F::BITS, word.into());
    let packed = saved_bits(bits).enumerate().fold(0, |packed, (place, bit)| {
        packed | u64::from(word & bit.mask != 0) << place
    });
    writer.write_unsigned(packed);
}

pub fn read_bits(bits: &'static [Bit], loader: &mut Loader<'_>, wire: &Wire) -> Result<u64, Refusal> {
    let saved = wire.fields()?;
    let packed = loader.input.unsigned()?;
    if saved.len() > 64 || saved.len() < 64 && packed >> saved.len() != 0 {
        return Err(Refusal::damaged("it has flags without a name"));
    }
    let mut word = 0;
    for field in saved.iter().enumerate().filter(|(place, _)| packed >> place & 1 != 0) {
        let (place, name) = (field.0, &field.1.name);
        // NB: Mostly the file has the flags as this build has them.
        let in_its_place = saved_bits(bits).nth(place).filter(|bit| bit.text == name);
        let bit = in_its_place.or_else(|| saved_bits(bits).find(|bit| bit.text == name));
        word |= bit
            .ok_or_else(|| Refusal::new(format!("this build does not have the flag \"{name}\"")))?
            .mask;
    }
    Ok(word)
}

/// Declares constants by bit position, or enum variants by discriminant.
/// When several kinds of object share a word, each following struct adds its own bits to the first struct's set. The
/// sets are checked separately, so a bit can have a different meaning on a different kind of object.
///
/// Each flag says what a page snapshot does with it:
/// - `saved "name"`: the word is in a record, which has the flag by its name.
/// - `quiet "Name of the refusal"`: the flag is not set in a page at rest. The record of the word refuses a page where it
///   is, or `flags_at_rest!` does.
/// - `made_again "why"`: loading works it out again.
/// - `in_part "Record: field"`: the file has it in a form of its own, in this field.
/// - `refused "text"`: something else refuses a page where the flag is set, with this text.
/// - `lost "what"`: a loaded page goes on without it, which script or the user could tell.
///
/// The lint flags_in_no_record finds the words of `saved` and `quiet` flags that nothing looks at, and
/// Meta/Linters/check_state_bits.py the fields and texts that are not there.
///
/// With `absent_before "why"`, files of builds without the flag are read as if it was not set.
///
/// ```compile_fail,E0080
/// libsnapshot_rust::state_bits! {
///     struct Flags: u8 {
///         A = 0, saved "first";
///         B = 0, quiet "Busy";
///     }
/// }
/// ```
///
/// ```compile_fail,E0080
/// libsnapshot_rust::state_bits! {
///     struct Flags: u8 {
///         A = 0, saved "same";
///         B = 1, saved "same";
///     }
/// }
/// ```
///
/// ```compile_fail,E0080
/// libsnapshot_rust::state_bits! {
///     struct Common: u16 {
///         A = 6, made_again "from attributes";
///     }
///     struct Input {
///         B = 6, quiet "OpenPicker";
///     }
/// }
/// ```
///
/// ```compile_fail,E0428
/// libsnapshot_rust::state_bits! {
///     struct Flags: u8 {
///         A = 0, saved "first";
///         A = 1, saved "second";
///     }
/// }
/// ```
///
/// ```compile_fail
/// libsnapshot_rust::state_bits! {
///     struct Flags: u8 {
///         A = 0;
///     }
/// }
/// ```
#[macro_export]
macro_rules! state_bits {
    ($(#[$meta:meta])* $vis:vis struct $name:ident: $word:ident $flags:tt
        $($kind_vis:vis struct $kind:ident $extra:tt)*) => {
        $crate::state_bits!(@struct $(#[$meta])* $vis struct $name: $word {} $flags);
        $(
            $crate::state_bits!(@struct $kind_vis struct $kind: $word $flags $extra);
            #[cfg(ladybird_gc_lints)]
            impl $crate::bits::KindOf<$name> for $kind {}
        )*
    };
    (@struct $(#[$meta:meta])* $vis:vis struct $name:ident: $word:ident { $($common:tt)* } { $($flags:tt)* }) => {
        $(#[$meta])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        $vis struct $name(pub $word);
        $crate::state_bits!(@constants $word { $($flags)* });

        impl $crate::SnapshotField for $name {
            fn wire() -> $crate::Wire {
                $crate::bits::FlagsOf::<Self>::wire()
            }

            fn write(&self, writer: &mut $crate::Writer<'_>) {
                $crate::bits::FlagsOf::<Self>::new(self.0).write(writer);
            }

            fn read(loader: &mut $crate::Loader<'_>, wire: &$crate::Wire) -> Result<Self, $crate::Refusal> {
                Ok(Self($crate::bits::FlagsOf::<Self>::read(loader, wire)?.word))
            }
        }

        #[allow(dead_code)]
        impl $name {
            /// See FlagsOf::put_into().
            pub fn put_into(self, word: &::core::cell::Cell<$word>) {
                $crate::bits::FlagsOf::<Self>::new(self.0).put_into(word);
            }
        }

        impl $crate::StandsFor<::core::cell::Cell<$word>> for $name {
            fn of(field: &::core::cell::Cell<$word>, _: &$crate::Writer<'_>) -> Self {
                Self(field.get())
            }

            fn into_field(self, _: &mut $crate::Loader<'_>) -> Result<::core::cell::Cell<$word>, $crate::Refusal> {
                Ok(::core::cell::Cell::new(self.0))
            }
        }

        $crate::state_bits!(@word $name: $word { $($common)* $($flags)* });
    };
    (impl $name:ident: $word:ident { $($flags:tt)* }) => {
        impl $name {
            $crate::state_bits!(@constants $word { $($flags)* });
        }
        $crate::state_bits!(@word $name: $word { $($flags)* });
    };
    ($(#[$meta:meta])* $vis:vis enum $name:ident: $word:ident {
        $($(#[$attr:meta])* $variant:ident = $mask:expr, $verdict:ident $text:literal $(, absent_before $why:literal)?;)*
    }) => {
        $(#[$meta])*
        $vis enum $name {
            $($(#[$attr])* $variant = $mask,)*
        }
        $crate::state_bits!(@methods $name: $word {
            $($mask, $verdict $text $(, absent_before $why)?;)*
        });
    };
    (@constants $word:ident {
        $($(#[$attr:meta])* $vis:vis $flag:ident = $place:literal,
            $verdict:ident $text:literal $(, absent_before $why:literal)?;)*
    }) => {
        $($(#[$attr])* $vis const $flag: $word = 1 << $place;)*
    };
    (@word $name:ident: $word:ident {
        $($(#[$attr:meta])* $vis:vis $flag:ident = $place:literal,
            $verdict:ident $text:literal $(, absent_before $why:literal)?;)*
    }) => {
        $crate::state_bits!(@methods $name: $word {
            $(1 << $place, $verdict $text $(, absent_before $why)?;)*
        });
    };
    (@methods $name:ident: $word:ident {
        $($mask:expr, $verdict:ident $text:literal $(, absent_before $why:literal)?;)*
    }) => {
        const _: () = $crate::bits::check(<$name as $crate::bits::Flags>::BITS);

        impl $crate::bits::Flags for $name {
            type Word = $word;

            const BITS: &'static [$crate::bits::Bit] = &[$($crate::bits::Bit {
                mask: { let mask: $word = $mask; mask as u64 },
                verdict: $crate::state_bits!(@verdict $verdict),
                text: $text,
                absent_before: $crate::state_bits!(@why $($why)?),
            }),*];
        }
    };
    (@verdict saved) => { $crate::bits::Verdict::Saved };
    (@verdict made_again) => { $crate::bits::Verdict::MadeAgain };
    (@verdict quiet) => { $crate::bits::Verdict::Quiet };
    (@verdict in_part) => { $crate::bits::Verdict::InPart };
    (@verdict refused) => { $crate::bits::Verdict::Refused };
    (@verdict lost) => { $crate::bits::Verdict::Lost };
    (@why) => { ::core::option::Option::None };
    (@why $why:literal) => { ::core::option::Option::Some($why) };
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SnapshotInParts;

    state_bits! {
        pub struct Common: u16 {
            pub SHARED = 15, saved "shared", absent_before "formerly always false";
            pub(super) DERIVED = 7, made_again "from the tree";
        }
        pub struct First {
            BUSY = 3, quiet "Busy", absent_before "no such operation";
        }
        pub struct Second {
            EXTRA = 3, saved "extra";
        }
    }

    state_bits! {
        #[repr(u8)]
        enum Other: u8 {
            Extra = 1 << 6, saved "extra";
            Shared = 1, saved "shared";
            Cache = 2, made_again "first layout", absent_before "no cache";
        }
    }

    struct Door {
        flags: Option<Cell<u8>>,
    }

    flags_at_rest! {
        fn what_is_under_way(door: &Door) {
            First: Some(SHARED | BUSY),
            DoorFlags: door.flags.as_ref().map(Cell::get),
        }
    }

    state_bits! {
        struct DoorFlags: u8 {
            IS_OPEN = 0, in_part "House: open doors";
            IS_MOVING = 1, quiet "StepRuns Door";
            IS_LOCKED = 2, refused "a door that is locked";
            HAS_BEEN_OPEN = 3, lost "whether the door was open before";
        }
    }

    struct NoCells;

    impl crate::writer::Cells for NoCells {
        fn rule_of(&self, _: crate::AnyCell) -> crate::Rule {
            unreachable!("flags refer to no cells")
        }

        fn vm(&self) -> *const core::ffi::c_void {
            core::ptr::null()
        }
    }

    /// The word that `To` reads from what `From` wrote, or the refusal of the writer.
    fn sent<From: Flags, To: Flags>(word: From::Word) -> Result<u64, Refusal> {
        let mut writer = Writer::new(&crate::tests::NothingIsCollected, &NoCells, &[]);
        let bytes = writer
            .write_apart(|writer| FlagsOf::<From>::new(word).write(writer))
            .bytes;
        let mut file = crate::stream::ByteWriter::default();
        if let Err(refusals) = writer.write_sections(&mut file) {
            return Err(refusals[0].clone());
        }
        file.unsigned(0);
        let input = crate::stream::ByteReader::new(&file.bytes);
        let mut loader = Loader::from_input(
            &crate::tests::NothingIsCollected,
            core::ptr::null(),
            input,
            &|_| None,
            &[],
        )
        .unwrap();
        loader.input = crate::stream::ByteReader::new(&bytes);
        FlagsOf::<To>::read(&mut loader, &FlagsOf::<From>::wire()).map(|flags| flags.word.into())
    }

    #[test]
    fn names_survive_renumbering() {
        let word = u64::from(Other::Extra as u8 | Other::Shared as u8);
        assert_eq!(sent::<Second, Other>(SHARED | DERIVED | EXTRA), Ok(word));
        assert_eq!(sent::<Other, Second>(u8::MAX), Ok(u64::from(SHARED | EXTRA)));
        assert_eq!(sent::<Other, Second>(Other::Cache as u8), Ok(0));
        assert_eq!(Common::BITS[0].absent_before, Some("formerly always false"));
        assert_eq!(First::BITS[2].absent_before, Some("no such operation"));
        assert_eq!(Other::BITS[2].absent_before, Some("no cache"));
    }

    #[test]
    fn names_what_is_under_way() {
        let door = |flags| Door { flags };
        assert_eq!(what_is_under_way(&door(None)), ["Busy"]);
        assert_eq!(
            what_is_under_way(&door(Some(Cell::new(IS_OPEN | IS_LOCKED | HAS_BEEN_OPEN)))),
            ["Busy"]
        );
        assert_eq!(
            what_is_under_way(&door(Some(Cell::new(IS_MOVING)))),
            ["Busy", "StepRuns Door"]
        );
        assert_eq!(sent::<DoorFlags, DoorFlags>(IS_OPEN | IS_LOCKED | HAS_BEEN_OPEN), Ok(0));
    }

    #[derive(SnapshotInParts)]
    struct Bell {
        #[snapshot(quiet = "Ringing")]
        rings_left: Cell<u32>,
    }

    #[derive(SnapshotInParts)]
    struct Cottage {
        #[snapshot(flags = DoorFlags)]
        door: Cell<u8>,
        #[snapshot(in_parts)]
        bell: Bell,
        #[snapshot(made_again = "the sun does")]
        #[allow(dead_code)]
        warmth: Cell<u32>,
        #[snapshot(unanswered = "who are they")]
        guests: Vec<u32>,
    }

    #[test]
    fn types_in_parts_name_what_is_not_at_rest() {
        let house = Cottage {
            door: Cell::new(IS_OPEN),
            bell: Bell {
                rings_left: Cell::new(0),
            },
            warmth: Cell::new(20),
            guests: Vec::new(),
        };
        let mut names = Vec::new();
        house.name_what_is_not_at_rest(&mut names);
        assert_eq!(names, [""; 0]);

        house.door.set(IS_OPEN | IS_MOVING);
        house.bell.rings_left.set(2);
        let house = Cottage {
            guests: vec![1],
            ..house
        };
        house.name_what_is_not_at_rest(&mut names);
        assert_eq!(names, ["StepRuns Door", "Ringing", "unanswered: who are they"]);
    }

    #[test]
    fn checks_the_kind_of_the_word() {
        assert_eq!(sent::<First, First>(SHARED | BUSY).unwrap_err().what, "Busy");
        assert_eq!(sent::<Second, Second>(SHARED | EXTRA), Ok(u64::from(SHARED | EXTRA)));
        assert_eq!(sent::<First, First>(SHARED | DERIVED), Ok(u64::from(SHARED)));
        let refusal = sent::<Second, First>(SHARED | EXTRA).unwrap_err();
        assert_eq!(refusal.what, "this build does not have the flag \"extra\"");
    }
}
