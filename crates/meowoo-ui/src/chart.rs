//! Smooth cubic-bezier real-time traffic curves built on Rune's native vector `Shape`.

#[cfg(test)]
use std::cell::Cell;

use meowoo_model::format::{format_bytes_parts, format_rate};
use meowoo_model::{SplitBucket, UsageCurveSeries};
use rune::{Color, El, LineCap, MotionIntent, Shape, Transition, canvas, col, el, row, text};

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

/// Full 176pt Overview real-time traffic chart (Proxy base + Direct stacked area + grid + axis labels).
pub fn proxy_direct_stacked_chart(proxy: &[u64], direct: &[u64], p: &Palette) -> El {
    #[cfg(test)]
    TRAFFIC_CHART_BUILDS.with(|c| c.set(c.get() + 1));

    let (shape, nice_step) = build_proxy_direct_stacked_shape(proxy, direct, p);

    let axis_labels: Vec<El> = (0..=3)
        .rev()
        .map(|k| {
            let label = if k == 0 {
                "0".into()
            } else {
                let (v, u) = format_rate((nice_step * k as f64) as u64);
                let short_u = match u {
                    "MB/s" => "M",
                    "KB/s" => "K",
                    _ => "B",
                };
                format!("{v}{short_u}")
            };
            text(label).font(mono(10.0, 400.0)).color(p.ink3)
        })
        .collect();

    row()
        .w_full()
        .h(176.0)
        .gap(8.0)
        .items_stretch()
        .instant_changes()
        .child(canvas(shape).grow(1.0).h_full().min_w(0.0))
        .child(
            col()
                .w(42.0)
                .h_full()
                .py(6.0)
                .justify_between()
                .items_end()
                .children(axis_labels),
        )
}

fn build_proxy_direct_stacked_shape(proxy: &[u64], direct: &[u64], p: &Palette) -> (Shape, f64) {
    let n = proxy.len().max(direct.len()).max(2);
    let max_val = (0..n)
        .map(|i| {
            proxy
                .get(i)
                .copied()
                .unwrap_or(0)
                .saturating_add(direct.get(i).copied().unwrap_or(0))
        })
        .max()
        .unwrap_or(0)
        .max(1024);

    let raw_step = (max_val as f64 * 1.15) / 3.0;
    let mag = 10f64.powf(raw_step.log10().floor());
    let nice_step = (raw_step / mag).ceil() * mag;
    let top = (nice_step * 3.0).max(3.0);

    let vb_w = 640.0_f32;
    let vb_h = 148.0_f32;
    let pad_top = 12.0_f32;
    let pad_bot = 8.0_f32;
    let plot_h = vb_h - pad_top - pad_bot;
    let baseline = vb_h - pad_bot;

    let px = |i: usize| -> f32 { (i as f32 / (n - 1) as f32) * vb_w };
    let py = |v: u64| -> f32 {
        let ratio = (v as f64 / top).clamp(0.0, 1.0) as f32;
        baseline - ratio * plot_h
    };

    let proxy_pts: Vec<[f32; 2]> = (0..n)
        .map(|i| [px(i), py(proxy.get(i).copied().unwrap_or(0))])
        .collect();
    let total_pts: Vec<[f32; 2]> = (0..n)
        .map(|i| {
            let sum = proxy
                .get(i)
                .copied()
                .unwrap_or(0)
                .saturating_add(direct.get(i).copied().unwrap_or(0));
            [px(i), py(sum)]
        })
        .collect();

    let mut shape = Shape::new().view_box(vb_w, vb_h);

    // Horizontal reference lines (0, 1/3, 2/3, 3/3)
    for k in 0..=3 {
        let y = py((nice_step * k as f64) as u64);
        let c = if k == 0 { p.line2 } else { p.line };
        shape = shape.line([0.0, y], [vb_w, y], 1.0, LineCap::Butt, c);
    }

    let steps = adaptive_steps_per_seg(n, OVERVIEW_STROKE_TARGET_PTS);
    let mut curve_proxy = sample_smooth_pts(&proxy_pts, steps);
    let mut curve_total = sample_smooth_pts(&total_pts, steps);
    for (p_pt, t_pt) in curve_proxy.iter_mut().zip(curve_total.iter_mut()) {
        p_pt[1] = p_pt[1].clamp(pad_top, baseline);
        // Prevent spline overshoot from dipping the stacked total curve below the proxy curve.
        t_pt[1] = t_pt[1].clamp(pad_top, p_pt[1]);
    }

    // Simplify proxy base curve for bounded multi-slice fade fills, and build an x-aligned
    // paired polyline (<= OVERVIEW_FILL_MAX_PTS) for the upper stacked Direct band.
    let fill_proxy = simplify_fill_curve(
        &curve_proxy,
        OVERVIEW_FILL_RDP_EPSILON,
        OVERVIEW_FILL_MAX_PTS,
    );
    let (band_total, band_proxy) =
        simplify_paired_curves(&curve_total, &curve_proxy, OVERVIEW_FILL_MAX_PTS);

    // 1. Upper stacked layer (Direct): subtle translucent band strictly between `total` and `proxy`.
    let direct_fill = p.up.alpha(if p.dark { 0.08 } else { 0.10 });
    shape = push_stacked_band_fills(shape, &band_total, &band_proxy, direct_fill);

    // 2. Base layer (Proxy): smooth vertical fade down to baseline.
    let y_min = fill_proxy.iter().map(|pt| pt[1]).fold(baseline, f32::min);
    let slice_alpha = if p.dark { 0.012 } else { 0.018 };
    let fill_color = p.accent_fill.alpha(slice_alpha);
    for s in 1..=OVERVIEW_SINGLE_V_SLICES {
        let t = s as f32 / OVERVIEW_SINGLE_V_SLICES as f32;
        let y_cut = y_min + t * (baseline - y_min);
        shape = push_fade_band_fills(shape, &fill_proxy, y_cut, fill_color);
    }
    shape = shape.stroke_with(curve_total, false, 1.35, LineCap::Round, p.up.alpha(0.92));
    shape = shape.stroke_with(curve_proxy, false, 1.85, LineCap::Round, p.accent_fill);

    // 3. Active endpoint markers + vertical hairline.
    if let (Some(&last_p), Some(&last_t)) = (proxy_pts.last(), total_pts.last()) {
        let (dot_core, dot_halo, hairline) =
            (p.accent_2, p.accent.alpha(0.18), p.accent.alpha(0.35));
        let top_y = last_t[1].min(last_p[1]);
        shape = shape.line(
            [last_p[0], top_y],
            [last_p[0], baseline],
            1.0,
            LineCap::Butt,
            hairline,
        );
        if (last_p[1] - last_t[1]) >= 2.0 {
            shape = shape.fill(circle_poly(last_t, 2.8, 12), p.up);
        }
        shape = shape
            .fill(circle_poly(last_p, 6.2, 16), dot_halo)
            .fill(circle_poly(last_p, 3.2, 16), dot_core);
    }

    (shape, nice_step)
}

/// Samples a matched `(upper, lower)` curve pair down to at most `max_pts` aligned vertices,
/// preserving endpoints so stacked area polygons stay strictly simple and bounded.
fn simplify_paired_curves(
    upper: &[[f32; 2]],
    lower: &[[f32; 2]],
    max_pts: usize,
) -> (Vec<[f32; 2]>, Vec<[f32; 2]>) {
    let len = upper.len().min(lower.len());
    if len <= max_pts || max_pts < 2 {
        return (upper[..len].to_vec(), lower[..len].to_vec());
    }
    let last_idx = len - 1;
    let mut u_out = Vec::with_capacity(max_pts);
    let mut l_out = Vec::with_capacity(max_pts);
    for i in 0..max_pts {
        let idx = (i * last_idx) / (max_pts - 1);
        u_out.push(upper[idx]);
        l_out.push(lower[idx]);
    }
    (u_out, l_out)
}

/// Emits strictly simple closed polygons for contiguous regions where `lower[i][1] - upper[i][1]`
/// exceeds `MIN_BAND_HEIGHT`, avoiding self-touching pinch vertices in ear-clipping triangulation.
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

    let mut run_start: Option<usize> = None;
    for i in 0..len {
        let gap = lower[i][1] - upper[i][1];
        let active = gap >= MIN_BAND_HEIGHT;
        match (run_start, active) {
            (None, true) => run_start = Some(i),
            (Some(start), false) => {
                shape = emit_stacked_run(shape, upper, lower, start, i - 1, color);
                run_start = None;
            }
            _ => {}
        }
    }
    if let Some(start) = run_start {
        shape = emit_stacked_run(shape, upper, lower, start, len - 1, color);
    }
    shape
}

fn emit_stacked_run(
    shape: Shape,
    upper: &[[f32; 2]],
    lower: &[[f32; 2]],
    start: usize,
    end: usize,
    color: Color,
) -> Shape {
    let lo = start.saturating_sub(1);
    let hi = (end + 1).min(upper.len().min(lower.len()) - 1);
    if hi <= lo {
        return shape;
    }
    let mut poly = Vec::with_capacity((hi - lo + 1) * 2);
    for pt in &upper[lo..=hi] {
        poly.push(*pt);
    }
    for idx in (lo..=hi).rev() {
        let pt = lower[idx];
        // Skip duplicate pinch vertex if `upper` and `lower` meet at the run boundary.
        if poly
            .last()
            .is_some_and(|&prev| (prev[0] - pt[0]).abs() < 1e-3 && (prev[1] - pt[1]).abs() < 1e-3)
        {
            continue;
        }
        if idx == lo
            && poly.first().is_some_and(|&first| {
                (first[0] - pt[0]).abs() < 1e-3 && (first[1] - pt[1]).abs() < 1e-3
            })
        {
            continue;
        }
        poly.push(pt);
    }
    if poly.len() >= 3 {
        shape.fill(poly, color)
    } else {
        shape
    }
}

/// Compact 84pt Rune vector usage ring used on the Overview Subscription Usage card.
pub fn usage_ring_chart(
    usage_pct: Option<f64>,
    ring_color: Color,
    center_label: String,
    sub_label: &str,
    p: &Palette,
) -> El {
    let size = 84.0_f32;
    let center = [size * 0.5, size * 0.5];
    let outer_r = 38.0_f32;
    let inner_r = 28.5_f32;

    let mut shape = Shape::new().view_box(size, size);
    shape = shape
        .fill(
            annular_arc_poly(center, inner_r, outer_r, 0.0, std::f32::consts::PI, 28),
            p.bar_track,
        )
        .fill(
            annular_arc_poly(
                center,
                inner_r,
                outer_r,
                std::f32::consts::PI,
                std::f32::consts::TAU,
                28,
            ),
            p.bar_track,
        );

    if let Some(pct) = usage_pct {
        let ratio = (pct / 100.0).clamp(0.0, 1.0) as f32;
        if ratio >= 0.995 {
            shape = shape
                .fill(
                    annular_arc_poly(center, inner_r, outer_r, 0.0, std::f32::consts::PI, 32),
                    ring_color,
                )
                .fill(
                    annular_arc_poly(
                        center,
                        inner_r,
                        outer_r,
                        std::f32::consts::PI,
                        std::f32::consts::TAU,
                        32,
                    ),
                    ring_color,
                );
        } else if ratio > 0.005 {
            let start = -std::f32::consts::FRAC_PI_2;
            let sweep = ratio * std::f32::consts::TAU;
            let steps = ((ratio * 64.0).ceil() as usize).max(6);
            shape = shape.fill(
                annular_arc_poly(center, inner_r, outer_r, start, start + sweep, steps),
                ring_color,
            );
        }
    }

    el().key("ov-usage-ring")
        .size(size, size)
        .child(
            canvas(shape)
                .size(size, size)
                .transition(Transition::draw().springs(motion::CHART_DRAW)),
        )
        .child(
            el().pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                .center()
                .child(
                    col()
                        .items_center()
                        .gap(1.0)
                        .child(text(center_label).font(mono(15.0, 600.0)).color(p.ink))
                        .child(text(sub_label).font(sans(9.5, 400.0)).color(p.ink3)),
                ),
        )
}

/// Compact 34pt sparkline used in the menubar flyout hero card.
pub fn mini_sparkline(down: &[u64], up: &[u64], p: &Palette) -> El {
    let take_n = 40;
    let d_slice = if down.len() > take_n {
        &down[down.len() - take_n..]
    } else {
        down
    };
    let u_slice = if up.len() > take_n {
        &up[up.len() - take_n..]
    } else {
        up
    };
    let n = d_slice.len().max(2);
    let max_val = d_slice
        .iter()
        .chain(u_slice.iter())
        .copied()
        .max()
        .unwrap_or(0)
        .max(1024);
    let top = max_val as f64 * 1.15;

    let vb_w = 284.0_f32;
    let vb_h = 34.0_f32;
    let pad_top = 4.0_f32;
    let pad_bot = 2.0_f32;
    let plot_h = vb_h - pad_top - pad_bot;
    let baseline = vb_h - pad_bot;
    let px = |i: usize| (i as f32 / (n - 1) as f32) * vb_w;
    let py = |v: u64| baseline - ((v as f64 / top).clamp(0.0, 1.0) as f32) * plot_h;

    let d_pts: Vec<[f32; 2]> = (0..n)
        .map(|i| [px(i), py(*d_slice.get(i).unwrap_or(&0))])
        .collect();
    let u_pts: Vec<[f32; 2]> = (0..n)
        .map(|i| [px(i), py(*u_slice.get(i).unwrap_or(&0))])
        .collect();

    let steps = adaptive_steps_per_seg(n, 100);
    let dense_d = sample_clamped_smooth_pts(&d_pts, steps, pad_top, baseline);
    let dense_u = sample_clamped_smooth_pts(&u_pts, steps, pad_top, baseline);
    let fill_d = simplify_fill_curve(&dense_d, 0.5, 64);
    let fill_baseline = vb_h - 1.0;
    let y_min = fill_d.iter().map(|pt| pt[1]).fold(fill_baseline, f32::min);
    let mut shape = Shape::new().view_box(vb_w, vb_h);

    let slices = 6usize;
    let slice_alpha = if p.dark { 0.020 } else { 0.032 };
    let fill_color = p.accent_fill.alpha(slice_alpha);
    for s in 1..=slices {
        let t = s as f32 / slices as f32;
        let y_cut = y_min + t * (fill_baseline - y_min);
        shape = push_fade_band_fills(shape, &fill_d, y_cut, fill_color);
    }
    shape = shape
        .stroke_with(dense_u, false, 1.1, LineCap::Round, p.up.alpha(0.8))
        .stroke_with(dense_d, false, 1.5, LineCap::Round, p.accent_fill);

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
        .instant_changes()
        .motion_intent(MotionIntent::STEP)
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
    let p_amp = if proxy_amp.is_finite() {
        proxy_amp.clamp(0.5, 66.0)
    } else {
        7.0
    };
    let d_amp = if direct_amp.is_finite() {
        direct_amp.clamp(0.5, 58.0)
    } else {
        2.0
    };

    let mut proxy_pts = Vec::with_capacity(SAMPLES + 1);
    let mut proxy_echo_pts = Vec::with_capacity(SAMPLES + 1);
    let mut direct_pts = Vec::with_capacity(SAMPLES + 1);

    for i in 0..=SAMPLES {
        let norm = i as f32 / SAMPLES as f32;
        let x = norm * VB_W;
        let sin_env = (norm * std::f32::consts::PI).sin().max(0.0);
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
    let mut shape = Shape::new()
        .view_box(VB_W, VB_H)
        .line(
            [0.0, mid_y - 46.0],
            [VB_W, mid_y - 46.0],
            1.0,
            LineCap::Butt,
            guide_color,
        )
        .line(
            [0.0, mid_y + 46.0],
            [VB_W, mid_y + 46.0],
            1.0,
            LineCap::Butt,
            guide_color,
        )
        .line([0.0, mid_y], [VB_W, mid_y], 1.0, LineCap::Butt, p.line);

    if active && d_amp > 2.0 {
        let direct_wash = p.up.alpha(if p.dark { 0.10 } else { 0.08 });
        shape = push_wave_lobe_fills(shape, &direct_pts, mid_y, direct_wash);
    }

    if active && p_amp > 1.5 {
        let proxy_wash = p.accent_fill.alpha(if p.dark { 0.16 } else { 0.12 });
        shape = push_wave_lobe_fills(shape, &proxy_pts, mid_y, proxy_wash);
    }

    let direct_color = if active {
        p.up.alpha(if p.dark { 0.78 } else { 0.82 })
    } else {
        p.ink3.alpha(0.24)
    };
    let echo_color = if active {
        p.accent_fill.alpha(if p.dark { 0.30 } else { 0.26 })
    } else {
        p.ink3.alpha(0.16)
    };
    let proxy_color = if active {
        p.accent_fill
    } else {
        p.ink3.alpha(0.45)
    };

    shape
        .stroke_with(direct_pts, false, 1.4, LineCap::Round, direct_color)
        .stroke_with(proxy_echo_pts, false, 1.0, LineCap::Round, echo_color)
        .stroke_with(proxy_pts, false, 2.0, LineCap::Round, proxy_color)
}

/// Splits a wave polyline at `mid_y` crossings so each filled lobe is a strictly simple polygon.
fn push_wave_lobe_fills(mut shape: Shape, pts: &[[f32; 2]], mid_y: f32, color: Color) -> Shape {
    if pts.len() < 2 {
        return shape;
    }
    let mut lobe: Vec<[f32; 2]> = Vec::new();
    let mut lobe_sign: i8 = 0;

    let flush_lobe = |shape: Shape, lobe: &mut Vec<[f32; 2]>| -> Shape {
        if lobe.len() >= 3 {
            let first = lobe[0];
            let last = lobe[lobe.len() - 1];
            let mut poly = Vec::with_capacity(lobe.len() + 2);
            if (first[1] - mid_y).abs() > 1e-3 {
                poly.push([first[0], mid_y]);
            }
            poly.extend(lobe.iter().copied());
            if (last[1] - mid_y).abs() > 1e-3 {
                poly.push([last[0], mid_y]);
            }
            lobe.clear();
            shape.fill(poly, color)
        } else {
            lobe.clear();
            shape
        }
    };

    for pair in pts.windows(2) {
        let a = pair[0];
        let b = pair[1];
        let da = a[1] - mid_y;
        let db = b[1] - mid_y;
        let sa: i8 = if da.abs() < 0.05 {
            0
        } else if da > 0.0 {
            1
        } else {
            -1
        };
        let sb: i8 = if db.abs() < 0.05 {
            0
        } else if db > 0.0 {
            1
        } else {
            -1
        };

        if sa != 0 && sb != 0 && sa != sb {
            let t = da / (da - db);
            let cross = [a[0] + t * (b[0] - a[0]), mid_y];
            if lobe.is_empty() {
                lobe.push(a);
            }
            lobe.push(cross);
            shape = flush_lobe(shape, &mut lobe);
            lobe.push(cross);
            lobe.push(b);
            lobe_sign = sb;
        } else {
            let active_s = if sa != 0 { sa } else { sb };
            if active_s == 0 {
                shape = flush_lobe(shape, &mut lobe);
                lobe_sign = 0;
                continue;
            }
            if lobe_sign != 0 && lobe_sign != active_s {
                shape = flush_lobe(shape, &mut lobe);
            }
            if lobe.is_empty() {
                lobe.push(a);
            }
            lobe.push(b);
            lobe_sign = active_s;
        }
    }

    flush_lobe(shape, &mut lobe)
}

/// Computes cubic subdivision steps per input segment to stay near `target_pts` without
/// oversampling already-dense series (such as 300-point 5-minute histories).
fn adaptive_steps_per_seg(point_count: usize, target_pts: usize) -> usize {
    let segs = point_count.saturating_sub(1);
    if segs == 0 {
        return 1;
    }
    (target_pts / segs).clamp(1, 4)
}

/// Samples a Catmull-Rom-style cubic spline through `pts`.
/// When `steps_per_seg <= 1`, returns `pts` directly with zero extra subdivision.
fn sample_smooth_pts(pts: &[[f32; 2]], steps_per_seg: usize) -> Vec<[f32; 2]> {
    if pts.len() < 2 || steps_per_seg <= 1 {
        return pts.to_vec();
    }
    let mut out = Vec::with_capacity((pts.len() - 1) * steps_per_seg + 1);
    let tension = 0.18_f32;
    for i in 0..pts.len() - 1 {
        let p0 = if i == 0 { pts[0] } else { pts[i - 1] };
        let p1 = pts[i];
        let p2 = pts[i + 1];
        let p3 = if i + 2 < pts.len() {
            pts[i + 2]
        } else {
            pts[i + 1]
        };
        let c1 = [
            p1[0] + (p2[0] - p0[0]) * tension,
            p1[1] + (p2[1] - p0[1]) * tension,
        ];
        let c2 = [
            p2[0] - (p3[0] - p1[0]) * tension,
            p2[1] - (p3[1] - p1[1]) * tension,
        ];
        for s in 0..steps_per_seg {
            let t = s as f32 / steps_per_seg as f32;
            let u = 1.0 - t;
            let x = u * u * u * p1[0]
                + 3.0 * u * u * t * c1[0]
                + 3.0 * u * t * t * c2[0]
                + t * t * t * p2[0];
            let y = u * u * u * p1[1]
                + 3.0 * u * u * t * c1[1]
                + 3.0 * u * t * t * c2[1]
                + t * t * t * p2[1];
            out.push([x, y]);
        }
    }
    if let Some(&last) = pts.last() {
        out.push(last);
    }
    out
}

fn sample_clamped_smooth_pts(
    pts: &[[f32; 2]],
    steps_per_seg: usize,
    min_y: f32,
    max_y: f32,
) -> Vec<[f32; 2]> {
    let mut out = sample_smooth_pts(pts, steps_per_seg);
    for pt in &mut out {
        pt[1] = pt[1].clamp(min_y, max_y);
    }
    out
}

/// Simplifies an x-monotone curve for translucent area fills using peak-preserving
/// Ramer-Douglas-Peucker simplification while capping the final vertex count to `max_pts`.
fn simplify_fill_curve(pts: &[[f32; 2]], base_epsilon: f32, max_pts: usize) -> Vec<[f32; 2]> {
    if pts.len() <= 3 || max_pts < 3 {
        return pts.to_vec();
    }
    let mut eps = base_epsilon.max(0.1);
    let mut simplified = rdp_simplify(pts, eps);
    while simplified.len() > max_pts && eps < 32.0 {
        eps *= 1.5;
        simplified = rdp_simplify(pts, eps);
    }
    if simplified.len() <= max_pts {
        return simplified;
    }
    // Worst-case fallback for extreme high-frequency oscillation: uniform stride keeping endpoints.
    let mut out = Vec::with_capacity(max_pts);
    let last_idx = simplified.len() - 1;
    for i in 0..max_pts {
        let idx = (i * last_idx) / (max_pts - 1);
        out.push(simplified[idx]);
    }
    out
}

fn rdp_simplify(pts: &[[f32; 2]], epsilon: f32) -> Vec<[f32; 2]> {
    let n = pts.len();
    if n <= 2 {
        return pts.to_vec();
    }
    let eps_sq = epsilon * epsilon;
    let mut keep = vec![false; n];
    keep[0] = true;
    keep[n - 1] = true;

    let mut stack = vec![(0usize, n - 1)];
    while let Some((start, end)) = stack.pop() {
        if end <= start + 1 {
            continue;
        }
        let a = pts[start];
        let b = pts[end];
        let mut best_idx = start;
        let mut best_dist_sq = 0.0_f32;
        for (i, &p) in pts.iter().enumerate().take(end).skip(start + 1) {
            let d_sq = point_segment_dist_sq(p, a, b);
            if d_sq > best_dist_sq {
                best_dist_sq = d_sq;
                best_idx = i;
            }
        }
        if best_dist_sq > eps_sq {
            keep[best_idx] = true;
            stack.push((start, best_idx));
            stack.push((best_idx, end));
        }
    }

    pts.iter()
        .enumerate()
        .filter_map(|(i, &pt)| keep[i].then_some(pt))
        .collect()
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

/// Emits strictly simple, collinear-free polygons bounded above by `pts` (where `y < y_cut`) and
/// below by horizontal line `y_cut`.
///
/// Splitting at exact `y == y_cut` crossings skips zero-height regions and prevents collinear
/// boundary runs or self-touching pinch vertices from triggering Rune's worst-case ear-clipping
/// fallback.
fn push_fade_band_fills(mut shape: Shape, pts: &[[f32; 2]], y_cut: f32, color: Color) -> Shape {
    if pts.len() < 2 {
        return shape;
    }
    let mut poly: Vec<[f32; 2]> = Vec::new();
    let mut above_max_depth = 0.0_f32;

    let flush = |shape: Shape, poly: &mut Vec<[f32; 2]>, max_depth: &mut f32| -> Shape {
        let out = if poly.len() >= 3 && *max_depth >= MIN_BAND_HEIGHT {
            shape.fill(std::mem::take(poly), color)
        } else {
            poly.clear();
            shape
        };
        *max_depth = 0.0;
        out
    };

    let first = pts[0];
    let mut prev = first;
    let mut prev_above = first[1] < y_cut;
    if prev_above {
        poly.push([first[0], y_cut]);
        poly.push(first);
        above_max_depth = y_cut - first[1];
    }

    for &cur in &pts[1..] {
        let cur_above = cur[1] < y_cut;
        match (prev_above, cur_above) {
            (true, true) => {
                poly.push(cur);
                above_max_depth = above_max_depth.max(y_cut - cur[1]);
            }
            (true, false) => {
                let cross = intersect_y(prev, cur, y_cut);
                if poly.last().is_none_or(|&p| {
                    (p[0] - cross[0]).abs() > 1e-3 || (p[1] - cross[1]).abs() > 1e-3
                }) {
                    poly.push(cross);
                }
                shape = flush(shape, &mut poly, &mut above_max_depth);
            }
            (false, true) => {
                let cross = intersect_y(prev, cur, y_cut);
                poly.push(cross);
                poly.push(cur);
                above_max_depth = y_cut - cur[1];
            }
            (false, false) => {}
        }
        prev = cur;
        prev_above = cur_above;
    }

    if prev_above {
        poly.push([prev[0], y_cut]);
        shape = flush(shape, &mut poly, &mut above_max_depth);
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

fn circle_poly(center: [f32; 2], radius: f32, steps: usize) -> Vec<[f32; 2]> {
    (0..steps)
        .map(|i| {
            let a = (i as f32 / steps as f32) * std::f32::consts::TAU;
            [center[0] + radius * a.cos(), center[1] + radius * a.sin()]
        })
        .collect()
}

/// Formats a byte axis tick compactly (`0`, `512M`, `20G`, `1.5G`).
fn format_bytes_axis(bytes: u64) -> String {
    if bytes == 0 {
        return "0".into();
    }
    let (v, u) = format_bytes_parts(bytes);
    let short_u = match u {
        "GB" => "G",
        "MB" => "M",
        "KB" => "K",
        _ => "B",
    };
    let clean_v = v
        .strip_suffix(".00")
        .or_else(|| v.strip_suffix(".0"))
        .unwrap_or(&v);
    format!("{clean_v}{short_u}")
}

fn nice_three_step_top(max_val: u64, min_floor: u64) -> (f64, f64) {
    const GIB: f64 = 1_073_741_824.0;
    const MIB: f64 = 1_048_576.0;
    const KIB: f64 = 1_024.0;

    let raw_max = max_val.max(min_floor) as f64;
    let unit = if raw_max >= GIB {
        GIB
    } else if raw_max >= MIB {
        MIB
    } else if raw_max >= KIB {
        KIB
    } else {
        1.0
    };

    let raw_step_units = (raw_max / unit * 1.10) / 3.0;
    let mag = 10f64.powf(raw_step_units.max(1e-6).log10().floor());
    let norm = raw_step_units / mag;
    let nice_norm = if norm <= 1.0 {
        1.0
    } else if norm <= 1.5 {
        1.5
    } else if norm <= 2.0 {
        2.0
    } else if norm <= 2.5 {
        2.5
    } else if norm <= 4.0 {
        4.0
    } else if norm <= 5.0 {
        5.0
    } else {
        10.0
    };
    let nice_step = (nice_norm * mag) * unit;
    let top = (nice_step * 3.0).max(3.0);
    (nice_step, top)
}

#[derive(Clone, Copy)]
struct DashStyle {
    dash: f32,
    gap: f32,
    width: f32,
    cap: LineCap,
    color: Color,
}

/// Draws a dashed straight line segment sequence inside a Rune `Shape`.
fn draw_dashed_line(mut shape: Shape, a: [f32; 2], b: [f32; 2], style: DashStyle) -> Shape {
    let dx = b[0] - a[0];
    let dy = b[1] - a[1];
    let dist = (dx * dx + dy * dy).sqrt();
    if dist < 0.5 || style.dash <= 0.0 {
        return shape;
    }
    let ux = dx / dist;
    let uy = dy / dist;
    let stride = style.dash + style.gap.max(0.5);
    let mut pos = 0.0_f32;
    while pos < dist {
        let end = (pos + style.dash).min(dist);
        shape = shape.line(
            [a[0] + ux * pos, a[1] + uy * pos],
            [a[0] + ux * end, a[1] + uy * end],
            style.width,
            style.cap,
            style.color,
        );
        pos += stride;
    }
    shape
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

    let vb_w = 560.0_f32;
    let vb_h = 168.0_f32;
    let pad_top = 10.0_f32;
    let pad_bot = 6.0_f32;
    let plot_h = vb_h - pad_top - pad_bot;
    let baseline = vb_h - pad_bot;

    let py = |v: u64| -> f32 {
        let ratio = (v as f64 / top).clamp(0.0, 1.0) as f32;
        baseline - ratio * plot_h
    };

    let mut shape = Shape::new().view_box(vb_w, vb_h);

    for k in 0..=3 {
        let y = py((nice_step * k as f64) as u64);
        let c = if k == 0 { p.line2 } else { p.line };
        shape = shape.line([0.0, y], [vb_w, y], 1.0, LineCap::Butt, c);
    }

    let slot_w = vb_w / n as f32;
    let bar_w = (slot_w * 0.44).clamp(10.0, 34.0);
    for (idx, b) in buckets.iter().enumerate() {
        let cx = (idx as f32 + 0.5) * slot_w;
        let x0 = cx - bar_w * 0.5;
        let x1 = cx + bar_w * 0.5;
        let proxy_top = py(b.proxy_bytes);
        let total_top = py(b.proxy_bytes.saturating_add(b.direct_bytes));

        let proxy_color = p.accent_fill;

        let has_direct = b.direct_bytes > 0 && (proxy_top - total_top) >= 0.8;
        if b.proxy_bytes > 0 && (baseline - proxy_top) >= 0.8 {
            shape = shape.fill(
                bar_rect_poly(x0, proxy_top, x1, baseline, !has_direct),
                proxy_color,
            );
        }
        if has_direct {
            let gap = if b.proxy_bytes > 0 { 1.2_f32 } else { 0.0 };
            let direct_bot = (proxy_top - gap).max(total_top + 0.5);
            shape = shape.fill(bar_rect_poly(x0, total_top, x1, direct_bot, true), p.up);
        }
    }

    let axis_labels: Vec<El> = (0..=3)
        .rev()
        .map(|k| {
            let lbl = format_bytes_axis((nice_step * k as f64) as u64);
            text(lbl).font(mono(10.0, 400.0)).color(p.ink3)
        })
        .collect();

    let x_labels: Vec<El> = buckets
        .iter()
        .map(|b| {
            el().grow(1.0).min_w(0.0).center().child(
                text(&b.label)
                    .font(mono(10.0, 400.0))
                    .color(p.ink3)
                    .truncate(),
            )
        })
        .collect();

    col()
        .key("stats-split-bar-chart")
        .w_full()
        .gap(6.0)
        .child(
            row()
                .w_full()
                .h(168.0)
                .gap(8.0)
                .items_stretch()
                .child(canvas(shape).grow(1.0).h_full().min_w(0.0))
                .child(
                    col()
                        .w(42.0)
                        .h_full()
                        .py(4.0)
                        .justify_between()
                        .items_end()
                        .children(axis_labels),
                ),
        )
        .child(row().w_full().pr(50.0).children(x_labels))
}

/// Rune native vector donut ring showing proxy, direct, and unclassified traffic shares.
pub fn split_donut_chart(
    proxy_bytes: u64,
    direct_bytes: u64,
    unclassified_bytes: u64,
    total_label: String,
    p: &Palette,
) -> El {
    let size = 136.0_f32;
    let center = [size * 0.5, size * 0.5];
    let outer_r = 59.5_f32;
    let inner_r = 44.5_f32;

    let mut shape = Shape::new().view_box(size, size);

    // Subtle full background ring built from two seamless half-annulus polygons.
    shape = shape
        .fill(
            annular_arc_poly(center, inner_r, outer_r, 0.0, std::f32::consts::PI, 32),
            p.bar_track,
        )
        .fill(
            annular_arc_poly(
                center,
                inner_r,
                outer_r,
                std::f32::consts::PI,
                std::f32::consts::TAU,
                32,
            ),
            p.bar_track,
        );

    let segments = [
        (proxy_bytes, p.accent_fill),
        (direct_bytes, p.up),
        (unclassified_bytes, p.warn),
    ];
    let sum: u64 = segments
        .iter()
        .fold(0u64, |acc, (v, _)| acc.saturating_add(*v));
    let non_zero_count = segments.iter().filter(|(v, _)| *v > 0).count();

    if sum > 0 {
        if non_zero_count == 1 {
            if let Some((_, color)) = segments.into_iter().find(|(v, _)| *v > 0) {
                shape = shape
                    .fill(
                        annular_arc_poly(center, inner_r, outer_r, 0.0, std::f32::consts::PI, 36),
                        color,
                    )
                    .fill(
                        annular_arc_poly(
                            center,
                            inner_r,
                            outer_r,
                            std::f32::consts::PI,
                            std::f32::consts::TAU,
                            36,
                        ),
                        color,
                    );
            }
        } else {
            let gap_rad = 0.045_f32;
            let mut angle = -std::f32::consts::FRAC_PI_2;
            for (val, color) in segments {
                if val == 0 {
                    continue;
                }
                let sweep = (val as f64 / sum as f64) as f32 * std::f32::consts::TAU;
                let half_gap = (gap_rad * 0.5).min(sweep * 0.25);
                let seg_start = angle + half_gap;
                let seg_end = (angle + sweep - half_gap).max(seg_start + 0.008);
                let draw_sweep = seg_end - seg_start;
                let steps = ((draw_sweep / std::f32::consts::TAU) * 72.0).ceil() as usize;
                shape = shape.fill(
                    annular_arc_poly(center, inner_r, outer_r, seg_start, seg_end, steps.max(6)),
                    color,
                );
                angle += sweep;
            }
        }
    }

    el().key("stats-split-donut-chart")
        .size(size, size)
        .child(
            canvas(shape)
                .size(size, size)
                .transition(Transition::draw().springs(motion::CHART_DRAW)),
        )
        .child(
            el().pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                .center()
                .child(
                    col()
                        .items_center()
                        .gap(1.0)
                        .child(text(total_label).font(mono(14.0, 600.0)).color(p.ink))
                        .child(text("总流量").font(sans(10.5, 400.0)).color(p.ink3)),
                ),
        )
}

/// Builds a closed seam-free annular ring sector polygon (outer arc clockwise + inner arc reversed).
fn annular_arc_poly(
    center: [f32; 2],
    inner_r: f32,
    outer_r: f32,
    start_rad: f32,
    end_rad: f32,
    steps: usize,
) -> Vec<[f32; 2]> {
    let steps = steps.max(2);
    let mut pts = Vec::with_capacity((steps + 1) * 2);
    for i in 0..=steps {
        let t = i as f32 / steps as f32;
        let a = start_rad + (end_rad - start_rad) * t;
        pts.push([center[0] + outer_r * a.cos(), center[1] + outer_r * a.sin()]);
    }
    for i in (0..=steps).rev() {
        let t = i as f32 / steps as f32;
        let a = start_rad + (end_rad - start_rad) * t;
        pts.push([center[0] + inner_r * a.cos(), center[1] + inner_r * a.sin()]);
    }
    pts
}

pub fn usage_projection_chart(
    curve: &UsageCurveSeries,
    cycle_days: u16,
    projected_end: u64,
    quota_bytes: Option<u64>,
    p: &Palette,
) -> El {
    let cycle_days = cycle_days.max(2);
    let actual_max = curve
        .points
        .iter()
        .flatten()
        .copied()
        .max()
        .unwrap_or(0)
        .max(curve.anchor_baseline_bytes.unwrap_or(0));
    let max_val = actual_max.max(projected_end).max(quota_bytes.unwrap_or(0));
    let (nice_step, top) = nice_three_step_top(max_val, 10_737_418_240);

    let vb_w = 640.0_f32;
    let vb_h = 148.0_f32;
    let pad_top = 12.0_f32;
    let pad_bot = 8.0_f32;
    let plot_h = vb_h - pad_top - pad_bot;
    let baseline = vb_h - pad_bot;

    let px_day = |day_idx: usize| -> f32 {
        let denom = (cycle_days as usize - 1).max(1) as f32;
        ((day_idx as f32 / denom) * vb_w).clamp(0.0, vb_w)
    };
    let py = |v: u64| -> f32 {
        let ratio = (v as f64 / top).clamp(0.0, 1.0) as f32;
        baseline - ratio * plot_h
    };

    let mut shape = Shape::new().view_box(vb_w, vb_h);

    // Subtle horizontal gridlines
    for k in 0..=3 {
        let y = py((nice_step * k as f64) as u64);
        let c = if k == 0 { p.line2 } else { p.line };
        shape = shape.line([0.0, y], [vb_w, y], 1.0, LineCap::Butt, c);
    }

    if let Some(q) = quota_bytes.filter(|&q| q > 0) {
        let y_cap = py(q);
        shape = draw_dashed_line(
            shape,
            [0.0, y_cap],
            [vb_w, y_cap],
            DashStyle {
                dash: 7.0,
                gap: 4.5,
                width: 1.35,
                cap: LineCap::Butt,
                color: p.bad.alpha(0.78),
            },
        );
    }

    let known_pts: Vec<(usize, [f32; 2])> = curve
        .points
        .iter()
        .enumerate()
        .filter_map(|(i, v)| v.map(|bytes| (i, [px_day(i), py(bytes)])))
        .collect();

    let stroke_pts: Vec<[f32; 2]> = known_pts.iter().map(|(_, pt)| *pt).collect();
    if stroke_pts.len() >= 2 {
        let y_min = stroke_pts.iter().map(|pt| pt[1]).fold(baseline, f32::min);
        let slices = 14usize;
        let slice_alpha = if p.dark { 0.010 } else { 0.016 };
        for s in 1..=slices {
            let t = s as f32 / slices as f32;
            let y_cut = y_min + t * (baseline - y_min);
            shape =
                push_fade_band_fills(shape, &stroke_pts, y_cut, p.accent_fill.alpha(slice_alpha));
        }
        shape = shape.stroke(stroke_pts, 2.0, p.accent_fill);
    }

    let last_known = known_pts.last().copied();
    let anchor_marker = match (curve.anchor_day_index, curve.anchor_baseline_bytes) {
        (Some(a_idx), Some(base)) => Some((a_idx, [px_day(a_idx), py(base)])),
        _ => None,
    };

    // Dashed extrapolation from today through end of billing cycle
    if let Some((_, last_actual)) = last_known {
        let end_pt = [vb_w, py(projected_end)];
        if end_pt[0] - last_actual[0] > 4.0 {
            let proj_color = match quota_bytes {
                Some(q) if q > 0 && projected_end > q => p.bad,
                Some(q) if q > 0 && (projected_end as f64 / q as f64) >= 0.85 => p.warn,
                _ => p.accent_fill.alpha(0.85),
            };
            shape = draw_dashed_line(
                shape,
                last_actual,
                end_pt,
                DashStyle {
                    dash: 6.0,
                    gap: 4.5,
                    width: 1.75,
                    cap: LineCap::Round,
                    color: proj_color,
                },
            );
            shape = shape.fill(
                circle_poly([end_pt[0] - 2.0, end_pt[1]], 3.0, 14),
                proj_color,
            );
        }

        shape = shape.line(
            last_actual,
            [last_actual[0], baseline],
            1.0,
            LineCap::Butt,
            p.accent.alpha(0.32),
        );
    }

    if let Some((a_idx, anchor_pt)) = anchor_marker {
        let same_day_as_today = last_known.is_some_and(|(t_idx, _)| t_idx == a_idx);
        if !same_day_as_today {
            shape = draw_dashed_line(
                shape,
                anchor_pt,
                [anchor_pt[0], baseline],
                DashStyle {
                    dash: 3.0,
                    gap: 3.0,
                    width: 1.0,
                    cap: LineCap::Butt,
                    color: p.good.alpha(0.50),
                },
            );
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

    let axis_labels: Vec<El> = (0..=3)
        .rev()
        .map(|k| {
            let lbl = format_bytes_axis((nice_step * k as f64) as u64);
            text(lbl).font(mono(10.0, 400.0)).color(p.ink3)
        })
        .collect();

    row()
        .key("stats-usage-projection-chart")
        .w_full()
        .h(148.0)
        .gap(8.0)
        .items_stretch()
        .child(
            canvas(shape)
                .grow(1.0)
                .h_full()
                .min_w(0.0)
                .transition(Transition::draw().springs(motion::CHART_DRAW)),
        )
        .child(
            col()
                .w(46.0)
                .h_full()
                .py(6.0)
                .justify_between()
                .items_end()
                .children(axis_labels),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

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

        // Cut intersecting the peak emits a non-empty fill.
        let filled = push_fade_band_fills(Shape::new(), &pts, 60.0, Color::WHITE);
        assert!(!filled.is_empty());
    }

    #[test]
    fn stacked_chart_and_usage_ring_handle_edge_series_and_pinch_points_safely() {
        let dark = Palette::dark();
        let light = Palette::light();

        // Edge inputs: empty, single-point, all-zero, all-proxy, all-direct, alternating pinch points.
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

        // Stacked band helper emits nothing when upper == lower and splits disjoint runs cleanly.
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

        // Usage ring across None / 0% / 50% / 99.8% / 130% never panics.
        for pct in [None, Some(0.0), Some(50.0), Some(99.8), Some(130.0)] {
            let _el = usage_ring_chart(pct, dark.accent_fill, "50%".into(), "已用", &dark);
        }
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
        let raw = sample_smooth_pts(&step_pts, 4);
        assert!(
            raw.iter().any(|pt| pt[1] < pad_top || pt[1] > baseline),
            "raw spline on steep step should exhibit vertical overshoot"
        );

        let clamped = sample_clamped_smooth_pts(&step_pts, 4, pad_top, baseline);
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
}
