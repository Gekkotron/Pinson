//! Starts the real server with the fake yt-dlp → ffmpeg pipeline playing,
//! a WebSocket, `/stream.mp3` and a stuck request open, sends SIGTERM and
//! checks that it stops in time and leaves no child process behind.
#![cfg(unix)]

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use futures_util::StreamExt;

/// `docker stop` sends SIGKILL after 10 s; Pinson must be gone before that.
const STOP_LIMIT: Duration = Duration::from_millis(9_500);

struct Server {
    child: Child,
    port: u16,
    dir: PathBuf,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn start() -> Server {
    let dir = std::env::temp_dir().join(format!("pinson-shutdown-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let port = free_port();
    let log = std::fs::File::create(dir.join("pinson.log")).unwrap();
    let fake = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/fake-yt-dlp.sh");
    let child = Command::new(env!("CARGO_BIN_EXE_Pinson"))
        // No `.env` in there, so only the variables below apply.
        .current_dir(&dir)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", &dir)
        .env("TMPDIR", &dir)
        .env("RUST_LOG", "info")
        .env("MUSIC_BIND", "127.0.0.1")
        .env("MUSIC_PORT", port.to_string())
        .env("MUSIC_DB", dir.join("pinson.db"))
        .env("MUSIC_OFFLINE_DIR", dir.join("offline"))
        .env("MUSIC_YT_DLP", fake)
        .env("MUSIC_YT_CLIENTS", "")
        .env("MUSIC_ENGINE", "stream")
        .stdin(Stdio::null())
        .stdout(log.try_clone().unwrap())
        .stderr(log)
        .spawn()
        .expect("starting Pinson");
    Server { child, port, dir }
}

/// Every process below `root`, by pid, from one `ps` run.
fn descendants(root: u32) -> HashMap<u32, String> {
    let out = Command::new("ps")
        .args(["-A", "-o", "pid=,ppid=,comm="])
        .output()
        .expect("ps");
    let mut children: HashMap<u32, Vec<(u32, String)>> = HashMap::new();
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let mut parts = line.split_whitespace();
        let (Some(pid), Some(ppid)) = (parts.next(), parts.next()) else {
            continue;
        };
        let (Ok(pid), Ok(ppid)) = (pid.parse(), ppid.parse()) else {
            continue;
        };
        let comm = parts.collect::<Vec<_>>().join(" ");
        children.entry(ppid).or_default().push((pid, comm));
    }
    let mut found = HashMap::new();
    let mut todo = vec![root];
    while let Some(parent) = todo.pop() {
        for (pid, comm) in children.remove(&parent).unwrap_or_default() {
            todo.push(pid);
            found.insert(pid, comm);
        }
    }
    found
}

/// Running (not a zombie waiting to be reaped).
fn alive(pid: u32) -> bool {
    let out = Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
        .unwrap();
    let stat = String::from_utf8_lossy(&out.stdout);
    let stat = stat.trim();
    !stat.is_empty() && !stat.starts_with('Z')
}

#[tokio::test(flavor = "multi_thread")]
async fn sigterm_stops_in_time_and_kills_every_child() {
    let mut server = start();
    let base = format!("http://127.0.0.1:{}", server.port);
    let http = reqwest::Client::new();

    let up = Instant::now();
    loop {
        if let Ok(r) = http.get(format!("{base}/healthz")).send().await
            && r.status().is_success()
        {
            break;
        }
        if let Some(status) = server.child.try_wait().unwrap() {
            panic!("Pinson exited during startup: {status}");
        }
        assert!(
            up.elapsed() < Duration::from_secs(30),
            "Pinson never came up"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    // A tab connected over the WebSocket, and a listener on /stream.mp3.
    let (mut ws, _) =
        tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{}/api/ws", server.port))
            .await
            .expect("websocket");
    assert!(ws.next().await.is_some(), "no first WebSocket message");
    let mut mp3 = http
        .get(format!("{base}/stream.mp3"))
        .send()
        .await
        .expect("stream.mp3");
    assert!(mp3.status().is_success(), "{}", mp3.status());

    // An endless song: the pipeline stays up until something kills it.
    let played = http
        .post(format!("{base}/api/queue/play"))
        .header("content-type", "application/json")
        .body(
            serde_json::json!({ "songs": [{
            "videoId": "endlessSong",
            "title": "Endless",
            "artists": "Test",
            "album": null,
            "durationSecs": 600,
            "artworkUrl": null,
        }] })
            .to_string(),
        )
        .send()
        .await
        .expect("play");
    assert!(played.status().is_success(), "{}", played.status());
    assert!(
        mp3.chunk().await.expect("mp3 bytes").is_some(),
        "no MP3 bytes"
    );

    // A client stuck mid-request: its body never arrives, so the graceful
    // shutdown would wait for it forever.
    let mut stuck = tokio::net::TcpStream::connect(("127.0.0.1", server.port))
        .await
        .expect("connect");
    tokio::io::AsyncWriteExt::write_all(
        &mut stuck,
        format!(
            "POST /api/queue/add HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nContent-Type: application/json\r\nContent-Length: 100000\r\n\r\n{{\"songs\":",
            server.port
        )
        .as_bytes(),
    )
    .await
    .expect("send");

    let pid = server.child.id();
    let mut seen: HashMap<u32, String> = HashMap::new();
    let wait = Instant::now();
    while seen.values().filter(|c| c.contains("ffmpeg")).count() < 2 {
        seen.extend(descendants(pid));
        assert!(
            wait.elapsed() < Duration::from_secs(15),
            "the pipeline never started: {seen:?}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    let stop = Instant::now();
    let term = Command::new("kill")
        .args(["-TERM", &pid.to_string()])
        .status()
        .unwrap();
    assert!(term.success());
    let status = loop {
        if let Some(status) = server.child.try_wait().unwrap() {
            break status;
        }
        assert!(
            stop.elapsed() < STOP_LIMIT,
            "Pinson still running {} s after SIGTERM",
            stop.elapsed().as_secs_f32()
        );
        // Children seen up to the end count too.
        seen.extend(descendants(pid));
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let took = stop.elapsed();
    drop((ws, mp3, stuck));

    // Orphans are re-parented and reaped by init; give that a moment.
    let pids: HashSet<u32> = seen.keys().copied().collect();
    let mut left: Vec<u32> = pids.iter().copied().filter(|&p| alive(p)).collect();
    for _ in 0..40 {
        if left.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        left.retain(|&p| alive(p));
    }
    let left: Vec<_> = left.iter().map(|p| (p, &seen[p])).collect();
    assert!(left.is_empty(), "children outlived Pinson: {left:?}");
    assert!(
        took < STOP_LIMIT,
        "stopping took {} s ({status})",
        took.as_secs_f32()
    );
    // The stuck request held the graceful phase: the deadline ended it and
    // said what was left. The WebSocket had closed by then, and the song's
    // pipeline stopped with its output.
    let log = std::fs::read_to_string(server.dir.join("pinson.log")).unwrap();
    let line = log
        .lines()
        .find(|l| l.contains("stopping anyway"))
        .unwrap_or_else(|| panic!("no deadline line in:\n{log}"));
    assert!(line.contains("1 HTTP request"), "{line}");
    assert!(!line.contains("WebSocket"), "{line}");
}
