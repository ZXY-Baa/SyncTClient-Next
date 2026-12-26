//! 设备身份：自签证书、设备 ID、BEP 的 TLS 配置。
//!
//! Syncthing 没有 CA：设备的身份就是证书（DER）的哈希。TLS 最低 1.3，
//! ALPN 是 `bep/1.0`；证书自签，对方的证书由我们自己算出 DeviceId 再比对，
//! 所以这里的验证器接受任何证书 —— 真正的身份核对在握手之后做。

use std::fmt;
use std::fs;
use std::path::Path;
use std::sync::Arc;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{DigitallySignedStruct, Error as TlsError, SignatureScheme};

use stc_protocol::DeviceId;

/// BEP 在 TLS 里协商的 ALPN。
pub const ALPN: &[u8] = b"bep/1.0";

/// 设备证书的 CommonName（Syncthing 用它）。
pub const CERT_COMMON_NAME: &str = "syncthing";

const CERT_FILE: &str = "device.crt";
const KEY_FILE: &str = "device.key";

/// 身份出错。
#[derive(Debug)]
pub enum IdentityError {
    Io(std::io::Error),
    Rcgen(rcgen::Error),
    Tls(TlsError),
    Malformed(String),
}

impl fmt::Display for IdentityError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "身份文件读写失败：{e}"),
            Self::Rcgen(e) => write!(f, "证书生成失败：{e}"),
            Self::Tls(e) => write!(f, "TLS 配置失败：{e}"),
            Self::Malformed(e) => write!(f, "身份文件不对：{e}"),
        }
    }
}

impl std::error::Error for IdentityError {}

impl From<std::io::Error> for IdentityError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<rcgen::Error> for IdentityError {
    fn from(e: rcgen::Error) -> Self {
        Self::Rcgen(e)
    }
}

impl From<TlsError> for IdentityError {
    fn from(e: TlsError) -> Self {
        Self::Tls(e)
    }
}

/// 本机的设备身份：证书（DER）、私钥（PKCS#8 DER）、DeviceId。
#[derive(Clone)]
pub struct DeviceIdentity {
    cert_der: Vec<u8>,
    key_der: Vec<u8>,
    device_id: DeviceId,
}

impl DeviceIdentity {
    /// 生成一张新的自签证书：ECDSA P-384，CN `syncthing`。
    pub fn generate() -> Result<Self, IdentityError> {
        let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P384_SHA384)?;
        let mut params = rcgen::CertificateParams::new(Vec::<String>::new())?;
        params
            .distinguished_name
            .push(rcgen::DnType::CommonName, CERT_COMMON_NAME);
        let cert = params.self_signed(&key)?;

        let cert_der = cert.der().to_vec();
        let key_der = key.serialize_der();
        let device_id = DeviceId::from_certificate_der(&cert_der);

        Ok(Self {
            cert_der,
            key_der,
            device_id,
        })
    }

    /// 从证书和私钥的 DER 还原。
    pub fn from_der(cert_der: Vec<u8>, key_der: Vec<u8>) -> Result<Self, IdentityError> {
        if cert_der.is_empty() || key_der.is_empty() {
            return Err(IdentityError::Malformed("证书或私钥是空的".to_owned()));
        }
        let device_id = DeviceId::from_certificate_der(&cert_der);
        Ok(Self {
            cert_der,
            key_der,
            device_id,
        })
    }

    /// 从目录读身份；没有就生成一份存进去（`device.crt` / `device.key`）。
    pub fn load_or_generate(dir: &Path) -> Result<Self, IdentityError> {
        fs::create_dir_all(dir)?;
        let cert_path = dir.join(CERT_FILE);
        let key_path = dir.join(KEY_FILE);

        match (cert_path.exists(), key_path.exists()) {
            (true, true) => Self::from_der(fs::read(cert_path)?, fs::read(key_path)?),
            (false, false) => {
                let identity = Self::generate()?;
                fs::write(&cert_path, &identity.cert_der)?;
                fs::write(&key_path, &identity.key_der)?;
                Ok(identity)
            }
            _ => Err(IdentityError::Malformed(
                "证书和私钥只有一个存在，不覆盖也不猜测".to_owned(),
            )),
        }
    }

    #[must_use]
    pub fn device_id(&self) -> DeviceId {
        self.device_id
    }

    #[must_use]
    pub fn cert_der(&self) -> &[u8] {
        &self.cert_der
    }

    fn cert_chain(&self) -> Vec<CertificateDer<'static>> {
        vec![CertificateDer::from(self.cert_der.clone())]
    }

    fn private_key(&self) -> PrivateKeyDer<'static> {
        PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(self.key_der.clone()))
    }

    /// BEP 客户端用的 TLS 配置。
    pub fn tls_client_config(&self) -> Result<rustls::ClientConfig, IdentityError> {
        let provider = Arc::new(ring_provider());
        let mut config = rustls::ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(AcceptAnyServer))
            .with_client_auth_cert(self.cert_chain(), self.private_key())?;
        config.alpn_protocols = vec![ALPN.to_vec()];
        Ok(config)
    }

    /// BEP 服务端（监听方）用的 TLS 配置。
    pub fn tls_server_config(&self) -> Result<rustls::ServerConfig, IdentityError> {
        let provider = Arc::new(ring_provider());
        let mut config = rustls::ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .with_client_cert_verifier(Arc::new(AcceptAnyClient))
            .with_single_cert(self.cert_chain(), self.private_key())?;
        config.alpn_protocols = vec![ALPN.to_vec()];
        Ok(config)
    }
}

/// rustls 用 ring 做的密码学 provider。
///
/// rustls 0.23.48 起把 ring 的 `default_provider` 标成了 deprecated：ring 没有
/// 后量子算法。要换成 aws-lc 需要本机再有 cmake/nasm；这里先继续用 ring，
/// 只在同一个地方压掉警告，以后要换只动这一个函数。
#[allow(deprecated)]
fn ring_provider() -> rustls::crypto::CryptoProvider {
    rustls::crypto::ring::default_provider()
}
fn provider_algorithms() -> rustls::crypto::WebPkiSupportedAlgorithms {
    ring_provider().signature_verification_algorithms
}

fn verify_tls13(
    message: &[u8],
    cert: &CertificateDer<'_>,
    dss: &DigitallySignedStruct,
) -> Result<HandshakeSignatureValid, TlsError> {
    rustls::crypto::verify_tls13_signature(message, cert, dss, &provider_algorithms())
}

fn verify_tls12(
    message: &[u8],
    cert: &CertificateDer<'_>,
    dss: &DigitallySignedStruct,
) -> Result<HandshakeSignatureValid, TlsError> {
    rustls::crypto::verify_tls12_signature(message, cert, dss, &provider_algorithms())
}

/// 接受任何服务端证书 —— 身份核对在握手之后用 DeviceId 做。
#[derive(Debug)]
struct AcceptAnyServer;

impl ServerCertVerifier for AcceptAnyServer {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        verify_tls12(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        verify_tls13(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        provider_algorithms().supported_schemes()
    }
}

/// 接受任何客户端证书 —— 同上。
#[derive(Debug)]
struct AcceptAnyClient;

impl ClientCertVerifier for AcceptAnyClient {
    fn root_hint_subjects(&self) -> &[rustls::DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _now: UnixTime,
    ) -> Result<ClientCertVerified, TlsError> {
        Ok(ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        verify_tls12(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        verify_tls13(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        provider_algorithms().supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_identity_has_a_stable_device_id() {
        let identity = DeviceIdentity::generate().unwrap();
        assert_eq!(
            identity.device_id(),
            DeviceId::from_certificate_der(identity.cert_der())
        );
        assert_ne!(identity.device_id(), DeviceId::ZERO);

        let other = DeviceIdentity::generate().unwrap();
        assert_ne!(identity.device_id(), other.device_id());
    }

    #[test]
    fn load_or_generate_keeps_the_same_identity() {
        let dir = std::env::temp_dir().join(format!(
            "stc-identity-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);

        let first = DeviceIdentity::load_or_generate(&dir).unwrap();
        let second = DeviceIdentity::load_or_generate(&dir).unwrap();
        assert_eq!(first.device_id(), second.device_id());
        assert!(dir.join("device.crt").exists());
        assert!(dir.join("device.key").exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn tls_configs_build() {
        let identity = DeviceIdentity::generate().unwrap();
        let client = identity.tls_client_config().unwrap();
        let server = identity.tls_server_config().unwrap();
        assert_eq!(client.alpn_protocols, vec![ALPN.to_vec()]);
        assert_eq!(server.alpn_protocols, vec![ALPN.to_vec()]);
    }
}