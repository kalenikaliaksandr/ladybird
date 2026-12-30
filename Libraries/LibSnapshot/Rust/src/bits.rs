/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! A word is one field with many meanings. Only the names of the saved flags go into a snapshot.

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Saved,
    MadeAgain,
    Quiet,
}

pub struct Bit {
    pub mask: u64,
    pub verdict: Verdict,
    /// The name in the file, the reason for rebuilding, or the name of the refusal.
    pub text: &'static str,
    pub absent_before: Option<&'static str>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum UnknownBit<'a> {
    Unknown(&'a str),
    Repeated(&'a str),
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

pub fn write_bits(bits: &[Bit], word: u64) -> Vec<&'static str> {
    bits.iter()
        .filter(|bit| bit.verdict == Verdict::Saved && word & bit.mask != 0)
        .map(|bit| bit.text)
        .collect()
}

pub fn read_bits<'a>(bits: &[Bit], names: &[&'a str]) -> Result<u64, UnknownBit<'a>> {
    let mut word = 0;
    for &name in names {
        let bit = bits
            .iter()
            .find(|bit| bit.verdict == Verdict::Saved && bit.text == name)
            .ok_or(UnknownBit::Unknown(name))?;
        if word & bit.mask != 0 {
            return Err(UnknownBit::Repeated(name));
        }
        word |= bit.mask;
    }
    Ok(word)
}

pub fn quiet_bits(bits: &[Bit], word: u64) -> Option<&'static str> {
    bits.iter()
        .find(|bit| bit.verdict == Verdict::Quiet && word & bit.mask != 0)
        .map(|bit| bit.text)
}

/// Declares constants by bit position, or enum variants by discriminant.
/// Check `quiet_bits` before writing. When several kinds of object share a word, each
/// following struct adds its own bits to the first struct's set. The sets are checked
/// separately so a bit can have a different meaning on a different kind of object.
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
        $($crate::state_bits!(@struct $kind_vis struct $kind: $word $flags $extra);)*
    };
    (@struct $(#[$meta:meta])* $vis:vis struct $name:ident: $word:ident { $($common:tt)* } { $($flags:tt)* }) => {
        $(#[$meta])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        $vis struct $name(pub $word);
        $crate::state_bits!(@constants $word { $($flags)* });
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
        const _: () = $crate::bits::check($name::BITS);

        #[allow(dead_code, reason = "each word exposes its snapshot operations before it has an encoder")]
        impl $name {
            pub const BITS: &'static [$crate::bits::Bit] = &[$($crate::bits::Bit {
                mask: { let mask: $word = $mask; mask as u64 },
                verdict: $crate::state_bits!(@verdict $verdict),
                text: $text,
                absent_before: $crate::state_bits!(@why $($why)?),
            }),*];

            pub fn write_bits(word: $word) -> ::std::vec::Vec<&'static str> {
                $crate::bits::write_bits(Self::BITS, u64::from(word))
            }

            pub fn read_bits<'a>(names: &[&'a str]) -> ::core::result::Result<$word, $crate::bits::UnknownBit<'a>> {
                $crate::bits::read_bits(Self::BITS, names).map(|word| word as $word)
            }

            pub fn quiet_bits(word: $word) -> ::core::option::Option<&'static str> {
                $crate::bits::quiet_bits(Self::BITS, u64::from(word))
            }
        }
    };
    (@verdict saved) => { $crate::bits::Verdict::Saved };
    (@verdict made_again) => { $crate::bits::Verdict::MadeAgain };
    (@verdict quiet) => { $crate::bits::Verdict::Quiet };
    (@why) => { ::core::option::Option::None };
    (@why $why:literal) => { ::core::option::Option::Some($why) };
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn names_survive_renumbering() {
        let names = Second::write_bits(SHARED | DERIVED | EXTRA);
        assert_eq!(names, ["shared", "extra"]);
        assert_eq!(Other::read_bits(&names), Ok(Other::Extra as u8 | Other::Shared as u8));
        assert_eq!(Second::read_bits(&Other::write_bits(u8::MAX)), Ok(SHARED | EXTRA));
        assert_eq!(Other::write_bits(Other::Cache as u8), Vec::<&str>::new());
        assert_eq!(Second::read_bits(&[]), Ok(0));
        assert_eq!(Common::BITS[0].absent_before, Some("formerly always false"));
        assert_eq!(First::BITS[2].absent_before, Some("no such operation"));
        assert_eq!(Other::BITS[2].absent_before, Some("no cache"));
    }

    #[test]
    fn checks_the_kind_of_the_word() {
        assert_eq!(First::quiet_bits(SHARED | BUSY), Some("Busy"));
        assert_eq!(Second::quiet_bits(SHARED | EXTRA), None);
        assert_eq!(First::write_bits(SHARED | DERIVED), ["shared"]);
        for name in ["extra", "Busy", "from the tree", "", "SHARED"] {
            assert_eq!(First::read_bits(&["shared", name]), Err(UnknownBit::Unknown(name)));
        }
        assert_eq!(
            Second::read_bits(&["extra", "shared", "extra"]),
            Err(UnknownBit::Repeated("extra"))
        );
    }
}
