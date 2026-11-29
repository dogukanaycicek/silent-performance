//! Placeholder app icon drawn in code (three-blade fan on a rounded square), so the app needs no
//! image files yet. Supersampled for smooth edges at tray size.

use slint::{Image, Rgba8Pixel, SharedPixelBuffer};

const BACKGROUND: (f32, f32, f32) = (16.0, 36.0, 43.0);
const BLADE: (f32, f32, f32) = (94.0, 234.0, 212.0);
const SAMPLES: u32 = 4;

fn inside_rounded_square(x: f32, y: f32, radius: f32) -> bool {
    let dx = (x.abs() - (1.0 - radius)).max(0.0);
    let dy = (y.abs() - (1.0 - radius)).max(0.0);
    dx * dx + dy * dy <= radius * radius
}

fn rotate(x: f32, y: f32, angle: f32) -> (f32, f32) {
    let (s, c) = angle.sin_cos();
    (x * c - y * s, x * s + y * c)
}

fn inside_fan(x: f32, y: f32) -> bool {
    if x * x + y * y <= 0.14 * 0.14 {
        return true;
    }
    (0..3).any(|k| {
        let (qx, qy) = rotate(x, y, -(k as f32) * std::f32::consts::TAU / 3.0);
        let (vx, vy) = rotate(qx, qy + 0.40, -0.55);
        (vx / 0.21).powi(2) + (vy / 0.37).powi(2) <= 1.0
    })
}

pub fn app_icon(size: u32) -> Image {
    let mut buffer = SharedPixelBuffer::<Rgba8Pixel>::new(size, size);
    let pixels = buffer.make_mut_slice();
    for py in 0..size {
        for px in 0..size {
            let (mut bg, mut blade) = (0u32, 0u32);
            for sy in 0..SAMPLES {
                for sx in 0..SAMPLES {
                    let x = ((px * SAMPLES + sx) as f32 + 0.5) / (size * SAMPLES) as f32 * 2.0 - 1.0;
                    let y = ((py * SAMPLES + sy) as f32 + 0.5) / (size * SAMPLES) as f32 * 2.0 - 1.0;
                    if inside_rounded_square(x, y, 0.42) {
                        if inside_fan(x, y) {
                            blade += 1;
                        } else {
                            bg += 1;
                        }
                    }
                }
            }
            let total = (SAMPLES * SAMPLES) as f32;
            let covered = (bg + blade) as f32;
            let pixel = &mut pixels[(py * size + px) as usize];
            if covered == 0.0 {
                *pixel = Rgba8Pixel::new(0, 0, 0, 0);
                continue;
            }
            let mix = |b: f32, f: f32| ((b * bg as f32 + f * blade as f32) / covered).round() as u8;
            *pixel = Rgba8Pixel::new(
                mix(BACKGROUND.0, BLADE.0),
                mix(BACKGROUND.1, BLADE.1),
                mix(BACKGROUND.2, BLADE.2),
                (covered / total * 255.0).round() as u8,
            );
        }
    }
    Image::from_rgba8(buffer)
}
