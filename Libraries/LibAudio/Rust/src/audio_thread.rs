/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use std::thread::JoinHandle;

// Starts a thread that is heard when it runs late.
pub(crate) fn spawn_audio_thread(name: &str, main: impl FnOnce() + Send + 'static) -> JoinHandle<()> {
    std::thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            #[cfg(target_vendor = "apple")]
            libipc_rust::mach::set_current_thread_qos_to_user_interactive();
            main();
        })
        .expect("an audio thread starts")
}
