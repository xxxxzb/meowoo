use image::{Rgba, RgbaImage};
use std::{env, fs, path::PathBuf};

fn linear(value: f32) -> f32 {
    let c = value / 255.0;
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let logo = "assets/brand-logo.png";
    println!("cargo::rerun-if-changed={logo}");
    let mut pixels = image::open(logo)?.into_rgba8();
    assert_eq!(pixels.dimensions(), (256, 256));
    let dir = PathBuf::from(env::var_os("OUT_DIR").ok_or("missing OUT_DIR")?);
    fs::write(dir.join("brand.rgba"), pixels.as_raw())?;

    // Match Rune's linear-light premultiplied mip levels. Its RGBA input expects straight alpha.
    let samples: [f32; 256] = std::array::from_fn(|n| linear(n as f32));
    let thresholds: [f32; 255] = std::array::from_fn(|n| linear(n as f32 + 0.5));
    let encode = |v: f32| thresholds.partition_point(|&t| t <= v) as u8;
    for edge in [128, 64, 32] {
        pixels = RgbaImage::from_fn(edge, edge, |x, y| {
            let mut sum = [0.0; 4];
            for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                let p = pixels.get_pixel(2 * x + dx, 2 * y + dy);
                let a = f32::from(p[3]) / 255.0;
                for i in 0..3 {
                    sum[i] += samples[p[i] as usize] * if edge == 128 { a } else { 1.0 };
                }
                sum[3] += a;
            }
            let a = (sum[3] * 0.25 * 255.0).round() as u8;
            let channel = |i: usize| encode((sum[i] * 0.25).min(f32::from(a) / 255.0));
            Rgba([channel(0), channel(1), channel(2), a])
        });
        if edge == 128 {
            continue;
        }
        let mut straight = pixels.clone();
        for p in straight.pixels_mut() {
            let a = f32::from(p[3]) / 255.0;
            for channel in &mut p.0[..3] {
                let n = samples.partition_point(|&v| encode(v * a) < *channel);
                assert_eq!(encode(samples[n] * a), *channel);
                *channel = n as u8;
            }
        }
        fs::write(dir.join(format!("brand-{edge}.rgba")), straight.as_raw())?;
    }
    Ok(())
}
