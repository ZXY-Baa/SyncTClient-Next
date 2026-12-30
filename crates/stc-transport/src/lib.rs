//! 连接与 BEP 握手：TCP → TLS 1.3（ALPN `bep/1.0`）→ Hello；ClusterConfig 由调用方收发。
//!
//! 第一版只走 TCP、一个地址、阻塞式实现：不发现、不并行拨号、不中继。

use std::fmt;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use prost::Message;
use rustls::pki_types::{CertificateDer, ServerName};
use rustls::{ClientConnection, ServerConnection, StreamOwned};

use stc_identity::{DeviceIdentity, IdentityError};
use stc_protocol::DeviceId;
use stc_protocol::messages::{ClusterConfig, Hello, MessageType};
use stc_protocol::wire::{Frame, FrameDecoder, read_hello, write_frame, write_hello};

/// 握手阶段每条消息最多等多久。
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(20);

/// 连接、TLS 或握手出错。
#[derive(Debug)]
pub enum TransportError {
    Io(io::Error),
    Tls(rustls::Error),
    Identity(IdentityError),
    Decode(String),
    BadCertificate(String),
    ConnectedToSelf,
    UnexpectedDevice { expected: DeviceId, got: DeviceId },
    UnexpectedMessage { expected: MessageType, got: MessageType },
}

impl fmt::Display for TransportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "连接/读写失败：{e}"),
            Self::Tls(e) => write!(f, "TLS 失败：{e}"),
            Self::Identity(e) => write!(f, "身份问题：{e}"),
            Self::Decode(e) => write!(f, "消息解不开：{e}"),
            Self::BadCertificate(e) => write!(f, "对端证书不对：{e}"),
            Self::ConnectedToSelf => write!(f, "连到了自己"),
            Self::UnexpectedDevice { expected, got } => {
                write!(f, "对端 DeviceId 不对：期望 {expected}，实际 {got}")
            }
            Self::UnexpectedMessage { expected, got } => {
                write!(f, "消息类型不对：期望 {expected:?}，收到 {got:?}")
            }
        }
    }
}

impl std::error::Error for TransportError {}

impl From<io::Error> for TransportError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<rustls::Error> for TransportError {
    fn from(e: rustls::Error) -> Self {
        Self::Tls(e)
    }
}

impl From<IdentityError> for TransportError {
    fn from(e: IdentityError) -> Self {
        Self::Identity(e)
    }
}

/// 既能读又能写的东西（TLS 流），外加它的读超时。
///
/// 不能靠 `TcpStream::try_clone()` 的另一份句柄来设：在 Windows 上那份句柄
/// 不共享这个超时（实测：克隆上设 300ms，原流还是等到 5 秒后的 EOF）。
pub trait ReadWrite: Read + Write + Send {
    fn set_read_timeout(&mut self, timeout: Option<Duration>) -> io::Result<()>;
}

impl ReadWrite for StreamOwned<ClientConnection, TcpStream> {
    fn set_read_timeout(&mut self, timeout: Option<Duration>) -> io::Result<()> {
        self.sock.set_read_timeout(timeout)
    }
}

impl ReadWrite for StreamOwned<ServerConnection, TcpStream> {
    fn set_read_timeout(&mut self, timeout: Option<Duration>) -> io::Result<()> {
        self.sock.set_read_timeout(timeout)
    }
}

/// TLS 握手并互发了 Hello 的连接。
///
/// ClusterConfig 还没发，也还没读对方的 —— 收发都由调用方决定，
/// 因为要把对端的 ClusterConfig 读进来以后才能构造自己的。
pub struct Connection {
    stream: Box<dyn ReadWrite>,
    decoder: FrameDecoder,
    device_id: DeviceId,
    hello: Hello,
    alpn: Option<Vec<u8>>,
}

impl Connection {
    /// 从对端证书算出来的 DeviceId。
    #[must_use]
    pub fn device_id(&self) -> DeviceId {
        self.device_id
    }

    #[must_use]
    pub fn hello(&self) -> &Hello {
        &self.hello
    }

    #[must_use]
    pub fn alpn(&self) -> Option<&[u8]> {
        self.alpn.as_deref()
    }

    /// 设置读超时。超时不算错误：读超时后可以干点别的再继续读。
    pub fn set_read_timeout(&mut self, timeout: Duration) -> io::Result<()> {
        self.stream.set_read_timeout(Some(timeout))
    }

    /// 发一条 ClusterConfig。
    pub fn send_cluster_config(&mut self, config: &ClusterConfig) -> Result<(), TransportError> {
        write_frame(&mut self.stream, MessageType::ClusterConfig, &config.encode_to_vec())
            .map_err(TransportError::Io)
    }

    /// 读对端的 ClusterConfig（中途的 Ping 跳过）。
    pub fn read_cluster_config(&mut self) -> Result<ClusterConfig, TransportError> {
        // 读超时是正常的：同步循环会把超时当作「看一眼本地」的时机，
        // 所以这里遇到超时就接着等（总次数有个上限，别无限等）。
        let mut timeouts = 0u32;
        loop {
            let frame = match self.read_frame() {
                Ok(frame) => frame,
                Err(TransportError::Io(e))
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                    ) =>
                {
                    timeouts += 1;
                    if timeouts > 600 {
                        return Err(TransportError::Decode(
                            "等 ClusterConfig 超时".to_owned(),
                        ));
                    }
                    continue;
                }
                Err(e) => return Err(e),
            };
            match frame.message_type {
                MessageType::ClusterConfig => {
                    return ClusterConfig::decode(frame.payload.as_slice())
                        .map_err(|e| TransportError::Decode(format!("ClusterConfig：{e}")));
                }
                MessageType::Ping => continue,
                other => {
                    return Err(TransportError::UnexpectedMessage {
                        expected: MessageType::ClusterConfig,
                        got: other,
                    });
                }
            }
        }
    }

    /// 读下一条普通消息。
    ///
    /// 读超时会返回 `Io(TimedOut)`——已经读到一半的帧留在解码器里，下次接着读，
    /// 不会从帧中间开始解析。
    pub fn read_frame(&mut self) -> Result<Frame, TransportError> {
        match self.decoder.read_frame(&mut self.stream)? {
            Some(frame) => Ok(frame),
            None => Err(TransportError::Io(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "读超时（半帧留着）",
            ))),
        }
    }

    /// 写一条普通消息（不压缩）。
    pub fn write_frame(
        &mut self,
        message_type: MessageType,
        payload: &[u8],
    ) -> Result<(), TransportError> {
        write_frame(&mut self.stream, message_type, payload).map_err(TransportError::Io)
    }
}

/// 本机要发的 Hello。
#[must_use]
pub fn local_hello() -> Hello {
    Hello {
        device_name: std::env::var("COMPUTERNAME")
            .or_else(|_| std::env::var("HOSTNAME"))
            .unwrap_or_else(|_| "synctclient-next".to_owned()),
        client_name: "synctclient-next".to_owned(),
        client_version: format!("v{}", env!("CARGO_PKG_VERSION")),
        num_connections: 1,
        timestamp: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX))
            .unwrap_or(0),
    }
}

/// 连上一个 BEP 端点：TCP → TLS → 校验 DeviceId → 交换 Hello。
///
/// 返回的连接上还没有 Exchange ClusterConfig（调用方自己来做）。
pub fn connect(
    addr: &str,
    identity: &DeviceIdentity,
    expected: Option<DeviceId>,
) -> Result<Connection, TransportError> {
    let tcp = TcpStream::connect(addr)?;
    connect_tcp(tcp, identity, expected, HANDSHAKE_TIMEOUT)
}

/// 和 `connect` 相同，但 TCP 连接和 TLS/Hello 握手都受 `timeout` 约束。
///
/// 给常驻重连用：对端不可达时不要让进程卡在系统的 TCP 超时里，也别让托盘退出按钮等太久。
pub fn connect_with_timeout(
    addr: &str,
    identity: &DeviceIdentity,
    expected: Option<DeviceId>,
    timeout: Duration,
) -> Result<Connection, TransportError> {
    let addrs: Vec<SocketAddr> = addr.to_socket_addrs()?.collect();
    if addrs.is_empty() {
        return Err(TransportError::Io(io::Error::new(
            io::ErrorKind::NotFound,
            format!("解析不到地址：{addr}"),
        )));
    }
    let started = Instant::now();
    let mut last_err = None;
    for address in addrs {
        let elapsed = started.elapsed();
        if elapsed >= timeout {
            break;
        }
        let remaining = timeout.saturating_sub(elapsed);
        match TcpStream::connect_timeout(&address, remaining) {
            Ok(tcp) => {
                let handshake_budget = timeout.saturating_sub(started.elapsed());
                if handshake_budget.is_zero() {
                    break;
                }
                return connect_tcp(tcp, identity, expected, handshake_budget);
            }
            Err(e) => last_err = Some(e),
        }
    }
    Err(TransportError::Io(last_err.unwrap_or_else(|| {
        io::Error::new(io::ErrorKind::TimedOut, format!("连接 {addr} 超时"))
    })))
}

fn connect_tcp(
    tcp: TcpStream,
    identity: &DeviceIdentity,
    expected: Option<DeviceId>,
    handshake_timeout: Duration,
) -> Result<Connection, TransportError> {
    tcp.set_read_timeout(Some(handshake_timeout))?;
    tcp.set_write_timeout(Some(handshake_timeout))?;
    let _ = tcp.set_nodelay(true);

    let config = identity.tls_client_config()?;
    let server_name = ServerName::try_from("syncthing".to_owned())
        .map_err(|_| TransportError::Decode("构造 TLS 服务器名失败".to_owned()))?;
    let conn = ClientConnection::new(Arc::new(config), server_name)?;
    let mut tls = StreamOwned::new(conn, tcp);
    tls.conn.complete_io(&mut tls.sock)?;

    let alpn = tls.conn.alpn_protocol().map(|p| p.to_vec());
    let certs = tls.conn.peer_certificates().ok_or(TransportError::BadCertificate(
        "对端没有给证书".to_owned(),
    ))?;
    let device_id = device_id_from_certs(certs)?;
    check_peer(device_id, identity, expected)?;

    finish_handshake(Box::new(tls), device_id, alpn)
}

/// 接受一条连进来的 TCP 流：TLS → 校验 DeviceId → 交换 Hello。
pub fn accept(
    tcp: TcpStream,
    identity: &DeviceIdentity,
    expected: Option<DeviceId>,
) -> Result<Connection, TransportError> {
    tcp.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
    tcp.set_write_timeout(Some(HANDSHAKE_TIMEOUT))?;
    let _ = tcp.set_nodelay(true);

    let config = identity.tls_server_config()?;
    let conn = ServerConnection::new(Arc::new(config))?;
    let mut tls = StreamOwned::new(conn, tcp);
    tls.conn.complete_io(&mut tls.sock)?;

    let alpn = tls.conn.alpn_protocol().map(|p| p.to_vec());
    let certs = tls.conn.peer_certificates().ok_or(TransportError::BadCertificate(
        "对端没有给证书".to_owned(),
    ))?;
    let device_id = device_id_from_certs(certs)?;
    check_peer(device_id, identity, expected)?;

    finish_handshake(Box::new(tls), device_id, alpn)
}

fn finish_handshake(
    mut stream: Box<dyn ReadWrite>,
    device_id: DeviceId,
    alpn: Option<Vec<u8>>,
) -> Result<Connection, TransportError> {
    write_hello(&mut stream, &local_hello())?;
    let hello = read_hello(&mut stream)?;
    Ok(Connection {
        stream,
        decoder: FrameDecoder::new(),
        device_id,
        hello,
        alpn,
    })
}

fn device_id_from_certs(certs: &[CertificateDer<'static>]) -> Result<DeviceId, TransportError> {
    if certs.len() != 1 {
        return Err(TransportError::BadCertificate(format!(
            "对端给了 {} 张证书，Syncthing 只接受恰好 1 张",
            certs.len()
        )));
    }
    Ok(DeviceId::from_certificate_der(certs[0].as_ref()))
}

fn check_peer(
    device_id: DeviceId,
    identity: &DeviceIdentity,
    expected: Option<DeviceId>,
) -> Result<(), TransportError> {
    if device_id == identity.device_id() {
        return Err(TransportError::ConnectedToSelf);
    }
    if let Some(expected) = expected {
        if device_id != expected {
            return Err(TransportError::UnexpectedDevice {
                expected,
                got: device_id,
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::thread;

    fn empty_cluster() -> ClusterConfig {
        ClusterConfig {
            folders: Vec::new(),
            secondary: false,
        }
    }

    #[test]
    fn loopback_handshake_exchanges_hello_and_cluster_config() {
        let server_id = DeviceIdentity::generate().unwrap();
        let client_id = DeviceIdentity::generate().unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();

        let server_identity = server_id.clone();
        let expected_client = client_id.device_id();
        let handle = thread::spawn(move || {
            let (tcp, _) = listener.accept().unwrap();
            let mut conn = accept(tcp, &server_identity, Some(expected_client)).unwrap();
            conn.send_cluster_config(&empty_cluster()).unwrap();
            let cc = conn.read_cluster_config().unwrap();
            assert_eq!(conn.device_id(), expected_client);
            assert_eq!(conn.hello().client_name, "synctclient-next");
            assert_eq!(conn.alpn(), Some(b"bep/1.0".as_slice()));
            (conn.device_id(), cc)
        });

        let mut client = connect_with_timeout(
            &addr,
            &client_id,
            Some(server_id.device_id()),
            Duration::from_secs(5),
        )
        .unwrap();
        let cc = client.read_cluster_config().unwrap();
        client.send_cluster_config(&empty_cluster()).unwrap();
        assert_eq!(client.device_id(), server_id.device_id());
        assert_eq!(client.alpn(), Some(b"bep/1.0".as_slice()));
        assert!(cc.folders.is_empty());

        let (server_saw, _) = handle.join().unwrap();
        assert_eq!(server_saw, client_id.device_id());
    }

    #[test]
    fn a_different_expected_device_id_is_rejected() {
        let server_id = DeviceIdentity::generate().unwrap();
        let client_id = DeviceIdentity::generate().unwrap();
        let wrong = DeviceIdentity::generate().unwrap().device_id();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();

        let server_identity = server_id.clone();
        let handle = thread::spawn(move || {
            let (tcp, _) = listener.accept().unwrap();
            let _ = accept(tcp, &server_identity, None);
        });

        let result = connect(&addr, &client_id, Some(wrong));
        match result {
            Err(TransportError::UnexpectedDevice { expected, got }) => {
                assert_eq!(expected, wrong);
                assert_eq!(got, server_id.device_id());
            }
            _ => panic!("应该因为 DeviceId 不对而失败"),
        }
        let _ = handle.join();
    }
}
