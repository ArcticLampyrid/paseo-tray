//! A persistent local WebSocket connection to the daemon, used to ask for its live status.
//!
//! Protocol, as upstream's client speaks it (`packages/client/src/daemon-client-core.ts`,
//! `packages/protocol/src/messages.ts` and `packages/server/src/server/websocket-server.ts`):
//! connect to `ws://<listen>/ws` (or the socket), send `hello`, wait for the `server_info`
//! status, then send `daemon.get_status` requests. The connection never sends application
//! pings, so the daemon keeps no lease on it.
//!
//! How the tray is admitted depends on the `Route`, as in upstream's CLI
//! (`packages/cli/src/utils/client.ts`): through the daemon's private owner endpoint
//! (`packages/server/src/server/owner-ipc.ts`) it is the owner without any credential;
//! through the advertised listener it presents the local credential, which daemons before
//! v0.22.0 accept.

use crate::home::Credential;
use anyhow::{anyhow, bail, ensure, Context, Result};
use serde::Deserialize;
use serde_json::json;
use std::{
    fmt,
    io::{self, Read, Write},
    net::{Ipv6Addr, TcpStream, ToSocketAddrs},
    path::PathBuf,
    time::{Duration, Instant},
};
#[cfg(unix)]
use std::{os::unix::net::UnixStream, path::Path};
use tungstenite::{Message, WebSocket};

/// Same as the CLI's status probe.
const TIMEOUT: Duration = Duration::from_millis(1500);

/// The address a daemon listens on, as its lock publishes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Endpoint {
    /// `host` without IPv6 brackets.
    Tcp { host: String, port: u16 },
    /// As the daemon bound it; connecting expands a leading `~/` as upstream's client does.
    Unix(PathBuf),
    /// A Windows named pipe.
    Pipe(PipeName),
}

impl Endpoint {
    /// Upstream `parseListenString` (`listeners.ts`) for the lock's `listen`, which upstream
    /// `formatListenTarget` writes from the bound address: a socket target, or `host:port`
    /// with a non-empty host, bracketed if IPv6, and the real port. `None` for anything
    /// else: empty socket targets, which upstream's client refuses, pipe targets that are
    /// not one local pipe, and any other TCP form (port 0, empty or unbracketed IPv6 hosts).
    pub fn parse(listen: &str) -> Option<Endpoint> {
        if let Some(socket) = socket_target(listen) {
            return match socket {
                Socket::Pipe(target) => PipeName::parse(target).map(Endpoint::Pipe),
                Socket::Unix("" | "~") => None,
                Socket::Unix(path) => Some(Endpoint::Unix(path.into())),
            };
        }
        // Upstream refuses these rather than reading `C:\x:1` as a host and port.
        if let [drive, b':', b'\\', ..] = listen.as_bytes() {
            if drive.is_ascii_alphabetic() {
                return None;
            }
        }
        let (host, port) = listen.rsplit_once(':')?;
        // `u16::from_str` would also take `+6767`.
        if !port.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let port: u16 = port.parse().ok().filter(|&port| port != 0)?;
        let host = match host.strip_prefix('[') {
            // Only an IPv6 address is bracketed; a zone (`%eth0`) is not taken, as std can
            // neither parse a named one nor the URL carry it unescaped.
            Some(bracketed) => {
                let inner = bracketed.strip_suffix(']')?;
                inner.parse::<Ipv6Addr>().ok().map(|_| inner)?
            }
            None => {
                let delimiter =
                    |c: char| c.is_whitespace() || c.is_control() || r"[]:/\?#@".contains(c);
                Some(host).filter(|host| !host.is_empty() && !host.contains(delimiter))?
            }
        };
        Some(Endpoint::Tcp {
            host: host.into(),
            port,
        })
    }

    /// Whether `listen` names a socket rather than TCP addresses (a socket path may itself
    /// contain commas).
    pub fn is_socket(listen: &str) -> bool {
        socket_target(listen).is_some()
    }

    /// The daemon's HTTP root (where the WebUI is served); only TCP endpoints have one.
    pub fn http_url(&self) -> Option<String> {
        match self {
            Endpoint::Tcp { host, port } => {
                Some(format!("http://{}", authority(reachable(host), *port)))
            }
            Endpoint::Unix(_) | Endpoint::Pipe(_) => None,
        }
    }
}

/// As upstream's client connects to a socket: a leading `~/` is the user's home, though
/// the daemon binds the path as written.
#[cfg(unix)]
fn expand_home(path: &Path) -> Option<PathBuf> {
    match path.strip_prefix("~") {
        Ok(rest) => Some(dirs::home_dir()?.join(rest)),
        Err(_) => Some(path.to_path_buf()),
    }
}

/// The local pipe namespace, normalised (`\\.\`) and verbatim (`\\?\`) spellings. Win32
/// reads them without regard to case.
const PIPE_PREFIXES: [&str; 2] = [r"\\.\pipe\", r"\\?\pipe\"];

/// A socket target, as `listen` writes it.
enum Socket<'a> {
    Pipe(&'a str),
    Unix(&'a str),
}

/// Upstream `parseSocketTarget`, unvalidated: the socket `listen` names, if it names one.
/// Upstream recognises only the `\\.\` spelling raw, but formats a `pipe://\\?\pipe\…`
/// listen into the lock as `\\?\pipe\…`, so both are taken.
fn socket_target(listen: &str) -> Option<Socket<'_>> {
    if let Some(path) = listen.strip_prefix("pipe://") {
        return Some(Socket::Pipe(path));
    }
    if pipe_prefix(listen).is_some() {
        return Some(Socket::Pipe(listen));
    }
    if let Some(path) = listen.strip_prefix("unix://") {
        return Some(Socket::Unix(path));
    }
    (listen.starts_with('/') || listen.starts_with('~')).then_some(Socket::Unix(listen))
}

/// How long the pipe namespace prefix `target` starts with is, in any case.
fn pipe_prefix(target: &str) -> Option<usize> {
    PIPE_PREFIXES.iter().find_map(|prefix| {
        let head = target.get(..prefix.len())?;
        head.eq_ignore_ascii_case(prefix).then_some(prefix.len())
    })
}

/// A Windows named pipe's full path, `\\.\pipe\<name>` or `\\?\pipe\<name>`: one pipe in
/// the local namespace. Only `parse` makes one, so a `PipeName` is valid wherever it goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PipeName(String);

impl PipeName {
    /// The pipe a target names: a pipe path as written, a bare name in the local
    /// namespace. Upstream hands Node any other path as is, which it can neither bind nor
    /// reach; the prefix keeps the tray from opening an ordinary file of that name. The
    /// name must be a single component: `\\.\` paths are normalised, so `..` or a
    /// separator could leave the pipe namespace, and a NUL would cut the path short.
    pub fn parse(target: &str) -> Option<PipeName> {
        let (path, name) = match pipe_prefix(target) {
            Some(len) => (target.to_owned(), &target[len..]),
            None => (format!("{}{target}", PIPE_PREFIXES[0]), target),
        };
        let single = !matches!(name, "" | "." | "..") && !name.contains(['\\', '/', '\0']);
        single.then_some(PipeName(path))
    }
}

impl AsRef<str> for PipeName {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for PipeName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Display for Endpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Endpoint::Tcp { host, port } => f.write_str(&authority(host, *port)),
            Endpoint::Unix(path) => write!(f, "unix://{}", path.display()),
            Endpoint::Pipe(name) => write!(f, "pipe://{name}"),
        }
    }
}

fn authority(host: &str, port: u16) -> String {
    if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

/// A wildcard address cannot be connected to; the loopback of its family can.
fn reachable(host: &str) -> &str {
    match host {
        "0.0.0.0" => "127.0.0.1",
        "::" => "::1",
        host => host,
    }
}

/// A daemon's private owner IPC endpoint (upstream `startOwnerListener`), where every
/// connection is admitted as the owner without a credential. Only `parse` makes one, and it
/// admits nothing but local IPC of this platform's kind: an absolute unix socket path on
/// Unix (upstream binds a `0600` socket under `$XDG_RUNTIME_DIR` or the temp directory), a
/// local named pipe on Windows (upstream's `\\.\pipe\paseo-owner-<random>`). Never a TCP
/// address, a URL or a path relative to anything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnerEndpoint(
    /// `Unix` with an absolute path, or `Pipe`; never `Tcp`.
    Endpoint,
);

impl OwnerEndpoint {
    /// The endpoint as the lock (or the worker's record) publishes it, verbatim.
    pub fn parse(published: &str) -> Option<OwnerEndpoint> {
        Self::parse_for(published, cfg!(windows))
    }

    fn parse_for(published: &str, windows: bool) -> Option<OwnerEndpoint> {
        let transport = if windows {
            // A bare name would be a pipe too, but upstream always publishes the full path.
            pipe_prefix(published)?;
            Endpoint::Pipe(PipeName::parse(published)?)
        } else {
            let absolute = published.starts_with('/') && !published.contains('\0');
            // Absolute, so connecting needs no `~` expansion.
            absolute.then(|| Endpoint::Unix(published.into()))?
        };
        Some(OwnerEndpoint(transport))
    }
}

impl fmt::Display for OwnerEndpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// How to reach a running daemon, and so how it admits the tray. The two never mix: a
/// daemon that publishes an owner endpoint is only reached there, so a failure is reported
/// rather than retried, credential and all, on the listener.
#[derive(Debug, Clone, Copy)]
pub enum Route<'a> {
    /// Admitted as the owner by the endpoint itself; `hello` carries no `auth`.
    Owner(&'a OwnerEndpoint),
    /// The advertised listener, with the local credential if the daemon wrote one.
    Legacy(&'a Endpoint, Option<&'a Credential>),
}

impl fmt::Display for Route<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Route::Owner(endpoint) => write!(f, "the daemon's owner endpoint {endpoint}"),
            Route::Legacy(endpoint, _) => write!(f, "the daemon at {endpoint}"),
        }
    }
}

/// Connects to the unix socket at `path` within `timeout`. Linux makes a connect to a
/// socket whose accept queue is full wait for room, for as long as the socket's send
/// timeout allows (`unix_stream_connect`), and std sets none, so a stuck daemon would stall
/// the poller. Other Unix kernels refuse such a connect at once.
#[cfg(target_os = "linux")]
fn connect_unix(path: &Path, timeout: Duration) -> io::Result<UnixStream> {
    use rustix::net::{self, sockopt, AddressFamily, SocketAddrUnix, SocketFlags, SocketType};
    // Close-on-exec as std's own sockets, so the CLI the tray runs never inherits it.
    let socket = net::socket_with(
        AddressFamily::UNIX,
        SocketType::STREAM,
        SocketFlags::CLOEXEC,
        None,
    )?;
    sockopt::set_socket_timeout(&socket, sockopt::Timeout::Send, Some(timeout))?;
    match net::connect(&socket, &SocketAddrUnix::new(path)?) {
        Ok(()) => Ok(UnixStream::from(socket)),
        Err(rustix::io::Errno::AGAIN) => Err(io::ErrorKind::TimedOut.into()),
        Err(e) => Err(e.into()),
    }
}

#[cfg(all(unix, not(target_os = "linux")))]
fn connect_unix(path: &Path, _timeout: Duration) -> io::Result<UnixStream> {
    UnixStream::connect(path)
}

/// What the tray needs from `daemon.get_status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DaemonStatus {
    pub relay_enabled: bool,
}

pub struct Connection {
    socket: WebSocket<Stream>,
    requests: u64,
}

impl Connection {
    /// Connects and completes the hello handshake. A refusal leads with what to do about
    /// it, so that it survives the menu's truncation.
    pub fn open(route: Route<'_>) -> Result<Connection> {
        Self::handshake(route).map_err(|e| match e.downcast::<Rejected>() {
            Ok(rejected) => anyhow!(rejected.explain(route)),
            Err(e) => e.context(format!("cannot reach {route}")),
        })
    }

    fn handshake(route: Route<'_>) -> Result<Connection> {
        let (endpoint, credential) = match route {
            Route::Owner(OwnerEndpoint(transport)) => (transport, None),
            Route::Legacy(endpoint, credential) => (endpoint, credential),
        };
        let (mut stream, url) = match endpoint {
            Endpoint::Tcp { host, port } => {
                let authority = authority(reachable(host), *port);
                // Each address the host resolves to, within one deadline: `localhost` may
                // resolve to `::1` first while the daemon listens on 127.0.0.1 only. Each
                // gets an equal share of what is left, because Windows takes about two
                // seconds to report a refused loopback connection.
                let deadline = Instant::now() + TIMEOUT;
                let addresses: Vec<_> = authority.to_socket_addrs()?.collect();
                let mut stream = Err(if addresses.is_empty() {
                    io::Error::other(format!("{authority} resolves to no address"))
                } else {
                    io::ErrorKind::TimedOut.into()
                });
                for (i, address) in addresses.iter().enumerate() {
                    let left = deadline.saturating_duration_since(Instant::now());
                    let share = left / u32::try_from(addresses.len() - i).unwrap_or(u32::MAX);
                    // Resolving may have used up the deadline; `connect_timeout` also
                    // refuses a zero timeout.
                    if share.is_zero() {
                        stream = Err(io::ErrorKind::TimedOut.into());
                        break;
                    }
                    stream = TcpStream::connect_timeout(address, share);
                    if stream.is_ok() {
                        break;
                    }
                }
                let stream = stream.with_context(|| format!("connecting to {authority}"))?;
                stream.set_nodelay(true)?;
                (Stream::Tcp(stream), format!("ws://{authority}/ws"))
            }
            #[cfg(unix)]
            Endpoint::Unix(path) => {
                let path = expand_home(path).context("no home directory")?;
                let stream = connect_unix(&path, TIMEOUT)
                    .with_context(|| format!("connecting to {}", path.display()))?;
                (Stream::Unix(stream), "ws://localhost/ws".into())
            }
            #[cfg(not(unix))]
            Endpoint::Unix(_) => bail!("unix sockets are not supported on this platform"),
            #[cfg(windows)]
            Endpoint::Pipe(name) => {
                let pipe = crate::pipe::Pipe::connect(name, Instant::now() + TIMEOUT)
                    .with_context(|| format!("connecting to {name}"))?;
                (Stream::Pipe(pipe), "ws://localhost/ws".into())
            }
            #[cfg(not(windows))]
            Endpoint::Pipe(_) => bail!("named pipes are only supported on Windows"),
        };
        stream.set_timeouts(TIMEOUT)?;
        let (socket, _) = tungstenite::client(url, stream).map_err(|e| anyhow!("{e}"))?;
        let mut connection = Connection {
            socket,
            requests: 0,
        };
        let mut hello = json!({
            "type": "hello",
            "clientId": format!("paseo-tray-{}", std::process::id()),
            "clientType": "cli",
            "protocolVersion": 1,
            "capabilities": {
                // Only answers to our own requests, no broadcasts.
                "explicit_event_subscriptions": true,
                // A refused hello is explained in a `hello.rejected` frame, not only in the
                // close reason.
                "evolvable_hello_rejection": true,
            },
        });
        if let Some(credential) = credential {
            hello["auth"] = json!({ "kind": "localCredential", "token": credential.token() });
        }
        connection.send(hello)?;
        let supported = connection.receive(|message| match message {
            Session::Status { payload } if payload.status == "server_info" => {
                Some(Ok(payload.features.daemon_status_rpc))
            }
            _ => None,
        })?;
        ensure!(
            supported,
            "this paseo daemon does not offer the status RPC; update paseo"
        );
        Ok(connection)
    }

    pub fn status(&mut self) -> Result<DaemonStatus> {
        self.requests += 1;
        let id = format!("paseo-tray-status-{}", self.requests);
        self.send(json!({
            "type": "session",
            "message": {
                "type": "daemon.get_status.request",
                "requestId": id,
                // Provider availability takes the daemon hundreds of milliseconds to compute.
                "includeProviders": false,
            },
        }))?;
        self.receive(|message| match message {
            Session::DaemonStatus { payload } if payload.request_id == id => {
                Some(Ok(DaemonStatus {
                    relay_enabled: payload.relay.is_some_and(|r| r.enabled),
                }))
            }
            Session::RpcError { payload } if payload.request_id == id => Some(Err(anyhow!(
                "the daemon refused the status request: {}",
                payload.error
            ))),
            _ => None,
        })
    }

    fn send(&mut self, message: serde_json::Value) -> Result<()> {
        Ok(self.socket.send(Message::text(message.to_string()))?)
    }

    /// Reads until `pick` recognises a session message, skipping everything else.
    fn receive<T>(&mut self, mut pick: impl FnMut(Session) -> Option<Result<T>>) -> Result<T> {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let left = deadline
                .checked_duration_since(Instant::now())
                .filter(|left| !left.is_zero())
                .context("the daemon did not answer in time")?;
            self.socket.get_mut().set_timeouts(left)?;
            match self.socket.read()? {
                Message::Text(text) => {
                    let inbound: Inbound = serde_json::from_str(&text)
                        .context("unrecognised message from the daemon")?;
                    if let Some(result) = match inbound {
                        Inbound::Session { message } => pick(message),
                        Inbound::HelloRejected(rejected) => return Err(rejected.into()),
                        Inbound::Other => None,
                    } {
                        return result;
                    }
                }
                Message::Close(frame) => bail!(
                    "the daemon closed the connection{}",
                    frame.map_or_else(String::new, |f| format!(" ({}: {})", f.code, f.reason))
                ),
                _ => {}
            }
        }
    }
}

#[derive(Deserialize)]
#[serde(tag = "type")]
enum Inbound {
    #[serde(rename = "session")]
    Session { message: Session },
    #[serde(rename = "hello.rejected")]
    HelloRejected(Rejected),
    #[serde(other)]
    Other,
}

/// The daemon refused the hello (upstream `WSHelloRejectedMessageSchema`); it closes the
/// connection next. Holds only what the daemon said, never what the tray sent.
#[derive(Debug, Deserialize)]
struct Rejected {
    reason: String,
    message: Option<String>,
}

impl Rejected {
    /// What to do about it, then what the daemon said.
    fn explain(&self, route: Route<'_>) -> String {
        let advice = match (route, self.reason.as_str()) {
            (_, "incompatible_protocol") => "Incompatible protocol; update paseo-tray or Paseo",
            // The tray never sends a password. `paseo daemon restart` would keep the
            // supervisor, which may be the one that leaves the owner endpoint out of the lock.
            (Route::Legacy(..), "password_required" | "incorrect_password") => {
                "Password required; stop and start the daemon with Paseo 0.22.0+"
            }
            (Route::Owner(_), _) => {
                "Refused by the owner endpoint; run the tray as the daemon's user"
            }
            (Route::Legacy(..), _) => "Refused; see the daemon's log",
        };
        let said = match &self.message {
            Some(message) if !message.is_empty() => format!("{}: {message}", self.reason),
            _ => self.reason.clone(),
        };
        format!("{advice} ({route} refused the tray: {said})")
    }
}

impl fmt::Display for Rejected {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "the daemon refused the hello ({})", self.reason)
    }
}

impl std::error::Error for Rejected {}

#[derive(Deserialize)]
#[serde(tag = "type")]
enum Session {
    #[serde(rename = "status")]
    Status { payload: StatusPayload },
    #[serde(rename = "daemon.get_status.response")]
    DaemonStatus { payload: DaemonStatusPayload },
    #[serde(rename = "rpc_error")]
    RpcError { payload: RpcErrorPayload },
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
struct StatusPayload {
    status: String,
    #[serde(default)]
    features: Features,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct Features {
    daemon_status_rpc: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DaemonStatusPayload {
    request_id: String,
    relay: Option<Relay>,
}

#[derive(Deserialize)]
struct Relay {
    enabled: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RpcErrorPayload {
    request_id: String,
    error: String,
}

enum Stream {
    Tcp(TcpStream),
    #[cfg(unix)]
    Unix(UnixStream),
    #[cfg(windows)]
    Pipe(crate::pipe::Pipe),
}

impl Stream {
    fn set_timeouts(&mut self, timeout: Duration) -> io::Result<()> {
        match self {
            Stream::Tcp(s) => s
                .set_read_timeout(Some(timeout))
                .and_then(|()| s.set_write_timeout(Some(timeout))),
            #[cfg(unix)]
            Stream::Unix(s) => s
                .set_read_timeout(Some(timeout))
                .and_then(|()| s.set_write_timeout(Some(timeout))),
            #[cfg(windows)]
            Stream::Pipe(s) => {
                s.set_timeout(timeout);
                Ok(())
            }
        }
    }
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Stream::Tcp(s) => s.read(buf),
            #[cfg(unix)]
            Stream::Unix(s) => s.read(buf),
            #[cfg(windows)]
            Stream::Pipe(s) => s.read(buf),
        }
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Stream::Tcp(s) => s.write(buf),
            #[cfg(unix)]
            Stream::Unix(s) => s.write(buf),
            #[cfg(windows)]
            Stream::Pipe(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Stream::Tcp(s) => s.flush(),
            #[cfg(unix)]
            Stream::Unix(s) => s.flush(),
            #[cfg(windows)]
            Stream::Pipe(s) => s.flush(),
        }
    }
}

/// A stand-in daemon that speaks just enough of the protocol for the tray's tests.
#[cfg(test)]
pub mod mock {
    use serde_json::{json, Value};
    use std::{
        io::{Read, Write},
        net::TcpListener,
        sync::{
            atomic::{AtomicUsize, Ordering},
            Arc, Mutex,
        },
        thread,
    };
    use tungstenite::{
        protocol::{frame::coding::CloseCode, CloseFrame},
        Message,
    };

    /// How the stand-in answers.
    #[derive(Clone)]
    pub struct Behaviour {
        /// Announced in `server_info`.
        pub features: Value,
        /// Reported by every status answer.
        pub relay: Value,
        /// Refuses every hello for this reason, as a password-protected listener does.
        pub reject: Option<&'static str>,
        /// Closes a connection after answering this many status requests.
        pub close_after: Option<usize>,
        /// Runs before each status answer.
        pub on_status: Option<Arc<dyn Fn() + Send + Sync>>,
    }

    impl Behaviour {
        pub fn new(features: Value, relay: Value) -> Behaviour {
            Behaviour {
                features,
                relay,
                reject: None,
                close_after: None,
                on_status: None,
            }
        }

        /// A current daemon with the relay off.
        pub fn daemon() -> Behaviour {
            Behaviour::new(json!({ "daemonStatusRpc": true }), json!(null))
        }
    }

    pub struct Daemon {
        /// Its address: `host:port`, or a socket path.
        pub listen: String,
        /// Connections accepted so far.
        pub connections: Arc<AtomicUsize>,
        /// Every hello received so far.
        pub hellos: Arc<Mutex<Vec<Value>>>,
    }

    impl Daemon {
        pub fn connections(&self) -> usize {
            self.connections.load(Ordering::SeqCst)
        }

        pub fn hellos(&self) -> Vec<Value> {
            self.hellos.lock().unwrap().clone()
        }
    }

    /// Serves every connection on a loopback TCP port.
    pub fn spawn(behaviour: Behaviour) -> Daemon {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let listen = listener.local_addr().unwrap().to_string();
        // The accept loop outlives this call, so it owns the listener.
        let incoming = std::iter::from_fn(move || Some(listener.accept().map(|(s, _)| s)));
        accept_all(listen, incoming, behaviour)
    }

    /// Serves every connection on a unix socket at `path`.
    #[cfg(unix)]
    pub fn spawn_unix(path: &std::path::Path, behaviour: Behaviour) -> Daemon {
        let listener = std::os::unix::net::UnixListener::bind(path).unwrap();
        let listen = path.display().to_string();
        // The accept loop outlives this call, so it owns the listener.
        let incoming = std::iter::from_fn(move || Some(listener.accept().map(|(s, _)| s)));
        accept_all(listen, incoming, behaviour)
    }

    fn accept_all<S: Read + Write + Send + 'static>(
        listen: String,
        incoming: impl Iterator<Item = std::io::Result<S>> + Send + 'static,
        behaviour: Behaviour,
    ) -> Daemon {
        let connections = Arc::new(AtomicUsize::new(0));
        let hellos = Arc::new(Mutex::new(Vec::new()));
        let (counter, seen) = (connections.clone(), hellos.clone());
        thread::spawn(move || {
            for stream in incoming {
                counter.fetch_add(1, Ordering::SeqCst);
                let (behaviour, seen) = (behaviour.clone(), seen.clone());
                thread::spawn(move || serve(stream.unwrap(), &behaviour, &seen));
            }
        });
        Daemon {
            listen,
            connections,
            hellos,
        }
    }

    /// Serves one connection: checks and records the hello, announces the features (or
    /// refuses), then answers each status request (after an unrelated message the client
    /// must skip).
    pub fn serve(stream: impl Read + Write, behaviour: &Behaviour, hellos: &Mutex<Vec<Value>>) {
        let mut ws = tungstenite::accept(stream).unwrap();
        let mut answered = 0;
        while let Ok(Message::Text(text)) = ws.read() {
            let request: Value = serde_json::from_str(&text).unwrap();
            let hello = request["type"] == "hello";
            let replies = if hello {
                assert_eq!(request["protocolVersion"], 1);
                hellos.lock().unwrap().push(request.clone());
                if let Some(reason) = behaviour.reject {
                    // As upstream `rejectHello`: the frame, then a 4401 close.
                    let frame = json!({ "type": "hello.rejected", "reason": reason,
                        "accepts": ["password"] });
                    let _ = ws.send(Message::text(frame.to_string()));
                    let _ = ws.close(Some(CloseFrame {
                        code: CloseCode::from(4401),
                        reason: "Password required".into(),
                    }));
                    let _ = ws.flush();
                    return;
                }
                vec![json!({
                    "type": "session",
                    "message": { "type": "status", "payload": {
                        "status": "server_info", "serverId": "srv_test",
                        "features": behaviour.features } },
                })]
            } else {
                let message = &request["message"];
                assert_eq!(message["type"], "daemon.get_status.request");
                assert_eq!(message["includeProviders"], false);
                if let Some(hook) = &behaviour.on_status {
                    hook();
                }
                vec![
                    json!({ "type": "session", "message": { "type": "agent_update", "payload": {} } }),
                    json!({
                        "type": "session",
                        "message": { "type": "daemon.get_status.response", "payload": {
                            "requestId": message["requestId"], "serverId": "srv_test", "pid": 1,
                            "nodePath": "node", "listen": null, "relay": behaviour.relay } },
                    }),
                ]
            };
            for reply in replies {
                if ws.send(Message::text(reply.to_string())).is_err() {
                    return;
                }
            }
            if !hello {
                answered += 1;
                if behaviour.close_after == Some(answered) {
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn endpoints_keep_the_bound_address_and_connect_to_loopback_of_its_family() {
        let url = |listen: &str| Endpoint::parse(listen).unwrap().http_url();
        assert_eq!(
            url("127.0.0.1:6767").as_deref(),
            Some("http://127.0.0.1:6767")
        );
        assert_eq!(url("0.0.0.0:80").as_deref(), Some("http://127.0.0.1:80"));
        assert_eq!(url("[::]:80").as_deref(), Some("http://[::1]:80"));
        assert_eq!(url("[::1]:6767").as_deref(), Some("http://[::1]:6767"));
        assert_eq!(
            url("localhost:6767").as_deref(),
            Some("http://localhost:6767")
        );
        assert_eq!(url("unix:///run/p.sock"), None);
        assert_eq!(
            Endpoint::parse("/run/p.sock"),
            Some(Endpoint::Unix("/run/p.sock".into()))
        );
        let shown = |listen: &str| Endpoint::parse(listen).unwrap().to_string();
        assert_eq!(shown("0.0.0.0:6767"), "0.0.0.0:6767");
        assert_eq!(shown("[::]:80"), "[::]:80");
        assert_eq!(Endpoint::parse("localhost:http"), None);
    }

    /// `formatListenTarget` writes neither of these, so they are not a daemon's address.
    #[test]
    fn malformed_tcp_endpoints_are_unrecognised() {
        for listen in [
            "127.0.0.1:0",
            "[::]:0",
            "127.0.0.1:65536",
            "127.0.0.1:",
            ":6767",
            "[]:6767",
            "[::1:6767",
            "::1]:6767",
            "[[::1]]:6767",
            "[::1]]:6767",
            "::1:6767",
            "local host:6767",
            " localhost:6767",
            "[::1 ]:6767",
            "127.0.0.1: 6767",
            "6767",
            "localhost:+6767",
            "localhost:-1",
            "[foo:bar]:6767",
            "[localhost]:6767",
            "[127.0.0.1]:6767",
            "[fe80::1%eth0]:6767",
            "localhost/path:6767",
            r"localhost\path:6767",
            "user@localhost:6767",
            "localhost?:6767",
            "localhost#:6767",
            "local\u{7}host:6767",
        ] {
            assert_eq!(Endpoint::parse(listen), None, "{listen:?}");
        }
    }

    /// As upstream `parseSocketTarget`, without the empty targets its client refuses.
    #[test]
    fn unix_socket_targets_are_kept_as_written() {
        let unix = |listen: &str| match Endpoint::parse(listen) {
            Some(Endpoint::Unix(path)) => Some(path),
            other => {
                assert_eq!(other, None, "{listen}");
                None
            }
        };
        assert_eq!(unix("unix:///run/p.sock"), Some("/run/p.sock".into()));
        assert_eq!(unix("/run/p.sock"), Some("/run/p.sock".into()));
        assert_eq!(unix("~/p.sock"), Some("~/p.sock".into()));
        assert_eq!(unix("unix://~/p.sock"), Some("~/p.sock".into()));
        for listen in ["unix://", "~", "unix://~"] {
            assert_eq!(unix(listen), None, "{listen}");
        }
    }

    #[test]
    fn tries_every_address_a_name_resolves_to() {
        // `localhost` resolves to both families; the daemon listens on IPv4 only.
        let daemon = mock::spawn(mock::Behaviour::daemon());
        let port = daemon.listen.rsplit_once(':').unwrap().1;
        let endpoint = Endpoint::parse(&format!("localhost:{port}")).unwrap();
        assert!(Connection::open(Route::Legacy(&endpoint, None)).is_ok());
    }

    #[test]
    fn asks_for_status_repeatedly_over_one_connection() {
        let daemon = mock::spawn(mock::Behaviour::new(
            json!({ "daemonStatusRpc": true }),
            json!({ "enabled": true }),
        ));
        let endpoint = Endpoint::parse(&daemon.listen).unwrap();
        let mut connection = Connection::open(Route::Legacy(&endpoint, None)).unwrap();
        for _ in 0..3 {
            assert_eq!(
                connection.status().unwrap(),
                DaemonStatus {
                    relay_enabled: true
                }
            );
        }
        assert_eq!(daemon.connections(), 1);
    }

    #[test]
    fn a_daemon_without_the_status_rpc_is_refused() {
        let daemon = mock::spawn(mock::Behaviour::new(json!({}), json!(null)));
        let endpoint = Endpoint::parse(&daemon.listen).unwrap();
        let error = Connection::open(Route::Legacy(&endpoint, None))
            .err()
            .unwrap();
        assert!(format!("{error:#}").contains("does not offer the status RPC"));
    }

    #[test]
    fn named_pipes_are_recognised() {
        let missing = r"\\.\pipe\paseo-tray-no-such-pipe";
        for listen in [
            missing.to_owned(),
            "pipe://paseo-tray-no-such-pipe".to_owned(),
        ] {
            assert!(Endpoint::is_socket(&listen));
            let endpoint = Endpoint::parse(&listen).unwrap();
            assert_eq!(endpoint.http_url(), None);
            let error = format!(
                "{:#}",
                Connection::open(Route::Legacy(&endpoint, None))
                    .err()
                    .unwrap()
            );
            let expected = if cfg!(windows) {
                format!("connecting to {missing}")
            } else {
                "only supported on Windows".to_owned()
            };
            assert!(error.contains(&expected), "{error}");
        }
        // As upstream's CLI describes a pipe path; a bare name shows where it leads.
        let shown = |listen: &str| Endpoint::parse(listen).unwrap().to_string();
        assert_eq!(shown(r"\\.\pipe\paseo"), r"pipe://\\.\pipe\paseo");
        assert_eq!(shown("pipe://paseo"), r"pipe://\\.\pipe\paseo");
        assert!(!Endpoint::is_socket("127.0.0.1:1,127.0.0.1:2"));
    }

    #[test]
    fn pipe_targets_are_one_local_pipe() {
        let pipe = |listen: &str| match Endpoint::parse(listen) {
            Some(Endpoint::Pipe(name)) => Some(name.to_string()),
            other => {
                assert_eq!(other, None, "{listen}");
                None
            }
        };
        for (listen, path) in [
            (r"\\.\pipe\paseo", r"\\.\pipe\paseo"),
            (r"\\?\pipe\paseo", r"\\?\pipe\paseo"),
            (r"pipe://\\.\pipe\paseo", r"\\.\pipe\paseo"),
            (r"pipe://\\?\pipe\paseo", r"\\?\pipe\paseo"),
            ("pipe://paseo", r"\\.\pipe\paseo"),
            // Win32 ignores the prefix's case; the name is kept as written.
            (r"\\.\PIPE\Paseo", r"\\.\PIPE\Paseo"),
            (r"\\?\Pipe\paseo", r"\\?\Pipe\paseo"),
            (r"pipe://\\.\PIPE\paseo", r"\\.\PIPE\paseo"),
            (r"pipe://\\?\PIPE\paseo", r"\\?\PIPE\paseo"),
        ] {
            assert_eq!(pipe(listen).as_deref(), Some(path), "{listen}");
        }
        for listen in [
            "pipe://",
            r"\\.\pipe\",
            r"\\?\pipe\",
            "pipe://pa\0seo",
            "\\\\.\\pipe\\pa\0seo",
            r"\\.\pipe\..",
            r"\\.\pipe\..\..\C:\x",
            r"pipe://\\.\pipe\a\b",
            "pipe://a/b",
            r"pipe://\\.\C:\x",
            r"\\.\PIPE\",
            r"pipe://\\.\PIPE\",
            r"\\.\PIPE\..",
            r"pipe://\\.\PIPE\a\b",
            "\\\\.\\PIPE\\pa\0seo",
        ] {
            assert_eq!(pipe(listen), None, "{listen:?}");
        }
    }

    #[test]
    fn socket_targets_are_taken_verbatim_and_never_empty() {
        assert_eq!(
            Endpoint::parse("~/p.sock"),
            Some(Endpoint::Unix("~/p.sock".into()))
        );
        for listen in ["pipe://", r"\\.\pipe\", "unix://", "~"] {
            assert!(Endpoint::is_socket(listen), "{listen}");
            assert_eq!(Endpoint::parse(listen), None, "{listen}");
        }
        assert!(!Endpoint::is_socket(r"C:\p.sock:1"));
        assert_eq!(Endpoint::parse(r"C:\p.sock:1"), None, "a Windows path");
        assert!(Endpoint::parse("c:1").is_some(), "a host named c");
    }

    #[cfg(unix)]
    #[test]
    fn speaks_over_unix_sockets() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("daemon.sock");
        mock::spawn_unix(&path, mock::Behaviour::daemon());
        let endpoint = Endpoint::parse(&format!("unix://{}", path.display())).unwrap();
        let mut connection = Connection::open(Route::Legacy(&endpoint, None)).unwrap();
        assert_eq!(
            connection.status().unwrap(),
            DaemonStatus {
                relay_enabled: false
            }
        );
    }

    #[cfg(unix)]
    #[test]
    fn socket_paths_under_home_are_expanded_as_upstream_connects() {
        let home = dirs::home_dir().unwrap();
        let expand = |path: &str| expand_home(std::path::Path::new(path)).unwrap();
        assert_eq!(expand("~/p.sock"), home.join("p.sock"));
        assert_eq!(expand("/run/p.sock"), PathBuf::from("/run/p.sock"));
        assert_eq!(expand("~other/p.sock"), PathBuf::from("~other/p.sock"));
    }

    #[cfg(windows)]
    #[test]
    fn speaks_over_named_pipes() {
        use crate::pipe::tests::{accept, listen, unique_path};
        let path = unique_path();
        let server = listen(&path);
        std::thread::spawn(move || {
            accept(&server);
            let relay = json!({ "enabled": true });
            let behaviour = mock::Behaviour::new(json!({ "daemonStatusRpc": true }), relay);
            mock::serve(server, &behaviour, &Default::default());
        });
        // Both spellings name the same pipe.
        let path = path.to_string();
        let name = path.strip_prefix(r"\\.\pipe\").unwrap();
        assert_eq!(
            Endpoint::parse(&format!("pipe://{name}")).map(|e| e.to_string()),
            Some(format!("pipe://{path}"))
        );
        let endpoint = Endpoint::parse(&path).unwrap();
        let mut connection = Connection::open(Route::Legacy(&endpoint, None)).unwrap();
        for _ in 0..3 {
            assert_eq!(
                connection.status().unwrap(),
                DaemonStatus {
                    relay_enabled: true
                }
            );
        }
    }

    /// A daemon that accepts and then says nothing must not hang a poll.
    #[cfg(windows)]
    #[test]
    fn a_stalled_pipe_fails_within_the_timeout() {
        use crate::pipe::tests::{accept, listen, unique_path};
        let path = unique_path();
        let server = listen(&path);
        let silent = std::thread::spawn(move || {
            accept(&server);
            std::thread::sleep(TIMEOUT * 3);
        });
        let start = Instant::now();
        let endpoint = Endpoint::Pipe(path);
        let error = Connection::open(Route::Legacy(&endpoint, None))
            .err()
            .unwrap();
        let elapsed = start.elapsed();
        assert!(elapsed < TIMEOUT * 2, "{elapsed:?}: {error:#}");
        assert!(
            elapsed >= TIMEOUT / 2,
            "it did wait for an answer: {elapsed:?}"
        );
        drop(silent);
    }

    /// A daemon that stops accepting must not hang a poll: Linux would otherwise wait for
    /// room in its accept queue indefinitely.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_full_unix_socket_fails_within_the_timeout() {
        use rustix::net::{self, AddressFamily, SocketAddrUnix, SocketType};
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("owner.sock");
        let listener = net::socket(AddressFamily::UNIX, SocketType::STREAM, None).unwrap();
        net::bind(&listener, &SocketAddrUnix::new(&path).unwrap()).unwrap();
        // A backlog of 0 holds one connection that is never accepted, then is full.
        net::listen(&listener, 0).unwrap();
        let _queued = UnixStream::connect(&path).unwrap();
        let owner = OwnerEndpoint::parse(path.to_str().unwrap()).unwrap();
        let start = Instant::now();
        let error = Connection::open(Route::Owner(&owner)).err().unwrap();
        let elapsed = start.elapsed();
        assert!(elapsed < TIMEOUT * 2, "{elapsed:?}: {error:#}");
        assert!(elapsed >= TIMEOUT / 2, "it did wait: {elapsed:?}");
        assert!(format!("{error:#}").contains("timed out"), "{error:#}");
    }

    #[test]
    fn unreachable_daemons_fail_fast() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        drop(listener);
        let endpoint = Endpoint::parse(&address).unwrap();
        assert!(Connection::open(Route::Legacy(&endpoint, None)).is_err());
    }

    #[test]
    fn owner_endpoints_are_local_ipc_only() {
        let unix = |published| OwnerEndpoint::parse_for(published, false);
        let socket = "/run/user/1000/paseo/owner-0123456789abcdef.sock";
        assert_eq!(
            unix(socket),
            Some(OwnerEndpoint(Endpoint::Unix(socket.into())))
        );
        let pipe = r"\\.\pipe\paseo-owner-0123456789abcdef0123456789abcdef";
        let windows = |published| OwnerEndpoint::parse_for(published, true);
        assert_eq!(
            windows(pipe).map(|owner| owner.to_string()),
            Some(format!("pipe://{pipe}"))
        );
        for published in [
            "",
            "127.0.0.1:6767",
            "localhost:6767",
            "ws://127.0.0.1:6767/ws",
            "unix:///run/p.sock",
            "pipe://paseo-owner",
            "~/p.sock",
            "relative/p.sock",
            "/run/p\0.sock",
            pipe,
        ] {
            assert_eq!(unix(published), None, "{published:?} on Unix");
        }
        for published in [
            "",
            "127.0.0.1:6767",
            "/run/p.sock",
            "paseo-owner",
            "pipe://paseo-owner",
            r"\\.\pipe\",
            r"\\.\pipe\a\b",
            r"\\server\pipe\paseo-owner",
            r"C:\paseo\owner",
        ] {
            assert_eq!(windows(published), None, "{published:?} on Windows");
        }
    }

    /// A malformed local credential cannot matter on the owner route: there is no slot for
    /// one, so the caller never reads it.
    #[cfg(unix)]
    #[test]
    fn the_owner_route_sends_no_credential() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("owner.sock");
        let daemon = mock::spawn_unix(&path, mock::Behaviour::daemon());
        let owner = OwnerEndpoint::parse(path.to_str().unwrap()).unwrap();
        let mut connection = Connection::open(Route::Owner(&owner)).unwrap();
        assert!(connection.status().is_ok());
        let hellos = daemon.hellos();
        assert_eq!(hellos.len(), 1);
        assert!(hellos[0].get("auth").is_none(), "{}", hellos[0]);
        assert_eq!(hellos[0]["capabilities"]["evolvable_hello_rejection"], true);
    }

    #[test]
    fn the_legacy_route_presents_the_local_credential() {
        let tmp = tempfile::tempdir().unwrap();
        let token = "A".repeat(43);
        std::fs::write(tmp.path().join(crate::home::CREDENTIAL), &token).unwrap();
        let credential = Credential::read(tmp.path()).unwrap().unwrap();
        let daemon = mock::spawn(mock::Behaviour::daemon());
        let endpoint = Endpoint::parse(&daemon.listen).unwrap();
        Connection::open(Route::Legacy(&endpoint, Some(&credential))).unwrap();
        Connection::open(Route::Legacy(&endpoint, None)).unwrap();
        let hellos = daemon.hellos();
        assert_eq!(
            hellos[0]["auth"],
            json!({ "kind": "localCredential", "token": token })
        );
        assert!(hellos[1].get("auth").is_none(), "without the file, no auth");
    }

    #[test]
    fn a_rejected_hello_is_explained_without_the_credential() {
        let tmp = tempfile::tempdir().unwrap();
        let token = format!("secret_{}", "A".repeat(36));
        std::fs::write(tmp.path().join(crate::home::CREDENTIAL), &token).unwrap();
        let credential = Credential::read(tmp.path()).unwrap().unwrap();
        for reason in ["password_required", "incorrect_password"] {
            let daemon = mock::spawn(mock::Behaviour {
                reject: Some(reason),
                ..mock::Behaviour::daemon()
            });
            let endpoint = Endpoint::parse(&daemon.listen).unwrap();
            let route = Route::Legacy(&endpoint, Some(&credential));
            let error = format!("{:#}", Connection::open(route).err().unwrap());
            assert!(
                error.starts_with("Password required; stop and start the daemon"),
                "the advice comes first: {error}"
            );
            assert!(error.contains(reason), "{error}");
            assert!(!error.contains("secret"), "{error}");
        }
        let daemon = mock::spawn(mock::Behaviour {
            reject: Some("incompatible_protocol"),
            ..mock::Behaviour::daemon()
        });
        let endpoint = Endpoint::parse(&daemon.listen).unwrap();
        let error = format!(
            "{:#}",
            Connection::open(Route::Legacy(&endpoint, None))
                .err()
                .unwrap()
        );
        assert!(
            error.starts_with("Incompatible protocol; update paseo-tray or Paseo"),
            "{error}"
        );
    }

    /// Daemons that predate `hello.rejected` only close; the close reason still says why.
    #[test]
    fn a_bare_close_still_says_why() {
        use tungstenite::protocol::{frame::coding::CloseCode, CloseFrame};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        std::thread::spawn(move || {
            let mut ws = tungstenite::accept(listener.accept().unwrap().0).unwrap();
            let _ = ws.read();
            let _ = ws.close(Some(CloseFrame {
                code: CloseCode::from(4401),
                reason: "Password required".into(),
            }));
            while ws.read().is_ok() {}
        });
        let endpoint = Endpoint::parse(&address).unwrap();
        let error = format!(
            "{:#}",
            Connection::open(Route::Legacy(&endpoint, None))
                .err()
                .unwrap()
        );
        assert!(error.contains("4401: Password required"), "{error}");
    }
}
