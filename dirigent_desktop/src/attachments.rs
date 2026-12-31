use crate::images;
use crate::input::{Kind, token};
use crate::pictures::Blob;
use crate::uploads::Source;
use crate::view::file_name;
use anyhow::{Context, Result, ensure};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::path::PathBuf;
use uuid::Uuid;

const FILE_MIME: &str = "application/octet-stream";

#[derive(Clone)]
pub struct Attachment {
    pub id: Uuid,
    pub n: u32,
    pub content: Content,
    pub saved: Option<Saved>,
}

#[derive(Clone)]
pub enum Content {
    Image(Blob),
    File { name: String, picked: Option<PathBuf> },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Saved {
    pub host: String,
    pub path: String,
}

#[derive(Serialize, Deserialize)]
struct Stored {
    id: Uuid,
    file: Option<(String, Option<PathBuf>)>,
    saved: Option<Saved>,
}

impl Content {
    pub fn image(image: gpui::Image) -> Self {
        Self::Image(Blob::new(images::fit(image)))
    }

    pub fn read(path: PathBuf) -> Result<Self> {
        if let Some(image) = images::read(path.clone()) {
            return Ok(Self::image(image));
        }
        let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
        ensure!(path.to_str().is_some(), "Can't attach {name}: its path is not Unicode");
        File::open(&path).with_context(|| format!("Couldn't read {name}"))?;
        Ok(Self::File { name, picked: Some(path) })
    }
}

impl Attachment {
    pub fn new(n: u32, content: Content, saved: Option<Saved>) -> Self {
        Self { id: Uuid::new_v4(), n, content, saved }
    }

    pub fn saved_file(n: u32, host: &str, path: &str) -> Self {
        let content = Content::File { name: file_name(path).to_owned(), picked: None };
        Self::new(n, content, Some(Saved { host: host.to_owned(), path: path.to_owned() }))
    }

    pub fn from_wire(sent: dirigent_protocol::Attachment, place: usize, host: &str) -> Option<Self> {
        let n = sent.n.unwrap_or(place as u32 + 1);
        match sent.path {
            Some(path) if sent.mime_type == FILE_MIME => Some(Self::saved_file(n, host, &path)),
            path => {
                let blob = Blob::from_bytes(&sent.mime_type, BASE64.decode(&sent.data).ok()?)?;
                Some(Self::new(n, Content::Image(blob), path.map(|path| Saved { host: host.to_owned(), path })))
            }
        }
    }

    pub fn to_wire(&self, host: &str) -> dirigent_protocol::Attachment {
        let path = self.path_on(host).map(str::to_owned);
        let (mime, data) = match &self.content {
            Content::Image(blob) if path.is_none() => (blob.image.format.mime_type(), BASE64.encode(&blob.image.bytes)),
            Content::Image(blob) => (blob.image.format.mime_type(), String::new()),
            Content::File { .. } => (FILE_MIME, String::new()),
        };
        dirigent_protocol::Attachment { mime_type: mime.to_owned(), data, n: Some(self.n), path }
    }

    pub fn from_row(n: u32, mime: &str, bytes: Vec<u8>, stored: Option<&str>) -> Option<Self> {
        let Some(stored) = stored else { return Some(Self::new(n, Content::Image(Blob::from_bytes(mime, bytes)?), None)) };
        let Stored { id, file, saved } = serde_json::from_str(stored).ok()?;
        let content = match file {
            Some((name, picked)) => Content::File { name, picked },
            None => Content::Image(Blob::from_bytes(mime, bytes)?),
        };
        Some(Self { id, n, content, saved })
    }

    pub fn to_row(&self) -> (&str, &[u8], String) {
        let (mime, bytes, file) = match &self.content {
            Content::Image(blob) => (blob.image.format.mime_type(), blob.image.bytes.as_slice(), None),
            Content::File { name, picked } => (FILE_MIME, [].as_slice(), Some((name.clone(), picked.clone()))),
        };
        let stored = Stored { id: self.id, file, saved: self.saved.clone() };
        (mime, bytes, serde_json::to_string(&stored).unwrap_or_default())
    }

    pub fn path_on(&self, host: &str) -> Option<&str> {
        self.saved.as_ref().filter(|saved| saved.host == host).map(|saved| saved.path.as_str())
    }

    pub fn is_file(&self) -> bool {
        matches!(self.content, Content::File { .. })
    }

    pub fn name(&self) -> String {
        match &self.content {
            Content::Image(blob) => format!("image.{}", blob.image.format.extension()),
            Content::File { name, .. } => name.clone(),
        }
    }

    pub fn source(&self) -> Option<Source> {
        match &self.content {
            Content::Image(blob) => Some(Source::Image(blob.image.clone())),
            Content::File { picked, .. } => picked.clone().map(Source::File),
        }
    }

    pub fn token(&self) -> String {
        token(if self.is_file() { Kind::File } else { Kind::Image }, self.n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_picked_file_is_an_image_only_if_it_decodes() {
        let dir = std::env::temp_dir().join(format!("dirigent-attached-{}", Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let pick = |name: &str, bytes: &[u8]| {
            std::fs::write(dir.join(name), bytes).unwrap();
            Content::read(dir.join(name)).unwrap()
        };
        let mut png = std::io::Cursor::new(vec![]);
        image::RgbImage::new(4, 4).write_to(&mut png, image::ImageFormat::Png).unwrap();
        let png = png.into_inner();
        assert!(matches!(pick("shot.png", &png), Content::Image(_)));
        for (picked, bytes) in [("cut off.png", &png[..12]), ("notes.txt", b"hi"), ("empty", b"")] {
            assert!(matches!(pick(picked, bytes), Content::File { name, .. } if name == picked));
        }
        assert!(Content::read(dir.join("gone.txt")).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn only_an_image_that_is_not_on_the_host_travels_with_the_message() {
        let image = |saved| Attachment::new(1, Content::Image(Blob::from_bytes("image/png", vec![1]).unwrap()), saved);
        let on = |host: &str| Some(Saved { host: host.into(), path: "/d/image.png".into() });
        let wire = |a: Attachment| {
            let sent = a.to_wire("aurora");
            (sent.data, sent.path)
        };
        assert_eq!(wire(image(None)), ("AQ==".into(), None));
        assert_eq!(wire(image(on("local"))), ("AQ==".into(), None));
        assert_eq!(wire(image(on("aurora"))), (String::new(), Some("/d/image.png".into())));
        assert_eq!(wire(Attachment::saved_file(2, "aurora", "/d/a.pdf")), (String::new(), Some("/d/a.pdf".into())));
    }

    #[test]
    fn what_was_queued_comes_back_as_it_was() {
        let file = Attachment::saved_file(2, "aurora", "/d/a.pdf");
        let back = Attachment::from_wire(file.to_wire("aurora"), 0, "aurora").unwrap();
        assert_eq!((back.n, back.name(), back.saved), (2, "a.pdf".into(), file.saved));
        let queued =
            dirigent_protocol::Attachment { mime_type: "image/png".into(), data: "AQ==".into(), n: None, path: Some("/d/i.png".into()) };
        let back = Attachment::from_wire(queued, 0, "aurora").unwrap();
        assert_eq!((back.token(), back.path_on("aurora")), ("[image-1]".into(), Some("/d/i.png")));
    }
}
