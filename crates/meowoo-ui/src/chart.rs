//! Smooth cubic-bezier real-time traffic curves built on Rune's native vector `Shape`.

#[cfg(test)]
use std::cell::Cell;

use crate::layout::{ElementExt, card_row, stack, styled_text};
use meowoo_model::format::{format_bytes_parts, format_rate};
use meowoo_model::{SplitBucket, UsageCurveSeries};
use rune::{Color, El, LineCap, Shape, Transition, canvas, col, el, row};
use std::f32::consts::{FRAC_PI_2, PI, TAU};

use crate::theme::{Palette, mono, motion, sans};

/// Target polyline density across the 640pt Overview chart width for smooth stroke curves.
/// At 60 samples (10.8pt spacing) this subdivides each cubic segment 3× (178 pts, ~3.6pt spacing);
/// at 300 samples (2.14pt spacing) raw points are already denser than 3pt so no extra subdivision
/// is emitted.
const OVERVIEW_STROKE_TARGET_PTS: usize = 180;

/// Maximum vertex count for translucent area-fill envelopes on the 640pt Overview chart.
/// Keeps Rune's per-frame ear-clipping triangulation bounded even under maximally noisy 300-point
/// 5-minute traffic histories while staying hidden beneath the 1.8pt stroke.
const OVERVIEW_FILL_MAX_PTS: usize = 96;

/// Base Ramer-Douglas-Peucker simplification tolerance (in viewBox points) for area-fill envelopes.
const OVERVIEW_FILL_RDP_EPSILON: f32 = 0.75;

/// Number of vertical fade slices for single-color area fills.
const OVERVIEW_SINGLE_V_SLICES: usize = 12;

/// Minimum vertical height (in viewBox points) required before emitting a fade-band fill polygon.
const MIN_BAND_HEIGHT: f32 = 0.25;

#[cfg(test)]
thread_local! {
    static TRAFFIC_CHART_BUILDS: Cell<usize> = const { Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn reset_traffic_chart_build_count() {
    TRAFFIC_CHART_BUILDS.with(|c| c.set(0));
}

#[cfg(test)]
pub(crate) fn traffic_chart_build_count() -> usize {
    TRAFFIC_CHART_BUILDS.with(Cell::get)
}

pub(crate) fn history_tail<'a>(
    history: &'a std::collections::VecDeque<u64>,
    buf: &'a mut [u64],
) -> &'a [u64] {
    let len = history.len().min(buf.len());
    let (first, second) = history.as_slices();
    let tail = if second.is_empty() { first } else { second };
    if len <= tail.len() {
        return &tail[tail.len() - len..];
    }
    let prefix = len - second.len();
    buf[..prefix].copy_from_slice(&first[first.len() - prefix..]);
    buf[prefix..len].copy_from_slice(second);
    &buf[..len]
}

/// Full 176pt Overview real-time traffic chart (Proxy base + Direct stacked area + grid + axis labels).
pub fn proxy_direct_stacked_chart(proxy: &[u64], direct: &[u64], p: &Palette) -> El {
    #[cfg(test)]
    TRAFFIC_CHART_BUILDS.with(|c| c.set(c.get() + 1));

    let (shape, nice_step) = build_proxy_direct_stacked_shape(proxy, direct, p);

    Axis::Rate.row(shape, nice_step, p).instant_changes()
}

enum Axis {
    Rate,
    Buckets,
    Projection,
}

impl Axis {
    fn row(&self, shape: Shape, step: f64, p: &Palette) -> El {
        let (height, width, pad) = match self {
            Self::Rate => (176.0, 42.0, 6.0),
            Self::Buckets => (BAR_PLOT.height, 42.0, 4.0),
            Self::Projection => (LINE_PLOT.height, 46.0, 6.0),
        };
        let labels = (0..=3).rev().map(|k| {
            let value = (step * k as f64) as u64;
            styled_text(self.label(value), mono(10.0, 400.0), p.ink3)
        });
        let axis = col()
            .w(width)
            .h_full()
            .py(pad)
            .justify_between()
            .items_end()
            .children(labels);
        let chart = match self {
            Self::Projection => animated_canvas(shape),
            _ => canvas(shape),
        };
        card_row(8.0)
            .h(height)
            .child(chart.flexible().h_full())
            .child(axis)
    }

    fn label(&self, value: u64) -> String {
        if value == 0 {
            return "0".into();
        }
        let (mut number, unit) = match self {
            Self::Rate => format_rate(value),
            Self::Buckets | Self::Projection => format_bytes_parts(value),
        };
        if !matches!(self, Self::Rate)
            && let Some(short) = number
                .strip_suffix(".00")
                .or_else(|| number.strip_suffix(".0"))
        {
            number.truncate(short.len());
        }
        number.push(unit.chars().next().unwrap_or('B'));
        number
    }
}

struct Plot {
    width: f32,
    height: f32,
    pad_top: f32,
    baseline: f32,
}

const LINE_PLOT: Plot = Plot {
    width: 640.0,
    height: 148.0,
    pad_top: 12.0,
    baseline: 140.0,
};
const BAR_PLOT: Plot = Plot {
    width: 560.0,
    height: 168.0,
    pad_top: 10.0,
    baseline: 162.0,
};

impl Plot {
    fn y(&self, v: u64, top: f64) -> f32 {
        let ratio = (v as f64 / top).clamp(0.0, 1.0) as f32;
        self.baseline - ratio * (self.baseline - self.pad_top)
    }

    fn grid(&self, step: f64, top: f64, p: &Palette) -> Shape {
        let mut shape = Shape::new().view_box(self.width, self.height);
        for k in 0..=3 {
            let y = self.y((step * k as f64) as u64, top);
            let c = if k == 0 { p.line2 } else { p.line };
            shape = shape.line([0.0, y], [self.width, y], 1.0, LineCap::Butt, c);
        }
        shape
    }
}

fn build_proxy_direct_stacked_shape(proxy: &[u64], direct: &[u64], p: &Palette) -> (Shape, f64) {
    let n = proxy.len().max(direct.len()).max(2);
    let sample = |series: &[u64], i: usize| series.get(i).copied().unwrap_or(0);
    let total = |i| sample(proxy, i).saturating_add(sample(direct, i));
    let max_val = (0..n).map(total).max().unwrap_or(0).max(1024);

    let raw_step = (max_val as f64 * 1.15) / 3.0;
    let mag = 10f64.powf(raw_step.log10().floor());
    let nice_step = (raw_step / mag).ceil() * mag;
    let top = (nice_step * 3.0).max(3.0);

    let baseline = LINE_PLOT.baseline;
    let pad_top = LINE_PLOT.pad_top;
    let mut shape = LINE_PLOT.grid(nice_step, top, p);
    let samples = (0..n).map(|i| {
        let x = (i as f32 / (n - 1) as f32) * LINE_PLOT.width;
        [
            x,
            LINE_PLOT.y(sample(proxy, i), top),
            LINE_PLOT.y(total(i), top),
        ]
    });
    let [curve_proxy, curve_total] =
        smooth_curves(samples, OVERVIEW_STROKE_TARGET_PTS, |proxy, total| {
            let proxy = proxy.clamp(pad_top, baseline);
            [proxy, total.clamp(pad_top, proxy)]
        });
    let last_p = curve_proxy[curve_proxy.len() - 1];
    let last_t = curve_total[curve_total.len() - 1];

    let fill_proxy = simplify_fill_curve(
        &curve_proxy,
        OVERVIEW_FILL_RDP_EPSILON,
        OVERVIEW_FILL_MAX_PTS,
    );
    let direct_fill = p.up.alpha(if p.dark { 0.08 } else { 0.10 });
    shape = push_stacked_band_fills(shape, &curve_total, &curve_proxy, direct_fill);
    let fill = p.accent_fill.alpha(if p.dark { 0.012 } else { 0.018 });
    shape = fade(shape, &fill_proxy, baseline, OVERVIEW_SINGLE_V_SLICES, fill);
    shape = shape.stroke(curve_total, 1.35, p.up.alpha(0.92));
    shape = shape.stroke(curve_proxy, 1.85, p.accent_fill);

    shape = hairline(shape, last_t, p.accent.alpha(0.35));
    if (last_p[1] - last_t[1]) >= 2.0 {
        shape = shape.fill(circle_poly(last_t, 2.8, 12), p.up);
    }
    shape = shape
        .fill(circle_poly(last_p, 6.2, 16), p.accent.alpha(0.18))
        .fill(circle_poly(last_p, 3.2, 16), p.accent_2);

    (shape, nice_step)
}

fn active_runs(
    len: usize,
    active: impl Fn(usize) -> bool,
) -> impl Iterator<Item = std::ops::Range<usize>> {
    let mut indices = 0..len;
    std::iter::from_fn(move || {
        let start = indices.find(|&i| active(i))?;
        let end = indices.find(|&i| !active(i)).unwrap_or(len);
        Some(start..end)
    })
}

/// Sample both curves at the same indices and split at pinches before triangulating.
fn push_stacked_band_fills(
    mut shape: Shape,
    upper: &[[f32; 2]],
    lower: &[[f32; 2]],
    color: Color,
) -> Shape {
    let len = upper.len().min(lower.len());
    if len < 2 {
        return shape;
    }
    let count = len.min(OVERVIEW_FILL_MAX_PTS);
    let index = |i: usize| i * (len - 1) / (count - 1);
    let active = |i| lower[index(i)][1] - upper[index(i)][1] >= MIN_BAND_HEIGHT;
    for run in active_runs(count, active) {
        let lo = run.start.saturating_sub(1);
        let hi = run.end.min(count - 1);
        let mut poly = Vec::with_capacity((hi - lo + 1) * 2);
        poly.extend((lo..=hi).map(|i| upper[index(i)]));
        for i in (lo..=hi).rev() {
            let pt = lower[index(i)];
            let same =
                |prev: &[f32; 2]| (prev[0] - pt[0]).abs() < 1e-3 && (prev[1] - pt[1]).abs() < 1e-3;
            if !(poly.last().is_some_and(same) || i == lo && same(&poly[0])) {
                poly.push(pt);
            }
        }
        shape = shape.fill(poly, color);
    }
    shape
}

/// Compact 84pt Rune vector usage ring used on the Overview Subscription Usage card.
pub fn usage_ring_chart(
    usage_pct: Option<f64>,
    ring_color: Color,
    center_label: String,
    sub_label: &str,
    p: &Palette,
) -> El {
    let ring = Ring {
        size: 84.0,
        inner: 28.5,
        outer: 38.0,
    };
    let mut shape = ring.track(28, p);
    if let Some(pct) = usage_pct {
        let ratio = (pct / 100.0).clamp(0.0, 1.0) as f32;
        if ratio >= 0.995 {
            shape = ring.full(shape, 32, ring_color);
        } else if ratio > 0.005 {
            let steps = ((ratio * 64.0).ceil() as usize).max(6);
            shape = shape.fill(
                ring.arc(-FRAC_PI_2, -FRAC_PI_2 + ratio * TAU, steps),
                ring_color,
            );
        }
    }
    ring.view(shape, center_label, sub_label, (15.0, 9.5), p)
        .key("ov-usage-ring")
}

/// Compact 34pt sparkline used in the menubar flyout hero card.
pub fn mini_sparkline(down: &[u64], up: &[u64], p: &Palette) -> El {
    let [down, up] = [down, up].map(|samples| &samples[samples.len().saturating_sub(40)..]);
    let n = down.len().max(2);
    let top = down.iter().chain(up).copied().max().unwrap_or(0).max(1024) as f64 * 1.15;
    let y = |samples: &[u64], i: usize| {
        let value = samples.get(i).copied().unwrap_or(0);
        32.0 - (value as f64 / top) as f32 * 28.0
    };
    let samples = (0..n).map(|i| [(i as f32 / (n - 1) as f32) * 284.0, y(down, i), y(up, i)]);
    let [dense_d, dense_u] = smooth_curves(samples, 100, clamp_sparkline);
    let fill_d = simplify_fill_curve(&dense_d, 0.5, 64);
    let fill = p.accent_fill.alpha(if p.dark { 0.020 } else { 0.032 });
    let shape = fade(Shape::new().view_box(284.0, 34.0), &fill_d, 33.0, 6, fill)
        .stroke(dense_u, 1.1, p.up.alpha(0.8))
        .stroke(dense_d, 1.5, p.accent_fill);

    el().w_full().h(34.0).child(canvas(shape).w_full().h_full())
}

/// Target amplitude (in viewBox points) for one channel of the 176pt Overview live waveform.
///
/// Maps real-time throughput logarithmically so light browsing feels gently alive, heavy transfers
/// swell cleanly inside the 176pt stage without clipping, and stopped states settle to a calm line.
#[must_use]
pub fn target_traffic_wave_amplitude(throughput_bps: u64, active: bool, floor_amp: f32) -> f32 {
    if !active {
        return 0.7;
    }
    let floor = floor_amp.max(0.7);
    if throughput_bps == 0 {
        return floor;
    }
    let log_scale = (1.0 + throughput_bps as f64 / 4096.0).log10() as f32;
    (floor + log_scale * 13.8).clamp(floor, 64.0)
}

/// Full 176pt Overview dual-channel kinetic horizon waveform (`代理` Iris Indigo + `直连` Mint).
pub fn traffic_live_waveform(
    phase: f32,
    proxy_amp: f32,
    direct_amp: f32,
    active: bool,
    p: &Palette,
) -> El {
    let shape = build_traffic_live_waveform_shape(phase, proxy_amp, direct_amp, active, p);
    el().w_full()
        .h(176.0)
        .live_value()
        .child(canvas(shape).w_full().h_full())
}

fn build_traffic_live_waveform_shape(
    phase: f32,
    proxy_amp: f32,
    direct_amp: f32,
    active: bool,
    p: &Palette,
) -> Shape {
    const VB_W: f32 = 640.0;
    const VB_H: f32 = 176.0;
    const SAMPLES: usize = 96;
    let mid_y = VB_H * 0.52;
    let amplitude = |value: f32, max, fallback| {
        if value.is_finite() {
            value.clamp(0.5, max)
        } else {
            fallback
        }
    };
    let p_amp = amplitude(proxy_amp, 66.0, 7.0);
    let d_amp = amplitude(direct_amp, 58.0, 2.0);
    let [mut proxy_pts, mut proxy_echo_pts, mut direct_pts] =
        std::array::from_fn(|_| Vec::with_capacity(SAMPLES + 1));

    for i in 0..=SAMPLES {
        let norm = i as f32 / SAMPLES as f32;
        let x = norm * VB_W;
        let sin_env = (norm * PI).sin().max(0.0);
        let env_p = sin_env.powf(0.85);
        let env_d = sin_env.powf(0.95);

        let y_proxy = mid_y
            + ((norm * 7.6 + phase * 1.45).sin() * 0.70
                + (norm * 14.8 - phase * 0.85).sin() * 0.24
                + (norm * 3.8 + phase * 0.45).cos() * 0.14)
                * p_amp
                * env_p;

        let y_echo = mid_y
            + ((norm * 7.6 + phase * 1.45 - 0.55).sin() * 0.55
                + (norm * 11.4 - phase * 0.70).cos() * 0.22)
                * (p_amp * 0.68)
                * sin_env;

        let y_direct = mid_y
            + ((norm * 9.8 - phase * 1.15).sin() * 0.68 + (norm * 5.2 + phase * 0.65).cos() * 0.30)
                * d_amp
                * env_d;

        proxy_pts.push([x, y_proxy.clamp(10.0, VB_H - 10.0)]);
        proxy_echo_pts.push([x, y_echo.clamp(10.0, VB_H - 10.0)]);
        direct_pts.push([x, y_direct.clamp(10.0, VB_H - 10.0)]);
    }

    let guide_color = p.line.alpha(if p.dark { 0.45 } else { 0.55 });
    let mut shape = Shape::new().view_box(VB_W, VB_H);
    for y in [mid_y - 46.0, mid_y + 46.0] {
        shape = shape.line([0.0, y], [VB_W, y], 1.0, LineCap::Butt, guide_color);
    }
    shape = shape.line([0.0, mid_y], [VB_W, mid_y], 1.0, LineCap::Butt, p.line);

    if active && d_amp > 2.0 {
        let direct_wash = p.up.alpha(if p.dark { 0.10 } else { 0.08 });
        shape = push_wave_lobe_fills(shape, &direct_pts, mid_y, direct_wash);
    }

    if active && p_amp > 1.5 {
        let proxy_wash = p.accent_fill.alpha(if p.dark { 0.16 } else { 0.12 });
        shape = push_wave_lobe_fills(shape, &proxy_pts, mid_y, proxy_wash);
    }

    let ink = |live, stopped| if active { live } else { p.ink3.alpha(stopped) };
    let direct = p.up.alpha(if p.dark { 0.78 } else { 0.82 });
    let echo = p.accent_fill.alpha(if p.dark { 0.30 } else { 0.26 });
    shape
        .stroke(direct_pts, 1.4, ink(direct, 0.24))
        .stroke(proxy_echo_pts, 1.0, ink(echo, 0.16))
        .stroke(proxy_pts, 2.0, ink(p.accent_fill, 0.45))
}

/// Splits a wave polyline at `mid_y` crossings so each filled lobe is a strictly simple polygon.
fn push_wave_lobe_fills(mut shape: Shape, pts: &[[f32; 2]], mid_y: f32, color: Color) -> Shape {
    // Between the two crossings the vertices are a contiguous slice of the stroke.
    let fill =
        |shape: Shape, points: &[[f32; 2]], left: Option<[f32; 2]>, right: Option<[f32; 2]>| {
            if let (Some(a), [pt], Some(b)) = (left, points, right) {
                return shape.fill(vec![a, *pt, b], color);
            }
            if points.len() + left.as_slice().len() + right.as_slice().len() < 3 {
                return shape;
            }
            let project = |pt: [f32; 2]| ((pt[1] - mid_y).abs() > 1e-3).then_some([pt[0], mid_y]);
            let left = left.or_else(|| project(points[0]));
            let right = right.or_else(|| project(points[points.len() - 1]));
            shape.fill([left.as_slice(), points, right.as_slice()].concat(), color)
        };
    let mut active = pts.iter().enumerate().filter_map(|(i, pt)| {
        let dy = pt[1] - mid_y;
        if dy.abs() < 0.05 {
            None
        } else {
            Some((i, dy > 0.0))
        }
    });
    let Some((mut last, mut positive)) = active.next() else {
        return shape;
    };
    let mut start = last.saturating_sub(1);
    let mut left = None;
    // One near-axis point can join two samples. A flat edge always breaks the lobe.
    for (i, next_positive) in active {
        if positive != next_positive || i > last + 2 {
            let (end, next, cross) = if i == last + 1 {
                (last, i, Some(intersect_y(pts[last], pts[i], mid_y)))
            } else {
                (last + 1, i - 1, None)
            };
            shape = fill(shape, &pts[start..=end], left, cross);
            start = next;
            left = cross;
            positive = next_positive;
        }
        last = i;
    }
    fill(shape, &pts[start..pts.len().min(last + 2)], left, None)
}

/// Computes cubic subdivision steps per input segment to stay near `target_pts` without
/// oversampling already-dense series (such as 300-point 5-minute histories).
fn adaptive_steps_per_seg(point_count: usize, target_pts: usize) -> usize {
    target_pts
        .checked_div(point_count.saturating_sub(1))
        .unwrap_or(1)
        .clamp(1, 4)
}

fn clamp_sparkline(down: f32, up: f32) -> [f32; 2] {
    [down.clamp(4.0, 32.0), up.clamp(4.0, 32.0)]
}

/// Interpolate both curves together, reusing the tangent at each shared endpoint.
fn smooth_curves(
    mut samples: impl ExactSizeIterator<Item = [f32; 3]>,
    target: usize,
    clamp: impl Fn(f32, f32) -> [f32; 2],
) -> [Vec<[f32; 2]>; 2] {
    let steps_per_seg = adaptive_steps_per_seg(samples.len(), target);
    let Some(mut p1) = samples.next() else {
        return [Vec::new(), Vec::new()];
    };
    let mut curves = std::array::from_fn(|_| Vec::with_capacity(samples.len() * steps_per_seg + 1));
    let mut emit = |[x, a, b]: [f32; 3]| {
        let [a, b] = clamp(a, b);
        curves[0].push([x, a]);
        curves[1].push([x, b]);
    };
    if steps_per_seg == 1 {
        emit(p1);
        samples.for_each(emit);
        return curves;
    }
    let mut samples = samples.peekable();
    let tangent = |a: [f32; 3], b: [f32; 3]| [0, 1, 2].map(|k| (b[k] - a[k]) * 0.18);
    let mut slope = tangent(p1, samples.peek().copied().unwrap_or(p1));
    while let Some(p2) = samples.next() {
        let p3 = samples.peek().copied().unwrap_or(p2);
        let c1 = [0, 1, 2].map(|k| p1[k] + slope[k]);
        slope = tangent(p1, p3);
        let c2 = [0, 1, 2].map(|k| p2[k] - slope[k]);
        for s in 0..steps_per_seg {
            let t = s as f32 / steps_per_seg as f32;
            let u = 1.0 - t;
            emit(std::array::from_fn(|k| {
                u * u * u * p1[k]
                    + 3.0 * u * u * t * c1[k]
                    + 3.0 * u * t * t * c2[k]
                    + t * t * t * p2[k]
            }));
        }
        p1 = p2;
    }
    emit(p1);
    curves
}

/// Simplifies an x-monotone curve for translucent area fills using peak-preserving
/// Ramer-Douglas-Peucker simplification while capping the final vertex count to `max_pts`.
fn simplify_fill_curve(pts: &[[f32; 2]], base_epsilon: f32, max_pts: usize) -> Vec<[f32; 2]> {
    if pts.len() <= 3 || max_pts < 3 {
        return pts.to_vec();
    }
    let mut eps = base_epsilon.max(0.1);
    let mut out = Vec::new();
    let mut stack = Vec::new();
    loop {
        let mut smallest_split = f32::INFINITY;
        out.clear();
        out.push(pts[0]);
        // Left-first traversal means the next segment always starts at the last emitted point.
        let mut start = 0;
        let mut end = pts.len() - 1;
        let threshold = eps * eps;
        loop {
            let mut best = threshold;
            let mut split = None;
            let distance = |pt| point_segment_dist_sq(pt, pts[start], pts[end]);
            // Seed the maximum with the short prefix, then scan full blocks in point order.
            let (prefix, blocks) = pts[start + 1..end].as_rchunks::<4>();
            for (i, &pt) in prefix.iter().enumerate() {
                let d = distance(pt);
                if d > best {
                    best = d;
                    split = Some(start + 1 + i);
                }
            }
            for (index, block) in blocks.iter().enumerate() {
                let distances: [f32; 4] = std::array::from_fn(|i| distance(block[i]));
                if !distances.iter().any(|&d| d > best) {
                    continue;
                }
                for (i, d) in distances.into_iter().enumerate() {
                    if d > best {
                        best = d;
                        split = Some(start + 1 + prefix.len() + index * 4 + i);
                    }
                }
            }
            if let Some(mid) = split {
                stack.push(end);
                end = mid;
                smallest_split = smallest_split.min(best);
                // Every pending segment contributes at least one more endpoint.
                if eps < 32.0 && out.len() + stack.len() >= max_pts {
                    break;
                }
            } else {
                out.push(pts[end]);
                start = end;
                let Some(next) = stack.pop() else {
                    break;
                };
                end = next;
            }
        }
        if stack.is_empty() && out.len() <= max_pts {
            return out;
        }
        if eps >= 32.0 {
            break;
        }
        stack.clear();
        // Lower tolerances retain every split seen so far and cannot meet the cap.
        while eps < 32.0 && eps * eps < smallest_split {
            eps *= 1.5;
        }
    }
    let last = out.len() - 1;
    for i in 0..max_pts {
        out[i] = out[i * last / (max_pts - 1)];
    }
    out.truncate(max_pts);
    out
}

fn point_segment_dist_sq(p: [f32; 2], a: [f32; 2], b: [f32; 2]) -> f32 {
    let dx = b[0] - a[0];
    let dy = b[1] - a[1];
    let len_sq = dx * dx + dy * dy;
    if len_sq <= 1e-12 {
        let ex = p[0] - a[0];
        let ey = p[1] - a[1];
        return ex * ex + ey * ey;
    }
    let t = (((p[0] - a[0]) * dx + (p[1] - a[1]) * dy) / len_sq).clamp(0.0, 1.0);
    let proj_x = a[0] + t * dx;
    let proj_y = a[1] + t * dy;
    let ex = p[0] - proj_x;
    let ey = p[1] - proj_y;
    ex * ex + ey * ey
}

fn fade(mut shape: Shape, pts: &[[f32; 2]], baseline: f32, slices: usize, color: Color) -> Shape {
    let min = pts.iter().map(|pt| pt[1]).fold(baseline, f32::min);
    for s in 1..=slices {
        let cut = min + (s as f32 / slices as f32) * (baseline - min);
        shape = push_fade_band_fills(shape, pts, cut, color);
    }
    shape
}

fn push_fade_band_fills(mut shape: Shape, pts: &[[f32; 2]], y_cut: f32, color: Color) -> Shape {
    if pts.len() < 2 {
        return shape;
    }
    for run in active_runs(pts.len(), |i| pts[i][1] < y_cut) {
        let band = &pts[run.clone()];
        if !band.iter().any(|pt| y_cut - pt[1] >= MIN_BAND_HEIGHT) {
            continue;
        }
        let first = pts[run.start];
        let last = pts[run.end - 1];
        let mut poly = Vec::with_capacity(run.len() + 2);
        poly.push(if run.start == 0 {
            [first[0], y_cut]
        } else {
            intersect_y(pts[run.start - 1], first, y_cut)
        });
        poly.extend_from_slice(band);
        if let Some(&next) = pts.get(run.end) {
            let cross = intersect_y(last, next, y_cut);
            if (last[0] - cross[0]).abs() > 1e-3 || (last[1] - cross[1]).abs() > 1e-3 {
                poly.push(cross);
            }
        } else {
            poly.push([last[0], y_cut]);
        }
        shape = shape.fill(poly, color);
    }
    shape
}

fn intersect_y(a: [f32; 2], b: [f32; 2], y_cut: f32) -> [f32; 2] {
    let dy = b[1] - a[1];
    if dy.abs() <= 1e-6 {
        return [b[0], y_cut];
    }
    let t = ((y_cut - a[1]) / dy).clamp(0.0, 1.0);
    [a[0] + (b[0] - a[0]) * t, y_cut]
}

fn hairline(shape: Shape, point: [f32; 2], color: Color) -> Shape {
    let foot = [point[0], LINE_PLOT.baseline];
    shape.line(point, foot, 1.0, LineCap::Butt, color)
}

fn circle_poly(center: [f32; 2], radius: f32, steps: usize) -> Vec<[f32; 2]> {
    (0..steps)
        .map(|i| {
            let a = (i as f32 / steps as f32) * TAU;
            [center[0] + radius * a.cos(), center[1] + radius * a.sin()]
        })
        .collect()
}

fn nice_three_step_top(max_val: u64, min_floor: u64) -> (f64, f64) {
    const GIB: f64 = 1_073_741_824.0;
    const MIB: f64 = 1_048_576.0;
    const KIB: f64 = 1_024.0;

    let raw_max = max_val.max(min_floor) as f64;
    let unit = [GIB, MIB, KIB]
        .into_iter()
        .find(|&unit| raw_max >= unit)
        .unwrap_or(1.0);

    let raw_step_units = (raw_max / unit * 1.10) / 3.0;
    let mag = 10f64.powf(raw_step_units.max(1e-6).log10().floor());
    let norm = raw_step_units / mag;
    let nice_norm = [1.0, 1.5, 2.0, 2.5, 4.0, 5.0]
        .into_iter()
        .find(|&step| norm <= step)
        .unwrap_or(10.0);
    let nice_step = (nice_norm * mag) * unit;
    let top = (nice_step * 3.0).max(3.0);
    (nice_step, top)
}

enum Guide {
    Quota,
    Forecast,
    Anchor,
}

impl Guide {
    fn draw(self, mut shape: Shape, a: [f32; 2], b: [f32; 2], color: Color) -> Shape {
        let (dash, gap, width, cap) = match self {
            Self::Quota => (7.0, 4.5, 1.35, LineCap::Butt),
            Self::Forecast => (6.0, 4.5, 1.75, LineCap::Round),
            Self::Anchor => (3.0, 3.0, 1.0, LineCap::Butt),
        };
        let dx = b[0] - a[0];
        let dy = b[1] - a[1];
        let dist = (dx * dx + dy * dy).sqrt();
        if dist < 0.5 {
            return shape;
        }
        let ux = dx / dist;
        let uy = dy / dist;
        let at = |pos| [a[0] + ux * pos, a[1] + uy * pos];
        let mut pos = 0.0;
        while pos < dist {
            shape = shape.line(at(pos), at((pos + dash).min(dist)), width, cap, color);
            pos += dash + gap;
        }
        shape
    }
}

/// Builds a rectangle polygon with optional subtle rounded top corners.
fn bar_rect_poly(x0: f32, y_top: f32, x1: f32, y_bot: f32, round_top: bool) -> Vec<[f32; 2]> {
    let h = (y_bot - y_top).max(0.0);
    let w = (x1 - x0).max(0.0);
    let r = if round_top {
        (w * 0.2).min(4.0).min(h * 0.45)
    } else {
        0.0
    };
    if r <= 0.4 {
        vec![[x0, y_top], [x1, y_top], [x1, y_bot], [x0, y_bot]]
    } else {
        vec![
            [x0, y_bot],
            [x0, y_top + r],
            [x0 + r * 0.35, y_top + r * 0.35],
            [x0 + r, y_top],
            [x1 - r, y_top],
            [x1 - r * 0.35, y_top + r * 0.35],
            [x1, y_top + r],
            [x1, y_bot],
        ]
    }
}

/// Rune native vector stacked bar chart for proxy + direct traffic per time bucket.
pub fn split_stacked_bar_chart(buckets: &[SplitBucket], p: &Palette) -> El {
    let n = buckets.len().max(1);
    let max_bucket = buckets
        .iter()
        .map(|b| b.proxy_bytes.saturating_add(b.direct_bytes))
        .max()
        .unwrap_or(0);
    let (nice_step, top) = nice_three_step_top(max_bucket, 1_048_576);

    let py = |v| BAR_PLOT.y(v, top);
    let baseline = BAR_PLOT.baseline;
    let mut shape = BAR_PLOT.grid(nice_step, top, p);
    let slot_w = BAR_PLOT.width / n as f32;
    let bar_w = (slot_w * 0.44).clamp(10.0, 34.0);
    for (idx, b) in buckets.iter().enumerate() {
        let cx = (idx as f32 + 0.5) * slot_w;
        let x0 = cx - bar_w * 0.5;
        let x1 = cx + bar_w * 0.5;
        let proxy_top = py(b.proxy_bytes);
        let total_top = py(b.proxy_bytes.saturating_add(b.direct_bytes));

        let rect = |top, bottom, round| bar_rect_poly(x0, top, x1, bottom, round);
        let has_direct = b.direct_bytes > 0 && (proxy_top - total_top) >= 0.8;
        if b.proxy_bytes > 0 && (baseline - proxy_top) >= 0.8 {
            shape = shape.fill(rect(proxy_top, baseline, !has_direct), p.accent_fill);
        }
        if has_direct {
            let gap = if b.proxy_bytes > 0 { 1.2_f32 } else { 0.0 };
            let direct_bot = (proxy_top - gap).max(total_top + 0.5);
            shape = shape.fill(rect(total_top, direct_bot, true), p.up);
        }
    }

    let x_labels = buckets.iter().map(|b| {
        el().flexible()
            .center()
            .child(styled_text(&b.label, mono(10.0, 400.0), p.ink3).truncate())
    });
    stack(6.0)
        .key("stats-split-bar-chart")
        .child(Axis::Buckets.row(shape, nice_step, p))
        .child(row().w_full().pr(50.0).children(x_labels))
}

/// Rune native vector donut ring showing proxy, direct, and unclassified traffic shares.
pub fn split_donut_chart(segments: [(u64, Color); 3], total_label: String, p: &Palette) -> El {
    let ring = Ring {
        size: 136.0,
        inner: 44.5,
        outer: 59.5,
    };
    let mut shape = ring.track(32, p);

    let sum: u64 = segments
        .iter()
        .fold(0u64, |acc, (v, _)| acc.saturating_add(*v));
    let visible = segments.into_iter().filter(|(value, _)| *value > 0);
    let single = visible.clone().count() == 1;
    let mut angle = -FRAC_PI_2;
    for (value, color) in visible {
        if single {
            shape = ring.full(shape, 36, color);
        } else {
            let sweep = (value as f64 / sum as f64) as f32 * TAU;
            let half_gap = 0.0225_f32.min(sweep * 0.25);
            let start = angle + half_gap;
            let end = (angle + sweep - half_gap).max(start + 0.008);
            let steps = (((end - start) / TAU) * 72.0).ceil() as usize;
            shape = shape.fill(ring.arc(start, end, steps.max(6)), color);
            angle += sweep;
        }
    }
    ring.view(shape, total_label, "总流量", (14.0, 10.5), p)
        .key("stats-split-donut-chart")
}

struct Ring {
    size: f32,
    inner: f32,
    outer: f32,
}

impl Ring {
    fn track(&self, steps: usize, p: &Palette) -> Shape {
        self.full(
            Shape::new().view_box(self.size, self.size),
            steps,
            p.bar_track,
        )
    }

    fn full(&self, shape: Shape, steps: usize, color: Color) -> Shape {
        shape
            .fill(self.arc(0.0, PI, steps), color)
            .fill(self.arc(PI, TAU, steps), color)
    }

    fn arc(&self, start: f32, end: f32, steps: usize) -> Vec<[f32; 2]> {
        let center = self.size * 0.5;
        let mut pts = vec![[0.0; 2]; (steps + 1) * 2];
        for i in 0..=steps {
            let a = start + (end - start) * (i as f32 / steps as f32);
            let point = |r: f32| [center + r * a.cos(), center + r * a.sin()];
            pts[i] = point(self.outer);
            pts[2 * steps + 1 - i] = point(self.inner);
        }
        pts
    }

    fn view(
        &self,
        shape: Shape,
        label: String,
        sub: &str,
        (main_size, sub_size): (f32, f32),
        p: &Palette,
    ) -> El {
        let size = self.size;
        let labels = col()
            .items_center()
            .gap(1.0)
            .child(styled_text(label, mono(main_size, 600.0), p.ink))
            .child(styled_text(sub, sans(sub_size, 400.0), p.ink3));
        let overlay = el()
            .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
            .center();
        el().size(size, size)
            .child(animated_canvas(shape).size(size, size))
            .child(overlay.child(labels))
    }
}

pub fn usage_projection_chart(
    curve: &UsageCurveSeries,
    cycle_days: u16,
    projected_end: u64,
    quota_bytes: Option<u64>,
    p: &Palette,
) -> El {
    let cycle_days = cycle_days.max(2);
    let max_val = curve
        .points
        .iter()
        .flatten()
        .copied()
        .chain(curve.anchor_baseline_bytes)
        .chain(quota_bytes)
        .fold(projected_end, u64::max);
    let (nice_step, top) = nice_three_step_top(max_val, 10_737_418_240);

    let vb_w = LINE_PLOT.width;
    let baseline = LINE_PLOT.baseline;
    let px_day = |i: usize| ((i as f32 / (cycle_days - 1) as f32) * vb_w).clamp(0.0, vb_w);
    let py = |v| LINE_PLOT.y(v, top);
    let mut shape = LINE_PLOT.grid(nice_step, top, p);

    if let Some(q) = quota_bytes.filter(|&q| q > 0) {
        let y = py(q);
        shape = Guide::Quota.draw(shape, [0.0, y], [vb_w, y], p.bad.alpha(0.78));
    }

    let mut last_known = None;
    let mut stroke_pts = Vec::new();
    for (i, value) in curve.points.iter().enumerate() {
        if let Some(bytes) = value {
            let pt = [px_day(i), py(*bytes)];
            last_known = Some((i, pt));
            stroke_pts.push(pt);
        }
    }
    if stroke_pts.len() >= 2 {
        let fill = p.accent_fill.alpha(if p.dark { 0.010 } else { 0.016 });
        shape = fade(shape, &stroke_pts, baseline, 14, fill).stroke(stroke_pts, 2.0, p.accent_fill);
    }

    if let Some((_, last_actual)) = last_known {
        let end_pt = [vb_w, py(projected_end)];
        if end_pt[0] - last_actual[0] > 4.0 {
            let proj_color = match quota_bytes {
                Some(q) if q > 0 && projected_end > q => p.bad,
                Some(q) if q > 0 && (projected_end as f64 / q as f64) >= 0.85 => p.warn,
                _ => p.accent_fill.alpha(0.85),
            };
            shape = Guide::Forecast.draw(shape, last_actual, end_pt, proj_color);
            shape = shape.fill(
                circle_poly([end_pt[0] - 2.0, end_pt[1]], 3.0, 14),
                proj_color,
            );
        }

        shape = hairline(shape, last_actual, p.accent.alpha(0.32));
    }

    if let Some((a_idx, bytes)) = curve.anchor_day_index.zip(curve.anchor_baseline_bytes) {
        let anchor_pt = [px_day(a_idx), py(bytes)];
        if last_known.is_none_or(|(day, _)| day != a_idx) {
            let foot = [anchor_pt[0], baseline];
            shape = Guide::Anchor.draw(shape, anchor_pt, foot, p.good.alpha(0.50));
        }
        shape = shape
            .fill(circle_poly(anchor_pt, 6.8, 16), p.good.alpha(0.24))
            .fill(circle_poly(anchor_pt, 4.0, 16), p.good)
            .fill(circle_poly(anchor_pt, 1.8, 12), p.card_top);
    }

    if let Some((_, last_actual)) = last_known {
        shape = shape
            .fill(circle_poly(last_actual, 5.4, 16), p.accent.alpha(0.20))
            .fill(circle_poly(last_actual, 3.0, 16), p.accent_2);
    }

    Axis::Projection
        .row(shape, nice_step, p)
        .key("stats-usage-projection-chart")
}

fn animated_canvas(shape: Shape) -> El {
    canvas(shape).transition(Transition::draw().springs(motion::CHART_DRAW))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_windows_borrow_contiguous_tails_and_copy_only_when_split() {
        let mut history = std::collections::VecDeque::with_capacity(8);
        let mut scratch = [0; 10];
        assert!(history_tail(&history, &mut scratch).is_empty());
        history.extend(0..8);
        let first = history.as_slices().0;
        assert!(std::ptr::eq(
            history_tail(&history, &mut scratch[..3]),
            &first[5..]
        ));
        history.drain(..3);
        history.extend(8..11);
        let second = history.as_slices().1;
        assert!(!second.is_empty());
        assert!(std::ptr::eq(
            history_tail(&history, &mut scratch[..second.len()]),
            second
        ));
        for width in 0..=scratch.len() {
            let expected: Vec<_> = (3..11).skip(8usize.saturating_sub(width)).collect();
            assert_eq!(history_tail(&history, &mut scratch[..width]), expected);
        }
    }

    #[test]
    fn simplification_preserves_vertices_across_tolerance_changes() {
        for (count, cap, expected) in [
            (60, 12, &[0, 5, 18, 23, 39, 42, 59][..]),
            (17, 4, &[0, 5, 16]),
        ] {
            let pts: Vec<_> = (0..count)
                .map(|i| [i as f32 * 2.0, ((i * 17 + i * i) % 37) as f32])
                .collect();
            let reduced = simplify_fill_curve(&pts, 0.75, cap);
            assert_eq!(
                reduced,
                expected.iter().map(|&i| pts[i]).collect::<Vec<_>>()
            );
        }
        let pts: Vec<_> = (0..300)
            .map(|i| [i as f32 * 2.0, if i % 2 == 0 { 20.0 } else { 150.0 }])
            .collect();
        for cap in [3, 16, 64, 96, 270, 299] {
            let mut epsilon = 0.75;
            let expected = loop {
                let full = simplify_fill_curve(&pts, epsilon, pts.len());
                if full.len() <= cap {
                    break full;
                }
                if epsilon >= 32.0 {
                    break (0..cap)
                        .map(|i| full[i * (full.len() - 1) / (cap - 1)])
                        .collect();
                }
                epsilon *= 1.5;
            };
            assert_eq!(simplify_fill_curve(&pts, 0.75, cap), expected);
        }
    }

    #[test]
    fn batched_rdp_matches_scalar_splits_and_first_maximum_ties() {
        fn visit(pts: &[[f32; 2]], threshold: f32, out: &mut Vec<[f32; 2]>) {
            let last = pts.len() - 1;
            let mut best = threshold;
            let mut split = None;
            for i in 1..last {
                let d = point_segment_dist_sq(pts[i], pts[0], pts[last]);
                if d > best {
                    best = d;
                    split = Some(i);
                }
            }
            if let Some(i) = split {
                visit(&pts[..=i], threshold, out);
                visit(&pts[i..], threshold, out);
            } else {
                out.push(pts[last]);
            }
        }
        for size in 4..=65 {
            let curve =
                |f: fn(usize) -> f32| (0..size).map(|i| [i as f32, f(i)]).collect::<Vec<_>>();
            for pts in [
                vec![[1., 1.]; size],
                curve(|i| if i % 2 == 0 { 0. } else { 200. }),
                curve(|i| ((i * i + 17 * i) % 53) as f32),
                curve(|i| if i == 2 || i == 6 { 4. } else { 0. }),
            ] {
                for cap in [3, 9, 32, size] {
                    let mut eps = 0.75;
                    let mut expected = Vec::new();
                    loop {
                        expected.clear();
                        expected.push(pts[0]);
                        visit(&pts, eps * eps, &mut expected);
                        if expected.len() <= cap {
                            break;
                        }
                        if eps >= 32.0 {
                            expected = (0..cap)
                                .map(|i| expected[i * (expected.len() - 1) / (cap - 1)])
                                .collect();
                            break;
                        }
                        eps *= 1.5;
                    }
                    assert_eq!(
                        simplify_fill_curve(&pts, 0.75, cap),
                        expected,
                        "size {size} cap {cap}"
                    );
                }
            }
        }
    }

    #[test]
    fn adaptive_sampling_and_rdp_bound_300_point_geometry() {
        assert_eq!(adaptive_steps_per_seg(60, OVERVIEW_STROKE_TARGET_PTS), 3);
        assert_eq!(adaptive_steps_per_seg(300, OVERVIEW_STROKE_TARGET_PTS), 1);

        // Adversarial maximally noisy 300-point sawtooth wave must still stay <= OVERVIEW_FILL_MAX_PTS.
        let sawtooth: Vec<[f32; 2]> = (0..300)
            .map(|i| {
                let x = (i as f32 / 299.0) * 640.0;
                let y = if i % 2 == 0 { 20.0 } else { 150.0 };
                [x, y]
            })
            .collect();
        let simplified =
            simplify_fill_curve(&sawtooth, OVERVIEW_FILL_RDP_EPSILON, OVERVIEW_FILL_MAX_PTS);
        assert!(
            simplified.len() <= OVERVIEW_FILL_MAX_PTS,
            "fill curve len {} exceeded cap {}",
            simplified.len(),
            OVERVIEW_FILL_MAX_PTS
        );
        assert_eq!(simplified.first(), sawtooth.first());
        assert_eq!(simplified.last(), sawtooth.last());

        // Single-peak wave must preserve the exact peak vertex under RDP.
        let mut spike: Vec<[f32; 2]> = (0..300)
            .map(|i| [(i as f32 / 299.0) * 640.0, 140.0])
            .collect();
        spike[142][1] = 24.0;
        let simplified_spike =
            simplify_fill_curve(&spike, OVERVIEW_FILL_RDP_EPSILON, OVERVIEW_FILL_MAX_PTS);
        assert!(
            simplified_spike
                .iter()
                .any(|pt| (pt[1] - 24.0).abs() < 1e-3),
            "RDP fill simplification must preserve sharp traffic peaks"
        );
        assert!(
            simplified_spike.len() <= 10,
            "flat wave with one spike should collapse aggressively, got {} pts",
            simplified_spike.len()
        );
    }

    #[test]
    fn fade_band_skips_empty_regions() {
        let pts = vec![[0.0, 100.0], [100.0, 20.0], [200.0, 100.0]];

        // Cut above the entire curve (smaller y in screen coordinates) emits zero fills.
        let empty = push_fade_band_fills(Shape::new(), &pts, 10.0, Color::WHITE);
        assert!(
            empty.is_empty(),
            "band wholly above curve must emit no fill"
        );

        let filled = push_fade_band_fills(Shape::new(), &pts, 60.0, Color::WHITE);
        assert!(!filled.is_empty());
    }

    #[test]
    fn stacked_chart_and_usage_ring_handle_edge_series_and_pinch_points_safely() {
        let dark = Palette::dark();
        let light = Palette::light();

        let cases: &[(&str, Vec<u64>, Vec<u64>)] = &[
            ("empty", vec![], vec![]),
            ("single", vec![4096], vec![1024]),
            ("all-zero", vec![0; 60], vec![0; 60]),
            ("all-proxy", vec![1_000_000; 60], vec![0; 60]),
            ("all-direct", vec![0; 60], vec![1_000_000; 60]),
            (
                "alternating-pinch",
                (0..60)
                    .map(|i| if i % 2 == 0 { 800_000 } else { 200_000 })
                    .collect(),
                (0..60)
                    .map(|i| if i % 3 == 0 { 0 } else { 400_000 })
                    .collect(),
            ),
            (
                "noisy-300",
                (0..300)
                    .map(|i| if i % 2 == 0 { 12_000_000 } else { 2_000_000 })
                    .collect(),
                (0..300)
                    .map(|i| if i % 2 == 0 { 500_000 } else { 5_000_000 })
                    .collect(),
            ),
        ];

        for (label, proxy, direct) in cases {
            for p in [&dark, &light] {
                let (shape, step) = build_proxy_direct_stacked_shape(proxy, direct, p);
                assert!(
                    step.is_finite() && step > 0.0,
                    "{label}: invalid axis step {step}"
                );
                assert!(
                    !shape.is_empty(),
                    "{label}: chart shape must emit grid/curves"
                );
            }
        }

        let flat = vec![[0.0, 50.0], [100.0, 50.0], [200.0, 50.0]];
        assert!(push_stacked_band_fills(Shape::new(), &flat, &flat, Color::WHITE).is_empty());

        let upper = vec![
            [0.0, 50.0],
            [50.0, 20.0],
            [100.0, 50.0],
            [150.0, 30.0],
            [200.0, 50.0],
        ];
        let lower = vec![
            [0.0, 50.0],
            [50.0, 50.0],
            [100.0, 50.0],
            [150.0, 50.0],
            [200.0, 50.0],
        ];
        assert!(!push_stacked_band_fills(Shape::new(), &upper, &lower, Color::WHITE).is_empty());

        for pct in [None, Some(0.0), Some(50.0), Some(99.8), Some(130.0)] {
            let _el = usage_ring_chart(pct, dark.accent_fill, "50%".into(), "已用", &dark);
        }
    }

    #[test]
    fn wave_lobes_share_crossings_and_project_only_exposed_ends() {
        let pts = [0.0, 1.0, 0.01, -1.0, 1.0, -1.0, 0.0, 0.0, 0.05, 0.0, 0.0]
            .into_iter()
            .enumerate()
            .map(|(i, y)| [i as f32, y])
            .collect::<Vec<_>>();
        let color = Color::WHITE;
        let projection = [2.0, 0.0];
        let a = [3.5, 0.0];
        let b = [4.5, 0.0];
        let expected = Shape::new()
            .fill(vec![pts[0], pts[1], pts[2], projection], color)
            .fill(vec![projection, pts[2], pts[3], a], color)
            .fill(vec![a, pts[4], b], color)
            .fill(vec![b, pts[5], pts[6]], color)
            .fill(vec![pts[7], pts[8], pts[9]], color);
        assert_eq!(
            push_wave_lobe_fills(Shape::new(), &pts, 0.0, color),
            expected
        );
    }

    #[test]
    fn rdp_ties_across_the_prefix_and_first_block_keep_the_first_peak() {
        for prefix in 1..=3 {
            let last = prefix + 5;
            let mut pts = vec![[-0.0, -0.0]];
            for i in 1..=last {
                pts.push([i as f32, ((last - i) as f32 / 4.0).min(1.0)]);
            }
            let reduced = simplify_fill_curve(&pts, 0.5, 64);
            let bits = |pt: [f32; 2]| pt.map(f32::to_bits);
            assert_eq!(
                reduced.into_iter().map(bits).collect::<Vec<_>>(),
                [pts[0], pts[1], pts[last]].map(bits)
            );
        }
    }

    #[test]
    fn wave_lobes_require_three_vertices_and_split_at_flat_runs() {
        let filled = |y: &[f32]| {
            let points: Vec<_> = y.iter().enumerate().map(|(i, &y)| [i as f32, y]).collect();
            !push_wave_lobe_fills(Shape::new(), &points, 0.0, Color::WHITE).is_empty()
        };
        assert!(!filled(&[]));
        assert!(!filled(&[1.0]));
        assert!(!filled(&[1.0, -1.0]));
        assert!(!filled(&[1.0, 0.01, -0.01, 1.0]));
        assert!(filled(&[1.0, 0.01, 1.0]));
        assert!(filled(&[1.0, -1.0, 1.0]));
        assert!(filled(&[0.0, 1.0, 0.0]));
    }

    #[test]
    fn traffic_live_waveform_scales_with_throughput_and_handles_edge_inputs() {
        let dark = Palette::dark();
        let light = Palette::light();

        let stopped = target_traffic_wave_amplitude(10_000_000, false, 7.0);
        let idle = target_traffic_wave_amplitude(0, true, 7.0);
        let light_flow = target_traffic_wave_amplitude(256 * 1024, true, 7.0);
        let heavy_flow = target_traffic_wave_amplitude(64 * 1024 * 1024, true, 7.0);
        assert!(stopped < idle);
        assert!(idle < light_flow);
        assert!(light_flow < heavy_flow);
        assert!(heavy_flow <= 64.0);

        for p in [&dark, &light] {
            for (phase, p_amp, d_amp, active) in [
                (0.0, 0.7, 0.7, false),
                (1.25, idle, 2.0, true),
                (3.7, heavy_flow, 42.0, true),
                (0.0, f32::NAN, f32::INFINITY, true),
            ] {
                let shape = build_traffic_live_waveform_shape(phase, p_amp, d_amp, active, p);
                assert!(
                    !shape.is_empty(),
                    "traffic wave must emit horizon guides and strokes"
                );
                let _el = traffic_live_waveform(phase, p_amp, d_amp, active, p);
            }
        }
    }

    #[test]
    fn clamped_spline_prevents_catmull_rom_vertical_overshoot() {
        let pad_top = 4.0_f32;
        let baseline = 32.0_f32;
        let step_pts = [
            [0.0, baseline],
            [40.0, baseline],
            [80.0, pad_top],
            [120.0, pad_top],
            [160.0, baseline],
            [200.0, baseline],
        ];
        let samples = step_pts.map(|[x, y]| [x, y, y]);
        let [raw, _] = smooth_curves(samples.into_iter(), 20, |a, b| [a, b]);
        assert!(
            raw.iter().any(|pt| pt[1] < pad_top || pt[1] > baseline),
            "raw spline on steep step should exhibit vertical overshoot"
        );

        let [clamped, up] = smooth_curves(samples.into_iter(), 20, clamp_sparkline);
        assert_eq!(up, clamped);
        assert_eq!(raw.len(), 21);
        assert_eq!(clamped.len(), raw.len());
        for pt in &clamped {
            assert!(
                (pad_top..=baseline).contains(&pt[1]),
                "clamped spline point y={} escaped [{pad_top}, {baseline}]",
                pt[1]
            );
        }

        let dark = Palette::dark();
        let _spark = mini_sparkline(&[0, 0, 10_000_000, 10_000_000, 0, 0], &[0; 6], &dark);
        let sample_curve = UsageCurveSeries {
            points: vec![
                Some(0),
                Some(0),
                Some(200_000_000_000),
                Some(200_000_000_000),
            ],
            ..UsageCurveSeries::default()
        };
        let _proj = usage_projection_chart(
            &sample_curve,
            30,
            250_000_000_000,
            Some(200_000_000_000),
            &dark,
        );
    }

    #[test]
    fn active_runs_split_at_pinches_and_keep_edge_samples() {
        let runs = |mask: &[bool]| active_runs(mask.len(), |i| mask[i]).collect::<Vec<_>>();
        assert!(runs(&[]).is_empty());
        assert!(runs(&[false, false]).is_empty());
        assert_eq!(
            runs(&[true, false, false, true, true, false, true]),
            [0..1, 3..5, 6..7]
        );
        assert_eq!(runs(&[false, true, false]), vec![1..2]);
    }

    #[test]
    fn ring_sector_traces_outer_and_inner_edges_in_opposite_directions() {
        let ring = Ring {
            size: 20.0,
            inner: 4.0,
            outer: 9.0,
        };
        let arc = ring.arc(-FRAC_PI_2, FRAC_PI_2, 8);
        assert_eq!(arc.len(), 18);
        for (i, [x, y]) in arc.into_iter().enumerate() {
            let radius = if i < 9 { 9.0 } else { 4.0 };
            assert!(((x - 10.0).hypot(y - 10.0) - radius).abs() < 1e-5);
            assert!(x >= 10.0 - 1e-5);
            if i == 0 || i == 17 {
                assert!(y < 10.0);
            }
            if i == 8 || i == 9 {
                assert!(y > 10.0);
            }
        }
    }

    #[test]
    fn paired_splines_match_independent_coordinates_at_every_subdivision() {
        let empty = smooth_curves(std::iter::empty(), 100, clamp_sparkline);
        assert!(empty.iter().all(Vec::is_empty));
        let single = smooth_curves(std::iter::once([0.0, 1.0, 40.0]), 100, clamp_sparkline);
        assert_eq!(single, [vec![[0.0, 4.0]], vec![[0.0, 32.0]]]);
        let regular = |n: usize| -> Vec<_> {
            (0..n)
                .map(|i| {
                    [
                        i as f32 / (n - 1) as f32 * 640.0,
                        (i * 79 % 129) as f32 + 12.0,
                        (i * 31 % 109) as f32 + 12.0,
                    ]
                })
                .collect()
        };
        let uneven = vec![
            [0.0, -0.0, 32.0],
            [0.1, 31.1, 0.0],
            [7.5, 0.0, 19.3],
            [8.0, 2.1, -0.0],
        ];
        for (points, target, steps) in [
            (regular(2), 100, 4),
            (regular(40), 100, 2),
            (regular(60), 180, 3),
            (regular(300), 180, 1),
            (uneven, 12, 4),
        ] {
            let n = points.len();
            let curves = smooth_curves(points.iter().copied(), target, |a, b| [a, b]);
            for (channel, curve) in curves.iter().enumerate() {
                assert_eq!(curve.len(), (n - 1) * steps + 1);
                for (j, point) in curve.iter().enumerate() {
                    let i = j / steps;
                    let scalar = |axis: usize| {
                        let start = points[i][axis];
                        if steps == 1 || i == n - 1 {
                            return start;
                        }
                        let end = points[i + 1][axis];
                        let before = points[i.saturating_sub(1)][axis];
                        let after = points[(i + 2).min(n - 1)][axis];
                        let t = (j % steps) as f32 / steps as f32;
                        let u = 1.0 - t;
                        u * u * u * start
                            + 3.0 * u * u * t * (start + (end - before) * 0.18)
                            + 3.0 * u * t * t * (end - (after - start) * 0.18)
                            + t * t * t * end
                    };
                    assert_eq!(
                        point.map(f32::to_bits),
                        [scalar(0), scalar(channel + 1)].map(f32::to_bits),
                        "n={n}, {channel}/{j}"
                    );
                }
            }
        }
    }

    #[test]
    fn ticks_preserve_rate_precision_and_only_strip_whole_byte_decimals() {
        for (value, rate, bytes) in [
            (0, "0", "0"),
            (1, "1B", "1B"),
            (1024, "1K", "1K"),
            (1 << 20, "1.00M", "1M"),
            (10 << 20, "10.0M", "10M"),
            (1 << 30, "1024.0M", "1G"),
            (3 << 29, "1536.0M", "1.50G"),
        ] {
            assert_eq!(Axis::Rate.label(value), rate);
            assert_eq!(Axis::Buckets.label(value), bytes);
            assert_eq!(Axis::Projection.label(value), bytes);
        }
    }

    #[test]
    fn projection_guides_keep_caps_gaps_and_partial_last_dash() {
        for (guide, end, stride, dash, width, cap) in [
            (Guide::Quota, 14.0, 11.5, 7.0, 1.35, LineCap::Butt),
            (Guide::Forecast, 12.0, 10.5, 6.0, 1.75, LineCap::Round),
            (Guide::Anchor, 7.0, 6.0, 3.0, 1.0, LineCap::Butt),
        ] {
            let color = Color::WHITE;
            let expected = Shape::new()
                .line([3.0, 0.0], [3.0, dash], width, cap, color)
                .line([3.0, stride], [3.0, end], width, cap, color);
            assert_eq!(
                guide.draw(Shape::new(), [3.0, 0.0], [3.0, end], color),
                expected
            );
        }
        assert!(
            Guide::Anchor
                .draw(Shape::new(), [0.0, 0.0], [0.0, 0.49], Color::WHITE)
                .is_empty()
        );
    }
}
