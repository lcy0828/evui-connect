//! Pure-Rust in-memory TLS 1.2 client state machine (`rustls` + `ring`) for AAP `SSL_HANDSHAKE` and encrypted frames.

use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::Arc;

use rustls::client::ResolvesClientCert;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
#[allow(deprecated)]
use rustls::crypto::ring::default_provider;
use rustls::crypto::{verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs1KeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::sign::CertifiedKey;
use rustls::{ClientConfig, ClientConnection, DigitallySignedStruct, Error as RustlsError, SignatureScheme};

/// Canonical open-source AASDK Google Automotive Link headunit client certificate (RSA-2048).
pub const DEFAULT_CLIENT_CERT_PEM: &str = "\
-----BEGIN CERTIFICATE-----\n\
MIIDKjCCAhICARswDQYJKoZIhvcNAQELBQAwWzELMAkGA1UEBhMCVVMxEzARBgNV\n\
BAgMCkNhbGlmb3JuaWExFjAUBgNVBAcMDU1vdW50YWluIFZpZXcxHzAdBgNVBAoM\n\
Fkdvb2dsZSBBdXRvbW90aXZlIExpbmswJhcRMTQwNzA0MDAwMDAwLTA3MDAXETQ1\n\
MDQyOTE0MjgzOC0wNzAwMFMxCzAJBgNVBAYTAkpQMQ4wDAYDVQQIDAVUb2t5bzER\n\
MA8GA1UEBwwISGFjaGlvamkxFDASBgNVBAoMC0pWQyBLZW53b29kMQswCQYDVQQL\n\
DAIwMTCCASIwDQYJKoZIhvcNAQEBBQADggEPADCCAQoCggEBAM911mNnUfx+WJtx\n\
uk06GO7kXRW/gXUVNQBkbAFZmVdVNvLoEQNthi2X8WCOwX6n6oMPxU2MGJnvicP3\n\
6kBqfHhfQ2Fvqlf7YjjhgBHh0lqKShVPxIvdatBjVQ76aym5H3GpkigLGkmeyiVo\n\
VO8oc3cJ1bO96wFRmk7kJbYcEjQyakODPDu4QgWUTwp1Z8Dn41ARMG5OFh6otITL\n\
XBzj9REkUPkxfS03dBXGr5/LIqvSsnxib1hJ47xnYJXROUsBy3e6T+fYZEEzZa7y\n\
7tFioHIQ8G/TziPmvFzmQpaWMGiYfoIgX8WoR3GD1diYW+wBaZTW+4SFUZJmRKgq\n\
TbMNFkMCAwEAATANBgkqhkiG9w0BAQsFAAOCAQEAsGdH5VFn78WsBElMXaMziqFC\n\
zmilkvr85/QpGCIztI0FdF6xyMBJk/gYs2thwvF+tCCpXoO8mjgJuvJZlwr6fHzK\n\
Ox5hNUb06AeMtsUzUfFjSZXKrSR+XmclVd+Z6/ie33VhGePOPTKYmJ/PPfTT9wvT\n\
93qswcxhA+oX5yqLbU3uDPF1ZnJaEeD/YN45K/4eEA4/0SDXaWW14OScdS2LV0Bc\n\
YmsbkPVNYZn37FlY7e2Z4FUphh0A7yME2Eh/e57QxWrJ1wubdzGnX8mrABc67ADU\n\
U5r9tlTRqMs7FGOk6QS2Cxp4pqeVQsrPts4OEwyPUyb3LfFNo3+sP111D9zEow==\n\
-----END CERTIFICATE-----\n";

/// Matching RSA-2048 private key for `DEFAULT_CLIENT_CERT_PEM`.
pub const DEFAULT_CLIENT_KEY_PEM: &str = "\
-----BEGIN RSA PRIVATE KEY-----\n\
MIIEowIBAAKCAQEAz3XWY2dR/H5Ym3G6TToY7uRdFb+BdRU1AGRsAVmZV1U28ugR\n\
A22GLZfxYI7Bfqfqgw/FTYwYme+Jw/fqQGp8eF9DYW+qV/tiOOGAEeHSWopKFU/E\n\
i91q0GNVDvprKbkfcamSKAsaSZ7KJWhU7yhzdwnVs73rAVGaTuQlthwSNDJqQ4M8\n\
O7hCBZRPCnVnwOfjUBEwbk4WHqi0hMtcHOP1ESRQ+TF9LTd0Fcavn8siq9KyfGJv\n\
WEnjvGdgldE5SwHLd7pP59hkQTNlrvLu0WKgchDwb9POI+a8XOZClpYwaJh+giBf\n\
xahHcYPV2Jhb7AFplNb7hIVRkmZEqCpNsw0WQwIDAQABAoIBAB2u7ZLheKCY71Km\n\
bhKYqnKb6BmxgfNfqmq4858p07/kKG2O+Mg1xooFgHrhUhwuKGbCPee/kNGNrXeF\n\
pFW9JrwOXVS2pnfaNw6ObUWhuvhLaxgrhqLAdoUEgWoYOHcKzs3zhj8Gf6di+edq\n\
SyTA8+xnUtVZ6iMRKvP4vtCUqaIgBnXdmQbGINP+/4Qhb5R7XzMt/xPe6uMyAIyC\n\
y5Fm9HnvekaepaeFEf3bh4NV1iN/R8px6cFc6ELYxIZc/4Xbm91WGqSdB0iSriaZ\n\
TjgrmaFjSO40tkCaxI9N6DGzJpmpnMn07ifhl2VjnGOYwtyuh6MKEnyLqTrTg9x0\n\
i3mMwskCgYEA9IyljPRerXxHUAJt+cKOayuXyNt80q9PIcGbyRNvn7qIY6tr5ut+\n\
ZbaFgfgHdSJ/4nICRq02HpeDJ8oj9BmhTAhcX6c1irH5ICjRlt40qbPwemIcpybt\n\
mb+DoNYbI8O4dUNGH9IPfGK8dRpOok2m+ftfk94GmykWbZF5CnOKIp8CgYEA2Syc\n\
5xlKB5Qk2ZkwXIzxbzozSfunHhWWdg4lAbyInwa6Y5GB35UNdNWI8TAKZsN2fKvX\n\
RFgCjbPreUbREJaM3oZ92o5X4nFxgjvAE1tyRqcPVbdKbYZgtcqqJX06sW/g3r/3\n\
RH0XPj2SgJIHew9sMzjGWDViMHXLmntI8rVA7d0CgYBOr36JFwvrqERN0ypNpbMr\n\
epBRGYZVSAEfLGuSzEUrUNqXr019tKIr2gmlIwhLQTmCxApFcXArcbbKs7jTzvde\n\
PoZyZJvOr6soFNozP/YT8Ijc5/quMdFbmgqhUqLS5CPS3z2N+YnwDNj0mO1aPcAP\n\
STmcm2DmxdaolJksqrZ0owKBgQCD0KJDWoQmaXKcaHCEHEAGhMrQot/iULQMX7Vy\n\
gl5iN5E2EgFEFZIfUeRWkBQgH49xSFPWdZzHKWdJKwSGDvrdrcABwdfx520/4MhK\n\
d3y7CXczTZbtN1zHuoTfUE0pmYBhcx7AATT0YCblxrynosrHpDQvIefBBh5YW3AB\n\
cKZCOQKBgEM/ixzI/OVSZ0Py2g+XV8+uGQyC5XjQ6cxkVTX3Gs0ZXbemgUOnX8co\n\
eCXS4VrhEf4/HYMWP7GB5MFUOEVtlLiLM05ruUL7CrphdfgayDXVcTPfk75lLhmu\n\
KAwp3tIHPoJOQiKNQ3/qks5km/9dujUGU2ARiU3qmxLMdgegFz8e\n\
-----END RSA PRIVATE KEY-----\n";

/// Parse one DER TLV `(tag, value_slice, rest_slice)` without allocating.
fn der_read_tlv(input: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let &tag = input.first()?;
    let &len0 = input.get(1)?;
    let (len, hdr_len) = if (len0 & 0x80) == 0 {
        (usize::from(len0), 2usize)
    } else {
        let count = usize::from(len0 & 0x7F);
        if count == 0 || count > 4 || input.len() < 2 + count {
            return None;
        }
        let mut n = 0usize;
        for &b in &input[2..2 + count] {
            n = (n << 8) | usize::from(b);
        }
        (n, 2 + count)
    };
    let end = hdr_len.checked_add(len)?;
    if end > input.len() {
        return None;
    }
    Some((tag, &input[hdr_len..end], &input[end..]))
}

/// Extracts the raw `subjectPublicKey` BIT STRING payload from an X.509 v1/v2/v3 DER certificate.
///
/// Android Auto phones present Google Automotive Link X.509 v1 certificates (often with `-0700`
/// UTCTime offsets), which `webpki::EndEntityCert` rejects outright. Extracting SPKI directly lets
/// us still run real cryptographic signature verification via `ring` (`SignatureVerificationAlgorithm`).
fn extract_x509_spki_key_bytes(cert_der: &[u8]) -> Option<&[u8]> {
    let (outer_tag, cert_seq, _) = der_read_tlv(cert_der)?;
    if outer_tag != 0x30 {
        return None;
    }
    let (tbs_tag, mut tbs, _) = der_read_tlv(cert_seq)?;
    if tbs_tag != 0x30 {
        return None;
    }
    // Optional `[0] EXPLICIT Version` (absent in X.509 v1)
    if tbs.first() == Some(&0xA0) {
        let (_, _, rest) = der_read_tlv(tbs)?;
        tbs = rest;
    }
    // Skip: serialNumber, signature, issuer, validity, subject (5 DER elements)
    for _ in 0..5 {
        let (_, _, rest) = der_read_tlv(tbs)?;
        tbs = rest;
    }
    // Next element is SubjectPublicKeyInfo ::= SEQUENCE { algorithm AlgorithmIdentifier, subjectPublicKey BIT STRING }
    let (spki_tag, spki, _) = der_read_tlv(tbs)?;
    if spki_tag != 0x30 {
        return None;
    }
    let (alg_tag, _, rest) = der_read_tlv(spki)?;
    if alg_tag != 0x30 {
        return None;
    }
    let (bit_tag, bit_val, _) = der_read_tlv(rest)?;
    if bit_tag != 0x03 || bit_val.is_empty() || bit_val[0] != 0 {
        return None;
    }
    Some(&bit_val[1..])
}

#[derive(Debug)]
struct AcceptPhoneCertVerifier {
    algs: rustls::crypto::WebPkiSupportedAlgorithms,
}

impl AcceptPhoneCertVerifier {
    fn verify_spki_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
        tls13_strict: bool,
    ) -> Result<HandshakeSignatureValid, RustlsError> {
        let allowed_in_tls13 = matches!(
            dss.scheme,
            SignatureScheme::ECDSA_NISTP256_SHA256
                | SignatureScheme::ECDSA_NISTP384_SHA384
                | SignatureScheme::ECDSA_NISTP521_SHA512
                | SignatureScheme::RSA_PSS_SHA256
                | SignatureScheme::RSA_PSS_SHA384
                | SignatureScheme::RSA_PSS_SHA512
                | SignatureScheme::ED25519
                | SignatureScheme::ED448
        );
        if tls13_strict && !allowed_in_tls13 {
            return Err(RustlsError::PeerMisbehaved(
                rustls::PeerMisbehaved::SignedHandshakeWithUnadvertisedSigScheme,
            ));
        }
        let pk_bytes = extract_x509_spki_key_bytes(cert.as_ref())
            .ok_or(RustlsError::InvalidCertificate(rustls::CertificateError::BadEncoding))?;
        let Some((_, candidates)) = self.algs.mapping.iter().find(|(scheme, _)| *scheme == dss.scheme) else {
            return Err(RustlsError::PeerMisbehaved(
                rustls::PeerMisbehaved::SignedHandshakeWithUnadvertisedSigScheme,
            ));
        };
        let algs: &[_] = if tls13_strict {
            &candidates[..candidates.len().min(1)]
        } else {
            candidates
        };
        for alg in algs {
            if alg.verify_signature(pk_bytes, message, dss.signature()).is_ok() {
                return Ok(HandshakeSignatureValid::assertion());
            }
        }
        Err(RustlsError::InvalidCertificate(
            rustls::CertificateError::BadSignature,
        ))
    }
}

impl ServerCertVerifier for AcceptPhoneCertVerifier {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, RustlsError> {
        // Android Auto phones present an internal Google Automotive Link server certificate
        // over the local Bluetooth-bootstrapped 5 GHz SoftAP without a public DNS CA chain.
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, RustlsError> {
        match verify_tls12_signature(message, cert, dss, &self.algs) {
            Ok(valid) => Ok(valid),
            Err(_) => self.verify_spki_signature(message, cert, dss, false),
        }
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, RustlsError> {
        match verify_tls13_signature(message, cert, dss, &self.algs) {
            Ok(valid) => Ok(valid),
            Err(_) => self.verify_spki_signature(message, cert, dss, true),
        }
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algs.supported_schemes()
    }
}

#[derive(Debug)]
struct FixedClientCertResolver(Arc<CertifiedKey>);

impl ResolvesClientCert for FixedClientCertResolver {
    fn resolve(&self, _root_hint_subjects: &[&[u8]], _sigschemes: &[SignatureScheme]) -> Option<Arc<CertifiedKey>> {
        Some(self.0.clone())
    }

    fn has_certs(&self) -> bool {
        true
    }
}

pub struct AaTls {
    conn: ClientConnection,
}

impl AaTls {
    pub fn new_default() -> io::Result<Self> {
        Self::from_pem(DEFAULT_CLIENT_CERT_PEM, DEFAULT_CLIENT_KEY_PEM)
    }

    /// Loads optional `client.crt` + `client.key` from `dir`, falling back to the built-in open-source credentials.
    pub fn load_or_default(dir: Option<&Path>) -> io::Result<Self> {
        if let Some(d) = dir {
            let crt_p = d.join("client.crt");
            let key_p = d.join("client.key");
            if let (Ok(crt), Ok(key)) = (std::fs::read_to_string(&crt_p), std::fs::read_to_string(&key_p)) {
                return Self::from_pem(&crt, &key);
            }
        }
        Self::new_default()
    }

    pub fn from_pem(cert_pem: &str, key_pem: &str) -> io::Result<Self> {
        let cert_der = decode_pem_block(cert_pem, "CERTIFICATE")
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid PEM certificate"))?;
        let key = if let Some(der) = decode_pem_block(key_pem, "RSA PRIVATE KEY") {
            PrivateKeyDer::Pkcs1(PrivatePkcs1KeyDer::from(der))
        } else if let Some(der) = decode_pem_block(key_pem, "PRIVATE KEY") {
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(der))
        } else {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid PEM private key"));
        };

        #[allow(deprecated)]
        let provider = Arc::new(default_provider());
        let signing_key = provider
            .key_provider
            .load_private_key(key)
            .map_err(|e| io::Error::other(format!("rustls client key: {e}")))?;
        // Use `CertifiedKey::new` + `ResolvesClientCert` directly so the canonical Google Automotive Link
        // X.509 v1 head-unit client certificate is presented verbatim without webpki's v3-only check.
        let certified = Arc::new(CertifiedKey::new(vec![CertificateDer::from(cert_der)], signing_key));
        let verifier = Arc::new(AcceptPhoneCertVerifier {
            algs: provider.signature_verification_algorithms,
        });
        // Lock to TLS 1.2 as required by Android Auto AAP/GAL headunit specification.
        let config = ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS12])
            .map_err(|e| io::Error::other(format!("rustls versions: {e}")))?
            .dangerous()
            .with_custom_certificate_verifier(verifier)
            .with_client_cert_resolver(Arc::new(FixedClientCertResolver(certified)));

        let server_name = ServerName::try_from("android-auto.local")
            .map_err(|e| io::Error::other(format!("server name: {e}")))?;
        let conn = ClientConnection::new(Arc::new(config), server_name)
            .map_err(|e| io::Error::other(format!("rustls ClientConnection: {e}")))?;
        Ok(Self { conn })
    }

    /// Produces the initial TLS ClientHello bytes to wrap in `SSL_HANDSHAKE (0x0003)`.
    pub fn start_handshake(&mut self) -> io::Result<Vec<u8>> {
        self.drain_outgoing()
    }

    /// Feeds incoming TLS handshake records from `SSL_HANDSHAKE (0x0003)`.
    /// Returns `(outgoing_handshake_bytes, handshake_complete)`.
    pub fn feed_handshake(&mut self, incoming: &[u8]) -> io::Result<(Vec<u8>, bool)> {
        let mut cursor = io::Cursor::new(incoming);
        while (cursor.position() as usize) < incoming.len() {
            let n = self.conn.read_tls(&mut cursor)?;
            if n == 0 {
                break;
            }
            self.conn
                .process_new_packets()
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("TLS handshake: {e}")))?;
        }
        let out = self.drain_outgoing()?;
        Ok((out, !self.conn.is_handshaking()))
    }

    pub fn is_handshaking(&self) -> bool {
        self.conn.is_handshaking()
    }

    /// Encrypts one AAP plaintext payload into TLS application data record(s).
    pub fn encrypt(&mut self, plain: &[u8]) -> io::Result<Vec<u8>> {
        self.conn.writer().write_all(plain)?;
        self.conn.writer().flush()?;
        self.drain_outgoing()
    }

    /// Decrypts TLS application data record(s) from an encrypted AAP frame into plaintext.
    pub fn decrypt(&mut self, cipher: &[u8]) -> io::Result<Vec<u8>> {
        let mut cursor = io::Cursor::new(cipher);
        let mut plain = Vec::with_capacity(cipher.len());
        while (cursor.position() as usize) < cipher.len() {
            let n = self.conn.read_tls(&mut cursor)?;
            if n == 0 {
                break;
            }
            self.conn
                .process_new_packets()
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("TLS decrypt: {e}")))?;
            self.drain_plaintext(&mut plain)?;
        }
        self.drain_plaintext(&mut plain)?;
        Ok(plain)
    }

    fn drain_outgoing(&mut self) -> io::Result<Vec<u8>> {
        let mut out = Vec::new();
        while self.conn.wants_write() {
            let n = self.conn.write_tls(&mut out)?;
            if n == 0 {
                break;
            }
        }
        Ok(out)
    }

    fn drain_plaintext(&mut self, dst: &mut Vec<u8>) -> io::Result<()> {
        let mut tmp = [0u8; 4096];
        loop {
            match self.conn.reader().read(&mut tmp) {
                Ok(0) => break,
                Ok(n) => dst.extend_from_slice(&tmp[..n]),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
}

pub fn decode_pem_block(pem: &str, label: &str) -> Option<Vec<u8>> {
    let begin = format!("-----BEGIN {label}-----");
    let end = format!("-----END {label}-----");
    let start = pem.find(&begin)? + begin.len();
    let rest = &pem[start..];
    let stop = rest.find(&end)?;
    base64_decode(&rest[..stop])
}

fn base64_decode(input: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut buf = 0u32;
    let mut bits = 0u8;
    for b in input.bytes() {
        if b.is_ascii_whitespace() {
            continue;
        }
        if b == b'=' {
            break;
        }
        let v = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        buf = (buf << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xFF) as u8);
        }
    }
    Some(out)
}
