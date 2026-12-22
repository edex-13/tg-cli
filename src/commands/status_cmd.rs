use crate::cli::ScopeArgs;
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
    let snapshots = crate::ui::progress::during("Leyendo ramas y cambios", || git::scan(&repos));
    render_table(&snapshots, &cfg.dev_branch);
    render_summary(&snapshots, &cfg.dev_branch);
    Ok(())
}

/// Aligned table: REPO · RAMA · SYNC · CAMBIOS · ESTADO
pub fn render_table(snaps: &[Snapshot], dev_branch: &str) {
    let mut ordered_snapshots: Vec<&Snapshot> = snaps.iter().collect();
    ordered_snapshots.sort_by(|left, right| left.compare_by_branch(right, dev_branch));
    let rows: Vec<[String; 5]> = ordered_snapshots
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
    let mut widths = [0usize; 5];
    for (index, header) in headers.iter().enumerate() {
        widths[index] = unicode_width::UnicodeWidthStr::width(*header);
    }
    for row in &rows {
        for (index, cell) in row.iter().enumerate() {
            widths[index] = widths[index].max(unicode_width::UnicodeWidthStr::width(cell.as_str()));
        }
    }
    if std::io::IsTerminal::is_terminal(&std::io::stdout()) {
        let terminal_width = crossterm::terminal::size()
            .map(|size| usize::from(size.0))
            .unwrap_or(100);
        // Keep counts intact: clipping the middle could hide changed files or commits.
        let minimum = [8, 8, widths[2], widths[3], 6];
        while widths.iter().sum::<usize>() + 10 > terminal_width {
            let widest = (0..widths.len())
                .filter(|index| widths[*index] > minimum[*index])
                .max_by_key(|index| widths[*index]);
            let Some(index) = widest else { break };
            widths[index] -= 1;
        }
    }

    println!();
    let head: String = headers
        .iter()
        .enumerate()
        .map(|(index, header)| print::fit_cell(header, widths[index]))
        .collect::<Vec<_>>()
        .join("  ");
    println!("  {}", head.trim_end().bright_black().bold());

    for (row, snap) in rows.iter().zip(&ordered_snapshots) {
        let repo = print::fit_cell(&row[0], widths[0]);
        let branch_plain = print::fit_cell(&row[1], widths[1]);
        let branch = if matches!(snap.branch.as_str(), "dev" | "main") || snap.branch == dev_branch
        {
            branch_plain.bright_black().to_string()
        } else if snap.detached {
            branch_plain.red().to_string()
        } else {
            branch_plain.bright_cyan().to_string()
        };
        let sync = colorize_sync(snap, &print::fit_cell(&row[2], widths[2]));
        let changes = colorize_changes(snap, &print::fit_cell(&row[3], widths[3]));
        let state_cell = print::fit_cell(&row[4], widths[4]);
        let state = colorize_state(snap, state_cell.trim_end());
        println!("  {}  {}  {}  {}  {}", repo, branch, sync, changes, state);
        if let Some(error) = &snap.error {
            print::detail(error);
        }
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
        padded.green().to_string()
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
    let ahead: Vec<&str> = snaps
        .iter()
        .filter(|snapshot| snapshot.ok() && snapshot.ahead > 0)
        .map(|snapshot| snapshot.repo.as_str())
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
        print::error(format!(
            "conflictos sin resolver en: {}",
            conflicted.join(", ")
        ));
    }
    if !broken.is_empty() {
        print::error(format!("no pude inspeccionar: {}", broken.join(", ")));
    }
    if !behind.is_empty() {
        print::warn(format!(
            "{} repo(s) atrasados respecto a su upstream",
            behind.len()
        ));
        print::hint(format!(
            "`tg git --repos {} pull` para integrar su upstream",
            behind.join(",")
        ));
    }
    if !unpushed.is_empty() {
        print::info(format!("rama local sin subir en: {}", unpushed.join(", ")));
        print::hint("`tg pr` cuando quieras publicar y abrir la merge request");
    }
    if !dirty.is_empty() {
        print::info(format!("cambios sin commitear en: {}", dirty.join(", ")));
    }
    if !ahead.is_empty() {
        print::info(format!(
            "commits pendientes de subir en: {}",
            ahead.join(", ")
        ));
        print::hint("`tg pr` para verificar y publicar la feature");
    }
    if !snaps.is_empty()
        && snaps.iter().all(|snapshot| {
            snapshot.ok()
                && !snapshot.dirty()
                && !snapshot.detached
                && snapshot.upstream.is_some()
                && snapshot.ahead == 0
                && snapshot.behind == 0
        })
    {
        print::success("Repos limpios y sincronizados con su upstream.");
    }
}
