use super::*;

impl App {
    /// Makes sure the visible page has its watches running.
    pub(super) fn ensure_watch(&mut self) {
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
    pub(super) fn restart_watches(&mut self) {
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

    /// Lists everything on the page again, or connects again.
    pub(super) fn reload(&mut self) {
        if matches!(self.link, Link::Down(_)) && !self.context.is_empty() {
            return self.connect();
        }
        for scope in self.pages.last().map(Page::scopes).unwrap_or_default() {
            self.watches.remove(&scope);
        }
        self.ensure_watch();
        self.flash("reloading");
    }
}

/// The tasks that keep one list current.
pub(super) fn start(client: &Client, scope: &Scope, id: u64, tx: &Sender<(u64, Update)>) -> Vec<JoinHandle<()>> {
    let watcher = || Watcher { client: client.clone(), scope: scope.clone(), id, tx: tx.clone() };
    let mut tasks = vec![tokio::spawn(scope.kind.watch(watcher()))];
    if usage::has_usage(scope.kind) {
        tasks.push(tokio::spawn(usage::poll(watcher())));
    }
    tasks
}
