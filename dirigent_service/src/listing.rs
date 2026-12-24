use dirigent_protocol::{ListPoint, ServerMessage, ThreadSummary};
use std::collections::{HashMap, HashSet};

pub struct Listing {
    at: ListPoint,
    threads: HashMap<String, Listed>,
}

struct Listed {
    rev: u64,
    thread: Option<ThreadSummary>,
}

impl Default for Listing {
    fn default() -> Self {
        Self { at: ListPoint { list: uuid::Uuid::new_v4().simple().to_string(), rev: 0 }, threads: HashMap::new() }
    }
}

impl Listing {
    pub fn update(&mut self, threads: Vec<ThreadSummary>) {
        let rev = self.at.rev + 1;
        let ids: HashSet<&str> = threads.iter().map(|t| t.id.as_str()).collect();
        for (id, listed) in &mut self.threads {
            if listed.thread.is_some() && !ids.contains(id.as_str()) {
                *listed = Listed { rev, thread: None };
                self.at.rev = rev;
            }
        }
        for thread in threads {
            if self.threads.get(&thread.id).and_then(|l| l.thread.as_ref()) != Some(&thread) {
                self.threads.insert(thread.id.clone(), Listed { rev, thread: Some(thread) });
                self.at.rev = rev;
            }
        }
    }

    pub fn at(&self) -> &ListPoint {
        &self.at
    }

    pub fn whole(&self, reply_to: Option<u64>) -> ServerMessage {
        let mut threads: Vec<_> = self.threads.values().filter_map(|l| l.thread.clone()).collect();
        threads.sort_by(|a, b| b.updated_at.cmp(&a.updated_at).then_with(|| b.id.cmp(&a.id)));
        ServerMessage::Threads { reply_to, threads, at: Some(self.at.clone()) }
    }

    pub fn changes(&self, reply_to: Option<u64>, from: u64) -> ServerMessage {
        let (mut threads, mut gone) = (vec![], vec![]);
        for (id, listed) in self.threads.iter().filter(|(_, l)| l.rev > from) {
            match &listed.thread {
                Some(thread) => threads.push(thread.clone()),
                None => gone.push(id.clone()),
            }
        }
        ServerMessage::ThreadsChanged { reply_to, threads, gone, from, at: self.at.clone() }
    }
}
