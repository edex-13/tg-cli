use crate::cli::ScopeArgs;
use crate::config::{Config, RepoEntry};
use crate::modules::state::{self, State};
use anyhow::{anyhow, Result};
use inquire::{Confirm, MultiSelect, Select, Text};

/// Real inquire 0.7 MultiSelect keybindings. There is no `a` for select-all — it is
/// `→` (and `←` clears), and both act on whatever the current filter shows, so
/// typing `svc-serv` then `→` selects just that subset.
pub const MULTISELECT_HELP: &str =
    "espacio marca · → todos · ← ninguno · escribe para filtrar · enter confirma";

/// Show the full list when it is reasonably sized, so nothing needs scrolling.
pub fn page_size_for(items: usize) -> usize {
    items.clamp(7, 25)
}

/// Set the first time this run actually asks the user something. Commands use it to
/// decide whether printing the headless equivalent would teach anything.
static PROMPTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn mark_prompted() {
    PROMPTED.store(true, std::sync::atomic::Ordering::Relaxed);
}

pub fn was_prompted() -> bool {
    PROMPTED.load(std::sync::atomic::Ordering::Relaxed)
}

/// Flags that reproduce this repo selection without any menu.
pub fn scope_flags(cfg: &Config, repos: &[&RepoEntry]) -> String {
    if repos.len() == cfg.repos.len() && !cfg.repos.is_empty() {
        "--all".to_string()
    } else {
        format!(
            "--repos {}",
            repos
                .iter()
                .map(|r| r.name.as_str())
                .collect::<Vec<_>>()
                .join(",")
        )
    }
}

/// Print the headless equivalent, but only when menus were actually involved.
pub fn echo_equivalent<S: AsRef<str>>(cmd: S) {
    if was_prompted() {
        crate::ui::print::equivalent(cmd);
    }
}

/// Quote an argument for display if it contains spaces.
pub fn quote(s: &str) -> String {
    if s.contains(' ') {
        format!("\"{}\"", s)
    } else {
        s.to_string()
    }
}

/// inquire reads keys straight from the console, so in a pipe or a CI job a prompt
/// would block forever instead of failing. Fail fast with the flags to use instead.
fn ensure_interactive(what: &str) -> Result<()> {
    use std::io::IsTerminal;
    if std::io::stdin().is_terminal() {
        mark_prompted();
        return Ok(());
    }
    Err(anyhow!(
        "hace falta elegir {} pero no hay terminal interactiva.\n  \
         Usa flags: `--all`, `--repos <a,b>` (o `--yes` para las confirmaciones).",
        what
    ))
}

/// Show a multi-select prompt over configured repos and return the chosen names.
/// If `preselect_all` is true, every repo starts checked.
pub fn pick_repos(cfg: &Config, prompt: &str, preselect_all: bool) -> Result<Vec<String>> {
    let seed: Vec<String> = if preselect_all {
        cfg.repos.iter().map(|r| r.name.clone()).collect()
    } else {
        Vec::new()
    };
    pick_repos_seeded(cfg, prompt, &seed)
}

/// Multi-select over the configured repos, starting with `seed` already ticked.
/// Seeding with the previous selection turns "same six repos as before, minus one"
/// into a single keystroke instead of six.
pub fn pick_repos_seeded(cfg: &Config, prompt: &str, seed: &[String]) -> Result<Vec<String>> {
    if cfg.repos.is_empty() {
        return Err(anyhow!(
            "No repositories registered yet. Run `tg config` first."
        ));
    }
    ensure_interactive("repos")?;

    let labels: Vec<String> = cfg
        .repos
        .iter()
        .map(|r| format!("{:<22}  [{}]  {}", r.name, r.kind.label(), r.path.display()))
        .collect();

    let default_idx: Vec<usize> = cfg
        .repos
        .iter()
        .enumerate()
        .filter(|(_, r)| seed.iter().any(|s| s.eq_ignore_ascii_case(&r.name)))
        .map(|(i, _)| i)
        .collect();

    let chosen = MultiSelect::new(prompt, labels.clone())
        .with_default(&default_idx)
        // Show the whole list instead of inquire's default 7-item window — scrolling
        // through 15 microservices to tick boxes is the slow part.
        .with_page_size(page_size_for(labels.len()))
        .with_help_message(MULTISELECT_HELP)
        .prompt()?;

    let names = chosen
        .into_iter()
        .filter_map(|label| labels.iter().position(|l| l == &label))
        .map(|i| cfg.repos[i].name.clone())
        .collect();
    Ok(names)
}

/// Multi-select over arbitrary labels, returning the chosen **indices** so callers can
/// map back to their own data. `preselected` starts those entries ticked.
pub fn pick_many(prompt: &str, labels: &[String], preselected: &[usize]) -> Result<Vec<usize>> {
    if labels.is_empty() {
        return Ok(Vec::new());
    }
    ensure_interactive("opciones")?;
    let owned: Vec<String> = labels.to_vec();
    let chosen = MultiSelect::new(prompt, owned.clone())
        .with_default(preselected)
        .with_page_size(page_size_for(owned.len()))
        .with_help_message(MULTISELECT_HELP)
        .prompt()?;
    Ok(chosen
        .into_iter()
        .filter_map(|c| owned.iter().position(|l| *l == c))
        .collect())
}

/// One-of selection over a slice of strings.
pub fn pick_one(prompt: &str, options: Vec<String>) -> Result<String> {
    ensure_interactive("una opción")?;
    let n = options.len();
    let choice = Select::new(prompt, options)
        .with_page_size(page_size_for(n))
        .prompt()?;
    Ok(choice)
}

pub fn pick_one_opt(prompt: &str, options: Vec<String>) -> Result<Option<String>> {
    if options.is_empty() {
        return Ok(None);
    }
    let n = options.len();
    Ok(Some(
        Select::new(prompt, options)
            .with_page_size(page_size_for(n))
            .prompt()?,
    ))
}

pub fn ask_text(prompt: &str, default: Option<&str>) -> Result<String> {
    // A default is a safe fallback when there is nobody to ask.
    if !std::io::IsTerminal::is_terminal(&std::io::stdin()) {
        if let Some(d) = default {
            return Ok(d.to_string());
        }
    }
    ensure_interactive("un valor")?;
    let mut t = Text::new(prompt);
    if let Some(d) = default {
        t = t.with_default(d);
    }
    Ok(t.prompt()?)
}

pub fn confirm(prompt: &str, default: bool) -> Result<bool> {
    ensure_interactive("una confirmación (usa `--yes`)")?;
    Ok(Confirm::new(prompt).with_default(default).prompt()?)
}

/// Interactive scope step: "todos" is the premise of this tool, so it must be one
/// keystroke and never depend on remembering a checkbox shortcut. The previous
/// selection is offered first, because commands come in sequences over the same repos.
pub fn pick_scope<'a>(cfg: &'a Config, prompt: &str) -> Result<Vec<&'a RepoEntry>> {
    if cfg.repos.is_empty() {
        return Err(anyhow!(
            "No hay repositorios registrados. Ejecuta `tg config` primero."
        ));
    }

    let state = State::load();
    let previous: Vec<&RepoEntry> = if state.has_selection() {
        cfg.select_repos(&state.last_repos)
    } else {
        Vec::new()
    };
    // Offering "the last ones" is pointless when it is simply everything.
    let offer_last = !previous.is_empty() && previous.len() < cfg.repos.len();

    let last_label = format!(
        "Los del último comando — {}{}",
        state.describe(),
        state
            .last_command
            .as_deref()
            .map(|c| format!(" · {}", c))
            .unwrap_or_default()
    );
    let all_label = format!("Todos ({} repos)", cfg.repos.len());
    let some_label = "Elegir algunos…".to_string();

    let mut options = Vec::new();
    if offer_last {
        options.push(last_label.clone());
    }
    options.push(all_label.clone());
    options.push(some_label);

    let pick = pick_one(prompt, options)?;
    if offer_last && pick == last_label {
        return Ok(previous);
    }
    if pick == all_label {
        return Ok(cfg.repos.iter().collect());
    }
    // Start the checkbox list from last time's picks — usually a near-miss, not a blank slate.
    let names = pick_repos_seeded(cfg, "Marca los repos", &state.last_repos)?;
    Ok(cfg.select_repos(&names))
}

/// Resolve `--last` into repo entries, with an actionable error when there is nothing
/// remembered or the remembered repos no longer exist.
fn resolve_last<'a>(cfg: &'a Config) -> Result<Vec<&'a RepoEntry>> {
    let state = State::load();
    if !state.has_selection() {
        return Err(anyhow!(
            "no hay selección previa que reutilizar — usa `--all` o `--repos <a,b>` esta vez"
        ));
    }
    let repos = cfg.select_repos(&state.last_repos);
    if repos.is_empty() {
        return Err(anyhow!(
            "los repos recordados ({}) ya no están registrados — usa `--all` o `--repos <a,b>`",
            state.last_repos.join(", ")
        ));
    }
    Ok(repos)
}

/// Like `resolve_repos_smart` but without the current-directory shortcut — for
/// commands whose natural unit is the whole feature, not the repo you happen to be in.
pub fn resolve_repos<'a>(
    cfg: &'a Config,
    scope_args: &ScopeArgs,
    interactive_prompt: &str,
) -> Result<Vec<&'a RepoEntry>> {
    let (repos, _) = resolve_repos_smart_inner(
        cfg,
        &scope_args.repos,
        scope_args.all,
        scope_args.last,
        interactive_prompt,
        false,
    )?;
    Ok(repos)
}

/// How the repo set for this run was decided — the caller reports it so the developer
/// always knows what they are about to touch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    /// From `--repos`
    Explicit,
    /// From `--all`
    All,
    /// From `--last`
    Last,
    /// Inferred: the shell is inside one of the configured repos.
    Cwd,
    /// Chosen from the interactive menu.
    Picked,
}

/// Repo resolution with a git-like default: when you are standing inside one of the
/// configured repos and gave no flags, that repo is what you meant.
///
/// Precedence: `--repos` → `--all` → `--last` → current directory → interactive menu.
/// The resolved set is remembered so the next command can reuse it.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{RepoKind, Config};
    use std::path::PathBuf;

    fn cfg_with(names: &[&str]) -> Config {
        Config {
            repos: names
                .iter()
                .map(|n| RepoEntry {
                    name: (*n).to_string(),
                    path: PathBuf::from(format!("C:/x/{}", n)),
                    kind: RepoKind::Backend,
                })
                .collect(),
            ..Default::default()
        }
    }

    #[test]
    fn full_selection_renders_as_all() {
        let cfg = cfg_with(&["a", "b"]);
        let all: Vec<&RepoEntry> = cfg.repos.iter().collect();
        assert_eq!(scope_flags(&cfg, &all), "--all");
    }

    #[test]
    fn partial_selection_renders_as_repos_list() {
        let cfg = cfg_with(&["svc-pos", "svc-tenant", "bom"]);
        let some: Vec<&RepoEntry> = cfg.repos.iter().take(2).collect();
        assert_eq!(scope_flags(&cfg, &some), "--repos svc-pos,svc-tenant");
    }

    #[test]
    fn empty_config_does_not_claim_all() {
        let cfg = cfg_with(&[]);
        assert_eq!(scope_flags(&cfg, &[]), "--repos ");
    }

    #[test]
    fn quotes_only_when_needed() {
        assert_eq!(quote("login"), "login");
        assert_eq!(quote("Refactor del login"), "\"Refactor del login\"");
    }
}

pub fn resolve_repos_smart<'a>(
    cfg: &'a Config,
    scope_args: &ScopeArgs,
    interactive_prompt: &str,
) -> Result<(Vec<&'a RepoEntry>, Scope)> {
    resolve_repos_smart_inner(
        cfg,
        &scope_args.repos,
        scope_args.all,
        scope_args.last,
        interactive_prompt,
        true,
    )
}

fn resolve_repos_smart_inner<'a>(
    cfg: &'a Config,
    repos_flag: &Option<Vec<String>>,
    all_flag: bool,
    last_flag: bool,
    interactive_prompt: &str,
    use_cwd: bool,
) -> Result<(Vec<&'a RepoEntry>, Scope)> {
    let (repos, scope) = if let Some(list) = repos_flag {
        (cfg.resolve_all(list)?, Scope::Explicit)
    } else if all_flag {
        if cfg.repos.is_empty() {
            return Err(anyhow!("No hay repositorios registrados. Ejecuta `tg config`."));
        }
        (cfg.repos.iter().collect(), Scope::All)
    } else if last_flag {
        (resolve_last(cfg)?, Scope::Last)
    } else if use_cwd && cfg.repo_in_cwd().is_some() {
        (vec![cfg.repo_in_cwd().unwrap()], Scope::Cwd)
    } else {
        (pick_scope(cfg, interactive_prompt)?, Scope::Picked)
    };

    // Remember it for `--last` and for the next scope menu. A single repo inferred
    // from the working directory is not a deliberate selection, so it is not stored.
    if scope != Scope::Cwd {
        let names: Vec<String> = repos.iter().map(|r| r.name.clone()).collect();
        state::remember(&names, current_command_label());
    }
    Ok((repos, scope))
}

/// Best-effort label of the running subcommand, for the "last selection" menu entry.
/// Scans all argv because global flags may precede the subcommand.
fn current_command_label() -> &'static str {
    const LABELS: &[&str] = &[
        "git", "status", "st", "sync", "pr", "mr", "park", "pause", "flow", "env",
    ];
    std::env::args()
        .skip(1)
        .find_map(|a| LABELS.iter().find(|l| ***l == *a).copied())
        .unwrap_or("tg")
}
