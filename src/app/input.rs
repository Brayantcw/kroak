use super::*;

impl App {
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
            Mode::Confirm { subject, uid, action, typed } => match (key.code, typed) {
                (KeyCode::Esc, _) | (KeyCode::Char('n'), None) => self.flash("cancelled"),
                (KeyCode::Char('y'), None) => self.act(subject, uid, action),
                (KeyCode::Enter, Some(t)) if t == subject.name => self.act(subject, uid, action),
                (code, Some(mut t)) => {
                    edit(&mut t, code, ctrl);
                    self.mode = Mode::Confirm { subject, uid, action, typed: Some(t) };
                }
                (_, None) => self.mode = Mode::Confirm { subject, uid, action, typed: None },
            },
            Mode::Scale(subject, uid, mut text) => match (key.code, text.parse()) {
                (KeyCode::Esc, _) => self.flash("cancelled"),
                (KeyCode::Enter, Ok(n)) => self.act(subject, uid, Action::Scale(n)),
                (code, _) => {
                    if ctrl || !matches!(code, KeyCode::Char(c) if !c.is_ascii_digit()) {
                        edit(&mut text, code, ctrl);
                    }
                    self.mode = Mode::Scale(subject, uid, text);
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

    pub(super) fn set_search(&mut self, text: &str) {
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
}

/// Returns false when the prompt should close.
pub(super) fn edit(text: &mut String, code: KeyCode, ctrl: bool) -> bool {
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
