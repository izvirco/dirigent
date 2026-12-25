pub use dirigent_agent::picture::{fit, jpeg};
use image::ImageDecoder;
use image::metadata::Orientation::{Rotate90, Rotate90FlipH, Rotate270, Rotate270FlipH};

/// Width and height of the image in `bytes`, from its header alone, turned the way gpui
/// draws it (EXIF orientation).
pub fn upright_size(bytes: &[u8]) -> Option<[u32; 2]> {
    let mut decoder = image::ImageReader::new(std::io::Cursor::new(bytes)).with_guessed_format().ok()?.into_decoder().ok()?;
    let (w, h) = decoder.dimensions();
    if w == 0 || h == 0 {
        return None;
    }
    let turned = matches!(decoder.orientation().ok()?, Rotate90 | Rotate270 | Rotate90FlipH | Rotate270FlipH);
    Some(if turned { [h, w] } else { [w, h] })
}
