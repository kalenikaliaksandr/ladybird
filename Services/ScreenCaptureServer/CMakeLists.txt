import_rust_crate(MANIFEST_PATH Rust/Cargo.toml CRATE_NAME screencaptureserver_service FEATURES allocator)
# The crate calls into the C++ event loop and transports, and into the media vocabulary for the frames it makes, through
# their C interfaces. It only passes frames on, so it leaves out the codecs, which would load FFmpeg at startup.
target_link_libraries(screencaptureserver_service INTERFACE LibCore LibIPC LibMedia)
test_rust_crate(MANIFEST_PATH Rust/Cargo.toml CRATE_NAME screencaptureserver_service
    ENVIRONMENT "LADYBIRD_BUILD_DIRECTORY=${CMAKE_BINARY_DIR}" "LADYBIRD_LIBRARY_DIRECTORY=$<TARGET_LINKER_FILE_DIR:LibMedia>")
add_dependencies(screencaptureserver_service-test LibCore LibIPC LibMedia)

add_executable(ScreenCaptureServer main.cpp)

if (LINUX)
    target_sources(ScreenCaptureServer PRIVATE SandboxLinux.cpp)
elseif (APPLE)
    target_sources(ScreenCaptureServer PRIVATE SandboxMacOS.cpp)
endif()

target_include_directories(ScreenCaptureServer PRIVATE ${LADYBIRD_SOURCE_DIR}/Services/)

target_link_libraries(ScreenCaptureServer PRIVATE screencaptureserver_service LibCore LibMain LibSandbox)

if (WIN32)
    ladybird_windows_bin(ScreenCaptureServer CONSOLE)
endif()

set_target_properties(ScreenCaptureServer PROPERTIES OUTPUT_NAME ladybird-screen)
ladybird_sign_helper_process(ScreenCaptureServer)
