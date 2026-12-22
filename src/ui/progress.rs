//! Transient feedback for quiet operations. Never writes animation into pipes.
use colored::Colorize;
use crossterm::{
    cursor::MoveToColumn,
    execute,
    style::Print,
    terminal::{Clear, ClearType},
};
use std::io::{IsTerminal, Write};
use std::sync::mpsc::{self, Sender};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub struct Progress {
    stop: Sender<()>,
    worker: Option<JoinHandle<()>>,
}

impl Progress {
    /// Use only while output is captured: stop the indicator before printing results.
    pub fn new(label: impl Into<String>) -> Self {
        let (stop, receiver) = mpsc::channel();
        let enabled = std::io::stderr().is_terminal()
            && std::io::stdout().is_terminal()
            && std::env::var("TERM").as_deref() != Ok("dumb");
        let worker = enabled.then(|| {
            let label = label.into().replace(['\n', '\r', '\t'], " ");
            std::thread::spawn(move || {
                let started = Instant::now();
                let frames = ["◐", "◓", "◑", "◒"];
                let mut frame = 0;
                let mut output = std::io::stderr();
                // Fast operations never flash a spinner.
                while receiver
                    .recv_timeout(Duration::from_millis(120))
                    .is_err_and(|error| error == mpsc::RecvTimeoutError::Timeout)
                {
                    let width = crossterm::terminal::size()
                        .map(|size| usize::from(size.0))
                        .unwrap_or(80);
                    let message = format!(
                        "{} {} · {:.1}s",
                        frames[frame % frames.len()],
                        label,
                        started.elapsed().as_secs_f64()
                    );
                    let message = super::print::fit_cell(&message, width.saturating_sub(1));
                    let _ = execute!(
                        output,
                        MoveToColumn(0),
                        Clear(ClearType::CurrentLine),
                        Print(message.trim_end().bright_cyan())
                    );
                    let _ = output.flush();
                    frame += 1;
                }
                if frame > 0 {
                    let _ = execute!(output, MoveToColumn(0), Clear(ClearType::CurrentLine));
                }
            })
        });
        Self { stop, worker }
    }
}

impl Drop for Progress {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

pub fn during<T>(label: impl Into<String>, operation: impl FnOnce() -> T) -> T {
    let _progress = Progress::new(label);
    operation()
}
