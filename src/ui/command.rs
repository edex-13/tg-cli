use crate::cli::Cli;
use crate::config::split_command;
use anyhow::{bail, Result};
use clap::{Command, CommandFactory, Parser};
use std::collections::BTreeSet;
use std::sync::OnceLock;

/// The full clap command tree is static, but `complete()` runs on every keystroke
/// while typing in the dashboard. Building it from `Cli::command()` each time is
/// wasteful; cache it once and cheaply clone it for every lookup.
fn root_command() -> Command {
    static CACHE: OnceLock<Command> = OnceLock::new();
    CACHE.get_or_init(Cli::command).clone()
}

/// Commands that can run inside the control centre. `up` is excluded because it
/// would create a second supervisor and a second dashboard inside the first one.
const DASHBOARD_COMMANDS: &[&str] = &["config", "git", "status", "sync", "pr", "flow"];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Completion {
    /// Text that replaces the current token.
    pub value: String,
    /// Short text shown in the suggestion row.
    pub label: String,
    /// Why this completion is useful.
    pub description: String,
}

/// Parse the command line shown in the dashboard into arguments for `tg`.
/// Both `status --all` and `tg status --all` are accepted.
pub fn parse(input: &str) -> Result<Vec<String>> {
    if input.chars().any(|character| character.is_control()) {
        bail!("el comando contiene caracteres de control");
    }

    let mut arguments = split_command(input);
    if arguments
        .first()
        .is_some_and(|program| matches!(program.to_ascii_lowercase().as_str(), "tg" | "tg.exe"))
    {
        arguments.remove(0);
    }

    let Some(command_index) = arguments
        .iter()
        .position(|argument| !argument.starts_with('-'))
    else {
        if arguments
            .iter()
            .any(|argument| matches!(argument.as_str(), "--help" | "-h" | "--version"))
        {
            return Ok(arguments);
        }
        bail!("escribe un comando de tg, por ejemplo: status --all");
    };

    let command = &arguments[command_index];
    let canonical = canonical_command(command);
    if canonical == "up" {
        let up_arguments = &arguments[command_index + 1..];
        if up_arguments
            .first()
            .is_some_and(|service| service.eq_ignore_ascii_case("tenant"))
            || (up_arguments.len() == 1 && up_arguments[0].eq_ignore_ascii_case("bom"))
        {
            return Ok(arguments);
        }
        bail!("`up` no está disponible aquí; dentro del panel solo está disponible `tg up tenant` o `tg up bom`");
    }
    if !DASHBOARD_COMMANDS.contains(&canonical.as_str()) {
        bail!(
            "`{}` no está disponible aquí. Usa: {}",
            command,
            DASHBOARD_COMMANDS.join(", ")
        );
    }

    arguments[command_index] = canonical;
    Ok(arguments)
}

/// Return context-aware completions for the command currently being typed.
/// The command tree and option names come directly from clap; adding a flag to
/// `cli.rs` therefore automatically exposes it here.
pub fn complete(input: &str) -> Vec<Completion> {
    let trailing_space = input.chars().last().is_some_and(char::is_whitespace);
    let mut tokens = split_command(input);
    if tokens
        .first()
        .is_some_and(|token| matches!(token.to_ascii_lowercase().as_str(), "tg" | "tg.exe"))
    {
        tokens.remove(0);
    }

    let prefix = if trailing_space {
        String::new()
    } else {
        tokens.pop().unwrap_or_default()
    };
    if tokens.len() == 1 && canonical_command(&tokens[0]) == "up" {
        let mut comps = Vec::new();
        if "tenant".starts_with(&prefix.to_ascii_lowercase()) {
            comps.push(Completion {
                value: "tenant".into(),
                label: "tenant".into(),
                description:
                    "recrear y migrar la base · usa --yes y añade --seed para cargar el backup"
                        .into(),
            });
        }
        if "bom".starts_with(&prefix.to_ascii_lowercase()) {
            comps.push(Completion {
                value: "bom".into(),
                label: "bom".into(),
                description: "compilar e instalar el BOM en ~/.m2".into(),
            });
        }
        return comps;
    }
    let path = command_path(&tokens);
    let command = command_for_path(&path);

    let mut completions = if prefix.starts_with('-') {
        option_completions(&command, &prefix)
    } else if path.is_empty() {
        DASHBOARD_COMMANDS
            .iter()
            .filter(|name| name.starts_with(&prefix.to_ascii_lowercase()))
            .map(|name| Completion {
                value: (*name).to_string(),
                label: (*name).to_string(),
                description: command_description(&command_for_path(&[(*name).to_string()])),
            })
            .collect()
    } else {
        let mut values = subcommand_completions(&command, &prefix);
        values.extend(positional_completions(&path, &prefix));
        values
    };

    completions.sort_by_key(|completion| completion.label.to_ascii_lowercase());
    completions.dedup_by(|left, right| left.value == right.value);
    // Keep every git operation discoverable as the allowlist grows.
    let limit = if path.len() == 1 && path[0] == "git" {
        crate::modules::git::ALLOWED_OPS.len().max(10)
    } else {
        10
    };
    completions.truncate(limit);
    completions
}

/// Render the authoritative clap help for the command represented by the input.
pub fn help(input: &str) -> String {
    let tokens = command_tokens(input);
    let path = command_path(&tokens);
    let mut command = command_for_path(&path);
    command.render_long_help().to_string()
}

/// Validate syntax before starting a child process so typos appear immediately in
/// the command pane instead of looking like a failed runtime operation.
pub fn validate(arguments: &[String]) -> Result<()> {
    let argv = std::iter::once("tg".to_string()).chain(arguments.iter().cloned());
    Cli::try_parse_from(argv).map(|_| ()).map_err(Into::into)
}

fn command_tokens(input: &str) -> Vec<String> {
    let mut tokens = split_command(input);
    if tokens
        .first()
        .is_some_and(|token| matches!(token.to_ascii_lowercase().as_str(), "tg" | "tg.exe"))
    {
        tokens.remove(0);
    }
    tokens
}

fn command_path(tokens: &[String]) -> Vec<String> {
    let Some(command_index) = tokens.iter().position(|token| !token.starts_with('-')) else {
        return Vec::new();
    };
    let root = canonical_command(&tokens[command_index]);
    if !DASHBOARD_COMMANDS.contains(&root.as_str()) {
        return Vec::new();
    }

    let mut path = vec![root];
    let mut command = command_for_path(&path);
    for token in tokens.iter().skip(command_index + 1) {
        if token.starts_with('-') {
            continue;
        }
        let Some(subcommand) = command
            .get_subcommands()
            .find(|candidate| candidate.get_name() == token)
            .cloned()
        else {
            break;
        };
        path.push(subcommand.get_name().to_string());
        command = subcommand;
    }
    path
}

fn command_for_path(path: &[String]) -> clap::Command {
    let mut command = root_command();
    for segment in path {
        let Some(next) = command
            .get_subcommands()
            .find(|candidate| candidate.get_name() == segment)
            .cloned()
        else {
            break;
        };
        command = next;
    }
    command
}

fn canonical_command(command: &str) -> String {
    match command.to_ascii_lowercase().as_str() {
        "g" => "git",
        "st" => "status",
        "sy" => "sync",
        "mr" => "pr",
        "u" => "up",
        other => other,
    }
    .to_string()
}

fn command_description(command: &clap::Command) -> String {
    command
        .get_about()
        .map(ToString::to_string)
        .unwrap_or_default()
        .replace('\n', " ")
}

fn subcommand_completions(command: &clap::Command, prefix: &str) -> Vec<Completion> {
    command
        .get_subcommands()
        .filter(|subcommand| {
            subcommand
                .get_name()
                .starts_with(&prefix.to_ascii_lowercase())
        })
        .map(|subcommand| Completion {
            value: subcommand.get_name().to_string(),
            label: subcommand.get_name().to_string(),
            description: command_description(subcommand),
        })
        .collect()
}

fn positional_completions(path: &[String], prefix: &str) -> Vec<Completion> {
    let values: &[&str] = if path.len() == 1 && path[0] == "git" {
        crate::modules::git::ALLOWED_OPS
    } else {
        &[]
    };
    values
        .iter()
        .filter(|value| value.starts_with(&prefix.to_ascii_lowercase()))
        .map(|value| Completion {
            value: (*value).to_string(),
            label: (*value).to_string(),
            description: "operación disponible".into(),
        })
        .collect()
}

fn option_completions(command: &clap::Command, prefix: &str) -> Vec<Completion> {
    let mut options = BTreeSet::new();
    let root = root_command();
    for source in [&root, command] {
        for argument in source.get_arguments() {
            if let Some(long) = argument.get_long() {
                options.insert((format!("--{}", long), argument_help(argument)));
            }
            if let Some(short) = argument.get_short() {
                options.insert((format!("-{}", short), argument_help(argument)));
            }
        }
    }
    options
        .into_iter()
        .filter(|(value, _)| value.starts_with(prefix))
        .map(|(value, description)| Completion {
            label: value.clone(),
            value,
            description,
        })
        .collect()
}

fn argument_help(argument: &clap::Arg) -> String {
    argument
        .get_help()
        .map(ToString::to_string)
        .unwrap_or_else(|| "opción del CLI".into())
        .replace('\n', " ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_config_sections_are_available_alongside_general_config() {
        assert!(Cli::try_parse_from(["tg", "config"]).is_ok());
        for section in [
            "repos", "git", "tenant", "memoria", "frontend", "tareas", "proyecto",
        ] {
            assert!(Cli::try_parse_from(["tg", "config", section]).is_ok());
            assert!(complete("config ").iter().any(|item| item.value == section));
        }
        assert!(Cli::try_parse_from(["tg", "config", "unknown"]).is_err());
    }

    #[test]
    fn backup_selects_a_tenant_database_and_conflicts_with_build() {
        assert!(Cli::try_parse_from(["tg", "up", "tenant", "--migrate-only"]).is_ok());
        assert!(Cli::try_parse_from(["tg", "up", "tenant", "--migrate-only", "--tenant"]).is_err());
        assert!(Cli::try_parse_from(["tg", "up", "tenant", "--backup", "datos.tar"]).is_ok());
        assert!(Cli::try_parse_from(["tg", "up", "--build", "--backup", "datos.tar"]).is_err());
        assert!(Cli::try_parse_from([
            "tg",
            "up",
            "tenant",
            "--backup-url",
            "https://ejemplo.com/datos.tar",
            "--backup-container",
            "mi-postgres",
            "--backup-database",
            "techgrow_local",
        ])
        .is_ok());
        assert!(Cli::try_parse_from([
            "tg",
            "up",
            "tenant",
            "--backup",
            "datos.tar",
            "--backup-url",
            "https://ejemplo.com/datos.tar",
        ])
        .is_err());
        assert!(Cli::try_parse_from([
            "tg",
            "up",
            "--tenant",
            "--backup",
            "datos.tar",
            "--backup-database",
            "postgres"
        ])
        .is_err());
        assert!(Cli::try_parse_from([
            "tg",
            "up",
            "tenant",
            "--no-seed",
            "--backup-database",
            "techgrow"
        ])
        .is_ok());
        assert!(parse("up --tenant --backup datos.tar").is_err());
    }

    #[test]
    fn feature_commands_parse_and_complete_without_mixing_repo_scopes() {
        assert!(Cli::try_parse_from(["tg", "pr", "--feature", "checkout"]).is_ok());
        assert!(Cli::try_parse_from(["tg", "pr", "--feature", "checkout", "--all"]).is_err());
        assert!(Cli::try_parse_from([
            "tg",
            "flow",
            "add",
            "--feature",
            "checkout",
            "--repos",
            "auth,bff"
        ])
        .is_ok());
        assert!(Cli::try_parse_from(["tg", "flow", "status", "--feature", "checkout"]).is_ok());
        assert!(Cli::try_parse_from(["tg", "flow", "finish", "--feature", "checkout"]).is_ok());
        assert!(complete("pr --f")
            .iter()
            .any(|completion| completion.value == "--feature"));
        assert!(complete("flow ")
            .iter()
            .any(|completion| completion.value == "add"));
    }

    #[test]
    fn removed_commands_are_absent_from_parser_help_and_completion() {
        for command in [
            "park", "parked", "resume", "pk", "pause", "paused", "re", "unpark", "env",
        ] {
            assert!(Cli::try_parse_from(["tg", command]).is_err());
            assert!(parse(command).is_err());
            assert!(!complete("")
                .iter()
                .any(|completion| completion.value == command));
        }
        assert!(Cli::try_parse_from(["tg", "status", "--all", "--last"]).is_err());
        assert!(Cli::try_parse_from(["tg", "up", "--core", "--all"]).is_err());
        assert!(Cli::try_parse_from(["tg", "up", "--max-heap", "0"]).is_err());
    }

    #[test]
    fn accepts_a_command_with_or_without_the_program_name() {
        assert_eq!(parse("status --all").unwrap(), ["status", "--all"]);
        assert_eq!(parse("tg status --all").unwrap(), ["status", "--all"]);
        assert_eq!(
            parse("tg.exe git --all status").unwrap(),
            ["git", "--all", "status"]
        );
    }

    #[test]
    fn accepts_config_and_help() {
        assert_eq!(parse("config").unwrap(), ["config"]);
        assert_eq!(parse("--help").unwrap(), ["--help"]);
    }

    #[test]
    fn allows_only_tenant_and_bom_as_embedded_up_commands() {
        assert_eq!(parse("up tenant").unwrap(), ["up", "tenant"]);
        assert_eq!(parse("up tenant --yes").unwrap(), ["up", "tenant", "--yes"]);
        assert_eq!(parse("up bom").unwrap(), ["up", "bom"]);
        assert!(parse("up --all").is_err());
        assert!(complete("up ").iter().any(|item| item.value == "tenant"));
        assert!(complete("up ").iter().any(|item| item.value == "bom"));
    }

    #[test]
    fn rejects_embedded_up_except_tenant_and_bom() {
        let error = parse("up").unwrap_err().to_string();
        assert!(error.contains("no está disponible"));
    }

    #[test]
    fn completes_commands_and_options_from_cli_metadata() {
        assert!(complete("st").iter().any(|item| item.value == "status"));
        assert!(complete("git ").iter().any(|item| item.value == "status"));
        assert!(complete("git ").iter().any(|item| item.value == "merge"));
        assert!(complete("git a").iter().any(|item| item.value == "add"));
        assert!(complete("git c").iter().any(|item| item.value == "commit"));
        assert!(complete("status --")
            .iter()
            .any(|item| item.value == "--all"));
        assert!(complete("--").iter().any(|item| item.value == "--dry-run"));
        assert!(complete("flow ")
            .iter()
            .any(|item| item.value == "init-feature"));
    }

    #[test]
    fn help_follows_nested_command_path() {
        let help = help("flow init-feature");
        assert!(help.contains("init-feature"));
        assert!(help.contains("--name"));
    }

    #[test]
    fn validates_complete_cli_argv_before_execution() {
        assert!(validate(&["status".into(), "--all".into()]).is_ok());
        assert!(validate(&["git".into(), "--all".into(), "status".into()]).is_ok());
        assert!(validate(&[
            "git".into(),
            "--repos".into(),
            "svc-pos".into(),
            "merge".into(),
            "dev".into(),
        ])
        .is_ok());
        assert!(validate(&[
            "flow".into(),
            "init-feature".into(),
            "--name".into(),
            "checkout".into(),
            "--all".into(),
        ])
        .is_ok());
        assert!(validate(&["status".into(), "--not-a-real-flag".into()]).is_err());
    }

    #[test]
    fn rejects_empty_and_control_input() {
        assert!(parse("   ").is_err());
        assert!(parse("status\n--all").is_err());
    }
}
