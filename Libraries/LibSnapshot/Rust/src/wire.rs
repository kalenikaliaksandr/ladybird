/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! What the records of a kind hold, and how a build reads the records of another: a difference that nobody gave a reason
//! for refuses the page.

use core::fmt::{self, Display, Formatter};

use crate::kind::{Kind, Refusal};
use crate::stream::{ByteReader, ByteWriter};

/// What a field holds, in terms that outlive the Rust type: a list is a list in a Vec, a VecDeque or a SmallVec.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Wire {
    Boolean,
    Unsigned,
    Signed,
    Double,
    Text,
    Bytes,
    /// An ECMAScript language value.
    Value,
    /// An own property may also hold a hole or an accessor.
    PropertyValue,
    /// The interpreter may keep internal cells in a register.
    Register,
    /// A cell of any kind. Reading it asks whether the field has room for that one.
    Reference,
    /// A cell that the field does not keep alive.
    WeakReference,
    PropertyKey,
    /// [[Prototype]], [[Extensible]], and the own properties of an object.
    Object,
    /// Flags, each of which goes by its name.
    Bits(Vec<Field>),
    Optional(Box<Wire>),
    List(Box<Wire>),
    Record(Vec<Field>),
    /// One of some choices, each of which goes by its name.
    Choice(Vec<Field>),
}

/// A field of a record, a flag, or a choice.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Field {
    pub name: String,
    pub wire: Wire,
    /// Why a file without the field is right about what it starts out with. The file does not say this.
    pub absent_before: Option<&'static str>,
}

impl Field {
    pub fn new(name: impl Into<String>, wire: Wire) -> Self {
        Self {
            name: name.into(),
            wire,
            absent_before: None,
        }
    }

    #[must_use]
    pub fn absent_before(mut self, why: &'static str) -> Self {
        self.absent_before = Some(why);
        self
    }
}

const WORDS: [&str; 11] = [
    "boolean",
    "unsigned",
    "signed",
    "double",
    "text",
    "bytes",
    "value",
    "reference",
    "weak reference",
    "property key",
    "object",
];
const DEEPEST_WIRE: u32 = 16;

impl Wire {
    pub fn optional(wire: Self) -> Self {
        Self::Optional(Box::new(wire))
    }
    pub fn list(wire: Self) -> Self {
        Self::List(Box::new(wire))
    }
    pub fn choice(&self, index: u32) -> Result<(&str, &[Field]), Refusal> {
        let choice = self
            .fields()?
            .get(index as usize)
            .ok_or_else(|| Refusal::damaged("a choice is out of bounds"))?;
        Ok((&choice.name, choice.wire.fields()?))
    }

    fn simple(number: u8) -> Option<Self> {
        Some(match number {
            0 => Self::Boolean,
            1 => Self::Unsigned,
            2 => Self::Signed,
            3 => Self::Double,
            4 => Self::Text,
            5 => Self::Bytes,
            6 => Self::Value,
            7 => Self::Reference,
            8 => Self::WeakReference,
            9 => Self::PropertyKey,
            10 => Self::Object,
            16 => Self::PropertyValue,
            17 => Self::Register,
            _ => return None,
        })
    }

    fn number(&self) -> u8 {
        match self {
            Self::PropertyValue => 16,
            Self::Register => 17,
            Self::Bits(_) => 11,
            Self::Optional(_) => 12,
            Self::List(_) => 13,
            Self::Record(_) => 14,
            Self::Choice(_) => 15,
            simple => (0..WORDS.len() as u8)
                .find(|&number| Self::simple(number).as_ref() == Some(simple))
                .expect("the others are simple"),
        }
    }

    pub fn write(&self, output: &mut ByteWriter) {
        output.byte(self.number());
        match self {
            Self::Optional(of) | Self::List(of) => of.write(output),
            Self::Bits(fields) | Self::Record(fields) | Self::Choice(fields) => write_fields(fields, output),
            _ => {}
        }
    }

    fn read(input: &mut ByteReader<'_>, depth: u32) -> Result<Self, Refusal> {
        if depth > DEEPEST_WIRE {
            return Err(Refusal::damaged("a type nests too deeply"));
        }
        Ok(match input.byte()? {
            11 => Self::Bits(read_fields(input, depth + 1)?),
            12 => Self::Optional(Box::new(Self::read(input, depth + 1)?)),
            13 => Self::List(Box::new(Self::read(input, depth + 1)?)),
            14 => Self::Record(read_fields(input, depth + 1)?),
            15 => Self::Choice(read_fields(input, depth + 1)?),
            number => Self::simple(number).ok_or_else(|| Refusal::damaged("a type is unknown"))?,
        })
    }

    pub fn element(&self) -> Result<&Self, Refusal> {
        match self {
            Self::Optional(of) | Self::List(of) => Ok(of),
            _ => Err(Refusal::damaged("a field is neither optional nor a list")),
        }
    }

    pub fn fields(&self) -> Result<&[Field], Refusal> {
        match self {
            Self::Record(fields) | Self::Choice(fields) | Self::Bits(fields) => Ok(fields),
            _ => Err(Refusal::damaged("a field has no parts")),
        }
    }
}

pub fn write_fields(fields: &[Field], output: &mut ByteWriter) {
    output.unsigned(fields.len() as u64);
    for field in fields {
        output.name(&field.name);
        field.wire.write(output);
    }
}

pub fn read_fields(input: &mut ByteReader<'_>, depth: u32) -> Result<Vec<Field>, Refusal> {
    let mut names = std::collections::HashSet::new();
    let mut fields: Vec<Field> = Vec::new();
    for _ in 0..input.count()? {
        let name = input.name()?;
        if !names.insert(name) {
            return Err(Refusal::damaged("two fields have one name"));
        }
        fields.push(Field::new(name, Wire::read(input, depth)?));
    }
    Ok(fields)
}

/// How this build reads the records of a kind of the file.
#[derive(Clone, Debug, Default)]
pub struct Plan {
    /// The fields in the order the file has them, with which one of this build's each is, unless it is retired.
    pub fields: Vec<(Option<usize>, Wire)>,
    /// The fields of this build that start out as in a new object, for the reason they give.
    pub absent: Vec<usize>,
}

/// How this build reads the records of `kind` in a file, or every difference that has no reason.
pub fn plan_for(kind: &Kind, meaning: u32, saved: &[Field]) -> Result<Plan, Vec<Refusal>> {
    let mut refusals = Vec::new();
    let mut refuse = |path: &str, what: String| {
        if refusals.len() < crate::writer::MOST_REFUSALS {
            refusals.push(Refusal::at(what, path));
        }
    };
    if meaning != kind.meaning {
        refuse(
            kind.name,
            format!("the fields mean something else: {meaning} became {}", kind.meaning),
        );
    }
    let own = kind.fields();
    if kind.parts.iter().map(|p| p.count).sum::<usize>() != own.len() {
        refuse(kind.name, "this build has an inconsistent count of fields".into());
    }
    for field in &own {
        let path = format!("{}, {}", kind.name, field.name);
        match saved.iter().find(|saved| saved.name == field.name) {
            Some(saved) => compare(&path, &saved.wire, &field.wire, &mut refuse),
            None if field.absent_before.is_some_and(|why| !why.trim().is_empty()) => {}
            None => refuse(&path, "the file does not have it".into()),
        }
    }
    let mut fields = Vec::new();
    for field in saved {
        let place = own.iter().position(|own| own.name == field.name);
        if place.is_none()
            && !kind
                .retired
                .iter()
                .any(|(name, why)| *name == field.name && !why.trim().is_empty())
        {
            refuse(
                &format!("{}, {}", kind.name, field.name),
                "this build does not have it".into(),
            );
        }
        fields.push((place, field.wire.clone()));
    }
    if !refusals.is_empty() {
        return Err(refusals);
    }
    let absent = (0..own.len()).filter(|&index| !fields.iter().any(|(place, _)| *place == Some(index)));
    Ok(Plan {
        absent: absent.collect(),
        fields,
    })
}

fn compare(path: &str, saved: &Wire, own: &Wire, refuse: &mut impl FnMut(&str, String)) {
    match (saved, own) {
        (Wire::Optional(saved), Wire::Optional(own)) | (Wire::List(saved), Wire::List(own)) => {
            compare(path, saved, own, refuse);
        }
        // Each value names the choice that it is, so one that only one of the builds has matters where a record has it.
        (Wire::Choice(saved), Wire::Choice(own)) => {
            for field in own {
                if let Some(saved) = saved.iter().find(|saved| saved.name == field.name) {
                    compare(&format!("{path}, {}", field.name), &saved.wire, &field.wire, refuse);
                }
            }
        }
        (Wire::Bits(saved), Wire::Bits(own)) => {
            for bit in saved {
                if !own.iter().any(|known| known.name == bit.name) {
                    refuse(
                        &format!("{path}, {}", bit.name),
                        "this build does not have the flag".into(),
                    );
                } else if bit.wire != Wire::Boolean {
                    refuse(&format!("{path}, {}", bit.name), "a flag is not boolean".into());
                }
            }
            for bit in own {
                if bit.absent_before.is_none() && !saved.iter().any(|saved| saved.name == bit.name) {
                    refuse(&format!("{path}, {}", bit.name), "the file does not have it".into());
                }
            }
        }
        (Wire::Record(saved_fields), Wire::Record(own_fields)) => {
            let names = |fields: &[Field]| fields.iter().map(|field| field.name.clone()).collect::<Vec<_>>();
            if names(saved_fields) != names(own_fields) {
                return refuse(path, format!("{saved} became {own}"));
            }
            for (saved, own) in saved_fields.iter().zip(own_fields) {
                compare(&format!("{path}, {}", own.name), &saved.wire, &own.wire, refuse);
            }
        }
        _ if saved == own => {}
        _ => refuse(path, format!("{saved} became {own}")),
    }
}

impl Display for Wire {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        let (separator, fields) = match self {
            Self::PropertyValue => return formatter.write_str("property value"),
            Self::Register => return formatter.write_str("register"),
            Self::Optional(of) => return write!(formatter, "optional {of}"),
            Self::List(of) => return write!(formatter, "list of {of}"),
            Self::Bits(fields) => (" + ", fields),
            Self::Record(fields) => (", ", fields),
            Self::Choice(fields) => (" | ", fields),
            simple => return formatter.write_str(WORDS[usize::from(simple.number())]),
        };
        formatter.write_str("(")?;
        for (index, field) in fields.iter().enumerate() {
            let before = if index == 0 { "" } else { separator };
            let is_bare = matches!(self, Self::Bits(_))
                || matches!((self, &field.wire), (Self::Choice(_), Self::Record(inner)) if inner.is_empty());
            if is_bare {
                write!(formatter, "{before}{}", field.name)?;
            } else {
                write!(formatter, "{before}{}: {}", field.name, field.wire)?;
            }
        }
        formatter.write_str(")")
    }
}
