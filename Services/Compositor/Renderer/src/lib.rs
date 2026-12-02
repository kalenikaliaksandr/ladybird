/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The GPU renderer of the Compositor.

mod atlas;
mod color_space;
mod coverage;
pub mod device;
mod draw;
mod flatten;
mod gradient;
mod image;
mod instance;
mod mipmap;
mod path;
mod renderer;

pub use atlas::{Atlas, AtlasFormat, AtlasLocation, AtlasRegion, PageUsage};
pub use coverage::{Coverage, CoverageQuad};
pub use draw::{
    AlphaType, BlendMode, Color, CornerRadii, CornerRadius, Draw, Filter, IntRect, Paint, Rect, RoundedRect,
    SourceConstraint, Tiling, Transform,
};
pub use gradient::{
    ColorStop, Gradient, GradientDescription, GradientShape, HueInterpolation, Interpolation, InterpolationColorSpace,
    Spread,
};
pub use path::{
    AffineTransform, DEFAULT_MAX_LINES, DEFAULT_TOLERANCE, FillRefusal, FillRule, MAX_CLIP_SIZE,
    MAX_LINES_LEFT_OF_CLIP_PER_ROW, PathElement, PathRasterizer, Point,
};
pub use renderer::{ImageError, ReadbackError, RenderStats, Renderer, TEXTURE_FORMAT, Texture};
pub use wgpu;
