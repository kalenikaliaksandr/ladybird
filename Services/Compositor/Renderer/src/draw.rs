/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The draws that the renderer takes, and the plain types they use.
//!
//! All coordinates are in pixels with the origin at the top-left corner. Pixel centers are at half-integers.

use crate::atlas::{Atlas, AtlasLocation};
use crate::clip::Clip;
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
    /// Bilinear in the two mip levels nearest to the scale of the draw, mixed linearly, as Skia chooses and makes them.
    /// Only `DrawImage` with `SourceConstraint::Fast` and `DrawImageRepeated` of a whole texture read mip levels, and
    /// not under a transform with perspective. `DrawImage` with `SourceConstraint::Strict` filters as `Bilinear`, as
    /// Skia does. `DrawTexture` and `DrawMaskTransformed` filter as `Bilinear`.
    BilinearMipmap,
}

/// What the color channels of the texels of a texture hold.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AlphaType {
    /// Color times alpha. Render targets and atlas pages always hold this.
    #[default]
    Premultiplied,
    /// Color and alpha apart. Image draws filter the texels and mix the mip levels as they are, and multiply color by
    /// alpha after that, as Skia does.
    Unpremultiplied,
    /// Every texel is opaque. Image draws take the alpha channel as 1, whatever it holds.
    Opaque,
}

/// Which texels an image draw may read, as the source rect constraint of Skia.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SourceConstraint {
    /// Only the texels that the source rect touches. Past the edge of those texels, filters repeat the edge texels.
    #[default]
    Strict,
    /// Any texel of the texture. Filters at the edge of the source rect read the texels next to it.
    Fast,
}

/// A rect with rounded corners, which limits a draw. The radii follow the rules of `CornerRadii`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct RoundedRect {
    pub rect: Rect,
    pub radii: CornerRadii,
}

/// How copies of an image repeat over an area.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Tiling {
    /// Where one copy of the source lands, in local space.
    pub tile: Rect,
    /// The distance from one copy to the next, in local space. A step larger than the tile leaves a transparent gap
    /// between the copies. A step smaller than the tile counts as the size of the tile.
    pub step_x: f32,
    pub step_y: f32,
    /// Without a repeat on an axis, only the copies at the tile are drawn on that axis, and the rest is transparent.
    pub repeat_x: bool,
    pub repeat_y: bool,
}

/// What a masked texture draw multiplies the texels of its texture by.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MaskKind {
    /// The alpha of the texel of the mask.
    #[default]
    Alpha,
    /// The luminance of the premultiplied texel of the mask: 0.2126 red + 0.7152 green + 0.0722 blue.
    Luminance,
}

/// A region of a mask atlas at a whole-pixel position in the target, as `Draw::DrawMask` places it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MaskPlacement {
    pub location: AtlasLocation,
    pub x: i32,
    pub y: i32,
}

/// The shape whose coverage a shadow blurs.
#[derive(Clone, Copy, Debug)]
pub enum ShadowShape<'a> {
    /// A rounded rect in local space, antialiased.
    RoundedRect(RoundedRect),
    /// What lies inside `outer` and outside `inner`, both in local space, as an inner box shadow blurs it. The
    /// coverage of a pixel is that of `outer` minus that of `inner`, which is exact where `inner` lies inside `outer`.
    Ring { outer: RoundedRect, inner: RoundedRect },
    /// The coverage of a path, at its place in target pixels. The transform does not apply to it.
    Coverage(&'a Coverage),
    /// Regions of a mask atlas, such as glyphs, at whole target pixels, blurred as one mask. The transform does not
    /// apply to them. Nothing is drawn if the atlas is not a mask atlas, and a region outside its pages is left out.
    Masks {
        atlas: &'a Atlas,
        masks: &'a [MaskPlacement],
    },
}

/// Where a shadow is drawn, besides the scissor rect.
#[derive(Clone, Copy, Debug, Default)]
pub enum ShadowClip<'a> {
    #[default]
    None,
    /// Only inside the rounded rect, which is in local space: each pixel is drawn times its coverage.
    InsideRoundedRect(RoundedRect),
    /// Only outside the rounded rect: each pixel is drawn times 1 minus its coverage.
    OutsideRoundedRect(RoundedRect),
    /// Only inside the coverage of a path, in target pixels: each pixel is drawn times its coverage.
    InsideCoverage(&'a Coverage),
    /// Only outside the coverage of a path: each pixel is drawn times 1 minus its coverage.
    OutsideCoverage(&'a Coverage),
}

/// A blurred shadow, see `Draw::Shadow`.
#[derive(Clone, Copy, Debug)]
pub struct Shadow<'a> {
    pub shape: ShadowShape<'a>,
    /// Maps the rounded rects of the shape and of the clip from local space to target pixels.
    pub transform: Transform,
    /// The standard deviation of the blur in local units. The renderer scales it to target pixels as Skia scales the
    /// sigma of a mask filter: by the geometric mean of the lengths that the transform gives to the local x and y
    /// units, at the origin, or at the middle of the shape under a transform with perspective. A sigma that is not a
    /// positive number blurs nothing.
    pub sigma: f32,
    pub color: Color,
    pub clip: ShadowClip<'a>,
}

/// One step of a draw list. The renderer runs the steps in order, so later draws paint over earlier ones.
#[derive(Clone, Copy, Debug)]
pub enum Draw<'a> {
    /// Sets every pixel inside the current scissor rect to the color.
    Clear(Color),
    /// Limits the following draws to a rect of target pixels. `None` removes the limit.
    SetScissor(Option<IntRect>),
    /// Limits the following draws to a clip, see clip.rs, in addition to the scissor rect. `None` removes the clip.
    /// Each draw multiplies its coverage by that of the clip. Under a clip, a draw with `BlendMode::Source` and a clear
    /// give out = source * clip coverage + destination * (1 - clip coverage).
    SetClip(Option<&'a Clip<'a>>),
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
    /// the edges are not antialiased. Sampling never reads texels outside `source`. The texels count as
    /// premultiplied, whatever the alpha type of the texture; `DrawImage` follows it.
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
    /// Draws the texels of `source` into `destination`, as Skia's CPU raster backend draws an image rect: the texels
    /// are filtered as the alpha type of the texture says, and `constraint` tells which texels the filter may read. A
    /// source that reaches past the texture is cut to it, and the destination with it. Without `Filter::BilinearMipmap`,
    /// the filtered color is rounded to 8 bits before it is premultiplied and blended, as Skia does. Nothing is drawn
    /// if the texture is the target of the list or the page of a mask atlas.
    DrawImage {
        texture: &'a Texture,
        /// In texels.
        source: Rect,
        destination: Rect,
        transform: Transform,
        filter: Filter,
        constraint: SourceConstraint,
        /// With antialiasing, an edge pixel gets the part of its area that is inside the destination. Without it, a
        /// pixel is drawn if its center is inside the destination.
        antialias: bool,
        /// Limits the draw to a rounded rect in local space, always with antialiasing.
        clip: Option<&'a RoundedRect>,
        blend_mode: BlendMode,
    },
    /// Fills `area` with copies of the texels of `source`, as Skia fills with a repeating image shader. Every copy is
    /// filtered as one image: at the seam between two copies that touch, the filter reads the texels of the next copy,
    /// and next to a gap or on an axis without repeat, transparent texels. The rules of `DrawImage` for the alpha type,
    /// the rounding and the texture hold.
    DrawImageRepeated {
        texture: &'a Texture,
        /// In texels. Nothing is drawn if it is not a rect of whole texels inside the texture.
        source: Rect,
        tiling: Tiling,
        /// In local space.
        area: Rect,
        transform: Transform,
        filter: Filter,
        /// With antialiasing, an edge pixel of the area gets the part of its area that is inside. Without it, a pixel
        /// is drawn if its center is inside.
        antialias: bool,
        clip: Option<&'a RoundedRect>,
        blend_mode: BlendMode,
    },
    /// Draws the texels of `source` multiplied by the texels of `mask_source` of `mask`, as `DrawTexture` draws them
    /// with source-over blending: each texel of the source is multiplied by the alpha or the luminance of the texel of
    /// the mask at the same place, then by the opacity. This composites a layer through a mask layer. Nothing is drawn
    /// if a texture is the target of the list or does not have the format of targets.
    DrawMaskedTexture {
        texture: &'a Texture,
        /// In texels.
        source: Rect,
        mask: &'a Texture,
        /// In texels of the mask.
        mask_source: Rect,
        kind: MaskKind,
        destination: Rect,
        transform: Transform,
        filter: Filter,
        /// As for `DrawTexture`. Below 1, the masked texels are rounded to 8 bits first, as a layer holds them.
        opacity: f32,
    },
    /// Draws the coverage of the shape, blurred, in the color with source-over blending, as Skia's mask filter of the
    /// normal blur style draws it: Skia's kernels (see blur.rs), with transparent pixels around the shape. At a sigma of
    /// 1/3 of a target pixel or less, the shape is drawn without a blur. The blurred coverage of a rect whose sides are
    /// parallel to the target follows the closed form that Skia uses for it. `ShadowShape::Masks` follows Skia's blur
    /// image filter instead, as a text shadow does: it blurs at every sigma above zero.
    ///
    /// The renderer makes the blurred coverage of the shadows of a list in passes before the list, so a shadow costs
    /// no break of the draw list.
    Shadow(&'a Shadow<'a>),
}
