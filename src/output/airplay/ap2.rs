//! AirPlay 2 protocol pieces: transient pairing, speaker info, session and
//! stream setup plists, and the event channel replies.

use plist::{Dictionary, Value};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

use super::rtsp::{Rtsp, RtspError};
use super::secure::{Opener, Sealer, SecureRead, SecureWrite, event_keys};
use super::srp::SrpClient;
use super::tlv8;

/// Why pairing with a speaker did not work.
#[derive(Debug)]
pub enum PairError {
    /// The speaker wants a PIN or a password, which this sender cannot give.
    NeedsCode,
    /// The speaker refused with this HTTP status.
    Refused(u16),
    /// The speaker answered something unusable.
    Bad(String),
    /// The connection or the request failed.
    Rtsp(RtspError),
}

impl std::fmt::Display for PairError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PairError::NeedsCode => write!(f, "the speaker needs a PIN or a password"),
            PairError::Refused(c) => write!(f, "the speaker refused pairing with status {c}"),
            PairError::Bad(s) => write!(f, "pairing failed: {s}"),
            PairError::Rtsp(e) => write!(f, "pairing failed: {e}"),
        }
    }
}

impl std::error::Error for PairError {}

fn pair_err(e: RtspError) -> PairError {
    match e {
        RtspError::Status(470, _) => PairError::NeedsCode,
        RtspError::Status(c, _) if (400..500).contains(&c) => PairError::Refused(c),
        other => PairError::Rtsp(other),
    }
}

/// One `POST /pair-setup` round. Returns the decoded TLV items of the reply.
async fn pair_round(rtsp: &mut Rtsp, body: &[u8]) -> Result<Vec<(u8, Vec<u8>)>, PairError> {
    let resp = rtsp
        .post(
            "/pair-setup",
            &[("X-Apple-HKP", "4".to_string())],
            Some(("application/octet-stream", body)),
        )
        .await
        .map_err(pair_err)?;
    let items = tlv8::decode(&resp.body).map_err(PairError::Bad)?;
    if let Some(code) = tlv8::find(&items, tlv8::ERROR) {
        return Err(PairError::Bad(format!(
            "the speaker answered pairing error {}",
            code.first().copied().unwrap_or(0)
        )));
    }
    Ok(items)
}

/// Transient pairing: two rounds, no stored keys. Returns the 64-byte shared
/// secret both sides then derive their channel keys from.
pub async fn pair_transient(rtsp: &mut Rtsp) -> Result<[u8; 64], PairError> {
    let mut srp = SrpClient::new();
    let m1 = tlv8::encode(&[
        (tlv8::STATE, &[1]),
        (tlv8::METHOD, &[0]),
        (tlv8::FLAGS, &[0x10]),
    ]);
    let m2 = pair_round(rtsp, &m1).await?;
    let salt = tlv8::find(&m2, tlv8::SALT)
        .ok_or_else(|| PairError::Bad("the speaker sent no salt".into()))?;
    let b = tlv8::find(&m2, tlv8::PUBLIC_KEY)
        .ok_or_else(|| PairError::Bad("the speaker sent no public key".into()))?;
    let proof = srp.process(salt, b).map_err(PairError::Bad)?;
    let a = srp.public_a();
    let m3 = tlv8::encode(&[
        (tlv8::STATE, &[3]),
        (tlv8::PUBLIC_KEY, &a),
        (tlv8::PROOF, &proof),
    ]);
    let m4 = pair_round(rtsp, &m3).await?;
    let hamk = tlv8::find(&m4, tlv8::PROOF)
        .ok_or_else(|| PairError::Bad("the speaker sent no proof".into()))?;
    if !srp.verify_hamk(hamk) {
        return Err(PairError::Bad("the speaker's proof did not match".into()));
    }
    srp.session_key()
        .ok_or_else(|| PairError::Bad("no session key".into()))
}

/// What `GET /info` tells us about a speaker.
#[derive(Debug, PartialEq, Eq)]
pub struct Info {
    pub features: u64,
    pub status_flags: u64,
}

fn uint(d: &Dictionary, key: &str) -> Option<u64> {
    let v = d.get(key)?;
    v.as_unsigned_integer()
        .or_else(|| v.as_signed_integer().and_then(|i| u64::try_from(i).ok()))
}

fn parse_dict(plist: &[u8]) -> Option<Dictionary> {
    plist::from_bytes::<Value>(plist).ok()?.into_dictionary()
}

pub fn parse_info(plist: &[u8]) -> Option<Info> {
    let d = parse_dict(plist)?;
    Some(Info {
        features: uint(&d, "features")?,
        status_flags: uint(&d, "statusFlags").unwrap_or(0),
    })
}

/// Transient pairing needs feature bits 9 (audio) and 48 (CoreUtils pairing).
pub fn supports_transient(features: u64) -> bool {
    features & (1 << 9) != 0 && features & (1 << 48) != 0
}

/// Status flag bits for a PIN (3), a password (7) or one-time pairing (9).
pub fn needs_code(flags: u64) -> bool {
    flags & (0x8 | 0x80 | 0x200) != 0
}

/// Reads the `features` TXT value: `0xLOW,0xHIGH` or a single `0xN`.
pub fn parse_features(txt: &str) -> Option<u64> {
    fn hex(s: &str) -> Option<u64> {
        let s = s.trim();
        let digits = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X"))?;
        u32::from_str_radix(digits, 16).ok().map(u64::from)
    }
    match txt.split_once(',') {
        Some((lo, hi)) => Some(hex(lo)? | (hex(hi)? << 32)),
        None => hex(txt),
    }
}

fn to_bplist(d: Dictionary) -> Vec<u8> {
    let mut out = Vec::new();
    plist::to_writer_binary(&mut out, &Value::Dictionary(d))
        .expect("writing a plist to memory cannot fail");
    out
}

fn uval(n: u64) -> Value {
    Value::Integer(n.into())
}

/// First SETUP body: who we are and where the speaker finds our clock.
pub fn setup_session_body(device_id: &str, session_uuid: &str, timing_port: u16) -> Vec<u8> {
    let mut d = Dictionary::new();
    d.insert("deviceID".into(), device_id.into());
    d.insert("sessionUUID".into(), session_uuid.into());
    d.insert("timingPort".into(), uval(timing_port.into()));
    d.insert("timingProtocol".into(), "NTP".into());
    d.insert("isMultiSelectAirPlay".into(), true.into());
    d.insert("groupContainsGroupLeader".into(), false.into());
    d.insert("macAddress".into(), device_id.into());
    d.insert("model".into(), "Pinson".into());
    d.insert("name".into(), "Pinson".into());
    d.insert("senderSupportsRelay".into(), false.into());
    d.insert("sourceVersion".into(), "550.10".into());
    d.insert("statsCollectionEnabled".into(), false.into());
    to_bplist(d)
}

/// The speaker's event port from the first SETUP reply.
pub fn parse_event_port(plist: &[u8]) -> Option<u16> {
    let p = uint(&parse_dict(plist)?, "eventPort")?;
    u16::try_from(p).ok().filter(|p| *p != 0)
}

/// Second SETUP body: one realtime ALAC stream.
/// `latency_frames` is the configured latency at 44.1 kHz; `latencyMax` is never below 88200.
pub fn setup_stream_body(
    shk: &[u8; 32],
    control_port: u16,
    stream_id: u32,
    latency_frames: u32,
) -> Vec<u8> {
    let mut s = Dictionary::new();
    s.insert("type".into(), uval(96));
    s.insert("ct".into(), uval(2));
    s.insert("audioFormat".into(), uval(262_144));
    s.insert("spf".into(), uval(352));
    s.insert("sr".into(), uval(44_100));
    s.insert("shk".into(), Value::Data(shk.to_vec()));
    s.insert("controlPort".into(), uval(control_port.into()));
    s.insert("latencyMin".into(), uval(11_025));
    s.insert("latencyMax".into(), uval(88_200.max(latency_frames).into()));
    s.insert("isMedia".into(), true.into());
    s.insert("audioMode".into(), "default".into());
    s.insert("supportsDynamicStreamID".into(), false.into());
    s.insert("streamConnectionID".into(), uval(stream_id.into()));
    let mut d = Dictionary::new();
    d.insert("streams".into(), Value::Array(vec![Value::Dictionary(s)]));
    to_bplist(d)
}

/// The speaker's (data port, control port) from the second SETUP reply.
pub fn parse_stream_ports(plist: &[u8]) -> Option<(u16, u16)> {
    let d = parse_dict(plist)?;
    let s = d.get("streams")?.as_array()?.first()?.as_dictionary()?;
    let data = u16::try_from(uint(s, "dataPort")?).ok()?;
    let control = u16::try_from(uint(s, "controlPort")?).ok()?;
    (data != 0 && control != 0).then_some((data, control))
}

/// Answers the speaker's requests on the event channel until it closes.
pub async fn serve_events(stream: TcpStream, k: [u8; 64]) {
    serve_events_on(stream, k).await
}

async fn serve_events_on<S>(stream: S, k: [u8; 64])
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let keys = event_keys(&k);
    let (r, w) = tokio::io::split(stream);
    let mut reader = BufReader::new(SecureRead::new(r, Opener::new(&keys.read)));
    let mut writer = SecureWrite::new(w, Sealer::new(&keys.write));
    loop {
        let mut head = Vec::new();
        loop {
            let mut byte = [0u8; 1];
            match reader.read_exact(&mut byte).await {
                Ok(_) => head.push(byte[0]),
                Err(e) => {
                    tracing::debug!("event channel ended: {e}");
                    return;
                }
            }
            if head.ends_with(b"\r\n\r\n") {
                break;
            }
            if head.len() > 16 * 1024 {
                tracing::debug!("event channel request head is too long");
                return;
            }
        }
        let text = String::from_utf8_lossy(&head).to_string();
        let mut cseq = String::new();
        let mut len = 0usize;
        for line in text.lines().skip(1) {
            if let Some((k, v)) = line.split_once(':') {
                if k.trim().eq_ignore_ascii_case("cseq") {
                    cseq = v.trim().to_string();
                } else if k.trim().eq_ignore_ascii_case("content-length") {
                    len = v.trim().parse().unwrap_or(0);
                }
            }
        }
        if len > 1 << 20 {
            tracing::debug!("event channel request body is too long");
            return;
        }
        if len > 0 {
            let mut body = vec![0u8; len];
            if reader.read_exact(&mut body).await.is_err() {
                tracing::debug!("event channel closed inside a request body");
                return;
            }
        }
        let reply = format!("RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nContent-Length: 0\r\n\r\n");
        if writer.write_all(reply.as_bytes()).await.is_err() || writer.flush().await.is_err() {
            tracing::debug!("event channel reply failed");
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::output::airplay::secure::{Opener, Sealer};
    use openairplay2::srp::SrpServer;
    use std::sync::{Arc, Mutex};
    use tokio::net::TcpListener;

    async fn read_request<R: AsyncRead + Unpin>(r: &mut BufReader<R>) -> (String, Vec<u8>) {
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            head.push(r.read_u8().await.unwrap());
        }
        let text = String::from_utf8(head).unwrap();
        let len = text
            .lines()
            .find_map(|l| l.strip_prefix("Content-Length: "))
            .map(|v| v.trim().parse::<usize>().unwrap())
            .unwrap_or(0);
        let mut body = vec![0u8; len];
        r.read_exact(&mut body).await.unwrap();
        (text, body)
    }

    fn reply(body: &[u8]) -> Vec<u8> {
        let mut out = format!(
            "RTSP/1.0 200 OK\r\nCSeq: 1\r\nContent-Length: {}\r\n\r\n",
            body.len()
        )
        .into_bytes();
        out.extend_from_slice(body);
        out
    }

    #[tokio::test]
    async fn pair_transient_against_openairplay2() {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let heads = Arc::new(Mutex::new(Vec::new()));
        let heads2 = heads.clone();
        let server = tokio::spawn(async move {
            let (s, _) = l.accept().await.unwrap();
            let (r, mut w) = s.into_split();
            let mut r = BufReader::new(r);
            let mut srp = SrpServer::new("3939");
            let (h1, b1) = read_request(&mut r).await;
            let m1 = tlv8::decode(&b1).unwrap();
            assert_eq!(tlv8::find(&m1, tlv8::STATE), Some(&[1u8][..]));
            assert_eq!(tlv8::find(&m1, tlv8::METHOD), Some(&[0u8][..]));
            assert_eq!(tlv8::find(&m1, tlv8::FLAGS), Some(&[0x10u8][..]));
            let m2 = tlv8::encode(&[
                (tlv8::STATE, &[2]),
                (tlv8::SALT, srp.salt()),
                (tlv8::PUBLIC_KEY, &srp.public_b()),
            ]);
            w.write_all(&reply(&m2)).await.unwrap();
            let (h3, b3) = read_request(&mut r).await;
            heads2.lock().unwrap().extend([h1, h3]);
            let m3 = tlv8::decode(&b3).unwrap();
            let hamk = srp
                .verify(
                    tlv8::find(&m3, tlv8::PUBLIC_KEY).unwrap(),
                    tlv8::find(&m3, tlv8::PROOF).unwrap(),
                )
                .expect("client proof verifies");
            let m4 = tlv8::encode(&[(tlv8::STATE, &[4]), (tlv8::PROOF, &hamk)]);
            w.write_all(&reply(&m4)).await.unwrap();
            *srp.session_key().unwrap()
        });
        let mut c = Rtsp::connect_with(addr, "0123456789ABCDEF", "AirPlay/550.10")
            .await
            .unwrap();
        let k = pair_transient(&mut c).await.unwrap();
        assert_eq!(k, server.await.unwrap());
        for h in heads.lock().unwrap().iter() {
            assert!(h.starts_with("POST /pair-setup RTSP/1.0\r\n"), "{h}");
            assert!(h.contains("X-Apple-HKP: 4\r\n"), "{h}");
            assert!(
                h.contains("Content-Type: application/octet-stream\r\n"),
                "{h}"
            );
        }
    }

    async fn canned(resp: Vec<u8>) -> std::net::SocketAddr {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move {
            let (s, _) = l.accept().await.unwrap();
            let (r, mut w) = s.into_split();
            let mut r = BufReader::new(r);
            read_request(&mut r).await;
            w.write_all(&resp).await.unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        });
        addr
    }

    #[tokio::test]
    async fn pair_470_is_needs_code() {
        let addr =
            canned(b"RTSP/1.0 470 Connection Authorization Required\r\nCSeq: 1\r\n\r\n".to_vec())
                .await;
        let mut c = Rtsp::connect(addr, "0123456789ABCDEF").await.unwrap();
        assert!(matches!(
            pair_transient(&mut c).await,
            Err(PairError::NeedsCode)
        ));
        let addr = canned(b"RTSP/1.0 403 Forbidden\r\nCSeq: 1\r\n\r\n".to_vec()).await;
        let mut c = Rtsp::connect(addr, "0123456789ABCDEF").await.unwrap();
        assert!(matches!(
            pair_transient(&mut c).await,
            Err(PairError::Refused(403))
        ));
    }

    #[tokio::test]
    async fn pair_error_tlv_is_bad() {
        let body = tlv8::encode(&[(tlv8::STATE, &[2]), (tlv8::ERROR, &[2])]);
        let addr = canned(reply(&body)).await;
        let mut c = Rtsp::connect(addr, "0123456789ABCDEF").await.unwrap();
        assert!(matches!(
            pair_transient(&mut c).await,
            Err(PairError::Bad(_))
        ));
    }

    #[test]
    fn features_parse_two_halves() {
        let f = parse_features("0x405FCA00,0x18340").unwrap();
        assert_eq!(f, 0x1_8340_405F_CA00);
        assert!(f & (1 << 48) != 0 && f & (1 << 9) != 0);
        assert!(supports_transient(f));
        assert_eq!(parse_features(" 0xAB "), Some(0xab));
        assert_eq!(parse_features("0Xff,0X1"), Some(0x1_0000_00ff));
        assert_eq!(parse_features("abc"), None);
        assert_eq!(parse_features("0x1,zz"), None);
        assert!(!supports_transient(1 << 9));
    }

    #[test]
    fn needs_code_bits() {
        assert!(needs_code(0x8));
        assert!(needs_code(0x80));
        assert!(needs_code(0x200));
        assert!(!needs_code(0x4));
    }

    #[test]
    fn info_parses_features_and_flags() {
        let mut d = Dictionary::new();
        d.insert("features".into(), uval(0x1_8340_405F_CA00));
        d.insert("statusFlags".into(), uval(0x4));
        let i = parse_info(&to_bplist(d)).unwrap();
        assert_eq!(i.features, 0x1_8340_405F_CA00);
        assert_eq!(i.status_flags, 4);
        assert_eq!(parse_info(b"junk"), None);
    }

    fn dict(b: &[u8]) -> Dictionary {
        parse_dict(b).unwrap()
    }

    #[test]
    fn session_body_keys() {
        let d = dict(&setup_session_body("AA:BB:CC:DD:EE:FF", "uuid-1", 6002));
        assert_eq!(d["timingProtocol"].as_string(), Some("NTP"));
        assert_eq!(uint(&d, "timingPort"), Some(6002));
        assert_eq!(d["deviceID"].as_string(), Some("AA:BB:CC:DD:EE:FF"));
        assert_eq!(d["macAddress"].as_string(), Some("AA:BB:CC:DD:EE:FF"));
        assert_eq!(d["sessionUUID"].as_string(), Some("uuid-1"));
        assert_eq!(d["isMultiSelectAirPlay"].as_boolean(), Some(true));
        assert_eq!(d["groupContainsGroupLeader"].as_boolean(), Some(false));
        assert_eq!(d["senderSupportsRelay"].as_boolean(), Some(false));
        assert_eq!(d["statsCollectionEnabled"].as_boolean(), Some(false));
        assert_eq!(d["model"].as_string(), Some("Pinson"));
        assert_eq!(d["name"].as_string(), Some("Pinson"));
        assert_eq!(d["sourceVersion"].as_string(), Some("550.10"));
    }

    #[test]
    fn event_port_parses() {
        let mut d = Dictionary::new();
        d.insert("eventPort".into(), uval(7001));
        assert_eq!(parse_event_port(&to_bplist(d)), Some(7001));
        assert_eq!(parse_event_port(&to_bplist(Dictionary::new())), None);
    }

    #[test]
    fn stream_body_matches_facts_table() {
        let d = dict(&setup_stream_body(&[7; 32], 6001, 99, 88_200));
        let s = d["streams"].as_array().unwrap();
        assert_eq!(s.len(), 1);
        let s = s[0].as_dictionary().unwrap();
        for (k, v) in [
            ("type", 96),
            ("ct", 2),
            ("audioFormat", 262_144),
            ("spf", 352),
            ("sr", 44_100),
            ("controlPort", 6001),
            ("latencyMin", 11_025),
            ("latencyMax", 88_200),
            ("streamConnectionID", 99),
        ] {
            assert_eq!(uint(s, k), Some(v), "{k}");
        }
        assert_eq!(s["shk"].as_data(), Some(&[7u8; 32][..]));
        assert_eq!(s["isMedia"].as_boolean(), Some(true));
        assert_eq!(s["audioMode"].as_string(), Some("default"));
        assert_eq!(s["supportsDynamicStreamID"].as_boolean(), Some(false));
        assert_eq!(s.len(), 13);
        let long = dict(&setup_stream_body(&[7; 32], 6001, 99, 132_300));
        let long = long["streams"].as_array().unwrap()[0]
            .as_dictionary()
            .unwrap();
        assert_eq!(uint(long, "latencyMax"), Some(132_300));
        assert_eq!(uint(long, "latencyMin"), Some(11_025));
    }

    #[test]
    fn stream_ports_zero_is_none() {
        let mk = |data: u64, control: u64| {
            let mut s = Dictionary::new();
            s.insert("dataPort".into(), uval(data));
            s.insert("controlPort".into(), uval(control));
            let mut d = Dictionary::new();
            d.insert("streams".into(), Value::Array(vec![Value::Dictionary(s)]));
            to_bplist(d)
        };
        assert_eq!(parse_stream_ports(&mk(7100, 7101)), Some((7100, 7101)));
        assert_eq!(parse_stream_ports(&mk(0, 7101)), None);
        assert_eq!(parse_stream_ports(&mk(7100, 0)), None);
    }

    #[tokio::test]
    async fn events_answers_with_cseq() {
        let k = [5u8; 64];
        let (a, b) = tokio::io::duplex(4096);
        let task = tokio::spawn(serve_events_on(a, k));
        let keys = event_keys(&k);
        let (mut r, mut w) = tokio::io::split(b);
        // The speaker's side mirrors the sender: it seals with the sender's
        // read key and opens with the sender's write key.
        let mut sealer = Sealer::new(&keys.read);
        let mut opener = Opener::new(&keys.write);
        w.write_all(&sealer.seal(b"GET /x RTSP/1.0\r\nCSeq: 7\r\n\r\n"))
            .await
            .unwrap();
        let mut raw = Vec::new();
        let plain = loop {
            let mut buf = [0u8; 256];
            let n = r.read(&mut buf).await.unwrap();
            assert!(n > 0);
            raw.extend_from_slice(&buf[..n]);
            let p = opener.open(&mut raw).unwrap();
            if !p.is_empty() {
                break p;
            }
        };
        let text = String::from_utf8(plain).unwrap();
        assert!(text.starts_with("RTSP/1.0 200 OK\r\n"), "{text}");
        assert!(text.contains("CSeq: 7\r\n"), "{text}");
        drop(w);
        drop(r);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn events_close_on_an_oversized_body() {
        let k = [5u8; 64];
        let (a, b) = tokio::io::duplex(4096);
        let task = tokio::spawn(serve_events_on(a, k));
        let keys = event_keys(&k);
        let (mut r, mut w) = tokio::io::split(b);
        let mut sealer = Sealer::new(&keys.read);
        w.write_all(
            &sealer.seal(b"POST /x RTSP/1.0\r\nCSeq: 8\r\nContent-Length: 2000000\r\n\r\n"),
        )
        .await
        .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), task)
            .await
            .expect("the channel closes")
            .unwrap();
        let mut buf = [0u8; 64];
        assert_eq!(r.read(&mut buf).await.unwrap(), 0, "no reply");
        drop(w);
    }
}
