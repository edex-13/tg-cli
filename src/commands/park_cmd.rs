use crate::cli::{ParkAction, ParkArgs, ResumeArgs};
use crate::config::RepoEntry;
use crate::context::AppContext;
use crate::modules::git::{self, StashApply};
use crate::modules::park::{self, Park, ParkEntry, ParkStore};
use crate::ui::{print, select};
use anyhow::{anyhow, Result};
use chrono::Utc;
use colored::*;

// ─────────────────────────────────────────────────────────────────────────────
// tg park
// ─────────────────────────────────────────────────────────────────────────────

pub fn run(ctx: &AppContext, args: ParkArgs) -> Result<()> {
    match args.action {
        Some(ParkAction::List) => list(),
        Some(ParkAction::Drop { ref name }) => drop_park(ctx, name),
        None => save(ctx, args),
    }
}

fn save(ctx: &AppContext, args: ParkArgs) -> Result<()> {
    let cfg = ctx.config()?;
    if cfg.repos.is_empty() {
        print::warn("No hay repositorios registrados. Ejecuta `tg config` primero.");
        return Ok(());
    }

    // Default scope: every repo that is actually mid-feature. A parked feature spans
    // whatever repos you touched, and remembering which ones is the CLI's job.
    let repos: Vec<&RepoEntry> = if args.scope.is_explicit() {
        select::resolve_repos(&cfg, &args.scope, "¿Qué repos guardar?")?
    } else {
        let all: Vec<&RepoEntry> = cfg.repos.iter().collect();
        let snaps = git::scan(&all);
        // "Trabajo sin terminar" is not the same as "archivos sin guardar": a feature
        // whose commits are all made but not merged yet is the most common case.
        let candidates: Vec<&RepoEntry> = all
            .iter()
            .zip(snaps.iter())
            .filter(|(_, s)| s.ok() && !s.detached && (s.dirty() || s.branch != cfg.dev_branch))
            .map(|(r, _)| *r)
            .collect();
        if candidates.is_empty() {
            print::info(format!(
                "Todos los repos están limpios y en `{}` — no hay nada a medias que guardar.",
                cfg.dev_branch
            ));
            return Ok(());
        }
        print::section("Repos con trabajo sin terminar");
        let ahead = git::commits_not_merged_many(&candidates, &cfg.remote, &cfg.dev_branch);
        for (r, s) in all.iter().zip(snaps.iter()) {
            if !candidates.iter().any(|c| c.name == r.name) {
                continue;
            }
            let commits = ahead.get(&r.name).copied().unwrap_or(0);
            let mut detail = s.branch.clone();
            if commits > 0 {
                detail.push_str(&format!(" · {} commit(s) sin mergear", commits));
            }
            if s.dirty() {
                detail.push_str(&format!(
                    " · {} cambio(s) sin commitear",
                    s.tracked_changes() + s.untracked
                ));
            }
            print::step(&r.name, detail);
        }
        if !ctx.confirm("¿Guardar el trabajo de estos repos?", true)? {
            let names = select::pick_repos(&cfg, "Elige los repos a guardar", false)?;
            cfg.select_repos(&names).into_iter().collect()
        } else {
            candidates
        }
    };

    if repos.is_empty() {
        print::warn("Ningún repo seleccionado — nada por hacer.");
        return Ok(());
    }

    let snaps = git::scan(&repos);
    let branches: Vec<String> = snaps
        .iter()
        .filter(|s| s.ok() && !s.detached)
        .map(|s| s.branch.clone())
        .collect();
    if branches.is_empty() {
        return Err(anyhow!(
            "no pude leer la rama de ningún repo seleccionado — nada que guardar"
        ));
    }

    let slug = match &args.name {
        Some(n) => park::slugify(n),
        None => {
            let suggested = park::suggest_slug(&branches);
            if ctx.assume_yes {
                suggested
            } else {
                park::slugify(&select::ask_text(
                    "Nombre para este trabajo pausado",
                    Some(&suggested),
                )?)
            }
        }
    };
    if slug.is_empty() {
        return Err(anyhow!("el nombre quedó vacío después de normalizarlo"));
    }

    let note = match &args.note {
        Some(n) => n.clone(),
        None if ctx.assume_yes || ctx.dry_run => String::new(),
        None => select::ask_text("Nota para tu yo del futuro (enter para omitir)", Some(""))?,
    };

    let mut store = ParkStore::load()?;
    if store.find(&slug).map(|p| p.slug == slug).unwrap_or(false)
        && !ctx.confirm(
            &format!("Ya existe un trabajo pausado llamado `{}`. ¿Reemplazarlo?", slug),
            false,
        )?
    {
        print::info("Cancelado.");
        return Ok(());
    }

    print::section(&format!("Guardando `{}`", slug));

    let ref_name = park::pinned_ref_name(&slug);
    let mut entries: Vec<ParkEntry> = Vec::new();
    let ahead = git::commits_not_merged_many(&repos, &cfg.remote, &cfg.dev_branch);

    for (repo, snap) in repos.iter().zip(snaps.iter()) {
        if let Some(e) = &snap.error {
            print::warn(format!("[{}] saltado: {}", repo.name, e));
            continue;
        }
        if snap.detached {
            print::warn(format!("[{}] saltado: HEAD desacoplado", repo.name));
            continue;
        }

        let commits_ahead = ahead.get(&repo.name).copied().unwrap_or(0);

        if ctx.dry_run {
            print::dry_run(format!(
                "[{}] se guardaría la rama `{}`{}{}",
                repo.name,
                snap.branch,
                if commits_ahead > 0 {
                    format!(" con {} commit(s) sin mergear", commits_ahead)
                } else {
                    String::new()
                },
                if snap.dirty() {
                    format!(" y {} cambio(s) sin commitear", snap.tracked_changes() + snap.untracked)
                } else {
                    String::new()
                }
            ));
            continue;
        }

        let mut entry = ParkEntry {
            repo: repo.name.clone(),
            path: repo.path.clone(),
            branch: snap.branch.clone(),
            stash_sha: None,
            pinned_ref: None,
            changed: snap.tracked_changes(),
            untracked: snap.untracked,
            commits_ahead,
        };

        if snap.dirty() {
            match git::stash_push(&repo.path, &format!("tg-park/{}", slug)) {
                Ok(Some(sha)) => {
                    // Pin it so `git gc` can never reclaim the stash commit.
                    let pinned = git::pin_ref(&repo.path, &ref_name, &sha);
                    entry.pinned_ref = pinned.then(|| ref_name.clone());
                    entry.stash_sha = Some(sha);
                    println!(
                        "  {} {} {}",
                        "✓".green().bold(),
                        repo.name.bold(),
                        format!("rama `{}` · {}", snap.branch, entry.work_label()).green()
                    );
                }
                Ok(None) => {
                    println!(
                        "  {} {} {}",
                        "✓".green().bold(),
                        repo.name.bold(),
                        format!("rama `{}` · {}", snap.branch, entry.work_label()).green()
                    );
                }
                Err(e) => {
                    print::error(format!("[{}] no pude guardar los cambios: {}", repo.name, e));
                    continue;
                }
            }
        } else {
            println!(
                "  {} {} {}",
                "✓".green().bold(),
                repo.name.bold(),
                format!("rama `{}` · {}", snap.branch, entry.work_label()).green()
            );
        }

        entries.push(entry);
    }

    if ctx.dry_run {
        print::dry_run(format!("se registraría el trabajo `{}`", slug));
        return Ok(());
    }
    if entries.is_empty() {
        print::warn("No se pudo guardar nada — no registro el trabajo.");
        return Ok(());
    }

    store.upsert(Park {
        slug: slug.clone(),
        note: note.clone(),
        created_at: Utc::now(),
        entries: entries.clone(),
    });
    store.save()?;

    // Optional: leave the repos on a neutral branch, ready for the next task.
    let switched_to = args.switch_to.clone().or_else(|| {
        if ctx.assume_yes {
            None
        } else {
            match select::confirm(
                &format!("¿Cambiar esos repos a `{}` para empezar otra cosa?", cfg.dev_branch),
                true,
            ) {
                Ok(true) => Some(cfg.dev_branch.clone()),
                _ => None,
            }
        }
    });
    if let Some(branch) = &switched_to {
        print::section(&format!("Cambiando a `{}`", branch));
        for e in &entries {
            let cap = git::checkout(&e.path, &branch);
            if cap.ok() {
                println!("  {} {}", "✓".green().bold(), e.repo.bold());
            } else {
                print::warn(format!("[{}] {}", e.repo, cap.err_line()));
            }
        }
    }

    print::section("Resumen");
    print::success(format!(
        "`{}` guardado en {} repo(s)",
        slug,
        entries.len()
    ));
    print::hint(format!("retómalo con `tg resume {}`", slug));

    let mut eq = format!(
        "tg park {} --name {}",
        select::scope_flags(&cfg, &repos),
        select::quote(&slug)
    );
    if !note.trim().is_empty() {
        eq.push_str(&format!(" --note {}", select::quote(note.trim())));
    }
    if let Some(b) = &switched_to {
        eq.push_str(&format!(" --to {}", b));
    }
    select::echo_equivalent(&eq);
    Ok(())
}

// ─────────────────────────────────────────────────────────────────────────────
// tg parked  /  tg park list
// ─────────────────────────────────────────────────────────────────────────────

pub fn list() -> Result<()> {
    let store = ParkStore::load()?;
    if store.is_empty() {
        print::section("Trabajos pausados");
        print::info("No tienes nada pausado.");
        print::hint("`tg park` guarda el feature en el que estés para retomarlo luego");
        return Ok(());
    }

    print::section(&format!("Trabajos pausados ({})", store.parks.len()));
    for p in &store.parks {
        println!();
        println!(
            "  {} {}   {}",
            "⏸".bright_yellow().bold(),
            p.slug.bright_white().bold(),
            format!("{} · {}", p.age(), p.created_local()).bright_black()
        );
        if !p.note.trim().is_empty() {
            println!("     {} {}", "nota:".bright_black(), p.note.italic());
        }
        for e in &p.entries {
            // Flag a stash that has gone missing (re-cloned repo), otherwise describe
            // what is waiting: commits pending merge and/or uncommitted changes.
            let detail = if e.has_wip()
                && !park::wip_reachable(&e.path, e.stash_sha.as_deref().unwrap_or(""))
            {
                " · ⚠ el stash guardado ya no existe en este repo".red()
            } else if e.has_work() {
                format!(" · {}", e.work_label()).yellow()
            } else {
                " · sin cambios pendientes".bright_black()
            };
            println!(
                "     {} {}  {}{}",
                "·".bright_black(),
                print::pad(&e.repo, 24),
                e.branch.bright_cyan(),
                detail
            );
        }
    }
    println!();
    print::hint("`tg resume <nombre>` para retomar · `tg park drop <nombre>` para olvidar");
    Ok(())
}

/// Compact banner used on startup and by `tg status`.
pub fn show_parked_banner() {
    let Ok(store) = ParkStore::load() else { return };
    if store.is_empty() {
        return;
    }
    let lines: Vec<String> = store.parks.iter().map(|p| p.summary()).collect();
    print::parked_banner(&lines);
}

pub fn has_parked() -> bool {
    ParkStore::load().map(|s| !s.is_empty()).unwrap_or(false)
}

// ─────────────────────────────────────────────────────────────────────────────
// tg resume
// ─────────────────────────────────────────────────────────────────────────────

pub fn resume(ctx: &AppContext, args: ResumeArgs) -> Result<()> {
    let mut store = ParkStore::load()?;
    if store.is_empty() {
        print::info("No tienes nada pausado.");
        return Ok(());
    }

    let park = match &args.name {
        Some(n) => store
            .find(n)
            .cloned()
            .ok_or_else(|| anyhow!("no encontré ningún trabajo pausado que coincida con `{}`", n))?,
        None => {
            let labels: Vec<String> = store.parks.iter().map(|p| p.summary()).collect();
            let pick = select::pick_one("¿Qué trabajo retomas?", labels.clone())?;
            let idx = labels
                .iter()
                .position(|l| *l == pick)
                .ok_or_else(|| anyhow!("selección inválida"))?;
            store.parks[idx].clone()
        }
    };

    print::section(&format!("Retomando `{}`", park.slug));
    if !park.note.trim().is_empty() {
        print::info(format!("nota: {}", park.note.italic()));
    }
    print::info(format!("guardado {}", park.age()));

    let mut restored = 0usize;
    let mut problems: Vec<String> = Vec::new();
    // Entries that still need restoring. A partial resume rewrites the park with only
    // these left, so re-running never tries to re-apply a stash that already landed
    // (which git rejects as "local changes would be overwritten").
    let mut pending: Vec<ParkEntry> = Vec::new();
    macro_rules! fail {
        ($entry:expr, $msg:expr) => {{
            problems.push($msg);
            pending.push($entry.clone());
            continue;
        }};
    }

    for e in &park.entries {
        if ctx.dry_run {
            print::dry_run(format!(
                "[{}] se haría checkout de `{}`{}",
                e.repo,
                e.branch,
                if e.has_wip() {
                    " y se restaurarían los cambios guardados"
                } else {
                    ""
                }
            ));
            continue;
        }

        if !e.path.exists() {
            fail!(e, format!("{}: la ruta ya no existe ({})", e.repo, e.path.display()));
        }

        let snap = git::snapshot(&crate::config::RepoEntry {
            name: e.repo.clone(),
            path: e.path.clone(),
            kind: Default::default(),
        });
        if let Some(err) = &snap.error {
            fail!(e, format!("{}: {}", e.repo, err));
        }
        // Refuse to trample work the developer started after parking.
        if snap.tracked_changes() > 0 && snap.branch != e.branch {
            fail!(
                e,
                format!(
                    "{}: tienes {} cambio(s) sin commitear en `{}` — guárdalos antes de retomar",
                    e.repo,
                    snap.tracked_changes(),
                    snap.branch
                )
            );
        }

        if snap.branch != e.branch {
            let cap = git::checkout(&e.path, &e.branch);
            if !cap.ok() {
                fail!(
                    e,
                    format!("{}: no pude cambiar a `{}` — {}", e.repo, e.branch, cap.err_line())
                );
            }
        }

        match &e.stash_sha {
            None => {
                let extra = if e.commits_ahead > 0 {
                    format!(" · {} commit(s) sin mergear te esperan", e.commits_ahead)
                } else {
                    String::new()
                };
                println!(
                    "  {} {} {}",
                    "✓".green().bold(),
                    e.repo.bold(),
                    format!("en `{}`{}", e.branch, extra).green()
                );
                restored += 1;
            }
            Some(sha) => {
                if !git::rev_exists(&e.path, sha) {
                    fail!(
                        e,
                        format!(
                            "{}: el stash guardado ({}) ya no existe en este repo",
                            e.repo,
                            &sha[..sha.len().min(8)]
                        )
                    );
                }
                match git::stash_apply(&e.path, sha) {
                    StashApply::Applied => {
                        git::stash_drop_by_sha(&e.path, sha);
                        if let Some(r) = &e.pinned_ref {
                            git::delete_ref(&e.path, r);
                        }
                        let extra = if e.commits_ahead > 0 {
                            format!(" · {} commit(s) sin mergear", e.commits_ahead)
                        } else {
                            String::new()
                        };
                        println!(
                            "  {} {} {}",
                            "✓".green().bold(),
                            e.repo.bold(),
                            format!(
                                "en `{}` · {} cambio(s) restaurados{}",
                                e.branch,
                                e.changed + e.untracked,
                                extra
                            )
                            .green()
                        );
                        restored += 1;
                    }
                    StashApply::Conflicts(files) => {
                        print::detail(format!("stash preservado: git stash apply {}", sha));
                        fail!(
                            e,
                            format!(
                                "{}: los cambios guardados chocan con el estado actual ({} archivo(s))",
                                e.repo,
                                files.len()
                            )
                        );
                    }
                    StashApply::Failed(err) => {
                        print::detail(format!("stash preservado: git stash apply {}", sha));
                        fail!(e, format!("{}: no pude restaurar el stash — {}", e.repo, err));
                    }
                }
            }
        }
    }

    if ctx.dry_run {
        print::dry_run(format!("se retomaría `{}`", park.slug));
        return Ok(());
    }

    print::section("Resumen");
    print::info(format!(
        "{}/{} repo(s) restaurados",
        restored,
        park.entries.len()
    ));
    for p in &problems {
        print::warn(p);
    }

    if args.keep {
        print::info("--keep: el trabajo sigue completo en la lista de pausados");
        return Ok(());
    }

    if pending.is_empty() {
        store.remove(&park.slug);
        store.save()?;
        print::success(format!(
            "`{}` retomado y eliminado de la lista de pausados",
            park.slug
        ));
    } else {
        // Keep only what is still missing, so `tg resume` can simply be run again.
        let mut shrunk = park.clone();
        shrunk.entries = pending;
        let left = shrunk.entries.len();
        store.upsert(shrunk);
        store.save()?;
        print::warn(format!(
            "`{}` sigue pausado con {} repo(s) pendiente(s) — arregla lo de arriba y repite `tg resume {}`",
            park.slug, left, park.slug
        ));
    }
    Ok(())
}

// ─────────────────────────────────────────────────────────────────────────────
// tg park drop
// ─────────────────────────────────────────────────────────────────────────────

fn drop_park(ctx: &AppContext, name: &str) -> Result<()> {
    let mut store = ParkStore::load()?;
    let park = store
        .find(name)
        .cloned()
        .ok_or_else(|| anyhow!("no encontré ningún trabajo pausado que coincida con `{}`", name))?;

    let wip = park.repos_with_wip();
    if wip > 0 {
        print::warn(format!(
            "`{}` tiene cambios sin commitear guardados en {} repo(s)",
            park.slug, wip
        ));
        print::hint("los stashes seguirán existiendo, pero dejarán de estar anclados");
    }
    if !ctx.confirm(&format!("¿Olvidar `{}`?", park.slug), false)? {
        print::info("Cancelado.");
        return Ok(());
    }
    if ctx.dry_run {
        print::dry_run(format!("se olvidaría `{}`", park.slug));
        return Ok(());
    }

    for e in &park.entries {
        if let Some(r) = &e.pinned_ref {
            git::delete_ref(&e.path, r);
        }
    }
    store.remove(&park.slug);
    store.save()?;
    print::success(format!("`{}` eliminado de la lista de pausados", park.slug));
    if wip > 0 {
        print::info("si necesitas esos cambios: `git stash list` en cada repo");
    }
    Ok(())
}
