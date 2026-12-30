/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! WebGL contexts in page snapshots. What a context has in GL cannot be read back, so it is lost, and the page hears of it
//! as of a Compositor that is gone. A page that does not listen would show an empty canvas forever, so it is refused.
//! A context that was only asked questions is as a new one, and is made again.

use libjs_rust::api::{DeferGc, Trace};

use super::{ContextParameters, ContextRef, ContextState, LossByPage, RenderingContext, Version};
use crate::bindings::dom_node::DomNode;
use crate::bindings::environment_settings_object::settings_object_of_realm;
use crate::bindings::interface::{Interface, Ref};
use crate::canvas_2d::canvas::{Canvas, compositor_connection_for_settings_object};
use crate::html::html_canvas_element;
use crate::snapshot::canvas::{SavedCanvas, listens_for};
use crate::snapshot::prelude::*;
use crate::web_gl::constants::{GL_BROWSER_DEFAULT_WEBGL, GL_CONTEXT_LOST_WEBGL, GL_NO_ERROR};
use crate::web_gl::context_loss::{queue_task_to_announce_loss, restore_context_if_wanted};
use crate::web_gl::exports::create_remote_context;
use crate::web_gl::extensions::SavedExtension;
use crate::web_gl::host::RemoteContext;
use crate::web_gl::pixel_unpacking::PixelUnpackState;
use crate::web_gl::proxy::recorder::Proxy;
use crate::web_gl::web_gl_rendering_context::WebGLPowerPreference;
use crate::web_gl::web_gl_rendering_context_base::WebGLContextAttributes;

named_values!(WebGLPowerPreference {
    WebGLPowerPreference::Default => "default",
    WebGLPowerPreference::LowPower => "low-power",
    WebGLPowerPreference::HighPerformance => "high-performance",
});

/// https://registry.khronos.org/webgl/specs/latest/1.0/#WEBGLCONTEXTATTRIBUTES
#[derive(Snapshot)]
struct SavedAttributes {
    #[snapshot("alpha")]
    alpha: bool,
    #[snapshot("depth")]
    depth: bool,
    #[snapshot("stencil")]
    stencil: bool,
    #[snapshot("antialias")]
    antialias: bool,
    #[snapshot("premultipliedAlpha")]
    premultiplied_alpha: bool,
    #[snapshot("preserveDrawingBuffer")]
    preserve_drawing_buffer: bool,
    #[snapshot("powerPreference")]
    power_preference: WebGLPowerPreference,
    #[snapshot("failIfMajorPerformanceCaveat")]
    fail_if_major_performance_caveat: bool,
    #[snapshot("desynchronized")]
    desynchronized: bool,
}

impl From<WebGLContextAttributes> for SavedAttributes {
    fn from(attributes: WebGLContextAttributes) -> Self {
        let WebGLContextAttributes {
            alpha,
            depth,
            stencil,
            antialias,
            premultiplied_alpha,
            preserve_drawing_buffer,
            power_preference,
            fail_if_major_performance_caveat,
            desynchronized,
        } = attributes;
        Self {
            alpha,
            depth,
            stencil,
            antialias,
            premultiplied_alpha,
            preserve_drawing_buffer,
            power_preference,
            fail_if_major_performance_caveat,
            desynchronized,
        }
    }
}

impl From<SavedAttributes> for WebGLContextAttributes {
    fn from(attributes: SavedAttributes) -> Self {
        Self {
            alpha: attributes.alpha,
            depth: attributes.depth,
            stencil: attributes.stencil,
            antialias: attributes.antialias,
            premultiplied_alpha: attributes.premultiplied_alpha,
            preserve_drawing_buffer: attributes.preserve_drawing_buffer,
            power_preference: attributes.power_preference,
            fail_if_major_performance_caveat: attributes.fail_if_major_performance_caveat,
            desynchronized: attributes.desynchronized,
        }
    }
}

/// Errors are those that getError() is still to return, by their values in the standard.
#[derive(Snapshot)]
enum SavedState {
    /// The page made nothing in the context, drew nothing and set nothing.
    #[snapshot("as new")]
    AsNew {
        errors: Vec<u32>,
        compressed_texture_formats: Vec<u32>,
    },
    /// The snapshot loses the context, and the page is told once it is loaded.
    #[snapshot("lost with the snapshot")]
    LostWithSnapshot,
    /// The page was told already.
    #[snapshot("lost")]
    Lost {
        by_page: LossByPage,
        restore_requested: bool,
        error: u32,
    },
}

/// https://registry.khronos.org/webgl/specs/latest/1.0/#WEBGLRENDERINGCONTEXT
#[derive(Snapshot, Trace)]
pub(crate) struct SavedWebGLContext {
    #[snapshot("canvas")]
    canvas: SavedCanvas,
    #[gc(untraced)]
    #[snapshot("context creation parameters")]
    context_creation_parameters: SavedAttributes,
    #[gc(untraced)]
    #[snapshot("actual context parameters")]
    actual_context_parameters: SavedAttributes,
    #[gc(untraced)]
    #[snapshot("state")]
    state: SavedState,
    #[snapshot("enabled extensions")]
    extensions: Vec<SavedExtension>,
}

fn context_of(canvas: Canvas) -> Result<ContextRef, Refusal> {
    let context = match canvas {
        // SAFETY: The cell is that of a live canvas element.
        Canvas::Element(cell) => html_canvas_element::webgl_context(&DomNode::from(unsafe { cell.cast().as_ref() })),
        Canvas::Offscreen(canvas) => canvas.webgl_context(),
    };
    context.ok_or_else(|| Refusal::damaged("a canvas lacks its WebGL context"))
}

impl ContextState {
    fn is_as_new(&self) -> bool {
        !self.proxy.has_recorded_changes()
            && self.unpack_state.get() == PixelUnpackState::default()
            && !self.unpack_flip_y.get()
            && !self.unpack_premultiply_alpha.get()
            && self.unpack_colorspace_conversion.get() == GL_BROWSER_DEFAULT_WEBGL
    }

    /// The errors that getError() returns next. It returns them still.
    fn pending_errors(&self) -> Vec<u32> {
        let errors = [
            self.proxy.take_pending_local_error(),
            self.proxy.get_error(),
            self.error.replace(GL_NO_ERROR),
        ];
        let errors: Vec<u32> = errors.into_iter().filter(|error| *error != GL_NO_ERROR).collect();
        self.set_pending_errors(&errors);
        errors
    }

    fn set_pending_errors(&self, errors: &[u32]) {
        if let Some(first) = errors.first() {
            self.proxy.set_pending_local_error(*first);
        }
        self.error.set(errors.get(1).copied().unwrap_or(GL_NO_ERROR));
    }

    /// Makes a context that is as new again, of which the page hears nothing.
    fn make_again(
        &self,
        loader: &Loader<'_>,
        errors: &[u32],
        compressed_texture_formats: Vec<u32>,
    ) -> Result<(), Refusal> {
        let remote_context = create_remote_context(self.canvas, self.is_webgl2(), &self.actual_context_parameters);
        let (remote_context, supported_opengl_extensions) =
            remote_context.ok_or_else(|| Refusal::new("a WebGL context cannot be made again"))?;
        let extensions = core::mem::take(&mut *self.enabled_extensions.borrow_mut(loader.vm()));
        let empty_extensions = self.enabled_empty_extensions.take();
        self.restore(loader.vm(), remote_context, supported_opengl_extensions);
        self.enabled_extensions.replace(extensions);
        self.enabled_empty_extensions.replace(empty_extensions);
        self.enable_extensions_again()
            .map_err(|name| Refusal::new(format!("a new WebGL context does not have {name}, which the page uses")))?;
        self.enabled_compressed_texture_formats
            .replace(compressed_texture_formats);
        self.set_pending_errors(errors);
        self.canvas.did_create_backing_storage();
        Ok(())
    }
}

impl<V: Version> SavedInterface for RenderingContext<V>
where
    Self: Interface,
{
    type Saved = SavedWebGLContext;

    fn to_saved(&self, writer: &mut Writer<'_>) -> Self::Saved {
        let ContextState {
            // is_as_new() looks at these.
            proxy: _,
            unpack_state: _,
            unpack_flip_y: _,
            unpack_premultiply_alpha: _,
            unpack_colorspace_conversion: _,
            // The kind says which version it is, and the canvas which realm.
            version: _,
            context_ref: _,
            realm: _,
            canvas_cell: _,
            canvas,
            context_creation_parameters,
            actual_context_parameters,
            // saved_extensions() has these.
            enabled_extensions: _,
            enabled_empty_extensions: _,
            enabled_compressed_texture_formats,
            error,
            context_lost,
            context_restore_requested,
            loss_by_page,
            // The objects of the context say whether they are of an earlier one.
            context_generation: _,
            // A new context has its own.
            supported_opengl_extensions: _,
            drawing_buffer_memory: _,
            dropped_objects: _,
            // Lost with the context, and as in a new one if it is as new.
            array_buffer_binding: _,
            default_vertex_array: _,
            current_program: _,
            draw_framebuffer_binding: _,
            renderbuffer_binding: _,
            texture_2d_units: _,
            texture_cube_map_units: _,
            uniform_buffer_binding: _,
            read_framebuffer_binding: _,
            copy_read_buffer_binding: _,
            copy_write_buffer_binding: _,
            transform_feedback_buffer_binding: _,
            pixel_pack_buffer_binding: _,
            pixel_unpack_buffer_binding: _,
            texture_2d_array_units: _,
            texture_3d_units: _,
            transform_feedback_binding: _,
            default_transform_feedback_buffer_bindings: _,
            default_transform_feedback_activity: _,
            uniform_buffer_bindings: _,
            sampler_units: _,
            active_texture_unit: _,
            any_samples_passed: _,
            any_samples_passed_conservative: _,
            transform_feedback_primitives_written: _,
            current_vertex_array: _,
            current_vertex_attrib_value_types: _,
            max_vertex_attribs: _,
            max_combined_texture_image_units: _,
            max_draw_buffers: _,
            max_array_texture_layers: _,
            max_3d_texture_size: _,
            max_texture_size: _,
            max_cube_map_texture_size: _,
            max_uniform_buffer_bindings: _,
            max_transform_feedback_separate_attribs: _,
            uniform_buffer_offset_alignment: _,
        } = &self.state;
        let state = if context_lost.get() {
            SavedState::Lost {
                by_page: loss_by_page.get(),
                restore_requested: context_restore_requested.get(),
                error: error.get(),
            }
        } else if self.state.is_as_new() {
            SavedState::AsNew {
                errors: self.state.pending_errors(),
                compressed_texture_formats: enabled_compressed_texture_formats.borrow().clone(),
            }
        } else {
            if !listens_for(writer, canvas.event_target().cell(), "webglcontextlost") {
                // NB: One that nothing was drawn with yet has shaders or buffers to draw with later, which would fail
                //     without a word if the context was lost by then.
                writer.refuse(match self.state.proxy.has_recorded_drawing() {
                    true => "a WebGL context that drew, whose canvas has no listener for webglcontextlost",
                    false => {
                        "a WebGL context with objects or settings, whose canvas has no listener for webglcontextlost"
                    }
                });
            }
            SavedState::LostWithSnapshot
        };
        SavedWebGLContext {
            canvas: (*canvas).into(),
            context_creation_parameters: (*context_creation_parameters).into(),
            actual_context_parameters: (*actual_context_parameters).into(),
            state,
            extensions: self.state.saved_extensions(writer),
        }
    }

    fn from_saved(saved: Self::Saved, loader: &mut Loader<'_>) -> Result<Self, Refusal> {
        let canvas = saved.canvas.into_canvas()?;
        let connection =
            compositor_connection_for_settings_object(&settings_object_of_realm(loader.vm(), loader.realm()))
                .ok_or_else(|| Refusal::new("a WebGL context without a Compositor"))?;
        let parameters = ContextParameters {
            proxy: Proxy::new_lost(RemoteContext::of_lost_context(connection)),
            version: V::VERSION,
            realm: loader.realm(),
            canvas,
            context_attributes: saved.context_creation_parameters.into(),
            supported_opengl_extensions: Vec::new(),
        };
        let mut state = DeferGc::scope(loader.vm(), |defer_gc| ContextState::new(defer_gc, parameters));
        state.actual_context_parameters = saved.actual_context_parameters.into();
        state.context_lost.set(true);
        state.error.set(GL_CONTEXT_LOST_WEBGL);
        if let SavedState::Lost {
            by_page,
            restore_requested,
            error,
        } = &saved.state
        {
            state.loss_by_page.set(*by_page);
            state.context_restore_requested.set(*restore_requested);
            state.error.set(*error);
        }
        state.restore_extensions(loader, saved.extensions)?;
        after_insertion(loader, Stage::Observers, move |loader| {
            let context = context_of(canvas)?;
            match saved.state {
                SavedState::AsNew {
                    errors,
                    compressed_texture_formats,
                } => context
                    .state()
                    .make_again(loader, &errors, compressed_texture_formats)?,
                SavedState::LostWithSnapshot => queue_task_to_announce_loss(loader.vm(), context),
                SavedState::Lost { .. } => restore_context_if_wanted(loader.vm(), context),
            }
            Ok(())
        });
        Ok(Self {
            state,
            version: core::marker::PhantomData,
        })
    }

    fn after_load(_: Ref<Self>, _: &mut Loader<'_>) -> Result<(), Refusal> {
        // NB: The agent knows of it already.
        Ok(())
    }
}
