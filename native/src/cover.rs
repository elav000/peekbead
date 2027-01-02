use image::{RgbaImage, imageops::FilterType};
use slint::{Image, Rgba8Pixel, SharedPixelBuffer};

/// Fit and mask a cover once when its art, size, or style changes.
pub fn styled(source: &RgbaImage, size: u32, contain: bool, radius: f32, edge: f32) -> Image {
    let source = image::DynamicImage::ImageRgba8(source.clone());
    let fitted = if contain {
        source.resize(size, size, FilterType::Triangle)
    } else {
        source.resize_to_fill(size, size, FilterType::Triangle)
    };
    let mut pixels = fitted.into_rgba8();
    let half_width = pixels.width() as f32 / 2.0;
    let half_height = pixels.height() as f32 / 2.0;
    let radius = radius.min(half_width).min(half_height);
    for (x, y, pixel) in pixels.enumerate_pixels_mut() {
        let dx = (x as f32 + 0.5 - half_width).abs() - (half_width - radius);
        let dy = (y as f32 + 0.5 - half_height).abs() - (half_height - radius);
        let distance = dx.max(0.0).hypot(dy.max(0.0)) + dx.max(dy).min(0.0) - radius;
        let alpha = ((0.5 - distance) / edge.max(1.0)).clamp(0.0, 1.0);
        pixel.0[3] = (f32::from(pixel.0[3]) * alpha).round() as u8;
    }
    image(&pixels)
}

/// Send only pixels across threads; Slint image handles are local to the UI.
pub struct Slide {
    pub cover: RgbaImage,
    pub fill: RgbaImage,
}

// Keep these thresholds and stops in sync with backgroundPalette in web/art-mode.js.
fn palette(sample: &RgbaImage) -> Option<([u8; 3], [u8; 3])> {
    let count = sample.width() * sample.height();
    let mut hist = [[0u32; 256]; 3];
    for p in sample.pixels() {
        for (channel, bins) in hist.iter_mut().enumerate() {
            bins[p[channel] as usize] += 1;
        }
    }
    let median = hist.map(|bins| {
        let mut sum = 0;
        bins.iter()
            .position(|n| {
                sum += n;
                sum > count / 2
            })
            .unwrap_or(0) as u8
    });
    let mut flat = 0;
    let mut core = 0;
    let mut accent = [0u32; 3];
    let mut accents = 0;
    for p in sample.pixels() {
        let distance = p[0]
            .abs_diff(median[0])
            .max(p[1].abs_diff(median[1]))
            .max(p[2].abs_diff(median[2]));
        flat += u32::from(distance <= 24);
        core += u32::from(distance <= 12);
        let high = p[0].max(p[1]).max(p[2]);
        let low = p[0].min(p[1]).min(p[2]);
        if high - low >= 64 {
            accents += 1;
            for i in 0..3 {
                accent[i] += u32::from(p[i]);
            }
        }
    }
    // A narrow tonal range alone can also describe a low-contrast photograph.
    if count == 0 || flat * 5 < count * 4 || core * 3 < count * 2 {
        return None;
    }
    if median.iter().all(|&c| c <= 32) {
        let inner = if accents * 100 >= count {
            accent.map(|sum| 38 + (sum / accents / 3) as u8)
        } else {
            [64, 66, 72]
        };
        return Some((inner, [9, 10, 13]));
    }
    if median.iter().all(|&c| c >= 224) {
        return Some(([130, 124, 116], [44, 42, 41]));
    }
    Some((median.map(|c| 36 + c / 5 * 2), median.map(|c| 8 + c / 10)))
}

fn background(sample: &RgbaImage) -> RgbaImage {
    if let Some((inner, outer)) = palette(sample) {
        // An exact 8× scale at 800px keeps the software renderer's glow centered.
        return RgbaImage::from_fn(100, 100, |x, y| {
            let radius = (x as f32 - 49.5).hypot(y as f32 - 49.5) / 100.0;
            let t = ((radius - 0.24) / 0.36).clamp(0.0, 1.0);
            let t = t * t * (3.0 - 2.0 * t);
            let channel = |i: usize| {
                (f32::from(inner[i]) * (1.0 - t) + f32::from(outer[i]) * t).round() as u8
            };
            image::Rgba([channel(0), channel(1), channel(2), 255])
        });
    }
    let mut fill = image::imageops::blur(sample, 3.0);
    for pixel in fill.pixels_mut() {
        for channel in &mut pixel.0[..3] {
            *channel = (u16::from(*channel) * 35 / 100) as u8;
        }
    }
    fill
}

impl Slide {
    // Dashboard photos arrive already fitted; neither source needs the fullscreen fill.
    pub fn compact(bytes: &[u8], album: bool) -> Option<Self> {
        let image = image::load_from_memory(bytes).ok()?;
        let fitted = if album {
            image.resize(238, 238, FilterType::Triangle)
        } else {
            image
        };
        Some(Self {
            cover: fitted.into_rgba8(),
            fill: Default::default(),
        })
    }

    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let cover = image::load_from_memory(bytes).ok()?;
        let small = cover.thumbnail(96, 96).into_rgba8();
        let fill = background(&small);
        Some(Self {
            cover: cover.into_rgba8(),
            fill,
        })
    }
}

pub fn image(pixels: &RgbaImage) -> Image {
    Image::from_rgba8(SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(
        pixels.as_raw(),
        pixels.width(),
        pixels.height(),
    ))
}

#[cfg(test)]
mod adaptive_background {
    use super::*;
    use image::Rgba;

    #[test]
    fn photographs_and_grayscale_keep_the_original_blur() {
        let bytes = include_bytes!("../../web/demo-cover.webp");
        let demo = image::load_from_memory(bytes)
            .unwrap()
            .thumbnail(96, 96)
            .into_rgba8();
        assert_eq!(palette(&demo), None);
        let mut expected = image::imageops::blur(&demo, 3.0);
        for pixel in expected.pixels_mut() {
            for channel in &mut pixel.0[..3] {
                *channel = (u16::from(*channel) * 35 / 100) as u8;
            }
        }
        assert!(Slide::decode(bytes).unwrap().fill == expected);
        let ramp = RgbaImage::from_fn(96, 96, |x, _| {
            let v = (x * 255 / 95) as u8;
            Rgba([v, v, v, 255])
        });
        assert_eq!(palette(&ramp), None);
    }

    #[test]
    fn low_contrast_detail_keeps_blur() {
        let detail = RgbaImage::from_fn(96, 96, |x, y| {
            let v = 8 + ((x + 7 * y) % 48) as u8;
            Rgba([v, v, v, 255])
        });
        assert_eq!(palette(&detail), None);
    }

    #[test]
    fn dim_saturated_accent_tints_charcoal() {
        let sample =
            RgbaImage::from_fn(50, 50, |x, _| Rgba([0, if x < 2 { 90 } else { 0 }, 0, 255]));
        assert_eq!(palette(&sample), Some(([38, 68, 38], [9, 10, 13])));
    }

    #[test]
    fn dark_accents_ignore_type_and_noise() {
        let mut sample = RgbaImage::from_fn(100, 50, |x, y| match x {
            0..=4 => Rgba([240, 240, 240, 255]),
            5 if y == 0 => Rgba([255, 0, 0, 255]),
            _ => Rgba([x as u8 % 10, 4, 7, 255]),
        });
        assert_eq!(palette(&sample), Some(([64, 66, 72], [9, 10, 13])));
        for x in 10..14 {
            for y in 0..50 {
                sample.put_pixel(x, y, Rgba([240, 24, 12, 255]));
            }
        }
        let (inner, _) = palette(&sample).unwrap();
        assert!(inner[0] > inner[1] + 40);
    }

    #[test]
    fn flat_sleeves_have_shaded_margins_and_untouched_art() {
        for (color, inner, outer) in [
            ([0, 0, 0, 255], [64, 66, 72], [9, 10, 13]),
            ([255; 4], [130, 124, 116], [44, 42, 41]),
            ([0, 0, 240, 255], [36, 36, 132], [8, 8, 32]),
        ] {
            let source = RgbaImage::from_pixel(96, 96, Rgba(color));
            assert_eq!(palette(&source), Some((inner, outer)));
            let mut png = std::io::Cursor::new(Vec::new());
            source.write_to(&mut png, image::ImageFormat::Png).unwrap();
            let slide = Slide::decode(png.get_ref()).unwrap();
            assert!(source == slide.cover);
            assert_eq!(slide.fill.dimensions(), (100, 100));
            assert_ne!(slide.fill.get_pixel(19, 50), slide.fill.get_pixel(0, 0));
            assert_eq!(slide.fill.get_pixel(0, 0), slide.fill.get_pixel(99, 99));
        }
    }
}
