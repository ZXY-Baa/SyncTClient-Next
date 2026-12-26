//! 连接与 BEP 握手：TCP → TLS 1.3（ALPN `bep/1.0`）→ Hello → ClusterConfig。
//!
//! 第一版只走 TCP、一个地址、阻塞式实现：不发现、不并行拨号、不中继。

use std::fmt;
use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use prost::Message;
use rustls::pki_types::{CertificateDer, ServerName};
use rustls::{ClientConnection, ServerConnection, StreamOwned};

use stc_identity::{DeviceIdentity, IdentityError};
use stc_protocol::DeviceId;
use stc_protocol::messages::{ClusterConfig, Hello, MessageType};
use stc_protocol::wire::{Frame, read_frame, read_hello, write_frame, write_hello};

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

/// 握完手知道的对方情况。
#[derive(Debug, Clone, PartialEq)]
pub struct Peer {
    /// 从对端证书算出的 DeviceId。
    pub device_id: DeviceId,
    /// 对端的 Hello。
    pub hello: Hello,
    /// 对端发来的 ClusterConfig。
    pub cluster_config: ClusterConfig,
    /// TLS 协商出的 ALPN（应该等于 `bep/1.0`）。
    pub alpn: Option<Vec<u8>>,
}

/// 已握手的连接。
pub struct Session {
    stream: Box<dyn ReadWrite>,
    peer: Peer,
}

/// 既能读又能写的东西（TLS 流）。
pub trait ReadWrite: Read + Write + Send {}
impl<T: Read + Write + Send + ?Sized> ReadWrite for T {}

impl Session {
    #[must_use]
    pub fn peer(&self) -> &Peer {
        &self.peer
    }

    /// 读下一条普通消息。
    pub fn read_frame(&mut self) -> Result<Frame, TransportError> {
        read_frame(&mut self.stream).map_err(TransportError::Io)
    }

    /// 写一条普通消息（不压缩）。
    pub fn write_frame(
        &mut self,
        message_type: MessageType,
        payload: &[u8],
    ) -> Result<(), TransportError> {
        write_frame(&mut self.stream, message_type, payload).map_err(TransportError::Io)
    }

    /// 拆掉这层壳，拿回底下的流（以后要挂异步引擎时用）。
    #[must_use]
    pub fn into_inner(self) -> Box<dyn ReadWrite> {
        self.stream
    }
}

impl Read for Session {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.stream.read(buf)
    }
}

impl Write for Session {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.stream.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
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

/// 连上一个 BEP 端点，握手完返回 Session。
///
/// `expected` 给了就必须等于从对端证书算出的 DeviceId。
pub fn connect(
    addr: &str,
    identity: &DeviceIdentity,
    expected: Option<DeviceId>,
) -> Result<Session, TransportError> {
    let tcp = TcpStream::connect(addr)?;
    tcp.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
    tcp.set_write_timeout(Some(HANDSHAKE_TIMEOUT))?;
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

    let (hello, cluster_config) = exchange(&mut tls)?;
    Ok(Session {
        stream: Box::new(tls),
        peer: Peer {
            device_id,
            hello,
            cluster_config,
            alpn,
        },
    })
}

/// 接受一条连进来的 TCP 流，握手完返回 Session。
pub fn accept(
    tcp: TcpStream,
    identity: &DeviceIdentity,
    expected: Option<DeviceId>,
) -> Result<Session, TransportError> {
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

    let (hello, cluster_config) = exchange(&mut tls)?;
    Ok(Session {
        stream: Box::new(tls),
        peer: Peer {
            device_id,
            hello,
            cluster_config,
            alpn,
        },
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

/// 双方互发 Hello，然后 ClusterConfig。返回对端的 Hello 和 ClusterConfig。
fn exchange<S: Read + Write>(stream: &mut S) -> Result<(Hello, ClusterConfig), TransportError> {
    write_hello(stream, &local_hello())?;
    let hello = read_hello(stream)?;

    let mine = ClusterConfig {
        folders: Vec::new(),
        secondary: false,
    };
    write_frame(stream, MessageType::ClusterConfig, &mine.encode_to_vec())?;

    for _ in 0..16 {
        let frame = read_frame(stream)?;
        match frame.message_type {
            MessageType::ClusterConfig => {
                let cluster_config = ClusterConfig::decode(frame.payload.as_slice())
                    .map_err(|e| TransportError::Decode(format!("ClusterConfig：{e}")))?;
                return Ok((hello, cluster_config));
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

    Err(TransportError::Decode(
        "等了 16 条消息也没等到 ClusterConfig".to_owned(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::thread;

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
            accept(tcp, &server_identity, Some(expected_client)).unwrap()
        });

        let client = connect(&addr, &client_id, Some(server_id.device_id())).unwrap();
        assert_eq!(client.peer().device_id, server_id.device_id());
        assert_eq!(client.peer().hello.client_name, "synctclient-next");
        assert_eq!(client.peer().alpn.as_deref(), Some(b"bep/1.0".as_slice()));

        let server = handle.join().unwrap();
        assert_eq!(server.peer().device_id, client_id.device_id());
        assert_eq!(server.peer().alpn.as_deref(), Some(b"bep/1.0".as_slice()));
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