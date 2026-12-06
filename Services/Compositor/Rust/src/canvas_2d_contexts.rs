/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use crate::host::WebContentClientId;
use crate::raster_host::RasterHost;
use crate::surfaces::canvas_player::{CanvasChoice, CanvasCounters, CanvasPlayer, PlayerMode};
use crate::surfaces::gpu_composition::{CanvasPixels, Fallback, GpuComposition};
use crate::surfaces::painting_surface::PaintingSurface;
use libcompositing_rust::display_list::canvas_2d::for_each_canvas_2d_command;
use libcompositing_rust::display_list::commands::CanvasId;
use libcompositing_rust::display_list::path_shape::payload_with_path_of_shape;
use libcompositing_rust::display_list::validate::validate_canvas_2d_tape;
use libcompositing_rust::ipc_types::{
    Compositing_Canvas2DCommandStreamSegment, Gfx_AlphaType, Web_Bindings_PredefinedColorSpace,
};
use libgfx_rust::{IntRect, IntSize};
use std::collections::HashMap;
use std::ops::Range;
use std::rc::Rc;

const RESERVED_CANVAS_ID_COUNT: u64 = 1 << 20;

#[derive(Default)]
pub struct Canvas2DContexts {
    clients: HashMap<WebContentClientId, ClientContexts>,
    /// How canvases draw with wgpu painting, see canvas_player.rs.
    mode: Option<PlayerMode>,
}

#[derive(Default)]
struct ClientContexts {
    reserved_ids: Range<u64>,
    contexts: HashMap<CanvasId, Context>,
}

struct Context {
    drew_since_presenting: bool,
    alpha: bool,
    will_read_frequently: bool,
    color_space: Web_Bindings_PredefinedColorSpace,
    /// Which player draws the commands, once the first commands came with wgpu painting.
    player: Player,
}

enum Player {
    Undecided,
    /// The Skia player draws every command.
    Skia,
    Native(Box<CanvasPlayer>),
}

pub struct ContextCreation {
    pub canvas_id: CanvasId,
    pub size: IntSize,
    pub alpha: bool,
    pub will_read_frequently: bool,
    pub color_space: Web_Bindings_PredefinedColorSpace,
}

impl Canvas2DContexts {
    pub fn reserve_ids(&mut self, client: WebContentClientId, raster: &RasterHost) -> Result<Range<u64>, &'static str> {
        let contexts = self.clients.entry(client).or_default();
        if !contexts.reserved_ids.is_empty() {
            return Err("WebContent reserved canvas IDs before using up its range");
        }
        let first_id = raster.reserve_canvas_ids(RESERVED_CANVAS_ID_COUNT);
        contexts.reserved_ids = first_id..first_id + RESERVED_CANVAS_ID_COUNT;
        Ok(contexts.reserved_ids.clone())
    }

    pub fn create(
        &mut self,
        client: WebContentClientId,
        raster: &RasterHost,
        creation: ContextCreation,
    ) -> Result<(), &'static str> {
        let contexts = self.clients.entry(client).or_default();
        // NB: WebContent names its contexts with the IDs of its range in order, so each ID names one context only.
        if contexts.reserved_ids.is_empty() || creation.canvas_id.0 != contexts.reserved_ids.start {
            return Err("WebContent named a 2D canvas context with an ID other than the next one it reserved");
        }
        contexts.reserved_ids.start += 1;
        // A 2D canvas is one texture of the device. WebContent refuses a canvas larger than most devices take, see
        // `MAX_CANVAS_2D_SIDE`, and a device that takes only smaller textures refuses the canvas here.
        if let Some(largest_side) = raster.largest_surface_side()
            && (creation.size.width > largest_side || creation.size.height > largest_side)
        {
            ak::warnln!(
                "Compositor: Refusing to create a {}x{} 2D canvas, larger than a texture of the device",
                creation.size.width,
                creation.size.height
            );
            return Ok(());
        }
        // NB: A context that cannot be created is not a protocol violation: commands recorded for it are dropped.
        if raster.create_canvas_2d_context(
            client.0,
            creation.canvas_id,
            creation.size,
            creation.alpha,
            creation.will_read_frequently,
            creation.color_space,
        ) {
            contexts.contexts.insert(
                creation.canvas_id,
                Context {
                    drew_since_presenting: false,
                    alpha: creation.alpha,
                    will_read_frequently: creation.will_read_frequently,
                    color_space: creation.color_space,
                    player: Player::Undecided,
                },
            );
        }
        Ok(())
    }

    pub fn destroy(&mut self, client: WebContentClientId, raster: &RasterHost, canvas_id: CanvasId) {
        let Some(contexts) = self.clients.get_mut(&client) else {
            return;
        };
        if contexts.contexts.remove(&canvas_id).is_some() {
            raster.destroy_canvas_2d_context(client.0, canvas_id);
        }
    }

    pub fn play_stream(
        &mut self,
        client: WebContentClientId,
        raster: &RasterHost,
        segments: &[Compositing_Canvas2DCommandStreamSegment],
    ) -> Result<(), &'static str> {
        if segments
            .iter()
            .any(|segment| validate_canvas_2d_tape(&segment.tape).is_err())
        {
            return Err("WebContent sent a canvas 2D stream that does not validate");
        }
        let mode = *self.mode.get_or_insert_with(PlayerMode::from_environment);
        let Some(contexts) = self.clients.get_mut(&client) else {
            return Ok(());
        };
        let mut contexts_that_sampled_video_frames = Vec::new();
        let mut payload_with_path = Vec::new();
        for segment in segments {
            // The canvas may have been destroyed while this segment was pending in
            // WebContent, so a missing context is not a protocol violation.
            let Some(context) = contexts.contexts.get_mut(&segment.canvas_id) else {
                continue;
            };
            if !segment.tape.is_empty() {
                let painting = raster.begin_canvas_2d_painting(client.0, segment.canvas_id);
                if let Some(composition) = raster.composition() {
                    if matches!(context.player, Player::Undecided) {
                        let (choice, pixels, surface) = match choose_player(context, mode, &painting, composition) {
                            Ok(chosen) => chosen,
                            Err(reason) => {
                                // The canvas ends as one that could not be created: the commands for it are dropped,
                                // and its pixels cannot be read.
                                ak::warnln!("Compositor: Dropping a 2D canvas that cannot have a texture: {reason:?}");
                                painting.end_reporting_whether_video_frames_were_sampled_on_the_gpu();
                                contexts.contexts.remove(&segment.canvas_id);
                                raster.destroy_canvas_2d_context(client.0, segment.canvas_id);
                                continue;
                            }
                        };
                        let mut counters = CanvasCounters::default();
                        counters.count_canvas(choice);
                        composition.count_canvas(&counters);
                        context.player = if choice.is_native() {
                            Player::Native(Box::new(CanvasPlayer::new(
                                composition,
                                surface,
                                client.0,
                                segment.canvas_id.0,
                                mode,
                                pixels,
                                choice == CanvasChoice::NativeReadFrequently,
                            )))
                        } else {
                            Player::Skia
                        };
                    }
                    if let Player::Native(player) = &mut context.player {
                        player.play(composition, &painting, &segment.tape);
                    } else {
                        let mut count = 0;
                        for_each_canvas_2d_command(&segment.tape, |command_type, payload| {
                            let payload = payload_with_path_of_shape(command_type, payload, &mut payload_with_path);
                            painting.play_command(command_type, payload);
                            count += 1;
                        });
                        let mut counters = CanvasCounters::default();
                        counters.count_skia_canvas_commands(count);
                        composition.count_canvas(&counters);
                    }
                } else {
                    for_each_canvas_2d_command(&segment.tape, |command_type, payload| {
                        let payload = payload_with_path_of_shape(command_type, payload, &mut payload_with_path);
                        painting.play_command(command_type, payload);
                    });
                }
                if painting.end_reporting_whether_video_frames_were_sampled_on_the_gpu()
                    && !contexts_that_sampled_video_frames.contains(&segment.canvas_id)
                {
                    contexts_that_sampled_video_frames.push(segment.canvas_id);
                }
                context.drew_since_presenting = true;
            }
            if segment.present
                && context.drew_since_presenting
                && raster.try_present_canvas_2d_context(client.0, segment.canvas_id)
            {
                context.drew_since_presenting = false;
                if let Player::Native(player) = &mut context.player {
                    player.presented();
                }
            }
        }
        // The frames stay held only until WebContent releases them, which follows this stream, so the GPU has to have
        // finished sampling them by then.
        if !contexts_that_sampled_video_frames.is_empty() {
            raster.flush_canvas_2d_contexts(client.0, &contexts_that_sampled_video_frames);
        }
        Ok(())
    }

    /// Reads pixels of a 2D canvas that the native player draws straight from its texture, see
    /// `CanvasPlayer::read_back()`. None where the host reads them.
    #[allow(clippy::too_many_arguments)]
    pub fn read_back(
        &mut self,
        client: WebContentClientId,
        raster: &RasterHost,
        canvas_id: CanvasId,
        rect: IntRect,
        alpha_type: Gfx_AlphaType,
        color_space: Web_Bindings_PredefinedColorSpace,
        pixels: &mut [u8],
    ) -> Option<IntSize> {
        let composition = raster.composition()?;
        let context = self.clients.get_mut(&client)?.contexts.get_mut(&canvas_id)?;
        let Player::Native(player) = &mut context.player else {
            return None;
        };
        // Pixels in another color space than that of the canvas are converted by the host.
        if color_space != context.color_space {
            return None;
        }
        player.read_back(composition, rect, alpha_type == Gfx_AlphaType::Unpremultiplied, pixels)
    }

    pub fn forget_client(&mut self, client: WebContentClientId, raster: &RasterHost) {
        self.clients.remove(&client);
        if let Some(composition) = raster.composition() {
            composition.forget_canvas_images(client.0);
        }
    }
}

/// Which player draws a canvas, with wgpu painting, how its pixels differ from those of other surfaces, and its surface.
/// Fails where the native player would draw the canvas but its surface cannot have a texture.
fn choose_player(
    context: &Context,
    mode: PlayerMode,
    painting: &crate::raster_host::Canvas2DPainting<'_>,
    composition: &Rc<GpuComposition>,
) -> Result<(CanvasChoice, CanvasPixels, Rc<PaintingSurface>), Option<Fallback>> {
    let surface = painting.surface().ok_or(None)?;
    let none = CanvasPixels::default();
    if mode == PlayerMode::Skia {
        return Ok((CanvasChoice::SkiaMode, none, surface));
    }
    // The color space of the surface, as the host describes it. Only one whose transfer function is that of sRGB is
    // taken.
    let Some(pixels) = composition.canvas_pixels_of(&surface) else {
        return Ok((CanvasChoice::ColorSpace, none, surface));
    };
    if pixels.opaque != !context.alpha
        || (pixels.to_xyz_d50.is_none() != (context.color_space == Web_Bindings_PredefinedColorSpace::Srgb))
    {
        return Ok((CanvasChoice::ColorSpace, none, surface));
    }
    composition.canvas_texture_for(&surface, pixels).map_err(Some)?;
    let choice = if context.will_read_frequently {
        CanvasChoice::NativeReadFrequently
    } else if pixels.opaque {
        CanvasChoice::NativeOpaque
    } else if pixels.to_xyz_d50.is_some() {
        CanvasChoice::NativeColorSpace
    } else {
        CanvasChoice::Native
    };
    Ok((choice, pixels, surface))
}
