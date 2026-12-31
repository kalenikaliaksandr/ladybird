/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use core::cell::{Cell, RefCell};
use core::ffi::c_void;
use core::ptr::NonNull;
use std::collections::VecDeque;

use ak::Utf16String;

use crate::kind::{AnyCell, Kind, Part, PlaceOf, Refusal, Rule, no_head};
use crate::loader::Loader;
use crate::wire::{Field, Wire, plan_for, plan_for_wire};
use crate::writer::{Cells, Writer};
use crate::{Snapshot, SnapshotField, state_bits};

/// Every cell of the tests' heap starts with its kind.
#[repr(C, align(16))]
struct Header(&'static Kind);

pub(crate) unsafe fn initialize_header(this: *mut c_void, class: *const c_void) {
    // SAFETY: The class of a cell of the tests is its kind.
    unsafe { this.cast::<Header>().write(Header(&*class.cast())) };
}

struct TestCells;

/// The cells of the tests are never freed.
pub(crate) struct NothingIsCollected;

// SAFETY: There is nothing that collects the cells of the tests.
unsafe impl libgc_api::DefersCollections for NothingIsCollected {}

impl Cells for TestCells {
    fn rule_of(&self, cell: AnyCell) -> Rule {
        // SAFETY: Every cell of the tests starts with its header.
        let kind = unsafe { cell.cast::<Header>().as_ref() }.0;
        if kind.parts.is_empty() {
            Rule::Refused("NotWrittenYet")
        } else {
            Rule::Written(kind)
        }
    }

    fn vm(&self) -> *const c_void {
        core::ptr::null()
    }
}

/// A reference to a cell of the tests' own heap, which are never freed.
struct To<T>(NonNull<T>);

impl<T> Clone for To<T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T> Copy for To<T> {}

impl<T> core::ops::Deref for To<T> {
    type Target = T;

    fn deref(&self) -> &T {
        // SAFETY: The cells of the tests are never freed.
        unsafe { self.0.as_ref() }
    }
}

trait TestCell: Snapshot {
    const CELL_KIND: &'static Kind;
}

impl<T: TestCell> SnapshotField for To<T> {
    fn wire() -> Wire {
        Wire::Reference
    }

    fn write(&self, writer: &mut Writer<'_>) {
        writer.write_reference(self.0.cast());
    }

    fn read(loader: &mut Loader<'_>, _: &Wire) -> Result<Self, Refusal> {
        let (cell, kind) = loader.read_reference()?;
        if !core::ptr::eq(kind, T::CELL_KIND) {
            return Err(Refusal::damaged(&format!(
                "a field has a {} in place of a {}",
                kind.name,
                T::KIND
            )));
        }
        Ok(Self(cell.cast()))
    }
}

struct Whole;

impl<T: TestCell> PlaceOf<T> for Whole {
    fn place(cell: AnyCell) -> Option<*mut T> {
        Some(cell.cast().as_ptr())
    }
}

fn storage<T>() -> NonNull<T> {
    NonNull::from(Box::leak(Box::<T>::new_zeroed())).cast()
}

fn make<T: TestCell>(loader: &mut Loader<'_>) -> Result<AnyCell, Refusal> {
    let this = storage::<T>();
    // SAFETY: The storage is new and zeroed.
    unsafe { T::initialize(this.as_ptr(), core::ptr::from_ref(T::CELL_KIND).cast(), loader) };
    Ok(this.cast())
}

macro_rules! test_kinds {
    ($($type:ident)*) => {
        $(impl TestCell for $type {
            const CELL_KIND: &'static Kind = {
                static KIND: Kind = Kind {
                    name: $type::KIND,
                    meaning: $type::MEANING,
                    head: no_head,
                    retired: $type::RETIRED,
                    parts: const { &[Part::of::<$type, Whole>()] },
                    make: make::<$type>,
                    // SAFETY: The cell is one of the kind.
                    after_load: |cell, loader| unsafe { cell.cast::<$type>().as_ref() }.after_load(loader),
                };
                &KIND
            };
        })*
    };
}

test_kinds!(Signal Timer);

#[derive(Snapshot)]
#[snapshot(kind = "Signal", after = Signal::count_sources)]
#[repr(C)]
struct Signal {
    header: Header,
    #[snapshot("abort reason")]
    reason: RefCell<Option<Utf16String>>,
    #[snapshot("abort algorithms")]
    algorithms: RefCell<Vec<(u64, Algorithm)>>,
    #[snapshot("source signals")]
    sources: RefCell<VecDeque<To<Signal>>>,
    #[snapshot("timer")]
    timer: Cell<Option<To<Timer>>>,
    #[snapshot(quiet = "RunningAbortSteps")]
    is_running_abort_steps: Cell<bool>,
    #[snapshot(made_again = "count_sources() counts")]
    source_count: Cell<usize>,
}

impl Signal {
    fn count_sources(&self, _: &mut Loader<'_>) -> Result<(), Refusal> {
        self.source_count.set(self.sources.borrow().len());
        Ok(())
    }
}

#[derive(Snapshot, Debug, PartialEq)]
enum Algorithm {
    #[snapshot("remove an event listener")]
    RemoveEventListener {
        event_type: Utf16String,
    },
    Steps(u32),
    Nothing,
}

#[derive(Snapshot)]
#[snapshot(kind = "Timer")]
#[repr(C)]
struct Timer {
    header: Header,
    #[snapshot("due in")]
    due_in: Cell<f64>,
}

fn cell<T: TestCell>(make: impl FnOnce(Header) -> T) -> To<T> {
    let this = storage::<T>();
    // SAFETY: The storage is new.
    unsafe { this.write(make(Header(T::CELL_KIND))) };
    To(this)
}

fn signal(reason: Option<&str>) -> To<Signal> {
    cell(|header| Signal {
        header,
        reason: RefCell::new(reason.map(Utf16String::from_utf8)),
        algorithms: RefCell::default(),
        sources: RefCell::default(),
        timer: Cell::new(None),
        is_running_abort_steps: Cell::new(false),
        source_count: Cell::new(7),
    })
}

fn graph() -> To<Signal> {
    let first = signal(None);
    let second = signal(Some("gone"));
    let timer = cell(|header| Timer {
        header,
        due_in: Cell::new(12.5),
    });
    first.timer.set(Some(timer));
    second.timer.set(Some(timer));
    first.algorithms.borrow_mut().extend([
        (
            3,
            Algorithm::RemoveEventListener {
                event_type: Utf16String::from_utf8("click"),
            },
        ),
        (9, Algorithm::Steps(70_000)),
        (10, Algorithm::Nothing),
    ]);
    first.sources.borrow_mut().push_back(second);
    second.sources.borrow_mut().extend([first, second]);
    first
}

fn save(root: To<Signal>) -> Result<Vec<u8>, Vec<Refusal>> {
    Writer::new(&NothingIsCollected, &TestCells, &[]).write(&[root.0.cast()])
}

fn known(name: &str) -> Option<&'static Kind> {
    [Signal::CELL_KIND, Timer::CELL_KIND]
        .into_iter()
        .find(|kind| kind.name == name)
}

fn load(file: &[u8]) -> Result<To<Signal>, Vec<Refusal>> {
    let mut loader = Loader::new(&NothingIsCollected, core::ptr::null(), file, &known)?;
    // SAFETY: Nothing collects the cells of the tests, and nothing looks at them if this refuses.
    unsafe { loader.load() }.map_err(|refusal| vec![refusal])?;
    let root = loader.cells_of(Signal::CELL_KIND).first();
    root.map(|cell| To(cell.cast()))
        .ok_or_else(|| vec![Refusal::damaged("it has no signal")])
}

fn words(refusals: &[Refusal]) -> Vec<String> {
    refusals.iter().map(Refusal::to_string).collect()
}

#[test]
fn a_graph_with_cycles_comes_back() {
    let file = save(graph()).unwrap();
    let first = load(&file).unwrap();
    assert_eq!(first.algorithms.borrow().len(), 3);
    assert_eq!(first.algorithms.borrow()[1], (9, Algorithm::Steps(70_000)));
    let second = first.sources.borrow()[0];
    assert_eq!((first.source_count.get(), second.source_count.get()), (1, 2));
    assert_eq!(*second.reason.borrow(), Some(Utf16String::from_utf8("gone")));
    assert_eq!(second.sources.borrow()[0].0, first.0);
    assert_eq!(second.sources.borrow()[1].0, second.0);
    assert_eq!(first.timer.get().unwrap().0, second.timer.get().unwrap().0);
    assert_eq!(first.timer.get().unwrap().due_in.get(), 12.5);
    assert_eq!(save(first).unwrap(), file);
}

#[test]
fn everything_in_the_way_is_named_with_the_way_to_it() {
    let first = graph();
    first.is_running_abort_steps.set(true);
    first.sources.borrow()[0].is_running_abort_steps.set(true);
    assert_eq!(
        words(&save(first).unwrap_err()),
        ["RunningAbortSteps ×2 (at Signal → timer)"]
    );
}

#[test]
fn no_damaged_file_does_harm() {
    let file = save(graph()).unwrap();
    for length in 0..file.len() {
        assert!(load(&file[..length]).is_err());
    }
    // A file with another byte is refused, or is the file of another page.
    let mut refused = 0;
    for position in 0..file.len() {
        for bit in 0..8 {
            let mut file = file.clone();
            file[position] ^= 1 << bit;
            match load(&file) {
                Ok(first) => assert_eq!(save(first).map(|again| again.is_empty()), Ok(false)),
                Err(_) => refused += 1,
            }
        }
    }
    assert!(refused > file.len() * 4, "{refused} of {}", file.len() * 8);
}

/// The timer as later builds have it: a field went and one came.
#[derive(Snapshot)]
#[snapshot(kind = "Timer", retired("due in", "a timer that was running starts again"))]
#[repr(C)]
struct LaterTimer {
    header: Header,
    #[snapshot("nesting level", absent_before = "no build before this one had nested timers", init = Cell::new(1))]
    nesting_level: Cell<u32>,
}

/// The same without a word of explanation.
#[derive(Snapshot)]
#[snapshot(kind = "Timer", meaning = 2)]
#[repr(C)]
struct UnexplainedTimer {
    header: Header,
    #[snapshot("nesting level")]
    nesting_level: Cell<u32>,
}

test_kinds!(LaterTimer UnexplainedTimer);

#[test]
fn a_difference_refuses_the_page_unless_it_has_a_reason() {
    let file = save(graph()).unwrap();
    let unexplained = |name: &str| {
        if name == "Timer" {
            Some(UnexplainedTimer::CELL_KIND)
        } else {
            known(name)
        }
    };
    let refusals = Loader::new(&NothingIsCollected, core::ptr::null(), &file, &unexplained)
        .err()
        .unwrap();
    assert_eq!(
        words(&refusals),
        [
            "the fields mean something else: 1 became 2 (at Timer)",
            "the file does not have it (at Timer, nesting level)",
            "this build does not have it (at Timer, due in)",
        ]
    );
    let missing = |name: &str| known(name).filter(|kind| kind.name != "Timer");
    let refusals = Loader::new(&NothingIsCollected, core::ptr::null(), &file, &missing)
        .err()
        .unwrap();
    assert_eq!(words(&refusals), ["this build does not have the kind (at Timer)"]);

    let plan = plan_for(LaterTimer::CELL_KIND, 1, &Wire::NOTHING, &Timer::CELL_KIND.fields()).unwrap();
    assert_eq!((plan.fields, plan.absent), (vec![(None, Wire::Double)], vec![0]));
    let timer = storage::<LaterTimer>();
    // SAFETY: The storage is new, and the field is the one that may be absent.
    unsafe { LaterTimer::set_initial(timer.as_ptr(), 0) };
    assert_eq!(To(timer).nesting_level.get(), 1);
}

#[test]
fn a_kind_reads_as_text() {
    assert_eq!(
        Signal::CELL_KIND.to_string(),
        "Signal\n    \
             abort reason: optional text\n    \
             abort algorithms: list of (0: unsigned, 1: (remove an event listener: (event_type: text) | Steps: (0: unsigned) | Nothing))\n    \
             source signals: list of reference\n    \
             timer: optional reference\n"
    );
    assert_eq!(
        LaterTimer::CELL_KIND.to_string(),
        "Timer\n    \
             nesting level: unsigned  # absent before: no build before this one had nested timers\n    \
             retired due in  # a timer that was running starts again\n"
    );
}

mod before_the_muted_state {
    crate::state_bits! {
        pub struct MediaFlags: u32 {
            pub PAUSED = 0, saved "paused";
            pub MUTED = 7, saved "muted";
        }
    }
}

state_bits! {
    struct MediaFlags: u32 {
        MUTED = 7, saved "muted";
        PAUSED = 0, saved "paused";
        MUTED_STATE_IS_SET = 23, saved "muted state is set";
        SHOWS_POSTER = 2, made_again "the first frame of the loaded page decides";
        IS_FETCHING = 3, quiet "MediaFetch";
    }
}

#[test]
fn flags_go_by_their_names() {
    use before_the_muted_state::MediaFlags as OlderFlags;
    assert_eq!(
        PAUSED | MUTED,
        before_the_muted_state::PAUSED | before_the_muted_state::MUTED
    );
    assert_eq!(MUTED_STATE_IS_SET, 1 << 23);
    #[derive(Snapshot)]
    #[snapshot(kind = "Media")]
    #[repr(C)]
    struct Media {
        header: Header,
        #[snapshot("flags", with = MediaFlags)]
        flags: Cell<u32>,
    }
    test_kinds!(Media);
    let media = cell(|header| Media {
        header,
        flags: Cell::new(MUTED | SHOWS_POSTER),
    });
    let file = Writer::new(&NothingIsCollected, &TestCells, &[])
        .write(&[media.0.cast()])
        .unwrap();
    let mut loader = Loader::new(&NothingIsCollected, core::ptr::null(), &file, &|_| {
        Some(Media::CELL_KIND)
    })
    .unwrap();
    // SAFETY: As in load().
    unsafe { loader.load() }.unwrap();
    assert_eq!(
        To(loader.cells_of(Media::CELL_KIND)[0].cast::<Media>()).flags.get(),
        MUTED
    );

    media.flags.set(PAUSED | IS_FETCHING);
    let refusals = Writer::new(&NothingIsCollected, &TestCells, &[])
        .write(&[media.0.cast()])
        .unwrap_err();
    assert_eq!(words(&refusals), ["MediaFetch (at Media → flags)"]);

    // What happened on 2026-12-09: a build that knows whether the state was set cannot know it of an older file.
    for bit in [
        Field::new("unknown", Wire::Boolean),
        Field::new("paused", Wire::Unsigned),
    ] {
        let Wire::Bits(mut flags) = MediaFlags::wire() else {
            panic!("flags have a type")
        };
        flags.retain(|flag| flag.name != bit.name);
        flags.push(bit);
        assert!(
            plan_for(
                Media::CELL_KIND,
                1,
                &Wire::NOTHING,
                &[Field::new("flags", Wire::Bits(flags))]
            )
            .is_err()
        );
    }
    let older = [Field::new("flags", OlderFlags::wire())];
    let refusals = plan_for(Media::CELL_KIND, 1, &Wire::NOTHING, &older).unwrap_err();
    assert_eq!(
        words(&refusals),
        ["the file does not have it (at Media, flags, muted state is set)"]
    );
}

#[test]
fn a_reference_can_name_a_kind_after_the_first_256() {
    let mut kinds = Vec::new();
    let mut writer = Writer::new(&NothingIsCollected, &TestCells, &[]);
    for index in 0..300 {
        let kind: &'static Kind = Box::leak(Box::new(Kind {
            name: format!("timer {index}").leak(),
            ..*Timer::CELL_KIND
        }));
        let timer = cell(|header| Timer {
            header,
            due_in: Cell::new(f64::from(index)),
        });
        writer.reference_to(timer.0.cast(), Some(kind));
        kinds.push(kind);
    }
    let file = writer.write(&[graph().0.cast()]).expect("the graph can be written");
    let find = |name: &str| kinds.iter().copied().find(|k| k.name == name).or_else(|| known(name));
    let mut loader = Loader::new(&NothingIsCollected, core::ptr::null(), &file, &find).expect("all kinds are known");
    // SAFETY: As in load().
    unsafe { loader.load() }.expect("the graph can be read");
    let root = To(loader.cells_of(Signal::CELL_KIND)[0].cast::<Signal>());
    assert_eq!(root.sources.borrow()[0].sources.borrow()[0].0, root.0);
    assert_eq!(root.timer.get().expect("timer").due_in.get(), 12.5);
}

#[test]
fn the_plan_uses_names_and_distinguishes_value_types() {
    let kind = Signal::CELL_KIND;
    let mut fields = kind.fields();
    fields.reverse();
    let plan = plan_for(kind, kind.meaning, &Wire::NOTHING, &fields).expect("only the order changed");
    for (index, (place, _)) in plan.fields.iter().rev().enumerate() {
        assert_eq!(*place, Some(index));
    }
    for wire in [Wire::Value, Wire::PropertyValue, Wire::Register] {
        let mut bytes = crate::stream::ByteWriter::default();
        crate::wire::write_fields(&[Field::new("slot", wire.clone())], &mut bytes);
        let mut input = crate::stream::ByteReader::new(&bytes.bytes);
        let saved = crate::wire::read_fields(&mut input, 0).expect("a single field");
        assert_eq!(saved[0].wire, wire);
        fields[0].wire = wire;
        assert!(plan_for(kind, kind.meaning, &Wire::NOTHING, &fields).is_err());
    }
}

#[test]
fn names_in_a_kind_and_numbers_have_one_spelling() {
    use crate::stream::{ByteReader, ByteWriter};
    let mut bytes = ByteWriter::default();
    crate::wire::write_fields(
        &[Field::new("a", Wire::Unsigned), Field::new("a", Wire::Text)],
        &mut bytes,
    );
    assert!(crate::wire::read_fields(&mut ByteReader::new(&bytes.bytes), 0).is_err());
    for bytes in [
        &[0x80, 0][..],
        &[0x81, 0],
        &[0xff; 10],
        &[0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 2],
    ] {
        assert!(ByteReader::new(bytes).unsigned().is_err());
    }
    let mut edge = ByteWriter::default();
    edge.unsigned(u64::MAX);
    assert_eq!(
        ByteReader::new(&edge.bytes).unsigned().expect("largest number"),
        u64::MAX
    );
}

#[test]
fn differences_are_limited_to_two_hundred() {
    let fields = (0..256)
        .map(|i| Field::new(i.to_string(), Wire::Boolean))
        .collect::<Vec<_>>();
    let differences = plan_for(Timer::CELL_KIND, 1, &Wire::NOTHING, &fields).expect_err("unknown fields");
    assert_eq!(differences.len(), 200);
    let mut writer = Writer::new(&NothingIsCollected, &TestCells, &[]);
    for i in 0..256 {
        writer.refuse(i.to_string());
    }
    assert_eq!(writer.write(&[]).expect_err("the walk refused").len(), 200);
}

/// A build and a later one, whose changes are those of `later`. `saved` is what the older one writes for `value`, and the
/// result is what the later one makes of it.
fn sent_to_a_later_build<Older: SnapshotField, Later: SnapshotField>(value: &Older) -> Result<Later, Vec<String>> {
    let mut writer = Writer::new(&NothingIsCollected, &TestCells, &[]);
    let bytes = writer.write_apart(|writer| value.write(writer));
    let mut types = crate::stream::ByteWriter::default();
    Older::wire().write(&mut types);
    let saved = Wire::read(&mut crate::stream::ByteReader::new(&types.bytes), 0).expect("the type was just written");
    let plan = plan_for_wire("state", &saved, &Later::wire()).map_err(|refusals| words(&refusals))?;
    let mut file = crate::stream::ByteWriter::default();
    file.raw(crate::writer::MAGIC);
    writer.write_sections(&mut file).expect("nothing was refused");
    file.unsigned(0);
    let mut loader = Loader::new(&NothingIsCollected, core::ptr::null(), &file.bytes, &known)
        .expect("the file is one of this build");
    let bytes = crate::stream::ByteReader::new(&bytes.bytes);
    loader
        .read_apart(bytes, |loader| Later::read(loader, &plan))
        .map_err(|refusal| words(&[refusal]))
}

#[test]
fn a_record_inside_a_field_can_change_for_a_reason() {
    #[derive(Snapshot)]
    struct Older {
        #[snapshot("volume")]
        volume: f64,
        #[snapshot("cache of names")]
        names: Vec<Utf16String>,
        #[snapshot("muted")]
        muted: bool,
    }
    #[derive(Snapshot, Debug, PartialEq)]
    #[snapshot(retired("cache of names", "it is worked out from the tree"))]
    struct Later {
        #[snapshot("muted")]
        muted: bool,
        #[snapshot(
            "playback rate",
            absent_before = "no build before this one could change it",
            init = 1.0
        )]
        rate: f64,
        #[snapshot("volume")]
        volume: f64,
        #[snapshot(made_again = "layout")]
        width: u32,
    }
    #[derive(Snapshot, Debug)]
    #[allow(dead_code)]
    struct Unexplained {
        #[snapshot("volume")]
        volume: f64,
        #[snapshot("rate")]
        rate: f64,
        #[snapshot("muted")]
        muted: u32,
    }
    let older = Older {
        volume: 0.5,
        names: vec![Utf16String::from_utf8("a"), Utf16String::from_utf8("b")],
        muted: true,
    };
    let later = Later {
        muted: true,
        rate: 1.0,
        volume: 0.5,
        width: 0,
    };
    assert_eq!(sent_to_a_later_build::<_, Later>(&older), Ok(later));
    assert_eq!(
        sent_to_a_later_build::<_, Unexplained>(&older).unwrap_err(),
        [
            "the file does not have it (at state, rate)",
            "this build does not have it (at state, cache of names)",
            "boolean became unsigned (at state, muted)",
        ]
    );
}

#[test]
fn a_field_that_had_at_most_one_value_can_become_a_list() {
    #[derive(Snapshot)]
    struct Older {
        #[snapshot("array")]
        array: Option<Utf16String>,
        #[snapshot("other array")]
        other_array: Option<Utf16String>,
        #[snapshot("number")]
        number: Option<u32>,
    }
    #[derive(Snapshot, Debug, PartialEq)]
    struct Later {
        #[snapshot("array")]
        arrays: Vec<Utf16String>,
        #[snapshot("other array")]
        other_arrays: Vec<Utf16String>,
        #[snapshot("number")]
        number: Option<u32>,
    }
    let older = Older {
        array: Some(Utf16String::from_utf8("a")),
        other_array: None,
        number: Some(7),
    };
    let later = Later {
        arrays: vec![Utf16String::from_utf8("a")],
        other_arrays: Vec::new(),
        number: Some(7),
    };
    assert_eq!(sent_to_a_later_build::<_, Later>(&older), Ok(later));
}

/// The order of the fields in a type is not in the file.
#[test]
fn a_record_can_be_written_in_another_order() {
    #[derive(Snapshot)]
    struct Before {
        #[snapshot("b")]
        first: u32,
        #[snapshot("a")]
        second: Option<Utf16String>,
    }
    #[derive(Snapshot, Debug, PartialEq)]
    struct After {
        #[snapshot("a")]
        text: Option<Utf16String>,
        #[snapshot("b")]
        number: u32,
    }
    assert_eq!(Before::wire(), After::wire());
    let after = sent_to_a_later_build::<_, After>(&Before { first: 7, second: None });
    assert_eq!(after, Ok(After { text: None, number: 7 }));
}

/// A record that something reads by the places of its fields, whatever the file says of it.
struct ByHand(u32, u32);

impl SnapshotField for ByHand {
    fn wire() -> Wire {
        Wire::Record(vec![Field::new("x", Wire::Unsigned), Field::new("y", Wire::Unsigned)])
    }

    fn write(&self, writer: &mut Writer<'_>) {
        writer.write_unsigned(self.0.into());
        writer.write_unsigned(self.1.into());
    }

    fn read(loader: &mut Loader<'_>, _: &Wire) -> Result<Self, Refusal> {
        Ok(Self(loader.read_index()?, loader.read_index()?))
    }
}

#[test]
fn a_record_that_is_read_by_place_never_changes() {
    #[derive(Snapshot)]
    struct Turned {
        #[snapshot("y")]
        y: u32,
        #[snapshot("x")]
        x: u32,
    }
    struct OtherOrder;
    impl SnapshotField for OtherOrder {
        fn wire() -> Wire {
            Wire::Record(vec![Field::new("y", Wire::Unsigned), Field::new("x", Wire::Unsigned)])
        }
        fn write(&self, writer: &mut Writer<'_>) {
            writer.write_unsigned(1);
            writer.write_unsigned(2);
        }
        fn read(_: &mut Loader<'_>, _: &Wire) -> Result<Self, Refusal> {
            unreachable!("only the older build has it")
        }
    }
    assert!(sent_to_a_later_build::<_, ByHand>(&ByHand(1, 2)).is_ok_and(|read| read.0 == 1 && read.1 == 2));
    assert!(sent_to_a_later_build::<_, ByHand>(&Turned { x: 1, y: 2 }).is_ok_and(|read| read.0 == 1 && read.1 == 2));
    let refused = sent_to_a_later_build::<_, ByHand>(&OtherOrder);
    assert_eq!(
        refused.map(|_| ()).unwrap_err(),
        ["(y: unsigned, x: unsigned) became (x: unsigned, y: unsigned) (at state)"]
    );
}

#[test]
fn a_changed_choice_only_matters_to_a_record_that_has_it() {
    #[derive(Snapshot)]
    enum Older {
        Kept { value: u32 },
        Gone,
        Changed { value: u32 },
    }
    #[derive(Snapshot, Debug, PartialEq)]
    enum Later {
        New,
        Changed { value: Utf16String },
        Kept { value: u32 },
    }
    let send = |value| sent_to_a_later_build::<Older, Later>(&value);
    assert_eq!(send(Older::Kept { value: 3 }), Ok(Later::Kept { value: 3 }));
    assert_eq!(send(Older::Gone).unwrap_err(), ["this build has no \"Gone\" in state"]);
    assert_eq!(
        send(Older::Changed { value: 3 }).unwrap_err(),
        ["this build has another \"Changed\" in state: unsigned became text: value"]
    );
}

#[test]
fn a_changed_head_refuses_and_an_undescribed_one_is_not_written() {
    static KIND: Kind = Kind {
        name: "Named",
        meaning: 1,
        head: || Wire::Text,
        retired: &[],
        parts: &[Part {
            answers: &[],
            fields: |_| {},
            count: 0,
            write: |_, writer| writer.write_head(|writer| writer.write_text(Utf16String::from_utf8("a").as_units())),
            read_field: |_, _, _, _| Ok(()),
            set_initial: |_, _, _| {},
        }],
        make: |loader| loader.read_text().map(|_| storage::<Timer>().cast()),
        after_load: |_, _| Ok(()),
    };
    static LATER: Kind = Kind {
        head: || {
            Wire::Record(vec![
                Field::new("name", Wire::Text),
                Field::new("length", Wire::Unsigned),
            ])
        },
        ..KIND_TO_CHANGE
    };
    static UNDESCRIBED: Kind = Kind {
        head: no_head,
        ..KIND_TO_CHANGE
    };
    const KIND_TO_CHANGE: Kind = Kind {
        name: "Named",
        meaning: 1,
        head: no_head,
        retired: &[],
        parts: &[Part {
            answers: &[],
            fields: |_| {},
            count: 0,
            write: |_, writer| writer.write_head(|writer| writer.write_text(Utf16String::from_utf8("a").as_units())),
            read_field: |_, _, _, _| Ok(()),
            set_initial: |_, _, _| {},
        }],
        make: |_| unreachable!("the heads were compared"),
        after_load: |_, _| Ok(()),
    };
    let save = |kind: &'static Kind| {
        let mut writer = Writer::new(&NothingIsCollected, &TestCells, &[]);
        writer.reference_to(storage::<Timer>().cast(), Some(kind));
        writer.write_everything_met();
        writer.check_descriptions().map_err(|refusal| vec![refusal])?;
        writer.write(&[])
    };
    let file = save(&KIND).expect("the kind says what its head is");
    let mut loader =
        Loader::new(&NothingIsCollected, core::ptr::null(), &file, &|_| Some(&KIND)).expect("nothing changed");
    // SAFETY: As in load().
    unsafe { loader.load() }.expect("nothing changed");
    let refusals = Loader::new(&NothingIsCollected, core::ptr::null(), &file, &|_| Some(&LATER))
        .err()
        .expect("the head changed");
    assert_eq!(
        words(&refusals),
        ["text became (name: text, length: unsigned) (at Named, head)"]
    );
    let refusals = save(&UNDESCRIBED).expect_err("the head is not described");
    assert_eq!(
        words(&refusals),
        ["the kind Named has a head and does not say what is in it (at Named)"]
    );
}

#[test]
fn what_is_written_is_what_the_kind_says() {
    let mut writer = Writer::new(&NothingIsCollected, &TestCells, &[]);
    writer.reference_to(graph().0.cast(), None);
    writer.write_everything_met();
    assert_eq!(writer.check_descriptions(), Ok(()));
    static LIAR: Kind = Kind {
        name: "Liar",
        meaning: 1,
        head: no_head,
        retired: &[],
        parts: &[Part {
            answers: &[],
            fields: |fields| fields.push(Field::new("count", Wire::Unsigned)),
            count: 1,
            write: |_, writer| writer.write_double(1.0),
            read_field: |_, _, _, _| Ok(()),
            set_initial: |_, _, _| {},
        }],
        make: |_| Ok(storage::<Timer>().cast()),
        after_load: |_, _| Ok(()),
    };
    writer.reference_to(storage::<Timer>().cast(), Some(&LIAR));
    writer.write_everything_met();
    assert_eq!(
        writer.check_descriptions(),
        Err(Refusal::at("more was written than is described", "Liar"))
    );
}

/// A signal whose algorithms a later build knows others of.
#[derive(Snapshot)]
#[snapshot(kind = "Signal")]
#[repr(C)]
struct LaterSignal {
    header: Header,
    #[snapshot("abort reason")]
    reason: RefCell<Option<Utf16String>>,
    #[snapshot("abort algorithms")]
    algorithms: RefCell<Vec<(u64, LaterAlgorithm)>>,
    #[snapshot("source signals")]
    sources: RefCell<VecDeque<To<Signal>>>,
    #[snapshot("timer")]
    timer: Cell<Option<To<Timer>>>,
}

#[derive(Snapshot)]
enum LaterAlgorithm {
    New,
    Nothing,
    Steps(Utf16String),
}

test_kinds!(LaterSignal);

#[test]
fn a_page_with_an_unknown_choice_is_refused_before_a_cell_is_made() {
    let find = |name: &str| match name {
        "Signal" => Some(LaterSignal::CELL_KIND),
        name => known(name),
    };
    let refusals = |page: To<Signal>| {
        let file = save(page).unwrap();
        let mut loader = Loader::new(&NothingIsCollected, core::ptr::null(), &file, &find).unwrap();
        loader
            .refuse_unreadable(&mut |_, _| unreachable!("no field is of a language"))
            .map_err(|refusals| words(&refusals))
    };
    let first = graph();
    first.algorithms.borrow_mut().push((11, Algorithm::Steps(1)));
    assert_eq!(
        refusals(first).unwrap_err(),
        [
            "this build has no \"remove an event listener\" in Signal, abort algorithms, 1 (at Signal)",
            "this build has another \"Steps\" in Signal, abort algorithms, 1: unsigned became text: 0 ×2 (at Signal)",
        ]
    );
    let second = graph();
    second
        .algorithms
        .borrow_mut()
        .retain(|(_, algorithm)| *algorithm == Algorithm::Nothing);
    assert_eq!(refusals(second), Ok(()));
}

#[test]
fn what_an_optional_field_or_a_list_holds_only_matters_if_it_is_there() {
    #[derive(Snapshot)]
    struct Older {
        #[snapshot("timers")]
        timers: Option<u32>,
        #[snapshot("names")]
        names: Vec<Utf16String>,
    }
    #[derive(Snapshot, Debug, PartialEq)]
    struct Later {
        #[snapshot("timers")]
        timers: Option<Utf16String>,
        #[snapshot("names")]
        names: Vec<(u32, u32)>,
    }
    let empty = Older {
        timers: None,
        names: Vec::new(),
    };
    let later = Later {
        timers: None,
        names: Vec::new(),
    };
    assert_eq!(sent_to_a_later_build::<_, Later>(&empty), Ok(later));
    let plan = plan_for_wire("state", &saved_type::<Older>(), &Later::wire()).unwrap();
    assert!(plan.has_unreadable());
    let mut reasons = Vec::new();
    let mut with = crate::wire::Skip {
        language_type: &mut |_, _| unreachable!("no field is of a language"),
        unreadable: &mut |why| reasons.push(why.to_string()),
    };
    let full = Older {
        timers: Some(3),
        names: vec![Utf16String::from_utf8("a")],
    };
    let bytes = Writer::new(&NothingIsCollected, &TestCells, &[])
        .write_apart(|writer| full.write(writer))
        .bytes;
    let mut input = crate::stream::ByteReader::new(&bytes);
    crate::wire::skip(&mut input, &plan, &mut with).unwrap();
    assert!(input.is_at_end());
    assert_eq!(
        reasons,
        [
            "this build has another state, names: text became (0: unsigned, 1: unsigned)",
            "this build has another state, timers: unsigned became text",
        ]
    );
}

fn saved_type<T: SnapshotField>() -> Wire {
    let mut types = crate::stream::ByteWriter::default();
    T::wire().write(&mut types);
    Wire::read(&mut crate::stream::ByteReader::new(&types.bytes), 0).expect("the type was just written")
}
