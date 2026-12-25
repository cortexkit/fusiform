//! Take the real `ck-fusiform` program through changes of its model store.
//!
//! This stands in for the daemon and for the vault, and watches what other programs
//! would see: the answer to `catalog.get`, `trust` in `catalog.status`, health and
//! `catalog-trust.json`. Each change is printed with the time since the last command.
//! It has no message bus.
//!
//! The steps are arguments, taken one after the other: `start=<program>`, `stop`,
//! `sh=<command>`, `until=served` or `until=<refusal code>`, `hold=<seconds>` and
//! `forget-vault`. scripts/trial-key-list/README.md has an example.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use fusiform_module::MODULE_ID;
use serde::Serialize;
use serde_json::{json, Value};
use subc_protocol::{
    session::ModuleControlRequest, BindIdentity, Flags, Frame, FrameType, ModuleHelloAckBody,
    Priority, RouteTarget, PROTOCOL_VERSION,
};
use subc_transport::{
    authenticate_server, read_frame, write_atomic, write_frame, ConnectionInfo, Endpoint,
    SCHEMA_VERSION,
};
use tokio::{
    net::{TcpListener, TcpStream},
    process::Child,
    sync::mpsc,
};

use super::{descriptor, Result};

const EVERY: Duration = Duration::from_millis(100);
const PATIENCE: Duration = Duration::from_secs(30);
const WAIT: Duration = Duration::from_secs(10 * 60);
const TOOLS: u16 = 1;

/// The module's one record and its version.
type Vault = Arc<Mutex<Option<(u64, Value)>>>;

async fn send(
    wire: &mut TcpStream,
    kind: FrameType,
    route: (u16, u32),
    correlation: u64,
    body: &impl Serialize,
) -> Result<()> {
    let flags = Flags::new(false, Priority::Passive, false);
    let body = serde_json::to_vec(body)?;
    let frame = Frame::build(kind, flags, route.0, route.1, correlation, body)
        .map_err(|error| format!("{error:?}"))?;
    Ok(write_frame(wire, &frame).await?)
}

fn vault_answer(vault: &Vault, request: &Value) -> Value {
    let mut stored = vault.lock().unwrap_or_else(|p| p.into_inner());
    if request["method"] == "module_secret.put" {
        let version = stored.as_ref().map_or(1, |(version, _)| version + 1);
        *stored = Some((version, request["params"]["value"].clone()));
    }
    let result = match &*stored {
        Some((version, value)) => json!({"version": version, "value": value}),
        None => json!({"error": {"code": "not_found", "class": "permanent"}}),
    };
    json!({ "result": result })
}

/// Answer the program's own calls to other modules. Only the vault is there.
async fn serve_calls(mut wire: TcpStream, first: Frame, vault: Vault) -> Result<()> {
    let mut next = Some(first);
    while let Some(frame) = next {
        if frame.header.ty == FrameType::Request {
            let request: Value = serde_json::from_slice(&frame.body)?;
            let route = (frame.header.channel, frame.header.epoch);
            let (kind, answer) = if route.0 != 0 {
                (FrameType::Response, vault_answer(&vault, &request))
            } else if request["op"] == "route.open" && request.to_string().contains("claustrum") {
                let answer = json!({"op": "route.open", "route_channel": 1, "route_epoch": 1});
                (FrameType::Response, answer)
            } else {
                let answer = json!({"code": "target_unavailable", "message": "not in this trial"});
                (FrameType::Error, answer)
            };
            send(&mut wire, kind, route, frame.header.corr, &answer).await?;
        }
        next = read_frame(&mut wire).await?;
    }
    Ok(())
}

/// Accept connections as the daemon does. The one that greets is the module's.
async fn accept(
    listener: TcpListener,
    info: ConnectionInfo,
    vault: Vault,
    modules: mpsc::Sender<(TcpStream, Frame)>,
) {
    while let Ok((mut wire, _)) = listener.accept().await {
        let (info, vault, modules) = (info.clone(), Arc::clone(&vault), modules.clone());
        tokio::spawn(async move {
            let accepted = authenticate_server(
                &mut wire,
                &info.key,
                &info.daemon_id,
                &info.daemon_ver,
                PATIENCE,
            );
            if accepted.await.is_err() {
                return;
            }
            let Ok(Some(first)) = read_frame(&mut wire).await else {
                return;
            };
            if first.header.ty == FrameType::Hello {
                let _ = modules.send((wire, first)).await;
            } else if let Err(error) = serve_calls(wire, first, vault).await {
                eprintln!("a call to another module ended: {error}");
            }
        });
    }
}

struct Module {
    process: Child,
    wire: TcpStream,
    next: u64,
}

impl Module {
    async fn call(&mut self, channel: u16, body: &impl Serialize) -> Result<Frame> {
        self.next += 1;
        let route = (channel, u32::from(channel));
        send(&mut self.wire, FrameType::Request, route, self.next, body).await?;
        loop {
            let frame = tokio::time::timeout(PATIENCE, read_frame(&mut self.wire)).await??;
            let frame = frame.ok_or("the program closed the connection")?;
            if (frame.header.channel, frame.header.corr) == (channel, self.next) {
                return Ok(frame);
            }
        }
    }
}

struct Watch {
    data_dir: PathBuf,
    connection: PathBuf,
    modules: mpsc::Receiver<(TcpStream, Frame)>,
    module: Option<Module>,
    /// What was printed last under each name.
    seen: HashMap<&'static str, String>,
    since: Instant,
}

impl Watch {
    fn say(&mut self, name: &'static str, now: String) {
        if self.seen.get(name) != Some(&now) {
            println!(
                "{:7.1} s  {name}: {now}",
                self.since.elapsed().as_secs_f64()
            );
            self.seen.insert(name, now);
        }
    }

    async fn start(&mut self, program: &str) -> Result<()> {
        let home = &self.data_dir;
        let process = tokio::process::Command::new(program)
            .arg("--subc")
            .arg(&self.connection)
            .env("HOME", home)
            .env("XDG_DATA_HOME", home.join("data"))
            .env("XDG_CONFIG_HOME", home.join("config"))
            .env("XDG_STATE_HOME", home.join("state"))
            .env("SUBC_CONNECTION_FILE", &self.connection)
            .env("SUBC_MODULE_ID", MODULE_ID)
            .kill_on_drop(true)
            .spawn()?;
        let found = tokio::time::timeout(PATIENCE, self.modules.recv()).await?;
        let (mut wire, hello) = found.ok_or("no connection from the program")?;
        let folder = home.join("data/cortexkit/fusiform");
        std::fs::create_dir_all(&folder)?;
        let storage = descriptor(&folder.join("store.db"), "default".into())?;
        let ack = ModuleHelloAckBody {
            negotiated_ver: PROTOCOL_VERSION,
            subc_ops: Vec::new(),
            subc_capabilities: Vec::new(),
            storage: Some(serde_json::to_value(storage)?),
            machine_id: None,
            resume_token: None,
        };
        let correlation = hello.header.corr;
        send(&mut wire, FrameType::HelloAck, (0, 0), correlation, &ack).await?;
        let mut module = Module {
            process,
            wire,
            next: 0,
        };
        let bind = ModuleControlRequest::RouteBind {
            route_channel: TOOLS,
            epoch: 1,
            target: RouteTarget::ToolProvider {
                module_id: MODULE_ID.into(),
            },
            identity: BindIdentity::new("rehearsal", "store-rehearsal"),
            principal: None,
            consumer_capabilities: None,
            role_versions: None,
            admission_facts: None,
            scope: None,
            call_mode: None,
        };
        module.call(0, &bind).await?;
        self.module = Some(module);
        Ok(())
    }

    /// Ask for everything once. Returns the line about `catalog.get`.
    async fn look(&mut self) -> Result<String> {
        let file = self
            .data_dir
            .join("data/cortexkit/fusiform/catalog-trust.json");
        let file = std::fs::read_to_string(file).unwrap_or_else(|error| error.to_string());
        self.say("catalog-trust.json", file.trim().to_owned());
        let Some(module) = &mut self.module else {
            return Ok(String::new());
        };
        let get = json!({"name": "catalog.get", "arguments": {"provider_id": "anthropic"}});
        let get = module.call(TOOLS, &get).await?;
        let status = module
            .call(TOOLS, &json!({"name": "catalog.status"}))
            .await?;
        let health = module
            .call(0, &ModuleControlRequest::HealthCheck {})
            .await?;
        let body: Value = serde_json::from_slice(&get.body)?;
        let get = if get.header.ty == FrameType::Error {
            format!("refused {body}")
        } else {
            let models = body["models"].as_object().map_or(0, |models| models.len());
            format!("served {models} models, trust_id {}", body["trust_id"])
        };
        self.say("catalog.get", get.clone());
        let status: Value = serde_json::from_slice(&status.body)?;
        let status = if status["trust"].is_object() {
            let release = &status["store"]["release"];
            let history = match status["history_loading"].as_bool() {
                Some(true) => "history loading",
                _ => "history complete",
            };
            format!("release {release}, {history}, trust {}", status["trust"])
        } else {
            status.to_string()
        };
        self.say("catalog.status", status);
        let health: Value = serde_json::from_slice(&health.body)?;
        let health = format!("{} {}", health["status"], health["detail"]);
        self.say("health", health);
        Ok(get)
    }

    async fn stop(&mut self) -> Result<()> {
        let mut module = self.module.take().ok_or("no program is running")?;
        let goodbye = Frame::build(
            FrameType::Goodbye,
            Flags::new(false, Priority::Passive, false),
            0,
            0,
            0,
            Vec::new(),
        );
        let goodbye = goodbye.map_err(|error| format!("{error:?}"))?;
        write_frame(&mut module.wire, &goodbye).await?;
        tokio::time::timeout(PATIENCE, module.process.wait()).await??;
        self.seen.clear();
        Ok(())
    }
}

pub(super) async fn run(data_dir: &Path, steps: &[String]) -> Result<()> {
    std::fs::create_dir_all(data_dir)?;
    let data_dir = data_dir.canonicalize()?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let info = ConnectionInfo {
        schema: SCHEMA_VERSION,
        wire_version: None,
        endpoints: vec![Endpoint {
            host: "127.0.0.1".into(),
            port: listener.local_addr()?.port(),
        }],
        key: vec![17; 32],
        daemon_id: [29; 16],
        pid: std::process::id(),
        // The program calls no other module through a daemon before 0.39.0.
        daemon_ver: "0.52.0".into(),
    };
    let connection = data_dir.join("connection.json");
    write_atomic(&connection, &info)?;
    let vault = Vault::default();
    let (found, modules) = mpsc::channel(1);
    tokio::spawn(accept(listener, info, Arc::clone(&vault), found));
    let mut watch = Watch {
        data_dir,
        connection,
        modules,
        module: None,
        seen: HashMap::new(),
        since: Instant::now(),
    };
    for step in steps {
        println!("--- {step}");
        let (name, value) = step.split_once('=').unwrap_or((step, ""));
        let mut end = None;
        match name {
            "start" => {
                watch.since = Instant::now();
                watch.start(value).await?;
            }
            "stop" => watch.stop().await?,
            "sh" => {
                watch.since = Instant::now();
                let status = tokio::process::Command::new("bash")
                    .args(["-c", value])
                    .env("DATA", watch.data_dir.join("data/cortexkit/fusiform"))
                    .status()
                    .await?;
                println!("{:7.1} s  {status}", watch.since.elapsed().as_secs_f64());
            }
            "forget-vault" => *vault.lock().unwrap_or_else(|p| p.into_inner()) = None,
            "until" => {
                let from = Instant::now();
                let refusal = format!("\"code\":\"{value}\"");
                loop {
                    let line = watch.look().await?;
                    if line.starts_with(value) || line.contains(&refusal) {
                        break;
                    }
                    if from.elapsed() > WAIT {
                        return Err(format!("no {value:?} after {WAIT:?}").into());
                    }
                    tokio::time::sleep(EVERY).await;
                }
                // The files and the status follow an answer within a moment.
                end = Some(Duration::from_secs(1));
            }
            "hold" => end = Some(Duration::from_secs(value.parse()?)),
            _ => return Err(format!("unknown step {step:?}").into()),
        }
        let from = Instant::now();
        while end.is_some_and(|end| from.elapsed() < end) {
            watch.look().await?;
            tokio::time::sleep(EVERY).await;
        }
    }
    if watch.module.is_some() {
        watch.stop().await?;
    }
    Ok(())
}
