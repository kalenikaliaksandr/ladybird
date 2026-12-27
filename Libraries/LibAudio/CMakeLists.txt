# The AudioServer and its clients are crates. C++ has the types that it shares with them from the headers here.
add_library(LibAudio INTERFACE)
set_target_properties(LibAudio PROPERTIES EXPORT_NAME Audio)
ladybird_install_library_headers(LibAudio Audio)
add_lagom_library_install_rules(LibAudio ALIAS_NAME Audio)

test_rust_crate(MANIFEST_PATH Rust/Cargo.toml CRATE_NAME libaudio_rust IN audioserver_service FEATURES test-support)
add_rust_test_dependencies(libaudio_rust LibCore LibIPC)
