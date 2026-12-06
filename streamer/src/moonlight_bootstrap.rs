//! Public GameStream HTTP bootstrap. The PIN proof runs here for stock client
//! compatibility; the final certificate confirmation and app list stay on paired TLS.
use std::{
    collections::HashMap,
    io::{self, Read, Write},
    net::{SocketAddr, TcpListener, ToSocketAddrs},
    num::NonZeroU16,
    sync::{Condvar, Mutex},
    time::{Duration, Instant},
};

use crate::{
    http::{HttpRequest, HttpRequestDecoder},
    moonlight_discovery::MoonlightDiscovery,
    moonlight_pairing_coordinator::{
        MoonlightPairingCoordinator, PairingAction, PairingCoordinatorError, PendingPairingSummary,
    },
    tls_http::{HttpResponse, HttpStatus, PairedTlsHttpListener},
};

const APPROVAL_WAIT: Duration = Duration::from_secs(120);
const REQUEST_DEADLINE: Duration = Duration::from_secs(5);

struct SharedState {
    pairing: MoonlightPairingCoordinator,
    approvals: HashMap<String, ApprovalWaiters>,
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
                state: Mutex::new(SharedState { pairing, approvals: HashMap::new() }),
                changed: Condvar::new(),
            },
        })
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> { self.listener.local_addr() }

    pub fn serve_once(&self, discovery: &MoonlightDiscovery) -> io::Result<SocketAddr> {
        let (mut socket, peer) = self.listener.accept()?;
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
                Ok(Some(request)) => break self.route(request),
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
        if !state.approvals.get(approval_id).is_some_and(|waiters| waiters.response.is_none()) {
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

    fn route(&self, request: HttpRequest) -> HttpResponse {
        if request.path != "/pair" {
            return xml_response(HttpStatus::NotFound, 404, "unknown endpoint");
        }
        let Some(query) = request.query.as_deref() else {
            return xml_response(HttpStatus::BadRequest, 400, "missing pairing query");
        };
        let action = {
            let Ok(mut state) = self.shared.state.lock() else {
                return xml_response(HttpStatus::InternalServerError, 500, "pairing state unavailable");
            };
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
    use std::{fs, path::PathBuf, sync::Arc, thread, time::{Duration, SystemTime, UNIX_EPOCH}};

    const SERVER_CERT: &[u8] = include_bytes!("../tests/fixtures/server-cert.der");
    const SERVER_KEY: &[u8] = include_bytes!("../tests/fixtures/server-key.der");
    const CLIENT_CERT: &[u8] = include_bytes!("../tests/fixtures/client-cert.der");

    struct TestDir(PathBuf);
    impl TestDir {
        fn new() -> Self {
            let suffix = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
            Self(std::env::temp_dir().join(format!("aphelion-pair-http-{}-{suffix}", std::process::id())))
        }
    }
    impl Drop for TestDir { fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); } }

    #[test]
    fn local_approval_unblocks_the_held_pairing_http_response() {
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
        let query = format!("GET /pair?phrase=getservercert&uniqueid=phone&devicename=Pixel+9a&salt={}&clientcert={} HTTP/1.1\r\nHost: localhost\r\n\r\n",
            hex(&[0x44; 16]), hex(CLIENT_CERT));
        let serving = service.clone();
        let request_task = thread::spawn(move || serving.serve_once(&discovery).unwrap());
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
        let pem = pem_rfc7468::encode_string("CERTIFICATE", pem_rfc7468::LineEnding::LF, SERVER_CERT).unwrap();
        assert!(xml.contains(&format!("<plaincert>{}</plaincert>", hex(pem.as_bytes()))));
        assert!(service.pending_requests().unwrap().is_empty());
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
