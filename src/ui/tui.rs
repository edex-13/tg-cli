//! The `tg up` control centre: one window for the whole working day.
//!
//! There are no tabs. A microservice and its repository are the *same project*, so
//! they share one row: the card shows whether the service is up **and** what its
//! branch is holding, and every action — start, build, fetch, push — lands on the
//! project under the cursor. Repos with no service (the BOM, `svc-tenant`) join the
//! same list at the bottom, so nothing is out of reach.
//!
//! Git is intentionally not a dashboard tab. Repository operations use the same
//! command line as the rest of the CLI, opened with `:` and rendered in the
//! command stream with help, completion and bounded output.
//!
//! Three decisions carry the performance:
//!
//!   * **Nothing is cloned to draw a frame.** Log lines are rendered as borrowed `&str`
//!     straight out of the ring buffer, and the filtered index list is cached and only
//!     rebuilt when the buffer or the filter actually changes. Cloning 1 500 strings
//!     twenty times a second was the original sin.
//!   * **Health polling runs on its own thread.** Probing thirteen sockets in sequence
//!     from the draw loop stalled the UI for as long as the probes took.
//!   * **Commands never run on the draw loop.** Their output is streamed into a
//!     bounded command pane while the dashboard keeps operating normally.

use crate::config::{Config, HeapLimits};
use crate::modules::clipboard;
use crate::modules::gitcenter::GitCenter;
use crate::modules::services::{Root, Service};
use crate::modules::supervisor::{Status, Supervisor};
use anyhow::Result;
use crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::prelude::*;
use ratatui::widgets::{
    Block, BorderType, Borders, Clear, Paragraph, Scrollbar, ScrollbarOrientation, ScrollbarState,
    Wrap,
};
use std::collections::VecDeque;
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Redraw cadence: smooth to the eye, idle on the CPU.
const FRAME: Duration = Duration::from_millis(100);
/// Health polling cadence, on the background thread.
const POLL: Duration = Duration::from_millis(1_200);

// A restrained palette — three accents, everything else grey.
const BACKGROUND: Color = Color::Black;
const PANEL: Color = Color::Black;
const PANEL_SELECTED: Color = Color::Black;
const TEXT: Color = Color::White;
const MUTED: Color = Color::DarkGray;
// Exact terminal equivalent of `colored::Colorize::bright_cyan()` used by the startup banner.
const ACCENT: Color = Color::LightCyan;
const BORDER: Color = ACCENT;
const OK: Color = Color::LightCyan;
const BUSY: Color = Color::Yellow;
const BAD: Color = Color::Red;
const DIM: Color = Color::DarkGray;

/// Which stream the right pane shows for the selected service.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Pane {
    Logs,
    Tasks,
    Commands,
}

impl Pane {
    fn label(&self) -> &'static str {
        match self {
            Pane::Logs => "log",
            Pane::Tasks => "tareas",
            Pane::Commands => "comandos",
        }
    }
}

/// Cached mapping of output lines that pass the filter, plus what is on screen now.
#[derive(Default)]
struct LogView {
    /// Cache key: rebuild only when one of these changes.
    key: (usize, Option<String>, usize, u64),
    /// Absolute indices of every line passing the filter.
    filtered: Vec<usize>,
    /// Absolute index per screen row, for turning a mouse row into a log line.
    on_screen: Vec<usize>,
    /// Where the output body sits on screen.
    body: Rect,
    /// Independent viewport state. Logs and activity must never fight over it.
    scroll: usize,
    follow: bool,
    filter: Option<String>,
    selection: Option<(usize, usize)>,
    dragging: bool,
}

/// Anything drawn on top of the panes. One field instead of five booleans: only one
/// of these can be open at a time, and the type now says so.
enum Overlay {
    None,
    Help,
    Confirm(Confirm),
    Tasks(TaskPalette),
    Memory(MemoryEditor),
}

impl Overlay {
    fn is_open(&self) -> bool {
        !matches!(self, Overlay::None)
    }
}

/// An action that asks before running. The `bool` means "in every repo".
#[derive(Clone, Copy, PartialEq, Eq)]
enum Confirm {
    /// Leave the control centre, stopping everything.
    Quit,
    /// Reinstall the BOM from scratch and restart everything.
    BomClean,
    /// Delete every `target` directory.
    NukeTargets,
}

impl Confirm {
    /// Quitting costs a full stack restart, so Enter must not be enough — the whole
    /// point of the dialog is that a stray keystroke cannot end the session.
    fn needs_explicit(&self) -> bool {
        matches!(self, Confirm::Quit)
    }
}

pub struct App {
    sup: Arc<Supervisor>,
    git: Arc<GitCenter>,
    /// How many rows are services. Cached rather than asked for: `Supervisor::len`
    /// locks the state mutex, and the renderer calls `is_service` per row while
    /// already holding it — `std::sync::Mutex` is not reentrant, so that deadlocks
    /// the draw loop and leaves a black screen. The service list never changes size.
    n_services: usize,

    /// Cursor over the unified project list: `0..sup.len()` are services, the rest
    /// index into `repo_only`.
    selected: usize,
    /// Display order, holding project indices in the same space as `selected`.
    order: Vec<usize>,
    side_scroll: usize,
    pane: Pane,

    /// Service index → its repo in the git centre, worked out once from the paths.
    svc_repo: Vec<Option<usize>>,
    /// Repos with no service of their own (the BOM, `svc-tenant`, tooling).
    repo_only: Vec<usize>,
    typing_filter: bool,
    /// Command entered in the dashboard's command bar.
    command_input: String,
    command_cursor: usize,
    typing_command: bool,
    command_history: Vec<String>,
    command_history_index: Option<usize>,
    command_suggestions: Vec<crate::ui::command::Completion>,
    command_selected: usize,
    command_help: bool,
    command_help_scroll: usize,
    command_session: Arc<Mutex<CommandSession>>,
    logs: LogView,
    activity: LogView,
    focused_output: Pane,
    activity_kind: Pane,

    overlay: Overlay,
    quit: bool,
    status_msg: Option<(String, Instant)>,
    /// Mouse capture on = the app owns selection and copies it; off = the terminal's
    /// own selection works again.
    mouse_on: bool,
    /// A long job (BOM, build, nuke) is running; shown in the header. Shared with the
    /// worker thread so it clears itself when the job ends — an indicator that never
    /// goes away is worse than none.
    busy: Arc<Mutex<Option<String>>>,
    started: Instant,
    /// Ask for a full repaint. ratatui only redraws changed cells, so if the grid ever
    /// desyncs the mess would stay on screen forever without this.
    force_redraw: bool,
}

/// Output of commands launched from the command palette. It stays inside the
/// dashboard, capped like service logs, so a verbose command cannot consume the
/// process memory or corrupt the alternate screen.
struct CommandSession {
    lines: VecDeque<String>,
    dropped: u64,
    generation: u64,
    current: Option<String>,
    running: bool,
    exit_code: Option<i32>,
    started_at: Option<Instant>,
    child: Option<Arc<Mutex<Child>>>,
}

impl Default for CommandSession {
    fn default() -> Self {
        let lines = VecDeque::from([
            "Command activity".into(),
            "Use : to run any tg command".into(),
        ]);
        Self {
            lines,
            dropped: 0,
            generation: 0,
            current: None,
            running: false,
            exit_code: None,
            started_at: None,
            child: None,
        }
    }
}

impl CommandSession {
    const CAP: usize = 2_000;

    fn append(&mut self, line: impl Into<String>) {
        if self.lines.len() >= Self::CAP {
            self.lines.pop_front();
            self.dropped += 1;
        }
        self.lines.push_back(line.into());
        self.generation = self.generation.wrapping_add(1);
    }
}

#[derive(Clone)]
struct TaskPalette {
    items: Vec<crate::config::TaskDef>,
    cursor: usize,
    query: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MemoryField {
    Max,
    Min,
}

struct MemoryEditor {
    services: Vec<Service>,
    cursor: usize,
    field: MemoryField,
    max_input: String,
    min_input: String,
    error: Option<String>,
}

impl TaskPalette {
    fn visible_indices(&self) -> Vec<usize> {
        let query = self.query.to_ascii_lowercase();
        self.items
            .iter()
            .enumerate()
            .filter(|(_, task)| {
                query.is_empty()
                    || task.name.to_ascii_lowercase().contains(&query)
                    || task.command.to_ascii_lowercase().contains(&query)
                    || task.project.to_ascii_lowercase().contains(&query)
            })
            .map(|(index, _)| index)
            .collect()
    }

    fn selected_index(&self) -> Option<usize> {
        let visible = self.visible_indices();
        visible
            .get(self.cursor.min(visible.len().saturating_sub(1)))
            .copied()
    }
}

impl App {
    pub fn new(sup: Arc<Supervisor>, git: Arc<GitCenter>) -> Self {
        let (svc_repo, repo_only) = link_projects(&sup, &git);
        let n_services = sup.len();
        Self {
            sup,
            git,
            n_services,
            selected: 0,
            order: Vec::new(),
            side_scroll: 0,
            pane: Pane::Logs,
            svc_repo,
            repo_only,
            typing_filter: false,
            command_input: String::new(),
            command_cursor: 0,
            typing_command: false,
            command_history: Vec::new(),
            command_history_index: None,
            command_suggestions: Vec::new(),
            command_selected: 0,
            command_help: false,
            command_help_scroll: 0,
            command_session: Arc::new(Mutex::new(CommandSession::default())),
            logs: LogView {
                follow: true,
                ..LogView::default()
            },
            activity: LogView {
                follow: true,
                ..LogView::default()
            },
            focused_output: Pane::Logs,
            activity_kind: Pane::Commands,
            overlay: Overlay::None,
            quit: false,
            status_msg: None,
            mouse_on: true,
            busy: Arc::new(Mutex::new(None)),
            started: Instant::now(),
            force_redraw: false,
        }
    }

    fn notify(&mut self, msg: impl Into<String>) {
        self.status_msg = Some((msg.into(), Instant::now()));
    }

    fn refresh_command_suggestions(&mut self) {
        self.command_suggestions = crate::ui::command::complete(&self.command_input);
        self.add_value_suggestions();
        self.command_selected = self
            .command_selected
            .min(self.command_suggestions.len().saturating_sub(1));
    }

    fn add_value_suggestions(&mut self) {
        let tokens = crate::config::split_command(&self.command_input);
        let trailing_space = self
            .command_input
            .chars()
            .last()
            .is_some_and(char::is_whitespace);
        let previous = if trailing_space {
            tokens.last().map(String::as_str)
        } else {
            tokens.iter().rev().nth(1).map(String::as_str)
        };
        let typed_value = if trailing_space {
            ""
        } else {
            tokens.last().map(String::as_str).unwrap_or_default()
        };
        let comma_prefix = typed_value
            .rsplit_once(',')
            .map(|(prefix, _)| format!("{},", prefix))
            .unwrap_or_default();
        let value_prefix = typed_value
            .rsplit_once(',')
            .map(|(_, suffix)| suffix)
            .unwrap_or(typed_value);
        let values: Vec<(String, String)> = match previous {
            Some("--repos") | Some("--repo") => self
                .git
                .rows
                .lock()
                .expect("gitcenter")
                .iter()
                .map(|row| {
                    (
                        format!("{}{}", comma_prefix, row.entry.name),
                        "repositorio registrado".into(),
                    )
                })
                .collect(),
            Some("--only") | Some("--with") => crate::modules::services::all()
                .iter()
                .map(|service| (service.alias.to_string(), "servicio disponible".into()))
                .collect(),
            _ => Vec::new(),
        };
        for (value, description) in values {
            if !value_prefix.is_empty()
                && !value.starts_with(typed_value)
                && !value.starts_with(value_prefix)
            {
                continue;
            }
            if !self
                .command_suggestions
                .iter()
                .any(|completion| completion.value == value)
            {
                self.command_suggestions
                    .push(crate::ui::command::Completion {
                        label: value.clone(),
                        value,
                        description,
                    });
            }
        }
        self.command_suggestions.truncate(10);
    }

    /// Everything in the list: the services plus the repos that have no service.
    fn projects(&self) -> usize {
        self.n_services + self.repo_only.len()
    }

    fn is_service(&self, index: usize) -> bool {
        index < self.n_services
    }

    /// The git row backing a project, when it has one. A service whose directory is
    /// not a registered repo simply has no git side.
    fn repo_of(&self, index: usize) -> Option<usize> {
        if self.is_service(index) {
            self.svc_repo.get(index).copied().flatten()
        } else {
            self.repo_only.get(index - self.n_services).copied()
        }
    }

    /// What to call this project in messages.
    fn label_of(&self, index: usize) -> String {
        if self.is_service(index) {
            self.sup
                .states
                .lock()
                .expect("supervisor")
                .get(index)
                .map(|s| s.svc.alias.to_string())
                .unwrap_or_default()
        } else {
            self.repo_of(index)
                .map(|r| self.git.name_of(r))
                .unwrap_or_default()
        }
    }

    /// Rescan every repo off the draw loop.
    fn scan_repos(&self) {
        if self.git.is_empty() {
            return;
        }
        let git = self.git.clone();
        std::thread::spawn(move || git.refresh());
    }
}

/// Match services to repositories by directory, once, at startup.
///
/// The name is not reliable (a repo is registered as `svc-pos`, the service is called
/// `pos`), but the path is: both point at the same working tree. Returns the mapping
/// plus the repos that no service claims, which are shown at the end of the list so
/// the BOM and one-shot jobs stay reachable.
fn link_projects(sup: &Supervisor, git: &GitCenter) -> (Vec<Option<usize>>, Vec<usize>) {
    let repo_paths: Vec<String> = {
        let rows = git.rows.lock().expect("gitcenter");
        rows.iter().map(|r| normalise(&r.entry.path)).collect()
    };
    let mut claimed = vec![false; repo_paths.len()];
    let mut svc_repo = Vec::with_capacity(sup.len());

    for i in 0..sup.len() {
        let found = sup.dir_of(i).and_then(|dir| {
            let want = normalise(&dir);
            repo_paths.iter().position(|p| *p == want)
        });
        if let Some(r) = found {
            claimed[r] = true;
        }
        svc_repo.push(found);
    }

    let repo_only = claimed
        .iter()
        .enumerate()
        .filter(|(_, done)| !**done)
        .map(|(i, _)| i)
        .collect();
    (svc_repo, repo_only)
}

/// Comparable form of a path: canonical when the directory exists, lower-cased with
/// forward slashes otherwise, so a missing service still matches its repo entry.
fn normalise(path: &std::path::Path) -> String {
    let p = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    p.to_string_lossy()
        .trim_start_matches(r"\\?\")
        .replace('\\', "/")
        .trim_end_matches('/')
        .to_ascii_lowercase()
}

/// Run the UI until the user quits. Stops every service on the way out.
pub fn run(sup: Arc<Supervisor>, git: Arc<GitCenter>) -> Result<()> {
    // Health probing off the draw loop, so a slow socket never costs a frame.
    let stop = Arc::new(AtomicBool::new(false));
    {
        let (sup, stop) = (sup.clone(), stop.clone());
        std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                sup.poll();
                std::thread::sleep(POLL);
            }
        });
    }

    // A panic while the terminal is in raw mode with mouse capture on leaves the shell
    // unusable: every mouse move then spews escape sequences as literal text. Restore
    // first, then let the panic print normally.
    install_panic_hook();

    enable_raw_mode()?;
    let mut out = std::io::stdout();
    execute!(out, EnterAlternateScreen, EnableMouseCapture)?;
    let backend = CrosstermBackend::new(out);
    let mut term = Terminal::new(backend)?;

    let mut app = App::new(sup.clone(), git.clone());
    // The branches show up a second or two into the boot, without anyone asking.
    app.scan_repos();
    let result = event_loop(&mut term, &mut app);

    stop.store(true, Ordering::Relaxed);
    restore_terminal();
    let _ = term.show_cursor();

    // Never leave orphaned services behind, whatever ended the loop.
    sup.stop_all();
    result
}

/// Undo everything `run` turned on. Safe to call more than once.
fn restore_terminal() {
    let mut out = std::io::stdout();
    let _ = execute!(out, DisableMouseCapture, LeaveAlternateScreen);
    let _ = disable_raw_mode();
}

fn install_panic_hook() {
    use std::sync::Once;
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            restore_terminal();
            previous(info);
        }));
    });
}

fn event_loop<B: Backend + std::io::Write>(term: &mut Terminal<B>, app: &mut App) -> Result<()> {
    loop {
        if std::mem::take(&mut app.force_redraw) {
            // This is deliberately opt-in. Clearing the complete terminal on every
            // view change was the source of the visible blank-frame flicker.
            term.clear()?;
        }
        term.draw(|f| draw(f, app))?;
        // One blocking wait with a timeout: no busy loop, still repaints on schedule.
        if event::poll(FRAME)? {
            match event::read()? {
                Event::Key(key) if key.kind == KeyEventKind::Press => {
                    if let Some(command_line) = handle_key(app, key) {
                        run_cli_command(app, &command_line);
                    }
                }
                Event::Mouse(m) => handle_mouse(app, m),
                Event::Resize(_, _) => app.force_redraw = true,
                _ => {}
            }
        }
        if app.quit {
            return Ok(());
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// input
// ─────────────────────────────────────────────────────────────────────────────

fn handle_mouse(app: &mut App, m: MouseEvent) {
    if !app.mouse_on || app.overlay.is_open() {
        return;
    }
    let target = output_at(app, m.column, m.row);

    match m.kind {
        MouseEventKind::ScrollUp => {
            if let Some(target) = target {
                let view = output_view_mut(app, target);
                view.follow = false;
                view.scroll = view.scroll.saturating_add(3);
                app.focused_output = target;
            }
        }
        MouseEventKind::ScrollDown => {
            if let Some(target) = target {
                let view = output_view_mut(app, target);
                view.scroll = view.scroll.saturating_sub(3);
                view.follow = view.scroll == 0;
                app.focused_output = target;
            }
        }
        MouseEventKind::Down(MouseButton::Left) => {
            if let Some(target) = target {
                if let Some(line) = line_at(app, target, m.row) {
                    let view = output_view_mut(app, target);
                    view.selection = Some((line, line));
                    view.dragging = true;
                    app.focused_output = target;
                }
            }
        }
        MouseEventKind::Drag(MouseButton::Left) => {
            let dragging_target = [Pane::Logs, app.activity_kind]
                .into_iter()
                .find(|target| output_view(app, *target).dragging);
            if let Some(target) = dragging_target {
                if let Some(line) = line_at(app, target, m.row) {
                    let view = output_view_mut(app, target);
                    if let Some((anchor, _)) = view.selection {
                        view.selection = Some((anchor, line));
                    }
                }
            }
        }
        MouseEventKind::Up(MouseButton::Left) => {
            let dragging_target = [Pane::Logs, app.activity_kind]
                .into_iter()
                .find(|target| output_view(app, *target).dragging);
            if let Some(target) = dragging_target {
                output_view_mut(app, target).dragging = false;
                // Releasing the button copies straight away — that is the whole point.
                copy_selection(app, target);
            }
        }
        _ => {}
    }
}

/// Screen row → absolute output line, using what the last frame actually drew.
fn line_at(app: &App, target: Pane, row: u16) -> Option<usize> {
    let view = output_view(app, target);
    let offset = row.checked_sub(view.body.y)? as usize;
    view.on_screen.get(offset).copied()
}

fn output_at(app: &App, column: u16, row: u16) -> Option<Pane> {
    let inside = |area: Rect| {
        column >= area.x
            && column < area.x.saturating_add(area.width)
            && row >= area.y
            && row < area.y.saturating_add(area.height)
    };
    if inside(app.logs.body) {
        Some(Pane::Logs)
    } else if inside(app.activity.body) {
        Some(app.activity_kind)
    } else {
        None
    }
}

fn output_view(app: &App, target: Pane) -> &LogView {
    if target == Pane::Logs {
        &app.logs
    } else {
        &app.activity
    }
}

fn output_view_mut(app: &mut App, target: Pane) -> &mut LogView {
    if target == Pane::Logs {
        &mut app.logs
    } else {
        &mut app.activity
    }
}

fn copy_selection(app: &mut App, target: Pane) {
    let view = output_view(app, target);
    let Some((a, b)) = view.selection else { return };
    let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
    // Copy what is on screen, filter included: if you filtered to the errors and
    // selected them, you want the errors, not everything in between.
    let indices: Vec<usize> = view
        .filtered
        .iter()
        .copied()
        .filter(|i| *i >= lo && *i <= hi)
        .collect();
    if indices.is_empty() {
        return;
    }
    let text = match target {
        Pane::Logs => app.sup.logs_at(app.selected, &indices),
        Pane::Tasks => app.sup.task_logs_at(app.selected, &indices),
        Pane::Commands => {
            let output = app.command_session.lock().expect("command session");
            indices
                .iter()
                .filter_map(|line_index| output.lines.get(*line_index).cloned())
                .collect::<Vec<_>>()
                .join("\r\n")
        }
    };
    match clipboard::copy(&text) {
        Ok(n) => app.notify(format!("copiadas {} línea(s)", n)),
        Err(e) => app.notify(format!("no pude copiar: {}", e)),
    }
}

fn handle_key(app: &mut App, key: KeyEvent) -> Option<String> {
    if app.command_help {
        handle_command_help_key(app, key);
        return None;
    }

    if app.typing_command {
        return handle_command_key(app, key);
    }

    // Typing a filter swallows everything except Enter / Esc / Backspace.
    if app.typing_filter {
        match key.code {
            KeyCode::Enter => {
                app.typing_filter = false;
                let f = app.logs.filter.clone().unwrap_or_default();
                if f.is_empty() {
                    app.logs.filter = None;
                    app.notify("filtro quitado");
                } else {
                    app.notify(format!("filtro: {}", f));
                }
            }
            KeyCode::Esc => {
                app.typing_filter = false;
                app.logs.filter = None;
                app.notify("filtro cancelado");
            }
            KeyCode::Backspace => {
                if let Some(f) = app.logs.filter.as_mut() {
                    f.pop();
                }
            }
            KeyCode::Char(c) => app.logs.filter.get_or_insert_with(String::new).push(c),
            _ => {}
        }
        return None;
    }

    if app.overlay.is_open() {
        handle_overlay_key(app, key);
        return None;
    }

    match key.code {
        KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            if command_is_running(app) {
                stop_command(app);
            } else {
                app.overlay = Overlay::Confirm(Confirm::Quit);
            }
        }
        KeyCode::Char('q') | KeyCode::Esc => app.overlay = Overlay::Confirm(Confirm::Quit),
        // The universal "redraw" key: recovers instantly if anything ever smears.
        KeyCode::Char('l') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            app.force_redraw = true;
            app.notify("pantalla repintada");
        }
        KeyCode::Char('?') | KeyCode::F(1) => app.overlay = Overlay::Help,

        KeyCode::Up | KeyCode::Char('k') => move_selection(app, -1),
        KeyCode::Down | KeyCode::Char('j') => move_selection(app, 1),

        // Killing a process tree takes a moment, so these run detached: the UI keeps
        // repainting and the status line reports what is happening.
        KeyCode::Char('r') => spawn_action(app, "reiniciando", |sup, i| sup.restart(i)),
        KeyCode::Char('s') => spawn_action(app, "deteniendo", |sup, i| sup.stop(i)),
        KeyCode::Char('a') => spawn_action(app, "arrancando", |sup, i| sup.start(i)),
        KeyCode::Char('S') => {
            app.notify("deteniendo todos…");
            let sup = app.sup.clone();
            std::thread::spawn(move || sup.stop_all());
        }
        KeyCode::Char('R') => {
            app.notify("reiniciando todos en orden…");
            let sup = app.sup.clone();
            std::thread::spawn(move || {
                // Stop first, then bring them up through the ordered sequence: a plain
                // restart loop would let a dependent service start before config/auth.
                let running = sup.running_indices();
                for i in running.iter().rev() {
                    sup.stop(*i);
                }
                sup.start_sequence(&running);
            });
        }

        KeyCode::Char('l') => {
            let focused_output = app.focused_output;
            match focused_output {
                Pane::Logs => app.sup.clear_logs(app.selected),
                Pane::Tasks => app.sup.clear_task_log(app.selected),
                Pane::Commands => clear_command_output(app),
            }
            reset_output_view(app, focused_output);
            let what = focused_output.label();
            app.notify(format!("{} limpiado", what));
        }
        KeyCode::Char('L') => {
            app.sup.clear_all_logs();
            reset_output_view(app, Pane::Logs);
            app.notify("todo limpiado");
        }
        KeyCode::Char('y') => {
            let text = match app.focused_output {
                Pane::Logs => app.sup.logs_text(app.selected),
                Pane::Tasks => app.sup.task_log_text(app.selected),
                Pane::Commands => command_output_text(app),
            };
            copy_text(app, &text);
        }
        KeyCode::Char('o') => open_selected(app),
        KeyCode::Char('e') => open_folder(app),
        KeyCode::Char('t') => {
            if !app.is_service(app.selected) {
                app.notify("esto es un repositorio, no un servicio");
                return None;
            }
            let items = app.sup.tasks_for(app.selected);
            if items.is_empty() {
                app.notify("este proyecto no tiene tareas configuradas");
            } else {
                app.overlay = Overlay::Tasks(TaskPalette {
                    items,
                    cursor: 0,
                    query: String::new(),
                });
            }
        }
        KeyCode::Char('T') => run_cli_command(app, "up tenant"),
        KeyCode::Char('m') => open_memory_editor(app),
        // Tab is intentionally not a global view switch anymore. Inside the command
        // composer it belongs exclusively to completion; elsewhere it does nothing.

        // build / BOM / targets
        KeyCode::Char('b') => {
            if !app.is_service(app.selected) {
                app.notify("esto es un repositorio, no un servicio");
                return None;
            }
            let alias = app.label_of(app.selected);
            app.notify(format!("compilando {}…", alias));
            let idx = app.selected;
            spawn_job(app, format!("build {}", alias), move |sup| sup.build(idx));
        }
        KeyCode::Char('B') => {
            app.notify("reinstalando el BOM…");
            spawn_job(app, "BOM install", |sup| sup.rebuild_bom_and_restart(false));
        }
        // The two that cost real time ask first.
        KeyCode::Char('C') => app.overlay = Overlay::Confirm(Confirm::BomClean),
        KeyCode::Char('H') => app.overlay = Overlay::Confirm(Confirm::NukeTargets),
        KeyCode::Char('X') => app.overlay = Overlay::Confirm(Confirm::NukeTargets),

        KeyCode::Char('f') => {
            let focused_output = app.focused_output;
            let view = output_view_mut(app, focused_output);
            view.follow = !view.follow;
            if view.follow {
                view.scroll = 0;
            }
            let f = view.follow;
            app.notify(if f {
                "siguiendo el final"
            } else {
                "scroll libre"
            });
        }
        KeyCode::Char('M') => toggle_mouse(app),
        KeyCode::Char('/') => {
            app.typing_filter = true;
            app.logs.filter = Some(String::new());
        }
        KeyCode::Char(':') => {
            app.typing_command = true;
            app.command_input.clear();
            app.command_cursor = 0;
            app.command_history_index = None;
            app.command_selected = 0;
            app.refresh_command_suggestions();
        }
        KeyCode::Char('x') if command_is_running(app) => stop_command(app),
        KeyCode::PageUp => {
            let focused_output = app.focused_output;
            let view = output_view_mut(app, focused_output);
            view.follow = false;
            view.scroll = view.scroll.saturating_add(20);
        }
        KeyCode::PageDown => {
            let focused_output = app.focused_output;
            let view = output_view_mut(app, focused_output);
            view.scroll = view.scroll.saturating_sub(20);
            if view.scroll == 0 {
                view.follow = true;
            }
        }
        KeyCode::Home => {
            let focused_output = app.focused_output;
            let view = output_view_mut(app, focused_output);
            view.follow = false;
            view.scroll = usize::MAX / 2;
        }
        KeyCode::End => {
            let focused_output = app.focused_output;
            let view = output_view_mut(app, focused_output);
            view.scroll = 0;
            view.follow = true;
        }
        _ => {}
    }

    None
}

/// Read a normal `tg` command without turning every CLI operation into a shortcut.
fn handle_command_key(app: &mut App, key: KeyEvent) -> Option<String> {
    match key.code {
        KeyCode::Enter => {
            let command_line = std::mem::take(&mut app.command_input);
            app.typing_command = false;
            app.command_cursor = 0;
            app.command_history_index = None;
            app.command_suggestions.clear();
            let command_line = command_line.trim().to_string();
            if command_line.is_empty() {
                app.notify("comando vacío");
                None
            } else {
                if app.command_history.last() != Some(&command_line) {
                    app.command_history.push(command_line.clone());
                }
                Some(command_line)
            }
        }
        KeyCode::Esc => cancel_command_input(app),
        KeyCode::F(1) | KeyCode::Char('?') => {
            app.command_help = true;
            app.command_help_scroll = 0;
            None
        }
        KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            cancel_command_input(app)
        }
        KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            app.command_input.clear();
            app.command_cursor = 0;
            app.command_history_index = None;
            app.refresh_command_suggestions();
            None
        }
        KeyCode::Char('w') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            delete_previous_word(app);
            app.command_history_index = None;
            app.refresh_command_suggestions();
            None
        }
        KeyCode::Backspace => {
            delete_previous_character(app);
            app.command_history_index = None;
            app.refresh_command_suggestions();
            None
        }
        KeyCode::Delete => {
            delete_next_character(app);
            app.command_history_index = None;
            app.refresh_command_suggestions();
            None
        }
        KeyCode::Left => {
            app.command_cursor = app.command_cursor.saturating_sub(1);
            None
        }
        KeyCode::Right => {
            app.command_cursor = (app.command_cursor + 1).min(app.command_input.chars().count());
            None
        }
        KeyCode::Tab => {
            apply_command_completion(app);
            None
        }
        KeyCode::Char('n') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            cycle_completion(app, 1);
            None
        }
        KeyCode::Char('p') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            cycle_completion(app, -1);
            None
        }
        KeyCode::Up => {
            move_command_history(app, -1);
            None
        }
        KeyCode::Down => {
            move_command_history(app, 1);
            None
        }
        KeyCode::Char(character) => {
            insert_command_character(app, character);
            app.command_history_index = None;
            app.refresh_command_suggestions();
            None
        }
        _ => None,
    }
}

fn cancel_command_input(app: &mut App) -> Option<String> {
    app.typing_command = false;
    app.command_input.clear();
    app.command_cursor = 0;
    app.command_history_index = None;
    app.command_suggestions.clear();
    app.notify("comando cancelado");
    None
}

fn handle_command_help_key(app: &mut App, key: KeyEvent) {
    match key.code {
        KeyCode::Esc | KeyCode::F(1) | KeyCode::Char('?') => {
            app.command_help = false;
        }
        KeyCode::Up | KeyCode::Char('k') => {
            app.command_help_scroll = app.command_help_scroll.saturating_sub(1);
        }
        KeyCode::Down | KeyCode::Char('j') => {
            app.command_help_scroll = app.command_help_scroll.saturating_add(1);
        }
        KeyCode::PageUp => {
            app.command_help_scroll = app.command_help_scroll.saturating_sub(8);
        }
        KeyCode::PageDown => {
            app.command_help_scroll = app.command_help_scroll.saturating_add(8);
        }
        _ => {}
    }
}

/// Run a command as a captured child while the dashboard remains visible.
///
/// The child never receives the dashboard's terminal handles. Its stdout/stderr
/// are streamed into the command pane, which keeps prompts/escape sequences from
/// painting over ratatui and lets the user continue navigating the stack.
fn run_cli_command(app: &mut App, command_line: &str) {
    let arguments = match crate::ui::command::parse(command_line) {
        Ok(arguments) => arguments,
        Err(error) => {
            app.pane = Pane::Commands;
            app.activity_kind = Pane::Commands;
            app.focused_output = Pane::Commands;
            append_command_error(app, command_line, &error.to_string());
            app.notify(error.to_string());
            return;
        }
    };

    let display = format!("tg {}", arguments.join(" "));
    let asks_for_help = arguments
        .iter()
        .any(|argument| matches!(argument.as_str(), "--help" | "-h" | "--version"));
    if !asks_for_help {
        if let Err(error) = crate::ui::command::validate(&arguments) {
            app.pane = Pane::Commands;
            app.activity_kind = Pane::Commands;
            app.focused_output = Pane::Commands;
            append_command_error(app, &display, &error.to_string());
            app.notify("comando inválido · ? muestra la ayuda disponible");
            return;
        }
    }

    let session = app.command_session.clone();
    {
        let mut output = session.lock().expect("command session");
        if output.running {
            app.notify("ya hay un comando ejecutándose · ctrl+c para detenerlo");
            return;
        }
        output.append("");
        output.append(format!("$ {}", display));
        output.current = Some(display.clone());
        output.running = true;
        output.exit_code = None;
        output.started_at = Some(Instant::now());
    }

    app.pane = Pane::Commands;
    app.activity_kind = Pane::Commands;
    app.focused_output = Pane::Commands;
    reset_output_view(app, Pane::Commands);
    app.notify(format!("ejecutando {}", display));

    let git = app.git.clone();
    std::thread::spawn(move || {
        let executable = match std::env::current_exe() {
            Ok(executable) => executable,
            Err(error) => {
                finish_command(
                    &session,
                    None,
                    format!("!! no pude localizar tg: {}", error),
                );
                return;
            }
        };
        let child = Command::new(executable)
            .args(&arguments)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn();
        let mut child = match child {
            Ok(child) => child,
            Err(error) => {
                finish_command(
                    &session,
                    None,
                    format!("!! no pude ejecutar {}: {}", display, error),
                );
                return;
            }
        };

        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let child = Arc::new(Mutex::new(child));
        session.lock().expect("command session").child = Some(child.clone());

        let stdout_reader = stdout.map(|stream| spawn_command_reader(stream, session.clone()));
        let stderr_reader = stderr.map(|stream| spawn_command_reader(stream, session.clone()));
        let status = wait_for_command(&child);
        if let Some(reader) = stdout_reader {
            let _ = reader.join();
        }
        if let Some(reader) = stderr_reader {
            let _ = reader.join();
        }

        let code = status.and_then(|status| status.code());
        let elapsed = session
            .lock()
            .expect("command session")
            .started_at
            .map(|started| started.elapsed().as_secs_f64())
            .unwrap_or_default();
        let summary = match status {
            Some(status) if status.success() => {
                format!("== {} OK en {:.1}s", display, elapsed)
            }
            Some(status) => format!("!! {} terminó con {} en {:.1}s", display, status, elapsed),
            None => format!("!! {} detenido", display),
        };
        finish_command(&session, code, summary);
        git.refresh();
    });
}

fn append_command_error(app: &mut App, command: &str, error: &str) {
    let mut output = app.command_session.lock().expect("command session");
    output.append("");
    output.append(format!("$ {}", command));
    for line in error.lines() {
        output.append(format!("!! {}", line));
    }
    output.current = Some(command.to_string());
    output.running = false;
    output.exit_code = Some(2);
}

fn spawn_command_reader<R: std::io::Read + Send + 'static>(
    stream: R,
    session: Arc<Mutex<CommandSession>>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        for line in BufReader::new(stream).lines().flatten() {
            let decoded = crate::modules::ansi::decode_line(line.as_bytes());
            if !decoded.trim().is_empty() {
                session.lock().expect("command session").append(decoded);
            }
        }
    })
}

fn wait_for_command(child: &Arc<Mutex<Child>>) -> Option<std::process::ExitStatus> {
    loop {
        let result = child.lock().expect("command child").try_wait();
        match result {
            Ok(Some(status)) => return Some(status),
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(_) => return None,
        }
    }
}

fn finish_command(session: &Arc<Mutex<CommandSession>>, code: Option<i32>, summary: String) {
    let mut output = session.lock().expect("command session");
    output.append(summary);
    output.running = false;
    output.exit_code = Some(code.unwrap_or(-1));
    output.child = None;
}

fn command_is_running(app: &App) -> bool {
    app.command_session.lock().expect("command session").running
}

fn stop_command(app: &mut App) {
    let child = app
        .command_session
        .lock()
        .expect("command session")
        .child
        .clone();
    if let Some(child) = child {
        let _ = child.lock().expect("command child").kill();
        app.notify("deteniendo comando…");
    }
}

fn clear_command_output(app: &mut App) {
    let mut output = app.command_session.lock().expect("command session");
    if output.running {
        return;
    }
    output.lines.clear();
    output.dropped = 0;
    output.generation = output.generation.wrapping_add(1);
    output.current = None;
    output.exit_code = None;
}

fn command_output_text(app: &App) -> String {
    app.command_session
        .lock()
        .expect("command session")
        .lines
        .iter()
        .cloned()
        .collect::<Vec<_>>()
        .join("\r\n")
}

fn move_command_history(app: &mut App, direction: isize) {
    if app.command_history.is_empty() {
        return;
    }

    let next_index = match app.command_history_index {
        None if direction < 0 => app.command_history.len() - 1,
        None => return,
        Some(index) => {
            if direction < 0 {
                index.saturating_sub(1)
            } else if index + 1 >= app.command_history.len() {
                app.command_history_index = None;
                app.command_input.clear();
                return;
            } else {
                index + 1
            }
        }
    };

    app.command_history_index = Some(next_index);
    app.command_input = app.command_history[next_index].clone();
    app.command_cursor = app.command_input.chars().count();
    app.refresh_command_suggestions();
}

fn cycle_completion(app: &mut App, direction: isize) {
    if app.command_suggestions.is_empty() {
        return;
    }
    let len = app.command_suggestions.len() as isize;
    let next = (app.command_selected as isize + direction).rem_euclid(len);
    app.command_selected = next as usize;
}

fn apply_command_completion(app: &mut App) {
    let Some(completion) = app.command_suggestions.get(app.command_selected).cloned() else {
        return;
    };
    let chars: Vec<char> = app.command_input.chars().collect();
    let cursor = app.command_cursor.min(chars.len());
    let mut start = cursor;
    while start > 0 && !chars[start - 1].is_whitespace() {
        start -= 1;
    }
    let mut end = cursor;
    while end < chars.len() && !chars[end].is_whitespace() {
        end += 1;
    }
    let start_byte = char_to_byte(&app.command_input, start);
    let end_byte = char_to_byte(&app.command_input, end);
    app.command_input
        .replace_range(start_byte..end_byte, &completion.value);
    app.command_cursor = start + completion.value.chars().count();
    if app.command_cursor == app.command_input.chars().count() {
        app.command_input.push(' ');
        app.command_cursor += 1;
    }
    app.refresh_command_suggestions();
}

fn insert_command_character(app: &mut App, character: char) {
    let byte = char_to_byte(&app.command_input, app.command_cursor);
    app.command_input.insert(byte, character);
    app.command_cursor += 1;
}

fn delete_previous_character(app: &mut App) {
    if app.command_cursor == 0 {
        return;
    }
    let start = char_to_byte(&app.command_input, app.command_cursor - 1);
    let end = char_to_byte(&app.command_input, app.command_cursor);
    app.command_input.replace_range(start..end, "");
    app.command_cursor -= 1;
}

fn delete_next_character(app: &mut App) {
    let length = app.command_input.chars().count();
    if app.command_cursor >= length {
        return;
    }
    let start = char_to_byte(&app.command_input, app.command_cursor);
    let end = char_to_byte(&app.command_input, app.command_cursor + 1);
    app.command_input.replace_range(start..end, "");
}

fn delete_previous_word(app: &mut App) {
    while app.command_cursor > 0
        && app
            .command_input
            .chars()
            .nth(app.command_cursor - 1)
            .is_some_and(char::is_whitespace)
    {
        delete_previous_character(app);
    }
    while app.command_cursor > 0
        && app
            .command_input
            .chars()
            .nth(app.command_cursor - 1)
            .is_some_and(|character| !character.is_whitespace())
    {
        delete_previous_character(app);
    }
}

fn char_to_byte(text: &str, char_index: usize) -> usize {
    text.char_indices()
        .nth(char_index)
        .map(|(byte_index, _)| byte_index)
        .unwrap_or(text.len())
}

fn open_memory_editor(app: &mut App) {
    let mut services: Vec<Service> = crate::modules::services::all()
        .into_iter()
        .filter(|service| service.root == Root::Backend)
        .collect();
    services.push(crate::modules::services::TENANT);

    let selected_alias = app
        .is_service(app.selected)
        .then(|| app.label_of(app.selected));
    let cursor = selected_alias
        .as_deref()
        .and_then(|alias| services.iter().position(|service| service.alias == alias))
        .unwrap_or(0);
    let mut editor = MemoryEditor {
        services,
        cursor,
        field: MemoryField::Max,
        max_input: String::new(),
        min_input: String::new(),
        error: None,
    };
    sync_memory_editor(app, &mut editor);
    app.overlay = Overlay::Memory(editor);
}

fn sync_memory_editor(app: &App, editor: &mut MemoryEditor) {
    let Some(service) = editor.services.get(editor.cursor) else {
        return;
    };
    let limits = app.sup.heap_for(service.alias);
    editor.max_input = limits.max_mb.to_string();
    editor.min_input = limits.min_mb.to_string();
    editor.error = None;
}

fn edit_memory_field(editor: &mut MemoryEditor, character: char) {
    if !character.is_ascii_digit() {
        return;
    }
    let input = match editor.field {
        MemoryField::Max => &mut editor.max_input,
        MemoryField::Min => &mut editor.min_input,
    };
    input.push(character);
    editor.error = None;
}

fn delete_memory_character(editor: &mut MemoryEditor) {
    match editor.field {
        MemoryField::Max => {
            editor.max_input.pop();
        }
        MemoryField::Min => {
            editor.min_input.pop();
        }
    }
    editor.error = None;
}

fn parse_memory_limits(editor: &MemoryEditor) -> Result<HeapLimits, String> {
    let max_mb = editor
        .max_input
        .parse::<u32>()
        .map_err(|_| "Xmx debe ser un número entero en MB".to_string())?;
    let min_mb = editor
        .min_input
        .parse::<u32>()
        .map_err(|_| "Xms debe ser un número entero en MB".to_string())?;
    if min_mb == 0 || max_mb == 0 {
        return Err("Xms y Xmx deben ser mayores que cero".into());
    }
    if min_mb > max_mb {
        return Err("Xms no puede superar a Xmx".into());
    }
    Ok(HeapLimits { max_mb, min_mb })
}

fn save_memory_limits(
    app: &mut App,
    service: Service,
    limits: HeapLimits,
) -> Result<String, String> {
    let mut config = Config::load().map_err(|error| error.to_string())?;
    config.heap.insert(service.alias.to_string(), limits);
    let path = config.save().map_err(|error| error.to_string())?;
    app.sup.update_heap(service.alias, limits);
    Ok(path.display().to_string())
}

fn handle_overlay_key(app: &mut App, key: KeyEvent) {
    match std::mem::replace(&mut app.overlay, Overlay::None) {
        Overlay::None => {}
        // Any key closes the help.
        Overlay::Help => {}

        Overlay::Confirm(what) => {
            let yes = matches!(
                key.code,
                KeyCode::Char('s') | KeyCode::Char('S') | KeyCode::Char('y') | KeyCode::Char('Y')
            ) || (!what.needs_explicit() && key.code == KeyCode::Enter);
            if yes {
                run_confirmed(app, what);
            } else if what == Confirm::Quit {
                app.notify("sigues aquí");
            } else {
                app.notify("cancelado");
            }
        }

        Overlay::Tasks(mut palette) => match key.code {
            KeyCode::Esc => {}
            KeyCode::Up | KeyCode::Char('k') => {
                let n = palette.visible_indices().len();
                if n > 0 {
                    palette.cursor = (palette.cursor + n - 1) % n;
                }
                app.overlay = Overlay::Tasks(palette);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                let n = palette.visible_indices().len();
                if n > 0 {
                    palette.cursor = (palette.cursor + 1) % n;
                }
                app.overlay = Overlay::Tasks(palette);
            }
            KeyCode::Backspace => {
                palette.query.pop();
                palette.cursor = 0;
                app.overlay = Overlay::Tasks(palette);
            }
            KeyCode::Char('/') => {
                palette.query.clear();
                palette.cursor = 0;
                app.overlay = Overlay::Tasks(palette);
            }
            KeyCode::Char(character) => {
                palette.query.push(character);
                palette.cursor = 0;
                app.overlay = Overlay::Tasks(palette);
            }
            KeyCode::Enter => {
                if let Some(task_index) = palette.selected_index() {
                    let task = palette.items[task_index].clone();
                    app.notify(format!("tarea: {}", task.name));
                    app.activity_kind = Pane::Tasks;
                    app.focused_output = Pane::Tasks;
                    reset_output_view(app, Pane::Tasks);
                    let (sup, idx) = (app.sup.clone(), app.selected);
                    // Runs alongside the service: nothing is stopped.
                    std::thread::spawn(move || sup.run_task(idx, &task.name, &task.command));
                }
            }
            _ => app.overlay = Overlay::Tasks(palette),
        },
        Overlay::Memory(mut editor) => match key.code {
            KeyCode::Esc => {}
            KeyCode::Up | KeyCode::Char('k') => {
                let count = editor.services.len();
                if count > 0 {
                    editor.cursor = (editor.cursor + count - 1) % count;
                    sync_memory_editor(app, &mut editor);
                }
                app.overlay = Overlay::Memory(editor);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                let count = editor.services.len();
                if count > 0 {
                    editor.cursor = (editor.cursor + 1) % count;
                    sync_memory_editor(app, &mut editor);
                }
                app.overlay = Overlay::Memory(editor);
            }
            KeyCode::Tab | KeyCode::Left | KeyCode::Right => {
                editor.field = match editor.field {
                    MemoryField::Max => MemoryField::Min,
                    MemoryField::Min => MemoryField::Max,
                };
                app.overlay = Overlay::Memory(editor);
            }
            KeyCode::Backspace => {
                delete_memory_character(&mut editor);
                app.overlay = Overlay::Memory(editor);
            }
            KeyCode::Char(character) => {
                edit_memory_field(&mut editor, character);
                app.overlay = Overlay::Memory(editor);
            }
            KeyCode::Enter => {
                let Some(service) = editor.services.get(editor.cursor).copied() else {
                    return;
                };
                match parse_memory_limits(&editor) {
                    Ok(limits) => match save_memory_limits(app, service, limits) {
                        Ok(path) => {
                            app.notify(format!(
                                "memoria de {} guardada · reinicia el servicio para aplicarla · {}",
                                service.alias, path
                            ));
                        }
                        Err(error) => {
                            editor.error = Some(format!("no se pudo guardar: {}", error));
                            app.overlay = Overlay::Memory(editor);
                        }
                    },
                    Err(error) => {
                        editor.error = Some(error);
                        app.overlay = Overlay::Memory(editor);
                    }
                }
            }
            _ => app.overlay = Overlay::Memory(editor),
        },
    }
}

fn run_confirmed(app: &mut App, what: Confirm) {
    match what {
        Confirm::Quit => {
            app.notify("deteniendo todo…");
            app.sup.stop_all();
            app.quit = true;
        }
        Confirm::BomClean => {
            app.notify("BOM desde cero…");
            spawn_job(app, "BOM clean install", |sup| {
                sup.rebuild_bom_and_restart(true)
            });
        }
        Confirm::NukeTargets => {
            app.notify("borrando todos los target…");
            spawn_job(app, "borrando target", |sup| sup.nuke_all_and_rebuild());
        }
    }
}

// ── shared helpers ───────────────────────────────────────────────────────────

fn copy_text(app: &mut App, text: &str) {
    if text.is_empty() {
        app.notify("no hay nada que copiar");
        return;
    }
    match clipboard::copy(text) {
        Ok(n) => app.notify(format!("copiado ({} líneas)", n)),
        Err(e) => app.notify(format!("no pude copiar: {}", e)),
    }
}

/// Run a long supervisor job in the background, showing `label` in the header for
/// exactly as long as it runs.
fn spawn_job<F>(app: &mut App, label: impl Into<String>, job: F)
where
    F: FnOnce(Arc<Supervisor>) + Send + 'static,
{
    *app.busy.lock().expect("busy") = Some(label.into());
    let (sup, busy) = (app.sup.clone(), app.busy.clone());
    std::thread::spawn(move || {
        job(sup);
        *busy.lock().expect("busy") = None;
    });
}

fn spawn_action(app: &mut App, verb: &str, action: fn(&Supervisor, usize)) {
    if !app.is_service(app.selected) {
        app.notify("esto es un repositorio, no un servicio");
        return;
    }
    let alias = app.label_of(app.selected);
    app.notify(format!("{} {}…", verb, alias));
    let (sup, idx) = (app.sup.clone(), app.selected);
    std::thread::spawn(move || action(&sup, idx));
}

/// Move through the rows as displayed, so navigation matches what you see.
fn move_selection(app: &mut App, delta: isize) {
    let order = if app.order.is_empty() {
        (0..app.projects()).collect::<Vec<_>>()
    } else {
        app.order.clone()
    };
    if order.is_empty() {
        return;
    }
    let here = order.iter().position(|i| *i == app.selected).unwrap_or(0);
    let n = order.len() as isize;
    let next = ((here as isize + delta) % n + n) % n;
    app.selected = order[next as usize];
    reset_output_view(app, Pane::Logs);
}

fn reset_output_view(app: &mut App, target: Pane) {
    let view = output_view_mut(app, target);
    view.scroll = 0;
    view.follow = true;
    view.selection = None;
    view.dragging = false;
}

fn toggle_mouse(app: &mut App) {
    app.mouse_on = !app.mouse_on;
    app.logs.selection = None;
    app.activity.selection = None;
    // Actually hand the mouse back to the terminal, not just ignore the events:
    // otherwise native selection and native scrollback stay broken.
    let mut out = std::io::stdout();
    let _ = if app.mouse_on {
        execute!(out, EnableMouseCapture)
    } else {
        execute!(out, DisableMouseCapture)
    };
    let on = app.mouse_on;
    app.notify(if on {
        "ratón: selección con copia automática"
    } else {
        "ratón liberado: selección y scroll del terminal"
    });
}

fn open_selected(app: &mut App) {
    if !app.is_service(app.selected) {
        app.notify("un repositorio no expone URL — `g o` lo abre en GitLab");
        return;
    }
    // Uses the configured host/port, so the front opens through its proxy instead of
    // a bare localhost that bypasses it.
    match app.sup.url_of(app.selected) {
        Some(u) => {
            open_in_os(&u);
            app.notify(format!("abriendo {}", u));
        }
        None => app.notify("este servicio no expone URL"),
    }
}

fn open_folder(app: &mut App) {
    let dir = if app.is_service(app.selected) {
        app.sup.dir_of(app.selected)
    } else {
        app.repo_of(app.selected).and_then(|r| app.git.path_of(r))
    };
    match dir {
        Some(d) => {
            open_in_os(&d.to_string_lossy());
            app.notify(format!("abriendo {}", d.display()));
        }
        None => app.notify("no sé dónde está ese proyecto"),
    }
}

/// Hand a URL or a folder to the shell. `cmd /c start` is the reliable opener on
/// Windows without pulling in a crate.
fn open_in_os(target: &str) {
    let _ = std::process::Command::new("cmd")
        .args(["/C", "start", "", target])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
}

// ─────────────────────────────────────────────────────────────────────────────
// rendering
// ─────────────────────────────────────────────────────────────────────────────

fn draw(f: &mut Frame, app: &mut App) {
    let rows = Layout::vertical([
        Constraint::Length(3), // product header
        Constraint::Min(3),    // body
        Constraint::Length(2), // command bar
    ])
    .split(f.area());

    f.render_widget(
        Block::default().style(Style::default().bg(BACKGROUND)),
        f.area(),
    );
    draw_control_header(f, app, rows[0]);
    draw_workspace(f, app, rows[1]);
    draw_command_bar(f, app, rows[2]);

    if app.typing_command {
        draw_command_composer(f, app, rows[1]);
    }

    match &app.overlay {
        Overlay::None => {}
        Overlay::Help => draw_new_help(f),
        Overlay::Confirm(c) => draw_confirm(f, app, *c),
        Overlay::Tasks(palette) => draw_task_palette(f, app, palette),
        Overlay::Memory(editor) => draw_memory_editor(f, app, editor),
    }
    if app.command_help {
        draw_new_command_help(f, app);
    }
}

/// Main layout: navigation, selected project and contextual activity. There is no
/// mode switch hidden behind tabs; every important piece of information has a stable
/// place on screen.
fn draw_workspace(f: &mut Frame, app: &mut App, area: Rect) {
    let sidebar = sidebar_width(area.width);
    let has_rail = area.width >= 104;
    let columns = if has_rail {
        Layout::horizontal([
            Constraint::Length(sidebar),
            Constraint::Min(38),
            Constraint::Length(31),
        ])
        .split(area)
    } else {
        Layout::horizontal([Constraint::Length(sidebar), Constraint::Min(30)]).split(area)
    };

    draw_project_sidebar(f, app, columns[0]);

    let center = Layout::vertical([Constraint::Length(8), Constraint::Min(4)]).split(columns[1]);
    draw_selected_project(f, app, center[0]);

    // Render activity first so the log body remains the primary mouse-selection
    // surface. Command output is still continuously visible in its own rail.
    if has_rail {
        let rail = Layout::vertical([Constraint::Length(10), Constraint::Min(4)]).split(columns[2]);
        draw_action_rail(f, app, rail[0]);
        draw_command_activity(f, app, rail[1]);
    }

    draw_live_logs(f, app, center[1]);
}

/// Wide enough for a project card, never so wide that the log gets squeezed.
fn sidebar_width(total: u16) -> u16 {
    let want = ((total as u32 * 29) / 100) as u16;
    want.clamp(24, 34).min(total.saturating_sub(10).max(1))
}

fn panel(title: &'static str) -> Block<'static> {
    Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Plain)
        .border_style(Style::default().fg(BORDER))
        .style(Style::default().bg(PANEL))
        .title(Span::styled(
            format!(" {} ", title),
            Style::default().fg(MUTED).bold(),
        ))
}

fn draw_control_header(f: &mut Frame, app: &App, area: Rect) {
    let (up, starting, attention, total) = {
        let states = app.sup.states.lock().expect("supervisor");
        (
            states
                .iter()
                .filter(|state| state.status == Status::Up)
                .count(),
            states
                .iter()
                .filter(|state| state.status == Status::Starting)
                .count(),
            states
                .iter()
                .filter(|state| matches!(state.status, Status::Failed | Status::Exited(_)))
                .count(),
            states.len(),
        )
    };
    let selected_name = app.label_of(app.selected);
    let status = if let Some((message, timestamp)) = &app.status_msg {
        if timestamp.elapsed() < Duration::from_secs(4) {
            message.clone()
        } else {
            format!("sesion {}m", app.started.elapsed().as_secs() / 60)
        }
    } else {
        format!("sesion {}m", app.started.elapsed().as_secs() / 60)
    };

    let block = Block::default()
        .borders(Borders::BOTTOM)
        .border_style(Style::default().fg(BORDER))
        .style(Style::default().bg(BACKGROUND));
    let inner = block.inner(area);
    f.render_widget(block, area);
    if inner.height == 0 {
        return;
    }

    let title = vec![
        Span::styled(" TG ", Style::default().bg(ACCENT).fg(BACKGROUND).bold()),
        Span::styled("  CONTROL CENTER", Style::default().fg(TEXT).bold()),
        Span::styled("  /  entorno local", Style::default().fg(MUTED)),
    ];
    let mut metrics = vec![
        Span::styled(format!(" {} ", up), Style::default().fg(OK).bold()),
        Span::styled("activos  ", Style::default().fg(MUTED)),
    ];
    if starting > 0 {
        metrics.extend([
            Span::styled(format!(" {} ", starting), Style::default().fg(BUSY).bold()),
            Span::styled("arrancando  ", Style::default().fg(MUTED)),
        ]);
    }
    if attention > 0 {
        metrics.extend([
            Span::styled(format!(" {} ", attention), Style::default().fg(BAD).bold()),
            Span::styled("requieren atencion  ", Style::default().fg(MUTED)),
        ]);
    }
    metrics.push(Span::styled(
        format!("{}/{} servicios", up, total),
        Style::default().fg(DIM),
    ));
    let first = spread(title, metrics, inner.width as usize);
    let second = if let Some(job) = app.busy.lock().expect("busy").clone() {
        Line::from(vec![
            Span::styled(" RUNNING ", Style::default().bg(BUSY).fg(BACKGROUND).bold()),
            Span::styled(format!(" {}", clip(&job, 70)), Style::default().fg(TEXT)),
        ])
    } else if command_is_running(app) {
        Line::from(vec![
            Span::styled(" RUNNING ", Style::default().bg(BUSY).fg(BACKGROUND).bold()),
            Span::styled(" comando CLI en curso", Style::default().fg(TEXT)),
        ])
    } else {
        Line::from(vec![
            Span::styled(" proyecto ", Style::default().fg(DIM)),
            Span::styled(clip(&selected_name, 28), Style::default().fg(ACCENT).bold()),
            Span::styled("  |  ", Style::default().fg(DIM)),
            Span::styled(clip(&status, 58), Style::default().fg(MUTED)),
        ])
    };
    f.render_widget(Paragraph::new(vec![first, second]), inner);
}

fn draw_project_sidebar(f: &mut Frame, app: &mut App, area: Rect) {
    let (order, started, services) = project_order(app);
    app.order = order.clone();
    let block = panel("PROJECTS");
    let inner = block.inner(area);
    f.render_widget(block, area);
    if inner.width < 12 || inner.height == 0 {
        return;
    }

    let states = app.sup.states.lock().expect("supervisor");
    let rows = app.git.rows.lock().expect("gitcenter");
    let mut lines = Vec::with_capacity(order.len() + 2);
    for (row_index, project_index) in order.iter().enumerate() {
        if row_index == started && started < services {
            lines.push(Line::from(Span::styled(
                "-- OPTIONAL SERVICES --",
                Style::default().fg(DIM),
            )));
        }
        if row_index == services && services < order.len() {
            lines.push(Line::from(Span::styled(
                "-- REPOSITORIES --",
                Style::default().fg(DIM),
            )));
        }

        let selected = *project_index == app.selected;
        let (glyph, glyph_color, name, status, detail) = if app.is_service(*project_index) {
            let Some(state) = states.get(*project_index) else {
                continue;
            };
            let (glyph, glyph_color) = dashboard_status_glyph(state.status);
            let detail = app
                .sup
                .heap_of(&state.svc)
                .map(|limits| format!("xmx{}m xms{}m", limits.max_mb, limits.min_mb))
                .or_else(|| state.svc.port.map(|port| format!(":{}", port)))
                .unwrap_or_else(|| "job".into());
            (
                glyph,
                glyph_color,
                state.svc.alias.to_string(),
                dashboard_status_label(state.status).to_string(),
                detail,
            )
        } else {
            let Some(repo_index) = app.repo_of(*project_index) else {
                continue;
            };
            let Some(row) = rows.get(repo_index) else {
                continue;
            };
            let detail = if row.scanned {
                clip(&row.snap.branch, 12)
            } else {
                "scanning".into()
            };
            ("#", DIM, row.entry.name.clone(), "repo".into(), detail)
        };

        let row_background = if selected { PANEL_SELECTED } else { PANEL };
        let mut line = Line::from(vec![
            Span::styled(" ", Style::default().bg(row_background)),
            Span::styled(
                if selected { ">" } else { " " },
                Style::default().fg(ACCENT).bg(row_background),
            ),
            Span::styled(
                format!(" {} ", glyph),
                Style::default().fg(glyph_color).bg(row_background).bold(),
            ),
            Span::styled(
                clip(&name, 17),
                Style::default()
                    .fg(if selected { TEXT } else { MUTED })
                    .bg(row_background)
                    .bold(),
            ),
        ]);
        let used = line.width() as usize;
        let suffix_width = inner.width.saturating_sub(used as u16 + 1) as usize;
        line.spans.push(Span::styled(
            format!(
                " {} ",
                clip(&format!("{} {}", status, detail), suffix_width)
            ),
            Style::default()
                .fg(if selected { TEXT } else { DIM })
                .bg(row_background),
        ));
        line.spans
            .push(Span::styled(" ", Style::default().bg(row_background)));
        lines.push(line);
    }

    let offset = window(
        &mut app.side_scroll,
        lines.len(),
        inner.height as usize,
        None,
    );
    let visible: Vec<Line> = lines
        .into_iter()
        .skip(offset)
        .take(inner.height as usize)
        .collect();
    f.render_widget(Paragraph::new(visible), inner);
}

fn draw_selected_project(f: &mut Frame, app: &App, area: Rect) {
    let block = panel("SELECTED PROJECT");
    let inner = block.inner(area);
    f.render_widget(block, area);
    if inner.width < 20 || inner.height < 3 {
        return;
    }

    let selected = app.selected;
    let service = {
        let states = app.sup.states.lock().expect("supervisor");
        states.get(selected).map(|state| {
            (
                state.svc,
                state.status,
                state.restarts,
                state.task_running.clone(),
                state.logs.len(),
            )
        })
    };
    let repository = app.repo_of(selected).and_then(|repository_index| {
        app.git
            .rows
            .lock()
            .expect("gitcenter")
            .get(repository_index)
            .map(|row| {
                (
                    row.entry.name.clone(),
                    row.scanned,
                    row.snap.branch.clone(),
                    repo_counts(&row.snap),
                )
            })
    });

    let mut lines = Vec::new();
    if let Some((service, status, restarts, task_running, log_count)) = service {
        let (glyph, status_color) = dashboard_status_glyph(status);
        lines.push(Line::from(vec![
            Span::styled(glyph, Style::default().fg(status_color).bold()),
            Span::styled(
                format!("  {}", service.alias),
                Style::default().fg(TEXT).bold(),
            ),
            Span::styled(
                format!("  {}", dashboard_status_label(status)),
                Style::default().fg(status_color),
            ),
            Span::styled(
                service
                    .port
                    .map(|port| format!("  :{}", port))
                    .unwrap_or_default(),
                Style::default().fg(MUTED),
            ),
        ]));
        lines.push(Line::from(Span::styled(
            clip(service.full, inner.width.saturating_sub(2) as usize),
            Style::default().fg(MUTED),
        )));
        let mut facts = Vec::new();
        if let Some(limits) = app.sup.heap_of(&service) {
            facts.push(format!(
                "JVM Xmx {} MB · Xms {} MB",
                limits.max_mb, limits.min_mb
            ));
        }
        facts.push(format!("{} log lines", log_count));
        if restarts > 0 {
            facts.push(format!("{} restarts", restarts));
        }
        if let Some(task) = task_running {
            facts.push(format!("task: {}", task));
        }
        lines.push(Line::from(Span::styled(
            facts.join("  |  "),
            Style::default().fg(BUSY),
        )));
    } else if let Some((name, scanned, branch, counts)) = repository {
        let clean = counts.is_empty();
        lines.extend([
            Line::from(vec![
                Span::styled("#", Style::default().fg(DIM).bold()),
                Span::styled(format!("  {}", name), Style::default().fg(TEXT).bold()),
                Span::styled("  repository only", Style::default().fg(MUTED)),
            ]),
            Line::from(Span::styled(
                if scanned {
                    format!("branch: {}", branch)
                } else {
                    "branch: scanning".into()
                },
                Style::default().fg(ACCENT),
            )),
            Line::from(Span::styled(
                if counts.is_empty() {
                    "working tree clean".to_string()
                } else {
                    counts
                },
                Style::default().fg(if clean { OK } else { BUSY }),
            )),
        ]);
    } else {
        lines.push(Line::from(Span::styled(
            "No project selected",
            Style::default().fg(MUTED),
        )));
    }
    lines.push(Line::from(Span::styled(
        "a start  r restart  s stop  b build  o url  e folder",
        Style::default().fg(DIM),
    )));
    f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: true }), inner);
}

fn draw_action_rail(f: &mut Frame, app: &App, area: Rect) {
    let block = panel("COMMAND CENTER");
    let inner = block.inner(area);
    f.render_widget(block, area);
    if inner.width < 16 || inner.height < 3 {
        return;
    }
    let task_count = if app.is_service(app.selected) {
        app.sup.tasks_for(app.selected).len()
    } else {
        0
    };
    let task_state = {
        let states = app.sup.states.lock().expect("supervisor");
        states
            .get(app.selected)
            .and_then(|state| state.task_running.clone())
    };
    let task_description = match task_state.as_deref() {
        Some(task) => format!("task running: {}", clip(task, 20)),
        None if task_count > 0 => format!("task launcher ({} ready)", task_count),
        None => "task launcher (none configured)".into(),
    };
    let lines = vec![
        Line::from(vec![
            Span::styled(":", Style::default().fg(ACCENT).bold()),
            Span::styled("  run any tg command", Style::default().fg(TEXT)),
        ]),
        Line::from(vec![
            Span::styled("?", Style::default().fg(ACCENT).bold()),
            Span::styled("  keyboard and CLI help", Style::default().fg(MUTED)),
        ]),
        Line::from(vec![
            Span::styled("t", Style::default().fg(ACCENT).bold()),
            Span::styled(
                format!("  {}", task_description),
                Style::default().fg(if task_state.is_some() { BUSY } else { MUTED }),
            ),
        ]),
        Line::from(vec![
            Span::styled("T", Style::default().fg(ACCENT).bold()),
            Span::styled("  ejecutar tenant", Style::default().fg(MUTED)),
        ]),
        Line::from(vec![
            Span::styled("H", Style::default().fg(BAD).bold()),
            Span::styled("  reinicio hard · BOM + target", Style::default().fg(MUTED)),
        ]),
        Line::from(Span::styled(
            "Commands stay inside this panel.",
            Style::default().fg(DIM),
        )),
    ];
    f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: true }), inner);
}

fn draw_live_logs(f: &mut Frame, app: &mut App, area: Rect) {
    let Some(state_index) = app.is_service(app.selected).then_some(app.selected) else {
        let block = panel("LIVE OUTPUT");
        let inner = block.inner(area);
        f.render_widget(block, area);
        f.render_widget(
            Paragraph::new(vec![
                Line::from(Span::styled(
                    "This project has no service log.",
                    Style::default().fg(MUTED),
                )),
                Line::from(""),
                Line::from(Span::styled(
                    ": status --repos <repo>",
                    Style::default().fg(ACCENT),
                )),
                Line::from(Span::styled(
                    "Use : to run repository commands.",
                    Style::default().fg(DIM),
                )),
            ]),
            inner,
        );
        return;
    };
    let states_handle = Arc::clone(&app.sup.states);
    let states = states_handle.lock().expect("supervisor");
    let Some(state) = states.get(state_index) else {
        return;
    };
    app.pane = Pane::Logs;
    let (glyph, color) = dashboard_status_glyph(state.status);
    let mut title = vec![
        Span::styled(format!(" {} ", glyph), Style::default().fg(color).bold()),
        Span::styled("LIVE OUTPUT", Style::default().fg(TEXT).bold()),
        Span::styled(
            format!("  {}  |  {} lines", state.svc.alias, state.logs.len()),
            Style::default().fg(MUTED),
        ),
    ];
    if let Some(filter) = &app.logs.filter {
        title.push(Span::styled(
            format!("  filter:{}", filter),
            Style::default().fg(BUSY),
        ));
    }
    if !app.logs.follow {
        title.push(Span::styled("  paused", Style::default().fg(BUSY)));
    }
    render_buffer(
        f,
        app,
        Pane::Logs,
        area,
        &state.logs,
        state.dropped,
        state_index,
        Line::from(title),
    );
}

fn draw_command_activity(f: &mut Frame, app: &mut App, area: Rect) {
    let session = app.command_session.clone();
    let command_idle = {
        let output = session.lock().expect("command session");
        output.current.is_none() && !output.running
    };
    if command_idle && app.is_service(app.selected) {
        let states_handle = Arc::clone(&app.sup.states);
        let states = states_handle.lock().expect("supervisor");
        if let Some(state) = states.get(app.selected) {
            if !state.task_log.is_empty() {
                app.pane = Pane::Tasks;
                app.activity_kind = Pane::Tasks;
                let title = Line::from(vec![
                    Span::styled(" TASK ACTIVITY", Style::default().fg(TEXT).bold()),
                    Span::styled(format!("  {}", state.svc.alias), Style::default().fg(MUTED)),
                ]);
                render_buffer(
                    f,
                    app,
                    Pane::Tasks,
                    area,
                    &state.task_log,
                    state.task_dropped,
                    20_000usize.saturating_add(state.task_log.len()),
                    title,
                );
                return;
            }
        }
    }
    let output = session.lock().expect("command session");
    let (status, color) = if output.running {
        ("running", BUSY)
    } else if output.exit_code == Some(0) {
        ("success", OK)
    } else if output.exit_code.is_some() {
        ("failed", BAD)
    } else {
        ("ready", MUTED)
    };
    app.pane = Pane::Commands;
    app.activity_kind = Pane::Commands;
    let command = output.current.as_deref().unwrap_or("No commands yet");
    let title = Line::from(vec![
        Span::styled(" ACTIVITY", Style::default().fg(TEXT).bold()),
        Span::styled(format!("  {}", status), Style::default().fg(color)),
        Span::styled(
            format!("  {}", clip(command, 24)),
            Style::default().fg(MUTED),
        ),
    ]);
    render_buffer(
        f,
        app,
        Pane::Commands,
        area,
        &output.lines,
        output.dropped,
        30_000usize.saturating_add(output.generation as usize),
        title,
    );
}

fn dashboard_status_glyph(status: Status) -> (&'static str, Color) {
    match status {
        Status::Up => ("*", OK),
        Status::Starting => ("o", BUSY),
        Status::Idle | Status::Stopped => ("-", DIM),
        Status::Exited(_) | Status::Failed => ("!", BAD),
    }
}

fn dashboard_status_label(status: Status) -> &'static str {
    match status {
        Status::Up => "active",
        Status::Starting => "starting",
        Status::Idle => "idle",
        Status::Stopped => "stopped",
        Status::Exited(_) => "exited",
        Status::Failed => "failed",
    }
}

fn draw_command_bar(f: &mut Frame, app: &App, area: Rect) {
    let block = Block::default()
        .borders(Borders::TOP)
        .border_style(Style::default().fg(BORDER))
        .style(Style::default().bg(BACKGROUND));
    let inner = block.inner(area);
    f.render_widget(block, area);
    if inner.height == 0 {
        return;
    }

    let line = if app.typing_command {
        Line::from(vec![
            Span::styled(" tg > ", Style::default().fg(ACCENT).bold()),
            Span::styled(
                command_cursor_text(&app.command_input, app.command_cursor),
                Style::default().fg(TEXT).bold(),
            ),
        ])
    } else if app.typing_filter {
        Line::from(vec![
            Span::styled(" filter /", Style::default().fg(BUSY).bold()),
            Span::styled(
                app.logs.filter.as_deref().unwrap_or_default(),
                Style::default().fg(TEXT),
            ),
            Span::styled("  enter apply  esc cancel", Style::default().fg(DIM)),
        ])
    } else {
        Line::from(vec![
            Span::styled(" : ", Style::default().fg(ACCENT).bold()),
            Span::styled("CLI command", Style::default().fg(TEXT)),
            Span::styled(
                "    ? help    t tasks    T tenant    H reset    / filter    q quit",
                Style::default().fg(DIM),
            ),
        ])
    };
    f.render_widget(Paragraph::new(line), inner);
}

/// Command entry is a bottom sheet instead of a large centred modal. The project
/// list and selected-service context remain visible while the user writes normally.
fn draw_command_composer(f: &mut Frame, app: &App, workspace: Rect) {
    let suggestion_count = app.command_suggestions.len().min(7);
    let height = (suggestion_count as u16 + 4)
        .min(workspace.height.saturating_sub(1))
        .max(4);
    let width = workspace.width.saturating_sub(4).min(100);
    let area = Rect {
        x: workspace.x + (workspace.width.saturating_sub(width)) / 2,
        y: workspace.y + workspace.height.saturating_sub(height),
        width,
        height,
    };
    f.render_widget(Clear, area);
    let mut lines = vec![Line::from(vec![
        Span::styled("tg > ", Style::default().fg(ACCENT).bold()),
        Span::styled(
            command_cursor_text(&app.command_input, app.command_cursor),
            Style::default().fg(TEXT).bold(),
        ),
    ])];
    for (index, suggestion) in app.command_suggestions.iter().take(7).enumerate() {
        let selected = index == app.command_selected;
        lines.push(Line::from(vec![
            Span::styled(
                if selected { "  > " } else { "    " },
                Style::default().fg(ACCENT),
            ),
            Span::styled(
                format!("{:<20}", clip(&suggestion.label, 20)),
                Style::default()
                    .fg(if selected { TEXT } else { MUTED })
                    .bold(),
            ),
            Span::styled(clip(&suggestion.description, 54), Style::default().fg(DIM)),
        ]));
    }
    if suggestion_count == 0 {
        lines.push(Line::from(Span::styled(
            "  type a command or ? for help",
            Style::default().fg(DIM),
        )));
    }
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Plain)
        .border_style(Style::default().fg(ACCENT))
        .style(Style::default().bg(PANEL))
        .title(Line::from(vec![
            Span::styled(" COMMAND PALETTE ", Style::default().fg(ACCENT).bold()),
            Span::styled(
                "tab complete  enter run  esc close",
                Style::default().fg(DIM),
            ),
        ]));
    f.render_widget(Paragraph::new(lines).block(block), area);
}

fn draw_new_help(f: &mut Frame) {
    let row = |key: &'static str, description: &'static str| {
        Line::from(vec![
            Span::raw("   "),
            Span::styled(format!("{:<14}", key), Style::default().fg(ACCENT).bold()),
            Span::styled(description, Style::default().fg(TEXT)),
        ])
    };
    let section = |title: &'static str| {
        Line::from(Span::styled(
            format!("  {}", title),
            Style::default().fg(TEXT).bold(),
        ))
    };
    let lines = vec![
        section("PROJECTS"),
        row("up / down", "move through the project list"),
        row("a  r  s", "start, restart or stop selected service"),
        row("b", "build selected service"),
        row("t", "open the task launcher"),
        row("T", "run svc-tenant in the command activity pane"),
        row("H", "hard reset: stop, delete targets and rebuild BOM"),
        row("m", "edit JVM memory per backend service"),
        row("M", "toggle terminal mouse capture"),
        row("o  e", "open URL or project folder"),
        Line::from(""),
        section("COMMAND CENTER"),
        row(":", "write and run any tg command in the panel"),
        row("tab", "complete command, subcommand or flag"),
        row("?  F1", "show exact help for the current CLI command"),
        row("ctrl+n/p", "cycle command suggestions"),
        row("ctrl+c / x", "stop a command without leaving the dashboard"),
        Line::from(""),
        section("OUTPUT"),
        row("drag", "select and copy visible log lines"),
        row("y", "copy selected project output"),
        row("/  f", "filter or follow live logs"),
        row("wheel", "scroll the live output"),
        row("q  Esc", "exit after confirmation"),
    ];
    let area = centered(82, (lines.len() as u16 + 2).min(f.area().height), f.area());
    f.render_widget(Clear, area);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Plain)
        .border_style(Style::default().fg(ACCENT))
        .style(Style::default().bg(PANEL))
        .title(Line::from(vec![
            Span::styled(" HELP ", Style::default().fg(ACCENT).bold()),
            Span::styled("press any key to close", Style::default().fg(DIM)),
        ]));
    f.render_widget(Paragraph::new(lines).block(block), area);
}

fn draw_new_command_help(f: &mut Frame, app: &App) {
    let help_text = crate::ui::command::help(&app.command_input);
    let lines: Vec<Line> = help_text
        .lines()
        .map(|line| Line::from(Span::styled(line, Style::default().fg(TEXT))))
        .collect();
    let area = centered(
        f.area().width.saturating_sub(8).min(112),
        f.area().height.saturating_sub(4),
        f.area(),
    );
    f.render_widget(Clear, area);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Plain)
        .border_style(Style::default().fg(ACCENT))
        .style(Style::default().bg(PANEL))
        .title(Line::from(vec![
            Span::styled(" CLI HELP ", Style::default().fg(ACCENT).bold()),
            Span::styled("up/down scroll  esc close", Style::default().fg(DIM)),
        ]));
    let inner = block.inner(area);
    f.render_widget(block, area);
    f.render_widget(
        Paragraph::new(lines)
            .scroll((app.command_help_scroll as u16, 0))
            .wrap(Wrap { trim: false }),
        inner,
    );
}

/// Keep the selected block visible inside a `height`-line viewport, remembering
/// where the user scrolled to otherwise.
fn window(scroll: &mut usize, total: usize, height: usize, sel: Option<(usize, usize)>) -> usize {
    let max = total.saturating_sub(height);
    let mut off = (*scroll).min(max);
    if let Some((start, len)) = sel {
        if start < off {
            off = start;
        }
        if start + len > off + height {
            off = (start + len).saturating_sub(height);
        }
    }
    *scroll = off;
    off
}

/// A line with `left` pinned to the left edge and `right` to the right one.
fn spread<'a>(left: Vec<Span<'a>>, right: Vec<Span<'a>>, width: usize) -> Line<'a> {
    let lw: usize = left.iter().map(|s| s.content.chars().count()).sum();
    let rw: usize = right.iter().map(|s| s.content.chars().count()).sum();
    let gap = width.saturating_sub(lw + rw);
    let mut spans = left;
    spans.push(Span::raw(" ".repeat(gap)));
    spans.extend(right);
    Line::from(spans)
}

/// Cut a string to `max` display columns, with an ellipsis when it does not fit.
fn clip(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    if max <= 1 {
        return "…".to_string();
    }
    let mut out: String = text.chars().take(max - 1).collect();
    out.push('…');
    out
}

#[cfg(any())]
fn draw_header(f: &mut Frame, app: &App, area: Rect) {
    let (up, starting, bad, total) = {
        let s = app.sup.states.lock().expect("supervisor");
        (
            s.iter().filter(|x| x.status == Status::Up).count(),
            s.iter().filter(|x| x.status == Status::Starting).count(),
            s.iter()
                .filter(|x| matches!(x.status, Status::Failed | Status::Exited(_)))
                .count(),
            s.len(),
        )
    };

    let mut left = vec![
        Span::styled(" tg ", Style::new().bg(ACCENT).fg(Color::Black).bold()),
        Span::raw(" "),
        Span::styled(format!("{}", up), Style::new().fg(OK).bold()),
        Span::styled(format!("/{} listos", total), Style::new().fg(DIM)),
    ];
    if starting > 0 {
        left.push(Span::styled(
            format!("  ◐ {}", starting),
            Style::new().fg(BUSY),
        ));
    }
    if bad > 0 {
        left.push(Span::styled(format!("  ✗ {}", bad), Style::new().fg(BAD)));
    }

    // The right side is either a running job, the filter being typed, or the last
    // action; it falls back to how long the session has been up.
    let elapsed = app.started.elapsed().as_secs();
    let clock = format!("{}m{:02}s ", elapsed / 60, elapsed % 60);
    let job = app.busy.lock().expect("busy").clone();
    let command_running = command_is_running(app);
    let right: Vec<Span> = if let Some(job) = &job {
        vec![Span::styled(
            format!(" ⣿ {} ", job),
            Style::new().bg(BUSY).fg(Color::Black).bold(),
        )]
    } else if app.typing_filter {
        vec![Span::styled(
            format!(" /{}▏", app.filter.clone().unwrap_or_default()),
            Style::new().bg(BUSY).fg(Color::Black),
        )]
    } else if command_running {
        vec![Span::styled(
            " › comando en curso · ctrl+c detener ",
            Style::new().bg(ACCENT).fg(Color::Black).bold(),
        )]
    } else if let Some((msg, at)) = &app.status_msg {
        if at.elapsed() < Duration::from_secs(4) {
            vec![Span::styled(format!("{} ", msg), Style::new().fg(ACCENT))]
        } else {
            vec![Span::styled(clock, Style::new().fg(DIM))]
        }
    } else {
        vec![Span::styled(clock, Style::new().fg(DIM))]
    };

    f.render_widget(spread(left, right, area.width as usize), area);
}

// ── the project list ─────────────────────────────────────────────────────────

/// Display order and the two group boundaries.
///
/// Anything started (running, or dead and needing attention) goes on top; what was
/// never launched or was deliberately stopped sinks below a divider so it stops
/// getting in the way of navigation; repos with no service come last.
fn project_order(app: &App) -> (Vec<usize>, usize, usize) {
    let states = app.sup.states.lock().expect("supervisor");
    let mut top = Vec::new();
    let mut bottom = Vec::new();
    for (i, st) in states.iter().enumerate() {
        let attention = matches!(st.status, Status::Failed | Status::Exited(_));
        if st.status.is_running() || attention {
            top.push(i);
        } else {
            bottom.push(i);
        }
    }
    drop(states);

    let started = top.len();
    top.extend(bottom);
    let services = top.len();
    top.extend(services..services + app.repo_only.len());
    (top, started, services)
}

#[cfg(any())]
fn status_glyph(status: Status) -> (&'static str, Color) {
    match status {
        Status::Up => ("●", OK),
        Status::Starting => ("◐", BUSY),
        Status::Idle => ("·", DIM),
        Status::Stopped => ("■", DIM),
        Status::Exited(_) => ("▲", BAD),
        Status::Failed => ("✗", BAD),
    }
}

#[cfg(any())]
fn draw_projects(f: &mut Frame, app: &mut App, area: Rect) {
    let (order, started, services) = project_order(app);
    app.order = order.clone();

    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(DIM))
        .title(Line::from(vec![
            Span::styled(" proyectos ", Style::new().fg(Color::Gray).bold()),
            Span::styled(
                format!("{}/{} activos ", started, app.n_services),
                Style::new().fg(DIM),
            ),
        ]));
    let inner = block.inner(area);
    f.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    // Cards need room; below that the compact list is the honest choice.
    let roomy = app.roomy && inner.height >= 8 && inner.width >= 26;
    let w = inner.width as usize;

    let divider = |label: &str| {
        Line::from(Span::styled(
            format!(
                "─ {} {}",
                label,
                "─".repeat(w.saturating_sub(label.chars().count() + 3))
            ),
            Style::new().fg(DIM),
        ))
    };

    let sup = app.sup.clone();
    let git = app.git.clone();
    let states = sup.states.lock().expect("supervisor");
    let rows = git.rows.lock().expect("gitcenter");

    let mut lines: Vec<Line> = Vec::with_capacity(order.len() * 2 + 2);
    let mut sel_at: Option<(usize, usize)> = None;

    for (row, idx) in order.iter().enumerate() {
        // Quiet dividers instead of leaving the eye to work the groups out.
        if row == started && started < services {
            lines.push(divider("sin arrancar"));
        }
        if row == services && services < order.len() {
            lines.push(divider("solo repositorio"));
        }

        let is_sel = *idx == app.selected;
        let bar = if is_sel { "▎" } else { " " };
        let start = lines.len();
        let repo = app.repo_of(*idx).and_then(|r| rows.get(r));

        // ── the runtime half ──
        let (dot, colour, running, name, port, facts, task) = if app.is_service(*idx) {
            let Some(st) = states.get(*idx) else { continue };
            let (dot, colour) = status_glyph(st.status);
            let detail = match st.status {
                Status::Up => st
                    .ready_after
                    .map(|d| format!("{:.0}s", d.as_secs_f64()))
                    .unwrap_or_default(),
                Status::Starting => st
                    .uptime()
                    .map(|d| format!("{}s…", d.as_secs()))
                    .unwrap_or_default(),
                Status::Exited(c) => format!("exit {}", c),
                _ => String::new(),
            };
            let mut facts = vec![st.status.label().to_string()];
            if !detail.is_empty() {
                facts.push(detail);
            }
            if st.restarts > 0 {
                facts.push(format!("{}×", st.restarts));
            }
            (
                dot,
                colour,
                st.status.is_running(),
                st.svc.alias.to_string(),
                st.svc.port.map(|p| format!(":{}", p)).unwrap_or_default(),
                facts,
                st.task_running.clone(),
            )
        } else {
            let name = repo.map(|r| r.entry.name.clone()).unwrap_or_default();
            (
                "◇",
                DIM,
                false,
                name,
                String::new(),
                vec!["repositorio".to_string()],
                None,
            )
        };

        // ── the git half ──
        let counts = repo.map(|r| repo_counts(&r.snap)).unwrap_or_default();
        let branch_bad = repo.map(|r| r.snap.error.is_some()).unwrap_or(false);
        let branch = match repo {
            Some(r) if r.snap.error.is_some() => r.snap.error.clone().unwrap_or_default(),
            Some(r) if !r.scanned => "leyendo…".to_string(),
            Some(r) => r.snap.branch.clone(),
            None => String::new(),
        };
        let name_style = match (is_sel, running) {
            (true, _) => Style::new().fg(Color::White).bold(),
            (false, true) => Style::new().fg(Color::Gray),
            (false, false) => Style::new().fg(DIM),
        };
        let facts_style = match dot {
            "▲" | "✗" => Style::new().fg(BAD),
            "◐" => Style::new().fg(BUSY),
            _ => Style::new().fg(DIM),
        };

        if roomy {
            // Line 1 — who it is, what git is holding, and where it listens. Both
            // fit: the counts are a handful of characters and the port is five.
            let mut right: Vec<Span> = Vec::new();
            if !counts.is_empty() {
                right.push(Span::styled(clip(&counts, 14), Style::new().fg(BUSY)));
            }
            if !port.is_empty() {
                right.push(Span::styled(format!("  {}", port), Style::new().fg(DIM)));
            }
            if !right.is_empty() {
                right.push(Span::raw(" "));
            }
            let right_w: usize = right.iter().map(|s| s.content.chars().count()).sum();
            lines.push(spread(
                vec![
                    Span::styled(bar, Style::new().fg(ACCENT)),
                    Span::styled(format!("{} ", dot), Style::new().fg(colour)),
                    Span::styled(
                        clip(&name, w.saturating_sub(right_w + 4).max(4)),
                        name_style,
                    ),
                ],
                right,
                w,
            ));

            // Line 2 — the running state and the branch: one story per project.
            let right: Vec<Span> = match &task {
                Some(t) => vec![Span::styled(
                    format!("⣿ {} ", clip(t, 9)),
                    Style::new().fg(BUSY),
                )],
                None => vec![],
            };
            let right_w: usize = right.iter().map(|s| s.content.chars().count()).sum();

            let state = clip(&facts.join(" · "), w.saturating_sub(right_w + 5).max(3));
            let mut left = vec![Span::raw("   "), Span::styled(state.clone(), facts_style)];
            let room = w.saturating_sub(right_w + state.chars().count() + 4);
            if !branch.is_empty() && room >= 6 {
                left.push(Span::styled(" · ", Style::new().fg(DIM)));
                left.push(Span::styled(
                    clip(&branch, room.saturating_sub(3)),
                    Style::new().fg(if branch_bad { BAD } else { ACCENT }),
                ));
            }
            lines.push(spread(left, right, w));
        } else {
            let mark = if task.is_some() { "⣿" } else { " " };
            let tail = if !counts.is_empty() {
                counts.clone()
            } else if !branch.is_empty() {
                branch.clone()
            } else {
                port.clone()
            };
            lines.push(spread(
                vec![
                    Span::styled(bar, Style::new().fg(ACCENT)),
                    Span::styled(format!("{} ", dot), Style::new().fg(colour)),
                    Span::styled(clip(&name, w.saturating_sub(18).max(4)), name_style),
                ],
                vec![
                    Span::styled(mark, Style::new().fg(BUSY)),
                    Span::styled(format!(" {} ", clip(&tail, 13)), Style::new().fg(DIM)),
                ],
                w,
            ));
        }

        if is_sel {
            sel_at = Some((start, lines.len() - start));
        }
    }
    drop(rows);
    drop(states);

    let height = inner.height as usize;
    let total = lines.len();
    let off = window(&mut app.side_scroll, total, height, sel_at);
    let shown: Vec<Line> = lines.into_iter().skip(off).take(height).collect();
    f.render_widget(Paragraph::new(shown), inner);

    if total > height {
        let mut sb = ScrollbarState::new(total).position(off);
        f.render_stateful_widget(
            Scrollbar::new(ScrollbarOrientation::VerticalRight)
                .begin_symbol(None)
                .end_symbol(None)
                .thumb_style(Style::new().fg(DIM)),
            area,
            &mut sb,
        );
    }
}

/// What a repo is holding, compressed enough to sit in the right-hand column:
/// `↑2 ↓1 ✎3 +1`. The help screen carries the legend.
fn repo_counts(snap: &crate::modules::git::Snapshot) -> String {
    if snap.error.is_some() {
        return String::new();
    }
    let mut parts: Vec<String> = Vec::new();
    if snap.ahead > 0 {
        parts.push(format!("ahead:{}", snap.ahead));
    }
    if snap.behind > 0 {
        parts.push(format!("behind:{}", snap.behind));
    }
    if snap.conflicted > 0 {
        parts.push(format!("!{}", snap.conflicted));
    }
    let changed = snap.staged + snap.unstaged;
    if changed > 0 {
        parts.push(format!("changed:{}", changed));
    }
    if snap.untracked > 0 {
        parts.push(format!("new:{}", snap.untracked));
    }
    parts.join(" ")
}

// ── the output pane ──────────────────────────────────────────────────────────

#[cfg(any())]
fn draw_output(f: &mut Frame, app: &mut App, area: Rect) {
    if app.pane == Pane::Commands {
        draw_command_output(f, app, area);
    } else if !app.is_service(app.selected) {
        draw_repository_output(f, app, area);
    } else {
        draw_service_output(f, app, area);
    }
}

/// The right pane is a unified workspace: service logs, tasks and command output.
#[cfg(any())]
fn stream_tabs<'a>(app: &App) -> Vec<Span<'a>> {
    let mut spans = Vec::new();
    for (i, pane) in [Pane::Logs, Pane::Tasks, Pane::Commands].iter().enumerate() {
        if i > 0 {
            spans.push(Span::styled("·", Style::new().fg(DIM)));
        }
        spans.push(Span::styled(
            format!(" {} ", pane.label()),
            if *pane == app.pane {
                Style::new().fg(Color::Black).bg(ACCENT).bold()
            } else if pane_usable(app, *pane) {
                Style::new().fg(DIM)
            } else {
                Style::new().fg(Color::Black)
            },
        ));
    }
    spans
}

#[cfg(any())]
fn draw_service_output(f: &mut Frame, app: &mut App, area: Rect) {
    let sup = app.sup.clone();
    let states = sup.states.lock().expect("supervisor");
    let Some(st) = states.get(app.selected) else {
        return;
    };

    let tasks_pane = app.pane == Pane::Tasks;
    let buffer = if tasks_pane { &st.task_log } else { &st.logs };
    let dropped = if tasks_pane {
        st.task_dropped
    } else {
        st.dropped
    };
    let source = app.selected + if tasks_pane { 10_000 } else { 0 };

    let (dot, colour) = status_glyph(st.status);
    let mut spans = vec![
        Span::raw(" "),
        Span::styled(dot, Style::new().fg(colour)),
        Span::styled(
            format!(" {} ", st.svc.alias),
            Style::new().fg(Color::White).bold(),
        ),
    ];
    spans.extend(stream_tabs(app));

    let mut extras: Vec<String> = Vec::new();
    if tasks_pane {
        if let Some(t) = &st.task_running {
            extras.push(format!("⣿ {}", t));
        }
    } else {
        extras.push(st.status.label().to_string());
    }
    // So you can confirm the per-service memory actually took effect. Uses the service
    // we already hold, never a lookup that would lock the state mutex again — this
    // function runs with that lock held.
    if let Some(h) = app.sup.heap_of(&st.svc) {
        extras.push(format!("{}MB", h.max_mb));
    }
    if st.restarts > 0 {
        extras.push(format!("{}× reinicio", st.restarts));
    }
    if dropped > 0 {
        extras.push(format!("{} antiguas fuera", dropped));
    }
    extras.extend(view_extras(app));
    spans.push(Span::styled(
        format!(" {} ", extras.join(" · ")),
        Style::new().fg(DIM),
    ));

    render_buffer(f, app, area, buffer, dropped, source, Line::from(spans));
}

#[cfg(any())]
fn draw_command_output(f: &mut Frame, app: &mut App, area: Rect) {
    let session = app.command_session.clone();
    let output = session.lock().expect("command session");
    let (status, status_style) = if output.running {
        ("ejecutando", BUSY)
    } else if output.exit_code == Some(0) {
        ("completado", OK)
    } else if output.exit_code.is_some() {
        ("falló", BAD)
    } else {
        ("listo", DIM)
    };
    let command = output.current.as_deref().unwrap_or("aún no hay comandos");
    let mut title = vec![
        Span::raw(" "),
        Span::styled("› ", Style::new().fg(ACCENT).bold()),
        Span::styled(clip(command, 48), Style::new().fg(Color::White).bold()),
        Span::styled(format!(" · {} ", status), Style::new().fg(status_style)),
    ];
    if output.running {
        if let Some(started) = output.started_at {
            title.push(Span::styled(
                format!("{}s", started.elapsed().as_secs()),
                Style::new().fg(DIM),
            ));
        }
    }
    title.extend(stream_tabs(app));
    render_buffer(
        f,
        app,
        area,
        &output.lines,
        output.dropped,
        30_000usize.saturating_add(output.generation as usize),
        Line::from(title),
    );
}

#[cfg(any())]
fn draw_repository_output(f: &mut Frame, app: &App, area: Rect) {
    let Some(repository_index) = app.repo_of(app.selected) else {
        f.render_widget(
            Paragraph::new("No hay salida para este proyecto.")
                .block(Block::default().borders(Borders::ALL).title(" proyecto ")),
            area,
        );
        return;
    };

    let (name, branch, details) = {
        let rows = app.git.rows.lock().expect("gitcenter");
        let Some(row) = rows.get(repository_index) else {
            return;
        };
        (
            row.entry.name.clone(),
            if row.scanned {
                row.snap.branch.clone()
            } else {
                "leyendo…".to_string()
            },
            repo_counts(&row.snap),
        )
    };

    let mut lines = vec![
        Line::from(Span::styled(
            "Este proyecto es un repositorio sin servicio asociado.",
            Style::new().fg(Color::Gray),
        )),
        Line::from(""),
        Line::from(vec![
            Span::styled("repo  ", Style::new().fg(DIM)),
            Span::styled(&name, Style::new().fg(Color::White).bold()),
        ]),
        Line::from(vec![
            Span::styled("rama  ", Style::new().fg(DIM)),
            Span::styled(branch, Style::new().fg(ACCENT)),
        ]),
    ];
    if !details.is_empty() {
        lines.push(Line::from(vec![
            Span::styled("estado ", Style::new().fg(DIM)),
            Span::styled(details, Style::new().fg(BUSY)),
        ]));
    }
    lines.extend([
        Line::from(""),
        Line::from(Span::styled(
            ": status --repos <repo>   ejecutar un comando del CLI",
            Style::new().fg(ACCENT),
        )),
        Line::from(Span::styled(
            ": git --repos <repo> status   consultar Git sin atajos",
            Style::new().fg(DIM),
        )),
    ]);

    f.render_widget(
        Paragraph::new(lines).wrap(Wrap { trim: true }).block(
            Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::new().fg(DIM))
                .title(Line::from(vec![
                    Span::raw(" "),
                    Span::styled(format!("{} ", name), Style::new().fg(Color::White).bold()),
                    Span::styled("· comandos", Style::new().fg(DIM)),
                ])),
        ),
        area,
    );
}

/// Title fragments that depend on how the pane is being read rather than on what it
/// is showing.
#[cfg(any())]
fn view_extras(app: &App) -> Vec<String> {
    let mut extras = Vec::new();
    if let Some(f) = &app.filter {
        extras.push(format!("«{}» {} líneas", f, app.body.filtered.len()));
    }
    if !app.follow {
        extras.push("scroll".into());
    }
    if app.sel.is_some() {
        extras.push("suelta para copiar".into());
    }
    extras
}

/// Draw one bounded buffer into the right pane, with the filter, the selection and
/// the scrollbar. Borrowed rendering: no per-line `String` is created to draw a frame.
fn render_buffer(
    f: &mut Frame,
    app: &mut App,
    target: Pane,
    area: Rect,
    buffer: &std::collections::VecDeque<String>,
    dropped: u64,
    source: usize,
    title: Line,
) {
    let view = output_view_mut(app, target);
    // Rebuild the filtered index list only when something it depends on changed.
    let key = (source, view.filter.clone(), buffer.len(), dropped);
    if view.key != key {
        view.filtered.clear();
        match &view.filter {
            None => view.filtered.extend(0..buffer.len()),
            Some(f) => {
                let needle = f.to_lowercase();
                for (i, l) in buffer.iter().enumerate() {
                    if l.to_lowercase().contains(&needle) {
                        view.filtered.push(i);
                    }
                }
            }
        }
        view.key = key;
    }

    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Plain)
        .border_style(Style::default().fg(BORDER))
        .style(Style::default().bg(PANEL))
        .title(title);
    let inner = block.inner(area);

    let total = view.filtered.len();
    let height = inner.height.max(1) as usize;
    let max_scroll = total.saturating_sub(height);
    let scroll = view.scroll.min(max_scroll);
    let end = total.saturating_sub(scroll);
    let start = end.saturating_sub(height);

    let sel_range = view
        .selection
        .map(|(a, b)| if a <= b { (a, b) } else { (b, a) });

    view.on_screen.clear();
    let mut lines: Vec<Line> = Vec::with_capacity(end - start);
    for abs in &view.filtered[start..end] {
        view.on_screen.push(*abs);
        let text: &str = &buffer[*abs];
        let mut style = level_style(text);
        if sel_range
            .map(|(lo, hi)| *abs >= lo && *abs <= hi)
            .unwrap_or(false)
        {
            style = style.bg(ACCENT).fg(BACKGROUND).bold();
        }
        lines.push(Line::from(Span::styled(text, style)));
    }
    view.body = inner;

    f.render_widget(block, area);
    f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);

    // Scrollbar only when there is something to scroll.
    if total > height {
        let mut sb = ScrollbarState::new(total).position(start);
        f.render_stateful_widget(
            Scrollbar::new(ScrollbarOrientation::VerticalRight)
                .begin_symbol(None)
                .end_symbol(None)
                .thumb_style(Style::new().fg(DIM)),
            area,
            &mut sb,
        );
    }
}

/// Cheap output colouring: level keywords only, no allocation.
fn level_style(line: &str) -> Style {
    if line.starts_with("!!") {
        Style::new().fg(BAD).bold()
    } else if line.starts_with("==") {
        Style::new().fg(ACCENT)
    } else if line.contains("ERROR") || line.contains("CONFLICTO") {
        Style::new().fg(BAD)
    } else if line.contains("WARN") {
        Style::new().fg(BUSY)
    } else if line.contains("Started") || line.contains("Tomcat started") {
        Style::new().fg(OK)
    } else if line.contains("DEBUG") || line.contains("TRACE") {
        Style::new().fg(DIM)
    } else {
        Style::new().fg(Color::Gray)
    }
}

// ── footer & overlays ────────────────────────────────────────────────────────

#[cfg(any())]
fn draw_footer(f: &mut Frame, app: &App, area: Rect) {
    if app.typing_command {
        let command = format!(
            " :{}▏",
            clip(&app.command_input, area.width.saturating_sub(3) as usize)
        );
        f.render_widget(
            Paragraph::new(command).style(Style::new().fg(BACKGROUND).bg(ACCENT).bold()),
            area,
        );
        return;
    }

    let keys: &[(&str, &str)] = if app.typing_filter {
        &[("enter", "aplicar"), ("esc", "cancelar")]
    } else if let Overlay::Confirm(c) = &app.overlay {
        if c.needs_explicit() {
            &[("s", "sí"), ("otra tecla", "seguir aquí")]
        } else {
            &[("s", "confirmar"), ("esc", "cancelar")]
        }
    } else if matches!(app.overlay, Overlay::Tasks(..)) {
        &[
            ("↑↓", "elegir"),
            ("/", "buscar"),
            ("enter", "ejecutar"),
            ("esc", "cerrar"),
        ]
    } else {
        &[
            ("↑↓", "proyecto"),
            ("a", "arrancar"),
            ("r", "reiniciar"),
            ("s", "detener"),
            ("b", "build"),
            ("t", "tareas"),
            (":", "paleta CLI"),
            ("tab", "log/tareas/comandos"),
            ("/", "filtrar"),
            ("?", "más"),
            ("q", "salir"),
        ]
    };
    let accent = ACCENT;
    let mut spans = vec![Span::raw(" ")];
    for (k, d) in keys {
        spans.push(Span::styled(*k, Style::new().fg(accent).bold()));
        spans.push(Span::styled(format!(" {}   ", d), Style::new().fg(DIM)));
    }
    f.render_widget(Line::from(spans), area);
}

#[cfg(any())]
fn draw_command_palette(f: &mut Frame, app: &App) {
    let suggestion_count = app.command_suggestions.len().min(10);
    let height = (suggestion_count as u16 + 5).min(f.area().height.saturating_sub(2));
    let width = 98.min(f.area().width.saturating_sub(4));
    let area = centered(width, height, f.area());
    f.render_widget(Clear, area);

    let mut lines = vec![Line::from(vec![
        Span::styled(" › ", Style::new().fg(ACCENT).bold()),
        Span::styled(
            command_cursor_text(&app.command_input, app.command_cursor),
            Style::new().fg(Color::White).bold(),
        ),
    ])];
    for (index, suggestion) in app.command_suggestions.iter().take(10).enumerate() {
        let selected = index == app.command_selected;
        lines.push(Line::from(vec![
            Span::styled(
                if selected { "  ▎ " } else { "    " },
                Style::new().fg(ACCENT),
            ),
            Span::styled(
                format!("{:<18}", clip(&suggestion.label, 18)),
                if selected {
                    Style::new().fg(Color::White).bold()
                } else {
                    Style::new().fg(Color::Gray)
                },
            ),
            Span::styled(clip(&suggestion.description, 58), Style::new().fg(DIM)),
        ]));
    }
    lines.push(Line::from(Span::styled(
        "  enter ejecutar · tab completar · ↑↓ historial · ctrl+n/p sugerencias · ? ayuda",
        Style::new().fg(DIM),
    )));

    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(ACCENT))
        .title(Span::styled(
            " comando tg · permanece dentro del panel ",
            Style::new().fg(ACCENT).bold(),
        ));
    f.render_widget(Paragraph::new(lines).block(block), area);
}

#[cfg(any())]
fn draw_command_help(f: &mut Frame, app: &App) {
    let text = crate::ui::command::help(&app.command_input);
    let lines: Vec<Line> = text.lines().map(Line::from).collect();
    let area = centered(
        f.area().width.saturating_sub(8).min(112),
        f.area().height.saturating_sub(4),
        f.area(),
    );
    f.render_widget(Clear, area);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(ACCENT))
        .title(Line::from(vec![
            Span::styled(" ayuda CLI ", Style::new().fg(ACCENT).bold()),
            Span::styled("· ↑↓ desplazar · esc volver", Style::new().fg(DIM)),
        ]));
    let inner = block.inner(area);
    f.render_widget(block, area);
    f.render_widget(
        Paragraph::new(lines)
            .style(Style::new().fg(Color::Gray))
            .scroll((app.command_help_scroll as u16, 0))
            .wrap(Wrap { trim: false }),
        inner,
    );
}

fn draw_task_palette(f: &mut Frame, app: &App, palette: &TaskPalette) {
    let area = centered(
        f.area().width.saturating_sub(8).min(108),
        f.area().height.saturating_sub(6).min(24),
        f.area(),
    );
    f.render_widget(Clear, area);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(ACCENT))
        .title(Line::from(vec![
            Span::styled(" tareas ", Style::new().fg(ACCENT).bold()),
            Span::styled(
                "· / buscar · enter ejecutar · esc cerrar",
                Style::new().fg(DIM),
            ),
        ]));
    let inner = block.inner(area);
    f.render_widget(block, area);
    if inner.width < 10 || inner.height < 4 {
        return;
    }

    let columns =
        Layout::horizontal([Constraint::Percentage(48), Constraint::Min(20)]).split(inner);
    let visible = palette.visible_indices();
    let cursor = palette.cursor.min(visible.len().saturating_sub(1));
    let list_height = columns[0].height.saturating_sub(1) as usize;
    let offset = cursor.saturating_sub(list_height.saturating_sub(1));
    let mut list = Vec::new();
    if !palette.query.is_empty() {
        list.push(Line::from(Span::styled(
            format!("  buscar: {}", palette.query),
            Style::new().fg(BUSY),
        )));
    }
    for (visible_index, task_index) in visible
        .iter()
        .enumerate()
        .skip(offset)
        .take(list_height.saturating_sub(usize::from(!palette.query.is_empty())))
    {
        let task = &palette.items[*task_index];
        let selected = visible_index == cursor;
        list.push(Line::from(vec![
            Span::styled(
                if selected { " ▎ " } else { "   " },
                Style::new().fg(ACCENT),
            ),
            Span::styled(
                format!("{:<24}", clip(&task.name, 24)),
                if selected {
                    Style::new().fg(Color::White).bold()
                } else {
                    Style::new().fg(Color::Gray)
                },
            ),
            Span::styled(clip(&task.project, 12), Style::new().fg(DIM)),
        ]));
    }
    if visible.is_empty() {
        list.push(Line::from(Span::styled(
            "  no hay tareas para ese filtro",
            Style::new().fg(DIM),
        )));
    }
    f.render_widget(Paragraph::new(list), columns[0]);

    let detail = palette
        .selected_index()
        .and_then(|index| palette.items.get(index))
        .map(|task| task_detail(app, task))
        .unwrap_or_else(|| {
            vec![Line::from(Span::styled(
                "Selecciona una tarea",
                Style::new().fg(DIM),
            ))]
        });
    f.render_widget(
        Paragraph::new(detail)
            .block(
                Block::default()
                    .borders(Borders::LEFT)
                    .border_style(Style::new().fg(DIM))
                    .title(Span::styled(
                        " detalle ",
                        Style::new().fg(Color::White).bold(),
                    )),
            )
            .wrap(Wrap { trim: true }),
        columns[1],
    );
}

fn draw_memory_editor(f: &mut Frame, app: &App, editor: &MemoryEditor) {
    let area = centered(
        f.area().width.saturating_sub(8).min(94),
        f.area().height.saturating_sub(6).min(24),
        f.area(),
    );
    f.render_widget(Clear, area);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(ACCENT))
        .title(Line::from(vec![
            Span::styled(" memoria JVM ", Style::new().fg(ACCENT).bold()),
            Span::styled(
                "· ↑↓ servicio · tab campo · enter guardar · esc cerrar",
                Style::new().fg(DIM),
            ),
        ]));
    let inner = block.inner(area);
    f.render_widget(block, area);
    if inner.width < 30 || inner.height < 6 {
        return;
    }

    let columns =
        Layout::horizontal([Constraint::Percentage(52), Constraint::Min(30)]).split(inner);
    let list_height = columns[0].height.saturating_sub(1) as usize;
    let start = editor.cursor.saturating_sub(list_height.saturating_sub(1));
    let mut list = Vec::new();
    list.push(Line::from(Span::styled(
        " servicio                         Xmx       Xms",
        Style::new().fg(DIM).bold(),
    )));
    for (index, service) in editor
        .services
        .iter()
        .enumerate()
        .skip(start)
        .take(list_height)
    {
        let limits = app.sup.heap_for(service.alias);
        let selected = index == editor.cursor;
        list.push(Line::from(vec![
            Span::styled(
                if selected { "> " } else { "  " },
                Style::new().fg(ACCENT).bold(),
            ),
            Span::styled(
                format!("{:<29}", clip(service.alias, 29)),
                Style::new().fg(if selected { TEXT } else { MUTED }).bold(),
            ),
            Span::styled(format!("{:>6}m", limits.max_mb), Style::new().fg(ACCENT)),
            Span::styled(format!("  {:>6}m", limits.min_mb), Style::new().fg(MUTED)),
        ]));
    }
    f.render_widget(Paragraph::new(list), columns[0]);

    let Some(service) = editor.services.get(editor.cursor) else {
        return;
    };
    let field_line = |label: &'static str, value: &str, field: MemoryField| {
        let active = editor.field == field;
        Line::from(vec![
            Span::styled(
                format!("{} ", label),
                Style::new().fg(if active { ACCENT } else { MUTED }).bold(),
            ),
            Span::styled(
                format!("{} MB{}", value, if active { "|" } else { "" }),
                Style::new().fg(if active { TEXT } else { MUTED }).bold(),
            ),
        ])
    };
    let mut detail = vec![
        Line::from(Span::styled(service.alias, Style::new().fg(TEXT).bold())),
        Line::from(Span::styled(
            "Límites de la JVM para el próximo arranque",
            Style::new().fg(DIM),
        )),
        Line::from(""),
        field_line("Xmx", &editor.max_input, MemoryField::Max),
        field_line("Xms", &editor.min_input, MemoryField::Min),
        Line::from(""),
        Line::from(Span::styled(
            "Se guarda en [heap] de config.toml.",
            Style::new().fg(DIM),
        )),
        Line::from(Span::styled(
            "Reinicia el servicio para aplicar el cambio.",
            Style::new().fg(BUSY),
        )),
    ];
    if let Some(error) = &editor.error {
        detail.push(Line::from(""));
        detail.push(Line::from(Span::styled(error, Style::new().fg(BAD).bold())));
    }
    f.render_widget(
        Paragraph::new(detail)
            .block(
                Block::default()
                    .borders(Borders::LEFT)
                    .border_style(Style::new().fg(DIM))
                    .title(Span::styled(" editar ", Style::new().fg(TEXT).bold())),
            )
            .wrap(Wrap { trim: true }),
        columns[1],
    );
}

fn task_detail(app: &App, task: &crate::config::TaskDef) -> Vec<Line<'static>> {
    let (running, recent_output) = {
        let states = app.sup.states.lock().expect("supervisor");
        states
            .get(app.selected)
            .map(|state| {
                (
                    state.task_running.clone(),
                    state
                        .task_log
                        .iter()
                        .rev()
                        .take(3)
                        .cloned()
                        .collect::<Vec<_>>(),
                )
            })
            .unwrap_or_default()
    };
    let mut lines = vec![
        Line::from(Span::styled(
            task.name.clone(),
            Style::new().fg(Color::White).bold(),
        )),
        Line::from(""),
        Line::from(vec![
            Span::styled("alcance  ", Style::new().fg(DIM)),
            Span::styled(task.project.clone(), Style::new().fg(ACCENT)),
        ]),
        Line::from(Span::styled("comando", Style::new().fg(DIM))),
        Line::from(Span::styled(
            format!("$ {}", task.command),
            Style::new().fg(Color::Gray),
        )),
        Line::from(""),
        Line::from(Span::styled(
            if running.is_some() {
                "● ejecutándose"
            } else {
                "○ listo para ejecutar"
            },
            Style::new().fg(if running.is_some() { BUSY } else { OK }),
        )),
    ];
    if let Some(running) = running {
        lines.push(Line::from(Span::styled(
            format!("tarea activa: {}", running),
            Style::new().fg(BUSY),
        )));
    }
    if !recent_output.is_empty() {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "salida reciente",
            Style::new().fg(DIM),
        )));
        for line in recent_output.iter().rev() {
            lines.push(Line::from(Span::styled(clip(line, 42), level_style(line))));
        }
    }
    lines
}

fn command_cursor_text(input: &str, cursor: usize) -> String {
    let mut chars: Vec<char> = input.chars().collect();
    chars.insert(cursor.min(chars.len()), '|');
    chars.into_iter().collect()
}

/// What a confirmation says. Built here rather than on `Confirm` so it can name the
/// actual numbers — how many services are up, which repos are in scope.
fn confirm_text(app: &App, c: Confirm) -> (String, String) {
    match c {
        Confirm::Quit => {
            let running = app.sup.running_indices().len();
            (
                "¿Salir del centro de control?".into(),
                if running == 0 {
                    "No hay servicios activos: sales al terminal y ya está.".into()
                } else {
                    format!(
                        "Se detendrán {} servicio(s) activos. Volver a levantarlos cuesta varios minutos.",
                        running
                    )
                },
            )
        }
        Confirm::BomClean => (
            "¿Recompilar el BOM desde cero (clean install) y reiniciar todo?".into(),
            "Tarda varios minutos. Los servicios activos se reinician al terminar.".into(),
        ),
        Confirm::NukeTargets => (
            "¿Borrar TODO lo compilado y reconstruir desde cero?".into(),
            "Detiene todo, borra los target y el BOM de ~/.m2, reinstala el BOM y vuelve a subir en orden. No se toca el código.".into(),
        ),
    }
}

fn draw_confirm(f: &mut Frame, app: &App, c: Confirm) {
    let (question, detail) = confirm_text(app, c);
    let colour = if c == Confirm::Quit { BUSY } else { BAD };
    let area = centered(70, 9, f.area());
    f.render_widget(Clear, area);

    // The detail can be long; wrap it by hand so the box never grows.
    let width = area.width.saturating_sub(6) as usize;
    let mut detail_lines: Vec<String> = Vec::new();
    let mut current = String::new();
    for word in detail.split_whitespace() {
        if current.chars().count() + word.chars().count() + 1 > width {
            detail_lines.push(std::mem::take(&mut current));
        }
        if !current.is_empty() {
            current.push(' ');
        }
        current.push_str(word);
    }
    if !current.is_empty() {
        detail_lines.push(current);
    }

    let mut text = vec![
        Line::from(""),
        Line::from(Span::styled(
            format!("  {}", clip(&question, width)),
            Style::new().fg(Color::White).bold(),
        )),
    ];
    for l in detail_lines.into_iter().take(2) {
        text.push(Line::from(Span::styled(
            format!("  {}", l),
            Style::new().fg(DIM),
        )));
    }
    text.push(Line::from(""));
    text.push(Line::from(vec![
        Span::raw("   "),
        Span::styled(" s ", Style::new().bg(colour).fg(Color::Black).bold()),
        Span::styled(
            if c == Confirm::Quit {
                " sí, salir y detener todo   "
            } else {
                " sí, adelante     "
            },
            Style::new().fg(Color::Gray),
        ),
        Span::styled(
            if c.needs_explicit() {
                " otra tecla "
            } else {
                " esc "
            },
            Style::new().bg(DIM).fg(Color::White).bold(),
        ),
        Span::styled(
            if c.needs_explicit() {
                " seguir aquí"
            } else {
                " cancelar"
            },
            Style::new().fg(Color::Gray),
        ),
    ]));

    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(colour))
        .title(Span::styled(
            if c == Confirm::Quit {
                " salir "
            } else {
                " confirmar "
            },
            Style::new().fg(colour).bold(),
        ));
    f.render_widget(Paragraph::new(text).block(block), area);
}

#[cfg(any())]
fn draw_help(f: &mut Frame) {
    let row = |k: &'static str, d: &'static str| {
        Line::from(vec![
            Span::raw("   "),
            Span::styled(format!("{:<12}", k), Style::new().fg(ACCENT).bold()),
            Span::styled(d, Style::new().fg(Color::Gray)),
        ])
    };
    let head = |t: &'static str| {
        Line::from(Span::styled(
            format!("  {}", t),
            Style::new().fg(Color::White).bold(),
        ))
    };

    // Kept short on purpose: the box has to fit a 30-row terminal without scrolling.
    let text = vec![
        head("Proyectos — el servicio y su repo son la misma fila"),
        row("↑ ↓  k j", "moverte   ·   v  tarjetas / lista compacta"),
        row("a  r  s", "arrancar · reiniciar · detener   ·   S R  todos"),
        row("b  B", "compilar este · reinstalar el BOM y reiniciar"),
        row("C  H", "BOM limpio · reinicio hard con target (preguntan)"),
        row("t", "lint / tests / format sin parar el servicio"),
        row("T", "ejecutar svc-tenant dentro del panel"),
        row(
            "H",
            "reinicio hard: detener, borrar target y recompilar BOM",
        ),
        row("o  e", "abrir su URL · abrir su carpeta"),
        Line::from(""),
        head("Comandos del CLI"),
        row(":", "abre la paleta CLI dentro del panel"),
        row("tab", "autocompleta comandos, subcomandos y flags"),
        row("?  F1", "ayuda oficial del comando que estás escribiendo"),
        row("ctrl+n/p", "cambia la sugerencia activa"),
        row("ctrl+c / x", "detiene un comando que siga ejecutándose"),
        row(
            "↑ ↓ ✎ + !",
            "por subir, por bajar, modificados, nuevos, conflictos",
        ),
        Line::from(""),
        head("El panel derecho"),
        row("tab", "cambiar de flujo: log · tareas · comandos"),
        row(
            "arrastrar",
            "seleccionar y copiar al soltar   ·   y  copiar todo",
        ),
        row("l  L", "limpiar este flujo · limpiar todo"),
        row("/  f", "filtrar · seguir el final o scroll libre"),
        row("rueda", "desplazar   ·   PgUp PgDn   ·   Inicio Fin"),
        row(
            "M  ctrl+l",
            "liberar el ratón · repintar si algo se ve raro",
        ),
        row("q  Esc", "salir — siempre pregunta antes"),
    ];

    let height = (text.len() as u16 + 2).min(f.area().height);
    let area = centered(76, height, f.area());
    f.render_widget(Clear, area);
    // The "press anything to close" hint lives in the title so it never costs a row.
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(ACCENT))
        .title(Line::from(vec![
            Span::styled(" ayuda ", Style::new().fg(ACCENT).bold()),
            Span::styled("· una tecla cierra ", Style::new().fg(DIM)),
        ]));
    f.render_widget(Paragraph::new(text).block(block), area);
}

fn centered(width: u16, height: u16, area: Rect) -> Rect {
    let w = width.min(area.width);
    let h = height.min(area.height);
    Rect {
        x: area.x + (area.width - w) / 2,
        y: area.y + (area.height - h) / 2,
        width: w,
        height: h,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{RepoEntry, RepoKind};
    use crate::modules::services;
    use crate::modules::supervisor::RunConfig;
    use std::path::PathBuf;

    /// A stack whose repos hang off the same roots as the services, so they link by
    /// path exactly the way they do in production.
    fn test_app() -> App {
        let back = std::env::temp_dir().join("tg-tui-back");
        let front = std::env::temp_dir().join("tg-tui-front");
        let cfg = RunConfig {
            backend_root: back.clone(),
            frontend_root: front.clone(),
            heap: crate::config::Config::default().heap,
            heap_override: None,
            native_config: false,
            ready_timeout: Duration::from_secs(1),
            front_serve: "ng serve --host mi.host --port 4200".into(),
            front_build: "ng build".into(),
            storybook_serve: "npm run storybook".into(),
            tasks: crate::config::Config::default().tasks,
        };
        let repo = |name: &str, path: PathBuf, kind| RepoEntry {
            name: name.into(),
            path,
            kind,
        };
        let repos = vec![
            // Two that back a real service…
            repo("svc-pos", back.join("svc-pos"), RepoKind::Backend),
            repo(
                "app-gestion-servicios-alimentacion",
                front.join("app-gestion-servicios-alimentacion"),
                RepoKind::Frontend,
            ),
            // …and one that does not: it must still be reachable.
            repo("bom", back.join("bom"), RepoKind::Backend),
        ];
        App::new(
            Arc::new(Supervisor::new(&services::all(), cfg)),
            Arc::new(GitCenter::new(&repos)),
        )
    }

    fn press(app: &mut App, c: char) {
        handle_key(app, KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
    }

    fn esc(app: &mut App) {
        handle_key(app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    }

    fn set_status(app: &App, alias: &str, status: Status) {
        let mut states = app.sup.states.lock().unwrap();
        if let Some(st) = states.iter_mut().find(|s| s.svc.alias == alias) {
            st.status = status;
        }
    }

    fn index_of(app: &App, alias: &str) -> usize {
        app.sup
            .states
            .lock()
            .unwrap()
            .iter()
            .position(|s| s.svc.alias == alias)
            .unwrap()
    }

    /// The regression that produced a black screen: `heap_of` used to lock the state
    /// mutex while the renderer already held it, and `std::sync::Mutex` is not
    /// reentrant. If that ever comes back, this test hangs instead of passing.
    #[test]
    fn draws_a_frame_without_deadlocking() {
        let mut app = test_app();
        let backend = ratatui::backend::TestBackend::new(120, 30);
        let mut term = Terminal::new(backend).unwrap();

        term.draw(|f| draw(f, &mut app)).unwrap();
        let rendered = format!("{:?}", term.backend().buffer());
        assert!(rendered.contains("PROJECTS"), "no se dibujó la lista");
        assert!(rendered.contains("config"), "no se dibujaron los servicios");
    }

    #[test]
    fn draws_every_overlay_and_stream_without_deadlocking() {
        let mut app = test_app();
        let backend = ratatui::backend::TestBackend::new(120, 30);
        let mut term = Terminal::new(backend).unwrap();

        for overlay in [
            Overlay::Help,
            Overlay::Confirm(Confirm::NukeTargets),
            Overlay::Confirm(Confirm::Quit),
        ] {
            app.overlay = overlay;
            term.draw(|f| draw(f, &mut app)).unwrap();
        }
        app.overlay = Overlay::Tasks(TaskPalette {
            items: app.sup.tasks_for(0),
            cursor: 0,
            query: String::new(),
        });
        term.draw(|f| draw(f, &mut app)).unwrap();
        open_memory_editor(&mut app);
        term.draw(|f| draw(f, &mut app)).unwrap();
        app.overlay = Overlay::None;

        // Every service stream, plus the neutral repository view.
        for pane in [Pane::Logs, Pane::Tasks, Pane::Commands] {
            app.pane = pane;
            app.selected = index_of(&app, "pos");
            term.draw(|f| draw(f, &mut app)).unwrap();
            app.selected = app.sup.len(); // the `bom` row
            term.draw(|f| draw(f, &mut app)).unwrap();
        }
        app.typing_command = true;
        app.command_input = "status --all".into();
        app.command_cursor = app.command_input.chars().count();
        app.refresh_command_suggestions();
        term.draw(|f| draw(f, &mut app)).unwrap();
        app.command_help = true;
        term.draw(|f| draw(f, &mut app)).unwrap();
        app.command_help = false;
        app.typing_command = false;
        app.pane = Pane::Commands;
        term.draw(|f| draw(f, &mut app)).unwrap();
    }

    #[test]
    fn draws_in_a_tiny_terminal() {
        // A narrow window must not panic on the subtraction-heavy layout maths.
        let mut app = test_app();
        for (w, h) in [(20u16, 6u16), (40, 10), (200, 60)] {
            let mut term = Terminal::new(ratatui::backend::TestBackend::new(w, h)).unwrap();
            term.draw(|f| draw(f, &mut app)).unwrap();
        }
    }

    #[test]
    fn logs_and_activity_scroll_independently() {
        let mut app = test_app();
        let mut term = Terminal::new(ratatui::backend::TestBackend::new(120, 30)).unwrap();
        term.draw(|frame| draw(frame, &mut app)).unwrap();

        handle_mouse(
            &mut app,
            MouseEvent {
                kind: MouseEventKind::ScrollUp,
                column: 98,
                row: 20,
                modifiers: KeyModifiers::NONE,
            },
        );
        assert_eq!(app.activity.scroll, 3);
        assert_eq!(app.logs.scroll, 0);
        assert_eq!(app.focused_output, Pane::Commands);

        handle_mouse(
            &mut app,
            MouseEvent {
                kind: MouseEventKind::ScrollUp,
                column: 55,
                row: 20,
                modifiers: KeyModifiers::NONE,
            },
        );
        assert_eq!(app.activity.scroll, 3);
        assert_eq!(app.logs.scroll, 3);
        assert_eq!(app.focused_output, Pane::Logs);
    }

    #[test]
    fn memory_editor_validates_jvm_limits() {
        let valid = MemoryEditor {
            services: vec![services::resolve("pos").unwrap()],
            cursor: 0,
            field: MemoryField::Max,
            max_input: "1024".into(),
            min_input: "512".into(),
            error: None,
        };
        assert_eq!(
            parse_memory_limits(&valid),
            Ok(HeapLimits {
                max_mb: 1024,
                min_mb: 512
            })
        );

        let invalid = MemoryEditor {
            max_input: "256".into(),
            min_input: "512".into(),
            ..valid
        };
        assert!(parse_memory_limits(&invalid).is_err());
    }

    /// The point of the whole design: `svc-pos` the repo and `pos` the service are one
    /// row, matched by path — and a repo nobody serves is still reachable.
    #[test]
    fn services_and_repos_are_the_same_row() {
        let app = test_app();
        let pos = index_of(&app, "pos");
        assert_eq!(
            app.repo_of(pos).map(|r| app.git.name_of(r)).as_deref(),
            Some("svc-pos"),
            "pos debe quedar emparejado con su repositorio"
        );
        assert!(
            app.repo_of(index_of(&app, "front")).is_some(),
            "el front también"
        );
        // storybook has no registered repo, so it simply has no git side.
        assert!(app.repo_of(index_of(&app, "storybook")).is_none());

        // The BOM has no service, so it lands after every service in the list.
        assert_eq!(app.projects(), app.sup.len() + 1);
        let bom = app.sup.len();
        assert!(!app.is_service(bom));
        assert_eq!(app.label_of(bom), "bom");
        let (order, _, services) = project_order(&app);
        assert_eq!(order.len(), app.projects());
        assert_eq!(order[services], bom, "el repo sin servicio va al final");
    }

    /// The exit dialog: a single keystroke must never end a session that took minutes
    /// to bring up.
    #[test]
    fn quitting_always_asks_first() {
        let mut app = test_app();
        press(&mut app, 'q');
        assert!(!app.quit);
        assert!(matches!(app.overlay, Overlay::Confirm(Confirm::Quit)));

        let mut app = test_app();
        esc(&mut app);
        assert!(!app.quit);
        assert!(matches!(app.overlay, Overlay::Confirm(Confirm::Quit)));

        let mut app = test_app();
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
        );
        assert!(!app.quit);
        assert!(matches!(app.overlay, Overlay::Confirm(Confirm::Quit)));
    }

    #[test]
    fn enter_is_not_enough_to_quit_but_s_is() {
        let mut app = test_app();
        press(&mut app, 'q');
        handle_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(!app.quit, "enter no debe bastar para salir");
        assert!(
            matches!(app.overlay, Overlay::None),
            "y el diálogo se cierra"
        );

        press(&mut app, 'q');
        press(&mut app, 's');
        assert!(app.quit, "`s` sí confirma la salida");
    }

    #[test]
    fn a_destructive_action_still_takes_enter() {
        let mut app = test_app();
        app.overlay = Overlay::Confirm(Confirm::BomClean);
        handle_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(
            app.busy.lock().unwrap().is_some(),
            "enter confirma las acciones normales"
        );
        assert!(!app.quit);
    }

    /// Git actions are typed as regular CLI commands instead of hidden shortcuts.
    #[test]
    fn the_command_bar_accepts_a_regular_cli_command() {
        let mut app = test_app();
        press(&mut app, ':');
        for character in "status --all".chars() {
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE),
            );
        }
        assert!(app.typing_command);
        assert_eq!(app.command_input, "status --all");

        let command = handle_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(command.as_deref(), Some("status --all"));
        assert!(!app.typing_command);
        assert_eq!(app.command_history, vec!["status --all"]);
    }

    #[test]
    fn not_launched_services_sink_and_repos_go_last() {
        let app = test_app();
        set_status(&app, "config", Status::Up);
        set_status(&app, "pos", Status::Starting);
        set_status(&app, "bff", Status::Failed);

        let (order, started, services) = project_order(&app);
        let states = app.sup.states.lock().unwrap();
        let aliases: Vec<&str> = order
            .iter()
            .take(started)
            .map(|i| states[*i].svc.alias)
            .collect();
        drop(states);

        assert_eq!(started, 3, "arriba: {:?}", aliases);
        assert!(
            aliases.contains(&"config") && aliases.contains(&"pos") && aliases.contains(&"bff")
        );
        assert_eq!(
            services,
            app.sup.len(),
            "los servicios ocupan el primer bloque"
        );
        assert_eq!(order.len(), app.projects(), "no se pierde ninguna fila");
    }

    #[test]
    fn navigation_follows_the_displayed_order_and_wraps() {
        let mut app = test_app();
        set_status(&app, "pos", Status::Up);
        let (order, _, _) = project_order(&app);
        app.order = order.clone();
        app.selected = order[0];

        move_selection(&mut app, 1);
        assert_eq!(app.selected, order[1]);
        app.selected = *order.last().unwrap();
        move_selection(&mut app, 1);
        assert_eq!(app.selected, order[0]);
        move_selection(&mut app, -1);
        assert_eq!(app.selected, *order.last().unwrap());
        // The last row is the repo-only one, which has no log to show.
        assert!(!app.is_service(app.selected));
        assert_eq!(app.pane, Pane::Logs);
    }

    /// Tab is reserved for completion in the command composer and never changes the
    /// dashboard layout.
    #[test]
    fn tab_does_not_switch_dashboard_views() {
        let mut app = test_app();
        app.pane = Pane::Logs;
        handle_key(&mut app, KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(app.pane, Pane::Logs);
    }

    /// Service keys on a plain repository must report, not act on the wrong project.
    #[test]
    fn service_actions_refuse_on_a_repo_only_row() {
        let mut app = test_app();
        app.selected = app.sup.len();
        for key in ['a', 'r', 's', 'b', 't'] {
            press(&mut app, key);
            assert!(
                matches!(app.overlay, Overlay::None),
                "`{}` no debe abrir nada en una fila de solo repo",
                key
            );
        }
        assert!(app.busy.lock().unwrap().is_none(), "ni lanzar un build");
    }

    /// Cards are two lines tall, so the sidebar has to scroll — and the selected card
    /// must stay whole on screen, never cut in half at an edge.
    #[test]
    fn the_sidebar_scrolls_to_keep_the_selection_whole() {
        let mut scroll = 0usize;
        assert_eq!(window(&mut scroll, 30, 10, Some((20, 2))), 12);
        assert_eq!(scroll, 12);
        assert_eq!(window(&mut scroll, 30, 10, Some((4, 2))), 4);
        let mut small = 5usize;
        assert_eq!(window(&mut small, 6, 10, Some((0, 2))), 0);
    }

    #[test]
    fn clip_never_grows_a_string() {
        assert_eq!(clip("corto", 10), "corto");
        assert_eq!(clip("demasiado largo", 8).chars().count(), 8);
        assert_eq!(clip("x", 0), "…");
    }

    #[test]
    fn the_sidebar_leaves_room_for_the_log() {
        assert!(sidebar_width(200) <= 34);
        assert!(sidebar_width(80) >= 24);
        assert!(
            sidebar_width(30) < 30,
            "en un terminal estrecho cede espacio"
        );
        assert!(sidebar_width(20) >= 1, "y nunca llega a cero");
    }

    #[test]
    fn paths_match_however_they_are_spelled() {
        // Same directory, different spelling: the link must still be made.
        let a = normalise(std::path::Path::new(r"C:\Tech\Back\svc-pos"));
        let b = normalise(std::path::Path::new(r"c:/tech/back/svc-pos/"));
        assert_eq!(a, b);
    }
}
