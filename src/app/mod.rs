//! Application state and input. Nothing here waits on the network: tasks do,
//! and report back through channels.

mod actions;
mod input;
mod navigation;
mod sessions;
mod watches;

use crate::{
    config::{self, Config},
    k8s::{
        actions::{Action, Edit, Subject, begin_edit, lookup_uid, perform},
        client::{self, Connection},
        describe,
        discover::discover,
        error::{ResourceError, ResourceResult},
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
    Doc(u64, ResourceResult<DocContent>),
    Acted(ResourceResult<String>),
    ForwardError(String),
    Resolved(u64, Subject, Action, ResourceResult<String>),
    Offered(u64, ResourceResult<Offer>),
    EditReady(u64, ResourceResult<Edit>),
    /// The server's dry run of an edit.
    Checked(u64, ResourceResult<String>),
    Saved(u64, ResourceResult<String>),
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
    Failed(ResourceError),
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
        uid: String,
        action: Action,
        typed: Option<String>,
    },
    Scale(Subject, String, String),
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

    fn context_rows(&self) -> Vec<Op> {
        let rows = self.kubeconfig.contexts.iter().map(|c| {
            let ctx = c.context.as_ref();
            let text = |s: Option<&str>| Cell::Text(s.unwrap_or("").into());
            Op::Put(Row {
                uid: None,
                terminal: false,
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
                uid: None,
                terminal: false,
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
                uid: None,
                terminal: false,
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
                    Err(e) => d.error = Some(e.to_string()),
                }
                d.render();
            }
            Msg::Acted(result) => self.report(result.map_err(|e| e.to_string())),
            Msg::ForwardError(message) => self.report(Err(message)),
            Msg::Resolved(link, subject, action, result) => {
                if self.link_id == link
                    && matches!(self.mode, Mode::Normal)
                    && self.subject().as_ref() == Some(&subject)
                    && matches!(self.current_row(), Some((Kind::Relations, _)))
                {
                    match result {
                        Ok(uid) => self.confirm(subject, uid, action),
                        Err(e) => self.report(Err(e.to_string())),
                    }
                }
            }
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
                Err(e) => self.report(Err(e.to_string())),
            },
            Msg::Offered(..) => {}
            Msg::EditReady(id, result) if id == self.link_id => match result {
                Ok(edit) => self.suspend = Some(Suspend::Edit(edit)),
                Err(e) => self.report(Err(e.to_string())),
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
                    (result, _) => self.report(result.map_err(|e| e.to_string())),
                }
            }
        }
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
}

fn suggestion(port: &forward::Port) -> String {
    format!("{}:{}", forward::suggest(port.number), port.number)
}

fn namespace_arg(ns: &str) -> Option<String> {
    (!matches!(ns, "all" | "*" | "-")).then(|| ns.into())
}

#[cfg(test)]
mod tests;
