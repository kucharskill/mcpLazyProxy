#![cfg_attr(windows, windows_subsystem = "windows")]

mod backend;
mod cache;
mod config;
mod diagnostics;
mod group;
mod install_cleanup;
mod logging;
mod process_status;
#[cfg(windows)]
mod update;

use backend::{Backend, Event};
use cache::{Cache, cacheable, discovery};
use config::Config;
use group::{ClientId, LOCAL, rpc_error};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    io,
    time::{Duration, SystemTime},
};
use tokio::{
    sync::{mpsc, oneshot},
    time::{Instant, interval},
};

const INITIALIZE_TIMEOUT: Duration = Duration::from_secs(120);
const GROUP_DRAIN_TIMEOUT: Duration = Duration::from_secs(60);

struct CacheWait {
    client: ClientId,
    message: Value,
    started: Instant,
}
struct Pending {
    client: ClientId,
    id: Value,
    method: String,
    tool: Option<String>,
    cache_key: String,
    started: Instant,
    first_tools_page: bool,
    progress: Option<Value>,
}
struct LastUse {
    at: SystemTime,
    method: String,
    tool: Option<String>,
}

struct Proxy {
    config: Config,
    cache: Cache,
    cache_fills: HashMap<String, std::fs::File>,
    cache_waiters: Vec<CacheWait>,
    backend: Option<Backend>,
    operational: bool,
    events: mpsc::Sender<Event>,
    generation: u64,
    sequence: u64,
    initialize: Value,
    initialized: bool,
    backend_initialized: bool,
    shared_init: Option<Value>,
    init_followers: Vec<(ClientId, Value)>,
    modern_discovered: bool,
    handshake: Option<(String, Instant)>,
    queue: Vec<(ClientId, Value)>,
    pending: HashMap<String, Pending>,
    server_pending: HashMap<String, (ClientId, Instant)>,
    expires: Instant,
    sleep_override: Option<Instant>,
    last_use: Option<LastUse>,
    backend_has_tools: Option<bool>,
    clients: HashMap<ClientId, mpsc::Sender<Value>>,
    ready_clients: HashSet<ClientId>,
    diagnostics: Option<diagnostics::Control>,
    log: Option<logging::Log>,
}
impl Proxy {
    fn has_group_requests(&self) -> bool {
        self.pending.values().any(|request| request.client != LOCAL)
            || self
                .queue
                .iter()
                .any(|(client, message)| *client != LOCAL && message.get("id").is_some())
            || self
                .cache_waiters
                .iter()
                .any(|request| request.client != LOCAL)
            || self
                .init_followers
                .iter()
                .any(|(client, _)| *client != LOCAL)
    }

    async fn out(&mut self, message: &Value) -> io::Result<()> {
        self.out_to(LOCAL, message).await
    }

    async fn out_to(&mut self, client: ClientId, message: &Value) -> io::Result<()> {
        self.diagnostic_observe("client-out", message);
        if self
            .clients
            .get(&client)
            .is_some_and(|out| out.try_send(message.clone()).is_err())
        {
            self.clients.remove(&client);
        }
        Ok(())
    }
    async fn error(
        &mut self,
        client: ClientId,
        id: Value,
        code: i32,
        text: &str,
    ) -> io::Result<()> {
        self.out_to(client, &rpc_error(id, code, text)).await
    }
    fn record_backend_use(&mut self, method: &str, tool: Option<&str>) {
        if discovery(method) {
            return;
        }
        self.last_use = Some(LastUse {
            at: SystemTime::now(),
            method: method.chars().take(128).collect(),
            tool: tool.map(str::to_owned),
        });
        if self.sleep_override.is_none() {
            self.expires = self.expires.max(Instant::now() + self.config.idle);
            self.log_deadline(method);
        }
    }
    async fn start(&mut self, replay: bool) -> io::Result<()> {
        self.operational = false;
        self.backend_initialized = false;
        self.generation += 1;
        self.backend = Some(Backend::spawn(
            &self.config,
            self.generation,
            self.events.clone(),
        )?);
        self.log_event("backend_started", json!({"generation":self.generation,"backendPid":self.backend.as_ref().and_then(|b|b.child.id())}));
        self.expires = Instant::now();
        if replay && !self.initialize.is_null() {
            let id = format!("lazy-init-{}", self.generation);
            self.handshake = Some((id.clone(), Instant::now() + INITIALIZE_TIMEOUT));
            self.send(
                &json!({"jsonrpc":"2.0","id":id,"method":"initialize","params":self.initialize}),
            )
            .await?;
        }
        Ok(())
    }
    async fn send(&mut self, message: &Value) -> io::Result<()> {
        self.diagnostic_observe("backend-out", message);
        self.log_wire("proxy-to-backend", &serde_json::to_string(message)?);
        self.backend
            .as_mut()
            .ok_or_else(|| io::Error::other("backend unavailable"))?
            .send(message)
            .await
    }
    async fn dispatch(&mut self, client: ClientId, mut message: Value) -> io::Result<()> {
        let method = message["method"].as_str().unwrap_or("").to_owned();
        self.operational |= !discovery(&method);
        if let Some(id) = message.get("id").cloned() {
            self.sequence += 1;
            let wire = format!("lazy-request-{}", self.sequence);
            let cache_key = Cache::key(&method, &message["params"], &self.initialize);
            let progress = message
                .pointer_mut("/params/_meta/progressToken")
                .map(|token| std::mem::replace(token, json!(&wire)));
            let tool = if method == "tools/call" {
                message["params"]["name"]
                    .as_str()
                    .map(|name| name.chars().take(128).collect::<String>())
            } else {
                None
            };
            self.record_backend_use(&method, tool.as_deref());
            self.pending.insert(
                wire.clone(),
                Pending {
                    client,
                    id,
                    method: method.clone(),
                    tool,
                    cache_key,
                    started: Instant::now(),
                    first_tools_page: method == "tools/list"
                        && message["params"]["cursor"].is_null(),
                    progress,
                },
            );
            message["id"] = json!(wire);
        }
        self.send(&message).await
    }
    async fn client(&mut self, message: Value) -> io::Result<()> {
        self.client_request(LOCAL, message, None).await
    }
    async fn client_request(
        &mut self,
        client: ClientId,
        mut message: Value,
        waiting_since: Option<Instant>,
    ) -> io::Result<()> {
        if client == LOCAL
            && waiting_since.is_none()
            && self.diagnostic_input("client-in", &message)?
        {
            return Ok(());
        }
        let Some(method) = message["method"].as_str().map(str::to_owned) else {
            if let Some(id) = message.get("id")
                && self
                    .server_pending
                    .get(&id.to_string())
                    .is_some_and(|(owner, _)| *owner == client)
            {
                self.server_pending.remove(&id.to_string());
                if self.backend.is_some() {
                    self.send(&message).await?;
                }
            }
            return Ok(());
        };
        let Some(id) = message.get("id").cloned() else {
            if method == "notifications/roots/list_changed" {
                self.cache
                    .invalidate(&["resources_list-", "resources_templates_list-"]);
                if self.config.group.is_some() {
                    return Ok(());
                }
            }
            if method == "notifications/cancelled" {
                let request_id = &message["params"]["requestId"];
                if let Some(index) = self
                    .cache_waiters
                    .iter()
                    .position(|w| w.client == client && w.message["id"] == *request_id)
                {
                    let waiting = self.cache_waiters.remove(index);
                    if waiting.message["method"] == "initialize" {
                        self.initialize_failed("MCP initialization was cancelled")
                            .await?;
                    }
                } else if let Some(index) = self
                    .init_followers
                    .iter()
                    .position(|(c, id)| *c == client && *id == *request_id)
                {
                    self.init_followers.remove(index);
                } else if let Some(index) = self
                    .queue
                    .iter()
                    .position(|(c, m)| *c == client && m["id"] == *request_id)
                {
                    self.queue.remove(index);
                } else if let Some(wire) = self
                    .pending
                    .iter()
                    .find(|(_, p)| p.client == client && p.id == *request_id)
                    .map(|(wire, _)| wire.clone())
                {
                    self.cancel(wire, Some(message)).await?;
                }
                return Ok(());
            }
            if method == "notifications/initialized" {
                self.initialized = true;
                if self.backend.is_some() && self.handshake.is_none() && !self.backend_initialized {
                    self.send(&message).await?;
                    self.backend_initialized = true;
                }
            } else if self.backend.is_some() {
                self.send(&message).await?;
            }
            return Ok(());
        };
        if method == "ping" {
            return self
                .out_to(client, &json!({"jsonrpc":"2.0","id":id,"result":{}}))
                .await;
        }
        if self.config.group.is_some() {
            if matches!(
                method.as_str(),
                "resources/subscribe"
                    | "resources/unsubscribe"
                    | "subscriptions/listen"
                    | "logging/setLevel"
            ) {
                return self
                    .error(
                        client,
                        id,
                        -32601,
                        "Method is unavailable on a shared MCP backend",
                    )
                    .await;
            }
            if method == "server/discover" && !self.initialize.is_null() {
                return self
                    .error(client, id, -32601, "MCP group uses legacy initialization")
                    .await;
            }
            if method == "initialize" {
                if self.modern_discovered {
                    return self
                        .error(
                            client,
                            id,
                            -32600,
                            "MCP group already negotiated modern discovery",
                        )
                        .await;
                }
                let Some(params) = message["params"].as_object_mut() else {
                    return self
                        .error(client, id, -32602, "Expected initialize parameters")
                        .await;
                };
                // A shared backend cannot use capabilities tied to one client's session.
                params.insert("capabilities".into(), json!({}));
                if waiting_since.is_none() && !self.initialize.is_null() {
                    if message["params"]["protocolVersion"] != self.initialize["protocolVersion"] {
                        return self
                            .error(
                                client,
                                id,
                                -32600,
                                "MCP group uses a different legacy protocol version",
                            )
                            .await;
                    }
                    if let Some(result) = &self.shared_init {
                        self.ready_clients.insert(client);
                        return self
                            .out_to(client, &json!({"jsonrpc":"2.0","id":id,"result":result}))
                            .await;
                    }
                    if self.init_followers.len() >= 256 {
                        return self
                            .error(client, id, -32000, "Too many outstanding MCP requests")
                            .await;
                    }
                    self.init_followers.push((client, id));
                    return Ok(());
                }
            } else if method != "server/discover" && !self.ready_clients.contains(&client) {
                return self
                    .error(
                        client,
                        id,
                        -32002,
                        "Initialize or discover the shared MCP backend first",
                    )
                    .await;
            }
        }
        if method == "initialize" {
            let waiters = std::mem::take(&mut self.cache_waiters);
            for waiting in waiters {
                if waiting.message["method"] == "server/discover" {
                    self.error(
                        waiting.client,
                        waiting.message["id"].clone(),
                        -32000,
                        "MCP discovery superseded by legacy initialization",
                    )
                    .await?;
                } else {
                    self.cache_waiters.push(waiting);
                }
            }
            // A client may abandon slow modern discovery and fall back to legacy.
            // Negotiate legacy on a fresh process, not one already serving modern MCP.
            if !self.operational
                && self.pending.values().any(|p| p.method == "server/discover")
                && self.pending.values().all(|p| p.method == "server/discover")
            {
                self.fail("MCP discovery superseded by legacy initialization")
                    .await?;
            }
            self.initialize = message["params"].clone();
        }
        if method == "tools/call" && message["params"]["name"] == process_status::NAME {
            return self.process_status(client, id, &message["params"]).await;
        }
        if method == "tools/list" && self.backend_has_tools == Some(false) {
            return self.local_tools(client, id, &message["params"]).await;
        }
        let key = Cache::key(&method, &message["params"], &self.initialize);
        if self.backend.is_none() && cacheable(&method) {
            if let Some(mut result) = self.cache.get(&key) {
                eprintln!("mcp-lazy: cache hit {method}");
                self.log_event("cache_hit", json!({"method":method,"key":key}));
                return self
                    .reply_cached(client, id, &method, &message["params"], &mut result)
                    .await;
            }
            if waiting_since.is_none() {
                eprintln!("mcp-lazy: cache miss {method}");
                self.log_event("cache_miss", json!({"method":method,"key":key}));
            }
            let started = waiting_since.unwrap_or_else(Instant::now);
            if started.elapsed() < Duration::from_secs(30) {
                match self.cache.try_fill(&key) {
                    Ok(Some(guard)) => {
                        // The previous owner may have written between our read and lock attempt.
                        if let Some(mut result) = self.cache.get(&key) {
                            self.log_event("cache_hit", json!({"method":method,"key":key}));
                            return self
                                .reply_cached(client, id, &method, &message["params"], &mut result)
                                .await;
                        }
                        self.cache_fills.insert(key.clone(), guard);
                    }
                    Ok(None) => {
                        if self.cache_waiters.len() + self.pending.len() + self.queue.len() >= 256 {
                            return self
                                .error(client, id, -32000, "Too many outstanding MCP requests")
                                .await;
                        }
                        if waiting_since.is_none() {
                            self.log_event(
                                "cache_wait",
                                json!({"method":method,"key":key,"limitMs":30000}),
                            );
                        }
                        self.cache_waiters.push(CacheWait {
                            client,
                            message,
                            started,
                        });
                        return Ok(());
                    }
                    Err(_) => (), // Cache coordination errors must not break MCP.
                }
            } else {
                self.log_event("cache_wait_timeout", json!({"method":method,"key":key}));
            }
        }
        if self.pending.len() + self.queue.len() >= 256 {
            return self
                .error(client, id, -32000, "Too many outstanding MCP requests")
                .await;
        }
        if self.backend.is_none()
            && self
                .start(method != "initialize" && self.initialized)
                .await
                .is_err()
        {
            self.stop("start_failed").await;
            if method == "initialize" {
                self.initialize_failed("Could not start MCP backend")
                    .await?;
            }
            return self
                .error(
                    client,
                    id,
                    -32000,
                    "Could not start MCP backend; check executable and arguments",
                )
                .await;
        }
        if self.handshake.is_some() {
            self.queue.push((client, message));
            Ok(())
        } else {
            self.dispatch(client, message).await
        }
    }
    async fn reply_cached(
        &mut self,
        client: ClientId,
        id: Value,
        method: &str,
        params: &Value,
        result: &mut Value,
    ) -> io::Result<()> {
        self.with_process_tool(method, params["cursor"].is_null(), result);
        self.remember_handshake(client, method, result).await?;
        self.out_to(client, &json!({"jsonrpc":"2.0","id":id,"result":result}))
            .await
    }

    async fn remember_handshake(
        &mut self,
        client: ClientId,
        method: &str,
        result: &Value,
    ) -> io::Result<()> {
        if self.config.group.is_some() {
            if method == "initialize" {
                self.ready_clients.insert(client);
                self.shared_init = Some(result.clone());
                for (client, id) in std::mem::take(&mut self.init_followers) {
                    self.ready_clients.insert(client);
                    self.out_to(client, &json!({"jsonrpc":"2.0","id":id,"result":result}))
                        .await?;
                }
            } else if method == "server/discover" {
                self.ready_clients.insert(client);
                self.modern_discovered = true;
            }
        }
        Ok(())
    }

    async fn initialize_failed(&mut self, reason: &str) -> io::Result<()> {
        if self.config.group.is_some() && self.shared_init.is_none() {
            self.initialize = Value::Null;
            for (client, id) in std::mem::take(&mut self.init_followers) {
                self.error(client, id, -32000, reason).await?;
            }
        }
        Ok(())
    }

    async fn cancel(&mut self, wire: String, message: Option<Value>) -> io::Result<()> {
        if let Some(pending) = self.pending.remove(&wire) {
            self.cache_fills.remove(&pending.cache_key);
            self.log_event(
                "request_cancelled",
                json!({"method":pending.method,"id":pending.id}),
            );
            if pending.method == "initialize" {
                self.initialize_failed("MCP initialization was cancelled")
                    .await?;
            }
            if self.backend.is_some() {
                let mut message = message.unwrap_or_else(
                    || json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{}}),
                );
                message["params"]["requestId"] = json!(wire);
                self.send(&message).await?;
            }
        }
        Ok(())
    }

    async fn disconnect(&mut self, client: ClientId) -> io::Result<()> {
        self.clients.remove(&client);
        self.ready_clients.remove(&client);
        self.init_followers.retain(|(owner, _)| *owner != client);
        let waiting_init = self
            .cache_waiters
            .iter()
            .any(|w| w.client == client && w.message["method"] == "initialize");
        self.cache_waiters.retain(|w| w.client != client);
        if waiting_init {
            self.initialize_failed("Initializing client disconnected")
                .await?;
        }
        self.queue.retain(|(owner, _)| *owner != client);
        let pending: Vec<_> = self
            .pending
            .iter()
            .filter(|(_, pending)| pending.client == client)
            .map(|(wire, _)| wire.clone())
            .collect();
        for wire in pending {
            self.cancel(wire, None).await?;
        }
        Ok(())
    }

    async fn upstream(&mut self, mut message: Value) -> io::Result<()> {
        if self.diagnostic_input("backend-in", &message)? {
            return Ok(());
        }
        if message["method"] == "ping" && message.get("id").is_some() {
            return self
                .send(&json!({"jsonrpc":"2.0","id":message["id"],"result":{}}))
                .await;
        }
        if message.get("method").is_none() {
            if let Some(wire) = message["id"].as_str().map(str::to_owned) {
                if self.handshake.as_ref().is_some_and(|(id, _)| *id == wire) {
                    self.handshake = None;
                    if message.get("result").is_none() {
                        return self.fail("MCP backend initialization failed").await;
                    }
                    if let Some(expected) = &self.shared_init
                        && expected["protocolVersion"] != message["result"]["protocolVersion"]
                    {
                        return self
                            .fail("MCP backend changed its negotiated protocol version")
                            .await;
                    }
                    let key = Cache::key("initialize", &self.initialize, &self.initialize);
                    self.cache.put(&key, &message["result"]);
                    self.backend_has_tools =
                        Some(message["result"]["capabilities"]["tools"].is_object());
                    self.send(&json!({"jsonrpc":"2.0","method":"notifications/initialized"}))
                        .await?;
                    self.backend_initialized = true;
                    for (client, queued) in std::mem::take(&mut self.queue) {
                        self.dispatch(client, queued).await?;
                    }
                    return Ok(());
                }
                if let Some(pending) = self.pending.remove(&wire) {
                    self.record_backend_use(&pending.method, pending.tool.as_deref());
                    if cacheable(&pending.method)
                        && let Some(result) = message.get("result")
                    {
                        self.cache.put(&pending.cache_key, result);
                    }
                    self.cache_fills.remove(&pending.cache_key);
                    if let Some(result) = message.get_mut("result") {
                        self.with_process_tool(&pending.method, pending.first_tools_page, result);
                        self.remember_handshake(pending.client, &pending.method, result)
                            .await?;
                    } else if pending.method == "initialize" {
                        self.initialize_failed("MCP backend rejected initialization")
                            .await?;
                    }
                    message["id"] = pending.id;
                    return self.out_to(pending.client, &message).await;
                }
            }
            return Ok(());
        }
        if message["method"] == "notifications/resources/list_changed" {
            self.cache
                .invalidate(&["resources_list-", "resources_templates_list-"]);
        }
        if message["method"] == "notifications/tools/list_changed" {
            self.cache.invalidate(&["tools_list-"]);
        }
        if message["method"] == "notifications/progress" {
            if let Some((client, token)) = message["params"]["progressToken"]
                .as_str()
                .and_then(|wire| self.pending.get(wire))
                .and_then(|pending| Some((pending.client, pending.progress.clone()?)))
            {
                message["params"]["progressToken"] = token;
                return self.out_to(client, &message).await;
            }
            return Ok(());
        }
        if self.config.group.is_some() {
            if let Some(id) = message.get("id").cloned() {
                return self
                    .send(&rpc_error(
                        id,
                        -32601,
                        "Client callbacks are unavailable on a shared MCP backend",
                    ))
                    .await;
            }
            if matches!(
                message["method"].as_str(),
                Some(
                    "notifications/tools/list_changed"
                        | "notifications/resources/list_changed"
                        | "notifications/prompts/list_changed"
                )
            ) {
                let clients: Vec<_> = self.clients.keys().copied().collect();
                for client in clients {
                    self.out_to(client, &message).await?;
                }
            }
            return Ok(());
        }
        if let Some(id) = message.get("id") {
            self.server_pending
                .insert(id.to_string(), (LOCAL, Instant::now()));
        }
        self.out(&message).await
    }
    async fn stop(&mut self, reason: &str) {
        self.cache_fills.clear();
        self.sleep_override = None;
        self.handshake = None;
        self.server_pending.clear();
        if let Some(mut backend) = self.backend.take() {
            self.log_event("backend_stopping", json!({"reason":reason,"generation":self.generation,"backendPid":backend.child.id()}));
            backend.stop(self.config.shutdown).await;
            self.log_event(
                "backend_stopped",
                json!({"reason":reason,"generation":self.generation}),
            );
        }
    }
    fn has_work(&self) -> bool {
        !(self.pending.is_empty()
            && self.queue.is_empty()
            && self.server_pending.is_empty()
            && self.handshake.is_none())
    }
    fn sleep_deadline(&self) -> Option<Instant> {
        self.sleep_override
            .or_else(|| (!self.config.idle.is_zero()).then_some(self.expires))
    }

    async fn stop_if_idle(&mut self) {
        if self.backend.is_none() || self.has_work() {
            return;
        }
        if let Some(deadline) = self.sleep_override {
            if Instant::now() >= deadline {
                self.stop("sleep_requested").await;
            }
        } else if !self.operational {
            self.stop("discovery_complete").await;
        } else if !self.config.idle.is_zero() && Instant::now() >= self.expires {
            self.stop("idle_timeout").await;
        }
    }
    async fn fail(&mut self, reason: &str) -> io::Result<()> {
        self.stop(reason).await;
        self.initialize_failed(reason).await?;
        for (_, pending) in std::mem::take(&mut self.pending) {
            self.error(pending.client, pending.id, -32000, reason)
                .await?;
        }
        for (client, queued) in std::mem::take(&mut self.queue) {
            if let Some(id) = queued.get("id") {
                self.error(client, id.clone(), -32000, reason).await?;
            }
        }
        Ok(())
    }
}

async fn termination() -> io::Result<()> {
    #[cfg(unix)]
    {
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        tokio::select! { result = tokio::signal::ctrl_c() => result, _ = terminate.recv() => Ok(()) }
    }
    #[cfg(not(unix))]
    {
        tokio::signal::ctrl_c().await
    }
}

impl Proxy {
    async fn run(
        config: Config,
        tx: mpsc::Sender<Event>,
        mut rx: mpsc::Receiver<Event>,
        mut clients: mpsc::Receiver<group::Event>,
        mut shutdown: oneshot::Receiver<group::Shutdown>,
        log: Option<logging::Log>,
    ) -> io::Result<Option<Instant>> {
        let diagnostics = diagnostics::Control::open(&config.cache_dir.join("diagnostics")).ok();
        let mut proxy = Proxy {
            cache: Cache::new(&config),
            cache_fills: HashMap::new(),
            cache_waiters: Vec::new(),
            config,
            backend: None,
            operational: false,
            events: tx,
            generation: 0,
            sequence: 0,
            initialize: Value::Null,
            initialized: false,
            backend_initialized: false,
            shared_init: None,
            init_followers: Vec::new(),
            modern_discovered: false,
            handshake: None,
            queue: Vec::new(),
            pending: HashMap::new(),
            server_pending: HashMap::new(),
            expires: Instant::now(),
            sleep_override: None,
            last_use: None,
            backend_has_tools: None,
            clients: HashMap::new(),
            ready_clients: HashSet::new(),
            diagnostics,
            log,
        };
        if proxy.config.group.is_some() {
            proxy.log_event("group_owner", json!({"group":proxy.config.group}));
        }
        let mut tick = interval(Duration::from_millis(50));
        let mut drain_deadline = None;
        let result = loop {
            let action: io::Result<bool> = tokio::select! {
                mode = &mut shutdown, if drain_deadline.is_none() => {
                    if matches!(mode, Ok(group::Shutdown::OwnerEof))
                        && proxy.config.group.is_some() && proxy.has_group_requests() {
                        // Keep any shared handshake requested by the local client in flight.
                        proxy.clients.remove(&LOCAL);
                        drain_deadline = Some(Instant::now() + GROUP_DRAIN_TIMEOUT);
                        Ok(true)
                    } else {
                        Ok(false)
                    }
                },
                event = clients.recv() => match event {
                    Some(group::Event::Open(id, out)) => {
                        proxy.clients.insert(id, out);
                        Ok(true)
                    }
                    Some(group::Event::Message(id, message)) if proxy.clients.contains_key(&id) => {
                        if drain_deadline.is_some() && message["method"].is_string()
                            && let Some(request_id) = message.get("id")
                        {
                            proxy.error(id, request_id.clone(), -32000, "MCP group owner is shutting down").await.map(|_| true)
                        } else if message.is_object() && message["jsonrpc"] == "2.0" {
                            proxy.client_request(id, message, None).await.map(|_| true)
                        } else {
                            proxy.error(id, Value::Null, -32700, "Expected a JSON-RPC 2.0 object").await.map(|_| true)
                        }
                    }
                    Some(group::Event::Close(id)) => proxy.disconnect(id).await.map(|_| true),
                    Some(group::Event::ListenerFailed(error)) => break Err(error),
                    Some(_) => Ok(true),
                    None => Ok(false),
                },
                Some(event) = rx.recv() => match event {
                    Event::Line(generation, line) if generation == proxy.generation && proxy.backend.is_some() => {
                        proxy.log_wire("backend-to-proxy", &line);
                        if line.trim().is_empty() { Ok(true) } else {
                            match serde_json::from_str::<Value>(&line) {
                                Ok(message) if message.is_object() && message["jsonrpc"] == "2.0" => proxy.upstream(message).await.map(|_| true),
                                _ => proxy.fail("MCP backend sent invalid JSON-RPC").await.map(|_| true),
                            }
                        }
                    },
                    Event::Closed(generation) if generation == proxy.generation && proxy.backend.is_some() => {
                        proxy.fail("MCP backend exited; request outcome may be unknown; no automatic retry").await.map(|_| true)
                    },
                    Event::Stderr(generation, line) => {
                        proxy.log_event("backend_stderr",json!({"generation":generation,"line":line}));
                        eprintln!("{line}"); Ok(true)
                    },
                    Event::ParentGone => Ok(false), _ => Ok(true),
                },
                _ = tick.tick() => {
                    let mut wait_result = Ok(());
                    for waiting in std::mem::take(&mut proxy.cache_waiters) {
                        if let Err(error) = proxy.client_request(waiting.client, waiting.message, Some(waiting.started)).await {
                            wait_result = Err(error);
                            break;
                        }
                    }
                    proxy.log_idle_deferred();
                    if let Err(error) = wait_result { Err(error) } else if proxy.handshake.as_ref().is_some_and(|(_, deadline)| Instant::now() >= *deadline)
                        || proxy.pending.values().any(|p| matches!(p.method.as_str(), "initialize" | "server/discover") && p.started.elapsed() >= INITIALIZE_TIMEOUT) {
                        proxy.fail("MCP backend initialization timed out").await.map(|_| true)
                    } else if proxy.pending.values().any(|p| p.started.elapsed() >= proxy.config.response_timeout)
                        || proxy.server_pending.values().any(|(_, started)| started.elapsed() >= proxy.config.response_timeout) {
                        proxy.fail("MCP response timeout; backend stopped; operation outcome may be unknown; no automatic retry").await.map(|_| true)
                    } else {
                        Ok(true)
                    }
                },
            };
            match proxy.diagnostic_pump().await {
                Some(diagnostics::Command::Exit) => break Ok(()),
                Some(diagnostics::Command::Fail) => break Err(io::Error::other("diagnostic exit")),
                _ => (),
            }
            match action {
                Ok(true) => proxy.stop_if_idle().await,
                Ok(false) => break Ok(()),
                Err(e) => {
                    proxy.log_event("backend_io_error", json!({"error":e.to_string()}));
                    if let Err(e) = proxy.fail("MCP backend I/O failed; request outcome may be unknown; no automatic retry").await {
                    break Err(e);
                }
                }
            }
            if drain_deadline
                .is_some_and(|deadline| Instant::now() >= deadline || !proxy.has_group_requests())
            {
                break Ok(());
            }
        };
        proxy.stop("proxy_exit").await;
        result.map(|_| drain_deadline)
    }
}

fn main() {
    install_cleanup::run();
    let result = Config::parse().and_then(|config| {
        let Some(config) = config else {
            return Ok(());
        };
        #[cfg(windows)]
        let _update = update::start();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let result = runtime.block_on(group::run(config));
        // stdin uses a blocking OS read; it must not delay shutdown after a signal/parent exit.
        runtime.shutdown_background();
        result
    });
    if let Err(error) = result {
        eprintln!("mcp-lazy: {error}");
        std::process::exit(1);
    }
}
