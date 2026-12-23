//! Measure the resident memory of a first start, by phase.
//!
//! This starts the `ck-fusiform` program with an empty data folder and stands in for
//! the daemon. The program loads the production store. Several readers fetch the whole
//! model list as soon as there is one, and again after every change, as the other
//! modules of a computer do. The kernel's own counters are read ten times a second.

use std::{
    collections::HashMap,
    fmt::{self, Write as _},
    fs::{self, File},
    io::Read as _,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use fusiform_module::MODULE_ID;
use fusiform_protocol::{CODE_CATALOG_CHANGED, TOOL_GET, TOOL_STATUS};
use serde::{Deserialize, Serialize};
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
    net::{tcp::OwnedWriteHalf, TcpListener, TcpStream},
    sync::mpsc,
};

use super::{descriptor, Result};

const EVERY: Duration = Duration::from_millis(100);
const HANDSHAKE: Duration = Duration::from_secs(10);
/// The readers take turns with these filters, as the modules of a computer ask for
/// different facts.
const FILTERS: [Option<&[&str]>; 4] = [
    None,
    Some(&["rate."]),
    Some(&["model.", "capability."]),
    None,
];
/// When to print the memory in use, in seconds after the start.
const CHECKPOINTS: [u64; 3] = [60, 180, 600];

/// Resident memory at one instant, in KiB.
#[derive(Clone, Copy, Default)]
struct Memory {
    total: u64,
    anonymous: u64,
    file: u64,
}

impl Memory {
    /// The memory now, and the most that the kernel ever saw.
    fn of(process: u32) -> Result<(Self, u64)> {
        let status = fs::read_to_string(format!("/proc/{process}/status"))?;
        let field = |name: &str| {
            let line = status.lines().find_map(|line| line.strip_prefix(name))?;
            line.split_whitespace().next()?.parse().ok()
        };
        let missing = "the program ended, or this system names no resident memory";
        let now = Self {
            total: field("VmRSS:").ok_or(missing)?,
            anonymous: field("RssAnon:").ok_or(missing)?,
            // On some disks the index of a database log counts as shared memory.
            file: field("RssFile:").ok_or(missing)? + field("RssShmem:").unwrap_or(0),
        };
        Ok((now, field("VmHWM:").ok_or(missing)?))
    }

    /// The larger one as a whole, so that its three numbers add up.
    fn most(self, other: Self) -> Self {
        if other.total > self.total {
            other
        } else {
            self
        }
    }
}

fn mib(kib: u64) -> f64 {
    kib as f64 / 1024.0
}

impl fmt::Display for Memory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (total, anonymous) = (mib(self.total), mib(self.anonymous));
        let file = mib(self.file);
        write!(
            f,
            "{total:6.1} MiB (anonymous {anonymous:6.1}, file {file:5.1})"
        )
    }
}

/// Follows the program's log for the step that its update thread began last.
struct Steps {
    folder: PathBuf,
    log: Option<File>,
    unread: String,
    current: String,
}

impl Steps {
    fn read(&mut self) -> Result<&str> {
        if self.log.is_none() {
            let found = fs::read_dir(&self.folder).into_iter().flatten().flatten();
            let first = found
                .map(|entry| entry.path())
                .filter(|path| path.is_file())
                .min();
            self.log = first.map(File::open).transpose()?;
        }
        if let Some(log) = &mut self.log {
            let mut bytes = Vec::new();
            log.read_to_end(&mut bytes)?;
            self.unread.push_str(&String::from_utf8_lossy(&bytes));
        }
        while let Some(end) = self.unread.find('\n') {
            let line: String = self.unread.drain(..=end).collect();
            if let Some((_, step)) = line.trim_end().split_once("step=") {
                // One phase for all files of a kind.
                let kind = ["v1/releases/", "v1/history/days/", "v1/snapshots/"]
                    .into_iter()
                    .find(|kind| step.trim_matches('"').starts_with(kind));
                self.current = kind.unwrap_or(step).trim_matches('"').to_owned();
            }
        }
        Ok(&self.current)
    }
}

/// One module that wants the whole list. It asks for the status, and then for one page
/// after the other. All of them ask at the same time, so the program answers on several
/// threads.
struct Reader {
    filter: Option<&'static [&'static str]>,
    /// The catalog that it has, or is reading.
    content: Option<(u64, bool)>,
    asked: Option<Instant>,
    wants_status: bool,
    pages: usize,
    bytes: usize,
}

impl Reader {
    fn call(&self, page_token: Option<&str>) -> Value {
        let mut arguments = json!({"paged": true});
        if let Some(filter) = self.filter {
            arguments["fact_prefixes"] = json!(filter);
        }
        if let Some(token) = page_token {
            arguments["page_token"] = token.into();
        }
        json!({"name": TOOL_GET, "arguments": arguments})
    }
}

struct Wire {
    out: OwnedWriteHalf,
    next: u64,
}

impl Wire {
    async fn send(
        &mut self,
        kind: FrameType,
        channel: u16,
        correlation: u64,
        body: &impl Serialize,
    ) -> Result<()> {
        let flags = Flags::new(false, Priority::Passive, false);
        let body = serde_json::to_vec(body)?;
        let epoch = u32::from(channel != 0);
        let frame = Frame::build(kind, flags, channel, epoch, correlation, body)
            .map_err(|error| format!("{error:?}"))?;
        Ok(write_frame(&mut self.out, &frame).await?)
    }

    async fn request(&mut self, channel: u16, body: &impl Serialize) -> Result<()> {
        self.next += 1;
        self.send(FrameType::Request, channel, self.next, body)
            .await
    }
}

/// Accept the program as the daemon does. Its message bus client gets no answer.
async fn accept(
    listener: TcpListener,
    info: &ConnectionInfo,
    data_dir: &Path,
) -> Result<TcpStream> {
    let (mut wire, _) = tokio::time::timeout(HANDSHAKE, listener.accept()).await??;
    authenticate_server(
        &mut wire,
        &info.key,
        &info.daemon_id,
        &info.daemon_ver,
        HANDSHAKE,
    )
    .await?;
    let hello = read_frame(&mut wire)
        .await?
        .ok_or("the program sent no greeting")?;
    let ack = ModuleHelloAckBody {
        negotiated_ver: PROTOCOL_VERSION,
        subc_ops: Vec::new(),
        subc_capabilities: Vec::new(),
        storage: Some(serde_json::to_value(descriptor(
            &data_dir.join("store.db"),
            "default".into(),
        )?)?),
        machine_id: None,
        resume_token: None,
    };
    let flags = Flags::new(false, Priority::Passive, false);
    let body = serde_json::to_vec(&ack)?;
    let ack = Frame::build(FrameType::HelloAck, flags, 0, 0, hello.header.corr, body)
        .map_err(|error| format!("{error:?}"))?;
    write_frame(&mut wire, &ack).await?;
    tokio::spawn(async move { while listener.accept().await.is_ok() {} });
    Ok(wire)
}

/// Run a first start for `seconds` and print where the memory goes.
pub(super) async fn measure(
    program: &Path,
    data_dir: &Path,
    seconds: u64,
    readers: u16,
) -> Result<()> {
    if fs::read_dir(data_dir)?.next().is_some() {
        return Err("a first start needs an empty data directory".into());
    }
    let data_dir = &data_dir.canonicalize()?;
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
        daemon_ver: "1".into(),
    };
    let connection = data_dir.join("connection.json");
    write_atomic(&connection, &info)?;
    let started = Instant::now();
    let mut program = tokio::process::Command::new(program)
        .arg("--subc")
        .arg(&connection)
        .env("HOME", data_dir)
        .env("XDG_DATA_HOME", data_dir.join("data"))
        .env("XDG_CONFIG_HOME", data_dir.join("config"))
        .env("XDG_STATE_HOME", data_dir.join("state"))
        .env("SUBC_CONNECTION_FILE", &connection)
        .env("SUBC_MODULE_ID", MODULE_ID)
        .env("CK_LOG", "debug")
        .kill_on_drop(true)
        .spawn()?;
    let process = program.id().ok_or("the program did not start")?;
    let (mut from_program, out) = accept(listener, &info, data_dir).await?.into_split();
    let mut wire = Wire { out, next: 0 };
    let (received, mut frames) = mpsc::channel(4);
    tokio::spawn(async move {
        while let Ok(Some(frame)) = read_frame(&mut from_program).await {
            if received.send(frame).await.is_err() {
                break;
            }
        }
    });

    let mut readers: Vec<_> = (0..readers)
        .map(|number| Reader {
            filter: FILTERS[usize::from(number) % FILTERS.len()],
            content: None,
            asked: None,
            wants_status: false,
            pages: 0,
            bytes: 0,
        })
        .collect();
    for channel in 1..=readers.len() as u16 {
        let bind = ModuleControlRequest::RouteBind {
            route_channel: channel,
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
        wire.request(0, &bind).await?;
    }

    let mut steps = Steps {
        folder: data_dir.join("data/cortexkit/fusiform/logs"),
        log: None,
        unread: String::new(),
        current: String::new(),
    };
    // Phases in the order they began, each with its highest memory and its length.
    let mut order: Vec<(String, Memory, Duration)> = Vec::new();
    let mut known = HashMap::new();
    let mut highest = Memory::default();
    let (mut models, mut history) = (None, None);
    let (mut slowest_page, mut slowest_health) = (Duration::ZERO, Duration::ZERO);
    let mut health_asked: Option<(u64, Instant)> = None;
    let mut content = None;
    let mut checkpoints = CHECKPOINTS.into_iter().peekable();
    let mut summary = String::new();
    let mut ticks = tokio::time::interval(EVERY);
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut before = started;
    loop {
        let frame = tokio::select! {
            biased;
            _ = ticks.tick() => None,
            frame = frames.recv() => Some(frame.ok_or("the program closed the connection")?),
        };
        let elapsed = started.elapsed();
        let at = elapsed.as_secs_f64();
        if let Some(frame) = frame {
            let channel = frame.header.channel;
            if channel == 0 {
                let Some((_, asked)) =
                    health_asked.take_if(|(correlation, _)| *correlation == frame.header.corr)
                else {
                    continue;
                };
                slowest_health = slowest_health.max(asked.elapsed());
                let health: Value = serde_json::from_slice(&frame.body)?;
                let release = health["metrics"]["store_applied_release"].as_u64();
                let detail = health["detail"].as_str().unwrap_or_default();
                let complete = !detail.contains("price history is still loading");
                content = release.map(|release| (release, complete));
                let (memory, _) = Memory::of(process)?;
                if content.is_some() && models.is_none() {
                    models = Some(elapsed);
                    println!("{at:7.1} s  first models, {memory}");
                }
                if content.is_some() && complete && history.is_none() {
                    history = Some(elapsed);
                    println!("{at:7.1} s  history, {memory}");
                }
                continue;
            }
            #[derive(Deserialize)]
            struct Page {
                next_page_token: Option<String>,
            }
            let number = usize::from(channel) - 1;
            let reader = &mut readers[number];
            let asked = reader.asked.take().ok_or("an answer without a question")?;
            slowest_page = slowest_page.max(asked.elapsed());
            if frame.header.ty == FrameType::Error {
                let error: Value = serde_json::from_slice(&frame.body)?;
                if error["code"] != CODE_CATALOG_CHANGED && error["code"] != "unavailable" {
                    return Err(format!("catalog.get: {error}").into());
                }
                reader.content = None;
                continue;
            }
            let token = if std::mem::take(&mut reader.wants_status) {
                None
            } else {
                reader.pages += 1;
                reader.bytes += frame.body.len();
                serde_json::from_slice::<Page>(&frame.body)?.next_page_token
            };
            if reader.pages == 0 || token.is_some() {
                reader.asked = Some(Instant::now());
                let call = reader.call(token.as_deref());
                wire.request(channel, &call).await?;
            } else {
                let (pages, bytes) = (reader.pages, reader.bytes);
                println!("{at:7.1} s  reader {channel} has the list: {pages} pages, {bytes} bytes");
            }
            continue;
        }

        let (memory, kernel_highest) = Memory::of(process)?;
        highest = highest.most(memory);
        let stage = match (models, history) {
            (None, _) => "to first models",
            (_, None) => "to history",
            _ => "after",
        };
        let name = format!("{stage}: {}", steps.read()?);
        let index = *known.entry(name.clone()).or_insert_with(|| {
            order.push((name, Memory::default(), Duration::ZERO));
            order.len() - 1
        });
        order[index].1 = order[index].1.most(memory);
        order[index].2 += before.elapsed();
        before = Instant::now();
        while let Some(at) = checkpoints.next_if(|at| elapsed.as_secs() >= *at) {
            writeln!(summary, "At {at:4} s:  {memory}")?;
            println!("{at:7.1} s  {memory}");
        }
        if elapsed.as_secs() >= seconds {
            writeln!(summary, "At the end: {memory}")?;
            writeln!(
                summary,
                "Highest:    {highest}; the kernel saw {:.1} MiB",
                mib(kernel_highest)
            )?;
            break;
        }
        if health_asked.is_none() {
            wire.request(0, &ModuleControlRequest::HealthCheck {})
                .await?;
            health_asked = Some((wire.next, Instant::now()));
        }
        for (channel, reader) in (1..).zip(&mut readers) {
            if content.is_some() && reader.asked.is_none() && reader.content != content {
                reader.content = content;
                (reader.pages, reader.bytes) = (0, 0);
                reader.asked = Some(Instant::now());
                reader.wants_status = true;
                wire.request(channel, &json!({"name": TOOL_STATUS})).await?;
            }
        }
    }
    program.kill().await?;

    println!("\nHighest memory by phase, and how long the phase took:");
    for (name, memory, time) in order {
        println!("{memory}  {:6.1} s  {name}", time.as_secs_f64());
    }
    let seconds = |time: Option<Duration>| {
        time.map_or_else(
            || "not reached".into(),
            |time| format!("{:.1} s", time.as_secs_f64()),
        )
    };
    println!("\n{}", summary.trim_end());
    println!(
        "First models after {}, history after {}; slowest page {} ms, slowest health answer {:.1} ms",
        seconds(models),
        seconds(history),
        slowest_page.as_millis(),
        slowest_health.as_secs_f64() * 1000.0
    );
    Ok(())
}
