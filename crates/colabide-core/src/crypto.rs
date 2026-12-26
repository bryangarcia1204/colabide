//! Identidad (certificado TLS + clave de firma Ed25519), huellas, mTLS con
//! pinning y AEAD para metadatos.

use std::fs;
use std::io;
use std::path::Path;
use std::sync::Arc;

use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use ring::signature::{ED25519, Ed25519KeyPair, KeyPair, UnparsedPublicKey};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{DigitallySignedStruct, DistinguishedName, SignatureScheme};
use sha2::{Digest, Sha256};

/// Proveedor criptográfico único del core: ring (como LocalSend).
/// rustls 0.23.48+ lo marca obsoleto para empujar aws-lc-rs (con post-cuántico),
/// pero aws-lc-rs necesita cmake y compila mucho C: mal encaje en PCs modestos.
/// Revisar en el roadmap cuando rustls 0.24 fije su proveedor por defecto.
#[allow(deprecated)]
pub fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

pub struct Identity {
    pub cert_der: Vec<u8>,
    pub key_der: Vec<u8>,
    /// SHA-256 del DER del certificado, hex en mayúsculas (mismo formato que LocalSend).
    pub fingerprint: String,
    /// Clave Ed25519 para firmar políticas de sala.
    sign_key: Ed25519KeyPair,
    pub sign_public_hex: String,
}

impl Identity {
    /// Carga la identidad de `dir` o la genera:
    /// identity.crt.der, identity.key.der (TLS) e identity.sign.pk8 (Ed25519).
    pub fn load_or_create(dir: &Path) -> io::Result<Self> {
        fs::create_dir_all(dir)?;
        let (cert_path, key_path) = (dir.join("identity.crt.der"), dir.join("identity.key.der"));
        let (cert_der, key_der) = if cert_path.exists() && key_path.exists() {
            (fs::read(&cert_path)?, fs::read(&key_path)?)
        } else {
            let ck = rcgen::generate_simple_self_signed(vec!["colabide".to_string()]).map_err(io::Error::other)?;
            let pair = (ck.cert.der().to_vec(), ck.signing_key.serialize_der());
            fs::write(&cert_path, &pair.0)?;
            write_private(&key_path, &pair.1)?;
            pair
        };
        let sign_path = dir.join("identity.sign.pk8");
        let pk8 = if sign_path.exists() {
            fs::read(&sign_path)?
        } else {
            let doc = Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new())
                .map_err(|_| io::Error::other("no se pudo generar la clave Ed25519"))?;
            write_private(&sign_path, doc.as_ref())?;
            doc.as_ref().to_vec()
        };
        let sign_key = Ed25519KeyPair::from_pkcs8(&pk8).map_err(|_| io::Error::other("clave Ed25519 inválida"))?;
        let sign_public_hex = to_hex_upper(sign_key.public_key().as_ref());
        let fingerprint = fingerprint(&cert_der);
        Ok(Self { cert_der, key_der, fingerprint, sign_key, sign_public_hex })
    }

    fn chain(&self) -> Vec<CertificateDer<'static>> {
        vec![CertificateDer::from(self.cert_der.clone())]
    }

    fn key(&self) -> PrivateKeyDer<'static> {
        PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(self.key_der.clone()))
    }

    /// TLS de servidor con certificado de cliente OBLIGATORIO (mTLS, como LocalSend):
    /// así el receptor sabe con certeza la huella de quien le habla.
    pub fn server_config(&self) -> Result<rustls::ServerConfig, rustls::Error> {
        let p = provider();
        rustls::ServerConfig::builder_with_provider(p.clone())
            .with_safe_default_protocol_versions()?
            .with_client_cert_verifier(Arc::new(AnyClientCert { provider: p }))
            .with_single_cert(self.chain(), self.key())
    }

    /// TLS de cliente: presenta nuestro certificado y sólo acepta el servidor
    /// cuya huella sea `expected_fingerprint`.
    pub fn client_config(&self, expected_fingerprint: &str) -> Result<rustls::ClientConfig, rustls::Error> {
        let p = provider();
        rustls::ClientConfig::builder_with_provider(p.clone())
            .with_safe_default_protocol_versions()?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(PinnedVerifier {
                expected: expected_fingerprint.to_uppercase(),
                provider: p,
            }))
            .with_client_auth_cert(self.chain(), self.key())
    }

    /// Firma Ed25519, hex en mayúsculas.
    /// Firma Ed25519 en bytes (64), para los paquetes de la llamada.
    pub fn sign_raw(&self, msg: &[u8]) -> Vec<u8> {
        self.sign_key.sign(msg).as_ref().to_vec()
    }

    pub fn sign_hex(&self, msg: &[u8]) -> String {
        to_hex_upper(self.sign_key.sign(msg).as_ref())
    }
}

/// Verifica una firma Ed25519 (clave y firma en hex).
pub fn verify_signature(public_hex: &str, msg: &[u8], sig_hex: &str) -> bool {
    match (from_hex(public_hex), from_hex(sig_hex)) {
        (Some(pk), Some(sig)) => UnparsedPublicKey::new(&ED25519, pk).verify(msg, &sig).is_ok(),
        _ => false,
    }
}

#[cfg(unix)]
fn write_private(path: &Path, data: &[u8]) -> io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(path)?;
    f.write_all(data)
}

#[cfg(not(unix))]
fn write_private(path: &Path, data: &[u8]) -> io::Result<()> {
    fs::write(path, data)
}

pub fn fingerprint(cert_der: &[u8]) -> String {
    to_hex_upper(&Sha256::digest(cert_der))
}

pub fn to_hex_upper(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0x0f) as usize] as char);
    }
    s
}

pub fn from_hex(s: &str) -> Option<Vec<u8>> {
    let b = s.as_bytes();
    if b.len() % 2 != 0 {
        return None;
    }
    b.chunks(2)
        .map(|p| Some(((p[0] as char).to_digit(16)? * 16 + (p[1] as char).to_digit(16)?) as u8))
        .collect()
}

pub fn random_bytes<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    getrandom::fill(&mut b).expect("getrandom");
    b
}

/// Token de sesión de transferencia (128 bits).
pub fn random_token() -> String {
    to_hex_upper(&random_bytes::<16>())
}

/// Comparación en tiempo constante para tokens y huellas.
pub fn ct_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// AEAD de metadatos: XChaCha20-Poly1305, salida = nonce(24) || ciphertext.
pub fn seal(key: &[u8; 32], plaintext: &[u8], aad: &[u8]) -> Vec<u8> {
    let cipher = XChaCha20Poly1305::new(key.into());
    let nonce = random_bytes::<24>();
    let mut out = nonce.to_vec();
    let ct = cipher
        .encrypt(XNonce::from_slice(&nonce), Payload { msg: plaintext, aad })
        .expect("cifrado AEAD");
    out.extend_from_slice(&ct);
    out
}

pub fn open(key: &[u8; 32], sealed: &[u8], aad: &[u8]) -> Option<Vec<u8>> {
    if sealed.len() < 24 {
        return None;
    }
    let (nonce, ct) = sealed.split_at(24);
    XChaCha20Poly1305::new(key.into())
        .decrypt(XNonce::from_slice(nonce), Payload { msg: ct, aad })
        .ok()
}

// ---------------- verificadores TLS ----------------

/// Cliente: sólo acepta el certificado de servidor con la huella esperada.
/// Mismo enfoque que packages/core/src/http/client/server_cert_verifier.rs de LocalSend.
#[derive(Debug)]
struct PinnedVerifier {
    expected: String,
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for PinnedVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        if ct_eq(&fingerprint(end_entity.as_ref()), &self.expected) {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General("la huella del certificado no coincide".into()))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider.signature_verification_algorithms.supported_schemes()
    }
}

/// Servidor: exige certificado de cliente y prueba de posesión de su clave
/// (la firma del handshake), pero acepta cualquier certificado autofirmado:
/// la identidad es su huella, y quién puede hacer qué lo decide Go con ella.
#[derive(Debug)]
struct AnyClientCert {
    provider: Arc<CryptoProvider>,
}

impl ClientCertVerifier for AnyClientCert {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _now: UnixTime,
    ) -> Result<ClientCertVerified, rustls::Error> {
        Ok(ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider.signature_verification_algorithms.supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn firma_y_verifica_politica() {
        let dir = std::env::temp_dir().join(format!("colabide-test-{}", to_hex_upper(&random_bytes::<6>())));
        let id = Identity::load_or_create(&dir).unwrap();
        let msg = br#"{"room_id":"abc","perms":["read"]}"#;
        let sig = id.sign_hex(msg);
        assert!(verify_signature(&id.sign_public_hex, msg, &sig));
        assert!(!verify_signature(&id.sign_public_hex, b"otra cosa", &sig));
        // La identidad se recarga igual desde disco.
        let again = Identity::load_or_create(&dir).unwrap();
        assert_eq!(again.fingerprint, id.fingerprint);
        assert_eq!(again.sign_public_hex, id.sign_public_hex);
        let _ = fs::remove_dir_all(dir);
    }
}
