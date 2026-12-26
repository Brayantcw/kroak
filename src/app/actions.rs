use super::*;

impl App {
    /// The client, if changing the cluster is allowed right now.
    pub(super) fn writer(&mut self) -> Option<Client> {
        if self.read_only {
            self.flash("read-only mode: changes are disabled");
            return None;
        }
        self.reader()
    }

    pub(super) fn reader(&mut self) -> Option<Client> {
        if let Link::Up(client, _) = &self.link {
            return Some(client.clone());
        }
        self.flash("not connected");
        None
    }

    pub(super) fn start_edit(&mut self) {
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

    pub(super) fn act(&mut self, subject: Subject, uid: String, action: Action) {
        let Some(client) = self.writer() else { return };
        self.spawn(async move { Msg::Acted(perform(client, subject, uid, action).await) });
    }

    pub(super) fn ask_delete(&mut self) {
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
        self.ask(subject, Action::Delete);
    }

    fn ask(&mut self, subject: Subject, action: Action) {
        let Some(client) = self.writer() else { return };
        let Some((kind, row)) = self.current_row() else { return };
        if kind == Kind::Relations {
            let link = self.link_id;
            self.spawn(async move {
                let result = lookup_uid(client, &subject).await;
                Msg::Resolved(link, subject, action, result)
            });
        } else if let Some(uid) = row.uid.as_deref().filter(|uid| !uid.is_empty()) {
            self.confirm(subject, uid.into(), action);
        } else {
            self.flash("missing resource UID; reload the list");
        }
    }

    pub(super) fn confirm(&mut self, subject: Subject, uid: String, action: Action) {
        let cascades = action == Action::Delete
            && (matches!(subject.kind, Kind::Namespaces) || subject.kind.info().plural == "customresourcedefinitions");
        self.mode = Mode::Confirm { subject, uid, action, typed: cascades.then(String::new) };
    }

    pub(super) fn ask_restart(&mut self) {
        let Some(subject) = self.subject() else { return };
        if !matches!(subject.kind, Kind::Deployments | Kind::StatefulSets | Kind::DaemonSets) {
            return self.flash("only deployments, statefulsets and daemonsets can be restarted");
        }
        self.ask(subject, Action::Restart);
    }

    pub(super) fn scale_or_shell(&mut self) {
        let Some((kind, row)) = self.current_row() else { return };
        match kind {
            Kind::Deployments | Kind::StatefulSets | Kind::ReplicaSets => {
                let (Some(subject), Some(_)) = (self.subject(), self.writer()) else { return };
                let now = if let Cell::Ratio(_, want) = row.cells[0] { want.to_string() } else { String::new() };
                let Some(uid) = row.uid.as_deref().filter(|uid| !uid.is_empty()) else {
                    return self.flash("missing resource UID; reload the list");
                };
                self.mode = Mode::Scale(subject, uid.into(), now);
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
