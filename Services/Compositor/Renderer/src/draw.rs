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
use crate::filter::FilterGraph;
use crate::gradient::Gradient;
use crate::path::AffineTransform;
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
    Pattern(&'a Pattern<'a>),
}

/// An image that a fill draws its pixels with, as Skia fills with an image shader: a pattern of a 2D canvas or of SVG.
///
/// The texels are filtered as the alpha type of the texture says, and premultiplied after that. Skia keeps the filtered
/// color of an image shader in floats, so it is not rounded to 8 bits first, unlike that of `Draw::DrawImage`. Within
/// a draw list, the renderer knows a pattern by its address, as it
/// knows a gradient. A fill draws nothing if the texture is the target of the list, if it does not hold decoded pixels
/// or the pixels of a target, if its texels are in another color space than sRGB, or if the transform cannot be
/// inverted.
#[derive(Clone, Copy, Debug)]
pub struct Pattern<'a> {
    pub texture: &'a Texture,
    /// Maps texels of the texture, with the top-left corner of the first texel at (0, 0), to the space where the draw
    /// fills: the local space of the rect of `Draw::FillRect` and `Draw::FillRoundedRect`, or target pixels for
    /// `Draw::FillCoverage`.
    pub transform: AffineTransform,
    /// With a repeat on an axis, the copies of the image touch, and the filter reads the texels of the next copy at
    /// their seams. Without it, there is one copy on that axis, with transparent texels around it.
    pub repeat_x: bool,
    pub repeat_y: bool,
    /// `Filter::BilinearMipmap` filters as `Filter::Bilinear`.
    pub filter: Filter,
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

/// Where a target texture lies in the space of the draws, see `Renderer::render_part()`: the texture holds the pixels
/// of a rect whose top-left pixel is (x, y), of a larger target of the size, whose top-left pixel is (0, 0). The rect
/// can reach past the larger target on any side.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TargetPart {
    pub x: i32,
    pub y: i32,
    /// The size of the larger target.
    pub width: u32,
    pub height: u32,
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

/// How a draw combines its color with the pixels below it: the operators of the Compositing and Blending
/// specification, on premultiplied colors.
///
/// Where a pixel is partly covered, by antialiasing or by a clip with coverage c, it gets
/// destination + (result - destination) * c, as Skia gives it. For SourceOver, DestinationOver, DestinationOut,
/// SourceAtop and Xor, this is the same as the result for the source times c. For Plus, Skia multiplies the source by c
/// before the sum is clamped, and the renderer does the same.
///
/// SourceOver, Source, Clear, DestinationOver, DestinationOut, SourceAtop, Xor, Plus and Screen use the blending of the
/// GPU. The other operators read the pixels that the list drew before them: the renderer copies those pixels first, see
/// `Draw`. For most of them, the renderer rounds as Skia's CPU raster backend does, see blend.wgsl.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum BlendMode {
    /// out = source + destination * (1 - source alpha).
    #[default]
    SourceOver,
    /// out = source.
    Source,
    /// out = 0.
    Clear,
    /// out = source * (1 - destination alpha) + destination.
    DestinationOver,
    /// out = source * destination alpha.
    SourceIn,
    /// out = destination * source alpha.
    DestinationIn,
    /// out = source * (1 - destination alpha).
    SourceOut,
    /// out = destination * (1 - source alpha).
    DestinationOut,
    /// out = source * destination alpha + destination * (1 - source alpha).
    SourceAtop,
    /// out = destination * source alpha + source * (1 - destination alpha).
    DestinationAtop,
    /// out = source * (1 - destination alpha) + destination * (1 - source alpha).
    Xor,
    /// out = min(source + destination, 1), the "lighter" operator of canvas.
    Plus,
    /// out = min(source + destination, 1), with the coverage applied after the clamp, as Skia's runtime blender for
    /// plus-lighter gives it.
    PlusLighter,
    /// The formula that Ladybird gives Skia for plus-darker, on each channel:
    /// out = clamp(clamp(destination alpha + source alpha) - clamp(destination alpha - destination)
    /// - clamp(source alpha - source)), where clamp() limits a value to 0 to 1.
    PlusDarker,
    /// The separable blend modes: out = source * (1 - destination alpha) + destination * (1 - source alpha)
    /// + source alpha * destination alpha * B(Cb, Cs), where Cs and Cb are the colors without premultiplication.
    Multiply,
    Screen,
    Overlay,
    Darken,
    Lighten,
    ColorDodge,
    ColorBurn,
    HardLight,
    SoftLight,
    Difference,
    Exclusion,
    /// The non-separable blend modes, where B comes from the luminosity and the saturation of Cs and Cb.
    Hue,
    Saturation,
    Color,
    Luminosity,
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

/// The part of `outer` that is outside `inner`: a border, see `Draw::FillRoundedRectRing`. Both rounded rects are in
/// local space under the transform. Each pixel gets the coverage of `outer` less that of `inner`, which is the area of
/// the ring in the pixel where `inner` lies inside `outer`, as the inner edge of a border does, also where both edges
/// cross the pixel. Where only one edge crosses a pixel, this is the coverage of `Draw::FillRoundedRect` of `outer`
/// under the current clip with one more element, `inner` with `ClipMode::Difference` and the same transform. Where both
/// do, that clip gives the product of the two coverages, which is larger. An `inner` without area takes nothing away.
/// Always antialiased. With a gradient that needs texels in the data texture or with a pattern, the ring is drawn as
/// that fill under that clip.
#[derive(Clone, Copy, Debug)]
pub struct RoundedRectRing<'a> {
    pub outer: RoundedRect,
    pub inner: RoundedRect,
    pub transform: Transform,
    pub paint: Paint<'a>,
    pub blend_mode: BlendMode,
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

/// A texture drawn through a filter graph, as Skia draws a layer whose paint has an image filter, see `Draw::DrawFiltered`.
#[derive(Clone, Copy, Debug)]
pub struct FilteredTexture<'a> {
    pub texture: &'a Texture,
    /// The texels of the texture that the graph reads as its source. Around them, it reads transparent texels.
    pub source: IntRect,
    /// Where the top-left texel of `source` lands in the target. Filter space is the space of target pixels.
    pub x: i32,
    pub y: i32,
    pub graph: &'a FilterGraph<'a>,
    /// As for `Draw::DrawTexture`.
    pub opacity: f32,
    pub blend_mode: BlendMode,
}

/// A filter of the backdrop, see `Draw::BackdropFilter`.
#[derive(Clone, Copy, Debug)]
pub struct BackdropFilter<'a> {
    /// The region of the target, in target pixels, that gets the filtered backdrop. Its edges are antialiased.
    pub region: RoundedRect,
    /// The graph, whose source is the backdrop. As the player builds it, a blur that mirrors at the edge of the backdrop
    /// reads its input through a crop with `CropEdge::Mirror`.
    pub graph: &'a FilterGraph<'a>,
    /// The color that the backdrop is read over.
    pub base_color: Color,
    /// The pixels that hold the backdrop, in target pixels, as the pixels of a layer of Skia: past their edges, the
    /// backdrop repeats its edge pixels. None for the whole target, or for the rect of the texture of `source`.
    pub backdrop: Option<IntRect>,
    /// Where the backdrop comes from. None: the target of the list, as the list drew it up to this draw, for which the
    /// list breaks. A texture: its pixels at its place, transparent outside it, which the graph reads in passes before
    /// the list, as for `Draw::DrawFiltered`, so the list does not break. Nothing is drawn if the texture is the target
    /// of the list or does not hold pixels of the format of targets.
    pub source: Option<BackdropTexture<'a>>,
}

/// A texture that holds the backdrop of a backdrop filter in place of the target of the list, see
/// `BackdropFilter::source`: a layer whose backdrop is its parent, drawn into a texture of its own because it has an
/// opacity, a blend mode or a filter, starts with the filtered pixels of the parent, drawn before.
#[derive(Clone, Copy, Debug)]
pub struct BackdropTexture<'a> {
    pub texture: &'a Texture,
    /// Where texel (0, 0) of the texture lies, in target pixels.
    pub x: i32,
    pub y: i32,
}

/// One step of a draw list. The renderer runs the steps in order, so later draws paint over earlier ones.
///
/// A draw whose blend mode reads the pixels below it, and a backdrop filter, see their pixels as the list drew them up
/// to that draw. For such a draw, the renderer ends the render pass of the list, copies the pixels that the draw can
/// touch into a texture of the pool, and goes on in a new render pass. Draws of this kind that come one after another
/// and touch no pixel in common share one such break. So a list with N of them costs at most N more render passes and N
/// copies of the rects that they touch, and the copies share one texture.
#[derive(Clone, Copy, Debug)]
pub enum Draw<'a> {
    /// Sets every pixel inside the current scissor rect to the color.
    Clear(Color),
    /// Limits the following draws to a rect of target pixels. `None` removes the limit.
    SetScissor(Option<IntRect>),
    /// Limits the following draws to a clip, see clip.rs, in addition to the scissor rect. `None` removes the clip.
    /// Each draw multiplies its coverage by that of the clip. Where a side of an antialiased rect or image lies on the
    /// same side of a rounded rect that the clip intersects with, under the same transform, or past it, the edge of the
    /// clip alone gives the coverage there, so that two edges on each other do not square it. A rounded rect fill that
    /// such a rounded rect of the clip repeats takes its coverage from the clip alone. Under a clip, a draw with
    /// `BlendMode::Source` and a clear give out = source * clip coverage + destination * (1 - clip coverage).
    SetClip(Option<&'a Clip<'a>>),
    FillRect {
        rect: Rect,
        transform: Transform,
        paint: Paint<'a>,
        blend_mode: BlendMode,
        /// With antialiasing, an edge pixel gets the part of its area that is inside the rect. Without it, a pixel
        /// is filled if its center is inside the rect. Under a transform that only scales and translates, a center
        /// exactly on an edge is inside at the right and bottom edges and outside at the left and top edges, as Skia
        /// rounds the edges of such a rect. The same holds for an image draw without antialiasing and without a clip.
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
    /// Fills a border, see `RoundedRectRing`. By reference, so that the other draws stay small.
    FillRoundedRectRing(&'a RoundedRectRing<'a>),
    /// Draws the texels of `source` into `destination`. A pixel is drawn if its center is inside the destination;
    /// the edges are not antialiased. Sampling never reads texels outside `source`. The texels count as
    /// premultiplied, whatever the alpha type of the texture; `DrawImage` follows it. With a blend mode other than
    /// SourceOver, every pixel of the destination is blended, also where the texels are transparent, as Skia composites
    /// a layer with a blend mode inside the bounds of the layer. Nothing is drawn if the texture is the target of the
    /// list.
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
    /// Draws the coverage of a path with the paint. The pixels of the coverage are at their place in its clip rect, in
    /// target pixels. `opacity` multiplies the paint. The coverage of each pixel is its coverage for the blend mode.
    FillCoverage {
        coverage: &'a Coverage,
        paint: Paint<'a>,
        opacity: f32,
        blend_mode: BlendMode,
    },
    /// Draws a region of an atlas at a whole-pixel position, as a glyph: target pixel (x + i, y + j) gets texel (i, j)
    /// of the region. `opacity` multiplies the color. Nothing is drawn if the location is not inside one of the pages
    /// of the atlas.
    /// - `AtlasFormat::Mask`: the color, with the texel as its coverage.
    /// - `AtlasFormat::LcdMask`: the color, with a coverage for each channel, see there. Only with
    ///   `BlendMode::SourceOver`, and only where `Renderer::supports_lcd_masks()`.
    /// - `AtlasFormat::Color`: the premultiplied texel times the alpha of the color, as a color glyph. The red, green
    ///   and blue of the color play no role.
    ///
    /// Masks of all three formats with source-over join the batches of the fills around them, so a run of glyphs costs
    /// a draw call for each change of page, and no change of pipeline after the first LCD mask of a list.
    DrawMask {
        atlas: &'a Atlas,
        location: AtlasLocation,
        x: i32,
        y: i32,
        color: Color,
        opacity: f32,
        blend_mode: BlendMode,
    },
    /// Draws a region of a mask atlas into `destination` under a transform, as `DrawTexture` draws a texture. The
    /// color is drawn with the filtered texel as its coverage. `opacity` multiplies the color. Nothing is drawn for an
    /// atlas of another format: a color glyph under a transform is a `DrawImage` of the page of its atlas.
    DrawMaskTransformed {
        atlas: &'a Atlas,
        location: AtlasLocation,
        destination: Rect,
        transform: Transform,
        filter: Filter,
        color: Color,
        opacity: f32,
        blend_mode: BlendMode,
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
        /// Multiplies the color of the image, as the global alpha of a 2D canvas does. It is rounded to 8 bits, and
        /// below 1, each premultiplied channel c in levels becomes floor(c * (opacity + 1) / 256) before the blend, as
        /// Skia's CPU raster backend scales an image that it draws with an alpha.
        opacity: f32,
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
    /// Draws a texture through a filter graph with the opacity and the blend mode, as the `filter` property draws a
    /// layer: the graph runs over the pixels that the draw can touch, those of the scissor rect and the clip, in passes
    /// before the list, and the list draws the result as `DrawTexture` does. A blend mode that changes the destination
    /// under a transparent source, such as SourceIn, changes all those pixels. Nothing is drawn if the texture is the
    /// target of the list.
    DrawFiltered(&'a FilteredTexture<'a>),
    /// Draws a draw as Skia composites a layer that holds only that draw, with the blend mode of the draw, over all the
    /// pixels inside the scissor rect and the clip. A 2D canvas draws this way with the operators that change pixels
    /// outside the shape: copy, source-in, source-out, destination-in and destination-atop.
    ///
    /// Each pixel gets blend(source * coverage, destination), mixed with the destination by the coverage of the clip.
    /// So the coverage of the shape scales the source before the blend, and a pixel that the shape does not cover
    /// gets blend(transparent, destination), which is transparent for these five blend modes. Without this, a draw
    /// mixes the blended color with the destination by the coverage of the shape, and leaves the other pixels alone.
    ///
    /// The draw is a `FillRect`, a `FillRoundedRect` or a `FillCoverage`, with any paint. With `BlendMode::Source`, it
    /// can also be a `DrawImage` or a `DrawTexture`. With a blend mode other than the five, the draw is drawn as it
    /// is. Any other draw draws nothing. The four modes other than Source use the blending of the GPU where the clip
    /// is only a scissor rect; under another clip they read the destination, see `Draw`.
    Layered(&'a Draw<'a>),
    /// Filters the pixels that the list drew before it, as the `backdrop-filter` property does: the list breaks, the
    /// renderer reads the backdrop over the base color, runs the graph on it, and draws the result over the pixels
    /// inside the region with source-over, under the scissor rect and the clip. Past the edges of the target, the
    /// backdrop repeats its edge pixels, as Skia reads it. The layer content that follows draws over it. With a
    /// texture as `BackdropFilter::source`, the backdrop is that texture, and the list does not break.
    BackdropFilter(&'a BackdropFilter<'a>),
}
