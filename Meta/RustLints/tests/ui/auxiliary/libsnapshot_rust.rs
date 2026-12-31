/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! A stand-in for libsnapshot_rust, with what the lints know by path.

pub mod bits {
    #[derive(Clone, Copy)]
    pub enum Verdict {
        Saved,
        MadeAgain,
        Quiet,
        InPart,
    }

    pub const fn has(verdicts: &[Verdict], verdict: Verdict) -> bool {
        let mut i = 0;
        while i < verdicts.len() {
            if verdicts[i] as u8 == verdict as u8 {
                return true;
            }
            i += 1;
        }
        false
    }

    pub trait Flags: Sized {
        const VERDICTS: &'static [Verdict];
        const HAS_SAVED_FLAGS: bool = has(Self::VERDICTS, Verdict::Saved);
        const HAS_QUIET_FLAGS: bool = has(Self::VERDICTS, Verdict::Quiet);
    }

    pub struct FlagsOf<F: Flags>(core::marker::PhantomData<F>);

    impl<F: Flags> crate::field::SnapshotField for FlagsOf<F> {
        fn wire() {}
    }

    pub trait KindOf<Common> {}

    pub trait LookedAt {}
}

pub mod field {
    pub trait SnapshotField {
        fn wire();
    }

    pub trait WrittenTypes {}
}

#[macro_export]
macro_rules! state_bits {
    ($vis:vis struct $name:ident: $($verdict:ident),*) => {
        $vis struct $name(u8);

        impl $crate::field::SnapshotField for $name {
            fn wire() {
                <$crate::bits::FlagsOf<Self> as $crate::field::SnapshotField>::wire()
            }
        }

        impl $crate::bits::Flags for $name {
            const VERDICTS: &'static [$crate::bits::Verdict] = &[$($crate::bits::Verdict::$verdict),*];
        }
    };
}
