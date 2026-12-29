//! HTTP obfuscation of simple-obfs: Nginx-identical probe rejection and zero-copy payload handoff.

use std::{
    io::{self, IoSlice, Write},
    pin::Pin,
    task::{Context, Poll, ready},
    time::Duration,
};

use aws_lc_rs::digest;
use base64::{Engine, engine::general_purpose::STANDARD};
use bytes::{Buf, Bytes, BytesMut};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf},
    net::TcpStream,
    time::timeout,
};

const MAX_HEAD: usize = 8 << 10;
const MAX_LINE: usize = 2 << 10;
const KEY_LEN: usize = 24;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reject {
    Silent,
    BadRequest,
    NotFound(bool),
}

pub struct ObfsStream {
    pub(crate) stream: TcpStream,
    rbuf: BytesMut,
    key: Option<[u8; KEY_LEN]>,
    resp: Bytes,
}

pub async fn accept(mut stream: TcpStream) -> Result<ObfsStream, (TcpStream, Reject)> {
    let mut rbuf = BytesMut::with_capacity(MAX_LINE);
    let end = loop {
        if rbuf.len() >= MAX_HEAD {
            return Err((stream, Reject::BadRequest));
        }
        let rem = MAX_HEAD - rbuf.len();
        if rbuf.capacity() == rbuf.len() {
            rbuf.reserve(rem.min(MAX_LINE));
        }
        let from = rbuf.len().saturating_sub(3);
        if !matches!((&mut stream).take(rem as u64).read_buf(&mut rbuf).await, Ok(n) if n > 0) {
            return Err((stream, Reject::Silent));
        }
        let check = rbuf.iter().position(|&b| b == b'\n').unwrap_or(rbuf.len());
        let line = rbuf[..check].strip_suffix(b"\r").unwrap_or(&rbuf[..check]);
        if !rbuf[0].is_ascii_uppercase() || check > MAX_LINE || !line.iter().all(|&b| (0x20..=0x7e).contains(&b)) {
            return Err((stream, Reject::BadRequest));
        }
        if let Some(i) = rbuf[from..].windows(4).position(|w| w == b"\r\n\r\n") {
            break from + i + 4;
        }
    };

    match parse_head(&rbuf[..end - 4]) {
        Ok(key) => {
            rbuf.advance(end);
            Ok(ObfsStream {
                stream,
                rbuf,
                key: Some(key),
                resp: Bytes::new(),
            })
        }
        Err(rej) => Err((stream, rej)),
    }
}

fn parse_head(head: &[u8]) -> Result<[u8; KEY_LEN], Reject> {
    let mut lines = head.split(|&b| b == b'\n');
    let req = lines.next().unwrap_or_default();
    let mut p = req.strip_suffix(b"\r").unwrap_or(req).splitn(3, |&b| b == b' ');
    let (Some(m), Some(t), Some(v)) = (p.next(), p.next(), p.next()) else {
        return Err(Reject::BadRequest);
    };
    let ok_t = !t.is_empty() && (t[0] == b'/' || t == b"*" || t.starts_with(b"http://"));
    if m.is_empty() || !m.iter().all(u8::is_ascii_uppercase) || !ok_t || !matches!(v, b"HTTP/1.1" | b"HTTP/1.0") {
        return Err(Reject::BadRequest);
    }
    let mut ws_key = None;
    for raw in lines {
        let line = raw.strip_suffix(b"\r").unwrap_or(raw);
        let i = line.iter().position(|&b| b == b':').ok_or(Reject::BadRequest)?;
        let (name, val) = (&line[..i], line[i + 1..].trim_ascii());
        if name.is_empty() || name.iter().any(|&b| b <= b' ' || b == 0x7f) {
            return Err(Reject::BadRequest);
        }
        if name.eq_ignore_ascii_case(b"sec-websocket-key")
            && val.len() == KEY_LEN
            && val.iter().all(u8::is_ascii_graphic)
        {
            ws_key = val.try_into().ok();
        }
    }
    if m == b"HEAD" {
        return Err(Reject::NotFound(true));
    }
    (m == b"GET" && v == b"HTTP/1.1")
        .then_some(ws_key)
        .flatten()
        .ok_or(Reject::NotFound(false))
}

pub async fn respond_reject(mut stream: TcpStream, reject: Reject) {
    let (status, head_only) = match reject {
        Reject::Silent => return,
        Reject::BadRequest => ("400 Bad Request", false),
        Reject::NotFound(h) => ("404 Not Found", h),
    };
    let body = format!(
        "<html>\r\n<head><title>{status}</title></head>\r\n<body>\r\n<center><h1>{status}</h1></center>\r\n<hr><center>nginx</center>\r\n</body>\r\n</html>\r\n"
    );
    let mut out = Vec::with_capacity(320);
    _ = write!(
        out,
        "HTTP/1.1 {status}\r\nServer: nginx\r\nDate: {}\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        crate::now_cached(true),
        body.len(),
    );
    if !head_only {
        out.extend_from_slice(body.as_bytes());
    }
    if timeout(Duration::from_secs(2), async {
        stream.write_all(&out).await?;
        stream.shutdown().await
    })
    .await
    .is_ok()
    {
        _ = timeout(Duration::from_millis(200), async {
            let (mut sink, mut n_total) = ([0u8; 2048], 0);
            while n_total < 16 << 10 && matches!(stream.read(&mut sink).await, Ok(n) if n > 0 && { n_total += n; true })
            {
            }
        })
        .await;
    }
}

fn upgrade_response(key: [u8; KEY_LEN]) -> Bytes {
    let mut sha1 = digest::Context::new(&digest::SHA1_FOR_LEGACY_USE_ONLY);
    sha1.update(&key);
    sha1.update(b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
    let mut accept = [0u8; 28];
    _ = STANDARD.encode_slice(sha1.finish().as_ref(), &mut accept);
    format!(
        "HTTP/1.1 101 Switching Protocols\r\nServer: nginx\r\nDate: {}\r\nConnection: upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Accept: {}\r\n\r\n",
        crate::now_cached(true),
        std::str::from_utf8(&accept).unwrap_or_default(),
    )
    .into()
}

impl AsyncRead for ObfsStream {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if this.rbuf.is_empty() {
            return Pin::new(&mut this.stream).poll_read(cx, buf);
        }
        let n = this.rbuf.len().min(buf.remaining());
        buf.put_slice(&this.rbuf[..n]);
        this.rbuf.advance(n);
        if this.rbuf.is_empty() {
            this.rbuf = BytesMut::new();
        }
        Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for ObfsStream {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if let Some(key) = this.key.take() {
            this.resp = upgrade_response(key);
        }
        while !this.resp.is_empty() {
            let slices = [IoSlice::new(&this.resp), IoSlice::new(buf)];
            let n = ready!(Pin::new(&mut this.stream).poll_write_vectored(cx, &slices))?;
            if n == 0 {
                return Poll::Ready(Err(io::ErrorKind::WriteZero.into()));
            }
            if n >= this.resp.len() {
                let written = n - this.resp.len();
                this.resp = Bytes::new();
                if written > 0 || buf.is_empty() {
                    return Poll::Ready(Ok(written));
                }
                break;
            }
            this.resp.advance(n);
        }
        Pin::new(&mut this.stream).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.key.is_some() || !self.resp.is_empty() {
            ready!(self.as_mut().poll_write(cx, &[]))?;
        }
        Pin::new(&mut self.get_mut().stream).poll_shutdown(cx)
    }
}
