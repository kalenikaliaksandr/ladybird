#!/usr/bin/env python3

# Copyright (c) 2026-present, the Ladybird developers.
#
# SPDX-License-Identifier: BSD-2-Clause

"""Every flag in a LibWeb file with state_bits! must say what a saved page does with it."""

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

LOOSE_BIT = re.compile(r"\bconst\s+(\w+)\s*:\s*u\d+\s*=\s*\(?\s*1(?:_?u\d+)?\s*<<\s*\w+\s*\)?\s*;")


def main():
    files = subprocess.run(
        ["git", "ls-files", "--", "Libraries/LibWeb/*.rs"], capture_output=True, text=True, check=True
    ).stdout.splitlines()
    failures = []
    for file in files:
        source = pathlib.Path(file).read_text()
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
