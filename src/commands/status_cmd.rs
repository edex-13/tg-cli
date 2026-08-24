use crate::cli::ScopeArgs;
use crate::commands::park_cmd;
use crate::context::AppContext;
use crate::modules::git::{self, Snapshot};
use crate::ui::{print, select};
use anyhow::Result;
use colored::*;

pub fn run(ctx: &AppContext, args: ScopeArgs) -> Result<()> {
    let cfg = ctx.config()?;
    if cfg.repos.is_empty() {
        print::warn("No hay repositorios registrados. Ejecuta `tg config` primero.");
        return Ok(());
    }

    // The dashboard is read-only, so "everything" is the natural default here.
    let repos = if args.is_explicit() {
        select::resolve_repos(&cfg, &args, "¿De qué repos ver el estado?")?
    } else {
        cfg.repos.iter().collect()
    };

    print::section(&format!("Estado de {} repo(s)", repos.len()));
    let snaps = git::scan(&repos);
    render_table(&snaps, &cfg.dev_branch);
    render_summary(&snaps, &cfg.dev_branch);
    park_cmd::show_parked_banner();
    Ok(())
}

/// Aligned table: REPO · RAMA · SYNC · CAMBIOS · ESTADO
pub fn render_table(snaps: &[Snapshot], dev_branch: &str) {
    let rows: Vec<[String; 5]> = snaps
        .iter()
        .map(|s| {
            [
                s.repo.clone(),
                if s.ok() { s.branch.clone() } else { "?".into() },
                sync_cell(s),
                changes_cell(s),
                state_text(s),
            ]
        })
        .collect();

    let headers = ["REPO", "RAMA", "SYNC", "CAMBIOS", "ESTADO"];
    let mut w = [0usize; 5];
    for (i, h) in headers.iter().enumerate() {
        w[i] = h.chars().count();
    }
    for r in &rows {
        for (i, cell) in r.iter().enumerate() {
            w[i] = w[i].max(cell.chars().count());
        }
    }

    // The trailing column is never padded — an error message in one row would
    // otherwise stretch every other row's whitespace across the terminal.
    w[4] = 0;

    println!();
    let head: String = headers
        .iter()
        .enumerate()
        .map(|(i, h)| print::pad(h, w[i]))
        .collect::<Vec<_>>()
        .join("  ");
    println!("  {}", head.trim_end().bright_black().bold());

    for (row, snap) in rows.iter().zip(snaps.iter()) {
        let repo = print::pad(&row[0], w[0]);
        let branch_plain = print::pad(&row[1], w[1]);
        let branch = if snap.branch == dev_branch {
            branch_plain.bright_black().to_string()
        } else if snap.detached {
            branch_plain.red().to_string()
        } else {
            branch_plain.bright_cyan().to_string()
        };
        let sync = colorize_sync(snap, &print::pad(&row[2], w[2]));
        let changes = colorize_changes(snap, &print::pad(&row[3], w[3]));
        let state = colorize_state(snap, &print::pad(&row[4], w[4]));
        println!("  {}  {}  {}  {}  {}", repo, branch, sync, changes, state);
    }
}

fn sync_cell(s: &Snapshot) -> String {
    if !s.ok() {
        return "—".into();
    }
    if s.upstream.is_none() {
        return "sin upstream".into();
    }
    match (s.ahead, s.behind) {
        (0, 0) => "=".into(),
        (a, 0) => format!("↑{}", a),
        (0, b) => format!("↓{}", b),
        (a, b) => format!("↑{} ↓{}", a, b),
    }
}

fn changes_cell(s: &Snapshot) -> String {
    if !s.ok() {
        return "—".into();
    }
    if !s.dirty() {
        return "limpio".into();
    }
    let mut parts = Vec::new();
    if s.tracked_changes() > 0 {
        parts.push(format!("{} mod", s.tracked_changes()));
    }
    if s.untracked > 0 {
        parts.push(format!("{} nuevo", s.untracked));
    }
    parts.join(" + ")
}

fn state_text(s: &Snapshot) -> String {
    if let Some(e) = &s.error {
        return format!("error: {}", e);
    }
    if s.conflicted > 0 {
        return format!("⚠ {} en conflicto", s.conflicted);
    }
    if s.detached {
        return "⚠ HEAD desacoplado".into();
    }
    if s.behind > 0 && s.ahead > 0 {
        return "divergido".into();
    }
    if s.behind > 0 {
        return "atrasado".into();
    }
    if s.dirty() {
        return "en progreso".into();
    }
    "ok".into()
}

fn colorize_sync(s: &Snapshot, padded: &str) -> String {
    if !s.ok() || s.upstream.is_none() {
        padded.bright_black().to_string()
    } else if s.behind > 0 {
        padded.yellow().to_string()
    } else if s.ahead > 0 {
        padded.bright_blue().to_string()
    } else {
        padded.bright_black().to_string()
    }
}

fn colorize_changes(s: &Snapshot, padded: &str) -> String {
    if !s.ok() {
        padded.bright_black().to_string()
    } else if s.dirty() {
        padded.yellow().to_string()
    } else {
        padded.bright_black().to_string()
    }
}

fn colorize_state(s: &Snapshot, padded: &str) -> String {
    if s.error.is_some() || s.conflicted > 0 || s.detached {
        padded.red().to_string()
    } else if s.behind > 0 || s.dirty() {
        padded.yellow().to_string()
    } else {
        padded.green().to_string()
    }
}

fn render_summary(snaps: &[Snapshot], dev_branch: &str) {
    let behind: Vec<&str> = snaps
        .iter()
        .filter(|s| s.ok() && s.behind > 0)
        .map(|s| s.repo.as_str())
        .collect();
    let dirty: Vec<&str> = snaps
        .iter()
        .filter(|s| s.ok() && s.dirty())
        .map(|s| s.repo.as_str())
        .collect();
    let conflicted: Vec<&str> = snaps
        .iter()
        .filter(|s| s.conflicted > 0)
        .map(|s| s.repo.as_str())
        .collect();
    let broken: Vec<&str> = snaps
        .iter()
        .filter(|s| !s.ok())
        .map(|s| s.repo.as_str())
        .collect();
    let unpushed: Vec<&str> = snaps
        .iter()
        .filter(|s| s.ok() && s.branch != dev_branch && !s.detached && s.upstream.is_none())
        .map(|s| s.repo.as_str())
        .collect();

    println!();
    if !conflicted.is_empty() {
        print::error(format!("conflictos sin resolver en: {}", conflicted.join(", ")));
    }
    if !broken.is_empty() {
        print::error(format!("no pude inspeccionar: {}", broken.join(", ")));
    }
    if !behind.is_empty() {
        print::warn(format!("{} repo(s) atrasados respecto a su upstream", behind.len()));
        print::hint("`tg sync --all` para traer los cambios");
    }
    if !unpushed.is_empty() {
        print::info(format!("rama local sin subir en: {}", unpushed.join(", ")));
        print::hint("`tg pr` cuando quieras publicar y abrir la merge request");
    }
    if !dirty.is_empty() {
        print::info(format!("cambios sin commitear en: {}", dirty.join(", ")));
        print::hint("`tg park` si necesitas dejarlo a medias y cambiar de tarea");
    }
    if conflicted.is_empty() && broken.is_empty() && behind.is_empty() && dirty.is_empty() {
        print::success(format!("todo al día sobre `{}`", dev_branch));
    }
}
