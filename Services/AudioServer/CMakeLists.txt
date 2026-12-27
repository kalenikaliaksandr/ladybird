include(audio)

# The platform backends of the crate are the only code in the tree that opens an audio device. PulseAudio's is a feature,
# as its library has to be installed.
set(AUDIOSERVER_FEATURES allocator)
if (LADYBIRD_AUDIO_BACKEND STREQUAL "PULSE")
    list(APPEND AUDIOSERVER_FEATURES pulseaudio)
endif()
import_rust_crate(MANIFEST_PATH Rust/Cargo.toml CRATE_NAME audioserver_service FEATURES ${AUDIOSERVER_FEATURES})
# The crate calls into the C++ event loop and transports through their C interfaces.
target_link_libraries(audioserver_service INTERFACE LibCore LibIPC)
if (LADYBIRD_AUDIO_BACKEND STREQUAL "PULSE")
    target_link_libraries(audioserver_service INTERFACE PkgConfig::PULSEAUDIO)
elseif (LADYBIRD_AUDIO_BACKEND STREQUAL "AUDIO_UNIT")
    target_link_libraries(audioserver_service INTERFACE "-framework AudioToolbox" "-framework CoreAudio" "-framework CoreFoundation")
elseif (DEFINED LADYBIRD_AUDIO_BACKEND AND NOT LADYBIRD_AUDIO_BACKEND STREQUAL "WASAPI")
    message(FATAL_ERROR "Please update ${CMAKE_CURRENT_LIST_FILE} for audio backend ${LADYBIRD_AUDIO_BACKEND}")
endif()
set(audioserver_test_options FEATURES test-support)
if (LADYBIRD_AUDIO_BACKEND STREQUAL "PULSE")
    # cargo links the test binary, and knows nothing of where pkg-config found the library.
    list(APPEND audioserver_test_options pulseaudio ENVIRONMENT "LIBRARY_PATH=${PULSEAUDIO_LIBDIR}")
endif()
test_rust_crate(MANIFEST_PATH Rust/Cargo.toml CRATE_NAME audioserver_service ${audioserver_test_options})
add_rust_test_dependencies(audioserver_service LibCore LibIPC)

add_executable(AudioServer main.cpp)

if (LINUX)
    target_sources(AudioServer PRIVATE SandboxLinux.cpp)
elseif (APPLE)
    target_sources(AudioServer PRIVATE SandboxMacOS.cpp)
endif()

target_include_directories(AudioServer PRIVATE ${LADYBIRD_SOURCE_DIR}/Services/)

target_link_libraries(AudioServer PRIVATE audioserver_service LibCore LibMain LibSandbox)

if (WIN32)
    ladybird_windows_bin(AudioServer CONSOLE)
endif()

set_target_properties(AudioServer PROPERTIES OUTPUT_NAME ladybird-audio)
ladybird_sign_helper_process(AudioServer)
