#![cfg(target_os = "linux")]

use std::{
    fs, io::{BufRead, BufReader, Read, Write}, net::{SocketAddr, TcpStream},
    path::PathBuf, process::{Child, Command, Stdio}, sync::mpsc, thread, time::{Duration, Instant},
};

const BIN: &str = env!("CARGO_BIN_EXE_aphelion-video-host");
const WAIT: Duration = Duration::from_secs(5);

struct TestDir(PathBuf);
impl Drop for TestDir {
    fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); }
}
struct Host(Child);
impl Drop for Host {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() { let _ = self.0.kill(); }
        let _ = self.0.wait();
    }
}

#[test]
fn executable_serves_discovery_during_local_pairing_and_releases_listeners_on_stop() {
    let root = TestDir(std::env::temp_dir().join(format!("aphelion-video-host-{:032x}", rand::random::<u128>())));
    fs::create_dir(&root.0).unwrap();
    let state = root.0.join("state");
    let cert = root.0.join("cert.der");
    let key = root.0.join("key.der");
    fs::write(&cert, include_bytes!("fixtures/server-cert.der")).unwrap();
    fs::write(&key, include_bytes!("fixtures/server-key.der")).unwrap();
    assert!(Command::new(BIN).arg("init").args([&state, &cert, &key]).status().unwrap().success());

    // Node 42 is accepted as configuration but is never opened by a pairing-only test.
    let mut host = Host(Command::new(BIN).arg("serve").arg(&state)
        .args(["127.0.0.1", "0", "0", "42"])
        .stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap());
    let mut local = host.0.stdin.take().unwrap();
    let output = host.0.stdout.take().unwrap();
    let (lines, read) = mpsc::channel::<String>();
    let reader = thread::spawn(move || {
        for line in BufReader::new(output).lines().map_while(Result::ok) {
            if lines.send(line).is_err() { break; }
        }
    });
    let ready = read.recv_timeout(WAIT).unwrap();
    let values = ready.strip_prefix("READY http=").unwrap();
    let (http, https) = values.split_once(" https=").unwrap();
    let http: SocketAddr = http.parse().unwrap();
    let https: SocketAddr = https.parse().unwrap();

    let mut held = pair_request(http, "first");
    let pairing = read.recv_timeout(WAIT).unwrap();
    let id = pairing.strip_prefix("PAIR ").unwrap();
    let mut discovery = connect(http, "/serverinfo");
    let mut xml = String::new();
    discovery.read_to_string(&mut xml).unwrap();
    assert!(xml.contains("<PairStatus>0</PairStatus>"));
    assert!(xml.contains(&format!("<HttpsPort>{}</HttpsPort>", https.port())));
    writeln!(local, "approve {id} 0427").unwrap();
    assert_eq!(read.recv_timeout(WAIT).unwrap(), format!("APPROVED {id}"));
    let mut xml = String::new();
    held.read_to_string(&mut xml).unwrap();
    assert!(xml.starts_with("HTTP/1.1 200") && xml.contains("<plaincert>"));

    let mut unfinished = pair_request(http, "waiting");
    assert!(read.recv_timeout(WAIT).unwrap().starts_with("PAIR "));
    writeln!(local, "stop").unwrap();
    let mut xml = String::new();
    unfinished.read_to_string(&mut xml).unwrap();
    assert!(xml.starts_with("HTTP/1.1 503"));
    let deadline = Instant::now() + WAIT;
    let status = loop {
        if let Some(status) = host.0.try_wait().unwrap() { break status; }
        assert!(Instant::now() < deadline, "host did not stop");
        thread::sleep(Duration::from_millis(10));
    };
    assert!(status.success());
    reader.join().unwrap();
    assert!(TcpStream::connect(http).is_err());
    assert!(TcpStream::connect(https).is_err());
}

#[test]
fn unavailable_desktop_portal_fails_closed_before_discovery() {
    let root = TestDir(std::env::temp_dir().join(format!("aphelion-missing-portal-{:032x}", rand::random::<u128>())));
    fs::create_dir(&root.0).unwrap();
    let state = root.0.join("state");
    let cert = root.0.join("cert.der");
    let key = root.0.join("key.der");
    fs::write(&cert, include_bytes!("fixtures/server-cert.der")).unwrap();
    fs::write(&key, include_bytes!("fixtures/server-key.der")).unwrap();
    assert!(Command::new(BIN).arg("init").args([&state, &cert, &key]).status().unwrap().success());
    for input in [false, true] {
        let mut command = Command::new(BIN);
        command.arg("serve-portal").arg(&state).args(["127.0.0.1", "0", "0"]);
        if input { command.arg("--input"); }
        let output = command.env("DBUS_SESSION_BUS_ADDRESS", format!("unix:path={}", root.0.join("absent.sock").display()))
            .stdin(Stdio::null()).output().unwrap();
        assert!(!output.status.success());
        let expected = if input { "desktop input authorization failed" } else { "desktop authorization failed" };
        assert!(String::from_utf8_lossy(&output.stderr).contains(expected));
        assert!(!String::from_utf8_lossy(&output.stdout).contains("READY"));
    }
    let output = Command::new(BIN).arg("serve").arg(&state)
        .args(["127.0.0.1", "0", "0", "42", "--input"]).output().unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("--input requires the local serve-portal chooser"));
}

#[test]
fn private_kde_cannot_attach_to_the_callers_normal_desktop() {
    let output = Command::new(BIN).arg("serve-kde")
        .args(["unused-state", "127.0.0.1", "0", "0", "--encoder=gst-x264", "--input"])
        .env_remove("APHELION_PRIVATE_KDE")
        .env("WAYLAND_DISPLAY", "wayland-0")
        .stdin(Stdio::null()).output().unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("must run inside the Aphelion launcher"));
    assert!(!String::from_utf8_lossy(&output.stdout).contains("READY"));
}

fn pair_request(address: SocketAddr, id: &str) -> TcpStream {
    let cert: String = include_bytes!("fixtures/client-cert.der").iter().map(|byte| format!("{byte:02X}")).collect();
    connect(address, &format!("/pair?phrase=getservercert&uniqueid={id}&devicename=test&salt={}&clientcert={cert}", "44".repeat(16)))
}

fn connect(address: SocketAddr, path: &str) -> TcpStream {
    let mut socket = TcpStream::connect(address).unwrap();
    socket.set_read_timeout(Some(WAIT)).unwrap();
    write!(socket, "GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n").unwrap();
    socket
}
