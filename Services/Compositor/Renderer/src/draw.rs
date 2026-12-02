/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The draws that the renderer takes, and the plain types they use.
//!
//! All coordinates are in pixels with the origin at the top-left corner. Pixel centers are at half-integers.

use crate::atlas::{Atlas, AtlasLocation};
use crate::coverage::Coverage;
use crate::gradient::Gradient;
use crate::renderer::Texture;

/// An 8-bit color that is not premultiplied.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Color {
    pub red: u8,
    pub green: u8,
    pub blue: u8,
    pub alpha: u8,
}

impl Color {
    pub const fn new(red: u8, green: u8, blue: u8, alpha: u8) -> Self {
        Self {
            red,
            green,
            blue,
            alpha,
        }
    }

    /// Makes a color from a 0xAARRGGBB value, the layout of the Gfx color.
    pub const fn from_argb(argb: u32) -> Self {
        Self::new((argb >> 16) as u8, (argb >> 8) as u8, argb as u8, (argb >> 24) as u8)
    }

    /// Returns the color as premultiplied RGBA in the range 0 to 1. Each channel is rounded to 8 bits first, as Skia
    /// rounds it, so that a draw blends what Skia blends.
    pub(crate) fn premultiplied(self) -> [f32; 4] {
        let premultiply = |channel: u8| (u32::from(channel) * u32::from(self.alpha) + 127) / 255;
        [
            premultiply(self.red) as f32 / 255.0,
            premultiply(self.green) as f32 / 255.0,
            premultiply(self.blue) as f32 / 255.0,
            f32::from(self.alpha) / 255.0,
        ]
    }
}

/// What a fill draws its pixels with.
#[derive(Clone, Copy, Debug)]
pub enum Paint<'a> {
    Color(Color),
    Gradient(&'a Gradient),
}

impl From<Color> for Paint<'_> {
    fn from(color: Color) -> Self {
        Self::Color(color)
    }
}

/// A rect whose width or height is not positive is empty. Draws with an empty rect draw nothing.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl Rect {
    pub const fn new(x: f32, y: f32, width: f32, height: f32) -> Self {
        Self { x, y, width, height }
    }

    /// Returns true if the rect has no area or holds a value that is not finite.
    pub(crate) fn is_empty_or_invalid(self) -> bool {
        let finite = [self.x, self.y, self.width, self.height]
            .iter()
            .all(|value| value.is_finite());
        !(finite && self.width > 0.0 && self.height > 0.0)
    }

    /// Returns (left, top, right, bottom).
    pub(crate) fn edges(self) -> [f32; 4] {
        [self.x, self.y, self.x + self.width, self.y + self.height]
    }
}

/// A rect of whole pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IntRect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl IntRect {
    pub const fn new(x: i32, y: i32, width: i32, height: i32) -> Self {
        Self { x, y, width, height }
    }
}

/// A 4x4 matrix that maps a column vector (x, y, z, w). The elements are stored row by row, so the translation is
/// in `elements[0][3]` and `elements[1][3]`. This is the layout of the Gfx 4x4 matrix.
///
/// The renderer maps the point (x, y, 0, 1) and divides by w. The z output is not used.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Transform {
    pub elements: [[f32; 4]; 4],
}

impl Transform {
    pub const IDENTITY: Self = Self {
        elements: [
            [1.0, 0.0, 0.0, 0.0],
            [0.0, 1.0, 0.0, 0.0],
            [0.0, 0.0, 1.0, 0.0],
            [0.0, 0.0, 0.0, 1.0],
        ],
    };

    pub const fn translation(x: f32, y: f32) -> Self {
        let mut transform = Self::IDENTITY;
        transform.elements[0][3] = x;
        transform.elements[1][3] = y;
        transform
    }
}

impl Default for Transform {
    fn default() -> Self {
        Self::IDENTITY
    }
}

/// The radii of one corner of a rounded rect. If one radius is zero or less, the corner is square.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CornerRadius {
    pub horizontal: f32,
    pub vertical: f32,
}

impl CornerRadius {
    pub const fn new(horizontal: f32, vertical: f32) -> Self {
        Self { horizontal, vertical }
    }
}

/// The corner radii of a rounded rect.
///
/// If the radii on one side add up to more than the length of that side, the renderer scales all radii down by the
/// same factor until no side overflows. This is the rule of CSS border-radius.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CornerRadii {
    pub top_left: CornerRadius,
    pub top_right: CornerRadius,
    pub bottom_right: CornerRadius,
    pub bottom_left: CornerRadius,
}

impl CornerRadii {
    pub const fn uniform(radius: f32) -> Self {
        let corner = CornerRadius::new(radius, radius);
        Self {
            top_left: corner,
            top_right: corner,
            bottom_right: corner,
            bottom_left: corner,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BlendMode {
    /// out = source + destination * (1 - source alpha), on premultiplied values.
    #[default]
    SourceOver,
    /// out = source. With antialiasing, the edge pixels are out = source * coverage + destination * (1 - coverage).
    Source,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Filter {
    #[default]
    Nearest,
    Bilinear,
}

/// One step of a draw list. The renderer runs the steps in order, so later draws paint over earlier ones.
#[derive(Clone, Copy, Debug)]
pub enum Draw<'a> {
    /// Sets every pixel inside the current scissor rect to the color.
    Clear(Color),
    /// Limits the following draws to a rect of target pixels. `None` removes the limit.
    SetScissor(Option<IntRect>),
    FillRect {
        rect: Rect,
        transform: Transform,
        paint: Paint<'a>,
        blend_mode: BlendMode,
        /// With antialiasing, an edge pixel gets the part of its area that is inside the rect. Without it, a pixel
        /// is filled if its center is inside the rect.
        antialias: bool,
    },
    /// Always antialiased.
    FillRoundedRect {
        rect: Rect,
        radii: CornerRadii,
        transform: Transform,
        paint: Paint<'a>,
        blend_mode: BlendMode,
    },
    /// Draws the texels of `source` into `destination`. A pixel is drawn if its center is inside the destination;
    /// the edges are not antialiased. Sampling never reads texels outside `source`.
    ///
    /// The texture must not be the target of the same draw list.
    DrawTexture {
        texture: &'a Texture,
        /// In texels.
        source: Rect,
        destination: Rect,
        transform: Transform,
        filter: Filter,
        /// Below 1, the opacity is rounded to 8 bits, and the texels are scaled and blended with it as Skia's CPU
        /// blitter does for a layer with an opacity. The result is then within one level of Skia's.
        opacity: f32,
        blend_mode: BlendMode,
    },
    /// Draws the coverage of a path with the paint, with source-over blending. The pixels of the coverage are at their
    /// place in its clip rect, in target pixels. `opacity` multiplies the paint.
    FillCoverage {
        coverage: &'a Coverage,
        paint: Paint<'a>,
        opacity: f32,
    },
    /// Draws a region of a mask atlas at a whole-pixel position, with source-over blending: target pixel (x + i,
    /// y + j) gets the color times texel (i, j) of the region. `opacity` multiplies the color. Nothing is drawn if
    /// the atlas is not a mask atlas or the location is not inside one of its pages.
    DrawMask {
        atlas: &'a Atlas,
        location: AtlasLocation,
        x: i32,
        y: i32,
        color: Color,
        opacity: f32,
    },
    /// Draws a region of a mask atlas into `destination` under a transform, with source-over blending, as
    /// `DrawTexture` draws a texture. The color times the filtered texel is drawn. `opacity` multiplies the color.
    DrawMaskTransformed {
        atlas: &'a Atlas,
        location: AtlasLocation,
        destination: Rect,
        transform: Transform,
        filter: Filter,
        color: Color,
        opacity: f32,
    },
}
