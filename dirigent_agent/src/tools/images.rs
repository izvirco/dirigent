use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader};
use std::io::Cursor;

const MAX_SIDE: u32 = 2000;
/// 4.5 MB of base64: headroom below Anthropic's 5 MB.
const MAX_BASE64: usize = 4_718_592;
const QUALITIES: [u8; 4] = [80, 70, 55, 40];

#[derive(Debug, Clone, PartialEq)]
pub struct Image {
    pub mime: String,
    pub data: Vec<u8>,
    pub notes: Vec<String>,
}

pub fn sniff(head: &[u8]) -> Option<&'static str> {
    const PNG: &[u8] = &[0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a];
    if head.starts_with(&[0xff, 0xd8, 0xff]) {
        // 0xf7: JPEG-LS, which nothing decodes.
        return (head.get(3) != Some(&0xf7)).then_some("image/jpeg");
    }
    if head.starts_with(PNG) {
        let ihdr = head.len() >= 16 && head[8..12] == [0, 0, 0, 13] && &head[12..16] == b"IHDR";
        return (ihdr && !animated_png(head)).then_some("image/png");
    }
    if head.starts_with(b"GIF87a") || head.starts_with(b"GIF89a") {
        return Some("image/gif");
    }
    if head.starts_with(b"RIFF") && head.get(8..12) == Some(b"WEBP") {
        return Some("image/webp");
    }
    if head.starts_with(b"BM") && bmp(head) {
        return Some("image/bmp");
    }
    None
}

/// An `acTL` chunk before the first `IDAT`: an animation.
fn animated_png(head: &[u8]) -> bool {
    let mut at = 8;
    while at + 8 <= head.len() {
        let len = u32::from_be_bytes(head[at..at + 4].try_into().unwrap()) as usize;
        match &head[at + 4..at + 8] {
            b"acTL" => return true,
            b"IDAT" => return false,
            _ => at += 8 + len + 4,
        }
    }
    false
}

/// A `BM` file with a header that makes sense: plenty of other files start with those letters.
fn bmp(head: &[u8]) -> bool {
    if head.len() < 30 {
        return false;
    }
    let u32_at = |i: usize| u32::from_le_bytes(head[i..i + 4].try_into().unwrap());
    let u16_at = |i: usize| u16::from_le_bytes(head[i..i + 2].try_into().unwrap());
    let (file_size, pixels_at, header) = (u32_at(2), u32_at(10), u32_at(14));
    let (planes, bits) = match header {
        12 => (u16_at(22), u16_at(24)),
        40..=124 => (u16_at(26), u16_at(28)),
        _ => return false,
    };
    (file_size == 0 || (file_size >= 26 && pixels_at < file_size))
        && pixels_at >= 14 + header
        && planes == 1
        && [1, 4, 8, 16, 24, 32].contains(&bits)
}

pub fn process(bytes: &[u8]) -> Result<Image, String> {
    let base64_len = bytes.len().div_ceil(3) * 4;
    let omitted = |why: &str| format!("[Image omitted: {why}.]");
    let (image, format) = decode(bytes)
        .ok_or_else(|| omitted("it could not be decoded, so it is damaged, still being written, or in a format that is not supported"))?;
    let mime = format.to_mime_type();
    let supported = matches!(format, ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::Gif | ImageFormat::WebP);
    let (width, height) = (image.width(), image.height());
    if supported && width <= MAX_SIDE && height <= MAX_SIDE && base64_len < MAX_BASE64 {
        if format == ImageFormat::Png
            && !transparent(&image)
            && let Some(data) = jpeg(&image, QUALITIES[0]).filter(|jpeg| jpeg.len() < bytes.len())
        {
            return Ok(Image { mime: "image/jpeg".into(), data, notes: vec![] });
        }
        return Ok(Image { mime: mime.into(), data: bytes.to_vec(), notes: vec![] });
    }
    let scale = (MAX_SIDE as f64 / width as f64).min(MAX_SIDE as f64 / height as f64).min(1.);
    let (mut w, mut h) = (((width as f64 * scale).round() as u32).max(1), ((height as f64 * scale).round() as u32).max(1));
    loop {
        let scaled =
            if (w, h) == (width, height) { image.clone() } else { image.resize_exact(w, h, image::imageops::FilterType::Lanczos3) };
        if let Some((mime_out, data)) = encode(&scaled) {
            let mut notes = vec![];
            if !supported {
                notes.push(format!("[Image converted from {mime} to {mime_out}.]"));
            }
            if (w, h) != (width, height) {
                let factor = width as f64 / w as f64;
                notes.push(format!(
                    "[Image: original {width}x{height}, displayed at {w}x{h}. Multiply coordinates by {factor:.2} to map to original image.]"
                ));
            }
            return Ok(Image { mime: mime_out.into(), data, notes });
        }
        if (w, h) == (1, 1) {
            return Err(omitted("could not be resized below the inline image size limit"));
        }
        (w, h) = ((w * 3 / 4).max(1), (h * 3 / 4).max(1));
    }
}

fn decode(bytes: &[u8]) -> Option<(DynamicImage, ImageFormat)> {
    let reader = ImageReader::new(Cursor::new(bytes)).with_guessed_format().ok()?;
    let format = reader.format()?;
    let mut decoder = reader.into_decoder().ok()?;
    let orientation = decoder.orientation().ok()?;
    let mut image = DynamicImage::from_decoder(decoder).ok()?;
    image.apply_orientation(orientation);
    Some((image, format))
}

fn transparent(image: &DynamicImage) -> bool {
    image.color().has_alpha() && image.to_rgba8().pixels().any(|pixel| pixel[3] < u8::MAX)
}

fn jpeg(image: &DynamicImage, quality: u8) -> Option<Vec<u8>> {
    let mut out = vec![];
    let encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, quality);
    image.to_rgb8().write_with_encoder(encoder).ok().map(|()| out)
}

fn encode(image: &DynamicImage) -> Option<(&'static str, Vec<u8>)> {
    let fits = |data: &Vec<u8>| data.len().div_ceil(3) * 4 < MAX_BASE64;
    let png = {
        let mut out = Cursor::new(vec![]);
        image.write_to(&mut out, ImageFormat::Png).ok().map(|()| out.into_inner())
    };
    let first = jpeg(image, QUALITIES[0]);
    let mut candidates = vec![("image/png", png), ("image/jpeg", first)];
    if let (Some(p), Some(j)) = (&candidates[0].1, &candidates[1].1)
        && j.len() < p.len()
    {
        candidates.swap(0, 1);
    }
    for (mime, data) in candidates {
        if let Some(data) = data.filter(fits) {
            return Some((mime, data));
        }
    }
    QUALITIES[1..].iter().find_map(|q| jpeg(image, *q).filter(fits)).map(|data| ("image/jpeg", data))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png(width: u32, height: u32) -> Vec<u8> {
        let mut out = Cursor::new(vec![]);
        DynamicImage::new_rgb8(width, height).write_to(&mut out, ImageFormat::Png).unwrap();
        out.into_inner()
    }

    #[test]
    fn small_images_go_as_they_are_and_big_ones_are_scaled() {
        let small = png(10, 10);
        assert_eq!(sniff(&small), Some("image/png"));
        assert_eq!(process(&small).unwrap(), Image { mime: "image/png".into(), data: small, notes: vec![] });
        let big = process(&png(4000, 1000)).unwrap();
        assert_eq!(
            big.notes,
            ["[Image: original 4000x1000, displayed at 2000x500. Multiply coordinates by 2.00 to map to original image.]"]
        );
        let scaled = image::load_from_memory(&big.data).unwrap();
        assert_eq!((scaled.width(), scaled.height()), (2000, 500));
        let mut bmp = Cursor::new(vec![]);
        DynamicImage::new_rgb8(4, 4).write_to(&mut bmp, ImageFormat::Bmp).unwrap();
        let bmp = bmp.into_inner();
        assert_eq!(sniff(&bmp), Some("image/bmp"));
        let converted = process(&bmp).unwrap();
        assert_eq!((converted.mime.as_str(), converted.notes.len()), ("image/png", 1));
        assert!(process(b"not an image").is_err());
        assert_eq!(sniff(b"BM, said the cow"), None);
    }

    fn noisy(width: u32, height: u32, corner_alpha: u8) -> Vec<u8> {
        let mut seed = 1u32;
        let mut image = image::RgbaImage::from_fn(width, height, |x, y| {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            let noise = (seed >> 28) as u8;
            image::Rgba([(x / 16) as u8 + noise, (y / 16) as u8 + noise, 90 + noise, 255])
        });
        image.get_pixel_mut(0, 0)[3] = corner_alpha;
        let mut out = Cursor::new(vec![]);
        image.write_to(&mut out, ImageFormat::Png).unwrap();
        out.into_inner()
    }

    #[test]
    fn an_image_that_is_still_being_written_is_refused() {
        let whole = image::load_from_memory(&noisy(400, 300, 0)).unwrap();
        for (format, mime) in [(ImageFormat::Png, "image/png"), (ImageFormat::Gif, "image/gif"), (ImageFormat::WebP, "image/webp")] {
            let mut file = Cursor::new(vec![]);
            whole.write_to(&mut file, format).unwrap();
            let file = file.into_inner();
            assert_eq!(process(&file).unwrap().data, file, "{mime}");
            let half = &file[..file.len() / 2];
            assert_eq!(sniff(half), Some(mime));
            assert!(process(half).is_err(), "{mime}");
        }
    }

    #[test]
    fn a_big_screenshot_goes_as_a_jpeg_of_the_same_size() {
        let screenshot = noisy(1200, 800, 255);
        assert!(screenshot.len().div_ceil(3) * 4 < MAX_BASE64);
        let sent = process(&screenshot).unwrap();
        assert_eq!((sent.mime.as_str(), sniff(&sent.data), sent.notes.len()), ("image/jpeg", Some("image/jpeg"), 0));
        assert!(sent.data.len() * 3 < screenshot.len(), "{} of {}", sent.data.len(), screenshot.len());
        let seen = image::load_from_memory(&sent.data).unwrap();
        assert_eq!((seen.width(), seen.height()), (1200, 800));
        assert_eq!(process(&sent.data).unwrap(), sent);
    }

    #[test]
    fn a_png_with_transparency_stays_as_it_is() {
        let sprite = noisy(400, 300, 0);
        assert_eq!(process(&sprite).unwrap(), Image { mime: "image/png".into(), data: sprite, notes: vec![] });
    }
}
