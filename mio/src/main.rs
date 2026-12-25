//! mio runs a Shadowsocks 2022 server behind the HTTP obfuscation of simple-obfs and sends all traffic out directly.

mod obfs;

use std::{
    borrow::Cow,
    collections::HashMap,
    fmt,
    fs::{File, OpenOptions},
    io::{self, ErrorKind, Write},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    os::unix::{
        fs::{FileExt, OpenOptionsExt},
        io::AsRawFd,
    },
    process::exit,
    sync::{
        Arc, Mutex, PoisonError, RwLock,
        atomic::{AtomicUsize, Ordering},
        mpsc::{self, SyncSender},
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use base64::{Engine, engine::general_purpose::STANDARD};
use log::{Level, LevelFilter, Log, Metadata, Record, error, info, warn};
use shadowsocks::{
    ServerConfig,
    config::{Mode, ServerType},
    context::{Context, SharedContext},
    crypto::CipherKind,
    dns_resolver::{DnsResolve, DnsResolver},
    net::{ConnectOpts, TcpSocketOpts, TcpStream as OutboundTcpStream, is_dual_stack_addr},
    relay::tcprelay::{ProxyServerStream, utils::copy_encrypted_bidirectional},
};
use shadowsocks_service::server::ServerBuilder;
use socket2::{Domain, Protocol, SockRef, Socket, TcpKeepalive, Type};
use tokio::{
    net::{TcpListener, TcpStream},
    signal::unix::{SignalKind, signal},
    sync::Semaphore,
    task::JoinHandle,
    time::{sleep, timeout},
};

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

const VERSION: &str = match option_env!("MIO_VERSION") {
    Some(v) => v,
    None => "dev",
};
const USAGE: &str = "usage: mio -c <config> -o <log file> [-l warning|info] [-t]\n       mio -v";
const MAX_LOG_SIZE: u64 = 128 << 10;
const TIMEOUT_10S: Duration = Duration::from_secs(10);
const KEEPALIVE: Duration = Duration::from_secs(15);

static TIME_CACHE: Mutex<[(u64, String); 2]> = Mutex::new([(u64::MAX, String::new()), (u64::MAX, String::new())]);

/// Per-second cached timestamp via POSIX strftime (Rust never calls setlocale, so UTC HTTP dates are always English ASCII).
pub(crate) fn now_cached(utc: bool) -> String {
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let idx = usize::from(utc);
    let mut cache = TIME_CACHE.lock().unwrap_or_else(PoisonError::into_inner);
    if cache[idx].0 != secs {
        let fmt = if utc {
            c"%a, %d %b %Y %H:%M:%S GMT"
        } else {
            c"%Y-%m-%d %H:%M:%S"
        };
        let mut buf = [0u8; 64];
        // SAFETY: gmtime_r/localtime_r fills tm before strftime bounds output to buf.len().
        let n = unsafe {
            let t = secs as _;
            let mut tm = std::mem::zeroed();
            let p = if utc {
                libc::gmtime_r(&t, &mut tm)
            } else {
                libc::localtime_r(&t, &mut tm)
            };
            if p.is_null() {
                0
            } else {
                libc::strftime(buf.as_mut_ptr().cast(), buf.len(), fmt.as_ptr(), &tm)
            }
        };
        cache[idx] = (secs, String::from_utf8_lossy(&buf[..n]).into_owned());
    }
    cache[idx].1.clone()
}

enum LogMsg {
    Line(String),
    Flush(SyncSender<()>),
}
struct Logger {
    tx: SyncSender<LogMsg>,
    dropped: Arc<AtomicUsize>,
}

fn log_level(meta: &Metadata) -> Option<Level> {
    let t = meta.target();
    if t == "mio" || t.starts_with("mio::") {
        Some(meta.level())
    } else {
        (meta.level() < Level::Info).then_some(Level::Info)
    }
}

impl Log for Logger {
    fn enabled(&self, meta: &Metadata) -> bool {
        log_level(meta).is_some_and(|l| l <= log::max_level())
    }
    fn log(&self, record: &Record) {
        let Some(l) = log_level(record.metadata()).filter(|l| *l <= log::max_level()) else {
            return;
        };
        let tag = match l {
            Level::Error => "ERROR",
            Level::Warn => "WARNING",
            _ => "INFO",
        };
        let line = format!("{} [{tag}] {}\n", now_cached(false), record.args());
        if self.tx.try_send(LogMsg::Line(line)).is_err() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }
    fn flush(&self) {
        let (tx, rx) = mpsc::sync_channel(0);
        if self.tx.send(LogMsg::Flush(tx)).is_ok() {
            _ = rx.recv();
        }
    }
}

fn trim_log(mut file: &File) -> u64 {
    // SAFETY: file is an open descriptor for the duration of the flock pair.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return file.metadata().map_or(0, |m| m.len());
    }
    let res = (|| {
        let size = file.metadata().ok()?.len();
        if size <= MAX_LOG_SIZE {
            return Some(size);
        }
        let mut tail = vec![0; (MAX_LOG_SIZE / 2) as usize];
        let n = file.read_at(&mut tail, size - MAX_LOG_SIZE / 2).unwrap_or(0);
        let start = tail[..n].iter().position(|&b| b == b'\n').map_or(n, |i| i + 1);
        let kept = &tail[start..n];
        (file.set_len(0).is_ok() && file.write_all(kept).is_ok()).then_some(kept.len() as u64)
    })();
    unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
    res.unwrap_or_else(|| file.metadata().map_or(0, |m| m.len()))
}

fn init_logger(path: &str) -> io::Result<()> {
    let mut file = OpenOptions::new()
        .read(true)
        .append(true)
        .create(true)
        .mode(0o600)
        .open(path)?;
    // Warm up timezone while descriptors are free: musl caches the first lookup result.
    now_cached(false);
    let (tx, rx) = mpsc::sync_channel(256);
    let dropped = Arc::new(AtomicUsize::new(0));
    let wd = dropped.clone();
    thread::Builder::new().name("mio-log".into()).spawn(move || {
        let mut size = file.metadata().map_or(0, |m| m.len());
        while let Ok(msg) = rx.recv() {
            let lost = wd.swap(0, Ordering::Relaxed);
            if lost > 0 {
                let s = format!("{} [WARNING] dropped {lost} log lines\n", now_cached(false));
                if file.write_all(s.as_bytes()).is_ok() {
                    size = size.saturating_add(s.len() as u64);
                }
            }
            match msg {
                LogMsg::Line(line) => {
                    if file.write_all(line.as_bytes()).is_ok() {
                        size = size.saturating_add(line.len() as u64);
                    }
                    if size > MAX_LOG_SIZE {
                        size = trim_log(&file);
                    }
                }
                LogMsg::Flush(done) => _ = done.send(()),
            }
        }
    })?;
    log::set_logger(Box::leak(Box::new(Logger { tx, dropped }))).expect("logger set once");
    log::set_max_level(LevelFilter::Warn);
    Ok(())
}

#[derive(serde::Deserialize)]
struct ConfigFile {
    port: u16,
    password: String,
    cipher: String,
}

fn parse_config(raw: ConfigFile) -> Result<(SocketAddr, String, CipherKind), String> {
    let method = raw
        .cipher
        .parse::<CipherKind>()
        .ok()
        .filter(CipherKind::is_aead_2022)
        .ok_or_else(|| format!("unsupported cipher: {:?}", raw.cipher))?;
    let size = method.key_len();
    match STANDARD.decode(&raw.password) {
        Ok(k) if k.len() == size && STANDARD.encode(&k) == raw.password => Ok((
            SocketAddr::new(Ipv6Addr::UNSPECIFIED.into(), raw.port),
            raw.password,
            method,
        )),
        _ => Err(format!("the password of {method} must be a {size}-byte key in base64")),
    }
}

type DnsEntry = (Arc<[IpAddr]>, Instant);
struct CachedDns(RwLock<HashMap<String, DnsEntry>>);

impl DnsResolve for CachedDns {
    async fn resolve(&self, addr: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
        if let Ok(ip) = addr.parse::<IpAddr>() {
            return Ok(vec![SocketAddr::new(ip, port)]);
        }
        let key: Cow<'_, str> = if addr.ends_with('.') || addr.bytes().any(|b| b.is_ascii_uppercase()) {
            Cow::Owned(addr.trim_end_matches('.').to_ascii_lowercase())
        } else {
            Cow::Borrowed(addr)
        };
        let now = Instant::now();
        if let Some((ips, exp)) = self.0.read().unwrap_or_else(PoisonError::into_inner).get(key.as_ref())
            && *exp > now
        {
            return Ok(ips.iter().map(|&ip| SocketAddr::new(ip, port)).collect());
        }
        let addrs = timeout(TIMEOUT_10S, tokio::net::lookup_host((key.as_ref(), 0)))
            .await
            .map_err(|_| io::Error::new(ErrorKind::TimedOut, format!("dns timeout for {addr}")))??;
        let mut ips = Vec::new();
        for a in addrs {
            if !ips.contains(&a.ip()) {
                ips.push(a.ip());
            }
        }
        if ips.is_empty() {
            return Err(io::Error::new(ErrorKind::NotFound, format!("no address for {addr}")));
        }
        let out = ips.iter().map(|&ip| SocketAddr::new(ip, port)).collect();
        let mut cache = self.0.write().unwrap_or_else(PoisonError::into_inner);
        let now = Instant::now();
        if cache.len() >= 1024 && !cache.contains_key(key.as_ref()) {
            cache.retain(|_, (_, exp)| *exp > now);
            if cache.len() >= 1024
                && let Some(old) = cache.iter().min_by_key(|(_, (_, e))| *e).map(|(k, _)| k.clone())
            {
                cache.remove(&old);
            }
        }
        cache.insert(key.into_owned(), (Arc::from(ips), now + Duration::from_secs(60)));
        Ok(out)
    }
}

#[cfg(target_os = "linux")]
fn set_sockopt<S: std::os::fd::AsRawFd, T>(sock: &S, level: libc::c_int, name: libc::c_int, val: T) {
    // SAFETY: sock is an open descriptor and val is a stack value of matching size.
    unsafe {
        libc::setsockopt(
            sock.as_raw_fd(),
            level,
            name,
            (&raw const val).cast(),
            std::mem::size_of::<T>() as libc::socklen_t,
        );
    }
}

fn listen_tcp(addr: SocketAddr) -> io::Result<TcpListener> {
    let bind = |addr: SocketAddr| -> io::Result<TcpListener> {
        let sock = Socket::new(Domain::for_address(addr), Type::STREAM, Some(Protocol::TCP))?;
        sock.set_reuse_address(true)?;
        sock.set_nonblocking(true)?;
        if is_dual_stack_addr(&addr) {
            sock.set_only_v6(false)?;
        }
        sock.bind(&addr.into())?;
        sock.listen(1024)?;
        #[cfg(target_os = "linux")]
        set_sockopt(&sock, libc::IPPROTO_TCP, libc::TCP_FASTOPEN, 1024 as libc::c_int);
        TcpListener::from_std(sock.into())
    };
    match bind(addr) {
        Ok(l) => Ok(l),
        Err(e) if addr.ip() == IpAddr::V6(Ipv6Addr::UNSPECIFIED) && e.raw_os_error() == Some(libc::EAFNOSUPPORT) => {
            let v4 = SocketAddr::new(Ipv4Addr::UNSPECIFIED.into(), addr.port());
            warn!("[TCP] IPv6 unavailable, falling back to {v4}");
            bind(v4)
        }
        Err(e) => Err(e),
    }
}

struct HandshakeSlots(Mutex<(usize, HashMap<IpAddr, usize>)>, usize, usize);
struct HandshakePermit(Arc<HandshakeSlots>, IpAddr);

impl HandshakeSlots {
    fn acquire(self: &Arc<Self>, ip: IpAddr) -> Result<HandshakePermit, &'static str> {
        let bucket = match ip {
            IpAddr::V4(v4) => IpAddr::V4(v4),
            IpAddr::V6(v6) => IpAddr::V6(Ipv6Addr::from(u128::from(v6) & !0xffff_ffff_ffff_ffff)),
        };
        let mut s = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if s.0 >= self.1 {
            return Err("too many handshakes");
        }
        let n = s.1.entry(bucket).or_insert(0);
        if *n >= self.2 {
            return Err("too many handshakes from peer");
        }
        *n += 1;
        s.0 += 1;
        Ok(HandshakePermit(self.clone(), bucket))
    }
}

impl Drop for HandshakePermit {
    fn drop(&mut self) {
        let mut s = self.0.0.lock().unwrap_or_else(PoisonError::into_inner);
        s.0 = s.0.saturating_sub(1);
        if let Some(n) = s.1.get_mut(&self.1) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                s.1.remove(&self.1);
            }
        }
    }
}

fn is_transient_accept(err: &io::Error) -> bool {
    let by_kind = matches!(
        err.kind(),
        ErrorKind::ConnectionReset
            | ErrorKind::ConnectionAborted
            | ErrorKind::BrokenPipe
            | ErrorKind::NotConnected
            | ErrorKind::Interrupted
    );
    #[cfg(target_os = "linux")]
    let by_os = matches!(
        err.raw_os_error(),
        Some(libc::EPROTO | libc::ENETDOWN | libc::EHOSTDOWN | libc::EHOSTUNREACH | libc::ENETUNREACH)
    );
    #[cfg(not(target_os = "linux"))]
    let by_os = false;
    by_kind || by_os
}

struct TcpState {
    context: SharedContext,
    method: CipherKind,
    key: Box<[u8]>,
    connect: ConnectOpts,
    connections: Arc<Semaphore>,
}

async fn serve_tcp(listener: TcpListener, method: CipherKind, key: Box<[u8]>, resolver: Arc<DnsResolver>) {
    let mut ctx = Context::new(ServerType::Server);
    ctx.set_dns_resolver(resolver);
    let state = Arc::new(TcpState {
        context: Arc::new(ctx),
        method,
        key,
        connect: ConnectOpts {
            tcp: TcpSocketOpts {
                nodelay: true,
                keepalive: Some(KEEPALIVE),
                ..Default::default()
            },
            ..Default::default()
        },
        connections: Arc::new(Semaphore::new(4096)),
    });
    let slots = Arc::new(HandshakeSlots(Mutex::new((0, HashMap::new())), 256, 16));
    let (mut delay, mut last_reject, mut suppressed) = (Duration::ZERO, None::<Instant>, 0u64);

    loop {
        let (stream, source) = match listener.accept().await {
            Ok(a) => a,
            Err(e) if is_transient_accept(&e) => continue,
            Err(e) => {
                if delay.is_zero() {
                    error!("[TCP] accept error: {e}; retrying");
                }
                delay = (delay * 2).clamp(Duration::from_millis(5), Duration::from_secs(1));
                sleep(delay).await;
                continue;
            }
        };
        delay = Duration::ZERO;
        let source = SocketAddr::new(source.ip().to_canonical(), source.port());
        match slots.acquire(source.ip()) {
            Ok(permit) => _ = tokio::spawn(relay_tcp(state.clone(), stream, source, permit)),
            Err(reason) => {
                _ = SockRef::from(&stream).set_linger(Some(Duration::ZERO));
                let now = Instant::now();
                if last_reject.is_none_or(|t| now.duration_since(t) >= Duration::from_secs(5)) {
                    info!("[TCP] {source} rejected: {reason} (suppressed {suppressed})");
                    (last_reject, suppressed) = (Some(now), 0);
                } else {
                    suppressed += 1;
                }
            }
        }
    }
}

async fn relay_tcp(state: Arc<TcpState>, stream: TcpStream, source: SocketAddr, permit: HandshakePermit) {
    let res = timeout(TIMEOUT_10S, async {
        let mut client = ProxyServerStream::from_stream(
            state.context.clone(),
            obfs::accept(stream).await?,
            state.method,
            &state.key,
        );
        let target = client.handshake().await?;
        Ok::<_, io::Error>((client, target))
    })
    .await;
    let (mut client, target) = match res {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => return info!("[TCP] {source} handshake error: {e}"),
        Err(_) => return info!("[TCP] {source} handshake error: timed out"),
    };
    drop(permit);
    client.get_ref().disarm_reset();
    let sock = SockRef::from(&client.get_ref().stream);
    _ = sock.set_tcp_nodelay(true);
    let ka = TcpKeepalive::new().with_time(KEEPALIVE).with_interval(KEEPALIVE);
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let ka = ka.with_retries(3);
    _ = sock.set_tcp_keepalive(&ka);
    #[cfg(target_os = "linux")]
    set_sockopt(
        &client.get_ref().stream,
        libc::IPPROTO_TCP,
        libc::TCP_USER_TIMEOUT,
        45_000 as libc::c_uint,
    );

    let Ok(_conn) = state.connections.clone().try_acquire_owned() else {
        return warn!("[TCP] {source} --> {target} rejected: connection limit reached");
    };
    let mut remote = match timeout(
        TIMEOUT_10S,
        OutboundTcpStream::connect_remote_with_opts(&state.context, &target, &state.connect),
    )
    .await
    {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => return warn!("[TCP] {source} --> {target} error: {e}"),
        Err(_) => return warn!("[TCP] {source} --> {target} error: timed out"),
    };
    #[cfg(target_os = "linux")]
    {
        set_sockopt(&remote, libc::IPPROTO_TCP, libc::TCP_KEEPCNT, 3 as libc::c_int);
        set_sockopt(
            &remote,
            libc::IPPROTO_TCP,
            libc::TCP_USER_TIMEOUT,
            45_000 as libc::c_uint,
        );
    }
    info!("[TCP] {source} --> {target}");
    _ = copy_encrypted_bidirectional(state.method, &mut client, &mut remote).await;
}

async fn start(
    listen: SocketAddr,
    password: &str,
    method: CipherKind,
) -> io::Result<(SocketAddr, [JoinHandle<()>; 2])> {
    let listener = listen_tcp(listen)?;
    let addr = listener.local_addr()?;
    if is_dual_stack_addr(&addr) {
        let sock = Socket::new(Domain::IPV6, Type::DGRAM, None)?;
        sock.set_only_v6(false)?;
        sock.bind(&addr.into())?;
    }
    let resolver = Arc::new(DnsResolver::custom_resolver(CachedDns(RwLock::default())));
    let mut server = ServerConfig::new(addr, password, method).map_err(io::Error::other)?;
    let key: Box<[u8]> = server.key().into();
    server.set_mode(Mode::UdpOnly);
    let mut udp = ServerBuilder::new(server);
    udp.set_dns_resolver(resolver.clone());
    udp.set_udp_expiry_duration(Duration::from_secs(60));
    udp.set_udp_capacity(1024);
    let udp = udp.build().await?;
    Ok((
        addr,
        [
            tokio::spawn(serve_tcp(listener, method, key, resolver)),
            tokio::spawn(async move {
                if let Err(e) = udp.run().await {
                    error!("UDP server stopped: {e}");
                }
            }),
        ],
    ))
}

fn fatal(msg: impl fmt::Display) -> ! {
    error!("{msg}");
    log::logger().flush();
    exit(1);
}

fn main() {
    let (mut cfg_path, mut lvl, mut out, mut test, mut ver) = (None, None, None, false, false);
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "-c" => cfg_path = it.next(),
            "-l" => lvl = it.next(),
            "-o" => out = it.next(),
            "-t" => test = true,
            "-v" => ver = true,
            _ => {
                eprintln!("{USAGE}");
                exit(2);
            }
        }
    }
    if ver {
        return println!("mio {VERSION}");
    }
    let (Some(cfg_path), Some(out)) = (cfg_path, out) else {
        eprintln!("{USAGE}");
        exit(2);
    };
    if let Err(e) = init_logger(&out) {
        eprintln!("Failed to open log file: {e}");
        exit(1);
    }
    log::set_max_level(match lvl.as_deref().unwrap_or("warning") {
        "warning" => LevelFilter::Warn,
        "info" => LevelFilter::Info,
        other => fatal(format!("Invalid log level: {other}")),
    });
    let (listen, password, method) = std::fs::read(&cfg_path)
        .map_err(|e| format!("{cfg_path}: {e}"))
        .and_then(|d| serde_json::from_slice::<ConfigFile>(&d).map_err(|e| e.to_string()))
        .and_then(parse_config)
        .unwrap_or_else(|e| fatal(format!("Invalid config: {e}")));
    if test {
        return log::logger().flush();
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap_or_else(|e| fatal(format!("Failed to start: {e}")));
    rt.block_on(async {
        let (addr, [tcp, udp]) = start(listen, &password, method)
            .await
            .unwrap_or_else(|e| fatal(format!("Failed to start: {e}")));
        let (Ok(mut term), Ok(mut int)) = (signal(SignalKind::terminate()), signal(SignalKind::interrupt())) else {
            fatal("Failed to start: unable to handle signals");
        };
        info!("mio {VERSION} started: TCP and UDP on {addr}");
        tokio::select! {
            _ = term.recv() => {}
            _ = int.recv() => {}
            _ = tcp => { log::logger().flush(); exit(1); }
            _ = udp => { log::logger().flush(); exit(1); }
        }
    });
    log::logger().flush();
    rt.shutdown_background();
}

#[cfg(test)]
mod tests {
    use std::{
        pin::Pin,
        task::{Context, Poll, ready},
    };

    use shadowsocks::{
        context::Context as SsContext,
        relay::{
            socks5::Address,
            tcprelay::ProxyClientStream,
            udprelay::{ProxySocket, options::UdpSocketControlData},
        },
    };
    use tokio::{
        io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf},
        net::UdpSocket,
    };

    use super::*;

    const KEY: &str = "tZr561EnTV6LPmRm+ONfCw==";
    const METHOD: CipherKind = CipherKind::AEAD2022_BLAKE3_AES_128_GCM;

    struct ObfsClient(TcpStream, Vec<u8>, bool);

    impl AsyncRead for ObfsClient {
        fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
            let this = self.get_mut();
            while !this.2 {
                let mut c = [0; 1024];
                let mut rb = ReadBuf::new(&mut c);
                ready!(Pin::new(&mut this.0).poll_read(cx, &mut rb))?;
                if rb.filled().is_empty() {
                    return Poll::Ready(Err(ErrorKind::UnexpectedEof.into()));
                }
                this.1.extend_from_slice(rb.filled());
                if let Some(i) = this.1.windows(4).position(|w| w == b"\r\n\r\n") {
                    this.1.drain(..i + 4);
                    this.2 = true;
                }
            }
            if this.1.is_empty() {
                return Pin::new(&mut this.0).poll_read(cx, buf);
            }
            let n = this.1.len().min(buf.remaining());
            buf.put_slice(&this.1[..n]);
            this.1.drain(..n);
            Poll::Ready(Ok(()))
        }
    }

    impl AsyncWrite for ObfsClient {
        fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
            Pin::new(&mut self.get_mut().0).poll_write(cx, buf)
        }
        fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.get_mut().0).poll_flush(cx)
        }
        fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.get_mut().0).poll_shutdown(cx)
        }
    }

    async fn obfs_echo(ctx: SharedContext, srv: SocketAddr, cfg: &ServerConfig, dest: Address, data: &[u8]) -> Vec<u8> {
        let mut s = TcpStream::connect(srv).await.unwrap();
        s.write_all(b"GET / HTTP/1.1\r\nHost: example.com\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n")
            .await
            .unwrap();
        let mut c = ProxyClientStream::from_stream(ctx, ObfsClient(s, Vec::new(), false), cfg, dest);
        let first = data.len().min(1000);
        c.write_all(&data[..first]).await.unwrap();
        if first < data.len() {
            c.write_all(&data[first..]).await.unwrap();
        }
        c.shutdown().await.unwrap();
        let mut out = Vec::new();
        timeout(Duration::from_secs(5), c.read_to_end(&mut out))
            .await
            .unwrap()
            .unwrap();
        out
    }

    #[test]
    fn unit_config_logger_and_limiter() {
        let ok = |p: &str, c: &str| {
            parse_config(ConfigFile {
                port: 6160,
                password: p.into(),
                cipher: c.into(),
            })
        };
        assert_eq!(
            ok(KEY, "2022-blake3-aes-128-gcm").unwrap().0,
            "[::]:6160".parse().unwrap()
        );
        let k32 = "VtVaE4cpmqL6LQbWolhOfQm2OAUhZ/l1EXKS5wo5+g4=";
        assert!(ok(k32, "2022-blake3-chacha20-poly1305").is_ok() && ok(k32, "2022-blake3-aes-256-gcm").is_ok());
        for (p, c) in [
            (KEY, "aes-128-gcm"),
            (KEY, "none"),
            (KEY, "2022-blake3-aes-256-gcm"),
            ("tZr561EnTV6LPmRm+ONfCx==", "2022-blake3-aes-128-gcm"),
            (&format!("{KEY}\n"), "2022-blake3-aes-128-gcm"),
            ("", "2022-blake3-aes-128-gcm"),
        ] {
            assert!(ok(p, c).is_err());
        }

        let path = std::env::temp_dir().join(format!("mio-log-{}", std::process::id()));
        _ = std::fs::remove_file(&path);
        let mut file = OpenOptions::new()
            .read(true)
            .append(true)
            .create(true)
            .open(&path)
            .unwrap();
        for i in 0..10000 {
            writeln!(file, "line {i:05} of the log").unwrap();
        }
        let trimmed = trim_log(&file);
        let data = std::fs::read_to_string(&path).unwrap();
        _ = std::fs::remove_file(&path);
        assert!(
            trimmed == data.len() as u64
                && trimmed <= MAX_LOG_SIZE / 2
                && data.starts_with("line ")
                && data.ends_with("line 09999 of the log\n")
        );
        assert_eq!(
            log_level(
                &Metadata::builder()
                    .target("shadowsocks_service::server")
                    .level(Level::Error)
                    .build()
            ),
            Some(Level::Info)
        );
        assert_eq!(
            log_level(
                &Metadata::builder()
                    .target("shadowsocks_service::server")
                    .level(Level::Info)
                    .build()
            ),
            None
        );
        assert_eq!(
            log_level(&Metadata::builder().target("mio::tcp").level(Level::Warn).build()),
            Some(Level::Warn)
        );

        let slots = Arc::new(HandshakeSlots(Mutex::new((0, HashMap::new())), 3, 2));
        let (a, b, b2): (IpAddr, IpAddr, IpAddr) = (
            "198.51.100.1".parse().unwrap(),
            "2001:db8:1:2::1".parse().unwrap(),
            "2001:db8:1:2::99".parse().unwrap(),
        );
        let (p1, p2) = (slots.acquire(a).unwrap(), slots.acquire(a).unwrap());
        assert!(slots.acquire(a).is_err());
        let p3 = slots.acquire(b).unwrap();
        assert!(slots.acquire(b2).is_err());
        drop((p1, p2, p3));
        assert_eq!(slots.0.lock().unwrap().0, 0);
        assert!(is_transient_accept(&io::Error::from(ErrorKind::ConnectionReset)));
        assert!(!is_transient_accept(&io::Error::from_raw_os_error(libc::EMFILE)));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn e2e_obfs_tcp_udp_dns_and_limits() {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (mut c, s) = (
            TcpStream::connect(l.local_addr().unwrap()).await.unwrap(),
            l.accept().await.unwrap().0,
        );
        c.write_all(b"GET / HTTP/1.1\r\nsec-websocket-key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\nfirst")
            .await
            .unwrap();
        let mut s = obfs::accept(s).await.unwrap();
        s.disarm_reset();
        let mut first = [0; 5];
        s.read_exact(&mut first).await.unwrap();
        assert_eq!(&first, b"first");
        s.write_all(b"reply").await.unwrap();
        s.shutdown().await.unwrap();
        let mut resp = String::new();
        c.read_to_string(&mut resp).await.unwrap();
        assert!(
            resp.starts_with("HTTP/1.1 101 Switching Protocols\r\n")
                && resp.contains("\r\nSec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\r\n")
                && resp.ends_with("\r\n\r\nreply")
        );

        let (addr, _tasks) = start("127.0.0.1:0".parse().unwrap(), KEY, METHOD).await.unwrap();
        let cfg = ServerConfig::new(addr, KEY, METHOD).unwrap();
        let target = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let taddr = target.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let (mut conn, _) = target.accept().await.unwrap();
                tokio::spawn(async move {
                    let mut d = Vec::new();
                    _ = conn.read_to_end(&mut d).await;
                    _ = conn.write_all(&d).await;
                });
            }
        });

        let ctx = SsContext::new_shared(ServerType::Local);
        let payload: Vec<u8> = (0..300_000u32).map(|i| i as u8).collect();
        assert_eq!(
            obfs_echo(ctx.clone(), addr, &cfg, taddr.into(), &payload).await,
            payload
        );
        assert_eq!(
            obfs_echo(
                ctx.clone(),
                addr,
                &cfg,
                Address::DomainNameAddress("localhost".into(), taddr.port()),
                b"ping"
            )
            .await,
            b"ping"
        );

        let mut probe = TcpStream::connect(addr).await.unwrap();
        probe.write_all(b"GET / HTTP/1.1\r\n\r\n").await.unwrap();
        probe.write_all(&[7; 100]).await.unwrap();
        assert_eq!(
            timeout(Duration::from_secs(5), probe.read(&mut [0; 64]))
                .await
                .unwrap()
                .unwrap_err()
                .kind(),
            ErrorKind::ConnectionReset
        );

        let mut idle = Vec::new();
        for _ in 0..16 {
            idle.push(TcpStream::connect(addr).await.unwrap());
        }
        sleep(Duration::from_millis(50)).await;
        match TcpStream::connect(addr).await {
            Ok(mut extra) => {
                let res = timeout(Duration::from_secs(2), extra.read(&mut [0; 16])).await.unwrap();
                assert!(matches!(res, Ok(0)) || matches!(res, Err(ref e) if e.kind() == ErrorKind::ConnectionReset));
            }
            Err(e) => assert_eq!(e.kind(), ErrorKind::ConnectionReset),
        }
        drop(idle);

        let utarget = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let uaddr = utarget.local_addr().unwrap();
        tokio::spawn(async move {
            let mut buf = [0; 2048];
            while let Ok((n, from)) = utarget.recv_from(&mut buf).await {
                _ = utarget.send_to(&buf[..n], from).await;
            }
        });
        let uclient = ProxySocket::connect(ctx, &cfg).await.unwrap();
        let mut ctrl = UdpSocketControlData::default();
        ctrl.client_session_id = 0x6d696f;
        let mut buf = [0; 2048];
        for (dest, data) in [
            (Address::SocketAddress(uaddr), &b"hello"[..]),
            (Address::DomainNameAddress("localhost".into(), uaddr.port()), b"again"),
        ] {
            ctrl.packet_id += 1;
            uclient.send_with_ctrl(&dest, &ctrl, data).await.unwrap();
            let (n, src, _) = timeout(Duration::from_secs(5), uclient.recv(&mut buf))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(&buf[..n], data);
            assert_eq!(src, Address::SocketAddress(uaddr));
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn port_taken_over_ipv4() {
        let t_tcp = std::net::TcpListener::bind("0.0.0.0:0").unwrap();
        assert_eq!(
            listen_tcp(SocketAddr::new(
                Ipv6Addr::UNSPECIFIED.into(),
                t_tcp.local_addr().unwrap().port()
            ))
            .unwrap_err()
            .kind(),
            ErrorKind::AddrInUse
        );
        let t_udp = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
        assert_eq!(
            start(
                SocketAddr::new(Ipv6Addr::UNSPECIFIED.into(), t_udp.local_addr().unwrap().port()),
                KEY,
                METHOD
            )
            .await
            .err()
            .unwrap()
            .kind(),
            ErrorKind::AddrInUse
        );
    }
}
