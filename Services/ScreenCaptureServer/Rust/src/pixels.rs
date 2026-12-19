/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The 8-bit 4:2:0 planes that a stream lends its frames in, and what fills them: the luma and the interleaved chroma
//! that the video processor of the GPU makes on Windows, or the pixels of four bytes of the source, which are scaled
//! and converted here, as Windows delivers them where the GPU cannot convert them and as PipeWire delivers them on
//! Linux. Both label the result as sRGB by the matrix of BT.601 in limited range.

use libmedia_rust::gfx::Size;

/// The planes of a frame, as `frame_plane_layout()` lays out a frame of 8-bit 4:2:0 pixels without padding in its rows.
pub struct I420Planes<'a> {
    width: usize,
    height: usize,
    y: &'a mut [u8],
    u: &'a mut [u8],
    v: &'a mut [u8],
}

fn chroma_dimension(dimension: usize) -> usize {
    dimension.div_ceil(2)
}

impl<'a> I420Planes<'a> {
    /// The planes of a frame of the size in the bytes, whose chroma planes start at the offsets. None if the bytes are
    /// too few, or the planes overlap.
    pub fn new(bytes: &'a mut [u8], size: Size<u32>, u_offset: usize, v_offset: usize) -> Option<Self> {
        let width = usize::try_from(size.width()).ok()?;
        let height = usize::try_from(size.height()).ok()?;
        let luma_size = width.checked_mul(height)?;
        let chroma_size = chroma_dimension(width).checked_mul(chroma_dimension(height))?;
        if u_offset < luma_size || v_offset < u_offset.checked_add(chroma_size)? {
            return None;
        }
        let (luma, rest) = bytes.split_at_mut_checked(u_offset)?;
        let (u, rest) = rest.split_at_mut_checked(v_offset.checked_sub(u_offset)?)?;
        Some(Self {
            width,
            height,
            y: luma.get_mut(..luma_size)?,
            u: u.get_mut(..chroma_size)?,
            v: rest.get_mut(..chroma_size)?,
        })
    }

    pub fn width(&self) -> usize {
        self.width
    }

    pub fn height(&self) -> usize {
        self.height
    }
}

/// Copies an NV12 image into the planes: rows of luma `luma_pitch` bytes apart, and rows of interleaved blue and red
/// chroma `chroma_pitch` bytes apart, each at least as wide and as many as the planes need. Returns false, copying
/// nothing, if the image is smaller than the planes.
pub fn copy_nv12(
    luma: &[u8],
    luma_pitch: usize,
    chroma: &[u8],
    chroma_pitch: usize,
    planes: &mut I420Planes<'_>,
) -> bool {
    let chroma_width = chroma_dimension(planes.width);
    let chroma_height = chroma_dimension(planes.height);
    let Some(interleaved_width) = chroma_width.checked_mul(2) else {
        return false;
    };
    let is_large_enough = |bytes: &[u8], pitch: usize, width: usize, rows: usize| {
        pitch >= width
            && rows
                .checked_sub(1)
                .and_then(|last_row| last_row.checked_mul(pitch))
                .and_then(|last_row_start| last_row_start.checked_add(width))
                .is_some_and(|end| end <= bytes.len())
    };
    if planes.width == 0
        || planes.height == 0
        || !is_large_enough(luma, luma_pitch, planes.width, planes.height)
        || !is_large_enough(chroma, chroma_pitch, interleaved_width, chroma_height)
    {
        return false;
    }

    for (destination, source) in planes.y.chunks_exact_mut(planes.width).zip(luma.chunks(luma_pitch)) {
        destination.copy_from_slice(&source[..planes.width]);
    }
    let chroma_rows = planes
        .u
        .chunks_exact_mut(chroma_width)
        .zip(planes.v.chunks_exact_mut(chroma_width))
        .zip(chroma.chunks(chroma_pitch));
    for ((blue_row, red_row), interleaved_row) in chroma_rows {
        let (pairs, _) = interleaved_row[..interleaved_width].as_chunks::<2>();
        for ((blue, red), &[pair_blue, pair_red]) in blue_row.iter_mut().zip(red_row.iter_mut()).zip(pairs) {
            *blue = pair_blue;
            *red = pair_red;
        }
    }
    true
}

/// The order of the colour channels of a pixel of four bytes, whose fourth byte, alpha or padding, is not read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChannelOrder {
    Bgr,
    Rgb,
}

/// The pixels of an image that are converted: those of the size whose top left pixel is at the column and row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PixelRegion {
    pub x: u32,
    pub y: u32,
    pub size: Size<u32>,
}

impl PixelRegion {
    pub fn whole(size: Size<u32>) -> Self {
        Self { x: 0, y: 0, size }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Rgb {
    r: i32,
    g: i32,
    b: i32,
}

impl Rgb {
    fn of_pixel(pixel: &[u8], order: ChannelOrder) -> Self {
        let (r, b) = match order {
            ChannelOrder::Bgr => (pixel[2], pixel[0]),
            ChannelOrder::Rgb => (pixel[0], pixel[2]),
        };
        Self {
            r: i32::from(r),
            g: i32::from(pixel[1]),
            b: i32::from(b),
        }
    }

    fn plus(self, other: Self) -> Self {
        Self {
            r: self.r.wrapping_add(other.r),
            g: self.g.wrapping_add(other.g),
            b: self.b.wrapping_add(other.b),
        }
    }
}

// The integer weights of BT.601 for 8-bit components in limited range, scaled by 256, for luma and for blue and red
// chroma.
const LUMA_WEIGHTS: (i32, i32, i32) = (66, 129, 25);
const BLUE_CHROMA_WEIGHTS: (i32, i32, i32) = (-38, -74, 112);
const RED_CHROMA_WEIGHTS: (i32, i32, i32) = (112, -94, -18);
const LUMA_OFFSET: i32 = 16;
const CHROMA_OFFSET: i32 = 128;

/// A component of the colour that is the mean of the samples whose sum is `sum`, rounded half up.
fn component(sum: Rgb, samples: i32, weights: (i32, i32, i32), offset: i32) -> u8 {
    let weighted = weights
        .0
        .wrapping_mul(sum.r)
        .wrapping_add(weights.1.wrapping_mul(sum.g))
        .wrapping_add(weights.2.wrapping_mul(sum.b));
    let scale = samples.wrapping_mul(256);
    let value = weighted
        .wrapping_add(scale.wrapping_shr(1))
        .checked_div_euclid(scale)
        .unwrap_or(0)
        .wrapping_add(offset);
    value.clamp(0, 255) as u8
}

/// The luma and chroma of an sRGB colour by the matrix of BT.601 in limited range.
pub fn bt601_limited_range_of(r: u8, g: u8, b: u8) -> (u8, u8, u8) {
    let rgb = Rgb {
        r: i32::from(r),
        g: i32::from(g),
        b: i32::from(b),
    };
    (
        component(rgb, 1, LUMA_WEIGHTS, LUMA_OFFSET),
        component(rgb, 1, BLUE_CHROMA_WEIGHTS, CHROMA_OFFSET),
        component(rgb, 1, RED_CHROMA_WEIGHTS, CHROMA_OFFSET),
    )
}

/// Which of `source` pixels each of `destination` pixels samples: the one under its centre.
fn nearest_samples(source: usize, destination: usize) -> Vec<usize> {
    let (Some(source_u64), Some(destination_u64)) = (u64::try_from(source).ok(), u64::try_from(destination).ok())
    else {
        return Vec::new();
    };
    let Some(twice_destination) = destination_u64.checked_mul(2) else {
        return Vec::new();
    };
    (0..destination_u64)
        .map(|index| {
            let sample = index
                .checked_mul(2)
                .and_then(|twice| twice.checked_add(1))
                .and_then(|centre| centre.checked_mul(source_u64))
                .and_then(|scaled| scaled.checked_div(twice_destination))
                .unwrap_or(0);
            usize::try_from(sample).unwrap_or(0).min(source.saturating_sub(1))
        })
        .collect()
}

/// Scales the region of an image of pixels of four bytes in the order, in rows `pitch` bytes apart, to the size of the
/// planes by taking the nearest pixel, and converts them. Each chroma sample is the mean of the pixels of its luma
/// samples. Returns false, converting nothing, if the image does not hold the whole region.
pub fn convert_rgb(
    pixels: &[u8],
    pitch: usize,
    order: ChannelOrder,
    region: PixelRegion,
    planes: &mut I420Planes<'_>,
) -> bool {
    let (Ok(x), Ok(y)) = (usize::try_from(region.x), usize::try_from(region.y)) else {
        return false;
    };
    let (Ok(width), Ok(height)) = (
        usize::try_from(region.size.width()),
        usize::try_from(region.size.height()),
    ) else {
        return false;
    };
    let Some(row_end) = x.checked_add(width).and_then(|columns| columns.checked_mul(4)) else {
        return false;
    };
    let has_every_row = y
        .checked_add(height)
        .and_then(|rows| rows.checked_sub(1))
        .and_then(|last_row| last_row.checked_mul(pitch))
        .and_then(|last_row_start| last_row_start.checked_add(row_end))
        .is_some_and(|end| end <= pixels.len());
    if width == 0 || height == 0 || pitch < row_end || !has_every_row || planes.width == 0 || planes.height == 0 {
        return false;
    }

    let columns = nearest_samples(width, planes.width);
    let rows = nearest_samples(height, planes.height);
    let pixel = |row: usize, column: usize| {
        let start = y
            .wrapping_add(row)
            .wrapping_mul(pitch)
            .wrapping_add(x.wrapping_add(column).wrapping_mul(4));
        Rgb::of_pixel(&pixels[start..start.wrapping_add(4)], order)
    };

    let chroma_width = chroma_dimension(planes.width);
    for (row_pair_index, (row_pair, (blue_row, red_row))) in rows
        .chunks(2)
        .zip(
            planes
                .u
                .chunks_exact_mut(chroma_width)
                .zip(planes.v.chunks_exact_mut(chroma_width)),
        )
        .enumerate()
    {
        let mut luma_rows = planes
            .y
            .chunks_exact_mut(planes.width)
            .skip(row_pair_index.wrapping_mul(2));
        let mut first_luma_row = luma_rows.next();
        let mut second_luma_row = luma_rows.next();
        for (column_pair_index, (column_pair, (blue, red))) in columns
            .chunks(2)
            .zip(blue_row.iter_mut().zip(red_row.iter_mut()))
            .enumerate()
        {
            let mut sum = Rgb::default();
            let mut samples = 0i32;
            for (row_in_pair, &row) in row_pair.iter().enumerate() {
                let luma_row = if row_in_pair == 0 {
                    first_luma_row.as_deref_mut()
                } else {
                    second_luma_row.as_deref_mut()
                };
                let Some(luma_row) = luma_row else {
                    continue;
                };
                for (column_in_pair, &column) in column_pair.iter().enumerate() {
                    let rgb = pixel(row, column);
                    luma_row[column_pair_index.wrapping_mul(2).wrapping_add(column_in_pair)] =
                        component(rgb, 1, LUMA_WEIGHTS, LUMA_OFFSET);
                    sum = sum.plus(rgb);
                    samples = samples.wrapping_add(1);
                }
            }
            *blue = component(sum, samples.max(1), BLUE_CHROMA_WEIGHTS, CHROMA_OFFSET);
            *red = component(sum, samples.max(1), RED_CHROMA_WEIGHTS, CHROMA_OFFSET);
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn planes_of(bytes: &mut [u8], width: u32, height: u32) -> I420Planes<'_> {
        let luma = (width * height) as usize;
        let chroma = (width.div_ceil(2) * height.div_ceil(2)) as usize;
        I420Planes::new(bytes, Size::new(width, height), luma, luma + chroma).unwrap()
    }

    fn i420_bytes(width: u32, height: u32) -> Vec<u8> {
        vec![0xEE; (width * height + 2 * width.div_ceil(2) * height.div_ceil(2)) as usize]
    }

    #[test]
    fn colours_convert_by_bt601_in_limited_range() {
        // The colours of the synthetic sources, which the encoder expects as they are.
        assert_eq!(bt601_limited_range_of(0, 120, 215), (97, 187, 69));
        assert_eq!(bt601_limited_range_of(215, 120, 0), (132, 61, 178));
        assert_eq!(bt601_limited_range_of(0, 0, 0), (16, 128, 128));
        assert_eq!(bt601_limited_range_of(255, 255, 255), (235, 128, 128));
        assert_eq!(bt601_limited_range_of(255, 0, 0), (82, 90, 240));
        assert_eq!(bt601_limited_range_of(0, 255, 0), (144, 54, 34));
        assert_eq!(bt601_limited_range_of(0, 0, 255), (41, 240, 110));
    }

    #[test]
    fn planes_must_fit_the_bytes_without_overlapping() {
        let mut bytes = i420_bytes(4, 2);
        assert!(I420Planes::new(&mut bytes, Size::new(4, 2), 8, 10).is_some());
        assert!(I420Planes::new(&mut bytes, Size::new(4, 2), 7, 10).is_none());
        assert!(I420Planes::new(&mut bytes, Size::new(4, 2), 8, 9).is_none());
        assert!(I420Planes::new(&mut bytes, Size::new(4, 2), 8, 11).is_none());
        // Padding between the planes, as the frame layout aligns them, is left alone.
        let mut padded = vec![0u8; 64 + 64 + 2];
        let planes = I420Planes::new(&mut padded, Size::new(4, 2), 64, 128).unwrap();
        assert_eq!((planes.width(), planes.height()), (4, 2));
    }

    #[test]
    fn nv12_chroma_is_split_into_its_planes_and_padding_is_dropped() {
        // A 4x2 image whose rows are 6 bytes apart, with chroma pairs (10, 20) and (11, 21).
        let luma = [1, 2, 3, 4, 0xFF, 0xFF, 5, 6, 7, 8, 0xFF, 0xFF];
        let chroma = [10, 20, 11, 21, 0xFF, 0xFF];
        let mut bytes = i420_bytes(4, 2);
        assert!(copy_nv12(&luma, 6, &chroma, 6, &mut planes_of(&mut bytes, 4, 2)));
        assert_eq!(bytes, [1, 2, 3, 4, 5, 6, 7, 8, 10, 11, 20, 21]);
    }

    #[test]
    fn nv12_of_odd_sizes_keeps_the_last_chroma_sample() {
        // A 3x1 image has two chroma samples in one row.
        let luma = [1, 2, 3, 0];
        let chroma = [10, 20, 11, 21];
        let mut bytes = i420_bytes(3, 1);
        assert!(copy_nv12(&luma, 4, &chroma, 4, &mut planes_of(&mut bytes, 3, 1)));
        assert_eq!(bytes, [1, 2, 3, 10, 11, 20, 21]);
    }

    #[test]
    fn nv12_smaller_than_the_planes_is_refused() {
        let mut bytes = i420_bytes(4, 2);
        let before = bytes.clone();
        assert!(!copy_nv12(&[0; 7], 4, &[0; 4], 4, &mut planes_of(&mut bytes, 4, 2)));
        assert!(!copy_nv12(&[0; 8], 4, &[0; 3], 4, &mut planes_of(&mut bytes, 4, 2)));
        assert!(!copy_nv12(&[0; 8], 3, &[0; 4], 4, &mut planes_of(&mut bytes, 4, 2)));
        assert_eq!(bytes, before);
    }

    fn convert_bgra(bgra: &[u8], pitch: usize, size: Size<u32>, planes: &mut I420Planes<'_>) -> bool {
        convert_rgb(bgra, pitch, ChannelOrder::Bgr, PixelRegion::whole(size), planes)
    }

    fn solid_bgra(width: u32, height: u32, pitch: usize, (r, g, b): (u8, u8, u8)) -> Vec<u8> {
        let mut bgra = vec![0u8; pitch * height as usize];
        for row in bgra.chunks_mut(pitch) {
            for pixel in row[..width as usize * 4].chunks_exact_mut(4) {
                pixel.copy_from_slice(&[b, g, r, 255]);
            }
        }
        bgra
    }

    #[test]
    fn a_solid_colour_converts_to_its_luma_and_chroma_at_any_scale() {
        for (source, destination) in [
            ((4, 2), (4, 2)),
            ((1920, 1080), (640, 360)),
            ((7, 5), (2, 2)),
            ((5, 3), (5, 3)),
        ] {
            let bgra = solid_bgra(source.0, source.1, source.0 as usize * 4 + 8, (0, 120, 215));
            let mut bytes = i420_bytes(destination.0, destination.1);
            let luma = (destination.0 * destination.1) as usize;
            assert!(convert_bgra(
                &bgra,
                source.0 as usize * 4 + 8,
                Size::new(source.0, source.1),
                &mut planes_of(&mut bytes, destination.0, destination.1)
            ));
            assert!(bytes[..luma].iter().all(|&y| y == 97), "{source:?} to {destination:?}");
            let (u, v) = bytes[luma..].split_at((bytes.len() - luma) / 2);
            assert!(u.iter().all(|&u| u == 187), "{source:?} to {destination:?}");
            assert!(v.iter().all(|&v| v == 69), "{source:?} to {destination:?}");
        }
    }

    #[test]
    fn chroma_is_the_mean_of_its_pixels_and_scaling_samples_the_nearest() {
        // Black and white columns, scaled from 4 to 2 columns, take the pixels under the centres: columns 1 and 3.
        let mut bgra = Vec::new();
        for _ in 0..2 {
            bgra.extend_from_slice(&[0, 0, 0, 255, 255, 255, 255, 255, 0, 0, 0, 255, 255, 0, 0, 255]);
        }
        let mut bytes = i420_bytes(2, 2);
        assert!(convert_bgra(
            &bgra,
            16,
            Size::new(4, 2),
            &mut planes_of(&mut bytes, 2, 2)
        ));
        // White and blue, whose mean chroma is that of (128, 128, 255) rounded.
        assert_eq!(&bytes[..4], &[235, 41, 235, 41]);
        let mean = Rgb {
            r: 255 * 2,
            g: 255 * 2,
            b: 255 * 4,
        };
        assert_eq!(bytes[4], component(mean, 4, BLUE_CHROMA_WEIGHTS, CHROMA_OFFSET));
        assert_eq!(bytes[5], component(mean, 4, RED_CHROMA_WEIGHTS, CHROMA_OFFSET));
    }

    #[test]
    fn too_few_bgra_pixels_are_refused() {
        let bgra = solid_bgra(4, 2, 16, (1, 2, 3));
        let mut bytes = i420_bytes(4, 2);
        let before = bytes.clone();
        assert!(!convert_bgra(
            &bgra[..31],
            16,
            Size::new(4, 2),
            &mut planes_of(&mut bytes, 4, 2)
        ));
        assert!(!convert_bgra(
            &bgra,
            15,
            Size::new(4, 2),
            &mut planes_of(&mut bytes, 4, 2)
        ));
        assert!(!convert_bgra(
            &bgra,
            16,
            Size::new(0, 2),
            &mut planes_of(&mut bytes, 4, 2)
        ));
        assert_eq!(bytes, before);
    }

    #[test]
    fn red_first_pixels_convert_as_blue_first_ones_do() {
        let rgbx: Vec<u8> = [0u8, 120, 215, 0].repeat(8);
        let mut bytes = i420_bytes(4, 2);
        assert!(convert_rgb(
            &rgbx,
            16,
            ChannelOrder::Rgb,
            PixelRegion::whole(Size::new(4, 2)),
            &mut planes_of(&mut bytes, 4, 2)
        ));
        assert_eq!(bytes, [97, 97, 97, 97, 97, 97, 97, 97, 187, 187, 69, 69]);
    }

    #[test]
    fn only_the_region_is_converted_and_scaled() {
        // A black image of 8x6 pixels with a blue square of 4x4 at (3, 1), which is scaled to 2x2.
        let mut bgra = solid_bgra(8, 6, 32, (0, 0, 0));
        for row in 1..5 {
            for column in 3..7 {
                bgra[row * 32 + column * 4..][..4].copy_from_slice(&[255, 0, 0, 255]);
            }
        }
        let region = PixelRegion {
            x: 3,
            y: 1,
            size: Size::new(4, 4),
        };
        let mut bytes = i420_bytes(2, 2);
        assert!(convert_rgb(
            &bgra,
            32,
            ChannelOrder::Bgr,
            region,
            &mut planes_of(&mut bytes, 2, 2)
        ));
        assert_eq!(bytes, [41, 41, 41, 41, 240, 110]);
    }

    #[test]
    fn a_region_that_the_image_does_not_hold_is_refused() {
        let bgra = solid_bgra(4, 2, 16, (1, 2, 3));
        let mut bytes = i420_bytes(2, 2);
        let before = bytes.clone();
        let region_at = |x, y| PixelRegion {
            x,
            y,
            size: Size::new(2, 2),
        };
        for region in [region_at(3, 0), region_at(0, 1), region_at(u32::MAX, 0)] {
            assert!(!convert_rgb(
                &bgra,
                16,
                ChannelOrder::Bgr,
                region,
                &mut planes_of(&mut bytes, 2, 2)
            ));
        }
        assert_eq!(bytes, before);
        assert!(convert_rgb(
            &bgra,
            16,
            ChannelOrder::Bgr,
            region_at(2, 0),
            &mut planes_of(&mut bytes, 2, 2)
        ));
    }
}
