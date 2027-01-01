use std::fmt;
use std::io::ErrorKind;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use aws_lc_rs::digest;
use axum::http::Extensions;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::time::Instant;
use tokio_rustls::LazyConfigAcceptor;
use tokio_rustls::rustls::crypto::CryptoProvider;
use tokio_rustls::rustls::pki_types::pem::{Error as PemError, PemObject};
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer, alg_id};
use tokio_rustls::rustls::server::{Acceptor as Greeter, ClientHello, WebPkiClientVerifier};
use tokio_rustls::rustls::{Error as TlsError, PeerIncompatible, RootCertStore, ServerConfig};
use tokio_rustls::server::TlsStream;
use webpki::EndEntityCert;

use crate::auth::RequestHead;
use crate::errors::BoxError;
use crate::log;
use crate::post_quantum::{self, CNSA, KEY_EXCHANGES, VERSIONS};
use crate::setting::Setting;

const HTTP1: &[u8] = b"http/1.1";
const CERTIFICATE: &str = "the certificate";
const CLIENT_CA: &str = "the authorities of client_ca";

/// The certificate and key that `App::serve` answers HTTPS with.
///
/// Each setting is the path of a PEM file or the PEM itself. They are read once, when the
/// application starts, so a renewed certificate takes a restart.
///
/// Only TLS 1.3 is spoken, and only with a post-quantum key exchange: ML-KEM-1024, as CNSA 2.0 asks,
/// with every client that has it, and a hybrid of ML-KEM with the others. A client that has none is
/// refused. A certificate with a key of ML-DSA-87 makes the rest of the connection follow CNSA 2.0
/// too, for clients that take one, and `cnsa_only` refuses the others. `App::tls_config` is for
/// anything else.
#[derive(Clone, Debug)]
pub struct Tls {
    certificate: Setting,
    key: Setting,
    client_ca: Option<Setting>,
    client_optional: bool,
    cnsa_only: bool,
}

impl Tls {
    /// `certificate` is followed in the same PEM by the ones that lead from it to its authority.
    pub fn new(certificate: impl Into<Setting>, key: impl Into<Setting>) -> Self {
        Self {
            certificate: certificate.into(),
            key: key.into().secret(0),
            client_ca: None,
            client_optional: false,
            cnsa_only: false,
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

    /// Takes nothing but the algorithms of CNSA 2.0: a key exchange of ML-KEM-1024, and ML-DSA-87
    /// for the certificate, for those that lead to its authority and for the ones of `client_ca`.
    /// The application does not start with other certificates.
    ///
    /// Browsers and most other clients do not offer ML-KEM-1024 yet, and are refused. So this is
    /// for callers of your own, such as a `Remote`. It is about algorithms only: whether a
    /// certificate was revoked is not checked, which the CNSA 2.0 profile for TLS asks for too.
    pub fn cnsa_only(mut self) -> Self {
        self.cnsa_only = true;
        self
    }

    // No problem shows a value, which may be the key put in the wrong place.
    fn configs(&self) -> Result<Configs, Vec<String>> {
        let mut problems = Vec::new();
        let mut wrong = |problem| problems.push(problem);
        let certificates = certificates(&self.certificate, CERTIFICATE)
            .and_then(|chain| match self.cnsa_only {
                true => of_cnsa(&chain, CERTIFICATE, true).map(|()| chain),
                false => Ok(chain),
            })
            .map_err(&mut wrong)
            .ok();
        let key = private_key(&self.key).map_err(&mut wrong).ok();
        let clients = self.client_ca.as_ref();
        let clients = clients
            .and_then(|authorities| roots(authorities, self.cnsa_only).map_err(&mut wrong).ok());
        if self.client_optional && self.client_ca.is_none() {
            problems.push(
                "optional_client_certificate() has no effect without client_ca(..), which says \
                 whose certificates are taken"
                    .to_owned(),
            );
        }
        let all = provider();
        let all = all.as_ref();
        let (cnsa, any) = match self.cnsa_only {
            true => (None, all.and_then(post_quantum::cnsa_only)),
            false => (
                all.and_then(|all| post_quantum::only(all, &[CNSA])),
                all.and_then(|all| post_quantum::only(all, &KEY_EXCHANGES)),
            ),
        };
        if any.is_none() {
            let problem = match self.cnsa_only {
                true => {
                    "there is no cryptography with all that cnsa_only() needs, which is \
                     ML-KEM-1024, AES-256 and ML-DSA-87: turn on the feature `tls-aws-lc-rs` of \
                     hworks, and install no `CryptoProvider` that has less"
                }
                false => {
                    "there is no cryptography with a post-quantum key exchange: turn on the \
                     feature `tls-aws-lc-rs` of hworks, or give App::tls_config a `ServerConfig` \
                     of your own"
                }
            };
            problems.push(problem.to_owned());
        }
        let (Some(certificates), Some(key), Some(any), true) =
            (certificates, key, any, problems.is_empty())
        else {
            return Err(problems);
        };
        let build = |provider| {
            self.build(
                certificates.clone(),
                key.clone_key(),
                clients.clone(),
                provider,
            )
            .map_err(|problem| vec![problem])
        };
        Ok(Configs {
            cnsa: cnsa.map(build).transpose()?,
            any: build(any)?,
            takes: match self.cnsa_only {
                true => Takes::CnsaOnly,
                false => Takes::PostQuantum,
            },
        })
    }

    fn build(
        &self,
        certificates: Vec<CertificateDer<'static>>,
        key: PrivateKeyDer<'static>,
        clients: Option<RootCertStore>,
        provider: CryptoProvider,
    ) -> Result<ServerConfig, String> {
        let provider = Arc::new(provider);
        let config = ServerConfig::builder_with_provider(provider.clone())
            .with_protocol_versions(VERSIONS)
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

// Ring is never one of them, as it has no post-quantum key exchange.
#[cfg(feature = "tls-aws-lc-rs")]
fn provider() -> Option<CryptoProvider> {
    Some(post_quantum::aws_lc_rs())
}

#[cfg(not(feature = "tls-aws-lc-rs"))]
fn provider() -> Option<CryptoProvider> {
    CryptoProvider::get_default().map(|installed| (**installed).clone())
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

fn roots(setting: &Setting, cnsa_only: bool) -> Result<RootCertStore, String> {
    let authorities = certificates(setting, CLIENT_CA)?;
    if cnsa_only {
        // What an authority itself is signed with proves nothing, as it is trusted without.
        of_cnsa(&authorities, CLIENT_CA, false)?;
    }
    let mut roots = RootCertStore::empty();
    for authority in authorities {
        roots
            .add(authority)
            .map_err(|error| format!("{CLIENT_CA}: {error}"))?;
    }
    Ok(roots)
}

// Whether each certificate has a key of ML-DSA-87, and with `signed` a signature of it too. The
// other side would only find out when it connects.
fn of_cnsa(found: &[CertificateDer<'_>], what: &str, signed: bool) -> Result<(), String> {
    for (number, certificate) in (1..).zip(found) {
        let parsed = EndEntityCert::try_from(certificate);
        let parsed = parsed.map_err(|error| format!("{what}: number {number}: {error}"))?;
        let key = parsed.subject_public_key_info();
        let lacks = if algorithm(&key, 0) != Some(&alg_id::ML_DSA_87) {
            "has a key that is not of ML-DSA-87"
        } else if signed && algorithm(certificate, 1) != Some(&alg_id::ML_DSA_87) {
            "is not signed with ML-DSA-87"
        } else {
            continue;
        };
        return Err(format!(
            "{what}: number {number} in the PEM {lacks}, which cnsa_only() asks for"
        ));
    }
    Ok(())
}

// The algorithm in a key or certificate of DER, where it comes after `before` other values.
fn algorithm(der: &[u8], before: usize) -> Option<&[u8]> {
    let (mut values, _) = first_value(der)?;
    for _ in 0..before {
        (_, values) = first_value(values)?;
    }
    first_value(values).map(|(algorithm, _)| algorithm)
}

// The contents of the value that `der` starts with, and what follows it.
fn first_value(der: &[u8]) -> Option<(&[u8], &[u8])> {
    let (&[_, length], rest) = der.split_first_chunk()?;
    let (length, rest) = match length {
        0..0x80 => (usize::from(length), rest),
        _ => {
            let (length, rest) = rest.split_at_checked(usize::from(length & 0x7f))?;
            let length = length
                .iter()
                .fold(0, |length, byte| length << 8 | usize::from(*byte));
            (length, rest)
        }
    };
    rest.split_at_checked(length)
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

// Between key exchanges that are all post-quantum, rustls takes the one the client lists first,
// which is hardly ever the one of CNSA 2.0. So a client that has it is given no other.
struct Configs {
    cnsa: Option<ServerConfig>,
    any: ServerConfig,
    takes: Takes,
}

// Which clients `serve` was asked to take.
#[derive(Clone, Copy)]
enum Takes {
    PostQuantum,
    CnsaOnly,
    // What the application's own `ServerConfig` says.
    Configured,
}

impl Takes {
    // For the log, what a client was refused for the lack of: its version, key exchange, cipher or
    // signatures. Empty if it was something else.
    fn needs(self, error: &std::io::Error) -> &'static str {
        let cause = error.get_ref().and_then(|cause| cause.downcast_ref());
        let Some(TlsError::PeerIncompatible(lack)) = cause else {
            return "";
        };
        let too_old = matches!(
            lack,
            PeerIncompatible::NoKxGroupsInCommon
                | PeerIncompatible::NoCipherSuitesInCommon
                | PeerIncompatible::SupportedVersionsExtensionRequired
                | PeerIncompatible::Tls12NotOfferedOrEnabled
        );
        let unsigned = matches!(lack, PeerIncompatible::NoSignatureSchemesInCommon);
        match self {
            Self::PostQuantum if too_old => {
                " (App::tls takes only TLS 1.3 with a post-quantum key exchange and AES-256)"
            }
            Self::CnsaOnly if too_old || unsigned => {
                " (Tls::cnsa_only takes only TLS 1.3 with ML-KEM-1024, AES-256 and ML-DSA-87)"
            }
            _ => "",
        }
    }
}

impl Wanted {
    pub(crate) fn acceptor(&self) -> Result<Acceptor, Vec<String>> {
        let configs = match self {
            Self::Settings(tls) => tls.configs()?,
            Self::Ready(config) => Configs {
                cnsa: None,
                any: ServerConfig::clone(config),
                takes: Takes::Configured,
            },
        };
        Ok(Acceptor {
            cnsa: configs.cnsa.map(served),
            any: served(configs.any),
            takes: configs.takes,
            told: Mutex::new(None),
        })
    }
}

// `config`, as far as `serve` goes along with it.
fn served(mut config: ServerConfig) -> Arc<ServerConfig> {
    // A client that offers both picks HTTP/2, which `serve` does not speak.
    config.alpn_protocols.retain(|protocol| protocol != b"h2");
    if !config.alpn_protocols.iter().any(|p| p == HTTP1) {
        config.alpn_protocols.push(HTTP1.to_vec());
    }
    // Whoever records early data can send it again, and nothing here would tell.
    config.max_early_data_size = 0;
    Arc::new(config)
}

pub(crate) struct Acceptor {
    cnsa: Option<Arc<ServerConfig>>,
    any: Arc<ServerConfig>,
    takes: Takes,
    told: Mutex<Option<Instant>>,
}

impl Acceptor {
    pub(crate) async fn accept<S>(&self, socket: S) -> Option<(TlsStream<S>, Shown)>
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        match self.shake_hands(socket).await {
            Ok(stream) => {
                let chain = stream.get_ref().1.peer_certificates();
                let chain = chain.filter(|chain| !chain.is_empty());
                let shown = chain.map(|chain| ClientCertificate(chain.into()));
                Some((stream, Shown(shown)))
            }
            Err(error) => {
                // The others are of clients that went away, as whatever scans a port does.
                if error.kind() == ErrorKind::InvalidData && self.may_tell() {
                    let needs = self.takes.needs(&error);
                    log::warn(&format!(
                        "refused a connection, as its TLS handshake failed: {error}{needs}"
                    ));
                }
                None
            }
        }
    }

    async fn shake_hands<S>(&self, socket: S) -> std::io::Result<TlsStream<S>>
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        let begun = LazyConfigAcceptor::new(Greeter::default(), socket).await?;
        let cnsa = self.cnsa.as_ref();
        let config = cnsa.filter(|_| has_cnsa(&begun.client_hello()));
        let config = config.unwrap_or(&self.any).clone();
        begun.into_stream(config).await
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

fn has_cnsa(hello: &ClientHello<'_>) -> bool {
    let offered = hello.named_groups();
    offered.is_some_and(|offered| offered.contains(&CNSA))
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
