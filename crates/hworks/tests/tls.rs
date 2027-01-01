#![cfg(feature = "tls-aws-lc-rs")]
#![forbid(unsafe_code)]

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use hworks::http::Method;
use hworks::prelude::*;
use hworks::rustls::crypto::aws_lc_rs::cipher_suite::TLS13_AES_128_GCM_SHA256;
use hworks::rustls::crypto::aws_lc_rs::kx_group::{
    MLKEM1024, SECP384R1, SECP384R1MLKEM1024, X25519, X25519MLKEM768,
};
use hworks::rustls::crypto::{CryptoProvider, SupportedKxGroup, aws_lc_rs, ring};
use hworks::rustls::pki_types::pem::PemObject;
use hworks::rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use hworks::rustls::version::{TLS12, TLS13};
use hworks::rustls::{
    CipherSuite, ClientConfig, DEFAULT_VERSIONS, RootCertStore, ServerConfig, SignatureScheme,
    SupportedProtocolVersion,
};
use hworks::{Authenticator, RequestHead, SignInScheme, StartOptions, StartupError};
use rcgen::{
    BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair,
    KeyUsagePurpose, PKCS_ECDSA_P384_SHA384, PKCS_ML_DSA_87, SanType, SignatureAlgorithm,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;

#[path = "databases/logs.rs"]
mod logs;
use logs::Logs;

const BIG: usize = 8 << 20;

#[endpoint]
struct WhoAmI;

impl Endpoint for WhoAmI {
    type Request = ();
    type Response = String;

    fn configure(c: &mut Config<Self>) {
        c.get("/me").roles(["billing"]);
    }

    async fn handle(&self, _: ()) -> Result<String> {
        Ok("billing".to_owned())
    }
}

#[endpoint]
struct Slow;

impl Endpoint for Slow {
    type Request = ();
    type Response = String;

    fn configure(c: &mut Config<Self>) {
        c.get("/slow").allow_anonymous();
    }

    async fn handle(&self, _: ()) -> Result<String> {
        sleep(Duration::from_millis(700)).await;
        Ok("done".to_owned())
    }
}

#[endpoint]
struct Big;

impl Endpoint for Big {
    type Request = ();
    type Response = String;

    fn configure(c: &mut Config<Self>) {
        c.get("/big").allow_anonymous();
    }

    async fn handle(&self, _: ()) -> Result<String> {
        Ok("x".repeat(BIG))
    }
}

#[request]
struct LogoRequest {
    image: RawBody,
}

#[endpoint]
struct PutLogo;

impl Endpoint for PutLogo {
    type Request = LogoRequest;
    type Response = NoContent;

    fn configure(c: &mut Config<Self>) {
        c.put("/logo")
            .allow_anonymous()
            .accepts(["image/png"])
            .max_body(1024);
    }

    async fn handle(&self, r: LogoRequest) -> Result<NoContent> {
        r.image.bytes().await?;
        Ok(NoContent)
    }
}

struct Machines;

impl Authenticator for Machines {
    fn scheme(&self) -> SignInScheme {
        SignInScheme::ClientCertificate
    }

    fn applies(&self, head: &RequestHead) -> bool {
        ClientCertificate::of(head).is_some()
    }

    async fn authenticate(&self, head: &RequestHead) -> Result<Option<Principal>> {
        let Some(certificate) = ClientCertificate::of(head) else {
            return Ok(None);
        };
        let billing = certificate.dns_names().contains(&"billing.internal");
        Ok(billing.then(|| Principal::new("billing").role("billing")))
    }
}

struct Authority {
    algorithm: &'static SignatureAlgorithm,
    pem: String,
    issuer: Issuer<'static, KeyPair>,
}

struct Identity {
    pem: String,
    key: String,
}

impl Authority {
    fn new(name: &str) -> Self {
        Self::signing_with(name, &PKCS_ECDSA_P384_SHA384)
    }

    fn signing_with(name: &str, algorithm: &'static SignatureAlgorithm) -> Self {
        Self::signed_by(None, name, algorithm)
    }

    // One that this one vouches for.
    fn vouching_for(&self, name: &str, algorithm: &'static SignatureAlgorithm) -> Self {
        Self::signed_by(Some(self), name, algorithm)
    }

    fn signed_by(above: Option<&Self>, name: &str, algorithm: &'static SignatureAlgorithm) -> Self {
        let key = KeyPair::generate_for(algorithm).unwrap();
        let mut ca = CertificateParams::new(Vec::<String>::new()).unwrap();
        ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        ca.key_usages = vec![KeyUsagePurpose::KeyCertSign];
        ca.distinguished_name.push(DnType::CommonName, name);
        let certificate = match above {
            None => ca.self_signed(&key),
            Some(above) => ca.signed_by(&key, &above.issuer),
        };
        let pem = certificate.unwrap().pem();
        Self {
            algorithm,
            pem,
            issuer: Issuer::new(ca, key),
        }
    }

    fn issue(&self, name: &str, purpose: ExtendedKeyUsagePurpose) -> Identity {
        let key = KeyPair::generate_for(self.algorithm).unwrap();
        let mut leaf = CertificateParams::new(vec![name.to_owned()]).unwrap();
        let id = format!("spiffe://example.org/{name}");
        leaf.subject_alt_names
            .push(SanType::URI(id.try_into().unwrap()));
        leaf.extended_key_usages = vec![purpose];
        Identity {
            pem: leaf.signed_by(&key, &self.issuer).unwrap().pem(),
            key: key.serialize_pem(),
        }
    }

    fn server(&self) -> Identity {
        self.issue("localhost", ExtendedKeyUsagePurpose::ServerAuth)
    }

    fn client(&self, name: &str) -> Identity {
        self.issue(name, ExtendedKeyUsagePurpose::ClientAuth)
    }

    fn roots(&self) -> RootCertStore {
        let mut roots = RootCertStore::empty();
        let certificate = CertificateDer::from_pem_slice(self.pem.as_bytes()).unwrap();
        roots.add(certificate).unwrap();
        roots
    }

    // A client that trusts this authority, and shows `identity` if it is asked for one.
    fn connector(&self, identity: Option<&Identity>, protocols: &[&str]) -> TlsConnector {
        let config = ClientConfig::builder_with_provider(aws())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(self.roots());
        let mut config = match identity {
            None => config.with_no_client_auth(),
            Some(identity) => {
                let (chain, key) = identity.der();
                config.with_client_auth_cert(chain, key).unwrap()
            }
        };
        config.alpn_protocols = protocols.iter().map(|p| p.as_bytes().to_vec()).collect();
        TlsConnector::from(Arc::new(config))
    }

    fn connector_with(
        &self,
        provider: CryptoProvider,
        versions: &[&'static SupportedProtocolVersion],
    ) -> TlsConnector {
        let config = ClientConfig::builder_with_provider(Arc::new(provider))
            .with_protocol_versions(versions)
            .unwrap()
            .with_root_certificates(self.roots())
            .with_no_client_auth();
        TlsConnector::from(Arc::new(config))
    }
}

impl Identity {
    fn der(&self) -> (Vec<CertificateDer<'static>>, PrivateKeyDer<'static>) {
        let chain = CertificateDer::pem_slice_iter(self.pem.as_bytes());
        let key = PrivateKeyDer::from_pem_slice(self.key.as_bytes()).unwrap();
        (chain.map(Result::unwrap).collect(), key)
    }
}

fn aws() -> Arc<CryptoProvider> {
    Arc::new(aws_lc_rs::default_provider())
}

fn tls(identity: &Identity) -> Tls {
    Tls::new(&identity.pem, &identity.key)
}

fn app() -> App {
    App::new()
        .authenticator(Machines)
        .shutdown_grace(Duration::from_secs(5))
}

struct Server {
    address: SocketAddr,
    stop: Option<oneshot::Sender<()>>,
    serving: JoinHandle<Result<(), StartupError>>,
}

impl Server {
    async fn start(app: App) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (stop, stopped) = oneshot::channel::<()>();
        let serving = tokio::spawn(app.serve_listener(listener, async {
            let _ = stopped.await;
        }));
        Self {
            address,
            stop: Some(stop),
            serving,
        }
    }

    // Says to stop, and leaves the server at it.
    fn stop(&mut self) {
        let _ = self.stop.take().unwrap().send(());
    }

    async fn stopped(self) {
        within(self.serving).await.unwrap().unwrap();
    }

    async fn connect(&self, connector: &TlsConnector) -> std::io::Result<TlsStream<TcpStream>> {
        let tcp = TcpStream::connect(self.address).await?;
        let name = ServerName::try_from("localhost").unwrap();
        within(connector.connect(name, tcp)).await
    }

    // The status and body of the answer. An error is the server refusing the connection, which a
    // TLS 1.3 client hears of only once it reads.
    async fn get(&self, connector: &TlsConnector, path: &str) -> std::io::Result<(u16, String)> {
        let mut stream = self.connect(connector).await?;
        ask(&mut stream, path).await?;
        answer(&mut stream).await
    }
}

async fn within<T>(work: impl Future<Output = T>) -> T {
    timeout(Duration::from_secs(20), work)
        .await
        .expect("took too long")
}

async fn ask(stream: &mut TlsStream<TcpStream>, path: &str) -> std::io::Result<()> {
    let request = format!("GET {path} HTTP/1.1\r\nhost: localhost\r\nconnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).await?;
    stream.flush().await
}

// `read_to_string` fails if the server ends the connection without saying so in TLS.
async fn answer(stream: &mut TlsStream<TcpStream>) -> std::io::Result<(u16, String)> {
    let mut text = String::new();
    within(stream.read_to_string(&mut text)).await?;
    let (head, body) = text.split_once("\r\n\r\n").expect("no answer");
    let status = head.split(' ').nth(1).unwrap().parse().unwrap();
    Ok((status, body.to_owned()))
}

fn problems(error: &StartupError) -> String {
    error.problems().join("\n")
}

async fn refused(app: App) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let serving = app.serve_listener(listener, std::future::pending());
    problems(&within(serving).await.unwrap_err())
}

#[tokio::test]
async fn https_is_served_and_plain_http_is_not() {
    let authority = Authority::new("servers");
    let server = Server::start(app().tls(tls(&authority.server()))).await;
    let client = authority.connector(None, &[]);

    // The connection ends with a close_notify, so a client can tell a whole answer from one cut.
    let (status, body) = server.get(&client, "/big").await.unwrap();
    // And the quotes of a JSON string.
    assert_eq!((status, body.len()), (200, BIG + 2));

    let mut plain = TcpStream::connect(server.address).await.unwrap();
    plain
        .write_all(b"GET /big HTTP/1.1\r\nhost: localhost\r\n\r\n")
        .await
        .unwrap();
    let mut got = Vec::new();
    let _ = within(plain.read_to_end(&mut got)).await;
    assert!(!got.starts_with(b"HTTP"), "answered without TLS");
    assert_eq!(server.get(&client, "/slow").await.unwrap().0, 200);
}

// A client like the others, but with these ways to exchange keys.
fn exchanging(groups: &[&'static dyn SupportedKxGroup]) -> CryptoProvider {
    CryptoProvider {
        kx_groups: groups.to_vec(),
        ..aws_lc_rs::default_provider()
    }
}

#[tokio::test]
async fn the_key_exchange_is_post_quantum_and_of_cnsa_2_0_where_the_client_has_it() {
    let authority = Authority::new("servers");
    let server = Server::start(app().tls(tls(&authority.server()))).await;
    for (client, agreed) in [
        (aws_lc_rs::default_provider(), X25519MLKEM768),
        (
            exchanging(&[X25519, SECP384R1MLKEM1024]),
            SECP384R1MLKEM1024,
        ),
        (exchanging(&[MLKEM1024]), MLKEM1024),
        // Also when the client would sooner have the other.
        (exchanging(&[X25519MLKEM768, MLKEM1024]), MLKEM1024),
    ] {
        let client = authority.connector_with(client, DEFAULT_VERSIONS);
        let mut stream = server.connect(&client).await.unwrap();
        let connection = stream.get_ref().1;
        let group = connection.negotiated_key_exchange_group().unwrap();
        assert_eq!(group.name(), agreed.name());
        let cipher = connection.negotiated_cipher_suite().unwrap().suite();
        assert_eq!(cipher, CipherSuite::TLS13_AES_256_GCM_SHA384);
        ask(&mut stream, "/slow").await.unwrap();
        assert_eq!(answer(&mut stream).await.unwrap().0, 200);
    }
}

#[tokio::test]
async fn a_client_without_tls_1_3_or_a_post_quantum_key_exchange_is_refused() {
    let authority = Authority::new("servers");
    let small_cipher = CryptoProvider {
        cipher_suites: vec![TLS13_AES_128_GCM_SHA256],
        ..aws_lc_rs::default_provider()
    };
    for (client, versions) in [
        (exchanging(&[X25519]), DEFAULT_VERSIONS),
        (exchanging(&[SECP384R1]), DEFAULT_VERSIONS),
        (aws_lc_rs::default_provider(), &[&TLS12][..]),
        (small_cipher, DEFAULT_VERSIONS),
    ] {
        // One for each, as a server tells of a refusal once a minute.
        let (logs, _guard) = Logs::capture();
        let server = Server::start(app().tls(tls(&authority.server()))).await;
        let client = authority.connector_with(client, versions);
        let error = server.connect(&client).await.unwrap_err().to_string();
        assert!(error.contains("received fatal alert"), "{error}");
        let client = authority.connector(None, &[]);
        assert_eq!(server.get(&client, "/slow").await.unwrap().0, 200);
        let told = logs.lines_with("takes only TLS 1.3 with a post-quantum key exchange");
        assert_eq!(told.len(), 1, "{:?}", logs.lines_with(""));
    }
}

// A provider with nothing but the algorithms of CNSA 2.0.
fn of_cnsa() -> CryptoProvider {
    let mut provider = exchanging(&[MLKEM1024]);
    let all = provider.signature_verification_algorithms.mapping;
    let at = all
        .iter()
        .position(|(scheme, _)| *scheme == SignatureScheme::ML_DSA_87)
        .unwrap();
    provider.signature_verification_algorithms.mapping = &all[at..=at];
    provider
}

#[tokio::test]
async fn a_connection_can_follow_cnsa_2_0_throughout() {
    let servers = Authority::signing_with("servers", &PKCS_ML_DSA_87);
    let clients = Authority::signing_with("clients", &PKCS_ML_DSA_87);
    let tls = tls(&servers.server()).client_ca(&clients.pem);
    let server = Server::start(app().tls(tls)).await;

    let (chain, key) = clients.client("billing.internal").der();
    let config = ClientConfig::builder_with_provider(Arc::new(of_cnsa()))
        .with_protocol_versions(&[&TLS13])
        .unwrap()
        .with_root_certificates(servers.roots())
        .with_client_auth_cert(chain, key)
        .unwrap();
    let client = TlsConnector::from(Arc::new(config));
    let (status, body) = server.get(&client, "/me").await.unwrap();
    assert_eq!((status, body.as_str()), (200, "\"billing\""));
}

#[tokio::test]
async fn cnsa_only_refuses_a_client_that_has_less() {
    let authority = Authority::signing_with("servers", &PKCS_ML_DSA_87);
    let mut without_signatures = exchanging(&[MLKEM1024]);
    let signatures = &mut without_signatures.signature_verification_algorithms;
    signatures.mapping = &signatures.mapping[..1];
    assert_ne!(signatures.mapping[0].0, SignatureScheme::ML_DSA_87);
    let mut small_cipher = of_cnsa();
    small_cipher.cipher_suites = vec![TLS13_AES_128_GCM_SHA256];
    for client in [
        exchanging(&[SECP384R1MLKEM1024, X25519MLKEM768]),
        without_signatures,
        small_cipher,
    ] {
        // One for each, as a server tells of a refusal once a minute.
        let (logs, _guard) = Logs::capture();
        let server = Server::start(app().tls(tls(&authority.server()).cnsa_only())).await;
        let client = authority.connector_with(client, DEFAULT_VERSIONS);
        let error = server.connect(&client).await.unwrap_err().to_string();
        assert!(error.contains("received fatal alert"), "{error}");
        let told = logs.lines_with("Tls::cnsa_only takes only TLS 1.3 with ML-KEM-1024");
        assert_eq!(told.len(), 1, "{:?}", logs.lines_with(""));
        // Served all the same: one that has it all, and one that has older ones besides.
        for client in [of_cnsa(), exchanging(&[X25519MLKEM768, MLKEM1024, X25519])] {
            let client = authority.connector_with(client, DEFAULT_VERSIONS);
            let stream = server.connect(&client).await.unwrap();
            let used = stream.get_ref().1.negotiated_key_exchange_group().unwrap();
            assert_eq!(used.name(), MLKEM1024.name());
            assert_eq!(server.get(&client, "/slow").await.unwrap().0, 200);
        }
    }
}

#[tokio::test]
async fn cnsa_only_takes_client_certificates_of_ml_dsa_87_alone() {
    let servers = Authority::signing_with("servers", &PKCS_ML_DSA_87);
    let clients = Authority::signing_with("clients", &PKCS_ML_DSA_87);
    let tls = tls(&servers.server()).client_ca(&clients.pem).cnsa_only();
    let server = Server::start(app().tls(tls)).await;

    let client = exchanging(&[MLKEM1024]);
    let shows = |identity: Identity| {
        let (chain, key) = identity.der();
        let config = ClientConfig::builder_with_provider(Arc::new(client.clone()))
            .with_protocol_versions(&[&TLS13])
            .unwrap()
            .with_root_certificates(servers.roots())
            .with_client_auth_cert(chain, key)
            .unwrap();
        TlsConnector::from(Arc::new(config))
    };
    let of_cnsa = shows(clients.client("billing.internal"));
    assert_eq!(server.get(&of_cnsa, "/me").await.unwrap().0, 200);
    // From the same authority, by way of one with a key of P-384.
    let between = clients.vouching_for("between", &PKCS_ECDSA_P384_SHA384);
    let mut older = between.client("billing.internal");
    older.pem += &between.pem;
    assert!(server.get(&shows(older), "/me").await.is_err());
}

#[tokio::test]
async fn cnsa_only_says_at_the_start_which_certificate_is_not_of_ml_dsa_87() {
    let of_cnsa = Authority::signing_with("of CNSA 2.0", &PKCS_ML_DSA_87);
    let older = Authority::new("older");

    let between = of_cnsa.vouching_for("between", &PKCS_ML_DSA_87);
    let mut identity = between.server();
    identity.pem += &between.pem;
    let server = Server::start(app().tls(tls(&identity).cnsa_only())).await;
    let client = of_cnsa.connector_with(exchanging(&[MLKEM1024]), DEFAULT_VERSIONS);
    assert_eq!(server.get(&client, "/slow").await.unwrap().0, 200);

    // A newer key is of no use while an older one vouches for it.
    let vouched_for = older.vouching_for("between", &PKCS_ML_DSA_87);
    let mut by_way_of = vouched_for.server();
    by_way_of.pem += &vouched_for.pem;
    let another_key = Identity {
        pem: of_cnsa.server().pem,
        key: older.server().key,
    };
    let mixed = format!("{}{}", of_cnsa.pem, older.pem);
    let good = of_cnsa.server();
    for (tls, problem) in [
        (
            tls(&older.server()),
            "the certificate: number 1 in the PEM has a key that is not of ML-DSA-87",
        ),
        (
            tls(&by_way_of),
            "the certificate: number 2 in the PEM is not signed with ML-DSA-87",
        ),
        (
            tls(&another_key),
            "the certificate with its private key: keys may not be consistent",
        ),
        (
            tls(&good).client_ca(&mixed),
            "the authorities of client_ca: number 2 in the PEM has a key that is not of ML-DSA-87",
        ),
    ] {
        let said = refused(app().tls(tls.cnsa_only())).await;
        assert!(said.contains(problem), "{problem}: {said}");
        assert_eq!(said.lines().count(), 1, "{said}");
    }
}

#[tokio::test]
async fn a_certificate_and_its_key_are_read_from_files_too() {
    let authority = Authority::new("servers");
    let identity = authority.server();
    let folder = PathBuf::from(env!("CARGO_TARGET_TMPDIR"));
    let [certificate, key] = ["tls-test.crt", "tls-test.key"].map(|name| folder.join(name));
    std::fs::write(&certificate, &identity.pem).unwrap();
    std::fs::write(&key, &identity.key).unwrap();
    let path = |path: &PathBuf| path.to_str().unwrap().to_owned();
    let server = Server::start(app().tls(Tls::new(path(&certificate), path(&key)))).await;
    let answer = server.get(&authority.connector(None, &[]), "/slow").await;
    assert_eq!(answer.unwrap().0, 200);
}

#[tokio::test]
async fn a_client_certificate_is_required_and_reaches_sign_in() {
    let servers = Authority::new("servers");
    let clients = Authority::new("clients");
    let tls = tls(&servers.server()).client_ca(&clients.pem);
    let server = Server::start(app().tls(tls)).await;
    let as_client = async |identity: Option<Identity>, path: &str| {
        let connector = servers.connector(identity.as_ref(), &[]);
        server.get(&connector, path).await.map(|(status, _)| status)
    };

    let billing = || Some(clients.client("billing.internal"));
    assert_eq!(as_client(billing(), "/me").await.unwrap(), 200);
    // From the authority, but nobody the application knows.
    let other = || Some(clients.client("other.internal"));
    assert_eq!(as_client(other(), "/me").await.unwrap(), 401);

    // None of these gets as far as a request, not even to a public endpoint.
    let stranger = Authority::new("clients").client("billing.internal");
    let for_servers = clients.issue("billing.internal", ExtendedKeyUsagePurpose::ServerAuth);
    for identity in [None, Some(stranger), Some(for_servers)] {
        assert!(as_client(identity, "/slow").await.is_err());
    }
}

#[tokio::test]
async fn an_optional_client_certificate_is_still_checked() {
    let servers = Authority::new("servers");
    let clients = Authority::new("clients");
    let tls = tls(&servers.server())
        .client_ca(&clients.pem)
        .optional_client_certificate();
    let server = Server::start(app().tls(tls)).await;
    let nobody = servers.connector(None, &[]);
    assert_eq!(server.get(&nobody, "/slow").await.unwrap().0, 200);
    assert_eq!(server.get(&nobody, "/me").await.unwrap().0, 401);

    let billing = clients.client("billing.internal");
    let billing = servers.connector(Some(&billing), &[]);
    assert_eq!(server.get(&billing, "/me").await.unwrap().0, 200);

    let stranger = Authority::new("clients").client("billing.internal");
    let stranger = servers.connector(Some(&stranger), &[]);
    assert!(server.get(&stranger, "/slow").await.is_err());
}

#[tokio::test]
async fn a_client_that_does_not_shake_hands_is_let_go_and_holds_up_no_one() {
    let authority = Authority::new("servers");
    let app = app()
        .tls(tls(&authority.server()))
        .header_read_timeout(Duration::from_secs(1));
    let server = Server::start(app).await;

    let from = Instant::now();
    let mut silent = TcpStream::connect(server.address).await.unwrap();
    // The start of a TLS record that never comes to its end.
    let mut stalled = TcpStream::connect(server.address).await.unwrap();
    stalled.write_all(&[0x16, 0x03, 0x01, 0x02]).await.unwrap();

    let client = authority.connector(None, &[]);
    assert_eq!(server.get(&client, "/slow").await.unwrap().0, 200);
    assert!(from.elapsed() < Duration::from_secs(1), "held up");

    // One that is done with the handshake has no longer to ask for something.
    let mut quiet = server.connect(&client).await.unwrap();
    for client in [&mut silent, &mut stalled] {
        let ended = timeout(Duration::from_secs(10), client.read(&mut [0; 64])).await;
        assert!(matches!(ended.expect("left open"), Ok(0) | Err(_)));
    }
    let ended = timeout(Duration::from_secs(10), quiet.read(&mut [0; 64])).await;
    assert!(matches!(ended.expect("left open"), Ok(0) | Err(_)));
    assert!(from.elapsed() >= Duration::from_secs(1), "cut early");
}

#[tokio::test]
async fn connections_are_counted_before_they_shake_hands() {
    let authority = Authority::new("servers");
    let app = app()
        .tls(tls(&authority.server()))
        .max_connections_per_address(2);
    let server = Server::start(app).await;
    let _held = [
        TcpStream::connect(server.address).await.unwrap(),
        TcpStream::connect(server.address).await.unwrap(),
    ];
    let client = authority.connector(None, &[]);
    assert!(server.get(&client, "/slow").await.is_err());
}

// A client that sends all of its body before it reads takes a connection closed on it for a failure.
#[tokio::test]
async fn an_upload_that_is_refused_early_gets_its_answer() {
    let ca = Authority::new("servers");
    let server = Server::start(app().tls(tls(&ca.server()))).await;
    let connector = ca.connector(None, &[]);
    let body = vec![b'x'; BIG];
    for (content_type, status) in [("text/plain", 415), ("image/png", 413)] {
        let mut stream = server.connect(&connector).await.unwrap();
        let head = format!(
            "PUT /logo HTTP/1.1\r\nhost: localhost\r\ncontent-type: {content_type}\r\n\
             content-length: {BIG}\r\n\r\n"
        );
        stream.write_all(head.as_bytes()).await.unwrap();
        let sent = within(stream.write_all(&body)).await;
        sent.expect("cut while sending");
        assert_eq!(answer(&mut stream).await.unwrap().0, status);
    }
}

#[tokio::test]
async fn a_request_is_answered_through_a_shutdown_and_a_handshake_is_not_waited_for() {
    let authority = Authority::new("servers");
    let mut server = Server::start(app().tls(tls(&authority.server()))).await;
    let mut running = server
        .connect(&authority.connector(None, &[]))
        .await
        .unwrap();
    ask(&mut running, "/slow").await.unwrap();
    let _silent = TcpStream::connect(server.address).await.unwrap();
    sleep(Duration::from_millis(200)).await;

    let from = Instant::now();
    server.stop();
    let (status, body) = answer(&mut running).await.unwrap();
    assert_eq!((status, body.as_str()), (200, "\"done\""));
    server.stopped().await;
    assert!(from.elapsed() < Duration::from_secs(4), "waited for no one");
}

#[tokio::test]
async fn a_config_of_your_own_may_use_ring_and_offers_no_http2() {
    let authority = Authority::new("servers");
    let (chain, key) = authority.server().der();
    // Deprecated for its lack of post-quantum algorithms, and what some applications have.
    #[allow(deprecated)]
    let provider = ring::default_provider();
    let mut config = ServerConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(chain, key)
        .unwrap();
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    let server = Server::start(app().tls_config(config)).await;

    let client = authority.connector(None, &["h2", "http/1.1"]);
    let mut stream = server.connect(&client).await.unwrap();
    assert_eq!(stream.get_ref().1.alpn_protocol(), Some(&b"http/1.1"[..]));
    ask(&mut stream, "/slow").await.unwrap();
    assert_eq!(answer(&mut stream).await.unwrap().0, 200);
}

#[tokio::test]
async fn what_is_wrong_with_the_settings_is_said_at_once_and_without_showing_them() {
    let authority = Authority::new("servers");
    let identity = authority.server();
    let other = authority.server();
    let clients = Authority::new("clients");

    let told = refused(app().tls(Tls::new(Env("HWORKS_TLS_UNSET"), "s3cret").client_ca("nowhere")));
    let told = told.await;
    assert!(
        told.contains("App::tls: the certificate: the environment variable `HWORKS_TLS_UNSET`"),
        "{told}"
    );
    assert!(told.contains("App::tls: the private key: the value given is neither PEM nor"));
    assert!(told.contains("App::tls: the authorities of client_ca: the value given is neither"));
    assert!(
        !told.contains("s3cret") && !told.contains("nowhere"),
        "{told}"
    );

    // Each other's place.
    let told = refused(app().tls(Tls::new(&identity.key, &identity.pem))).await;
    assert!(
        told.contains("the certificate: the PEM holds none"),
        "{told}"
    );
    assert!(
        told.contains("the private key: the PEM holds none"),
        "{told}"
    );

    let told = refused(app().tls(Tls::new(&identity.pem, &other.key))).await;
    assert!(
        told.contains("the certificate with its private key"),
        "{told}"
    );

    let broken = "-----BEGIN CERTIFICATE-----\ns3cret!\n-----END CERTIFICATE-----";
    let told = refused(app().tls(Tls::new(broken, &identity.key))).await;
    assert!(
        told.contains("the certificate: this is not valid PEM"),
        "{told}"
    );
    assert!(!told.contains("s3cret"), "{told}");

    let optional = tls(&identity).optional_client_certificate();
    let told = refused(app().tls(optional.clone())).await;
    assert!(told.contains("no effect without client_ca(..)"), "{told}");
    let server = Server::start(app().tls(optional.client_ca(&clients.pem))).await;
    let client = authority.connector(None, &[]);
    assert_eq!(server.get(&client, "/slow").await.unwrap().0, 200);
}

#[tokio::test]
async fn the_routes_are_not_handed_to_a_server_that_would_leave_tls_out() {
    let with_tls = || app().tls(tls(&Authority::new("servers").server()));
    let error = with_tls().into_router().await.unwrap_err();
    assert!(problems(&error).contains("App::into_router"), "{error}");
    let started = with_tls().assemble().start(StartOptions::default()).await;
    let error = started.err().unwrap();
    assert!(problems(&error).contains("Assembled::start"), "{error}");
}

#[tokio::test]
async fn a_test_can_show_a_certificate_and_needs_none_of_the_settings() {
    let clients = Authority::new("clients");
    let tls = Tls::new(Env("HWORKS_TLS_UNSET"), Env("HWORKS_TLS_UNSET"));
    let app = TestApp::new(app().tls(tls)).await;
    assert_eq!(app.call::<WhoAmI>(()).await.status(), 401);

    let certificate = |name| ClientCertificate::from_pem(clients.client(name).pem).unwrap();
    let billing = app.client_certificate(certificate("billing.internal"));
    assert_eq!(billing.call::<WhoAmI>(()).await.status(), 200);
    let other = app.client_certificate(certificate("other.internal"));
    assert_eq!(other.call::<WhoAmI>(()).await.status(), 401);
    // A header of the client's cannot stand in for one.
    let forged = app.request(Method::GET, "/me").header("x-client-cert", "x");
    assert_eq!(forged.send().await.status(), 401);

    assert!(ClientCertificate::from_pem("no certificate").is_err());
}

#[test]
fn a_certificate_says_whose_it_is() {
    let clients = Authority::new("clients");
    let pem = clients.client("billing.internal").pem + &clients.pem;
    let certificate = ClientCertificate::from_pem(&pem).unwrap();
    assert_eq!(certificate.dns_names(), ["billing.internal"]);
    assert_eq!(
        certificate.uris(),
        ["spiffe://example.org/billing.internal"]
    );
    assert_eq!(certificate.chain().count(), 2);
    assert_eq!(certificate.chain().next(), Some(certificate.der()));
    let fingerprint = certificate.fingerprint();
    assert_eq!(fingerprint.len(), 64);
    assert_eq!(
        format!("{certificate:?}"),
        format!("ClientCertificate({fingerprint})")
    );
    let again = ClientCertificate::from_pem(&pem).unwrap();
    assert_eq!(again, certificate);
}

#[test]
fn the_api_document_names_the_scheme() {
    let assembled = app().openapi("Billing", "1").assemble();
    let document = assembled.model().openapi_document(None).unwrap();
    let schemes = &document["components"]["securitySchemes"];
    assert_eq!(schemes["clientCertificate"]["type"], "mutualTLS");
    let me = &document["paths"]["/me"]["get"]["security"];
    assert!(me[0].get("clientCertificate").is_some(), "{me}");
}
