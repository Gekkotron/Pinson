//! Is Pinson still alive? `GET /healthz` answers it without spawning anything,
//! `pinson healthcheck` asks it for Docker's `HEALTHCHECK` (the image has no
//! curl), and a watchdog thread exits a Pinson that stopped answering, so
//! its restart policy brings it back.
//!
//! "Alive" means the database lock can be taken and the player actor takes
//! commands, each within [`PROBE_TIMEOUT`].

use std::future::Future;
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream};
use std::time::Duration;

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::json;

use crate::api::Services;
use crate::db::Db;
use crate::player::PlayerHandle;

/// How long the database and the player each get to answer.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
/// How often the watchdog checks.
pub const WATCHDOG_EVERY: Duration = Duration::from_secs(30);
/// Failed checks in a row after which the watchdog exits Pinson.
pub const WATCHDOG_LIMIT: u32 = 3;
/// How long `pinson healthcheck` waits for each step (connect, write, read).
pub const CLIENT_TIMEOUT: Duration = Duration::from_secs(4);
/// Most bytes of the answer `pinson healthcheck` reads.
const CLIENT_MAX_BYTES: u64 = 4096;

/// `GET /healthz`: 200 `ok`, or 503 `{"error": "..."}` naming what did not answer.
pub async fn healthz(State(app): State<Services>) -> Response {
    match check(&app.db, &app.player, PROBE_TIMEOUT).await {
        Ok(()) => (StatusCode::OK, "ok").into_response(),
        Err(e) => (StatusCode::SERVICE_UNAVAILABLE, Json(json!({ "error": e }))).into_response(),
    }
}

/// Probes the database and the player at the same time.
pub async fn check(db: &Db, player: &PlayerHandle, timeout: Duration) -> Result<(), String> {
    let db = db.clone();
    // `Db::ping` waits with short sleeps, so it runs off the async workers.
    let db_ping = async move {
        tokio::task::spawn_blocking(move || db.ping(timeout))
            .await
            .map_err(|e| format!("database probe failed: {e}"))?
            .map_err(|e| e.to_string())
    };
    check_with(db_ping, player.ping(), timeout).await
}

async fn check_with(
    db: impl Future<Output = Result<(), String>>,
    player: impl Future<Output = anyhow::Result<()>>,
    timeout: Duration,
) -> Result<(), String> {
    // The database probe ends on its own after `timeout`; the slack only
    // covers a blocking pool too busy to start it.
    let db = async {
        tokio::time::timeout(timeout + Duration::from_millis(500), db)
            .await
            .unwrap_or_else(|_| Err(format!("database did not answer within {timeout:?}")))
    };
    let player = async {
        match tokio::time::timeout(timeout, player).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(e.to_string()),
            Err(_) => Err(format!("player did not answer within {timeout:?}")),
        }
    };
    let (db, player) = tokio::join!(db, player);
    match (db, player) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(e), Ok(())) | (Ok(()), Err(e)) => Err(e),
        (Err(a), Err(b)) => Err(format!("{a}; {b}")),
    }
}

/// Starts the watchdog: an OS thread, not a task, so it still runs when
/// every async worker is stuck. It checks every [`WATCHDOG_EVERY`] and exits
/// the process after [`WATCHDOG_LIMIT`] failures in a row.
pub fn spawn_watchdog(rt: tokio::runtime::Handle, db: Db, player: PlayerHandle) {
    let spawned = std::thread::Builder::new()
        .name("pinson-watchdog".into())
        .spawn(move || {
            let mut streak = Streak::new(WATCHDOG_LIMIT);
            loop {
                std::thread::sleep(WATCHDOG_EVERY);
                let result = check_blocking(&rt, &db, &player, PROBE_TIMEOUT);
                if let Err(e) = &result {
                    tracing::warn!("health check failed: {e}");
                }
                if streak.record(result.is_ok()) {
                    tracing::error!(
                        "Pinson stopped answering ({WATCHDOG_LIMIT} failed health checks in a row): exiting so it restarts"
                    );
                    std::process::exit(1);
                }
            }
        });
    if let Err(e) = spawned {
        tracing::warn!("the health watchdog is off: {e}");
    }
}

/// [`check`] from a plain thread: the player's answer comes back on a std
/// channel, so a runtime that never runs the task still times out.
fn check_blocking(
    rt: &tokio::runtime::Handle,
    db: &Db,
    player: &PlayerHandle,
    timeout: Duration,
) -> Result<(), String> {
    db.ping(timeout).map_err(|e| e.to_string())?;
    let (tx, rx) = std::sync::mpsc::channel();
    let player = player.clone();
    rt.spawn(async move {
        let _ = tx.send(player.ping().await.map_err(|e| e.to_string()));
    });
    match rx.recv_timeout(timeout) {
        Ok(answer) => answer,
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            Err(format!("player did not answer within {timeout:?}"))
        }
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            Err("the async runtime has stopped".to_owned())
        }
    }
}

/// Counts failed checks in a row.
#[derive(Debug)]
struct Streak {
    failures: u32,
    limit: u32,
}

impl Streak {
    fn new(limit: u32) -> Self {
        Self { failures: 0, limit }
    }

    /// Records one check; `true` once `limit` checks in a row have failed.
    fn record(&mut self, ok: bool) -> bool {
        if ok {
            self.failures = 0;
        } else {
            self.failures += 1;
        }
        self.failures >= self.limit
    }
}

/// Where `pinson healthcheck` finds the server: the listen address, or
/// loopback when it listens on every address.
pub fn probe_addr(bind: IpAddr, port: u16) -> SocketAddr {
    let ip = match bind {
        IpAddr::V4(ip) if ip.is_unspecified() => IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V6(ip) if ip.is_unspecified() => IpAddr::V6(Ipv6Addr::LOCALHOST),
        ip => ip,
    };
    SocketAddr::new(ip, port)
}

/// Asks `addr` for `/healthz` over plain HTTP/1.1; `Ok` on a 200.
pub fn probe(addr: SocketAddr, timeout: Duration) -> Result<(), String> {
    let fail = |e: std::io::Error| format!("http://{addr}/healthz: {e}");
    let mut stream = TcpStream::connect_timeout(&addr, timeout).map_err(fail)?;
    stream.set_read_timeout(Some(timeout)).map_err(fail)?;
    stream.set_write_timeout(Some(timeout)).map_err(fail)?;
    write!(
        stream,
        "GET /healthz HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"
    )
    .map_err(fail)?;
    let mut answer = Vec::new();
    stream
        .take(CLIENT_MAX_BYTES)
        .read_to_end(&mut answer)
        .map_err(fail)?;
    let answer = String::from_utf8_lossy(&answer);
    let status = answer.lines().next().unwrap_or_default();
    if status.split_whitespace().nth(1) == Some("200") {
        return Ok(());
    }
    let body = answer
        .split_once("\r\n\r\n")
        .map(|(_, body)| body.trim())
        .unwrap_or_default();
    Err(format!("http://{addr}/healthz answered {status:?} {body}")
        .trim_end()
        .to_owned())
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::time::Instant;

    use tokio::sync::mpsc;

    use super::*;
    use crate::engine::fake::{FakeEngine, FakeSource};
    use crate::player::{Autoplay, spawn_player};

    #[tokio::test(start_paused = true)]
    async fn a_player_that_never_answers_fails_the_check() {
        let err = check_with(
            async { Ok(()) },
            std::future::pending::<anyhow::Result<()>>(),
            PROBE_TIMEOUT,
        )
        .await
        .unwrap_err();
        assert!(err.contains("player did not answer"), "{err}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_stopped_player_fails_the_check() {
        let err = check_with(
            async { Ok(()) },
            async { Err(anyhow::anyhow!("player has stopped")) },
            PROBE_TIMEOUT,
        )
        .await
        .unwrap_err();
        assert_eq!(err, "player has stopped");
    }

    #[tokio::test(start_paused = true)]
    async fn a_database_that_never_answers_fails_the_check() {
        let err = check_with(
            std::future::pending::<Result<(), String>>(),
            async { Ok(()) },
            PROBE_TIMEOUT,
        )
        .await
        .unwrap_err();
        assert!(err.contains("database did not answer"), "{err}");
    }

    #[tokio::test(start_paused = true)]
    async fn both_failures_are_named() {
        let err = check_with(
            async { Err("database lock held".to_owned()) },
            std::future::pending::<anyhow::Result<()>>(),
            PROBE_TIMEOUT,
        )
        .await
        .unwrap_err();
        assert!(err.contains("database lock held"), "{err}");
        assert!(err.contains("player did not answer"), "{err}");
    }

    #[tokio::test]
    async fn answering_parts_pass_the_check() {
        check_with(async { Ok(()) }, async { Ok(()) }, PROBE_TIMEOUT)
            .await
            .unwrap();
    }

    #[test]
    fn the_streak_gives_up_after_the_limit_in_a_row() {
        let mut streak = Streak::new(3);
        assert!(!streak.record(false));
        assert!(!streak.record(false));
        assert!(!streak.record(true), "a success starts the count again");
        assert!(!streak.record(false));
        assert!(!streak.record(false));
        assert!(streak.record(false));
    }

    fn player(rt: &tokio::runtime::Runtime, db: &Db) -> PlayerHandle {
        let _in_rt = rt.enter();
        let (_tx, rx) = mpsc::unbounded_channel();
        spawn_player(
            Some(Box::new(FakeEngine::new(Duration::ZERO))),
            rx,
            Arc::new(FakeSource::default()),
            Autoplay {
                radio: Arc::new(crate::radio::fake::FakeRadio::default()),
                history: crate::history::History::new(db.clone()),
                enabled: false,
                hidden: crate::hidden::Hidden::in_memory(),
                offline_first: None,
                vary: false,
            },
            Duration::ZERO,
            crate::autoplay::Repeat::Off,
        )
    }

    #[test]
    fn the_watchdog_check_passes_when_both_answer() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let db = Db::in_memory();
        let player = player(&rt, &db);
        check_blocking(rt.handle(), &db, &player, PROBE_TIMEOUT).unwrap();
    }

    #[test]
    fn the_watchdog_check_fails_on_a_held_database_lock() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let db = Db::in_memory();
        let player = player(&rt, &db);
        let held = db.clone();
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let holder = std::thread::spawn(move || {
            held.with(|_| {
                locked_tx.send(()).unwrap();
                let _ = release_rx.recv();
                Ok(())
            })
            .unwrap();
        });
        locked_rx.recv().unwrap();
        let err = check_blocking(rt.handle(), &db, &player, Duration::from_millis(100));
        release_tx.send(()).unwrap();
        holder.join().unwrap();
        assert!(err.unwrap_err().contains("database"));
    }

    #[test]
    fn the_probe_address_is_loopback_when_listening_everywhere() {
        assert_eq!(
            probe_addr("0.0.0.0".parse().unwrap(), 8082),
            "127.0.0.1:8082".parse().unwrap()
        );
        assert_eq!(
            probe_addr("::".parse().unwrap(), 8082),
            "[::1]:8082".parse().unwrap()
        );
        assert_eq!(
            probe_addr("192.168.1.100".parse().unwrap(), 9000),
            "192.168.1.100:9000".parse().unwrap()
        );
    }

    /// A one-shot server that answers `response` and returns the request it read.
    fn serve_once(response: &'static str) -> (SocketAddr, std::thread::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let served = std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut byte = [0u8; 1];
            while !request.ends_with(b"\r\n\r\n") {
                conn.read_exact(&mut byte).unwrap();
                request.push(byte[0]);
            }
            conn.write_all(response.as_bytes()).unwrap();
            String::from_utf8(request).unwrap()
        });
        (addr, served)
    }

    #[test]
    fn the_client_passes_on_200() {
        let (addr, served) =
            serve_once("HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok");
        probe(addr, CLIENT_TIMEOUT).unwrap();
        let request = served.join().unwrap();
        assert!(
            request.starts_with("GET /healthz HTTP/1.1\r\n"),
            "{request}"
        );
    }

    #[test]
    fn the_client_fails_on_503_and_shows_the_error() {
        let (addr, served) = serve_once(
            "HTTP/1.1 503 Service Unavailable\r\nconnection: close\r\n\r\n{\"error\":\"player did not answer\"}",
        );
        let err = probe(addr, CLIENT_TIMEOUT).unwrap_err();
        served.join().unwrap();
        assert!(err.contains("503"), "{err}");
        assert!(err.contains("player did not answer"), "{err}");
    }

    #[test]
    fn the_client_fails_when_nothing_listens() {
        let addr = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let started = Instant::now();
        assert!(probe(addr, CLIENT_TIMEOUT).is_err());
        assert!(started.elapsed() < CLIENT_TIMEOUT);
    }
}
