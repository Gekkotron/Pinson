//! The encrypted channel AirPlay 2 speakers talk over after pairing.
//!
//! Keys come from HKDF-SHA512 over the 64-byte SRP session key. The stream is
//! cut into frames of `[u16 LE length][ciphertext][16-byte tag]`, sealed with
//! ChaCha20-Poly1305. The nonce is four zero bytes plus a little-endian frame
//! counter, and the two length bytes are the associated data.

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};

use aws_lc_rs::aead::{Aad, CHACHA20_POLY1305, LessSafeKey, Nonce, UnboundKey};
use aws_lc_rs::hkdf::{HKDF_SHA512, KeyType, Salt};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

const MAX_FRAME: usize = 1024;
const TAG_LEN: usize = 16;

/// A pair of 32-byte keys, one per direction, as the sender uses them.
pub struct Keys {
    /// Key the sender seals its outgoing bytes with.
    pub write: [u8; 32],
    /// Key the sender opens incoming bytes with.
    pub read: [u8; 32],
}

struct Len32;

impl KeyType for Len32 {
    fn len(&self) -> usize {
        32
    }
}

fn derive(k: &[u8; 64], salt: &[u8], info: &[u8]) -> [u8; 32] {
    let mut out = [0u8; 32];
    Salt::new(HKDF_SHA512, salt)
        .extract(k)
        .expand(&[info], Len32)
        .and_then(|okm| okm.fill(&mut out))
        .expect("HKDF-SHA512 can always produce 32 bytes");
    out
}

/// Keys for the control (RTSP) channel.
pub fn control_keys(k: &[u8; 64]) -> Keys {
    Keys {
        write: derive(k, b"Control-Salt", b"Control-Write-Encryption-Key"),
        read: derive(k, b"Control-Salt", b"Control-Read-Encryption-Key"),
    }
}

/// Keys for the event channel. The speaker acts as the RTSP client there, so
/// the directions are swapped compared with the control channel.
pub fn event_keys(k: &[u8; 64]) -> Keys {
    Keys {
        write: derive(k, b"Events-Salt", b"Events-Read-Encryption-Key"),
        read: derive(k, b"Events-Salt", b"Events-Write-Encryption-Key"),
    }
}

fn nonce(counter: u64) -> Nonce {
    let mut n = [0u8; 12];
    n[4..].copy_from_slice(&counter.to_le_bytes());
    Nonce::assume_unique_for_key(n)
}

fn aead_key(key: &[u8; 32]) -> LessSafeKey {
    LessSafeKey::new(UnboundKey::new(&CHACHA20_POLY1305, key).expect("32-byte key"))
}

/// A frame failed its authentication tag.
#[derive(Debug)]
pub struct BadTag;

/// Seals plaintext into frames.
pub struct Sealer {
    key: LessSafeKey,
    counter: u64,
}

impl Sealer {
    pub fn new(key: &[u8; 32]) -> Self {
        Self {
            key: aead_key(key),
            counter: 0,
        }
    }

    /// Seals `plain` into one or more frames of at most 1024 plaintext bytes.
    pub fn seal(&mut self, plain: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(plain.len() + plain.len() / MAX_FRAME * 18 + 18);
        for chunk in plain.chunks(MAX_FRAME) {
            let len = (chunk.len() as u16).to_le_bytes();
            let mut data = chunk.to_vec();
            let tag = self
                .key
                .seal_in_place_separate_tag(nonce(self.counter), Aad::from(len), &mut data)
                .expect("sealing a small buffer cannot fail");
            self.counter += 1;
            out.extend_from_slice(&len);
            out.extend_from_slice(&data);
            out.extend_from_slice(tag.as_ref());
        }
        out
    }
}

/// Opens frames back into plaintext.
pub struct Opener {
    key: LessSafeKey,
    counter: u64,
}

impl Opener {
    pub fn new(key: &[u8; 32]) -> Self {
        Self {
            key: aead_key(key),
            counter: 0,
        }
    }

    /// Opens every complete frame at the front of `buf`, removing them from
    /// it. A partial frame stays in place for the next call.
    pub fn open(&mut self, buf: &mut Vec<u8>) -> Result<Vec<u8>, BadTag> {
        let mut plain = Vec::new();
        let mut pos = 0;
        while buf.len() - pos >= 2 {
            let len = u16::from_le_bytes([buf[pos], buf[pos + 1]]) as usize;
            let end = pos + 2 + len + TAG_LEN;
            if buf.len() < end {
                break;
            }
            let aad = [buf[pos], buf[pos + 1]];
            let mut frame = buf[pos + 2..end].to_vec();
            let opened = self
                .key
                .open_in_place(nonce(self.counter), Aad::from(aad), &mut frame)
                .map_err(|_| BadTag)?;
            plain.extend_from_slice(opened);
            self.counter += 1;
            pos = end;
        }
        buf.drain(..pos);
        Ok(plain)
    }
}

/// Decrypting reader over any `AsyncRead`.
pub struct SecureRead<R> {
    inner: R,
    opener: Opener,
    raw: Vec<u8>,
    plain: Vec<u8>,
    plain_pos: usize,
}

impl<R> SecureRead<R> {
    pub fn new(inner: R, opener: Opener) -> Self {
        Self {
            inner,
            opener,
            raw: Vec::new(),
            plain: Vec::new(),
            plain_pos: 0,
        }
    }
}

impl<R: AsyncRead + Unpin> AsyncRead for SecureRead<R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        out: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = &mut *self;
        loop {
            if this.plain_pos < this.plain.len() {
                let n = out.remaining().min(this.plain.len() - this.plain_pos);
                out.put_slice(&this.plain[this.plain_pos..this.plain_pos + n]);
                this.plain_pos += n;
                return Poll::Ready(Ok(()));
            }
            let mut chunk = [0u8; 4096];
            let mut rb = ReadBuf::new(&mut chunk);
            match Pin::new(&mut this.inner).poll_read(cx, &mut rb) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                Poll::Ready(Ok(())) => {}
            }
            if rb.filled().is_empty() {
                if this.raw.is_empty() {
                    return Poll::Ready(Ok(()));
                }
                return Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "the connection closed in the middle of an encrypted frame",
                )));
            }
            this.raw.extend_from_slice(rb.filled());
            let plain = this.opener.open(&mut this.raw).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidData, "encrypted frame failed its tag")
            })?;
            this.plain = plain;
            this.plain_pos = 0;
        }
    }
}

/// Encrypting writer over any `AsyncWrite`.
pub struct SecureWrite<W> {
    inner: W,
    sealer: Sealer,
    pending: Vec<u8>,
    pending_pos: usize,
}

impl<W> SecureWrite<W> {
    pub fn new(inner: W, sealer: Sealer) -> Self {
        Self {
            inner,
            sealer,
            pending: Vec::new(),
            pending_pos: 0,
        }
    }
}

impl<W: AsyncWrite + Unpin> SecureWrite<W> {
    /// Sends sealed bytes that the inner writer has not taken yet.
    fn drain(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        while self.pending_pos < self.pending.len() {
            let n =
                match Pin::new(&mut self.inner).poll_write(cx, &self.pending[self.pending_pos..]) {
                    Poll::Ready(Ok(n)) => n,
                    Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                    Poll::Pending => return Poll::Pending,
                };
            if n == 0 {
                return Poll::Ready(Err(io::ErrorKind::WriteZero.into()));
            }
            self.pending_pos += n;
        }
        self.pending.clear();
        self.pending_pos = 0;
        Poll::Ready(Ok(()))
    }
}

impl<W: AsyncWrite + Unpin> AsyncWrite for SecureWrite<W> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = &mut *self;
        // Finish the previous buffer before sealing anything new.
        match this.drain(cx) {
            Poll::Ready(Ok(())) => {}
            Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
            Poll::Pending => return Poll::Pending,
        }
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        this.pending = this.sealer.seal(buf);
        this.pending_pos = 0;
        // The bytes are sealed and owned by us now, so they count as written
        // even if the inner writer takes them later.
        if let Poll::Ready(Err(e)) = this.drain(cx) {
            return Poll::Ready(Err(e));
        }
        Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = &mut *self;
        match this.drain(cx) {
            Poll::Ready(Ok(())) => Pin::new(&mut this.inner).poll_flush(cx),
            other => other,
        }
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = &mut *self;
        match this.drain(cx) {
            Poll::Ready(Ok(())) => Pin::new(&mut this.inner).poll_shutdown(cx),
            other => other,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn k() -> [u8; 64] {
        let mut k = [0u8; 64];
        for (i, b) in k.iter_mut().enumerate() {
            *b = i as u8;
        }
        k
    }

    fn text(n: usize) -> Vec<u8> {
        (0..n).map(|i| (i * 7 % 251) as u8).collect()
    }

    #[test]
    fn seal_open_round_trip_3000_bytes() {
        let keys = control_keys(&k());
        let plain = text(3000);
        let mut sealed = Sealer::new(&keys.write).seal(&plain);
        assert_eq!(sealed.len(), 3000 + 3 * 18);
        assert_eq!(u16::from_le_bytes([sealed[0], sealed[1]]), 1024);
        let got = Opener::new(&keys.write).open(&mut sealed).unwrap();
        assert_eq!(got, plain);
        assert!(sealed.is_empty());
    }

    #[test]
    fn open_waits_for_partial_frame() {
        let keys = control_keys(&k());
        let plain = text(1500);
        let sealed = Sealer::new(&keys.write).seal(&plain);
        let first_end = 2 + 1024 + 16;
        let mut opener = Opener::new(&keys.write);
        let mut buf = Vec::new();
        let mut got = Vec::new();
        for (i, b) in sealed.iter().enumerate() {
            buf.push(*b);
            let out = opener.open(&mut buf).unwrap();
            let n = i + 1;
            if n == first_end {
                assert_eq!(out.len(), 1024);
            } else if n == sealed.len() {
                assert_eq!(out.len(), 476);
            } else {
                assert!(out.is_empty(), "output before a frame boundary at {n}");
            }
            got.extend_from_slice(&out);
        }
        assert_eq!(got, plain);
        assert!(buf.is_empty());
    }

    #[test]
    fn bad_tag_is_error() {
        let keys = control_keys(&k());
        let mut sealed = Sealer::new(&keys.write).seal(b"hello");
        let last = sealed.len() - 1;
        sealed[last] ^= 1;
        assert!(Opener::new(&keys.write).open(&mut sealed).is_err());
    }

    #[test]
    fn counters_advance_per_frame() {
        let keys = control_keys(&k());
        let mut s = Sealer::new(&keys.write);
        assert_ne!(s.seal(b"same text"), s.seal(b"same text"));
    }

    #[test]
    fn event_keys_differ_from_control_and_each_other() {
        let c = control_keys(&k());
        let e = event_keys(&k());
        assert_ne!(c.write, e.write);
        assert_ne!(e.write, e.read);
    }

    #[test]
    fn matches_openairplay2_control_channel() {
        let k = k();
        let keys = control_keys(&k);
        let (mut enc, mut dec) = openairplay2::cipher::control_channel(&k);

        let plain = text(2500);
        let sealed = Sealer::new(&keys.write).seal(&plain);
        let (got, used) = dec.decrypt_available(&sealed).unwrap();
        assert_eq!(used, sealed.len());
        assert_eq!(got, plain);

        let mut buf = enc.encrypt(b"RTSP/1.0 200 OK\r\n\r\n");
        let opened = Opener::new(&keys.read).open(&mut buf).unwrap();
        assert_eq!(opened, b"RTSP/1.0 200 OK\r\n\r\n");
    }

    #[tokio::test]
    async fn secure_stream_over_duplex() {
        let keys = control_keys(&k());
        let (a, b) = tokio::io::duplex(64);
        let mut w = SecureWrite::new(a, Sealer::new(&keys.write));
        let mut r = SecureRead::new(b, Opener::new(&keys.write));
        let plain = text(5000);
        let send = plain.clone();
        let writer = tokio::spawn(async move {
            w.write_all(&send).await.unwrap();
            w.flush().await.unwrap();
            w.shutdown().await.unwrap();
        });
        let mut got = Vec::new();
        // A small buffer exercises handing plaintext out over several reads.
        let mut small = [0u8; 100];
        loop {
            let n = r.read(&mut small).await.unwrap();
            if n == 0 {
                break;
            }
            got.extend_from_slice(&small[..n]);
        }
        writer.await.unwrap();
        assert_eq!(got, plain);
    }

    #[tokio::test]
    async fn secure_read_reports_bad_tag() {
        let keys = control_keys(&k());
        let mut sealed = Sealer::new(&keys.write).seal(b"hello");
        sealed[3] ^= 0xff;
        let mut r = SecureRead::new(sealed.as_slice(), Opener::new(&keys.write));
        let mut out = [0u8; 8];
        let err = r.read(&mut out).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }
}
