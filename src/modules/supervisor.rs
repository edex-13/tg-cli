//! Process supervision for the running stack.
//!
//! Owns the child processes, their bounded log buffers and their health status. The UI
//! reads a snapshot and sends commands; nothing here knows about drawing.
//!
//! Two things matter for resource use:
//!   * log buffers are **ring buffers with a hard cap**, so a service that logs for
//!     hours costs the same memory as one that just started;
//!   * stopping kills the **whole process tree**. `mvn spring-boot:run` forks a second
//!     JVM, so killing only the Maven wrapper would leave the app alive holding its
//!     port — the classic "I stopped it but 8086 is still busy".

use crate::modules::env_file;
use crate::modules::services::{Root, Runner, Service};
use crate::modules::{health, parallel, ports};
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Lines kept per service. 1 500 lines is far more than anyone scrolls back through,
/// and caps the whole stack at a few megabytes.
pub const LOG_CAP: usize = 1_500;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// Not started yet.
    Idle,
    /// Process spawned, health check not passing yet.
    Starting,
    /// Answering its health check.
    Up,
    /// Deliberately stopped by the user.
    Stopped,
    /// Process exited on its own.
    Exited(i32),
    /// Could not be spawned at all.
    Failed,
}

impl Status {
    pub fn is_running(&self) -> bool {
        matches!(self, Status::Starting | Status::Up)
    }
    pub fn label(&self) -> &'static str {
        match self {
            Status::Idle => "inactivo",
            Status::Starting => "arrancando",
            Status::Up => "activo",
            Status::Stopped => "detenido",
            Status::Exited(_) => "terminó",
            Status::Failed => "falló",
        }
    }
}

pub struct ServiceState {
    pub svc: Service,
    pub status: Status,
    pub logs: VecDeque<String>,
    /// Output of one-off tasks (linters, tests). Kept apart from the server log so
    /// neither stream buries the other.
    pub task_log: VecDeque<String>,
    pub task_dropped: u64,
    /// Name of the task currently running, if any.
    pub task_running: Option<String>,
    /// Lines dropped from the front, so the UI can say the log was truncated.
    pub dropped: u64,
    pub started_at: Option<Instant>,
    pub ready_after: Option<Duration>,
    pub restarts: u32,
    child: Option<Child>,
    /// Set when a pump thread is still draining a dead child's pipes.
    pumping: Arc<AtomicBool>,
}

impl ServiceState {
    fn new(svc: Service) -> Self {
        Self {
            svc,
            status: Status::Idle,
            logs: VecDeque::with_capacity(128),
            task_log: VecDeque::with_capacity(64),
            task_dropped: 0,
            task_running: None,
            dropped: 0,
            started_at: None,
            ready_after: None,
            restarts: 0,
            child: None,
            pumping: Arc::new(AtomicBool::new(false)),
        }
    }

    fn push_log(&mut self, line: String) {
        if self.logs.len() >= LOG_CAP {
            self.logs.pop_front();
            self.dropped += 1;
        }
        self.logs.push_back(line);
    }

    fn push_task_log(&mut self, line: String) {
        if self.task_log.len() >= LOG_CAP {
            self.task_log.pop_front();
            self.task_dropped += 1;
        }
        self.task_log.push_back(line);
    }

    pub fn uptime(&self) -> Option<Duration> {
        self.started_at.map(|t| t.elapsed())
    }

    pub fn pid(&self) -> Option<u32> {
        self.child.as_ref().map(|c| c.id())
    }
}

/// Runtime knobs that come from the CLI.
#[derive(Debug, Clone)]
pub struct RunConfig {
    pub backend_root: PathBuf,
    pub frontend_root: PathBuf,
    /// Per-service heap from `config.toml`.
    pub heap: indexmap::IndexMap<String, crate::config::HeapLimits>,
    pub native_config: bool,
    pub ready_timeout: Duration,
    /// Configured command lines (see `config.rs`): the front's host, port and proxy
    /// file are environment-specific, so they are not hard-coded.
    pub front_serve: String,
    pub front_build: String,
    pub storybook_serve: String,
    pub tasks: Vec<crate::config::TaskDef>,
}

impl RunConfig {
    /// Initial limits after CLI overrides: service entry, default, then built-in.
    pub fn heap_for(&self, alias: &str) -> crate::config::HeapLimits {
        self.heap
            .get(alias)
            .or_else(|| self.heap.get("default"))
            .copied()
            .unwrap_or(crate::config::HeapLimits::FALLBACK)
    }
}

pub struct Supervisor {
    pub states: Arc<Mutex<Vec<ServiceState>>>,
    pub cfg: RunConfig,
    /// Shared so the dashboard can change a service's heap without rebuilding the
    /// supervisor. New values are used by the next start/restart.
    heap: Arc<Mutex<indexmap::IndexMap<String, crate::config::HeapLimits>>>,
    /// Values passed to each currently running JVM, separate from pending edits.
    applied_heap: Mutex<indexmap::IndexMap<String, crate::config::HeapLimits>>,
}

impl Supervisor {
    pub fn new(services: &[Service], cfg: RunConfig) -> Self {
        let states = services.iter().cloned().map(ServiceState::new).collect();
        Self {
            states: Arc::new(Mutex::new(states)),
            heap: Arc::new(Mutex::new(cfg.heap.clone())),
            applied_heap: Mutex::new(indexmap::IndexMap::new()),
            cfg,
        }
    }

    pub fn len(&self) -> usize {
        self.states.lock().expect("supervisor").len()
    }

    fn log(&self, index: usize, line: impl Into<String>) {
        if let Some(st) = self.states.lock().expect("supervisor").get_mut(index) {
            st.push_log(line.into());
        }
    }

    /// Spawn one service and start draining its output.
    pub fn start(&self, index: usize) {
        let (svc, already) = {
            let states = self.states.lock().expect("supervisor");
            let Some(st) = states.get(index) else { return };
            (st.svc.clone(), st.status.is_running())
        };
        if already {
            return;
        }

        let dir = svc.path(&self.cfg.backend_root, &self.cfg.frontend_root);
        if !dir.exists() {
            let mut states = self.states.lock().expect("supervisor");
            if let Some(st) = states.get_mut(index) {
                st.status = Status::Failed;
                st.push_log(format!("!! directorio no encontrado: {}", dir.display()));
            }
            return;
        }

        let heap = self.heap_for(&svc.alias);
        if let Err(error) = heap.validate() {
            let mut states = self.states.lock().expect("supervisor");
            if let Some(state) = states.get_mut(index) {
                state.status = Status::Failed;
                state.push_log(format!("!! memoria inválida: {}", error));
            }
            return;
        }
        let (candidates, args) = command_for(&svc, &self.cfg);
        let candidates: Vec<&str> = candidates.iter().map(|s| s.as_str()).collect();
        let args: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
        // Resolve to a full path: `Command` does not consult PATHEXT, so a bare `mvn`
        // (which only exists as mvn.cmd) fails with "program not found".
        let Some(prog_path) = crate::modules::exe::resolve_in(Some(&dir), &candidates) else {
            let mut states = self.states.lock().expect("supervisor");
            if let Some(st) = states.get_mut(index) {
                st.status = Status::Failed;
                st.push_log(format!(
                    "!! {}",
                    crate::modules::exe::missing_message(&candidates)
                ));
            }
            return;
        };
        let prog = candidates.first().copied().unwrap_or("?");
        let spawned = Command::new(&prog_path)
            .args(&args)
            .current_dir(&dir)
            .envs(env_for_with_heap(&svc, &dir, &self.cfg, heap))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .stdin(Stdio::null())
            .spawn();

        match spawned {
            Ok(mut child) => {
                if svc.runner == Runner::Maven {
                    self.applied_heap
                        .lock()
                        .expect("applied heap")
                        .insert(svc.alias.clone(), heap);
                }
                let stdout = child.stdout.take();
                let stderr = child.stderr.take();
                let pumping = {
                    let mut states = self.states.lock().expect("supervisor");
                    let st = states.get_mut(index).expect("index");
                    st.status = Status::Starting;
                    st.started_at = Some(Instant::now());
                    st.ready_after = None;
                    st.child = Some(child);
                    st.pumping = Arc::new(AtomicBool::new(true));
                    st.push_log(format!(
                        "== {} {} en {}",
                        prog,
                        args.join(" "),
                        dir.display()
                    ));
                    st.pumping.clone()
                };

                if let Some(out) = stdout {
                    self.pump(index, out, pumping.clone());
                }
                if let Some(err) = stderr {
                    self.pump(index, err, pumping);
                }
            }
            Err(e) => {
                let mut states = self.states.lock().expect("supervisor");
                if let Some(st) = states.get_mut(index) {
                    st.status = Status::Failed;
                    st.push_log(format!("!! no pude lanzar `{}`: {}", prog, e));
                }
            }
        }
    }

    /// Drain one child stream into the log buffer.
    ///
    /// Reads **raw bytes** rather than using `BufRead::lines()`: that returns
    /// `Result<String>` and fails on anything that is not valid UTF-8, so a single
    /// accented Maven message in CP1252 used to end the thread and silently freeze a
    /// service's logs for the rest of the session.
    fn pump<R: Read + Send + 'static>(&self, index: usize, reader: R, flag: Arc<AtomicBool>) {
        let states = self.states.clone();
        std::thread::spawn(move || {
            let mut buf = BufReader::new(reader);
            let mut line: Vec<u8> = Vec::with_capacity(256);
            let mut batch: Vec<String> = Vec::with_capacity(32);
            loop {
                line.clear();
                let n = match buf.read_until(b'\n', &mut line) {
                    Ok(n) => n,
                    Err(_) => 0,
                };
                if n == 0 {
                    // Flush remaining lines upon EOF/error
                    if !batch.is_empty() {
                        let mut guard = states.lock().expect("supervisor");
                        if let Some(st) = guard.get_mut(index) {
                            for t in batch.drain(..) {
                                st.push_log(t);
                            }
                        }
                    }
                    break;
                }
                // Trim the newline; CR is dropped by the stripper anyway.
                while matches!(line.last(), Some(b'\n') | Some(b'\r')) {
                    line.pop();
                }
                let text = crate::modules::ansi::decode_line(&line);
                if !text.trim().is_empty() {
                    batch.push(text);
                }

                // High-performance batching:
                // Flush when 32 lines accumulate OR the reader buffer has no more
                // bytes immediately available in memory. This eliminates thread lock
                // contention with the TUI thread while keeping zero latency on interactive logs.
                if batch.len() >= 32 || (buf.buffer().is_empty() && !batch.is_empty()) {
                    let mut guard = states.lock().expect("supervisor");
                    let Some(st) = guard.get_mut(index) else {
                        break;
                    };
                    for t in batch.drain(..) {
                        st.push_log(t);
                    }
                }
            }
            flag.store(false, Ordering::Relaxed);
        });
    }

    /// Stop a service, taking the whole process tree with it.
    pub fn stop(&self, index: usize) {
        let (pid, port, alias) = {
            let mut states = self.states.lock().expect("supervisor");
            let Some(st) = states.get_mut(index) else {
                return;
            };
            let pid = st.child.as_ref().map(|c| c.id());
            (pid, st.svc.port, st.svc.alias.clone())
        };

        if let Some(pid) = pid {
            kill_tree(pid);
            self.log(index, format!("== detenido (árbol del PID {})", pid));
        }

        // A survivor still holding the port is the failure mode that matters, so check.
        if let Some(p) = port {
            let leftovers = ports::free(&[p], false);
            for l in leftovers {
                if l.ok {
                    self.log(
                        index,
                        format!(
                            "== liberé el puerto {} ({} seguía escuchando)",
                            l.port, l.process
                        ),
                    );
                }
            }
        }

        let mut states = self.states.lock().expect("supervisor");
        if let Some(st) = states.get_mut(index) {
            if let Some(mut c) = st.child.take() {
                let _ = c.wait();
            }
            st.status = Status::Stopped;
            st.started_at = None;
            st.ready_after = None;
        }
        drop(states);
        self.applied_heap
            .lock()
            .expect("applied heap")
            .shift_remove(&alias);
    }

    /// Tasks available for a service: the ones aimed at it plus the `*` ones.
    pub fn tasks_for(&self, index: usize) -> Vec<crate::config::TaskDef> {
        let alias = {
            let states = self.states.lock().expect("supervisor");
            match states.get(index) {
                Some(st) => st.svc.alias.clone(),
                None => return Vec::new(),
            }
        };
        self.cfg
            .tasks
            .iter()
            .filter(|t| t.project == alias || t.project == "*")
            .cloned()
            .collect()
    }

    /// Run a one-off command against a project **without touching the service**.
    /// Output goes to the task buffer, so the server log stays readable.
    pub fn run_task(&self, index: usize, name: &str, command: &str) {
        let svc = {
            let states = self.states.lock().expect("supervisor");
            match states.get(index) {
                Some(st) => st.svc.clone(),
                None => return,
            }
        };
        let dir = svc.path(&self.cfg.backend_root, &self.cfg.frontend_root);
        let parts = crate::config::split_command(command);
        let Some((first, rest)) = parts.split_first() else {
            return;
        };
        let cand = vec![
            format!("{}.cmd", first),
            format!("{}.bat", first),
            first.clone(),
        ];
        let cand_ref: Vec<&str> = cand.iter().map(|s| s.as_str()).collect();

        {
            let mut states = self.states.lock().expect("supervisor");
            if let Some(st) = states.get_mut(index) {
                if st.task_running.is_some() {
                    st.push_task_log("!! ya hay una tarea en curso en este proyecto".into());
                    return;
                }
                st.task_running = Some(name.to_string());
                st.push_task_log(format!("== {} · {}", name, command));
            }
        }

        let finish = |sup: &Self, msg: String| {
            let mut states = sup.states.lock().expect("supervisor");
            if let Some(st) = states.get_mut(index) {
                st.push_task_log(msg);
                st.task_running = None;
            }
        };

        let Some(prog) = crate::modules::exe::resolve(&cand_ref) else {
            finish(
                self,
                format!("!! {}", crate::modules::exe::missing_message(&cand_ref)),
            );
            return;
        };
        if !dir.exists() {
            finish(
                self,
                format!("!! directorio no encontrado: {}", dir.display()),
            );
            return;
        }

        let started = Instant::now();
        let out = Command::new(&prog)
            .args(rest)
            .current_dir(&dir)
            .envs(crate::modules::ansi::no_colour_env())
            .output();

        match out {
            Ok(o) => {
                let mut states = self.states.lock().expect("supervisor");
                if let Some(st) = states.get_mut(index) {
                    for stream in [&o.stdout, &o.stderr] {
                        for raw in stream.split(|b| *b == b'\n') {
                            let text = crate::modules::ansi::decode_line(raw);
                            if !text.trim().is_empty() {
                                st.push_task_log(text);
                            }
                        }
                    }
                    st.push_task_log(format!(
                        "== {} {} en {:.1}s",
                        name,
                        if o.status.success() { "OK" } else { "FALLÓ" },
                        started.elapsed().as_secs_f64()
                    ));
                    st.task_running = None;
                }
            }
            Err(e) => finish(self, format!("!! no pude lanzar la tarea: {}", e)),
        }
    }

    pub fn task_log_text(&self, index: usize) -> String {
        let states = self.states.lock().expect("supervisor");
        states
            .get(index)
            .map(|s| s.task_log.iter().cloned().collect::<Vec<_>>().join("\r\n"))
            .unwrap_or_default()
    }

    /// Specific task-log lines by absolute index, used by the dashboard selection.
    pub fn task_logs_at(&self, index: usize, indices: &[usize]) -> String {
        let states = self.states.lock().expect("supervisor");
        let Some(state) = states.get(index) else {
            return String::new();
        };
        indices
            .iter()
            .filter_map(|line_index| state.task_log.get(*line_index).cloned())
            .collect::<Vec<_>>()
            .join("\r\n")
    }

    pub fn clear_task_log(&self, index: usize) {
        let mut states = self.states.lock().expect("supervisor");
        if let Some(st) = states.get_mut(index) {
            st.task_log.clear();
            st.task_dropped = 0;
        }
    }

    /// Heap a service was started with, for display.
    ///
    /// Takes the service rather than an index **on purpose**: it must not lock the
    /// state mutex. The renderer calls this while already holding that lock, and
    /// `std::sync::Mutex` is not reentrant — locking twice deadlocks the draw loop and
    /// leaves a black screen.
    pub fn heap_of(&self, svc: &Service) -> Option<crate::config::HeapLimits> {
        if svc.runner == Runner::Maven {
            let applied = self
                .applied_heap
                .lock()
                .expect("applied heap")
                .get(&svc.alias)
                .copied();
            Some(applied.unwrap_or_else(|| self.heap_for(&svc.alias)))
        } else {
            None // Node services get no JVM flags
        }
    }

    /// Effective heap for one service, including changes made in the dashboard.
    pub fn heap_for(&self, alias: &str) -> crate::config::HeapLimits {
        let heap = self.heap.lock().expect("heap");
        heap.get(alias)
            .or_else(|| heap.get("default"))
            .copied()
            .unwrap_or(crate::config::HeapLimits::FALLBACK)
    }

    /// Change the heap used by future starts in this session.
    pub fn update_heap(&self, alias: &str, limits: crate::config::HeapLimits) {
        self.heap
            .lock()
            .expect("heap")
            .insert(alias.to_string(), limits);
    }

    pub fn applied_heap_for(&self, alias: &str) -> Option<crate::config::HeapLimits> {
        self.applied_heap
            .lock()
            .expect("applied heap")
            .get(alias)
            .copied()
    }

    pub fn heap_pending(&self, svc: &Service) -> bool {
        self.applied_heap_for(&svc.alias)
            .is_some_and(|active| active != self.heap_for(&svc.alias))
    }

    /// Working directory of a service, for opening it in the file manager.
    pub fn dir_of(&self, index: usize) -> Option<PathBuf> {
        let states = self.states.lock().expect("supervisor");
        let svc = states.get(index)?.svc.clone();
        drop(states);
        Some(svc.path(&self.cfg.backend_root, &self.cfg.frontend_root))
    }

    /// URL for a service, honouring the configured host and port.
    pub fn url_of(&self, index: usize) -> Option<String> {
        let states = self.states.lock().expect("supervisor");
        let svc = states.get(index)?.svc.clone();
        drop(states);
        url_for(&svc, &self.cfg)
    }

    /// Empty one service's log buffer — the "start from a clean screen before I
    /// reproduce the bug" move.
    pub fn clear_logs(&self, index: usize) {
        let mut states = self.states.lock().expect("supervisor");
        if let Some(st) = states.get_mut(index) {
            st.logs.clear();
            st.dropped = 0;
        }
    }

    pub fn clear_all_logs(&self) {
        let mut states = self.states.lock().expect("supervisor");
        for st in states.iter_mut() {
            st.logs.clear();
            st.dropped = 0;
        }
    }

    /// Every line of one service's log, ready to hand to the clipboard.
    pub fn logs_text(&self, index: usize) -> String {
        let states = self.states.lock().expect("supervisor");
        states
            .get(index)
            .map(|s| s.logs.iter().cloned().collect::<Vec<_>>().join("\r\n"))
            .unwrap_or_default()
    }

    /// Specific log lines by absolute index — what the UI hands over after a mouse
    /// selection, so the filtered subset is copied and nothing in between.
    pub fn logs_at(&self, index: usize, indices: &[usize]) -> String {
        let states = self.states.lock().expect("supervisor");
        let Some(st) = states.get(index) else {
            return String::new();
        };
        indices
            .iter()
            .filter_map(|i| st.logs.get(*i).cloned())
            .collect::<Vec<_>>()
            .join("\r\n")
    }

    /// A slice of one service's log, by absolute line index.
    pub fn logs_range(&self, index: usize, from: usize, to: usize) -> String {
        let states = self.states.lock().expect("supervisor");
        let Some(st) = states.get(index) else {
            return String::new();
        };
        let (lo, hi) = if from <= to { (from, to) } else { (to, from) };
        st.logs
            .iter()
            .skip(lo)
            .take(hi.saturating_sub(lo) + 1)
            .cloned()
            .collect::<Vec<_>>()
            .join("\r\n")
    }

    pub fn restart(&self, index: usize) {
        self.stop(index);
        {
            let mut states = self.states.lock().expect("supervisor");
            if let Some(st) = states.get_mut(index) {
                st.restarts += 1;
                st.push_log("== reiniciando…".to_string());
            }
        }
        self.start(index);
    }

    /// Compile the selected service without serving it — `ng build` for the front,
    /// `mvn compile` for a backend service, `build-storybook` for the library.
    /// Runs to completion, streaming into the same log pane.
    pub fn build(&self, index: usize) {
        let svc = {
            let states = self.states.lock().expect("supervisor");
            match states.get(index) {
                Some(st) => st.svc.clone(),
                None => return,
            }
        };
        let dir = svc.path(&self.cfg.backend_root, &self.cfg.frontend_root);
        if !dir.exists() {
            self.log(
                index,
                format!("!! directorio no encontrado: {}", dir.display()),
            );
            return;
        }
        let (candidates, args) = build_command_for(&svc, &self.cfg);
        let cand: Vec<&str> = candidates.iter().map(|s| s.as_str()).collect();
        let Some(prog) = crate::modules::exe::resolve_in(Some(&dir), &cand) else {
            self.log(
                index,
                format!("!! {}", crate::modules::exe::missing_message(&cand)),
            );
            return;
        };
        self.log(index, format!("== build: {} {}", cand[0], args.join(" ")));
        let started = Instant::now();
        let out = Command::new(&prog)
            .args(&args)
            .current_dir(&dir)
            .envs(env_for_with_heap(
                &svc,
                &dir,
                &self.cfg,
                self.heap_for(&svc.alias),
            ))
            .output();
        match out {
            Ok(o) => {
                for stream in [&o.stdout, &o.stderr] {
                    for line in String::from_utf8_lossy(stream).lines() {
                        let clean = crate::modules::ansi::strip(line);
                        if !clean.trim().is_empty() {
                            self.log(index, clean);
                        }
                    }
                }
                self.log(
                    index,
                    format!(
                        "== build {} en {:.1}s",
                        if o.status.success() { "OK" } else { "FALLÓ" },
                        started.elapsed().as_secs_f64()
                    ),
                );
            }
            Err(e) => self.log(index, format!("!! no pude lanzar el build: {}", e)),
        }
    }

    /// Install the BOM into the local Maven repository. Returns whether it worked.
    /// Shared by every path that needs the BOM present.
    fn install_bom(&self, clean: bool) -> bool {
        let bom = crate::modules::maven::bom_directory(&self.cfg.backend_root);
        if !bom.exists() {
            self.log(0, format!("!! no hay carpeta bom en {}", bom.display()));
            return false;
        }
        let mut command = match crate::modules::maven::install_command(&bom, clean) {
            Ok(command) => command,
            Err(error) => {
                self.log(0, format!("!! {error:#}"));
                return false;
            }
        };

        self.log(
            0,
            format!(
                "== BOM: mvn {}",
                crate::modules::maven::install_arguments(clean).join(" ")
            ),
        );
        let started = Instant::now();
        let out = command.envs(crate::modules::ansi::no_colour_env()).output();

        match out {
            Ok(o) if o.status.success() => {
                self.log(
                    0,
                    format!(
                        "== BOM instalado en {:.1}s",
                        started.elapsed().as_secs_f64()
                    ),
                );
                true
            }
            Ok(o) => {
                // Only the tail matters: Maven's failure reason is at the end.
                let text = format!(
                    "{}
{}",
                    String::from_utf8_lossy(&o.stdout),
                    String::from_utf8_lossy(&o.stderr)
                );
                let tail: Vec<&str> = text.lines().rev().take(30).collect();
                for line in tail.into_iter().rev() {
                    let clean = crate::modules::ansi::strip(line);
                    if !clean.trim().is_empty() {
                        self.log(0, clean);
                    }
                }
                self.log(0, "!! el BOM falló");
                false
            }
            Err(e) => {
                self.log(0, format!("!! no pude lanzar maven: {}", e));
                false
            }
        }
    }

    /// Reinstall the BOM into the local Maven repository without restarting services.
    pub fn compile_bom(&self, clean: bool) -> bool {
        self.install_bom(clean)
    }

    /// Reinstall the BOM, then bring back whatever was running — in order.
    /// The BOM is the Maven parent of every service, so a change there only takes
    /// effect after this.
    pub fn rebuild_bom_and_restart(&self, clean: bool) {
        self.rebuild_bom_and_restart_targets(&[], clean);
    }

    /// Reinstall the BOM, then bring back specified running services (or all running services if none specified) — in order.
    pub fn rebuild_bom_and_restart_targets(&self, targets: &[usize], clean: bool) {
        let running = self.running_indices();
        let to_restart: Vec<usize> = if targets.is_empty() {
            running
        } else {
            running
                .into_iter()
                .filter(|i| targets.contains(i))
                .collect()
        };

        if !self.install_bom(clean) {
            self.log(0, "!! no reinicio nada");
            return;
        }
        if to_restart.is_empty() {
            return;
        }
        // Stop first, then start through the ordered sequence: restarting one by one
        // would let a dependent service come up before its configured gates are ready.
        for i in to_restart.iter().rev() {
            self.stop(*i);
        }
        self.log(0, "== volviendo a subir en orden…");
        self.start_sequence(&to_restart);
    }

    /// The extreme option: wipe **everything** built — every `target` directory *and*
    /// the BOM's artifacts in `~/.m2` — then reinstall the BOM and bring back whatever
    /// was running, in order.
    ///
    /// Deleting only the `target` directories does not force a real rebuild: services
    /// resolve the BOM through their `<parent>` from the local Maven repository, so a
    /// stale copy there would still be used.
    pub fn nuke_all_and_rebuild(&self) {
        use crate::modules::targets;

        let was_running = self.running_indices();
        self.stop_all();

        // 1) every target directory, backend and frontend
        let roots = vec![
            self.cfg.backend_root.clone(),
            self.cfg.frontend_root.clone(),
        ];
        let mut dirs = targets::find_all(&roots);

        // 2) the BOM inside the local Maven repository
        match targets::m2_bom_dir(&self.cfg.backend_root) {
            Some(m2) => {
                self.log(0, format!("== incluyo el BOM de ~/.m2: {}", m2.display()));
                dirs.push(m2);
            }
            None => self.log(0, "== no encontré el BOM en ~/.m2 (nada que quitar allí)"),
        }

        if dirs.is_empty() {
            self.log(0, "== no hay nada compilado: ya está limpio");
        } else {
            let freed = targets::size_of(&dirs);
            self.log(0, format!("== borrando {} carpeta(s)…", dirs.len()));
            let r = targets::remove(&dirs);
            self.log(
                0,
                format!(
                    "== {} borradas, {} liberados",
                    r.removed,
                    targets::human_bytes(freed)
                ),
            );
            for f in r.failed.iter().take(10) {
                self.log(0, format!("!! no pude borrar {}", f));
            }
        }

        // 3) nothing resolves until the BOM is back, so reinstall it before starting
        if !self.install_bom(true) {
            self.log(0, "!! el BOM no se instaló — no arranco nada");
            return;
        }

        // 4) back up, respecting the order and the gates
        if was_running.is_empty() {
            self.log(0, "== listo. Arranca lo que necesites con `a`");
        } else {
            self.log(0, "== volviendo a subir en orden…");
            self.start_sequence(&was_running);
        }
    }

    pub fn stop_all(&self) {
        for i in (0..self.len()).rev() {
            let running = {
                let states = self.states.lock().expect("supervisor");
                states
                    .get(i)
                    .map(|s| s.status.is_running())
                    .unwrap_or(false)
            };
            if running {
                self.stop(i);
            }
        }
    }

    /// Probe independently: one slow endpoint must not delay the entire dashboard.
    pub fn poll(&self) {
        let indices: Vec<usize> = (0..self.len()).collect();
        parallel::map(&indices, 8, |index| self.poll_service(*index));
    }

    fn poll_service(&self, index: usize) {
        let (service, started_at) = {
            let mut states = self.states.lock().expect("supervisor");
            let Some(state) = states.get_mut(index) else {
                return;
            };
            let exit_code = state.child.as_mut().and_then(|child| {
                child
                    .try_wait()
                    .ok()
                    .flatten()
                    .map(|status| status.code().unwrap_or(-1))
            });
            if let Some(code) = exit_code {
                if state.status != Status::Stopped {
                    state.status = Status::Exited(code);
                    state.push_log(format!("== el proceso terminó con código {}", code));
                }
                state.child = None;
                self.applied_heap
                    .lock()
                    .expect("applied heap")
                    .shift_remove(&state.svc.alias);
                return;
            }
            if !state.status.is_running() {
                return;
            }
            (state.svc.clone(), state.started_at)
        };
        let Some(port) = service.port else { return };
        let up = health::probe_path(port, service.health_path()) == health::Probe::Up;
        let mut states = self.states.lock().expect("supervisor");
        let Some(state) = states.get_mut(index) else {
            return;
        };
        // A stop/restart during network I/O invalidates this result.
        if state.started_at != started_at {
            return;
        }
        match (up, state.status) {
            (true, Status::Starting) => {
                state.status = Status::Up;
                state.ready_after = state.started_at.map(|started| started.elapsed());
                let seconds = state
                    .ready_after
                    .map(|duration| duration.as_secs_f64())
                    .unwrap_or(0.0);
                state.push_log(format!("== listo en {:.1}s (puerto {})", seconds, port));
            }
            (false, Status::Up) => state.status = Status::Starting,
            _ => {}
        }
    }

    /// Start independent frontend compilers first, then backend services in declared
    /// order. A failed gate blocks its dependents rather than starting broken JVMs.
    pub fn start_sequence(&self, indices: &[usize]) {
        let plan = {
            let states = self.states.lock().expect("supervisor");
            let services: Vec<Service> = states.iter().map(|state| state.svc.clone()).collect();
            startup_plan(&services, indices)
        };
        for (position, &(index, gate)) in plan.iter().enumerate() {
            self.start(index);
            if gate && !self.wait_ready(index) {
                let mut states = self.states.lock().expect("supervisor");
                let dependency = states[index].svc.alias.clone();
                for &(blocked_index, _) in &plan[position + 1..] {
                    let state = &mut states[blocked_index];
                    if !state.status.is_running() {
                        state.status = Status::Failed;
                        state.push_log(format!(
                            "!! arranque bloqueado: {dependency} no está listo. Revisa sus logs y vuelve a iniciar los servicios."
                        ));
                    }
                }
                return;
            }
        }
    }

    /// Everything currently running, for restarting it afterwards.
    pub fn running_indices(&self) -> Vec<usize> {
        let states = self.states.lock().expect("supervisor");
        states
            .iter()
            .enumerate()
            .filter(|(_, s)| s.status.is_running())
            .map(|(i, _)| i)
            .collect()
    }

    /// Wait until `index` is healthy, or the timeout passes. Used for the gates.
    pub fn wait_ready(&self, index: usize) -> bool {
        let deadline = Instant::now() + self.cfg.ready_timeout;
        loop {
            self.poll_service(index);
            let st = {
                let states = self.states.lock().expect("supervisor");
                states.get(index).map(|s| s.status)
            };
            match st {
                Some(Status::Up) => return true,
                Some(Status::Exited(_)) | Some(Status::Failed) | Some(Status::Stopped) | None => {
                    return false
                }
                _ => {}
            }
            if Instant::now() >= deadline {
                self.log(index, "!! no pasó el health check dentro del tiempo límite");
                return false;
            }
            std::thread::sleep(Duration::from_millis(300));
        }
    }
}

pub(crate) fn startup_plan(services: &[Service], indices: &[usize]) -> Vec<(usize, bool)> {
    let mut ordered = indices.to_vec();
    ordered.sort_unstable();
    ordered.dedup();
    ordered.retain(|index| *index < services.len());
    // Only built-in frontend commands are independent. Custom commands and explicit
    // gates retain the project's declared dependency order.
    ordered.sort_by_key(|index| {
        let service = &services[*index];
        !(service.root == Root::Frontend
            && matches!(service.runner, Runner::Npm | Runner::Storybook)
            && service.custom_command.is_none()
            && !service.gate)
    });
    ordered
        .into_iter()
        .map(|index| (index, services[index].gate))
        .collect()
}

/// Program candidates + arguments for a service, applying the configured overrides.
/// The front's host, port and proxy file are environment-specific, so they live in
/// `config.toml` rather than in the binary.
pub fn command_for(svc: &Service, cfg: &RunConfig) -> (Vec<String>, Vec<String>) {
    if let Some(cmd) = &svc.custom_command {
        if let Some((prog, args)) = split_configured(cmd) {
            return (prog, args);
        }
    }
    use crate::modules::services::Runner;
    let configured = match svc.runner {
        Runner::Npm => Some(&cfg.front_serve),
        Runner::Storybook => Some(&cfg.storybook_serve),
        Runner::Maven => None,
    };
    if let Some(line) = configured {
        if let Some((prog, args)) = split_configured(line) {
            return (prog, args);
        }
    }
    let (candidates, args) = svc.command();
    (
        candidates.iter().map(|s| s.to_string()).collect(),
        args.iter().map(|s| s.to_string()).collect(),
    )
}

/// Build command for a service: compile without serving.
pub fn build_command_for(svc: &Service, cfg: &RunConfig) -> (Vec<String>, Vec<String>) {
    use crate::modules::services::Runner;
    match svc.runner {
        // No `clean`: `spring-boot:run` compiles anyway, and a full clean here is the
        // slow path nobody asked for.
        Runner::Maven => (
            vec![
                "mvnw.cmd".into(),
                "mvnw.bat".into(),
                "mvn.cmd".into(),
                "mvn.bat".into(),
                "mvn".into(),
            ],
            vec!["-q".into(), "compile".into(), "-DskipTests".into()],
        ),
        Runner::Npm => split_configured(&cfg.front_build)
            .unwrap_or_else(|| (vec!["npm.cmd".into()], vec!["run".into(), "build".into()])),
        Runner::Storybook => (
            vec!["npm.cmd".into(), "npm.bat".into(), "npm".into()],
            vec!["run".into(), "build-storybook".into()],
        ),
    }
}

/// URL to open for a service. The front is served on the host and port given in the
/// configured command (`ng serve --host … --port …`), so opening `localhost` would miss
/// the proxy entirely — the whole point of `--proxy-config`.
pub fn url_for(svc: &Service, cfg: &RunConfig) -> Option<String> {
    if let Some(cmd) = &svc.custom_command {
        let parts = crate::config::split_command(cmd);
        let flag_value = |flag: &str| {
            parts
                .iter()
                .position(|p| p == flag)
                .and_then(|i| parts.get(i + 1))
                .cloned()
        };
        let host = flag_value("--host").unwrap_or_else(|| "localhost".to_string());
        let port = flag_value("--port")
            .or_else(|| svc.port.map(|p| p.to_string()))
            .unwrap_or_default();
        if port.is_empty() {
            return Some(format!("http://{}", host));
        }
        return Some(format!("http://{}:{}", host, port));
    }
    use crate::modules::services::Runner;
    let line = match svc.runner {
        Runner::Npm => Some(&cfg.front_serve),
        Runner::Storybook => Some(&cfg.storybook_serve),
        Runner::Maven => None,
    };
    if let Some(line) = line {
        let parts = crate::config::split_command(line);
        let flag_value = |flag: &str| {
            parts
                .iter()
                .position(|p| p == flag)
                .and_then(|i| parts.get(i + 1))
                .cloned()
        };
        let host = flag_value("--host").unwrap_or_else(|| "localhost".to_string());
        let port = flag_value("--port")
            .or_else(|| svc.port.map(|p| p.to_string()))
            .unwrap_or_default();
        if port.is_empty() {
            return Some(format!("http://{}", host));
        }
        return Some(format!("http://{}:{}", host, port));
    }
    svc.port.map(|p| format!("http://localhost:{}", p))
}

/// Turn a configured command line into (candidates, args). The program gets `.cmd` and
/// `.bat` variants because `ng`, `npm` and `mvn` are all batch wrappers on Windows.
fn split_configured(line: &str) -> Option<(Vec<String>, Vec<String>)> {
    let parts = crate::config::split_command(line);
    let (first, rest) = parts.split_first()?;
    let candidates = vec![
        format!("{}.cmd", first),
        format!("{}.bat", first),
        first.clone(),
    ];
    Some((candidates, rest.to_vec()))
}

/// Kill a process and everything it spawned. `mvn` forks the app JVM, so killing only
/// the parent leaves the port bound.
pub fn kill_tree(pid: u32) {
    let _ = Command::new("taskkill")
        .args(["/F", "/T", "/PID", &pid.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// Same environment the supervisor builds, for callers running a service in the
/// foreground instead of under supervision.
pub fn env_for_public(svc: &Service, dir: &Path, cfg: &RunConfig) -> Vec<(String, String)> {
    env_for(svc, dir, cfg)
}

/// Environment for one service: JVM limits (backend only) plus its own `env/.env`.
fn env_for(svc: &Service, dir: &Path, cfg: &RunConfig) -> Vec<(String, String)> {
    env_for_with_heap(svc, dir, cfg, cfg.heap_for(&svc.alias))
}

fn env_for_with_heap(
    svc: &Service,
    dir: &Path,
    cfg: &RunConfig,
    heap: crate::config::HeapLimits,
) -> Vec<(String, String)> {
    // Ask the tooling not to colour its output in the first place.
    let mut vars: Vec<(String, String)> = crate::modules::ansi::no_colour_env();

    for candidate in [
        dir.join("env").join(".env"),
        dir.join("env").join(".env.example"),
    ] {
        if candidate.exists() {
            if let Ok(file) = env_file::load(&candidate) {
                let hostname = std::env::var("COMPUTERNAME")
                    .or_else(|_| std::env::var("HOSTNAME"))
                    .unwrap_or_else(|_| "local".to_string());
                for (k, v) in file {
                    vars.push((k, v.replace("${HOSTNAME}", &hostname)));
                }
            }
            break;
        }
    }

    if svc.runner == Runner::Maven {
        // HotSpot reads _JAVA_OPTIONS after flags fixed in the POM.
        // JAVA_TOOL_OPTIONS is read before them and cannot enforce the limit.
        let inherited_options = vars
            .iter()
            .rev()
            .find(|(name, _)| name.eq_ignore_ascii_case("_JAVA_OPTIONS"))
            .map(|(_, value)| value.clone())
            .or_else(|| std::env::var("_JAVA_OPTIONS").ok())
            .unwrap_or_default();
        vars.retain(|(name, _)| !name.eq_ignore_ascii_case("_JAVA_OPTIONS"));
        vars.push((
            "_JAVA_OPTIONS".into(),
            format!(
                "{} -Xmx{}m -Xms{}m",
                inherited_options, heap.max_mb, heap.min_mb
            )
            .trim()
            .to_string(),
        ));
    }

    if svc.alias == "tenant" {
        vars.push(("FLYWAY_ENABLED".into(), "true".into()));
    }
    if svc.alias == "config" && cfg.native_config {
        vars.push(("SPRING_PROFILES_ACTIVE".into(), "native".into()));
    }
    vars
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modules::services;

    #[test]
    fn edited_heap_stays_pending_until_used_by_a_new_process() {
        let service = services::resolve("pos").unwrap();
        let mut configuration = cfg();
        let original = crate::config::HeapLimits {
            max_mb: 1024,
            min_mb: 128,
        };
        configuration.heap.insert("pos".into(), original);
        let supervisor = Supervisor::new(&[service.clone()], configuration);
        supervisor
            .applied_heap
            .lock()
            .unwrap()
            .insert("pos".into(), original);
        let edited = crate::config::HeapLimits {
            max_mb: 256,
            min_mb: 64,
        };
        supervisor.update_heap("pos", edited);
        assert_eq!(supervisor.heap_for("pos"), edited);
        assert_eq!(supervisor.heap_of(&service), Some(original));
        assert!(supervisor.heap_pending(&service));
        supervisor
            .applied_heap
            .lock()
            .unwrap()
            .insert("pos".into(), edited);
        assert_eq!(supervisor.heap_of(&service), Some(edited));
        assert!(!supervisor.heap_pending(&service));
    }

    #[test]
    fn environment_file_cannot_override_managed_heap_and_keeps_other_jvm_options() {
        let timestamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let directory =
            std::env::temp_dir().join(format!("tg-supervisor-{}-{timestamp}", std::process::id()));
        std::fs::create_dir_all(directory.join("env")).unwrap();
        std::fs::write(
            directory.join("env/.env"),
            "_JAVA_OPTIONS=\"-Dprobe=true -Xmx2g -Xms512m\"\n",
        )
        .unwrap();
        let variables = env_for_with_heap(
            &services::resolve("pos").unwrap(),
            &directory,
            &cfg(),
            crate::config::HeapLimits {
                max_mb: 256,
                min_mb: 64,
            },
        );
        let options: Vec<_> = variables
            .iter()
            .filter(|(name, _)| name == "_JAVA_OPTIONS")
            .collect();
        assert_eq!(options.len(), 1);
        assert!(options[0].1.contains("-Dprobe=true"));
        assert!(options[0].1.ends_with("-Xmx256m -Xms64m"));
        assert!(directory.starts_with(std::env::temp_dir()));
        std::fs::remove_dir_all(&directory).unwrap();
    }

    fn cfg() -> RunConfig {
        RunConfig {
            backend_root: PathBuf::from(r"C:\back"),
            frontend_root: PathBuf::from(r"C:\front"),
            heap: crate::config::Config::default().heap,
            native_config: false,
            ready_timeout: Duration::from_secs(1),
            front_serve: "ng serve --host techgrow.techgrowgastro.com --port 4200".into(),
            front_build: "ng build".into(),
            storybook_serve: "npm run storybook".into(),
            tasks: crate::config::Config::default().tasks,
        }
    }

    #[test]
    fn log_buffer_is_capped_and_counts_drops() {
        let mut st = ServiceState::new(services::resolve("pos").unwrap());
        for i in 0..(LOG_CAP + 250) {
            st.push_log(format!("line {}", i));
        }
        assert_eq!(st.logs.len(), LOG_CAP, "el buffer debe estar acotado");
        assert_eq!(st.dropped, 250);
        // The oldest survivor is the 250th line, so the newest is always kept.
        assert_eq!(st.logs.back().unwrap(), &format!("line {}", LOG_CAP + 249));
    }

    #[test]
    fn backend_gets_heap_limits_and_frontend_does_not() {
        let back = env_for(
            &services::resolve("pos").unwrap(),
            Path::new(r"C:\nope"),
            &cfg(),
        );
        assert!(back
            .iter()
            .any(|(k, v)| k == "_JAVA_OPTIONS" && v.contains("-Xmx512m")));

        let front = env_for(
            &services::resolve("front").unwrap(),
            Path::new(r"C:\nope"),
            &cfg(),
        );
        assert!(
            !front.iter().any(|(k, _)| k == "_JAVA_OPTIONS"),
            "el front es Node, no debe recibir flags de JVM"
        );
    }

    #[test]
    fn native_profile_only_touches_config() {
        let mut c = cfg();
        c.native_config = true;
        let conf = env_for(
            &services::resolve("config").unwrap(),
            Path::new(r"C:\nope"),
            &c,
        );
        assert!(conf
            .iter()
            .any(|(k, v)| k == "SPRING_PROFILES_ACTIVE" && v == "native"));
        let pos = env_for(
            &services::resolve("pos").unwrap(),
            Path::new(r"C:\nope"),
            &c,
        );
        assert!(!pos.iter().any(|(k, _)| k == "SPRING_PROFILES_ACTIVE"));
    }

    #[test]
    fn front_uses_the_configured_serve_command() {
        // The host, port and proxy file are environment-specific, so they come from
        // config.toml and not from the binary.
        let mut c = cfg();
        c.front_serve = "ng serve --host mi.host --port 4300 --proxy-config .\\p.json".into();
        let (cand, args) = command_for(&services::resolve("front").unwrap(), &c);
        // `.cmd` first: `ng` is a batch wrapper and Command ignores PATHEXT.
        assert_eq!(cand[0], "ng.cmd");
        assert!(cand.contains(&"ng".to_string()));
        assert_eq!(
            args,
            vec![
                "serve",
                "--host",
                "mi.host",
                "--port",
                "4300",
                "--proxy-config",
                ".\\p.json"
            ]
        );
    }

    #[test]
    fn startup_overlaps_frontend_and_preserves_backend_dependency_order() {
        let all = services::all();
        let scrambled: Vec<usize> = (0..all.len()).rev().chain(std::iter::once(5)).collect();
        let plan = startup_plan(&all, &scrambled);
        let names: Vec<&str> = plan
            .iter()
            .map(|(index, _)| all[*index].alias.as_str())
            .collect();
        assert_eq!(&names[..4], ["front", "storybook", "config", "auth"]);
        let gates: Vec<&str> = plan
            .iter()
            .filter(|(_, gate)| *gate)
            .map(|(index, _)| all[*index].alias.as_str())
            .collect();
        assert_eq!(gates, ["config"]);
        let backends: Vec<usize> = plan
            .iter()
            .filter(|(index, _)| all[*index].runner == Runner::Maven)
            .map(|(index, _)| *index)
            .collect();
        assert!(backends.windows(2).all(|pair| pair[0] < pair[1]));
        assert_eq!(plan.len(), all.len());
    }

    #[test]
    #[ignore = "Measures real child-process scheduling with isolated Node HTTP fixtures"]
    fn measure_startup_overlap() {
        struct RunningFixture(Supervisor);
        impl Drop for RunningFixture {
            fn drop(&mut self) {
                for state in self.0.states.lock().unwrap().iter_mut() {
                    if let Some(mut child) = state.child.take() {
                        let _ = child.kill();
                        let _ = child.wait();
                    }
                }
            }
        }

        let directory =
            std::env::temp_dir().join(format!("tg-startup-measure-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(directory.join("server.cjs"), r#"
const http = require('node:http');
const fs = require('node:fs');
const [alias, port, delay] = process.argv.slice(2);
fs.appendFileSync('events.jsonl', JSON.stringify({alias, event:'start', at:Date.now()})+'\n');
setTimeout(() => http.createServer((request, response) => response.end('ok')).listen(Number(port), '127.0.0.1', () => {
  fs.appendFileSync('events.jsonl', JSON.stringify({alias, event:'ready', at:Date.now()})+'\n');
}), Number(delay));
"#).unwrap();
        let mut durations = Vec::new();
        for overlapping in [false, true] {
            let reservations: Vec<_> = (0..4)
                .map(|_| std::net::TcpListener::bind("127.0.0.1:0").unwrap())
                .collect();
            let mut fixture_services = Vec::new();
            let mut configuration = cfg();
            configuration.backend_root = directory.clone();
            configuration.frontend_root = directory.clone();
            configuration.ready_timeout = Duration::from_secs(10);
            for (index, (alias, delay)) in [
                ("config", 600),
                ("auth", 1500),
                ("pos", 400),
                ("front", 1500),
            ]
            .iter()
            .enumerate()
            {
                let mut service = services::resolve(alias).unwrap();
                // Baseline reproduces the previous auth barrier and late frontend.
                if *alias == "auth" && !overlapping {
                    service.gate = true;
                }
                service.dir = ".".into();
                service.port = Some(reservations[index].local_addr().unwrap().port());
                let command = format!("node server.cjs {alias} {} {delay}", service.port.unwrap());
                if *alias == "front" {
                    configuration.front_serve = command;
                } else {
                    service.custom_command = Some(command);
                }
                fixture_services.push(service);
            }
            std::fs::write(directory.join("events.jsonl"), "").unwrap();
            let running = RunningFixture(Supervisor::new(&fixture_services, configuration));
            drop(reservations);
            let started = Instant::now();
            if overlapping {
                running.0.start_sequence(&[0, 1, 2, 3]);
            } else {
                for (index, service) in fixture_services.iter().enumerate() {
                    running.0.start(index);
                    if service.gate {
                        assert!(running.0.wait_ready(index));
                    }
                }
            }
            for index in 0..4 {
                assert!(running.0.wait_ready(index));
            }
            durations.push(started.elapsed());
            let events: Vec<serde_json::Value> =
                std::fs::read_to_string(directory.join("events.jsonl"))
                    .unwrap()
                    .lines()
                    .map(|line| serde_json::from_str(line).unwrap())
                    .collect();
            let timestamp = |alias: &str, event: &str| {
                events
                    .iter()
                    .find(|entry| entry["alias"] == alias && entry["event"] == event)
                    .unwrap()["at"]
                    .as_u64()
                    .unwrap()
            };
            assert!(timestamp("auth", "start") >= timestamp("config", "ready"));
            assert!(timestamp("pos", "start") >= timestamp("config", "ready"));
            if overlapping {
                assert!(timestamp("pos", "start") < timestamp("auth", "ready"));
                assert!(timestamp("front", "start") < timestamp("config", "ready"));
            } else {
                assert!(timestamp("pos", "start") >= timestamp("auth", "ready"));
            }
        }
        println!(
            "Isolated scheduling: sequential {:.2}s; overlapping {:.2}s",
            durations[0].as_secs_f64(),
            durations[1].as_secs_f64()
        );
        assert!(durations[1] < durations[0]);
        assert!(directory.starts_with(std::env::temp_dir()));
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn custom_frontend_and_explicit_gates_keep_their_declared_order() {
        let mut all = services::all();
        for service in &mut all {
            if service.alias == "front" {
                service.custom_command = Some("npm run custom".into());
            }
            if service.alias == "storybook" {
                service.gate = true;
            }
        }
        let indices: Vec<usize> = (0..all.len()).collect();
        assert_eq!(
            startup_plan(&all, &indices)
                .iter()
                .map(|entry| entry.0)
                .collect::<Vec<_>>(),
            indices
        );
        assert!(startup_plan(&all, &[usize::MAX]).is_empty());
    }

    #[test]
    fn failed_gate_blocks_backends_but_not_independent_frontend() {
        let all = services::all();
        let sup = Supervisor::new(&all, cfg());
        let scrambled: Vec<usize> = (0..all.len()).rev().collect();
        sup.start_sequence(&scrambled);
        let states = sup.states.lock().unwrap();
        assert!(states.iter().all(|state| state.status == Status::Failed));
        assert!(states[1]
            .logs
            .iter()
            .any(|line| line.contains("arranque bloqueado: config")));
        let front = states
            .iter()
            .find(|state| state.svc.alias == "front")
            .unwrap();
        assert!(front
            .logs
            .iter()
            .any(|line| line.contains("directorio no encontrado")));
    }

    #[test]
    fn auth_failure_does_not_block_other_backends() {
        let services = [
            services::resolve("auth").unwrap(),
            services::resolve("pos").unwrap(),
        ];
        let supervisor = Supervisor::new(&services, cfg());
        supervisor.start_sequence(&[0, 1]);
        let states = supervisor.states.lock().unwrap();
        assert_eq!(states[0].status, Status::Failed);
        assert_eq!(states[1].status, Status::Failed);
        assert!(states[1]
            .logs
            .iter()
            .any(|line| line.contains("directorio no encontrado")));
        assert!(!states[1]
            .logs
            .iter()
            .any(|line| line.contains("arranque bloqueado")));
    }

    #[test]
    fn waiting_on_gate_does_not_probe_unrelated_services() {
        use std::io::Write;
        let gate_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let unrelated_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        unrelated_listener.set_nonblocking(true).unwrap();
        let mut gate = services::resolve("config").unwrap();
        gate.port = Some(gate_listener.local_addr().unwrap().port());
        let mut unrelated = services::resolve("pos").unwrap();
        unrelated.port = Some(unrelated_listener.local_addr().unwrap().port());
        let sup = Supervisor::new(&[gate, unrelated], cfg());
        for state in sup.states.lock().unwrap().iter_mut() {
            state.status = Status::Starting;
        }
        let server = std::thread::spawn(move || {
            let (mut connection, _) = gate_listener.accept().unwrap();
            let mut request = [0; 1024];
            connection.read(&mut request).unwrap();
            connection.write_all(b"HTTP/1.1 200 OK\r\n\r\n").unwrap();
        });
        assert!(sup.wait_ready(0));
        server.join().unwrap();
        assert_eq!(
            unrelated_listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }

    #[test]
    fn running_indices_only_reports_live_services() {
        let sup = Supervisor::new(&services::all(), cfg());
        assert!(sup.running_indices().is_empty());
        {
            let mut states = sup.states.lock().unwrap();
            states[0].status = Status::Up;
            states[3].status = Status::Starting;
            states[4].status = Status::Stopped;
            states[5].status = Status::Failed;
        }
        assert_eq!(sup.running_indices(), vec![0, 3]);
    }

    #[test]
    fn front_url_uses_the_configured_host_not_localhost() {
        // Opening localhost bypasses the proxy, which is the whole point of
        // --proxy-config: the app must be reached through the configured host.
        let mut c = cfg();
        c.front_serve =
            "ng serve --host techgrow.techgrowgastro.com --port 4200 --proxy-config .\\p.json"
                .into();
        assert_eq!(
            url_for(&services::resolve("front").unwrap(), &c).as_deref(),
            Some("http://techgrow.techgrowgastro.com:4200")
        );
    }

    #[test]
    fn front_url_falls_back_when_no_host_is_given() {
        let mut c = cfg();
        c.front_serve = "ng serve".into();
        assert_eq!(
            url_for(&services::resolve("front").unwrap(), &c).as_deref(),
            Some("http://localhost:4200")
        );
    }

    #[test]
    fn backend_url_is_plain_localhost() {
        let c = cfg();
        assert_eq!(
            url_for(&services::resolve("pos").unwrap(), &c).as_deref(),
            Some("http://localhost:8086")
        );
    }

    #[test]
    fn tasks_are_filtered_by_project_plus_wildcards() {
        let sup = Supervisor::new(&services::all(), cfg());
        let front_idx = services::all()
            .iter()
            .position(|s| s.alias == "front")
            .unwrap();
        let names: Vec<String> = sup
            .tasks_for(front_idx)
            .iter()
            .map(|t| t.name.clone())
            .collect();
        assert!(
            names.iter().any(|n| n.contains("lint")),
            "el front debe ofrecer el lint de la librería: {:?}",
            names
        );

        let pos_idx = services::all()
            .iter()
            .position(|s| s.alias == "pos")
            .unwrap();
        let pos: Vec<String> = sup
            .tasks_for(pos_idx)
            .iter()
            .map(|t| t.command.clone())
            .collect();
        assert!(
            pos.iter().all(|c| !c.contains("npm")),
            "un backend no corre npm: {:?}",
            pos
        );
        assert!(!pos.is_empty(), "las tareas `*` deben aplicar a backend");
    }

    #[test]
    fn task_output_lives_apart_from_the_service_log() {
        let sup = Supervisor::new(&[services::resolve("pos").unwrap()], cfg());
        // A command that cannot exist: the failure must land in the task buffer only.
        sup.run_task(0, "inexistente", "programa-que-no-existe-xyz --algo");
        let states = sup.states.lock().unwrap();
        assert!(states[0].logs.is_empty(), "el log del servicio no se toca");
        assert!(
            !states[0].task_log.is_empty(),
            "la salida va al buffer de tareas"
        );
        assert!(
            states[0].task_running.is_none(),
            "la tarea debe quedar cerrada"
        );
    }

    #[test]
    fn backend_ignores_the_front_command() {
        let mut c = cfg();
        c.front_serve = "ng serve".into();
        let (cand, args) = command_for(&services::resolve("pos").unwrap(), &c);
        assert_eq!(cand[0], "mvnw.cmd");
        assert!(args.contains(&"spring-boot:run".to_string()));
    }

    #[test]
    fn build_commands_never_serve() {
        let c = cfg();
        let (_, front) = build_command_for(&services::resolve("front").unwrap(), &c);
        assert!(front.contains(&"build".to_string()));
        assert!(
            !front.contains(&"serve".to_string()),
            "el build no debe servir"
        );

        let (_, back) = build_command_for(&services::resolve("pos").unwrap(), &c);
        assert!(back.contains(&"compile".to_string()));
        assert!(
            !back.iter().any(|a| a == "clean"),
            "sin clean: es el camino lento"
        );

        let (_, sb) = build_command_for(&services::resolve("storybook").unwrap(), &c);
        assert!(sb.contains(&"build-storybook".to_string()));
    }

    #[test]
    fn log_lines_are_stripped_of_ansi_before_storing() {
        // The garbage-characters bug: Maven colours its output and the TUI renders text.
        let dirty = "\u{1B}[32mINFO\u{1B}[0m listo";
        assert_eq!(crate::modules::ansi::strip(dirty), "INFO listo");
    }

    #[test]
    fn tenant_enables_flyway() {
        let t = env_for(&services::tenant(), Path::new(r"C:\nope"), &cfg());
        assert!(t.iter().any(|(k, v)| k == "FLYWAY_ENABLED" && v == "true"));
    }

    #[test]
    fn starting_a_missing_directory_is_reported_not_panicked() {
        let sup = Supervisor::new(&[services::resolve("pos").unwrap()], cfg());
        sup.start(0);
        let states = sup.states.lock().unwrap();
        assert_eq!(states[0].status, Status::Failed);
        assert!(states[0]
            .logs
            .iter()
            .any(|l| l.contains("directorio no encontrado")));
    }

    #[test]
    fn status_labels_and_running_flags() {
        assert!(Status::Starting.is_running());
        assert!(Status::Up.is_running());
        assert!(!Status::Stopped.is_running());
        assert!(!Status::Exited(1).is_running());
        assert!(!Status::Idle.is_running());
        assert_eq!(Status::Up.label(), "activo");
    }

    #[test]
    fn rebuild_bom_restarts_only_filtered_running_targets() {
        let svcs = vec![
            services::resolve("config").unwrap(),
            services::resolve("pos").unwrap(),
            services::resolve("bff").unwrap(),
        ];
        let sup = Supervisor::new(&svcs, cfg());
        {
            let mut states = sup.states.lock().unwrap();
            states[0].status = Status::Up; // config
            states[1].status = Status::Up; // pos
            states[2].status = Status::Up; // bff
        }
        // If bom directory does not exist, install_bom fails gracefully and stops nothing
        sup.rebuild_bom_and_restart_targets(&[1], false);
        let states = sup.states.lock().unwrap();
        // Since install_bom returned false on missing bom dir, no services were stopped
        assert_eq!(states[0].status, Status::Up);
        assert_eq!(states[1].status, Status::Up);
        assert_eq!(states[2].status, Status::Up);
    }
}
