//! A screenshot of a big screen is tens of MB as a PNG: more than a request can carry, and
//! more than models take (Anthropic scales anything past ~1568 px on the long edge down and rejects images over 5 MB).

#[cfg(not(target_os = "android"))]
use anyhow::Context as _;
use anyhow::Result;
use dirigent_service::images::{fit as fit_within, jpeg, upright_size};
use image::{DynamicImage, ImageDecoder, ImageReader};
use std::io::Cursor;
use std::path::PathBuf;
#[cfg(not(target_os = "android"))]
use std::{
    fs::File,
    io::{ErrorKind, Write},
    path::Path,
};

pub const MAX_EDGE: u32 = 1568;
/// Size past which an image is re-encoded, whatever its pixel size; well under the 5 MB the
/// API takes, base64 included.
pub const MAX_BYTES: usize = 2 << 20;
const JPEG_QUALITY: u8 = 85;

pub fn read(path: PathBuf) -> Option<gpui::Image> {
    let format = ImageReader::open(&path)
        .and_then(ImageReader::with_guessed_format)
        .inspect_err(|e| tracing::warn!("{}: {e}", path.display()))
        .ok()?
        .format()?;
    let format = gpui::ImageFormat::from_mime_type(format.to_mime_type())?;
    let bytes = std::fs::read(&path).ok()?;
    let decodes = upright_size(&bytes).is_some();
    decodes.then(|| gpui::Image::from_bytes(format, bytes))
}

pub fn save(image: &gpui::Image) -> Result<String> {
    let (name, extension) = (chrono::Local::now().format("dirigent-%Y-%m-%d-%H%M%S").to_string(), image.format.extension());
    #[cfg(target_os = "android")]
    {
        gpui_platform_android::save_image(&format!("{name}.{extension}"), image.format.mime_type(), &image.bytes)?;
        Ok("the gallery".into())
    }
    #[cfg(not(target_os = "android"))]
    {
        let home = || Some(dirs::home_dir()?.join("Downloads"));
        let dir = dirs::download_dir().or_else(home).context("there is no Downloads folder")?;
        std::fs::create_dir_all(&dir)?;
        let path = write_new(&dir, &name, extension, &image.bytes).with_context(|| dir.display().to_string())?;
        Ok(path.display().to_string())
    }
}

#[cfg(not(target_os = "android"))]
fn write_new(dir: &Path, name: &str, extension: &str, bytes: &[u8]) -> std::io::Result<PathBuf> {
    let mut path = dir.join(format!("{name}.{extension}"));
    let mut n = 1;
    let mut file = loop {
        match File::create_new(&path) {
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                n += 1;
                path = dir.join(format!("{name}-{n}.{extension}"));
            }
            created => break created?,
        }
    };
    file.write_all(bytes)?;
    Ok(path)
}

pub fn fit(image: gpui::Image) -> gpui::Image {
    match shrink(&image.bytes) {
        Some((format, bytes)) => gpui::Image::from_bytes(format, bytes),
        None => image,
    }
}

fn shrink(bytes: &[u8]) -> Option<(gpui::ImageFormat, Vec<u8>)> {
    let reader = ImageReader::new(Cursor::new(bytes)).with_guessed_format().ok()?;
    let taken =
        matches!(reader.format()?, image::ImageFormat::Png | image::ImageFormat::Jpeg | image::ImageFormat::Gif | image::ImageFormat::WebP);
    let mut decoder = reader.into_decoder().ok()?;
    let (w, h) = decoder.dimensions();
    if taken && w.max(h) <= MAX_EDGE && bytes.len() <= MAX_BYTES {
        return None;
    }
    // Turned upright first: the EXIF orientation doesn't survive the re-encode.
    let orientation = decoder.orientation().ok()?;
    let mut img = DynamicImage::from_decoder(decoder).ok()?;
    img.apply_orientation(orientation);
    let img = fit_within(img, MAX_EDGE);
    let mut png = Vec::new();
    img.write_to(Cursor::new(&mut png), image::ImageFormat::Png).ok()?;
    if png.len() <= MAX_BYTES {
        return Some((gpui::ImageFormat::Png, png));
    }
    Some((gpui::ImageFormat::Jpeg, jpeg(&img, JPEG_QUALITY)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgb, RgbImage};

    fn png(img: &RgbImage) -> Vec<u8> {
        let mut out = Vec::new();
        img.write_to(&mut Cursor::new(&mut out), image::ImageFormat::Png).unwrap();
        out
    }

    #[test]
    fn a_picture_saved_in_the_same_second_gets_a_name_of_its_own() {
        let dir = std::env::temp_dir().join(format!("dirigent-saved-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let saved = [b"one", b"two", b"six"].map(|bytes| write_new(&dir, "shot", "png", bytes).unwrap());
        assert_eq!(saved, ["shot.png", "shot-2.png", "shot-3.png"].map(|name| dir.join(name)));
        assert_eq!(saved.map(|path| std::fs::read(path).unwrap()), [b"one", b"two", b"six"]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn only_a_file_with_an_image_is_read() {
        let dir = std::env::temp_dir().join(format!("dirigent-images-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let file = |name: &str, bytes: &[u8]| {
            std::fs::write(dir.join(name), bytes).unwrap();
            dir.join(name)
        };
        let image = png(&RgbImage::new(4, 4));
        let mislabelled = read(file("photo.jpg", &image)).unwrap();
        assert_eq!((mislabelled.format, mislabelled.bytes), (gpui::ImageFormat::Png, image.clone()));
        assert!(read(file("cut off.png", &image[..12])).is_none());
        assert!(read(file("notes.txt", b"no image")).is_none());
        assert!(read(dir.join("gone.png")).is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn size(bytes: &[u8]) -> (u32, u32) {
        image::load_from_memory(bytes).unwrap().into_rgb8().dimensions()
    }

    #[test]
    fn small_images_stay() {
        assert!(shrink(&png(&RgbImage::new(MAX_EDGE, 20))).is_none());
    }

    #[test]
    fn big_screenshots_scale_to_the_long_edge() {
        let (format, bytes) = shrink(&png(&RgbImage::new(2000, 1000))).unwrap();
        assert_eq!(format, gpui::ImageFormat::Png);
        assert_eq!(size(&bytes), (MAX_EDGE, 784));
    }

    #[test]
    fn noisy_images_fall_back_to_jpeg() {
        let mut seed = 1u32;
        let noise = RgbImage::from_fn(1000, 1000, |_, _| {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            let [_, r, g, b] = seed.to_le_bytes();
            Rgb([r, g, b])
        });
        let original = png(&noise);
        assert!(original.len() > MAX_BYTES);
        let (format, bytes) = shrink(&original).unwrap();
        assert_eq!(format, gpui::ImageFormat::Jpeg);
        assert!(bytes.len() < original.len());
        assert_eq!(size(&bytes), (1000, 1000));
    }
}
