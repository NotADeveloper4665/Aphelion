#![cfg(target_os = "linux")]
use std::{
    fs, io::{BufRead, BufReader, Read, Write}, net::{SocketAddr, TcpStream},
    path::PathBuf, process::{Child, Command, Stdio}, sync::mpsc, thread, time::{Duration, Instant},
};
use serde_json::{json, Value};
use uuid::Uuid;

struct Temp(PathBuf);
impl Drop for Temp { fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); } }
struct ChildGuard(Child);
impl Drop for ChildGuard {
    fn drop(&mut self) { if self.0.try_wait().ok().flatten().is_none() { let _ = self.0.kill(); } let _ = self.0.wait(); }
}
const WAIT: Duration = Duration::from_secs(10);

#[test]
fn supervisor_owns_the_real_native_host_and_reaps_it_after_local_pairing() {
    if std::env::var_os("APHELION_TEST_NATIVE_PROCESS").is_none() { return; }
    let root = Temp(std::env::temp_dir().join(format!("aphelion-native-supervisor-{}", Uuid::new_v4())));
    fs::create_dir(&root.0).unwrap();
    let supervisor = PathBuf::from(env!("CARGO_BIN_EXE_supervisor"));
    let binary = supervisor.with_file_name("aphelion-video-host");
    let cert = root.0.join("host.der");
    let key = root.0.join("host.key");
    let state = root.0.join("state");
    fs::write(&cert, include_bytes!("../../streamer/tests/fixtures/server-cert.der")).unwrap();
    fs::write(&key, include_bytes!("../../streamer/tests/fixtures/server-key.der")).unwrap();
    assert!(Command::new(binary).arg("init").args([&state, &cert, &key]).status().unwrap().success());
    for _ in 0..2 {
        verify_process_cycle(&supervisor, &state);
    }
}

fn verify_process_cycle(supervisor: &std::path::Path, state: &std::path::Path) {
    let mut child = ChildGuard(Command::new(supervisor).arg("--serve")
        .env("APHELION_WORKER_KIND", "native")
        .env("APHELION_NATIVE_ARGS", json!(["serve", state, "127.0.0.1", "0", "0", "42"]).to_string())
        .stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap());
    let mut terminal = child.0.stdin.take().unwrap();
    let stdout = child.0.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    let reader = thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if tx.send(line).is_err() { break; }
        }
    });
    let ready = wait_for(&rx, "supervisor: start_host => ");
    let body: Value = serde_json::from_str(&ready).unwrap();
    assert_eq!(body["listeners_ready"], true);
    assert_eq!(body["stream_ready"], false);
    let pid = body["process_id"].as_u64().unwrap();
    let http: SocketAddr = body["http"].as_str().unwrap().parse().unwrap();
    let https: SocketAddr = body["https"].as_str().unwrap().parse().unwrap();
    let mut discovery = connect(http, "/serverinfo");
    let mut xml = String::new();
    discovery.read_to_string(&mut xml).unwrap();
    assert!(xml.contains(&format!("<HttpsPort>{}</HttpsPort>", https.port())));
    let health: Value = serde_json::from_str(&wait_for(&rx, "supervisor: initial health => ")).unwrap();
    assert_eq!(health["process_id"], pid);
    assert_eq!(health["client_session_count"], 0);
    assert_eq!(health["client_session_count_source"], "native_video_sender");
    assert_eq!(health["stream_ready"], false);
    assert_eq!(health["video_sessions"], json!([]));
    let peer_cert: String = include_bytes!("../../streamer/tests/fixtures/client-cert.der")
        .iter().map(|b| format!("{b:02X}")).collect();
    let mut held = connect(http, &format!(
        "/pair?phrase=getservercert&uniqueid=local-test&devicename=test&salt={}&clientcert={peer_cert}", "15".repeat(16),
    ));
    let id = wait_for(&rx, "PAIR ");
    writeln!(terminal, "approve {id} 0427").unwrap();
    assert_eq!(wait_for(&rx, "APPROVED "), id);
    let mut response = String::new();
    held.read_to_string(&mut response).unwrap();
    assert!(response.starts_with("HTTP/1.1 200") && response.contains("<plaincert>"));

    writeln!(terminal, "stop").unwrap();
    let stop: Value = serde_json::from_str(&wait_for(&rx, "supervisor: stop_host => ")).unwrap();
    assert_eq!(stop["state"], "stopped");
    let lifetime: Value = serde_json::from_str(&wait_for(&rx, "supervisor: client session lifecycle summary => ")).unwrap();
    assert_eq!(lifetime["started_total"], 0);
    assert_eq!(lifetime["active_at_shutdown"], 0);
    let deadline = Instant::now() + WAIT;
    let status = loop {
        if let Some(status) = child.0.try_wait().unwrap() { break status; }
        assert!(Instant::now() < deadline, "managed host did not stop");
        thread::sleep(Duration::from_millis(10));
    };
    assert!(status.success());
    reader.join().unwrap();
    assert!(!std::path::Path::new(&format!("/proc/{pid}")).exists());
    assert!(TcpStream::connect(http).is_err());
    assert!(TcpStream::connect(https).is_err());
}

fn wait_for(lines: &mpsc::Receiver<String>, prefix: &str) -> String {
    let deadline = Instant::now() + WAIT;
    while let Ok(line) = lines.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        if let Some(value) = line.strip_prefix(prefix) { return value.to_owned(); }
    }
    panic!("timeout waiting for {prefix}");
}
fn connect(address: SocketAddr, path: &str) -> TcpStream {
    let mut client = TcpStream::connect(address).unwrap();
    client.set_read_timeout(Some(WAIT)).unwrap();
    write!(client, "GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n").unwrap();
    client
}
