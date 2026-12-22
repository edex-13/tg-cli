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
use crate::modules::services::Service;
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

// Black surfaces throughout; focus uses text, cursors and borders.
const BACKGROUND: Color = Color::Black;
const PANEL: Color = Color::Black;
const PANEL_SELECTED: Color = Color::Black;
const SELECTION_INACTIVE: Color = Color::Black;
const MARKED_BACKGROUND: Color = Color::Black;
const TEXT: Color = Color::White;
const MUTED: Color = Color::Gray;
// Exact terminal equivalent of `colored::Colorize::bright_cyan()` used by the startup banner.
const ACCENT: Color = Color::LightCyan;
const BORDER: Color = Color::DarkGray;
const OK: Color = Color::LightGreen;
const BUSY: Color = Color::LightYellow;
const BAD: Color = Color::LightRed;
const DIM: Color = Color::Gray;

fn selection_style(selected: bool) -> Style {
    if selected {
        Style::new()
            .bg(PANEL_SELECTED)
            .fg(ACCENT)
            .bold()
            .underlined()
    } else {
        Style::new().bg(PANEL).fg(MUTED)
    }
}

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

/// Which pane has keyboard navigation focus in the main dashboard.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum FocusPane {
    #[default]
    Projects,
    Logs,
    Activity,
}

/// Commands displayed in the interactive bottom bar, navigable with arrow keys.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum BottomCmd {
    Restart,
    Start,
    Stop,
    Build,
    Clear,
    Follow,
    Tasks,
    Bom,
    Memory,
    Cli,
    Help,
}

impl BottomCmd {
    pub const ALL: &'static [BottomCmd] = &[
        BottomCmd::Restart,
        BottomCmd::Start,
        BottomCmd::Stop,
        BottomCmd::Build,
        BottomCmd::Clear,
        BottomCmd::Follow,
        BottomCmd::Tasks,
        BottomCmd::Bom,
        BottomCmd::Memory,
        BottomCmd::Cli,
        BottomCmd::Help,
    ];

    pub fn key(&self) -> &'static str {
        match self {
            BottomCmd::Restart => "r",
            BottomCmd::Start => "a",
            BottomCmd::Stop => "s",
            BottomCmd::Build => "b",
            BottomCmd::Clear => "l",
            BottomCmd::Follow => "f",
            BottomCmd::Tasks => "t",
            BottomCmd::Bom => "B",
            BottomCmd::Memory => "m",
            BottomCmd::Cli => ":",
            BottomCmd::Help => "?",
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            BottomCmd::Restart => "Reiniciar",
            BottomCmd::Start => "Arrancar",
            BottomCmd::Stop => "Parar",
            BottomCmd::Build => "Compilar",
            BottomCmd::Clear => "Limpiar",
            BottomCmd::Follow => "Seguir",
            BottomCmd::Tasks => "Tareas",
            BottomCmd::Bom => "BOM",
            BottomCmd::Memory => "Memoria",
            BottomCmd::Cli => "CLI",
            BottomCmd::Help => "Ayuda",
        }
    }
}

/// A 2D position within a buffer: absolute line index and character column index.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug, Default)]
pub struct LogPos {
    pub line: usize,
    pub col: usize,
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
    horizontal_scroll: usize,
    follow: bool,
    filter: Option<String>,
    selection: Option<(LogPos, LogPos)>,
    cursor: LogPos,
    visual_mode: bool,
    dragging: bool,
    /// Frozen visible window for mouse selection (see below).
    frozen: Option<FrozenWindow>,
}

/// Snapshot of the visible window taken on mouse press, so a streaming buffer
/// can't slide the text under the cursor mid-drag. The viewport is anchored
/// offset-from-end (`end = total - scroll`), so with heavy logs every new line
/// moves the content under a fixed screen row — the selection endpoint would
/// jump and the copied text would be wrong. While frozen, drag coordinates and
/// the copy resolve against this immutable snapshot instead of the live buffer.
#[derive(Default)]
struct FrozenWindow {
    /// Visible absolute buffer indices, top→bottom, at press time.
    rows: Vec<usize>,
    /// Their text: copy and render source, immune to ring-buffer trims.
    text: Vec<String>,
    /// `follow` at press time, restored on release.
    follow_before: bool,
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
    sidebar_selection: Option<usize>,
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
    pub focus: FocusPane,

    overlay: Overlay,
    help_scroll: usize,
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
    /// Selected/marked service indices for batch operations.
    pub marked: std::collections::HashSet<usize>,
    /// Last mouse click timestamp, position, pane, and count for word/line selection.
    last_click: Option<(Instant, LogPos, Pane, u8)>,
    /// Area where the sidebar project list is rendered on screen.
    pub sidebar_body: Rect,
    /// Mapping of visible sidebar rows to project indices (None for section headers).
    pub sidebar_on_screen: Vec<Option<usize>>,
    /// Anchor index for Shift-based range selection.
    pub selection_anchor: usize,
    /// Maximized logs mode: fills 100% of the screen.
    pub logs_maximized: bool,
    /// Show the activity and command rail on the right.
    pub show_activity_rail: bool,
    /// Dedicated log buffer for svc-tenant migrations / flyway.
    pub tenant_logs: Arc<Mutex<VecDeque<String>>>,
    /// Flag indicating tenant migrations job is currently executing.
    pub tenant_running: Arc<std::sync::atomic::AtomicBool>,
    /// Selected chip index in the interactive bottom command bar.
    pub command_chip_index: usize,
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
    replace_input: bool,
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
            sidebar_selection: None,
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
            focus: FocusPane::Projects,
            overlay: Overlay::None,
            help_scroll: 0,
            quit: false,
            status_msg: None,
            mouse_on: true,
            busy: Arc::new(Mutex::new(None)),
            started: Instant::now(),
            force_redraw: false,
            marked: std::collections::HashSet::new(),
            last_click: None,
            sidebar_body: Rect::default(),
            sidebar_on_screen: Vec::new(),
            selection_anchor: 0,
            logs_maximized: false,
            show_activity_rail: false,
            tenant_logs: Arc::new(Mutex::new(VecDeque::new())),
            tenant_running: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            command_chip_index: 0,
        }
    }

    /// Returns the marked service indices if any, otherwise returns the single cursor selection if it's a service.
    fn target_service_indices(&self) -> Vec<usize> {
        let mut list: Vec<usize> = self
            .marked
            .iter()
            .copied()
            .filter(|i| self.is_service(*i))
            .collect();
        if list.is_empty() {
            if self.is_service(self.selected) {
                list.push(self.selected);
            }
        } else {
            list.sort_unstable();
        }
        list
    }

    /// Toggle marking for a specific service index.
    fn toggle_mark_idx(&mut self, idx: usize) {
        if self.is_service(idx) {
            if self.marked.contains(&idx) {
                self.marked.remove(&idx);
            } else {
                self.marked.insert(idx);
            }
        }
    }

    /// Toggle marking for the current service under the cursor.
    fn toggle_mark_selected(&mut self) {
        self.toggle_mark_idx(self.selected);
    }

    /// Select a range of services from the selection anchor to `target` (Shift+selection).
    fn select_range_to(&mut self, target: usize) {
        let (order, _, _) = project_order(self);
        let start_pos = order
            .iter()
            .position(|&p| p == self.selection_anchor)
            .unwrap_or(0);
        let end_pos = order.iter().position(|&p| p == target).unwrap_or(0);
        let (min_pos, max_pos) = if start_pos <= end_pos {
            (start_pos, end_pos)
        } else {
            (end_pos, start_pos)
        };

        for &p in &order[min_pos..=max_pos] {
            if self.is_service(p) {
                self.marked.insert(p);
            }
        }
        self.selected = target;
        let count = self.marked.len();
        self.notify(format!("rango seleccionado ({} marcados)", count));
    }

    /// Select / Deselect all services.
    fn toggle_mark_all(&mut self) {
        let svc_count = self.n_services;
        if self.marked.len() >= svc_count && svc_count > 0 {
            self.marked.clear();
        } else {
            for i in 0..svc_count {
                self.marked.insert(i);
            }
        }
    }

    /// Clear all marks.
    fn clear_marks(&mut self) {
        self.marked.clear();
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
        if !event::poll(FRAME)? {
            if app.quit {
                return Ok(());
            }
            continue;
        }
        // Read the first event, then drain any others queued behind it in the same
        // redraw cycle. Rapid keystrokes/pastes otherwise pay one full repaint each,
        // which is what made fast input feel buffered and laggy.
        loop {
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
            if app.quit {
                return Ok(());
            }
            // Keep draining only while more input is already waiting in the kernel
            // buffer; block again (with the timeout) once the queue is empty.
            if !event::poll(Duration::ZERO)? {
                break;
            }
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// input
// ─────────────────────────────────────────────────────────────────────────────
// mouse & selection
// ─────────────────────────────────────────────────────────────────────────────

/// Check if a log line is part of a multiline block continuation (e.g. stack trace, JSON payload, indented line).
pub fn is_block_continuation(line: &str) -> bool {
    let trimmed = line.trim_start();
    if trimmed.is_empty() {
        return false;
    }
    // Lines starting with indentation (tab or 2+ spaces)
    if line.starts_with('\t') || line.starts_with("  ") {
        return true;
    }
    // Stack trace patterns
    if trimmed.starts_with("at ")
        || trimmed.starts_with("Caused by:")
        || trimmed.starts_with("Suppressed:")
        || trimmed.starts_with("... ")
        || trimmed.starts_with("org.")
        || trimmed.starts_with("java.")
        || trimmed.starts_with("com.")
        || trimmed.starts_with("net.")
    {
        return true;
    }
    // Continuation markers
    if trimmed.starts_with('}')
        || trimmed.starts_with(']')
        || (trimmed.starts_with('"') && trimmed.ends_with(','))
    {
        return true;
    }
    false
}

/// Find the start and end indices of the logical log block containing `line_idx`.
pub fn find_block_bounds(
    line_idx: usize,
    buffer: &std::collections::VecDeque<String>,
) -> (usize, usize) {
    if buffer.is_empty() || line_idx >= buffer.len() {
        return (line_idx, line_idx);
    }
    // Walk back to find the root header line of this block
    let mut start = line_idx;
    while start > 0 && is_block_continuation(&buffer[start]) {
        start -= 1;
    }

    // Walk forward to include all continuation lines of this block
    let mut end = line_idx;
    while end + 1 < buffer.len() && is_block_continuation(&buffer[end + 1]) {
        end += 1;
    }

    (start, end)
}

/// Wheel modifier for horizontal scroll: Shift (the classic) or Alt (terminals
/// that swallow Shift+wheel). Plain wheel stays vertical.
fn is_hscroll_mod(m: &MouseEvent) -> bool {
    m.modifiers.contains(KeyModifiers::SHIFT) || m.modifiers.contains(KeyModifiers::ALT)
}

fn handle_mouse(app: &mut App, m: MouseEvent) {
    if !app.mouse_on || app.overlay.is_open() {
        return;
    }

    let inside_sidebar = m.column >= app.sidebar_body.x
        && m.column < app.sidebar_body.x.saturating_add(app.sidebar_body.width)
        && m.row >= app.sidebar_body.y
        && m.row < app.sidebar_body.y.saturating_add(app.sidebar_body.height);

    let target = output_at(app, m.column, m.row);

    match m.kind {
        MouseEventKind::ScrollLeft => {
            let eff_target = target.unwrap_or(Pane::Logs);
            let view = output_view_mut(app, eff_target);
            view.horizontal_scroll = view.horizontal_scroll.saturating_sub(8);
            view.cursor.col = view.cursor.col.saturating_sub(8);
            app.focused_output = eff_target;
            app.focus = if eff_target == Pane::Logs {
                FocusPane::Logs
            } else {
                FocusPane::Activity
            };
        }
        MouseEventKind::ScrollRight => {
            let eff_target = target.unwrap_or(Pane::Logs);
            let view = output_view_mut(app, eff_target);
            view.horizontal_scroll = view.horizontal_scroll.saturating_add(8);
            view.cursor.col = view.cursor.col.saturating_add(8);
            app.focused_output = eff_target;
            app.focus = if eff_target == Pane::Logs {
                FocusPane::Logs
            } else {
                FocusPane::Activity
            };
        }
        MouseEventKind::ScrollUp => {
            if is_hscroll_mod(&m) {
                let eff_target = target.unwrap_or(Pane::Logs);
                let view = output_view_mut(app, eff_target);
                view.horizontal_scroll = view.horizontal_scroll.saturating_sub(8);
                view.cursor.col = view.cursor.col.saturating_sub(8);
                app.focused_output = eff_target;
                app.focus = if eff_target == Pane::Logs {
                    FocusPane::Logs
                } else {
                    FocusPane::Activity
                };
            } else if inside_sidebar {
                app.side_scroll = app.side_scroll.saturating_sub(1);
                app.focus = FocusPane::Projects;
            } else if let Some(target) = target {
                let view = output_view_mut(app, target);
                view.follow = false;
                view.scroll = view.scroll.saturating_add(3);
                app.focused_output = target;
                app.focus = if target == Pane::Logs {
                    FocusPane::Logs
                } else {
                    FocusPane::Activity
                };
            }
        }
        MouseEventKind::ScrollDown => {
            if is_hscroll_mod(&m) {
                let eff_target = target.unwrap_or(Pane::Logs);
                let view = output_view_mut(app, eff_target);
                view.horizontal_scroll = view.horizontal_scroll.saturating_add(8);
                view.cursor.col = view.cursor.col.saturating_add(8);
                app.focused_output = eff_target;
                app.focus = if eff_target == Pane::Logs {
                    FocusPane::Logs
                } else {
                    FocusPane::Activity
                };
            } else if inside_sidebar {
                app.side_scroll = app.side_scroll.saturating_add(1);
                app.focus = FocusPane::Projects;
            } else if let Some(target) = target {
                let view = output_view_mut(app, target);
                view.scroll = view.scroll.saturating_sub(3);
                view.follow = view.scroll == 0;
                app.focused_output = target;
                app.focus = if target == Pane::Logs {
                    FocusPane::Logs
                } else {
                    FocusPane::Activity
                };
            }
        }
        MouseEventKind::Down(MouseButton::Left) => {
            if inside_sidebar {
                app.focus = FocusPane::Projects;
                let offset = (m.row - app.sidebar_body.y) as usize;
                if let Some(Some(project_idx)) = app.sidebar_on_screen.get(offset).copied() {
                    if m.modifiers.contains(KeyModifiers::SHIFT) {
                        app.select_range_to(project_idx);
                    } else if m.modifiers.contains(KeyModifiers::CONTROL) {
                        if app.is_service(project_idx) {
                            app.toggle_mark_idx(project_idx);
                            let count = app.marked.len();
                            let label = app.label_of(project_idx);
                            let is_m = app.marked.contains(&project_idx);
                            app.notify(format!(
                                "{} {} ({} marcados)",
                                if is_m { "+" } else { "-" },
                                label,
                                count
                            ));
                        }
                        app.selected = project_idx;
                        app.selection_anchor = project_idx;
                    } else {
                        let col_offset = m.column.saturating_sub(app.sidebar_body.x);
                        if col_offset <= 6 && !app.marked.is_empty() && app.is_service(project_idx)
                        {
                            app.toggle_mark_idx(project_idx);
                            let count = app.marked.len();
                            let label = app.label_of(project_idx);
                            let is_m = app.marked.contains(&project_idx);
                            app.notify(format!(
                                "{} {} ({} marcados)",
                                if is_m { "+" } else { "-" },
                                label,
                                count
                            ));
                        }
                        app.selected = project_idx;
                        app.selection_anchor = project_idx;
                    }
                }
                return;
            }

            let inside_activity = m.column >= app.activity.body.x
                && m.column < app.activity.body.x.saturating_add(app.activity.body.width)
                && m.row >= app.activity.body.y
                && m.row < app.activity.body.y.saturating_add(app.activity.body.height);
            if inside_activity {
                app.focus = FocusPane::Activity;
                let rel_x = m
                    .column
                    .saturating_sub(app.activity.body.x.saturating_add(1))
                    as usize;
                let clicked_chip = (rel_x / 13).min(BottomCmd::ALL.len().saturating_sub(1));
                app.command_chip_index = clicked_chip;
                let chip = BottomCmd::ALL[clicked_chip];
                app.notify(format!(
                    "comando: [{}] {}  (Enter ejecutar)",
                    chip.key(),
                    chip.label()
                ));
                return;
            }

            if let Some(target) = target {
                app.focused_output = target;
                app.focus = if target == Pane::Logs {
                    FocusPane::Logs
                } else {
                    FocusPane::Activity
                };
                if let Some(pos) = log_pos_at(app, target, m.column, m.row) {
                    let click_count =
                        if let Some((last_time, last_pos, last_target, count)) = app.last_click {
                            if last_time.elapsed() < Duration::from_millis(380)
                                && last_pos.line == pos.line
                                && last_target == target
                            {
                                count.saturating_add(1)
                            } else {
                                1
                            }
                        } else {
                            1
                        };

                    let (b_start, b_end) = if click_count == 2 {
                        // Double click: select the word/token under the cursor
                        let line_str = get_buffer_line(app, target, pos.line).unwrap_or_default();
                        let (w_start, w_end) = find_word_bounds(&line_str, pos.col);
                        (
                            LogPos {
                                line: pos.line,
                                col: w_start,
                            },
                            LogPos {
                                line: pos.line,
                                col: w_end,
                            },
                        )
                    } else if click_count >= 3 {
                        // Triple click: select the entire line
                        let line_str = get_buffer_line(app, target, pos.line).unwrap_or_default();
                        let total = line_str.chars().count();
                        (
                            LogPos {
                                line: pos.line,
                                col: 0,
                            },
                            LogPos {
                                line: pos.line,
                                col: total,
                            },
                        )
                    } else if m.modifiers.contains(KeyModifiers::SHIFT) {
                        // Shift+Click: extend current selection to clicked position
                        let view = output_view(app, target);
                        if let Some((anchor_a, _)) = view.selection {
                            (anchor_a, pos)
                        } else {
                            (pos, pos)
                        }
                    } else {
                        // Single click: anchor at pos
                        (pos, pos)
                    };

                    app.last_click = Some((Instant::now(), pos, target, click_count));
                    let view = output_view_mut(app, target);
                    view.cursor = pos;
                    view.selection = Some((b_start, b_end));
                    view.dragging = true;
                    // Freeze the visible window: with streaming logs the viewport
                    // slides every frame and the drag endpoint would chase moving
                    // text instead of selecting it.
                    freeze_window(app, target);
                    app.focused_output = target;
                }
            }
        }
        MouseEventKind::Drag(MouseButton::Left) => {
            let dragging_target = [Pane::Logs, app.activity_kind]
                .into_iter()
                .find(|target| output_view(app, *target).dragging);
            if let Some(target) = dragging_target {
                let view = output_view_mut(app, target);
                // Auto-scroll when dragging beyond the upper/lower visible boundaries
                if m.row < view.body.y {
                    view.scroll = view.scroll.saturating_add(1);
                    view.follow = false;
                } else if m.row >= view.body.y.saturating_add(view.body.height) {
                    view.scroll = view.scroll.saturating_sub(1);
                    view.follow = view.scroll == 0;
                }

                // While frozen, resolve against the press-time snapshot so the
                // endpoint doesn't chase streaming text; otherwise use the live
                // mapping as before.
                let pos = if output_view(app, target).frozen.is_some() {
                    frozen_pos_at(app, target, m.column, m.row)
                } else {
                    drag_pos_at(app, target, m.column, m.row)
                };
                if let Some(pos) = pos {
                    let view = output_view_mut(app, target);
                    view.cursor = pos;
                    if let Some((anchor_start, _)) = view.selection {
                        // Substring drag selection across columns and lines
                        view.selection = Some((anchor_start, pos));
                    }
                }
            }
        }
        MouseEventKind::Up(MouseButton::Left) => {
            let dragging_target = [Pane::Logs, app.activity_kind]
                .into_iter()
                .find(|target| output_view(app, *target).dragging);
            if let Some(target) = dragging_target {
                let view = output_view_mut(app, target);
                view.dragging = false;
                let has_selection = if let Some((a, b)) = view.selection {
                    a != b
                } else {
                    false
                };
                if has_selection {
                    // Releasing the mouse button copies the selected substring immediately
                    copy_selection(app, target);
                }
                // The gesture is over: release clears the (now copied) selection and
                // unfreezes the viewport. Keeping a stale highlight under streaming
                // logs would point at the wrong lines within seconds.
                let view = output_view_mut(app, target);
                view.selection = None;
                unfreeze_window(app, target);
            }
        }
        _ => {}
    }
}

/// Retrieve a line from the relevant buffer by absolute line index.
fn get_buffer_line(app: &App, target: Pane, line: usize) -> Option<String> {
    match target {
        Pane::Logs => {
            let label = app.label_of(app.selected);
            let is_tenant =
                label.eq_ignore_ascii_case("tenant") || label.eq_ignore_ascii_case("svc-tenant");
            if is_tenant {
                let logs = app.tenant_logs.lock().ok()?;
                logs.get(line).cloned()
            } else {
                let states = app.sup.states.lock().ok()?;
                states
                    .get(app.selected)
                    .and_then(|s| s.logs.get(line).cloned())
            }
        }
        Pane::Tasks => {
            let states = app.sup.states.lock().ok()?;
            states
                .get(app.selected)
                .and_then(|s| s.task_log.get(line).cloned())
        }
        Pane::Commands => {
            let session = app.command_session.lock().ok()?;
            session.lines.get(line).cloned()
        }
    }
}

/// Find word boundaries around `col` on a log line for double-click token selection.
pub fn find_word_bounds(text: &str, col: usize) -> (usize, usize) {
    let chars: Vec<char> = text.chars().collect();
    if chars.is_empty() {
        return (0, 0);
    }
    let col = col.min(chars.len().saturating_sub(1));

    if chars[col].is_whitespace() {
        let mut start = col;
        while start > 0 && chars[start - 1].is_whitespace() {
            start -= 1;
        }
        let mut end = col;
        while end < chars.len() && chars[end].is_whitespace() {
            end += 1;
        }
        return (start, end);
    }

    let is_delim = |c: char| c.is_whitespace() || c == '"' || c == '\'' || c == '`';

    let mut start = col;
    while start > 0 && !is_delim(chars[start - 1]) {
        start -= 1;
    }

    let mut end = col;
    while end < chars.len() && !is_delim(chars[end]) {
        end += 1;
    }

    if end > start + 1 && chars[start] == '[' && chars[end - 1] == ']' {
        start += 1;
        end -= 1;
    } else if end > start + 1 && chars[start] == '(' && chars[end - 1] == ')' {
        start += 1;
        end -= 1;
    }

    (start, end)
}

/// Screen row → absolute output line, using what the last frame actually drew.
fn line_at(app: &App, target: Pane, row: u16) -> Option<usize> {
    let view = output_view(app, target);
    let offset = row.checked_sub(view.body.y)? as usize;
    view.on_screen.get(offset).copied()
}

/// Screen coordinates (column, row) → 2D buffer position (line, col).
fn log_pos_at(app: &App, target: Pane, column: u16, row: u16) -> Option<LogPos> {
    let line = line_at(app, target, row)?;
    let view = output_view(app, target);
    let gutter_offset = view.body.x.saturating_add(2);
    let col_in_body = column.saturating_sub(gutter_offset) as usize;
    let col = view.horizontal_scroll.saturating_add(col_in_body);
    let line_len = get_buffer_line(app, target, line)
        .map(|s| s.chars().count())
        .unwrap_or(usize::MAX);
    Some(LogPos {
        line,
        col: col.min(line_len),
    })
}

/// Clamped screen row → absolute output line for continuous drag selection.
fn drag_line_at(app: &App, target: Pane, row: u16) -> Option<usize> {
    let view = output_view(app, target);
    if view.on_screen.is_empty() {
        return None;
    }
    if row < view.body.y {
        return view.on_screen.first().copied();
    }
    let offset = (row - view.body.y) as usize;
    if offset >= view.on_screen.len() {
        return view.on_screen.last().copied();
    }
    view.on_screen.get(offset).copied()
}

/// Clamped screen coordinates → 2D buffer position for continuous drag selection.
fn drag_pos_at(app: &App, target: Pane, column: u16, row: u16) -> Option<LogPos> {
    let line = drag_line_at(app, target, row)?;
    let view = output_view(app, target);
    let gutter_offset = view.body.x.saturating_add(2);
    let col_in_body = column.saturating_sub(gutter_offset) as usize;
    let col = view.horizontal_scroll.saturating_add(col_in_body);
    let line_len = get_buffer_line(app, target, line)
        .map(|s| s.chars().count())
        .unwrap_or(usize::MAX);
    Some(LogPos {
        line,
        col: col.min(line_len),
    })
}

/// Snapshot the visible window on mouse press: rendering, drag coordinates and
/// the copy all resolve against it until release, so streaming logs can't move
/// the text mid-gesture. Also pauses follow (remembering it for release).
fn freeze_window(app: &mut App, target: Pane) {
    let rows = output_view(app, target).on_screen.clone();
    let follow_before = output_view(app, target).follow;
    let mut text = Vec::with_capacity(rows.len());
    for &abs in &rows {
        text.push(get_buffer_line(app, target, abs).unwrap_or_default());
    }
    let view = output_view_mut(app, target);
    view.follow = false;
    view.frozen = Some(FrozenWindow {
        rows,
        text,
        follow_before,
    });
}

/// Screen coordinates → position inside the frozen snapshot (stable across
/// buffer appends and ring-buffer trims). Mirrors the `drag_pos_at` clamping.
fn frozen_pos_at(app: &App, target: Pane, column: u16, row: u16) -> Option<LogPos> {
    let view = output_view(app, target);
    let frozen = view.frozen.as_ref()?;
    if frozen.rows.is_empty() {
        return None;
    }
    let idx = if row < view.body.y {
        0
    } else {
        ((row - view.body.y) as usize).min(frozen.rows.len().saturating_sub(1))
    };
    let gutter_offset = view.body.x.saturating_add(2);
    let col_in_body = column.saturating_sub(gutter_offset) as usize;
    let col = view.horizontal_scroll.saturating_add(col_in_body);
    // No length info (line missing at press time) means no clamping — same as
    // the live path, which only clamps when the line exists.
    let line_len = match frozen.text.get(idx).map(|s| s.chars().count()) {
        Some(0) | None => usize::MAX,
        Some(n) => n,
    };
    Some(LogPos {
        line: frozen.rows[idx],
        col: col.min(line_len),
    })
}

/// Copy text for `view.selection` from the frozen snapshot. Pure (no clipboard,
/// no locks): the snapshot is immutable, so arrivals and trims can't corrupt it.
/// Returns `None` when there is no frozen selection to resolve.
fn frozen_copy_text(view: &LogView) -> Option<String> {
    let frozen = view.frozen.as_ref()?;
    let (a, b) = view.selection?;
    let (start, end) = if a <= b { (a, b) } else { (b, a) };
    if start == end {
        return None;
    }
    let s_idx = frozen.rows.iter().position(|&l| l == start.line)?;
    let e_idx = frozen.rows.iter().position(|&l| l == end.line)?;
    let (lo, hi) = if s_idx <= e_idx {
        (s_idx, e_idx)
    } else {
        (e_idx, s_idx)
    };
    let mut parts = Vec::with_capacity(hi - lo + 1);
    for idx in lo..=hi {
        let total = frozen.text.get(idx).map(|s| s.chars().count()).unwrap_or(0);
        let s_col = if idx == s_idx {
            start.col.min(total)
        } else {
            0
        };
        let e_col = if idx == e_idx {
            end.col.min(total)
        } else {
            total
        };
        if s_col <= e_col {
            let part: String = frozen.text[idx]
                .chars()
                .skip(s_col)
                .take(e_col - s_col)
                .collect();
            parts.push(part);
        }
    }
    if parts.iter().all(|p| p.is_empty()) {
        return None;
    }
    Some(parts.join("\r\n"))
}

/// End a frozen gesture: drop the snapshot and restore the follow state from
/// press time (back to live when it was following).
fn unfreeze_window(app: &mut App, target: Pane) {
    let view = output_view_mut(app, target);
    let Some(frozen) = view.frozen.take() else {
        return;
    };
    if frozen.follow_before {
        view.follow = true;
        view.scroll = 0;
    }
}

/// Split a raw log line into (prefix, selected_substring, suffix) taking into
/// account horizontal scroll and column selection boundaries.
fn split_line_by_selection(
    raw_text: &str,
    h_scroll: usize,
    sel: Option<(usize, usize)>,
) -> (String, String, String) {
    let chars: Vec<char> = raw_text.chars().collect();
    let total = chars.len();
    if h_scroll >= total {
        return (String::new(), String::new(), String::new());
    }
    let visible_start = h_scroll;
    let Some((s_start, s_end)) = sel else {
        let unselected: String = chars[visible_start..].iter().collect();
        return (unselected, String::new(), String::new());
    };
    let s_start = s_start.min(total);
    let s_end = s_end.min(total);
    if s_start >= s_end || s_end <= visible_start {
        let unselected: String = chars[visible_start..].iter().collect();
        return (unselected, String::new(), String::new());
    }

    let pre_end = s_start.max(visible_start);
    let prefix: String = chars[visible_start..pre_end].iter().collect();

    let sel_start = pre_end;
    let sel_end = s_end.max(visible_start);
    let selected: String = chars[sel_start..sel_end].iter().collect();

    let suffix: String = chars[sel_end..].iter().collect();

    (prefix, selected, suffix)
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

/// Shared clipboard tail: identical messages for the live and frozen paths.
fn finish_copy(app: &mut App, text: &str, single_line: bool) {
    if text.is_empty() {
        return;
    }
    match clipboard::copy(text) {
        Ok(_) => {
            if single_line {
                let preview = clip(text, 35);
                app.notify(format!("copiado substring: \"{}\"", preview));
            } else {
                app.notify(format!(
                    "copiadas {} línea(s) seleccionadas",
                    text.lines().count()
                ));
            }
        }
        Err(e) => app.notify(format!("no pude copiar: {}", e)),
    }
}

fn copy_selection(app: &mut App, target: Pane) {
    // Frozen mouse gesture: the press-time snapshot is the only correct source —
    // the live buffer has moved on since.
    let frozen_text = {
        let view = output_view(app, target);
        match (view.frozen.is_some(), view.selection) {
            (true, Some((a, b))) => {
                let (start, end) = if a <= b { (a, b) } else { (b, a) };
                frozen_copy_text(view).map(|t| (t, start.line == end.line))
            }
            _ => None,
        }
    };
    if let Some((text, single_line)) = frozen_text {
        finish_copy(app, &text, single_line);
        return;
    }

    let view = output_view(app, target);
    let Some((a, b)) = view.selection else { return };
    let (start, end) = if a <= b { (a, b) } else { (b, a) };
    if start == end {
        return;
    }

    let indices: Vec<usize> = view
        .filtered
        .iter()
        .copied()
        .filter(|i| *i >= start.line && *i <= end.line)
        .collect();
    if indices.is_empty() {
        return;
    }

    let mut parts = Vec::new();
    for &abs_line in &indices {
        let Some(line_str) = get_buffer_line(app, target, abs_line) else {
            continue;
        };
        let chars: Vec<char> = line_str.chars().collect();
        let total = chars.len();

        let s_col = if abs_line == start.line {
            start.col.min(total)
        } else {
            0
        };
        let e_col = if abs_line == end.line {
            end.col.min(total)
        } else {
            total
        };

        if s_col <= e_col {
            let part: String = chars[s_col..e_col].iter().collect();
            parts.push(part);
        }
    }

    if parts.is_empty() {
        return;
    }

    let text = parts.join("\r\n");
    finish_copy(app, &text, start.line == end.line);
}

fn execute_chip(app: &mut App, cmd: BottomCmd) {
    match cmd {
        BottomCmd::Restart => {
            let targets = app.target_service_indices();
            if targets.is_empty() {
                app.notify("no hay servicios seleccionados");
            } else if targets.len() == 1 {
                spawn_action_idx(app, targets[0], "reiniciando", |sup, i| sup.restart(i));
            } else {
                app.notify(format!(
                    "reiniciando {} servicios seleccionados en orden…",
                    targets.len()
                ));
                let sup = app.sup.clone();
                std::thread::spawn(move || {
                    for i in targets.iter().rev() {
                        sup.stop(*i);
                    }
                    sup.start_sequence(&targets);
                });
            }
        }
        BottomCmd::Start => {
            let targets = app.target_service_indices();
            if targets.is_empty() {
                app.notify("no hay servicios seleccionados");
            } else if targets.len() == 1 {
                spawn_action_idx(app, targets[0], "arrancando", |sup, i| sup.start(i));
            } else {
                app.notify(format!(
                    "arrancando {} servicios seleccionados…",
                    targets.len()
                ));
                let sup = app.sup.clone();
                std::thread::spawn(move || sup.start_sequence(&targets));
            }
        }
        BottomCmd::Stop => {
            let targets = app.target_service_indices();
            if targets.is_empty() {
                app.notify("no hay servicios seleccionados");
            } else if targets.len() == 1 {
                spawn_action_idx(app, targets[0], "deteniendo", |sup, i| sup.stop(i));
            } else {
                app.notify(format!(
                    "deteniendo {} servicios seleccionados…",
                    targets.len()
                ));
                let sup = app.sup.clone();
                std::thread::spawn(move || {
                    for i in targets {
                        sup.stop(i);
                    }
                });
            }
        }
        BottomCmd::Build => {
            let targets = app.target_service_indices();
            if targets.is_empty() {
                if !app.is_service(app.selected) && is_bom_project(app, app.selected) {
                    app.notify("compilando BOM…");
                    spawn_job(app, "BOM install", |sup| {
                        sup.compile_bom(false);
                    });
                } else {
                    app.notify("no hay servicios seleccionados");
                }
            } else {
                app.notify(format!("iniciando build de {} servicios…", targets.len()));
                spawn_job(app, "build de servicios", move |sup| {
                    for i in targets {
                        sup.build(i);
                    }
                });
            }
        }
        BottomCmd::Clear => {
            let targets = app.target_service_indices();
            if !targets.is_empty() {
                for i in &targets {
                    app.sup.clear_logs(*i);
                }
                app.notify("logs limpiados");
            } else {
                let focused = app.focused_output;
                match focused {
                    Pane::Logs => app.sup.clear_logs(app.selected),
                    Pane::Tasks => app.sup.clear_task_log(app.selected),
                    Pane::Commands => clear_command_output(app),
                }
                reset_output_view(app, focused);
                app.notify("log limpiado");
            }
        }
        BottomCmd::Follow => {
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
        BottomCmd::Tasks => {
            if !app.is_service(app.selected) {
                app.notify("esto es un repositorio, no un servicio");
            } else {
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
        }
        BottomCmd::Bom => {
            app.notify("compilando BOM…");
            spawn_job(app, "BOM install", |sup| {
                sup.compile_bom(false);
            });
        }
        BottomCmd::Memory => {
            open_memory_editor(app);
        }
        BottomCmd::Cli => {
            app.typing_command = true;
            app.command_input.clear();
            app.command_cursor = 0;
            app.command_history_index = None;
            app.command_selected = 0;
            app.refresh_command_suggestions();
        }
        BottomCmd::Help => {
            app.overlay = Overlay::Help;
        }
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
        KeyCode::Esc => {
            let mut cleared_selection = false;
            for target in [Pane::Logs, Pane::Tasks, Pane::Commands] {
                let view = output_view_mut(app, target);
                if view.selection.take().is_some() {
                    cleared_selection = true;
                }
                // A frozen mid-drag picture must never outlive the gesture.
                if view.frozen.take().is_some() {
                    cleared_selection = true;
                }
            }
            if cleared_selection {
                app.notify("selección de log limpiada");
            } else if app.focused_output != Pane::Logs {
                app.focused_output = Pane::Logs;
                app.notify("retornando a logs de servicio");
            } else if app.focus == FocusPane::Activity {
                app.focus = FocusPane::Logs;
                app.notify("foco: logs");
            } else if app.focus != FocusPane::Projects {
                app.focus = FocusPane::Projects;
                app.notify("foco: lista de proyectos");
            } else if !app.marked.is_empty() {
                app.clear_marks();
                app.notify("selección múltiple limpiada");
            } else {
                app.overlay = Overlay::Confirm(Confirm::Quit);
            }
        }
        KeyCode::Enter => {
            if app.focus == FocusPane::Projects {
                app.focus = FocusPane::Logs;
                let label = app.label_of(app.selected);
                app.notify(format!(
                    "logs de {} enfocados (usa ↑↓←→ para scroll, Esc volver)",
                    label
                ));
            } else if app.focus == FocusPane::Activity {
                let cmd = BottomCmd::ALL[app.command_chip_index.min(BottomCmd::ALL.len() - 1)];
                execute_chip(app, cmd);
            }
        }
        KeyCode::Char('q') => app.overlay = Overlay::Confirm(Confirm::Quit),
        // Quick filter presets for Java logs / diagnostics
        KeyCode::Char('1') | KeyCode::Char('E') => {
            if app.logs.filter.as_deref() == Some("ERROR") {
                app.logs.filter = None;
                app.notify("filtro ERROR quitado");
            } else {
                app.logs.filter = Some("ERROR".to_string());
                app.notify("filtro rápido: ERROR");
            }
        }
        KeyCode::Char('2') | KeyCode::Char('W') => {
            if app.logs.filter.as_deref() == Some("WARN") {
                app.logs.filter = None;
                app.notify("filtro WARN quitado");
            } else {
                app.logs.filter = Some("WARN".to_string());
                app.notify("filtro rápido: WARN");
            }
        }
        KeyCode::Char('0') => {
            app.logs.filter = None;
            app.notify("filtro quitado");
        }
        // The universal "redraw" key: recovers instantly if anything ever smears.
        KeyCode::Char('l') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            app.force_redraw = true;
            app.notify("pantalla repintada");
        }
        KeyCode::Char('?') | KeyCode::F(1) => app.overlay = Overlay::Help,

        KeyCode::Up | KeyCode::Char('k') | KeyCode::Char('K') => match app.focus {
            FocusPane::Projects => {
                let is_shift = key.modifiers.contains(KeyModifiers::SHIFT)
                    || matches!(key.code, KeyCode::Char('K'));
                if is_shift {
                    if app.is_service(app.selected) {
                        app.marked.insert(app.selected);
                    }
                    move_selection(app, -1);
                    if app.is_service(app.selected) {
                        app.marked.insert(app.selected);
                    }
                    app.notify(format!("{} servicios marcados", app.marked.len()));
                } else {
                    move_selection(app, -1);
                    app.selection_anchor = app.selected;
                }
            }
            FocusPane::Logs => {
                let is_shift = key.modifiers.contains(KeyModifiers::SHIFT)
                    || matches!(key.code, KeyCode::Char('K'));
                let focused_output = app.focused_output;
                let notify_line = {
                    let view = output_view_mut(app, focused_output);
                    if is_shift || view.visual_mode {
                        let anchor = match view.selection {
                            Some((a, _)) => a,
                            None => view.cursor,
                        };
                        view.cursor.line = view.cursor.line.saturating_sub(1);
                        view.selection = Some((anchor, view.cursor));
                        Some(view.cursor.line)
                    } else {
                        view.follow = false;
                        view.scroll = view.scroll.saturating_add(1);
                        view.cursor.line = view.cursor.line.saturating_sub(1);
                        None
                    }
                };
                if let Some(line) = notify_line {
                    app.notify(format!("selección: línea {}", line));
                }
            }
            FocusPane::Activity => {
                app.focus = FocusPane::Logs;
                app.notify("foco: logs");
            }
        },
        KeyCode::Down | KeyCode::Char('j') | KeyCode::Char('J') => match app.focus {
            FocusPane::Projects => {
                let is_shift = key.modifiers.contains(KeyModifiers::SHIFT)
                    || matches!(key.code, KeyCode::Char('J'));
                if is_shift {
                    if app.is_service(app.selected) {
                        app.marked.insert(app.selected);
                    }
                    move_selection(app, 1);
                    if app.is_service(app.selected) {
                        app.marked.insert(app.selected);
                    }
                    app.notify(format!("{} servicios marcados", app.marked.len()));
                } else {
                    move_selection(app, 1);
                    app.selection_anchor = app.selected;
                }
            }
            FocusPane::Logs => {
                let is_shift = key.modifiers.contains(KeyModifiers::SHIFT)
                    || matches!(key.code, KeyCode::Char('J'));
                let focused_output = app.focused_output;
                let notify_line = {
                    let view = output_view_mut(app, focused_output);
                    if is_shift || view.visual_mode {
                        let anchor = match view.selection {
                            Some((a, _)) => a,
                            None => view.cursor,
                        };
                        view.cursor.line = view.cursor.line.saturating_add(1);
                        view.selection = Some((anchor, view.cursor));
                        Some(view.cursor.line)
                    } else {
                        view.scroll = view.scroll.saturating_sub(1);
                        if view.scroll == 0 {
                            view.follow = true;
                        }
                        view.cursor.line = view.cursor.line.saturating_add(1);
                        None
                    }
                };
                if let Some(line) = notify_line {
                    app.notify(format!("selección: línea {}", line));
                }
            }
            FocusPane::Activity => {
                let view = &mut app.activity;
                view.scroll = view.scroll.saturating_sub(1);
                if view.scroll == 0 {
                    view.follow = true;
                }
            }
        },

        // Space toggles selection on the current service for batch operations; Shift+Space selects range
        KeyCode::Char(' ') => {
            if key.modifiers.contains(KeyModifiers::SHIFT) {
                app.select_range_to(app.selected);
            } else if !app.is_service(app.selected) {
                app.notify("solo se pueden marcar servicios, no repositorios");
            } else {
                app.toggle_mark_selected();
                app.selection_anchor = app.selected;
                let is_marked = app.marked.contains(&app.selected);
                let label = app.label_of(app.selected);
                let count = app.marked.len();
                if is_marked {
                    app.notify(format!("+ {} marcado ({} seleccionados)", label, count));
                } else {
                    app.notify(format!("- {} desmarcado ({} seleccionados)", label, count));
                }
            }
        }
        KeyCode::Char('*') | KeyCode::Char('V') => {
            app.toggle_mark_all();
            let count = app.marked.len();
            if count == 0 {
                app.notify("todos los servicios desmarcados");
            } else {
                app.notify(format!(
                    "todos los servicios marcados ({} seleccionados)",
                    count
                ));
            }
        }

        // Killing a process tree takes a moment, so these run detached: the UI keeps
        // repainting and the status line reports what is happening.
        KeyCode::Char('r') => {
            let targets = app.target_service_indices();
            if targets.is_empty() {
                app.notify("no hay servicios seleccionados");
            } else if targets.len() == 1 {
                spawn_action_idx(app, targets[0], "reiniciando", |sup, i| sup.restart(i));
            } else {
                app.notify(format!(
                    "reiniciando {} servicios seleccionados en orden…",
                    targets.len()
                ));
                let sup = app.sup.clone();
                std::thread::spawn(move || {
                    for i in targets.iter().rev() {
                        sup.stop(*i);
                    }
                    sup.start_sequence(&targets);
                });
            }
        }
        KeyCode::Char('s') => {
            let targets = app.target_service_indices();
            if targets.is_empty() {
                app.notify("no hay servicios seleccionados");
            } else if targets.len() == 1 {
                spawn_action_idx(app, targets[0], "deteniendo", |sup, i| sup.stop(i));
            } else {
                app.notify(format!(
                    "deteniendo {} servicios seleccionados…",
                    targets.len()
                ));
                let sup = app.sup.clone();
                std::thread::spawn(move || {
                    for i in targets {
                        sup.stop(i);
                    }
                });
            }
        }
        KeyCode::Char('a') => {
            let targets = app.target_service_indices();
            if targets.is_empty() {
                app.notify("no hay servicios seleccionados");
            } else if targets.len() == 1 {
                spawn_action_idx(app, targets[0], "arrancando", |sup, i| sup.start(i));
            } else {
                app.notify(format!(
                    "arrancando {} servicios seleccionados…",
                    targets.len()
                ));
                let sup = app.sup.clone();
                std::thread::spawn(move || sup.start_sequence(&targets));
            }
        }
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
                // restart loop would let a dependent service start before its gates.
                let running = sup.running_indices();
                for i in running.iter().rev() {
                    sup.stop(*i);
                }
                sup.start_sequence(&running);
            });
        }

        KeyCode::Char('l') => {
            if !app.marked.is_empty() {
                let targets = app.target_service_indices();
                for i in &targets {
                    app.sup.clear_logs(*i);
                }
                reset_output_view(app, Pane::Logs);
                app.notify(format!("logs de {} servicios limpiados", targets.len()));
            } else {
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
        }
        KeyCode::Char('L') => {
            app.sup.clear_all_logs();
            reset_output_view(app, Pane::Logs);
            app.notify("todo limpiado");
        }
        KeyCode::Char('y') => {
            let focused = app.focused_output;
            if output_view(app, focused).selection.is_some() {
                copy_selection(app, focused);
            } else if !app.marked.is_empty() {
                let targets = app.target_service_indices();
                let mut combined = String::new();
                for i in &targets {
                    let label = app.label_of(*i);
                    let text = app.sup.logs_text(*i);
                    if !text.is_empty() {
                        if !combined.is_empty() {
                            combined.push_str("\n\n========================================\n");
                        }
                        combined.push_str(&format!("=== LOGS: {} ===\n", label));
                        combined.push_str(&text);
                    }
                }
                copy_text(app, &combined);
                app.notify(format!(
                    "logs de {} servicios copiados al portapapeles",
                    targets.len()
                ));
            } else {
                let text = match focused {
                    Pane::Logs => app.sup.logs_text(app.selected),
                    Pane::Tasks => app.sup.task_log_text(app.selected),
                    Pane::Commands => command_output_text(app),
                };
                copy_text(app, &text);
            }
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
        KeyCode::Char('T') => run_tenant_job(app),
        KeyCode::Char('m') => open_memory_editor(app),
        KeyCode::Char('F') | KeyCode::Char('Z') => {
            app.logs_maximized = !app.logs_maximized;
            if app.logs_maximized {
                app.focus = FocusPane::Logs;
            }
            app.notify(if app.logs_maximized {
                "modo logs maximizado (100% pantalla)"
            } else {
                "vista estándar restaurada"
            });
        }
        KeyCode::Tab => {
            if app.logs_maximized {
                app.logs_maximized = false;
                app.notify("vista estándar restaurada");
            } else {
                app.focus = match app.focus {
                    FocusPane::Projects => FocusPane::Logs,
                    FocusPane::Logs => {
                        let has_activity =
                            app.activity.body.width >= 20 || app.activity.body.height > 0;
                        if has_activity {
                            FocusPane::Activity
                        } else {
                            FocusPane::Projects
                        }
                    }
                    FocusPane::Activity => FocusPane::Projects,
                };
                match app.focus {
                    FocusPane::Projects => app.notify("foco: proyectos [↑↓ navegar]"),
                    FocusPane::Logs => app.notify("foco: logs [↑↓←→ navegar logs]"),
                    FocusPane::Activity => {
                        let chip = BottomCmd::ALL[app
                            .command_chip_index
                            .min(BottomCmd::ALL.len().saturating_sub(1))];
                        app.notify(format!(
                            "foco: comandos [←→ seleccionar · [{}] {}]",
                            chip.key(),
                            chip.label()
                        ));
                    }
                }
            }
        }
        KeyCode::BackTab => {
            app.focus = match app.focus {
                FocusPane::Projects => {
                    let has_activity =
                        app.activity.body.width >= 20 || app.activity.body.height > 0;
                    if has_activity {
                        FocusPane::Activity
                    } else {
                        FocusPane::Logs
                    }
                }
                FocusPane::Logs => FocusPane::Projects,
                FocusPane::Activity => FocusPane::Logs,
            };
            match app.focus {
                FocusPane::Projects => app.notify("foco: proyectos [↑↓ navegar]"),
                FocusPane::Logs => app.notify("foco: logs [↑↓←→ navegar logs]"),
                FocusPane::Activity => {
                    let chip = BottomCmd::ALL[app
                        .command_chip_index
                        .min(BottomCmd::ALL.len().saturating_sub(1))];
                    app.notify(format!(
                        "foco: comandos [←→ seleccionar · [{}] {}]",
                        chip.key(),
                        chip.label()
                    ));
                }
            }
        }

        // build / BOM / targets
        KeyCode::Char('b') => {
            let targets = app.target_service_indices();
            if targets.is_empty() {
                if !app.is_service(app.selected) && is_bom_project(app, app.selected) {
                    app.notify("compilando BOM…");
                    spawn_job(app, "BOM install", |sup| {
                        sup.compile_bom(false);
                    });
                    return None;
                }
                app.notify("esto es un repositorio, no un servicio");
                return None;
            } else if targets.len() == 1 {
                let idx = targets[0];
                let alias = app.label_of(idx);
                app.notify(format!("compilando {}…", alias));
                spawn_job(app, format!("build {}", alias), move |sup| sup.build(idx));
            } else {
                let n = targets.len();
                app.notify(format!("compilando {} servicios seleccionados…", n));
                spawn_job(app, format!("build {} servicios", n), move |sup| {
                    for idx in targets {
                        sup.build(idx);
                    }
                });
            }
        }
        KeyCode::Char('B') => {
            let targets = app.target_service_indices();
            if !app.marked.is_empty() {
                let n = targets.len();
                app.notify(format!("reinstalando BOM y reiniciando {} servicios…", n));
                spawn_job(app, format!("BOM + restart ({} svc)", n), move |sup| {
                    sup.rebuild_bom_and_restart_targets(&targets, false);
                });
            } else {
                app.notify("reinstalando el BOM…");
                spawn_job(app, "BOM install", |sup| sup.rebuild_bom_and_restart(false));
            }
        }
        // The two that cost real time ask first.
        KeyCode::Char('C') => app.overlay = Overlay::Confirm(Confirm::BomClean),
        KeyCode::Char('H') => app.overlay = Overlay::Confirm(Confirm::NukeTargets),
        KeyCode::Char('X') => app.overlay = Overlay::Confirm(Confirm::NukeTargets),

        KeyCode::Left => {
            match app.focus {
                FocusPane::Projects => {
                    // Already in leftmost pane
                }
                FocusPane::Logs => {
                    let is_shift = key.modifiers.contains(KeyModifiers::SHIFT);
                    let focused_output = app.focused_output;
                    let mut action = 0; // 0: none, 1: notify col, 2: to projects
                    let mut col_val = 0;
                    {
                        let view = output_view_mut(app, focused_output);
                        if is_shift || view.visual_mode {
                            let anchor = match view.selection {
                                Some((a, _)) => a,
                                None => view.cursor,
                            };
                            view.cursor.col = view.cursor.col.saturating_sub(1);
                            view.selection = Some((anchor, view.cursor));
                            action = 1;
                            col_val = view.cursor.col;
                        } else if view.horizontal_scroll > 0 {
                            view.horizontal_scroll = view.horizontal_scroll.saturating_sub(12);
                            view.cursor.col = view.cursor.col.saturating_sub(12);
                        } else {
                            action = 2;
                        }
                    }
                    if action == 1 {
                        app.notify(format!("selección: col {}", col_val));
                    } else if action == 2 {
                        app.focus = FocusPane::Projects;
                        app.notify("foco: lista de proyectos");
                    }
                }
                FocusPane::Activity => {
                    let len = BottomCmd::ALL.len();
                    if app.command_chip_index == 0 {
                        app.command_chip_index = len.saturating_sub(1);
                    } else {
                        app.command_chip_index = app.command_chip_index.saturating_sub(1);
                    }
                    let chip = BottomCmd::ALL[app.command_chip_index];
                    app.notify(format!(
                        "comando: [{}] {}  (Enter ejecutar)",
                        chip.key(),
                        chip.label()
                    ));
                }
            }
        }
        KeyCode::Right => match app.focus {
            FocusPane::Projects => {
                app.focus = FocusPane::Logs;
                let label = app.label_of(app.selected);
                app.notify(format!(
                    "logs de {} enfocados (usa ↑↓←→ para scroll, Esc volver)",
                    label
                ));
            }
            FocusPane::Logs => {
                let is_shift = key.modifiers.contains(KeyModifiers::SHIFT);
                let focused_output = app.focused_output;
                let notify_col = {
                    let view = output_view_mut(app, focused_output);
                    if is_shift || view.visual_mode {
                        let anchor = match view.selection {
                            Some((a, _)) => a,
                            None => view.cursor,
                        };
                        view.cursor.col = view.cursor.col.saturating_add(1);
                        view.selection = Some((anchor, view.cursor));
                        Some(view.cursor.col)
                    } else {
                        view.horizontal_scroll = view.horizontal_scroll.saturating_add(12);
                        view.cursor.col = view.cursor.col.saturating_add(12);
                        None
                    }
                };
                if let Some(col) = notify_col {
                    app.notify(format!("selección: col {}", col));
                }
            }
            FocusPane::Activity => {
                let len = BottomCmd::ALL.len();
                app.command_chip_index = (app.command_chip_index + 1) % len;
                let chip = BottomCmd::ALL[app.command_chip_index];
                app.notify(format!(
                    "comando: [{}] {}  (Enter ejecutar)",
                    chip.key(),
                    chip.label()
                ));
            }
        },
        KeyCode::Char('v') => {
            if app.focus == FocusPane::Logs || app.focus == FocusPane::Activity {
                let focused_output = app.focused_output;
                let is_now_visual = {
                    let view = output_view_mut(app, focused_output);
                    view.visual_mode = !view.visual_mode;
                    if view.visual_mode {
                        view.selection = Some((view.cursor, view.cursor));
                    } else {
                        view.selection = None;
                    }
                    view.visual_mode
                };
                if is_now_visual {
                    app.notify("modo selección [flechas extender, 'y' copiar, Esc cancelar]");
                } else {
                    app.notify("modo selección cancelado");
                }
            }
        }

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
        KeyCode::PageUp => match app.focus {
            FocusPane::Projects => {
                move_selection(app, -10);
                app.selection_anchor = app.selected;
            }
            FocusPane::Logs | FocusPane::Activity => {
                let focused_output = app.focused_output;
                let view = output_view_mut(app, focused_output);
                view.follow = false;
                view.scroll = view.scroll.saturating_add(20);
            }
        },
        KeyCode::PageDown => match app.focus {
            FocusPane::Projects => {
                move_selection(app, 10);
                app.selection_anchor = app.selected;
            }
            FocusPane::Logs | FocusPane::Activity => {
                let focused_output = app.focused_output;
                let view = output_view_mut(app, focused_output);
                view.scroll = view.scroll.saturating_sub(20);
                if view.scroll == 0 {
                    view.follow = true;
                }
            }
        },
        KeyCode::Home => match app.focus {
            FocusPane::Projects => {
                if let Some(first) = app.order.first().copied() {
                    app.selected = first;
                    app.selection_anchor = first;
                }
            }
            FocusPane::Logs | FocusPane::Activity => {
                let focused_output = app.focused_output;
                let view = output_view_mut(app, focused_output);
                view.horizontal_scroll = 0;
                view.follow = false;
                view.scroll = usize::MAX / 2;
            }
        },
        KeyCode::End => match app.focus {
            FocusPane::Projects => {
                if let Some(last) = app.order.last().copied() {
                    app.selected = last;
                    app.selection_anchor = last;
                }
            }
            FocusPane::Logs | FocusPane::Activity => {
                let focused_output = app.focused_output;
                let view = output_view_mut(app, focused_output);
                view.horizontal_scroll = 0;
                view.scroll = 0;
                view.follow = true;
            }
        },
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
    let trimmed = command_line.trim();
    if trimmed.eq_ignore_ascii_case("up tenant --migrate-only")
        || trimmed.eq_ignore_ascii_case("tg up tenant --migrate-only")
        || trimmed.eq_ignore_ascii_case("tenant")
    {
        run_tenant_job(app);
        return;
    }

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
    let manifest = crate::modules::services::project_manifest();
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
        let mut command = Command::new(executable);
        if let Some(manifest) = manifest.filter(|_| {
            !arguments
                .iter()
                .any(|argument| argument == "--project" || argument.starts_with("--project="))
        }) {
            command.arg("--project").arg(manifest);
        }
        let child = command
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
        .filter(|service| service.runner == crate::modules::services::Runner::Maven)
        .collect();
    services.push(crate::modules::services::tenant());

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
        replace_input: true,
        error: None,
    };
    sync_memory_editor(app, &mut editor);
    app.overlay = Overlay::Memory(editor);
}

fn sync_memory_editor(app: &App, editor: &mut MemoryEditor) {
    let Some(service) = editor.services.get(editor.cursor) else {
        return;
    };
    let limits = app.sup.heap_for(&service.alias);
    editor.max_input = limits.max_mb.to_string();
    editor.min_input = limits.min_mb.to_string();
    editor.replace_input = true;
    editor.error = None;
}

fn move_memory_service(app: &App, editor: &mut MemoryEditor, direction: isize) {
    let Some(service) = editor.services.get(editor.cursor) else {
        return;
    };
    let limits = app.sup.heap_for(&service.alias);
    if editor.max_input != limits.max_mb.to_string()
        || editor.min_input != limits.min_mb.to_string()
    {
        editor.error =
            Some("Guarda con Enter antes de cambiar de servicio; Esc descarta la edición.".into());
        return;
    }
    editor.cursor =
        (editor.cursor as isize + direction).rem_euclid(editor.services.len() as isize) as usize;
    sync_memory_editor(app, editor);
}

fn edit_memory_field(editor: &mut MemoryEditor, character: char) {
    if !character.is_ascii_digit() {
        return;
    }
    let input = match editor.field {
        MemoryField::Max => &mut editor.max_input,
        MemoryField::Min => &mut editor.min_input,
    };
    if editor.replace_input {
        input.clear();
    }
    input.push(character);
    editor.replace_input = false;
    editor.error = None;
}

fn delete_memory_character(editor: &mut MemoryEditor) {
    if editor.replace_input {
        match editor.field {
            MemoryField::Max => editor.max_input.clear(),
            MemoryField::Min => editor.min_input.clear(),
        }
        editor.replace_input = false;
        editor.error = None;
        return;
    }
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
    let limits = HeapLimits { max_mb, min_mb };
    limits.validate().map_err(|error| error.to_string())?;
    Ok(limits)
}

fn save_memory_limits(
    app: &mut App,
    service: Service,
    limits: HeapLimits,
) -> Result<String, String> {
    let mut config = Config::load().map_err(|error| error.to_string())?;
    config.heap.insert(service.alias.to_string(), limits);
    let path = config.save().map_err(|error| error.to_string())?;
    app.sup.update_heap(&service.alias, limits);
    Ok(path.display().to_string())
}

fn submit_memory_editor(app: &mut App, mut editor: MemoryEditor, apply_now: bool) {
    let Some(service) = editor.services.get(editor.cursor).cloned() else {
        return;
    };
    if apply_now && app.busy.lock().expect("busy").is_some() {
        editor.error = Some("Espera a que termine la operación actual para reiniciar.".into());
        app.overlay = Overlay::Memory(editor);
        return;
    }
    let result = parse_memory_limits(&editor)
        .and_then(|limits| save_memory_limits(app, service.clone(), limits));
    match result {
        Ok(_) => {
            let running_index = app
                .sup
                .states
                .lock()
                .expect("supervisor")
                .iter()
                .position(|state| state.svc.alias == service.alias && state.status.is_running());
            if apply_now {
                if let Some(index) = running_index {
                    app.notify(format!("memoria guardada · reiniciando {}…", service.alias));
                    spawn_job(
                        app,
                        format!("aplicando memoria de {}", service.alias),
                        move |supervisor| supervisor.restart(index),
                    );
                    return;
                }
            }
            app.notify(if running_index.is_some() {
                format!(
                    "{}: memoria guardada, pendiente de reinicio · m y Ctrl+R para aplicarla",
                    service.alias
                )
            } else {
                format!(
                    "{}: memoria guardada para el próximo arranque",
                    service.alias
                )
            });
        }
        Err(error) => {
            editor.error = Some(error);
            app.overlay = Overlay::Memory(editor);
        }
    }
}

fn handle_overlay_key(app: &mut App, key: KeyEvent) {
    match std::mem::replace(&mut app.overlay, Overlay::None) {
        Overlay::None => {}
        Overlay::Help => {
            match key.code {
                KeyCode::Up => app.help_scroll = app.help_scroll.saturating_sub(1),
                KeyCode::Down => app.help_scroll = app.help_scroll.saturating_add(1),
                KeyCode::PageUp => app.help_scroll = app.help_scroll.saturating_sub(10),
                KeyCode::PageDown => app.help_scroll = app.help_scroll.saturating_add(10),
                KeyCode::Home => app.help_scroll = 0,
                _ => {
                    app.help_scroll = 0;
                    return;
                }
            }
            app.overlay = Overlay::Help;
        }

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
                move_memory_service(app, &mut editor, -1);
                app.overlay = Overlay::Memory(editor);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                move_memory_service(app, &mut editor, 1);
                app.overlay = Overlay::Memory(editor);
            }
            KeyCode::Tab | KeyCode::Left | KeyCode::Right => {
                editor.field = match editor.field {
                    MemoryField::Max => MemoryField::Min,
                    MemoryField::Min => MemoryField::Max,
                };
                editor.replace_input = true;
                app.overlay = Overlay::Memory(editor);
            }
            KeyCode::Backspace => {
                delete_memory_character(&mut editor);
                app.overlay = Overlay::Memory(editor);
            }
            KeyCode::Char('r') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                submit_memory_editor(app, editor, true);
            }
            KeyCode::Char(character) => {
                edit_memory_field(&mut editor, character);
                app.overlay = Overlay::Memory(editor);
            }
            KeyCode::Enter => {
                submit_memory_editor(app, editor, false);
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
            let targets = app.target_service_indices();
            if !app.marked.is_empty() {
                let n = targets.len();
                app.notify(format!("BOM desde cero y reiniciando {} servicios…", n));
                spawn_job(
                    app,
                    format!("BOM clean + restart ({} svc)", n),
                    move |sup| sup.rebuild_bom_and_restart_targets(&targets, true),
                );
            } else {
                app.notify("BOM desde cero…");
                spawn_job(app, "BOM clean install", |sup| {
                    sup.rebuild_bom_and_restart(true)
                });
            }
        }
        Confirm::NukeTargets => {
            app.notify("borrando todos los target…");
            spawn_job(app, "borrando target", |sup| sup.nuke_all_and_rebuild());
        }
    }
}

fn is_bom_project(app: &App, index: usize) -> bool {
    let label = app.label_of(index);
    if label.eq_ignore_ascii_case("bom") || label.starts_with("bom-") {
        return true;
    }
    app.repo_of(index)
        .and_then(|r| app.git.path_of(r))
        .map(|p| {
            p.file_name()
                .map(|n| {
                    let name = n.to_string_lossy();
                    name.eq_ignore_ascii_case("bom") || name.starts_with("bom-")
                })
                .unwrap_or(false)
        })
        .unwrap_or(false)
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

fn run_tenant_job(app: &mut App) {
    use std::io::BufRead;
    use std::process::{Command, Stdio};
    use std::sync::atomic::Ordering;

    if app.tenant_running.load(Ordering::SeqCst) {
        app.notify("tenant ya se está ejecutando…");
        return;
    }
    app.tenant_running.store(true, Ordering::SeqCst);

    // Select tenant row in sidebar if found
    for p in &app.order {
        let lbl = app.label_of(*p);
        if lbl.eq_ignore_ascii_case("tenant") || lbl.eq_ignore_ascii_case("svc-tenant") {
            app.selected = *p;
            app.selection_anchor = *p;
            break;
        }
    }

    let tenant_logs = app.tenant_logs.clone();
    let tenant_running = app.tenant_running.clone();
    let busy = app.busy.clone();
    *busy.lock().expect("busy") = Some("svc-tenant (migraciones)".into());

    {
        let mut logs = tenant_logs.lock().expect("tenant logs");
        logs.clear();
        logs.push_back("== INICIANDO MIGRACIONES TENANT (Flyway / DB Init) ==".into());
    }
    app.notify("ejecutando migraciones tenant en SALIDA EN VIVO…");

    let heap = app.sup.heap_for("tenant");
    let manifest = crate::modules::services::project_manifest();

    std::thread::spawn(move || {
        let executable = match std::env::current_exe() {
            Ok(executable) => executable,
            Err(error) => {
                let mut logs = tenant_logs.lock().expect("tenant logs");
                logs.push_back(format!("!! No se encontró tg: {error}"));
                tenant_running.store(false, Ordering::SeqCst);
                *busy.lock().expect("busy") = None;
                return;
            }
        };
        let mut command = Command::new(executable);
        if let Some(manifest) = manifest {
            command.arg("--project").arg(manifest);
        }
        let mut child = match command
            .args([
                "up",
                "tenant",
                "--migrate-only",
                "--max-heap",
                &heap.max_mb.to_string(),
                "--min-heap",
                &heap.min_mb.to_string(),
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
        {
            Ok(c) => c,
            Err(e) => {
                let mut logs = tenant_logs.lock().expect("tenant logs");
                logs.push_back(format!("!! Error al lanzar tenant: {}", e));
                tenant_running.store(false, Ordering::SeqCst);
                *busy.lock().expect("busy") = None;
                return;
            }
        };

        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let t_logs = tenant_logs.clone();

        let out_handle = std::thread::spawn(move || {
            if let Some(stdout) = stdout {
                let reader = std::io::BufReader::new(stdout);
                for line in reader.lines() {
                    if let Ok(l) = line {
                        let clean = crate::modules::ansi::strip(&l);
                        let mut buffer = t_logs.lock().expect("tenant logs");
                        if buffer.len() >= 2000 {
                            buffer.pop_front();
                        }
                        buffer.push_back(clean);
                    }
                }
            }
        });

        let err_t_logs = tenant_logs.clone();
        let err_handle = std::thread::spawn(move || {
            if let Some(stderr) = stderr {
                let reader = std::io::BufReader::new(stderr);
                for line in reader.lines() {
                    if let Ok(l) = line {
                        let clean = crate::modules::ansi::strip(&l);
                        let mut buffer = err_t_logs.lock().expect("tenant logs");
                        if buffer.len() >= 2000 {
                            buffer.pop_front();
                        }
                        buffer.push_back(clean);
                    }
                }
            }
        });

        let _ = out_handle.join();
        let _ = err_handle.join();

        let status = child.wait();
        let mut buffer = tenant_logs.lock().expect("tenant logs");
        match status {
            Ok(s) if s.success() => {
                buffer.push_back("== MIGRACIONES TENANT COMPLETADAS CON ÉXITO ==".into());
            }
            Ok(s) => {
                buffer.push_back(format!(
                    "!! TENANT FINALIZÓ CON ERROR (código: {:?})",
                    s.code()
                ));
            }
            Err(e) => {
                buffer.push_back(format!("!! ERROR ESPERANDO A TENANT: {}", e));
            }
        }
        tenant_running.store(false, Ordering::SeqCst);
        *busy.lock().expect("busy") = None;
    });
}

fn spawn_action_idx(app: &mut App, idx: usize, verb: &str, action: fn(&Supervisor, usize)) {
    if !app.is_service(idx) {
        app.notify("esto es un repositorio, no un servicio");
        return;
    }
    let alias = app.label_of(idx);
    app.notify(format!("{} {}…", verb, alias));
    let sup = app.sup.clone();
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
    view.frozen = None;
}

fn toggle_mouse(app: &mut App) {
    app.mouse_on = !app.mouse_on;
    app.logs.selection = None;
    app.activity.selection = None;
    app.logs.frozen = None;
    app.activity.frozen = None;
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
        Constraint::Min(4),    // body
        Constraint::Length(3), // command bar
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
        Overlay::Help => draw_new_help(f, app),
        Overlay::Confirm(c) => draw_confirm(f, app, *c),
        Overlay::Tasks(palette) => draw_task_palette(f, app, palette),
        Overlay::Memory(editor) => draw_memory_editor(f, app, editor),
    }
    if app.command_help {
        draw_new_command_help(f, app);
    }
}

/// Main layout: navigation sidebar and live output.
fn draw_workspace(f: &mut Frame, app: &mut App, area: Rect) {
    if app.logs_maximized {
        // Maximized mode gives 100% of the screen area to SALIDA EN VIVO
        draw_live_logs(f, app, area);
        return;
    }

    let sidebar = sidebar_width(area.width);
    let columns =
        Layout::horizontal([Constraint::Length(sidebar), Constraint::Min(30)]).split(area);

    draw_project_sidebar(f, app, columns[0]);
    draw_live_logs(f, app, columns[1]);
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
            Style::default().fg(ACCENT).bold(),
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
        Span::styled(" TG ", Style::default().bg(BACKGROUND).fg(ACCENT).bold()),
        Span::styled("  CENTRO DE CONTROL", Style::default().fg(TEXT).bold()),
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
            Span::styled(
                " EN CURSO ",
                Style::default().bg(BACKGROUND).fg(BUSY).bold(),
            ),
            Span::styled(format!(" {}", clip(&job, 70)), Style::default().fg(TEXT)),
        ])
    } else if command_is_running(app) {
        Line::from(vec![
            Span::styled(
                " EN CURSO ",
                Style::default().bg(BACKGROUND).fg(BUSY).bold(),
            ),
            Span::styled(" comando CLI en curso", Style::default().fg(TEXT)),
        ])
    } else if !app.marked.is_empty() {
        let marked_names: Vec<String> = app
            .target_service_indices()
            .iter()
            .map(|i| app.label_of(*i))
            .collect();
        Line::from(vec![
            Span::styled(" MULTI-SELECCIÓN ", Style::default().bg(BACKGROUND).fg(ACCENT).bold()),
            Span::styled(
                format!(" {} servicio(s): {}  |  [a] arrancar · [s] parar · [r] reiniciar · [b] build · [Esc] limpiar",
                    app.marked.len(),
                    clip(&marked_names.join(", "), 40)
                ),
                Style::default().fg(TEXT).bold(),
            ),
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
    let title = if !app.marked.is_empty() {
        format!("PROYECTOS ({} marcados)", app.marked.len())
    } else {
        "PROYECTOS".to_string()
    };
    let is_focused = app.focus == FocusPane::Projects;
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Plain)
        .border_style(if is_focused {
            Style::default().fg(ACCENT).bold()
        } else {
            Style::default().fg(BORDER)
        })
        .style(Style::default().bg(PANEL))
        .title(Line::from(vec![Span::styled(
            format!(" {} ", title),
            if is_focused {
                Style::default().fg(ACCENT).bg(BACKGROUND).bold()
            } else {
                Style::default().fg(ACCENT).bold()
            },
        )]));
    let inner = block.inner(area);
    f.render_widget(block, area);
    if inner.width < 12 || inner.height == 0 {
        return;
    }

    let states = app.sup.states.lock().expect("supervisor");
    let rows = app.git.rows.lock().expect("gitcenter");
    let mut lines = Vec::with_capacity(order.len() + 2);
    let mut line_projects = Vec::with_capacity(order.len() + 2);
    for (row_index, project_index) in order.iter().enumerate() {
        if row_index == started && started < services {
            lines.push(Line::from(Span::styled(
                "-- SERVICIOS OPCIONALES --",
                Style::default().fg(DIM),
            )));
            line_projects.push(None);
        }
        if row_index == services && services < order.len() {
            lines.push(Line::from(Span::styled(
                "-- REPOSITORIOS --",
                Style::default().fg(DIM),
            )));
            line_projects.push(None);
        }

        let selected = *project_index == app.selected;
        let is_marked = app.marked.contains(project_index);
        let mark_prefix = if app.is_service(*project_index) {
            if is_marked {
                "[✓] "
            } else if !app.marked.is_empty() {
                "[ ] "
            } else {
                ""
            }
        } else {
            ""
        };
        let (glyph, glyph_color, name, status, detail) = if app.is_service(*project_index) {
            let Some(state) = states.get(*project_index) else {
                continue;
            };
            let (glyph, glyph_color) = dashboard_status_glyph(state.status);
            let detail = state
                .svc
                .port
                .map(|port| format!(":{}", port))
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
                "leyendo".into()
            };
            ("#", DIM, row.entry.name.clone(), "repo".into(), detail)
        };

        let row_background = if selected {
            if is_focused {
                PANEL_SELECTED
            } else {
                SELECTION_INACTIVE
            }
        } else if is_marked {
            MARKED_BACKGROUND
        } else {
            PANEL
        };
        let mut spans = vec![
            Span::styled(" ", Style::default().bg(row_background)),
            Span::styled(
                if selected { ">" } else { " " },
                Style::default().fg(ACCENT).bg(row_background),
            ),
        ];
        if !mark_prefix.is_empty() {
            spans.push(Span::styled(
                mark_prefix,
                Style::default()
                    .fg(if is_marked { OK } else { DIM })
                    .bg(row_background)
                    .bold(),
            ));
        }
        spans.extend([
            Span::styled(
                format!(" {} ", glyph),
                Style::default().fg(glyph_color).bg(row_background).bold(),
            ),
            Span::styled(
                clip(&name, if mark_prefix.is_empty() { 17 } else { 14 }),
                Style::default()
                    .fg(if selected && is_focused {
                        ACCENT
                    } else if selected {
                        TEXT
                    } else if is_marked {
                        OK
                    } else {
                        MUTED
                    })
                    .bg(row_background)
                    .bold(),
            ),
        ]);
        let mut line = Line::from(spans).style(Style::new().bg(row_background));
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
        line_projects.push(Some(*project_index));
    }

    let keep_selected_visible =
        if app.sidebar_selection != Some(app.selected) || app.sidebar_body.height != inner.height {
            line_projects
                .iter()
                .position(|project| *project == Some(app.selected))
                .map(|index| (index, 1))
        } else {
            None
        };
    app.sidebar_selection = Some(app.selected);
    let offset = window(
        &mut app.side_scroll,
        lines.len(),
        inner.height as usize,
        keep_selected_visible,
    );
    app.sidebar_body = inner;
    app.sidebar_on_screen = line_projects
        .into_iter()
        .skip(offset)
        .take(inner.height as usize)
        .collect();
    let visible: Vec<Line> = lines
        .into_iter()
        .skip(offset)
        .take(inner.height as usize)
        .collect();
    f.render_widget(Paragraph::new(visible), inner);
}

#[allow(dead_code)]
fn draw_selected_project(f: &mut Frame, app: &App, area: Rect) {
    let block = panel("SELECTED PROJECT");
    let inner = block.inner(area);
    f.render_widget(block, area);
    if inner.width < 20 || inner.height < 1 {
        return;
    }

    let selected = app.selected;
    let service = {
        let states = app.sup.states.lock().expect("supervisor");
        states.get(selected).map(|state| {
            (
                state.svc.clone(),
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
        let mut row1 = vec![
            Span::styled(glyph, Style::default().fg(status_color).bold()),
            Span::styled(
                format!("  {}", service.alias),
                Style::default().fg(TEXT).bold(),
            ),
            Span::styled(
                format!("  {}", dashboard_status_label(status)),
                Style::default().fg(status_color),
            ),
        ];
        if let Some(port) = service.port {
            row1.push(Span::styled(
                format!("  :{}", port),
                Style::default().fg(ACCENT).bold(),
            ));
        }
        if let Some(limits) = app.sup.heap_of(&service) {
            row1.push(Span::styled(
                format!("  JVM {}/{}M", limits.max_mb, limits.min_mb),
                Style::default().fg(MUTED),
            ));
        }
        if app.sup.heap_pending(&service) {
            row1.push(Span::styled(
                "  memoria pendiente",
                Style::default().fg(BUSY).bold(),
            ));
        }
        row1.push(Span::styled(
            format!("  · {} lín.", log_count),
            Style::default().fg(DIM),
        ));
        if restarts > 0 {
            row1.push(Span::styled(
                format!("  · {} restarts", restarts),
                Style::default().fg(BUSY),
            ));
        }
        if let Some(task) = task_running {
            row1.push(Span::styled(
                format!("  · task: {}", task),
                Style::default().fg(BUSY),
            ));
        }
        if let Some((_, scanned, branch, counts)) = &repository {
            if *scanned {
                row1.push(Span::styled(
                    format!("  · {}", branch),
                    Style::default().fg(ACCENT),
                ));
                if !counts.is_empty() {
                    row1.push(Span::styled(
                        format!(" ({})", counts),
                        Style::default().fg(BUSY),
                    ));
                }
            }
        }
        lines.push(Line::from(row1));

        let action_hint = if !app.marked.is_empty() {
            format!(
                "MULTI-SELECCIÓN ({} marcados): [a] start  [r] restart  [s] stop  [b] build  [B] bom  [Esc] limpiar",
                app.marked.len()
            )
        } else {
            let url_str = app
                .sup
                .url_of(selected)
                .map(|u| format!("  [o] {}", u))
                .unwrap_or_default();
            format!(
                "[a] start  [r] restart  [s] stop  [b] build  [l] limpiar log  [F/Tab] maximizar{}",
                url_str
            )
        };
        lines.push(Line::from(Span::styled(
            action_hint,
            Style::default().fg(if !app.marked.is_empty() {
                ACCENT
            } else {
                MUTED
            }),
        )));
    } else if let Some((name, scanned, branch, counts)) = repository {
        let is_tenant =
            name.eq_ignore_ascii_case("tenant") || name.eq_ignore_ascii_case("svc-tenant");
        let is_bom = is_bom_project(app, selected);
        let mut row1 = vec![
            Span::styled("#", Style::default().fg(DIM).bold()),
            Span::styled(format!("  {}", name), Style::default().fg(TEXT).bold()),
        ];
        if is_tenant {
            let is_run = app.tenant_running.load(std::sync::atomic::Ordering::SeqCst);
            row1.push(Span::styled(
                "  Flyway DB Migrations",
                Style::default().fg(if is_run { BUSY } else { OK }),
            ));
        } else if is_bom {
            row1.push(Span::styled(
                "  Bill of Materials",
                Style::default().fg(ACCENT),
            ));
        } else {
            row1.push(Span::styled("  repositorio", Style::default().fg(MUTED)));
        }
        if scanned {
            row1.push(Span::styled(
                format!("  · {}", branch),
                Style::default().fg(ACCENT),
            ));
            if !counts.is_empty() {
                row1.push(Span::styled(
                    format!(" ({})", counts),
                    Style::default().fg(BUSY),
                ));
            } else {
                row1.push(Span::styled(" (clean)", Style::default().fg(OK)));
            }
        }
        lines.push(Line::from(row1));

        let action_hint = if is_tenant {
            "[T] Ejecutar migraciones tenant en SALIDA EN VIVO  ·  [b] build  ·  [e] abrir carpeta"
        } else if is_bom {
            "[b] Compilar BOM standalone  ·  [B] BOM + restart  ·  [C] BOM clean"
        } else {
            "[e] Abrir carpeta  ·  [:] Ejecutar comando tg  ·  [g o] Abrir GitLab"
        };
        lines.push(Line::from(Span::styled(
            action_hint,
            Style::default().fg(MUTED),
        )));
    } else {
        lines.push(Line::from(Span::styled(
            "No project selected",
            Style::default().fg(MUTED),
        )));
    }
    f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: true }), inner);
}

fn draw_live_logs(f: &mut Frame, app: &mut App, area: Rect) {
    if app.focused_output == Pane::Commands {
        let session = app.command_session.clone();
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
        let is_focused = app.focus == FocusPane::Logs;
        let command = output.current.as_deref().unwrap_or("tg");
        let title = Line::from(vec![
            Span::styled(
                " CLI OUTPUT ",
                if is_focused {
                    Style::default().fg(ACCENT).bg(BACKGROUND).bold()
                } else {
                    Style::default().fg(TEXT).bold()
                },
            ),
            Span::styled(
                format!(" {} ", clip(command, 30)),
                Style::default().fg(ACCENT).bold(),
            ),
            Span::styled(format!("· {} ", status), Style::default().fg(color).bold()),
            Span::styled(" [Esc] volver a logs", Style::default().fg(MUTED)),
        ]);
        render_buffer(
            f,
            app,
            Pane::Commands,
            area,
            &output.lines,
            output.dropped,
            40_000,
            title,
        );
        return;
    }

    if app.focused_output == Pane::Tasks && app.is_service(app.selected) {
        let states_handle = Arc::clone(&app.sup.states);
        let states = states_handle.lock().expect("supervisor");
        if let Some(state) = states.get(app.selected) {
            if !state.task_log.is_empty() {
                let is_focused = app.focus == FocusPane::Logs;
                let title = Line::from(vec![
                    Span::styled(
                        " TASK OUTPUT ",
                        if is_focused {
                            Style::default().fg(ACCENT).bg(BACKGROUND).bold()
                        } else {
                            Style::default().fg(TEXT).bold()
                        },
                    ),
                    Span::styled(
                        format!(" {} ", state.svc.alias),
                        Style::default().fg(ACCENT).bold(),
                    ),
                    Span::styled(" [Esc] volver a logs", Style::default().fg(MUTED)),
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

    if app.is_service(app.selected) {
        let state_index = app.selected;
        let states_handle = Arc::clone(&app.sup.states);
        let states = states_handle.lock().expect("supervisor");
        let Some(state) = states.get(state_index) else {
            return;
        };
        app.pane = Pane::Logs;
        let (glyph, color) = dashboard_status_glyph(state.status);
        let is_focused = app.focus == FocusPane::Logs;
        let mut title = vec![
            Span::styled(format!(" {} ", glyph), Style::default().fg(color).bold()),
            Span::styled(
                " SALIDA EN VIVO ",
                if is_focused {
                    Style::default().fg(ACCENT).bg(BACKGROUND).bold()
                } else {
                    Style::default().fg(TEXT).bold()
                },
            ),
            Span::styled(
                format!(" {} ", state.svc.alias),
                Style::default().fg(TEXT).bold(),
            ),
        ];
        if let Some(port) = state.svc.port {
            title.push(Span::styled(
                format!(":{} ", port),
                Style::default().fg(ACCENT).bold(),
            ));
        }
        if let Some(limits) = app.sup.heap_of(&state.svc) {
            title.push(Span::styled(
                format!("JVM {}/{}M ", limits.max_mb, limits.min_mb),
                Style::default().fg(MUTED),
            ));
        }
        if app.sup.heap_pending(&state.svc) {
            title.push(Span::styled(
                "memoria pendiente ",
                Style::default().fg(BUSY).bold(),
            ));
        }
        if let Some(repo_idx) = app.repo_of(state_index) {
            if let Ok(rows) = app.git.rows.lock() {
                if let Some(row) = rows.get(repo_idx) {
                    if row.scanned && !row.snap.branch.is_empty() {
                        title.push(Span::styled(
                            format!("⎇ {} ", row.snap.branch),
                            Style::default().fg(ACCENT),
                        ));
                    }
                }
            }
        }
        if state.restarts > 0 {
            title.push(Span::styled(
                format!("{} restarts ", state.restarts),
                Style::default().fg(BUSY),
            ));
        }
        title.push(Span::styled(
            format!("· {} lín. ", state.logs.len()),
            Style::default().fg(DIM),
        ));
        if let Some(filter) = &app.logs.filter {
            title.push(Span::styled(
                format!("filter:{} ", filter),
                Style::default().fg(BUSY),
            ));
        }
        if !app.logs.follow {
            title.push(Span::styled("paused ", Style::default().fg(BUSY)));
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
    } else {
        let label = app.label_of(app.selected);
        let is_tenant =
            label.eq_ignore_ascii_case("tenant") || label.eq_ignore_ascii_case("svc-tenant");
        let is_bom = is_bom_project(app, app.selected);

        if is_tenant {
            let logs_handle = Arc::clone(&app.tenant_logs);
            let logs = logs_handle.lock().expect("tenant logs");
            let is_running = app.tenant_running.load(std::sync::atomic::Ordering::SeqCst);
            app.pane = Pane::Logs;
            let is_focused = app.focus == FocusPane::Logs;
            let mut title = vec![
                Span::styled(
                    if is_running { " o " } else { " * " },
                    Style::default()
                        .fg(if is_running { BUSY } else { OK })
                        .bold(),
                ),
                Span::styled(
                    " TENANT MIGRATIONS ",
                    if is_focused {
                        Style::default().fg(ACCENT).bg(BACKGROUND).bold()
                    } else {
                        Style::default().fg(TEXT).bold()
                    },
                ),
                Span::styled(
                    format!("  {} lines  |  [T] re-ejecutar migraciones", logs.len()),
                    Style::default().fg(MUTED),
                ),
            ];
            if is_running {
                title.push(Span::styled("  running…", Style::default().fg(BUSY)));
            }
            if let Some(filter) = &app.logs.filter {
                title.push(Span::styled(
                    format!("  filter:{}", filter),
                    Style::default().fg(BUSY),
                ));
            }
            render_buffer(
                f,
                app,
                Pane::Logs,
                area,
                &logs,
                0,
                50_000,
                Line::from(title),
            );
        } else {
            let is_focused = app.focus == FocusPane::Logs;
            let block = Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Plain)
                .border_style(if is_focused {
                    Style::default().fg(OK).bold()
                } else {
                    Style::default().fg(BORDER)
                })
                .style(Style::default().bg(PANEL))
                .title(Line::from(vec![
                    Span::styled(
                        " REPOSITORIO ",
                        if is_focused {
                            Style::default().fg(ACCENT).bg(BACKGROUND).bold()
                        } else {
                            Style::default().fg(ACCENT).bold()
                        },
                    ),
                    Span::styled(format!(" {} ", label), Style::default().fg(TEXT).bold()),
                ]));
            let inner = block.inner(area);
            f.render_widget(block, area);
            let message = if is_bom {
                vec![
                    Line::from(Span::styled(
                        "BOM (Bill of Materials) - Repositorio de dependencias Maven",
                        Style::default().fg(TEXT).bold(),
                    )),
                    Line::from(""),
                    Line::from(Span::styled(
                        "  [b] compilar BOM standalone (sin reiniciar servicios)",
                        Style::default().fg(ACCENT).bold(),
                    )),
                    Line::from(Span::styled(
                        "  [B] compilar BOM y reiniciar servicios seleccionados/activos",
                        Style::default().fg(TEXT),
                    )),
                    Line::from(Span::styled(
                        "  [C] clean install BOM completo",
                        Style::default().fg(MUTED),
                    )),
                ]
            } else {
                vec![
                    Line::from(Span::styled(
                        format!("Repositorio: {}", label),
                        Style::default().fg(TEXT).bold(),
                    )),
                    Line::from(""),
                    Line::from(Span::styled(
                        "Este repositorio no ejecuta un servicio en segundo plano continuo.",
                        Style::default().fg(MUTED),
                    )),
                    Line::from(Span::styled(
                        "Usa ':' para escribir y ejecutar comandos CLI sobre este repo.",
                        Style::default().fg(DIM),
                    )),
                ]
            };
            f.render_widget(Paragraph::new(message), inner);
        }
    }
}

#[allow(dead_code)]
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
                    Span::styled(" TAREAS", Style::default().fg(TEXT).bold()),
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
    if command_idle && output.lines.is_empty() {
        let block = panel("ACTIVIDAD");
        let inner = block.inner(area);
        f.render_widget(block, area);
        if inner.width >= 10 && inner.height >= 2 {
            let task_count = if app.is_service(app.selected) {
                app.sup.tasks_for(app.selected).len()
            } else {
                0
            };
            let mut lines = vec![
                Line::from(vec![
                    Span::styled(" * ", Style::default().fg(OK).bold()),
                    Span::styled("listo", Style::default().fg(TEXT).bold()),
                ]),
                Line::from(""),
                Line::from(Span::styled(
                    " [:] escribir comando CLI",
                    Style::default().fg(MUTED),
                )),
            ];
            if task_count > 0 {
                lines.push(Line::from(Span::styled(
                    format!(" [t] {} tareas disponibles", task_count),
                    Style::default().fg(ACCENT),
                )));
            }
            lines.push(Line::from(Span::styled(
                " [?] ayuda de atajos",
                Style::default().fg(DIM),
            )));
            f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: true }), inner);
        }
        app.activity.body = inner;
        return;
    }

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
    let mut title_spans = vec![
        Span::styled(" ACTIVIDAD", Style::default().fg(TEXT).bold()),
        Span::styled(format!("  {}", status), Style::default().fg(color).bold()),
        Span::styled(
            format!("  {}", clip(command, 20)),
            Style::default().fg(MUTED),
        ),
    ];
    if output.running {
        if let Some(started) = output.started_at {
            title_spans.push(Span::styled(
                format!(" ({}s)", started.elapsed().as_secs()),
                Style::default().fg(BUSY),
            ));
        }
    }
    render_buffer(
        f,
        app,
        Pane::Commands,
        area,
        &output.lines,
        output.dropped,
        30_000usize.saturating_add(output.generation as usize),
        Line::from(title_spans),
    );
}

fn dashboard_status_glyph(status: Status) -> (&'static str, Color) {
    match status {
        Status::Up => ("●", OK),
        Status::Starting => ("◐", BUSY),
        Status::Idle | Status::Stopped => ("·", DIM),
        Status::Exited(_) | Status::Failed => ("✕", BAD),
    }
}

fn dashboard_status_label(status: Status) -> &'static str {
    match status {
        Status::Up => "activo",
        Status::Starting => "iniciando",
        Status::Idle => "inactivo",
        Status::Stopped => "detenido",
        Status::Exited(_) => "terminado",
        Status::Failed => "falló",
    }
}

fn command_window(selected: Option<usize>, width: usize) -> (usize, usize) {
    let mut start = 0;
    loop {
        let mut used = 0;
        let mut end = start;
        for command in &BottomCmd::ALL[start..] {
            let command_width =
                command.key().len() + unicode_width::UnicodeWidthStr::width(command.label()) + 6;
            if end > start && used + command_width > width {
                break;
            }
            used += command_width;
            end += 1;
        }
        if selected.is_some_and(|index| index >= end) && start + 1 < BottomCmd::ALL.len() {
            start += 1;
        } else {
            return (start, end);
        }
    }
}

fn draw_command_bar(f: &mut Frame, app: &mut App, area: Rect) {
    app.activity.body = area;
    let is_focused = app.focus == FocusPane::Activity;

    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Plain)
        .border_style(if is_focused {
            Style::default().fg(ACCENT).bold()
        } else {
            Style::default().fg(BORDER)
        })
        .style(Style::default().bg(PANEL))
        .title(Line::from(vec![
            Span::styled(
                " COMANDOS ",
                if is_focused {
                    Style::default().fg(ACCENT).bg(BACKGROUND).bold()
                } else {
                    Style::default().fg(MUTED).bold()
                },
            ),
            if is_focused {
                Span::styled(
                    " [←→ seleccionar · Enter ejecutar · Esc volver] ",
                    Style::default().fg(TEXT).bold(),
                )
            } else {
                Span::styled(" [Tab navegar] ", Style::default().fg(DIM))
            },
        ]));
    let inner = block.inner(area);
    f.render_widget(block, area);
    if inner.height == 0 || inner.width == 0 {
        return;
    }

    if app.typing_command {
        let line = Line::from(vec![
            Span::styled(" tg > ", Style::default().fg(ACCENT).bold()),
            Span::styled(
                command_cursor_text(&app.command_input, app.command_cursor),
                Style::default().fg(TEXT).bold(),
            ),
            Span::styled(
                "  [Enter] ejecutar  [Esc] cancelar",
                Style::default().fg(DIM),
            ),
        ]);
        f.render_widget(Paragraph::new(line), inner);
        return;
    }

    if app.typing_filter {
        let line = Line::from(vec![
            Span::styled(" filter / ", Style::default().fg(BUSY).bold()),
            Span::styled(
                app.logs.filter.as_deref().unwrap_or_default(),
                Style::default().fg(TEXT),
            ),
            Span::styled(
                "  [Enter] aplicar  [Esc] cancelar",
                Style::default().fg(DIM),
            ),
        ]);
        f.render_widget(Paragraph::new(line), inner);
        return;
    }

    let mut spans = Vec::new();
    if let Some(job) = app.busy.lock().expect("busy").clone() {
        spans.push(Span::styled(
            format!(" [EN CURSO: {}] ", clip(&job, 20)),
            Style::default().fg(BUSY).bg(BACKGROUND).bold(),
        ));
        spans.push(Span::raw(" "));
    } else if command_is_running(app) {
        spans.push(Span::styled(
            " [CLI EN CURSO] ",
            Style::default().fg(BUSY).bg(BACKGROUND).bold(),
        ));
        spans.push(Span::raw(" "));
    }

    let badge_width: usize = spans.iter().map(Span::width).sum();
    let (start_chip, end_chip) = command_window(
        is_focused.then_some(app.command_chip_index),
        (inner.width as usize).saturating_sub(badge_width + 3),
    );
    if start_chip > 0 {
        spans.push(Span::styled("« ", Style::default().fg(DIM)));
    }

    for (offset, cmd) in BottomCmd::ALL[start_chip..end_chip].iter().enumerate() {
        let i = start_chip + offset;
        let selected = is_focused && i == app.command_chip_index;
        if selected {
            spans.push(Span::styled(
                format!(" [{}] {} ", cmd.key(), cmd.label()),
                selection_style(true),
            ));
        } else {
            spans.push(Span::styled(
                format!(" [{}] ", cmd.key()),
                Style::default().fg(ACCENT).bold(),
            ));
            spans.push(Span::styled(
                format!("{} ", cmd.label()),
                Style::default().fg(TEXT),
            ));
        }
        spans.push(Span::raw(" "));
    }

    if end_chip < BottomCmd::ALL.len() {
        spans.push(Span::styled("»", Style::default().fg(DIM)));
    }

    f.render_widget(Paragraph::new(Line::from(spans)), inner);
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
    let suggestion_start = app.command_selected.saturating_sub(6);
    for (index, suggestion) in app
        .command_suggestions
        .iter()
        .enumerate()
        .skip(suggestion_start)
        .take(7)
    {
        let selected = index == app.command_selected;
        lines.push(
            Line::from(vec![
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
            ])
            .style(selection_style(selected)),
        );
    }
    if suggestion_count == 0 {
        lines.push(Line::from(Span::styled(
            "  escribe un comando o ? para ver ayuda",
            Style::default().fg(DIM),
        )));
    }
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Plain)
        .border_style(Style::default().fg(ACCENT))
        .style(Style::default().bg(PANEL))
        .title(Line::from(vec![
            Span::styled(" COMANDOS ", Style::default().fg(ACCENT).bold()),
            Span::styled(
                "tab completar  enter ejecutar  esc cerrar",
                Style::default().fg(DIM),
            ),
        ]));
    f.render_widget(Paragraph::new(lines).block(block), area);
}

fn draw_new_help(f: &mut Frame, app: &mut App) {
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
        section("NAVEGACIÓN Y SERVICIOS"),
        row(
            "↑  /  ↓",
            "navegar servicios (en lista) / scroll vertical (en logs)",
        ),
        row(
            "Enter / → / Tab",
            "inspeccionar y enfocar visor de logs del servicio",
        ),
        row(
            "Esc / ←",
            "volver del visor de logs a la lista de servicios",
        ),
        row("Shift+click/↑↓", "selección múltiple en rango"),
        row(
            "space",
            "marcar/desmarcar servicio para operaciones en lote",
        ),
        row("*  /  V", "marcar/desmarcar todos los servicios"),
        row("a  r  s", "arrancar, reiniciar o parar servicio(s)"),
        row("b  /  B", "compilar servicio/BOM (o BOM + restart con 'B')"),
        row("C", "recompilación clean del BOM desde cero"),
        row("l  /  L", "limpiar logs del servicio actual / de todos"),
        row("t  /  T", "lanzador de tareas / migraciones tenant"),
        row("m  /  M", "memoria JVM / alternar captura de ratón"),
        row("o  /  e", "abrir URL en navegador / abrir carpeta"),
        Line::from(""),
        section("LOGS Y SALIDA EN VIVO"),
        row(
            "↑  /  ↓",
            "scroll vertical línea a línea (pausa auto-follow)",
        ),
        row("←  /  →", "scroll horizontal (pan columnas)"),
        row("PageUp/PageDown", "scroll por páginas en logs"),
        row("Home / End", "ir al inicio / ir al final (reanuda follow)"),
        row("f", "alternar auto-follow / scroll libre"),
        row("F  /  Z", "maximizar logs al 100% de la pantalla"),
        row(
            "drag / y",
            "seleccionar texto / copiar salida al portapapeles",
        ),
        row("/", "filtrar logs (ej: /ERROR)"),
        Line::from(""),
        section("COMANDOS"),
        row(":", "escribir y ejecutar comandos de tg dentro del panel"),
        row("tab", "completar comando, subcomando u opción"),
        row("?  F1", "ver la ayuda del comando actual"),
        row("ctrl+n/p", "recorrer las sugerencias"),
        row("ctrl+c / x", "cancelar el comando en ejecución"),
        row("q  Esc", "salir con confirmación"),
    ];
    let area = centered(82, (lines.len() as u16 + 2).min(f.area().height), f.area());
    f.render_widget(Clear, area);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Plain)
        .border_style(Style::default().fg(ACCENT))
        .style(Style::default().bg(PANEL))
        .title(Line::from(vec![
            Span::styled(" AYUDA ", Style::default().fg(ACCENT).bold()),
            Span::styled("↑↓ desplazar · esc cerrar", Style::default().fg(DIM)),
        ]));
    let visible_height = block.inner(area).height as usize;
    app.help_scroll = app
        .help_scroll
        .min(lines.len().saturating_sub(visible_height));
    f.render_widget(
        Paragraph::new(lines)
            .scroll((app.help_scroll as u16, 0))
            .block(block),
        area,
    );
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
            Span::styled(" AYUDA CLI ", Style::default().fg(ACCENT).bold()),
            Span::styled(
                "arriba/abajo desplazar  esc cerrar",
                Style::default().fg(DIM),
            ),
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
        Span::styled(" tg ", Style::new().bg(BACKGROUND).fg(ACCENT).bold()),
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
            Style::new().bg(BACKGROUND).fg(BUSY).bold(),
        )]
    } else if app.typing_filter {
        vec![Span::styled(
            format!(" /{}▏", app.filter.clone().unwrap_or_default()),
            Style::new().bg(BACKGROUND).fg(BUSY),
        )]
    } else if command_running {
        vec![Span::styled(
            " › comando en curso · ctrl+c detener ",
            Style::new().bg(BACKGROUND).fg(ACCENT).bold(),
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
                Style::new().fg(ACCENT).bg(BACKGROUND).bold()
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
    let is_focused = match target {
        Pane::Logs => app.focus == FocusPane::Logs,
        _ => app.focus == FocusPane::Activity,
    };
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

    let sel_range = view
        .selection
        .map(|(a, b)| if a <= b { (a, b) } else { (b, a) });

    let h_scroll = view.horizontal_scroll;
    let mut title_line = title;
    if let Some((start, end)) = sel_range {
        if start.line == end.line {
            let count = end.col.saturating_sub(start.col);
            if count > 0 {
                title_line.spans.push(Span::styled(
                    format!("  [{} carac. selec. · 'y' copiar · Esc limpiar]", count),
                    Style::default().fg(ACCENT).bold(),
                ));
            }
        } else {
            // While frozen, count inside the snapshot (the live index is stale).
            let count = if let Some(frozen) = &view.frozen {
                match (
                    frozen.rows.iter().position(|&l| l == start.line),
                    frozen.rows.iter().position(|&l| l == end.line),
                ) {
                    (Some(a), Some(b)) => a.abs_diff(b) + 1,
                    _ => 0,
                }
            } else {
                view.filtered
                    .iter()
                    .filter(|i| **i >= start.line && **i <= end.line)
                    .count()
            };
            if count > 0 {
                title_line.spans.push(Span::styled(
                    format!("  [{} lín. selec. · 'y' copiar · Esc limpiar]", count),
                    Style::default().fg(ACCENT).bold(),
                ));
            }
        }
    }
    if h_scroll > 0 {
        title_line.spans.push(Span::styled(
            format!("  [col +{}]", h_scroll),
            Style::default().fg(Color::Cyan).bold(),
        ));
    }

    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Plain)
        .border_style(if is_focused {
            Style::default().fg(ACCENT).bold()
        } else {
            Style::default().fg(BORDER)
        })
        .style(Style::default().bg(PANEL))
        .title(title_line);
    let inner = block.inner(area);

    let height = inner.height.max(1) as usize;

    // Frozen mouse gesture: draw the press-time snapshot verbatim. The live
    // buffer keeps streaming underneath, but the picture (and the highlight)
    // must not move until release.
    if view.frozen.is_some() {
        let (rows, text) = {
            let frozen = view.frozen.as_ref().expect("frozen snapshot");
            (frozen.rows.clone(), frozen.text.clone())
        };
        view.on_screen.clear();
        view.on_screen.extend(rows.iter().copied());
        let mut lines: Vec<Line> = Vec::with_capacity(rows.len());
        for (idx, _abs) in rows.iter().enumerate() {
            let raw_text: &str = text.get(idx).map(String::as_str).unwrap_or("");
            let sel_for_line = sel_range.and_then(|(s, e)| {
                let s_idx = rows.iter().position(|&l| l == s.line)?;
                let e_idx = rows.iter().position(|&l| l == e.line)?;
                let (lo, hi) = if s_idx <= e_idx {
                    (s_idx, e_idx)
                } else {
                    (e_idx, s_idx)
                };
                if idx < lo || idx > hi {
                    return None;
                }
                let total_chars = raw_text.chars().count();
                let col_start = if idx == s_idx {
                    s.col.min(total_chars)
                } else {
                    0
                };
                let col_end = if idx == e_idx {
                    e.col.min(total_chars)
                } else {
                    total_chars
                };
                (col_start <= col_end).then_some((col_start, col_end))
            });
            lines.push(Line::from(output_line_spans(
                raw_text,
                h_scroll,
                sel_for_line,
            )));
        }
        view.body = inner;

        f.render_widget(block, area);
        f.render_widget(Paragraph::new(lines), inner);

        // Scrollbar over the frozen window, pinned at the top.
        if rows.len() > height {
            let mut sb = ScrollbarState::new(rows.len()).position(0);
            f.render_stateful_widget(
                Scrollbar::new(ScrollbarOrientation::VerticalRight)
                    .begin_symbol(None)
                    .end_symbol(None)
                    .thumb_style(Style::new().fg(DIM)),
                area,
                &mut sb,
            );
        }
        return;
    }

    let total = view.filtered.len();
    let max_scroll = total.saturating_sub(height);
    let scroll = view.scroll.min(max_scroll);
    let end = total.saturating_sub(scroll);
    let start = end.saturating_sub(height);

    view.on_screen.clear();
    let mut lines: Vec<Line> = Vec::with_capacity(end - start);
    for abs in &view.filtered[start..end] {
        view.on_screen.push(*abs);
        let raw_text: &str = &buffer[*abs];

        let sel_for_line = sel_range.and_then(|(s, e)| {
            if *abs < s.line || *abs > e.line {
                None
            } else {
                let total_chars = raw_text.chars().count();
                let col_start = if *abs == s.line {
                    s.col.min(total_chars)
                } else {
                    0
                };
                let col_end = if *abs == e.line {
                    e.col.min(total_chars)
                } else {
                    total_chars
                };
                if col_start <= col_end {
                    Some((col_start, col_end))
                } else {
                    None
                }
            }
        });

        lines.push(Line::from(output_line_spans(
            raw_text,
            h_scroll,
            sel_for_line,
        )));
    }
    view.body = inner;

    f.render_widget(block, area);
    f.render_widget(Paragraph::new(lines), inner);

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

/// Styled spans for one output row: highlighted selection, else the gutter plus
/// level colouring. Shared by the live viewport and the frozen drag snapshot.
fn output_line_spans(raw_text: &str, h_scroll: usize, sel: Option<(usize, usize)>) -> Vec<Span> {
    let (prefix, selected, suffix) = split_line_by_selection(raw_text, h_scroll, sel);
    let mut spans: Vec<Span> = Vec::with_capacity(4);
    if !selected.is_empty() {
        spans.push(Span::styled(
            "▌ ",
            Style::default().fg(Color::Yellow).bold(),
        ));
        if !prefix.is_empty() {
            spans.push(Span::styled(prefix, level_style(raw_text)));
        }
        spans.push(Span::styled(
            selected,
            Style::default().bg(BACKGROUND).fg(ACCENT).bold(),
        ));
        if !suffix.is_empty() {
            spans.push(Span::styled(suffix, level_style(raw_text)));
        }
    } else {
        let gutter = if raw_text.starts_with("!!")
            || raw_text.contains("ERROR")
            || raw_text.contains("CONFLICTO")
        {
            Span::styled("▌ ", Style::default().fg(BAD).bold())
        } else if raw_text.starts_with("==") {
            Span::styled("▌ ", Style::default().fg(ACCENT).bold())
        } else if raw_text.contains("WARN") {
            Span::styled("▌ ", Style::default().fg(BUSY).bold())
        } else if raw_text.contains("Started") || raw_text.contains("Tomcat started") {
            Span::styled("▌ ", Style::default().fg(OK).bold())
        } else if is_block_continuation(raw_text) {
            Span::styled("│ ", Style::default().fg(DIM))
        } else {
            Span::styled("  ", Style::default())
        };
        spans.push(gutter);
        spans.push(Span::styled(prefix, level_style(raw_text)));
    }
    spans
}

/// Cheap output colouring: level keywords only, no allocation.
fn level_style(line: &str) -> Style {
    if line.starts_with("!!") {
        Style::new().fg(BAD).bold()
    } else if line.starts_with("==") {
        Style::new().fg(ACCENT).bold()
    } else if line.contains("ERROR") || line.contains("CONFLICTO") || line.contains("Exception") {
        Style::new().fg(BAD).bold()
    } else if line.contains("WARN") {
        Style::new().fg(BUSY).bold()
    } else if line.contains("Started")
        || line.contains("Tomcat started")
        || line.contains("SUCCESS")
    {
        Style::new().fg(OK).bold()
    } else if line.contains("DEBUG") || line.contains("TRACE") {
        Style::new().fg(MUTED)
    } else {
        Style::new().fg(TEXT)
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
            Paragraph::new(command).style(Style::new().fg(ACCENT).bg(BACKGROUND).bold()),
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
        list.push(
            Line::from(vec![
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
            ])
            .style(selection_style(selected)),
        );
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
                "· ↑↓ servicio · tab campo · enter guardar · Ctrl+R aplicar",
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
        let limits = app.sup.heap_for(&service.alias);
        let selected = index == editor.cursor;
        list.push(
            Line::from(vec![
                Span::styled(
                    if selected { "> " } else { "  " },
                    Style::new().fg(ACCENT).bold(),
                ),
                Span::styled(
                    format!("{:<29}", clip(&service.alias, 29)),
                    Style::new().fg(if selected { TEXT } else { MUTED }).bold(),
                ),
                Span::styled(format!("{:>6}m", limits.max_mb), Style::new().fg(ACCENT)),
                Span::styled(format!("  {:>6}m", limits.min_mb), Style::new().fg(MUTED)),
            ])
            .style(selection_style(selected)),
        );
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
                Style::new()
                    .fg(if active { TEXT } else { MUTED })
                    .bold()
                    .add_modifier(if active && editor.replace_input {
                        Modifier::REVERSED
                    } else {
                        Modifier::empty()
                    }),
            ),
        ])
    };
    let mut detail = vec![
        Line::from(Span::styled(
            service.alias.clone(),
            Style::new().fg(TEXT).bold(),
        )),
        Line::from(Span::styled(
            "Memoria del heap de la aplicación (MB)",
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
            "Enter guarda · Ctrl+R guarda y reinicia",
            Style::new().fg(BUSY),
        )),
        Line::from(Span::styled(
            "La RAM total de la JVM puede superar Xmx.",
            Style::new().fg(DIM),
        )),
    ];
    if let Some(active) = app.sup.applied_heap_for(&service.alias) {
        detail.push(Line::from(Span::styled(
            format!(
                "Arranque actual: Xmx {} · Xms {} MB",
                active.max_mb, active.min_mb
            ),
            Style::new().fg(MUTED),
        )));
    }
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
            "seleccionar y copiar al soltar (la vista se congela para apuntar)",
        ),
        row("y", "copiar la selección o la salida"),
        row("l  L", "limpiar este flujo · limpiar todo"),
        row("/  f", "filtrar · seguir el final o scroll libre"),
        row("rueda", "desplazar   ·   PgUp PgDn   ·   Inicio Fin"),
        row("Shift+rueda / Alt+rueda", "desplazar horizontal"),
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
            // …and repos that do not: they must still be reachable.
            repo("bom", back.join("bom"), RepoKind::Backend),
            repo("other-tool", back.join("other-tool"), RepoKind::Backend),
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
        assert!(rendered.contains("PROYECTOS"), "no se dibujó la lista");
        assert!(rendered.contains("config"), "no se dibujaron los servicios");
    }

    #[test]
    fn sidebar_selection_fills_the_row_and_stays_visible_after_navigation() {
        let mut app = test_app();
        app.marked.insert(1);
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(100, 16)).unwrap();
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        let selected_row = app
            .sidebar_on_screen
            .iter()
            .position(|index| *index == Some(app.selected))
            .unwrap() as u16;
        let row_y = app.sidebar_body.y + selected_row;
        assert_eq!(
            terminal.backend().buffer()[(app.sidebar_body.x, row_y)].bg,
            PANEL_SELECTED
        );
        assert_eq!(
            terminal.backend().buffer()[(app.sidebar_body.right() - 1, row_y)].bg,
            PANEL_SELECTED
        );
        let marked_row = app
            .sidebar_on_screen
            .iter()
            .position(|index| *index == Some(1))
            .unwrap() as u16;
        assert_eq!(
            terminal.backend().buffer()[(app.sidebar_body.x, app.sidebar_body.y + marked_row)].bg,
            MARKED_BACKGROUND
        );

        app.selected = app.sup.len() - 1;
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        assert!(app.sidebar_on_screen.contains(&Some(app.selected)));
        assert!(app.side_scroll > 0);
        app.side_scroll = 0; // Manual scrolling remains possible without moving the cursor.
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        assert_eq!(app.side_scroll, 0);
    }

    #[test]
    fn help_can_scroll_in_a_short_terminal_and_escape_returns_to_the_panel() {
        let mut app = test_app();
        app.overlay = Overlay::Help;
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(100, 16)).unwrap();
        handle_overlay_key(
            &mut app,
            KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE),
        );
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        assert!(matches!(app.overlay, Overlay::Help));
        assert!(app.help_scroll > 0);
        handle_overlay_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(matches!(app.overlay, Overlay::None));
        assert_eq!(app.help_scroll, 0);
    }

    #[test]
    fn command_bar_keeps_focused_actions_visible_without_cutting_other_labels() {
        for width in [30, 60, 100, 150] {
            for selected in 0..BottomCmd::ALL.len() {
                let (start, end) = command_window(Some(selected), width);
                assert!(start <= selected && selected < end);
                let used: usize = BottomCmd::ALL[start..end]
                    .iter()
                    .map(|command| {
                        command.key().len()
                            + unicode_width::UnicodeWidthStr::width(command.label())
                            + 6
                    })
                    .sum();
                assert!(used <= width, "command labels overflow {width} columns");
            }
        }
    }

    #[test]
    #[ignore = "Exports dashboard cells for visual inspection without starting services"]
    fn export_ui_previews() {
        let mut app = test_app();
        set_status(&app, "config", Status::Up);
        set_status(&app, "auth", Status::Starting);
        set_status(&app, "pos", Status::Failed);
        app.marked.insert(index_of(&app, "auth"));
        let directory = std::path::Path::new("target/ui-previews");
        std::fs::create_dir_all(directory).unwrap();
        for name in ["dashboard", "tasks", "memory", "commands"] {
            match name {
                "tasks" => {
                    app.overlay = Overlay::Tasks(TaskPalette {
                        items: app.sup.tasks_for(0),
                        cursor: 0,
                        query: String::new(),
                    })
                }
                "memory" => open_memory_editor(&mut app),
                "commands" => {
                    app.overlay = Overlay::None;
                    app.typing_command = true;
                    app.command_input = "up".into();
                    app.refresh_command_suggestions();
                }
                _ => {}
            }
            let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(140, 36)).unwrap();
            terminal.draw(|frame| draw(frame, &mut app)).unwrap();
            let cells: Vec<_> = terminal.backend().buffer().content.iter().map(|cell| serde_json::json!({
                "text": cell.symbol(), "foreground": format!("{:?}", cell.fg), "background": format!("{:?}", cell.bg),
            })).collect();
            std::fs::write(
                directory.join(format!("{name}.json")),
                serde_json::to_vec(&serde_json::json!({"width":140, "height":36, "cells":cells}))
                    .unwrap(),
            )
            .unwrap();
        }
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

        let act_row = app.activity.body.y + 1;
        handle_mouse(
            &mut app,
            MouseEvent {
                kind: MouseEventKind::ScrollUp,
                column: 98,
                row: act_row,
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
            replace_input: true,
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

    #[test]
    fn memory_editor_replaces_selected_values_and_preserves_unsaved_edits() {
        let mut app = test_app();
        open_memory_editor(&mut app);
        let Overlay::Memory(mut editor) = std::mem::replace(&mut app.overlay, Overlay::None) else {
            panic!("memory editor missing")
        };
        edit_memory_field(&mut editor, '1');
        edit_memory_field(&mut editor, '0');
        edit_memory_field(&mut editor, '2');
        edit_memory_field(&mut editor, '4');
        assert_eq!(editor.max_input, "1024");
        let selected_service = editor.cursor;
        move_memory_service(&app, &mut editor, 1);
        assert_eq!(editor.cursor, selected_service);
        assert!(editor.error.is_some());
        editor.replace_input = true;
        delete_memory_character(&mut editor);
        assert_eq!(editor.max_input, "");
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

        // The repos without services land after every service in the list.
        assert_eq!(app.projects(), app.sup.len() + 2);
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
            !app.overlay.is_open(),
            "enter confirma las acciones normales y cierra el overlay"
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
        let aliases: Vec<String> = order
            .iter()
            .take(started)
            .map(|i| states[*i].svc.alias.clone())
            .collect();
        drop(states);

        assert_eq!(started, 3, "arriba: {:?}", aliases);
        assert!(
            aliases.iter().any(|a| a == "config")
                && aliases.iter().any(|a| a == "pos")
                && aliases.iter().any(|a| a == "bff")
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

    /// Service keys on a plain non-BOM repository must report, not act on the wrong project.
    #[test]
    fn service_actions_refuse_on_a_repo_only_row() {
        let mut app = test_app();
        // The non-BOM repo row (other-tool)
        app.selected = app.sup.len() + 1;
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

    /// Pressing 'b' on the BOM row compiles the BOM standalone without hard stack restarts.
    #[test]
    fn b_on_bom_repo_compiles_bom() {
        let mut app = test_app();
        // Select the BOM repo row
        app.selected = app.sup.len();
        assert_eq!(app.label_of(app.selected), "bom");
        press(&mut app, 'b');
        assert!(
            matches!(app.overlay, Overlay::None),
            "no debe abrir ningún diálogo de confirmación"
        );
        assert!(
            app.busy.lock().unwrap().is_some(),
            "debe iniciar el trabajo de BOM"
        );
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

    #[test]
    fn log_line_at_and_drag_selection_coordinates() {
        let mut app = test_app();
        app.logs.body = Rect::new(10, 5, 80, 20);
        app.logs.on_screen = (100..120).collect();

        // Exact line hit inside visible area
        assert_eq!(line_at(&app, Pane::Logs, 5), Some(100));
        assert_eq!(line_at(&app, Pane::Logs, 6), Some(101));
        assert_eq!(line_at(&app, Pane::Logs, 24), Some(119));
        assert_eq!(line_at(&app, Pane::Logs, 25), None);
        assert_eq!(line_at(&app, Pane::Logs, 4), None);

        // Drag clamping: above clamps to first line, below clamps to last line
        assert_eq!(drag_line_at(&app, Pane::Logs, 4), Some(100));
        assert_eq!(drag_line_at(&app, Pane::Logs, 0), Some(100));
        assert_eq!(drag_line_at(&app, Pane::Logs, 6), Some(101));
        assert_eq!(drag_line_at(&app, Pane::Logs, 25), Some(119));
        assert_eq!(drag_line_at(&app, Pane::Logs, 50), Some(119));
    }

    #[test]
    fn log_block_detection_and_boundaries() {
        let mut buffer = std::collections::VecDeque::new();
        buffer.push_back("2026-08-25 10:00:00.000 INFO Starting service".to_string()); // 0 (block 0)
        buffer.push_back("2026-08-25 10:00:01.000 ERROR Failed to process".to_string()); // 1 (block 1 start)
        buffer.push_back("    at com.techgrow.pos.Service.call(Service.java:10)".to_string()); // 2 (block 1 cont)
        buffer.push_back("    Caused by: java.lang.NullPointerException".to_string()); // 3 (block 1 cont)
        buffer.push_back("2026-08-25 10:00:02.000 INFO Request completed".to_string()); // 4 (block 2)

        // Block 0: single line
        assert_eq!(find_block_bounds(0, &buffer), (0, 0));

        // Block 1: lines 1..=3 (clicking line 1, 2 or 3 selects the whole multiline error)
        assert_eq!(find_block_bounds(1, &buffer), (1, 3));
        assert_eq!(find_block_bounds(2, &buffer), (1, 3));
        assert_eq!(find_block_bounds(3, &buffer), (1, 3));

        // Block 2: single line
        assert_eq!(find_block_bounds(4, &buffer), (4, 4));
    }

    #[test]
    fn granular_mouse_selection_and_esc_clear() {
        let mut app = test_app();
        app.logs.body = Rect::new(10, 5, 80, 20);
        app.logs.on_screen = (100..120).collect();

        // 1. Single click on row 6, col 15 -> anchor at (line 101, col 3)
        handle_mouse(
            &mut app,
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 15,
                row: 6,
                modifiers: KeyModifiers::empty(),
            },
        );
        assert_eq!(
            app.logs.selection,
            Some((LogPos { line: 101, col: 3 }, LogPos { line: 101, col: 3 }))
        );

        // 2. Drag to row 8, col 25 -> substring selection across lines (101:3 .. 103:13)
        handle_mouse(
            &mut app,
            MouseEvent {
                kind: MouseEventKind::Drag(MouseButton::Left),
                column: 25,
                row: 8,
                modifiers: KeyModifiers::empty(),
            },
        );
        assert_eq!(
            app.logs.selection,
            Some((LogPos { line: 101, col: 3 }, LogPos { line: 103, col: 13 }))
        );

        // 3. Mouse up copies and ends the gesture: selection cleared, viewport
        // unfrozen, follow restored (it was on before the press).
        app.logs.follow = true;
        app.last_click = None;
        handle_mouse(
            &mut app,
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 15,
                row: 6,
                modifiers: KeyModifiers::empty(),
            },
        );
        assert!(app.logs.frozen.is_some());
        assert!(!app.logs.follow);
        handle_mouse(
            &mut app,
            MouseEvent {
                kind: MouseEventKind::Drag(MouseButton::Left),
                column: 25,
                row: 8,
                modifiers: KeyModifiers::empty(),
            },
        );
        handle_mouse(
            &mut app,
            MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                column: 25,
                row: 8,
                modifiers: KeyModifiers::empty(),
            },
        );
        assert_eq!(app.logs.dragging, false);
        assert_eq!(app.logs.selection, None);
        assert!(app.logs.frozen.is_none());
        assert!(app.logs.follow);

        // 4. Pressing Esc clears the log selection
        esc(&mut app);
        assert_eq!(app.logs.selection, None);
    }

    #[test]
    fn frozen_drag_ignores_streaming_logs() {
        let mut app = test_app();
        app.logs.body = Rect::new(10, 5, 80, 20);
        app.logs.on_screen = (100..120).collect();
        app.logs.follow = true;
        // Real text in the supervisor buffer for the frozen window.
        {
            let mut states = app.sup.states.lock().unwrap();
            let st = states.get_mut(app.selected).expect("selected service");
            st.logs.clear();
            for i in 0..120 {
                st.logs.push_back(format!("linea {:03}", i));
            }
        }
        app.logs.on_screen = (100..120).collect();

        // Press freezes the window and pauses follow.
        handle_mouse(
            &mut app,
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 15,
                row: 6,
                modifiers: KeyModifiers::empty(),
            },
        );
        assert!(!app.logs.follow);
        let frozen = app.logs.frozen.as_ref().expect("frozen on press");
        assert_eq!(frozen.rows, (100..120).collect::<Vec<_>>());
        assert_eq!(frozen.text[1], "linea 101");
        assert!(frozen.follow_before);

        // 200 lines stream in mid-drag: the frozen mapping must not move.
        {
            let mut states = app.sup.states.lock().unwrap();
            let st = states.get_mut(app.selected).expect("selected service");
            for i in 120..320 {
                st.logs.push_back(format!("linea {:03}", i));
            }
        }
        let pos = frozen_pos_at(&app, Pane::Logs, 25, 8).expect("frozen pos");
        assert_eq!(
            pos.line, 103,
            "la fila 8 sigue siendo la línea 103 aunque llegaron 200 líneas"
        );
        // Simulate the next frame: follow re-renders the tail window, so the
        // live mapping now points elsewhere (the bug being fixed).
        app.logs.on_screen = (300..320).collect();
        let live = drag_pos_at(&app, Pane::Logs, 25, 8).expect("live pos");
        assert_eq!(live.line, 303);
        // Restore the frozen picture for the drag below (render would draw it).
        app.logs.on_screen = (100..120).collect();

        // Drag endpoint resolves against the snapshot.
        handle_mouse(
            &mut app,
            MouseEvent {
                kind: MouseEventKind::Drag(MouseButton::Left),
                column: 25,
                row: 8,
                modifiers: KeyModifiers::empty(),
            },
        );
        let (a, b) = app.logs.selection.expect("drag selection");
        assert_eq!(a.line, 101);
        assert_eq!(b.line, 103);

        // The copy source is the press-time text, not the shifted buffer.
        // Anchor col is 3 ("linea 101"[3..] == "ea 101"), end col 9 (full line).
        let text = frozen_copy_text(&app.logs).expect("frozen copy text");
        let lines: Vec<&str> = text.split("\r\n").collect();
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0], "ea 101", "copia la línea 101 anclada en col 3");
        assert_eq!(lines[1], "linea 102");
        assert_eq!(lines[2], "linea 103");

        // Release copies, clears and unfreezes back to live.
        handle_mouse(
            &mut app,
            MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                column: 25,
                row: 8,
                modifiers: KeyModifiers::empty(),
            },
        );
        assert!(app.logs.frozen.is_none());
        assert!(app.logs.follow);
        assert_eq!(app.logs.selection, None);
    }

    #[test]
    fn frozen_copy_needs_no_clipboard_for_empty_snapshot() {
        let mut app = test_app();
        app.logs.body = Rect::new(10, 5, 80, 20);
        // Empty supervisor buffer: snapshot text is all empty strings.
        app.logs.on_screen = (0..5).collect();
        handle_mouse(
            &mut app,
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 15,
                row: 5,
                modifiers: KeyModifiers::empty(),
            },
        );
        handle_mouse(
            &mut app,
            MouseEvent {
                kind: MouseEventKind::Drag(MouseButton::Left),
                column: 25,
                row: 7,
                modifiers: KeyModifiers::empty(),
            },
        );
        // Nothing real selected: no copy text, and release must not touch the
        // clipboard (headless-safe).
        assert_eq!(frozen_copy_text(&app.logs), None);
        handle_mouse(
            &mut app,
            MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                column: 25,
                row: 7,
                modifiers: KeyModifiers::empty(),
            },
        );
        assert!(app.logs.frozen.is_none());
    }

    #[test]
    fn wheel_scrolls_vertical_plain_and_horizontal_with_shift_or_alt() {
        let mut app = test_app();
        app.logs.body = Rect::new(10, 5, 80, 20);
        let wheel = |kind, modifiers| MouseEvent {
            kind,
            column: 20,
            row: 10,
            modifiers,
        };
        // Plain wheel: vertical scroll, pauses follow.
        handle_mouse(
            &mut app,
            wheel(MouseEventKind::ScrollUp, KeyModifiers::empty()),
        );
        assert!(!app.logs.follow);
        assert_eq!(app.logs.scroll, 3);
        assert_eq!(app.logs.horizontal_scroll, 0);
        // Shift+wheel: horizontal.
        handle_mouse(
            &mut app,
            wheel(MouseEventKind::ScrollDown, KeyModifiers::SHIFT),
        );
        assert_eq!(app.logs.horizontal_scroll, 8);
        assert_eq!(app.logs.scroll, 3);
        // Alt+wheel: same horizontal fallback.
        handle_mouse(&mut app, wheel(MouseEventKind::ScrollUp, KeyModifiers::ALT));
        assert_eq!(app.logs.horizontal_scroll, 0);
        assert_eq!(app.logs.scroll, 3);
    }

    #[test]
    fn word_bounds_and_token_selection() {
        let line = "2026-09-08 10:15:32 ERROR [auth-service] Connection refused to db:5432";
        // Click on "ERROR" (index 22)
        assert_eq!(find_word_bounds(line, 22), (20, 25));
        assert_eq!(&line[20..25], "ERROR");

        // Click inside "[auth-service]" (index 30) -> bracket stripped
        assert_eq!(find_word_bounds(line, 30), (27, 39));
        assert_eq!(&line[27..39], "auth-service");

        // Click on "db:5432" (index 65)
        assert_eq!(find_word_bounds(line, 65), (63, 70));
        assert_eq!(&line[63..70], "db:5432");
    }

    #[test]
    fn split_line_by_selection_slices_correctly() {
        let text = "Hello World From TechGrow";
        // Select "World" (indices 6..11)
        let (prefix, selected, suffix) = split_line_by_selection(text, 0, Some((6, 11)));
        assert_eq!(prefix, "Hello ");
        assert_eq!(selected, "World");
        assert_eq!(suffix, " From TechGrow");

        // With horizontal scroll = 8 (view starts at 'r' in "World")
        let (prefix_scrolled, selected_scrolled, suffix_scrolled) =
            split_line_by_selection(text, 8, Some((6, 11)));
        assert_eq!(prefix_scrolled, "");
        assert_eq!(selected_scrolled, "rld");
        assert_eq!(suffix_scrolled, " From TechGrow");
    }

    #[test]
    fn keyboard_cursor_substring_selection() {
        let mut app = test_app();
        app.focus = FocusPane::Logs;
        app.focused_output = Pane::Logs;
        app.logs.cursor = LogPos { line: 10, col: 5 };

        // Shift+Right expands substring selection by 1 character
        handle_key(&mut app, KeyEvent::new(KeyCode::Right, KeyModifiers::SHIFT));
        assert_eq!(
            app.logs.selection,
            Some((LogPos { line: 10, col: 5 }, LogPos { line: 10, col: 6 }))
        );

        // Shift+Right again
        handle_key(&mut app, KeyEvent::new(KeyCode::Right, KeyModifiers::SHIFT));
        assert_eq!(
            app.logs.selection,
            Some((LogPos { line: 10, col: 5 }, LogPos { line: 10, col: 7 }))
        );

        // Shift+Left shrinks selection back
        handle_key(&mut app, KeyEvent::new(KeyCode::Left, KeyModifiers::SHIFT));
        assert_eq!(
            app.logs.selection,
            Some((LogPos { line: 10, col: 5 }, LogPos { line: 10, col: 6 }))
        );

        // Esc clears selection
        handle_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(app.logs.selection, None);
    }

    #[test]
    fn sidebar_mouse_click_and_shift_click_range_selection() {
        let mut app = test_app();
        app.sidebar_body = Rect::new(0, 2, 30, 10);
        // Row 0 is service 0 (config), Row 1 is service 1 (pos), Row 2 is service 2 (front), Row 3 is None (header)
        app.sidebar_on_screen = vec![Some(0), Some(1), Some(2), None];

        // 1. Mouse click on row 2 (screen row 2 = inner row 0 => service 0)
        handle_mouse(
            &mut app,
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 5,
                row: 2,
                modifiers: KeyModifiers::empty(),
            },
        );
        assert_eq!(app.selected, 0);
        assert_eq!(app.selection_anchor, 0);

        // 2. Shift + click on row 4 (screen row 4 = inner row 2 => service 2)
        handle_mouse(
            &mut app,
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 5,
                row: 4,
                modifiers: KeyModifiers::SHIFT,
            },
        );
        assert_eq!(app.selected, 2);
        // Range 0..=2 should be marked
        assert!(app.marked.contains(&0));
        assert!(app.marked.contains(&1));
        assert!(app.marked.contains(&2));
        assert_eq!(app.marked.len(), 3);
    }

    #[test]
    fn sidebar_ctrl_click_toggles_mark() {
        let mut app = test_app();
        app.sidebar_body = Rect::new(0, 0, 30, 10);
        app.sidebar_on_screen = vec![Some(0), Some(1), Some(2)];

        // Ctrl + click on service 1
        handle_mouse(
            &mut app,
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 10,
                row: 1,
                modifiers: KeyModifiers::CONTROL,
            },
        );
        assert_eq!(app.selected, 1);
        assert!(app.marked.contains(&1));

        // Ctrl + click again on service 1 unmarks it
        handle_mouse(
            &mut app,
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 10,
                row: 1,
                modifiers: KeyModifiers::CONTROL,
            },
        );
        assert!(!app.marked.contains(&1));
    }

    #[test]
    fn keyboard_shift_movement_and_space_range() {
        let mut app = test_app();
        app.selected = 0;
        app.selection_anchor = 0;

        // Space toggles mark on service 0
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE),
        );
        assert!(app.marked.contains(&0));

        // Shift + Down moves and marks
        handle_key(&mut app, KeyEvent::new(KeyCode::Down, KeyModifiers::SHIFT));
        assert!(app.marked.contains(&0));
        let sel = app.selected;
        assert!(app.marked.contains(&sel));

        // Esc clears multi-selection marks
        esc(&mut app);
        assert!(app.marked.is_empty());
        assert!(!app.overlay.is_open());
    }

    #[test]
    fn tab_or_f_toggles_maximized_logs() {
        let mut app = test_app();
        assert!(!app.logs_maximized);
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('F'), KeyModifiers::NONE),
        );
        assert!(app.logs_maximized);
        handle_key(&mut app, KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert!(!app.logs_maximized);
    }

    #[test]
    fn horizontal_log_scroll_and_reset() {
        let mut app = test_app();
        app.focus = FocusPane::Logs;
        app.focused_output = Pane::Logs;
        assert_eq!(app.logs.horizontal_scroll, 0);

        // Right arrow scrolls horizontally
        handle_key(&mut app, KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
        assert_eq!(app.logs.horizontal_scroll, 12);

        handle_key(&mut app, KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
        assert_eq!(app.logs.horizontal_scroll, 24);

        // Left arrow scrolls back
        handle_key(&mut app, KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
        assert_eq!(app.logs.horizontal_scroll, 12);

        // Home resets horizontal scroll
        handle_key(&mut app, KeyEvent::new(KeyCode::Home, KeyModifiers::NONE));
        assert_eq!(app.logs.horizontal_scroll, 0);
    }

    #[test]
    fn focus_navigation_between_projects_and_logs() {
        let mut app = test_app();
        assert_eq!(app.focus, FocusPane::Projects);

        // Enter switches focus to Logs
        handle_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.focus, FocusPane::Logs);

        // Esc returns focus to Projects
        handle_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(app.focus, FocusPane::Projects);

        // Right switches focus to Logs from Projects
        handle_key(&mut app, KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
        assert_eq!(app.focus, FocusPane::Logs);

        // Left at col 0 returns focus to Projects
        assert_eq!(app.logs.horizontal_scroll, 0);
        handle_key(&mut app, KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
        assert_eq!(app.focus, FocusPane::Projects);

        // Tab cycles: without activity rail, Projects <-> Logs
        handle_key(&mut app, KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(app.focus, FocusPane::Logs);
        handle_key(&mut app, KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(app.focus, FocusPane::Projects);

        // With activity rail visible: Projects -> Logs -> Activity -> Projects
        app.logs.body = Rect::new(0, 0, 80, 20);
        app.activity.body = Rect::new(80, 0, 30, 20);
        handle_key(&mut app, KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(app.focus, FocusPane::Logs);
        handle_key(&mut app, KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(app.focus, FocusPane::Activity);
        handle_key(&mut app, KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(app.focus, FocusPane::Projects);
    }

    #[test]
    fn vertical_log_scroll_in_logs_focus() {
        let mut app = test_app();
        app.focus = FocusPane::Logs;
        app.focused_output = Pane::Logs;
        assert!(app.logs.follow);
        assert_eq!(app.logs.scroll, 0);

        // Up arrow scrolls up and pauses follow
        handle_key(&mut app, KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(app.logs.scroll, 1);
        assert!(!app.logs.follow);

        // Up again
        handle_key(&mut app, KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(app.logs.scroll, 2);

        // Down scrolls down
        handle_key(&mut app, KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(app.logs.scroll, 1);

        // Down to 0 resumes follow
        handle_key(&mut app, KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(app.logs.scroll, 0);
        assert!(app.logs.follow);
    }

    #[test]
    fn tenant_logs_in_live_output() {
        let app = test_app();
        {
            let mut logs = app.tenant_logs.lock().unwrap();
            logs.push_back("Flyway Community Edition 9.16.0 by Redgate".to_string());
            logs.push_back("Schema \"public\" is up to date. No migration necessary.".to_string());
        }
        assert_eq!(app.tenant_logs.lock().unwrap().len(), 2);
    }

    #[test]
    fn bottom_command_bar_chip_navigation() {
        let mut app = test_app();
        app.focus = FocusPane::Activity;
        assert_eq!(app.command_chip_index, 0);

        // Right arrow moves to next chip
        handle_key(&mut app, KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
        assert_eq!(app.command_chip_index, 1);

        // Left arrow moves back
        handle_key(&mut app, KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
        assert_eq!(app.command_chip_index, 0);

        // Left arrow wraps around to last chip
        handle_key(&mut app, KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
        assert_eq!(app.command_chip_index, BottomCmd::ALL.len() - 1);

        // Right wraps back to 0
        handle_key(&mut app, KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
        assert_eq!(app.command_chip_index, 0);

        // Up arrow returns focus to Logs
        handle_key(&mut app, KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(app.focus, FocusPane::Logs);

        // Esc returns focus to Projects
        handle_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(app.focus, FocusPane::Projects);
    }

    #[test]
    fn frame_renders_without_literal_activo_badge() {
        let mut app = test_app();
        let mut term = Terminal::new(ratatui::backend::TestBackend::new(120, 30)).unwrap();
        term.draw(|frame| draw(frame, &mut app)).unwrap();
        let buffer = term.backend().buffer();
        let content: String = buffer.content().iter().map(|c| c.symbol()).collect();
        assert!(!content.contains("[ACTIVO]"));
    }

    #[test]
    fn mouse_shift_wheel_and_horizontal_scroll() {
        let mut app = test_app();
        let mut term = Terminal::new(ratatui::backend::TestBackend::new(120, 30)).unwrap();
        term.draw(|frame| draw(frame, &mut app)).unwrap();

        assert_eq!(app.logs.horizontal_scroll, 0);

        // ScrollDown with Shift scrolls right
        handle_mouse(
            &mut app,
            MouseEvent {
                kind: MouseEventKind::ScrollDown,
                column: 55,
                row: 15,
                modifiers: KeyModifiers::SHIFT,
            },
        );
        assert_eq!(app.logs.horizontal_scroll, 8);

        // ScrollDown with Shift again
        handle_mouse(
            &mut app,
            MouseEvent {
                kind: MouseEventKind::ScrollDown,
                column: 55,
                row: 15,
                modifiers: KeyModifiers::SHIFT,
            },
        );
        assert_eq!(app.logs.horizontal_scroll, 16);

        // ScrollUp with Shift scrolls left
        handle_mouse(
            &mut app,
            MouseEvent {
                kind: MouseEventKind::ScrollUp,
                column: 55,
                row: 15,
                modifiers: KeyModifiers::SHIFT,
            },
        );
        assert_eq!(app.logs.horizontal_scroll, 8);

        // ScrollRight scrolls right
        handle_mouse(
            &mut app,
            MouseEvent {
                kind: MouseEventKind::ScrollRight,
                column: 55,
                row: 15,
                modifiers: KeyModifiers::NONE,
            },
        );
        assert_eq!(app.logs.horizontal_scroll, 16);

        // ScrollLeft scrolls left
        handle_mouse(
            &mut app,
            MouseEvent {
                kind: MouseEventKind::ScrollLeft,
                column: 55,
                row: 15,
                modifiers: KeyModifiers::NONE,
            },
        );
        assert_eq!(app.logs.horizontal_scroll, 8);
    }
}
