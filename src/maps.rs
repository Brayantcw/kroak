//! What the two maps show, worked out from the same rows the tables use.

use crate::{
    app::Watch,
    k8s::{actions::Subject, kinds::Kind, watch::Scope},
    store::{Cell, Filter, Health, Row, Used, percent, pressure},
};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::Arc,
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Map {
    Cluster,
    /// The same data as a list, one node per line.
    Usage,
    Services,
}

impl Map {
    pub const NAMES: [&str; 3] = ["map", "svcmap", "usage"];

    pub fn parse(name: &str) -> Option<Map> {
        match name {
            "map" | "clustermap" => Some(Map::Cluster),
            "svcmap" | "servicemap" => Some(Map::Services),
            "usage" | "top" | "nodeviewer" => Some(Map::Usage),
            _ => None,
        }
    }
}

/// Adding up every pod takes milliseconds, too long to repeat on each frame of a
/// busy cluster. The app redraws each second, so a skipped change still shows up.
const REBUILD: Duration = Duration::from_millis(250);

/// The id and version of each table; `None` where there is no watch.
type Stamp = Vec<Option<(u64, u64)>>;

/// The data a map was last built from, and when.
#[derive(Default)]
struct Built(Option<(Instant, Stamp)>);

impl Built {
    /// Whether to build again now. If so, remembers that it was done.
    fn is_due(&mut self, watches: &[Option<&Watch>]) -> bool {
        let stamp: Stamp = watches.iter().map(|w| w.map(|w| (w.id, w.table.version))).collect();
        let loading = watches.iter().any(|w| w.is_none_or(|w| !w.table.synced));
        if let Some((at, old)) = &self.0
            && (*old == stamp || (!loading && at.elapsed() < REBUILD))
        {
            return false;
        }
        self.0 = Some((Instant::now(), stamp));
        true
    }
}

fn text(row: &Row, column: Option<usize>) -> &Arc<str> {
    static NONE: std::sync::LazyLock<Arc<str>> = std::sync::LazyLock::new(|| "".into());
    match column.and_then(|c| row.cells.get(c)) {
        Some(Cell::Text(s)) => s,
        _ => &NONE,
    }
}

// ---- Cluster map ----

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Measure {
    Cpu,
    Memory,
    Pods,
}

/// One resource of one node.
#[derive(Clone, Copy, Debug, Default)]
pub struct Load {
    pub used: Option<u32>,
    pub requested: u32,
    pub of: u32,
}

impl Load {
    pub fn percent(&self, requested: bool) -> Option<u32> {
        percent(if requested { self.requested } else { self.used? }, self.of)
    }

    fn add(&mut self, other: Load) {
        self.used = self.used.into_iter().chain(other.used).reduce(|a, b| a + b);
        self.requested += other.requested;
        self.of += other.of;
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Totals {
    pub cpu: Load,
    pub mem: Load,
    pub pods: u32,
    pub failing: u32,
    pub waiting: u32,
}

pub struct Tile {
    pub row: Arc<Row>,
    pub totals: Totals,
}

impl Tile {
    pub fn ready(&self) -> bool {
        self.row.health != Health::Bad
    }

    /// The number on the tile and what it means. `None` is unknown.
    pub fn value(&self, measure: Measure, requested: bool) -> (Option<u32>, Health) {
        let t = &self.totals;
        let load = match measure {
            Measure::Cpu => t.cpu,
            Measure::Memory => t.mem,
            Measure::Pods => {
                let health = match (t.failing, t.waiting) {
                    (1.., _) => Health::Bad,
                    (_, 1..) => Health::Warn,
                    _ => Health::Good,
                };
                return (Some(t.failing + t.waiting), health);
            }
        };
        let p = load.percent(requested);
        (p, p.map_or(Health::Normal, pressure))
    }
}

pub struct ClusterMap {
    pub list: bool,
    /// How many nodes there are of each instance type and capacity type.
    pub types: Vec<(Arc<str>, usize)>,
    pub capacity: Vec<(Arc<str>, usize)>,
    pub tiles: Vec<Tile>,
    /// Everything in the cluster, whatever the filter.
    pub total: Totals,
    pub nodes: usize,
    pub not_ready: usize,
    /// Pods that wait for a node.
    pub unplaced: usize,
    pub measure: Measure,
    pub worst_first: bool,
    pub filter: String,
    pub cursor: usize,
    pub offset: usize,
    /// Tiles per line, from the last draw.
    pub columns: usize,
    /// Any node reports what it uses.
    pub live: bool,
    show_requested: bool,
    selected: Option<Arc<str>>,
    built: Built,
}

impl ClusterMap {
    pub fn new(list: bool) -> Self {
        ClusterMap {
            list,
            types: vec![],
            capacity: vec![],
            tiles: vec![],
            total: Totals::default(),
            nodes: 0,
            not_ready: 0,
            unplaced: 0,
            measure: Measure::Cpu,
            worst_first: false,
            filter: String::new(),
            cursor: 0,
            offset: 0,
            columns: 1,
            live: false,
            // What decides whether a node can be removed is what its pods request.
            show_requested: list,
            selected: None,
            built: Built::default(),
        }
    }

    pub fn scopes() -> [Scope; 2] {
        [Scope::new(Kind::Nodes, None), Scope::new(Kind::Pods, None)]
    }

    /// Requested amounts stand in when there is nothing better.
    pub fn requested(&self) -> bool {
        self.show_requested || !self.live
    }

    /// False if there is nothing to switch to.
    pub fn toggle_requested(&mut self) -> bool {
        self.show_requested = !self.show_requested;
        self.invalidate();
        self.live
    }

    pub fn invalidate(&mut self) {
        self.built = Built::default();
    }

    pub fn move_to(&mut self, i: usize) {
        self.cursor = i.min(self.tiles.len().saturating_sub(1));
        self.selected = self.tiles.get(self.cursor).map(|t| t.row.name.clone());
    }

    pub fn rebuild(&mut self, nodes: Option<&Watch>, pods: Option<&Watch>) {
        if !self.built.is_due(&[nodes, pods]) {
            return;
        }
        let (cpu, mem) = (Kind::Nodes.column("CPU/A"), Kind::Nodes.column("MEM/A"));
        let amount = |r: &Row, c: Option<usize>| match c.and_then(|c| r.cells.get(c)) {
            Some(Cell::Cpu(n) | Cell::Mem(n)) => *n,
            _ => 0,
        };
        let rows: Vec<&Arc<Row>> = nodes.iter().flat_map(|w| w.table.rows()).collect();
        let mut by_name: HashMap<&str, Totals> = HashMap::with_capacity(rows.len());
        for r in &rows {
            let used = r.used();
            let load = |used, of| Load { used, requested: 0, of };
            let totals = Totals {
                cpu: load(used.map(|u| u.cpu), amount(r, cpu)),
                mem: load(used.map(|u| u.mem), amount(r, mem)),
                ..Default::default()
            };
            by_name.insert(&r.name, totals);
        }
        self.unplaced = 0;
        let node = Kind::Pods.column("NODE");
        let (cpu, mem) = (Kind::Pods.column("CPU/R"), Kind::Pods.column("MEM/R"));
        for p in pods.iter().flat_map(|w| w.table.rows()) {
            // Finished pods hold no resources, and unscheduled ones have no node yet.
            if p.health == Health::Done {
                continue;
            }
            let Some(t) = by_name.get_mut(&**text(p, node)) else {
                self.unplaced += 1;
                continue;
            };
            t.pods += 1;
            t.cpu.requested += amount(p, cpu);
            t.mem.requested += amount(p, mem);
            t.failing += u32::from(p.health == Health::Bad);
            t.waiting += u32::from(p.health == Health::Warn);
        }
        self.total = Totals::default();
        for t in by_name.values() {
            self.total.cpu.add(t.cpu);
            self.total.mem.add(t.mem);
            self.total.pods += t.pods;
            self.total.failing += t.failing;
            self.total.waiting += t.waiting;
        }
        self.live = by_name.values().any(|t| t.cpu.used.is_some());
        self.nodes = rows.len();
        self.types = count(rows.iter().map(|r| text(r, Kind::Nodes.column("TYPE"))));
        self.capacity = count(rows.iter().map(|r| text(r, Kind::Nodes.column("CAPACITY"))));
        self.not_ready = rows.iter().filter(|r| r.health == Health::Bad).count();

        let filter = Filter::parse(&self.filter);
        let mut tiles: Vec<Tile> = (rows.iter().filter(|r| filter.matches(r)))
            .map(|r| Tile { row: (*r).clone(), totals: by_name[&*r.name] })
            .collect();
        tiles.sort_unstable_by(|a, b| a.row.name.cmp(&b.row.name));
        if self.worst_first {
            let requested = self.requested();
            tiles.sort_by_key(|t| std::cmp::Reverse((!t.ready(), t.value(self.measure, requested).0)));
        }
        self.tiles = tiles;
        if let Some(i) = self.selected.as_ref().and_then(|s| self.tiles.iter().position(|t| t.row.name == *s)) {
            self.cursor = i;
        }
        self.cursor = self.cursor.min(self.tiles.len().saturating_sub(1));
    }
}

/// How often each text occurs, most often first. Empty ones don't count.
fn count<'a>(texts: impl Iterator<Item = &'a Arc<str>>) -> Vec<(Arc<str>, usize)> {
    let mut n: HashMap<&Arc<str>, usize> = HashMap::new();
    texts.filter(|t| !t.is_empty()).for_each(|t| *n.entry(t).or_default() += 1);
    let mut all: Vec<_> = n.into_iter().map(|(t, n)| (t.clone(), n)).collect();
    all.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    all
}

// ---- Service map ----

/// One way in: an ingress rule.
#[derive(Clone)]
pub struct Route {
    pub ingress: Arc<Row>,
    pub text: String,
}

#[derive(Clone)]
pub enum Backend {
    Found(Arc<Row>),
    /// An ingress names it, but it isn't there.
    Missing(Arc<str>),
}

impl Backend {
    pub fn name(&self) -> &str {
        match self {
            Backend::Found(r) => &r.name,
            Backend::Missing(n) => n,
        }
    }
}

/// Pods of one workload behind a service.
#[derive(Clone, Default)]
pub struct Work {
    /// `Deployment/web`, or empty for pods nothing manages.
    pub owner: Arc<str>,
    pub ready: u32,
    pub total: u32,
    pub used: Option<Used>,
}

impl Work {
    pub fn health(&self) -> Health {
        match self.ready {
            r if r >= self.total => Health::Good,
            0 => Health::Bad,
            _ => Health::Warn,
        }
    }
}

/// One line. A service with several routes or workloads takes several.
#[derive(Clone)]
pub struct Flow {
    pub ns: Arc<str>,
    pub route: Option<Route>,
    pub service: Backend,
    pub first: bool,
    pub work: Option<Work>,
    /// Why there is no workload.
    pub note: Option<(&'static str, Health)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Stage {
    Ingress,
    Service,
    Workload,
}

pub struct ServiceMap {
    pub ns: Option<String>,
    pub lines: Vec<Flow>,
    pub services: usize,
    /// Services that can't be reached right now.
    pub broken: usize,
    pub filter: String,
    pub cursor: usize,
    pub offset: usize,
    pub stage: Stage,
    selected: Option<(Arc<str>, String)>,
    built: Built,
}

impl ServiceMap {
    pub fn new(ns: Option<String>) -> Self {
        ServiceMap {
            ns,
            lines: vec![],
            services: 0,
            broken: 0,
            filter: String::new(),
            cursor: 0,
            offset: 0,
            stage: Stage::Service,
            selected: None,
            built: Built::default(),
        }
    }

    pub fn scopes(&self) -> [Scope; 3] {
        [Kind::Services, Kind::Ingresses, Kind::Pods].map(|k| Scope::new(k, self.ns.clone()))
    }

    pub fn invalidate(&mut self) {
        self.built = Built::default();
    }

    pub fn move_to(&mut self, i: usize) {
        self.cursor = i.min(self.lines.len().saturating_sub(1));
        self.selected = self.lines.get(self.cursor).map(|l| (l.ns.clone(), l.service.name().into()));
        self.settle();
    }

    /// Whether the current line has something at `stage`.
    fn has(&self, stage: Stage) -> bool {
        self.lines.get(self.cursor).is_some_and(|l| match stage {
            Stage::Ingress => l.route.is_some(),
            Stage::Service => true,
            Stage::Workload => l.work.as_ref().is_some_and(|w| !w.owner.is_empty()),
        })
    }

    /// Every line has a service, so that is where the cursor falls back to.
    fn settle(&mut self) {
        if !self.has(self.stage) {
            self.stage = Stage::Service;
        }
    }

    pub fn sideways(&mut self, right: bool) {
        let to = match (self.stage, right) {
            (Stage::Ingress, true) | (Stage::Workload, false) => Stage::Service,
            (Stage::Service, true) => Stage::Workload,
            (Stage::Service, false) => Stage::Ingress,
            (stay, _) => stay,
        };
        if self.has(to) {
            self.stage = to;
        }
    }

    pub fn current(&self) -> Option<&Flow> {
        self.lines.get(self.cursor)
    }

    /// The ingress or service under the cursor.
    pub fn row(&self) -> Option<(Kind, Arc<Row>)> {
        let l = self.current()?;
        match (self.stage, &l.route, &l.service) {
            (Stage::Ingress, Some(r), _) => Some((Kind::Ingresses, r.ingress.clone())),
            (Stage::Service, _, Backend::Found(r)) => Some((Kind::Services, r.clone())),
            _ => None,
        }
    }

    /// The API kind and name of the workload under the cursor.
    pub fn workload(&self) -> Option<(&str, &str)> {
        let owner = &self.current()?.work.as_ref()?.owner;
        (self.stage == Stage::Workload).then(|| owner.split_once('/')).flatten()
    }

    pub fn rebuild(&mut self, services: Option<&Watch>, ingresses: Option<&Watch>, pods: Option<&Watch>) {
        if !self.built.is_due(&[services, ingresses, pods]) {
            return;
        }
        let synced = |w: Option<&Watch>| w.is_some_and(|w| w.table.synced);

        let mut routes: BTreeMap<(Arc<str>, Arc<str>), Vec<Route>> = BTreeMap::new();
        for r in ingresses.iter().flat_map(|w| w.table.rows()) {
            for (service, text) in r.target.iter().flat_map(|t| t.lines()).filter_map(|l| l.split_once('\t')) {
                let route = Route { ingress: r.clone(), text: text.into() };
                routes.entry((r.ns.clone(), service.into())).or_default().push(route);
            }
        }
        routes.values_mut().for_each(|r| r.sort_by(|a, b| (&a.text, &a.ingress.name).cmp(&(&b.text, &b.ingress.name))));

        let groups = group_pods(pods);
        let mut blocks: Vec<(Arc<str>, Backend, Vec<Route>)> = vec![];
        for r in services.iter().flat_map(|w| w.table.rows()) {
            let routes = routes.remove(&r.key()).unwrap_or_default();
            blocks.push((r.ns.clone(), Backend::Found(r.clone()), routes));
        }
        if synced(services) {
            blocks.extend(routes.into_iter().map(|((ns, name), r)| (ns, Backend::Missing(name), r)));
        }
        blocks.sort_by(|a, b| (&a.0, a.1.name()).cmp(&(&b.0, b.1.name())));

        self.services = 0;
        self.broken = 0;
        self.lines.clear();
        let filter = Filter::parse(&self.filter);
        for (ns, service, routes) in blocks {
            let mut works = vec![];
            let mut note = None;
            match &service {
                Backend::Missing(_) => note = Some(("this service doesn't exist", Health::Bad)),
                Backend::Found(r) => match &r.target {
                    None => note = Some(("no selector", Health::Normal)),
                    Some(selector) => {
                        works = behind(selector, groups.get(&ns).map_or(&[][..], |g| g));
                        if works.is_empty() && synced(pods) {
                            note = Some(("no pods match", Health::Bad));
                        }
                    }
                },
            }
            self.services += usize::from(matches!(service, Backend::Found(_)));
            let down = !works.is_empty() && works.iter().all(|w| w.ready == 0);
            self.broken += usize::from(down || matches!(note, Some((_, Health::Bad))));
            if !filter.is_empty() {
                let mut all = format!("{ns} {}", service.name());
                routes.iter().for_each(|r| all += &format!(" {} {}", r.text, r.ingress.name));
                works.iter().for_each(|w| all += &format!(" {}", w.owner));
                if !filter.matches_text(&all) {
                    continue;
                }
            }
            for i in 0..routes.len().max(works.len()).max(1) {
                self.lines.push(Flow {
                    ns: ns.clone(),
                    route: routes.get(i).cloned(),
                    service: service.clone(),
                    first: i == 0,
                    work: works.get(i).cloned(),
                    note: note.filter(|_| i == 0),
                });
            }
        }
        // Follow the selected service, unless the cursor is still on it.
        if let Some((ns, name)) = &self.selected {
            let same = |l: &Flow| l.ns == *ns && l.service.name() == name;
            if !self.lines.get(self.cursor).is_some_and(same) {
                self.cursor = self.lines.iter().position(same).unwrap_or(self.cursor);
            }
        }
        self.cursor = self.cursor.min(self.lines.len().saturating_sub(1));
        self.settle();
    }

    /// The selected workload as something that can be described or edited.
    pub fn subject(&self, resolve: impl Fn(&str) -> Option<Kind>) -> Option<Subject> {
        let (kind, name) = self.workload()?;
        Some(Subject { kind: resolve(kind)?, ns: self.current()?.ns.to_string(), name: name.into() })
    }
}

type Group = (Arc<str>, Work);

/// Pods by namespace, with those that share labels and owner added up. Thousands
/// of pods become a few hundred groups, so matching every service stays cheap.
fn group_pods(pods: Option<&Watch>) -> HashMap<Arc<str>, Vec<Group>> {
    let (ready, owner) = (Kind::Pods.column("READY"), Kind::Pods.column("OWNER"));
    let mut groups: HashMap<(&str, &str, &str), Work> = HashMap::new();
    for p in pods.iter().flat_map(|w| w.table.rows()) {
        let Some(labels) = p.labels.as_deref().filter(|_| p.health != Health::Done) else { continue };
        let owner = text(p, owner);
        let w =
            groups.entry((&p.ns, labels, owner)).or_insert_with(|| Work { owner: owner.clone(), ..Work::default() });
        let is_ready = matches!(ready.and_then(|c| p.cells.get(c)), Some(Cell::Ratio(a, b)) if a >= b && *b > 0);
        w.ready += u32::from(is_ready && p.health == Health::Good);
        w.total += 1;
        w.used = add(w.used, p.used());
    }
    let mut by_ns: HashMap<Arc<str>, Vec<Group>> = HashMap::new();
    for ((ns, labels, _), work) in groups {
        by_ns.entry(ns.into()).or_default().push((labels.into(), work));
    }
    by_ns
}

fn add(a: Option<Used>, b: Option<Used>) -> Option<Used> {
    a.into_iter().chain(b).reduce(|a, b| Used { cpu: a.cpu + b.cpu, mem: a.mem + b.mem })
}

/// The workloads whose pods a plain `a=b,c=d` selector picks.
fn behind(selector: &str, groups: &[Group]) -> Vec<Work> {
    let want: Vec<&str> = selector.split(',').collect();
    let mut found: BTreeMap<Arc<str>, Work> = BTreeMap::new();
    for (labels, work) in groups {
        let have: HashSet<&str> = labels.split(',').collect();
        if want.iter().all(|w| have.contains(w)) {
            let sum = found
                .entry(work.owner.clone())
                .or_insert_with(|| Work { owner: work.owner.clone(), ..Work::default() });
            sum.ready += work.ready;
            sum.total += work.total;
            sum.used = add(sum.used, work.used);
        }
    }
    found.into_values().collect()
}
