//! Readiness probing against HTTP health endpoints.
//!
//! Deliberately dependency-free: a plain TCP connection plus a hand-written HTTP/1.0
//! request is all `/actuator/health` (or `/health/live` on the FastAPI agents)
//! needs, and it lets the poll interval drop to a fraction of a second instead of
//! the three-second `Start-Sleep` the script used.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};

const CONNECT_TIMEOUT: Duration = Duration::from_millis(400);
const IO_TIMEOUT: Duration = Duration::from_millis(900);
/// Tight enough that a service that came up is noticed almost immediately.
const POLL_INTERVAL: Duration = Duration::from_millis(400);

/// Outcome of a single probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Probe {
    /// Actuator answered 200 — the service is serving.
    Up,
    /// Something is listening but not (yet) healthy.
    NotReady,
    /// Nothing accepted the connection.
    Closed,
}

/// Probe a service. With a `path` an HTTP 200 is required; without one (the Angular
/// dev server has no actuator) an accepted connection is enough.
pub fn probe_path(port: u16, path: Option<&str>) -> Probe {
    match path {
        Some(p) => probe_http(port, p),
        None => {
            if port_open(port) {
                Probe::Up
            } else {
                Probe::Closed
            }
        }
    }
}

/// Default health path for Spring Boot services.
pub const DEFAULT_MAVEN_HEALTH_PATH: &str = "/actuator/health";

/// One health probe against `127.0.0.1:<port>/actuator/health`.
pub fn probe(port: u16) -> Probe {
    probe_http(port, DEFAULT_MAVEN_HEALTH_PATH)
}

fn probe_http(port: u16, path: &str) -> Probe {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let Ok(mut stream) = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT) else {
        return Probe::Closed;
    };
    let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(IO_TIMEOUT));

    // Read only the status line: readiness does not depend on the body or EOF.
    let request = format!(
        "GET {} HTTP/1.0\r\nHost: 127.0.0.1:{}\r\nAccept: */*\r\nConnection: close\r\n\r\n",
        path, port
    );
    if stream.write_all(request.as_bytes()).is_err() {
        return Probe::NotReady;
    }

    let deadline = Instant::now() + IO_TIMEOUT;
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Probe::NotReady;
        }
        let _ = stream.set_read_timeout(Some(remaining));
        match stream.read(&mut chunk) {
            Ok(0) => return Probe::NotReady,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if let Some(line_end) = buf.iter().position(|byte| *byte == b'\n') {
                    let status_line = String::from_utf8_lossy(&buf[..line_end]);
                    let mut fields = status_line.split_whitespace();
                    return match (fields.next(), fields.next()) {
                        (Some("HTTP/1.0" | "HTTP/1.1"), Some("200")) => Probe::Up,
                        _ => Probe::NotReady,
                    };
                }
                if buf.len() >= 8192 {
                    return Probe::NotReady;
                }
            }
            Err(_) => return Probe::NotReady,
        }
    }
}

/// True when the port is accepting connections at all — used for services whose
/// actuator is not exposed.
pub fn port_open(port: u16) -> bool {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT).is_ok()
}

pub enum Ready {
    Up(Duration),
    TimedOut,
}

/// Poll until the service answers 200 or `timeout` elapses, reporting progress through
/// `on_tick` (called at most once per second so the terminal stays readable).
pub fn wait_until_up<F>(port: u16, timeout: Duration, mut on_tick: F) -> Ready
where
    F: FnMut(Duration, Probe),
{
    wait_until_up_path(port, Some(DEFAULT_MAVEN_HEALTH_PATH), timeout, &mut on_tick)
}

/// Same as [`wait_until_up`] but against an explicit health path (or `None`
/// for a TCP-only check). This is the poller `tg up` gates should use once
/// `health_path` is configurable per service.
pub fn wait_until_up_path<F>(
    port: u16,
    path: Option<&str>,
    timeout: Duration,
    mut on_tick: F,
) -> Ready
where
    F: FnMut(Duration, Probe),
{
    let start = Instant::now();
    let mut last_tick = Instant::now() - Duration::from_secs(1);
    loop {
        let p = probe_path(port, path);
        if p == Probe::Up {
            return Ready::Up(start.elapsed());
        }
        if start.elapsed() >= timeout {
            return Ready::TimedOut;
        }
        if last_tick.elapsed() >= Duration::from_secs(1) {
            on_tick(start.elapsed(), p);
            last_tick = Instant::now();
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closed_port_reports_closed() {
        // 1 is never a Spring Boot service.
        assert_eq!(probe(1), Probe::Closed);
        assert!(!port_open(1));
    }

    #[test]
    fn wait_times_out_on_a_dead_port() {
        let start = Instant::now();
        let r = wait_until_up(1, Duration::from_millis(600), |_, _| {});
        assert!(matches!(r, Ready::TimedOut));
        // Must actually respect the deadline rather than spinning forever.
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn detects_a_listening_socket_that_is_not_healthy() {
        // A bare TCP listener answers the connection but never speaks HTTP.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            // Accept once and hold the connection without replying.
            if let Ok((stream, _)) = listener.accept() {
                std::thread::sleep(Duration::from_millis(300));
                drop(stream);
            }
        });
        std::thread::sleep(Duration::from_millis(50));
        assert!(port_open(port));
        assert_eq!(probe(port), Probe::NotReady);
    }

    #[test]
    fn readiness_does_not_wait_for_body_or_connection_close() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (release, finished) = std::sync::mpsc::channel();
        let server = std::thread::spawn(move || {
            let (mut connection, _) = listener.accept().unwrap();
            let mut request = [0; 1024];
            connection.read(&mut request).unwrap();
            connection.write_all(b"HTTP/1.1 2").unwrap();
            std::thread::sleep(Duration::from_millis(20));
            connection
                .write_all(b"00 OK\r\nContent-Length: 1000\r\n\r\n")
                .unwrap();
            let _ = finished.recv_timeout(Duration::from_secs(3));
        });
        let started = Instant::now();
        let result = probe(port);
        let elapsed = started.elapsed();
        release.send(()).unwrap();
        server.join().unwrap();
        assert_eq!(result, Probe::Up);
        assert!(
            elapsed < Duration::from_millis(750),
            "readiness waited for body: {elapsed:?}"
        );
    }

    #[test]
    fn rejects_malformed_success_status() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut connection, _) = listener.accept().unwrap();
            let mut request = [0; 1024];
            connection.read(&mut request).unwrap();
            connection
                .write_all(b"HTTP/1.1 2000 Invalid\r\n\r\n")
                .unwrap();
        });
        assert_eq!(probe(port), Probe::NotReady);
        server.join().unwrap();
    }

    #[test]
    fn recognizes_a_200_response() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        // Serve several connections: the probe may reach the socket before this thread
        // is scheduled to accept, and retrying is what makes the test deterministic
        // instead of depending on how loaded the machine is.
        std::thread::spawn(move || {
            for stream in listener.incoming().take(10) {
                if let Ok(mut stream) = stream {
                    let _ = stream.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n{\"status\":\"UP\"}",
                    );
                }
            }
        });

        let mut last = Probe::Closed;
        for _ in 0..20 {
            last = probe(port);
            if last == Probe::Up {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(last, Probe::Up);
    }

    #[test]
    fn treats_503_as_not_ready() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let _ = stream
                    .write_all(b"HTTP/1.1 503 Service Unavailable\r\n\r\n{\"status\":\"DOWN\"}");
            }
        });
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(probe(port), Probe::NotReady);
    }

    #[test]
    fn custom_path_only_up_on_its_own_endpoint() {
        use std::io::Read as _;
        // Mimics a FastAPI agent: 200 on /health/live, 404 elsewhere.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in listener.incoming().take(20) {
                if let Ok(mut stream) = stream {
                    let mut req = [0u8; 1024];
                    let n = stream.read(&mut req).unwrap_or(0);
                    let req_text = String::from_utf8_lossy(&req[..n]).into_owned();
                    let body = if req_text.contains("GET /health/live ") {
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n{\"status\":\"UP\"}"
                    } else {
                        "HTTP/1.1 404 Not Found\r\n\r\n{}"
                    };
                    let _ = stream.write_all(body.as_bytes());
                }
            }
        });
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(
            probe_path(port, Some("/health/live")),
            Probe::Up,
            "el path del agente debe dar Up"
        );
        assert_eq!(
            probe_path(port, Some("/actuator/health")),
            Probe::NotReady,
            "sin alias de actuator, el default de Spring no debe colarse como Up"
        );
        // TCP-only check still reports Up once something listens.
        assert_eq!(probe_path(port, None), Probe::Up);
    }

    #[test]
    fn wait_path_times_out_when_path_never_matches() {
        let r = wait_until_up_path(
            1,
            Some("/health/live"),
            Duration::from_millis(600),
            |_, _| {},
        );
        assert!(matches!(r, Ready::TimedOut));
    }
}
