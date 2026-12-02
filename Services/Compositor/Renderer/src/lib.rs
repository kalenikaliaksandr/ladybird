/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The GPU renderer of the Compositor.

pub mod device;
mod draw;
mod instance;
mod renderer;

pub use draw::{BlendMode, Color, CornerRadii, CornerRadius, Draw, Filter, IntRect, Rect, Transform};
pub use renderer::{ReadbackError, Renderer, TEXTURE_FORMAT, Texture};
pub use wgpu;
