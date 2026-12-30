#!/usr/bin/env python3

# Copyright (c) 2026-present, the Ladybird developers.
#
# SPDX-License-Identifier: BSD-2-Clause

"""Exercise the private waiting_steps! macro with the LibJS metadata from cargo check."""

import argparse
import subprocess
import tempfile

from pathlib import Path


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("libjs", type=Path, help="liblibjs_rust-*.rmeta from the bindings build")
    libjs = parser.parse_args().libjs.resolve()
    bindings = Path(__file__).resolve().parents[2] / "Libraries/LibWeb/Bindings/Rust/src/bindings"
    definitions, invocation, _ = (bindings / "waiting_steps.rs").read_text().partition("\nwaiting_steps! {")
    if not invocation:
        raise RuntimeError("waiting_steps! invocation not found")

    example = """
use libjs_rust::api::{Trace, Visitor, Vm};
use libjs_rust::api::native_steps::OnceSteps;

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
"""
    valid = 'Example = "test/example", Example: written;'
    cases = [
        ("control", valid, None),
        ("unlisted", 'Second = "test/second", Second: written;', "Example` waits, but does not say"),
        ("duplicate", valid + 'Second = "test/example", Second: written;', "two kinds of steps have the same name"),
        ("missing_answer", 'Example = "test/example", Example: ;', "no rules expected"),
        ("missing_lose", 'Example = "test/example", Example: lost;', "Example: Lose"),
    ]
    deps = libjs.parent
    with tempfile.TemporaryDirectory() as directory:
        for name, entries, diagnostic in cases:
            source = Path(directory) / f"{name}.rs"
            source.write_text(definitions + example + invocation + entries + "}\n")
            result = subprocess.run(
                [
                    "rustc",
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
