use dirigent_protocol::{ListPoint, ServerMessage, ThreadSummary};
use std::collections::HashMap;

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
    pub fn update(&mut self, stored: Vec<ThreadSummary>, gone: Vec<String>, runtime: impl Fn(&mut ThreadSummary)) {
        let rev = self.at.rev + 1;
        for id in gone {
            if self.get(&id).is_some() {
                self.threads.insert(id, Listed { rev, thread: None });
                self.at.rev = rev;
            }
        }
        self.put(rev, stored, &runtime);
        let listed = self.threads().cloned().collect();
        self.put(rev, listed, &runtime);
    }

    fn put(&mut self, rev: u64, threads: Vec<ThreadSummary>, runtime: &impl Fn(&mut ThreadSummary)) {
        for mut thread in threads {
            runtime(&mut thread);
            if self.get(&thread.id) != Some(&thread) {
                self.threads.insert(thread.id.clone(), Listed { rev, thread: Some(thread) });
                self.at.rev = rev;
            }
        }
    }

    pub fn threads(&self) -> impl Iterator<Item = &ThreadSummary> {
        self.threads.values().filter_map(|l| l.thread.as_ref())
    }

    pub fn get(&self, id: &str) -> Option<&ThreadSummary> {
        self.threads.get(id)?.thread.as_ref()
    }

    pub fn at(&self) -> &ListPoint {
        &self.at
    }

    pub fn whole(&self, reply_to: Option<u64>) -> ServerMessage {
        let mut threads: Vec<_> = self.threads().cloned().collect();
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
