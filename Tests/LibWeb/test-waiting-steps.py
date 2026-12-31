#!/usr/bin/env python3

# Copyright (c) 2026-present, the Ladybird developers.
#
# SPDX-License-Identifier: BSD-2-Clause

"""Exercise native_steps! with the LibJS that the bindings are built with."""

import argparse
import subprocess
import tempfile

from pathlib import Path


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("rustc", type=Path, help="the compiler that built the bindings")
    parser.add_argument("bindings", type=Path, help="the library of the bindings, with its dependencies next to it")
    args = parser.parse_args()
    deps = args.bindings.resolve().parent / "deps"
    # Earlier builds may have left others there.
    libjs = max(deps.glob("liblibjs_rust-*.rlib"), key=lambda path: path.stat().st_mtime)
    example = """
use libjs_rust::api::{ThrowCompletionOr, Trace, Value, Visitor, Vm};
use libjs_rust::api::native_steps::{NativeClosure, OnceSteps, function};
use libjs_rust::api::snapshot::{Loader, Refusal, SnapshotField, Wire, Writer};

#[derive(Clone)]
struct Example;
struct Second;

// SAFETY: Neither type holds any cells.
unsafe impl Trace for Example {
    fn trace<'a>(&'a self, _: &mut Visitor<'a>) {}
}
unsafe impl Trace for Second {
    fn trace<'a>(&'a self, _: &mut Visitor<'a>) {}
}

impl OnceSteps for Example {
    fn run(self, _: &Vm) {}
}

struct Function;

// SAFETY: It holds no cells.
unsafe impl Trace for Function {
    fn trace<'a>(&'a self, _: &mut Visitor<'a>) {}
}

impl NativeClosure for Function {
    fn call(&self, _: &Vm) -> ThrowCompletionOr<Value> {
        Ok(Value::UNDEFINED)
    }
}
"""
    has_a_form = """
impl SnapshotField for Function {
    fn wire() -> Wire {
        Wire::Boolean
    }

    fn write(&self, writer: &mut Writer<'_>) {
        writer.write_boolean(true);
    }

    fn read(loader: &mut Loader<'_>, _: &Wire) -> Result<Self, Refusal> {
        loader.read_boolean().map(|_| Self)
    }
}
"""
    steps = '"test/example" = Example: waited_for;'
    valid = steps + '"test/function" = Function: written function;'
    # Each has what is declared besides the example, the list, and the error, if it must not compile.
    cases = [
        ("control", has_a_form, valid, None),
        ("unlisted", has_a_form, steps, "Function` waits, but does not say"),
        (
            "duplicate",
            has_a_form,
            valid + '"test/example" = Second: waited_for;',
            "two kinds of steps have the same name",
        ),
        ("missing_answer", has_a_form, valid + '"test/second" = Second: ;', "no rules expected"),
        ("missing_lose", has_a_form, valid + '"test/second" = Second: lost;', "Second: Lose"),
        ("written_without_a_form", "", valid, "a page snapshot cannot write a `Function`"),
        (
            "part_without_a_form",
            has_a_form,
            valid + '"test/second" = Second: part_of "Test";',
            "cannot write a `Second`",
        ),
        ("wrong_holder", has_a_form, valid + '"test/second" = Second: written function;', "Second: NativeClosure"),
    ]
    with tempfile.TemporaryDirectory() as directory:
        for name, more, entries, diagnostic in cases:
            source = Path(directory) / f"{name}.rs"
            source.write_text(example + more + "libjs_rust::api::native_steps! {" + entries + "}\n")
            result = subprocess.run(
                [
                    args.rustc,
                    "--edition=2024",
                    "--crate-type=lib",
                    "--emit=metadata",
                    "--out-dir",
                    directory,
                    "--extern",
                    f"libjs_rust={libjs}",
                    "-L",
                    f"dependency={deps}",
                    "-L",
                    f"dependency={deps.parents[2] / deps.parent.name / 'deps'}",
                    source,
                ],
                # The toolchain that the source asks for.
                cwd=Path(__file__).parent,
                capture_output=True,
                text=True,
            )
            if diagnostic is None:
                if result.returncode:
                    raise RuntimeError(result.stderr)
                print("PASS control compiled")
            elif result.returncode != 1 or diagnostic not in result.stderr:
                raise RuntimeError(f"{name} expected {diagnostic!r}, got {result.returncode}\n{result.stderr}")
            else:
                print(f"PASS {name}  {next(line for line in result.stderr.splitlines() if diagnostic in line)}")


if __name__ == "__main__":
    main()
