use super::*;

impl App {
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

    pub(super) fn push(&mut self, page: Page) {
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

    pub(super) fn run_command(&mut self, text: &str) {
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
    pub(super) fn use_namespace(&mut self, ns: &str) {
        self.ns = namespace_arg(ns);
        let kind = match self.pages.last() {
            Some(Page::Services(_)) => return self.open_map(Map::Services),
            Some(Page::Table(v)) if v.scope.kind.info().namespaced && v.scope.kind != Kind::Containers => v.scope.kind,
            _ => Kind::Pods,
        };
        self.open(Scope::new(kind, self.ns.clone()), None);
    }

    pub(super) fn back(&mut self) {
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

    pub(super) fn row_link(&self, row: &Row) -> Option<(Kind, relations::Link)> {
        let link: relations::Link = serde_json::from_str(row.target.as_deref()?).ok()?;
        Some((self.resolve(&link.group, &link.kind)?, link))
    }

    /// The single object that keys like `y` and `d` act on.
    pub(super) fn subject(&self) -> Option<Subject> {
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
    pub(super) fn container_pod(&self) -> Option<&str> {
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
    pub(super) fn drill(&mut self) {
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

    pub(super) fn open_relations(&mut self) {
        let Some(s) = self.subject() else { return self.flash("select a single object first") };
        let from = Some(format!("{}/{}", s.kind.info().api_kind.to_lowercase(), s.name));
        let ns = Some(s.ns).filter(|n| !n.is_empty());
        let scope = Scope { ns, fields: Some(s.name), source: Some(s.kind), ..Scope::new(Kind::Relations, None) };
        self.open(scope, from);
    }

    pub(super) fn open_doc(&mut self, describe: bool) {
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
    pub(super) fn load_doc(&mut self) {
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
}
