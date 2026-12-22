//! Application state and input. Nothing here waits on the network: tasks do,
//! and report back through channels.

use crate::{
    config::{self, Config},
    k8s::{
        actions::{Action, Edit, Subject, begin_edit, perform},
        client::{self, Connection},
        describe,
        discover::discover,
        forward::{self, Forward, Offer},
        kinds::Kind,
        logs::{self, LogEvent, Target},
        relations,
        shell::{self, Place, ShellEvent},
        usage,
        watch::{Scope, Update, Watcher},
    },
    keys::{self, ACTIONS, Key as Press, Keymap},
    logview::LogView,
    maps::{ClusterMap, Map, Measure, ServiceMap},
    mouse::{self, Clicks, Selection},
    shellview::ShellView,
    store::{Cell, Filter, Health, Key, Op, Row, Sort, SortBy, Table, contains},
    yaml,
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use kube::{Client, config::Kubeconfig};
use ratatui::layout::{Position, Rect};
use serde_json::Value;
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{sync::mpsc::Sender, task::JoinHandle};

/// How long a watch outlives its view, so going back is instant.
const KEEP_WATCH: Duration = Duration::from_secs(120);
const MAX_HISTORY: usize = 50;

pub enum Msg {
    Connected(u64, Result<Connection, String>),
    Healthy(u64, bool),
    Discovered(u64, Result<Vec<Kind>, String>),
    Doc(u64, Result<DocContent, String>),
    Acted(Result<String, String>),
    Offered(u64, Result<Offer, String>),
    EditReady(u64, Result<Edit, String>),
    /// The server's dry run of an edit.
    Checked(u64, Result<String, String>),
    Saved(u64, Result<String, String>),
    /// Some text, and whether a program could put it on the clipboard.
    Copied(String, bool),
}

pub enum DocContent {
    Object(Value),
    Text(Vec<String>),
}

pub enum Link {
    Connecting,
    Up(Client, String),
    Down(String),
}

pub struct Watch {
    pub id: u64,
    pub table: Table,
    pub error: Option<String>,
    /// Why there is no CPU and memory data.
    pub no_usage: Option<String>,
    tasks: Vec<JoinHandle<()>>,
    last_used: Instant,
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.tasks.iter().for_each(JoinHandle::abort);
    }
}

pub struct TableView {
    pub scope: Scope,
    /// Where a drill-down came from, e.g. `service/web`.
    pub from: Option<String>,
    pub filter: String,
    pub sort: Sort,
    pub rows: Vec<Arc<Row>>,
    pub cursor: usize,
    pub offset: usize,
    pub wide: bool,
    /// Column widths only grow while scrolling, so the layout doesn't jitter.
    pub widths: Vec<usize>,
    /// The highlighted object. Unset until the user moves, so the cursor stays on top while loading.
    selected: Option<Key>,
    built: Option<(u64, u64)>,
}

impl TableView {
    fn new(scope: Scope, from: Option<String>) -> Self {
        let sort = match scope.kind {
            Kind::Events => Sort { by: SortBy::Cell(0), desc: false },
            _ => Sort { by: SortBy::Namespace, desc: false },
        };
        TableView {
            scope,
            from,
            sort,
            filter: String::new(),
            rows: vec![],
            cursor: 0,
            offset: 0,
            wide: false,
            widths: vec![],
            selected: None,
            built: None,
        }
    }

    fn rebuild(&mut self, watch: &Watch) {
        let stamp = Some((watch.id, watch.table.version));
        if self.built == stamp {
            return;
        }
        self.built = stamp;
        self.rows = watch.table.select(&Filter::parse(&self.filter), self.sort);
        // Follow the selected object, not its position.
        if let Some((ns, name)) = &self.selected
            && let Some(i) = self.rows.iter().position(|r| r.name == *name && r.ns == *ns)
        {
            self.cursor = i;
        }
        self.cursor = self.cursor.min(self.rows.len().saturating_sub(1));
    }

    fn invalidate(&mut self) {
        self.built = None;
        self.widths.clear();
    }

    fn move_to(&mut self, i: usize) {
        self.cursor = i.min(self.rows.len().saturating_sub(1));
        self.selected = self.rows.get(self.cursor).map(|r| r.key());
    }

    /// Indexes into the kind's column list that are visible now.
    pub fn columns(&self) -> Vec<(usize, &'static str)> {
        let all = self.scope.kind.info().columns.iter().enumerate();
        all.filter_map(|(i, c)| match c.strip_prefix('+') {
            Some(c) => self.wide.then_some((i, c)),
            None => Some((i, *c)),
        })
        .collect()
    }

    pub fn shows_namespace(&self) -> bool {
        self.scope.kind.info().namespaced && self.scope.ns.is_none()
    }

    fn sortable(&self) -> Vec<SortBy> {
        let ns = self.shows_namespace().then_some(SortBy::Namespace);
        let cells = self.columns().into_iter().map(|(i, _)| SortBy::Cell(i));
        ns.into_iter().chain([SortBy::Name]).chain(cells).chain([SortBy::Age]).collect()
    }

    fn sort_by(&mut self, by: SortBy) {
        self.sort = Sort { by, desc: self.sort.by == by && !self.sort.desc };
        self.invalidate();
    }

    fn sort_by_column(&mut self, names: &[&str]) {
        if let Some((i, _)) = self.columns().into_iter().find(|(_, c)| names.contains(c)) {
            self.sort_by(SortBy::Cell(i));
        }
    }

    /// Like `sort_by_column`, but the biggest user comes first.
    fn sort_by_usage(&mut self, name: &str) {
        let before = self.sort;
        self.sort_by_column(&[name]);
        if self.sort.by != before.by {
            self.sort.desc = true;
        }
    }
}

/// YAML or a description of one object.
pub struct DocView {
    pub subject: Subject,
    pub describe: bool,
    pub lines: Vec<String>,
    pub error: Option<String>,
    pub loaded: bool,
    pub offset: usize,
    pub hoffset: usize,
    pub search: String,
    pub reveal: bool,
    object: Option<Value>,
    pub managed_fields: bool,
    id: u64,
}

impl DocView {
    fn render(&mut self) {
        if let Some(o) = &self.object {
            self.lines = yaml::render(o, self.managed_fields, self.reveal);
        }
        self.offset = self.offset.min(self.lines.len().saturating_sub(1));
    }

    fn find(&mut self, forward: bool, include_current: bool) {
        let (n, needle) = (self.lines.len(), self.search.to_lowercase());
        if n == 0 || needle.is_empty() {
            return;
        }
        let first = usize::from(!include_current);
        let hit = (first..=n)
            .map(|d| (self.offset + if forward { d } else { n - d }) % n)
            .find(|i| contains(&self.lines[*i], &needle));
        self.offset = hit.unwrap_or(self.offset);
    }
}

pub enum Check {
    Running,
    Passed,
    Failed(String),
    Saving,
}

/// An edited object, shown as a diff before anything is sent.
pub struct Review {
    pub edit: Edit,
    pub lines: Vec<String>,
    pub check: Check,
    pub offset: usize,
    edited: Option<Value>,
    id: u64,
}

pub enum Page {
    Table(TableView),
    Doc(DocView),
    Logs(LogView),
    Review(Review),
    Cluster(ClusterMap),
    Services(ServiceMap),
    Shell(Box<ShellView>),
}

impl Page {
    /// The lists this page shows.
    fn scopes(&self) -> Vec<Scope> {
        match self {
            Page::Table(v) => vec![v.scope.clone()],
            Page::Cluster(_) => ClusterMap::scopes().into(),
            Page::Services(m) => m.scopes().into(),
            Page::Doc(_) | Page::Logs(_) | Page::Review(_) | Page::Shell(_) => vec![],
        }
    }
}

pub enum Mode {
    Normal,
    Command(String),
    Search(String),
    Help,
    /// Waiting for a yes. Deletions that take much more with them need the name typed out.
    Confirm {
        subject: Subject,
        action: Action,
        typed: Option<String>,
    },
    Scale(Subject, String),
    /// Choosing ports, as `local:remote`. The number is the offered port last picked.
    Forward(Offer, usize, String),
    /// Waiting for a yes to a shell on this node.
    NodeShell(String),
    /// Waiting for the new key of an action.
    Rebind(usize),
}

/// Something that needs the terminal to itself.
pub enum Suspend {
    Edit(Edit),
    /// Our own settings.
    Config(PathBuf),
}

pub struct App {
    kubeconfig: Kubeconfig,
    pub config: Config,
    pub config_path: Option<PathBuf>,
    pub read_only: bool,
    pub context: String,
    pub ns: Option<String>,
    pub link: Link,
    pub link_since: Instant,
    /// The API server stopped answering, so what is on screen may be old.
    pub stalled: bool,
    monitor: Option<JoinHandle<()>>,
    /// Resources beyond the built-in ones. `None` until discovery finishes.
    custom: Option<Vec<Kind>>,
    pub watches: HashMap<Scope, Watch>,
    pub pages: Vec<Page>,
    pub mode: Mode,
    pub flash: Option<(String, Health, Instant)>,
    pub suspend: Option<Suspend>,
    /// They stay until stopped, whatever is on screen.
    pub forwards: Vec<Forward>,
    /// Body height from the last draw, used for paging.
    pub height: usize,
    /// The whole screen, and the box in it whose text the mouse selects.
    pub screen: Rect,
    pub area: Rect,
    pub selection: Option<Selection>,
    clicks: Clicks,
    /// Text for the terminal to copy, when nothing else can.
    pub clipboard: Option<String>,
    /// Shells clean up after themselves. These must end before we do.
    shells: Vec<JoinHandle<()>>,
    pub quit: bool,
    next_id: u64,
    link_id: u64,
    out: Senders,
}

#[derive(Clone)]
pub struct Senders {
    pub msg: Sender<Msg>,
    pub watch: Sender<(u64, Update)>,
    pub logs: Sender<(u64, LogEvent)>,
    pub shell: Sender<(u64, ShellEvent)>,
}

fn by_name(name: &str) -> Option<String> {
    Some(format!("metadata.name={name}"))
}

impl App {
    pub fn new(kubeconfig: Kubeconfig, out: Senders) -> Self {
        App {
            kubeconfig,
            config: Config::default(),
            config_path: None,
            read_only: false,
            context: String::new(),
            ns: None,
            link: Link::Down("not connected".into()),
            link_since: Instant::now(),
            stalled: false,
            monitor: None,
            custom: None,
            watches: HashMap::new(),
            pages: vec![],
            mode: Mode::Normal,
            flash: None,
            suspend: None,
            forwards: vec![],
            height: 1,
            screen: Rect::default(),
            area: Rect::default(),
            selection: None,
            clicks: Clicks::default(),
            clipboard: None,
            shells: vec![],
            quit: false,
            next_id: 0,
            link_id: 0,
            out,
        }
    }

    pub fn default_context(&self) -> Option<String> {
        self.kubeconfig.current_context.clone().filter(|c| !c.is_empty())
    }

    fn id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    /// Runs a task that ends by sending one message.
    fn spawn(&self, task: impl Future<Output = Msg> + Send + 'static) {
        let tx = self.out.msg.clone();
        tokio::spawn(async move {
            let _ = tx.send(task.await).await;
        });
    }

    /// Connects to `context` and forgets everything from the previous one.
    /// The kubeconfig file itself is never modified.
    pub fn switch_context(&mut self, context: &str) {
        let Some(found) = self.kubeconfig.contexts.iter().find(|c| c.name == context) else {
            return self.flash(format!("no context named '{context}'"));
        };
        let ns = found.context.as_ref().and_then(|c| c.namespace.clone());
        self.ns = Some(ns.filter(|n| !n.is_empty()).unwrap_or_else(|| "default".into()));
        self.context = context.into();
        self.watches.clear();
        self.pages.clear();
        self.connect();
    }

    fn connect(&mut self) {
        if let Some(m) = self.monitor.take() {
            m.abort();
        }
        self.stalled = false;
        self.custom = None;
        self.link = Link::Connecting;
        self.link_since = Instant::now();
        self.link_id = self.id();
        let (id, config, context) = (self.link_id, self.kubeconfig.clone(), self.context.clone());
        self.spawn(async move {
            let result = client::connect(config, context).await;
            Msg::Connected(id, result.map_err(|e| client::explain(e.as_ref())))
        });
    }

    fn connected(&mut self, c: Connection) {
        let (id, client, tx) = (self.link_id, c.client.clone(), self.out.msg.clone());
        self.monitor = Some(tokio::spawn(async move {
            let mut healthy = true;
            loop {
                healthy = client::health_change(&client, healthy).await;
                if tx.send(Msg::Healthy(id, healthy)).await.is_err() {
                    return;
                }
            }
        }));
        let client = c.client.clone();
        self.spawn(async move { Msg::Discovered(id, discover(client).await.map_err(|e| client::explain(&e))) });
        self.link = Link::Up(c.client, c.version);
        self.ensure_watch();
    }

    pub fn open(&mut self, scope: Scope, from: Option<String>) {
        self.close_logs();
        if !matches!(self.pages.last(), Some(Page::Table(v)) if v.scope == scope) {
            self.push(Page::Table(TableView::new(scope, from)));
        }
        self.ensure_watch();
    }

    pub fn open_map(&mut self, map: Map) {
        self.close_logs();
        match (map, self.pages.last()) {
            (Map::Cluster, Some(Page::Cluster(m))) if !m.list => {}
            (Map::Usage, Some(Page::Cluster(m))) if m.list => {}
            (Map::Services, Some(Page::Services(m))) if m.ns == self.ns => {}
            (Map::Cluster | Map::Usage, _) => self.push(Page::Cluster(ClusterMap::new(map == Map::Usage))),
            (Map::Services, _) => self.push(Page::Services(ServiceMap::new(self.ns.clone()))),
        }
        self.ensure_watch();
    }

    /// A log view keeps its streams open, so don't leave one behind.
    fn close_logs(&mut self) {
        if matches!(self.pages.last(), Some(Page::Logs(_))) {
            self.pages.pop();
        }
    }

    fn push(&mut self, page: Page) {
        // Hidden pages rebuild when shown again; don't pin their rows.
        match self.pages.last_mut() {
            Some(Page::Table(v)) => {
                v.rows = vec![];
                v.invalidate();
            }
            Some(Page::Cluster(m)) => {
                m.tiles = vec![];
                m.invalidate();
            }
            Some(Page::Services(m)) => {
                m.lines = vec![];
                m.invalidate();
            }
            _ => {}
        }
        if self.pages.len() >= MAX_HISTORY {
            self.pages.remove(0);
        }
        self.pages.push(page);
    }

    /// Makes sure the visible page has its watches running.
    fn ensure_watch(&mut self) {
        for scope in self.pages.last().map(Page::scopes).unwrap_or_default() {
            self.ensure_scope(scope);
        }
    }

    fn ensure_scope(&mut self, scope: Scope) {
        if let Some(w) = self.watches.get_mut(&scope) {
            w.last_used = Instant::now();
            return;
        }
        let id = self.id();
        let mut table = Table::default();
        let tasks = if scope.kind.is_local() {
            table.apply(match scope.kind {
                Kind::Forwards => self.forward_rows(),
                Kind::Keys => self.key_rows(),
                _ => self.context_rows(),
            });
            vec![]
        } else {
            let Link::Up(client, _) = &self.link else { return };
            start(client, &scope, id, &self.out.watch)
        };
        let watch = Watch { id, table, error: None, no_usage: None, tasks, last_used: Instant::now() };
        self.watches.insert(scope, watch);
    }

    /// Starts every watch again over fresh connections. Rows stay until the new listing replaces them.
    fn restart_watches(&mut self) {
        let Link::Up(client, _) = &self.link else { return };
        for (scope, w) in &mut self.watches {
            if w.tasks.is_empty() {
                continue;
            }
            w.tasks.iter().for_each(JoinHandle::abort);
            self.next_id += 1;
            w.id = self.next_id;
            w.tasks = start(client, scope, w.id, &self.out.watch);
        }
    }

    fn context_rows(&self) -> Vec<Op> {
        let rows = self.kubeconfig.contexts.iter().map(|c| {
            let ctx = c.context.as_ref();
            let text = |s: Option<&str>| Cell::Text(s.unwrap_or("").into());
            Op::Put(Row {
                ns: "".into(),
                name: c.name.as_str().into(),
                created: 0,
                cells: Box::new([
                    text(ctx.map(|c| c.cluster.as_str())),
                    text(ctx.and_then(|c| c.namespace.as_deref())),
                ]),
                health: if c.name == self.context { Health::Good } else { Health::Normal },
                target: None,
                labels: None,
            })
        });
        rows.chain([Op::Synced]).collect()
    }

    fn forward_rows(&self) -> Vec<Op> {
        use std::sync::atomic::Ordering::Relaxed;
        let rows = self.forwards.iter().map(|f| {
            let error = f.stats.error.lock().unwrap().clone();
            let (open, total) = (f.stats.open.load(Relaxed), f.stats.total.load(Relaxed));
            let port = if f.remote.name.is_empty() { String::new() } else { format!(" {}", f.remote.name) };
            Op::Put(Row {
                // Never shown. Tells forwards to the same thing apart, and keeps them in order.
                ns: format!("{:08}", f.id).into(),
                name: f.title.as_str().into(),
                created: 0,
                health: if error.is_some() { Health::Bad } else { Health::Good },
                cells: Box::new([
                    Cell::Text(error.as_deref().unwrap_or("Listening").into()),
                    Cell::Text(format!("localhost:{}", f.local).into()),
                    Cell::Text(format!("{}{port}", f.remote.number).into()),
                    Cell::Num(open as i64),
                    Cell::Num(total as i64),
                    Cell::Text(f.context.as_str().into()),
                ]),
                target: None,
                labels: None,
            })
        });
        [Op::Begin].into_iter().chain(rows).chain([Op::Synced]).collect()
    }

    fn key_rows(&self) -> Vec<Op> {
        let rows = ACTIONS.iter().enumerate().map(|(i, a)| {
            Op::Put(Row {
                // Never shown. Keeps them in order.
                ns: format!("{i:03}").into(),
                name: a.id.into(),
                created: 0,
                health: Health::Normal,
                cells: Box::new([
                    Cell::Text(self.config.keys.keys(i).into()),
                    Cell::Text(Keymap::default_key(i).to_string().into()),
                    Cell::Text(a.does.into()),
                ]),
                target: None,
                labels: None,
            })
        });
        [Op::Begin].into_iter().chain(rows).chain([Op::Synced]).collect()
    }

    /// Reads the settings file. Mistakes in it are reported, and the rest is used.
    pub fn load_config(&mut self) {
        let Some(path) = &self.config_path else { return };
        let (config, problems) = config::load(path);
        let text = problems.first().map(|p| match problems.len() {
            1 => format!("config file: {p}"),
            n => format!("config file: {p} (and {} more)", n - 1),
        });
        self.use_config(config);
        if let Some(text) = text {
            self.flash = Some((text, Health::Warn, Instant::now()));
        }
    }

    fn use_config(&mut self, config: Config) {
        self.config = config;
        let rows = self.key_rows();
        if let Some(w) = self.watches.get_mut(&Scope::new(Kind::Keys, None)) {
            w.table.apply(rows);
        }
    }

    /// The action under the cursor on the keys page.
    fn selected_action(&self) -> Option<usize> {
        let (kind, row) = self.current_row()?;
        if kind == Kind::Keys { keys::find(&row.name) } else { None }
    }

    /// Changes a key, or resets it. False if that wasn't possible.
    fn rebind(&mut self, action: usize, key: Option<Press>) -> bool {
        let Some(path) = &self.config_path else {
            self.report(Err("there is no home folder to keep settings in".into()));
            return false;
        };
        let result = config::save_key(path, action, key).map(|config| {
            self.use_config(config);
            format!("{} is now {}", ACTIONS[action].id, self.config.keys.keys(action))
        });
        let ok = result.is_ok();
        self.report(result);
        ok
    }

    fn refresh_forwards(&mut self) {
        let rows = self.forward_rows();
        if let Some(w) = self.watches.get_mut(&Scope::new(Kind::Forwards, None)) {
            w.table.apply(rows);
        }
    }

    pub fn on_msg(&mut self, msg: Msg) {
        match msg {
            Msg::Connected(id, result) if id == self.link_id => match result {
                Ok(c) => self.connected(c),
                Err(e) => self.link = Link::Down(e),
            },
            Msg::Healthy(id, ok) if id == self.link_id => {
                self.stalled = !ok;
                if ok {
                    self.restart_watches();
                }
            }
            Msg::Discovered(id, result) if id == self.link_id => {
                self.custom = Some(result.unwrap_or_else(|e| {
                    self.flash(format!("could not look up custom resources: {e}"));
                    vec![]
                }));
            }
            Msg::Connected(..) | Msg::Healthy(..) | Msg::Discovered(..) => {}
            Msg::Doc(id, result) => {
                let docs = self.pages.iter_mut().filter_map(|p| if let Page::Doc(d) = p { Some(d) } else { None });
                let Some(d) = docs.into_iter().find(|d| d.id == id) else { return };
                d.loaded = true;
                d.error = None;
                match result {
                    Ok(DocContent::Object(o)) => d.object = Some(o),
                    Ok(DocContent::Text(lines)) => d.lines = lines,
                    Err(e) => d.error = Some(e),
                }
                d.render();
            }
            Msg::Acted(result) => self.report(result),
            Msg::Copied(text, true) => self.report(Ok(match text.lines().count() {
                0 | 1 if text.chars().count() <= 60 => format!("copied {text}"),
                0 | 1 => format!("copied {} characters", text.chars().count()),
                n => format!("copied {n} lines"),
            })),
            Msg::Copied(text, false) => {
                self.clipboard = Some(text);
                self.report(Ok("sent to your terminal's clipboard".into()));
            }
            Msg::Offered(id, result) if id == self.link_id => match result {
                // Don't take the keyboard from someone who went on typing.
                Ok(o) if matches!(self.mode, Mode::Normal) => {
                    let text = o.ports.first().map_or(String::new(), suggestion);
                    self.mode = Mode::Forward(o, 0, text);
                }
                Ok(_) => {}
                Err(e) => self.report(Err(e)),
            },
            Msg::Offered(..) => {}
            Msg::EditReady(id, result) if id == self.link_id => match result {
                Ok(edit) => self.suspend = Some(Suspend::Edit(edit)),
                Err(e) => self.report(Err(e)),
            },
            Msg::EditReady(..) => {}
            Msg::Checked(id, result) => {
                if let Some(Page::Review(r)) = self.pages.last_mut()
                    && r.id == id
                {
                    r.check = result.map_or_else(Check::Failed, |_| Check::Passed);
                }
            }
            Msg::Saved(id, result) => {
                let ours = matches!(self.pages.last(), Some(Page::Review(r)) if r.id == id);
                match (result, self.pages.last_mut()) {
                    (Err(e), Some(Page::Review(r))) if ours => r.check = Check::Failed(e),
                    (Ok(text), _) if ours => {
                        self.pages.pop();
                        self.ensure_watch();
                        self.load_doc();
                        self.report(Ok(text));
                    }
                    (result, _) => self.report(result),
                }
            }
        }
    }

    pub fn on_update(&mut self, id: u64, update: Update) {
        // Ids are unique, so late messages from a dropped watch find nothing.
        let Some(w) = self.watches.values_mut().find(|w| w.id == id) else { return };
        match update {
            Update::Ops(ops) => {
                w.table.apply(ops);
                w.error = None;
            }
            Update::Error(e) => w.error = Some(e),
            Update::Usage(Ok(used)) => {
                w.table.set_used(used);
                w.no_usage = None;
            }
            // Old numbers would look current, so they go.
            Update::Usage(Err(e)) => {
                w.table.set_used(HashMap::new());
                w.no_usage = Some(e);
            }
        }
    }

    pub fn on_log(&mut self, id: u64, event: LogEvent) {
        if let Some(Page::Logs(v)) = self.pages.last_mut()
            && v.id == id
        {
            v.on_event(event);
        }
    }

    pub fn on_shell(&mut self, id: u64, event: ShellEvent) {
        let ours = matches!(self.pages.last(), Some(Page::Shell(s)) if s.id == id);
        match (event, self.pages.last_mut()) {
            (ShellEvent::Ended(result), _) => {
                if ours {
                    self.leave_shell();
                }
                // Also if it is gone already: a leftover pod is worth knowing about.
                if let Err(e) = result {
                    self.report(Err(e));
                }
            }
            (event, Some(Page::Shell(s))) if ours => s.on_event(event),
            _ => {}
        }
    }

    pub fn in_shell(&self) -> bool {
        matches!(self.pages.last(), Some(Page::Shell(_)))
    }

    fn leave_shell(&mut self) {
        if self.in_shell() {
            self.pages.pop();
            self.selection = None;
            self.ensure_watch();
        }
    }

    fn open_shell(&mut self, title: String, place: Place) {
        let Some(client) = self.writer() else { return };
        let id = self.id();
        let (handle, task) = shell::open(client, place, id, self.out.shell.clone());
        self.shells.retain(|t| !t.is_finished());
        self.shells.push(task);
        self.push(Page::Shell(Box::new(ShellView::new(id, title, handle))));
    }

    /// Closes every shell. The returned tasks delete what the shells needed.
    pub fn close_shells(&mut self) -> Vec<JoinHandle<()>> {
        self.pages.retain(|p| !matches!(p, Page::Shell(_)));
        std::mem::take(&mut self.shells)
    }

    pub fn on_tick(&mut self) {
        for scope in self.pages.last().map(Page::scopes).unwrap_or_default() {
            if let Some(w) = self.watches.get_mut(&scope) {
                w.last_used = Instant::now();
            }
        }
        self.refresh_forwards();
        self.watches.retain(|_, w| w.last_used.elapsed() < KEEP_WATCH);
        if self.flash.as_ref().is_some_and(|(_, _, t)| t.elapsed() > Duration::from_secs(8)) {
            self.flash = None;
        }
    }

    /// Brings the visible page up to date. Called once per frame, however many changes arrived.
    pub fn prepare(&mut self) {
        let watches = &self.watches;
        match self.pages.last_mut() {
            Some(Page::Table(v)) => {
                if let Some(w) = watches.get(&v.scope) {
                    v.rebuild(w);
                }
            }
            Some(Page::Cluster(m)) => {
                let [nodes, pods] = ClusterMap::scopes().map(|s| watches.get(&s));
                m.rebuild(nodes, pods);
            }
            Some(Page::Services(m)) => {
                let [services, ingresses, pods] = m.scopes().map(|s| watches.get(&s));
                m.rebuild(services, ingresses, pods);
            }
            _ => {}
        }
    }

    pub fn flash(&mut self, text: impl Into<String>) {
        self.flash = Some((text.into(), Health::Normal, Instant::now()));
    }

    fn report(&mut self, result: Result<String, String>) {
        let (text, health) = match result {
            Ok(t) => (t, Health::Good),
            Err(e) => (e, Health::Bad),
        };
        self.flash = Some((text, health, Instant::now()));
    }

    /// The client, if changing the cluster is allowed right now.
    fn writer(&mut self) -> Option<Client> {
        if self.read_only {
            self.flash("read-only mode: changes are disabled");
            return None;
        }
        self.reader()
    }

    fn reader(&mut self) -> Option<Client> {
        if let Link::Up(client, _) = &self.link {
            return Some(client.clone());
        }
        self.flash("not connected");
        None
    }

    pub fn on_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        self.selection = None;
        if let Some(Page::Shell(s)) = self.pages.last_mut() {
            self.flash = None;
            // Everything else belongs to the shell, ctrl+c too.
            match self.config.keys.leaves_shell(Press::from_event(key)) {
                true => self.leave_shell(),
                false => s.on_key(key),
            }
            return;
        }
        if ctrl && key.code == KeyCode::Char('c') {
            self.quit = true;
            return;
        }
        self.flash = None;
        match std::mem::replace(&mut self.mode, Mode::Normal) {
            Mode::Command(mut text) => match key.code {
                KeyCode::Enter => self.run_command(text.trim()),
                KeyCode::Esc => {}
                KeyCode::Tab | KeyCode::Right => {
                    text = self.complete(&text).map_or(text, String::from);
                    self.mode = Mode::Command(text);
                }
                code => {
                    // Backspace on an empty prompt closes it.
                    if edit(&mut text, code, ctrl) {
                        self.mode = Mode::Command(text);
                    }
                }
            },
            Mode::Search(mut text) => match key.code {
                KeyCode::Enter => self.submit_search(&text),
                KeyCode::Esc => self.set_search(""),
                code => {
                    if edit(&mut text, code, ctrl) {
                        self.set_search(&text);
                        self.mode = Mode::Search(text);
                    }
                }
            },
            Mode::Confirm { subject, action, typed } => match (key.code, typed) {
                (KeyCode::Esc, _) | (KeyCode::Char('n'), None) => self.flash("cancelled"),
                (KeyCode::Char('y'), None) => self.act(subject, action),
                (KeyCode::Enter, Some(t)) if t == subject.name => self.act(subject, action),
                (code, Some(mut t)) => {
                    edit(&mut t, code, ctrl);
                    self.mode = Mode::Confirm { subject, action, typed: Some(t) };
                }
                (_, None) => self.mode = Mode::Confirm { subject, action, typed: None },
            },
            Mode::Scale(subject, mut text) => match (key.code, text.parse()) {
                (KeyCode::Esc, _) => self.flash("cancelled"),
                (KeyCode::Enter, Ok(n)) => self.act(subject, Action::Scale(n)),
                (code, _) => {
                    if !matches!(code, KeyCode::Char(c) if !c.is_ascii_digit()) {
                        edit(&mut text, code, ctrl);
                    }
                    self.mode = Mode::Scale(subject, text);
                }
            },
            Mode::Forward(offer, at, mut text) => match key.code {
                KeyCode::Esc => self.flash("cancelled"),
                KeyCode::Enter => self.forward(offer, at, text),
                KeyCode::Tab | KeyCode::Down | KeyCode::Up if !offer.ports.is_empty() => {
                    let n = offer.ports.len();
                    let at = if key.code == KeyCode::Up { at + n - 1 } else { at + 1 } % n;
                    let text = suggestion(&offer.ports[at]);
                    self.mode = Mode::Forward(offer, at, text);
                }
                code => {
                    if !matches!(code, KeyCode::Char(c) if !ctrl && !c.is_ascii_digit() && c != ':') {
                        edit(&mut text, code, ctrl);
                    }
                    self.mode = Mode::Forward(offer, at, text);
                }
            },
            Mode::NodeShell(name) => match key.code {
                KeyCode::Char('y') => {
                    let (ns, image) = (self.config.node_namespace.clone(), self.config.node_image.clone());
                    self.open_shell(format!("node/{name}"), Place::Node { name, ns, image });
                }
                KeyCode::Char('n') | KeyCode::Esc => self.flash("cancelled"),
                _ => self.mode = Mode::NodeShell(name),
            },
            Mode::Rebind(_) if key.code == KeyCode::Esc => self.flash("cancelled"),
            Mode::Rebind(action) => {
                if !self.rebind(action, Some(Press::from_event(key))) {
                    self.mode = Mode::Rebind(action);
                }
            }
            Mode::Help => {}
            Mode::Normal => {
                let (page, row) = self.key_context();
                if let Some(k) = self.config.keys.translate(Press::from_event(key), page, row)
                    && !k.alt
                {
                    self.on_normal_key(k.code, k.ctrl);
                }
            }
        }
    }

    /// What decides the meaning of a key.
    fn key_context(&self) -> (u8, keys::Row) {
        let page = match self.pages.last() {
            Some(Page::Table(_)) => keys::TABLE,
            Some(Page::Cluster(_)) => keys::NODES,
            Some(Page::Services(_)) => keys::SERVICES,
            Some(Page::Doc(_)) => keys::DOC,
            Some(Page::Logs(_)) => keys::LOGS,
            Some(Page::Shell(_)) => keys::SHELL,
            Some(Page::Review(_)) | None => 0,
        };
        let row = match self.current_row() {
            Some((Kind::Deployments | Kind::StatefulSets | Kind::ReplicaSets, _)) => keys::Row::Scalable,
            Some((Kind::Pods | Kind::Containers | Kind::Nodes, _)) => keys::Row::HasShell,
            _ => keys::Row::Any,
        };
        (page, row)
    }

    pub fn on_mouse(&mut self, event: MouseEvent) {
        let at = Position::new(event.column, event.row);
        match event.kind {
            MouseEventKind::Down(MouseButton::Left) if self.screen.contains(at) => {
                // Outside the box, on the first and last lines, one line at a time.
                let line = Rect { y: at.y, height: 1, ..self.screen };
                let area = if self.area.contains(at) { self.area } else { line };
                self.selection = Some(Selection::new(at, area));
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                if let Some(s) = &mut self.selection {
                    s.drag(at);
                }
            }
            MouseEventKind::Up(MouseButton::Left) => {
                let Some(s) = self.selection.take() else { return };
                if s.is_drag() {
                    self.copy(s.text());
                } else if self.clicks.is_double(at) {
                    self.copy(self.whole_name(at, s.word()));
                } else if let Some(i) = self.row_at(at)
                    && let Some(Page::Table(v)) = self.pages.last_mut()
                {
                    v.move_to(i);
                }
            }
            MouseEventKind::ScrollUp => self.wheel(3),
            MouseEventKind::ScrollDown => self.wheel(-3),
            _ => {}
        }
    }

    /// The table row at a position.
    fn row_at(&self, at: Position) -> Option<usize> {
        let Some(Page::Table(v)) = self.pages.last() else { return None };
        if !matches!(self.mode, Mode::Normal) || !self.area.contains(at) {
            return None;
        }
        // The first line has the column names.
        let i = v.offset + usize::from(at.y - self.area.y).checked_sub(1)?;
        (i < v.rows.len()).then_some(i)
    }

    /// A name that was cut to fit its column is copied in full.
    fn whole_name(&self, at: Position, word: String) -> String {
        let (Some(i), Some(Page::Table(v))) = (self.row_at(at), self.pages.last()) else { return word };
        match word.strip_suffix('…') {
            Some(start) if !start.is_empty() && v.rows[i].name.starts_with(start) => v.rows[i].name.to_string(),
            _ => word,
        }
    }

    fn copy(&self, text: String) {
        if !text.trim().is_empty() {
            self.spawn(async move {
                let done = mouse::copy(&text).await;
                Msg::Copied(text, done)
            });
        }
    }

    /// Up is positive.
    fn wheel(&mut self, lines: isize) {
        if let Some(Page::Shell(s)) = self.pages.last_mut() {
            return s.wheel(lines);
        }
        if matches!(self.mode, Mode::Normal | Mode::Search(_)) {
            // One line of a grid is a whole row of nodes.
            let grid = matches!(self.pages.last(), Some(Page::Cluster(m)) if !m.list);
            for _ in 0..if grid { 1 } else { lines.unsigned_abs() } {
                self.on_normal_key(if lines > 0 { KeyCode::Up } else { KeyCode::Down }, false);
            }
        }
    }

    pub fn on_paste(&mut self, text: &str) {
        if let Some(Page::Shell(s)) = self.pages.last_mut() {
            return s.on_paste(text);
        }
        let clean = || text.chars().filter(|c| !c.is_control());
        match &mut self.mode {
            Mode::Command(t) => t.extend(clean()),
            Mode::Search(t) => {
                t.extend(clean());
                let t = t.clone();
                self.set_search(&t);
            }
            _ => {}
        }
    }

    fn set_search(&mut self, text: &str) {
        match self.pages.last_mut() {
            Some(Page::Table(v)) => {
                // `-l` is a server-side selector and only applies on Enter.
                v.filter = if text.starts_with('-') { String::new() } else { text.into() };
                v.invalidate();
            }
            Some(Page::Doc(d)) => {
                d.search = text.into();
                d.find(true, true);
            }
            Some(Page::Logs(l)) => l.set_filter(text),
            Some(Page::Cluster(m)) => {
                m.filter = text.into();
                m.invalidate();
            }
            Some(Page::Services(m)) => {
                m.filter = text.into();
                m.invalidate();
            }
            Some(Page::Review(_) | Page::Shell(_)) | None => {}
        }
    }

    fn submit_search(&mut self, text: &str) {
        let Some(Page::Table(v)) = self.pages.last() else { return };
        let Some(labels) = text.strip_prefix("-l").map(str::trim).filter(|l| !l.is_empty()) else { return };
        if matches!(v.scope.kind, Kind::Contexts | Kind::Forwards | Kind::Keys | Kind::Relations | Kind::Containers) {
            return self.flash("these have no labels");
        }
        let mut scope = v.scope.clone();
        scope.labels = Some(match &scope.labels {
            Some(old) => format!("{old},{labels}"),
            None => labels.into(),
        });
        self.open(scope, Some(format!("-l {labels}")));
    }

    fn find_kind(&self, name: &str) -> Option<Kind> {
        let lower = name.to_lowercase();
        let custom = || self.custom.iter().flatten().copied();
        Kind::parse(name)
            .or_else(|| custom().find(|k| k.info().title == lower))
            .or_else(|| custom().find(|k| k.info().aliases.contains(&lower.as_str())))
    }

    fn resolve(&self, group: &str, api_kind: &str) -> Option<Kind> {
        let same = |k: &Kind| k.info().group == group && k.info().api_kind == api_kind;
        Kind::from_api(group, api_kind).or_else(|| self.custom.iter().flatten().copied().find(same))
    }

    /// The first resource name that starts with `text`.
    pub fn complete(&self, text: &str) -> Option<&'static str> {
        if text.is_empty() {
            return None;
        }
        let all = Kind::ALL.into_iter().chain(self.custom.iter().flatten().copied());
        all.map(|k| k.info().title).chain(Map::NAMES).find(|t| t.starts_with(&text.to_lowercase()))
    }

    fn run_command(&mut self, text: &str) {
        let mut words = text.split_whitespace();
        let Some(cmd) = words.next() else { return };
        let arg = words.next();
        if matches!(cmd, "q" | "q!" | "quit" | "exit") {
            self.quit = true;
            return;
        }
        if let Some(map) = Map::parse(cmd) {
            if let Some(ns) = arg {
                self.ns = namespace_arg(ns);
            }
            return self.open_map(map);
        }
        match (self.find_kind(cmd), arg) {
            (Some(Kind::Contexts), Some(name)) => {
                self.switch_context(name);
                if self.pages.is_empty() {
                    self.open(Scope::new(Kind::Pods, self.ns.clone()), None);
                }
            }
            (Some(Kind::Namespaces), Some(ns)) => self.use_namespace(ns),
            (Some(kind), arg) => {
                if let Some(ns) = arg {
                    self.ns = namespace_arg(ns);
                }
                self.open(Scope::new(kind, self.ns.clone()), None);
            }
            (None, _) if self.custom.is_none() => self.flash("still looking up custom resources, try again"),
            (None, _) => self.flash(format!("the cluster has no resource called '{cmd}'")),
        }
    }

    /// Switches namespace and stays on the current kind if that makes sense.
    fn use_namespace(&mut self, ns: &str) {
        self.ns = namespace_arg(ns);
        let kind = match self.pages.last() {
            Some(Page::Services(_)) => return self.open_map(Map::Services),
            Some(Page::Table(v)) if v.scope.kind.info().namespaced && v.scope.kind != Kind::Containers => v.scope.kind,
            _ => Kind::Pods,
        };
        self.open(Scope::new(kind, self.ns.clone()), None);
    }

    fn back(&mut self) {
        match self.pages.last_mut() {
            Some(Page::Table(v)) if !v.filter.is_empty() => {
                v.filter.clear();
                return v.invalidate();
            }
            Some(Page::Logs(l)) if !l.filter.is_empty() => return l.set_filter(""),
            Some(Page::Cluster(ClusterMap { filter, .. }) | Page::Services(ServiceMap { filter, .. }))
                if !filter.is_empty() =>
            {
                return self.set_search("");
            }
            Some(Page::Review(Review { check: Check::Saving, .. })) => return,
            Some(Page::Review(_)) => self.flash("edit discarded"),
            _ => {}
        }
        if self.pages.len() > 1 {
            self.pages.pop();
            self.ensure_watch();
        }
    }

    fn on_normal_key(&mut self, code: KeyCode, ctrl: bool) {
        // A pending edit must be finished or discarded first.
        let review = matches!(self.pages.last(), Some(Page::Review(_)));
        match code {
            KeyCode::Char(':') if !review => return self.mode = Mode::Command(String::new()),
            KeyCode::Char('/') if !review => return self.mode = Mode::Search(String::new()),
            KeyCode::Char('?') => return self.mode = Mode::Help,
            KeyCode::Esc | KeyCode::Char('q') => return self.back(),
            _ => {}
        }
        // How far one line and one screen are.
        let step = if let Some(Page::Cluster(m)) = self.pages.last() { m.columns } else { 1 };
        let page = self.height.max(1) * step;
        let (at, len) = match self.pages.last() {
            Some(Page::Cluster(m)) => (m.cursor, m.tiles.len()),
            Some(Page::Services(m)) => (m.cursor, m.lines.len()),
            Some(Page::Table(v)) => (v.cursor, v.rows.len()),
            Some(Page::Doc(d)) => (d.offset, d.lines.len()),
            Some(Page::Logs(l)) => (l.top, l.buffer.len()),
            Some(Page::Review(r)) => (r.offset, r.lines.len()),
            Some(Page::Shell(_)) | None => return,
        };
        let target = match code {
            KeyCode::Down | KeyCode::Char('j') => Some(at + step),
            // In a grid, the top line stays in its column.
            KeyCode::Up | KeyCode::Char('k') => Some(if at < step { at } else { at - step }),
            KeyCode::PageDown => Some(at + page),
            KeyCode::Char('f') if ctrl => Some(at + page),
            KeyCode::PageUp => Some(at.saturating_sub(page)),
            KeyCode::Char('b') if ctrl => Some(at.saturating_sub(page)),
            KeyCode::Home | KeyCode::Char('g') => Some(0),
            KeyCode::End | KeyCode::Char('G') => Some(len),
            _ => None,
        };
        match (self.pages.last_mut(), target) {
            (Some(Page::Table(v)), Some(t)) => v.move_to(t),
            (Some(Page::Doc(d)), Some(t)) => d.offset = t.min(len.saturating_sub(page)),
            (Some(Page::Logs(l)), Some(t)) => l.scroll_to(t, page),
            (Some(Page::Review(r)), Some(t)) => r.offset = t.min(len.saturating_sub(page)),
            (Some(Page::Cluster(m)), Some(t)) => m.move_to(t),
            (Some(Page::Services(m)), Some(t)) => m.move_to(t),
            (Some(Page::Cluster(_) | Page::Services(_)), None) => self.on_map_key(code, ctrl),
            (Some(Page::Table(_)), None) => self.on_table_key(code, ctrl),
            (Some(Page::Doc(_)), None) => self.on_doc_key(code, ctrl),
            (Some(Page::Logs(_)), None) => self.on_log_key(code),
            (Some(Page::Review(_)), None) => self.on_review_key(code),
            (Some(Page::Shell(_)) | None, _) => {}
        }
    }

    fn on_map_key(&mut self, code: KeyCode, ctrl: bool) {
        match (code, self.pages.last_mut()) {
            (KeyCode::Char('r'), _) if ctrl => self.reload(),
            _ if ctrl => {}
            (KeyCode::Enter, _) => self.drill(),
            (KeyCode::Char('y'), _) => self.open_doc(false),
            (KeyCode::Char('d'), _) => self.open_doc(true),
            (KeyCode::Char('e'), _) => self.start_edit(),
            (KeyCode::Char('J'), _) => self.open_relations(),
            (KeyCode::Char('F'), _) => self.ask_forward(),
            (KeyCode::Char('s'), Some(Page::Cluster(_))) => self.scale_or_shell(),
            (KeyCode::Char('f'), _) => self.open(Scope::new(Kind::Forwards, None), None),
            (KeyCode::Char('0'), Some(Page::Services(_))) => self.use_namespace("all"),
            (KeyCode::Char('l'), Some(Page::Services(_))) => self.open_logs(false),
            (KeyCode::Left, Some(Page::Services(m))) => m.sideways(false),
            (KeyCode::Right | KeyCode::Tab, Some(Page::Services(m))) => m.sideways(true),
            (KeyCode::Left, Some(Page::Cluster(m))) => m.move_to(m.cursor.saturating_sub(1)),
            (KeyCode::Right, Some(Page::Cluster(m))) => m.move_to(m.cursor + 1),
            (KeyCode::Char('r'), Some(Page::Cluster(m))) => {
                if !m.toggle_requested() {
                    self.flash("only requests are known: the cluster reports no usage");
                }
            }
            (KeyCode::Char(c @ ('c' | 'm' | 'p' | 'w')), Some(Page::Cluster(m))) => {
                // Choosing a number in the list means sorting by it.
                m.worst_first |= m.list && c != 'w';
                match c {
                    'c' => m.measure = Measure::Cpu,
                    'm' => m.measure = Measure::Memory,
                    'p' => m.measure = Measure::Pods,
                    _ => m.worst_first = !m.worst_first,
                }
                m.invalidate();
            }
            _ => {}
        }
    }

    /// Lists everything on the page again, or connects again.
    fn reload(&mut self) {
        if matches!(self.link, Link::Down(_)) && !self.context.is_empty() {
            return self.connect();
        }
        for scope in self.pages.last().map(Page::scopes).unwrap_or_default() {
            self.watches.remove(&scope);
        }
        self.ensure_watch();
        self.flash("reloading");
    }

    fn on_table_key(&mut self, code: KeyCode, ctrl: bool) {
        let Some(Page::Table(v)) = self.pages.last_mut() else { return };
        match code {
            KeyCode::Char('w') if ctrl => {
                v.wide = !v.wide;
                v.widths.clear();
            }
            KeyCode::Char('r') if ctrl => self.reload(),
            KeyCode::Char('d') if ctrl => self.ask_delete(),
            _ if ctrl => {}
            KeyCode::Enter => self.drill(),
            KeyCode::Char('y') => self.open_doc(false),
            KeyCode::Char('d') => self.open_doc(true),
            KeyCode::Char('e') => self.start_edit(),
            KeyCode::Char('l') => self.open_logs(false),
            KeyCode::Char('p') => self.open_logs(true),
            KeyCode::Char('r') => self.ask_restart(),
            KeyCode::Char('s') => self.scale_or_shell(),
            KeyCode::Char('J') => self.open_relations(),
            KeyCode::Char('F') => self.ask_forward(),
            KeyCode::Char('f') => self.open(Scope::new(Kind::Forwards, None), None),
            KeyCode::Char('0') => self.use_namespace("all"),
            KeyCode::Char('N') => v.sort_by(SortBy::Name),
            KeyCode::Char('A') => v.sort_by(SortBy::Age),
            KeyCode::Char('P') => v.sort_by(SortBy::Namespace),
            KeyCode::Char('S') => v.sort_by_column(&["STATUS", "STATE", "TYPE"]),
            KeyCode::Char('R') => v.sort_by_column(&["READY"]),
            KeyCode::Char('T') => v.sort_by_column(&["RESTARTS"]),
            KeyCode::Char('C') => v.sort_by_usage("CPU"),
            KeyCode::Char('M') => v.sort_by_usage("MEM"),
            KeyCode::Char('O') => v.sort_by_column(&["NODE"]),
            KeyCode::Char('I') => v.sort_by_column(&["IP", "INTERNAL-IP"]),
            KeyCode::Char(c @ ('<' | '>')) => {
                let cols = v.sortable();
                let i = cols.iter().position(|c| *c == v.sort.by).unwrap_or(0);
                let step = if c == '>' { 1 } else { cols.len() - 1 };
                v.sort_by(cols[(i + step) % cols.len()]);
            }
            _ => {}
        }
    }

    fn on_doc_key(&mut self, code: KeyCode, ctrl: bool) {
        let Some(Page::Doc(d)) = self.pages.last_mut() else { return };
        match code {
            KeyCode::Right => d.hoffset += 8,
            KeyCode::Left => d.hoffset = d.hoffset.saturating_sub(8),
            KeyCode::Char('n') => d.find(true, false),
            KeyCode::Char('N') => d.find(false, false),
            KeyCode::Char('m') if !d.describe => {
                d.managed_fields = !d.managed_fields;
                d.render();
            }
            KeyCode::Char('x') if !d.describe && d.subject.kind == Kind::Secrets => {
                d.reveal = !d.reveal;
                d.render();
            }
            KeyCode::Char('e') => self.start_edit(),
            KeyCode::Char('r') if ctrl => self.load_doc(),
            _ => {}
        }
    }

    fn on_log_key(&mut self, code: KeyCode) {
        let Some(Page::Logs(l)) = self.pages.last_mut() else { return };
        match code {
            KeyCode::Right => l.hoffset += 16,
            KeyCode::Left => l.hoffset = l.hoffset.saturating_sub(16),
            KeyCode::Char('s') => l.follow = !l.follow,
            KeyCode::Char('w') => (l.wrap, l.hoffset) = (!l.wrap, 0),
            KeyCode::Char('t') => l.timestamps = !l.timestamps,
            KeyCode::Char('p') => {
                let target = Target { previous: !l.target.previous, ..l.target.clone() };
                let title = l.title.clone();
                self.pages.pop();
                self.start_logs(title, target);
            }
            _ => {}
        }
    }

    fn on_review_key(&mut self, code: KeyCode) {
        let Some(Page::Review(r)) = self.pages.last_mut() else { return };
        match (code, &r.check) {
            (KeyCode::Char('e'), Check::Passed | Check::Failed(_)) => {
                if let Some(Page::Review(r)) = self.pages.pop() {
                    self.suspend = Some(Suspend::Edit(r.edit));
                }
            }
            (KeyCode::Char('y'), Check::Passed) => {
                let Some(edited) = r.edited.clone() else { return };
                let (id, request) = (r.id, r.edit.request());
                let Some(client) = self.writer() else { return };
                if let Some(Page::Review(r)) = self.pages.last_mut() {
                    r.check = Check::Saving;
                }
                self.spawn(async move { Msg::Saved(id, request.send(client, edited, false).await) });
            }
            _ => {}
        }
    }

    /// The page doesn't need the cluster.
    pub fn shows_local(&self) -> bool {
        matches!(self.pages.last(), Some(Page::Table(v)) if v.scope.kind.is_local())
    }

    pub fn current_row(&self) -> Option<(Kind, Arc<Row>)> {
        match self.pages.last()? {
            Page::Table(v) => Some((v.scope.kind, v.rows.get(v.cursor)?.clone())),
            Page::Cluster(m) => Some((Kind::Nodes, m.tiles.get(m.cursor)?.row.clone())),
            Page::Services(m) => m.row(),
            _ => None,
        }
    }

    fn row_link(&self, row: &Row) -> Option<(Kind, relations::Link)> {
        let link: relations::Link = serde_json::from_str(row.target.as_deref()?).ok()?;
        Some((self.resolve(&link.group, &link.kind)?, link))
    }

    /// The single object that keys like `y` and `d` act on.
    fn subject(&self) -> Option<Subject> {
        if let Some(Page::Doc(d)) = self.pages.last() {
            return Some(d.subject.clone());
        }
        if let Some(Page::Services(m)) = self.pages.last()
            && m.workload().is_some()
        {
            return m.subject(|kind| self.workload_kind(kind));
        }
        let (kind, row) = self.current_row()?;
        match kind {
            Kind::Contexts | Kind::Forwards | Kind::Keys => None,
            Kind::Relations => {
                let (kind, link) = self.row_link(&row)?;
                (!link.name.is_empty()).then_some(Subject { kind, ns: link.ns, name: link.name })
            }
            Kind::Containers => {
                Some(Subject { kind: Kind::Pods, ns: row.ns.to_string(), name: self.container_pod()?.into() })
            }
            kind => Some(Subject { kind, ns: row.ns.to_string(), name: row.name.to_string() }),
        }
    }

    /// The pod whose containers are on screen.
    fn container_pod(&self) -> Option<&str> {
        match self.pages.last()? {
            Page::Table(v) if v.scope.kind == Kind::Containers => {
                v.scope.fields.as_deref()?.strip_prefix("metadata.name=")
            }
            _ => None,
        }
    }

    /// The kind of a pod's owner, known only by its API name.
    fn workload_kind(&self, api_kind: &str) -> Option<Kind> {
        let mut all = Kind::ALL.into_iter().chain(self.custom.iter().flatten().copied());
        all.find(|k| k.info().api_kind == api_kind)
    }

    /// Enter: follow the resource to what it contains or selects.
    fn drill(&mut self) {
        if let Some(Page::Services(m)) = self.pages.last()
            && m.workload().is_some()
        {
            // Its own table, where it can be scaled and restarted, and Enter goes on to its pods.
            let Some(s) = self.subject() else { return self.flash("this kind can't be opened") };
            return self.open(Scope { fields: by_name(&s.name), ..Scope::new(s.kind, Some(s.ns)) }, None);
        }
        let Some((kind, row)) = self.current_row() else { return };
        let (name, ns) = (row.name.to_string(), Some(row.ns.to_string()));
        let from = Some(format!("{}/{name}", kind.info().api_kind.to_lowercase()));
        let target = row.target.as_deref().map(String::from);
        match kind {
            Kind::Keys => {
                if let Some(i) = self.selected_action() {
                    self.mode = Mode::Rebind(i);
                }
            }
            Kind::Forwards => {
                let at = Kind::Forwards.column("LOCAL").map(|c| &row.cells[c]);
                if let Some(Cell::Text(at)) = at {
                    let stop = self.config.keys.text("; {delete} stops the forward").unwrap_or_default();
                    self.flash(format!("open {at} in a browser or another program{stop}"));
                }
            }
            Kind::Contexts => {
                self.switch_context(&name);
                self.open(Scope::new(Kind::Pods, self.ns.clone()), None);
            }
            Kind::Namespaces => {
                self.ns = Some(name);
                self.open(Scope::new(Kind::Pods, self.ns.clone()), None);
            }
            Kind::Nodes => {
                let fields = Some(format!("spec.nodeName={name}"));
                self.open(Scope { fields, ..Scope::new(Kind::Pods, None) }, from);
            }
            Kind::CronJobs => {
                self.open(Scope { owner_uid: target, ..Scope::new(Kind::Jobs, ns) }, from);
            }
            Kind::Pods => {
                self.open(Scope { fields: by_name(&name), ..Scope::new(Kind::Containers, ns) }, from);
            }
            Kind::Containers => self.open_logs(false),
            Kind::Relations => {
                let Some((kind, link)) = self.row_link(&row) else {
                    return self.flash("this can't be opened");
                };
                let ns = Some(link.ns).filter(|n| !n.is_empty());
                let fields = if link.name.is_empty() { link.fields } else { by_name(&link.name) };
                let scope = Scope { labels: link.labels, fields, owner_uid: link.owner_uid, ..Scope::new(kind, ns) };
                let from = match self.pages.last() {
                    Some(Page::Table(v)) => v.from.clone(),
                    _ => None,
                };
                self.open(scope, from);
            }
            Kind::Custom(i) if i.plural == "customresourcedefinitions" => match self.find_kind(&name) {
                Some(kind) => self.open(Scope::new(kind, None), from),
                None => self.flash(format!("{name} is not served by the cluster")),
            },
            Kind::Services
            | Kind::Deployments
            | Kind::ReplicaSets
            | Kind::StatefulSets
            | Kind::DaemonSets
            | Kind::Jobs => match target {
                Some(_) => self.open(Scope { labels: target, ..Scope::new(Kind::Pods, ns) }, from),
                None => self.flash(format!("{name} has no pod selector")),
            },
            _ => self.open_doc(true),
        }
    }

    fn open_relations(&mut self) {
        let Some(s) = self.subject() else { return self.flash("select a single object first") };
        let from = Some(format!("{}/{}", s.kind.info().api_kind.to_lowercase(), s.name));
        let ns = Some(s.ns).filter(|n| !n.is_empty());
        let scope = Scope { ns, fields: Some(s.name), source: Some(s.kind), ..Scope::new(Kind::Relations, None) };
        self.open(scope, from);
    }

    fn open_doc(&mut self, describe: bool) {
        let Some(subject) = self.subject() else { return self.flash("select a single object first") };
        let id = self.id();
        self.push(Page::Doc(DocView {
            subject,
            describe,
            lines: vec![],
            error: None,
            loaded: false,
            object: None,
            offset: 0,
            hoffset: 0,
            search: String::new(),
            reveal: false,
            managed_fields: false,
            id,
        }));
        self.load_doc();
    }

    /// Reads the visible document from the cluster (again).
    fn load_doc(&mut self) {
        let Some(Page::Doc(d)) = self.pages.last() else { return };
        let (id, subject, describe) = (d.id, d.subject.clone(), d.describe);
        let Some(client) = self.reader() else { return };
        self.spawn(async move {
            Msg::Doc(
                id,
                match describe {
                    true => describe::describe(client, subject).await.map(DocContent::Text),
                    false => yaml::fetch(client, &subject).await.map(DocContent::Object),
                },
            )
        });
    }

    fn open_logs(&mut self, previous: bool) {
        let Some((kind, row)) = self.current_row() else {
            return self.flash("logs open from a service or a pod");
        };
        let mut target = Target { ns: row.ns.to_string(), labels: None, fields: None, container: None, previous };
        let mut title = row.name.to_string();
        match kind {
            Kind::Pods => target.fields = by_name(&row.name),
            Kind::Containers => {
                let Some(pod) = self.container_pod() else { return };
                title = format!("{pod}/{title}");
                target.fields = by_name(pod);
                target.container = Some(row.name.to_string());
            }
            Kind::Relations => match self.row_link(&row) {
                Some((Kind::Pods, link)) if !link.ns.is_empty() => {
                    target.ns = link.ns;
                    target.labels = link.labels;
                    target.fields = if link.name.is_empty() { link.fields } else { by_name(&link.name) };
                }
                _ => return self.flash("only pods have logs"),
            },
            Kind::Services
            | Kind::Deployments
            | Kind::ReplicaSets
            | Kind::StatefulSets
            | Kind::DaemonSets
            | Kind::Jobs => match &row.target {
                Some(labels) => {
                    title = format!("{}/{title}", kind.info().api_kind.to_lowercase());
                    target.labels = Some(labels.to_string());
                }
                None => return self.flash(format!("{title} has no pod selector")),
            },
            _ => return self.flash(format!("{} have no logs", kind.info().title)),
        }
        self.start_logs(title, target);
    }

    fn start_logs(&mut self, title: String, target: Target) {
        let Some(client) = self.reader() else { return };
        let id = self.id();
        let out = logs::Output { id, tx: self.out.logs.clone() };
        let task = tokio::spawn(logs::run(client, target.clone(), out));
        self.push(Page::Logs(LogView::new(id, title, target, task)));
    }

    fn start_edit(&mut self) {
        if self.selected_action().is_some() {
            let Some(path) = self.config_path.clone() else { return };
            return match config::create(&path) {
                Ok(()) => self.suspend = Some(Suspend::Config(path)),
                Err(e) => self.report(Err(format!("can't create {}: {e}", path.display()))),
            };
        }
        let Some(subject) = self.subject() else { return self.flash("select a single object first") };
        let Some(client) = self.writer() else { return };
        let (link, id) = (self.link_id, self.id());
        self.spawn(async move { Msg::EditReady(link, begin_edit(client, subject, id).await) });
    }

    /// The editor closed: show what changed and have the server validate it.
    pub fn edit_finished(&mut self, edit: Edit, result: Result<(), String>) {
        if let Err(e) = result {
            return self.report(Err(e));
        }
        let (edited, lines, check) = match edit.read() {
            Ok(None) => return self.flash("no changes"),
            Ok(Some(v)) => {
                let after = yaml::to_text(&v).unwrap_or_default();
                let diff = similar::TextDiff::from_lines(&edit.text, &after);
                let text = diff.unified_diff().context_radius(3).to_string();
                (Some(v), text.lines().map(String::from).collect(), Check::Running)
            }
            Err(e) => (None, vec![], Check::Failed(e)),
        };
        let id = self.id();
        if let Some(edited) = edited.clone() {
            let Some(client) = self.writer() else { return };
            let request = edit.request();
            self.spawn(async move { Msg::Checked(id, request.send(client, edited, true).await) });
        }
        self.push(Page::Review(Review { edit, lines, check, offset: 0, edited, id }));
    }

    fn act(&mut self, subject: Subject, action: Action) {
        let Some(client) = self.writer() else { return };
        self.spawn(async move { Msg::Acted(perform(client, subject, action).await) });
    }

    /// Looks up the ports of the current object, then asks which to forward.
    fn ask_forward(&mut self) {
        let container = match self.current_row() {
            Some((Kind::Containers, row)) => Some(row.name.to_string()),
            _ => None,
        };
        let Some(subject) = self.subject() else { return self.flash("select a single object first") };
        use Kind::*;
        if !matches!(subject.kind, Pods | Services | Deployments | ReplicaSets | StatefulSets | DaemonSets | Jobs) {
            return self.flash("port-forwards lead to pods, services and workloads");
        }
        // Whoever connects could change things behind that port.
        let Some(client) = self.writer() else { return };
        let link = self.link_id;
        self.spawn(async move { Msg::Offered(link, forward::offer(client, subject, container).await) });
    }

    fn forward(&mut self, offer: Offer, at: usize, text: String) {
        let Some(client) = self.writer() else { return };
        let (id, context, tx) = (self.id(), self.context.clone(), self.out.msg.clone());
        let started = offer.parse(&text).and_then(|ports| Forward::start(client, id, context, &offer, ports, tx));
        match started {
            Ok(f) => {
                self.report(Ok(format!("localhost:{} now leads to {}, port {}", f.local, f.title, f.remote.number)));
                self.forwards.push(f);
                self.refresh_forwards();
            }
            // Ask again, since usually just the local port is taken.
            Err(e) => {
                self.report(Err(e));
                self.mode = Mode::Forward(offer, at, text);
            }
        }
    }

    fn stop_forward(&mut self) {
        let Some((_, row)) = self.current_row() else { return };
        self.forwards.retain(|f| *format!("{:08}", f.id) != *row.ns);
        self.refresh_forwards();
        self.flash(format!("stopped the forward to {}", row.name));
    }

    fn ask_delete(&mut self) {
        if matches!(self.current_row(), Some((Kind::Forwards, _))) {
            return self.stop_forward();
        }
        if let Some(i) = self.selected_action() {
            self.rebind(i, None);
            return;
        }
        let is_container = self.container_pod().is_some();
        let Some(subject) = self.subject().filter(|_| !is_container) else {
            return self.flash("this can't be deleted");
        };
        if self.writer().is_none() {
            return;
        }
        let cascades =
            matches!(subject.kind, Kind::Namespaces) || subject.kind.info().plural == "customresourcedefinitions";
        self.mode = Mode::Confirm { subject, action: Action::Delete, typed: cascades.then(String::new) };
    }

    fn ask_restart(&mut self) {
        let Some(subject) = self.subject() else { return };
        if !matches!(subject.kind, Kind::Deployments | Kind::StatefulSets | Kind::DaemonSets) {
            return self.flash("only deployments, statefulsets and daemonsets can be restarted");
        }
        if self.writer().is_some() {
            self.mode = Mode::Confirm { subject, action: Action::Restart, typed: None };
        }
    }

    fn scale_or_shell(&mut self) {
        let Some((kind, row)) = self.current_row() else { return };
        match kind {
            Kind::Deployments | Kind::StatefulSets | Kind::ReplicaSets => {
                let (Some(subject), Some(_)) = (self.subject(), self.writer()) else { return };
                let now = if let Cell::Ratio(_, want) = row.cells[0] { want.to_string() } else { String::new() };
                self.mode = Mode::Scale(subject, now);
            }
            Kind::Pods | Kind::Containers => {
                let Some(pod) = self.subject() else { return };
                let container = (kind == Kind::Containers).then(|| row.name.to_string());
                let title = match &container {
                    Some(c) => format!("{}/{c}", pod.name),
                    None => pod.name.clone(),
                };
                self.open_shell(title, Place::Container { ns: pod.ns, pod: pod.name, container });
            }
            Kind::Nodes => {
                if self.writer().is_some() {
                    self.mode = Mode::NodeShell(row.name.to_string());
                }
            }
            _ => self.flash("workloads can be scaled, and pods, containers and nodes have shells"),
        }
    }
}

fn suggestion(port: &forward::Port) -> String {
    format!("{}:{}", forward::suggest(port.number), port.number)
}

/// The tasks that keep one list current.
fn start(client: &Client, scope: &Scope, id: u64, tx: &Sender<(u64, Update)>) -> Vec<JoinHandle<()>> {
    let watcher = || Watcher { client: client.clone(), scope: scope.clone(), id, tx: tx.clone() };
    let mut tasks = vec![tokio::spawn(scope.kind.watch(watcher()))];
    if usage::has_usage(scope.kind) {
        tasks.push(tokio::spawn(usage::poll(watcher())));
    }
    tasks
}

fn namespace_arg(ns: &str) -> Option<String> {
    (!matches!(ns, "all" | "*" | "-")).then(|| ns.into())
}

/// Returns false when the prompt should close.
fn edit(text: &mut String, code: KeyCode, ctrl: bool) -> bool {
    match code {
        KeyCode::Char('u') if ctrl => text.clear(),
        KeyCode::Char('w') if ctrl => {
            let end = text.trim_end().rfind(' ').map_or(0, |i| i + 1);
            text.truncate(end);
        }
        KeyCode::Char(c) if !ctrl => text.push(c),
        KeyCode::Backspace => return text.pop().is_some(),
        _ => {}
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend};
    use tokio::sync::mpsc::channel;

    fn pod_cells(node: &str, owner: &str) -> Box<[Cell]> {
        let text = |s: &str| Cell::Text(s.into());
        Box::new([
            Cell::Ratio(1, 1),
            text("Running"),
            Cell::Num(0),
            Cell::CpuUsed(None),
            Cell::MemUsed(None),
            text("10.0.0.1"),
            text(node),
            Cell::Cpu(500),
            Cell::Mem(256),
            Cell::Mem(0),
            text(owner),
        ])
    }

    fn pod(ns: &str, name: &str) -> Op {
        Op::Put(Row {
            ns: ns.into(),
            name: name.into(),
            created: 1000,
            cells: pod_cells("node-1", ""),
            health: Health::Good,
            target: None,
            labels: None,
        })
    }

    /// Looks connected, but points nowhere.
    fn client() -> Client {
        Client::try_from(kube::Config::new("http://127.0.0.1:1".parse().unwrap())).unwrap()
    }

    fn app(kind: Kind, ops: Vec<Op>) -> App {
        let mut a = App::new(
            Kubeconfig::default(),
            Senders { msg: channel(8).0, watch: channel(8).0, logs: channel(8).0, shell: channel(8).0 },
        );
        a.link = Link::Up(client(), "v1".into());
        show(&mut a, Scope::new(kind, None), ops);
        a
    }

    fn show(a: &mut App, scope: Scope, ops: Vec<Op>) {
        let mut table = Table::default();
        table.apply(ops);
        let id = a.id();
        let w = Watch { id, table, error: None, no_usage: None, tasks: vec![], last_used: Instant::now() };
        a.watches.insert(scope.clone(), w);
        a.open(scope, None);
        a.prepare();
    }

    fn press(a: &mut App, keys: &str) {
        for c in keys.chars() {
            let code = match c {
                '\n' => KeyCode::Enter,
                '\x1b' => KeyCode::Esc,
                c => KeyCode::Char(c),
            };
            a.on_key(KeyEvent::new(code, KeyModifiers::NONE));
            a.prepare();
        }
    }

    fn screen(a: &mut App, w: u16, h: u16) -> String {
        let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
        t.draw(|f| crate::ui::draw(f, a, 1060)).unwrap();
        t.backend().to_string()
    }

    fn current(a: &App) -> String {
        a.current_row().unwrap().1.name.to_string()
    }

    fn scope(a: &App) -> Scope {
        match a.pages.last() {
            Some(Page::Table(v)) => v.scope.clone(),
            _ => panic!("not a table"),
        }
    }

    #[tokio::test]
    async fn cursor_follows_the_object() {
        let mut a = app(Kind::Pods, vec![pod("n", "b"), pod("n", "c"), Op::Synced]);
        press(&mut a, "j");
        assert_eq!(current(&a), "c");
        let id = a.watches.values().next().unwrap().id;
        a.on_update(id, Update::Ops(vec![pod("n", "a")]));
        a.prepare();
        assert_eq!(current(&a), "c");
    }

    #[tokio::test]
    async fn filter_then_escape() {
        let mut a = app(Kind::Pods, vec![pod("n", "api"), pod("n", "web"), Op::Synced]);
        press(&mut a, "/web\n");
        assert_eq!(current(&a), "web");
        assert!(screen(&mut a, 100, 8).contains("[1/2]"));
        press(&mut a, "\x1b");
        assert!(screen(&mut a, 100, 8).contains("[2]"));
    }

    #[tokio::test]
    async fn service_opens_its_pods_and_back() {
        let svc = Op::Put(Row {
            ns: "shop".into(),
            name: "web".into(),
            created: 0,
            cells: vec![Cell::Text("".into()); 5].into(),
            health: Health::Normal,
            target: Some("app=web".into()),
            labels: None,
        });
        let mut a = app(Kind::Services, vec![svc, Op::Synced]);
        press(&mut a, "\n");
        let s = scope(&a);
        assert_eq!((s.kind, s.ns.as_deref(), s.labels.as_deref()), (Kind::Pods, Some("shop"), Some("app=web")));
        assert!(screen(&mut a, 100, 8).contains("pods(shop) ← service/web"));
        press(&mut a, "\x1b");
        assert_eq!(scope(&a).kind, Kind::Services);
    }

    #[tokio::test]
    async fn draws_at_any_size() {
        let mut a = app(Kind::Pods, (0..500).map(|i| pod("shop", &format!("pod-{i:03}"))).collect());
        let s = screen(&mut a, 100, 10);
        assert!(s.contains("NAMESPACE") && s.contains("pod-000") && s.contains("60s"), "{s}");
        press(&mut a, "G");
        assert!(screen(&mut a, 100, 10).contains("pod-499"));
        press(&mut a, "?");
        for (w, h) in [(1, 1), (5, 3), (20, 5), (300, 80)] {
            screen(&mut a, w, h);
        }
    }

    #[tokio::test]
    async fn every_kind_draws() {
        for kind in Kind::ALL {
            let n = kind.info().columns.len();
            let row = Op::Put(Row {
                ns: "n".into(),
                name: "x".into(),
                created: 0,
                cells: vec![Cell::Num(1); n].into(),
                health: Health::Normal,
                target: None,
                labels: None,
            });
            let mut a = app(kind, vec![row, Op::Synced]);
            assert!(screen(&mut a, 160, 6).contains('x'));
        }
    }

    fn ctrl(a: &mut App, c: char) {
        a.on_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL));
    }

    fn named(name: &str, cells: usize) -> Vec<Op> {
        let cells = vec![Cell::Ratio(1, 3); cells].into();
        let (ns, name) = ("".into(), name.into());
        vec![
            Op::Put(Row { ns, name, created: 0, cells, health: Health::Normal, target: None, labels: None }),
            Op::Synced,
        ]
    }

    #[tokio::test]
    async fn read_only_blocks_every_change() {
        let mut a = app(Kind::Pods, vec![pod("n", "a"), Op::Synced]);
        a.read_only = true;
        for key in ["e", "s", "r"] {
            press(&mut a, key);
            assert!(matches!(a.mode, Mode::Normal) && a.suspend.is_none(), "{key}");
        }
        ctrl(&mut a, 'd');
        assert!(matches!(a.mode, Mode::Normal));
        show(&mut a, Scope::new(Kind::Deployments, None), named("web", 4));
        for key in ["e", "s", "r"] {
            press(&mut a, key);
            assert!(matches!(a.mode, Mode::Normal), "{key}");
        }
    }

    #[tokio::test]
    async fn delete_needs_an_explicit_yes() {
        let mut a = app(Kind::Pods, vec![pod("n", "a"), pod("n", "b"), Op::Synced]);
        ctrl(&mut a, 'd');
        // Neither Enter nor other keys may confirm, and the target can't move.
        press(&mut a, "\njG");
        assert!(matches!(&a.mode, Mode::Confirm { subject, .. } if subject.name == "a"));
        press(&mut a, "n");
        assert!(matches!(a.mode, Mode::Normal));
    }

    #[tokio::test]
    async fn deleting_a_namespace_needs_its_name() {
        let mut a = app(Kind::Namespaces, named("shop", 1));
        ctrl(&mut a, 'd');
        press(&mut a, "y\n");
        assert!(matches!(&a.mode, Mode::Confirm { typed: Some(t), .. } if t == "y"));
        a.on_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
        press(&mut a, "shop\n");
        assert!(matches!(a.mode, Mode::Normal));
    }

    #[tokio::test]
    async fn pod_to_containers_to_logs_and_back() {
        let mut a = app(Kind::Pods, vec![pod("shop", "web"), Op::Synced]);
        press(&mut a, "\n");
        let s = scope(&a);
        assert_eq!((s.kind, s.fields.as_deref()), (Kind::Containers, Some("metadata.name=web")));
        let mut row = named("main", 8);
        if let Op::Put(r) = &mut row[0] {
            r.ns = "shop".into();
        }
        a.watches.get_mut(&s).unwrap().table.apply(row);
        a.prepare();
        // Describe and delete act on the pod, not on something called "main".
        assert_eq!(a.subject().unwrap().to_string(), "Pod shop/web");
        press(&mut a, "\n");
        let Some(Page::Logs(l)) = a.pages.last() else { panic!("no logs") };
        assert_eq!((l.title.as_str(), l.target.container.as_deref()), ("web/main", Some("main")));
        press(&mut a, "\x1b\x1b");
        assert_eq!(scope(&a).kind, Kind::Pods);
    }

    fn put(ns: &str, name: &str, cells: Vec<Cell>, health: Health, target: Option<&str>) -> Op {
        let (ns, name, target) = (ns.into(), name.into(), target.map(Into::into));
        Op::Put(Row { ns, name, created: 0, cells: cells.into(), health, target, labels: None })
    }

    fn node(name: &str, health: Health) -> Op {
        let mut cells = vec![Cell::Text("Ready".into()); Kind::Nodes.info().columns.len()];
        let mut set = |c, v| cells[Kind::Nodes.column(c).unwrap()] = v;
        set("CPU", Cell::CpuUsed(None));
        set("%CPU", Cell::CpuShare(None, 1000));
        set("MEM", Cell::MemUsed(None));
        set("%MEM", Cell::MemShare(None, 1024));
        set("CPU/A", Cell::Cpu(1000));
        set("MEM/A", Cell::Mem(1024));
        put("", name, cells, health, None)
    }

    fn worker(name: &str, node: &str, owner: &str, labels: &str, health: Health) -> Op {
        let mut op = put("shop", name, pod_cells(node, owner).into(), health, None);
        if let Op::Put(r) = &mut op {
            r.labels = Some(labels.into());
        }
        op
    }

    fn fill(a: &mut App, scope: Scope, mut ops: Vec<Op>) {
        ops.push(Op::Synced);
        let mut table = Table::default();
        table.apply(ops);
        let id = a.id();
        let w = Watch { id, table, error: None, no_usage: None, tasks: vec![], last_used: Instant::now() };
        a.watches.insert(scope, w);
    }

    #[tokio::test]
    async fn cluster_map_adds_up_and_opens_nodes() {
        let mut a = app(Kind::Pods, vec![]);
        let [nodes, pods] = ClusterMap::scopes();
        fill(&mut a, nodes.clone(), vec![node("n1", Health::Good), node("n2", Health::Good), node("n3", Health::Bad)]);
        let pod = |name, node, health| worker(name, node, "", "", health);
        let list = vec![
            pod("a", "n1", Health::Good),
            pod("b", "n2", Health::Good),
            pod("c", "n2", Health::Bad),
            pod("done", "n1", Health::Done),
            pod("new", "", Health::Warn),
        ];
        fill(&mut a, pods, list);
        press(&mut a, ":map\n");
        let s = screen(&mut a, 120, 20);
        assert!(s.contains("% of CPU requested") && s.contains("3 nodes  ✕ 1 not ready"), "{s}");
        assert!(s.contains("CPU 50% requested") && s.contains("1 without a node"), "{s}");
        assert!(s.contains("requested 500m (50%)  of 1000m"), "{s}");
        // Usage replaces requests as soon as it is known.
        let id = a.watches[&nodes].id;
        let used = [(("".into(), "n1".into()), crate::store::Used { cpu: 950, mem: 100 })].into();
        a.on_update(id, Update::Usage(Ok(used)));
        std::thread::sleep(Duration::from_millis(260));
        a.prepare();
        let s = screen(&mut a, 120, 20);
        assert!(s.contains("% of CPU used") && s.contains(" 95") && s.contains("  ?"), "{s}");
        press(&mut a, "pw");
        let order = |a: &App| match a.pages.last() {
            Some(Page::Cluster(m)) => m.tiles.iter().map(|t| t.row.name.to_string()).collect::<Vec<_>>(),
            _ => panic!("not a map"),
        };
        assert_eq!(order(&a), ["n3", "n2", "n1"]);
        press(&mut a, "/n2\n\n");
        assert_eq!(scope(&a).fields.as_deref(), Some("spec.nodeName=n2"));
        press(&mut a, "\x1b\x1b");
        assert_eq!(order(&a).len(), 3, "escape goes back, then clears the filter");
    }

    #[tokio::test]
    async fn service_map_follows_traffic() {
        let mut a = app(Kind::Pods, vec![]);
        a.ns = Some("shop".into());
        let [services, ingresses, pods] = ServiceMap::new(a.ns.clone()).scopes();
        let svc = |name, selector| put("shop", name, vec![Cell::Text("".into()); 5], Health::Normal, selector);
        let list = vec![svc("web", Some("app=web")), svc("idle", Some("app=idle")), svc("api", None)];
        fill(&mut a, services, list);
        let routes = "web\tshop.io/\ngone\tshop.io/old";
        fill(&mut a, ingresses, vec![put("shop", "ing", vec![Cell::Text("".into()); 3], Health::Normal, Some(routes))]);
        let list = vec![
            worker("w1", "n1", "Deployment/web", "app=web,v=1", Health::Good),
            worker("w2", "n1", "Deployment/web", "app=web,v=1", Health::Bad),
            worker("w3", "n1", "Deployment/canary", "app=web,v=2", Health::Good),
            worker("x", "n1", "Deployment/other", "app=website", Health::Good),
        ];
        fill(&mut a, pods, list);
        press(&mut a, ":svcmap\n");
        let s = screen(&mut a, 130, 14);
        for want in ["shop.io/old → ✕ gone  → ✕ this service doesn't exist", "idle", "✕ no pods match", "no selector"]
        {
            assert!(s.contains(want), "{want}\n{s}");
        }
        assert!(s.contains("Deployment/canary → ✓ ■ 1/1") && s.contains("Deployment/web    → ! ■□ 1/2"), "{s}");
        assert!(!s.contains("other") && s.contains("✕ 2 without ready pods"), "{s}");
        // api, gone, idle, web: down to web, then across and back.
        press(&mut a, "jjj");
        assert_eq!(a.subject().unwrap().to_string(), "Service shop/web");
        a.on_key(KeyCode::Left.into());
        assert_eq!(a.subject().unwrap().to_string(), "Ingress shop/ing");
        a.on_key(KeyCode::Right.into());
        a.on_key(KeyCode::Right.into());
        assert_eq!(a.subject().unwrap().to_string(), "Deployment shop/canary");
        press(&mut a, "\n");
        assert_eq!((scope(&a).kind, scope(&a).fields.as_deref()), (Kind::Deployments, Some("metadata.name=canary")));
        press(&mut a, "\x1b/idle\n\n");
        assert_eq!(scope(&a).labels.as_deref(), Some("app=idle"));
    }

    #[tokio::test]
    async fn maps_draw_at_any_size() {
        let mut a = app(Kind::Pods, vec![]);
        for command in [":map\n", ":usage\n", ":svcmap\n"] {
            press(&mut a, command);
            for (w, h) in [(1, 1), (5, 3), (20, 5), (90, 12), (300, 80)] {
                screen(&mut a, w, h);
            }
            let [nodes, pods] = ClusterMap::scopes();
            fill(&mut a, nodes, (0..700).map(|i| node(&format!("node-{i:03}"), Health::Good)).collect());
            let pod = |i| worker(&format!("p{i}"), "node-001", "Deployment/web", "app=web", Health::Good);
            fill(&mut a, pods, (0..50).map(pod).collect());
            let svc =
                |i| put("shop", &format!("s{i}"), vec![Cell::Text("".into()); 5], Health::Normal, Some("app=web"));
            fill(&mut a, Scope::new(Kind::Services, None), (0..99).map(svc).collect());
            a.prepare();
            for (w, h) in [(300, 80), (90, 12), (20, 5), (5, 3), (1, 1)] {
                screen(&mut a, w, h);
                press(&mut a, "Gkjg");
            }
        }
    }

    #[tokio::test]
    async fn usage_lists_nodes_fullest_first() {
        let mut a = app(Kind::Pods, vec![]);
        let [nodes, pods] = ClusterMap::scopes();
        let spot = |op| match op {
            Op::Put(mut r) => {
                for (c, v) in [("TYPE", "m5.large"), ("CAPACITY", "spot"), ("ZONE", "eu-west-1a")] {
                    r.cells[Kind::Nodes.column(c).unwrap()] = Cell::Text(v.into());
                }
                r.cells[Kind::Nodes.column("PODS/A").unwrap()] = Cell::Num(110);
                Op::Put(r)
            }
            op => op,
        };
        fill(&mut a, nodes, vec![spot(node("n1", Health::Good)), spot(node("n2", Health::Good))]);
        fill(&mut a, pods, vec![worker("a", "n2", "", "", Health::Good), worker("b", "n2", "", "", Health::Good)]);
        press(&mut a, ":usage\n");
        let s = screen(&mut a, 140, 20);
        for want in ["2 × spot", "2 × m5.large", "requested 1000m (50%)", "2/110", "eu-west-1a", "100%"] {
            assert!(s.contains(want), "{want}\n{s}");
        }
        assert_eq!(current(&a), "n1");
        press(&mut a, "cg");
        assert_eq!(current(&a), "n2");
        assert!(screen(&mut a, 140, 20).contains("sorted by % of CPU requested"));
        press(&mut a, "/spot\n:map\n");
        assert!(screen(&mut a, 140, 20).contains("cluster map"), "the map is a page of its own");
        press(&mut a, "\x1b");
        for (w, h) in [(300, 80), (90, 12), (20, 5), (5, 3), (1, 1)] {
            screen(&mut a, w, h);
        }
    }

    #[tokio::test]
    async fn port_forward_asks_starts_and_stops() {
        let mut a = app(Kind::Services, vec![]);
        let offer = || {
            let json = serde_json::json!({"spec": {"selector": {"app": "web"},
                "ports": [{"port": 80, "name": "http"}, {"port": 9090, "name": "metrics"}]}});
            let subject = Subject { kind: Kind::Services, ns: "shop".into(), name: "web".into() };
            forward::read_offer(subject, &json, None).unwrap()
        };
        let link = a.link_id;
        a.on_msg(Msg::Offered(link, Ok(offer())));
        assert!(screen(&mut a, 100, 24).contains("› 80 http"));
        a.on_key(KeyCode::Tab.into());
        assert!(matches!(&a.mode, Mode::Forward(_, 1, t) if t.ends_with(":9090")));
        // A bad port keeps the question open; letters are ignored.
        ctrl(&mut a, 'u');
        press(&mut a, "x:81\n");
        assert!(matches!(&a.mode, Mode::Forward(_, _, t) if t == ":81") && a.forwards.is_empty());
        ctrl(&mut a, 'u');
        press(&mut a, ":80\n");
        assert!(matches!(a.mode, Mode::Normal) && a.forwards.len() == 1);
        press(&mut a, "f");
        let s = screen(&mut a, 120, 10);
        assert!(s.contains("1 port-forward") && s.contains(&format!("localhost:{}", a.forwards[0].local)), "{s}");
        ctrl(&mut a, 'd');
        a.prepare();
        assert!(a.forwards.is_empty() && screen(&mut a, 120, 10).contains("Nothing here"));
        // Not in read-only mode: whoever connects could change things.
        a.read_only = true;
        a.on_msg(Msg::Offered(link, Ok(offer())));
        press(&mut a, "\n");
        assert!(a.forwards.is_empty());
    }

    #[tokio::test]
    async fn footer_shows_only_what_works() {
        let mut a = app(Kind::Pods, vec![pod("n", "web"), Op::Synced]);
        let s = screen(&mut a, 170, 20);
        for want in
            ["pod ", " enter  containers", " s  shell", " shift+f  forward port", " ctrl+d  delete", " ?  all keys"]
        {
            assert!(s.contains(want), "{want}\n{s}");
        }
        assert!(!s.contains(" esc "), "there is nowhere to go back to\n{s}");
        press(&mut a, "/web\n");
        assert!(screen(&mut a, 170, 20).contains(" esc  clear filter"));
        a.read_only = true;
        let s = screen(&mut a, 170, 20);
        for gone in [" e  edit", " shell", " delete", " forward port"] {
            assert!(!s.contains(gone), "{gone}\n{s}");
        }
        // Messages leave the keys in place, and a short terminal gets one row.
        a.flash("hello");
        let s = screen(&mut a, 100, 20);
        assert!(s.contains(" enter  containers") && s.contains("hello"), "{s}");
        a.flash = None;
        assert!(!screen(&mut a, 100, 12).contains("all keys"));
        press(&mut a, "/");
        assert!(screen(&mut a, 100, 20).contains("by label"));
        press(&mut a, "\n:map\n/");
        let s = screen(&mut a, 100, 20);
        assert!(s.contains("leave out") && !s.contains("by label"), "{s}");
    }

    fn mouse(a: &mut App, kind: MouseEventKind, column: u16, row: u16) {
        a.on_mouse(MouseEvent { kind, column, row, modifiers: KeyModifiers::NONE });
        screen(a, 100, 20);
    }

    const DOWN: MouseEventKind = MouseEventKind::Down(MouseButton::Left);
    const DRAG: MouseEventKind = MouseEventKind::Drag(MouseButton::Left);
    const UP: MouseEventKind = MouseEventKind::Up(MouseButton::Left);

    #[tokio::test]
    async fn mouse_selects_text_and_rows() {
        let mut a = app(Kind::Pods, vec![pod("n", "web-1"), pod("n", "web-2"), pod("n", "web-3"), Op::Synced]);
        screen(&mut a, 100, 20);
        mouse(&mut a, DOWN, 5, 5);
        mouse(&mut a, UP, 5, 5);
        assert_eq!(current(&a), "web-3");
        mouse(&mut a, MouseEventKind::ScrollUp, 5, 5);
        assert_eq!(current(&a), "web-1");
        // What was on screen stays, whatever happens meanwhile.
        mouse(&mut a, DOWN, 1, 3);
        a.watches.values_mut().next().unwrap().table.apply(vec![pod("a", "new"), Op::Synced]);
        a.prepare();
        mouse(&mut a, DRAG, 99, 4);
        let text = a.selection.as_ref().unwrap().text();
        assert!(text.contains("web-1") && text.contains("web-2") && !text.contains("new"), "{text}");
        assert!(!text.contains('│'), "{text}");
        mouse(&mut a, UP, 99, 4);
        assert!(a.selection.is_none());
    }

    #[tokio::test]
    async fn shells_take_every_key_until_left() {
        let mut a = app(Kind::Pods, vec![pod("n", "web"), Op::Synced]);
        press(&mut a, "s");
        assert!(a.in_shell());
        assert!(screen(&mut a, 100, 20).contains("shell web"));
        press(&mut a, ":q\n\x1bq");
        ctrl(&mut a, 'c');
        ctrl(&mut a, 'd');
        assert!(a.in_shell() && !a.quit && matches!(a.mode, Mode::Normal));
        ctrl(&mut a, 'q');
        assert!(!a.in_shell() && !a.quit);
        assert_eq!(scope(&a).kind, Kind::Pods);
        a.prepare();
        // One that ends by itself goes away, and says why if something is wrong.
        press(&mut a, "s");
        let Some(Page::Shell(s)) = a.pages.last() else { panic!() };
        a.on_shell(s.id, ShellEvent::Ended(Err("no shell".into())));
        assert!(!a.in_shell() && a.flash.as_ref().unwrap().0 == "no shell");
    }

    #[tokio::test]
    async fn node_shells_ask_first() {
        let mut a = app(Kind::Nodes, vec![node("n1", Health::Good), Op::Synced]);
        press(&mut a, "s");
        assert!(matches!(&a.mode, Mode::NodeShell(n) if n == "n1"));
        assert!(screen(&mut a, 100, 20).contains("privileged pod"));
        press(&mut a, "n");
        assert!(!a.in_shell());
        a.read_only = true;
        press(&mut a, "s");
        assert!(matches!(a.mode, Mode::Normal) && !a.in_shell());
        a.read_only = false;
        press(&mut a, "sy");
        assert!(a.in_shell());
    }

    #[tokio::test]
    async fn keys_can_be_changed_and_reset() {
        let dir = std::env::temp_dir().join(format!("kroak-test-{}", std::process::id()));
        let mut a = app(Kind::Pods, vec![pod("n", "web"), Op::Synced]);
        a.config_path = Some(dir.join("kroak/config.yaml"));
        a.load_config();
        assert!(a.flash.is_none() && !dir.exists(), "nothing is written until a key changes");
        press(&mut a, ":keys\n/describe\n\n");
        assert!(matches!(a.mode, Mode::Rebind(_)));
        press(&mut a, "l");
        assert!(matches!(a.mode, Mode::Rebind(_)), "l is taken");
        assert!(a.flash.as_ref().unwrap().0.contains("already used by logs"));
        press(&mut a, "i");
        assert!(screen(&mut a, 100, 20).contains("describe is now i"));
        press(&mut a, ":pods\n");
        assert!(screen(&mut a, 160, 20).contains(" i  describe"));
        press(&mut a, "d");
        assert_eq!(a.pages.len(), 3, "the old key does nothing");
        press(&mut a, "i");
        assert!(matches!(a.pages.last(), Some(Page::Doc(d)) if d.describe));
        press(&mut a, ":keys\n/describe\n");
        ctrl(&mut a, 'd');
        assert_eq!(a.config, Config::default());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
