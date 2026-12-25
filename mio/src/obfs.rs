//! HTTP obfuscation of simple-obfs: lazy RFC 6455 101 response coalesced with the first payload write.

use std::{
    io::{self, IoSlice, Write},
    pin::Pin,
    sync::{
        LazyLock,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll, ready},
    time::Duration,
};

use aws_lc_rs::{digest, rand};
use base64::{Engine, engine::general_purpose::STANDARD};
use bytes::{Buf, BytesMut};
use socket2::SockRef;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, ReadBuf},
    net::TcpStream,
};

const MAX_HEAD: usize = 8 << 10;
const KEY_LEN: usize = 24;

static NGINX_VER: LazyLock<String> = LazyLock::new(|| {
    let mut b = [0u8; 2];
    rand::fill(&mut b).expect("system rng");
    format!("1.{}.{}", 20 + b[0] % 8, b[1] % 4)
});

enum Resp {
    Pending(Option<[u8; KEY_LEN]>),
    Writing(Vec<u8>, usize),
    Sent,
}

pub struct ObfsStream {
    pub(crate) stream: TcpStream,
    early: BytesMut,
    resp: Resp,
    reset_on_drop: AtomicBool,
}

impl Drop for ObfsStream {
    fn drop(&mut self) {
        if *self.reset_on_drop.get_mut() {
            _ = SockRef::from(&self.stream).set_linger(Some(Duration::ZERO));
        }
    }
}

pub async fn accept(stream: TcpStream) -> io::Result<ObfsStream> {
    let mut obfs = ObfsStream {
        stream,
        early: BytesMut::new(),
        resp: Resp::Pending(None),
        reset_on_drop: AtomicBool::new(true),
    };
    let mut head = BytesMut::with_capacity(2048);
    let end = loop {
        if head.len() >= MAX_HEAD {
            return Err(io::Error::other("request head too large"));
        }
        let rem = MAX_HEAD - head.len();
        if head.capacity() == head.len() {
            head.reserve(rem.min(head.len()));
        }
        let from = head.len().saturating_sub(3);
        if (&mut obfs.stream).take(rem as u64).read_buf(&mut head).await? == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        if let Some(i) = head[from..].windows(4).position(|w| w == b"\r\n\r\n") {
            break from + i + 4;
        }
    };
    obfs.early = BytesMut::from(&head[end..]);
    obfs.resp = Resp::Pending(head[..end].split(|&b| b == b'\n').find_map(|line| {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        let (name, val) = line.split_at(line.iter().position(|&b| b == b':')?);
        let key = val[1..].trim_ascii();
        (name.trim_ascii().eq_ignore_ascii_case(b"sec-websocket-key")
            && key.len() == KEY_LEN
            && key.iter().all(u8::is_ascii_graphic))
        .then(|| key.try_into().ok())
        .flatten()
    }));
    Ok(obfs)
}

fn upgrade_response(key: Option<[u8; KEY_LEN]>) -> Vec<u8> {
    let key = key.unwrap_or_else(|| {
        let (mut raw, mut enc) = ([0u8; 16], [0u8; KEY_LEN]);
        rand::fill(&mut raw).expect("system rng");
        _ = STANDARD.encode_slice(raw, &mut enc);
        enc
    });
    let mut sha1 = digest::Context::new(&digest::SHA1_FOR_LEGACY_USE_ONLY);
    sha1.update(&key);
    sha1.update(b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
    let mut accept = [0u8; 28];
    _ = STANDARD.encode_slice(sha1.finish().as_ref(), &mut accept);
    let mut out = Vec::with_capacity(224);
    _ = write!(
        out,
        "HTTP/1.1 101 Switching Protocols\r\nServer: nginx/{}\r\nDate: {}\r\nConnection: upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Accept: {}\r\n\r\n",
        *NGINX_VER,
        crate::now_cached(true),
        std::str::from_utf8(&accept).unwrap_or_default(),
    );
    out
}

impl ObfsStream {
    pub fn disarm_reset(&self) {
        self.reset_on_drop.store(false, Ordering::Relaxed);
    }

    fn poll_response(&mut self, cx: &mut Context<'_>, data: &[u8]) -> Poll<io::Result<usize>> {
        if let Resp::Pending(key) = self.resp {
            self.resp = Resp::Writing(upgrade_response(key), 0);
        }
        loop {
            let Resp::Writing(resp, pos) = &mut self.resp else {
                return Poll::Ready(Ok(0));
            };
            let rest = &resp[*pos..];
            let n =
                ready!(Pin::new(&mut self.stream).poll_write_vectored(cx, &[IoSlice::new(rest), IoSlice::new(data)]))?;
            if n == 0 {
                return Poll::Ready(Err(io::ErrorKind::WriteZero.into()));
            }
            if n < rest.len() {
                *pos += n;
                continue;
            }
            let written = n - rest.len();
            self.resp = Resp::Sent;
            return Poll::Ready(Ok(written));
        }
    }
}

impl AsyncRead for ObfsStream {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if this.early.is_empty() {
            return Pin::new(&mut this.stream).poll_read(cx, buf);
        }
        let n = this.early.len().min(buf.remaining());
        buf.put_slice(&this.early[..n]);
        this.early.advance(n);
        if this.early.is_empty() {
            this.early = BytesMut::new();
        }
        Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for ObfsStream {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if !matches!(this.resp, Resp::Sent) {
            let n = ready!(this.poll_response(cx, buf))?;
            if n > 0 || buf.is_empty() {
                return Poll::Ready(Ok(n));
            }
        }
        Pin::new(&mut this.stream).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().stream).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if !matches!(this.resp, Resp::Sent) {
            ready!(this.poll_response(cx, &[]))?;
        }
        Pin::new(&mut this.stream).poll_shutdown(cx)
    }
}
