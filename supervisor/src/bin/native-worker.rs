#[path = "native_worker/status.rs"]
mod status;

use aphelion_supervisor::{protocol_version_supported, Message, MAX_MESSAGE_BYTES};
use nix::{sys::signal::{kill, Signal}, unistd::Pid};
use serde_json::{json, Value};
use std::{env, io, net::SocketAddr, path::PathBuf, process::Stdio, sync::{Arc, Mutex}, time::{Duration, SystemTime, UNIX_EPOCH}};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader},
    net::{TcpStream, UnixStream},
    process::{Child, Command},
    sync::oneshot,
    task::JoinHandle,
    time::{sleep, timeout, Instant},
};
use uuid::Uuid;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;
const IPC_MESSAGE_TIMEOUT: Duration = Duration::from_secs(20);
const PORTAL_START: Duration = Duration::from_secs(135);
const PLAIN_START: Duration = Duration::from_secs(12);
const STOP: Duration = Duration::from_secs(14);

#[tokio::main]
async fn main() -> Result<()> {
    run().await
}

async fn run() -> Result<()> {
    let args: Vec<String> = env::args().collect();
    let argument = |name: &str| args.windows(2).find(|pair| pair[0] == name)
        .map(|pair| pair[1].as_str()).ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, format!("missing {name}")));
    let socket = PathBuf::from(argument("--socket")?);
    let worker_id = argument("--worker-id")?;
    let generation: u64 = argument("--generation")?.parse()?;
    let config: Vec<String> = serde_json::from_str(&env::var("APHELION_NATIVE_ARGS")?)?;
    let portal = match config.first().map(String::as_str) {
        Some("serve-portal") => true,
        Some("serve") => false,
        _ => return Err("APHELION_NATIVE_ARGS must begin with serve or serve-portal".into()),
    };
    let stream = connect_with_retry(&socket).await?;
    let (reader, mut writer) = stream.into_split();
    let mut reader = BufReader::new(reader);
    handshake(&mut reader, &mut writer, worker_id, generation).await?;

    let mut host: Option<NativeHost> = None;
    let mut last_exit = None;
    let mut video = status::Status::new(worker_id, generation);
    let mut startup_blocked = false;
    loop {
        let request = match read_message(&mut reader).await {
            Ok(request) => request,
            Err(error) => {
                if let Some(mut process) = host.take() { let _ = process.stop().await; }
                return Err(error);
            }
        };
        validate_request(&request, worker_id, generation)?;
        reject_session_id(&request)?;
        if let Some(process) = host.as_mut() {
            let exit = process.child.try_wait()?;
            if exit.is_some() { process.drain_stdout().await; }
            publish(&mut writer, process.collect(&mut video)).await?;
            if let Some(exit) = exit {
                last_exit = Some(exit.to_string());
                publish(&mut writer, video.end_all("host_exited")).await?;
                host = None;
                if !exit.success() && !portal {
                    return Err(format!("native host exited after readiness: {exit}").into());
                }
                // A stopped or revoked portal session must never reopen the
                // permission chooser automatically.
                startup_blocked = true;
            }
        }

        let response = match request.message_type.as_str() {
            "host.start" => {
                if let Some(process) = host.as_ref() {
                    process.started(true)
                } else if startup_blocked {
                    json!({"ok": false, "state": "start_rejected", "retryable": false,
                        "reason": "native host must be restarted explicitly", "stream_ready": false})
                } else {
                    match NativeHost::start(&config, if portal { PORTAL_START } else { PLAIN_START }).await {
                        Ok(process) => {
                            video.reset_process();
                            let response = process.started(false);
                            host = Some(process);
                            response
                        }
                        Err(error) => {
                            startup_blocked = true;
                            json!({"ok": false, "state": "start_rejected", "retryable": false,
                                "reason": error.to_string(), "stream_ready": false})
                        }
                    }
                }
            }
            "host.stop" => {
                let was_running = host.is_some();
                if let Some(mut process) = host.take() {
                    last_exit = Some(process.stop().await?.to_string());
                    publish(&mut writer, process.collect(&mut video)).await?;
                    publish(&mut writer, video.end_all("host_stopped")).await?;
                }
                json!({"ok": true, "state": "stopped", "was_running": was_running, "stream_ready": false})
            }
            "worker.health" => {
                let observed = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis();
                let media = video.health();
                let streaming = media["stream_ready"] == true;
                let active = media["client_session_count"].as_u64().unwrap_or(0) > 0;
                let mut health = json!({
                    "health_schema_version": 1,
                    "observed_at_unix_ms": observed,
                    "state": if streaming { "streaming" } else if active { "video_stalled" }
                        else if host.is_some() { "listeners_ready" } else { "stopped" },
                    "process_running": host.is_some(),
                    "listeners_ready": host.is_some(),
                    "process_id": host.as_ref().and_then(|p| p.child.id()),
                    "host_uptime_ms": host.as_ref().map(|p| p.started.elapsed().as_millis()),
                    "last_exit": last_exit,
                    "subsystems": {
                        "network": {"state": if streaming { "sending_video" }
                            else if host.is_some() { "listeners_ready" } else { "stopped" }},
                        "capture": {"state": "unavailable"},
                        "encoder": {"state": "unavailable"},
                        "audio": {"state": "unavailable"},
                        "input": {"state": "unavailable"}
                    }
                });
                if let (Some(health), Some(media)) = (health.as_object_mut(), media.as_object()) {
                    health.extend(media.clone());
                }
                health
            }
            "worker.shutdown" => {
                if let Some(mut process) = host.take() {
                    process.stop().await?;
                    publish(&mut writer, process.collect(&mut video)).await?;
                    publish(&mut writer, video.end_all("host_stopped")).await?;
                }
                send_response(&mut writer, &request, worker_id, generation, json!({"ok": true, "state": "shutdown"})).await?;
                return Ok(());
            }
            _ => json!({"ok": false, "error": "unsupported native worker request"}),
        };
        send_response(&mut writer, &request, worker_id, generation, response).await?;
    }
}

struct NativeHost {
    child: Child,
    stdout: Option<JoinHandle<()>>,
    status: Arc<Mutex<status::Inbox>>,
    started: Instant,
    http: SocketAddr,
    https: SocketAddr,
}

impl NativeHost {
    async fn start(config: &[String], startup: Duration) -> Result<Self> {
        let bin = env::current_exe()?.with_file_name("aphelion-video-host");
        let mut child = Command::new(bin).args(config).env("APHELION_NATIVE_STATUS_V1", "1").stdin(Stdio::inherit())
            .stdout(Stdio::piped()).stderr(Stdio::inherit()).kill_on_drop(true).spawn()?;
        let pipe = child.stdout.take().ok_or("native host stdout is not available")?;
        let (ready, readiness) = oneshot::channel();
        let status = Arc::new(Mutex::new(status::Inbox::default()));
        let inbox = status.clone();
        let stdout = tokio::spawn(async move {
            let mut ready = Some(ready);
            let mut pipe = BufReader::new(pipe);
            loop {
                let mut bytes = Vec::new();
                let mut frame = (&mut pipe).take(4097);
                match frame.read_until(b'\n', &mut bytes).await {
                    Ok(1..=4096) if bytes.ends_with(b"\n") => {}
                    _ => break,
                }
                let Ok(line) = std::str::from_utf8(&bytes) else { break; };
                if line.starts_with(status::PREFIX) {
                    inbox.lock().unwrap().take_line(line);
                    continue;
                }
                if let Some(ready) = ready.take_if(|_| parse_readiness(line).is_some()) {
                    let _ = ready.send(parse_readiness(line).expect("checked readiness"));
                }
                print!("{line}");
            }
            inbox.lock().unwrap().close();
        });
        let outcome: Result<(SocketAddr, SocketAddr)> = match timeout(startup, async {
            tokio::select! {
                addresses = readiness => Ok(addresses?),
                status = child.wait() => Err(format!("native host exited before listener readiness: {}", status?).into()),
            }
        }).await {
            Ok(result) => result,
            Err(_) => Err("native host listener readiness deadline expired".into()),
        };
        let (http, https) = match outcome {
            Ok(addresses) => addresses,
            Err(error) => {
                let _ = stop_owned(&mut child).await;
                stdout.abort();
                return Err(error);
            }
        };
        let mut process = Self { child, stdout: Some(stdout), status, started: Instant::now(), http, https };
        for endpoint in [http, https] {
            if !matches!(timeout(Duration::from_secs(2), TcpStream::connect(endpoint)).await, Ok(Ok(_))) {
                let _ = process.stop().await;
                return Err("native host reported a listener that did not accept connections".into());
            }
        }
        Ok(process)
    }

    fn started(&self, already_running: bool) -> Value {
        json!({"ok": true, "state": "listeners_ready", "already_running": already_running,
            "process_id": self.child.id(), "http": self.http.to_string(), "https": self.https.to_string(),
            "listeners_ready": true, "stream_ready": false})
    }

    async fn stop(&mut self) -> Result<std::process::ExitStatus> {
        let result = stop_owned(&mut self.child).await;
        self.drain_stdout().await;
        result
    }

    async fn drain_stdout(&mut self) {
        if let Some(mut stdout) = self.stdout.take() {
            if timeout(Duration::from_secs(1), &mut stdout).await.is_err() {
                stdout.abort();
                self.status.lock().unwrap().close();
            }
        }
    }

    fn collect(&self, video: &mut status::Status<'_>) -> Vec<Message> {
        video.collect(&mut self.status.lock().unwrap())
    }
}

impl Drop for NativeHost {
    fn drop(&mut self) {
        if let Some(stdout) = &self.stdout { stdout.abort(); }
    }
}

async fn publish<W: AsyncWrite + Unpin>(writer: &mut W, events: Vec<Message>) -> Result<()> {
    for event in events { send_message(writer, &event).await?; }
    Ok(())
}

fn parse_readiness(line: &str) -> Option<(SocketAddr, SocketAddr)> {
    let (http, https) = line.trim_end().strip_prefix("READY http=")?.split_once(" https=")?;
    let http: SocketAddr = http.parse().ok()?;
    let https: SocketAddr = https.parse().ok()?;
    (!http.ip().is_unspecified() && http.ip() == https.ip()
        && http.port() != 0 && https.port() != 0 && http.port() != https.port()).then_some((http, https))
}

async fn stop_owned(child: &mut Child) -> Result<std::process::ExitStatus> {
    if let Some(status) = child.try_wait()? { return Ok(status); }
    if let Some(pid) = child.id() {
        let _ = kill(Pid::from_raw(pid as i32), Signal::SIGTERM);
    }
    if let Ok(status) = timeout(STOP, child.wait()).await { return Ok(status?); }
    // Raise an error so the supervisor can reap the entire worker group,
    // including descendants of a host that failed graceful shutdown.
    child.start_kill()?;
    let _ = child.wait().await?;
    Err("native host did not stop within the graceful deadline".into())
}

async fn handshake<R, W>(
    reader: &mut BufReader<R>,
    writer: &mut W,
    worker_id: &str,
    generation: u64,
) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let request_id = Uuid::new_v4().to_string();
    send_message(
        writer,
        &Message::new(
            "event",
            "worker.hello",
            worker_id,
            generation,
            Some(request_id.clone()),
            None,
            json!({
                "build": env!("CARGO_PKG_NAME").to_owned() + "/" + env!("CARGO_PKG_VERSION"),
                "adapter": "native-video-host-process",
                "capabilities": ["host.start", "host.stop", "worker.health", "worker.shutdown", "session.started", "session.stopped"]
            }),
        ),
    )
    .await?;

    let ack = timeout(Duration::from_secs(5), read_message(reader)).await??;
    if ack.kind != "response"
        || ack.message_type != "worker.hello_ack"
        || ack.request_id.as_deref() != Some(&request_id)
        || !protocol_version_supported(&ack.protocol)
        || ack.worker_instance_id != worker_id
        || ack.worker_generation != generation
        || ack.body["accepted"] != true
    {
        return Err("supervisor rejected or miscorrelated worker handshake".into());
    }
    Ok(())
}

fn validate_request(request: &Message, worker_id: &str, generation: u64) -> Result<()> {
    if !protocol_version_supported(&request.protocol) {
        return Err("unsupported supervisor protocol version".into());
    }
    if request.kind != "request"
        || request.worker_instance_id != worker_id
        || request.worker_generation != generation
        || !matches!(request.request_id.as_deref(), Some(id) if !id.trim().is_empty())
    {
        return Err("invalid request envelope or worker identity".into());
    }
    Ok(())
}

fn reject_session_id(request: &Message) -> Result<()> {
    if request.session_id.is_some() {
        return Err("host lifecycle request must not include session_id".into());
    }
    Ok(())
}

async fn send_response<W: AsyncWrite + Unpin>(
    writer: &mut W,
    request: &Message,
    worker_id: &str,
    generation: u64,
    body: Value,
) -> Result<()> {
    send_message(
        writer,
        &Message::new(
            "response",
            request.message_type.clone(),
            worker_id,
            generation,
            request.request_id.clone(),
            request.session_id.clone(),
            body,
        ),
    )
    .await
}

async fn send_message<W: AsyncWrite + Unpin>(writer: &mut W, message: &Message) -> Result<()> {
    let mut bytes = serde_json::to_vec(message)?;
    if bytes.len().saturating_add(1) > MAX_MESSAGE_BYTES {
        return Err("outgoing IPC message exceeds size limit".into());
    }
    bytes.push(b'\n');
    writer.write_all(&bytes).await?;
    writer.flush().await?;
    Ok(())
}

async fn read_message<R: AsyncBufReadExt + Unpin>(reader: &mut R) -> Result<Message> {
    let mut line = Vec::new();
    let mut limited = reader.take((MAX_MESSAGE_BYTES + 1) as u64);
    let count = timeout(IPC_MESSAGE_TIMEOUT, limited.read_until(b'\n', &mut line)).await??;
    if count == 0 {
        return Err("supervisor disconnected".into());
    }
    if count > MAX_MESSAGE_BYTES {
        return Err("IPC message exceeds size limit".into());
    }
    if !line.ends_with(b"\n") {
        return Err("truncated IPC message".into());
    }
    Ok(serde_json::from_slice(&line)?)
}

async fn connect_with_retry(path: &PathBuf) -> Result<UnixStream> {
    let mut last_error = None;
    for _ in 0..50 {
        match UnixStream::connect(path).await {
            Ok(stream) => return Ok(stream),
            Err(error) => {
                last_error = Some(error);
                sleep(Duration::from_millis(100)).await;
            }
        }
    }
    Err(format!("could not connect to supervisor socket: {}", last_error.unwrap()).into())
}
