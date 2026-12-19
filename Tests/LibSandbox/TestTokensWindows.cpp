/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#include <AK/Array.h>
#include <AK/FixedArray.h>
#include <AudioServer/SandboxPolicy.h>
#include <CameraServer/SandboxPolicy.h>
#include <Compositor/SandboxPolicy.h>
#include <ImageDecoder/SandboxPolicy.h>
#include <LibCore/Process.h>
#include <LibSandbox/Sandbox.h>
#include <LibSandbox/TokenWindows.h>
#include <LibTest/TestCase.h>
#include <MediaServer/SandboxPolicy.h>
#include <RequestServer/SandboxPolicy.h>
#include <Services/RendererSandboxPolicy.h>
#include <VideoDecoderServer/SandboxPolicy.h>
#include <WebRTCClient/SandboxPolicy.h>

#include <AK/Windows.h>

// What a helper is allowed on Windows is decided by the tokens and the job that it is launched with, which these tests
// make as its launcher would, without launching a helper.

using Sandbox::Confinement;
using Sandbox::SystemService;

// Whether what is open to the well-known group is open to a process on the token as well, as far as the restricting
// identifiers of the token go.
static bool is_restricted_to(void* token, WELL_KNOWN_SID_TYPE group)
{
    Array<u8, SECURITY_MAX_SID_SIZE> group_sid {};
    auto group_sid_size = static_cast<DWORD>(group_sid.size());
    VERIFY(CreateWellKnownSid(group, nullptr, group_sid.data(), &group_sid_size));

    DWORD size = 0;
    VERIFY(!GetTokenInformation(token, TokenRestrictedSids, nullptr, 0, &size) && GetLastError() == ERROR_INSUFFICIENT_BUFFER);
    auto information = MUST(FixedArray<u8>::create(size));
    VERIFY(GetTokenInformation(token, TokenRestrictedSids, information.data(), size, &size));
    auto const* restricting = reinterpret_cast<TOKEN_GROUPS const*>(information.data());
    for (DWORD i = 0; i < restricting->GroupCount; ++i) {
        if (EqualSid(restricting->Groups[i].Sid, group_sid.data()))
            return true;
    }
    return false;
}

static constexpr DWORD all_of_the_desktop_but_windows_of_other_programs = JOB_OBJECT_UILIMIT_READCLIPBOARD
    | JOB_OBJECT_UILIMIT_WRITECLIPBOARD
    | JOB_OBJECT_UILIMIT_SYSTEMPARAMETERS
    | JOB_OBJECT_UILIMIT_DISPLAYSETTINGS
    | JOB_OBJECT_UILIMIT_GLOBALATOMS
    | JOB_OBJECT_UILIMIT_DESKTOP
    | JOB_OBJECT_UILIMIT_EXITWINDOWS;

// What the job of a helper with the policy keeps it from on the desktop, once the launcher has created the helper's
// process. The process is a copy of this test, which is created suspended and ended without having run.
static DWORD desktop_restrictions_of_job_for(Sandbox::Policy const& policy)
{
    auto sandbox = MUST(Sandbox::prepare_launch(policy));
    VERIFY(sandbox);

    Array<wchar_t, MAX_PATH> path {};
    VERIFY(GetModuleFileNameW(nullptr, path.data(), static_cast<DWORD>(path.size())) < path.size());
    STARTUPINFOW startup_information {};
    startup_information.cb = sizeof(startup_information);
    PROCESS_INFORMATION process_information {};
    VERIFY(CreateProcessW(path.data(), nullptr, nullptr, nullptr, FALSE, CREATE_SUSPENDED, nullptr, nullptr, &startup_information, &process_information));
    auto result = sandbox->did_create_suspended_process(process_information.hProcess, process_information.hThread);
    TerminateProcess(process_information.hProcess, 0);
    CloseHandle(process_information.hThread);
    CloseHandle(process_information.hProcess);
    MUST(result);

    JOBOBJECT_BASIC_UI_RESTRICTIONS restrictions {};
    VERIFY(QueryInformationJobObject(sandbox->windows_attributes().job, JobObjectBasicUIRestrictions, &restrictions, sizeof(restrictions), nullptr));
    return restrictions.UIRestrictionsClass;
}

TEST_CASE(a_helper_that_captures_the_screen_is_allowed_what_interactive_users_are)
{
    Sandbox::Policy policy { .name = "screen-capture-test"sv, .system_services = SystemService::ScreenCapture };
    EXPECT(Sandbox::confinement_of(policy) == Confinement::Limited);
    EXPECT(Sandbox::is_allowed_what_interactive_users_are(policy));
    // The window system is where the windows to capture are, and capturing generates no code.
    EXPECT(!Sandbox::may_be_kept_from_the_window_system(policy));
    EXPECT(Sandbox::may_be_kept_from_generating_code(policy));

    auto tokens = MUST(Sandbox::create_tokens_for_helper(policy));
    EXPECT(is_restricted_to(tokens.primary.get(), WinInteractiveSid));
    EXPECT(is_restricted_to(tokens.primary.get(), WinWorldSid));
    EXPECT(!is_restricted_to(tokens.primary.get(), WinAuthenticatedUserSid));
}

TEST_CASE(no_other_helper_is_allowed_what_interactive_users_are)
{
    Vector<Sandbox::Policy> policies {
        AudioServer::sandbox_policy(),
        CameraServer::sandbox_policy(),
        Compositor::sandbox_policy("C:\\resources"sv),
        ImageDecoder::sandbox_policy(),
        MediaServer::sandbox_policy(),
        RequestServer::sandbox_policy({}, {}, {}),
        RendererSandbox::sandbox_policy("C:\\resources"sv),
        VideoDecoderServer::sandbox_policy(),
        WebRTCClient::sandbox_policy(WebRTCClient::NetworkAccess::Allowed),
        WebRTCClient::sandbox_policy(WebRTCClient::NetworkAccess::Denied),
    };
    for (auto const& policy : policies) {
        EXPECT(!Sandbox::is_allowed_what_interactive_users_are(policy));
        auto tokens = MUST(Sandbox::create_tokens_for_helper(policy));
        EXPECT(!is_restricted_to(tokens.primary.get(), WinInteractiveSid));
    }
}

TEST_CASE(a_helper_that_captures_the_screen_is_kept_from_all_of_the_desktop_but_windows_of_other_programs)
{
    Sandbox::Policy policy { .name = "screen-capture-test"sv, .system_services = SystemService::ScreenCapture };
    EXPECT(Sandbox::may_be_kept_from_the_desktop_apart_from_windows_of_other_programs(policy));
    EXPECT_EQ(desktop_restrictions_of_job_for(policy), all_of_the_desktop_but_windows_of_other_programs);
}

TEST_CASE(a_helper_in_lockdown_is_kept_from_all_of_the_desktop)
{
    auto policy = ImageDecoder::sandbox_policy();
    EXPECT(Sandbox::confinement_of(policy) == Confinement::Lockdown);
    EXPECT_EQ(desktop_restrictions_of_job_for(policy), all_of_the_desktop_but_windows_of_other_programs | JOB_OBJECT_UILIMIT_HANDLES);
}

TEST_CASE(no_other_helper_is_kept_from_the_desktop_apart_from_windows_of_other_programs)
{
    Vector<Sandbox::Policy> policies {
        AudioServer::sandbox_policy(),
        CameraServer::sandbox_policy(),
        Compositor::sandbox_policy("C:\\resources"sv),
        ImageDecoder::sandbox_policy(),
        MediaServer::sandbox_policy(),
        RequestServer::sandbox_policy({}, {}, {}),
        RendererSandbox::sandbox_policy("C:\\resources"sv),
        VideoDecoderServer::sandbox_policy(),
        WebRTCClient::sandbox_policy(WebRTCClient::NetworkAccess::Allowed),
        WebRTCClient::sandbox_policy(WebRTCClient::NetworkAccess::Denied),
    };
    for (auto const& policy : policies)
        EXPECT(!Sandbox::may_be_kept_from_the_desktop_apart_from_windows_of_other_programs(policy));

    // NB: Launching marks the paths of a policy on disk for good, so the job is made for a policy that has none.
    Sandbox::Policy camera_without_paths { .name = "camera-test"sv, .system_services = SystemService::Camera };
    EXPECT_EQ(desktop_restrictions_of_job_for(camera_without_paths), 0u);
}
