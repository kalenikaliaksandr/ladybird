/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! What the engine and the browser keep for themselves, and what every window makes for itself again.

use super::groups::{Group, NOTHING, object};
use super::{Obstacle, window};
use crate::html::navigation::Navigation;
use crate::media_capabilities_api::media_capabilities::MediaCapabilities;
use crate::page::state::PageStateRef;

pub(super) const GROUP: Group = Group {
    kinds: &[crate::html::microtask_queue::JOB_CALLBACK_HOST_DEFINED],
    window_parts: window::PARTS,
    made_again: &[
        "AnimationFrameCallbacks",
        "BrowsingContext",
        "CacheStorage",
        "ClassicScript",
        "Clipboard",
        "CookieStore",
        "CredentialsContainer",
        "CrossOriginPropertyDescriptorMap",
        "Crypto",
        "DOMStringList",
        "DevToolsConsole",
        "DocumentFavicons",
        "EventLoop",
        "External",
        "Favicon",
        "FindInPage",
        "Function",
        "HTMLGlobalTimers",
        "HTMLScriptJavaScriptState",
        "HTMLScriptingAgentData",
        "HTMLTimer",
        "HTMLTimerArguments",
        "HTMLTimerTask",
        "HeadlessPageClient",
        "History",
        "HistoryExecutor",
        "IDBFactory",
        "IndexedDBStorage",
        "Internals",
        "LocalNavigable",
        "LocalTraversableNavigable",
        "Location",
        "LockManager",
        "MapOfPreloadedResources",
        "MediaCapabilities",
        "MediaDevices",
        "MimeType",
        "MimeTypeArray",
        "ModuleScript",
        "NavigableScrolling",
        "Navigation",
        "NavigationActivation",
        "NavigationHistoryEntry",
        "Navigator",
        "Page",
        "PageClient",
        "PageState",
        "Permissions",
        "Plugin",
        "PluginArray",
        "Pointer",
        "Pointers",
        "PreloadEntry",
        "RealmData",
        "RealmExecutionContext",
        "RemoteNavigable",
        "RemoteWindow",
        "SVGPageClient",
        "Screen",
        "ScreenOrientation",
        "ServiceWorkerContainer",
        "SharedResponses",
        "Storage",
        "StorageManager",
        "SubtleCrypto",
        "TaskQueue",
        "Timer",
        "TrustedTypePolicyFactory",
        "UserActivation",
        "VisualViewport",
        "WaitingSteps",
        "WebDriverActionExecutor",
        "WebDriverBiDiHandleTarget",
        "WebDriverElementLocator",
        "WebDriverScriptArguments",
        "WebDriverScriptExecution",
        "WebLocksAgentObjects",
        // The parts of a window have what these keep.
        "Window",
        "WindowEnvironmentSettingsObject",
        "WindowIdleCallbacks",
        "WindowProxy",
        "WindowState",
        "WrapperWorld",
    ],
    what_would_be_lost: &[
        ("MediaCapabilities", |cell| {
            object::<MediaCapabilities>(cell)
                .has_unanswered_questions()
                .then(|| Obstacle::that_passes("media-capabilities/decodingInfo(): is under way"))
        }),
        ("Navigation", |cell| {
            object::<Navigation>(cell)
                .has_navigation_to_finish()
                .then(|| Obstacle::that_passes("a navigation whose handlers are under way"))
        }),
        ("PageState", |cell| {
            // SAFETY: The name is that of the class.
            let page: PageStateRef = unsafe { cell.cast_unchecked() };
            page.what_would_be_lost()
        }),
        (
            "ModuleScript",
            crate::html::module_map::what_would_be_lost_with_module_script,
        ),
        (
            "WaitingSteps",
            crate::bindings::promise::what_is_lost_with_waiting_steps,
        ),
    ],
    ..NOTHING
};
