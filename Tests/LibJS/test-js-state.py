#!/usr/bin/env python3
#
# Copyright (c) 2026-present, the Ladybird developers.
#
# SPDX-License-Identifier: BSD-2-Clause

"""Exercise the state reader on files made by the js under test."""

import argparse
import os
import subprocess
import tempfile
import unittest

from pathlib import Path


class Reader:
    def __init__(self, data):
        self.data = data
        self.offset = 0

    def number(self):
        value = shift = 0
        while True:
            byte = self.data[self.offset]
            self.offset += 1
            value |= (byte & 127) << shift
            if byte < 128:
                return value
            shift += 7

    def block(self):
        size = self.number()
        self.offset += size
        return memoryview(self.data)[self.offset - size : self.offset]

    def wire(self):
        tag = self.number()
        if tag in (12, 13):
            self.wire()
        elif tag in (11, 14, 15):
            self.fields()

    def fields(self):
        start = self.offset
        for _ in range(self.number()):
            self.block()
            self.wire()
        return memoryview(self.data)[start : self.offset]


class Snapshot:
    def __init__(self, data):
        self.data = bytearray(data)
        reader = Reader(self.data)
        reader.offset = 8
        self.kinds = {}
        self.meaning = {}
        self.wires = {}
        self.fields = {}
        self.realms = {}
        self.heads = {}
        self.records = {}
        for index in range(reader.number()):
            name = bytes(reader.block()).decode()
            self.kinds[name] = index
            self.meaning[name] = reader.offset
            reader.number()
            start = reader.offset
            reader.wire()
            self.wires[name] = memoryview(self.data)[start : reader.offset]
            self.fields[name] = reader.fields()
            reader.number()
            # How many cells in a row are of which realm.
            start = reader.offset
            for _ in range(reader.number()):
                reader.number()
                reader.number()
            self.realms[name] = memoryview(self.data)[start : reader.offset]
            self.heads[name] = reader.block()
            self.records[name] = reader.block()
        for _ in range(reader.number()):
            if reader.number():
                reader.number()
        self.tables = {}
        for _ in range(reader.number()):
            name = bytes(reader.block()).decode()
            start = reader.offset
            reader.wire()
            self.wires[name] = memoryview(self.data)[start : reader.offset]
            reader.number()
            self.tables[name] = reader.block()


class StateTests(unittest.TestCase):
    js: str

    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.directory = Path(directory.name)
        self.file = self.directory / "page"
        self.env = dict(os.environ, LIBJS_STATE_CHECKSUM="0")

    def invoke(self, *args):
        return subprocess.run(
            [self.js, "-i", "-l", *args], cwd=self.directory, env=self.env, text=True, capture_output=True, timeout=60
        )

    def save(self, source):
        (self.directory / "before.js").write_text(source)
        result = self.invoke("--save-state", self.file, "before.js")
        self.assertEqual(result.returncode, 0, result.stderr)
        return Snapshot(self.file.read_bytes())

    def load(self, page, script="42"):
        self.file.write_bytes(page.data)
        (self.directory / "after.js").write_text(script)
        return self.invoke("--load-state", self.file, "after.js")

    def refuse(self, page, reason):
        result = self.load(page)
        self.assertEqual(result.returncode, 3, result)
        self.assertIn("Not loaded:", result.stderr)
        self.assertIn(reason, result.stderr)
        self.assertNotIn("panicked", result.stderr)
        return result.stderr

    def check_restored(self, before, after, expected):
        page = self.save(before)
        result = self.load(page, after)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.strip(), expected)
        return page

    def test_realms_of_cells(self):
        page = self.save("var o = {};")
        realms = page.realms["Object"]
        self.assertEqual((realms[0], realms[2]), (1, 0))
        realms[2] = 7
        self.refuse(page, "a reference is out of bounds")
        page = self.save("var o = {};")
        page.realms["Object"][1] += 1
        self.refuse(page, "cells")

    def test_direct_eval_in_a_class(self):
        self.check_restored(
            """
class C { #x = eval("() => new.target"); #y = eval("() => this.#x"); x() { return this.#x(); } y() { return this.#y() === this.#x; } }
var c = new C();
""",
            "c.x() === undefined && c.y()",
            "true",
        )

    def test_functions_in_computed_keys_of_classes(self):
        self.check_restored(
            """
var ofHeritage, ofOuter, ofInner, ofBoth, ofClassWithoutPrivateNames, Inner;
class Outer extends (ofHeritage = () => "heritage", Object) {
    #outer = 1;
    static [(ofOuter = object => #outer in object, "a")]() {}
    [(Inner = class { #inner = 2; [(ofBoth = object => [#inner in object, #outer in object], "b")]() {} }, "c")]() {}
    [(class { [(ofClassWithoutPrivateNames = object => #outer in object, "d")]() {} }, "e")]() {}
    read() { return this.#outer; }
}
var outer = new Outer(), inner = new Inner();
""",
            """
[ofHeritage(), ofOuter(outer), ofOuter(inner), ofBoth(outer), ofBoth(inner), ofClassWithoutPrivateNames(outer),
    outer.read()].join()
""",
            '"heritage,true,false,false,true,true,false,true,1"',
        )

    def test_shape_of_proxies(self):
        # Compiled code that saw proxies only finds the handler and the target of a proxy by its shape.
        self.check_restored(
            "var proxy = new Proxy({}, { get: () => 42 });",
            """
function read(object) { return object.x; }
let sum = 0;
for (let i = 0; i < 100_000; ++i) sum += read(proxy);
sum === 4_200_000 && read(Object.create(null)) === undefined && read(proxy) === 42
""",
            "true",
        )

    def test_targets_of_proxies(self):
        # The mark of a target turns shortcuts for the elements of arrays off, and a proxy that is not saved leaves none.
        self.env["LIBJS_CHECK_STATE"] = "1"
        for use_of_proxy, expected in (
            ("", '"set by script 1,has an own 1: false,inherited 2"'),
            ("proxy[3] = 3;", '"set by script 1,has an own 1: false,inherited 2,trapped 3"'),
        ):
            with self.subTest(use_of_proxy=use_of_proxy):
                self.check_restored(
                    """
const log = {}; let count = 0;
const say = text => { log[count++] = text; };
function* run() {
    const target = [0, , , , 4];
    const proxy = new Proxy(target, { set(target, key, value) { say(`trapped ${key}`); return true; } });
    yield;
    target[1] = 1;
    say(`has an own 1: ${Object.hasOwn(target, 1)}`);
    say(target[2]);
    USE_OF_PROXY
}
const paused = run();
paused.next();
""".replace("USE_OF_PROXY", use_of_proxy),
                    """
Object.defineProperty(Array.prototype, 1, { set(value) { say(`set by script ${value}`); }, configurable: true });
Array.prototype[2] = "inherited 2";
paused.next();
delete Array.prototype[1];
delete Array.prototype[2];
Object.values(log).join();
""",
                    expected,
                )

    def test_root_shapes(self):
        # Shapes are what caches and compiled code know objects by, so a loaded one has to start with that of a new one.
        self.env["LIBJS_CHECK_STATE"] = "1"
        (self.directory / "module.mjs").write_text("export const exported = 1;")
        self.check_restored(
            """
const kept = {};
import("./module.mjs").then(namespace => { kept.namespace = namespace; });
const pending = new Promise((...functions) => { kept.resolvingFunctions = functions; });
const elementFunctions = [];
const thenable = { then(...functions) { elementFunctions.push(functions); } };
Promise.all([thenable]);
Promise.allSettled([thenable]);
Promise.any([thenable]);
kept.elementFunctions = elementFunctions;
kept.promise = pending;
kept.ofFunctions = [function () {}, () => 1, async () => 1, function* () {}, async function* () {}, { m() {} }.m,
    class {}, class extends Array {}, Math.max.bind(null, 1), new Proxy(function () {}, {})];
kept.ofArguments = [(function (a) { return arguments; })(1, 2), (function () { "use strict"; return arguments; })(1)];
kept.primitives = [1, true, "text", Symbol("s"), 1n].map(Object);
kept.collections = [new Map([[1, 2]]), new Set([1]), new WeakMap(), new WeakSet(), new WeakRef(kept)];
kept.registry = new FinalizationRegistry(() => {});
function* numbers() { yield 1; yield 2; }
const generator = numbers();
generator.next();
const asyncGenerator = (async function* () { yield 1; await pending; })();
asyncGenerator.next();
asyncGenerator.next();
(async () => { for await (const value of [pending]) kept.never = value; })();
const flat = [1].values().flatMap(() => [1, 2]);
flat.next();
kept.iterators = [generator, asyncGenerator, flat, [1].values(), "ab"[Symbol.iterator](), "ab".matchAll(/a/g),
    new Map([[1, 2]]).entries(), new Set([1]).values(), [1, 2].values().map(x => x),
    Iterator.from({ next() { return { done: true }; } }), new (class extends Iterator {})()];
for (const make of [() => Iterator.concat([1], [2]), () => Iterator.zip([[1], [2]]), () => [1, 2, 3].values().windows(2)]) {
    try {
        const iterator = make();
        iterator.next();
        kept.iterators.push(iterator);
    } catch {}
}
kept.errors = [new Error("e"), new EvalError(), new RangeError(), new ReferenceError(), new SyntaxError(),
    new TypeError(), new URIError(), new AggregateError([]), new SuppressedError()];
const buffer = new ArrayBuffer(16);
kept.views = [Uint8Array, Uint8ClampedArray, Uint16Array, Uint32Array, BigUint64Array, Int8Array, Int16Array,
    Int32Array, BigInt64Array, Float16Array, Float32Array, Float64Array, DataView].map(View => new View(buffer));
const collator = new Intl.Collator("en"), number = new Intl.NumberFormat("en"), date = new Intl.DateTimeFormat("en");
const segments = new Intl.Segmenter("en").segment("ab");
kept.intl = [new Intl.Locale("en"), collator, collator.compare, number, number.format, date, date.format,
    new Intl.ListFormat("en"), new Intl.DisplayNames("en", { type: "region" }), new Intl.Segmenter("en"), segments,
    segments[Symbol.iterator](), new Intl.PluralRules("en"), new Intl.DurationFormat("en"),
    new Intl.RelativeTimeFormat("en")];
const zoned = Temporal.ZonedDateTime.from("2026-12-31T10:00[UTC]");
kept.temporal = [zoned, zoned.toInstant(), zoned.toPlainDate(), zoned.toPlainTime(), zoned.toPlainDateTime(),
    zoned.toPlainDate().toPlainMonthDay(), zoned.toPlainDate().toPlainYearMonth(), new Temporal.Duration(1)];
kept.others = [{}, { a: 1 }, Object.create(null), Object.create({}), [1], [1, , 2], /a/g, /a(?<b>b)/.exec("ab"),
    new Date(0), JSON.rawJSON("1"), new DisposableStack(), new AsyncDisposableStack(), new Proxy({}, {}),
    new Proxy([], {}), (() => { try { null.x; } catch (error) { return error; } })()];
kept.ofSubclasses = [Object, Array, Map, Set, Promise, Date, RegExp, Error, Uint8Array, ArrayBuffer, Number, WeakMap,
    Intl.DateTimeFormat, Function].map(Base => Reflect.construct(class extends Base {}, Base === Promise ? [() => {}] : []));
kept.withOtherPrototypes = [null, Object.prototype, {}, Array.prototype].flatMap(prototype =>
    [{}, [], new Map(), new Date(0), /a/, () => 1, new Uint8Array(1), new Error()].map(
        object => Object.setPrototypeOf(object, prototype)));
kept.withProperties = [new Map(), /a/, () => 1, new Uint8Array(1), pending, new Date(0)].map(
    object => Object.assign(object, { extra: 1 }));
""",
            "Object.keys(kept).length",
            "18",
        )

    def test_array_prototype_length(self):
        self.check_restored("Array.prototype.length = 5;", "Array.prototype.length", "5")
        self.check_restored(
            "Array.prototype[2] = 42; Array.prototype.length = 5;",
            "[].length === 0 && [][2] === 42 && Array.prototype.length === 5",
            "true",
        )

    def test_array_prototype_read_only_length(self):
        self.check_restored(
            "Object.defineProperty(Array.prototype, 'length', {writable: false});",
            "Object.getOwnPropertyDescriptor(Array.prototype, 'length').writable",
            "false",
        )

    def test_displaced_intrinsics(self):
        self.check_restored("Array.prototype.extra = 42; Array = null;", "[].extra", "42")
        self.check_restored(
            "Array.prototype.extra = 42; Array.prototype.constructor = null; Array = null;",
            "[].extra === 42 && [].constructor === null && Array === null",
            "true",
        )
        self.check_restored(
            """
Promise.prototype.done = function() { return "patched"; };
var pending = (async () => 1)();
Promise = class MyPromise extends Promise {};
""",
            "pending.done() === 'patched' && (async () => 2)().done() === 'patched'",
            "true",
        )

    def test_builtin_property_order(self):
        self.check_restored(
            """
Math.abs.extra = 1;
delete Math.abs.name;
Object.defineProperty(Math.abs, 'name', {value: 'abs'});
""",
            "Object.getOwnPropertyNames(Math.abs).join(',')",
            '"length,extra,name"',
        )
        self.check_restored(
            """
var descriptor = Object.getOwnPropertyDescriptor(Math.abs, 'length');
delete Math.abs.length;
Object.defineProperty(Math.abs, 'length', descriptor);
""",
            "Object.getOwnPropertyNames(Math.abs).join(',')",
            '"name,length"',
        )

    def test_intl_fallback_symbol(self):
        for kind in ("DateTimeFormat", "NumberFormat"):
            with self.subTest(kind=kind):
                self.check_restored(
                    f"""
let ctor = Intl.{kind};
let wrapper = ctor.call(new ctor());
let original = Object.getOwnPropertySymbols(wrapper)[0];
let other = Symbol('IntlLegacyConstructedSymbol');
Intl = null;
""",
                    """
let seen;
let proxy = new Proxy(wrapper, {get(target, key) { seen = key; return target[key]; }});
ctor.prototype.resolvedOptions.call(proxy);
seen === original && seen !== other && seen.description === 'IntlLegacyConstructedSymbol'
""",
                    "true",
                )

    def test_requested_hour_cycle(self):
        # Ranges of hours are formatted by the locale, which has the hour cycle only if the page asked for it.
        self.check_restored(
            """
var formats = [["en-US", {}], ["en-US", { hourCycle: "h11" }], ["en-US-u-hc-h11", {}], ["en-US", { hour12: true }]].map(
    ([locale, options]) => new Intl.DateTimeFormat(locale, { ...options, hour: "numeric", timeZone: "UTC" }));
var formatRanges = () => formats.map(format => format.formatRange(0, 3_600_000)).join();
var ranges = formatRanges();
""",
            "formatRanges() === ranges",
            "true",
        )

    def test_bad_array_prototype_length(self):
        page = self.save("Array.prototype[2] = 42; Array.prototype.length = 5;")
        record = page.records["Builtin"]
        self.assertEqual(bytes(record[-4:]), bytes([1, 5, 1, 0]))
        record[-3] = 2
        self.refuse(page, "an element exceeds the length")

    def test_bad_builtin_property_order(self):
        page = self.save(
            "Math.abs.extra = 1; delete Math.abs.name; Object.defineProperty(Math.abs, 'name', {value:'abs'});"
        )
        record = page.records["Builtin"]
        self.assertEqual(bytes(record[-5:-3]), bytes([1, 3]))
        record[-1] = record[-2]
        self.refuse(page, "property order does not match the keys")

    def test_reordered_builtin_fields(self):
        page = self.save("Array.prototype[2] = 42; Array.prototype.length = 5;")
        fields = page.fields["Builtin"]
        reader = Reader(fields)
        self.assertEqual(reader.number(), 8)
        for _ in range(6):
            reader.block()
            reader.wire()
        fields[1:] = bytes(fields[reader.offset :]) + bytes(fields[1 : reader.offset])
        record = page.records["Builtin"]
        self.assertEqual(bytes(record[:8]), bytes(8))
        record[8:] = bytes(record[-4:]) + bytes(record[8:-4])
        result = self.load(page, "Array.prototype.length === 5 && [][2] === 42")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.strip(), "true")

    def test_state_other_kinds(self):
        self.env["LIBJS_CHECK_STATE"] = "1"
        page = self.save("var a = [17, 25]; Object.defineProperty(a, 'length', {writable: false});")
        fields = page.fields["Array"]
        first = 1 + 1 + len("[[Writable]] of length") + 1
        fields[1:] = bytes(fields[first:]) + bytes(fields[1:first])
        record = page.records["Array"]
        record[:] = bytes(record[1:]) + bytes(record[:1])
        result = self.load(page, "Object.getOwnPropertyDescriptor(a,'length').writable ? 0 : a[0]+a[1]")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.strip(), "42")

    def test_differences_are_reported_together(self):
        page = self.save("var a = [17];")
        page.data[page.meaning["Array"]] += 1
        page.fields["Array"][2] = ord("x")
        page.fields["Array"][-1] = 0
        errors = self.refuse(page, "the fields mean something else")
        for reason in ("the file does not have it", "this build does not have it", "became object"):
            self.assertIn(reason, errors)

    def test_language_values(self):
        for tag, reason in [(0, "a hole"), (8, "an accessor"), (7, "an internal cell")]:
            with self.subTest(tag=tag):
                page = self.save("var m = new Map([[1, 2], [3, 4]]);")
                entries = page.records["Map"]
                self.assertEqual(bytes(entries[-4:]), bytes([129, 130, 131, 132]))
                entries[-4] = tag
                if tag == 7:
                    entries[-3:-1] = bytes([page.kinds["GlobalEnvironment"], 0])
                self.refuse(page, reason)

    def test_checksum(self):
        self.env["LIBJS_STATE_CHECKSUM"] = "1"
        page = self.save("var a = [17];")
        self.assertEqual(self.load(page, "a[0]").stdout.strip(), "17")
        for index in (0, len(page.data) // 2, -1):
            page.data[index] ^= 1
            self.refuse(page, "checksum")
            page.data[index] ^= 1

    def test_duplicate_keys(self):
        page = self.save("var a = {x: 1, y: 2};")
        properties = page.tables["lists of properties"]
        properties[-2] = properties[-4]
        self.refuse(page, "property list repeats")
        page = self.save("var m = new Map([[1, 2], [3, 4]]);")
        entries = page.records["Map"]
        entries[-2] = entries[-4]
        self.refuse(page, "same key twice")
        page = self.save("var f = (function(a,b){return ()=>[a,b]})(3,4);")
        bindings = page.tables["lists of bindings"]
        bindings[-2] = bindings[-4]
        self.refuse(page, "binding twice")

    def test_prototype_cycle(self):
        page = self.save("var a = {x: 42};")
        page.tables["lists of properties"][2:4] = bytes([page.kinds["Object"], 0])
        self.refuse(page, "prototype chain contains a cycle")

    def test_environment_cycle(self):
        page = self.save("var f = (function(a,b){return ()=>[a,b]})(3,4);")
        page.heads["DeclarativeEnvironment"][1:3] = bytes([page.kinds["DeclarativeEnvironment"], 0])
        self.refuse(page, "outer environment chain contains a cycle")

    def test_target_cycles(self):
        page = self.save("var b = (function f(){}).bind(null);")
        bound = page.records["BoundFunction"]
        self.assertEqual(bound[-4], page.kinds["Function"])
        bound[-4] = page.kinds["BoundFunction"]
        self.refuse(page, "target chain contains a cycle")
        page = self.save("var p = new Proxy({}, {});")
        page.records["Proxy"][2:4] = bytes([page.kinds["Proxy"], 0])
        self.refuse(page, "target chain contains a cycle")

    def test_reaction_cycle(self):
        page = self.save("var p = new Promise(()=>{}); p.then(()=>3); p.then(()=>4);")
        reactions = page.records["PromiseReaction"]
        next_reference = bytes(reactions).index(bytes([1, page.kinds["PromiseReaction"], 1]))
        reactions[next_reference + 2] = 0
        self.refuse(page, "reaction list contains a cycle")

    def test_private_symbol_cannot_escape(self):
        page = self.save("var m = new Map([[Symbol(), 1]]);")
        page.heads["Symbol"][0] = 3
        self.refuse(page, "private name in a value")
        page = self.save("var a = {[Symbol()]: 42};")
        page.heads["Symbol"][0] = 3
        self.refuse(page, "private name and a public symbol")

    def test_private_declaration(self):
        source = "class K { #p = 1; get p() {return this.#p;} } var k = new K();"
        page = self.save(source)
        self.assertEqual(self.load(page, "k.p").stdout.strip(), "1")
        names = page.records["PrivateEnvironment"]
        names[bytes(names).index(b"p")] = ord("q")
        self.refuse(page, "private names differ")
        page = self.save(source)
        page.heads["Symbol"][0] = 2
        self.refuse(page, "private name")

    def test_function_storage_mutations(self):
        source = """
var a = { n: 1 }; var b = Object.create(a); b.m = 2; var c = [1, , 3, "x"];
class K { #p = 1; get p() { return this.#p; } } var k = new K();
var m = new Map([[a, "one"], ["k", b]]); function outer(q) { let z = q; return () => z++; }
var f = outer(5); var d = new Date(7); var e = [f, k, m];
"""
        page = self.save(source)
        for offset in (4, 9, 34):
            with self.subTest(offset=offset):
                record = page.records["Function"]
                self.assertEqual(record[offset], 0)
                record[offset] ^= 1
                self.refuse(page, "damaged")
                record[offset] ^= 1

    def test_elements(self):
        page = self.save("var f = function(){}; f[0] = 42;")
        result = self.load(page, "f[0]")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.strip(), "42")
        page = self.save("var a = new Uint8Array(1);")
        page.records["Uint8Array"][1] = 1
        self.refuse(page, "no ordinary indexed storage")
        page = self.save("var a = [1,,2];")
        page.records["Array"][-2] = 0
        self.refuse(page, "holes")

    def test_holes_among_many_elements(self):
        make_array = """
var array = [];
for (let i = 0; i <= 1 << 16; ++i) array.push(0);
while (array.length <= 1 << 26) array = array.concat(array);
var length = array.length;
array[length - 1] = 42;
"""
        for name, make_holes in (
            ("few", "delete array[length - 2];"),
            ("most", "for (let i = 0; i < length - 1; ++i) delete array[i];"),
        ):
            with self.subTest(holes=name):
                self.check_restored(
                    make_array + make_holes,
                    "[array.length === length, length - 2 in array, array[length - 1]].join()",
                    '"true,false,42"',
                )

    def test_view_bounds(self):
        page = self.save("var a = new Uint8Array(1);")
        page.records["Uint8Array"][-1] = 1
        self.refuse(page, "invalid offset or length")

    def test_reference_type(self):
        page = self.save("var b = (function f(){}).bind(null); var o = {};")
        page.records["BoundFunction"][-4:-2] = bytes([page.kinds["Object"], 0])
        self.refuse(page, "in place of")

    def test_changed_heads_and_tables(self):
        for name in ("Function", "FunctionEnvironment", "Object", "Script", "functions", "lists of bindings"):
            with self.subTest(name=name):
                page = self.save("var f = (function(a) { return () => a + this.b; }).call({b: 1}, 3);")
                wire = page.wires[name]
                self.assertEqual(self.load(page, "f()").stdout.strip(), "4")
                if len(wire) == 1:
                    wire[0] = 4
                else:
                    wire[3] ^= 1
                self.refuse(page, name)

    def test_scopes_of_environments(self):
        # Both functions close over a variable x, in environments that look the same.
        source = (
            "var f = (() => { let x = 1; { let x = 2; return [() => x, () => { let y; { let x = 3; } }]; } })()[0];"
        )
        page = self.save(source)
        self.assertEqual(self.load(page, "f()").stdout.strip(), "2")
        scopes = page.tables["scopes of the lists of bindings"]
        self.assertEqual(scopes[-2], 7)
        scopes[-1] = source.index("{ let x = 1")
        self.refuse(page, "of another scope")

    def test_registers_of_paused_functions(self):
        page = self.save("""
var go; const gate = new Promise(resolve => go = resolve); var log = [];
(async () => { { let y = 5; log.push(() => ++y); await gate; log.push(() => y); } })();
(async () => { for (const x of [7, 8]) { await gate; log.push(x); } })();
""")
        result = self.load(page, "go(); 0")
        self.assertEqual(result.returncode, 0, result.stderr)
        frames = page.records["AsyncFunction"]
        # The environment that the function started in is in a register: what it holds, and the tag and kind of a reference.
        block = bytes(frames).rindex(bytes([1, 7, page.kinds["GlobalEnvironment"]]))
        for kind in ("Function", "Script"):
            with self.subTest(kind=kind):
                before = bytes(frames[block : block + 4])
                frames[block + 2 : block + 4] = bytes([page.kinds[kind], 0])
                self.refuse(page, "its code puts something else into register")
                frames[block : block + 4] = before
        # A register that the file says is something else than this build's code has there.
        frames[block] = 4
        self.refuse(page, 'holds "disposable resources"')
        frames[block] = 1
        # The array that the loop goes through by an index.
        array = bytes(frames).index(bytes([6, 11]))
        frames[array + 1] = 12
        self.refuse(page, "something else than an array by an index")

    def test_environments_of_paused_functions(self):
        page = self.save("""
var go; const gate = new Promise(resolve => go = resolve); var log = [];
var one = (() => { let a = 1, b = 2; return () => a + b; })();
(async function f() { let y = 5; log.push(() => ++y); await gate; log.push(() => y); })();
""")
        self.assertEqual(self.load(page, "go(); 0").returncode, 0)
        frames = page.records["AsyncFunction"]
        kind = page.kinds["DeclarativeEnvironment"]
        places = [at for at in range(len(frames) - 2) if frames[at] == 1 and frames[at + 1] == kind]
        self.assertTrue(places)
        for place in places:
            with self.subTest(place=place):
                frames[place + 2] ^= 1
                self.refuse(page, "it runs in another environment than its code makes")
                frames[place + 2] ^= 1

    def test_oversized_count(self):
        page = self.save("var a = [17];")
        page.records["Array"][2] = 255
        self.refuse(page, "damaged")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("js", type=Path)
    args, remaining = parser.parse_known_args()
    StateTests.js = args.js.resolve()
    unittest.main(argv=[__file__, *remaining])
