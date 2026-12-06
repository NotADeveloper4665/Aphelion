//! Public GameStream HTTP bootstrap. The PIN proof runs here for stock client
//! compatibility; the final certificate confirmation and app list stay on paired TLS.
use std::{
    collections::HashMap,
    io::{self, Read, Write},
    net::{IpAddr, SocketAddr, TcpListener, ToSocketAddrs},
    num::NonZeroU16,
    sync::{Condvar, Mutex},
    time::{Duration, Instant},
};

use crate::{
    http::{HttpRequest, HttpRequestDecoder},
    moonlight_discovery::MoonlightDiscovery,
    moonlight_pairing_store::MoonlightPairingStore,
    moonlight_phrase_pairing::PhrasePairing,
    moonlight_pairing_coordinator::{
        MoonlightPairingCoordinator, PairingAction, PairingCoordinatorError, PendingPairingSummary,
    },
    tls_http::{HttpResponse, HttpStatus, PairedTlsHttpListener},
};

const APPROVAL_WAIT: Duration = Duration::from_secs(120);
const REQUEST_DEADLINE: Duration = Duration::from_secs(5);

struct SharedState {
    pairing: MoonlightPairingCoordinator,
    phrase_pairing: Option<PhrasePairing>,
    approvals: HashMap<String, ApprovalWaiters>,
    stopping: bool,
}
struct ApprovalWaiters {
    count: usize,
    response: Option<HttpResponse>,
}
struct Shared {
    state: Mutex<SharedState>,
    changed: Condvar,
}

/// One-request HTTP transport for initial discovery and the PIN exchange.
/// Run on a dedicated control thread, with local approval on another thread.
pub struct MoonlightBootstrapService {
    listener: TcpListener,
    shared: Shared,
    https_port: NonZeroU16,
}
impl MoonlightBootstrapService {
    pub fn bind(
        address: impl ToSocketAddrs,
        paired: &PairedTlsHttpListener,
        pairing: MoonlightPairingCoordinator,
    ) -> io::Result<Self> {
        let https_port = NonZeroU16::new(paired.local_addr()?.port())
            .ok_or_else(|| io::Error::other("paired HTTPS listener has no bound port"))?;
        let listener = TcpListener::bind(address)?;
        Ok(Self {
            listener,
            https_port,
            shared: Shared {
                state: Mutex::new(SharedState { pairing, phrase_pairing: None, approvals: HashMap::new(), stopping: false }),
                changed: Condvar::new(),
            },
        })
    }

    pub fn with_phrase_pairing(mut self, store: MoonlightPairingStore, server_der: &[u8]) -> io::Result<Self> {
        self.shared.state.get_mut().map_err(|_| io::Error::other("pairing state unavailable"))?
            .phrase_pairing = Some(PhrasePairing::new(store, server_der)?);
        Ok(self)
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> { self.listener.local_addr() }

    pub fn set_nonblocking_accept(&self, enabled: bool) -> io::Result<()> {
        self.listener.set_nonblocking(enabled)
    }

    /// Stop issuing approvals and wake held PIN requests during host shutdown.
    pub fn shutdown(&self) {
        if let Ok(mut state) = self.shared.state.lock() {
            state.stopping = true;
            self.shared.changed.notify_all();
        }
    }

    pub fn serve_once(&self, discovery: &MoonlightDiscovery) -> io::Result<SocketAddr> {
        let (mut socket, peer) = self.listener.accept()?;
        socket.set_nonblocking(false)?;
        socket.set_write_timeout(Some(REQUEST_DEADLINE))?;
        let deadline = Instant::now() + REQUEST_DEADLINE;
        let mut decoder = HttpRequestDecoder::new();
        let mut input = [0_u8; 4096];
        let response = loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "GameStream HTTP request deadline exceeded"));
            }
            socket.set_read_timeout(Some(remaining))?;
            let count = socket.read(&mut input)?;
            if count == 0 {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "incomplete GameStream HTTP request"));
            }
            match decoder.push(&input[..count]) {
                Ok(Some(request)) if request.path == "/serverinfo" => {
                    break discovery.public_server_info(request, self.https_port);
                }
                Ok(Some(request)) => break self.route(request, peer.ip()),
                Ok(None) => {}
                Err(_) => break xml_response(HttpStatus::BadRequest, 400, "invalid GameStream HTTP request"),
            }
        };
        let encoded = response.encode().map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        socket.write_all(&encoded)?;
        Ok(peer)
    }

    pub fn pending_requests(&self) -> Result<Vec<PendingPairingSummary>, PairingCoordinatorError> {
        let mut state = self.shared.state.lock().map_err(|_| PairingCoordinatorError::TooManyRequests)?;
        Ok(state.pairing.pending_requests())
    }

    /// Approve a queued request. An invalid PIN leaves the request pending so the local
    /// operator UI can correct it without forcing the Moonlight client to start over.
    pub fn approve(&self, approval_id: &str, pin: &str) -> Result<(), PairingCoordinatorError> {
        let mut state = self.shared.state.lock().map_err(|_| PairingCoordinatorError::TooManyRequests)?;
        if state.stopping || !state.approvals.get(approval_id).is_some_and(|waiters| waiters.response.is_none()) {
            return Err(PairingCoordinatorError::UnknownApproval);
        }
        let response = state.pairing.approve(approval_id, pin)?;
        let http = HttpResponse::xml(http_status(response.status_code), response.xml);
        if let Some(waiters) = state.approvals.get_mut(approval_id) {
            waiters.response = Some(http);
        }
        self.shared.changed.notify_all();
        Ok(())
    }

    fn route(&self, request: HttpRequest, peer: IpAddr) -> HttpResponse {
        if request.path != "/pair" {
            return xml_response(HttpStatus::NotFound, 404, "unknown endpoint");
        }
        let Some(query) = request.query.as_deref() else {
            return xml_response(HttpStatus::BadRequest, 400, "missing pairing query");
        };
        let Ok(fields) = request.query_parameters() else {
            return xml_response(HttpStatus::BadRequest, 400, "invalid pairing query");
        };
        let action = {
            let Ok(mut state) = self.shared.state.lock() else {
                return xml_response(HttpStatus::InternalServerError, 500, "pairing state unavailable");
            };
            if state.stopping { return xml_response(HttpStatus::ServiceUnavailable, 503, "host stopping"); }
            if fields.iter().any(|(key, _)| key == "syzygyphase") {
                return state.phrase_pairing.as_mut().map_or_else(
                    || xml_response(HttpStatus::Forbidden, 403, "phrase pairing disabled"),
                    |pairing| pairing.request(&fields, peer, Instant::now()),
                );
            }
            match state.pairing.handle_pair_query(query) {
                Ok(PairingAction::Response(response)) => {
                    return HttpResponse::xml(http_status(response.status_code), response.xml);
                }
                Ok(PairingAction::ApprovalRequired(pending)) => {
                    let action = pending.approval_id;
                    state.approvals.entry(action.clone())
                        .or_insert(ApprovalWaiters { count: 0, response: None }).count += 1;
                    action
                },
                Err(error) => {
                    let (status, code) = match error {
                        PairingCoordinatorError::Store(_) => (HttpStatus::InternalServerError, 500),
                        PairingCoordinatorError::TooManyRequests => (HttpStatus::TooManyRequests, 429),
                        _ => (HttpStatus::BadRequest, 400),
                    };
                    return xml_response(status, code, "pairing request rejected");
                }
            }
        };

        let deadline = Instant::now() + APPROVAL_WAIT;
        let Ok(mut state) = self.shared.state.lock() else {
            return xml_response(HttpStatus::InternalServerError, 500, "pairing state unavailable");
        };
        let response = loop {
            if state.stopping { break xml_response(HttpStatus::ServiceUnavailable, 503, "host stopping"); }
            if let Some(response) = state.approvals.get(&action).and_then(|waiters| waiters.response.clone()) {
                break response;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break xml_response(HttpStatus::ServiceUnavailable, 503, "pairing approval expired");
            }
            let Ok((next, _)) = self.shared.changed.wait_timeout(state, remaining) else {
                return xml_response(HttpStatus::InternalServerError, 500, "pairing approval wait failed");
            };
            state = next;
        };
        if let Some(waiters) = state.approvals.get_mut(&action) {
            waiters.count -= 1;
            if waiters.count == 0 {
                state.approvals.remove(&action);
            }
        }
        response
    }
}
fn http_status(status: u16) -> HttpStatus {
    match status {
        200 => HttpStatus::Ok,
        403 => HttpStatus::Forbidden,
        429 => HttpStatus::TooManyRequests,
        503 => HttpStatus::ServiceUnavailable,
        500 => HttpStatus::InternalServerError,
        _ => HttpStatus::BadRequest,
    }
}
fn xml_response(status: HttpStatus, code: u16, message: &str) -> HttpResponse {
    let escaped = message.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
        .replace('"', "&quot;").replace('\'', "&apos;");
    let xml = format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?><root status_code=\"{code}\" status_message=\"{escaped}\"><paired>0</paired></root>"
    );
    HttpResponse::xml(status, xml)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsa::{pkcs1v15::{Signature, SigningKey, VerifyingKey}, pkcs8::{DecodePrivateKey, DecodePublicKey},
              signature::{SignatureEncoding, Signer, Verifier}, RsaPrivateKey, RsaPublicKey};
    use sha2::{Digest, Sha256};
    use crate::{
        moonlight_pairing_cipher::{decrypt_pairing_blocks, encrypt_pairing_blocks},
        moonlight_pairing_key::MoonlightPairingKey,
        moonlight_pairing_store::MoonlightPairingStore,
        tls_http::tests::TestServerCertVerifier,
    };
    use std::{fs, path::PathBuf, sync::Arc, thread, time::{Duration, SystemTime, UNIX_EPOCH}};

    const SERVER_CERT: &[u8] = include_bytes!("../tests/fixtures/server-cert.der");
    const SERVER_KEY: &[u8] = include_bytes!("../tests/fixtures/server-key.der");
    const CLIENT_CERT: &[u8] = include_bytes!("../tests/fixtures/client-cert.der");
    const CLIENT_KEY: &[u8] = include_bytes!("../tests/fixtures/client-key.der");

    struct TestDir(PathBuf);
    impl TestDir {
        fn new() -> Self {
            let suffix = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
            Self(std::env::temp_dir().join(format!("aphelion-pair-http-{}-{suffix}", std::process::id())))
        }
    }
    impl Drop for TestDir { fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); } }

    #[test]
    fn stock_wire_pairing_completes_over_http_then_confirms_with_paired_tls() {
        let dir = TestDir::new();
        let store = crate::moonlight_pairing_store::MoonlightPairingStore::open(&dir.0).unwrap();
        store.save_server_identity(SERVER_CERT, SERVER_KEY).unwrap();
        let paired = PairedTlsHttpListener::bind(
            "127.0.0.1:0", SERVER_CERT, SERVER_KEY,
            crate::moonlight_pairing_store::MoonlightPairingStore::open(&dir.0).unwrap(),
        ).unwrap();
        let coordinator = MoonlightPairingCoordinator::open(store).unwrap();
        let service = Arc::new(MoonlightBootstrapService::bind("127.0.0.1:0", &paired, coordinator).unwrap());
        let discovery = Arc::new(MoonlightDiscovery::new(1, "Aphelion".into(), vec![]).unwrap());
        for (target, status, required) in [
            ("/serverinfo", "200", format!("<HttpsPort>{}</HttpsPort>", paired.local_addr().unwrap().port())),
            ("/serverinfo?uniqueid=phone", "200", "<PairStatus>0</PairStatus>".into()),
            ("/pair?phrase=pairchallenge", "403", "<paired>0</paired>".into()),
            ("/applist", "404", "<paired>0</paired>".into()),
        ] {
            let serving = service.clone();
            let metadata = discovery.clone();
            let task = thread::spawn(move || serving.serve_once(&metadata).unwrap());
            let mut socket = connect(&service);
            write!(socket, "GET {target} HTTP/1.1\r\nHost: localhost\r\n\r\n").unwrap();
            let mut response = String::new();
            socket.read_to_string(&mut response).unwrap();
            assert!(response.starts_with(&format!("HTTP/1.1 {status} ")));
            assert!(response.contains(&required));
            task.join().unwrap();
        }

        fn hex(bytes: &[u8]) -> String { bytes.iter().map(|byte| format!("{byte:02X}")).collect() }
        let salt = [0x44; 16];
        let client_pem = pem_rfc7468::encode_string("CERTIFICATE", pem_rfc7468::LineEnding::LF, CLIENT_CERT).unwrap();
        let query = format!("GET /pair?phrase=getservercert&uniqueid=phone&devicename=Pixel+9a&salt={}&clientcert={} HTTP/1.1\r\nHost: localhost\r\n\r\n",
            hex(&salt), hex(client_pem.as_bytes()));
        let serving = service.clone();
        let metadata = discovery.clone();
        let request_task = thread::spawn(move || serving.serve_once(&metadata).unwrap());
        let mut socket = connect(&service);
        socket.write_all(query.as_bytes()).unwrap();

        let pending = (0..100).find_map(|_| {
            let requests = service.pending_requests().unwrap();
            if requests.is_empty() { thread::sleep(Duration::from_millis(5)); None } else { requests.into_iter().next() }
        }).expect("local UI should observe the pending client");
        assert_eq!(pending.client_id, "phone");
        assert_eq!(pending.client_name, "Pixel 9a");
        service.approve(&pending.approval_id, "0427").unwrap();
        let mut xml = String::new();
        socket.read_to_string(&mut xml).unwrap();
        assert!(xml.starts_with("HTTP/1.1 200 OK"));
        request_task.join().unwrap();
        let wire_certificate = xml_bytes(&xml, "plaincert");
        let (label, pin) = pem_rfc7468::decode_vec(&wire_certificate).unwrap();
        assert_eq!(label, "CERTIFICATE");
        assert_eq!(pin, SERVER_CERT);
        assert!(service.pending_requests().unwrap().is_empty());
        let verifier = MoonlightPairingStore::open(&dir.0).unwrap();
        assert!(verifier.load_clients().unwrap().is_empty());

        let key = MoonlightPairingKey::from_pin(&salt, "0427").unwrap();
        let challenge = [0x2a; 16];
        let encrypted = encrypt_pairing_blocks(key.expose_for_crypto(), &challenge).unwrap();
        let response = exchange(&service, &discovery, "clientchallenge", &hex(&encrypted));
        let response_bytes = decrypt_pairing_blocks(key.expose_for_crypto(), &xml_bytes(&response, "challengeresponse")).unwrap();
        assert_eq!(response_bytes.len(), 48);
        let (server_hash, server_challenge) = response_bytes.split_at(32);

        let (_, client_cert) = x509_parser::parse_x509_certificate(CLIENT_CERT).unwrap();
        let client_secret = [0xc3; 16];
        let mut hash = Sha256::new();
        hash.update(server_challenge);
        hash.update(client_cert.signature_value.data.as_ref());
        hash.update(client_secret);
        let encrypted = encrypt_pairing_blocks(key.expose_for_crypto(), &hash.finalize()).unwrap();
        let response = exchange(&service, &discovery, "serverchallengeresp", &hex(&encrypted));
        let server_proof = xml_bytes(&response, "pairingsecret");
        let (server_secret, signature) = server_proof.split_at(16);
        let (_, server_cert) = x509_parser::parse_x509_certificate(&pin).unwrap();
        let server_key = RsaPublicKey::from_public_key_der(server_cert.public_key().raw).unwrap();
        VerifyingKey::<Sha256>::new(server_key)
            .verify(server_secret, &Signature::try_from(signature).unwrap()).unwrap();
        let mut hash = Sha256::new();
        hash.update(challenge);
        hash.update(server_cert.signature_value.data.as_ref());
        hash.update(server_secret);
        assert_eq!(&hash.finalize()[..], server_hash);
        assert!(verifier.load_clients().unwrap().is_empty());

        let signer = SigningKey::<Sha256>::new(RsaPrivateKey::from_pkcs8_der(CLIENT_KEY).unwrap());
        let mut proof = client_secret.to_vec();
        proof.extend_from_slice(&signer.sign(&client_secret).to_bytes());
        let response = exchange(&service, &discovery, "clientpairingsecret", &hex(&proof));
        assert!(response.contains("<paired>1</paired>"));
        let clients = verifier.load_clients().unwrap();
        assert_eq!(clients.len(), 1);
        assert_eq!(clients[0].client_id(), "phone");
        assert_eq!(clients[0].certificate_der(), CLIENT_CERT);

        use rustls::{pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName},
                     ClientConfig, ClientConnection, StreamOwned};
        let config = ClientConfig::builder().dangerous().with_custom_certificate_verifier(
            Arc::new(TestServerCertVerifier(CertificateDer::from(pin))),
        ).with_client_auth_cert(
            vec![CertificateDer::from(CLIENT_CERT.to_vec())],
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(CLIENT_KEY.to_vec())),
        ).unwrap();
        let socket = std::net::TcpStream::connect(paired.local_addr().unwrap()).unwrap();
        socket.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let task = thread::spawn(move || discovery.serve_once(&paired, || None).unwrap());
        let conn = ClientConnection::new(Arc::new(config), ServerName::try_from("localhost").unwrap()).unwrap();
        let mut tls = StreamOwned::new(conn, socket);
        tls.write_all(b"GET /pair?phrase=pairchallenge&uniqueid=phone HTTP/1.1\r\nHost: localhost\r\n\r\n").unwrap();
        let mut response = String::new();
        tls.read_to_string(&mut response).unwrap();
        assert!(response.starts_with("HTTP/1.1 200 OK"));
        assert!(response.contains("<paired>1</paired>"));
        task.join().unwrap();
    }

    fn exchange(
        service: &Arc<MoonlightBootstrapService>, discovery: &Arc<MoonlightDiscovery>,
        proof: &str, value: &str,
    ) -> String {
        let mut socket = connect(service);
        let service = service.clone();
        let discovery = discovery.clone();
        let task = thread::spawn(move || service.serve_once(&discovery).unwrap());
        write!(socket, "GET /pair?uniqueid=phone&{proof}={value} HTTP/1.1\r\nHost: localhost\r\n\r\n").unwrap();
        let mut xml = String::new();
        socket.read_to_string(&mut xml).unwrap();
        assert!(xml.starts_with("HTTP/1.1 200 OK"));
        task.join().unwrap();
        xml
    }

    fn xml_bytes(xml: &str, field: &str) -> Vec<u8> {
        let (_, rest) = xml.split_once(&format!("<{field}>")).unwrap();
        let (value, _) = rest.split_once(&format!("</{field}>")).unwrap();
        value.as_bytes().chunks_exact(2)
            .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
            .collect()
    }

    fn connect(service: &MoonlightBootstrapService) -> std::net::TcpStream {
        let socket = std::net::TcpStream::connect(service.local_addr().unwrap()).unwrap();
        socket.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        socket
    }

    #[test]
    fn escapes_pairing_error_messages_before_xml_serialization() {
        let response = xml_response(HttpStatus::BadRequest, 400, "<bad&\"input>");
        assert!(response.body.windows(5).any(|window| window == b"&lt;b"));
        assert!(!String::from_utf8(response.body).unwrap().contains("<bad&"));
    }
}
