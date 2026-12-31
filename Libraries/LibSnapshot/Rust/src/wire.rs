/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! What the records of a kind hold, and how a build reads the records of another: a difference that nobody gave a reason
//! for refuses the page.

use core::fmt::{self, Display, Formatter};

use crate::kind::{Kind, Refusal};
use crate::numbers::read_reference;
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
    /// What this build says of a record that it reads by the names of the fields, as the derive does. In a file it is a
    /// record like any other, and one that the file has with other fields can be read, if there is a reason for each.
    RecordByName(Vec<Field>),
    // The rest are never in a file. They are what a plan has in the place of what the file says.
    /// A record that has other fields than this build's, or the same in another order, for `fields_by_place()`.
    OtherRecord(Vec<(Option<usize>, Wire)>),
    /// What this build does not read, why, and what the file says of it: one of the choices, or what an optional field or a
    /// list holds. A page that has none of it is none the worse, see Loader::refuse_unreadable().
    Unreadable(String, Box<Wire>),
}

/// A field of a record, a flag, or a choice.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Field {
    pub name: String,
    pub wire: Wire,
    /// Why a file without the field is right about what it starts out with. The file does not say this.
    pub absent_before: Option<&'static str>,
    /// Why nothing is lost without the field, which only files of older builds have. This build's have none.
    pub retired: Option<&'static str>,
}

impl Field {
    pub fn new(name: impl Into<String>, wire: Wire) -> Self {
        Self {
            name: name.into(),
            wire,
            absent_before: None,
            retired: None,
        }
    }

    /// A field that files of older builds may still have.
    pub fn retired(name: impl Into<String>, why: &'static str) -> Self {
        Self {
            retired: Some(why),
            ..Self::new(name, Wire::NOTHING)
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
    /// The type of what takes no room, such as the head of a kind that has none.
    pub const NOTHING: Self = Self::Record(Vec::new());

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
            Self::Record(_) | Self::RecordByName(_) => 14,
            Self::Choice(_) => 15,
            Self::OtherRecord(_) | Self::Unreadable(..) => unreachable!("no build has such a field"),
            simple => (0..WORDS.len() as u8)
                .find(|&number| Self::simple(number).as_ref() == Some(simple))
                .expect("the others are simple"),
        }
    }

    pub fn write(&self, output: &mut ByteWriter) {
        output.byte(self.number());
        match self {
            Self::Optional(of) | Self::List(of) => of.write(output),
            Self::Bits(fields) | Self::Record(fields) | Self::RecordByName(fields) | Self::Choice(fields) => {
                write_fields(fields, output);
            }
            _ => {}
        }
    }

    pub fn read(input: &mut ByteReader<'_>, depth: u32) -> Result<Self, Refusal> {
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
            Self::Unreadable(why, _) => Err(Refusal::new(why.clone())),
            // NB: Its reader has to be given what plan_for() made of what the file says.
            Self::RecordByName(_) | Self::OtherRecord(_) => {
                Err(Refusal::new("this build does not read a record with other fields here"))
            }
            _ => Err(Refusal::damaged("a field has no parts")),
        }
    }

    /// The fields of a record that is not as this build writes it, in the order the file has them, with which one of this
    /// build's each is.
    pub fn fields_by_place(&self) -> Option<&[(Option<usize>, Self)]> {
        match self {
            Self::OtherRecord(fields) => Some(fields),
            _ => None,
        }
    }

    pub fn has_unreadable(&self) -> bool {
        match self {
            Self::Unreadable(..) => true,
            Self::Optional(of) | Self::List(of) => of.has_unreadable(),
            Self::Record(fields) | Self::Choice(fields) => fields.iter().any(|field| field.wire.has_unreadable()),
            Self::OtherRecord(fields) => fields.iter().any(|(_, wire)| wire.has_unreadable()),
            _ => false,
        }
    }

    pub fn is_nothing(&self) -> bool {
        matches!(self, Self::Record(fields) | Self::RecordByName(fields) if fields.is_empty())
    }
}

/// The fields that files of this build have.
fn written(fields: &[Field]) -> impl Iterator<Item = &Field> {
    fields.iter().filter(|field| field.retired.is_none())
}

pub fn write_fields(fields: &[Field], output: &mut ByteWriter) {
    output.unsigned(written(fields).count() as u64);
    for field in written(fields) {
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

/// What skip() leaves to whoever asks for it.
pub struct Skip<'s, 'a> {
    /// Goes past what has a type that the crate of the language defines.
    pub language_type: &'s mut dyn FnMut(&mut ByteReader<'a>, &Wire) -> Result<(), Refusal>,
    /// Hears why this build does not read something that is there.
    pub unreadable: &'s mut dyn FnMut(&str),
}

/// Goes past what has the type.
pub fn skip<'a>(input: &mut ByteReader<'a>, wire: &Wire, with: &mut Skip<'_, 'a>) -> Result<(), Refusal> {
    match wire {
        Wire::Boolean => match input.byte()? {
            0 | 1 => Ok(()),
            _ => Err(Refusal::damaged("a flag is neither true nor false")),
        },
        Wire::Unsigned | Wire::Signed | Wire::WeakReference => input.unsigned().map(drop),
        Wire::Bits(flags) => {
            let packed = input.unsigned()?;
            if flags.len() > 64 || flags.len() < 64 && packed >> flags.len() != 0 {
                return Err(Refusal::damaged("it has flags without a name"));
            }
            Ok(())
        }
        Wire::Double => input.double().map(drop),
        Wire::Text => input.text_units().map(drop),
        Wire::Bytes => input.length_and_bytes().map(drop),
        Wire::Reference => read_reference(input).map(drop),
        Wire::Value | Wire::PropertyValue | Wire::Register | Wire::PropertyKey | Wire::Object => {
            (with.language_type)(input, wire)
        }
        Wire::Optional(of) => match input.byte()? {
            0 => Ok(()),
            1 => skip(input, of, with),
            _ => Err(Refusal::damaged("a flag is neither true nor false")),
        },
        Wire::List(of) => (0..input.count()?).try_for_each(|_| skip(input, of, with)),
        Wire::Record(fields) | Wire::RecordByName(fields) => {
            written(fields).try_for_each(|field| skip(input, &field.wire, with))
        }
        Wire::OtherRecord(fields) => fields.iter().try_for_each(|(_, wire)| skip(input, wire, with)),
        Wire::Choice(choices) => {
            let index = input.index()?;
            let choice = choices
                .get(index as usize)
                .ok_or_else(|| Refusal::damaged("a choice is out of bounds"))?;
            skip(input, &choice.wire, with)
        }
        Wire::Unreadable(why, wire) => {
            (with.unreadable)(why);
            skip(input, wire, with)
        }
    }
}

/// A list of the file that is about no cell of its own, such as the texts of the sources: the type of its entries is
/// compared as those of the fields are.
pub struct Table<'a> {
    pub name: &'a str,
    /// The type of the entries.
    pub wire: Wire,
    pub count: usize,
    pub entries: ByteReader<'a>,
}

pub fn write_table(file: &mut ByteWriter, name: &str, wire: &Wire, count: usize, entries: &[u8]) {
    file.name(name);
    wire.write(file);
    file.unsigned(count as u64);
    file.length_and_bytes(entries);
}

impl<'a> Table<'a> {
    pub fn read(input: &mut ByteReader<'a>) -> Result<Self, Refusal> {
        Ok(Self {
            name: input.name()?,
            wire: Wire::read(input, 0)?,
            count: input.count()?,
            entries: ByteReader::new(input.length_and_bytes()?),
        })
    }
}

/// How this build reads the records of a kind of the file.
#[derive(Clone, Debug)]
pub struct Plan {
    /// How it reads what the cells are made from.
    pub head: Wire,
    /// The fields in the order the file has them, with which one of this build's each is, unless it is retired.
    pub fields: Vec<(Option<usize>, Wire)>,
    /// The fields of this build that start out as in a new object, for the reason they give.
    pub absent: Vec<usize>,
}

/// How this build reads the records of `kind` in a file, or every difference that has no reason.
pub fn plan_for(kind: &Kind, meaning: u32, head: &Wire, saved: &[Field]) -> Result<Plan, Vec<Refusal>> {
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
    let head = compare(&format!("{}, head", kind.name), head, &(kind.head)(), &mut refuse);
    let mut own = kind.fields();
    if kind.parts.iter().map(|p| p.count).sum::<usize>() != own.len() {
        refuse(kind.name, "this build has an inconsistent count of fields".into());
    }
    let count = own.len();
    own.extend(kind.retired.iter().map(|(name, why)| Field::retired(*name, why)));
    let fields = compare_fields(kind.name, saved, &own, &mut refuse);
    if !refusals.is_empty() {
        return Err(refusals);
    }
    let absent = (0..count).filter(|&index| !fields.iter().any(|(place, _)| *place == Some(index)));
    Ok(Plan {
        head,
        absent: absent.collect(),
        fields,
    })
}

/// How this build, which has a table or the like as `own`, reads one that the file has as `saved`.
pub fn plan_for_wire(name: &str, saved: &Wire, own: &Wire) -> Result<Wire, Vec<Refusal>> {
    let mut refusals = Vec::new();
    let plan = compare(name, saved, own, &mut |path, what| {
        refusals.push(Refusal::at(what, path));
    });
    if refusals.is_empty() { Ok(plan) } else { Err(refusals) }
}

/// Finds this build's field for each of the file's. A field that only one of them has refuses the page, unless there is a
/// reason why that is right.
fn compare_fields(
    path: &str,
    saved: &[Field],
    own: &[Field],
    refuse: &mut dyn FnMut(&str, String),
) -> Vec<(Option<usize>, Wire)> {
    let has_reason = |why: Option<&str>| why.is_some_and(|why| !why.trim().is_empty());
    for field in written(own).filter(|field| !has_reason(field.absent_before)) {
        if !saved.iter().any(|saved| saved.name == field.name) {
            refuse(&format!("{path}, {}", field.name), "the file does not have it".into());
        }
    }
    // NB: The place is that among the fields that this build writes.
    let find = |name: &str| written(own).enumerate().find(|(_, field)| field.name == name);
    let plan = saved.iter().map(|field| {
        let path = format!("{path}, {}", field.name);
        if let Some((place, own)) = find(&field.name) {
            return (Some(place), compare(&path, &field.wire, &own.wire, refuse));
        }
        if !own.iter().any(|own| own.name == field.name && has_reason(own.retired)) {
            refuse(&path, "this build does not have it".into());
        }
        (None, field.wire.clone())
    });
    plan.collect()
}

/// What `saved` is to this build, which has `own` in its place. What they disagree about in one choice, or in what an
/// optional field or a list holds, only matters where a record has that.
fn compare(path: &str, saved: &Wire, own: &Wire, refuse: &mut dyn FnMut(&str, String)) -> Wire {
    let unless_missing = |saved: &Wire, own: &Wire, name: &str| {
        let mut differences = Vec::new();
        let wire = compare(path, saved, own, &mut |inner, what| {
            let inner = inner.strip_prefix(path).unwrap_or(inner).trim_start_matches(", ");
            differences.push(if inner.is_empty() {
                what
            } else {
                format!("{what}: {inner}")
            });
        });
        match differences.is_empty() {
            true => wire,
            false => {
                let why = format!("this build has another {name}: {}", differences.join("; "));
                Wire::Unreadable(why, Box::new(saved.clone()))
            }
        }
    };
    match (saved, own) {
        (Wire::Optional(saved), Wire::Optional(own)) => Wire::optional(unless_missing(saved, own, path)),
        // NB: Whether there is a value is written as the count of the values.
        (Wire::List(saved) | Wire::Optional(saved), Wire::List(own)) => Wire::list(unless_missing(saved, own, path)),
        (Wire::Choice(saved), Wire::Choice(own)) => {
            let plan = saved.iter().map(|choice| {
                let Some(own) = own.iter().find(|own| own.name == choice.name) else {
                    let why = format!("this build has no \"{}\" in {path}", choice.name);
                    return Field::new(
                        choice.name.clone(),
                        Wire::Unreadable(why, Box::new(choice.wire.clone())),
                    );
                };
                let wire = unless_missing(&choice.wire, &own.wire, &format!("\"{}\" in {path}", choice.name));
                Field::new(choice.name.clone(), wire)
            });
            Wire::Choice(plan.collect())
        }
        (Wire::Bits(flags), Wire::Bits(own)) => {
            for flag in flags {
                let path = format!("{path}, {}", flag.name);
                if !own.iter().any(|known| known.name == flag.name) {
                    refuse(&path, "this build does not have the flag".into());
                } else if flag.wire != Wire::Boolean {
                    refuse(&path, "a flag is not boolean".into());
                }
            }
            for flag in own {
                if flag.absent_before.is_none() && !flags.iter().any(|saved| saved.name == flag.name) {
                    refuse(&format!("{path}, {}", flag.name), "the file does not have it".into());
                }
            }
            saved.clone()
        }
        // NB: What reads the record by the places of the fields could not tell that they are others.
        (Wire::Record(fields), Wire::Record(own)) => {
            let names = |fields: &[Field]| fields.iter().map(|field| field.name.clone()).collect::<Vec<_>>();
            if names(fields) != names(own) {
                refuse(path, format!("{} became {}", saved, Wire::Record(own.clone())));
                return saved.clone();
            }
            let plan = fields.iter().zip(own).map(|(field, own)| {
                let wire = compare(&format!("{path}, {}", own.name), &field.wire, &own.wire, refuse);
                Field::new(own.name.clone(), wire)
            });
            Wire::Record(plan.collect())
        }
        (Wire::Record(saved), Wire::RecordByName(own)) => {
            let plan = compare_fields(path, saved, own, refuse);
            let is_as_written = plan.len() == written(own).count()
                && plan.iter().enumerate().all(|(index, (place, _))| *place == Some(index));
            if !is_as_written {
                return Wire::OtherRecord(plan);
            }
            let names = saved.iter().map(|field| field.name.clone());
            Wire::Record(
                names
                    .zip(plan)
                    .map(|(name, (_, wire))| Field::new(name, wire))
                    .collect(),
            )
        }
        _ => {
            if saved != own {
                refuse(path, format!("{saved} became {own}"));
            }
            saved.clone()
        }
    }
}

impl Display for Wire {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        let (separator, fields) = match self {
            Self::PropertyValue => return formatter.write_str("property value"),
            Self::Register => return formatter.write_str("register"),
            Self::Unreadable(why, _) => return formatter.write_str(why),
            Self::OtherRecord(_) => return formatter.write_str("another record"),
            Self::Optional(of) => return write!(formatter, "optional {of}"),
            Self::List(of) => return write!(formatter, "list of {of}"),
            Self::Bits(fields) => (" + ", fields),
            Self::Record(fields) | Self::RecordByName(fields) => (", ", fields),
            Self::Choice(fields) => (" | ", fields),
            simple => return formatter.write_str(WORDS[usize::from(simple.number())]),
        };
        formatter.write_str("(")?;
        for (index, field) in fields.iter().enumerate() {
            let before = if index == 0 { "" } else { separator };
            let is_bare = matches!(self, Self::Bits(_))
                || matches!((self, &field.wire), (Self::Choice(_), inner) if inner.is_nothing());
            if field.retired.is_some() {
                write!(formatter, "{before}retired {}", field.name)?;
            } else if is_bare {
                write!(formatter, "{before}{}", field.name)?;
            } else {
                write!(formatter, "{before}{}: {}", field.name, field.wire)?;
            }
        }
        formatter.write_str(")")
    }
}
