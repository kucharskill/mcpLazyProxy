mod endpoint;

use crate::{Config, Proxy, backend, cache, config::group_environment, logging::Log, termination};
use serde_json::{Value, json};
use std::{
    env,
    fs::{self, File, OpenOptions, TryLockError},
    io,
    path::PathBuf,
    time::Duration,
};
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader},
    sync::{mpsc, oneshot},
    task::{JoinHandle, JoinSet},
    time::{Instant, sleep, timeout, timeout_at},
};

pub type ClientId = u64;
pub const LOCAL: ClientId = 0;
const MAX_CLIENTS: usize = 32;
const IO_TIMEOUT: Duration = Duration::from_secs(5);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_LINE: usize = 16 * 1024 * 1024;
const QUEUE_SIZE: usize = 8;

pub enum Event {
    Open(ClientId, mpsc::Sender<Value>),
    Message(ClientId, Value),
    Close(ClientId),
    ListenerFailed(io::Error),
}

pub enum Shutdown {
    Immediate,
    OwnerEof,
}

// Keeping the partial line in this struct makes reads safe to cancel in select!.
pub struct Lines<R> {
    reader: R,
    line: Vec<u8>,
}

impl<R: AsyncBufRead + Unpin> Lines<R> {
    pub fn new(reader: R) -> Self {
        Self {
            reader,
            line: Vec::new(),
        }
    }

    pub async fn next(&mut self) -> io::Result<Option<String>> {
        loop {
            let chunk = self.reader.fill_buf().await?;
            if chunk.is_empty() && self.line.is_empty() {
                return Ok(None);
            }
            let newline = chunk.iter().position(|b| *b == b'\n');
            let len = newline.map_or(chunk.len(), |index| index + 1);
            if self.line.len() + len > MAX_LINE {
                return Err(io::Error::other("MCP message exceeds 16 MiB"));
            }
            self.line.extend_from_slice(&chunk[..len]);
            self.reader.consume(len);
            if newline.is_some() || len == 0 {
                let mut line = std::mem::take(&mut self.line);
                if line.last() == Some(&b'\n') {
                    line.pop();
                }
                if line.last() == Some(&b'\r') {
                    line.pop();
                }
                return String::from_utf8(line).map(Some).map_err(io::Error::other);
            }
        }
    }

    async fn json(&mut self) -> io::Result<Option<Value>> {
        self.next()
            .await?
            .map(|line| serde_json::from_str(&line).map_err(io::Error::from))
            .transpose()
    }
}

async fn write(output: &mut (impl AsyncWrite + Unpin), message: &Value) -> io::Result<()> {
    let mut line = serde_json::to_vec(message)?;
    line.push(b'\n');
    if line.len() > MAX_LINE {
        return Err(io::Error::other("MCP message exceeds 16 MiB"));
    }
    timeout(IO_TIMEOUT, async {
        output.write_all(&line).await?;
        output.flush().await
    })
    .await?
}

struct Group {
    path: PathBuf,
    address: endpoint::Address,
    private: bool,
    profile: String,
}

impl Group {
    fn new(config: &Config) -> io::Result<Self> {
        let directory = endpoint::runtime_dir()?;
        let cache_dir = std::path::absolute(&config.cache_dir)?;
        let private = config.group.is_none();
        let name = match &config.group {
            Some(name) => json!(["named", name]),
            None => json!([
                "private",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_err(io::Error::other)?
                    .as_nanos()
            ]),
        };
        // Cache identity can tolerate launcher noise. Group identity must preserve the
        // backend executable, package-manager configuration, credentials and policy.
        let profile = if private {
            String::new()
        } else {
            let vars = group_environment();
            let vars: Vec<_> = vars
                .iter()
                .map(|(k, v)| (k.as_encoded_bytes(), v.as_encoded_bytes()))
                .collect();
            let command: Vec<_> = config
                .command
                .iter()
                .map(|s| s.as_encoded_bytes())
                .collect();
            cache::hash(&json!([
                command,
                vars,
                env::current_dir()?.as_os_str().as_encoded_bytes(),
                config.ttl.as_millis(),
                config.idle.as_millis(),
                config.shutdown.as_millis(),
                config.response_timeout.as_millis()
            ]))
        };
        let key = cache::hash(&json!([directory, cache_dir, name, profile]));
        Ok(Self {
            path: directory.join(format!("{key}.lock")),
            address: endpoint::Address::new(&directory, &key),
            private,
            profile,
        })
    }

    fn elect(&self) -> io::Result<Option<File>> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&self.path)?;
        match file.try_lock() {
            Ok(()) => Ok(Some(file)),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(e)) => Err(e),
        }
    }

    async fn connect(&self, config: &Config, log: Option<&Log>) -> io::Result<Link> {
        let deadline = Instant::now() + CONNECT_TIMEOUT;
        loop {
            if let Some(lock) = self.elect()? {
                let listener = self.address.listen()?;
                let (client_tx, client_rx) = mpsc::channel(32);
                let (events_tx, events_rx) = mpsc::channel(256);
                let (out, responses) = mpsc::channel(QUEUE_SIZE);
                let (stop, shutdown) = oneshot::channel();
                client_tx
                    .send(Event::Open(LOCAL, out))
                    .await
                    .map_err(io::Error::other)?;
                let (stop_listener, listener_shutdown) = oneshot::channel();
                let listener_task = tokio::spawn(accept(
                    listener,
                    client_tx.clone(),
                    (!self.private).then(|| self.profile.clone()),
                    listener_shutdown,
                ));
                let config = config.clone();
                let log = log.and_then(|log| Log::at(log.path.clone()).ok());
                let task = tokio::spawn(async move {
                    let result =
                        Proxy::run(config, events_tx, events_rx, client_rx, shutdown, log).await;
                    let _ = stop_listener.send(result.as_ref().ok().copied().flatten());
                    let _ = listener_task.await;
                    drop(lock);
                    result.map(|_| ())
                });
                return Ok(Link {
                    responses,
                    channel: Channel::Local {
                        client_tx,
                        stop,
                        task,
                    },
                });
            }

            match timeout(
                deadline.saturating_duration_since(Instant::now()),
                self.address.connect(),
            )
            .await
            {
                Ok(Ok(stream)) => match Link::remote(stream, &self.profile).await {
                    Err(e)
                        if matches!(
                            e.kind(),
                            io::ErrorKind::ConnectionReset
                                | io::ErrorKind::BrokenPipe
                                | io::ErrorKind::UnexpectedEof
                        ) => {}
                    result => return result,
                },
                Ok(Err(e))
                    if matches!(
                        e.kind(),
                        io::ErrorKind::NotFound
                            | io::ErrorKind::ConnectionRefused
                            | io::ErrorKind::WouldBlock
                    ) => {}
                Ok(Err(e)) => return Err(e),
                Err(_) => break,
            }
            if Instant::now() >= deadline {
                break;
            }
            sleep(Duration::from_millis(50)).await;
        }
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "MCP group owner did not open its IPC endpoint",
        ))
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        if self.private {
            let _ = fs::remove_file(&self.path);
        }
    }
}

async fn accept(
    mut listener: endpoint::Listener,
    events: mpsc::Sender<Event>,
    profile: Option<String>,
    mut shutdown: oneshot::Receiver<Option<Instant>>,
) {
    let mut tasks = JoinSet::new();
    let mut id = LOCAL;
    let flush_deadline = loop {
        tokio::select! {
            deadline = &mut shutdown => break deadline.ok().flatten(),
            result = listener.accept(), if tasks.len() < MAX_CLIENTS - 1 => {
                match result {
                    Ok(stream) => {
                        id += 1;
                        tasks.spawn(peer(stream, events.clone(), id, profile.clone()));
                    }
                    Err(error) => {
                        let _ = events.send(Event::ListenerFailed(error)).await;
                        break None;
                    }
                }
            }
            _ = tasks.join_next(), if !tasks.is_empty() => (),
        }
    };
    drop(listener);
    if let Some(deadline) = flush_deadline {
        // The proxy has dropped its senders. Let peers flush already queued replies.
        let _ = timeout_at(deadline.min(Instant::now() + IO_TIMEOUT), async {
            while tasks.join_next().await.is_some() {}
        })
        .await;
    }
    tasks.shutdown().await;
}

async fn peer(
    stream: impl AsyncRead + AsyncWrite + Unpin,
    events: mpsc::Sender<Event>,
    id: ClientId,
    profile: Option<String>,
) {
    let (reader, mut writer) = tokio::io::split(stream);
    let mut reader = Lines::new(BufReader::new(reader));
    let Ok(Ok(Some(hello))) = timeout(IO_TIMEOUT, reader.json()).await else {
        return;
    };
    if profile.is_none_or(|profile| hello != Value::String(profile)) {
        let _ = write(&mut writer, &Value::Bool(false)).await;
        return;
    }
    let (out, mut replies) = mpsc::channel(QUEUE_SIZE);
    if events.send(Event::Open(id, out)).await.is_err() {
        return;
    }
    if write(&mut writer, &Value::Bool(true)).await.is_ok() {
        tokio::select! {
            _ = async { while let Ok(Some(message)) = reader.json().await {
                if events.send(Event::Message(id, message)).await.is_err() {
                    // Finish any queued writes before closing the peer.
                    std::future::pending::<()>().await;
                }
            } } => (),
            _ = async { while let Some(message) = replies.recv().await {
                if write(&mut writer, &message).await.is_err() { break; }
            } } => (),
        }
    }
    let _ = events.send(Event::Close(id)).await;
}

enum Channel {
    Local {
        client_tx: mpsc::Sender<Event>,
        stop: oneshot::Sender<Shutdown>,
        task: JoinHandle<io::Result<()>>,
    },
    Remote {
        messages: mpsc::Sender<Value>,
        task: JoinHandle<()>,
    },
}

struct Link {
    responses: mpsc::Receiver<Value>,
    channel: Channel,
}

impl Link {
    async fn remote(stream: endpoint::Client, profile: &str) -> io::Result<Self> {
        let (reader, mut writer) = tokio::io::split(stream);
        let mut reader = Lines::new(BufReader::new(reader));
        write(&mut writer, &json!(profile)).await?;
        match timeout(IO_TIMEOUT, reader.json()).await?? {
            Some(Value::Bool(true)) => (),
            Some(Value::Bool(false)) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "MCP group configuration differs from the owner's (command, environment, cwd or timeouts)",
                ));
            }
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::ConnectionReset,
                    "MCP owner left during IPC handshake",
                ));
            }
        }
        let (messages, mut requests) = mpsc::channel(QUEUE_SIZE);
        let (out, responses) = mpsc::channel(QUEUE_SIZE);
        let task = tokio::spawn(async move {
            tokio::select! {
                _ = async { while let Ok(Some(message)) = reader.json().await {
                    if out.send(message).await.is_err() { break; }
                } } => (),
                _ = async { while let Some(message) = requests.recv().await {
                    if write(&mut writer, &message).await.is_err() { break; }
                } } => (),
            }
        });
        Ok(Self {
            responses,
            channel: Channel::Remote { messages, task },
        })
    }

    async fn send(&self, message: Value) -> io::Result<()> {
        match &self.channel {
            Channel::Local { client_tx, .. } => client_tx
                .send(Event::Message(LOCAL, message))
                .await
                .map_err(io::Error::other),
            Channel::Remote { messages, .. } => {
                messages.send(message).await.map_err(io::Error::other)
            }
        }
    }

    async fn close(self, shutdown: Shutdown) -> io::Result<()> {
        match self.channel {
            Channel::Local { stop, task, .. } => {
                let _ = stop.send(shutdown);
                task.await?
            }
            Channel::Remote { task, .. } => {
                task.abort();
                let _ = task.await;
                Ok(())
            }
        }
    }
}

struct Frontend {
    input: Lines<BufReader<tokio::io::Stdin>>,
    output: tokio::io::Stdout,
    pending: std::collections::HashMap<String, Value>,
    negotiation: Option<(Value, Value)>,
    initialized: bool,
    log: Option<Log>,
}

enum Input {
    Message(Value),
    Invalid,
}

impl Frontend {
    fn record(&mut self, kind: &str, data: &Value) {
        if self
            .log
            .as_mut()
            .is_some_and(|log| log.record(kind, data).is_err())
        {
            self.log = None;
        }
    }

    async fn write(&mut self, message: &Value) -> io::Result<()> {
        if self.log.is_some() {
            self.record(
                "stdio",
                &json!({"direction":"proxy-to-client","line":message.to_string()}),
            );
        }
        write(&mut self.output, message).await
    }

    async fn next(&mut self) -> io::Result<Option<Input>> {
        while let Some(line) = self.input.next().await? {
            if self.log.is_some() {
                self.record("stdio", &json!({"direction":"client-to-proxy","line":line}));
            }
            if line.trim().is_empty() {
                continue;
            }
            if let Ok(message) = serde_json::from_str::<Value>(&line)
                && message.is_object()
                && message["jsonrpc"] == "2.0"
            {
                return Ok(Some(Input::Message(message)));
            }
            return Ok(Some(Input::Invalid));
        }
        Ok(None)
    }

    async fn invalid_input(&mut self) -> io::Result<()> {
        self.write(&rpc_error(
            Value::Null,
            -32700,
            "Expected a JSON-RPC 2.0 object",
        ))
        .await
    }

    async fn forward(&mut self, link: &Link, message: Value) -> io::Result<()> {
        if let Some(method) = message["method"].as_str() {
            if let Some(id) = message.get("id") {
                if self.pending.contains_key(&id.to_string()) || self.pending.len() >= 256 {
                    return self
                        .write(&rpc_error(
                            id.clone(),
                            -32000,
                            "Duplicate or too many outstanding MCP requests",
                        ))
                        .await;
                }
                self.pending.insert(
                    id.to_string(),
                    if matches!(method, "initialize" | "server/discover") {
                        message.clone()
                    } else {
                        json!({"id": id})
                    },
                );
            } else if method == "notifications/cancelled" {
                self.pending
                    .remove(&message["params"]["requestId"].to_string());
            } else if method == "notifications/initialized" {
                self.initialized = true;
            }
        }
        link.send(message).await
    }

    async fn receive(&mut self, message: Value) -> io::Result<()> {
        if message.get("method").is_none()
            && let Some(request) = self.pending.remove(&message["id"].to_string())
            && let Some(result) = message.get("result")
            && matches!(
                request["method"].as_str(),
                Some("initialize" | "server/discover")
            )
        {
            self.negotiation = Some((request, version(result)));
        }
        self.write(&message).await
    }

    async fn lost(&mut self) -> io::Result<()> {
        for (_, pending) in std::mem::take(&mut self.pending) {
            self.write(&rpc_error(
                pending["id"].clone(),
                -32000,
                "MCP group owner disconnected; request outcome may be unknown; no automatic retry",
            ))
            .await?;
        }
        Ok(())
    }

    async fn resume(&self, link: &mut Link) -> io::Result<()> {
        let Some((mut request, expected)) = self.negotiation.clone() else {
            return Ok(());
        };
        let legacy = request["method"] == "initialize";
        request["id"] = json!("lazy-resume");
        link.send(request).await?;
        loop {
            match link.responses.recv().await {
                Some(response)
                    if response["id"] == "lazy-resume"
                        && response.get("result").is_some()
                        && version(&response["result"]) == expected =>
                {
                    break;
                }
                Some(response) if response["id"] == "lazy-resume" => {
                    return Err(io::Error::other(
                        "MCP group could not restore initialization",
                    ));
                }
                Some(_) => (),
                None => {
                    return Err(io::Error::other(
                        "MCP group owner disconnected during initialization",
                    ));
                }
            }
        }
        if legacy && self.initialized {
            link.send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}))
                .await?;
        }
        Ok(())
    }
}

fn version(result: &Value) -> Value {
    let mut versions = result["supportedVersions"].clone();
    if let Some(list) = versions.as_array_mut() {
        list.sort_by(|a, b| a.as_str().cmp(&b.as_str()));
    }
    json!([result["protocolVersion"], versions])
}

pub fn rpc_error(id: Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}

pub async fn run(config: Config) -> io::Result<()> {
    let group = Group::new(&config)?;
    let (parent, mut parent_events) = mpsc::channel(1);
    backend::watch_parent(parent.clone())?;
    let interrupt = termination();
    tokio::pin!(interrupt);
    let mut frontend = Frontend {
        input: Lines::new(BufReader::new(tokio::io::stdin())),
        output: tokio::io::stdout(),
        pending: std::collections::HashMap::new(),
        negotiation: None,
        initialized: false,
        log: Log::open().ok(),
    };
    if let Some(log) = &mut frontend.log {
        let _ = log.start(&config);
    }
    let mut link = None;
    let mut shutdown = Shutdown::Immediate;
    let result = async {
        link = Some(tokio::select! {
            _ = &mut interrupt => return Ok(()),
            _ = parent_events.recv() => return Ok(()),
            result = group.connect(&config, frontend.log.as_ref()) => result?,
        });
        loop {
            if let Some(active) = &mut link {
                tokio::select! {
                    _ = &mut interrupt => break,
                    _ = parent_events.recv() => break,
                    incoming = frontend.next() => {
                        match incoming? {
                            Some(Input::Message(message)) => if frontend.forward(active, message).await.is_ok() { continue; },
                            Some(Input::Invalid) => { frontend.invalid_input().await?; continue; }
                            None => {
                                shutdown = Shutdown::OwnerEof;
                                break;
                            }
                        }
                    }
                    response = active.responses.recv() => {
                        if let Some(message) = response {
                            frontend.receive(message).await?;
                            continue;
                        }
                    }
                }
                let closed = link.take().unwrap();
                let local = matches!(closed.channel, Channel::Local { .. });
                closed.close(Shutdown::Immediate).await?;
                if local { break; }
                frontend.lost().await?;
            } else {
                // Re-elect on demand. Only the handshake is replayed after a disconnect.
                let message = tokio::select! {
                    _ = &mut interrupt => break,
                    _ = parent_events.recv() => break,
                    incoming = frontend.next() => match incoming? {
                        Some(Input::Message(message)) => message,
                        Some(Input::Invalid) => { frontend.invalid_input().await?; continue; }
                        None => break,
                    },
                };
                if message["method"] == "ping" && let Some(id) = message.get("id") {
                    frontend.write(&json!({"jsonrpc":"2.0","id":id,"result":{}})).await?;
                    continue;
                }
                let connected = tokio::select! {
                    _ = &mut interrupt => break,
                    _ = parent_events.recv() => break,
                    result = group.connect(&config, frontend.log.as_ref()) => result,
                };
                match connected {
                    Ok(mut next) => {
                        let resumed = if matches!(message["method"].as_str(), Some("initialize" | "server/discover")) {
                            Ok(())
                        } else {
                            tokio::select! {
                                _ = &mut interrupt => { next.close(Shutdown::Immediate).await?; break; }
                                _ = parent_events.recv() => { next.close(Shutdown::Immediate).await?; break; }
                                result = timeout(Duration::from_secs(125), frontend.resume(&mut next)) => match result {
                                    Ok(result) => result,
                                    Err(e) => Err(e.into()),
                                }
                            }
                        };
                        if let Err(e) = resumed {
                            next.close(Shutdown::Immediate).await?;
                            if let Some(id) = message.get("id") {
                                frontend.write(&rpc_error(id.clone(), -32000, &e.to_string())).await?;
                            }
                            continue;
                        }
                        link = Some(next);
                        let next = link.as_ref().unwrap();
                        if frontend.forward(next, message).await.is_err() {
                            link.take().unwrap().close(Shutdown::Immediate).await?;
                            frontend.lost().await?;
                        }
                    }
                    Err(e) => if let Some(id) = message.get("id") {
                        frontend.write(&rpc_error(id.clone(), -32000, &e.to_string())).await?;
                    },
                }
            }
        }
        Ok(())
    }.await;
    let result = if let Some(link) = link {
        let owner_eof = matches!(shutdown, Shutdown::OwnerEof);
        let closed = tokio::select! {
            result = link.close(shutdown) => result,
            _ = &mut interrupt, if owner_eof => Ok(()),
            _ = parent_events.recv(), if owner_eof => Ok(()),
        };
        result.and(closed)
    } else {
        result
    };
    frontend.record(
        "proxy_exited",
        &json!({"error":result.as_ref().err().map(|e|e.to_string())}),
    );
    result
}
