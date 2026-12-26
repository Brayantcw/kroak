use super::*;

impl App {
    /// A log view keeps its streams open, so don't leave one behind.
    pub(super) fn close_logs(&mut self) {
        if matches!(self.pages.last(), Some(Page::Logs(_))) {
            self.pages.pop();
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

    pub(super) fn leave_shell(&mut self) {
        if self.in_shell() {
            self.pages.pop();
            self.selection = None;
            self.ensure_watch();
        }
    }

    pub(super) fn open_shell(&mut self, title: String, place: Place) {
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

    pub(super) fn open_logs(&mut self, previous: bool) {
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

    pub(super) fn start_logs(&mut self, title: String, target: Target) {
        let Some(client) = self.reader() else { return };
        let id = self.id();
        let out = logs::Output { id, tx: self.out.logs.clone() };
        let task = tokio::spawn(logs::run(client, target.clone(), out));
        self.push(Page::Logs(LogView::new(id, title, target, task)));
    }

    /// Looks up the ports of the current object, then asks which to forward.
    pub(super) fn ask_forward(&mut self) {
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

    pub(super) fn forward(&mut self, offer: Offer, at: usize, text: String) {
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

    pub(super) fn stop_forward(&mut self) {
        let Some((_, row)) = self.current_row() else { return };
        self.forwards.retain(|f| *format!("{:08}", f.id) != *row.ns);
        self.refresh_forwards();
        self.flash(format!("stopped the forward to {}", row.name));
    }
}
