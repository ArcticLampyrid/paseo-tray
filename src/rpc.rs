//! A persistent local WebSocket connection to the daemon, used to ask for its live status.
//!
//! Protocol, as upstream's client speaks it (`packages/client/src/daemon-client-core.ts`,
//! `packages/protocol/src/messages.ts` and `packages/server/src/server/websocket-server.ts`):
//! connect to `ws://<listen>/ws` (or the unix socket), send `hello` with the local
//! credential, wait for the `server_info` status, then send `daemon.get_status` requests.
//! The connection never sends application pings, so the daemon keeps no lease on it.

use crate::home::Credential;
use anyhow::{anyhow, bail, ensure, Context, Result};
use serde::Deserialize;
use serde_json::json;
use std::{
    fmt,
    io::{self, Read, Write},
    net::{TcpStream, ToSocketAddrs},
    os::unix::net::UnixStream,
    path::PathBuf,
    time::{Duration, Instant},
};
use tungstenite::{Message, WebSocket};

/// Same as the CLI's status probe.
const TIMEOUT: Duration = Duration::from_millis(1500);

/// The address a daemon listens on, as its lock publishes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Endpoint {
    /// `host` without IPv6 brackets.
    Tcp {
        host: String,
        port: u16,
    },
    Unix(PathBuf),
}

impl Endpoint {
    /// `None` for addresses that are neither `host:port` nor a unix socket.
    pub fn parse(listen: &str) -> Option<Endpoint> {
        if let Some(path) = listen.strip_prefix("unix://") {
            return Some(Endpoint::Unix(path.into()));
        }
        if listen.starts_with('/') {
            return Some(Endpoint::Unix(listen.into()));
        }
        let (host, port) = listen.rsplit_once(':')?;
        Some(Endpoint::Tcp {
            host: host.trim_start_matches('[').trim_end_matches(']').into(),
            port: port.parse().ok()?,
        })
    }

    /// The daemon's HTTP root (where the WebUI is served); only TCP endpoints have one.
    pub fn http_url(&self) -> Option<String> {
        match self {
            Endpoint::Tcp { host, port } => {
                Some(format!("http://{}", authority(reachable(host), *port)))
            }
            Endpoint::Unix(_) => None,
        }
    }
}

impl fmt::Display for Endpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Endpoint::Tcp { host, port } => f.write_str(&authority(host, *port)),
            Endpoint::Unix(path) => write!(f, "unix://{}", path.display()),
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
        "" | "0.0.0.0" => "127.0.0.1",
        "::" => "::1",
        host => host,
    }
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
    /// Connects and completes the hello handshake.
    pub fn open(endpoint: &Endpoint, credential: Option<&Credential>) -> Result<Connection> {
        let (stream, url) = match endpoint {
            Endpoint::Tcp { host, port } => {
                let authority = authority(reachable(host), *port);
                // Each address the host resolves to, within one deadline: `localhost` may
                // resolve to `::1` first while the daemon listens on 127.0.0.1 only.
                let deadline = Instant::now() + TIMEOUT;
                let mut stream = Err(io::Error::other(format!(
                    "{authority} resolves to no address"
                )));
                for address in authority.to_socket_addrs()? {
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() || stream.is_ok() {
                        break;
                    }
                    stream = TcpStream::connect_timeout(&address, left);
                }
                let stream = stream?;
                stream.set_nodelay(true)?;
                (Stream::Tcp(stream), format!("ws://{authority}/ws"))
            }
            Endpoint::Unix(path) => (
                Stream::Unix(UnixStream::connect(path)?),
                "ws://localhost/ws".into(),
            ),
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
            // Only answers to our own requests, no broadcasts.
            "capabilities": { "explicit_event_subscriptions": true },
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
    #[serde(other)]
    Other,
}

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
    Unix(UnixStream),
}

impl Stream {
    fn set_timeouts(&self, timeout: Duration) -> io::Result<()> {
        match self {
            Stream::Tcp(s) => s
                .set_read_timeout(Some(timeout))
                .and_then(|()| s.set_write_timeout(Some(timeout))),
            Stream::Unix(s) => s
                .set_read_timeout(Some(timeout))
                .and_then(|()| s.set_write_timeout(Some(timeout))),
        }
    }
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Stream::Tcp(s) => s.read(buf),
            Stream::Unix(s) => s.read(buf),
        }
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Stream::Tcp(s) => s.write(buf),
            Stream::Unix(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Stream::Tcp(s) => s.flush(),
            Stream::Unix(s) => s.flush(),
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
            Arc,
        },
        thread,
    };
    use tungstenite::Message;

    pub struct Daemon {
        pub listen: String,
        /// Connections accepted so far.
        pub connections: Arc<AtomicUsize>,
    }

    /// Serves every connection: checks the hello, announces `features`, then answers each
    /// status request with `relay` (after an unrelated message the client must skip).
    pub fn spawn(features: Value, relay: Value) -> Daemon {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let listen = listener.local_addr().unwrap().to_string();
        let connections = Arc::new(AtomicUsize::new(0));
        let counter = connections.clone();
        thread::spawn(move || {
            for stream in listener.incoming() {
                counter.fetch_add(1, Ordering::SeqCst);
                let (features, relay) = (features.clone(), relay.clone());
                thread::spawn(move || serve(stream.unwrap(), features, relay));
            }
        });
        Daemon {
            listen,
            connections,
        }
    }

    pub fn serve(stream: impl Read + Write, features: Value, relay: Value) {
        let mut ws = tungstenite::accept(stream).unwrap();
        while let Ok(Message::Text(text)) = ws.read() {
            let request: Value = serde_json::from_str(&text).unwrap();
            let replies = if request["type"] == "hello" {
                assert_eq!(request["protocolVersion"], 1);
                vec![json!({
                    "type": "session",
                    "message": { "type": "status", "payload": {
                        "status": "server_info", "serverId": "srv_test", "features": features } },
                })]
            } else {
                let message = &request["message"];
                assert_eq!(message["type"], "daemon.get_status.request");
                assert_eq!(message["includeProviders"], false);
                vec![
                    json!({ "type": "session", "message": { "type": "agent_update", "payload": {} } }),
                    json!({
                        "type": "session",
                        "message": { "type": "daemon.get_status.response", "payload": {
                            "requestId": message["requestId"], "serverId": "srv_test", "pid": 1,
                            "nodePath": "node", "listen": null, "relay": relay } },
                    }),
                ]
            };
            for reply in replies {
                if ws.send(Message::text(reply.to_string())).is_err() {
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
    use std::os::unix::net::UnixListener;

    #[test]
    fn endpoints_keep_the_bound_address_and_connect_to_loopback_of_its_family() {
        let url = |listen: &str| Endpoint::parse(listen).unwrap().http_url();
        assert_eq!(
            url("127.0.0.1:6767").as_deref(),
            Some("http://127.0.0.1:6767")
        );
        assert_eq!(url("0.0.0.0:80").as_deref(), Some("http://127.0.0.1:80"));
        assert_eq!(url("[::]:80").as_deref(), Some("http://[::1]:80"));
        assert_eq!(url("::1:6767").as_deref(), Some("http://[::1]:6767"));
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

    #[test]
    fn tries_every_address_a_name_resolves_to() {
        // `localhost` resolves to both families; the daemon listens on IPv4 only.
        let daemon = mock::spawn(json!({ "daemonStatusRpc": true }), json!(null));
        let port = daemon.listen.rsplit_once(':').unwrap().1;
        let endpoint = Endpoint::parse(&format!("localhost:{port}")).unwrap();
        assert!(Connection::open(&endpoint, None).is_ok());
    }

    #[test]
    fn asks_for_status_repeatedly_over_one_connection() {
        let daemon = mock::spawn(
            json!({ "daemonStatusRpc": true }),
            json!({ "enabled": true }),
        );
        let endpoint = Endpoint::parse(&daemon.listen).unwrap();
        let mut connection = Connection::open(&endpoint, None).unwrap();
        for _ in 0..3 {
            assert_eq!(
                connection.status().unwrap(),
                DaemonStatus {
                    relay_enabled: true
                }
            );
        }
        assert_eq!(
            daemon.connections.load(std::sync::atomic::Ordering::SeqCst),
            1
        );
    }

    #[test]
    fn a_daemon_without_the_status_rpc_is_refused() {
        let daemon = mock::spawn(json!({}), json!(null));
        let error = Connection::open(&Endpoint::parse(&daemon.listen).unwrap(), None)
            .err()
            .unwrap();
        assert!(format!("{error:#}").contains("does not offer the status RPC"));
    }

    #[test]
    fn speaks_over_unix_sockets() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("daemon.sock");
        let listener = UnixListener::bind(&path).unwrap();
        std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            mock::serve(stream, json!({ "daemonStatusRpc": true }), json!(null));
        });
        let endpoint = Endpoint::parse(&format!("unix://{}", path.display())).unwrap();
        let mut connection = Connection::open(&endpoint, None).unwrap();
        assert_eq!(
            connection.status().unwrap(),
            DaemonStatus {
                relay_enabled: false
            }
        );
    }

    #[test]
    fn unreachable_daemons_fail_fast() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        drop(listener);
        assert!(Connection::open(&Endpoint::parse(&address).unwrap(), None).is_err());
    }
}
