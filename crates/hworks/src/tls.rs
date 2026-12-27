use std::fmt;
use std::io::ErrorKind;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use aws_lc_rs::digest;
use axum::http::Extensions;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::time::Instant;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::crypto::CryptoProvider;
use tokio_rustls::rustls::pki_types::pem::{Error as PemError, PemObject};
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio_rustls::rustls::server::WebPkiClientVerifier;
use tokio_rustls::rustls::{RootCertStore, ServerConfig};
use tokio_rustls::server::TlsStream;
use webpki::EndEntityCert;

use crate::auth::RequestHead;
use crate::errors::BoxError;
use crate::log;
use crate::setting::Setting;

const HTTP1: &[u8] = b"http/1.1";
const CLIENT_CA: &str = "the authorities of client_ca";

/// The certificate and key that `App::serve` answers HTTPS with.
///
/// Each setting is the path of a PEM file or the PEM itself. They are read once, when the
/// application starts, so a renewed certificate takes a restart.
#[derive(Clone, Debug)]
pub struct Tls {
    certificate: Setting,
    key: Setting,
    client_ca: Option<Setting>,
    client_optional: bool,
}

impl Tls {
    /// `certificate` is followed in the same PEM by the ones that lead from it to its authority.
    pub fn new(certificate: impl Into<Setting>, key: impl Into<Setting>) -> Self {
        Self {
            certificate: certificate.into(),
            key: key.into().secret(0),
            client_ca: None,
            client_optional: false,
        }
    }

    /// Every client has to show a certificate from one of the authorities in this PEM, or the
    /// connection is refused. `ClientCertificate::of` gives it to an `Authenticator`: one from the
    /// authority says nothing yet of what its holder may do.
    pub fn client_ca(mut self, authorities: impl Into<Setting>) -> Self {
        self.client_ca = Some(authorities.into());
        self
    }

    /// With `client_ca`, also serves a client that shows no certificate, for an application with
    /// other ways to sign in or with public endpoints. A certificate that is shown still has to
    /// be from one of the authorities.
    pub fn optional_client_certificate(mut self) -> Self {
        self.client_optional = true;
        self
    }

    // No problem shows a value, which may be the key put in the wrong place.
    fn config(&self) -> Result<ServerConfig, Vec<String>> {
        let mut problems = Vec::new();
        let mut wrong = |problem| problems.push(problem);
        let certificates = certificates(&self.certificate, "the certificate")
            .map_err(&mut wrong)
            .ok();
        let key = private_key(&self.key).map_err(&mut wrong).ok();
        let clients = self.client_ca.as_ref();
        let clients = clients.and_then(|authorities| roots(authorities).map_err(&mut wrong).ok());
        if self.client_optional && self.client_ca.is_none() {
            problems.push(
                "optional_client_certificate() has no effect without client_ca(..), which says \
                 whose certificates are taken"
                    .to_owned(),
            );
        }
        let provider = provider();
        if provider.is_none() {
            problems.push(
                "there is no cryptography to use: turn on the feature `tls-aws-lc-rs` or \
                 `tls-ring` of hworks, or call `CryptoProvider::install_default` first"
                    .to_owned(),
            );
        }
        match (certificates, key, provider) {
            (Some(certificates), Some(key), Some(provider)) if problems.is_empty() => self
                .build(certificates, key, clients, provider)
                .map_err(|problem| vec![problem]),
            _ => Err(problems),
        }
    }

    fn build(
        &self,
        certificates: Vec<CertificateDer<'static>>,
        key: PrivateKeyDer<'static>,
        clients: Option<RootCertStore>,
        provider: Arc<CryptoProvider>,
    ) -> Result<ServerConfig, String> {
        let config = ServerConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()
            .map_err(|error| error.to_string())?;
        let config = match clients {
            None => config.with_no_client_auth(),
            Some(roots) => {
                let mut clients =
                    WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider);
                if self.client_optional {
                    clients = clients.allow_unauthenticated();
                }
                let clients = clients
                    .build()
                    .map_err(|error| format!("{CLIENT_CA}: {error}"))?;
                config.with_client_cert_verifier(clients)
            }
        };
        config
            .with_single_cert(certificates, key)
            .map_err(|error| format!("the certificate with its private key: {error}"))
    }
}

fn provider() -> Option<Arc<CryptoProvider>> {
    if let Some(chosen) = CryptoProvider::get_default() {
        return Some(chosen.clone());
    }
    #[cfg(feature = "tls-aws-lc-rs")]
    let built_in = Some(tokio_rustls::rustls::crypto::aws_lc_rs::default_provider());
    // Deprecated for its lack of post-quantum algorithms, which whoever turns it on accepts.
    #[cfg(all(feature = "tls-ring", not(feature = "tls-aws-lc-rs")))]
    #[allow(deprecated)]
    let built_in = Some(tokio_rustls::rustls::crypto::ring::default_provider());
    #[cfg(not(any(feature = "tls-aws-lc-rs", feature = "tls-ring")))]
    let built_in: Option<CryptoProvider> = None;
    built_in.map(Arc::new)
}

fn read(setting: &Setting, what: &str) -> Result<Vec<u8>, String> {
    let value = setting.resolve().map_err(|why| format!("{what}: {why}"))?;
    if value.contains("-----BEGIN ") {
        return Ok(value.into_bytes());
    }
    std::fs::read(&value).map_err(|error| {
        let origin = setting.env_origin();
        let origin = origin.unwrap_or_else(|| "the value given".to_owned());
        format!("{what}: {origin} is neither PEM nor the path of a file that can be read: {error}")
    })
}

fn certificates(setting: &Setting, what: &str) -> Result<Vec<CertificateDer<'static>>, String> {
    let pem = read(setting, what)?;
    match parse(&pem) {
        Ok(found) if found.is_empty() => Err(format!("{what}: the PEM holds none")),
        Ok(found) => Ok(found),
        Err(_) => Err(format!("{what}: this is not valid PEM")),
    }
}

fn roots(setting: &Setting) -> Result<RootCertStore, String> {
    let mut roots = RootCertStore::empty();
    for authority in certificates(setting, CLIENT_CA)? {
        roots
            .add(authority)
            .map_err(|error| format!("{CLIENT_CA}: {error}"))?;
    }
    Ok(roots)
}

fn private_key(setting: &Setting) -> Result<PrivateKeyDer<'static>, String> {
    let pem = read(setting, "the private key")?;
    PrivateKeyDer::from_pem_slice(&pem).map_err(|error| {
        let why = match error {
            PemError::NoItemsFound => "the PEM holds none, or one that is encrypted",
            _ => "this is not valid PEM",
        };
        format!("the private key: {why}")
    })
}

fn parse(pem: &[u8]) -> Result<Vec<CertificateDer<'static>>, PemError> {
    CertificateDer::pem_slice_iter(pem).collect()
}

// What the application asked `serve` to speak TLS with.
#[derive(Clone)]
pub(crate) enum Wanted {
    Settings(Tls),
    Ready(Arc<ServerConfig>),
}

impl Wanted {
    pub(crate) fn acceptor(&self) -> Result<Acceptor, Vec<String>> {
        let mut config = match self {
            Self::Settings(tls) => tls.config()?,
            Self::Ready(config) => ServerConfig::clone(config),
        };
        // A client that offers both picks HTTP/2, which `serve` does not speak.
        config.alpn_protocols.retain(|protocol| protocol != b"h2");
        if !config.alpn_protocols.iter().any(|p| p == HTTP1) {
            config.alpn_protocols.push(HTTP1.to_vec());
        }
        // Whoever records early data can send it again, and nothing here would tell.
        config.max_early_data_size = 0;
        Ok(Acceptor {
            tls: TlsAcceptor::from(Arc::new(config)),
            told: Mutex::new(None),
        })
    }
}

pub(crate) struct Acceptor {
    tls: TlsAcceptor,
    told: Mutex<Option<Instant>>,
}

impl Acceptor {
    pub(crate) async fn accept<S>(&self, socket: S) -> Option<(TlsStream<S>, Shown)>
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        match self.tls.accept(socket).await {
            Ok(stream) => {
                let chain = stream.get_ref().1.peer_certificates();
                let chain = chain.filter(|chain| !chain.is_empty());
                let shown = chain.map(|chain| ClientCertificate(chain.into()));
                Some((stream, Shown(shown)))
            }
            Err(error) => {
                // The others are of clients that went away, as whatever scans a port does.
                if error.kind() == ErrorKind::InvalidData && self.may_tell() {
                    log::warn(&format!(
                        "refused a connection, as its TLS handshake failed: {error}"
                    ));
                }
                None
            }
        }
    }

    // Once a minute: a client can fail as often as it likes.
    fn may_tell(&self) -> bool {
        let mut told = self.told.lock().unwrap_or_else(PoisonError::into_inner);
        let due = told.is_none_or(|last| last.elapsed() >= Duration::from_secs(60));
        if due {
            *told = Some(Instant::now());
        }
        due
    }
}

// Goes with each request on a TLS connection. Only the server can put it there.
#[derive(Clone)]
pub(crate) struct Shown(Option<ClientCertificate>);

/// The certificate the client showed on its connection, which `serve` has checked to be from one
/// of the authorities of `Tls::client_ca`, in date and the client's own.
#[derive(Clone, PartialEq, Eq)]
pub struct ClientCertificate(Arc<[CertificateDer<'static>]>);

impl ClientCertificate {
    /// `None` when the client showed none, or the connection is not one `App::tls` made.
    pub fn of(head: &RequestHead) -> Option<&Self> {
        head.extensions.get::<Shown>()?.0.as_ref()
    }

    /// For `TestApp::client_certificate`. Nothing is checked: a request only has a certificate
    /// that `serve` or a test put there.
    pub fn from_pem(pem: impl AsRef<[u8]>) -> Result<Self, BoxError> {
        let chain = parse(pem.as_ref())?;
        let first = chain.first().ok_or("the PEM holds no certificate")?;
        EndEntityCert::try_from(first)?;
        Ok(Self(chain.into()))
    }

    pub(crate) fn show(&self, extensions: &mut Extensions) {
        extensions.insert(Shown(Some(self.clone())));
    }

    /// In DER, for a crate that reads the rest of what a certificate says.
    pub fn der(&self) -> &[u8] {
        &self.0[0]
    }

    /// The certificate and those the client sent along with it, each in DER.
    pub fn chain(&self) -> impl Iterator<Item = &[u8]> {
        self.0.iter().map(|certificate| &certificate[..])
    }

    /// The SHA-256 of the certificate, in lower-case hexadecimal. A renewed certificate has
    /// another.
    pub fn fingerprint(&self) -> String {
        let hash = digest::digest(&digest::SHA256, self.der());
        hash.as_ref()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    /// The DNS names it is for. The common name of its subject is not one of them.
    pub fn dns_names(&self) -> Vec<&str> {
        let parsed = EndEntityCert::try_from(&self.0[0]);
        parsed.map_or_else(|_| Vec::new(), |parsed| parsed.valid_dns_names().collect())
    }

    /// The URIs it is for, such as a SPIFFE ID.
    pub fn uris(&self) -> Vec<&str> {
        let parsed = EndEntityCert::try_from(&self.0[0]);
        parsed.map_or_else(|_| Vec::new(), |parsed| parsed.valid_uri_names().collect())
    }
}

impl fmt::Debug for ClientCertificate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ClientCertificate({})", self.fingerprint())
    }
}
