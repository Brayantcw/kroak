mod agent;
mod app;
mod config;
mod domain;
mod k8s;
mod keys;
mod logview;
mod maps;
mod mouse;
mod shellview;
mod store;
mod ui;
mod yaml;

use anyhow::{Context, Result, bail};
use app::{App, Msg, Senders, Suspend};
use clap::Parser;
use crossterm::{
    event::{DisableBracketedPaste, EnableBracketedPaste, Event, EventStream, KeyEventKind},
    execute,
};
use futures::StreamExt;
use k8s::{
    kinds::Kind,
    logs::LogEvent,
    shell::ShellEvent,
    watch::{Scope, Update, Watcher},
};
use kube::config::Kubeconfig;
use maps::Map;
use mouse::Capture;
use std::{path::PathBuf, sync::Once, time::Duration};
use tokio::{
    signal::unix::{SignalKind, signal},
    sync::mpsc,
    time::{Instant, MissedTickBehavior, interval, sleep_until},
};

const FRAME: Duration = Duration::from_millis(33);
/// In a shell, what you type comes back from the cluster and should show at once.
const SHELL_FRAME: Duration = Duration::from_millis(8);

/// A fast Kubernetes terminal UI built for big clusters.
#[derive(Parser)]
#[command(disable_version_flag = true, args_conflicts_with_subcommands = false, subcommand_precedence_over_arg = true)]
struct Args {
    /// Print the version
    #[arg(short = 'V', long)]
    version: bool,
    /// Resource to open first, or a map: map, svcmap, usage
    #[arg(default_value = "pods")]
    resource: String,
    /// Kubeconfig context (default: the current one)
    #[arg(long, global = true)]
    context: Option<String>,
    /// Kubeconfig file (default: $KUBECONFIG or ~/.kube/config)
    #[arg(long, global = true)]
    kubeconfig: Option<PathBuf>,
    #[arg(short, long, global = true)]
    namespace: Option<String>,
    #[arg(short = 'A', long, global = true, conflicts_with = "namespace")]
    all_namespaces: bool,
    /// Disable everything that changes the cluster
    #[arg(long, alias = "readonly")]
    read_only: bool,
    /// Time one full listing without the UI, then exit
    #[arg(long, hide = true)]
    probe: bool,
    #[command(subcommand)]
    command: Option<agent::Command>,
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    if args.version {
        ui::theme::print_version();
        return Ok(());
    }
    let map = Map::parse(&args.resource);
    let Some(kind) = Kind::parse(&args.resource).or(map.map(|_| Kind::Pods)) else {
        bail!("unknown resource '{}'", args.resource)
    };
    let kubeconfig = match &args.kubeconfig {
        Some(path) => Kubeconfig::read_from(path),
        None => Kubeconfig::read(),
    }
    .context("could not read the kubeconfig")?;

    if let Some(command) = args.command {
        let context = args.context.or(kubeconfig.current_context.clone()).context("no context selected")?;
        let c = k8s::client::connect(kubeconfig, context.clone()).await?;
        let ns = args.namespace.filter(|_| !args.all_namespaces);
        return agent::run(c.client, &context, ns, command).await.map_err(anyhow::Error::msg);
    }

    let (msg, msgs) = mpsc::channel(64);
    let (watch, watches) = mpsc::channel(64);
    let (logs, log_events) = mpsc::channel(64);
    let (shell, shell_events) = mpsc::channel(16);
    let context = args.context.clone();
    if args.probe {
        let context = context.or(kubeconfig.current_context.clone()).context("no context selected")?;
        let ns = args.namespace.filter(|_| !args.all_namespaces);
        return probe(kubeconfig, context, Scope::new(kind, ns)).await;
    }

    let mut app = App::new(kubeconfig, Senders { msg, watch, logs, shell });
    app.read_only = args.read_only;
    match context.or(app.default_context()) {
        Some(c) => {
            app.switch_context(&c);
            if app.context.is_empty() {
                bail!("no context named '{c}' in the kubeconfig");
            }
            if args.all_namespaces {
                app.ns = None;
            } else if args.namespace.is_some() {
                app.ns = args.namespace;
            }
            match map {
                Some(map) => app.open_map(map),
                None => app.open(Scope::new(kind, app.ns.clone()), None),
            }
        }
        None => app.open(Scope::new(Kind::Contexts, None), None),
    }

    app.config_path = config::path();
    app.load_config();

    let mut terminal = open_terminal(app.config.copy_on_select);
    let result = run(&mut terminal, &mut app, Inbox { msgs, watches, log_events, shell_events }).await;
    let shells = app.close_shells();
    // First, so edit drafts are removed even if the terminal is already gone.
    drop(app);
    let closed = close_terminal();
    // Shells on nodes delete their pod.
    let _ = tokio::time::timeout(Duration::from_secs(20), futures::future::join_all(shells)).await;
    if !closed {
        // The window is closed. Dropping the terminal would print an error to it and panic.
        std::process::exit(1);
    }
    result
}

fn open_terminal(mouse: bool) -> ratatui::DefaultTerminal {
    static HOOK: Once = Once::new();
    HOOK.call_once(|| {
        let next = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            // Or the terminal would go on printing codes for every click.
            let _ = execute!(std::io::stdout(), Capture(false));
            next(info);
        }));
    });
    let terminal = ratatui::init();
    let _ = execute!(std::io::stdout(), EnableBracketedPaste);
    if mouse {
        let _ = execute!(std::io::stdout(), Capture(true));
    }
    terminal
}

/// False if there is no terminal any more.
fn close_terminal() -> bool {
    let _ = execute!(std::io::stdout(), Capture(false), DisableBracketedPaste);
    // Not `restore`: it prints on failure, which panics once the window is closed.
    ratatui::try_restore().is_ok()
}

struct Inbox {
    msgs: mpsc::Receiver<Msg>,
    watches: mpsc::Receiver<(u64, Update)>,
    log_events: mpsc::Receiver<(u64, LogEvent)>,
    shell_events: mpsc::Receiver<(u64, ShellEvent)>,
}

impl Inbox {
    /// Hands the next message to the app.
    async fn deliver(&mut self, app: &mut App) {
        tokio::select! {
            Some(msg) = self.msgs.recv() => app.on_msg(msg),
            Some((id, update)) = self.watches.recv() => app.on_update(id, update),
            Some((id, event)) = self.log_events.recv() => app.on_log(id, event),
            Some((id, event)) = self.shell_events.recv() => app.on_shell(id, event),
        }
    }
}

async fn run(terminal: &mut ratatui::DefaultTerminal, app: &mut App, mut inbox: Inbox) -> Result<()> {
    let mut events = EventStream::new();
    let mut tick = interval(Duration::from_secs(1));
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    // When the next frame is due, if anything changed since the last one.
    let mut frame: Option<Instant> = Some(Instant::now());
    let mut last = Instant::now();
    // Closing the window must still end normally, so that edit drafts are removed.
    let mut hangup = signal(SignalKind::hangup())?;
    let mut terminate = signal(SignalKind::terminate())?;
    while !app.quit {
        if let Some(what) = app.suspend.take() {
            // Stop reading the keyboard, or we would steal the other program's input.
            drop(events);
            close_terminal();
            step_aside(app, &mut inbox, what).await;
            *terminal = open_terminal(app.config.copy_on_select);
            events = EventStream::new();
            frame = Some(Instant::now());
        }
        if let Some(text) = app.clipboard.take() {
            mouse::copy_by_terminal(&text);
        }
        let due = frame;
        tokio::select! {
            // Input first: a flood of cluster events must not delay a keypress.
            biased;
            event = events.next() => {
                match event {
                    Some(Ok(Event::Key(k))) if k.kind != KeyEventKind::Release => app.on_key(k),
                    Some(Ok(Event::Paste(text))) => app.on_paste(&text),
                    Some(Ok(Event::Mouse(m))) => {
                        app.on_mouse(m);
                        // Keep what was on screen when a selection begins.
                        if app.selection.as_ref().is_some_and(|s| s.screen.is_none()) {
                            draw(terminal, app)?;
                        }
                    }
                    Some(Ok(Event::Resize(..))) => app.selection = None,
                    Some(Ok(_)) => {}
                    Some(Err(e)) => return Err(e.into()),
                    None => return Ok(()),
                }
                // Leaves a moment for the shell's answer, to draw once and not twice.
                let wait = if app.in_shell() { SHELL_FRAME } else { Duration::ZERO };
                frame = Some(Instant::now() + wait);
            }
            _ = sleep_until(due.unwrap_or_else(Instant::now)), if due.is_some() => {
                app.prepare();
                draw(terminal, app)?;
                frame = None;
                last = Instant::now();
            }
            _ = tick.tick() => {
                app.on_tick();
                frame = frame.or(Some(last + FRAME));
            }
            _ = hangup.recv() => app.quit = true,
            _ = terminate.recv() => app.quit = true,
            _ = inbox.deliver(app) => {
                let due = last + if app.in_shell() { SHELL_FRAME } else { FRAME };
                frame = Some(frame.map_or(due, |f| f.min(due)));
            }
        }
    }
    Ok(())
}

fn draw(terminal: &mut ratatui::DefaultTerminal, app: &mut App) -> std::io::Result<()> {
    let now = jiff::Timestamp::now().as_second();
    terminal.draw(|f| ui::draw(f, app, now)).map(drop)
}

/// Runs an editor in our place, while still receiving cluster updates.
async fn step_aside(app: &mut App, inbox: &mut Inbox, what: Suspend) {
    let path = match &what {
        Suspend::Edit(edit) => &edit.path,
        Suspend::Config(path) => path,
    };
    let set = |v: &str| std::env::var(v).ok().filter(|v| !v.trim().is_empty());
    let name = set("KUBE_EDITOR").or(set("VISUAL")).or(set("EDITOR")).unwrap_or("vi".into());
    // Through a shell, since editors are often set with arguments ("code --wait").
    let mut command = tokio::process::Command::new("sh");
    command.arg("-c").arg(format!("{name} \"$1\"")).arg("sh").arg(path);
    let result = match command.spawn() {
        Err(e) => Err(format!("could not start {name}: {e}")),
        Ok(mut child) => loop {
            tokio::select! {
                status = child.wait() => break match status {
                    Ok(s) if s.success() => Ok(()),
                    Ok(s) => Err(format!("{name} ended with {s}")),
                    Err(e) => Err(e.to_string()),
                },
                // Ctrl-C belongs to the other program.
                _ = tokio::signal::ctrl_c() => {}
                _ = inbox.deliver(app) => {}
            }
        },
    };
    match (what, result) {
        (Suspend::Edit(edit), result) => app.edit_finished(edit, result),
        (Suspend::Config(_), Err(e)) => app.flash(e),
        (Suspend::Config(_), Ok(())) => app.load_config(),
    }
}

async fn probe(kubeconfig: Kubeconfig, context: String, scope: Scope) -> Result<()> {
    let start = Instant::now();
    let c = k8s::client::connect(kubeconfig, context).await?;
    println!("connected   {:>8.1?}", start.elapsed());
    let (tx, mut rx) = mpsc::channel(64);
    let start = Instant::now();
    let kind = scope.kind;
    tokio::spawn(kind.watch(Watcher { client: c.client, scope, id: 0, tx }));
    let mut table = store::Table::default();
    let mut first = true;
    while let Some((_, update)) = rx.recv().await {
        match update {
            Update::Ops(ops) => table.apply(ops),
            Update::Error(e) => bail!(e),
            Update::Usage(_) => {}
        }
        if first && table.len() > 0 {
            println!("first rows  {:>8.1?}  ({})", start.elapsed(), table.len());
            first = false;
        }
        if table.synced {
            break;
        }
    }
    println!("all rows    {:>8.1?}  ({})", start.elapsed(), table.len());
    let start = Instant::now();
    let sort = store::Sort { by: store::SortBy::Name, desc: false };
    let rows = table.select(&store::Filter::parse("a"), sort);
    println!("filter+sort {:>8.1?}  ({})", start.elapsed(), rows.len());
    Ok(())
}
