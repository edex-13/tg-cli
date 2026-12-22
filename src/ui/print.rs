use colored::*;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

pub fn dry_run_banner() {
    println!(
        "{} {}",
        "[DRY RUN]".yellow().bold(),
        "modo simulación: no se ejecutará ninguna acción destructiva".yellow()
    );
}

pub fn dry_run<S: AsRef<str>>(msg: S) {
    println!("{} {}", "[DRY RUN]".yellow().bold(), msg.as_ref().yellow());
}

pub fn info<S: AsRef<str>>(msg: S) {
    println!("{} {}", "ℹ".bright_blue(), msg.as_ref());
}

pub fn success<S: AsRef<str>>(msg: S) {
    println!("{} {}", "✓".green().bold(), msg.as_ref().green());
}

pub fn warn<S: AsRef<str>>(msg: S) {
    println!("{} {}", "!".yellow().bold(), msg.as_ref().yellow());
}

pub fn error<S: AsRef<str>>(msg: S) {
    eprintln!("{} {}", "✗".red().bold(), msg.as_ref().red());
}

pub fn step<L: AsRef<str>, D: AsRef<str>>(label: L, detail: D) {
    println!(
        "  {} {} {}",
        "›".bright_black(),
        label.as_ref().bold(),
        detail.as_ref().bright_black()
    );
}

pub fn section<S: AsRef<str>>(title: S) {
    println!();
    println!("{}", title.as_ref().bright_cyan().bold());
    println!(
        "{}",
        "─".repeat(title.as_ref().chars().count()).bright_black()
    );
}

/// Dim follow-up line with a suggested next command.
pub fn hint<S: AsRef<str>>(msg: S) {
    println!("  {} {}", "→".bright_black(), msg.as_ref().bright_black());
}

/// Show the headless command equivalent to what the menus just did, so the next run
/// can skip the menus entirely. Quiet on purpose — it teaches without nagging.
pub fn equivalent<S: AsRef<str>>(cmd: S) {
    println!();
    println!(
        "  {} {}  {}",
        "≡".bright_black(),
        cmd.as_ref().bright_cyan(),
        "← sin menús la próxima vez".bright_black()
    );
}

/// Indented detail line under a repo heading.
pub fn detail<S: AsRef<str>>(msg: S) {
    println!("    {}", msg.as_ref().bright_black());
}

/// Pad `s` to `width` visible characters. Callers colorize *after* padding so that
/// ANSI escapes never corrupt column alignment.
pub fn pad(s: &str, width: usize) -> String {
    let len = s.width();
    if len >= width {
        s.to_string()
    } else {
        format!("{}{}", s, " ".repeat(width - len))
    }
}

/// Fit a terminal cell while preserving both ends of long branch and repository names.
pub fn fit_cell(value: &str, width: usize) -> String {
    if value.width() <= width {
        return pad(value, width);
    }
    if width == 0 {
        return String::new();
    }
    let prefix_budget = (width - 1) / 2;
    let suffix_budget = width - 1 - prefix_budget;
    let mut prefix_width = 0;
    let prefix: String = value
        .chars()
        .take_while(|character| {
            prefix_width += character.width().unwrap_or(0);
            prefix_width <= prefix_budget
        })
        .collect();
    let mut suffix_width = 0;
    let suffix: Vec<char> = value
        .chars()
        .rev()
        .take_while(|character| {
            suffix_width += character.width().unwrap_or(0);
            suffix_width <= suffix_budget
        })
        .collect();
    pad(
        &format!(
            "{}…{}",
            prefix,
            suffix.into_iter().rev().collect::<String>()
        ),
        width,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_cells_preserve_both_ends_and_visible_width() {
        assert_eq!(fit_cell("feature/login", 9), "feat…ogin");
        assert_eq!(fit_cell("dev", 6), "dev   ");
        assert_eq!(fit_cell("main", 0), "");
        assert_eq!(fit_cell("main", 1), "…");
        for width in 1..20 {
            assert_eq!(fit_cell("feature/中文服務-cobros", width).width(), width);
        }
        assert_eq!(pad("服務", 6).width(), 6);
        assert_eq!(pad("a\u{301}", 4).width(), 4);
    }
}
