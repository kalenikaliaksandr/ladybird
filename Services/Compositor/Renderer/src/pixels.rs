/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The pixels that script reads from a 2D canvas and writes to it. A texture holds premultiplied BGRA, and an ImageData
//! holds RGBA that is not premultiplied. Script sees the numbers of these conversions, so they are the ones that Skia's
//! readPixels() and writePixels() give between the two formats, as measured for every color and alpha.

/// Converts premultiplied BGRA pixels, as `Renderer::read_back()` gives them, to RGBA pixels that are not
/// premultiplied, as getImageData() gives them. Each slice holds 4 bytes per pixel, and the shorter one tells how many
/// pixels are converted.
///
/// A channel c of a pixel with the alpha a becomes min((c / 255) * (1 / (a / 255)), 1) * 255 in 32-bit floats, where
/// each division by 255 is a product with the float 1 / 255, rounded with halves to the even number. A pixel with an
/// alpha of 0 becomes (0, 0, 0, 0).
pub fn unpremultiply_bgra_to_rgba(source: &[u8], destination: &mut [u8]) {
    // The values of each alpha are computed once, when the first pixel with that alpha comes.
    let mut tables = vec![[0u8; 256]; 256];
    let mut filled = [false; 256];
    for (pixel, out) in source.as_chunks::<4>().0.iter().zip(destination.as_chunks_mut::<4>().0) {
        let alpha = pixel[3];
        match alpha {
            0 => *out = [0; 4],
            255 => *out = [pixel[2], pixel[1], pixel[0], 255],
            _ => {
                let table = &mut tables[usize::from(alpha)];
                if !filled[usize::from(alpha)] {
                    filled[usize::from(alpha)] = true;
                    let scale = 1.0f32 / 255.0;
                    let inverse_alpha = 1.0 / (f32::from(alpha) * scale);
                    for (channel, value) in table.iter_mut().enumerate() {
                        let ratio = (channel as f32 * scale * inverse_alpha).min(1.0);
                        *value = (ratio * 255.0).round_ties_even() as u8;
                    }
                }
                let value = |channel: u8| table[usize::from(channel)];
                *out = [value(pixel[2]), value(pixel[1]), value(pixel[0]), alpha];
            }
        }
    }
}

/// Converts RGBA pixels that are not premultiplied, as putImageData() takes them, to premultiplied BGRA pixels, as
/// `Renderer::upload()` takes them. Each slice holds 4 bytes per pixel, and the shorter one tells how many pixels are
/// converted. A channel c of a pixel with the alpha a becomes floor((c * a + 127) / 255).
pub fn premultiply_rgba_to_bgra(source: &[u8], destination: &mut [u8]) {
    for (pixel, out) in source.as_chunks::<4>().0.iter().zip(destination.as_chunks_mut::<4>().0) {
        let alpha = u32::from(pixel[3]);
        let premultiply = |channel: u8| ((u32::from(channel) * alpha + 127) / 255) as u8;
        *out = [
            premultiply(pixel[2]),
            premultiply(pixel[1]),
            premultiply(pixel[0]),
            pixel[3],
        ];
    }
}
