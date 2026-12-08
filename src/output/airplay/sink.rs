//! The AirPlay sender: a [`Connector`] that opens an RTSP session with an
//! AirPlay 2 speaker (AirPlay 1 as the fallback) and a [`PcmSink`] that
//! streams 44.1 kHz ALAC over UDP.
//!
//! The speaker plays on its own clock from our RTP timestamps, `latency`
//! after they are due. We keep sending in real time (the paced writer does
//! the pacing), answer its timing and resend requests, and re-anchor with a
//! FLUSH when we fall behind or the player skips.

use std::collections::VecDeque;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures_util::future::BoxFuture;
use tokio::net::{TcpStream, UdpSocket, lookup_host};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::{Instant, MissedTickBehavior, interval_at, timeout};

use super::ap2::{
    PairError, pair_transient, parse_event_port, parse_info, parse_stream_ports, serve_events,
    setup_session_body, setup_stream_body, supports_transient,
};
use super::packet::{
    AudioSeal, Cipher, FRAMES_PER_PACKET, Ntp, SAMPLE_RATE, alac_raw, audio_packet, parse_resend,
    resend_reply, sync_packet, timing_reply, volume_db,
};
use super::resample::Resampler;
use super::rtsp::{Failure, Ports, Rtsp, RtspError};
use super::secure::control_keys;
use crate::engine::paced::{Connector, PcmSink};
use crate::output::discovery::Discovery;
use crate::output::renderer::{External, Volume};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
const COMMAND_TIMEOUT: Duration = Duration::from_secs(3);
const TEARDOWN_TIMEOUT: Duration = Duration::from_secs(2);
const SYNC_EVERY: Duration = Duration::from_secs(1);
const HISTORY: usize = 512;

/// The last packets sent, for resend requests.
type History = Arc<Mutex<VecDeque<(u16, Vec<u8>)>>>;
const DEFAULT_PORT: u16 = 5000;
const DEFAULT_AP2_PORT: u16 = 7000;
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const AP2_AGENT: &str = "AirPlay/550.10";
const VOLUME_ERROR: &str = "Can't reach the AirPlay speaker";

#[derive(Clone, Copy, Debug)]
pub struct RaopConfig {
    /// How long after a packet's timestamp the speaker plays it.
    pub latency: Duration,
    /// `OPTIONS *` interval on AirPlay 1.
    pub keepalive: Duration,
    /// `/feedback` interval on AirPlay 2.
    pub feedback: Duration,
    /// Re-anchor (FLUSH) when this far behind schedule.
    pub reanchor_after: Duration,
}

impl RaopConfig {
    pub fn new(latency: Duration) -> Self {
        Self {
            latency,
            keepalive: Duration::from_secs(15),
            feedback: Duration::from_secs(2),
            // Half the latency, so a stall never outlasts what the speaker
            // has buffered; 1 s at the 2 s default.
            reanchor_after: (latency / 2).min(Duration::from_secs(1)),
        }
    }

    fn latency_frames(&self) -> u32 {
        (self.latency.as_millis() as u64 * u64::from(SAMPLE_RATE) / 1_000) as u32
    }
}

/// Sent to the connection task, which owns the RTSP connection.
enum Cmd {
    Flush {
        seq: u16,
        ts: u32,
        reply: oneshot::Sender<Result<(), ()>>,
    },
    Volume {
        db: f32,
        reply: oneshot::Sender<Result<(), ()>>,
    },
}

struct Session {
    id: u64,
    cmds: mpsc::WeakSender<Cmd>,
}

struct Shared {
    address: String,
    discovery: Discovery,
    cfg: RaopConfig,
    external: Arc<dyn Fn(External) + Send + Sync>,
    client_id: String,
    /// A MAC-style id that stays the same for the connector's lifetime.
    device_id: String,
    /// Set once an AirPlay 2 speaker has turned Pinson away and an AirPlay 1
    /// port took over: later connects skip AirPlay 2.
    v1_only: AtomicBool,
    volume: watch::Sender<Option<Volume>>,
    closed: watch::Sender<bool>,
    session: Mutex<Option<Session>>,
    next_session: AtomicU64,
}

pub struct RaopConnector {
    shared: Arc<Shared>,
}

impl RaopConnector {
    pub fn new(
        address: String,
        discovery: Discovery,
        cfg: RaopConfig,
        external: Arc<dyn Fn(External) + Send + Sync>,
    ) -> Arc<Self> {
        let client_id = format!("{:016X}", rand::random::<u64>());
        let mut mac: [u8; 6] = rand::random();
        // Locally administered, unicast.
        mac[0] = (mac[0] | 0x02) & 0xfe;
        let device_id = mac.map(|b| format!("{b:02X}")).join(":");
        Arc::new(Self {
            shared: Arc::new(Shared {
                address,
                discovery,
                cfg,
                external,
                client_id,
                device_id,
                v1_only: AtomicBool::new(false),
                volume: watch::channel(Some(Volume {
                    level: 0.5,
                    muted: false,
                }))
                .0,
                closed: watch::channel(true).0,
                session: Mutex::new(None),
                next_session: AtomicU64::new(0),
            }),
        })
    }

    pub fn volume(&self) -> watch::Receiver<Option<Volume>> {
        self.shared.volume.subscribe()
    }

    /// `true` whenever no RTSP session is open.
    pub fn closed(&self) -> watch::Receiver<bool> {
        self.shared.closed.subscribe()
    }

    /// Updates the volume; with a live session it is sent to the speaker,
    /// else it is sent at the next connect.
    pub async fn set_volume(&self, level: Option<f32>, muted: Option<bool>) -> Result<(), String> {
        let mut v = (*self.shared.volume.borrow()).unwrap_or(Volume {
            level: 0.5,
            muted: false,
        });
        if let Some(l) = level {
            v.level = l.clamp(0.0, 1.0);
        }
        if let Some(m) = muted {
            v.muted = m;
        }
        self.shared.volume.send_replace(Some(v));
        let cmds = {
            let g = self.shared.session.lock().unwrap();
            g.as_ref().and_then(|s| s.cmds.upgrade())
        };
        let Some(cmds) = cmds else { return Ok(()) };
        let (reply, rx) = oneshot::channel();
        let db = volume_db(v.level, v.muted);
        if cmds.send(Cmd::Volume { db, reply }).await.is_err() {
            // The session just ended: the level goes out at the next connect.
            return Ok(());
        }
        match timeout(COMMAND_TIMEOUT, rx).await {
            Ok(Ok(Ok(()))) => Ok(()),
            _ => Err(VOLUME_ERROR.to_string()),
        }
    }
}

impl Connector for RaopConnector {
    fn target(&self) -> String {
        self.shared.address.clone()
    }

    fn connect(&self) -> BoxFuture<'static, io::Result<Box<dyn PcmSink>>> {
        let shared = self.shared.clone();
        Box::pin(async move {
            match timeout(CONNECT_TIMEOUT, shared.handshake()).await {
                Ok(res) => res.map(|sink| Box::new(sink) as Box<dyn PcmSink>),
                Err(_) => Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "AirPlay connect timed out",
                )),
            }
        })
    }
}

fn not_found(address: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::NotFound,
        format!("{address} hasn't been found on the network"),
    )
}

/// The address to probe for a typed target, and the AirPlay 1 port to fall
/// back to when it is fixed: 5000 for a bare host, else the port as given.
fn typed_target(address: &str) -> (String, Option<u16>) {
    if address.contains(':') {
        (address.to_string(), None)
    } else {
        (format!("{address}:{DEFAULT_AP2_PORT}"), Some(DEFAULT_PORT))
    }
}

fn log_refused(target: &str, why: &str) {
    tracing::warn!(
        "AirPlay speaker {target} refused Pinson ({why}): it may need a password or a code, which Pinson doesn't support yet"
    );
}

/// Aborts the event task when dropped, unless the session took it over.
struct EventGuard(Option<JoinHandle<()>>);

impl Drop for EventGuard {
    fn drop(&mut self) {
        if let Some(t) = self.0.take() {
            t.abort();
        }
    }
}

/// Which protocol a connect uses.
#[derive(Clone, Copy, Debug)]
enum Proto {
    V1 { encrypt: bool },
    V2,
}

/// Why an AirPlay 2 handshake stopped.
enum V2Fail {
    /// The speaker asks for a PIN or a password.
    NeedsCode,
    /// A 4xx or a pairing refusal; the text says how.
    Rejected(String),
    /// A 5xx or an unusable answer: AirPlay 1 is worth a try, else the writer retries.
    Soft(String, io::Error),
    /// Anything else, already reported to the player.
    Other(io::Error),
}

/// The 12 header bytes of an audio packet.
fn rtp_header(marker: bool, seq: u16, ts: u32, ssrc: u32) -> [u8; 12] {
    let mut h = [0u8; 12];
    h.copy_from_slice(&audio_packet(marker, seq, ts, ssrc, &[]));
    h
}

/// A random UUID-formatted string, uppercase.
fn random_uuid() -> String {
    let b: [u8; 16] = rand::random();
    let hex: String = b.iter().map(|x| format!("{x:02X}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    )
}

/// What a connect has set up, ready to become a session and a sink.
struct Parts {
    v2: bool,
    ip: IpAddr,
    rtsp: Rtsp,
    ports: Ports,
    control: Arc<UdpSocket>,
    timing: Arc<UdpSocket>,
    audio: Arc<UdpSocket>,
    payload: Payload,
    seq: u16,
    ts: u32,
    ssrc: u32,
    volume: Option<Volume>,
    extra: Vec<JoinHandle<()>>,
}

impl Shared {
    /// Picks the address and protocol: `(ip, protocol, port, AirPlay 1 port to
    /// fall back to)`.
    async fn resolve(&self) -> io::Result<(IpAddr, Proto, u16, Option<u16>)> {
        if let Some(dev) = self.discovery.airplay(&self.address) {
            let v1_only = self.v1_only.load(Ordering::Relaxed);
            if let Some(port) = dev.ap2_port.filter(|_| !v1_only) {
                return Ok((dev.ip, Proto::V2, port, dev.raop_port));
            }
            let port = dev.raop_port.unwrap_or(DEFAULT_PORT);
            return Ok((
                dev.ip,
                Proto::V1 {
                    encrypt: dev.encrypt,
                },
                port,
                None,
            ));
        }
        // `host:port` as given; a bare host gets the default ports.
        let (target, v1_port) = typed_target(&self.address);
        let addr = lookup_host(target)
            .await
            .map_err(|_| not_found(&self.address))?
            .next()
            .ok_or_else(|| not_found(&self.address))?;
        // AirPlay 1 on the given port, or on 5000 for a bare host.
        let v1_port = v1_port.unwrap_or(addr.port());
        let v1 = (addr.ip(), Proto::V1 { encrypt: false }, v1_port, None);
        // A speaker that turned Pinson away once stays on AirPlay 1: no probe.
        if self.v1_only.load(Ordering::Relaxed) || !self.probe_v2(addr).await {
            return Ok(v1);
        }
        Ok((addr.ip(), Proto::V2, addr.port(), Some(v1_port)))
    }

    /// Asks `GET /info` on a fresh connection whether the speaker can pair
    /// without a code. The connection is closed before the real one opens.
    async fn probe_v2(&self, addr: SocketAddr) -> bool {
        let probe = async {
            let mut rtsp = Rtsp::connect_with(addr, &self.client_id, AP2_AGENT)
                .await
                .ok()?;
            let resp = rtsp.get("/info").await.ok()?;
            parse_info(&resp.body)
        };
        match timeout(PROBE_TIMEOUT, probe).await {
            Ok(Some(info)) => {
                supports_transient(info.features) && !super::ap2::needs_code(info.status_flags)
            }
            _ => false,
        }
    }

    /// Maps an RTSP failure to the error the paced writer logs, and tells
    /// the player when the speaker belongs to someone else.
    fn fail(&self, e: RtspError) -> io::Error {
        let target = &self.address;
        match e.kind() {
            Failure::Busy => {
                tracing::warn!("AirPlay speaker {target} is busy with another sender");
                (self.external)(External::Pause);
            }
            Failure::Refused => {
                if let RtspError::Status(status, method) = &e {
                    log_refused(target, &format!("{status} on {method}"));
                }
                (self.external)(External::Pause);
            }
            Failure::Retry => {}
        }
        io::Error::other(e)
    }

    fn pair_fail(&self, e: PairError) -> V2Fail {
        match e {
            PairError::NeedsCode => V2Fail::NeedsCode,
            PairError::Refused(453) => V2Fail::Other(self.fail(RtspError::Status(453, "POST"))),
            PairError::Refused(c) => V2Fail::Rejected(format!("{c} on POST")),
            PairError::Bad(s) => V2Fail::Rejected(s),
            PairError::Rtsp(e) => self.step_fail(e),
        }
    }

    /// Sorts a failed AirPlay 2 step: a 4xx is a refusal, a 5xx or a bad
    /// answer may fall back to AirPlay 1, I/O errors and 453 go the usual way.
    fn step_fail(&self, e: RtspError) -> V2Fail {
        match &e {
            RtspError::Status(453, _) | RtspError::Io(_) => V2Fail::Other(self.fail(e)),
            RtspError::Status(c, m) if (400..500).contains(c) => {
                V2Fail::Rejected(format!("{c} on {m}"))
            }
            RtspError::Status(c, m) => V2Fail::Soft(format!("{c} on {m}"), io::Error::other(e)),
            RtspError::Bad(s) => V2Fail::Soft(s.clone(), io::Error::other(e)),
        }
    }

    async fn handshake(self: &Arc<Self>) -> io::Result<RaopSink> {
        let (ip, proto, port, v1_port) = self.resolve().await?;
        let Proto::V1 { encrypt } = proto else {
            return match self.handshake_v2(ip, port).await {
                Ok(sink) => Ok(sink),
                Err(V2Fail::Other(e)) => Err(e),
                Err(refusal) => self.after_v2_refusal(ip, v1_port, refusal).await,
            };
        };
        self.handshake_v1(ip, port, encrypt).await
    }

    /// The AirPlay 2 speaker turned Pinson away: use its AirPlay 1 port when
    /// it has one, else tell the player.
    async fn after_v2_refusal(
        self: &Arc<Self>,
        ip: IpAddr,
        v1_port: Option<u16>,
        refusal: V2Fail,
    ) -> io::Result<RaopSink> {
        let target = &self.address;
        if let Some(port) = v1_port {
            let why = match &refusal {
                V2Fail::NeedsCode => "470 on POST".to_string(),
                V2Fail::Rejected(w) | V2Fail::Soft(w, _) => w.clone(),
                V2Fail::Other(e) => return Err(io::Error::other(e.to_string())),
            };
            tracing::info!("AirPlay speaker {target} refused AirPlay 2 ({why}), using AirPlay 1");
            let encrypt = self.discovery.airplay(target).is_some_and(|d| d.encrypt);
            let sink = self.handshake_v1(ip, port, encrypt).await?;
            // Remembered only once AirPlay 1 has worked, and never for a
            // hiccup (5xx, bad answer): a speaker that refuses AirPlay 1 too
            // must get AirPlay 2 again on the next connect.
            if !matches!(refusal, V2Fail::Soft(..)) {
                self.v1_only.store(true, Ordering::Relaxed);
            }
            return Ok(sink);
        }
        let msg = match refusal {
            V2Fail::NeedsCode => {
                tracing::warn!(
                    "AirPlay speaker {target} asks for a code, which Pinson can't do yet"
                );
                "the speaker asks for a code".to_string()
            }
            V2Fail::Rejected(why) => {
                log_refused(target, &why);
                format!("the speaker refused Pinson ({why})")
            }
            V2Fail::Soft(_, e) | V2Fail::Other(e) => return Err(e),
        };
        (self.external)(External::Pause);
        Err(io::Error::other(msg))
    }

    async fn handshake_v1(
        self: &Arc<Self>,
        ip: IpAddr,
        port: u16,
        encrypt: bool,
    ) -> io::Result<RaopSink> {
        let addr = SocketAddr::new(ip, port);
        let mut rtsp = Rtsp::connect(addr, &self.client_id)
            .await
            .map_err(|e| self.fail(e))?;
        let cipher = encrypt.then(Cipher::random);
        rtsp.options().await.map_err(|e| self.fail(e))?;
        rtsp.announce(addr.ip(), cipher.as_ref())
            .await
            .map_err(|e| self.fail(e))?;

        let (control, timing, audio) = bind_udp(addr).await?;
        let ports = rtsp
            .setup(control.local_addr()?.port(), timing.local_addr()?.port())
            .await
            .map_err(|e| self.fail(e))?;

        let seq: u16 = rand::random();
        let ts: u32 = rand::random();
        let ssrc: u32 = rand::random();
        rtsp.record(seq, ts).await.map_err(|e| self.fail(e))?;
        let volume = *self.volume.borrow();
        if let Some(v) = volume {
            rtsp.set_volume(volume_db(v.level, v.muted))
                .await
                .map_err(|e| self.fail(e))?;
        }
        Ok(self.start(Parts {
            v2: false,
            ip,
            rtsp,
            ports,
            control,
            timing,
            audio,
            payload: Payload::Aes(cipher),
            seq,
            ts,
            ssrc,
            volume,
            extra: Vec::new(),
        }))
    }

    async fn handshake_v2(self: &Arc<Self>, ip: IpAddr, port: u16) -> Result<RaopSink, V2Fail> {
        let other = |e: io::Error| V2Fail::Other(e);
        let addr = SocketAddr::new(ip, port);
        let mut rtsp = Rtsp::connect_with(addr, &self.client_id, AP2_AGENT)
            .await
            .map_err(|e| other(self.fail(e)))?;
        let k = pair_transient(&mut rtsp)
            .await
            .map_err(|e| self.pair_fail(e))?;
        rtsp.upgrade(&control_keys(&k))
            .map_err(|e| self.step_fail(e))?;

        let (control, timing, audio) = bind_udp(addr).await.map_err(other)?;
        let timing_port = timing.local_addr().map_err(other)?.port();
        let control_port = control.local_addr().map_err(other)?.port();
        let body = setup_session_body(&self.device_id, &random_uuid(), timing_port);
        let resp = rtsp
            .setup_plist(&body)
            .await
            .map_err(|e| self.step_fail(e))?;
        let event_port = parse_event_port(&resp.body).ok_or_else(|| {
            self.step_fail(RtspError::Bad("SETUP reply has no event port".into()))
        })?;
        let mut events = EventGuard(None);
        match timeout(COMMAND_TIMEOUT, TcpStream::connect((ip, event_port))).await {
            Ok(Ok(stream)) => events.0 = Some(tokio::spawn(serve_events(stream, k))),
            Ok(Err(e)) => tracing::warn!("AirPlay {}: no event connection: {e}", self.address),
            Err(_) => tracing::warn!("AirPlay {}: the event connection timed out", self.address),
        }

        let shk: [u8; 32] = rand::random();
        let body = setup_stream_body(
            &shk,
            control_port,
            rtsp.session_id(),
            self.cfg.latency_frames(),
        );
        let resp = rtsp
            .setup_plist(&body)
            .await
            .map_err(|e| self.step_fail(e))?;
        let (data, remote_control) = parse_stream_ports(&resp.body).ok_or_else(|| {
            self.step_fail(RtspError::Bad("SETUP reply has no stream ports".into()))
        })?;
        let ports = Ports {
            server: data,
            control: remote_control,
            timing: 0,
        };

        rtsp.record_ap2().await.map_err(|e| self.step_fail(e))?;
        let volume = *self.volume.borrow();
        if let Some(v) = volume {
            rtsp.set_volume(volume_db(v.level, v.muted))
                .await
                .map_err(|e| other(self.fail(e)))?;
        }
        Ok(self.start(Parts {
            v2: true,
            ip,
            rtsp,
            ports,
            control,
            timing,
            audio,
            payload: Payload::Seal(AudioSeal::new(&shk)),
            seq: rand::random(),
            ts: rand::random(),
            ssrc: rand::random(),
            volume,
            extra: events.0.take().into_iter().collect(),
        }))
    }

    /// Registers the session, starts its tasks and builds the sink.
    fn start(self: &Arc<Self>, p: Parts) -> RaopSink {
        let history: History = Arc::default();
        let mut udp = p.extra;
        udp.push(tokio::spawn(timing_task(p.timing, p.ip)));
        udp.push(tokio::spawn(control_task(
            p.control.clone(),
            history.clone(),
            p.ip,
        )));
        let (cmds, rx) = mpsc::channel(8);
        let dead = Arc::new(AtomicBool::new(false));
        let id = self.next_session.fetch_add(1, Ordering::Relaxed);
        *self.session.lock().unwrap() = Some(Session {
            id,
            cmds: cmds.downgrade(),
        });
        self.closed.send_replace(false);
        tokio::spawn(run_session(
            self.clone(),
            id,
            p.rtsp,
            rx,
            udp,
            dead.clone(),
            p.v2,
        ));
        // `set_volume` may have run after we read the level above and before
        // the session was registered: it found no session and only stored the
        // level. Send it now, without waiting for the answer.
        let latest = *self.volume.borrow();
        if latest != p.volume
            && let Some(v) = latest
        {
            let (reply, _) = oneshot::channel();
            cmds.try_send(Cmd::Volume {
                db: volume_db(v.level, v.muted),
                reply,
            })
            .ok();
        }
        tracing::info!(
            "AirPlay: connected to {} over AirPlay {}",
            self.address,
            if p.v2 { 2 } else { 1 }
        );

        RaopSink {
            cfg: self.cfg,
            remote: p.ip,
            ports: p.ports,
            audio: p.audio,
            control: p.control,
            history,
            cmds,
            dead,
            payload: p.payload,
            resampler: Resampler::new(),
            pending: Vec::new(),
            seq: p.seq,
            ts: p.ts,
            ssrc: p.ssrc,
            anchor: None,
            last_sync: None,
        }
    }
}

/// Binds the control, timing and audio sockets for a speaker at `addr`.
async fn bind_udp(
    addr: SocketAddr,
) -> io::Result<(Arc<UdpSocket>, Arc<UdpSocket>, Arc<UdpSocket>)> {
    let bind = if addr.is_ipv6() {
        "[::]:0"
    } else {
        "0.0.0.0:0"
    };
    Ok((
        Arc::new(UdpSocket::bind(bind).await?),
        Arc::new(UdpSocket::bind(bind).await?),
        Arc::new(UdpSocket::bind(bind).await?),
    ))
}

async fn timing_task(sock: Arc<UdpSocket>, remote: IpAddr) {
    let mut buf = [0u8; 128];
    while let Ok((n, from)) = sock.recv_from(&mut buf).await {
        if from.ip() != remote {
            continue;
        }
        let received = Ntp::now();
        if let Some(reply) = timing_reply(&buf[..n], received, Ntp::now()) {
            sock.send_to(&reply, from).await.ok();
        }
    }
}

async fn control_task(sock: Arc<UdpSocket>, history: History, remote: IpAddr) {
    let mut buf = [0u8; 128];
    while let Ok((n, from)) = sock.recv_from(&mut buf).await {
        if from.ip() != remote {
            continue;
        }
        let Some((first, count)) = parse_resend(&buf[..n]) else {
            continue;
        };
        for i in 0..count.min(HISTORY as u16) {
            let want = first.wrapping_add(i);
            let packet = history
                .lock()
                .unwrap()
                .iter()
                .find(|(s, _)| *s == want)
                .map(|(_, p)| resend_reply(p));
            if let Some(p) = packet {
                sock.send_to(&p, from).await.ok();
            }
        }
    }
}

/// A 453 or another 4xx in mid-session means the speaker now belongs to
/// someone else: pause the player, like the takeover path. Other errors
/// just end the session and the writer retries.
fn lost_to_other(shared: &Shared, dead: &AtomicBool, e: &RtspError) {
    if matches!(e.kind(), Failure::Busy | Failure::Refused) {
        tracing::warn!("another sender took the AirPlay speaker {}", shared.address);
        dead.store(true, Ordering::Relaxed);
        (shared.external)(External::Pause);
    }
}

/// Owns the RTSP connection until the session ends.
async fn run_session(
    shared: Arc<Shared>,
    id: u64,
    mut rtsp: Rtsp,
    mut rx: mpsc::Receiver<Cmd>,
    udp: Vec<JoinHandle<()>>,
    dead: Arc<AtomicBool>,
    v2: bool,
) {
    let target = shared.address.clone();
    let period = if v2 {
        shared.cfg.feedback
    } else {
        shared.cfg.keepalive
    };
    let mut keepalive = interval_at(Instant::now() + period, period);
    keepalive.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut keepalive_on = true;
    loop {
        tokio::select! {
            cmd = rx.recv() => match cmd {
                None => {
                    // The sink was dropped: leave politely.
                    dead.store(true, Ordering::Relaxed);
                    if v2 {
                        timeout(TEARDOWN_TIMEOUT, rtsp.teardown_ap2()).await.ok();
                    } else {
                        timeout(TEARDOWN_TIMEOUT, rtsp.teardown()).await.ok();
                    }
                    tracing::info!("AirPlay: closed {target}");
                    break;
                }
                Some(Cmd::Flush { seq, ts, reply }) => {
                    let res = rtsp.flush(seq, ts).await.map_err(|e| {
                        tracing::warn!("AirPlay {target}: FLUSH failed: {e}");
                        lost_to_other(&shared, &dead, &e);
                    });
                    let failed = res.is_err();
                    reply.send(res).ok();
                    if failed {
                        break;
                    }
                }
                Some(Cmd::Volume { db, reply }) => {
                    let res = rtsp.set_volume(db).await.map_err(|e| {
                        tracing::warn!("AirPlay {target}: SET_PARAMETER failed: {e}");
                        lost_to_other(&shared, &dead, &e);
                    });
                    let failed = res.is_err();
                    reply.send(res).ok();
                    if failed {
                        break;
                    }
                }
            },
            _ = keepalive.tick(), if keepalive_on => {
                let res = if v2 { rtsp.feedback().await } else { rtsp.options().await };
                match res {
                    Ok(()) => {}
                    // Some speakers don't know `/feedback`: stop sending it and
                    // keep the session. 453 still means another sender took over.
                    Err(RtspError::Status(code, _)) if v2 && code != 453 => {
                        tracing::debug!("AirPlay {target}: /feedback answered {code}, not sending it again");
                        keepalive_on = false;
                    }
                    Err(e) => {
                        tracing::warn!("AirPlay {target}: keepalive failed: {e}");
                        lost_to_other(&shared, &dead, &e);
                        break;
                    }
                }
            }
            _ = rtsp.closed() => {
                tracing::warn!("another sender took the AirPlay speaker {target}");
                dead.store(true, Ordering::Relaxed);
                (shared.external)(External::Pause);
                break;
            }
        }
    }
    dead.store(true, Ordering::Relaxed);
    for t in udp {
        t.abort();
    }
    let mut session = shared.session.lock().unwrap();
    if session.as_ref().is_some_and(|s| s.id == id) {
        *session = None;
        shared.closed.send_replace(true);
    }
}

/// `anchor`: the wall-clock time of `ts0`, and the frames sent since.
struct Anchor {
    at: Instant,
    ts0: u32,
    frames: u64,
}

/// How audio payloads are protected on the way out.
enum Payload {
    /// AirPlay 1: AES for speakers that need it, else clear.
    Aes(Option<Cipher>),
    /// AirPlay 2: every packet sealed with the stream key.
    Seal(AudioSeal),
}

pub struct RaopSink {
    cfg: RaopConfig,
    remote: IpAddr,
    ports: Ports,
    audio: Arc<UdpSocket>,
    control: Arc<UdpSocket>,
    history: History,
    cmds: mpsc::Sender<Cmd>,
    dead: Arc<AtomicBool>,
    payload: Payload,
    resampler: Resampler,
    /// Resampled interleaved stereo not yet filling a packet.
    pending: Vec<i16>,
    /// Of the next packet.
    seq: u16,
    ts: u32,
    ssrc: u32,
    anchor: Option<Anchor>,
    last_sync: Option<Instant>,
}

fn aborted() -> io::Error {
    io::Error::new(io::ErrorKind::ConnectionAborted, "AirPlay session closed")
}

impl RaopSink {
    async fn rtsp_flush(&self, seq: u16, ts: u32) -> io::Result<()> {
        let (reply, rx) = oneshot::channel();
        self.cmds
            .send(Cmd::Flush { seq, ts, reply })
            .await
            .map_err(|_| aborted())?;
        match timeout(COMMAND_TIMEOUT + Duration::from_secs(1), rx).await {
            Ok(Ok(Ok(()))) => Ok(()),
            Ok(Ok(Err(()))) => Err(io::Error::other("AirPlay FLUSH failed")),
            Ok(Err(_)) => Err(aborted()),
            Err(_) => Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "AirPlay FLUSH timed out",
            )),
        }
    }

    fn sync(&self, first: bool, anchor: &Anchor, now: Instant) -> [u8; 20] {
        let elapsed = now.saturating_duration_since(anchor.at).as_nanos();
        let frames = (elapsed * u128::from(SAMPLE_RATE) / 1_000_000_000) as u64;
        let now_ts = anchor.ts0.wrapping_add(frames as u32);
        sync_packet(first, now_ts, self.cfg.latency_frames(), Ntp::now())
    }

    async fn send_packet(&mut self, frame: &[i16]) -> io::Result<()> {
        let mut payload = alac_raw(frame);
        let now = Instant::now();
        let mut reanchor = self.anchor.is_none();
        if let Some(a) = &self.anchor {
            let due =
                a.at + Duration::from_nanos(a.frames * 1_000_000_000 / u64::from(SAMPLE_RATE));
            if now.saturating_duration_since(due) > self.cfg.reanchor_after {
                tracing::debug!(
                    "AirPlay: {:?} behind schedule, re-anchoring with FLUSH",
                    now.saturating_duration_since(due)
                );
                self.rtsp_flush(self.seq, self.ts).await?;
                reanchor = true;
            }
        }
        let mut marker = false;
        if reanchor {
            let anchor = Anchor {
                at: now,
                ts0: self.ts,
                frames: 0,
            };
            let sync = self.sync(true, &anchor, now);
            self.control
                .send_to(&sync, (self.remote, self.ports.control))
                .await?;
            self.anchor = Some(anchor);
            self.last_sync = Some(now);
            marker = true;
        } else if self
            .last_sync
            .is_none_or(|t| now.saturating_duration_since(t) >= SYNC_EVERY)
        {
            let anchor = self.anchor.as_ref().expect("anchored");
            let sync = self.sync(false, anchor, now);
            self.control
                .send_to(&sync, (self.remote, self.ports.control))
                .await?;
            self.last_sync = Some(now);
        }

        let packet = match &mut self.payload {
            Payload::Aes(cipher) => {
                if let Some(c) = cipher {
                    c.encrypt(&mut payload);
                }
                audio_packet(marker, self.seq, self.ts, self.ssrc, &payload)
            }
            Payload::Seal(seal) => {
                let header = rtp_header(marker, self.seq, self.ts, self.ssrc);
                seal.seal(&header, &payload)
            }
        };
        self.audio
            .send_to(&packet, (self.remote, self.ports.server))
            .await?;
        {
            let mut h = self.history.lock().unwrap();
            h.push_back((self.seq, packet));
            if h.len() > HISTORY {
                h.pop_front();
            }
        }
        if let Some(a) = &mut self.anchor {
            a.frames += FRAMES_PER_PACKET as u64;
        }
        self.seq = self.seq.wrapping_add(1);
        self.ts = self.ts.wrapping_add(FRAMES_PER_PACKET as u32);
        Ok(())
    }
}

#[async_trait]
impl PcmSink for RaopSink {
    async fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        if self.dead.load(Ordering::Relaxed) {
            return Err(aborted());
        }
        let mut pending = std::mem::take(&mut self.pending);
        self.resampler.process(bytes, &mut pending);
        let per_packet = FRAMES_PER_PACKET * 2;
        let mut used = 0;
        let mut result = Ok(());
        while pending.len() - used >= per_packet {
            let frame = &pending[used..used + per_packet];
            used += per_packet;
            if let Err(e) = self.send_packet(frame).await {
                result = Err(e);
                break;
            }
        }
        pending.drain(..used);
        self.pending = pending;
        result
    }

    async fn flush(&mut self) -> io::Result<()> {
        if self.dead.load(Ordering::Relaxed) {
            return Err(aborted());
        }
        self.rtsp_flush(self.seq, self.ts).await?;
        self.pending.clear();
        self.resampler.reset();
        self.anchor = None;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::super::fake::FakeReceiver;
    use super::super::fake2::{Ap2Opts, FakeAp2};
    use super::super::packet::alac_raw_decode;
    use super::*;
    use crate::output::discovery::{AirplayDevice, Found};

    fn cfg() -> RaopConfig {
        RaopConfig {
            latency: Duration::from_secs(2),
            keepalive: Duration::from_secs(15),
            feedback: Duration::from_secs(2),
            reanchor_after: Duration::from_secs(1),
        }
    }

    type Pauses = Arc<Mutex<Vec<External>>>;

    fn connector_for(
        address: String,
        discovery: Discovery,
        cfg: RaopConfig,
    ) -> (Arc<RaopConnector>, Pauses) {
        let seen: Pauses = Arc::default();
        let s = seen.clone();
        let external: Arc<dyn Fn(External) + Send + Sync> =
            Arc::new(move |e| s.lock().unwrap().push(e));
        (RaopConnector::new(address, discovery, cfg, external), seen)
    }

    fn connector(fake: &FakeReceiver, cfg: RaopConfig) -> (Arc<RaopConnector>, Pauses) {
        connector_for(fake.addr.to_string(), Discovery::none(), cfg)
    }

    async fn connect(c: &RaopConnector) -> Box<dyn PcmSink> {
        c.connect().await.expect("connect")
    }

    /// 48 kHz stereo s16le sine, `frames` long, starting at frame `from`.
    fn sine(hz: f64, from: usize, frames: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(frames * 4);
        for i in from..from + frames {
            let v =
                (10_000.0 * (2.0 * std::f64::consts::PI * hz * i as f64 / 48_000.0).sin()) as i16;
            out.extend_from_slice(&v.to_le_bytes());
            out.extend_from_slice(&v.to_le_bytes());
        }
        out
    }

    async fn wait_for(what: &str, within: Duration, cond: impl Fn() -> bool) {
        let deadline = Instant::now() + within;
        while !cond() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    fn reply_value(req: &crate::output::airplay::fake::Req) -> String {
        String::from_utf8(req.body.clone()).unwrap()
    }

    /// Writes `ms` of sine in 20 ms chunks, yielding after each one. `#[tokio::test]` is
    /// single-threaded, so without the yield the fake receiver only runs after the whole burst:
    /// ~125 packets for 1 s, more than a Linux UDP receive buffer (212 992 B) holds, and CI
    /// dropped the rest (it saw 92).
    async fn write_sine(sink: &mut Box<dyn PcmSink>, ms: usize) {
        for i in 0..ms / 20 {
            sink.write(&sine(1000.0, i * 960, 960)).await.unwrap();
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test]
    async fn connect_handshake_order() {
        let fake = FakeReceiver::start(HashMap::new()).await;
        let (c, _) = connector(&fake, cfg());
        assert!(*c.closed().borrow(), "closed before any connect");
        let _sink = connect(&c).await;
        assert_eq!(
            fake.methods(),
            ["OPTIONS", "ANNOUNCE", "SETUP", "RECORD", "SET_PARAMETER"]
        );
        let reqs = fake.requests();
        assert_eq!(reply_value(&reqs[4]), "volume: -15.000000\r\n");
        let announce = reply_value(&reqs[1]);
        assert!(!announce.contains("rsaaeskey"), "{announce}");
        assert!(reqs[3].h("RTP-Info").unwrap().starts_with("seq="));
        assert!(!*c.closed().borrow());
        assert_eq!(c.volume().borrow().unwrap().level, 0.5);
    }

    #[tokio::test]
    async fn streams_resampled_pcm() {
        let fake = FakeReceiver::start(HashMap::new()).await;
        let (c, _) = connector(&fake, cfg());
        let mut sink = connect(&c).await;
        write_sine(&mut sink, 1000).await;
        // Wait for the packets instead of a fixed pause: a slow CI runner had only 92 of them after
        // 200 ms. The short pause after lets any extra packet land, so the upper bound still means something.
        wait_for("1 s of packets", Duration::from_secs(3), || {
            fake.packets().len() >= 124
        })
        .await;
        tokio::time::sleep(Duration::from_millis(50)).await;

        let packets = fake.packets();
        assert!(
            (124..=126).contains(&packets.len()),
            "{} packets",
            packets.len()
        );
        assert!(packets[0].0, "first packet has the marker");
        assert!(packets[1..].iter().all(|p| !p.0), "only the first");
        for w in packets.windows(2) {
            assert_eq!(w[1].1, w[0].1.wrapping_add(1), "seq contiguous");
            assert_eq!(w[1].2, w[0].2.wrapping_add(352), "ts steps of 352");
        }
        let pcm = fake.pcm();
        assert_eq!(pcm.len(), packets.len() * 704);
        let left: Vec<i16> = pcm.iter().step_by(2).copied().collect();
        let mut crossings = 0;
        let mut sign = 0i8;
        for v in &left {
            let s = match v {
                0 => continue,
                v if *v > 0 => 1,
                _ => -1,
            };
            if sign != 0 && s != sign {
                crossings += 1;
            }
            sign = s;
        }
        let secs = left.len() as f64 / 44_100.0;
        let hz = f64::from(crossings) / 2.0 / secs;
        assert!((hz - 1000.0).abs() <= 10.0, "{hz:.1} Hz");
    }

    #[tokio::test]
    async fn sends_sync_packets() {
        let fake = FakeReceiver::start(HashMap::new()).await;
        let (c, _) = connector(&fake, cfg());
        let mut sink = connect(&c).await;
        let start = Instant::now();
        // 1.3 s of audio in real time.
        for i in 0..65 {
            sink.write(&sine(1000.0, i * 960, 960)).await.unwrap();
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(start.elapsed() < Duration::from_secs(3));
        tokio::time::sleep(Duration::from_millis(100)).await;
        let syncs = fake.syncs();
        let first_ts = fake.packets()[0].2;
        assert_eq!(syncs[0].0, 0x90);
        assert_eq!(syncs[0].2, first_ts, "now_ts is the first packet's ts");
        assert_eq!(
            syncs[0].1,
            first_ts.wrapping_sub(88_200),
            "ts_now - latency"
        );
        let second = syncs.get(1).expect("a second sync within 1.2 s");
        assert_eq!(second.0, 0x80);
        let advanced = second.2.wrapping_sub(first_ts);
        assert!(
            (44_100..=44_100 + 8_000).contains(&advanced),
            "{advanced} frames since the anchor"
        );
    }

    #[tokio::test]
    async fn answers_timing_requests() {
        let fake = FakeReceiver::start(HashMap::new()).await;
        let (c, _) = connector(&fake, cfg());
        let _sink = connect(&c).await;
        let reply = fake.ask_timing().await.expect("timing reply");
        assert_eq!(&reply[..4], &[0x80, 0xd3, 0x00, 0x07]);
        assert_eq!(
            &reply[8..16],
            &[1, 2, 3, 4, 5, 6, 7, 8],
            "echoes the origin"
        );
        assert_ne!(&reply[16..24], &[0u8; 8], "receive time");
        assert_ne!(&reply[24..32], &[0u8; 8], "send time");
    }

    #[tokio::test]
    async fn answers_resend_requests() {
        let fake = FakeReceiver::start(HashMap::new()).await;
        let (c, _) = connector(&fake, cfg());
        let mut sink = connect(&c).await;
        write_sine(&mut sink, 200).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        let packets = fake.packets();
        assert!(packets.len() >= 4);
        let (_, seq, ts, payload) = packets[3].clone();
        let replies = fake.ask_resend(seq, 1).await;
        assert_eq!(replies.len(), 1);
        assert_eq!(&replies[0][..4], &[0x80, 0xd6, 0, 1]);
        let original = audio_packet(
            false,
            seq,
            ts,
            u32::from_be_bytes(replies[0][12..16].try_into().unwrap()),
            &payload,
        );
        assert_eq!(&replies[0][4..], original.as_slice());
        // Two in a row, and one that was never sent.
        assert_eq!(fake.ask_resend(packets[0].1, 2).await.len(), 2);
        assert!(fake.ask_resend(seq.wrapping_add(5_000), 1).await.is_empty());
    }

    #[tokio::test]
    async fn encrypted_when_device_needs_it() {
        let fake = FakeReceiver::start(HashMap::new()).await;
        let (discovery, found) = Discovery::manual();
        found.send_replace(Found {
            airplay: vec![AirplayDevice {
                id: "0A1B2C3D4E5F".into(),
                name: "Kitchen".into(),
                model: None,
                ip: fake.addr.ip(),
                raop_port: Some(fake.addr.port()),
                ap2_port: None,
                encrypt: true,
            }],
            ..Found::default()
        });
        let (c, _) = connector_for("0A1B2C3D4E5F".into(), discovery, cfg());
        let mut sink = connect(&c).await;
        let input = sine(1000.0, 0, 960);
        sink.write(&input).await.unwrap();
        sink.write(&sine(1000.0, 960, 960)).await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;

        let announce = reply_value(&fake.requests()[1]);
        let key = announce
            .lines()
            .find_map(|l| l.strip_prefix("a=rsaaeskey:"))
            .expect("rsaaeskey");
        use base64::Engine;
        let key = base64::engine::general_purpose::STANDARD_NO_PAD
            .decode(key)
            .unwrap();
        assert_eq!(key.len(), 256);
        assert!(announce.contains("a=aesiv:"));

        let mut samples = Vec::new();
        Resampler::new().process(&input, &mut samples);
        let plain = alac_raw(&samples[..704]);
        let payload = &fake.packets()[0].3;
        assert_eq!(payload.len(), plain.len());
        assert_ne!(payload[..16], plain[..16], "first block is encrypted");
        let tail = plain.len() - plain.len() % 16;
        assert_eq!(payload[tail..], plain[tail..], "the short tail stays clear");
        assert!(
            alac_raw_decode(payload).is_none()
                || alac_raw_decode(payload).unwrap() != samples[..704]
        );
    }

    #[tokio::test]
    async fn flush_sends_rtsp_flush_and_reanchors() {
        let fake = FakeReceiver::start(HashMap::new()).await;
        let (c, _) = connector(&fake, cfg());
        let mut sink = connect(&c).await;
        write_sine(&mut sink, 200).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        let last = fake.packets().last().unwrap().clone();
        let (next_seq, next_ts) = (last.1.wrapping_add(1), last.2.wrapping_add(352));

        sink.flush().await.unwrap();
        let reqs = fake.requests();
        let flush = reqs.iter().find(|r| r.method == "FLUSH").expect("FLUSH");
        assert_eq!(
            flush.h("RTP-Info"),
            Some(format!("seq={next_seq};rtptime={next_ts}").as_str())
        );

        let before = fake.packets().len();
        let syncs_before = fake.syncs().len();
        write_sine(&mut sink, 100).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        let packets = fake.packets();
        let after = &packets[before..];
        assert!(after[0].0, "marker after FLUSH");
        assert_eq!(after[0].1, next_seq, "seq continues");
        assert_eq!(after[0].2, next_ts, "ts continues");
        assert!(after[1..].iter().all(|p| !p.0));
        let syncs = fake.syncs();
        assert_eq!(syncs[syncs_before].0, 0x90, "a first-sync follows");
        assert_eq!(syncs[syncs_before].2, next_ts);
    }

    #[tokio::test]
    async fn late_write_reanchors_with_flush() {
        let fake = FakeReceiver::start(HashMap::new()).await;
        let (c, _) = connector(&fake, cfg());
        let mut sink = connect(&c).await;
        write_sine(&mut sink, 100).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!fake.methods().contains(&"FLUSH".to_string()));
        let before = fake.packets().len();
        tokio::time::sleep(Duration::from_millis(1_200)).await;
        write_sine(&mut sink, 100).await;
        tokio::time::sleep(Duration::from_millis(100)).await;

        assert_eq!(fake.methods().iter().filter(|m| *m == "FLUSH").count(), 1);
        let packets = fake.packets();
        assert!(packets[before].0, "marker on the first late packet");
        assert!(packets[before + 1..].iter().all(|p| !p.0));
    }

    #[tokio::test]
    async fn drop_sends_teardown_and_closes() {
        let fake = FakeReceiver::start(HashMap::new()).await;
        let (c, _) = connector(&fake, cfg());
        let sink = connect(&c).await;
        let mut closed = c.closed();
        assert!(!*closed.borrow());
        drop(sink);
        timeout(Duration::from_secs(3), closed.wait_for(|c| *c))
            .await
            .expect("closed within 3 s")
            .unwrap();
        assert_eq!(fake.methods().last().unwrap(), "TEARDOWN");
    }

    #[tokio::test]
    async fn busy_receiver_pauses_player() {
        let fake = FakeReceiver::start(HashMap::from([("ANNOUNCE", 453)])).await;
        let (c, seen) = connector(&fake, cfg());
        assert!(c.connect().await.is_err());
        assert_eq!(*seen.lock().unwrap(), [External::Pause]);
        assert!(*c.closed().borrow());
    }

    #[tokio::test]
    async fn pairing_required_pauses_player() {
        let fake = FakeReceiver::start(HashMap::from([("ANNOUNCE", 470)])).await;
        let (c, seen) = connector(&fake, cfg());
        assert!(c.connect().await.is_err());
        assert_eq!(*seen.lock().unwrap(), [External::Pause]);
    }

    #[tokio::test]
    async fn server_error_retries_without_pause() {
        let fake = FakeReceiver::start(HashMap::from([("ANNOUNCE", 500)])).await;
        let (c, seen) = connector(&fake, cfg());
        assert!(c.connect().await.is_err());
        assert!(seen.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn unknown_target_is_not_found() {
        let (c, seen) = connector_for("no-such-speaker.invalid".into(), Discovery::none(), cfg());
        let e = c.connect().await.err().expect("error");
        assert_eq!(e.kind(), io::ErrorKind::NotFound);
        assert!(e.to_string().contains("hasn't been found on the network"));
        assert!(seen.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn takeover_closes_and_pauses() {
        let fake = FakeReceiver::start(HashMap::new()).await;
        let (c, seen) = connector(&fake, cfg());
        let mut sink = connect(&c).await;
        sink.write(&sine(1000.0, 0, 960)).await.unwrap();
        fake.close_rtsp();
        timeout(Duration::from_secs(1), async {
            loop {
                match sink.write(&sine(1000.0, 0, 960)).await {
                    Ok(()) => tokio::time::sleep(Duration::from_millis(20)).await,
                    Err(e) => return e,
                }
            }
        })
        .await
        .map(|e| assert_eq!(e.kind(), io::ErrorKind::ConnectionAborted))
        .expect("write fails within 1 s");
        assert_eq!(*seen.lock().unwrap(), [External::Pause]);
        assert!(*c.closed().borrow());
    }

    #[tokio::test]
    async fn keepalive_failure_drops_link_without_pause() {
        let fake = FakeReceiver::start_with(HashMap::new(), true).await;
        let mut short = cfg();
        short.keepalive = Duration::from_millis(300);
        let (c, seen) = connector(&fake, short);
        let mut sink = connect(&c).await;
        timeout(Duration::from_secs(4), async {
            loop {
                if sink.write(&sine(1000.0, 0, 960)).await.is_err() {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("write fails within 4 s");
        assert!(seen.lock().unwrap().is_empty());
        assert!(*c.closed().borrow());
    }

    #[tokio::test]
    async fn volume_set_live_and_offline() {
        let fake = FakeReceiver::start(HashMap::new()).await;
        let (c, _) = connector(&fake, cfg());
        let sink = connect(&c).await;
        c.set_volume(Some(0.75), None).await.unwrap();
        c.set_volume(None, Some(true)).await.unwrap();
        let params: Vec<String> = fake
            .requests()
            .iter()
            .filter(|r| r.method == "SET_PARAMETER")
            .map(reply_value)
            .collect();
        assert_eq!(
            params,
            [
                "volume: -15.000000\r\n",
                "volume: -7.500000\r\n",
                "volume: -144.000000\r\n"
            ]
        );
        assert_eq!(
            *c.volume().borrow(),
            Some(Volume {
                level: 0.75,
                muted: true
            })
        );

        let mut closed = c.closed();
        drop(sink);
        timeout(Duration::from_secs(3), closed.wait_for(|c| *c))
            .await
            .unwrap()
            .unwrap();
        c.set_volume(Some(0.2), Some(false)).await.unwrap();
        let _sink = connect(&c).await;
        let last = fake
            .requests()
            .iter()
            .filter(|r| r.method == "SET_PARAMETER")
            .map(reply_value)
            .next_back()
            .unwrap();
        assert_eq!(last, "volume: -24.000000\r\n");
    }

    #[tokio::test]
    async fn volume_after_session_ends_is_kept() {
        let fake = FakeReceiver::start(HashMap::new()).await;
        let (c, _) = connector(&fake, cfg());
        let _sink = connect(&c).await;
        // The speaker goes away mid-session.
        fake.close_rtsp();
        wait_for("session end", Duration::from_secs(2), || {
            *c.closed().borrow()
        })
        .await;
        // With no session the level is kept for the next connect.
        assert!(c.set_volume(Some(0.3), None).await.is_ok());
    }

    #[test]
    fn reanchor_threshold_scales_with_latency_config() {
        assert_eq!(
            RaopConfig::new(Duration::from_millis(500)).reanchor_after,
            Duration::from_millis(250)
        );
        assert_eq!(
            RaopConfig::new(Duration::from_secs(2)).reanchor_after,
            Duration::from_secs(1)
        );
    }

    #[tokio::test]
    async fn reanchor_threshold_scales_with_latency() {
        let fake = FakeReceiver::start(HashMap::new()).await;
        let (c, _) = connector(&fake, RaopConfig::new(Duration::from_millis(500)));
        let mut sink = connect(&c).await;
        write_sine(&mut sink, 100).await;
        tokio::time::sleep(Duration::from_millis(700)).await;
        let before = fake.packets().len();
        write_sine(&mut sink, 100).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(fake.methods().iter().filter(|m| *m == "FLUSH").count(), 1);
        assert!(fake.packets()[before].0, "marker on the late packet");
    }

    #[tokio::test]
    async fn udp_tasks_ignore_other_senders() {
        let mut req = [0u8; 32];
        req[..4].copy_from_slice(&[0x80, 0xd2, 0x00, 0x07]);
        for (remote, answered) in [("10.0.0.9", false), ("127.0.0.1", true)] {
            let sock = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
            let port = sock.local_addr().unwrap().port();
            let task = tokio::spawn(timing_task(sock, remote.parse().unwrap()));
            let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            client.send_to(&req, ("127.0.0.1", port)).await.unwrap();
            let mut buf = [0u8; 64];
            let got = timeout(Duration::from_millis(300), client.recv_from(&mut buf)).await;
            assert_eq!(got.is_ok(), answered, "remote {remote}");

            // The control task: a resend request from the wrong host.
            let sock = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
            let port = sock.local_addr().unwrap().port();
            let history: History = Arc::default();
            history
                .lock()
                .unwrap()
                .push_back((5, vec![0x80, 0x60, 0, 5, 0, 0, 0, 0, 0, 0, 0, 0]));
            let ctl = tokio::spawn(control_task(sock, history, remote.parse().unwrap()));
            let mut resend = vec![0x80, 0xd5, 0x00, 0x01];
            resend.extend_from_slice(&5u16.to_be_bytes());
            resend.extend_from_slice(&1u16.to_be_bytes());
            client.send_to(&resend, ("127.0.0.1", port)).await.unwrap();
            let got = timeout(Duration::from_millis(300), client.recv_from(&mut buf)).await;
            assert_eq!(got.is_ok(), answered, "control, remote {remote}");
            task.abort();
            ctl.abort();
        }
    }

    #[tokio::test]
    async fn keepalive_453_pauses_player() {
        let fake = FakeReceiver::start_late(HashMap::from([("OPTIONS", 453)])).await;
        let mut short = cfg();
        short.keepalive = Duration::from_millis(300);
        let (c, seen) = connector(&fake, short);
        let mut sink = connect(&c).await;
        timeout(Duration::from_secs(4), async {
            loop {
                if sink.write(&sine(1000.0, 0, 960)).await.is_err() {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("write fails within 4 s");
        assert_eq!(*seen.lock().unwrap(), [External::Pause]);
        assert!(*c.closed().borrow());
    }

    const AP2_ID: &str = "AABBCCDDEEFF";

    /// A discovered speaker with an AirPlay 2 port, and an AirPlay 1 port when `v1` is given.
    fn ap2_connector(
        fake: &FakeAp2,
        v1: Option<u16>,
        cfg: RaopConfig,
    ) -> (Arc<RaopConnector>, Pauses) {
        let (discovery, found) = Discovery::manual();
        found.send_replace(Found {
            airplay: vec![AirplayDevice {
                id: AP2_ID.into(),
                name: "Lounge".into(),
                model: None,
                ip: fake.addr().ip(),
                raop_port: v1,
                ap2_port: Some(fake.addr().port()),
                encrypt: false,
            }],
            ..Found::default()
        });
        connector_for(AP2_ID.into(), discovery, cfg)
    }

    async fn ap2_up(opts: Ap2Opts) -> (FakeAp2, Arc<RaopConnector>, Pauses) {
        let fake = FakeAp2::start(opts).await;
        let (c, seen) = ap2_connector(&fake, None, cfg());
        (fake, c, seen)
    }

    async fn write_until_error(sink: &mut Box<dyn PcmSink>) -> io::Error {
        timeout(Duration::from_secs(3), async {
            loop {
                match sink.write(&sine(1000.0, 0, 960)).await {
                    Ok(()) => tokio::time::sleep(Duration::from_millis(20)).await,
                    Err(e) => return e,
                }
            }
        })
        .await
        .expect("write fails within 3 s")
    }

    #[tokio::test]
    async fn ap2_plays_pcm() {
        let (fake, c, seen) = ap2_up(Ap2Opts::default()).await;
        let mut sink = connect(&c).await;
        assert_eq!(
            fake.methods(),
            [
                "POST /pair-setup",
                "POST /pair-setup",
                "SETUP",
                "SETUP",
                "RECORD",
                "SET_PARAMETER"
            ]
        );
        let mut want = Vec::new();
        let mut rs = Resampler::new();
        for i in 0..50 {
            let chunk = sine(440.0, i * 960, 960);
            rs.process(&chunk, &mut want);
            sink.write(&chunk).await.unwrap();
            tokio::task::yield_now().await;
        }
        wait_for("1 s of packets", Duration::from_secs(3), || {
            fake.packets().len() >= 124
        })
        .await;
        let pcm = fake.pcm();
        assert_eq!(pcm.len(), fake.packets().len() * 704);
        assert_eq!(
            pcm[..],
            want[..pcm.len()],
            "decrypted PCM is the resampled input"
        );
        assert!(fake.packets()[0].0, "marker on the first packet");
        wait_for("event reply", Duration::from_secs(2), || {
            fake.event_reply().is_some()
        })
        .await;
        assert_eq!(fake.event_reply(), Some(200));
        let syncs = fake.syncs();
        assert_eq!(syncs[0].0, 0x90, "a first sync goes out in the clear");
        assert!(seen.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn ap2_flush_on_skip() {
        let (fake, c, _) = ap2_up(Ap2Opts::default()).await;
        let mut sink = connect(&c).await;
        write_sine(&mut sink, 200).await;
        wait_for("packets", Duration::from_secs(3), || {
            fake.packets().len() >= 9
        })
        .await;
        sink.flush().await.unwrap();
        let reqs = fake.requests();
        let flush = reqs.iter().find(|r| r.method == "FLUSH").expect("FLUSH");
        let info = flush.h("RTP-Info").expect("RTP-Info").to_string();
        let (seq, ts) = info
            .strip_prefix("seq=")
            .and_then(|s| s.split_once(";rtptime="))
            .map(|(a, b)| (a.parse::<u16>().unwrap(), b.parse::<u32>().unwrap()))
            .expect("seq and rtptime");
        write_sine(&mut sink, 100).await;
        // UDP may lag the FLUSH, so look for the packet the FLUSH announced.
        wait_for(
            "the first packet after the flush",
            Duration::from_secs(3),
            || fake.packets().iter().any(|p| p.1 == seq),
        )
        .await;
        let first = fake.packets().into_iter().find(|p| p.1 == seq).unwrap();
        assert!(first.0, "marker after FLUSH");
        assert_eq!(first.2, ts, "ts continues");
    }

    #[tokio::test]
    async fn ap2_volume() {
        let (fake, c, _) = ap2_up(Ap2Opts::default()).await;
        let _sink = connect(&c).await;
        c.set_volume(Some(0.75), None).await.unwrap();
        c.set_volume(None, Some(true)).await.unwrap();
        let params: Vec<String> = fake
            .requests()
            .iter()
            .filter(|r| r.method == "SET_PARAMETER")
            .map(|r| String::from_utf8(r.body.clone()).unwrap())
            .collect();
        assert_eq!(
            params,
            [
                "volume: -15.000000\r\n",
                "volume: -7.500000\r\n",
                "volume: -144.000000\r\n"
            ]
        );
    }

    #[tokio::test]
    async fn ap2_feedback_keepalive() {
        let fake = FakeAp2::start(Ap2Opts::default()).await;
        let mut short = cfg();
        short.feedback = Duration::from_millis(150);
        let (c, seen) = ap2_connector(&fake, None, short);
        let _sink = connect(&c).await;
        wait_for("two feedback posts", Duration::from_secs(4), || {
            fake.methods()
                .iter()
                .filter(|m| *m == "POST /feedback")
                .count()
                >= 2
        })
        .await;
        assert!(
            !fake.methods().contains(&"OPTIONS".to_string()),
            "no OPTIONS on AirPlay 2"
        );
        assert!(seen.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn ap2_feedback_unsupported_stops_keepalive_and_keeps_session() {
        for status in [404, 501] {
            let fake = FakeAp2::start(Ap2Opts {
                feedback_status: status,
                ..Ap2Opts::default()
            })
            .await;
            let mut short = cfg();
            short.feedback = Duration::from_millis(100);
            let (c, seen) = ap2_connector(&fake, None, short);
            let _sink = connect(&c).await;
            tokio::time::sleep(Duration::from_millis(700)).await;
            let posts = fake
                .methods()
                .iter()
                .filter(|m| *m == "POST /feedback")
                .count();
            assert_eq!(posts, 1, "{status}: one try, then no more /feedback");
            assert!(seen.lock().unwrap().is_empty(), "{status}: no pause");
            assert!(!*c.closed().borrow(), "{status}: the session stays up");
        }
    }

    #[tokio::test]
    async fn ap2_feedback_busy_pauses() {
        let fake = FakeAp2::start(Ap2Opts {
            feedback_status: 453,
            ..Ap2Opts::default()
        })
        .await;
        let mut short = cfg();
        short.feedback = Duration::from_millis(100);
        let (c, seen) = ap2_connector(&fake, None, short);
        let _sink = connect(&c).await;
        wait_for("a pause", Duration::from_secs(3), || {
            !seen.lock().unwrap().is_empty()
        })
        .await;
    }

    #[tokio::test]
    async fn ap2_teardown_on_drop() {
        let (fake, c, _) = ap2_up(Ap2Opts::default()).await;
        let sink = connect(&c).await;
        let mut closed = c.closed();
        drop(sink);
        timeout(Duration::from_secs(3), closed.wait_for(|c| *c))
            .await
            .expect("closed within 3 s")
            .unwrap();
        let reqs = fake.requests();
        let last = reqs.last().unwrap();
        assert_eq!(last.method, "TEARDOWN");
        let body = plist::from_bytes::<plist::Value>(&last.body).expect("a plist body");
        assert!(body.as_dictionary().unwrap().is_empty());
    }

    #[tokio::test]
    async fn ap2_control_close_pauses_and_no_reconnect() {
        let (fake, c, seen) = ap2_up(Ap2Opts::default()).await;
        let mut sink = connect(&c).await;
        sink.write(&sine(1000.0, 0, 960)).await.unwrap();
        fake.close_control();
        let e = write_until_error(&mut sink).await;
        assert_eq!(e.kind(), io::ErrorKind::ConnectionAborted);
        assert_eq!(*seen.lock().unwrap(), [External::Pause]);
        assert!(*c.closed().borrow());
        let count = fake.methods().len();
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(fake.methods().len(), count, "the sink does not reconnect");
    }

    #[tokio::test]
    async fn ap2_470_falls_back_to_v1() {
        let fake2 = FakeAp2::start(Ap2Opts {
            pair_status: 470,
            ..Ap2Opts::default()
        })
        .await;
        let v1 = FakeReceiver::start(HashMap::new()).await;
        let (c, seen) = ap2_connector(&fake2, Some(v1.addr.port()), cfg());
        let mut sink = connect(&c).await;
        assert_eq!(fake2.methods(), ["POST /pair-setup"]);
        write_sine(&mut sink, 200).await;
        wait_for(
            "audio on the AirPlay 1 fake",
            Duration::from_secs(3),
            || v1.packets().len() >= 8,
        )
        .await;
        assert_eq!(v1.methods()[0], "OPTIONS");
        assert!(seen.lock().unwrap().is_empty());

        let mut closed = c.closed();
        drop(sink);
        timeout(Duration::from_secs(3), closed.wait_for(|c| *c))
            .await
            .unwrap()
            .unwrap();
        let _again = connect(&c).await;
        assert_eq!(
            fake2.methods(),
            ["POST /pair-setup"],
            "the second connect goes straight to AirPlay 1"
        );
        assert_eq!(v1.methods().iter().filter(|m| *m == "ANNOUNCE").count(), 2);
    }

    #[tokio::test]
    async fn ap2_setup_refusal_falls_back_to_v1() {
        let fake2 = FakeAp2::start(Ap2Opts {
            setup_status: 403,
            ..Ap2Opts::default()
        })
        .await;
        let v1 = FakeReceiver::start(HashMap::new()).await;
        let (c, seen) = ap2_connector(&fake2, Some(v1.addr.port()), cfg());
        let _sink = connect(&c).await;
        assert_eq!(v1.methods()[0], "OPTIONS");
        assert!(seen.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn ap2_server_error_falls_back_to_v1() {
        for opts in [
            Ap2Opts {
                setup_status: 500,
                ..Ap2Opts::default()
            },
            Ap2Opts {
                stream_status: 500,
                ..Ap2Opts::default()
            },
            Ap2Opts {
                no_event_port: true,
                ..Ap2Opts::default()
            },
        ] {
            let fake2 = FakeAp2::start(opts).await;
            let v1 = FakeReceiver::start(HashMap::new()).await;
            let (c, seen) = ap2_connector(&fake2, Some(v1.addr.port()), cfg());
            let _sink = connect(&c).await;
            assert_eq!(v1.methods()[0], "OPTIONS", "{opts:?}");
            assert!(
                !c.shared.v1_only.load(Ordering::Relaxed),
                "a hiccup is not remembered: {opts:?}"
            );
            assert!(seen.lock().unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn ap2_server_error_without_v1_retries_without_pause() {
        for opts in [
            Ap2Opts {
                setup_status: 500,
                ..Ap2Opts::default()
            },
            Ap2Opts {
                no_event_port: true,
                ..Ap2Opts::default()
            },
        ] {
            let (_fake, c, seen) = ap2_up(opts).await;
            assert!(c.connect().await.is_err());
            assert!(seen.lock().unwrap().is_empty(), "{opts:?}");
        }
    }

    #[tokio::test]
    async fn ap2_failed_handshake_closes_the_event_connection() {
        let (fake, c, _) = ap2_up(Ap2Opts {
            stream_status: 500,
            ..Ap2Opts::default()
        })
        .await;
        assert!(c.connect().await.is_err());
        wait_for(
            "the event connection to close",
            Duration::from_secs(2),
            || fake.event_closed(),
        )
        .await;
    }

    #[tokio::test]
    async fn ap2_pairing_error_item_without_v1_pauses_with_refusal() {
        let (_fake, c, seen) = ap2_up(Ap2Opts {
            pair_tlv_error: true,
            ..Ap2Opts::default()
        })
        .await;
        let e = c.connect().await.err().expect("error");
        assert!(e.to_string().contains("refused Pinson"), "{e}");
        assert_eq!(*seen.lock().unwrap(), [External::Pause]);
    }

    #[tokio::test]
    async fn ap2_470_without_v1_pauses_with_message() {
        let (fake, c, seen) = ap2_up(Ap2Opts {
            pair_status: 470,
            ..Ap2Opts::default()
        })
        .await;
        let e = c.connect().await.err().expect("error");
        assert!(e.to_string().contains("asks for a code"), "{e}");
        assert_eq!(*seen.lock().unwrap(), [External::Pause]);
        assert_eq!(fake.methods(), ["POST /pair-setup"]);
        assert!(*c.closed().borrow());
    }

    #[tokio::test]
    async fn ap2_refusal_without_v1_pauses() {
        let (_fake, c, seen) = ap2_up(Ap2Opts {
            setup_status: 403,
            ..Ap2Opts::default()
        })
        .await;
        assert!(c.connect().await.is_err());
        assert_eq!(*seen.lock().unwrap(), [External::Pause]);
    }

    #[tokio::test]
    async fn ap2_busy_pauses() {
        let fake2 = FakeAp2::start(Ap2Opts {
            pair_status: 453,
            ..Ap2Opts::default()
        })
        .await;
        let v1 = FakeReceiver::start(HashMap::new()).await;
        let (c, seen) = ap2_connector(&fake2, Some(v1.addr.port()), cfg());
        assert!(c.connect().await.is_err());
        assert_eq!(*seen.lock().unwrap(), [External::Pause]);
        assert!(v1.methods().is_empty(), "no fallback on 453");
    }

    #[tokio::test]
    async fn typed_host_probe_picks_v2() {
        let fake = FakeAp2::start(Ap2Opts::default()).await;
        let (c, _) = connector_for(fake.addr().to_string(), Discovery::none(), cfg());
        let (ip, proto, port, v1) = c.shared.resolve().await.unwrap();
        assert_eq!(
            (ip, port, v1),
            (
                fake.addr().ip(),
                fake.addr().port(),
                Some(fake.addr().port())
            )
        );
        assert!(matches!(proto, Proto::V2));
        let _sink = connect(&c).await;
        assert!(fake.methods().contains(&"RECORD".to_string()));
    }

    #[tokio::test]
    async fn typed_host_v2_carries_the_v1_port() {
        // Bare host: probe 7000, fall back to 5000.
        assert_eq!(
            typed_target("kitchen.local"),
            ("kitchen.local:7000".into(), Some(5000))
        );
        // host:port: the same port serves AirPlay 1.
        assert_eq!(
            typed_target("10.0.0.9:7100"),
            ("10.0.0.9:7100".into(), None)
        );
        let fake = FakeAp2::start(Ap2Opts::default()).await;
        let (c, _) = connector_for(fake.addr().to_string(), Discovery::none(), cfg());
        let (_, proto, _, v1) = c.shared.resolve().await.unwrap();
        assert!(matches!(proto, Proto::V2));
        assert_eq!(v1, Some(fake.addr().port()));
    }

    #[tokio::test]
    async fn typed_host_v2_refusal_falls_back_to_v1_same_port() {
        // One port serving both protocols: pairing is refused, AirPlay 1 takes over.
        let fake = FakeAp2::start(Ap2Opts {
            pair_status: 470,
            ..Ap2Opts::default()
        })
        .await;
        let (c, _) = connector_for(fake.addr().to_string(), Discovery::none(), cfg());
        // The fake answers ANNOUNCE & co. with 200 and no Transport, so AirPlay 1 fails
        // later; what matters is that it was tried, and not remembered since it failed.
        assert!(c.connect().await.is_err());
        assert!(
            fake.methods().contains(&"OPTIONS".to_string()),
            "AirPlay 1 was tried"
        );
        assert!(
            !c.shared.v1_only.load(Ordering::Relaxed),
            "a failed AirPlay 1 handshake does not lock the speaker onto AirPlay 1"
        );
        let (_, proto, _, _) = c.shared.resolve().await.unwrap();
        assert!(matches!(proto, Proto::V2), "AirPlay 2 is tried again");
    }

    #[tokio::test]
    async fn typed_host_skips_probe_once_v1_only() {
        let fake = FakeAp2::start(Ap2Opts::default()).await;
        let (c, _) = connector_for(fake.addr().to_string(), Discovery::none(), cfg());
        c.shared.v1_only.store(true, Ordering::Relaxed);
        let (_, proto, port, _) = c.shared.resolve().await.unwrap();
        assert!(matches!(proto, Proto::V1 { encrypt: false }));
        assert_eq!(port, fake.addr().port());
        assert!(fake.methods().is_empty(), "no GET /info probe");
    }

    #[tokio::test]
    async fn typed_host_probe_falls_to_v1() {
        for opts in [
            Ap2Opts {
                info_features: 1 << 9,
                ..Ap2Opts::default()
            },
            Ap2Opts {
                info_flags: 0x8,
                ..Ap2Opts::default()
            },
        ] {
            let fake = FakeAp2::start(opts).await;
            let (c, _) = connector_for(fake.addr().to_string(), Discovery::none(), cfg());
            let (_, proto, port, _) = c.shared.resolve().await.unwrap();
            assert!(matches!(proto, Proto::V1 { encrypt: false }), "{opts:?}");
            assert_eq!(port, fake.addr().port());
        }
        // A speaker that does not answer `/info` with a plist is AirPlay 1.
        let v1 = FakeReceiver::start(HashMap::new()).await;
        let (c, _) = connector(&v1, cfg());
        let (_, proto, _, _) = c.shared.resolve().await.unwrap();
        assert!(matches!(proto, Proto::V1 { .. }));
    }

    /// Manual: `shairport-sync --service-type classic -p 5100 -o stdout`, then
    /// `RAOP_TEST_ADDR=127.0.0.1:5100 cargo test --lib live_receiver -- --ignored`.
    /// `RAOP_TEST_ENCRYPT=1` forces the AES path.
    #[tokio::test]
    #[ignore]
    async fn live_receiver() {
        use crate::engine::paced::{PacedConfig, PacedEngine};
        use crate::engine::{AudioEngine, EngineEvent};
        use crate::source::PcmReader;

        struct Tone(usize);
        #[async_trait]
        impl PcmReader for Tone {
            async fn read(&mut self, buf: &mut [u8]) -> anyhow::Result<usize> {
                if self.0 >= 96_000 {
                    return Ok(0);
                }
                let frames = (buf.len() / 4).min(960);
                let out = sine(440.0, self.0, frames);
                buf[..out.len()].copy_from_slice(&out);
                self.0 += frames;
                Ok(out.len())
            }
        }

        let Ok(addr) = std::env::var("RAOP_TEST_ADDR") else {
            eprintln!("RAOP_TEST_ADDR not set; nothing to do");
            return;
        };
        let (discovery, found) = Discovery::manual();
        let mut address = addr.clone();
        if std::env::var("RAOP_TEST_ENCRYPT").is_ok_and(|v| v == "1") {
            found.send_replace(Found {
                airplay: vec![AirplayDevice {
                    id: "0A1B2C3D4E5F".into(),
                    name: "Live".into(),
                    model: None,
                    ip: addr
                        .parse::<SocketAddr>()
                        .expect("RAOP_TEST_ADDR is host:port")
                        .ip(),
                    raop_port: Some(addr.parse::<SocketAddr>().unwrap().port()),
                    ap2_port: None,
                    encrypt: true,
                }],
                ..Found::default()
            });
            address = "0A1B2C3D4E5F".into();
        }
        let (c, _) = connector_for(address, discovery, RaopConfig::new(Duration::from_secs(2)));
        let (tx, mut events) = mpsc::unbounded_channel();
        let mut engine = PacedEngine::spawn(
            PacedConfig {
                label: "airplay",
                connector: c,
                max_ahead: Duration::from_millis(200),
                latency: Duration::from_secs(2),
                resend_on_resume: true,
                flush_on_play: true,
            },
            tx,
        );
        engine.play(Box::new(Tone(0)), 1).unwrap();
        let ev = timeout(Duration::from_secs(10), events.recv())
            .await
            .expect("track ends")
            .expect("open");
        assert_eq!(ev, EngineEvent::TrackEnded { generation: 1 });
    }
}
