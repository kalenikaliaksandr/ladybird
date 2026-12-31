#!/usr/bin/env python3

# Copyright (c) 2026-present, the Ladybird developers.
#
# SPDX-License-Identifier: BSD-2-Clause

"""Every flag in a LibWeb file with state_bits! must say what a saved page does with it. What flags and the fields of types
with SnapshotInParts say must be there, and so must the classes that the tables of page snapshots name. A writer says what
becomes of each field that it leaves out."""

import pathlib
import re
import subprocess
import sys

# These bits describe classes or arguments to a call, and hold no object state.
OTHER_BITS = {
    "dom/event_target.rs": {
        "EVENT_TARGET_IS_RUST_EVENT_TARGET",
        "EVENT_TARGET_IS_WINDOW",
        "EVENT_TARGET_IS_WORKER_GLOBAL_SCOPE",
        "EVENT_TARGET_IS_DEDICATED_WORKER_GLOBAL_SCOPE",
        "EVENT_TARGET_IS_SHARED_WORKER_GLOBAL_SCOPE",
        "EVENT_TARGET_IS_SERVICE_WORKER_GLOBAL_SCOPE",
        "EVENT_TARGET_IS_WORKLET_GLOBAL_SCOPE",
        "EVENT_TARGET_IS_AUDIO_WORKLET_GLOBAL_SCOPE",
        "WRAPPABLE_IS_EVENT_TARGET_THAT_IS_NO_NODE",
    },
    "html/constraint_validation.rs": {"VALIDITY_STOP_AT_FIRST"},
    "ui_events/keyboard_event.rs": {"MOD_ALT", "MOD_CTRL", "MOD_SHIFT", "MOD_SUPER", "MOD_KEYPAD"},
}

LIBRARIES_WITH_FLAGS = ("Libraries/LibJS/*.rs", "Libraries/LibWeb/*.rs")
STATE_BITS = re.compile(r"\bstate_bits! \{.*?^(?P<indent> *)\}$", re.DOTALL | re.MULTILINE)
TYPE_IN_PARTS = re.compile(
    r"#\[derive\([^)]*\bSnapshotInParts\b[^)]*\)\][^{]*\bstruct (?P<name>\w+)[^{]*\{.*?^\}$", re.DOTALL | re.MULTILINE
)
# What asks a type with SnapshotInParts: a type that has it as a field, the table of elements, or code that names it. The
# compiler looks at the answers in the lists of built-in classes, none of which may need to be asked.
ASKED = re.compile(
    r"#\[snapshot\(in_parts\)\]\s*(?:pub(?:\([^)]*\))? )?(?:\w+: )?([^\n]*)|\bRustPayload for (\w+)|\b(\w+)::ANSWERS\b"
    r"|\brefuse_what_is_not_at_rest::<(\w+)>"
    r"|\b(?:built_in_classes_with_fields|slots_of_built_in_objects) \{([^}]*)\}"
)
ALIAS = re.compile(r"\btype (\w+) = ([^;]*);")
ANSWER = re.compile(r'\b(in_part|refused|quiet)\s+(?:= )?"([^"]*)"')
# The macros that stand for `_` in the pattern that takes a type apart.
ANSWER_IN_PATTERN = re.compile(r'\b(in_part|refused)!\(\s*"([^"]*)"\s*\)')
WINDOW_PART = re.compile(r'\bWindowPart \{\s*(?://[^\n]*\n\s*)*name: "([^"]*)"')
RECORD = re.compile(r"\b(?:struct|enum) (\w+)[^;{]*\{\n(.*?)^ *\}$", re.DOTALL | re.MULTILINE)
RECORD_WITHOUT_FIELDS = re.compile(r"\bstruct (\w+) \{\}$", re.MULTILINE)
RECORD_BY_HAND = re.compile(
    r'^impl[^{]* KindByHand for [^{]*\{.*?\bconst NAME: [^=]*= "([^"]*)";(.*?)^\}$', re.DOTALL | re.MULTILINE
)
KIND_BY_HAND = re.compile(
    r'^pub const \w+: Kind = (?:Kind \{|made_whole!\()\n    (?:name: )?"([^"]*)",\n(.*?)^[})];$',
    re.DOTALL | re.MULTILINE,
)
FIELD_BY_HAND = re.compile(r'\bField::new\(\s*"([^"]*)"')
NAMED_FIELD = re.compile(r'#\[snapshot\(\s*"([^"]*)"')
FIELD = re.compile(r"(?:^\s*|\{ |, )(?:pub(?:\([^)]*\))? )?(?:r#)?(\w+)(?=:| \{|\(|,$)", re.MULTILINE)

# How each kind of file gives a class its name.
CLASSES = {
    ".rs": re.compile(r'\bEmbedderClass::new\w*\(\s*"([^"]*)"|"(WebAssembly [a-z ]+)"'),
    ".h": re.compile(r"\bGC_CELL\((\w+)"),
    ".cpp": re.compile(r"\bGC_CELL\((\w+)"),
    ".idl": re.compile(r"^interface (\w+)", re.MULTILINE),
}
TABLES_OF_CLASSES = "Libraries/LibWeb/Bindings/Rust/src/snapshot/"
NAMES_ONLY = re.compile(r"\bmade_again: &\[(.*?)\],$", re.DOTALL | re.MULTILINE)
# The first text of an entry of a table with more than the name.
NAME_WITH_MORE = re.compile(r'\(\s*"([A-Z]\w*)",\s*(?:&\[|\||crate::|super::)')

# A function that takes something apart to save it, or to say what a file has no place for.
WRITER = re.compile(
    r"\bfn (?:\w*(?:saved|snapshot|would_be_lost)\w*[<(]|\w+(?:<[^>]*>)?\([^{;]*\bWriter<)[^{;]*\{", re.MULTILINE
)
PATTERN = re.compile(r"\blet (?:\w+::)*[A-Z]\w* \{(?P<fields>[^;]*?)\} = ")
FIELD_WITHOUT_ANSWER = re.compile(r"\b(\w+): _(?=[,\s])|(?<=[\s{])(\.\.)(?=[,\s])")

# What the compiler thread is given of the heap, and pictures of elements, which have nothing to do with saved pages.
OTHER_SNAPSHOTS = ("Libraries/LibJS/Rust/src/jit/", "Libraries/LibWeb/Rust/src/painting/")

LOOSE_BIT = re.compile(r"\bconst\s+(\w+)\s*:\s*u\d+\s*=\s*\(?\s*1(?:_?u\d+)?\s*<<\s*\w+\s*\)?\s*;")


def check_answers(sources):
    """Finds each `in_part` that names no field of a record, each `refused` that no refusal is about, and each type with
    answers that nothing asks for them."""
    answers = []
    fields = {}
    refusals = []
    types_in_parts = {}
    asked = set()
    aliases = {}
    for file, source in sources.items():
        for asking in ASKED.finditer(source):
            asked.update(re.findall(r"\w+", "".join(filter(None, asking.groups()))))
        aliases.update(ALIAS.findall(source))
        rest = source
        for has_answers in (STATE_BITS, TYPE_IN_PARTS):
            for body in has_answers.finditer(source):
                if name := body.groupdict().get("name"):
                    types_in_parts[name] = f"{file}:{source.count(chr(10), 0, body.start()) + 1}"
                for answer in ANSWER.finditer(body[0]):
                    line = source.count("\n", 0, body.start() + answer.start()) + 1
                    if answer[1] == "quiet":
                        refusals.append(answer[0])
                    else:
                        answers.append((f"{file}:{line}", *answer.groups()))
            rest = has_answers.sub("", rest)
        for answer in ANSWER_IN_PATTERN.finditer(source):
            answers.append((f"{file}:{source.count(chr(10), 0, answer.start()) + 1}", *answer.groups()))
        rest = ANSWER_IN_PATTERN.sub("", rest)
        refusals.append(rest)
        if "snapshot" not in source.lower():
            continue
        fields.setdefault("window", set()).update(WINDOW_PART.findall(source))
        for record in RECORD_WITHOUT_FIELDS.findall(source):
            fields.setdefault(record, set()).add("")
        for record, body in RECORD_BY_HAND.findall(source) + KIND_BY_HAND.findall(source):
            fields.setdefault(record, set()).update(FIELD_BY_HAND.findall(body))
        for record, body in RECORD.findall(source):
            names = set(NAMED_FIELD.findall(body)) | {name.replace("_", " ") for name in FIELD.findall(body)}
            fields.setdefault(record, set()).update(names)
    for place, answer, text in answers:
        if answer == "in_part":
            record, _, field = text.partition(": ")
            if field not in fields.get(record, ()):
                yield f'{place}: no record {record} has the field "{field}"'
        elif not any(f'"{text}' in source for source in refusals):
            yield f'{place}: nothing refuses a page with "{text}"'
    for alias in asked & aliases.keys():
        asked.update(re.findall(r"\w+", aliases[alias]))
    for name, place in types_in_parts.items():
        if name not in asked:
            yield f"{place}: nothing asks {name} what is not at rest"


def check_thrown_away_fields(sources):
    """Finds each field that a writer leaves out of a record and does not say why."""
    for file, source in sources.items():
        if file.startswith(OTHER_SNAPSHOTS):
            continue
        source = re.sub(r"//[^\n]*", lambda comment: " " * len(comment[0]), source)
        writers = [writer.start() for writer in WRITER.finditer(source)]
        functions = [function.start() for function in re.finditer(r"\bfn \w+", source)]
        for pattern in PATTERN.finditer(source) if writers else ():
            if max((start for start in functions if start < pattern.start()), default=-1) not in writers:
                continue
            for field in FIELD_WITHOUT_ANSWER.finditer(pattern["fields"]):
                line = source.count("\n", 0, pattern.start("fields") + field.start()) + 1
                yield f"{file}:{line}: say what becomes of {field[1] or 'the rest'} with made_again!, in_part!, refused! or lost!"


def check_class_names(sources):
    """Finds each class that a table names and that is not there, as after a new name for it."""
    names = ["EmbedderClass::new", '"WebAssembly ', "GC_CELL(", "^interface "]
    files = subprocess.run(
        ["git", "grep", "-l", *(word for name in names for word in ("-e", name)), "--", "Libraries", "Services"],
        capture_output=True,
        text=True,
        check=True,
    ).stdout.splitlines()
    classes = set()
    for file in map(pathlib.Path, files):
        if file.suffix not in CLASSES or str(file).startswith(TABLES_OF_CLASSES):
            continue
        for match in CLASSES[file.suffix].finditer(file.read_text()):
            classes.update(filter(None, match.groups()))
    for file, source in sources.items():
        if not file.startswith(TABLES_OF_CLASSES):
            continue
        names = [
            (table.start(1) + name.start(), name[1])
            for table in NAMES_ONLY.finditer(source)
            for name in re.finditer(r'"([^"]*)"', table[1])
        ]
        names.extend((name.start(), name[1]) for name in NAME_WITH_MORE.finditer(source))
        for at, name in names:
            if name not in classes:
                yield f'{file}:{source.count(chr(10), 0, at) + 1}: no class has the name "{name}"'


def main():
    files = subprocess.run(
        ["git", "ls-files", "--", *LIBRARIES_WITH_FLAGS], capture_output=True, text=True, check=True
    ).stdout.splitlines()
    sources = {file: pathlib.Path(file).read_text() for file in files}
    failures = [*check_answers(sources), *check_thrown_away_fields(sources), *check_class_names(sources)]
    for file, source in sources.items():
        if not file.startswith("Libraries/LibWeb/"):
            continue
        if "state_bits!" not in source:
            continue
        exceptions = OTHER_BITS.get(file.split("/src/")[-1], set())
        source = re.sub(r"//[^\n]*", "", source)
        for match in LOOSE_BIT.finditer(source):
            if match[1] not in exceptions:
                line = source.count("\n", 0, match.start()) + 1
                failures.append(f"{file}:{line}: declare {match[1]} with state_bits!")
    for failure in failures:
        print(failure)
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
