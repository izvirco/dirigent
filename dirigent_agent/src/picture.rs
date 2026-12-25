use fast_image_resize::{ResizeOptions, Resizer};
use image::DynamicImage;
use jpeg_encoder::{ColorType, Encoder, SamplingFactor};

pub fn fit(image: DynamicImage, longest_side: u32) -> DynamicImage {
    let (width, height) = (image.width(), image.height());
    if width.max(height) <= longest_side {
        return image;
    }
    let scale = longest_side as f64 / width.max(height) as f64;
    let side = |side: u32| ((side as f64 * scale).round() as u32).max(1);
    resize(&image, side(width), side(height))
}

pub fn resize(image: &DynamicImage, width: u32, height: u32) -> DynamicImage {
    let mut resized = DynamicImage::new(width, height, image.color());
    // By alpha it blackens what is transparent, which shows once a JPEG drops the alpha.
    let options = ResizeOptions::new().use_alpha(false);
    Resizer::new().resize(image, &mut resized, &options).expect("both have pixels of the same type");
    resized
}

pub fn jpeg(image: &DynamicImage, quality: u8) -> Option<Vec<u8>> {
    let (width, height) = (image.width().try_into().ok()?, image.height().try_into().ok()?);
    let mut out = vec![];
    let mut encoder = Encoder::new(&mut out, quality);
    // Text on a screenshot blurs with less colour than this.
    encoder.set_sampling_factor(SamplingFactor::F_1_1);
    match image {
        DynamicImage::ImageRgba8(rgba) => encoder.encode(rgba, width, height, ColorType::Rgba),
        other => encoder.encode(&other.to_rgb8(), width, height, ColorType::Rgb),
    }
    .ok()
    .map(|()| out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ColorType, Rgba, RgbaImage};

    #[test]
    fn a_picture_keeps_its_shape_and_what_it_shows() {
        let halves = RgbaImage::from_fn(3000, 1500, |x, _| if x < 1500 { Rgba([250, 20, 20, 255]) } else { Rgba([20, 20, 250, 255]) });
        let small = fit(halves.into(), 1000);
        assert_eq!((small.width(), small.height()), (1000, 500));
        let seen = image::load_from_memory(&jpeg(&small, 80).unwrap()).unwrap().to_rgb8();
        let near = |x: u32, colour: [u8; 3]| seen.get_pixel(x, 250).0.iter().zip(colour).all(|(a, b)| a.abs_diff(b) < 8);
        assert!(near(100, [250, 20, 20]) && near(900, [20, 20, 250]), "{:?} {:?}", seen.get_pixel(100, 250), seen.get_pixel(900, 250));
        let untouched = fit(small.clone(), 1000);
        assert_eq!(untouched, small);
    }

    #[test]
    fn a_transparent_page_keeps_its_colour_as_a_jpeg() {
        let small = fit(RgbaImage::from_pixel(400, 200, Rgba([255, 255, 255, 0])).into(), 100);
        let seen = image::load_from_memory(&jpeg(&small, 80).unwrap()).unwrap().to_rgb8();
        assert!(seen.pixels().all(|pixel| pixel.0.iter().all(|value| *value > 250)), "{:?}", seen.get_pixel(50, 25));
    }

    #[test]
    fn every_kind_of_picture_is_resized_and_becomes_a_jpeg() {
        use ColorType::*;
        for kind in [L8, La8, Rgb8, Rgba8, L16, La16, Rgb16, Rgba16, Rgb32F, Rgba32F] {
            let small = fit(DynamicImage::new(400, 200, kind), 100);
            assert_eq!((small.width(), small.height(), small.color()), (100, 50, kind));
            assert!(image::load_from_memory(&jpeg(&small, 80).unwrap()).is_ok(), "{kind:?}");
        }
    }
}
