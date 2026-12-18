# The header of the vocabulary that libmedia_rust defines and C++ shares, LibMedia/VocabularyRustFFI.h, and the header
# of the enums that the FFmpeg shims of LibMediaCodecs exchange with libmediadecoders_rust. A crate of its own writes
# them, so that the C++ that includes them waits for the headers alone, not for the crates.
generate_rust_ffi_headers(
    MANIFEST_PATH Rust/vocabulary_headers/Cargo.toml
    CRATE_NAME libmedia_vocabulary_headers
    FFI_OUTPUT_DIR ${CMAKE_BINARY_DIR}/Libraries
    FFI_HEADERS
        LibMedia/VocabularyRustFFI.h
        LibMediaCodecs/FFmpeg/FFmpegShimRustFFI.h
)

set(SOURCES
    FramePlaneLayout.cpp
    RustProcessState.cpp
)

ladybird_lib(LibMedia media EXPLICIT_SYMBOL_EXPORT)
add_dependencies(LibMedia libmedia_vocabulary_headers-ffi-headers)
# LibMedia uses Gfx::IntSize without linking LibGfx, and the header that declares it includes these.
add_dependencies(LibMedia generate_PointCodecs.h generate_SizeCodecs.h)

test_rust_crate(MANIFEST_PATH Rust/Cargo.toml CRATE_NAME libmedia_rust
    ENVIRONMENT "LADYBIRD_BUILD_DIRECTORY=${CMAKE_BINARY_DIR}" "LADYBIRD_LIBRARY_DIRECTORY=$<TARGET_LINKER_FILE_DIR:LibMedia>")
add_dependencies(libmedia_rust-test LibCore LibIPC LibMedia)
