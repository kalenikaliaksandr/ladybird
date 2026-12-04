/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The coverage of the paths that native draws fill and that native clips clip to, made on the CPU by the rasterizer of
//! the renderer, and a cache of it.
//!
//! A path that is drawn again unchanged, under the same matrix up to a move by whole pixels, over the same pixels
//! relative to that move, has the same coverage at the moved place. So the cache keys each coverage on:
//! - what the caller says makes the path: its kind, its data and how it is filled or stroked, as bytes;
//! - the matrix without the whole pixels of its translation, and the fill rule;
//! - the pixels that the coverage holds, relative to those whole pixels.
//!
//! Every coverage is made with the translation cut to its fraction, over the pixels moved back by the whole pixels, and
//! then moved to its place. So a coverage from the cache is the same as one made again.
//!
//! The cache holds at most `CACHE_BUDGET_BYTES` of coverage and keys. When it holds more, the entries used least
//! recently go first, until it holds three quarters of the budget. A coverage larger than a quarter of the budget is not
//! kept. The cache also keeps the fills that made no coverage, so that the caller does not make their paths again.

use compositor_renderer::{
    AffineTransform, Coverage, CoverageOp, FillRule, IntRect, PathElement, PathRasterizer, Point,
};
use libgfx_rust::path::PathVerb;
use libgfx_rust::{FloatPoint, WindingRule};
use std::collections::HashMap;
use std::rc::Rc;
use std::time::{Duration, Instant};

const CACHE_BUDGET_BYTES: usize = 16 << 20;

/// What the cache did.
#[derive(Clone, Copy, Debug, Default)]
pub struct CoverageCounters {
    pub hits: u64,
    /// Hits at another place, which copy the coverage and move it.
    pub moved_hits: u64,
    /// Hits of fills that made no coverage.
    pub failed_hits: u64,
    pub misses: u64,
    /// Fills that the rasterizer refused.
    pub refusals: u64,
    pub evictions: u64,
    /// Time in the rasterizer.
    pub rasterizing: Duration,
    /// The bytes of the coverages that were made.
    pub made_bytes: u64,
}

impl CoverageCounters {
    pub fn add(&mut self, other: &Self) {
        self.hits += other.hits;
        self.moved_hits += other.moved_hits;
        self.failed_hits += other.failed_hits;
        self.misses += other.misses;
        self.refusals += other.refusals;
        self.evictions += other.evictions;
        self.rasterizing += other.rasterizing;
        self.made_bytes += other.made_bytes;
    }

    pub fn to_json(&self) -> String {
        format!(
            "{{\"hits\":{},\"moved_hits\":{},\"failed_hits\":{},\"misses\":{},\"refusals\":{},\"evictions\":{},\
             \"rasterizing_us\":{},\"made_bytes\":{}}}",
            self.hits,
            self.moved_hits,
            self.failed_hits,
            self.misses,
            self.refusals,
            self.evictions,
            self.rasterizing.as_micros(),
            self.made_bytes
        )
    }
}

struct Entry {
    coverage: Result<Rc<Coverage>, CoverageFailure>,
    /// The whole pixels of the translation that the coverage was made for.
    origin: (i32, i32),
    last_use: u64,
    bytes: usize,
}

/// A fill of a path, as `PathCoverages::coverage()` takes it.
pub struct PathFill<'a> {
    /// What makes the path in its own space, as bytes: see the module comment.
    pub key: &'a [u8],
    pub transform: AffineTransform,
    pub fill_rule: FillRule,
    /// The pixels of the target that the coverage holds.
    pub region: IntRect,
}

/// Why `PathCoverages::coverage()` made no coverage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CoverageFailure {
    /// The rasterizer refused the path.
    Refused,
    /// The caller had no path to give, as for a path with a point behind the viewer.
    NoPath,
}

/// How the coverage of a path takes the area of each pixel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sampling {
    /// The area that the edges cut off, which is exact where the winding numbers in a pixel are 0 and one of 1 and -1.
    Area,
    /// The mean of 4 by 4 samples of that area, for a path whose parts can overlap, see
    /// `PathRasterizer::fill_supersampled()`.
    Supersampled,
    /// All or nothing: the pixels whose centers are inside, for a shape that Skia draws without antialiasing, see
    /// `PathRasterizer::fill_aliased()`.
    Aliased,
}

/// The fills of the paths that make one coverage of `PathCoverages::made_coverage()`, all under the transform and over
/// the pixels of its `PathFill`, so that `Coverage::combine()` can join them.
pub struct Fills<'a> {
    rasterizer: &'a mut PathRasterizer,
    transform: AffineTransform,
    clip: IntRect,
}

impl Fills<'_> {
    pub fn fill(
        &mut self,
        elements: impl IntoIterator<Item = PathElement>,
        fill_rule: FillRule,
        sampling: Sampling,
    ) -> Result<Coverage, CoverageFailure> {
        let (transform, clip) = (&self.transform, self.clip);
        let mut coverage = Coverage::new();
        match sampling {
            Sampling::Area => self
                .rasterizer
                .fill(elements, transform, fill_rule, clip, &mut coverage),
            Sampling::Supersampled => {
                self.rasterizer
                    .fill_supersampled(elements, transform, fill_rule, clip, &mut coverage)
            }
            Sampling::Aliased => self
                .rasterizer
                .fill_aliased(elements, transform, fill_rule, clip, &mut coverage),
        }
        .map_err(|_| CoverageFailure::Refused)?;
        Ok(coverage)
    }

    /// The union or the difference of two coverages of these fills, see `Coverage::combine()`.
    pub fn combine(&self, a: &Coverage, b: &Coverage, op: CoverageOp) -> Result<Coverage, CoverageFailure> {
        let mut coverage = Coverage::new();
        // NB: A supersampled fill holds fewer pixels where the clip is very large, and then the clips differ.
        if !coverage.combine(a, b, op) {
            return Err(CoverageFailure::Refused);
        }
        Ok(coverage)
    }
}

pub struct PathCoverages {
    rasterizer: PathRasterizer,
    entries: HashMap<Vec<u8>, Entry>,
    bytes: usize,
    uses: u64,
    /// Where the full key of a lookup is made.
    key: Vec<u8>,
    pub counters: CoverageCounters,
}

impl Default for PathCoverages {
    fn default() -> Self {
        Self {
            rasterizer: PathRasterizer::new(),
            entries: HashMap::new(),
            bytes: 0,
            uses: 0,
            key: Vec::new(),
            counters: CoverageCounters::default(),
        }
    }
}

impl PathCoverages {
    /// The coverage of the fill. `elements` gives the path in its own space, or None where there is none, and is only
    /// called where the cache does not hold the coverage.
    pub fn coverage<I: IntoIterator<Item = PathElement>>(
        &mut self,
        fill: &PathFill<'_>,
        elements: impl FnOnce() -> Option<I>,
    ) -> Result<Rc<Coverage>, CoverageFailure> {
        self.sampled_coverage(fill, || Some((elements()?, Sampling::Area)))
    }

    /// As `coverage()`, where the path also tells how its coverage takes the area of each pixel. The same key must
    /// always give the same sampling.
    pub fn sampled_coverage<I: IntoIterator<Item = PathElement>>(
        &mut self,
        fill: &PathFill<'_>,
        path: impl FnOnce() -> Option<(I, Sampling)>,
    ) -> Result<Rc<Coverage>, CoverageFailure> {
        let fill_rule = fill.fill_rule;
        self.made_coverage(fill, |fills| {
            let (elements, sampling) = path().ok_or(CoverageFailure::NoPath)?;
            fills.fill(elements, fill_rule, sampling)
        })
    }

    /// As `coverage()`, where `make` makes the coverage from fills of paths, which it can join with
    /// `Coverage::combine()`, see `Fills`. The same key must always make the same coverage.
    pub fn made_coverage(
        &mut self,
        fill: &PathFill<'_>,
        make: impl FnOnce(&mut Fills<'_>) -> Result<Coverage, CoverageFailure>,
    ) -> Result<Rc<Coverage>, CoverageFailure> {
        let transform = fill.transform;
        // The whole pixels of the translation, where they fit.
        let whole = |value: f32| {
            let floor = value.floor();
            (floor.abs() < 1e8).then_some(floor as i32)
        };
        let origin = (whole(transform.e).unwrap_or(0), whole(transform.f).unwrap_or(0));
        let fraction = AffineTransform {
            e: transform.e - origin.0 as f32,
            f: transform.f - origin.1 as f32,
            ..transform
        };
        let relative = IntRect::new(
            fill.region.x.wrapping_sub(origin.0),
            fill.region.y.wrapping_sub(origin.1),
            fill.region.width,
            fill.region.height,
        );
        self.key.clear();
        self.key.extend_from_slice(fill.key);
        for value in [fraction.a, fraction.b, fraction.c, fraction.d, fraction.e, fraction.f] {
            self.key.extend_from_slice(&value.to_bits().to_le_bytes());
        }
        self.key.push(fill.fill_rule as u8);
        for value in [relative.x, relative.y, relative.width, relative.height] {
            self.key.extend_from_slice(&value.to_le_bytes());
        }
        self.uses += 1;
        if let Some(entry) = self.entries.get_mut(&self.key) {
            entry.last_use = self.uses;
            self.counters.hits += 1;
            self.counters.failed_hits += u64::from(entry.coverage.is_err());
            let coverage = entry.coverage.clone()?;
            if entry.origin == origin {
                return Ok(coverage);
            }
            self.counters.moved_hits += 1;
            let mut moved = (*coverage).clone();
            moved.set_position(fill.region.x, fill.region.y);
            return Ok(Rc::new(moved));
        }
        self.counters.misses += 1;
        let start = Instant::now();
        let mut fills = Fills {
            rasterizer: &mut self.rasterizer,
            transform: fraction,
            clip: relative,
        };
        let coverage = make(&mut fills).map(|mut coverage| {
            coverage.set_position(fill.region.x, fill.region.y);
            Rc::new(coverage)
        });
        self.counters.rasterizing += start.elapsed();
        if matches!(coverage, Err(CoverageFailure::Refused)) {
            self.counters.refusals += 1;
        }
        let bytes = coverage.as_ref().map_or(0, |coverage| coverage.memory_bytes()) + self.key.len();
        if coverage.is_ok() {
            self.counters.made_bytes += bytes as u64;
        }
        if bytes <= CACHE_BUDGET_BYTES / 4 {
            self.bytes += bytes;
            self.entries.insert(
                self.key.clone(),
                Entry {
                    coverage: coverage.clone(),
                    origin,
                    last_use: self.uses,
                    bytes,
                },
            );
            if self.bytes > CACHE_BUDGET_BYTES {
                self.evict();
            }
        }
        coverage
    }

    /// Drops the entries used least recently, until the cache holds three quarters of its budget.
    fn evict(&mut self) {
        let mut by_use: Vec<(u64, usize)> = self
            .entries
            .values()
            .map(|entry| (entry.last_use, entry.bytes))
            .collect();
        by_use.sort_unstable();
        let mut freed = 0;
        let mut oldest_kept = 0;
        for (last_use, bytes) in by_use {
            if self.bytes - freed <= CACHE_BUDGET_BYTES / 4 * 3 {
                oldest_kept = last_use;
                break;
            }
            freed += bytes;
            oldest_kept = last_use + 1;
        }
        let before = self.entries.len();
        self.entries.retain(|_, entry| entry.last_use >= oldest_kept);
        self.counters.evictions += (before - self.entries.len()) as u64;
        self.bytes = self.entries.values().map(|entry| entry.bytes).sum();
    }

    /// The entries and the bytes that the cache holds.
    pub fn usage(&self) -> (usize, usize) {
        (self.entries.len(), self.bytes)
    }

    pub fn take_counters(&mut self) -> CoverageCounters {
        std::mem::take(&mut self.counters)
    }
}

/// The fill rule of the renderer for a winding rule.
pub fn fill_rule_of(winding_rule: WindingRule) -> FillRule {
    match winding_rule {
        WindingRule::Nonzero => FillRule::NonZero,
        WindingRule::EvenOdd => FillRule::EvenOdd,
    }
}

/// The elements of a path given as its verbs, points and conic weights. A verb without its points ends the path.
pub fn path_elements<'a>(
    verbs: impl IntoIterator<Item = PathVerb> + 'a,
    points: &'a [FloatPoint],
    conic_weights: &'a [f32],
) -> impl Iterator<Item = PathElement> + 'a {
    let point = |p: FloatPoint| Point::new(p.x, p.y);
    let mut next_point = 0;
    let mut next_weight = 0;
    verbs.into_iter().map_while(move |verb| {
        let count = verb.stored_point_count();
        let stored = points.get(next_point..next_point + count)?;
        next_point += count;
        Some(match verb {
            PathVerb::Move => PathElement::MoveTo(point(stored[0])),
            PathVerb::Line => PathElement::LineTo(point(stored[0])),
            PathVerb::Quad => PathElement::QuadTo(point(stored[0]), point(stored[1])),
            PathVerb::Conic => {
                let weight = *conic_weights.get(next_weight)?;
                next_weight += 1;
                PathElement::ConicTo(point(stored[0]), point(stored[1]), weight)
            }
            PathVerb::Cubic => PathElement::CubicTo(point(stored[0]), point(stored[1]), point(stored[2])),
            PathVerb::Close => PathElement::Close,
        })
    })
}

/// A path mapped through a 4x4 matrix with perspective to pixels of the target, for the rasterizer, which only takes
/// affine maps. Lines stay lines under such a map, so their ends are mapped. Curves are cut into lines first, in the
/// space of the path, more of them the larger the curve is in pixels, so that the lines stay within about a tenth of a
/// pixel of the curve. None where a point is not in front of the viewer, which is the case for no point of a curve
/// whose points are all in front of it.
pub fn projected_path(
    elements: impl IntoIterator<Item = PathElement>,
    matrix: &libgfx_rust::FloatMatrix4x4,
) -> Option<Vec<PathElement>> {
    let m = matrix.elements.map(|row| row.map(f64::from));
    let project = |point: Point| -> Option<Point> {
        let (x, y) = (f64::from(point.x), f64::from(point.y));
        let w = m[3][0] * x + m[3][1] * y + m[3][3];
        if w.is_nan() || w <= 1e-4 {
            return None;
        }
        let mapped = Point::new(
            ((m[0][0] * x + m[0][1] * y + m[0][3]) / w) as f32,
            ((m[1][0] * x + m[1][1] * y + m[1][3]) / w) as f32,
        );
        (mapped.x.is_finite() && mapped.y.is_finite()).then_some(mapped)
    };
    let mut out = Vec::new();
    let (mut current, mut start) = (Point::default(), Point::default());
    let curve = |points: &[Point], weight: Option<f32>, out: &mut Vec<PathElement>| -> Option<()> {
        let mapped: Vec<Point> = points.iter().map(|point| project(*point)).collect::<Option<_>>()?;
        let (mut left, mut right) = (f32::INFINITY, f32::NEG_INFINITY);
        let (mut top, mut bottom) = (f32::INFINITY, f32::NEG_INFINITY);
        for point in &mapped {
            (left, right) = (left.min(point.x), right.max(point.x));
            (top, bottom) = (top.min(point.y), bottom.max(point.y));
        }
        let extent = f64::from((right - left).max(bottom - top));
        let lines = (3.1 * extent).sqrt().ceil().clamp(2.0, 256.0) as u32;
        for line in 1..=lines {
            let t = f64::from(line) / f64::from(lines);
            let point = point_on_curve(points, weight, t);
            out.push(PathElement::LineTo(project(point)?));
        }
        Some(())
    };
    for element in elements {
        match element {
            PathElement::MoveTo(point) => {
                out.push(PathElement::MoveTo(project(point)?));
                (current, start) = (point, point);
            }
            PathElement::LineTo(point) => {
                out.push(PathElement::LineTo(project(point)?));
                current = point;
            }
            PathElement::QuadTo(control, end) => {
                curve(&[current, control, end], None, &mut out)?;
                current = end;
            }
            PathElement::ConicTo(control, end, weight) => {
                curve(&[current, control, end], Some(weight), &mut out)?;
                current = end;
            }
            PathElement::CubicTo(first, second, end) => {
                curve(&[current, first, second, end], None, &mut out)?;
                current = end;
            }
            PathElement::Close => {
                out.push(PathElement::Close);
                current = start;
            }
        }
    }
    Some(out)
}

/// The point at t of a quadratic curve, a conic with the weight, or a cubic curve.
fn point_on_curve(points: &[Point], weight: Option<f32>, t: f64) -> Point {
    let p: Vec<(f64, f64)> = points
        .iter()
        .map(|point| (f64::from(point.x), f64::from(point.y)))
        .collect();
    let u = 1.0 - t;
    let (x, y) = match (p.len(), weight) {
        (3, weight) => {
            let w = weight.map_or(1.0, f64::from);
            let (a, b, c) = (u * u, 2.0 * u * t * w, t * t);
            let d = a + b + c;
            (
                (a * p[0].0 + b * p[1].0 + c * p[2].0) / d,
                (a * p[0].1 + b * p[1].1 + c * p[2].1) / d,
            )
        }
        _ => {
            let (a, b, c, d) = (u * u * u, 3.0 * u * u * t, 3.0 * u * t * t, t * t * t);
            (
                a * p[0].0 + b * p[1].0 + c * p[2].0 + d * p[3].0,
                a * p[0].1 + b * p[1].1 + c * p[2].1 + d * p[3].1,
            )
        }
    };
    Point::new(x as f32, y as f32)
}

/// Appends the bytes of the verbs, points and weights of a path to a key.
pub fn push_path_key(key: &mut Vec<u8>, verbs: &[PathVerb], points: &[FloatPoint], conic_weights: &[f32]) {
    key.extend_from_slice(&(verbs.len() as u32).to_le_bytes());
    key.extend(verbs.iter().map(|verb| *verb as u8));
    for point in points {
        key.extend_from_slice(&point.x.to_bits().to_le_bytes());
        key.extend_from_slice(&point.y.to_bits().to_le_bytes());
    }
    for weight in conic_weights {
        key.extend_from_slice(&weight.to_bits().to_le_bytes());
    }
}

/// Appends the bits of each float to a key.
pub fn push_floats_key(key: &mut Vec<u8>, values: &[f32]) {
    for value in values {
        key.extend_from_slice(&value.to_bits().to_le_bytes());
    }
}
