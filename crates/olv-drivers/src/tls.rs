//! TLS set-up shared by the drivers: which certificates to trust, the CA
//! and client files, and plain words for what went wrong. PostgreSQL,
//! SQL Server and ClickHouse use the rustls config built here; MySQL's
//! driver builds its own from the bytes in [`TlsFiles`].

use std::error::Error as StdError;
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use olv_core::{ConnectionConfig, TlsMode, TlsSettings};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::WebPkiServerVerifier;
use rustls::crypto::CryptoProvider;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::{
    AlertDescription, CertificateError, ClientConfig, DigitallySignedStruct, RootCertStore,
    SignatureScheme,
};

use crate::DriverError;

pub(crate) fn ring() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// What a connection's TLS needs: the rustls config, the name the
/// certificate must carry, and what to say when it fails.
#[derive(Clone)]
pub(crate) struct Tls {
    pub config: Arc<ClientConfig>,
    pub name: ServerName<'static>,
    pub why: Explain,
}

/// The facts an error message names.
#[derive(Clone, Debug, Default)]
pub(crate) struct Explain {
    pub host: String,
    pub ca_file: Option<String>,
    pub cert_file: Option<String>,
}

/// The TLS set-up for `config`, or `None` when its mode is Off. File
/// problems (a moved CA file, a key without its certificate) come back as
/// connect errors before any network traffic.
pub(crate) fn setup(config: &ConnectionConfig) -> Result<Option<Tls>, DriverError> {
    let tls = config.tls();
    if tls.mode == TlsMode::Off {
        return Ok(None);
    }
    let host = config.tls_server_name();
    let name = ServerName::try_from(host.clone())
        .map_err(|_| DriverError::connect(format!("{host} is not a host name TLS can check")))?;
    Ok(Some(Tls {
        config: Arc::new(client_config(&tls)?),
        name,
        why: Explain {
            host,
            ca_file: nonempty(&tls.ca_file),
            cert_file: nonempty(&tls.cert_file),
        },
    }))
}

fn nonempty(s: &Option<String>) -> Option<String> {
    s.as_ref()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

/// `~/x` and `~\x` start in the home folder.
fn expand(path: &str) -> PathBuf {
    let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"));
    match (path.strip_prefix("~/").or(path.strip_prefix("~\\")), home) {
        (Some(rest), Some(home)) => PathBuf::from(home).join(rest),
        _ => PathBuf::from(path),
    }
}

pub(crate) fn client_config(tls: &TlsSettings) -> Result<ClientConfig, DriverError> {
    build(tls, false, |v| v)
}

/// Why the last certificate was refused, kept by [`recording_config`].
pub(crate) type Refusal = Arc<Mutex<Option<rustls::Error>>>;

/// [`client_config`] for a driver whose errors lose rustls's own error
/// (tiberius turns it into text): the refusal is kept on the side.
/// `old_certs`: when the certificate is not checked, an X.509 v1 one is
/// taken too (SQL Server makes one itself when none is set up).
pub(crate) fn recording_config(
    tls: &TlsSettings,
    old_certs: bool,
) -> Result<(ClientConfig, Refusal), DriverError> {
    let refusal = Refusal::default();
    let kept = refusal.clone();
    let config = build(tls, old_certs, move |inner| {
        Arc::new(Recorder {
            inner,
            refusal: kept.clone(),
        })
    })?;
    Ok((config, refusal))
}

fn build(
    tls: &TlsSettings,
    old_certs: bool,
    wrap: impl Fn(Arc<dyn ServerCertVerifier>) -> Arc<dyn ServerCertVerifier>,
) -> Result<ClientConfig, DriverError> {
    let provider = ring();
    let builder = ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .map_err(|e| DriverError::connect(format!("TLS set-up failed: {e}")))?;
    let ca = nonempty(&tls.ca_file);
    let builder = if tls.mode.checks_ca() {
        let roots = Arc::new(match &ca {
            Some(file) => roots_from(file)?,
            None => this_pc_roots()?,
        });
        let webpki = WebPkiServerVerifier::builder_with_provider(roots, provider)
            .build()
            .map_err(|e| DriverError::connect(format!("TLS set-up failed: {e}")))?;
        let verifier: Arc<dyn ServerCertVerifier> = if tls.mode == TlsMode::VerifyFull {
            webpki
        } else {
            Arc::new(AnyName(webpki))
        };
        builder
            .dangerous()
            .with_custom_certificate_verifier(wrap(verifier))
    } else {
        let any = AnyCertificate(provider);
        let verifier: Arc<dyn ServerCertVerifier> = if old_certs {
            Arc::new(OldCertsToo(any))
        } else {
            Arc::new(any)
        };
        builder
            .dangerous()
            .with_custom_certificate_verifier(wrap(verifier))
    };
    match (nonempty(&tls.cert_file), nonempty(&tls.key_file)) {
        (None, None) => Ok(builder.with_no_client_auth()),
        (Some(cert), Some(key)) => {
            let chain = certs_from(&cert)?;
            let passphrase = tls.key_passphrase.as_ref().map(|p| p.0.as_str());
            let key_der = key_from(&key, passphrase)?;
            builder.with_client_auth_cert(chain, key_der).map_err(|e| {
                DriverError::connect(match e {
                    rustls::Error::InconsistentKeys(_) => {
                        format!("the key file {key} does not belong to the certificate {cert}")
                    }
                    e => format!("the client certificate could not be used: {e}"),
                })
            })
        }
        _ => Err(DriverError::connect(
            "a client certificate needs both files: the certificate and its key",
        )),
    }
}

fn read(path: &str, what: &str) -> Result<Vec<u8>, DriverError> {
    std::fs::read(expand(path)).map_err(|e| {
        DriverError::connect(if e.kind() == io::ErrorKind::NotFound {
            format!("{what} not found: {path}")
        } else {
            format!("{what} {path} could not be read: {e}")
        })
    })
}

fn certs_from(path: &str) -> Result<Vec<CertificateDer<'static>>, DriverError> {
    let bytes = read(path, "certificate file")?;
    let certs: Vec<_> = CertificateDer::pem_slice_iter(&bytes)
        .filter_map(Result::ok)
        .collect();
    if certs.is_empty() {
        return Err(DriverError::connect(format!(
            "{path} holds no PEM certificate (a block starting \"-----BEGIN CERTIFICATE-----\")"
        )));
    }
    Ok(certs)
}

fn roots_from(path: &str) -> Result<RootCertStore, DriverError> {
    let bytes = read(path, "CA file")?;
    let mut roots = RootCertStore::empty();
    let certs = CertificateDer::pem_slice_iter(&bytes).filter_map(Result::ok);
    let (added, _) = roots.add_parsable_certificates(certs);
    if added == 0 {
        return Err(DriverError::connect(format!(
            "{path} holds no PEM certificate (a block starting \"-----BEGIN CERTIFICATE-----\")"
        )));
    }
    Ok(roots)
}

fn this_pc_roots() -> Result<RootCertStore, DriverError> {
    let found = rustls_native_certs::load_native_certs();
    let mut roots = RootCertStore::empty();
    roots.add_parsable_certificates(found.certs);
    if roots.is_empty() {
        return Err(DriverError::connect(
            "could not read the CAs this PC trusts. Pick the server's CA file under Security",
        ));
    }
    Ok(roots)
}

fn key_from(path: &str, passphrase: Option<&str>) -> Result<PrivateKeyDer<'static>, DriverError> {
    let bytes = key_pem(path, passphrase)?;
    PrivateKeyDer::from_pem_slice(&bytes).map_err(|_| {
        DriverError::connect(format!(
            "{path} holds no PEM private key (a block starting \"-----BEGIN PRIVATE KEY-----\")"
        ))
    })
}

/// The key file's PEM, decrypted when it has a passphrase (PKCS#8, as
/// `openssl pkcs8 -topk8` writes it).
fn key_pem(path: &str, passphrase: Option<&str>) -> Result<Vec<u8>, DriverError> {
    let bytes = read(path, "key file")?;
    let text = String::from_utf8_lossy(&bytes);
    if text.contains("Proc-Type: 4,ENCRYPTED") {
        return Err(DriverError::connect(format!(
            "{path} uses OpenSSL's old way of protecting a key, which Olvanthe cannot read. \
             Convert it once: openssl pkcs8 -topk8 -v2 aes-256-cbc -in {path} -out new-key.pem"
        )));
    }
    if !text.contains("-----BEGIN ENCRYPTED PRIVATE KEY-----") {
        return Ok(bytes);
    }
    let Some(passphrase) = passphrase.filter(|p| !p.is_empty()) else {
        return Err(DriverError::connect(format!(
            "{path} is protected by a passphrase. Enter it under Security (Key passphrase)"
        )));
    };
    let unreadable = || DriverError::connect(format!("{path} is not a key file Olvanthe can read"));
    let (_, doc) = pkcs8::SecretDocument::from_pem(&text).map_err(|_| unreadable())?;
    let info =
        pkcs8::EncryptedPrivateKeyInfoRef::try_from(doc.as_bytes()).map_err(|_| unreadable())?;
    let key = info
        .decrypt(passphrase)
        .map_err(|_| DriverError::connect(format!("the passphrase for {path} is not right")))?;
    let pem = key
        .to_pem("PRIVATE KEY", pkcs8::LineEnding::LF)
        .map_err(|_| unreadable())?;
    Ok(pem.as_bytes().to_vec())
}

/// The bytes behind a connection's TLS files, for a driver that builds its
/// own TLS (mysql_async). Checked exactly as for PostgreSQL first, so a
/// moved file or a key that does not match says so before any traffic.
pub(crate) struct TlsFiles {
    /// The CA file (PEM), when one is set.
    pub ca: Option<Vec<u8>>,
    /// The CAs this PC trusts (DER), when a verify mode has no CA file.
    pub this_pc: Vec<Vec<u8>>,
    /// Client certificate chain and key (PEM).
    pub identity: Option<(Vec<u8>, Vec<u8>)>,
}

pub(crate) fn files(tls: &TlsSettings) -> Result<TlsFiles, DriverError> {
    client_config(tls)?;
    let ca = nonempty(&tls.ca_file);
    let this_pc = match (&ca, tls.mode.checks_ca()) {
        (None, true) => rustls_native_certs::load_native_certs()
            .certs
            .into_iter()
            .map(|c| c.to_vec())
            .collect(),
        _ => Vec::new(),
    };
    let identity = match (nonempty(&tls.cert_file), nonempty(&tls.key_file)) {
        (Some(c), Some(k)) => {
            let passphrase = tls.key_passphrase.as_ref().map(|p| p.0.as_str());
            Some((read(&c, "certificate file")?, key_pem(&k, passphrase)?))
        }
        _ => None,
    };
    Ok(TlsFiles {
        ca: ca.map(|f| read(&f, "CA file")).transpose()?,
        this_pc,
        identity,
    })
}

/// A name the certificate is for, usable as a TLS server name: the first of
/// `presented` (as rustls lists them). A wildcard `*.example.com` gives
/// `x.example.com`, which it covers.
pub(crate) fn a_name_on_it(presented: &[String]) -> Option<String> {
    presented.iter().find_map(|p| {
        let bare = bare_name(p);
        let name = match bare.strip_prefix("*.") {
            Some(rest) => format!("x.{rest}"),
            None => bare.to_owned(),
        };
        ServerName::try_from(name.clone()).ok().map(|_| name)
    })
}

/// A TLS failure already put in words (see [`Explain`]).
#[derive(Debug)]
pub(crate) struct TlsFailed(pub String);

impl std::fmt::Display for TlsFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl StdError for TlsFailed {}

/// The worded failure somewhere in `err`'s chain.
pub(crate) fn find_failed(err: &(dyn StdError + 'static)) -> Option<String> {
    let mut next = Some(err);
    while let Some(e) = next {
        if let Some(f) = e.downcast_ref::<TlsFailed>() {
            return Some(f.0.clone());
        }
        if let Some(inner) = e.downcast_ref::<io::Error>().and_then(|io| io.get_ref()) {
            if let Some(f) = find_failed(inner) {
                return Some(f);
            }
        }
        next = e.source();
    }
    None
}

/// The rustls error somewhere in `err`'s chain. `io::Error` hides its inner
/// error from `source()`, so it is opened by hand.
pub(crate) fn find_rustls<'a>(err: &'a (dyn StdError + 'static)) -> Option<&'a rustls::Error> {
    let mut next = Some(err);
    while let Some(e) = next {
        if let Some(r) = e.downcast_ref::<rustls::Error>() {
            return Some(r);
        }
        if let Some(inner) = e.downcast_ref::<io::Error>().and_then(|io| io.get_ref()) {
            if let Some(r) = find_rustls(inner) {
                return Some(r);
            }
        }
        next = e.source();
    }
    None
}

impl Explain {
    /// A TLS failure in words a user can act on.
    pub(crate) fn say(&self, err: &rustls::Error) -> String {
        use CertificateError as C;
        let host = &self.host;
        match err {
            rustls::Error::InvalidCertificate(c) => match c {
                C::UnknownIssuer => match &self.ca_file {
                    Some(file) => format!(
                        "the server's certificate is not signed by {file}. Check it is the CA \
                         that issued the server's certificate"
                    ),
                    None => "the server's certificate is not signed by a CA this PC trusts. \
                             Pick the server's CA file under Security, or use Require to \
                             encrypt without checking"
                        .into(),
                },
                C::NotValidForName => format!(
                    "the server's certificate is not issued for {host}. Connect with the name \
                     on the certificate, or use Verify CA to skip the name check"
                ),
                C::NotValidForNameContext { presented, .. } => format!(
                    "the server's certificate is not issued for {host} (it is for {}). Connect \
                     with that name, or use Verify CA to skip the name check",
                    presented
                        .iter()
                        .map(|p| bare_name(p))
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
                C::Expired | C::ExpiredContext { .. } => {
                    "the server's certificate has expired. Ask the server's admin to renew it, \
                     or use Require to encrypt without checking"
                        .into()
                }
                C::NotValidYet | C::NotValidYetContext { .. } => {
                    "the server's certificate is not valid yet. Check this PC's date and time"
                        .into()
                }
                C::Revoked => "the server's certificate has been revoked".into(),
                _ if is_old_cert(err) => {
                    "the server's certificate is an old X.509 v1 one (SQL Server makes one \
                     itself when none is set up), which cannot be checked. Give the server a \
                     proper certificate, or use Require to encrypt without checking"
                        .into()
                }
                other => format!("the server's certificate is not valid ({other:?})"),
            },
            rustls::Error::AlertReceived(a) => match (a, &self.cert_file) {
                (AlertDescription::CertificateRequired, None)
                | (AlertDescription::HandshakeFailure, None) => {
                    "the server asks for a client certificate. Add a certificate and key file \
                     under Security"
                        .into()
                }
                (
                    AlertDescription::BadCertificate
                    | AlertDescription::UnknownCA
                    | AlertDescription::CertificateUnknown
                    | AlertDescription::AccessDenied
                    | AlertDescription::DecryptError
                    | AlertDescription::CertificateRequired,
                    Some(cert),
                ) => format!("the server did not accept the client certificate {cert}"),
                (a, _) => format!("the server ended the TLS handshake ({a:?})"),
            },
            rustls::Error::PeerIncompatible(_) => {
                "the server's TLS is too old (TLS 1.2 or newer is needed). Set Security to Off \
                 to connect without encryption"
                    .into()
            }
            rustls::Error::NoCertificatesPresented => "the server sent no certificate".into(),
            other => format!("TLS failed: {other}"),
        }
    }

    /// The message for a failed connect, when TLS is the cause.
    pub(crate) fn reason(&self, err: &(dyn StdError + 'static)) -> Option<String> {
        find_rustls(err).map(|e| self.say(e))
    }
}

/// rustls names what a certificate is for as `DnsName("db.example.com")`
/// or `IpAddress(10.0.0.5)`: keep the name only.
fn bare_name(presented: &str) -> &str {
    match presented.split_once('(') {
        Some((_, rest)) => rest.trim_end_matches(')').trim_matches('"'),
        None => presented,
    }
}

/// Takes any certificate but still checks the handshake signatures, so the
/// link is encrypted to whoever answers (Prefer, Require; ClickHouse on
/// this PC).
#[derive(Debug)]
pub(crate) struct AnyCertificate(pub Arc<CryptoProvider>);

impl ServerCertVerifier for AnyCertificate {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

/// rustls (webpki) cannot read an X.509 v1 certificate.
fn is_old_cert(e: &rustls::Error) -> bool {
    matches!(e, rustls::Error::InvalidCertificate(CertificateError::Other(o))
        if format!("{o:?}").contains("UnsupportedCertVersion"))
}

/// [`AnyCertificate`] that also takes an X.509 v1 certificate. Its
/// handshake signature cannot be checked, which proves nothing anyway when
/// the certificate itself is not checked.
#[derive(Debug)]
struct OldCertsToo(AnyCertificate);

impl ServerCertVerifier for OldCertsToo {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        self.0
            .verify_server_cert(end_entity, intermediates, server_name, ocsp, now)
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        match self.0.verify_tls12_signature(message, cert, dss) {
            Err(e) if is_old_cert(&e) => Ok(HandshakeSignatureValid::assertion()),
            r => r,
        }
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        match self.0.verify_tls13_signature(message, cert, dss) {
            Err(e) if is_old_cert(&e) => Ok(HandshakeSignatureValid::assertion()),
            r => r,
        }
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.supported_verify_schemes()
    }
}

/// Passes everything to `inner`, keeping why a certificate was refused.
#[derive(Debug)]
struct Recorder {
    inner: Arc<dyn ServerCertVerifier>,
    refusal: Refusal,
}

impl ServerCertVerifier for Recorder {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let r = self
            .inner
            .verify_server_cert(end_entity, intermediates, server_name, ocsp, now);
        if let Err(e) = &r {
            if let Ok(mut slot) = self.refusal.lock() {
                *slot = Some(e.clone());
            }
        }
        r
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.inner.supported_verify_schemes()
    }

    fn root_hint_subjects(&self) -> Option<&[rustls::DistinguishedName]> {
        self.inner.root_hint_subjects()
    }
}

/// Verify CA: the chain must lead to a trusted CA, but the certificate may
/// name another host (the full check runs first, then a name-only failure
/// is let through).
#[derive(Debug)]
struct AnyName(Arc<WebPkiServerVerifier>);

impl ServerCertVerifier for AnyName {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        match self
            .0
            .verify_server_cert(end_entity, intermediates, server_name, ocsp, now)
        {
            Err(rustls::Error::InvalidCertificate(
                CertificateError::NotValidForName | CertificateError::NotValidForNameContext { .. },
            )) => Ok(ServerCertVerified::assertion()),
            other => other,
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.0.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.0.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.supported_verify_schemes()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use olv_core::Engine;

    fn cfg(mode: TlsMode) -> ConnectionConfig {
        let mut c = ConnectionConfig::new("t", Engine::Postgres);
        c.host = Some("db.example.com".into());
        c.tls = Some(TlsSettings {
            mode,
            ..Default::default()
        });
        c
    }

    #[test]
    fn a_name_on_the_certificate() {
        let names = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            a_name_on_it(&names(&["DnsName(\"db.internal\")", "IpAddress(10.0.0.5)"])).as_deref(),
            Some("db.internal")
        );
        assert_eq!(
            a_name_on_it(&names(&["DnsName(\"*.rds.example.com\")"])).as_deref(),
            Some("x.rds.example.com")
        );
        assert_eq!(
            a_name_on_it(&names(&["IpAddress(10.0.0.5)"])).as_deref(),
            Some("10.0.0.5")
        );
        assert_eq!(a_name_on_it(&[]), None);
    }

    #[test]
    fn off_means_no_tls_and_the_tunnel_name_wins() {
        assert!(setup(&cfg(TlsMode::Off)).unwrap().is_none());
        let mut c = cfg(TlsMode::Require);
        c.host = Some("127.0.0.1".into());
        c.tls_name = Some("db.example.com".into());
        let tls = setup(&c).unwrap().unwrap();
        assert_eq!(tls.why.host, "db.example.com");
        assert_eq!(
            format!("{:?}", tls.name),
            format!("{:?}", ServerName::try_from("db.example.com").unwrap())
        );
    }

    #[test]
    fn file_problems_say_which_file() {
        let mut c = cfg(TlsMode::VerifyFull);
        c.tls.as_mut().unwrap().ca_file = Some("Z:/nowhere/ca.pem".into());
        let e = setup(&c).err().unwrap();
        assert_eq!(e.message, "CA file not found: Z:/nowhere/ca.pem");

        let dir = std::env::temp_dir().join(format!("olv-tls-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let junk = dir.join("junk.pem");
        std::fs::write(&junk, "not a certificate").unwrap();
        c.tls.as_mut().unwrap().ca_file = Some(junk.to_string_lossy().into());
        assert!(setup(&c)
            .err()
            .unwrap()
            .message
            .contains("holds no PEM certificate"));

        let mut c = cfg(TlsMode::Require);
        c.tls.as_mut().unwrap().cert_file = Some("client.pem".into());
        assert!(setup(&c)
            .err()
            .unwrap()
            .message
            .contains("needs both files"));

        let key = dir.join("enc.key");
        std::fs::write(
            &key,
            "-----BEGIN ENCRYPTED PRIVATE KEY-----\nAAAA\n-----END ENCRYPTED PRIVATE KEY-----\n",
        )
        .unwrap();
        assert!(key_from(&key.to_string_lossy(), None)
            .err()
            .unwrap()
            .message
            .contains("Enter it under Security (Key passphrase)"));
        // OpenSSL's old encrypted form: how to convert it.
        std::fs::write(
            &key,
            "-----BEGIN RSA PRIVATE KEY-----\nProc-Type: 4,ENCRYPTED\nDEK-Info: AES-256-CBC,00\n\nAAAA\n-----END RSA PRIVATE KEY-----\n",
        )
        .unwrap();
        assert!(key_from(&key.to_string_lossy(), Some("x"))
            .err()
            .unwrap()
            .message
            .contains("openssl pkcs8 -topk8"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The TLS lab's client key, protected by a passphrase made up here
    /// (`openssl pkcs8 -topk8`): the file and the passphrase. `None` without
    /// the lab or openssl.
    pub(crate) fn encrypted_lab_key() -> Option<(PathBuf, String)> {
        let lab = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/tls-lab");
        let plain = lab.join("client.key");
        if !plain.exists() {
            return None;
        }
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_nanos();
        let passphrase = format!("lab-{nanos:x}");
        let out = std::env::temp_dir().join(format!("olv-enc-{nanos:x}.key"));
        let ok = std::process::Command::new("openssl")
            .args(["pkcs8", "-topk8", "-v2", "aes-256-cbc", "-in"])
            .arg(&plain)
            .arg("-out")
            .arg(&out)
            .arg("-passout")
            .arg(format!("pass:{passphrase}"))
            .output()
            .ok()?
            .status
            .success();
        ok.then_some((out, passphrase))
    }

    #[test]
    fn a_key_with_a_passphrase_opens_with_it() {
        let Some((enc, pass)) = encrypted_lab_key() else {
            eprintln!("no TLS lab or openssl; skipping");
            return;
        };
        let path = enc.to_string_lossy().into_owned();
        assert!(std::fs::read_to_string(&enc)
            .unwrap()
            .contains("ENCRYPTED PRIVATE KEY"));
        let plain = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/tls-lab/client.key")
            .to_string_lossy()
            .into_owned();
        let opened = key_from(&path, Some(&pass)).unwrap();
        assert_eq!(opened, key_from(&plain, None).unwrap(), "same key inside");
        let wrong = key_from(&path, Some("not-it")).err().unwrap().message;
        assert!(
            wrong.contains("passphrase for") && wrong.contains("is not right"),
            "{wrong}"
        );
        let none = key_from(&path, None).err().unwrap().message;
        assert!(none.contains("Enter it under Security"), "{none}");
        // MySQL gets the decrypted key as PEM.
        let pem = key_pem(&path, Some(&pass)).unwrap();
        assert!(String::from_utf8_lossy(&pem).starts_with("-----BEGIN PRIVATE KEY-----"));
        let _ = std::fs::remove_file(&enc);
    }

    #[test]
    fn each_failure_has_its_own_words() {
        let why = Explain {
            host: "db.example.com".into(),
            ca_file: None,
            cert_file: None,
        };
        let say = |e: rustls::Error| why.say(&e);
        assert!(say(rustls::Error::InvalidCertificate(
            CertificateError::UnknownIssuer
        ))
        .contains("not signed by a CA this PC trusts"));
        assert!(
            say(rustls::Error::InvalidCertificate(CertificateError::Expired))
                .contains("has expired")
        );
        assert!(say(rustls::Error::InvalidCertificate(
            CertificateError::NotValidForName
        ))
        .contains("not issued for db.example.com"));
        assert!(say(rustls::Error::AlertReceived(
            AlertDescription::CertificateRequired
        ))
        .contains("asks for a client certificate"));
        let with_ca = Explain {
            ca_file: Some("corp-ca.pem".into()),
            cert_file: Some("me.pem".into()),
            ..why.clone()
        };
        assert!(with_ca
            .say(&rustls::Error::InvalidCertificate(
                CertificateError::UnknownIssuer
            ))
            .contains("not signed by corp-ca.pem"));
        assert!(with_ca
            .say(&rustls::Error::AlertReceived(AlertDescription::UnknownCA))
            .contains("did not accept the client certificate me.pem"));
        assert_eq!(bare_name("DnsName(\"localhost\")"), "localhost");
        assert_eq!(bare_name("IpAddress(10.0.0.5)"), "10.0.0.5");
        // Found through an io::Error, as tokio-rustls hands it back.
        let io = io::Error::new(
            io::ErrorKind::InvalidData,
            rustls::Error::InvalidCertificate(CertificateError::Expired),
        );
        assert!(why.reason(&io).unwrap().contains("expired"));
    }
}
