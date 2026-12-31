use crate::images;
use crate::input::{Kind, token};
use crate::pictures::Blob;
use anyhow::{Context, Result};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use dirigent_protocol::{AttachedFile, MAX_MESSAGE};
use std::fs::File;
use std::io::Read;
use std::path::PathBuf;
use std::sync::Arc;

pub const MAX_BYTES: usize = 20 << 20;
const _: () = assert!(MAX_BYTES * 2 < MAX_MESSAGE);

const FILE_MIME: &str = "application/octet-stream";

#[derive(Clone)]
pub struct Attachment {
    pub n: u32,
    pub content: Attached,
}

#[derive(Clone)]
pub enum Attached {
    Image(Blob),
    File { name: String, bytes: Arc<[u8]> },
    SavedFile { path: String },
}

impl Attached {
    pub fn image(image: gpui::Image) -> Self {
        Self::Image(Blob::new(images::fit(image)))
    }

    pub fn read(path: PathBuf) -> Result<Self> {
        if let Some(image) = images::read(path.clone()) {
            return Ok(Self::image(image));
        }
        let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let mut bytes = vec![];
        let one_too_many = MAX_BYTES as u64 + 1;
        File::open(&path)
            .and_then(|file| file.take(one_too_many).read_to_end(&mut bytes))
            .with_context(|| format!("Couldn't read {name}"))?;
        Ok(Self::File { name, bytes: bytes.into() })
    }

    pub fn bytes(&self) -> &[u8] {
        match self {
            Self::Image(blob) => &blob.image.bytes,
            Self::File { bytes, .. } => bytes,
            Self::SavedFile { .. } => &[],
        }
    }

    pub fn mime(&self) -> &'static str {
        match self {
            Self::Image(blob) => blob.image.format.mime_type(),
            Self::File { .. } | Self::SavedFile { .. } => FILE_MIME,
        }
    }

    pub fn file(&self) -> Option<AttachedFile> {
        match self {
            Self::Image(_) => None,
            Self::File { name, .. } => Some(AttachedFile::Named(name.clone())),
            Self::SavedFile { path } => Some(AttachedFile::Saved(path.clone())),
        }
    }
}

impl Attachment {
    pub fn new(n: u32, mime: &str, bytes: Vec<u8>, file: Option<AttachedFile>) -> Option<Self> {
        let content = match file {
            None => Attached::Image(Blob::from_bytes(mime, bytes)?),
            Some(AttachedFile::Named(name)) => Attached::File { name, bytes: bytes.into() },
            Some(AttachedFile::Saved(path)) => Attached::SavedFile { path },
        };
        Some(Self { n, content })
    }

    pub fn from_wire(sent: dirigent_protocol::Attachment, place: usize) -> Option<Self> {
        let bytes = BASE64.decode(&sent.data).ok()?;
        Self::new(sent.n.unwrap_or(place as u32 + 1), &sent.mime_type, bytes, sent.file)
    }

    pub fn to_wire(&self) -> dirigent_protocol::Attachment {
        dirigent_protocol::Attachment {
            mime_type: self.content.mime().to_owned(),
            data: BASE64.encode(self.content.bytes()),
            n: Some(self.n),
            file: self.content.file(),
        }
    }

    pub fn token(&self) -> String {
        let kind = if matches!(self.content, Attached::Image(_)) { Kind::Image } else { Kind::File };
        token(kind, self.n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_picked_file_is_an_image_only_if_it_decodes() {
        let dir = std::env::temp_dir().join(format!("dirigent-attached-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let pick = |name: &str, bytes: &[u8]| {
            std::fs::write(dir.join(name), bytes).unwrap();
            Attached::read(dir.join(name)).unwrap()
        };
        let mut png = std::io::Cursor::new(vec![]);
        image::RgbImage::new(4, 4).write_to(&mut png, image::ImageFormat::Png).unwrap();
        let png = png.into_inner();
        assert!(matches!(pick("shot.png", &png), Attached::Image(_)));
        for (name, bytes) in [("cut off.png", &png[..12]), ("notes.txt", b"hi"), ("empty", b"")] {
            let picked = pick(name, bytes);
            assert_eq!((picked.file(), picked.bytes()), (Some(AttachedFile::Named(name.into())), bytes));
        }
        assert!(Attached::read(dir.join("gone.txt")).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn attachments_come_back_from_the_wire_as_they_were() {
        let image = Attached::Image(Blob::from_bytes("image/png", vec![1]).unwrap());
        let file = Attached::File { name: "a.pdf".into(), bytes: [2, 3].into() };
        let saved = Attached::SavedFile { path: "/d/b.pdf".into() };
        for (n, content) in (4..).zip([image, file, saved]) {
            let sent = Attachment { n, content };
            let back = Attachment::from_wire(sent.to_wire(), 0).unwrap();
            assert_eq!((back.token(), back.to_wire()), (sent.token(), sent.to_wire()));
        }
    }
}
