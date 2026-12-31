/*
 * Copyright (c) 2021-2023, Andreas Kling <andreas@ladybird.org>
 * Copyright (c) 2022, networkException <networkexception@serenityos.org>
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The JavaScript side of HTML's scripts, https://html.spec.whatwg.org/multipage/webappapis.html#concept-script.
//!
//! LibWeb's C++ HTML::Script, and its HTML::ClassicScript and HTML::ModuleScript subclasses, keep what C++ uses as
//! typed data: the settings object, the base URL, the filename and the muted errors. Everything else that a script has
//! lives here, in a ScriptJavaScriptState cell that Rust allocates, reads and traces, and that the C++ script only
//! holds as an opaque cell: the script's record, its parse error and the position of that error, its error to rethrow
//! and its fetch options.
//!
//! The steps of creating a script run here too. C++ only allocates the script. Running scripts (running_scripts.rs),
//! fetching them (fetching.rs), loading their imports (module_loading.rs) and reporting their errors
//! (exception_reporting.rs) read the state directly, and C++ callers that need a script's error to rethrow ask for a
//! typed operation, such as rejecting a promise with it.
//!
//! Fetched scripts are compiled by a ScriptCompilation (script_compilation.rs), which the steps here take the program
//! from.
//!
//! The source code of a script's record is registered with the script registry of its responsible document
//! (script_registry.rs), which DevTools reads it from.

use crate::bindings::global_object::window_from_global_object;
use crate::snapshot::is_of_other_world;
use crate::snapshot::prelude::*;
use core::cell::Cell;
use core::ffi::c_void;
use core::ptr::NonNull;

use ak::Utf16String;
use libjs_rust::api::{
    EmbedderCell, EmbedderClass, EmbedderValue, ErrorKind, ForeignCellSlot, Gc, Module, Object, ParserError,
    ProgramType, Realm, RecordedCell, Script, ScriptOrModule, SourceCode, SourceTextModule, Trace, Utf16View, Value,
    Vm, create_text_module, parse_json_module,
};
use liburl_rust::{BasicParseOptions, RustUrl, Url, basic_parse};

use crate::bindings::conversions::ToJs;
use crate::bindings::cpp_cell::{CppCell, LentCppCell, cpp_class};
use crate::bindings::environment_settings_object::CppEnvironmentSettingsObject;
use crate::bindings::environment_settings_object::settings_object_of_realm;
use crate::bindings::interface::with_temporary_execution_context;
use crate::bindings::world::with_call_context;
use crate::css::css_rule::on_main_thread;
use crate::css::css_style_sheet::{CSSStyleSheet, CSSStyleSheetInit, MediaListOrDOMString};
use crate::fetch::infrastructure::http::requests::ParserMetadata;
use crate::fetch::request::{ReferrerPolicy, RequestCredentials, RequestPriority};
use crate::html::environments::is_scripting_disabled;
use crate::html::script_compilation::ScriptCompilation;
use crate::html::script_fetch_options::ScriptFetchOptions;
use crate::html::script_registry::{ScriptSources, register_javascript_source as register_javascript_source_with};

unsafe extern "C" {
    /// A new HTML::ClassicScript with the settings object, the base URL, the filename, which the caller lends, and the
    /// muted errors.
    fn web_html_allocate_a_classic_script(
        settings_object: *mut c_void,
        base_url: *const RustUrl,
        filename: usize,
        muted_errors: bool,
    ) -> *mut c_void;

    /// A new HTML::ModuleScript with the settings object, the base URL, or null, and the filename, which the caller
    /// lends.
    fn web_html_allocate_a_module_script(
        settings_object: *mut c_void,
        base_url: *const RustUrl,
        filename: usize,
    ) -> *mut c_void;

    /// The ScriptJavaScriptState cell that the HTML::Script holds, or null if it has none yet.
    fn web_html_script_javascript_state(script: *mut c_void) -> *mut c_void;

    /// Gives the HTML::Script the ScriptJavaScriptState cell, which it keeps alive from then on.
    fn web_html_script_set_javascript_state(script: *mut c_void, state: *mut c_void);

    /// The slot of the sources of the script registry of the HTML::Script's responsible document, or null if it has
    /// none.
    fn web_html_script_sources_of_script(script: *mut c_void) -> *mut *mut c_void;

    /// Describes the script that the source code of the HTML::Script's record is registered under with the script
    /// registry of its responsible document, for DevTools.
    fn web_html_did_register_javascript_source(
        script: *mut c_void,
        script_id: u64,
        is_inline_source: bool,
        source_line_number: usize,
        source_length: usize,
    );

}

/// What an HTML::Script holds of JavaScript.
#[derive(Trace)]
pub(crate) struct ScriptJavaScriptState {
    /// https://html.spec.whatwg.org/multipage/webappapis.html#concept-script-record
    record: RecordedCell<ScriptOrModule>,

    /// https://html.spec.whatwg.org/multipage/webappapis.html#concept-script-parse-error
    parse_error: RecordedCell<Value>,

    /// The line and column of the parse error, if it is a syntax error of the script's source.
    /// NB: A parse error is created before the script runs, so it has no source location of its own.
    parse_error_position: Cell<Option<(u32, u32)>>,

    /// https://html.spec.whatwg.org/multipage/webappapis.html#concept-script-error-to-rethrow
    error_to_rethrow: RecordedCell<Value>,

    /// The realm of the wrapper world other than the main one that a classic script is of, whose settings object is
    /// that of the script, if any. Its record is in that realm, and it reports its errors to the global object of that
    /// realm.
    world_realm: RecordedCell<Option<Gc<Realm>>>,

    /// https://html.spec.whatwg.org/multipage/webappapis.html#concept-script-script-fetch-options
    #[gc(untraced)]
    fetch_options: ScriptFetchOptions,
}

static SCRIPT_JAVASCRIPT_STATE_CLASS: EmbedderClass<ScriptJavaScriptState> =
    EmbedderClass::new("HTMLScriptJavaScriptState");

impl EmbedderValue for ScriptJavaScriptState {
    const CLASS: &'static EmbedderClass<Self> = &SCRIPT_JAVASCRIPT_STATE_CLASS;
}

impl ScriptJavaScriptState {
    /// The script's record, a Script Record, if it is a classic script that has one.
    pub(crate) fn script_record(&self) -> Option<Gc<Script>> {
        match self.record.get() {
            ScriptOrModule::Script(record) => Some(record),
            _ => None,
        }
    }

    /// The script's record, a Module Record, if it is a module script that has one.
    pub(crate) fn module_record(&self) -> Option<Gc<Module>> {
        match self.record.get() {
            ScriptOrModule::Module(record) => Some(record),
            _ => None,
        }
    }

    pub(crate) fn parse_error(&self) -> Value {
        self.parse_error.get()
    }

    pub(crate) fn parse_error_position(&self) -> Option<(u32, u32)> {
        self.parse_error_position.get()
    }

    pub(crate) fn error_to_rethrow(&self) -> Value {
        self.error_to_rethrow.get()
    }

    pub(crate) fn set_error_to_rethrow(&self, error: Value) {
        self.error_to_rethrow.set(error);
    }

    pub(crate) fn world_realm(&self) -> Option<Gc<Realm>> {
        self.world_realm.get()
    }

    /// The realm of the script, given its settings object: the realm of the wrapper world other than the main one that
    /// it is of, if it is of one, or else the realm of its settings object. Its record, the errors of its creation and
    /// of loading what it imports, and the module map of what it imports are of this realm.
    pub(crate) fn realm(&self, settings: &CppEnvironmentSettingsObject) -> Gc<Realm> {
        self.world_realm().unwrap_or_else(|| settings.realm())
    }

    pub(crate) fn fetch_options(&self) -> ScriptFetchOptions {
        self.fetch_options.clone()
    }

    fn set_parse_error(&self, error: Value, position: Option<(u32, u32)>) {
        self.parse_error.set(error);
        self.parse_error_position.set(position);
    }
}

/// Whether the script is a module script whose module did not run, or not to its end.
pub(crate) fn has_module_that_is_yet_to_be_evaluated(script: NonNull<c_void>) -> bool {
    match javascript_state_of(script).record.get() {
        ScriptOrModule::Module(module) => module.is_yet_to_be_evaluated(),
        _ => false,
    }
}

/// The JavaScript state of the live HTML::Script, which every script gets when it is created.
pub(crate) fn javascript_state_of(script: NonNull<c_void>) -> Gc<EmbedderCell<ScriptJavaScriptState>> {
    // SAFETY: The script is live.
    let state = unsafe { web_html_script_javascript_state(script.as_ptr()) };
    let state = NonNull::new(state.cast()).expect("every HTML::Script gets its JavaScript state when it is created");
    // SAFETY: The script holds no other cell as its JavaScript state, and keeps it alive.
    unsafe { Gc::from_non_null(state) }
}

/// Gives the new HTML::Script its JavaScript state, with its record, parse error and error to rethrow set to null. The
/// steps that set them later read the state from the script again, which keeps it alive.
fn create_javascript_state(
    vm: &Vm,
    script: &CppCell,
    fetch_options: ScriptFetchOptions,
    world_realm: Option<Gc<Realm>>,
) {
    let state = SCRIPT_JAVASCRIPT_STATE_CLASS.allocate(vm, |_| ScriptJavaScriptState {
        record: RecordedCell::new(ScriptOrModule::Empty),
        parse_error: RecordedCell::new(Value::NULL),
        parse_error_position: Cell::new(None),
        error_to_rethrow: RecordedCell::new(Value::NULL),
        world_realm: RecordedCell::new(world_realm),
        fetch_options,
    });
    // NB: From now on the script keeps the state alive, and its creator keeps the script alive.
    // SAFETY: The script is live, and so is the state.
    unsafe { web_html_script_set_javascript_state(script.as_ptr(), state.as_ptr().cast()) };
}

/// The live realm that C++ passes, if not null.
///
/// # Safety
///
/// `realm` must be null or a live realm of LibWeb.
unsafe fn realm_from_abi(realm: *mut c_void) -> Option<Gc<Realm>> {
    // SAFETY: Guaranteed by the caller.
    NonNull::new(realm).map(|realm| unsafe { Gc::from_non_null(realm.cast()) })
}

pub(crate) fn about_blank() -> Url {
    basic_parse("about:blank", BasicParseOptions::new()).expect("about:blank is a valid URL")
}

/// A slot that holds the script as the [[HostDefined]] of its record.
fn host_defined_slot(script: NonNull<c_void>) -> ForeignCellSlot {
    let slot = ForeignCellSlot::empty();
    // SAFETY: The script is a live cell, which the slot keeps alive from now on.
    unsafe { slot.set(Some(script)) };
    slot
}

/// A new SyntaxError in the realm for the first of the syntax errors, and its position.
fn syntax_error_for(vm: &Vm, realm: Gc<Realm>, parser_errors: &[ParserError]) -> (Value, Option<(u32, u32)>) {
    let parser_error = parser_errors
        .first()
        .expect("a source that fails to parse has a syntax error");
    let syntax_error = ErrorKind::SyntaxError.create(vm, realm, Utf16String::from_utf8(&parser_error.to_string()));
    (
        Value::from_object(syntax_error.upcast::<Object>()),
        Some((parser_error.line, parser_error.column)),
    )
}

/// Registers the source code of the script's record with the script registry of its responsible document, for
/// DevTools.
fn register_javascript_source(
    script: NonNull<c_void>,
    source_code: &std::rc::Rc<SourceCode>,
    is_module: bool,
    is_inline_source: bool,
    source_line_number: usize,
) {
    // SAFETY: The script is live.
    let slot = unsafe { web_html_script_sources_of_script(script.as_ptr()) }.cast::<*mut ScriptSources>();
    if slot.is_null() {
        // FIXME: Register worker sources once DevTools can target workers.
        return;
    }
    // SAFETY: The slot is that of the live registry of the script's responsible document.
    let script_id = unsafe { register_javascript_source_with(slot, source_code, is_module, source_line_number) };
    // SAFETY: The script is live.
    unsafe {
        web_html_did_register_javascript_source(
            script.as_ptr(),
            script_id,
            is_inline_source,
            source_line_number,
            source_code.length_in_code_units(),
        );
    }
}

/// A script that the steps here create.
struct NewScript {
    script: CppCell,
    settings: CppEnvironmentSettingsObject,
    filename: Utf16String,
    muted_errors: bool,
}

impl NewScript {
    /// Steps 3 to 8 of https://html.spec.whatwg.org/multipage/webappapis.html#creating-a-classic-script
    fn classic(
        vm: &Vm,
        filename: Utf16String,
        settings: &CppEnvironmentSettingsObject,
        base_url: &Url,
        options: ScriptFetchOptions,
        muted_errors: bool,
        world_realm: Option<Gc<Realm>>,
    ) -> Self {
        // 3. Let script be a new classic script that this algorithm will subsequently initialize.
        // 4. Set script's settings object to settings.
        // 5. Set script's base URL to baseURL.
        // 7. Set script's muted errors to mutedErrors.
        // SAFETY: The settings object is live, and the other arguments outlive the call, which returns a live script.
        let script = unsafe {
            CppCell::from_raw(web_html_allocate_a_classic_script(
                settings.as_ptr(),
                &RustUrl::from_url(base_url),
                filename.raw_identity(),
                muted_errors,
            ))
        };

        // 6. Set script's fetch options to options.
        // 8. Set script's parse error and error to rethrow to null.
        create_javascript_state(vm, &script, options, world_realm);

        Self {
            script,
            settings: settings.clone(),
            filename,
            muted_errors,
        }
    }

    /// A new module script with the settings object, the base URL and the fetch options, whose parse error and error to
    /// rethrow are null.
    fn module(
        vm: &Vm,
        filename: Utf16String,
        settings: &CppEnvironmentSettingsObject,
        base_url: Option<&Url>,
        options: ScriptFetchOptions,
        world_realm: Option<Gc<Realm>>,
    ) -> Self {
        let base_url = base_url.map(RustUrl::from_url);
        // SAFETY: The settings object is live, and the other arguments outlive the call, which returns a live script.
        let script = unsafe {
            CppCell::from_raw(web_html_allocate_a_module_script(
                settings.as_ptr(),
                base_url.as_ref().map_or(core::ptr::null(), core::ptr::from_ref),
                filename.raw_identity(),
            ))
        };
        create_javascript_state(vm, &script, options, world_realm);
        Self {
            script,
            settings: settings.clone(),
            filename,
            muted_errors: false,
        }
    }

    fn state(&self) -> Gc<EmbedderCell<ScriptJavaScriptState>> {
        javascript_state_of(self.script.non_null())
    }

    fn filename_as_utf8(&self) -> String {
        Utf16View::of_string(&self.filename).to_utf8()
    }

    /// The realm of the script, which its record and the errors of its creation are of, see
    /// ScriptJavaScriptState::realm().
    fn realm(&self) -> Gc<Realm> {
        self.state().realm(&self.settings)
    }
}

/// Steps 11 to 13 of creating a classic script, given the result of ParseScript or of turning a program into a
/// Script Record: sets the script's record, or its parse error and error to rethrow.
fn set_classic_script_record(
    vm: &Vm,
    new_script: NewScript,
    result: Result<Gc<Script>, Vec<ParserError>>,
    is_inline_source: bool,
    source_line_number: usize,
) -> CppCell {
    match result {
        // 11. If result is a list of errors:
        Err(parser_errors) => {
            // 1. Set script's parse error and its error to rethrow to result[0].
            let (parse_error, position) = syntax_error_for(vm, new_script.realm(), &parser_errors);
            new_script.state().set_parse_error(parse_error, position);
            new_script.state().set_error_to_rethrow(parse_error);

            // 2. Return script.
        }
        // 12. Set script's record to result.
        Ok(record) => {
            new_script.state().record.set(ScriptOrModule::Script(record));
            record.source_code().set_has_muted_errors(new_script.muted_errors);
            register_javascript_source(
                new_script.script.non_null(),
                record.source_code(),
                false,
                is_inline_source,
                source_line_number,
            );
        }
    }

    // 13. Return script.
    new_script.script
}

/// A script of a `world_realm`, the realm of a wrapper world other than the main one whose settings object is the given
/// one, has its record in that realm, and reports its errors to the global object of that realm.
/// https://html.spec.whatwg.org/multipage/webappapis.html#creating-a-classic-script
#[expect(clippy::too_many_arguments, reason = "the algorithm has these arguments")]
pub(crate) fn create_a_classic_script(
    vm: &Vm,
    filename: Utf16String,
    mut source: Utf16String,
    settings: &CppEnvironmentSettingsObject,
    mut base_url: Url,
    options: ScriptFetchOptions,
    muted_errors: bool,
    source_line_number: usize,
    is_inline_source: bool,
    world_realm: Option<Gc<Realm>>,
) -> CppCell {
    // 1. If mutedErrors is true, then set baseURL to about:blank.
    if muted_errors {
        base_url = about_blank();
    }

    // 2. If scripting is disabled for settings and bypassDisabledScripting is false, then set source to the empty string.
    // NB: bypassDisabledScripting is true for a script of a wrapper world other than the main one.
    let bypass_disabled_scripting = world_realm.is_some();
    if is_scripting_disabled(settings) && !bypass_disabled_scripting {
        source = Utf16String::default();
    }

    // NB: This runs steps 3 to 8.
    let new_script = NewScript::classic(vm, filename, settings, &base_url, options, muted_errors, world_realm);

    // FIXME: 9. Record classic script creation time given script and sourceURLForWindowScripts.

    // 10. Let result be ParseScript(source, settings's realm, script).
    // NOTE: Passing script as the last parameter here ensures result.[[HostDefined]] will be script.
    let result = Script::parse_with_host_defined(
        vm,
        &source,
        new_script.realm(),
        &new_script.filename_as_utf8(),
        new_script.filename.clone(),
        host_defined_slot(new_script.script.non_null()),
        source_line_number,
    );

    if result.is_err() && Utf16View::of_string(&new_script.filename).starts_with(Utf16View::Ascii(b"moz-extension://"))
    {
        let source_code = SourceCode::create(new_script.filename.clone(), source);
        register_javascript_source(
            new_script.script.non_null(),
            &source_code,
            false,
            is_inline_source,
            source_line_number,
        );
    }

    // NB: This runs steps 11 to 13.
    set_classic_script_record(vm, new_script, result, is_inline_source, source_line_number)
}

/// Creates a classic script from the program of a finished compilation of its source instead of ParseScript. The script
/// is of the `world_realm`, if there is one, as in create_a_classic_script().
/// https://html.spec.whatwg.org/multipage/webappapis.html#creating-a-classic-script
#[expect(clippy::too_many_arguments, reason = "the algorithm has these arguments")]
pub(crate) fn create_a_classic_script_from_compilation(
    vm: &Vm,
    filename: Utf16String,
    compilation: ScriptCompilation,
    settings: &CppEnvironmentSettingsObject,
    mut base_url: Url,
    options: ScriptFetchOptions,
    muted_errors: bool,
    world_realm: Option<Gc<Realm>>,
) -> CppCell {
    if muted_errors {
        base_url = about_blank();
    }

    let new_script = NewScript::classic(vm, filename, settings, &base_url, options, muted_errors, world_realm);
    let (program, source_code) = compilation.into_program();
    let result = program.create_script(
        vm,
        new_script.realm(),
        source_code.clone(),
        &new_script.filename_as_utf8(),
        host_defined_slot(new_script.script.non_null()),
    );
    if result.is_err() && Utf16View::of_string(&new_script.filename).starts_with(Utf16View::Ascii(b"moz-extension://"))
    {
        register_javascript_source(new_script.script.non_null(), &source_code, false, false, 1);
    }
    set_classic_script_record(vm, new_script, result, false, 1)
}

/// Creates a classic script with the default script fetch options, for C++, which gives up the filename and the source.
/// https://html.spec.whatwg.org/multipage/webappapis.html#creating-a-classic-script
///
/// # Safety
///
/// `base_url` must be a valid URL, and `world_realm` null or a live realm of LibWeb.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn web_html_create_a_classic_script(
    settings_object: &LentCppCell<cpp_class::EnvironmentSettingsObject>,
    filename: Utf16String,
    source: Utf16String,
    base_url: &RustUrl,
    world_realm: *mut c_void,
) -> *mut c_void {
    // SAFETY: The caller lends a valid URL, and passes null or a live realm.
    let (base_url, world_realm) = unsafe { (base_url.to_url(), realm_from_abi(world_realm)) };
    create_a_classic_script(
        settings_object.vm(),
        filename,
        source,
        &CppEnvironmentSettingsObject::from_lent(settings_object),
        base_url,
        ScriptFetchOptions::default(),
        false,
        1,
        false,
        world_realm,
    )
    .as_ptr()
}

/// Creates a classic script of the realm of a wrapper world, with the default script fetch options, for C++, which gives
/// up the strings. Its program comes from the cache of compiled scripts, or goes there, under the partition and the
/// filename, so that a script that an extension runs in many documents is compiled once.
/// https://html.spec.whatwg.org/multipage/webappapis.html#creating-a-classic-script
///
/// # Safety
///
/// `base_url` must be a valid URL, and `world_realm` a live realm of LibWeb.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn web_html_create_a_cached_classic_script_of_world(
    settings_object: &LentCppCell<cpp_class::EnvironmentSettingsObject>,
    filename: Utf16String,
    source: Utf16String,
    base_url: &RustUrl,
    cache_partition: Utf16String,
    world_realm: *mut c_void,
) -> *mut c_void {
    // SAFETY: The caller lends a valid URL, and passes a live realm.
    let (base_url, world_realm) = unsafe { (base_url.to_url(), realm_from_abi(world_realm)) };
    let mut compilation = ScriptCompilation::start(
        filename.clone(),
        source,
        ProgramType::Script,
        1,
        Some((cache_partition, filename.clone())),
    );
    if compilation.needs_compiling() {
        compilation.set_compiled(compilation.work()());
    }
    compilation.finish();
    create_a_classic_script_from_compilation(
        settings_object.vm(),
        filename,
        *compilation,
        &CppEnvironmentSettingsObject::from_lent(settings_object),
        base_url,
        ScriptFetchOptions::default(),
        false,
        world_realm,
    )
    .as_ptr()
}

/// Steps 8 to 10 of creating a JavaScript module script, given the result of ParseModule or of turning a program into
/// a Source Text Module Record: sets the script's record, or its parse error.
fn set_javascript_module_script_record(
    vm: &Vm,
    new_script: NewScript,
    result: Result<Gc<SourceTextModule>, Vec<ParserError>>,
    is_inline_source: bool,
    source_line_number: usize,
) -> CppCell {
    match result {
        // 8. If result is a list of errors, then:
        Err(parser_errors) => {
            ak::dbgln!("JavaScriptModuleScript: Failed to parse: {}", parser_errors[0]);

            // 1. Set script's parse error to result[0].
            let (parse_error, position) = syntax_error_for(vm, new_script.realm(), &parser_errors);
            new_script.state().set_parse_error(parse_error, position);

            // 2. Return script.
        }
        // AD-HOC: A module request with an attribute key other than "type" makes the script's parse error a
        //         SyntaxError. HostLoadImportedModule checks this for all of the requests, but the
        //         AllImportAttributesSupported step of InnerModuleLoading rejects an unsupported first request before
        //         HostLoadImportedModule can see it, and without an error to rethrow, so the error would never be
        //         reported. Other engines report it when the module script is created as well.
        Ok(record)
            if let Some(key) = record
                .upcast::<Module>()
                .as_cyclic_module()
                .expect("a Source Text Module Record is a Cyclic Module Record")
                .requested_modules()
                .iter()
                .flat_map(|request| request.attributes().iter())
                .find(|attribute| attribute.key != "type")
                .map(|attribute| attribute.key.clone()) =>
        {
            let mut message: Vec<u16> = "Unsupported import attribute key '".encode_utf16().collect();
            message.extend_from_slice(&key.to_utf16());
            message.extend("'".encode_utf16());
            let error = ErrorKind::SyntaxError.create(vm, new_script.realm(), Utf16String::from_utf16(&message));
            new_script
                .state()
                .set_parse_error(Value::from_object(error.upcast::<Object>()), None);
        }
        // 9. Set script's record to result.
        Ok(record) => {
            new_script
                .state()
                .record
                .set(ScriptOrModule::Module(record.upcast::<Module>()));
            if let Some(source_code) = record.top_level_source_code() {
                register_javascript_source(
                    new_script.script.non_null(),
                    &source_code,
                    true,
                    is_inline_source,
                    source_line_number,
                );
            }
        }
    }

    // 10. Return script.
    new_script.script
}

/// https://html.spec.whatwg.org/multipage/webappapis.html#creating-a-javascript-module-script
#[expect(clippy::too_many_arguments, reason = "the algorithm has these arguments")]
pub(crate) fn create_a_javascript_module_script(
    vm: &Vm,
    filename: Utf16String,
    mut source: Utf16String,
    settings: &CppEnvironmentSettingsObject,
    base_url: &Url,
    options: ScriptFetchOptions,
    source_line_number: usize,
    is_inline_source: bool,
) -> CppCell {
    // 1. If scripting is disabled for settings, then set source to the empty string.
    if is_scripting_disabled(settings) {
        source = Utf16String::default();
    }

    // 2. Let script be a new module script that this algorithm will subsequently initialize.
    // 3. Set script's settings object to settings.
    // 4. Set script's base URL to baseURL.
    // 5. Set script's fetch options to options.
    // 6. Set script's parse error and error to rethrow to null.
    let new_script = NewScript::module(vm, filename, settings, Some(base_url), options, None);

    // 7. Let result be ParseModule(source, realm, script).
    let source_code = SourceCode::create(new_script.filename.clone(), source);
    let result = SourceTextModule::parse_with_host_defined(
        vm,
        source_code,
        new_script.realm(),
        &new_script.filename_as_utf8(),
        host_defined_slot(new_script.script.non_null()),
        source_line_number,
    );

    // NB: This runs steps 8 to 10.
    set_javascript_module_script_record(vm, new_script, result, is_inline_source, source_line_number)
}

/// Creates a JavaScript module script from the program of a finished compilation of its source instead of ParseModule.
/// https://html.spec.whatwg.org/multipage/webappapis.html#creating-a-javascript-module-script
pub(crate) fn create_a_javascript_module_script_from_compilation(
    vm: &Vm,
    filename: Utf16String,
    compilation: ScriptCompilation,
    settings: &CppEnvironmentSettingsObject,
    base_url: &Url,
    options: ScriptFetchOptions,
    world_realm: Option<Gc<Realm>>,
) -> CppCell {
    let new_script = NewScript::module(vm, filename, settings, Some(base_url), options, world_realm);
    let (program, source_code) = compilation.into_program();
    let result = program.create_module(
        vm,
        new_script.realm(),
        source_code,
        &new_script.filename_as_utf8(),
        host_defined_slot(new_script.script.non_null()),
    );
    set_javascript_module_script_record(vm, new_script, result, false, 1)
}

/// https://html.spec.whatwg.org/multipage/webappapis.html#creating-a-css-module-script
pub(crate) fn create_a_css_module_script(
    vm: &Vm,
    filename: Utf16String,
    source: &Utf16String,
    settings: &CppEnvironmentSettingsObject,
    world_realm: Option<Gc<Realm>>,
) -> CppCell {
    // 1. Let script be a new module script that this algorithm will subsequently initialize.
    // 2. Set script's settings object to settings.
    // 3. Set script's base URL and fetch options to null.
    // 4. Set script's parse error and error to rethrow to null.
    let new_script = NewScript::module(vm, filename, settings, None, ScriptFetchOptions::default(), world_realm);
    let realm = new_script.realm();

    // 5. Let sheet be the result of running the steps to create a constructed CSSStyleSheet with an empty dictionary
    //    as the argument.
    let cx = on_main_thread();
    let options = CSSStyleSheetInit {
        base_url: None,
        media: MediaListOrDOMString::DOMString(Utf16String::from_ascii(b"")),
        disabled: false,
    };
    let window = window_from_global_object(settings.realm().global_object()).expect("only windows have CSS modules");
    let sheet = CSSStyleSheet::create_constructed(cx, &window.associated_document(), options)
        .unwrap_or_else(|_| unreachable!("a sheet without a base URL constructs"));

    // 6. Run the steps to synchronously replace the rules of a CSSStyleSheet on sheet given source.
    //    If this throws an exception, catch it, and set script's parse error to that exception, and return script.
    sheet
        .synchronously_replace_the_rules(vm, cx, source.clone())
        .unwrap_or_else(|_| unreachable!("a new constructed sheet may be modified"));

    // 7. Set script's record to the result of CreateDefaultExportSyntheticModule(sheet).
    let sheet = with_call_context(vm, realm, |cx| sheet.to_js(cx)).expect("wrapping a CSSStyleSheet does not throw");
    let record = libjs_rust::api::SyntheticModule::create_default_export_synthetic_module(
        vm,
        realm,
        sheet,
        new_script.filename_as_utf8(),
    );
    new_script
        .state()
        .record
        .set(ScriptOrModule::Module(record.upcast::<Module>()));

    // 8. Return script.
    new_script.script
}

/// https://html.spec.whatwg.org/multipage/webappapis.html#creating-a-json-module-script
pub(crate) fn create_a_json_module_script(
    vm: &Vm,
    filename: Utf16String,
    source: &Utf16String,
    settings: &CppEnvironmentSettingsObject,
    world_realm: Option<Gc<Realm>>,
) -> CppCell {
    // 1. Let script be a new module script that this algorithm will subsequently initialize.
    // 2. Set script's settings object to settings.
    // 3. Set script's base URL and fetch options to null.
    //    FIXME: Set options.
    // 4. Set script's parse error and error to rethrow to null.
    let new_script = NewScript::module(vm, filename, settings, None, ScriptFetchOptions::default(), world_realm);
    let realm = new_script.realm();

    // 5. Let result be ParseJSONModule(source).
    //    If this throws an exception, catch it, and set script's parse error to that exception, and return script.
    let result = with_temporary_execution_context(realm, || {
        parse_json_module(vm, realm, Utf16View::of_string(source), new_script.filename_as_utf8())
    });
    match result {
        Err(exception) => new_script.state().set_parse_error(exception.value(), None),

        // 6. Set script's record to result.
        Ok(record) => new_script
            .state()
            .record
            .set(ScriptOrModule::Module(record.upcast::<Module>())),
    }

    // 7. Return script.
    new_script.script
}

/// https://html.spec.whatwg.org/multipage/webappapis.html#creating-a-text-module-script
pub(crate) fn create_a_text_module_script(
    vm: &Vm,
    filename: Utf16String,
    text: &Utf16String,
    settings: &CppEnvironmentSettingsObject,
    world_realm: Option<Gc<Realm>>,
) -> CppCell {
    // 1. Let script be a new module script that this algorithm will subsequently initialize.
    // 2. Set script's settings object to settings.
    // 3. Set script's base URL and fetch options to null.
    // 4. Set script's parse error and error to rethrow to null.
    let new_script = NewScript::module(vm, filename, settings, None, ScriptFetchOptions::default(), world_realm);

    // 5. Let result be CreateTextModule(text).
    let result = create_text_module(
        vm,
        new_script.realm(),
        Utf16View::of_string(text),
        new_script.filename_as_utf8(),
    );

    // 6. Set script's record to result.
    new_script
        .state()
        .record
        .set(ScriptOrModule::Module(result.upcast::<Module>()));

    // 7. Return script.
    new_script.script
}

/// https://html.spec.whatwg.org/multipage/webappapis.html#creating-a-webassembly-module-script
pub(crate) fn create_a_webassembly_module_script(
    vm: &Vm,
    filename: Utf16String,
    mut body_bytes: &[u8],
    settings: &CppEnvironmentSettingsObject,
    base_url: &Url,
    options: ScriptFetchOptions,
    world_realm: Option<Gc<Realm>>,
) -> CppCell {
    // 1. If scripting is disabled for settings, then set bodyBytes to the byte sequence
    //    0x00 0x61 0x73 0x6D 0x01 0x00 0x00 0x00.
    // NOTE: This byte sequence corresponds to an empty WebAssembly module with only the magic bytes and version number
    //       provided.
    // NB: A module script of a wrapper world other than the main one bypasses disabled scripting.
    if is_scripting_disabled(settings) && world_realm.is_none() {
        body_bytes = b"\x00\x61\x73\x6D\x01\x00\x00\x00";
    }

    // 2. Let script be a new module script that this algorithm will subsequently initialize.
    // 3. Set script's settings object to settings.
    // 4. Set script's base URL to baseURL.
    // 5. Set script's fetch options to options.
    // 6. Set script's parse error and error to rethrow to null.
    let new_script = NewScript::module(vm, filename, settings, Some(base_url), options, world_realm);
    let realm = new_script.realm();

    // 7. Let result be the result of parsing a web assembly module given bodyBytes, realm, and script.
    // NOTE: Passing script as the last parameter here ensures result.[[HostDefined]] will be script.
    let result = with_temporary_execution_context(realm, || {
        crate::web_assembly::module_record::parse_a_webassembly_module(
            vm,
            realm,
            body_bytes,
            new_script.filename_as_utf8(),
            host_defined_slot(new_script.script.non_null()),
        )
    });

    match result {
        // 8. If the previous step threw an error error, then:
        Err(error) => {
            // 1. Set script's parse error to error.
            new_script.state().set_parse_error(error.value(), None);

            // 2. Return script.
        }
        // 9. Set script's record to result.
        Ok(record) => new_script
            .state()
            .record
            .set(ScriptOrModule::Module(record.upcast::<Module>())),
    }

    // 10. Return script.
    new_script.script
}

/// Whether the live HTML::Script's error to rethrow is not null.
#[unsafe(no_mangle)]
pub extern "C" fn web_html_script_has_error_to_rethrow(script: NonNull<c_void>) -> bool {
    !javascript_state_of(script).error_to_rethrow().is_null()
}

/// The live HTML::Script's error to rethrow, as a string for debug output, which the caller owns.
#[unsafe(no_mangle)]
pub extern "C" fn web_html_script_error_to_rethrow_description(script: NonNull<c_void>) -> Utf16String {
    javascript_state_of(script)
        .error_to_rethrow()
        .to_utf16_string_without_side_effects()
}

unsafe extern "C" {
    /// The base URL and the filename of an HTML::ClassicScript, strings whose references pass to the caller, and whether
    /// it has muted errors.
    fn web_page_snapshot_describe_script(
        script: *mut c_void,
        base_url: *mut usize,
        filename: *mut usize,
        has_muted_errors: *mut bool,
    );
}

/// What a script is made from.
#[derive(Snapshot)]
struct ScriptHead {
    #[snapshot("base URL")]
    base_url: Utf16String,
    #[snapshot("filename")]
    filename: Utf16String,
    #[snapshot("muted errors")]
    has_muted_errors: bool,
    #[snapshot("cryptographic nonce")]
    cryptographic_nonce: Utf16String,
    #[snapshot("integrity metadata")]
    integrity_metadata: Utf16String,
    #[snapshot("is parser-inserted")]
    is_parser_inserted: bool,
    #[snapshot("credentials mode")]
    credentials_mode: RequestCredentials,
    #[snapshot("referrer policy")]
    referrer_policy: ReferrerPolicy,
    #[snapshot("render-blocking")]
    render_blocking: bool,
    #[snapshot("fetch priority")]
    fetch_priority: RequestPriority,
}

impl ScriptHead {
    fn of(script: NonNull<c_void>, options: &ScriptFetchOptions) -> Self {
        let (mut base_url, mut filename, mut has_muted_errors) = (0, 0, false);
        // SAFETY: The script is live, and the strings that C++ hands over are taken once.
        let (base_url, filename) = unsafe {
            web_page_snapshot_describe_script(
                script.as_ptr(),
                &raw mut base_url,
                &raw mut filename,
                &raw mut has_muted_errors,
            );
            (
                Utf16String::from_raw_owned(base_url),
                Utf16String::from_raw_owned(filename),
            )
        };
        let ScriptFetchOptions {
            cryptographic_nonce,
            integrity_metadata,
            parser_metadata,
            credentials_mode,
            referrer_policy,
            render_blocking,
            fetch_priority,
        } = options.clone();
        Self {
            base_url,
            filename,
            has_muted_errors,
            cryptographic_nonce,
            integrity_metadata,
            is_parser_inserted: matches!(parser_metadata, ParserMetadata::ParserInserted),
            credentials_mode,
            referrer_policy,
            render_blocking,
            fetch_priority,
        }
    }

    /// The head of the script that is made now, with its base URL and fetch options.
    fn read_next(loader: &mut Loader<'_>) -> Result<(Self, Url, ScriptFetchOptions), Refusal> {
        let wire = loader.head_wire();
        let head = Self::read(loader, &wire)?;
        let base_url = basic_parse(&crate::snapshot::to_utf8(&head.base_url), BasicParseOptions::new())
            .ok_or_else(|| Refusal::damaged("the base URL of a script is none"))?;
        let options = ScriptFetchOptions {
            cryptographic_nonce: head.cryptographic_nonce.clone(),
            integrity_metadata: head.integrity_metadata.clone(),
            parser_metadata: match head.is_parser_inserted {
                true => ParserMetadata::ParserInserted,
                false => ParserMetadata::NotParserInserted,
            },
            credentials_mode: head.credentials_mode,
            referrer_policy: head.referrer_policy,
            render_blocking: head.render_blocking,
            fetch_priority: head.fetch_priority,
        };
        Ok((head, base_url, options))
    }
}

/// A classic script or a module script that a field of a page snapshot refers to.
#[derive(Clone, Trace)]
pub(crate) struct ReferenceToScript(pub(crate) CppCell);

impl SnapshotField for ReferenceToScript {
    fn wire() -> Wire {
        Wire::Reference
    }

    fn write(&self, writer: &mut Writer<'_>) {
        let Self(script) = self;
        // SAFETY: A CppCell keeps its cell alive.
        writer.write_cell(unsafe { Gc::from_non_null(script.non_null().cast()) });
    }

    fn read(loader: &mut Loader<'_>, _: &Wire) -> Result<Self, Refusal> {
        let (script, kind) = loader.read_reference()?;
        if ![ClassicScriptKind::NAME, ModuleScriptKind::NAME].contains(&kind.name) {
            return Err(Refusal::damaged("a field has something in place of a script"));
        }
        // SAFETY: The loader has only live cells.
        Ok(Self(unsafe { CppCell::from_raw(script.as_ptr()) }))
    }
}

/// A module script that a field of a page snapshot refers to.
#[derive(Clone, Trace)]
pub(crate) struct ReferenceToModuleScript(pub(crate) CppCell);

impl SnapshotField for ReferenceToModuleScript {
    fn wire() -> Wire {
        Wire::Reference
    }

    fn write(&self, writer: &mut Writer<'_>) {
        let Self(module_script) = self;
        // SAFETY: A CppCell keeps its cell alive.
        writer.write_cell(unsafe { Gc::from_non_null(module_script.non_null().cast()) });
    }

    fn read(loader: &mut Loader<'_>, _: &Wire) -> Result<Self, Refusal> {
        let module_script = loader.read_reference_to(ModuleScriptKind::NAME)?;
        // SAFETY: The loader has only live cells.
        Ok(Self(unsafe { CppCell::from_raw(module_script.as_ptr()) }))
    }
}

/// https://html.spec.whatwg.org/multipage/webappapis.html#classic-script, a cell of C++ and its JavaScript state.
pub(crate) struct ClassicScriptKind;

impl KindByHand for ClassicScriptKind {
    const NAME: &'static str = "classic script";
    const FIELD_COUNT: usize = 3;

    fn head() -> Wire {
        ScriptHead::wire()
    }

    fn fields(fields: &mut Vec<Field>) {
        fields.push(Field::new("record", Wire::optional(Wire::Reference)));
        fields.push(Field::new("parse error", Wire::Value));
        fields.push(Field::new("error to rethrow", Wire::Value));
    }

    fn write(writer: &mut Writer<'_>, cell: Gc<CellHeader>) {
        let script: NonNull<c_void> = cell.as_non_null().cast();
        let state = javascript_state_of(script);
        let ScriptJavaScriptState {
            record: made_again!("the kind writes it as the record of its script"),
            parse_error,
            parse_error_position: lost!("what only developer tools show"),
            error_to_rethrow,
            world_realm,
            fetch_options,
        } = &**state;
        if !writer.is_searching() {
            let head = ScriptHead::of(script, fetch_options);
            writer.write_head(|writer| head.write(writer));
        }
        // NB: The record of a script is read in the realm of the world that the script is of.
        if world_realm.get().is_some_and(|realm| realm != writer.realm()) {
            writer.refuse("a script whose record is in another realm");
        }
        writer.enter_field("record");
        writer.write_optional_reference(state.script_record().map(Gc::upcast));
        writer.enter_field("parse error");
        writer.write_value(parse_error.get());
        writer.enter_field("error to rethrow");
        writer.write_value(error_to_rethrow.get());
    }

    fn make(loader: &mut Loader<'_>) -> Result<Gc<CellHeader>, Refusal> {
        let (head, base_url, options) = ScriptHead::read_next(loader)?;
        let settings = settings_object_of_realm(loader.vm(), loader.realm());
        let script = NewScript::classic(
            loader.vm(),
            head.filename,
            &settings,
            &base_url,
            options,
            head.has_muted_errors,
            is_of_other_world(loader.realm()).then(|| loader.realm()),
        );
        // SAFETY: The script is a live cell.
        Ok(unsafe { Gc::from_non_null(script.script.non_null().cast()) })
    }

    fn read_field(cell: Gc<CellHeader>, index: usize, loader: &mut Loader<'_>, _: &Wire) -> Result<(), Refusal> {
        let state = javascript_state_of(cell.as_non_null().cast());
        match index {
            0 => {
                if loader.read_boolean()? {
                    let record = loader.read_gc::<Script>()?;
                    state.record.set(ScriptOrModule::Script(record));
                }
            }
            1 => state.parse_error.set(loader.read_value()?),
            _ => state.error_to_rethrow.set(loader.read_value()?),
        }
        Ok(())
    }
}

/// https://html.spec.whatwg.org/multipage/webappapis.html#module-script, a cell of C++ and its JavaScript state.
pub(crate) struct ModuleScriptKind;

impl KindByHand for ModuleScriptKind {
    const NAME: &'static str = "module script";
    const FIELD_COUNT: usize = 3;

    fn head() -> Wire {
        ScriptHead::wire()
    }

    fn fields(fields: &mut Vec<Field>) {
        fields.push(Field::new("record", Wire::optional(Wire::Reference)));
        fields.push(Field::new("parse error", Wire::Value));
        fields.push(Field::new("error to rethrow", Wire::Value));
    }

    fn write(writer: &mut Writer<'_>, cell: Gc<CellHeader>) {
        let script: NonNull<c_void> = cell.as_non_null().cast();
        let state = javascript_state_of(script);
        let ScriptJavaScriptState {
            record: made_again!("the kind writes it as the record of its script"),
            parse_error,
            parse_error_position: lost!("what only developer tools show"),
            error_to_rethrow,
            world_realm,
            fetch_options,
        } = &**state;
        if !writer.is_searching() {
            let head = ScriptHead::of(script, fetch_options);
            writer.write_head(|writer| head.write(writer));
        }
        // NB: The record of a script is read in the realm of the world that the script is of.
        if world_realm.get().is_some_and(|realm| realm != writer.realm()) {
            writer.refuse("a script whose record is in another realm");
        }
        writer.enter_field("record");
        writer.write_optional_reference(state.module_record().map(Gc::upcast));
        writer.enter_field("parse error");
        writer.write_value(parse_error.get());
        writer.enter_field("error to rethrow");
        writer.write_value(error_to_rethrow.get());
    }

    fn make(loader: &mut Loader<'_>) -> Result<Gc<CellHeader>, Refusal> {
        let (head, base_url, options) = ScriptHead::read_next(loader)?;
        let settings = settings_object_of_realm(loader.vm(), loader.realm());
        let world_realm = is_of_other_world(loader.realm()).then(|| loader.realm());
        let script = NewScript::module(
            loader.vm(),
            head.filename,
            &settings,
            Some(&base_url),
            options,
            world_realm,
        );
        // SAFETY: The script is a live cell.
        Ok(unsafe { Gc::from_non_null(script.script.non_null().cast()) })
    }

    fn read_field(cell: Gc<CellHeader>, index: usize, loader: &mut Loader<'_>, _: &Wire) -> Result<(), Refusal> {
        let state = javascript_state_of(cell.as_non_null().cast());
        match index {
            0 => {
                if loader.read_boolean()? {
                    let record = loader.read_gc::<libjs_rust::api::SourceTextModule>()?;
                    state.record.set(ScriptOrModule::Module(record.upcast()));
                }
            }
            1 => state.parse_error.set(loader.read_value()?),
            _ => state.error_to_rethrow.set(loader.read_value()?),
        }
        Ok(())
    }
}

/// The realm of the settings object of a script, for a page snapshot.
pub(crate) fn realm_of_script(script: NonNull<c_void>) -> Gc<Realm> {
    let state = javascript_state_of(script);
    match state.record.get() {
        ScriptOrModule::Script(record) => record.realm(),
        ScriptOrModule::Module(record) => record.realm(),
        ScriptOrModule::Empty => state
            .world_realm()
            .or_else(|| Vm::of_this_thread().current_realm())
            .expect("a realm to compare with is entered"),
    }
}
