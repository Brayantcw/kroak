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
        uid: Some("original".into()),
        terminal: false,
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
        uid: Some("original".into()),
        terminal: false,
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
            uid: Some("original".into()),
            terminal: false,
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
        Op::Put(Row {
            uid: Some("original".into()),
            terminal: false,
            ns,
            name,
            created: 0,
            cells,
            health: Health::Normal,
            target: None,
            labels: None,
        }),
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
async fn scale_can_replace_the_prefilled_count() {
    let mut a = app(Kind::Deployments, named("web", 4));
    press(&mut a, "s");
    assert!(matches!(&a.mode, Mode::Scale(_, _, n) if n == "3"));
    ctrl(&mut a, 'u');
    press(&mut a, "x2");
    assert!(matches!(&a.mode, Mode::Scale(_, _, n) if n == "2"));
}

#[tokio::test]
async fn confirmation_keeps_the_original_uid_after_a_replacement() {
    let mut a = app(Kind::Pods, vec![pod("shop", "web"), Op::Synced]);
    ctrl(&mut a, 'd');
    let Op::Put(mut replacement) = pod("shop", "web") else { unreachable!() };
    replacement.uid = Some("replacement".into());
    a.watches.values_mut().next().unwrap().table.apply(vec![Op::Put(replacement), Op::Synced]);
    a.prepare();
    assert_eq!(a.current_row().unwrap().1.uid.as_deref(), Some("replacement"));
    assert!(matches!(&a.mode, Mode::Confirm { uid, .. } if uid == "original"));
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
    Op::Put(Row {
        uid: Some("original".into()),
        terminal: false,
        ns,
        name,
        created: 0,
        cells: cells.into(),
        health,
        target,
        labels: None,
    })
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
        r.terminal = health == Health::Done;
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
    let mut failed = pod("failed", "n1", Health::Bad);
    if let Op::Put(row) = &mut failed {
        row.terminal = true;
    }
    let list = vec![
        failed,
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
        let svc = |i| put("shop", &format!("s{i}"), vec![Cell::Text("".into()); 5], Health::Normal, Some("app=web"));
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
    for want in ["pod ", " enter  containers", " s  shell", " shift+f  forward port", " ctrl+d  delete", " ?  all keys"]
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
