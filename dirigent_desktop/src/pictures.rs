use crate::app::{Dirigent, HostStatus, Pane};
use crate::view;
use base64::Engine;
use dirigent_protocol::{ClientMessage, ImageSizes};
use futures::channel::oneshot;
use futures::future::{FutureExt, Shared};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

const AT_ONCE: usize = 2;
const NEIGHBOURS: [isize; 4] = [1, -1, 2, -2];

type Size = (f32, f32);

#[derive(Clone)]
pub struct Blob {
    pub image: Arc<gpui::Image>,
    pub size: Option<Size>,
}

impl Blob {
    pub fn new(image: gpui::Image) -> Self {
        let size = dirigent_service::images::upright_size(&image.bytes).map(in_px);
        Self { image: Arc::new(image), size }
    }

    pub fn from_bytes(mime: &str, bytes: Vec<u8>) -> Option<Self> {
        let format = gpui::ImageFormat::from_mime_type(mime)?;
        Some(Self::new(gpui::Image::from_bytes(format, bytes)))
    }
}

fn in_px([w, h]: [u32; 2]) -> Size {
    (w as f32, h as f32)
}

/// Dropped with the answer, or the connection: `answer` hears of either as of a cancelled channel.
struct Asked {
    id: String,
    _pending: oneshot::Sender<()>,
    answer: Shared<oneshot::Receiver<()>>,
}

#[derive(Default)]
pub struct Blobs {
    loaded: HashMap<String, Blob>,
    sizes: HashMap<String, Size>,
    asked: HashMap<String, HashMap<u64, Asked>>,
    unavailable: HashSet<(String, String)>,
}

impl Blobs {
    pub fn get(&self, id: &str) -> Option<&Blob> {
        self.loaded.get(id)
    }

    pub fn size(&self, id: &str) -> Option<Size> {
        self.loaded.get(id).and_then(|b| b.size).or_else(|| self.sizes.get(id).copied())
    }

    pub fn unavailable(&self, host: &str, id: &str) -> bool {
        self.unavailable.contains(&(host.to_owned(), id.to_owned()))
    }

    pub fn learn_sizes(&mut self, sizes: ImageSizes) {
        self.sizes.extend(sizes.into_iter().map(|(id, size)| (id, in_px(size))));
    }

    pub fn arrived(&mut self, host: &str, request: u64, id: String, mime: &str, base64: &str) {
        self.asked.get_mut(host).map(|asked| asked.remove(&request));
        let bytes = base64::engine::general_purpose::STANDARD.decode(base64).ok();
        match bytes.and_then(|bytes| Blob::from_bytes(mime, bytes)) {
            Some(blob) => drop(self.loaded.insert(id, blob)),
            None => drop(self.unavailable.insert((host.to_owned(), id))),
        }
    }

    pub fn refused(&mut self, host: &str, request: u64) -> Option<String> {
        let Asked { id, .. } = self.asked.get_mut(host)?.remove(&request)?;
        self.unavailable.insert((host.to_owned(), id.clone()));
        Some(id)
    }

    pub fn disconnected(&mut self, host: &str) {
        self.asked.remove(host);
        self.unavailable.retain(|(h, _)| h != host);
    }

    fn on_its_way(&self, host: &str, id: &str) -> bool {
        self.asked.get(host).is_some_and(|asked| asked.values().any(|a| a.id == id))
    }

    pub fn answer(&self, id: &str) -> Option<Shared<oneshot::Receiver<()>>> {
        self.asked.values().flat_map(HashMap::values).find(|a| a.id == id).map(|a| a.answer.clone())
    }

    fn in_flight(&self, host: &str) -> usize {
        self.asked.get(host).map_or(0, HashMap::len)
    }
}

impl Dirigent {
    pub fn load_images_near(&mut self, ix: usize) {
        let images = |this: &Self, ix: usize| match &this.pane {
            Pane::Thread(t) => t.timeline.items.get(ix).map(view::item_images).unwrap_or_default(),
            _ => vec![],
        };
        let Some((host, last)) = self.open().and_then(|t| Some((t.host.clone(), t.timeline.items.len().checked_sub(1)?))) else { return };
        let ix = ix.min(last);
        self.load_images(images(self, ix), AT_ONCE);
        for near in NEIGHBOURS.iter().filter_map(|by| ix.checked_add_signed(*by)) {
            if self.blobs.in_flight(&host) > 0 {
                return;
            }
            self.load_images(images(self, near), AT_ONCE);
        }
    }

    pub fn load_step_images(&mut self, step: &view::Step, expanded: bool) {
        self.load_images(view::step_images(step, expanded), AT_ONCE);
    }

    pub fn unsized_images(&mut self) -> Vec<String> {
        let Pane::Thread(t) = &self.pane else { return vec![] };
        let mut ids: Vec<String> = t.timeline.images.iter().filter(|id| self.blobs.size(id).is_none()).cloned().collect();
        self.learn_cached_sizes(&ids);
        ids.retain(|id| self.blobs.size(id).is_none());
        ids
    }

    pub fn load_unsized_images(&mut self) {
        let sizes_on_their_way = self.open().is_some_and(|t| t.loading.is_some() || t.fetching.is_some());
        if sizes_on_their_way {
            return;
        }
        let ids = self.unsized_images();
        self.load_images(ids, usize::MAX);
    }

    fn learn_cached_sizes(&mut self, ids: &[String]) {
        for id in ids {
            if self.blobs.size(id).is_none()
                && let Some(size) = self.transcripts.image_size(id)
            {
                self.blobs.sizes.insert(id.clone(), in_px(size));
            }
        }
    }

    pub fn load_images(&mut self, ids: Vec<String>, at_once: usize) {
        let Some(host) = self.open().map(|t| t.host.clone()) else { return };
        self.learn_cached_sizes(&ids);
        for id in ids {
            if self.blobs.get(&id).is_some() || self.blobs.unavailable(&host, &id) || self.blobs.on_its_way(&host, &id) {
                continue;
            }
            let cached = self.cache.lock().unwrap().blob(&id);
            if let Some(blob) = cached.and_then(|(mime, bytes)| Blob::from_bytes(&mime, bytes)) {
                self.blobs.loaded.insert(id, blob);
                continue;
            }
            let connected = self.host(&host).is_some_and(|h| h.status == HostStatus::Connected);
            if connected && self.blobs.in_flight(&host) < at_once {
                let request = self.request(&host, |request| ClientMessage::GetBlob { id: request, blob_id: id.clone() });
                let (pending, answer) = oneshot::channel();
                let asked = Asked { id, _pending: pending, answer: answer.shared() };
                self.blobs.asked.entry(host.clone()).or_default().insert(request, asked);
            }
        }
    }
}
