/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Canvas elements and their contexts, and decoded images.
//!
//! A 2D canvas has its pixels, its drawing states and its path in the file, whether the page listens for "contextlost" or
//! not. Of a WebGL context nothing is in the file but what it was created with. The page is told that it is lost.

use core::ptr::NonNull;

use ak::Utf16FlyString;
use libgfx_rust::path::{Path, PathVerb};
use libgfx_rust::{AffineTransform, Color, FloatPoint};
use libjs_rust::api::snapshot::HiddenObject;
use libjs_rust::api::{Gc, Trace};
use libweb_rust::dom::bindings::{self as dom_bindings, CanvasContextMode, EventTargetCell};
use libweb_rust::dom::node_ref::NodeRef;
use libweb_rust::dom::page_snapshot as dom_snapshot;

use super::fields::SavedNodeRef;
use super::groups::{Group, NOTHING};
use super::interfaces::interface;
use super::parts::{NodePart, part};
use super::{JsLoader, JsWriter, Loader, Refusal, Snapshot, Stage, Writer, after_insertion, as_node};
use crate::bindings::dom_node::DomNode;
use crate::bindings::interface::{Interface, Ref, cell_into_abi};
use crate::bindings::intrinsics::{ensure_interface_prototype_object, existing_interface_prototype_object};
use crate::bindings::world::on_main_thread;
use crate::canvas_2d::canvas::Canvas;
use crate::dom::dom_event_listener::DomEventListener;
use crate::html::canvas_rendering_context2d::CanvasRenderingContext2D;
use crate::html::html_canvas_element::{self, RenderingContext};
use crate::html::image_bitmap_rendering_context::ImageBitmapRenderingContext;
use crate::html::offscreen_canvas::OffscreenCanvas;
use crate::web_gl::state::ContextRef;
use crate::web_gl::web_gl_rendering_context::WebGLRenderingContext;
use crate::web_gl::web_gl2_rendering_context::WebGL2RenderingContext;

pub(super) const GROUP: Group = Group {
    kinds: &[
        interface::<crate::web_gl::angle_instanced_arrays::ANGLEInstancedArrays>("ANGLEInstancedArrays"),
        interface::<crate::html::canvas_gradient::CanvasGradient>("CanvasGradient"),
        interface::<crate::html::canvas_pattern::CanvasPattern>("CanvasPattern"),
        interface::<CanvasRenderingContext2D>("CanvasRenderingContext2D"),
        interface::<crate::web_gl::ext_blend_min_max::EXTBlendMinMax>("EXTBlendMinMax"),
        interface::<crate::web_gl::ext_color_buffer_float::EXTColorBufferFloat>("EXTColorBufferFloat"),
        interface::<crate::web_gl::ext_color_buffer_half_float::EXTColorBufferHalfFloat>("EXTColorBufferHalfFloat"),
        interface::<crate::web_gl::ext_render_snorm::EXTRenderSnorm>("EXTRenderSnorm"),
        interface::<crate::web_gl::ext_texture_filter_anisotropic::EXTTextureFilterAnisotropic>(
            "EXTTextureFilterAnisotropic",
        ),
        interface::<crate::web_gl::ext_texture_norm16::EXTTextureNorm16>("EXTTextureNorm16"),
        interface::<crate::html::image_bitmap::ImageBitmap>("ImageBitmap"),
        interface::<ImageBitmapRenderingContext>("ImageBitmapRenderingContext"),
        interface::<crate::html::image_data::ImageData>("ImageData"),
        interface::<crate::web_gl::khr_parallel_shader_compile::KHRParallelShaderCompile>("KHRParallelShaderCompile"),
        interface::<crate::web_gl::oes_element_index_uint::OESElementIndexUint>("OESElementIndexUint"),
        interface::<crate::web_gl::oes_standard_derivatives::OESStandardDerivatives>("OESStandardDerivatives"),
        interface::<crate::web_gl::oes_texture_float::OESTextureFloat>("OESTextureFloat"),
        interface::<crate::web_gl::oes_texture_half_float::OESTextureHalfFloat>("OESTextureHalfFloat"),
        interface::<crate::web_gl::oes_vertex_array_object::OESVertexArrayObject>("OESVertexArrayObject"),
        interface::<OffscreenCanvas>("OffscreenCanvas"),
        interface::<crate::html::offscreen_canvas_rendering_context2d::OffscreenCanvasRenderingContext2D>(
            "OffscreenCanvasRenderingContext2D",
        ),
        interface::<crate::html::path2d::Path2D>("Path2D"),
        interface::<crate::html::text_metrics::TextMetrics>("TextMetrics"),
        interface::<WebGL2RenderingContext>("WebGL2RenderingContext"),
        interface::<crate::web_gl::web_gl_active_info::WebGLActiveInfo>("WebGLActiveInfo"),
        interface::<crate::web_gl::web_gl_buffer::WebGLBuffer>("WebGLBuffer"),
        interface::<crate::web_gl::web_gl_color_buffer_float::WebGLColorBufferFloat>("WebGLColorBufferFloat"),
        interface::<crate::web_gl::web_gl_compressed_texture_s3tc::WebGLCompressedTextureS3tc>(
            "WebGLCompressedTextureS3tc",
        ),
        interface::<crate::web_gl::web_gl_compressed_texture_s3tc_srgb::WebGLCompressedTextureS3tcSrgb>(
            "WebGLCompressedTextureS3tcSrgb",
        ),
        interface::<crate::web_gl::web_gl_debug_renderer_info::WebGLDebugRendererInfo>("WebGLDebugRendererInfo"),
        interface::<crate::web_gl::web_gl_draw_buffers::WebGLDrawBuffers>("WebGLDrawBuffers"),
        interface::<crate::web_gl::web_gl_framebuffer::WebGLFramebuffer>("WebGLFramebuffer"),
        interface::<crate::web_gl::web_gl_lose_context::WebGLLoseContext>("WebGLLoseContext"),
        interface::<crate::web_gl::web_gl_program::WebGLProgram>("WebGLProgram"),
        interface::<crate::web_gl::web_gl_query::WebGLQuery>("WebGLQuery"),
        interface::<crate::web_gl::web_gl_renderbuffer::WebGLRenderbuffer>("WebGLRenderbuffer"),
        interface::<WebGLRenderingContext>("WebGLRenderingContext"),
        interface::<crate::web_gl::web_gl_sampler::WebGLSampler>("WebGLSampler"),
        interface::<crate::web_gl::web_gl_shader::WebGLShader>("WebGLShader"),
        interface::<crate::web_gl::web_gl_shader_precision_format::WebGLShaderPrecisionFormat>(
            "WebGLShaderPrecisionFormat",
        ),
        interface::<crate::web_gl::web_gl_sync::WebGLSync>("WebGLSync"),
        interface::<crate::web_gl::web_gl_texture::WebGLTexture>("WebGLTexture"),
        interface::<crate::web_gl::web_gl_transform_feedback::WebGLTransformFeedback>("WebGLTransformFeedback"),
        interface::<crate::web_gl::web_gl_uniform_location::WebGLUniformLocation>("WebGLUniformLocation"),
        interface::<crate::web_gl::web_gl_vertex_array_object::WebGLVertexArrayObject>("WebGLVertexArrayObject"),
        interface::<crate::web_gl::web_gl_vertex_array_object_oes::WebGLVertexArrayObjectOES>(
            "WebGLVertexArrayObjectOES",
        ),
    ],
    node_parts: &[part::<BoundContext>()],
    made_again: &[
        "DecodedImageData",
        "LazyLoadResumptionSteps",
        "PreparedImage",
        "SharedResourceRequest",
        // Objects that only their context, or an object of it, still has. They are lost with it, and no question leads
        // to them.
        "WebGLBuffer",
        "WebGLFramebuffer",
        "WebGLProgram",
        "WebGLQuery",
        "WebGLRenderbuffer",
        "WebGLSampler",
        "WebGLShader",
        "WebGLTexture",
        "WebGLTransformFeedback",
        "WebGLVertexArrayObject",
        "WebGLVertexArrayObjectOES",
    ],
    ..NOTHING
};

/// The interface prototype objects of the interfaces with [LegacyNoInterfaceObject], which only their objects lead to.
pub(super) fn hidden_prototypes() -> Vec<HiddenObject> {
    fn prototype_of<T: Interface>() -> HiddenObject {
        HiddenObject {
            name: format!("%{}.prototype%", T::NAME),
            find: Box::new(|vm, realm, may_make| match may_make {
                true => Some(ensure_interface_prototype_object(vm, realm, T::INTERFACE_NAME)),
                false => existing_interface_prototype_object(vm, realm, T::INTERFACE_NAME),
            }),
        }
    }
    vec![
        prototype_of::<crate::web_gl::angle_instanced_arrays::ANGLEInstancedArrays>(),
        prototype_of::<crate::web_gl::ext_blend_min_max::EXTBlendMinMax>(),
        prototype_of::<crate::web_gl::ext_color_buffer_float::EXTColorBufferFloat>(),
        prototype_of::<crate::web_gl::ext_color_buffer_half_float::EXTColorBufferHalfFloat>(),
        prototype_of::<crate::web_gl::ext_render_snorm::EXTRenderSnorm>(),
        prototype_of::<crate::web_gl::ext_texture_filter_anisotropic::EXTTextureFilterAnisotropic>(),
        prototype_of::<crate::web_gl::ext_texture_norm16::EXTTextureNorm16>(),
        prototype_of::<crate::web_gl::khr_parallel_shader_compile::KHRParallelShaderCompile>(),
        prototype_of::<crate::web_gl::oes_element_index_uint::OESElementIndexUint>(),
        prototype_of::<crate::web_gl::oes_standard_derivatives::OESStandardDerivatives>(),
        prototype_of::<crate::web_gl::oes_texture_float::OESTextureFloat>(),
        prototype_of::<crate::web_gl::oes_texture_half_float::OESTextureHalfFloat>(),
        prototype_of::<crate::web_gl::oes_vertex_array_object::OESVertexArrayObject>(),
        prototype_of::<crate::web_gl::web_gl_color_buffer_float::WebGLColorBufferFloat>(),
        prototype_of::<crate::web_gl::web_gl_compressed_texture_s3tc::WebGLCompressedTextureS3tc>(),
        prototype_of::<crate::web_gl::web_gl_compressed_texture_s3tc_srgb::WebGLCompressedTextureS3tcSrgb>(),
        prototype_of::<crate::web_gl::web_gl_debug_renderer_info::WebGLDebugRendererInfo>(),
        prototype_of::<crate::web_gl::web_gl_draw_buffers::WebGLDrawBuffers>(),
        prototype_of::<crate::web_gl::web_gl_lose_context::WebGLLoseContext>(),
        prototype_of::<crate::web_gl::web_gl_vertex_array_object_oes::WebGLVertexArrayObjectOES>(),
    ]
}

/// The context of a canvas element. https://html.spec.whatwg.org/multipage/canvas.html#concept-canvas-context-mode
#[derive(Snapshot)]
enum BoundContext {
    #[snapshot("2d")]
    TwoD { context: Ref<CanvasRenderingContext2D> },
    #[snapshot("bitmaprenderer")]
    BitmapRenderer { context: Ref<ImageBitmapRenderingContext> },
    #[snapshot("webgl")]
    WebGL { context: Ref<WebGLRenderingContext> },
    #[snapshot("webgl2")]
    WebGL2 { context: Ref<WebGL2RenderingContext> },
}

impl NodePart for BoundContext {
    const NAME: &'static str = "context of a canvas";

    fn of(writer: &mut Writer<'_>, node: NodeRef) -> Option<Self> {
        if dom_snapshot::is_captured_canvas(node) {
            writer.refuse("a canvas that a MediaStream captures");
        }
        let (mode, context) = html_canvas_element::context_of(&DomNode::from(node.cell()));
        if mode == CanvasContextMode::Placeholder {
            writer.refuse("a canvas that an OffscreenCanvas draws for (transferControlToOffscreen())");
        }
        Some(match context? {
            RenderingContext::CanvasRenderingContext2D(context) => Self::TwoD { context },
            RenderingContext::ImageBitmapRenderingContext(context) => Self::BitmapRenderer { context },
            RenderingContext::WebGLRenderingContext(context) => Self::WebGL { context },
            RenderingContext::WebGL2RenderingContext(context) => Self::WebGL2 { context },
        })
    }

    fn restore(self, loader: &mut Loader<'_>, node: NodeRef) -> Result<(), Refusal> {
        let cx = on_main_thread(loader.vm());
        let (mode, cell) = match self {
            Self::TwoD { context } => (CanvasContextMode::TwoD, cell_into_abi(context)),
            Self::BitmapRenderer { context } => (CanvasContextMode::BitmapRenderer, cell_into_abi(context)),
            Self::WebGL { context } => (CanvasContextMode::WebGL, cell_into_abi(context)),
            Self::WebGL2 { context } => (CanvasContextMode::WebGL2, cell_into_abi(context)),
        };
        if !dom_snapshot::is_canvas(node) || dom_bindings::canvas_context(cx, node.cell()).0 != CanvasContextMode::None
        {
            return Err(Refusal::damaged(
                "a context for something that is no canvas without one",
            ));
        }
        dom_bindings::set_canvas_context(cx, node.cell(), mode, NonNull::new(cell));
        after_insertion(loader, Stage::Elements, move |_| {
            let canvas = match &self {
                Self::TwoD { context } => context.canvas_handle(),
                Self::BitmapRenderer { context } => context.canvas_handle(),
                Self::WebGL { context } => ContextRef::WebGL1(*context).state().canvas(),
                Self::WebGL2 { context } => ContextRef::WebGL2(*context).state().canvas(),
            };
            if canvas.cell() != NonNull::from(node.cell()).cast() {
                return Err(Refusal::damaged("a canvas has the context of another one"));
            }
            html_canvas_element::did_get_context(&DomNode::from(node.cell()));
            Ok(())
        });
        Ok(())
    }
}

/// The canvas that a context is of.
#[derive(Snapshot, Trace)]
pub(crate) enum SavedCanvas {
    #[snapshot("canvas element")]
    Element { element: SavedNodeRef },
    #[snapshot("OffscreenCanvas")]
    Offscreen { canvas: Ref<OffscreenCanvas> },
}

impl From<Canvas> for SavedCanvas {
    fn from(canvas: Canvas) -> Self {
        match canvas {
            Canvas::Element(cell) => Self::Element {
                // SAFETY: The cell is that of a live canvas element.
                element: SavedNodeRef(as_node(unsafe { Gc::from_non_null(cell.cast()) }).expect("a canvas is a node")),
            },
            Canvas::Offscreen(canvas) => Self::Offscreen { canvas },
        }
    }
}

impl SavedCanvas {
    pub(crate) fn into_canvas(self) -> Result<Canvas, Refusal> {
        match self {
            Self::Element { element } if dom_snapshot::is_canvas(element.0) => {
                Ok(Canvas::Element(NonNull::from(element.0.cell()).cast()))
            }
            Self::Element { .. } => Err(Refusal::damaged("a context is that of an element that is no canvas")),
            Self::Offscreen { canvas } => Ok(Canvas::Offscreen(canvas)),
        }
    }
}

/// Whether script of the page listens to the canvas for events of the type.
pub(crate) fn listens_for(writer: &Writer<'_>, target: &EventTargetCell, event_type: &str) -> bool {
    let event_type = Utf16FlyString::from_utf8(event_type);
    let saved = dom_snapshot::saved_event_target(on_main_thread(writer.vm()), target);
    saved.is_some_and(|saved| {
        saved.listeners.into_iter().any(|listener| {
            let listener = DomEventListener::of_ref(listener);
            *listener.event_type() == event_type && !listener.is_of_engine()
        })
    })
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "the file has floats as doubles, which hold each of them"
)]
pub(crate) fn float(number: f64) -> f32 {
    number as f32
}

/// The six elements of a matrix that is 2D. https://drafts.csswg.org/geometry/#matrix
#[derive(Snapshot, Clone, Copy)]
pub(crate) struct SavedMatrix {
    #[snapshot("m11")]
    m11: f64,
    #[snapshot("m12")]
    m12: f64,
    #[snapshot("m21")]
    m21: f64,
    #[snapshot("m22")]
    m22: f64,
    #[snapshot("m41")]
    m41: f64,
    #[snapshot("m42")]
    m42: f64,
}

impl From<AffineTransform> for SavedMatrix {
    fn from(transform: AffineTransform) -> Self {
        let [m11, m12, m21, m22, m41, m42] = transform.values.map(f64::from);
        Self {
            m11,
            m12,
            m21,
            m22,
            m41,
            m42,
        }
    }
}

impl From<SavedMatrix> for AffineTransform {
    fn from(matrix: SavedMatrix) -> Self {
        let SavedMatrix {
            m11,
            m12,
            m21,
            m22,
            m41,
            m42,
        } = matrix;
        Self::new(float(m11), float(m12), float(m21), float(m22), float(m41), float(m42))
    }
}

/// A color with 8 bits a component.
#[derive(Snapshot, Clone, Copy)]
pub(crate) struct SavedColor {
    #[snapshot("red")]
    red: u8,
    #[snapshot("green")]
    green: u8,
    #[snapshot("blue")]
    blue: u8,
    #[snapshot("alpha")]
    alpha: u8,
}

impl From<Color> for SavedColor {
    fn from(color: Color) -> Self {
        Self {
            red: color.red(),
            green: color.green(),
            blue: color.blue(),
            alpha: color.alpha(),
        }
    }
}

impl From<SavedColor> for Color {
    fn from(color: SavedColor) -> Self {
        Self::from_rgba(color.red, color.green, color.blue, color.alpha)
    }
}

#[derive(Snapshot, Clone, Copy)]
pub(crate) struct SavedPoint {
    #[snapshot("x")]
    x: f64,
    #[snapshot("y")]
    y: f64,
}

impl From<FloatPoint> for SavedPoint {
    fn from(point: FloatPoint) -> Self {
        Self {
            x: f64::from(point.x),
            y: f64::from(point.y),
        }
    }
}

impl From<SavedPoint> for FloatPoint {
    fn from(point: SavedPoint) -> Self {
        Self {
            x: float(point.x),
            y: float(point.y),
        }
    }
}

/// A step that adds to a path, by the method that adds it. Arcs are conics by the time they are in a path.
#[derive(Snapshot)]
enum SavedPathStep {
    #[snapshot("moveTo")]
    Move { point: SavedPoint },
    #[snapshot("lineTo")]
    Line { point: SavedPoint },
    #[snapshot("quadraticCurveTo")]
    Quadratic { control: SavedPoint, point: SavedPoint },
    #[snapshot("conic")]
    Conic {
        control: SavedPoint,
        point: SavedPoint,
        weight: f64,
    },
    #[snapshot("bezierCurveTo")]
    Cubic {
        control1: SavedPoint,
        control2: SavedPoint,
        point: SavedPoint,
    },
    #[snapshot("closePath")]
    Close,
}

/// https://html.spec.whatwg.org/multipage/canvas.html#concept-path
#[derive(Snapshot)]
pub(crate) struct SavedPath {
    #[snapshot("subpaths")]
    steps: Vec<SavedPathStep>,
    /// None if the next step has to start a subpath.
    #[snapshot("start of the last subpath")]
    start_of_last_subpath: Option<SavedPoint>,
}

impl From<&Path> for SavedPath {
    fn from(path: &Path) -> Self {
        let mut points = path.points().iter().map(|point| SavedPoint::from(*point));
        let mut weights = path.conic_weights().iter().map(|weight| f64::from(*weight));
        let mut point = || points.next().expect("a path has the points of its verbs");
        let steps = path.verbs().iter().map(|verb| match verb {
            PathVerb::Move => SavedPathStep::Move { point: point() },
            PathVerb::Line => SavedPathStep::Line { point: point() },
            PathVerb::Quad => SavedPathStep::Quadratic {
                control: point(),
                point: point(),
            },
            PathVerb::Conic => SavedPathStep::Conic {
                control: point(),
                point: point(),
                weight: weights.next().expect("a path has the weights of its verbs"),
            },
            PathVerb::Cubic => SavedPathStep::Cubic {
                control1: point(),
                control2: point(),
                point: point(),
            },
            PathVerb::Close => SavedPathStep::Close,
        });
        Self {
            steps: steps.collect(),
            start_of_last_subpath: path.start_of_last_subpath().map(SavedPoint::from),
        }
    }
}

impl SavedPath {
    pub(crate) fn into_path(self) -> Result<Path, Refusal> {
        let (mut verbs, mut points, mut weights) = (Vec::with_capacity(self.steps.len()), Vec::new(), Vec::new());
        for step in self.steps {
            let (verb, points_of_step) = match step {
                SavedPathStep::Move { point } => (PathVerb::Move, vec![point]),
                SavedPathStep::Line { point } => (PathVerb::Line, vec![point]),
                SavedPathStep::Quadratic { control, point } => (PathVerb::Quad, vec![control, point]),
                SavedPathStep::Conic { control, point, weight } => {
                    weights.push(float(weight));
                    (PathVerb::Conic, vec![control, point])
                }
                SavedPathStep::Cubic {
                    control1,
                    control2,
                    point,
                } => (PathVerb::Cubic, vec![control1, control2, point]),
                SavedPathStep::Close => (PathVerb::Close, Vec::new()),
            };
            verbs.push(verb);
            points.extend(points_of_step.into_iter().map(FloatPoint::from));
        }
        let start_of_last_subpath = self.start_of_last_subpath.map(FloatPoint::from);
        Path::from_contours(&verbs, &points, &weights, start_of_last_subpath)
            .ok_or_else(|| Refusal::damaged("a path has a segment before its first point"))
    }
}
