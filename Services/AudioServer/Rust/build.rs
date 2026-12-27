/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use std::env;
use std::error::Error;
use std::path::PathBuf;

const ENDPOINTS: [&str; 2] = ["AudioServerControl", "AudioServerControlClient"];

fn main() -> Result<(), Box<dyn Error>> {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR")?);
    let out_dir = PathBuf::from(env::var("OUT_DIR")?);

    ladybird_build_support::link_lagom_libraries_for_tests_on_windows(&["core", "ipc"]);
    ladybird_build_support::generate_ipc_rust_modules(ENDPOINTS.map(|endpoint| {
        (
            manifest_dir.join("..").join(format!("{endpoint}.ipc")),
            out_dir.join(format!("{endpoint}Endpoint.rs")),
        )
    }))
}
