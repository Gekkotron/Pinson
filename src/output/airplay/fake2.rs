//! An in-process AirPlay 2 speaker on 127.0.0.1 for tests: transient
//! pairing, the encrypted RTSP channel, an event connection and sealed UDP
//! audio.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use aws_lc_rs::aead::{Aad, CHACHA20_POLY1305, LessSafeKey, Nonce, UnboundKey};
use openairplay2::srp::SrpServer;
use plist::{Dictionary, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::Notify;
use tokio::task::JoinHandle;

use super::fake::Req;
use super::packet::alac_raw_decode;
use super::secure::{Opener, Sealer, control_keys, event_keys};
use super::tlv8;

/// How the fake behaves.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Ap2Opts {
    /// Status for every `POST /pair-setup`.
    pub pair_status: u16,
    /// Status for every `SETUP`.
    pub setup_status: u16,
    /// Answer the first pairing round with a TLV error item.
    pub pair_tlv_error: bool,
    /// Status for the second `SETUP` (the stream) only, when it is not 200.
    pub stream_status: u16,
    /// Leave `eventPort` out of the first `SETUP` reply.
    pub no_event_port: bool,
    /// The `features` value `GET /info` reports.
    pub info_features: u64,
    /// The `statusFlags` value `GET /info` reports.
    pub info_flags: u64,
    /// Status for every `POST /feedback`.
    pub feedback_status: u16,
}

impl Default for Ap2Opts {
    fn default() -> Self {
        Self {
            pair_status: 200,
            setup_status: 200,
            stream_status: 200,
            pair_tlv_error: false,
            no_event_port: false,
            info_features: (1 << 9) | (1 << 48),
            info_flags: 0x4,
            feedback_status: 200,
        }
    }
}

#[derive(Default)]
struct Rec {
    reqs: Vec<Req>,
    packets: Vec<(bool, u16, u32, Vec<u8>)>,
    syncs: Vec<(u8, u32, u32)>,
    shk: Option<[u8; 32]>,
    event_reply: Option<u16>,
    event_closed: bool,
}

pub(crate) struct FakeAp2 {
    addr: SocketAddr,
    rec: Arc<Mutex<Rec>>,
    close: Arc<Notify>,
    tasks: Vec<JoinHandle<()>>,
}

impl Drop for FakeAp2 {
    fn drop(&mut self) {
        for t in &self.tasks {
            t.abort();
        }
    }
}

fn bplist(d: Dictionary) -> Vec<u8> {
    let mut out = Vec::new();
    plist::to_writer_binary(&mut out, &Value::Dictionary(d)).unwrap();
    out
}

/// An RTSP connection that starts in the clear and can switch to the
/// encrypted channel, speaking as the receiver.
struct Conn {
    rd: OwnedReadHalf,
    wr: OwnedWriteHalf,
    raw: Vec<u8>,
    plain: Vec<u8>,
    opener: Option<Opener>,
    sealer: Option<Sealer>,
}

impl Conn {
    fn new(s: TcpStream) -> Self {
        let (rd, wr) = s.into_split();
        Self {
            rd,
            wr,
            raw: Vec::new(),
            plain: Vec::new(),
            opener: None,
            sealer: None,
        }
    }

    async fn read_request(&mut self) -> Option<(Req, String)> {
        loop {
            if let Some(end) = self.plain.windows(4).position(|w| w == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&self.plain[..end]).to_string();
                let mut lines = head.lines();
                let mut first = lines.next()?.split_whitespace();
                let method = first.next()?.to_string();
                let uri = first.next()?.to_string();
                let headers: Vec<(String, String)> = lines
                    .filter_map(|l| l.split_once(':'))
                    .map(|(k, v)| (k.to_string(), v.trim().to_string()))
                    .collect();
                let find = |name: &str| {
                    headers
                        .iter()
                        .find(|(k, _)| k.eq_ignore_ascii_case(name))
                        .map(|(_, v)| v.clone())
                };
                let len: usize = find("content-length")
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0);
                if self.plain.len() >= end + 4 + len {
                    let body = self.plain[end + 4..end + 4 + len].to_vec();
                    self.plain.drain(..end + 4 + len);
                    let cseq = find("cseq").unwrap_or_default();
                    return Some((
                        Req {
                            method,
                            uri,
                            headers,
                            body,
                        },
                        cseq,
                    ));
                }
            }
            let mut buf = [0u8; 4096];
            let n = self.rd.read(&mut buf).await.ok()?;
            if n == 0 {
                return None;
            }
            match &mut self.opener {
                Some(o) => {
                    self.raw.extend_from_slice(&buf[..n]);
                    let p = o.open(&mut self.raw).ok()?;
                    self.plain.extend_from_slice(&p);
                }
                None => self.plain.extend_from_slice(&buf[..n]),
            }
        }
    }

    async fn reply(&mut self, cseq: &str, status: u16, body: &[u8]) -> bool {
        let mut out = format!(
            "RTSP/1.0 {status} X\r\nCSeq: {cseq}\r\nContent-Length: {}\r\n\r\n",
            body.len()
        )
        .into_bytes();
        out.extend_from_slice(body);
        if let Some(s) = &mut self.sealer {
            out = s.seal(&out);
        }
        self.wr.write_all(&out).await.is_ok()
    }
}

/// Sends one request on the event connection once RECORD has happened and
/// records the status of the sender's answer.
async fn event_task(
    listener: TcpListener,
    k: [u8; 64],
    recorded: Arc<Notify>,
    rec: Arc<Mutex<Rec>>,
) {
    let Ok((mut s, _)) = listener.accept().await else {
        return;
    };
    let mut probe = [0u8; 1];
    tokio::select! {
        () = recorded.notified() => {}
        n = s.read(&mut probe) => {
            if !n.is_ok_and(|n| n > 0) {
                rec.lock().unwrap().event_closed = true;
            }
            return;
        }
    }
    // Here the speaker is the RTSP client: it seals with the sender's read
    // key and opens with the sender's write key.
    let keys = event_keys(&k);
    let mut sealer = Sealer::new(&keys.read);
    let mut opener = Opener::new(&keys.write);
    let req = b"POST /command RTSP/1.0\r\nCSeq: 1\r\nContent-Length: 0\r\n\r\n";
    if s.write_all(&sealer.seal(req)).await.is_err() {
        return;
    }
    let mut raw = Vec::new();
    let mut plain = Vec::new();
    while !plain.windows(4).any(|w| w == b"\r\n\r\n") {
        let mut buf = [0u8; 512];
        let Ok(n) = s.read(&mut buf).await else {
            return;
        };
        if n == 0 {
            return;
        }
        raw.extend_from_slice(&buf[..n]);
        let Ok(p) = opener.open(&mut raw) else { return };
        plain.extend_from_slice(&p);
    }
    let text = String::from_utf8_lossy(&plain).to_string();
    let status = text
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok());
    rec.lock().unwrap().event_reply = status;
    // Keep the connection open until the fake is dropped.
    let mut sink = [0u8; 64];
    while s.read(&mut sink).await.is_ok_and(|n| n > 0) {}
}

async fn serve_control(
    mut c: Conn,
    opts: Ap2Opts,
    rec: Arc<Mutex<Rec>>,
    close: Arc<Notify>,
    data_port: u16,
    control_port: u16,
) {
    let mut srp = SrpServer::new("3939");
    let mut key: Option<[u8; 64]> = None;
    let recorded = Arc::new(Notify::new());
    loop {
        let next = tokio::select! {
            () = close.notified() => return,
            next = c.read_request() => next,
        };
        let Some((req, cseq)) = next else { return };
        rec.lock().unwrap().reqs.push(req.clone());
        let (status, body) = match (req.method.as_str(), req.uri.as_str()) {
            ("GET", "/info") => {
                let mut d = Dictionary::new();
                d.insert("features".into(), Value::Integer(opts.info_features.into()));
                d.insert("statusFlags".into(), Value::Integer(opts.info_flags.into()));
                (200, bplist(d))
            }
            ("POST", "/pair-setup") if opts.pair_status != 200 => (opts.pair_status, Vec::new()),
            ("POST", "/feedback") if opts.feedback_status != 200 => {
                (opts.feedback_status, Vec::new())
            }
            ("POST", "/pair-setup") => {
                let items = tlv8::decode(&req.body).unwrap_or_default();
                match tlv8::find(&items, tlv8::STATE) {
                    Some([1]) if opts.pair_tlv_error => (
                        200,
                        tlv8::encode(&[(tlv8::STATE, &[2]), (tlv8::ERROR, &[2])]),
                    ),
                    Some([1]) => (
                        200,
                        tlv8::encode(&[
                            (tlv8::STATE, &[2]),
                            (tlv8::SALT, srp.salt()),
                            (tlv8::PUBLIC_KEY, &srp.public_b()),
                        ]),
                    ),
                    Some([3]) => {
                        let hamk = srp.verify(
                            tlv8::find(&items, tlv8::PUBLIC_KEY).unwrap_or_default(),
                            tlv8::find(&items, tlv8::PROOF).unwrap_or_default(),
                        );
                        match hamk {
                            Some(h) => {
                                key = srp.session_key().copied();
                                (200, tlv8::encode(&[(tlv8::STATE, &[4]), (tlv8::PROOF, &h)]))
                            }
                            None => (470, Vec::new()),
                        }
                    }
                    _ => (400, Vec::new()),
                }
            }
            ("SETUP", _) if opts.setup_status != 200 => (opts.setup_status, Vec::new()),
            ("SETUP", _) => {
                let dict = plist::from_bytes::<Value>(&req.body)
                    .ok()
                    .and_then(Value::into_dictionary)
                    .unwrap_or_default();
                if let Some(s) = dict
                    .get("streams")
                    .and_then(Value::as_array)
                    .and_then(|a| a.first())
                    .and_then(Value::as_dictionary)
                {
                    if opts.stream_status != 200 {
                        let status = opts.stream_status;
                        if !c.reply(&cseq, status, &[]).await {
                            return;
                        }
                        continue;
                    }
                    if let Some(shk) = s.get("shk").and_then(Value::as_data) {
                        rec.lock().unwrap().shk = shk.try_into().ok();
                    }
                    let mut st = Dictionary::new();
                    st.insert("dataPort".into(), Value::Integer(data_port.into()));
                    st.insert("controlPort".into(), Value::Integer(control_port.into()));
                    st.insert("type".into(), Value::Integer(96u64.into()));
                    let mut d = Dictionary::new();
                    d.insert("streams".into(), Value::Array(vec![Value::Dictionary(st)]));
                    (200, bplist(d))
                } else {
                    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
                    let port = l.local_addr().unwrap().port();
                    tokio::spawn(event_task(
                        l,
                        key.unwrap_or([0; 64]),
                        recorded.clone(),
                        rec.clone(),
                    ));
                    let mut d = Dictionary::new();
                    if !opts.no_event_port {
                        d.insert("eventPort".into(), Value::Integer(port.into()));
                    }
                    (200, bplist(d))
                }
            }
            ("RECORD", _) => {
                recorded.notify_one();
                (200, Vec::new())
            }
            _ => (200, Vec::new()),
        };
        let paired = req.method == "POST" && req.uri == "/pair-setup" && status == 200;
        if !c.reply(&cseq, status, &body).await {
            return;
        }
        // The sender switches to the encrypted channel after the last pairing answer.
        if paired && let Some(k) = key.take() {
            let keys = control_keys(&k);
            c.opener = Some(Opener::new(&keys.write));
            c.sealer = Some(Sealer::new(&keys.read));
            key = Some(k);
        }
    }
}

impl FakeAp2 {
    pub async fn start(opts: Ap2Opts) -> FakeAp2 {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let audio = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let control = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let data_port = audio.local_addr().unwrap().port();
        let control_port = control.local_addr().unwrap().port();
        let rec = Arc::new(Mutex::new(Rec::default()));
        let close = Arc::new(Notify::new());
        let mut tasks = Vec::new();

        let r = rec.clone();
        tasks.push(tokio::spawn(async move {
            let mut buf = vec![0u8; 4096];
            while let Ok((n, _)) = audio.recv_from(&mut buf).await {
                if n < 12 + 16 + 8 {
                    continue;
                }
                let Some(shk) = r.lock().unwrap().shk else {
                    continue;
                };
                let key = LessSafeKey::new(UnboundKey::new(&CHACHA20_POLY1305, &shk).unwrap());
                let mut nonce = [0u8; 12];
                nonce[4..].copy_from_slice(&buf[n - 8..n]);
                let mut data = buf[12..n - 8].to_vec();
                let Ok(plain) = key.open_in_place(
                    Nonce::assume_unique_for_key(nonce),
                    Aad::from(&buf[4..12]),
                    &mut data,
                ) else {
                    continue;
                };
                r.lock().unwrap().packets.push((
                    buf[1] & 0x80 != 0,
                    u16::from_be_bytes([buf[2], buf[3]]),
                    u32::from_be_bytes(buf[4..8].try_into().unwrap()),
                    plain.to_vec(),
                ));
            }
        }));

        let r = rec.clone();
        tasks.push(tokio::spawn(async move {
            let mut buf = vec![0u8; 4096];
            while let Ok((n, _)) = control.recv_from(&mut buf).await {
                if n >= 20 && buf[1] & 0x7f == 0x54 {
                    r.lock().unwrap().syncs.push((
                        buf[0],
                        u32::from_be_bytes(buf[4..8].try_into().unwrap()),
                        u32::from_be_bytes(buf[16..20].try_into().unwrap()),
                    ));
                }
            }
        }));

        let (r, cl) = (rec.clone(), close.clone());
        tasks.push(tokio::spawn(async move {
            loop {
                let Ok((sock, _)) = listener.accept().await else {
                    return;
                };
                let conn = Conn::new(sock);
                tokio::spawn(serve_control(
                    conn,
                    opts,
                    r.clone(),
                    cl.clone(),
                    data_port,
                    control_port,
                ));
            }
        }));
        FakeAp2 {
            addr,
            rec,
            close,
            tasks,
        }
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn requests(&self) -> Vec<Req> {
        self.rec.lock().unwrap().reqs.clone()
    }

    /// The method of every request, with the path added for `POST`s.
    pub fn methods(&self) -> Vec<String> {
        self.requests()
            .into_iter()
            .map(|r| {
                if r.method == "POST" {
                    format!("POST {}", r.uri)
                } else {
                    r.method
                }
            })
            .collect()
    }

    /// `(marker, seq, ts, ALAC payload)` of every audio packet that opened.
    pub fn packets(&self) -> Vec<(bool, u16, u32, Vec<u8>)> {
        self.rec.lock().unwrap().packets.clone()
    }

    pub fn pcm(&self) -> Vec<i16> {
        self.packets()
            .iter()
            .filter_map(|(_, _, _, p)| alac_raw_decode(p))
            .flatten()
            .collect()
    }

    /// `(first byte, bytes 4..8, bytes 16..20)` of every sync.
    pub fn syncs(&self) -> Vec<(u8, u32, u32)> {
        self.rec.lock().unwrap().syncs.clone()
    }

    /// The status the sender answered the speaker's event request with.
    pub fn event_reply(&self) -> Option<u16> {
        self.rec.lock().unwrap().event_reply
    }

    /// `true` once the sender closed the event connection before RECORD.
    pub fn event_closed(&self) -> bool {
        self.rec.lock().unwrap().event_closed
    }

    /// Closes the RTSP connection, like another sender taking the speaker.
    pub fn close_control(&self) {
        self.close.notify_one();
    }
}
