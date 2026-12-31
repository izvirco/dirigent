use crate::net::HostStatus;
use crate::outbox::Outbox;
use dirigent_protocol::{ModelInfo, Project, ProxyUpdate, ThreadSummary};
use std::cell::OnceCell;
use std::collections::{BTreeMap, HashMap};
use std::ops::{Deref, DerefMut};

pub struct HostState {
    pub name: String,
    pub config: dirigent_service::hosts::Host,
    pub listed_as: BTreeMap<String, dirigent_service::hosts::Host>,
    pub status: HostStatus,
    pub error: Option<String>,
    pub projects: Vec<Project>,
    pub threads: Threads,
    pub last_listing: Option<crate::notifications::Listing>,
    pub models: Vec<ModelInfo>,
    pub service_id: Option<String>,
    pub uploads: bool,
    pub outbox: Outbox,
    pub proxy_update: Option<ProxyUpdate>,
    pub update: crate::update::HostUpdate,
}

impl HostState {
    pub fn shown_name(&self) -> &str {
        self.listed_as.keys().next().unwrap_or(&self.name)
    }
}

#[derive(Default)]
pub struct Threads {
    list: Vec<ThreadSummary>,
    index: OnceCell<Index>,
}

#[derive(Default)]
struct Index {
    by_id: HashMap<String, usize>,
    kids: HashMap<String, Vec<usize>>,
    busy_below: Vec<bool>,
}

impl Index {
    fn of(list: &[ThreadSummary]) -> Self {
        let mut index = Self { busy_below: vec![false; list.len()], ..Default::default() };
        for (i, t) in list.iter().enumerate() {
            index.by_id.insert(t.id.clone(), i);
            if let Some(parent) = &t.parent_id {
                index.kids.entry(parent.clone()).or_default().push(i);
            }
        }
        for (i, t) in list.iter().enumerate().filter(|(_, t)| t.awaits_remote) {
            index.busy_below[i] = true;
            index.mark_ancestors_not_yet_marked(list, t);
        }
        for t in list.iter().filter(|t| t.running() || t.jobs > 0) {
            index.mark_ancestors_not_yet_marked(list, t);
        }
        index
    }

    fn mark_ancestors_not_yet_marked(&mut self, list: &[ThreadSummary], of: &ThreadSummary) {
        let parent = |t: &ThreadSummary| t.parent_id.as_deref().and_then(|p| self.by_id.get(p)).copied();
        let mut up = parent(of);
        while let Some(i) = up.filter(|&i| !self.busy_below[i]) {
            self.busy_below[i] = true;
            up = list[i].parent_id.as_deref().and_then(|p| self.by_id.get(p)).copied();
        }
    }
}

impl Threads {
    fn index(&self) -> &Index {
        self.index.get_or_init(|| Index::of(&self.list))
    }

    pub fn by_id(&self, id: &str) -> Option<&ThreadSummary> {
        self.index().by_id.get(id).map(|&i| &self.list[i])
    }

    pub fn kids(&self, id: &str) -> impl Iterator<Item = &ThreadSummary> {
        self.index().kids.get(id).into_iter().flatten().map(|&i| &self.list[i])
    }

    pub fn busy_below(&self, id: &str) -> bool {
        let index = self.index();
        index.by_id.get(id).is_some_and(|&i| index.busy_below[i])
    }
}

pub fn find<'a>(hosts: &'a [HostState], id: &str, prefer: &str) -> Option<(&'a str, &'a ThreadSummary)> {
    let on = |h: &'a HostState| h.threads.by_id(id).map(|t| (h.name.as_str(), t));
    hosts.iter().filter(|h| h.name == prefer).find_map(on).or_else(|| hosts.iter().find_map(on))
}

pub fn listed(hosts: &[HostState], t: &ThreadSummary) -> bool {
    match &t.parent_id {
        None => true,
        Some(parent) => t.parent_service.is_some() && !hosts.iter().any(|h| h.threads.by_id(parent).is_some()),
    }
}

impl From<Vec<ThreadSummary>> for Threads {
    fn from(list: Vec<ThreadSummary>) -> Self {
        Self { list, index: OnceCell::new() }
    }
}

impl Deref for Threads {
    type Target = Vec<ThreadSummary>;

    fn deref(&self) -> &Vec<ThreadSummary> {
        &self.list
    }
}

impl DerefMut for Threads {
    fn deref_mut(&mut self) -> &mut Vec<ThreadSummary> {
        self.index.take();
        &mut self.list
    }
}

pub const ORPHANS: &str = "orphans";

pub type Links = HashMap<(String, String), String>;

pub type Names = HashMap<String, String>;

pub struct Member {
    pub host: String,
    pub host_name: String,
    pub project: Project,
    pub linked: bool,
}

pub struct Group {
    pub key: String,
    pub name: String,
    pub dir_name: String,
    pub members: Vec<Member>,
    pub threads_newest_first: Vec<(String, ThreadSummary)>,
}

impl Group {
    pub fn has(&self, host: &str, project_id: &str) -> bool {
        self.members.iter().any(|m| m.host == host && m.project.id == project_id)
    }

    pub fn threads_of(&self, member: &Member) -> usize {
        self.threads_newest_first.iter().filter(|(h, t)| *h == member.host && t.project_id.as_deref() == Some(&member.project.id)).count()
    }

    pub fn member_for(&self, host: Option<&str>) -> &Member {
        let on = |h: &str| self.members.iter().find(|m| m.host == h);
        host.and_then(on).or_else(|| self.threads_newest_first.first().and_then(|(h, _)| on(h))).unwrap_or(&self.members[0])
    }
}

pub fn group_key(host: &str, project: &Project, links: &Links) -> String {
    links
        .get(&(host.to_owned(), project.id.clone()))
        .cloned()
        .or_else(|| project.origin.clone())
        .unwrap_or_else(|| format!("{host}/{}", project.id))
}

/// A host's path's last part. Split at `\` too: the path may be a Windows host's.
pub fn basename(path: &str) -> &str {
    path.rsplit(['/', '\\']).find(|s| !s.is_empty()).unwrap_or(path)
}

pub fn same_local_path(a: &str, b: &str) -> bool {
    let norm = |p: &str| {
        let p = p.trim_end_matches(['/', '\\']);
        if cfg!(windows) { p.replace('/', "\\").to_lowercase() } else { p.to_owned() }
    };
    norm(a) == norm(b)
}

pub fn groups(hosts: &[HostState], links: &Links, names: &Names, order: &[String]) -> (Vec<Group>, Vec<(String, ThreadSummary)>) {
    let mut by_key: HashMap<String, Group> = HashMap::new();
    let mut seen: Vec<String> = vec![];
    for host in hosts {
        for project in &host.projects {
            let key = group_key(&host.name, project, links);
            let linked = links.contains_key(&(host.name.clone(), project.id.clone()));
            let group = by_key.entry(key.clone()).or_insert_with(|| {
                seen.push(key.clone());
                Group { key: key.clone(), name: String::new(), dir_name: String::new(), members: vec![], threads_newest_first: vec![] }
            });
            group.members.push(Member {
                host: host.name.clone(),
                host_name: host.shown_name().to_owned(),
                project: project.clone(),
                linked,
            });
        }
    }

    let mut orphans = vec![];
    for host in hosts {
        for thread in host.threads.iter().filter(|t| listed(hosts, t)) {
            let key = thread
                .project_id
                .as_ref()
                .and_then(|pid| host.projects.iter().find(|p| p.id == *pid))
                .map(|p| group_key(&host.name, p, links));
            match key.and_then(|k| by_key.get_mut(&k)) {
                Some(group) => group.threads_newest_first.push((host.name.clone(), thread.clone())),
                None => orphans.push((host.name.clone(), thread.clone())),
            }
        }
    }

    let mut groups: Vec<Group> = seen.into_iter().filter_map(|k| by_key.remove(&k)).collect();
    for g in &mut groups {
        let namesake = g.members.iter().find(|m| !m.linked).unwrap_or(&g.members[0]);
        g.dir_name = basename(&namesake.project.path).to_owned();
        g.name = names.get(&g.key).cloned().unwrap_or_else(|| g.dir_name.clone());
        g.members.sort_by(|a, b| a.host_name.cmp(&b.host_name));
        g.threads_newest_first.sort_by_key(|(_, t)| std::cmp::Reverse(t.updated_at));
    }
    let place = |g: &Group| order.iter().position(|k| *k == g.key).unwrap_or(usize::MAX);
    let latest = |g: &Group| g.threads_newest_first.first().map(|(_, t)| t.updated_at).unwrap_or(0);
    groups.sort_by_cached_key(|g| (place(g), std::cmp::Reverse(latest(g)), g.name.clone()));
    orphans.sort_by_key(|(_, t)| std::cmp::Reverse(t.updated_at));
    (groups, orphans)
}

pub fn search(groups: Vec<Group>, query: &str) -> Vec<Group> {
    let query = query.to_lowercase();
    let words: Vec<&str> = query.split_whitespace().collect();
    let mut ranked: Vec<(usize, Group)> = groups
        .into_iter()
        .filter_map(|g| {
            let name = g.name.to_lowercase();
            let rest = g.members.iter().map(|m| format!("{} {} ", m.host_name, m.project.path)).collect::<String>().to_lowercase();
            let mut rank = 0;
            for w in &words {
                rank += if name.starts_with(w) {
                    0
                } else if name.contains(w) {
                    1
                } else if rest.contains(w) {
                    2
                } else {
                    return None;
                };
            }
            Some((rank, g))
        })
        .collect();
    ranked.sort_by_key(|(rank, _)| *rank);
    ranked.into_iter().map(|(_, g)| g).collect()
}

pub fn pinned<'a>(groups: &'a [Group], pins: &[String]) -> Vec<&'a Group> {
    groups.iter().filter(|g| pins.contains(&g.key)).collect()
}

pub fn moved(order: &[String], groups: &[Group], key: &str, onto: &str) -> Vec<String> {
    let mut out = order.to_vec();
    out.extend(groups.iter().filter(|g| !order.contains(&g.key)).map(|g| g.key.clone()));
    if let (Some(from), Some(to)) = (out.iter().position(|k| k == key), out.iter().position(|k| k == onto)) {
        let k = out.remove(from);
        out.insert(to, k);
    }
    out
}

pub fn drop_slot(heights: &[f32], gap: f32, dragged: usize, y_below_list_top: f32) -> usize {
    let Some(&own) = heights.get(dragged) else { return dragged };
    let (mut top, mut slot) = (0., dragged);
    for (i, height) in heights.iter().enumerate() {
        let bottom = top + height;
        if i < dragged && y_below_list_top < top + own {
            return i;
        }
        if i > dragged && y_below_list_top > bottom - own {
            slot = i;
        }
        top = bottom + gap;
    }
    slot
}

pub fn rekey(keys: &[String], old: &str, new: &[String]) -> Vec<String> {
    let Some(at) = keys.iter().position(|k| k == old) else { return keys.to_vec() };
    let mut out: Vec<String> = keys.iter().filter(|k| *k != old).cloned().collect();
    let mut fresh: Vec<String> = vec![];
    for k in new {
        if !out.contains(k) && !fresh.contains(k) {
            fresh.push(k.clone());
        }
    }
    out.splice(at..at, fresh);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project(id: &str, path: &str, origin: Option<&str>) -> Project {
        Project { id: id.into(), path: path.into(), origin: origin.map(str::to_owned), created_at: 0 }
    }
    fn thread(id: &str, project_id: Option<&str>, updated_at: i64) -> ThreadSummary {
        ThreadSummary {
            id: id.into(),
            project_id: project_id.map(str::to_owned),
            cwd: "/x".into(),
            name: None,
            model: None,
            effort: None,
            created_at: 0,
            updated_at,
            entry_count: 0,
            running_since: None,
            last_run_ms: None,
            asks: vec![],
            archived: false,
            workspace: None,
            workspace_missing: false,
            parent_id: None,
            parent_service: None,
            snoozed: false,
            snoozed_until: None,
            pinned: false,
            seen_at: None,
            pinned_entries: vec![],
            prompted_at: None,
            jobs: 0,
            free_jobs: 0,
            awaits_remote: false,
            spend: Default::default(),
            forked_from: None,
            setup: None,
            compacting_since: None,
            screen: false,
            locked: false,
        }
    }
    fn host(name: &str, projects: Vec<Project>, threads: Vec<ThreadSummary>) -> HostState {
        HostState {
            name: name.into(),
            config: dirigent_service::hosts::Host::new(String::new()),
            listed_as: Default::default(),
            error: None,
            status: HostStatus::Connected,
            projects,
            threads: threads.into(),
            last_listing: None,
            models: vec![],
            service_id: None,
            uploads: false,
            outbox: Outbox::default(),
            proxy_update: None,
            update: Default::default(),
        }
    }

    #[test]
    fn links_by_origin_and_manual_key_and_orphans() {
        let hosts = vec![
            host(
                "local",
                vec![project("a", "/home/me/app", Some("gh/me/app")), project("n", "/home/me/notes", None)],
                vec![thread("t1", Some("a"), 5), thread("t2", Some("gone"), 9)],
            ),
            host(
                "box",
                vec![project("b", "/srv/app-box", Some("gh/me/app")), project("m", "/srv/notes", None)],
                vec![thread("t3", Some("b"), 7)],
            ),
        ];
        let mut links = Links::new();
        links.insert(("box".into(), "m".into()), "local/n".into());

        let (groups, orphans) = groups(&hosts, &links, &Names::new(), &[]);
        assert_eq!(groups.iter().map(|g| g.name.as_str()).collect::<Vec<_>>(), ["app", "notes"]);
        let app = &groups[0];
        assert_eq!(app.members.iter().map(|m| m.host.as_str()).collect::<Vec<_>>(), ["box", "local"]);
        assert_eq!(app.threads_newest_first.iter().map(|(_, t)| t.id.as_str()).collect::<Vec<_>>(), ["t3", "t1"]);
        assert!(app.members.iter().all(|m| !m.linked));
        let notes = &groups[1];
        assert_eq!(notes.members.len(), 2);
        assert_eq!(notes.members.iter().map(|m| (m.host.as_str(), m.linked)).collect::<Vec<_>>(), [("box", true), ("local", false)]);
        assert_eq!(app.members.iter().map(|m| app.threads_of(m)).collect::<Vec<_>>(), [1, 1]);
        assert_eq!(notes.threads_of(&notes.members[0]), 0);
        assert_eq!(orphans.len(), 1);
        assert_eq!(orphans[0].1.id, "t2");

        assert!(app.has("box", "b") && !app.has("box", "a"));
        assert_eq!(app.member_for(Some("local")).host, "local");
        assert_eq!(app.member_for(None).host, "box");
        assert_eq!(notes.member_for(None).host, "box");

        let links: Links = [(("local".to_owned(), "a".to_owned()), "box/m".to_owned())].into();
        let (groups, _) = super::groups(&hosts, &links, &Names::new(), &[]);
        let joined = groups.iter().find(|g| g.key == "box/m").unwrap();
        assert_eq!((joined.name.as_str(), joined.dir_name.as_str(), joined.members.len()), ("notes", "notes", 2));
    }

    #[test]
    fn a_host_that_is_listed_goes_by_that_name() {
        let entry = ("basalt".to_owned(), dirigent_service::hosts::Host::new("ws://basalt:7777/ws".into()));
        let local = HostState { listed_as: [entry].into(), ..host("local", vec![project("a", "/a", None)], vec![]) };
        let hosts = [local, host("aurora", vec![project("b", "/b", None)], vec![])];
        let links: Links = [(("aurora".to_owned(), "b".to_owned()), "local/a".to_owned())].into();
        let found = |query: &str| search(groups(&hosts, &links, &Names::new(), &[]).0, query);
        let group = found("basalt").remove(0);
        assert_eq!(group.key, "local/a", "what is kept of it goes by another name");
        assert_eq!(
            group.members.iter().map(|m| (m.host_name.as_str(), m.host.as_str())).collect::<Vec<_>>(),
            [("aurora", "aurora"), ("basalt", "local")]
        );
        assert!(found("local").is_empty());
    }

    #[test]
    fn user_order_then_activity() {
        let hosts = vec![host(
            "local",
            vec![project("a", "/a", None), project("b", "/b", None), project("c", "/c", None), project("d", "/d", None)],
            vec![thread("t1", Some("a"), 1), thread("t2", Some("b"), 2), thread("t3", Some("c"), 3), thread("t4", Some("d"), 4)],
        )];
        let names: Names = [("local/b".to_owned(), "bee".to_owned())].into();
        let names_of = |gs: &[&Group]| gs.iter().map(|g| g.name.clone()).collect::<Vec<_>>();
        let (groups, _) = groups(&hosts, &Links::new(), &names, &[]);
        assert_eq!(names_of(&groups.iter().collect::<Vec<_>>()), ["d", "c", "bee", "a"]);
        let order: Vec<String> = ["local/a", "gone", "local/b"].map(String::from).to_vec();
        let (groups, _) = super::groups(&hosts, &Links::new(), &names, &order);
        assert_eq!(names_of(&groups.iter().collect::<Vec<_>>()), ["a", "bee", "d", "c"]);
        let pins = ["local/c".into(), "local/a".into()];
        assert_eq!(names_of(&pinned(&groups, &pins)), ["a", "c"]);
    }

    #[test]
    fn search_puts_names_before_paths() {
        let hosts = vec![host(
            "local",
            vec![
                project("a", "/home/me/work/sebba.dev", None),
                project("b", "/home/me/work/homework", None),
                project("c", "/home/me/workspace", None),
                project("d", "/home/me/notes", None),
            ],
            vec![],
        )];
        let names = |query: &str| {
            let (groups, _) = groups(&hosts, &Links::new(), &Names::new(), &[]);
            search(groups, query).into_iter().map(|g| g.name).collect::<Vec<_>>()
        };
        assert_eq!(names(""), ["homework", "notes", "sebba.dev", "workspace"]);
        assert_eq!(names("Work"), ["workspace", "homework", "sebba.dev"]);
        assert_eq!(names("local no"), ["notes"]);
    }

    #[test]
    fn moved_takes_the_place_of_onto() {
        let hosts = vec![host("local", vec![project("a", "/a", None), project("b", "/b", None), project("c", "/c", None)], vec![])];
        let order: Vec<String> = ["gone", "local/b"].map(String::from).to_vec();
        let (groups, _) = groups(&hosts, &Links::new(), &Names::new(), &order);
        assert_eq!(moved(&order, &groups, "local/b", "local/c"), ["gone", "local/a", "local/c", "local/b"]);
        assert_eq!(moved(&order, &groups, "local/c", "local/b"), ["gone", "local/c", "local/b", "local/a"]);
        assert_eq!(moved(&order, &groups, "local/a", "local/a"), ["gone", "local/b", "local/a", "local/c"]);
    }

    #[test]
    fn drop_slot_follows_the_mouse_past_rows_of_any_height() {
        let even = [36., 36., 36.];
        assert_eq!(drop_slot(&even, 4., 0, 38.), 0);
        assert_eq!(drop_slot(&even, 4., 0, 45.), 1);
        assert_eq!(drop_slot(&even, 4., 0, 500.), 2);
        assert_eq!(drop_slot(&even, 4., 2, 50.), 1);
        assert_eq!(drop_slot(&even, 4., 2, -5.), 0);
        let down = [36., 120., 36.];
        assert_eq!(drop_slot(&down, 4., 0, 100.), 0);
        assert_eq!(drop_slot(&down, 4., 0, 130.), 1);
        let up = [120., 36., 36.];
        assert_eq!(drop_slot(&up, 4., 1, 130.), 1);
        assert_eq!(drop_slot(&up, 4., 1, 100.), 1);
        assert_eq!(drop_slot(&up, 4., 1, 30.), 0);
        assert_eq!(drop_slot(&down, 4., 0, 30.), 0);
        assert_eq!(drop_slot(&even, 4., 7, 50.), 7);
    }

    fn child(id: &str, parent: &str) -> ThreadSummary {
        ThreadSummary { parent_id: Some(parent.into()), ..thread(id, None, 0) }
    }

    #[test]
    fn threads_know_who_has_work_below() {
        let mut threads = Threads::from(vec![
            thread("p", None, 0),
            child("c1", "p"),
            child("c2", "p"),
            ThreadSummary { jobs: 1, ..child("g", "c2") },
            thread("q", None, 0),
            child("orphan", "gone"),
        ]);
        let busy = |threads: &Threads| ["p", "c1", "c2", "g", "q", "gone"].map(|id| threads.busy_below(id));
        assert_eq!(busy(&threads), [true, false, true, false, false, false]);
        assert_eq!(threads.kids("p").map(|t| t.id.as_str()).collect::<Vec<_>>(), ["c1", "c2"]);
        assert_eq!(threads.by_id("g").map(|t| t.jobs), Some(1));
        assert!(threads.by_id("gone").is_none());

        threads.iter_mut().find(|t| t.id == "g").unwrap().jobs = 0;
        threads.iter_mut().find(|t| t.id == "c1").unwrap().running_since = Some(1);
        assert_eq!(busy(&threads), [true, false, false, false, false, false]);
        threads.retain(|t| t.id != "c1");
        assert_eq!(busy(&threads), [false; 6]);
        assert!(threads.by_id("c1").is_none());
    }

    #[test]
    fn sub_agents_on_another_host() {
        let remote = |id: &str, parent: &str| ThreadSummary { parent_service: Some("a-service".into()), ..child(id, parent) };
        let hosts = vec![
            host("a", vec![], vec![thread("p", None, 0), child("k", "p"), thread("q", None, 0)]),
            host(
                "b",
                vec![],
                vec![remote("r", "p"), child("rk", "r"), remote("s", "k"), remote("stray", "elsewhere"), child("lost", "deleted")],
            ),
        ];
        let (_, orphans) = groups(&hosts, &Links::new(), &Names::new(), &[]);
        let mut shown: Vec<&str> = orphans.iter().map(|(_, t)| t.id.as_str()).collect();
        shown.sort();
        assert_eq!(shown, ["p", "q", "stray"]);
        assert_eq!(find(&hosts, "r", "a").map(|(h, t)| (h, t.id.as_str())), Some(("b", "r")));
        assert_eq!(find(&hosts, "p", "b").map(|(h, t)| (h, t.id.as_str())), Some(("a", "p")));
        assert!(find(&hosts, "gone", "a").is_none());
    }

    #[test]
    fn a_thread_that_awaits_a_remote_sub_agent_has_work_below() {
        let mut threads = Threads::from(vec![
            thread("p", None, 0),
            ThreadSummary { awaits_remote: true, ..child("k", "p") },
            child("g", "k"),
            thread("q", None, 0),
        ]);
        let busy = |threads: &Threads| ["p", "k", "g", "q"].map(|id| threads.busy_below(id));
        assert_eq!(busy(&threads), [true, true, false, false]);
        threads.iter_mut().find(|t| t.id == "k").unwrap().awaits_remote = false;
        assert_eq!(busy(&threads), [false; 4]);
    }

    #[test]
    fn threads_that_are_each_others_parents_have_work_below_once_one_runs() {
        let looped = Threads::from(vec![ThreadSummary { running_since: Some(1), ..child("a", "b") }, child("b", "a")]);
        assert!(looped.busy_below("a") && looped.busy_below("b"));
    }

    #[test]
    fn rekey_keeps_the_place() {
        let keys: Vec<String> = ["x", "old", "y"].map(String::from).to_vec();
        assert_eq!(rekey(&keys, "old", &["new".into()]), ["x", "new", "y"]);
        assert_eq!(rekey(&keys, "old", &["y".into()]), ["x", "y"]);
        assert_eq!(rekey(&keys, "old", &["a".into(), "b".into(), "a".into()]), ["x", "a", "b", "y"]);
        assert_eq!(rekey(&keys, "z", &["new".into()]), keys);
    }
}
