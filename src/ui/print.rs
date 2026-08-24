use colored::*;

const TG_ART: &str = r#"
  ████████╗  ██████╗
  ╚══██╔══╝ ██╔════╝
     ██║    ██║  ███╗
     ██║    ██║   ██║
     ██║    ╚██████╔╝
     ╚═╝     ╚═════╝
"#;

const TAGLINE: &str = "TechGrow developer CLI";

/// Greeting shown on startup of the interactive mode.
/// If `dev_name` is empty we fall back to a generic greeting.
pub fn greet(dev_name: &str) {
    // ASCII art — each line cyan+bold for the brand color.
    for line in TG_ART.lines() {
        println!("{}", line.bright_cyan().bold());
    }

    let hello = if dev_name.is_empty() {
        "¡Hola, dev!".to_string()
    } else {
        format!("¡Hola, {}!", dev_name)
    };
    println!(
        "  {}  {}",
        hello.bright_white().bold(),
        TAGLINE.bright_black()
    );
    println!(
        "  {}",
        "Listo para trabajar — escribe lo que quieras hacer ↓".bright_black()
    );
    let line = "─".repeat(54);
    println!("{}", line.bright_black());
}

/// Compact banner for headless / non-interactive runs.
pub fn banner() {
    let line = "─".repeat(54);
    println!("{}", line.bright_black());
    println!(
        "  {}  {}",
        "tg".bold().bright_cyan(),
        TAGLINE.bright_white()
    );
    println!("{}", line.bright_black());
}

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
    println!("{}", "─".repeat(title.as_ref().chars().count()).bright_black());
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
    let len = s.chars().count();
    if len >= width {
        s.to_string()
    } else {
        format!("{}{}", s, " ".repeat(width - len))
    }
}

/// Heading used by the parked-work banner — deliberately loud, it is the thing the
/// developer forgot about.
pub fn parked_banner(lines: &[String]) {
    if lines.is_empty() {
        return;
    }
    println!();
    println!(
        "{} {}",
        "⏸".bright_yellow().bold(),
        format!(
            "Tienes {} trabajo{} pausado{}:",
            lines.len(),
            if lines.len() == 1 { "" } else { "s" },
            if lines.len() == 1 { "" } else { "s" }
        )
        .bright_yellow()
        .bold()
    );
    for l in lines {
        println!("   {} {}", "•".bright_yellow(), l);
    }
    hint("retómalo con `tg resume`");
}
