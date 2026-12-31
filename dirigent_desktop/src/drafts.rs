use crate::app::{Dirigent, Menu, Target};
use crate::cache::Cache;
use crate::menu::{self, Side};
use dirigent_protocol::prompt_title;
use gpui::{AnyElement, Context};
use serde::{Deserialize, Serialize};

pub const NO_HOST: &str = "";

pub const LAST_MODEL_KEY: &str = "last_model";
pub const LAST_EFFORT_KEY: &str = "last_effort";
pub const LAST_TARGET_KEY: &str = "last_target";
pub const LAST_ISOLATE_KEY: &str = "last_isolate";

#[derive(Clone, Default, PartialEq, Debug, Serialize, Deserialize)]
pub struct Options {
    pub target: Option<Target>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub isolate: bool,
    pub base: Option<String>,
}

impl Options {
    pub fn last_used(cache: &Cache) -> Self {
        let target = cache.get(LAST_TARGET_KEY).and_then(|v| {
            let (host, project_id) = v.split_once('\n')?;
            Some(Target { host: host.into(), project_id: project_id.into() })
        });
        Self {
            target,
            model: cache.get(LAST_MODEL_KEY),
            effort: cache.get(LAST_EFFORT_KEY),
            isolate: cache.get(LAST_ISOLATE_KEY).as_deref() == Some("1"),
            base: None,
        }
    }
}

#[derive(Clone, PartialEq)]
pub struct DraftThread {
    pub id: String,
    pub title: Option<String>,
    pub options: Options,
}

pub fn new_id() -> String {
    uuid::Uuid::now_v7().to_string()
}

pub fn load(cache: &Cache) -> Vec<DraftThread> {
    let stored = cache.drafts_newest_first(NO_HOST).unwrap_or_default().into_iter();
    stored
        .map(|(id, text, options)| {
            let options = options.unwrap_or_else(|| Options::last_used(cache));
            DraftThread { id, title: prompt_title(&text), options }
        })
        .collect()
}

pub fn context_menu(this: &Dirigent, cx: &mut Context<Dirigent>) -> Option<AnyElement> {
    let Some(Menu::DraftActions { id, pointer }) = &this.menu else { return None };
    let id = id.clone();
    let delete = menu::danger("delete-draft", "Delete draft", move |this, cx| this.delete_draft(&id, cx), cx);
    Some(menu::popup(Side::At(*pointer), vec![delete], cx))
}
