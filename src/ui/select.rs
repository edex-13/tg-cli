use crate::cli::ScopeArgs;
use crate::config::{Config, RepoEntry};
use crate::modules::state::{self, State};
use crate::modules::{git, gitlab, parallel};
use anyhow::{anyhow, Result};
use colored::{ColoredString, Colorize};
use inquire::{Confirm, MultiSelect, Select, Text};
use std::fmt;
use unicode_width::UnicodeWidthStr;

struct RepositoryOption<'config, 'details> {
    repo: &'config RepoEntry,
    snapshot: &'details git::Snapshot,
    url: &'details str,
    label: String,
}

struct RepositoryDetails {
    snapshot: git::Snapshot,
    url: String,
}

impl RepositoryDetails {
    fn changes_label(&self) -> &'static str {
        if !self.snapshot.ok() {
            "! error"
        } else if self.snapshot.conflicted > 0 {
            "✕ conflictos"
        } else if self.snapshot.dirty() {
            "● cambios"
        } else {
            "✓ limpio"
        }
    }

    fn changes_cell(&self, width: usize) -> ColoredString {
        let label = super::print::fit_cell(self.changes_label(), width);
        if !self.snapshot.ok() || self.snapshot.conflicted > 0 {
            label.bright_red().bold()
        } else if self.snapshot.dirty() {
            label.bright_yellow().bold()
        } else {
            label.green()
        }
    }
}

fn inspect_repositories(cfg: &Config) -> Vec<RepositoryDetails> {
    super::progress::during("Leyendo ramas, cambios y URL", || {
        parallel::map(&cfg.repos, parallel::io_workers(), |repo| {
            RepositoryDetails {
                snapshot: git::snapshot(repo),
                url: git::remote_url(&repo.path, &cfg.remote)
                    .and_then(|remote| gitlab::web_url_from_remote(&remote))
                    .unwrap_or_else(|| "sin URL".into()),
            }
        })
    })
}

impl fmt::Display for RepositoryOption<'_, '_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.label)
    }
}

fn repository_options<'config, 'details>(
    cfg: &'config Config,
    repositories: &'details [RepositoryDetails],
    terminal_width: usize,
) -> (String, Vec<RepositoryOption<'config, 'details>>) {
    // Six cells for inquire, nine for separators, three for prompt input and margin.
    let content_width = terminal_width.saturating_sub(18);
    let changes_width = repositories
        .iter()
        .map(|repository| repository.changes_label().width())
        .max()
        .unwrap_or(0)
        .max("CAMBIOS".len())
        .min(content_width / 3);
    let remaining_width = content_width - changes_width;
    let branch_width = repositories
        .iter()
        .map(|repository| repository.snapshot.branch.width())
        .max()
        .unwrap_or(0)
        .max("RAMA".len())
        .min(remaining_width / 3);
    let remaining_width = remaining_width - branch_width;
    let repository_width = cfg
        .repos
        .iter()
        .map(|repo| repo.name.width())
        .max()
        .unwrap_or(0)
        .max("REPOSITORIO".len())
        .min(remaining_width / 2);
    let url_width = remaining_width - repository_width;
    let format_row = |branch: &str, repository: &str, changes: &str, url: &str| {
        format!(
            "{} │ {} │ {} │ {}",
            super::print::fit_cell(branch, branch_width),
            super::print::fit_cell(repository, repository_width),
            changes,
            super::print::fit_cell(url, url_width),
        )
    };
    let header = format!(
        "    {}",
        format_row(
            "RAMA",
            "REPOSITORIO",
            &super::print::fit_cell("CAMBIOS", changes_width),
            "URL"
        )
    );
    let mut options: Vec<RepositoryOption> = cfg
        .repos
        .iter()
        .zip(repositories)
        .map(|(repo, repository)| RepositoryOption {
            repo,
            snapshot: &repository.snapshot,
            url: &repository.url,
            label: format_row(
                if repository.snapshot.ok() {
                    &repository.snapshot.branch
                } else {
                    "?"
                },
                &repo.name,
                &repository.changes_cell(changes_width).to_string(),
                &repository.url,
            ),
        })
        .collect();
    options.sort_by(|left, right| {
        left.snapshot
            .compare_by_branch(right.snapshot, &cfg.dev_branch)
    });
    (header, options)
}

fn repository_score(input: &str, option: &RepositoryOption<'_, '_>) -> Option<i64> {
    let searchable = format!(
        "{} {} {}",
        option.snapshot.branch, option.repo.name, option.url
    );
    // Retain branch grouping while filtering, including text hidden by truncation.
    MultiSelect::<RepositoryOption>::DEFAULT_SCORER(input, option, &searchable, 0).map(|_| 0)
}

/// Real inquire 0.7 MultiSelect keybindings. There is no `a` for select-all — it is
/// `→` (and `←` clears), and both act on whatever the current filter shows, so
/// typing `svc-serv` then `→` selects just that subset.
pub const MULTISELECT_HELP: &str =
    "↑↓ mover · espacio marcar · → todos · ← ninguno · escribir filtra · enter confirmar · esc volver";

/// Show the full list when it is reasonably sized, so nothing needs scrolling.
pub fn page_size_for(items: usize) -> usize {
    let terminal_height = crossterm::terminal::size()
        .map(|(_, height)| usize::from(height))
        .unwrap_or(33);
    items
        .max(1)
        .min(25)
        .min(terminal_height.saturating_sub(8).max(1))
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

pub fn is_cancelled(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<inquire::InquireError>(),
        Some(
            inquire::InquireError::OperationCanceled | inquire::InquireError::OperationInterrupted
        )
    )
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

/// Multi-select over the configured repos, starting with `seed` already ticked.
/// Seeding with the previous selection turns "same six repos as before, minus one"
/// into a single keystroke instead of six.
pub fn pick_repos_seeded(cfg: &Config, prompt: &str, seed: &[String]) -> Result<Vec<String>> {
    if cfg.repos.is_empty() {
        return Err(anyhow!(
            "No hay repositorios registrados. Ejecuta `tg config` primero."
        ));
    }
    ensure_interactive("repos")?;

    let repositories = inspect_repositories(cfg);
    let terminal_width = crossterm::terminal::size()
        .map(|(width, _)| usize::from(width))
        .unwrap_or(100);
    let (header, options) = repository_options(cfg, &repositories, terminal_width);
    let page_size = page_size_for(options.len());
    let default_idx: Vec<usize> = options
        .iter()
        .enumerate()
        .filter(|(_, option)| {
            seed.iter()
                .any(|name| name.eq_ignore_ascii_case(&option.repo.name))
        })
        .map(|(i, _)| i)
        .collect();

    super::print::section(prompt);
    let chosen = MultiSelect::new(&header, options)
        .with_render_config(super::theme::repository_prompt())
        .with_default(&default_idx)
        // Show the whole list instead of inquire's default 7-item window — scrolling
        // through 15 microservices to tick boxes is the slow part.
        .with_page_size(page_size)
        .with_scorer(&|input, option, _, _| repository_score(input, option))
        .with_formatter(&|selected| {
            selected
                .iter()
                .map(|option| option.value.repo.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        })
        .with_help_message(MULTISELECT_HELP)
        .prompt()?;

    let names = chosen
        .into_iter()
        .map(|option| option.repo.name.clone())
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
    let chosen = MultiSelect::new(prompt, labels.to_vec())
        .with_default(preselected)
        .with_page_size(page_size_for(labels.len()))
        .with_help_message(MULTISELECT_HELP)
        .raw_prompt()?;
    Ok(chosen.into_iter().map(|option| option.index).collect())
}

/// One-of selection over a slice of strings.
pub fn pick_one(prompt: &str, options: Vec<String>) -> Result<String> {
    pick_one_at(prompt, options, 0)
}

pub fn pick_one_at(prompt: &str, options: Vec<String>, starting_cursor: usize) -> Result<String> {
    Ok(pick_option_at(prompt, options, starting_cursor)?.value)
}

pub fn pick_index_at(prompt: &str, options: Vec<String>, starting_cursor: usize) -> Result<usize> {
    Ok(pick_option_at(prompt, options, starting_cursor)?.index)
}

fn pick_option_at(
    prompt: &str,
    options: Vec<String>,
    starting_cursor: usize,
) -> Result<inquire::list_option::ListOption<String>> {
    anyhow::ensure!(
        !options.is_empty(),
        "No hay opciones disponibles para {prompt}."
    );
    ensure_interactive("una opción")?;
    let n = options.len();
    let choice = Select::new(prompt, options)
        .with_starting_cursor(starting_cursor.min(n - 1))
        .with_page_size(page_size_for(n))
        .with_help_message("↑↓ mover · escribir para filtrar · enter elegir · esc volver")
        .raw_prompt()?;
    Ok(choice)
}

pub fn ask_text(prompt: &str, default: Option<&str>) -> Result<String> {
    // A default is a safe fallback when there is nobody to ask.
    if !std::io::IsTerminal::is_terminal(&std::io::stdin()) {
        if let Some(d) = default {
            return Ok(d.to_string());
        }
    }
    ensure_interactive("un valor")?;
    let mut t = Text::new(prompt).with_help_message("enter guardar · esc volver");
    if let Some(d) = default {
        t = t.with_default(d);
    }
    Ok(t.prompt()?)
}

pub fn confirm(prompt: &str, default: bool) -> Result<bool> {
    ensure_interactive("una confirmación (usa `--yes`)")?;
    Ok(Confirm::new(prompt)
        .with_default(default)
        .with_parser(&parse_confirmation)
        .with_formatter(&|answer| if answer { "sí".into() } else { "no".into() })
        .with_default_value_formatter(&|answer| if answer { "S/n".into() } else { "s/N".into() })
        .with_error_message("Escribe s para sí o n para no.")
        .with_help_message("s = sí · n = no · enter usa el valor indicado · esc cancelar")
        .prompt()?)
}

fn parse_confirmation(input: &str) -> std::result::Result<bool, ()> {
    match input.trim().to_lowercase().as_str() {
        "s" | "si" | "sí" | "y" | "yes" => Ok(true),
        "n" | "no" => Ok(false),
        _ => Err(()),
    }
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
    use crate::config::{Config, RepoKind};
    use std::path::PathBuf;

    #[test]
    fn confirmations_accept_spanish_and_reject_ambiguous_input() {
        for input in ["s", " SÍ ", "si", "yes", "Y"] {
            assert_eq!(parse_confirmation(input), Ok(true));
        }
        for input in ["n", " No "] {
            assert_eq!(parse_confirmation(input), Ok(false));
        }
        for input in ["", "maybe", "no sé", "sí no"] {
            assert!(parse_confirmation(input).is_err());
        }
    }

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
    fn repository_menu_keeps_identity_after_branch_sorting() {
        let config = cfg_with(&["main-service", "long-service-name", "auth", "dev-service"]);
        let repositories: Vec<RepositoryDetails> = config
            .repos
            .iter()
            .zip(["main", "feature/login", "feature/login", "dev"])
            .map(|(repo, branch)| RepositoryDetails {
                snapshot: git::Snapshot {
                    repo: repo.name.clone(),
                    branch: branch.into(),
                    ..Default::default()
                },
                url: format!("https://gitlab.example.com/tg/{}", repo.name),
            })
            .collect();
        let (header, options) = repository_options(&config, &repositories, 120);
        assert!(header.contains("RAMA"));
        assert!(header.contains("REPOSITORIO"));
        assert!(header.contains("CAMBIOS"));
        assert_eq!(header.rsplit('│').next().unwrap().trim(), "URL");
        assert_eq!(
            options
                .iter()
                .map(|option| option.repo.name.as_str())
                .collect::<Vec<_>>(),
            ["auth", "long-service-name", "dev-service", "main-service"]
        );
        for option in &options {
            assert_eq!(option.repo.name, option.snapshot.repo);
        }
        let selected_index = options
            .iter()
            .position(|option| option.repo.name == "main-service")
            .unwrap();
        assert_eq!(selected_index, 3);
        assert_eq!(options[selected_index].repo.name, config.repos[0].name);
    }

    #[test]
    fn repository_menu_fits_narrow_terminals_and_filters_full_names() {
        let config = cfg_with(&["servicio-con-un-nombre-muy-largo-cobros", "auth", "服務"]);
        let repositories: Vec<RepositoryDetails> = config
            .repos
            .iter()
            .zip([
                "feature/rama-con-un-nombre-muy-largo-cobros",
                "dev",
                "feature/中文",
            ])
            .map(|(repo, branch)| RepositoryDetails {
                snapshot: git::Snapshot {
                    repo: repo.name.clone(),
                    branch: branch.into(),
                    ..Default::default()
                },
                url: format!("https://gitlab.example.com/tg/{}", repo.name),
            })
            .collect();
        for terminal_width in [16, 20, 40, 80, 120] {
            let (header, options) = repository_options(&config, &repositories, terminal_width);
            let separator_column = header.split('│').next().unwrap().width() + 2;
            for option in &options {
                let visible_label = crate::modules::ansi::strip(&option.label);
                assert!(visible_label.width() + 6 <= terminal_width);
                assert_eq!(
                    visible_label.split('│').next().unwrap().width() + 6,
                    separator_column
                );
            }
            let long_option = options
                .iter()
                .find(|option| option.repo.name == config.repos[0].name)
                .unwrap();
            assert_eq!(repository_score("nombre-muy-largo", long_option), Some(0));
            assert_eq!(
                repository_score(&repositories[0].snapshot.branch, long_option),
                Some(0)
            );
            assert_eq!(repository_score(long_option.url, long_option), Some(0));
            assert_eq!(repository_score("no-existe", long_option), None);
        }
    }

    #[test]
    fn repository_menu_distinguishes_changes_conflicts_and_inspection_errors() {
        let config = cfg_with(&[
            "clean",
            "staged",
            "unstaged",
            "untracked",
            "conflicted",
            "missing",
        ]);
        let repositories: Vec<RepositoryDetails> = (0..config.repos.len())
            .map(|index| RepositoryDetails {
                snapshot: git::Snapshot {
                    repo: config.repos[index].name.clone(),
                    branch: "dev".into(),
                    staged: usize::from(index == 1),
                    unstaged: usize::from(index == 2),
                    untracked: usize::from(index == 3),
                    conflicted: usize::from(index == 4),
                    error: (index == 5).then(|| "missing repository".into()),
                    ..Default::default()
                },
                url: "sin URL".into(),
            })
            .collect();
        let (_, options) = repository_options(&config, &repositories, 120);
        for option in options {
            let (expected_status, expected_color) = match option.repo.name.as_str() {
                "clean" => ("✓ limpio", colored::Color::Green),
                "conflicted" => ("✕ conflictos", colored::Color::BrightRed),
                "missing" => ("! error", colored::Color::BrightRed),
                _ => ("● cambios", colored::Color::BrightYellow),
            };
            let visible_label = crate::modules::ansi::strip(&option.label);
            let columns: Vec<&str> = visible_label.split('│').map(str::trim).collect();
            assert_eq!(columns[2], expected_status);
            assert_eq!(columns[3], "sin URL");
            let repository = repositories
                .iter()
                .find(|repository| repository.snapshot.repo == option.repo.name)
                .unwrap();
            assert_eq!(repository.changes_cell(16).fgcolor, Some(expected_color));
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
            return Err(anyhow!(
                "No hay repositorios registrados. Ejecuta `tg config`."
            ));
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
    const LABELS: &[&str] = &["git", "g", "status", "st", "sync", "sy", "pr", "mr", "flow"];
    std::env::args()
        .skip(1)
        .find_map(|a| LABELS.iter().find(|l| ***l == *a).copied())
        .unwrap_or("tg")
}
