//! Freeing the TCP ports the services need.
//!
//! The PowerShell version asked the OS about each port separately and then slept a
//! fixed 800 ms after every kill — with twelve ports that is a dozen round trips plus
//! ten seconds of sleeping. Here the whole listener table is read **once**, the kills
//! go out together, and the wait is a short poll that ends as soon as the port is
//! actually free.

use std::collections::HashMap;
use std::process::Command;
use std::time::{Duration, Instant};

/// port → owning pid, for every listening TCP socket.
pub fn listeners() -> HashMap<u16, u32> {
    let mut map = HashMap::new();
    let out = Command::new("netstat").args(["-ano", "-p", "TCP"]).output();
    let Ok(out) = out else { return map };
    let text = String::from_utf8_lossy(&out.stdout);

    for line in text.lines() {
        // "  TCP    0.0.0.0:8071    0.0.0.0:0    LISTENING    1234"
        if !line.contains("LISTENING") {
            continue;
        }
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 5 {
            continue;
        }
        let Some(port) = port_of(cols[1]) else {
            continue;
        };
        let Ok(pid) = cols[cols.len() - 1].parse::<u32>() else {
            continue;
        };
        // Keep the first owner seen; a port bound on several interfaces repeats.
        map.entry(port).or_insert(pid);
    }
    map
}

/// Take the port out of `0.0.0.0:8071`, `[::]:8071` or `127.0.0.1:8071`.
fn port_of(addr: &str) -> Option<u16> {
    addr.rsplit(':').next()?.parse().ok()
}

/// pid → image name, in one `tasklist` call.
pub fn process_names() -> HashMap<u32, String> {
    let mut map = HashMap::new();
    let out = Command::new("tasklist")
        .args(["/FO", "CSV", "/NH"])
        .output();
    let Ok(out) = out else { return map };
    let text = String::from_utf8_lossy(&out.stdout);
    for line in text.lines() {
        // "\"java.exe\",\"1234\",\"Console\",\"1\",\"512 K\""
        let cols: Vec<&str> = line.split("\",\"").collect();
        if cols.len() < 2 {
            continue;
        }
        let name = cols[0].trim_start_matches('"').to_string();
        if let Ok(pid) = cols[1].trim_matches('"').parse::<u32>() {
            map.insert(pid, name);
        }
    }
    map
}

#[derive(Debug)]
pub struct Freed {
    pub port: u16,
    pub pid: u32,
    pub process: String,
    pub ok: bool,
}

/// Kill whatever is listening on `ports`. Returns one entry per port that was busy.
pub fn free(ports: &[u16], dry_run: bool) -> Vec<Freed> {
    let listening = listeners();
    let busy: Vec<(u16, u32)> = ports
        .iter()
        .filter_map(|p| listening.get(p).map(|pid| (*p, *pid)))
        .collect();
    if busy.is_empty() {
        return Vec::new();
    }

    let names = process_names();
    let mut out = Vec::with_capacity(busy.len());

    for (port, pid) in &busy {
        let process = names
            .get(pid)
            .cloned()
            .unwrap_or_else(|| format!("PID {}", pid));
        if dry_run {
            out.push(Freed {
                port: *port,
                pid: *pid,
                process,
                ok: true,
            });
            continue;
        }
        let killed = Command::new("taskkill")
            .args(["/F", "/PID", &pid.to_string()])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        out.push(Freed {
            port: *port,
            pid: *pid,
            process,
            ok: killed,
        });
    }

    if !dry_run {
        // One short poll for all of them instead of a fixed sleep per kill.
        let ports_to_wait: Vec<u16> = out.iter().filter(|f| f.ok).map(|f| f.port).collect();
        wait_until_free(&ports_to_wait, Duration::from_secs(5));
    }
    out
}

/// Poll until none of `ports` is listening, or the deadline passes.
fn wait_until_free(ports: &[u16], timeout: Duration) {
    if ports.is_empty() {
        return;
    }
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        let listening = listeners();
        if !ports.iter().any(|p| listening.contains_key(p)) {
            return;
        }
        std::thread::sleep(Duration::from_millis(150));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ipv4_ipv6_and_loopback() {
        assert_eq!(port_of("0.0.0.0:8071"), Some(8071));
        assert_eq!(port_of("127.0.0.1:8080"), Some(8080));
        assert_eq!(port_of("[::]:8072"), Some(8072));
        assert_eq!(port_of("[::1]:9999"), Some(9999));
    }

    #[test]
    fn rejects_garbage() {
        assert_eq!(port_of("nonsense"), None);
        assert_eq!(port_of(""), None);
    }

    #[test]
    fn listener_table_is_readable_on_this_machine() {
        // Not asserting contents — just that parsing a real netstat does not panic and
        // yields plausible ports.
        for (port, pid) in listeners() {
            assert!(port > 0);
            assert!(pid > 0 || pid == 0);
        }
    }
}
