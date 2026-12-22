//! Merge-request creation via **git push options**.
//!
//! GitLab accepts `-o merge_request.*` options on `git push` and creates the MR
//! server-side. That means zero extra tooling: no `glab`, no API token, no config —
//! if you can push, you can open the MR. GitLab replies with the MR URL in its
//! remote messages, which we parse back out for the user.

use crate::modules::git::{self, Capture};
use std::path::Path;

#[derive(Debug, Clone)]
pub struct MrRequest {
    pub target: String,
    pub title: String,
    pub description: String,
    pub draft: bool,
    pub remove_source_branch: bool,
}

#[derive(Debug, Clone)]
pub enum MrOutcome {
    /// MR created (or already open) — carries its URL.
    Ready { url: String, existed: bool },
    /// Branch pushed, but no MR URL came back. `hint` explains what to do.
    PushedOnly {
        hint: String,
        manual_url: Option<String>,
    },
    /// Push itself failed.
    Failed(String),
}

/// Push `branch` and ask GitLab to open the merge request in the same round trip.
pub fn push_and_open_mr(
    cwd: &Path,
    remote: &str,
    branch: &str,
    req: &MrRequest,
    dry_run: bool,
) -> MrOutcome {
    // GitLab reads a "Draft:" title prefix on every version; the `merge_request.draft`
    // push option is newer and not always enabled. Prefix wins on compatibility.
    let title = if req.draft && !starts_with_draft(&req.title) {
        format!("Draft: {}", req.title)
    } else {
        req.title.clone()
    };

    // git aborts the whole push on a newline inside any push option
    // ("fatal: push options must not have new line characters"), so every value is
    // flattened before it goes near the command line.
    let opt_target = format!("merge_request.target={}", one_line(&req.target));
    let opt_title = format!("merge_request.title={}", one_line(&title));
    let opt_desc = format!("merge_request.description={}", one_line(&req.description));

    let mut args: Vec<&str> = vec![
        "push",
        "-o",
        "merge_request.create",
        "-o",
        &opt_target,
        "-o",
        &opt_title,
    ];
    if !req.description.trim().is_empty() {
        args.push("-o");
        args.push(&opt_desc);
    }
    if req.remove_source_branch {
        args.push("-o");
        args.push("merge_request.remove_source_branch");
    }
    args.extend_from_slice(&["--set-upstream", remote, branch]);

    if dry_run {
        crate::ui::print::dry_run(format!("se ejecutaría `git {}`", args.join(" ")));
        return MrOutcome::Ready {
            url: "(dry-run: no se creó ninguna MR)".into(),
            existed: false,
        };
    }

    let cap = git::capture_quiet(cwd, &args);
    classify(cwd, remote, branch, &req.target, &cap)
}

fn classify(cwd: &Path, remote: &str, branch: &str, target: &str, cap: &Capture) -> MrOutcome {
    // GitLab writes its remote messages to stderr; be lenient and scan both streams.
    let blob = format!("{}\n{}", cap.stdout, cap.stderr);

    if !cap.ok() {
        // Only one failure justifies retrying without the options: a remote that does
        // not advertise push options at all (git says "the receiving end does not
        // support push options"). Every other failure is reported as-is — retrying
        // blindly would hide real rejections behind a successful-looking plain push.
        let low = blob.to_ascii_lowercase();
        if low.contains("does not support push option") {
            let plain = git::capture_quiet(cwd, &["push", "--set-upstream", remote, branch]);
            if plain.ok() {
                return MrOutcome::PushedOnly {
                    hint: "el remote no acepta push options de GitLab; subí la rama y \
                           tienes que abrir la MR a mano"
                        .into(),
                    manual_url: new_mr_url(cwd, remote, branch, target),
                };
            }
            return MrOutcome::Failed(plain.err_line());
        }
        return MrOutcome::Failed(cap.err_line());
    }

    let existed = {
        let low = blob.to_ascii_lowercase();
        low.contains("already exist") || low.contains("ya existe")
    };

    match find_mr_url(&blob) {
        Some(url) => MrOutcome::Ready { url, existed },
        None => MrOutcome::PushedOnly {
            hint: if existed {
                "ya había una MR abierta para esta rama; se subieron los commits nuevos".into()
            } else {
                "la rama se subió, pero GitLab no devolvió la URL de la MR".into()
            },
            manual_url: new_mr_url(cwd, remote, branch, target),
        },
    }
}

/// Collapse a value into something git will accept as a push option: no newlines,
/// no runs of whitespace. Line breaks become ` · ` so a bullet list stays readable.
pub fn one_line(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut pending_sep = false;
    let mut pending_space = false;
    for ch in s.chars() {
        match ch {
            '\n' | '\r' => {
                if !out.is_empty() {
                    pending_sep = true;
                }
            }
            c if c.is_whitespace() => {
                if !out.is_empty() {
                    pending_space = true;
                }
            }
            c => {
                if pending_sep {
                    out.push_str(" · ");
                } else if pending_space {
                    out.push(' ');
                }
                pending_sep = false;
                pending_space = false;
                out.push(c);
            }
        }
    }
    out
}

fn starts_with_draft(title: &str) -> bool {
    let t = title.trim_start().to_ascii_lowercase();
    t.starts_with("draft:") || t.starts_with("wip:")
}

/// Pull the first `.../merge_requests/<n>` URL out of git's remote chatter.
fn find_mr_url(text: &str) -> Option<String> {
    for line in text.lines() {
        let mut rest = line;
        while let Some(pos) = rest.find("http") {
            let cand = rest[pos..]
                .split_whitespace()
                .next()
                .unwrap_or("")
                .trim_end_matches(|c: char| matches!(c, '.' | ',' | ')' | '"' | '\''));
            if cand.contains("/merge_requests/") {
                return Some(cand.to_string());
            }
            rest = &rest[pos + 4..];
        }
    }
    None
}

/// "Create merge request" web URL, used as a fallback when push options are unavailable.
pub fn new_mr_url(cwd: &Path, remote: &str, branch: &str, target: &str) -> Option<String> {
    let base = git::remote_url(cwd, remote).and_then(|u| web_url_from_remote(&u))?;
    Some(format!(
        "{}/-/merge_requests/new?merge_request%5Bsource_branch%5D={}\
         &merge_request%5Btarget_branch%5D={}",
        base,
        urlencode(branch),
        urlencode(target)
    ))
}

/// Normalize any git remote URL into its https project page.
///   git@gitlab.com:group/sub/proj.git    → https://gitlab.com/group/sub/proj
///   ssh://git@gitlab.com:2222/g/p.git    → https://gitlab.com/g/p
///   https://user:tok@gitlab.com/g/p.git  → https://gitlab.com/g/p
pub fn web_url_from_remote(url: &str) -> Option<String> {
    let url = url.trim();
    let url = url.strip_suffix('/').unwrap_or(url);
    let url = url.strip_suffix(".git").unwrap_or(url);

    if let Some(rest) = url.strip_prefix("ssh://") {
        let rest = strip_credentials(rest);
        // host[:port]/path → host/path
        let (hostport, path) = rest.split_once('/')?;
        let host = hostport.split(':').next()?;
        return Some(format!("https://{}/{}", host, path));
    }
    // Keep the scheme the remote actually uses. A self-hosted GitLab on a LAN often
    // runs plain HTTP, and rewriting it to https produces a URL that does not resolve.
    for scheme in ["https://", "http://"] {
        if let Some(rest) = url.strip_prefix(scheme) {
            return Some(format!("{}{}", scheme, strip_credentials(rest)));
        }
    }
    // A local path is not a web URL — bail out before `C:\...` gets read as host `C`.
    if url.contains('\\') || url.starts_with('/') || url.starts_with('.') {
        return None;
    }
    // scp-like syntax: [user@]host:path
    if let Some((hostpart, path)) = url.split_once(':') {
        let host = strip_credentials(hostpart);
        if is_hostname(host) && !path.is_empty() {
            return Some(format!("https://{}/{}", host, path.trim_start_matches('/')));
        }
    }
    None
}

/// Accept things that can plausibly serve GitLab over the web, reject drive letters
/// and other local-path debris.
fn is_hostname(host: &str) -> bool {
    if host.len() < 2 || host.contains(['\\', '/', ' ']) {
        return false;
    }
    host.contains('.') || host.eq_ignore_ascii_case("localhost")
}

fn strip_credentials(s: &str) -> &str {
    match s.split_once('@') {
        Some((_, rest)) => rest,
        None => s,
    }
}

fn urlencode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

/// Human-readable title derived from a branch name.
///   feature/login-refactor → "Login refactor"
///   hotfix/TG-123_fix-auth → "TG-123 fix auth"
pub fn title_from_branch(branch: &str) -> String {
    let tail = branch.rsplit('/').next().unwrap_or(branch);

    // A leading ticket id (TG-123, ABC-7) is kept verbatim — it is how the team finds
    // the issue, so it must survive the prettifying.
    let (ticket, rest) = split_ticket(tail);

    let words: Vec<&str> = rest
        .split(['-', '_', '.'])
        .filter(|w| !w.is_empty())
        .collect();
    let mut body = words.join(" ");
    if ticket.is_none() {
        body = capitalize(&body);
    }

    match ticket {
        Some(t) if body.is_empty() => t.to_string(),
        Some(t) => format!("{} {}", t, body),
        None if body.is_empty() => branch.to_string(),
        None => body,
    }
}

/// Split `TG-123_fix-auth` into (`TG-123`, `fix-auth`).
///
/// The project prefix must be UPPERCASE — that is the Jira/GitLab convention, and it
/// is what keeps `utf-8-encoding` from being read as ticket `utf-8`.
fn split_ticket(s: &str) -> (Option<&str>, &str) {
    let bytes = s.as_bytes();
    let letters = bytes.iter().take_while(|b| b.is_ascii_uppercase()).count();
    if letters < 2 || bytes.get(letters) != Some(&b'-') {
        return (None, s);
    }
    let digits = bytes[letters + 1..]
        .iter()
        .take_while(|b| b.is_ascii_digit())
        .count();
    if digits == 0 {
        return (None, s);
    }
    let end = letters + 1 + digits;
    // Only treat it as a ticket when the segment really ends there.
    if bytes
        .get(end)
        .map(|b| !matches!(b, b'-' | b'_' | b'.'))
        .unwrap_or(false)
    {
        return (None, s);
    }
    (
        Some(&s[..end]),
        s[end..].trim_start_matches(['-', '_', '.']),
    )
}

fn capitalize(s: &str) -> String {
    let mut ch = s.chars();
    match ch.next() {
        Some(f) => f.to_uppercase().collect::<String>() + ch.as_str(),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_scp_style_remote() {
        assert_eq!(
            web_url_from_remote("git@gitlab.com:techgrow/back/svc-auth.git").as_deref(),
            Some("https://gitlab.com/techgrow/back/svc-auth")
        );
    }

    #[test]
    fn normalizes_ssh_with_port() {
        assert_eq!(
            web_url_from_remote("ssh://git@gitlab.com:2222/techgrow/svc-auth.git").as_deref(),
            Some("https://gitlab.com/techgrow/svc-auth")
        );
    }

    #[test]
    fn strips_https_credentials() {
        assert_eq!(
            web_url_from_remote("https://oauth2:tok@gitlab.com/tg/app-portal.git").as_deref(),
            Some("https://gitlab.com/tg/app-portal")
        );
    }

    #[test]
    fn keeps_plain_http_for_self_hosted_gitlab() {
        // Self-hosted GitLab on a LAN IP over HTTP — forcing https would not resolve.
        assert_eq!(
            web_url_from_remote(
                "http://192.168.0.203/tech-grow/proyectos/gestion-servicios-alimentacion/svc-pos.git"
            )
            .as_deref(),
            Some("http://192.168.0.203/tech-grow/proyectos/gestion-servicios-alimentacion/svc-pos")
        );
    }

    #[test]
    fn finds_mr_url_in_remote_chatter() {
        let out = "remote: \nremote: View merge request for feature/login:\nremote:   \
                   https://gitlab.com/tg/svc-auth/-/merge_requests/42\nremote: ";
        assert_eq!(
            find_mr_url(out).as_deref(),
            Some("https://gitlab.com/tg/svc-auth/-/merge_requests/42")
        );
    }

    #[test]
    fn rejects_local_paths() {
        // A filesystem remote has no web page; `C:` must never become host `C`.
        assert!(web_url_from_remote(r"C:\repos\svc-auth.git").is_none());
        assert!(web_url_from_remote("/srv/git/svc-auth.git").is_none());
        assert!(web_url_from_remote("../otro-repo").is_none());
    }

    #[test]
    fn push_option_values_never_contain_newlines() {
        // git aborts the push outright if they do.
        let desc = "`x` → `dev`\n\n### Cambios\r\n- uno\n- dos\n";
        let flat = one_line(desc);
        assert!(
            !flat.contains('\n') && !flat.contains('\r'),
            "quedó un salto de línea: {:?}",
            flat
        );
        assert_eq!(flat, "`x` → `dev` · ### Cambios · - uno · - dos");
    }

    #[test]
    fn one_line_collapses_whitespace_runs() {
        assert_eq!(one_line("  hola    mundo  "), "hola mundo");
        assert_eq!(one_line("a\n\n\nb"), "a · b");
    }

    #[test]
    fn no_mr_url_when_absent() {
        assert!(find_mr_url("remote: everything up-to-date").is_none());
    }

    #[test]
    fn titles_from_branches() {
        assert_eq!(
            title_from_branch("feature/login-refactor"),
            "Login refactor"
        );
        assert_eq!(
            title_from_branch("hotfix/TG-123_fix-auth"),
            "TG-123 fix auth"
        );
        assert_eq!(title_from_branch("dev"), "Dev");
    }

    #[test]
    fn keeps_bare_ticket_branch() {
        assert_eq!(title_from_branch("feature/TG-42"), "TG-42");
    }

    #[test]
    fn word_with_digits_is_not_a_ticket() {
        // `utf-8` must not be mistaken for a ticket id.
        assert_eq!(title_from_branch("fix/utf-8-encoding"), "Utf 8 encoding");
    }
}
