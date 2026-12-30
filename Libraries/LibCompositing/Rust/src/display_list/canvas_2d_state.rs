/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use libgfx_rust::{AffineTransform, WindingRule};

#[derive(Clone, Default)]
pub struct CanvasStateStack {
    pub(super) matrix: AffineTransform,
    clips: Vec<ClipOfState>,
    saved_states: Vec<SavedState>,
}

#[derive(Clone, PartialEq)]
pub struct ClipOfState {
    matrix: AffineTransform,
    pub(super) path_bytes: Box<[u8]>,
    pub(super) winding_rule: WindingRule,
}

#[derive(Clone)]
struct SavedState {
    matrix: AffineTransform,
    clip_count: usize,
}

pub enum CanvasStateStep<'a> {
    SetMatrix(AffineTransform),
    Clip(&'a ClipOfState),
    Save,
}

impl CanvasStateStack {
    pub fn set_matrix(&mut self, matrix: AffineTransform) {
        self.matrix = matrix;
    }

    pub fn save(&mut self) {
        self.saved_states.push(SavedState {
            matrix: self.matrix,
            clip_count: self.clips.len(),
        });
    }

    pub fn restore(&mut self) -> bool {
        let Some(saved) = self.saved_states.pop() else {
            return false;
        };
        self.matrix = saved.matrix;
        self.clips.truncate(saved.clip_count);
        true
    }

    pub fn is_clipped(&self) -> bool {
        !self.clips.is_empty()
    }

    pub(super) fn save_count(&self) -> usize {
        self.saved_states.len()
    }

    pub fn clip(&mut self, path_bytes: &[u8], winding_rule: WindingRule) -> bool {
        // A script may set the same clip every frame without a matching restore.
        let clip = ClipOfState {
            matrix: self.matrix,
            path_bytes: path_bytes.into(),
            winding_rule,
        };
        if self.clips.contains(&clip) {
            return false;
        }
        self.clips.push(clip);
        true
    }

    pub fn for_each_step(&self, mut step: impl FnMut(CanvasStateStep<'_>)) {
        let mut matrix = AffineTransform::identity();
        let mut count = 0;
        let current = SavedState {
            matrix: self.matrix,
            clip_count: self.clips.len(),
        };
        for (index, saved) in self.saved_states.iter().chain([&current]).enumerate() {
            for clip in &self.clips[count..saved.clip_count] {
                if matrix != clip.matrix {
                    matrix = clip.matrix;
                    step(CanvasStateStep::SetMatrix(matrix));
                }
                step(CanvasStateStep::Clip(clip));
            }
            if matrix != saved.matrix {
                matrix = saved.matrix;
                step(CanvasStateStep::SetMatrix(matrix));
            }
            count = saved.clip_count;
            if index < self.saved_states.len() {
                step(CanvasStateStep::Save);
            }
        }
    }
}
