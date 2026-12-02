use crate::{Proxy, group::ClientId};
use serde_json::{Value, json};
use std::{io, time::Duration};
use tokio::time::Instant;

pub const NAME: &str = "mcp_process_status";
const MAX_KEEP_ALIVE_SEC: u64 = 86_400;

fn modern(params: &Value) -> bool {
    params["_meta"]["io.modelcontextprotocol/protocolVersion"] == "2026-07-28"
}

impl Proxy {
    fn process_tool(&self) -> Value {
        let idle = if self.config.idle.is_zero() {
            "Automatic idle shutdown is disabled for this server.".to_owned()
        } else {
            format!(
                "This server's configured idle limit is {} seconds.",
                self.config.idle.as_secs_f64()
            )
        };
        json!({
            "name": NAME,
            "description": format!(
                "Check whether the local server process for this MCP is running and when it can stop for inactivity. {idle} Its tools remain available and the next regular tool call starts the process again. State kept only in process memory may be lost. Use keep_alive_sec before a long gap between calls if you need to preserve that state. A status-only call also reports the local diagnostic log path when available."
            ),
            "annotations": {"title": "MCP process status", "destructiveHint": true, "openWorldHint": false},
            "inputSchema": {
                "type": "object",
                "properties": {
                    "keep_alive_sec": {
                        "type": "integer", "minimum": 0, "maximum": MAX_KEEP_ALIVE_SEC,
                        "description": "Omit to check status. A positive value keeps a running process alive for at least this many seconds from now. Zero stops the process as soon as outstanding requests finish. Save work first: state kept only in process memory may be lost. This option does not start a stopped process."
                    }
                },
                "additionalProperties": false
            }
        })
    }

    pub fn with_process_tool(&mut self, method: &str, first_page: bool, result: &mut Value) {
        if matches!(method, "initialize" | "server/discover")
            && let Some(capabilities) = result
                .get_mut("capabilities")
                .and_then(Value::as_object_mut)
        {
            self.backend_has_tools = Some(capabilities.get("tools").is_some_and(Value::is_object));
            capabilities.entry("tools").or_insert_with(|| json!({}));
            if self.config.group.is_some() {
                capabilities.remove("logging");
                if let Some(resources) = capabilities
                    .get_mut("resources")
                    .and_then(Value::as_object_mut)
                {
                    resources.remove("subscribe");
                }
            }
        }
        if method == "tools/list"
            && let Some(tools) = result.get_mut("tools").and_then(Value::as_array_mut)
        {
            tools.retain(|tool| tool["name"] != NAME);
            if first_page {
                tools.push(self.process_tool());
            }
        }
    }

    pub async fn local_tools(
        &mut self,
        client: ClientId,
        id: Value,
        params: &Value,
    ) -> io::Result<()> {
        if !params["cursor"].is_null() {
            return self
                .error(client, id, -32602, "Invalid tools/list cursor")
                .await;
        }
        let mut result = json!({"tools":[self.process_tool()]});
        if modern(params) {
            result["resultType"] = json!("complete");
            result["ttlMs"] = json!(0);
            result["cacheScope"] = json!("private");
        }
        self.out_to(client, &json!({"jsonrpc":"2.0","id":id,"result":result}))
            .await
    }

    pub async fn process_status(
        &mut self,
        client: ClientId,
        id: Value,
        params: &Value,
    ) -> io::Result<()> {
        let mut keep_alive = None;
        if let Some(args) = params.get("arguments") {
            let Some(args) = args.as_object() else {
                return self
                    .error(client, id, -32602, "Expected an arguments object")
                    .await;
            };
            for (name, value) in args {
                keep_alive = value.as_u64().filter(|sec| *sec <= MAX_KEEP_ALIVE_SEC);
                if name != "keep_alive_sec" || keep_alive.is_none() {
                    return self
                        .error(
                            client,
                            id,
                            -32602,
                            "Expected only keep_alive_sec, an integer from 0 to 86400",
                        )
                        .await;
                }
            }
        }

        if self.backend.is_some() {
            match keep_alive {
                Some(0) => {
                    self.sleep_requested = true;
                    self.stop_if_idle().await;
                }
                Some(seconds) => {
                    self.sleep_requested = false;
                    self.operational = true;
                    self.expires = self
                        .expires
                        .max(Instant::now() + Duration::from_secs(seconds));
                    self.log_deadline(NAME);
                }
                None => (),
            }
        }

        let running = self.backend.is_some();
        let busy = self.has_work();
        let idle_disabled = self.config.idle.is_zero();
        let sleep_in = if !running {
            None
        } else if self.sleep_requested || !self.operational {
            Some(0)
        } else if idle_disabled {
            None
        } else {
            Some(
                self.expires
                    .saturating_duration_since(Instant::now())
                    .as_nanos()
                    .div_ceil(1_000_000_000) as u64,
            )
        };
        let state = if self.sleep_requested {
            "sleep_pending"
        } else if running {
            "running"
        } else {
            "sleeping"
        };
        let mut status = json!({
            "state": state, "busy": busy, "sleep_in_sec": sleep_in,
            "idle_timeout_sec": self.config.idle.as_secs_f64(), "automatic_idle": !idle_disabled
        });
        if let Some(group) = &self.config.group {
            status["group"] = json!(group);
            status["owner_pid"] = json!(std::process::id());
            status["group_clients"] = json!(self.clients.len());
        }
        if keep_alive.is_none()
            && let Some(log) = &self.log
        {
            status["logFilePath"] = json!(log.path.to_string_lossy());
        }
        let mut result = json!({"content":[{"type":"text","text":status.to_string()}],"structuredContent":status});
        if modern(params) {
            result["resultType"] = json!("complete");
        }
        self.out_to(client, &json!({"jsonrpc":"2.0","id":id,"result":result}))
            .await
    }
}
