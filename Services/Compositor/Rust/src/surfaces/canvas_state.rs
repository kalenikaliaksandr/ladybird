/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The save stack of a GPU painter: the matrix, the clips and the layers that the replay pushed, kept as Skia's raster
//! canvas keeps them. The painter answers the queries of the replay from it, and takes the matrix and the clip of each
//! GPU draw from it, so that a paint that the GPU draws entirely needs no Skia painter.
//!
//! The replay culls and sizes what it draws with these answers, so they must be those of Skia. The arithmetic below
//! follows Skia's raster canvas step by step, with the same float operations in the same order:
//!
//! - The matrix is the one that the replay sets and concatenates, as Skia's 4x4 matrix.
//! - Skia clips in the pixels of the innermost layer, under the matrix divided by its w where its last row is
//!   (0, 0, 0, w).
//! - On a clip of whole pixels, a rect under a matrix that only scales and translates clips whole pixels where each
//!   mapped edge is within 1/8 of a pixel of a whole pixel: each edge is rounded, halves up. Other rects are
//!   antialiased: the clip then holds coverage values, and the pixels that an edge crosses are covered partly. Skia
//!   takes such a clip as one rect again only where it covers each of its pixels fully and starts at the top row of the
//!   layer, as SkAAClip::isRect() compares the offset of its row from its top with its bottom. The bounds of a clip are
//!   the pixels that it covers at all.
//! - A rounded rect clips as its rect where its corners lie outside the clip.
//! - A layer starts with a clip of its own bounds: the bounds of the clip around it, cut to its content bounds mapped and
//!   rounded out with a tolerance of 1/1000 of a pixel. Under perspective, only Skia knows them. A layer that draws
//!   nothing, as one whose opacity rounds to 0, one under an empty clip or one under a matrix that cannot be inverted,
//!   empties the clip instead.
//! - `device_clip_bounds()` answers the bounds, and (0, 0, 0, 0) for an empty clip.
//! - `would_be_fully_clipped()` maps the rect through the matrix, clipped to w > 0 under perspective, and answers whether
//!   it misses the bounds grown by one pixel on each side. An empty clip rejects every rect, and so does a rect that
//!   maps to an empty or an infinite one.
//!
//! Where the answer depends on pixels that only Skia's rasterizer knows, as on a rounded corner, a path, a turned rect
//! or an edge too close to a whole pixel to tell, the clip is `Coverage::Unknown`. Each level also has bounds of its own:
//! the pixels outside of which the clip leaves nothing, as the renderer draws it, see `Level::bounds()`. Where the clip
//! is `Coverage::Unknown`, the answers come from these bounds. They contain every pixel that Skia's clip covers, and
//! they can be larger by a pixel, where Skia leaves out a pixel that the shape covers by too little. The replay then
//! draws a little more than with Skia, which the clip hides. Only where these bounds are not known either, as for a
//! shape behind the viewer, the painter asks Skia.

use crate::raster_host::FfiCanvasState;
use crate::surfaces::painter_calls::Call;
use libcompositing_rust::display_list::commands::{ClipMode, ReplayClip, ReplayLayer};
use libgfx_rust::path::Path;
use libgfx_rust::path::ffi::PathGeometryData;
use libgfx_rust::{
    AffineTransform, CompositingAndBlendingOperator, FloatMatrix4x4, FloatPoint, FloatVector3, IntRect, IntSize,
    WindingRule,
};
use std::rc::Rc;

/// A rect of whole pixels by its edges, as Skia keeps one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Edges {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl Edges {
    pub const EMPTY: Self = Self {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };

    pub fn of(rect: IntRect) -> Self {
        Self {
            left: rect.x,
            top: rect.y,
            right: rect.x.wrapping_add(rect.width),
            bottom: rect.y.wrapping_add(rect.height),
        }
    }

    pub fn to_int_rect(self) -> IntRect {
        IntRect::new(
            self.left,
            self.top,
            self.right.wrapping_sub(self.left),
            self.bottom.wrapping_sub(self.top),
        )
    }

    /// As Skia: empty without width or height, or where these do not fit in 32 bits.
    pub fn is_empty(self) -> bool {
        let width = i64::from(self.right) - i64::from(self.left);
        let height = i64::from(self.bottom) - i64::from(self.top);
        width <= 0 || height <= 0 || i32::try_from(width | height).is_err()
    }

    fn width(self) -> i64 {
        i64::from(self.right) - i64::from(self.left)
    }

    fn height(self) -> i64 {
        i64::from(self.bottom) - i64::from(self.top)
    }

    /// The intersection, which is `EMPTY` where it is empty.
    pub fn intersected(self, other: Self) -> Self {
        let edges = Self {
            left: self.left.max(other.left),
            top: self.top.max(other.top),
            right: self.right.min(other.right),
            bottom: self.bottom.min(other.bottom),
        };
        if edges.is_empty() { Self::EMPTY } else { edges }
    }

    fn translated(self, x: i32, y: i32) -> Self {
        Self {
            left: self.left.wrapping_add(x),
            top: self.top.wrapping_add(y),
            right: self.right.wrapping_add(x),
            bottom: self.bottom.wrapping_add(y),
        }
    }

    pub fn contains(self, other: Self) -> bool {
        self.left <= other.left && self.top <= other.top && self.right >= other.right && self.bottom >= other.bottom
    }
}

/// The sides of a clip whose pixels are covered only partly.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Sides {
    pub left: bool,
    pub top: bool,
    pub right: bool,
    pub bottom: bool,
}

impl Sides {
    fn any(self) -> bool {
        self.left || self.top || self.right || self.bottom
    }
}

/// The pixels that the clip leaves, as Skia's raster clip holds them, in pixels of the target.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Coverage {
    /// Whole pixels: every pixel of the rect, and none other. `Edges::EMPTY` for an empty clip.
    Rect(Edges),
    /// Coverage values: the pixels of the rect and none other, those along the marked sides only partly.
    Antialiased { edges: Edges, partial: Sides },
    /// Only Skia knows which pixels.
    Unknown,
}

impl Coverage {
    fn rect(edges: Edges) -> Self {
        Self::Rect(if edges.is_empty() { Edges::EMPTY } else { edges })
    }

    fn is_empty(self) -> bool {
        self == Self::Rect(Edges::EMPTY)
    }

    fn translated(self, x: i32, y: i32) -> Self {
        match self {
            Self::Rect(edges) if edges.is_empty() => self,
            Self::Rect(edges) => Self::Rect(edges.translated(x, y)),
            Self::Antialiased { edges, partial } => Self::Antialiased {
                edges: edges.translated(x, y),
                partial,
            },
            Self::Unknown => self,
        }
    }

    /// The bounds of the pixels, where known. `EMPTY` for an empty clip.
    pub fn bounds(self) -> Option<Edges> {
        match self {
            Self::Rect(edges) | Self::Antialiased { edges, .. } => Some(edges),
            Self::Unknown => None,
        }
    }
}

/// A clip that the replay pushed, as plain data: the shape, how it combines, and the matrix it was pushed under. Skia
/// fixes a clip in pixels when it is pushed, so a later change of the matrix does not move it.
#[derive(Clone, Debug)]
pub enum ClipElement {
    /// A rect, with rounded corners where `clip.corner_radii` has any.
    Rect {
        clip: ReplayClip,
        matrix: FloatMatrix4x4,
    },
    Path {
        path: Rc<ClipPath>,
        matrix: FloatMatrix4x4,
    },
    /// In pixels of the target, without antialiasing.
    Polygon(Rc<[FloatVector3]>),
}

/// The path of a clip, copied from what the replay lent.
#[derive(Debug)]
pub enum ClipPath {
    Geometry {
        verbs: Vec<u8>,
        points: Vec<FloatPoint>,
        conic_weights: Vec<f32>,
        fill_rule: u8,
        identity: u64,
        winding_rule: WindingRule,
    },
    Serialized {
        bytes: Vec<u8>,
        /// The path that the bytes describe, which is empty where they describe none, as for Skia.
        path: Path,
        winding_rule: WindingRule,
        mode: ClipMode,
    },
}

impl ClipPath {
    pub fn mode(&self) -> ClipMode {
        match self {
            Self::Geometry { .. } => ClipMode::Intersect,
            Self::Serialized { mode, .. } => *mode,
        }
    }

    /// The bounds of the points of the path, as (left, top, right, bottom). None for a path without points.
    pub fn local_bounds(&self) -> Option<[f32; 4]> {
        let bounds = |points: &[FloatPoint]| {
            let first = points.first()?;
            Some(points.iter().fold([first.x, first.y, first.x, first.y], |rect, point| {
                [
                    rect[0].min(point.x),
                    rect[1].min(point.y),
                    rect[2].max(point.x),
                    rect[3].max(point.y),
                ]
            }))
        };
        match self {
            Self::Geometry { points, .. } => bounds(points),
            Self::Serialized { path, .. } => bounds(path.points()),
        }
    }
}

/// The call that opened a level, kept so that the Skia painter of the GPU painter can make the same call when it starts.
#[derive(Clone, Debug)]
pub enum Opener {
    /// The state that the paint began with.
    Base,
    Clip(ClipElement),
    Transform(AffineTransform),
    /// A layer that the GPU draws, or that empties the clip. The bytes of its filters live in what the replay holds
    /// for the whole paint.
    Layer(ReplayLayer),
}

impl Opener {
    /// Hands the call that opened the level to `f`. None for the base.
    pub fn with_call<R>(&self, f: impl FnOnce(Call<'_>) -> R) -> Option<R> {
        Some(match self {
            Self::Base => return None,
            Self::Clip(ClipElement::Rect { clip, .. }) => f(Call::PushClip(clip)),
            Self::Clip(ClipElement::Path { path, .. }) => match &**path {
                ClipPath::Geometry {
                    verbs,
                    points,
                    conic_weights,
                    fill_rule,
                    identity,
                    winding_rule,
                } => {
                    let data = PathGeometryData {
                        verbs: verbs.as_ptr(),
                        verb_count: verbs.len(),
                        points: points.as_ptr(),
                        point_count: points.len(),
                        conic_weights: conic_weights.as_ptr(),
                        conic_weight_count: conic_weights.len(),
                        fill_rule: *fill_rule,
                    };
                    f(Call::PushClipPath {
                        path: &data,
                        identity: *identity,
                        winding_rule: *winding_rule,
                    })
                }
                ClipPath::Serialized {
                    bytes,
                    winding_rule,
                    mode,
                    ..
                } => f(Call::PushClipPathBytes {
                    bytes,
                    winding_rule: *winding_rule,
                    mode: *mode,
                }),
            },
            Self::Clip(ClipElement::Polygon(vertices)) => f(Call::PushDeviceSpacePlaneClip(vertices)),
            Self::Transform(transform) => f(Call::PushTransform(transform)),
            Self::Layer(layer) => f(Call::PushLayer(layer)),
        })
    }
}

/// A level of the save stack.
pub struct Level {
    /// Tells levels apart, so that the Skia painter knows which levels it holds.
    pub serial: u64,
    pub opener: Opener,
    /// The last matrix that the replay set at this level, with a serial of its own.
    pub set_matrix: Option<(u64, FloatMatrix4x4)>,
    matrix: FloatMatrix4x4,
    coverage: Coverage,
    /// Where the pixels of the innermost layer start, in pixels of the target. Skia clips in those pixels.
    origin: (i32, i32),
    bounds: Option<Edges>,
}

impl Level {
    /// The bounds of the layer that opened the level, which are empty where it empties the clip.
    pub fn layer_bounds(&self) -> Option<Edges> {
        match self.opener {
            Opener::Layer(_) => self.coverage.bounds(),
            _ => None,
        }
    }

    /// The pixels outside of which the clip of the level leaves nothing: those of the coverage where it is known, else
    /// the bounds of the shapes of the clips rounded out to whole pixels and intersected, where a shape that subtracts
    /// changes nothing. None where they are not known.
    pub fn bounds(&self) -> Option<Edges> {
        self.bounds
    }

    pub fn coverage(&self) -> Coverage {
        self.coverage
    }
}

/// What Skia does with a layer that only has an opacity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LayerBounds {
    /// It makes a layer with these bounds, or empties the clip where they are empty.
    Known(Edges),
    /// Only Skia knows.
    Unknown,
}

pub struct CanvasState {
    levels: Vec<Level>,
    /// Counts the changes of the save stack. A new level and a set_matrix take the count as their serial.
    changes: u64,
    /// Skia does not antialias clips on a surface this large, see SkScan::PathRequiresTiling().
    antialiases: bool,
}

impl CanvasState {
    /// The state of a painter on a surface of `size` whose canvas has the clip and the matrix of the target, made as
    /// `GpuPainter::start_shadow()` makes it for Skia: clipped to the clip of the target, translated, then scaled.
    pub fn new(target: &FfiCanvasState, size: IntSize) -> Self {
        let mut matrix = FloatMatrix4x4::identity();
        if target.translate_x != 0.0 || target.translate_y != 0.0 {
            pre_translate(&mut matrix, target.translate_x, target.translate_y);
        }
        if target.scale_x != 1.0 || target.scale_y != 1.0 {
            pre_scale(&mut matrix, target.scale_x, target.scale_y);
        }
        let surface = Edges {
            left: 0,
            top: 0,
            right: size.width,
            bottom: size.height,
        };
        const LARGEST_ANTIALIASED_SIDE: i32 = 32767 >> 1;
        Self {
            levels: vec![Level {
                serial: 0,
                opener: Opener::Base,
                set_matrix: None,
                matrix,
                coverage: Coverage::rect(surface.intersected(Edges::of(target.device_clip))),
                origin: (0, 0),
                bounds: Some(surface.intersected(Edges::of(target.device_clip))),
            }],
            changes: 1,
            antialiases: size.width <= LARGEST_ANTIALIASED_SIDE && size.height <= LARGEST_ANTIALIASED_SIDE,
        }
    }

    pub fn levels(&self) -> &[Level] {
        &self.levels
    }

    /// The calls that make this save stack from the base, in order, by the index of their level, whether they open it,
    /// and their serial: for each level, the call that opened it, then the last set_matrix made in it.
    pub fn calls(&self) -> impl Iterator<Item = (usize, bool, u64)> {
        self.levels.iter().enumerate().flat_map(|(index, level)| {
            let opens = (!matches!(level.opener, Opener::Base)).then_some((index, true, level.serial));
            let sets_matrix = level.set_matrix.map(|(serial, _)| (index, false, serial));
            opens.into_iter().chain(sets_matrix)
        })
    }

    pub fn top_serial(&self) -> u64 {
        self.top().serial
    }

    fn top(&self) -> &Level {
        self.levels.last().expect("the save stack has its base")
    }

    fn serial(&mut self) -> u64 {
        self.changes += 1;
        self.changes
    }

    /// Changes whenever the save stack changes.
    pub fn version(&self) -> u64 {
        self.changes
    }

    pub fn matrix(&self) -> FloatMatrix4x4 {
        self.top().matrix
    }

    pub fn coverage(&self) -> Coverage {
        self.top().coverage
    }

    /// See `Level::bounds()`.
    pub fn bounds(&self) -> Option<Edges> {
        self.top().bounds
    }

    /// Whether Skia antialiases clips on the surface.
    pub fn antialiases(&self) -> bool {
        self.antialiases
    }

    /// The index of the level of the innermost layer, or of the base. The clips that the next draw is clipped to are
    /// those of this level and of the levels above it.
    pub fn innermost_layer(&self) -> usize {
        self.levels
            .iter()
            .rposition(|level| matches!(level.opener, Opener::Layer(_)))
            .unwrap_or(0)
    }

    /// The clips that the next draw is clipped to, from the bounds of the innermost layer on, as plain data.
    pub fn clip_elements(&self) -> impl Iterator<Item = &ClipElement> {
        self.levels[self.innermost_layer()..]
            .iter()
            .filter_map(|level| match &level.opener {
                Opener::Clip(element) => Some(element),
                _ => None,
            })
    }

    /// Takes a state call: `set_matrix`, or a call that pushes a clip or a transform.
    pub fn apply(&mut self, call: Call<'_>) {
        match call {
            Call::SetMatrix(matrix) => {
                let serial = self.serial();
                let top = self.levels.last_mut().expect("the save stack has its base");
                top.matrix = *matrix;
                top.set_matrix = Some((serial, *matrix));
            }
            Call::PushTransform(transform) => {
                let mut matrix = self.top().matrix;
                // NB: Skia skips a concatenation with the identity.
                let [a, b, c, d, e, f] = transform.values;
                if !(a == 1.0 && b == 0.0 && c == 0.0 && d == 1.0 && e == 0.0 && f == 0.0) {
                    let affine = FloatMatrix4x4 {
                        elements: [
                            [a, c, 0.0, e],
                            [b, d, 0.0, f],
                            [0.0, 0.0, 1.0, 0.0],
                            [0.0, 0.0, 0.0, 1.0],
                        ],
                    };
                    matrix = concat(&matrix, &affine);
                }
                let coverage = self.top().coverage;
                self.push(Opener::Transform(*transform), matrix, coverage);
            }
            Call::PushClip(clip) => {
                let coverage = self.clip_rect_or_rounded_rect(clip);
                let matrix = self.top().matrix;
                self.push(
                    Opener::Clip(ClipElement::Rect { clip: *clip, matrix }),
                    matrix,
                    coverage,
                );
            }
            Call::PushClipPath {
                path,
                identity,
                winding_rule,
            } => {
                // SAFETY: The replay lends the path for the call.
                let path = unsafe { copy_path(path, identity, winding_rule) };
                let matrix = self.top().matrix;
                let coverage = self.clip_only_skia_knows();
                self.push(
                    Opener::Clip(ClipElement::Path {
                        path: Rc::new(path),
                        matrix,
                    }),
                    matrix,
                    coverage,
                );
            }
            Call::PushClipPathBytes {
                bytes,
                winding_rule,
                mode,
            } => {
                let path = ClipPath::Serialized {
                    bytes: bytes.to_vec(),
                    path: Path::from_serialized_bytes(bytes),
                    winding_rule,
                    mode,
                };
                let matrix = self.top().matrix;
                let coverage = self.clip_only_skia_knows();
                self.push(
                    Opener::Clip(ClipElement::Path {
                        path: Rc::new(path),
                        matrix,
                    }),
                    matrix,
                    coverage,
                );
            }
            Call::PushDeviceSpacePlaneClip(vertices) => {
                let coverage = self.clip_only_skia_knows();
                // NB: Skia sets the identity matrix to clip in pixels, which stays until the level is popped.
                self.push(
                    Opener::Clip(ClipElement::Polygon(vertices.into())),
                    FloatMatrix4x4::identity(),
                    coverage,
                );
            }
            _ => unreachable!("only calls that set the matrix or push a clip or a transform are applied"),
        }
    }

    /// Pushes a layer, with the bounds that `layer_bounds()` or Skia gave. Empty bounds empty the clip.
    pub fn push_layer(&mut self, layer: &ReplayLayer, bounds: Edges) {
        let matrix = self.top().matrix;
        let origin = if bounds.is_empty() {
            self.top().origin
        } else {
            (bounds.left, bounds.top)
        };
        let serial = self.serial();
        self.levels.push(Level {
            serial,
            opener: Opener::Layer(*layer),
            set_matrix: None,
            matrix,
            coverage: Coverage::rect(bounds),
            origin,
            bounds: Some(if bounds.is_empty() { Edges::EMPTY } else { bounds }),
        });
    }

    /// Pops the top level, and answers it. The base stays.
    pub fn pop(&mut self) -> Option<Level> {
        if self.levels.len() == 1 {
            return None;
        }
        self.changes += 1;
        self.levels.pop()
    }

    fn push(&mut self, opener: Opener, matrix: FloatMatrix4x4, coverage: Coverage) {
        let origin = self.top().origin;
        let bounds = match coverage.bounds() {
            Some(bounds) => Some(bounds),
            None => self.shape_bounds(&opener),
        };
        let serial = self.serial();
        self.levels.push(Level {
            serial,
            opener,
            set_matrix: None,
            matrix,
            coverage,
            origin,
            bounds,
        });
    }

    /// The bounds of the clip after the opener, from the bounds before it and the shape of a clip, see `Level::bounds()`.
    fn shape_bounds(&self, opener: &Opener) -> Option<Edges> {
        let before = self.top().bounds;
        let (shape, intersects) = match opener {
            Opener::Clip(ClipElement::Rect { clip, matrix }) => {
                let rect = sorted(make_xywh(clip.rect.x, clip.rect.y, clip.rect.width, clip.rect.height));
                // NB: Skia ignores a rect that is not finite.
                let shape = is_finite(&rect).then(|| map_rect_4x4(matrix, rect));
                (shape, clip.mode == ClipMode::Intersect)
            }
            Opener::Clip(ClipElement::Path { path, matrix }) => (
                path.local_bounds().map(|rect| map_rect_4x4(matrix, rect)),
                path.mode() == ClipMode::Intersect,
            ),
            Opener::Clip(ClipElement::Polygon(vertices)) => {
                let mut rect = [f32::INFINITY, f32::INFINITY, f32::NEG_INFINITY, f32::NEG_INFINITY];
                for vertex in vertices.iter() {
                    rect = [
                        rect[0].min(vertex.x),
                        rect[1].min(vertex.y),
                        rect[2].max(vertex.x),
                        rect[3].max(vertex.y),
                    ];
                }
                (Some(rect), true)
            }
            Opener::Base | Opener::Transform(_) | Opener::Layer(_) => (None, false),
        };
        let Some(shape) = shape.filter(|_| intersects) else {
            return before;
        };
        // NaN edges, as from a rect that maps to nothing in front of the viewer, leave nothing.
        let shape = if shape.iter().any(|edge| edge.is_nan()) {
            Edges::EMPTY
        } else {
            round_out(shape)
        };
        let shape = if shape.is_empty() { Edges::EMPTY } else { shape };
        Some(match before {
            Some(before) => before.intersected(shape),
            None => shape,
        })
    }

    /// The clip after a path or a polygon: still empty where it was empty, else only Skia knows.
    fn clip_only_skia_knows(&self) -> Coverage {
        if self.top().coverage.is_empty() {
            Coverage::Rect(Edges::EMPTY)
        } else {
            Coverage::Unknown
        }
    }

    /// The matrix that Skia clips under: the canvas matrix divided by its w where its last row is (0, 0, 0, w), in the
    /// pixels of the innermost layer.
    fn device_matrix(&self) -> FloatMatrix4x4 {
        let top = self.top();
        let mut matrix = normalized_perspective(&top.matrix);
        if top.origin != (0, 0) {
            let mut to_layer = FloatMatrix4x4::identity();
            to_layer.elements[0][3] = -(top.origin.0 as f32);
            to_layer.elements[1][3] = -(top.origin.1 as f32);
            matrix = concat(&to_layer, &matrix);
        }
        matrix
    }

    /// The clip after the replay pushes a rect or a rounded rect, see SkCanvas::clipRect() and clipRRect().
    fn clip_rect_or_rounded_rect(&self, clip: &ReplayClip) -> Coverage {
        let coverage = self.top().coverage;
        if coverage.is_empty() || coverage == Coverage::Unknown {
            return coverage;
        }
        let rect = make_xywh(clip.rect.x, clip.rect.y, clip.rect.width, clip.rect.height);
        let device = self.device_matrix();
        let (origin_x, origin_y) = self.top().origin;
        let on_layer = coverage.translated(origin_x.wrapping_neg(), origin_y.wrapping_neg());
        let clipped = if clip.corner_radii.has_any_radius() {
            self.clip_rounded_rect(on_layer, &device, rect, clip)
        } else {
            // NB: Skia ignores a rect that is not finite.
            if !is_finite(&rect) {
                return coverage;
            }
            self.clip_rect(on_layer, &device, sorted(rect), clip.mode)
        };
        clipped.translated(origin_x, origin_y)
    }

    /// See SkRasterClip::op() for a rect, in the pixels of the layer.
    fn clip_rect(&self, coverage: Coverage, device: &FloatMatrix4x4, rect: [f32; 4], mode: ClipMode) -> Coverage {
        if !is_scale_translate(device) {
            // Skia clips to a path then.
            return Coverage::Unknown;
        }
        let rect = map_rect_scale_translate(device, rect);
        match coverage {
            Coverage::Rect(edges) => {
                if !self.antialiases || rect.iter().all(|edge| is_nearly_whole(*edge)) {
                    let rounded = Edges {
                        left: round_to_int(rect[0]),
                        top: round_to_int(rect[1]),
                        right: round_to_int(rect[2]),
                        bottom: round_to_int(rect[3]),
                    };
                    match mode {
                        ClipMode::Intersect => Coverage::rect(edges.intersected(rounded)),
                        ClipMode::Difference => subtract_whole_pixels(edges, rounded),
                    }
                } else {
                    clip_antialiased(edges, Sides::default(), rect, mode).unwrap_or(Coverage::Unknown)
                }
            }
            Coverage::Antialiased { edges, partial } => {
                clip_antialiased(edges, partial, rect, mode).unwrap_or(Coverage::Unknown)
            }
            Coverage::Unknown => Coverage::Unknown,
        }
    }

    /// See SkRasterClip::op() for a rounded rect, which Skia antialiases as a path, in the pixels of the layer. Where no
    /// corner can reach the pixels of the clip, the path clips as its rect.
    fn clip_rounded_rect(
        &self,
        coverage: Coverage,
        device: &FloatMatrix4x4,
        rect: [f32; 4],
        clip: &ReplayClip,
    ) -> Coverage {
        let rect = sorted(rect);
        if !self.antialiases || !is_finite(&rect) || !(rect[0] < rect[2] && rect[1] < rect[3]) {
            return Coverage::Unknown;
        }
        if !is_scale_translate(device) {
            return Coverage::Unknown;
        }
        let Some(edges) = coverage.bounds() else {
            return Coverage::Unknown;
        };
        let partial = match coverage {
            Coverage::Antialiased { partial, .. } => partial,
            _ => Sides::default(),
        };
        let mapped = map_rect_scale_translate(device, rect);
        if !is_finite(&mapped) {
            return Coverage::Unknown;
        }
        if edges.intersected(round_out(mapped)).is_empty() {
            return match clip.mode {
                ClipMode::Intersect => Coverage::Rect(Edges::EMPTY),
                ClipMode::Difference => antialiased(edges, partial),
            };
        }
        if clip.mode == ClipMode::Difference {
            return Coverage::Unknown;
        }
        // The radii that Skia draws are at most those given, and at most the sides of the rect.
        let (width, height) = (rect[2] - rect[0], rect[3] - rect[1]);
        let radii = clip.corner_radii;
        let corners = [
            (radii.top_left, rect[0], rect[1], 1.0, 1.0),
            (radii.top_right, rect[2], rect[1], -1.0, 1.0),
            (radii.bottom_right, rect[2], rect[3], -1.0, -1.0),
            (radii.bottom_left, rect[0], rect[3], 1.0, -1.0),
        ];
        for (radius, x, y, towards_x, towards_y) in corners {
            if radius.horizontal_radius <= 0 || radius.vertical_radius <= 0 {
                continue;
            }
            let inner_x = x + towards_x * (radius.horizontal_radius as f32).min(width);
            let inner_y = y + towards_y * (radius.vertical_radius as f32).min(height);
            let corner = sorted([x, y, inner_x, inner_y]);
            let reach = round_out(map_rect_scale_translate(device, corner));
            let reach = Edges {
                left: reach.left.saturating_sub(1),
                top: reach.top.saturating_sub(1),
                right: reach.right.saturating_add(1),
                bottom: reach.bottom.saturating_add(1),
            };
            if !edges.intersected(reach).is_empty() {
                return Coverage::Unknown;
            }
        }
        intersect_antialiased(edges, partial, mapped).unwrap_or(Coverage::Unknown)
    }

    /// The bounds that the answers take: those of the coverage where Skia's are known, else the bounds of the level.
    /// None where neither is known.
    fn answer_bounds(&self) -> Option<Edges> {
        self.coverage().bounds().or(self.top().bounds)
    }

    /// Whether the answers come from the bounds of the level, which can be larger than Skia's by a pixel.
    pub fn answers_from_shape_bounds(&self) -> bool {
        self.coverage() == Coverage::Unknown && self.top().bounds.is_some()
    }

    /// The bounds of the clip, as `device_clip_bounds` answers them. None where they are not known.
    pub fn device_clip_bounds(&self) -> Option<IntRect> {
        self.answer_bounds().map(Edges::to_int_rect)
    }

    /// Whether Skia's quickReject() rejects the rect, with the bounds of the answers. None where they are not known.
    pub fn would_be_fully_clipped(&self, rect: IntRect) -> Option<bool> {
        let bounds = self.answer_bounds()?;
        let source = make_xywh(rect.x as f32, rect.y as f32, rect.width as f32, rect.height as f32);
        let mapped = map_rect_4x4(&self.matrix(), source);
        if !is_finite(&mapped) {
            return Some(true);
        }
        let reject_bounds = if bounds.is_empty() {
            [0.0; 4]
        } else {
            [
                bounds.left as f32 - 1.0,
                bounds.top as f32 - 1.0,
                bounds.right as f32 + 1.0,
                bounds.bottom as f32 + 1.0,
            ]
        };
        // SkRect::Intersects(), with std::max() and std::min().
        let max = |a: f32, b: f32| if a < b { b } else { a };
        let min = |a: f32, b: f32| if b < a { b } else { a };
        let left = max(mapped[0], reject_bounds[0]);
        let top = max(mapped[1], reject_bounds[1]);
        let right = min(mapped[2], reject_bounds[2]);
        let bottom = min(mapped[3], reject_bounds[3]);
        Some(!(left < right && top < bottom))
    }

    /// The matrix and the clip as the host reads them from a Skia canvas, with the bounds of the answers. None where they
    /// are not known.
    pub fn draw_state(&self, draws_lcd_text: bool) -> Option<FfiCanvasState> {
        let coverage = self.coverage();
        let bounds = self.answer_bounds()?;
        let matrix = self.matrix();
        let m = &matrix.elements;
        Some(FfiCanvasState {
            is_scale_translate: is_scale_translate(&matrix),
            scale_x: m[0][0],
            scale_y: m[1][1],
            translate_x: m[0][3],
            translate_y: m[1][3],
            clip_is_rect: matches!(coverage, Coverage::Rect(_)),
            device_clip: bounds.to_int_rect(),
            draws_lcd_text,
        })
    }

    /// What Skia does with a layer that only has an opacity, see SkCanvas::saveLayer(). Under a clip that is not one rect,
    /// the bounds of the clip take the place of the rect, which Skia's are where it knows them. Else they can be larger
    /// by a pixel, as in `Level::bounds()`.
    pub fn layer_bounds(&self, layer: &ReplayLayer) -> LayerBounds {
        self.layer_bounds_reading(layer, Some)
    }

    /// As `layer_bounds()`, for a layer with a filter: its clip holds the pixels that the filter reads to give its
    /// result within the clip around it, which `reads` answers in pixels of the target, or None where the filter reads
    /// none.
    pub fn layer_bounds_reading(&self, layer: &ReplayLayer, reads: impl FnOnce(Edges) -> Option<Edges>) -> LayerBounds {
        let Some(clip) = self.answer_bounds() else {
            return LayerBounds::Unknown;
        };
        // The paint has nothing to draw where its alpha rounds to 0.
        if layer.opacity < 1.0 && round_to_int(layer.opacity.clamp(0.0, 1.0) * 255.0) == 0 {
            return LayerBounds::Known(Edges::EMPTY);
        }
        if clip.is_empty() {
            return LayerBounds::Known(Edges::EMPTY);
        }
        let device = self.device_matrix();
        if !device.elements.iter().flatten().all(|value| value.is_finite()) || !is_invertible(&device) {
            return LayerBounds::Known(Edges::EMPTY);
        }
        let Some(clip) = reads(clip).filter(|read| !read.is_empty()) else {
            return LayerBounds::Known(Edges::EMPTY);
        };
        let (origin_x, origin_y) = self.top().origin;
        let mut bounds = clip.translated(origin_x.wrapping_neg(), origin_y.wrapping_neg());
        // NB: Skia takes the content bounds of a layer as no bounds where a runtime blender blends it, as for the
        //     plus-lighter and plus-darker operators.
        if layer.content_bounds.has_value && !has_runtime_blender(layer.blend_mode) {
            let Some(known) = self.content_bounds_in_layer_pixels(layer) else {
                return LayerBounds::Unknown;
            };
            bounds = bounds.intersected(known);
            if bounds.is_empty() {
                return LayerBounds::Known(Edges::EMPTY);
            }
        }
        LayerBounds::Known(bounds.translated(origin_x, origin_y))
    }

    /// The content bounds of a layer pushed now, mapped and rounded out as Skia rounds the bounds of a layer, in pixels
    /// of the target. None where they are not known, as under perspective. Every pixel that the layer draws inside lies
    /// within them.
    pub fn layer_content_bounds(&self, layer: &ReplayLayer) -> Option<Edges> {
        if !layer.content_bounds.has_value {
            return None;
        }
        let (origin_x, origin_y) = self.top().origin;
        self.content_bounds_in_layer_pixels(layer)
            .map(|bounds| bounds.translated(origin_x, origin_y))
    }

    /// The content bounds of the layer, in pixels of the innermost layer.
    fn content_bounds_in_layer_pixels(&self, layer: &ReplayLayer) -> Option<Edges> {
        let device = self.device_matrix();
        let content = layer.content_bounds.value;
        let content = make_xywh(content.x, content.y, content.width, content.height);
        let mapped = if !(content[0] < content[2] && content[1] < content[3]) {
            [0.0; 4]
        } else if is_scale_translate(&device) {
            map_rect_scale_translate(&device, content)
        } else if MatrixClass::of(&device) == MatrixClass::Affine {
            map_rect_4x4(&device, content)
        } else {
            // Under perspective, Skia's bounds were measured a pixel narrower than the rect mapped and rounded out.
            return None;
        };
        // Skia rounds out with a tolerance of 1/1000 of a pixel.
        const TOLERANCE: f32 = 1e-3;
        Some(Edges {
            left: floor_to_int(mapped[0] + TOLERANCE),
            top: floor_to_int(mapped[1] + TOLERANCE),
            right: ceil_to_int(mapped[2] - TOLERANCE),
            bottom: ceil_to_int(mapped[3] - TOLERANCE),
        })
    }
}

/// Copies a path that the replay lends.
///
/// # Safety
///
/// The data must point to as many verbs, points and weights as it says.
unsafe fn copy_path(path: &PathGeometryData, identity: u64, winding_rule: WindingRule) -> ClipPath {
    // SAFETY: Guaranteed by the caller.
    unsafe {
        ClipPath::Geometry {
            verbs: ak::slice_from_raw_parts(path.verbs, path.verb_count).to_vec(),
            points: ak::slice_from_raw_parts(path.points, path.point_count).to_vec(),
            conic_weights: ak::slice_from_raw_parts(path.conic_weights, path.conic_weight_count).to_vec(),
            fill_rule: path.fill_rule,
            identity,
            winding_rule,
        }
    }
}

/// Whether the player gives Skia a blender of its own for the operator, see to_skia_blender().
fn has_runtime_blender(operator: CompositingAndBlendingOperator) -> bool {
    matches!(
        operator,
        CompositingAndBlendingOperator::PlusLighter | CompositingAndBlendingOperator::PlusDarker
    )
}

/// The clip that Skia keeps as coverage values, in the pixels of the layer. It is one rect only where every pixel is
/// covered fully and it starts at the top row, see SkAAClip::isRect().
fn antialiased(edges: Edges, partial: Sides) -> Coverage {
    if edges.is_empty() {
        Coverage::Rect(Edges::EMPTY)
    } else if !partial.any() && edges.top == 0 {
        Coverage::Rect(edges)
    } else {
        Coverage::Antialiased { edges, partial }
    }
}

/// The clip after Skia antialiases a rect on it, where that can be told without rasterizing, see SkAAClip::op() for a
/// rect. `rect` is mapped to the pixels of the layer. Skia turns a clip of whole pixels into coverage values first.
fn clip_antialiased(edges: Edges, partial: Sides, rect: [f32; 4], mode: ClipMode) -> Option<Coverage> {
    if !is_finite(&rect) {
        return None;
    }
    let coverage = antialiased(edges, partial);
    if edges.intersected(round_out(rect)).is_empty() {
        return Some(match mode {
            ClipMode::Intersect => Coverage::Rect(Edges::EMPTY),
            ClipMode::Difference => coverage,
        });
    }
    let contains = rect[0] < rect[2]
        && rect[1] < rect[3]
        && rect[0] <= edges.left as f32
        && rect[1] <= edges.top as f32
        && rect[2] >= edges.right as f32
        && rect[3] >= edges.bottom as f32;
    if contains {
        return Some(match mode {
            ClipMode::Intersect => coverage,
            ClipMode::Difference => Coverage::Rect(Edges::EMPTY),
        });
    }
    match mode {
        ClipMode::Intersect => intersect_antialiased(edges, partial, rect),
        ClipMode::Difference => None,
    }
}

/// The clip of `edges`, partly covered along `partial`, intersected with the coverage of a rect that Skia antialiases,
/// in the pixels of the layer.
/// The pixels that an edge of the rect crosses are covered by the part of them that the rect covers. None where Skia
/// could cover such a pixel fully or not at all, as for an edge very close to a whole pixel, or where two partial edges
/// meet in one column or row.
fn intersect_antialiased(edges: Edges, partial: Sides, rect: [f32; 4]) -> Option<Coverage> {
    let pixels = round_out(rect);
    let result = edges.intersected(pixels);
    if result.is_empty() {
        return Some(Coverage::Rect(Edges::EMPTY));
    }
    // The part of the pixel that an edge covers is clearly between none and all of it.
    let fraction = |edge: f32| edge - edge.floor();
    let clearly_partial = |fraction: f32| (3.0 / 16.0..=13.0 / 16.0).contains(&fraction);
    let side = |was_partial: bool, was_at_edge: bool, fraction: f32, rect_at_edge: bool| -> Option<bool> {
        let from_before = was_partial && was_at_edge;
        let from_rect = fraction != 0.0 && rect_at_edge;
        if from_rect && (!clearly_partial(fraction) || from_before) {
            return None;
        }
        Some(from_before || from_rect)
    };
    let sides = Sides {
        left: side(
            partial.left,
            result.left == edges.left,
            fraction(rect[0]),
            result.left == pixels.left,
        )?,
        top: side(
            partial.top,
            result.top == edges.top,
            fraction(rect[1]),
            result.top == pixels.top,
        )?,
        right: side(
            partial.right,
            result.right == edges.right,
            fraction(rect[2]),
            result.right == pixels.right,
        )?,
        bottom: side(
            partial.bottom,
            result.bottom == edges.bottom,
            fraction(rect[3]),
            result.bottom == pixels.bottom,
        )?,
    };
    if (sides.left && sides.right && result.width() < 2) || (sides.top && sides.bottom && result.height() < 2) {
        return None;
    }
    Some(antialiased(result, sides))
}

/// A rect of whole pixels without another, see SkRegion::op(). Unknown where the rest is not one rect.
fn subtract_whole_pixels(edges: Edges, subtracted: Edges) -> Coverage {
    if edges.is_empty() {
        return Coverage::Rect(Edges::EMPTY);
    }
    if subtracted.is_empty() || edges.intersected(subtracted).is_empty() {
        return Coverage::Rect(edges);
    }
    if subtracted.contains(edges) {
        return Coverage::Rect(Edges::EMPTY);
    }
    let spans_height = subtracted.top <= edges.top && subtracted.bottom >= edges.bottom;
    let spans_width = subtracted.left <= edges.left && subtracted.right >= edges.right;
    let rest = if spans_height && subtracted.left <= edges.left {
        Edges {
            left: subtracted.right,
            ..edges
        }
    } else if spans_height && subtracted.right >= edges.right {
        Edges {
            right: subtracted.left,
            ..edges
        }
    } else if spans_width && subtracted.top <= edges.top {
        Edges {
            top: subtracted.bottom,
            ..edges
        }
    } else if spans_width && subtracted.bottom >= edges.bottom {
        Edges {
            bottom: subtracted.top,
            ..edges
        }
    } else {
        return Coverage::Unknown;
    };
    Coverage::rect(rest)
}

// Skia's arithmetic. A FloatMatrix4x4 holds rows, and Skia's 4x4 matrix holds columns, so element (row, column) here
// is fMat[column * 4 + row] there.

/// `a * b`, see SkM44::setConcat().
fn concat(a: &FloatMatrix4x4, b: &FloatMatrix4x4) -> FloatMatrix4x4 {
    let (a, b) = (&a.elements, &b.elements);
    let mut result = [[0.0; 4]; 4];
    for (row, result_row) in result.iter_mut().enumerate() {
        for (column, value) in result_row.iter_mut().enumerate() {
            *value = a[row][0] * b[0][column]
                + (a[row][1] * b[1][column] + (a[row][2] * b[2][column] + a[row][3] * b[3][column]));
        }
    }
    FloatMatrix4x4 { elements: result }
}

/// See SkM44::preTranslate().
fn pre_translate(matrix: &mut FloatMatrix4x4, x: f32, y: f32) {
    for row in &mut matrix.elements {
        row[3] = row[0] * x + (row[1] * y + (row[2] * 0.0 + row[3]));
    }
}

/// See SkM44::preScale().
fn pre_scale(matrix: &mut FloatMatrix4x4, x: f32, y: f32) {
    for row in &mut matrix.elements {
        row[0] *= x;
        row[1] *= y;
    }
}

/// See SkM44::normalizePerspective().
pub fn normalized_perspective(matrix: &FloatMatrix4x4) -> FloatMatrix4x4 {
    let mut result = *matrix;
    let m = &mut result.elements;
    let w = m[3][3];
    if w != 1.0 && w != 0.0 && m[3][0] == 0.0 && m[3][1] == 0.0 && m[3][2] == 0.0 {
        // NB: Skia's vectors of floats take the double as a float.
        let inverse = (1.0 / f64::from(w)) as f32;
        m.iter_mut().flatten().for_each(|value| *value *= inverse);
        m[3][3] = 1.0;
    }
    result
}

/// What a matrix does to points with z = 0, which the counters of the painter tell apart.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MatrixClass {
    ScaleTranslate,
    /// Rotation, skew and the rest of 2D maps.
    Affine,
    Perspective,
}

impl MatrixClass {
    pub const ALL: [Self; 3] = [Self::ScaleTranslate, Self::Affine, Self::Perspective];

    pub fn of(matrix: &FloatMatrix4x4) -> Self {
        let device = normalized_perspective(matrix);
        let m = &device.elements;
        if is_scale_translate(&device) {
            Self::ScaleTranslate
        } else if m[3][0] == 0.0 && m[3][1] == 0.0 && m[3][3] == 1.0 {
            Self::Affine
        } else {
            Self::Perspective
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::ScaleTranslate => "scale_translate",
            Self::Affine => "affine",
            Self::Perspective => "perspective",
        }
    }
}

/// Whether the 3x3 matrix that Skia makes of the 4x4 one only scales and translates, see SkMatrix::getType().
pub fn is_scale_translate(matrix: &FloatMatrix4x4) -> bool {
    let m = &matrix.elements;
    m[3][0] == 0.0 && m[3][1] == 0.0 && m[3][3] == 1.0 && m[0][1] == 0.0 && m[1][0] == 0.0
}

/// Whether Skia can invert the 4x4 matrix, see SkInvert4x4Matrix(), which reads Skia's columns as rows.
fn is_invertible(matrix: &FloatMatrix4x4) -> bool {
    let a = |i: usize, j: usize| f64::from(matrix.elements[j][i]);
    let (a00, a01, a02, a03) = (a(0, 0), a(0, 1), a(0, 2), a(0, 3));
    let (a10, a11, a12, a13) = (a(1, 0), a(1, 1), a(1, 2), a(1, 3));
    let (a20, a21, a22, a23) = (a(2, 0), a(2, 1), a(2, 2), a(2, 3));
    let (a30, a31, a32, a33) = (a(3, 0), a(3, 1), a(3, 2), a(3, 3));
    let b00 = a00 * a11 - a01 * a10;
    let b01 = a00 * a12 - a02 * a10;
    let b02 = a00 * a13 - a03 * a10;
    let b03 = a01 * a12 - a02 * a11;
    let b04 = a01 * a13 - a03 * a11;
    let b05 = a02 * a13 - a03 * a12;
    let b06 = a20 * a31 - a21 * a30;
    let b07 = a20 * a32 - a22 * a30;
    let b08 = a20 * a33 - a23 * a30;
    let b09 = a21 * a32 - a22 * a31;
    let b10 = a21 * a33 - a23 * a31;
    let b11 = a22 * a33 - a23 * a32;
    let determinant = b00 * b11 - b01 * b10 + b02 * b09 + b03 * b08 - b04 * b07 + b05 * b06;
    let inverse = 1.0 / determinant;
    let [b00, b01, b02, b03, b04, b05, b06, b07, b08, b09, b10, b11] =
        [b00, b01, b02, b03, b04, b05, b06, b07, b08, b09, b10, b11].map(|b| b * inverse);
    let inverted = [
        a11 * b11 - a12 * b10 + a13 * b09,
        a02 * b10 - a01 * b11 - a03 * b09,
        a31 * b05 - a32 * b04 + a33 * b03,
        a22 * b04 - a21 * b05 - a23 * b03,
        a12 * b08 - a10 * b11 - a13 * b07,
        a00 * b11 - a02 * b08 + a03 * b07,
        a32 * b02 - a30 * b05 - a33 * b01,
        a20 * b05 - a22 * b02 + a23 * b01,
        a10 * b10 - a11 * b08 + a13 * b06,
        a01 * b08 - a00 * b10 - a03 * b06,
        a30 * b04 - a31 * b02 + a33 * b00,
        a21 * b02 - a20 * b04 - a23 * b00,
        a11 * b07 - a10 * b09 - a12 * b06,
        a00 * b09 - a01 * b07 + a02 * b06,
        a31 * b01 - a30 * b03 - a32 * b00,
        a20 * b03 - a21 * b01 + a22 * b00,
    ];
    determinant as f32 != 0.0 && inverted.iter().all(|value| (*value as f32).is_finite())
}

/// SkRect::MakeXYWH().
pub fn make_xywh(x: f32, y: f32, width: f32, height: f32) -> [f32; 4] {
    [x, y, x + width, y + height]
}

pub fn sorted(rect: [f32; 4]) -> [f32; 4] {
    [
        rect[0].min(rect[2]),
        rect[1].min(rect[3]),
        rect[0].max(rect[2]),
        rect[1].max(rect[3]),
    ]
}

pub fn is_finite(rect: &[f32; 4]) -> bool {
    rect.iter().all(|value| value.is_finite())
}

/// See SkMatrix::mapRect() for a matrix that only scales and translates.
pub fn map_rect_scale_translate(matrix: &FloatMatrix4x4, rect: [f32; 4]) -> [f32; 4] {
    let m = &matrix.elements;
    let (scale_x, scale_y, translate_x, translate_y) = (m[0][0], m[1][1], m[0][3], m[1][3]);
    let (left, top) = (rect[0] * scale_x + translate_x, rect[1] * scale_y + translate_y);
    let (right, bottom) = (rect[2] * scale_x + translate_x, rect[3] * scale_y + translate_y);
    // sort_as_rect(), with Skia's min() and max() of vectors.
    [
        if left < right { left } else { right },
        if top < bottom { top } else { bottom },
        if left < right { right } else { left },
        if top < bottom { bottom } else { top },
    ]
}

/// See SkMatrixPriv::MapRect() for a 4x4 matrix, which clips to w > 0 under perspective.
pub fn map_rect_4x4(matrix: &FloatMatrix4x4, rect: [f32; 4]) -> [f32; 4] {
    let m = &matrix.elements;
    let has_perspective = m[3][0] != 0.0 || m[3][1] != 0.0 || m[3][2] != 0.0 || m[3][3] != 1.0;
    // Skia's min() of vectors, lane by lane.
    let min = |a: [f32; 4], b: [f32; 4]| -> [f32; 4] { std::array::from_fn(|i| if b[i] < a[i] { b[i] } else { a[i] }) };
    const FLIP: [f32; 4] = [1.0, 1.0, -1.0, -1.0];
    let [left, top, right, bottom] = rect;
    if !has_perspective {
        // map_rect_affine()
        let c0: [f32; 4] = std::array::from_fn(|i| [m[0][0], m[1][0]][i % 2] * FLIP[i]);
        let c1: [f32; 4] = std::array::from_fn(|i| [m[0][1], m[1][1]][i % 2] * FLIP[i]);
        let c3: [f32; 4] = std::array::from_fn(|i| [m[0][3], m[1][3]][i % 2]);
        let corner = |x: f32, y: f32| -> [f32; 4] { std::array::from_fn(|i| c0[i] * x + c1[i] * y) };
        let lowest = min(
            min(corner(left, top), corner(right, top)),
            min(corner(left, bottom), corner(right, bottom)),
        );
        return std::array::from_fn(|i| c3[i] + FLIP[i] * lowest[i]);
    }
    // map_rect_perspective()
    let column = |c: usize| -> [f32; 4] { std::array::from_fn(|i| m[i][c]) };
    let (c0, c1, c3) = (column(0), column(1), column(3));
    let corner = |x: f32, y: f32| -> [f32; 4] { std::array::from_fn(|i| c0[i] * x + c1[i] * y + c3[i]) };
    let (top_left, top_right) = (corner(left, top), corner(right, top));
    let (bottom_left, bottom_right) = (corner(left, bottom), corner(right, bottom));
    const W0_PLANE_DISTANCE: f32 = 1.0 / (1 << 14) as f32;
    let project = |p0: [f32; 4], p1: [f32; 4], p2: [f32; 4]| -> [f32; 4] {
        let w0 = p0[3];
        if w0 >= W0_PLANE_DISTANCE {
            return std::array::from_fn(|i| FLIP[i] * p0[i % 2] / w0);
        }
        let clip = |p: [f32; 4]| -> [f32; 4] {
            let w = p[3];
            if w >= W0_PLANE_DISTANCE {
                let t = (W0_PLANE_DISTANCE - w0) / (w - w0);
                let point: [f32; 2] = std::array::from_fn(|i| (t * p[i] + (1.0 - t) * p0[i]) / W0_PLANE_DISTANCE);
                std::array::from_fn(|i| FLIP[i] * point[i % 2])
            } else {
                [f32::INFINITY; 4]
            }
        };
        min(clip(p1), clip(p2))
    };
    let lowest = min(
        min(
            project(top_left, top_right, bottom_left),
            project(top_right, bottom_right, top_left),
        ),
        min(
            project(bottom_right, bottom_left, top_right),
            project(bottom_left, top_left, bottom_right),
        ),
    );
    std::array::from_fn(|i| FLIP[i] * lowest[i])
}

/// Skia's nearly_integral(): within 1/8 of a pixel of a whole pixel, which its antialiasing does not tell apart.
pub fn is_nearly_whole(value: f32) -> bool {
    let value = value + 0.125;
    value - value.floor() < 0.25
}

/// sk_float_saturate2int().
fn saturate_to_int(value: f32) -> i32 {
    const LARGEST: f32 = 2_147_483_520.0;
    let value = if value < LARGEST { value } else { LARGEST };
    let value = if value > -LARGEST { value } else { -LARGEST };
    value as i32
}

/// sk_float_round2int(), which rounds halves up in doubles.
pub fn round_to_int(value: f32) -> i32 {
    saturate_to_int((f64::from(value) + 0.5).floor() as f32)
}

fn floor_to_int(value: f32) -> i32 {
    saturate_to_int(value.floor())
}

fn ceil_to_int(value: f32) -> i32 {
    saturate_to_int(value.ceil())
}

/// SkRect::roundOut().
pub fn round_out(rect: [f32; 4]) -> Edges {
    Edges {
        left: floor_to_int(rect[0]),
        top: floor_to_int(rect[1]),
        right: ceil_to_int(rect[2]),
        bottom: ceil_to_int(rect[3]),
    }
}
