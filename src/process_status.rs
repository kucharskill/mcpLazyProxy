use crate::{Proxy, group::ClientId};
use serde_json::{Value, json};
use std::{
    io,
    time::{Duration, UNIX_EPOCH},
};
use tokio::time::Instant;

pub const NAME: &str = "mcp_process_status";
const MAX_SLEEP_SEC: u64 = 86_400;

enum SleepSetting {
    Set(u64),
    Extend(u64),
}

fn sleep_setting(params: &Value) -> Result<Option<SleepSetting>, &'static str> {
    let Some(args) = params.get("arguments") else {
        return Ok(None);
    };
    let args = args.as_object().ok_or("Expected an arguments object")?;
    let Some((name, value)) = args.iter().next() else {
        return Ok(None);
    };
    let invalid = "Expected only sleep_in_sec or keep_alive_sec, an integer from 0 to 86400";
    let seconds = value
        .as_u64()
        .filter(|sec| *sec <= MAX_SLEEP_SEC)
        .ok_or(invalid)?;
    if args.len() != 1 {
        return Err(invalid);
    }
    match (name.as_str(), seconds) {
        ("sleep_in_sec", _) | ("keep_alive_sec", 0) => Ok(Some(SleepSetting::Set(seconds))),
        ("keep_alive_sec", _) => Ok(Some(SleepSetting::Extend(seconds))),
        _ => Err(invalid),
    }
}

fn modern(params: &Value) -> bool {
    params["_meta"]["io.modelcontextprotocol/protocolVersion"] == "2026-07-28"
}

impl Proxy {
    fn process_tool(&self) -> Value {
        let scope = match &self.config.group {
            Some(name) => format!("This controls the backend shared by clients in group '{name}'."),
            None => "This controls the backend process for this MCP instance.".to_owned(),
        };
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
                "Check the MCP backend state, owner PID, connected worker count (including the owner), and time before sleep. The owner remembers the last real operation and when it used the backend, even while the backend sleeps. {scope} {idle} Omit arguments for status only. Set sleep_in_sec to shorten or extend the current backend's deadline. At the deadline the backend waits for outstanding requests to finish before stopping. Save work held in process memory before shortening the deadline. The next regular tool call can start the backend again. A status-only call includes the diagnostic log path when available."
            ),
            "annotations": {"title": "MCP process status", "destructiveHint": true, "openWorldHint": false},
            "inputSchema": {
                "type": "object",
                "properties": {
                    "sleep_in_sec": {
                        "type": "integer", "minimum": 0, "maximum": MAX_SLEEP_SEC,
                        "description": "Set the number of seconds from now before the current backend may stop. Zero requests sleep as soon as outstanding requests finish. A sleeping backend stays asleep."
                    },
                    "keep_alive_sec": {
                        "type": "integer", "minimum": 0, "maximum": MAX_SLEEP_SEC,
                        "description": "Legacy option. A positive value keeps the backend alive for at least this many seconds. Zero requests sleep when work finishes. Use sleep_in_sec to set an exact deadline. Supply only one option."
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
        let setting = match sleep_setting(params) {
            Ok(setting) => setting,
            Err(error) => return self.error(client, id, -32602, error).await,
        };
        let status_only = setting.is_none();

        if self.backend.is_some() {
            match setting {
                Some(SleepSetting::Set(seconds)) => {
                    self.sleep_override = Some(Instant::now() + Duration::from_secs(seconds));
                    self.log_deadline(NAME);
                    self.stop_if_idle().await;
                }
                Some(SleepSetting::Extend(seconds)) => {
                    self.operational = true;
                    let previous = self.sleep_override.take().unwrap_or(self.expires);
                    self.expires = self
                        .expires
                        .max(previous)
                        .max(Instant::now() + Duration::from_secs(seconds));
                    self.log_deadline(NAME);
                }
                None => (),
            }
        }

        let running = self.backend.is_some();
        let busy = self.has_work();
        let idle_disabled = self.config.idle.is_zero();
        let now = Instant::now();
        let sleep_in = if !running {
            None
        } else if self.sleep_override.is_none() && !self.operational {
            Some(0)
        } else {
            self.sleep_deadline().map(|deadline| {
                deadline
                    .saturating_duration_since(now)
                    .as_nanos()
                    .div_ceil(1_000_000_000) as u64
            })
        };
        let state = if self.sleep_override.is_some_and(|deadline| now >= deadline) {
            "sleep_pending"
        } else if running {
            "running"
        } else {
            "sleeping"
        };
        let mut status = json!({
            "state": state, "busy": busy, "sleep_in_sec": sleep_in,
            "idle_timeout_sec": self.config.idle.as_secs_f64(), "automatic_idle": !idle_disabled,
            "scope": if self.config.group.is_some() { "group" } else { "process" },
            "owner_pid": std::process::id(),
            "backend_pid": self.backend.as_ref().and_then(|backend| backend.child.id()),
            "worker_count": self.clients.len(),
            "last_use": self.last_use.as_ref().map(|used| json!({
                "unix_ms": used.at.duration_since(UNIX_EPOCH).ok().map(|elapsed| elapsed.as_millis()),
                "seconds_ago": used.at.elapsed().ok().map(|elapsed| elapsed.as_secs()),
                "method": used.method,
                "tool": used.tool,
            }))
        });
        if let Some(group) = &self.config.group {
            status["group"] = json!(group);
            status["group_clients"] = json!(self.clients.len());
        }
        if status_only && let Some(log) = &self.log {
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
