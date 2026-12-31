//! A constrained stdio MCP server for PRAETOR NET operators.
//!
//! Every tool maps to one documented admin API operation. There is no shell,
//! no file access and no generic URL fetcher. Mutating tools are rejected when
//! the process starts with `--read-only`.

use std::io::{BufRead, Write};
use std::time::Instant;

use serde_json::{json, Value};

use crate::admin::{health_summary, AdminClient};

pub const DEFAULT_MAX_PLAYERS: u64 = 8192;

pub struct McpServer {
    admin: AdminClient,
    read_only: bool,
    max_players: u64,
}

impl McpServer {
    pub fn new(admin: AdminClient, read_only: bool, max_players: u64) -> Self {
        Self {
            admin,
            read_only,
            max_players,
        }
    }

    pub fn serve_stdio(self) -> Result<(), String> {
        let stdin = std::io::stdin();
        let stdout = std::io::stdout();
        let mut output = stdout.lock();
        for line in stdin.lock().lines() {
            let line = line.map_err(|error| error.to_string())?;
            if line.trim().is_empty() {
                continue;
            }
            let request: Value = match serde_json::from_str(&line) {
                Ok(value) => value,
                Err(_) => {
                    write_json(
                        &mut output,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": Value::Null,
                            "error": {"code": -32700, "message": "parse error"}
                        }),
                    )?;
                    continue;
                }
            };
            if let Some(response) = self.handle(request) {
                write_json(&mut output, &response)?;
            }
        }
        Ok(())
    }

    fn handle(&self, request: Value) -> Option<Value> {
        let id = request.get("id").cloned();
        let method = request
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if method == "exit" || (id.is_none() && method.starts_with("notifications/")) {
            return None;
        }

        let response: Result<Value, (i64, String)> = match method {
            "initialize" => Ok(json!({
                "protocolVersion": "2024-11-05",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "pnet-mcp", "version": env!("CARGO_PKG_VERSION")},
                "instructions": "PRAETOR NET control plane. Read pnet_net_guard before any mutating action. The admin API is loopback-only; use the SSH tunnel wrapper for a remote shard. Mutating tools are disabled when pnet-mcp starts with --read-only."
            })),
            "ping" => Ok(json!({})),
            "shutdown" => Ok(json!({})),
            "tools/list" => Ok(json!({"tools": tool_definitions(self.read_only)})),
            "tools/call" => Ok(self.call_tool_request(&request)),
            _ => Err((-32601, format!("method not found: {method}"))),
        };

        let id = id?;
        Some(match response {
            Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
            Err((code, message)) => {
                json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
            }
        })
    }

    fn call_tool_request(&self, request: &Value) -> Value {
        let params = request.get("params").cloned().unwrap_or(json!({}));
        let Some(name) = params.get("name").and_then(Value::as_str) else {
            return tool_error("tools/call requires params.name");
        };
        let arguments = params
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| json!({}));
        match self.call_tool(name, &arguments) {
            Ok(value) => tool_ok(value),
            Err(message) => tool_error(message),
        }
    }

    fn call_tool(&self, name: &str, arguments: &Value) -> Result<Value, String> {
        match name {
            "pnet_health" => self
                .admin
                .get("/v1/health")
                .map_err(|error| error.to_string()),
            "pnet_players" => self
                .admin
                .get("/v1/players")
                .map_err(|error| error.to_string()),
            "pnet_vehicles" => self
                .admin
                .get("/v1/vehicles")
                .map_err(|error| error.to_string()),
            "pnet_join_policy" => self
                .admin
                .get("/v1/joins")
                .map_err(|error| error.to_string()),
            "pnet_net_guard" => self.net_guard(),
            "pnet_tunnel_probe" => self.tunnel_probe(),
            "pnet_audit_tail" => self.audit_tail(arguments),
            "pnet_kick" => {
                let id = required_id(arguments)?;
                self.require_write()?;
                self.admin
                    .post(
                        &format!("/v1/players/{id}/kick"),
                        json!({"reason": optional_reason(arguments)}),
                    )
                    .map_err(|error| error.to_string())
            }
            "pnet_ban" => {
                let id = required_id(arguments)?;
                self.require_write()?;
                self.admin
                    .post(
                        &format!("/v1/players/{id}/ban"),
                        json!({"reason": optional_reason(arguments)}),
                    )
                    .map_err(|error| error.to_string())
            }
            "pnet_allow" => {
                let name = required_name(arguments)?;
                self.require_write()?;
                self.admin
                    .post(
                        "/v1/joins/allow",
                        json!({"name": name, "reason": optional_reason(arguments)}),
                    )
                    .map_err(|error| error.to_string())
            }
            "pnet_block" => {
                let name = required_name(arguments)?;
                self.require_write()?;
                self.admin
                    .post(
                        "/v1/joins/block",
                        json!({"name": name, "reason": optional_reason(arguments)}),
                    )
                    .map_err(|error| error.to_string())
            }
            "pnet_unban" => {
                let name = required_name(arguments)?;
                self.require_write()?;
                self.admin
                    .post(
                        "/v1/joins/lift",
                        json!({"name": name, "reason": optional_reason(arguments)}),
                    )
                    .map_err(|error| error.to_string())
            }
            "pnet_maintenance" => self.maintenance(arguments),
            "pnet_joins_pause" => {
                let on = arguments
                    .get("on")
                    .and_then(Value::as_bool)
                    .ok_or("on must be true or false")?;
                self.require_write()?;
                self.admin
                    .post("/v1/joins/pause", json!({"on": on, "reason": optional_reason(arguments)}))
                    .map_err(|error| error.to_string())
            }
            "pnet_announce" => {
                let text = arguments
                    .get("text")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|text| !text.is_empty() && text.chars().count() <= 200)
                    .ok_or("text must have 1 to 200 characters")?;
                self.require_write()?;
                self.admin
                    .post("/v1/announce", json!({"text": text}))
                    .map_err(|error| error.to_string())
            }
            "pnet_server_status" => self
                .admin
                .get("/v1/status")
                .map_err(|error| error.to_string()),
            "pnet_player_detail" => self.player_detail(arguments),
            "pnet_grant" => {
                let id = required_id(arguments)?;
                let amount = arguments
                    .get("amount")
                    .and_then(Value::as_i64)
                    .ok_or_else(|| "amount (non-zero integer) is required".to_string())?;
                if amount == 0 || !(-1_000_000..=1_000_000).contains(&amount) {
                    return Err("amount must be between -1000000 and 1000000".to_string());
                }
                self.require_write()?;
                self.admin
                    .post(
                        &format!("/v1/players/{id}/grant"),
                        json!({"amount": amount, "reason": optional_reason(arguments)}),
                    )
                    .map_err(|error| error.to_string())
            }
            "pnet_world_time" => {
                let hour = arguments
                    .get("hour")
                    .and_then(Value::as_u64)
                    .filter(|hour| *hour <= 23)
                    .ok_or_else(|| "hour (0-23) is required".to_string())?;
                let minute = arguments
                    .get("minute")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                if minute > 59 {
                    return Err("minute must be 0-59".to_string());
                }
                self.require_write()?;
                self.admin
                    .post(
                        "/v1/world/time",
                        json!({"hour": hour, "minute": minute}),
                    )
                    .map_err(|error| error.to_string())
            }
            "pnet_world_weather" => {
                let index = arguments
                    .get("index")
                    .and_then(Value::as_u64)
                    .filter(|index| *index <= 8)
                    .ok_or_else(|| "index (0-8) is required".to_string())?;
                self.require_write()?;
                self.admin
                    .post("/v1/world/weather", json!({"index": index}))
                    .map_err(|error| error.to_string())
            }
            "pnet_resources" => self
                .admin
                .get("/v1/resources")
                .map_err(|error| error.to_string()),
            "pnet_resource" => {
                let name = arguments
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|name| {
                        !name.is_empty()
                            && name.len() <= 32
                            && name
                                .bytes()
                                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
                    })
                    .ok_or_else(|| "name (1-32 letters, digits, _ or -) is required".to_string())?;
                let action = arguments
                    .get("action")
                    .and_then(Value::as_str)
                    .filter(|action| matches!(*action, "start" | "stop" | "restart"))
                    .ok_or_else(|| "action must be start, stop or restart".to_string())?;
                self.require_write()?;
                self.admin
                    .post(
                        &format!("/v1/resources/{name}/{action}"),
                        json!({"reason": optional_reason(arguments)}),
                    )
                    .map_err(|error| error.to_string())
            }
            "pnet_vehicle_remove" => {
                let id = required_id(arguments)?;
                self.require_write()?;
                self.admin
                    .post(
                        &format!("/v1/vehicles/{id}/remove"),
                        json!({"reason": optional_reason(arguments)}),
                    )
                    .map_err(|error| error.to_string())
            }
            "pnet_server_restart" => {
                self.require_write()?;
                self.admin
                    .post("/v1/server/restart", json!({}))
                    .map_err(|error| error.to_string())
            }
            "pnet_server_stop" => {
                self.require_write()?;
                self.admin
                    .post("/v1/server/stop", json!({}))
                    .map_err(|error| error.to_string())
            }
            "pnet_server_start" => {
                self.require_write()?;
                self.admin
                    .post("/v1/server/start", json!({}))
                    .map_err(|error| error.to_string())
            }
            "pnet_characters" => self
                .admin
                .get("/v1/characters")
                .map_err(|error| error.to_string()),
            "pnet_vehicle_spawn" => {
                let model = arguments
                    .get("model")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|model| {
                        !model.is_empty()
                            && model.len() <= 32
                            && model
                                .bytes()
                                .all(|b| b.is_ascii_alphanumeric() || b == b'_')
                    })
                    .ok_or_else(|| "model (1-32 letters, digits or _) is required".to_string())?
                    .to_string();
                let mut position = serde_json::Map::new();
                for axis in ["x", "y", "z"] {
                    if let Some(value) = arguments.get(axis) {
                        let number = value
                            .as_f64()
                            .filter(|number| number.is_finite() && number.abs() <= 100_000.0)
                            .ok_or_else(|| {
                                format!("{axis} must be a number between -100000 and 100000")
                            })?;
                        position.insert(axis.to_string(), json!(number));
                    }
                }
                self.require_write()?;
                self.admin
                    .post(
                        "/v1/vehicles/spawn",
                        json!({"model": model, "position": position}),
                    )
                    .map_err(|error| error.to_string())
            }
            "pnet_economy_transfer" => {
                let from = arguments
                    .get("from")
                    .and_then(Value::as_u64)
                    .filter(|id| *id > 0)
                    .ok_or_else(|| "from (positive integer) is required".to_string())?;
                let to = arguments
                    .get("to")
                    .and_then(Value::as_u64)
                    .filter(|id| *id > 0)
                    .ok_or_else(|| "to (positive integer) is required".to_string())?;
                let amount = arguments
                    .get("amount")
                    .and_then(Value::as_i64)
                    .ok_or_else(|| "amount (positive integer) is required".to_string())?;
                if amount <= 0 || amount > 1_000_000 {
                    return Err("amount must be between 1 and 1000000".to_string());
                }
                self.require_write()?;
                self.admin
                    .post(
                        "/v1/economy/transfer",
                        json!({"from": from, "to": to, "amount": amount}),
                    )
                    .map_err(|error| error.to_string())
            }
            _ => Err(format!("unknown tool: {name}")),
        }
    }

    /// One live player: the admin list entry plus a balance hint from the
    /// same view. Player addresses are never part of the admin API.
    fn player_detail(&self, arguments: &Value) -> Result<Value, String> {
        let id = required_id(arguments)?;
        let players = self
            .admin
            .get("/v1/players")
            .map_err(|error| error.to_string())?;
        let Some(player) = players
            .get("players")
            .and_then(Value::as_array)
            .and_then(|list| {
                list.iter()
                    .find(|player| player.get("id").and_then(Value::as_u64) == Some(id))
            })
            .cloned()
        else {
            return Err(format!("player {id} is not online"));
        };
        Ok(json!({"ok": true, "player": player}))
    }

    fn require_write(&self) -> Result<(), String> {
        if self.read_only {
            Err("pnet-mcp is read-only; restart it without --read-only for this action".to_string())
        } else {
            Ok(())
        }
    }

    fn net_guard(&self) -> Result<Value, String> {
        let health = self
            .admin
            .get("/v1/health")
            .map_err(|error| error.to_string())?;
        let (policy, policy_error) = match self.admin.get("/v1/joins") {
            Ok(value) => (value, None),
            Err(error) => (json!({"ok": false}), Some(error.to_string())),
        };

        let ok = health.get("ok").and_then(Value::as_bool).unwrap_or(false);
        let players = health.get("players").and_then(Value::as_u64);
        let tick = health.get("tick").and_then(Value::as_u64);
        let anti_cheat = health
            .get("anticheat")
            .cloned()
            .unwrap_or_else(|| json!({}));
        let rejected = sum_rejected(&anti_cheat);
        let kicked = anti_cheat
            .get("kicked")
            .and_then(Value::as_u64)
            .unwrap_or(0);

        let mut findings = Vec::new();
        if !ok {
            findings.push(finding(
                "critical",
                "health",
                "the admin health response is not ok",
            ));
        }
        if tick == Some(0) {
            findings.push(finding(
                "warning",
                "tick",
                "the server tick is zero; the world loop may be stalled",
            ));
        }
        if let Some(error) = policy_error {
            findings.push(finding(
                "critical",
                "join_policy",
                format!("cannot read the join policy: {error}"),
            ));
        }
        if players.unwrap_or(0) > self.max_players {
            findings.push(finding(
                "critical",
                "capacity",
                format!(
                    "player count is above the {}-session guard rail",
                    self.max_players
                ),
            ));
        }
        if rejected > 0 {
            findings.push(finding(
                "info",
                "anticheat",
                format!("{rejected} lifetime movement or rate checks were rejected"),
            ));
        }
        if kicked > 0 {
            findings.push(finding(
                "info",
                "anticheat",
                format!("{kicked} lifetime anti-cheat kicks or strikes were recorded"),
            ));
        }

        let status = if findings.iter().any(|item| item["severity"] == "critical") {
            "critical"
        } else if findings.is_empty() {
            "ok"
        } else {
            "attention"
        };

        Ok(json!({
            "status": status,
            "health": health,
            "join_policy": policy,
            "findings": findings,
            "guard": {
                "max_players": self.max_players,
                "rejected_checks": rejected,
                "anti_cheat_kicks": kicked,
            }
        }))
    }

    fn tunnel_probe(&self) -> Result<Value, String> {
        let started = Instant::now();
        let health = self
            .admin
            .get("/v1/health")
            .map_err(|error| error.to_string())?;
        Ok(health_summary(&health, started.elapsed().as_millis()))
    }

    fn audit_tail(&self, arguments: &Value) -> Result<Value, String> {
        let lines = arguments
            .get("lines")
            .and_then(Value::as_u64)
            .unwrap_or(50)
            .clamp(1, 200);
        self.admin
            .get(&format!("/v1/audit?lines={lines}"))
            .map_err(|error| error.to_string())
    }

    fn maintenance(&self, arguments: &Value) -> Result<Value, String> {
        let enabled = arguments
            .get("enabled")
            .and_then(Value::as_bool)
            .ok_or_else(|| "enabled (boolean) is required".to_string())?;
        self.require_write()?;
        self.admin
            .post("/v1/joins/allowlist-mode", json!({"enabled": enabled}))
            .map_err(|error| error.to_string())?;
        let policy = self
            .admin
            .get("/v1/joins")
            .map_err(|error| error.to_string())?;
        Ok(json!({
            "ok": true,
            "maintenance": enabled,
            "join_policy": policy
        }))
    }
}

fn sum_rejected(anti_cheat: &Value) -> u64 {
    let Some(values) = anti_cheat.as_object() else {
        return 0;
    };
    values
        .iter()
        .filter(|(key, _)| key.starts_with("rejected"))
        .filter_map(|(_, value)| value.as_u64())
        .sum()
}

fn finding(severity: &str, check: &str, message: impl Into<String>) -> Value {
    json!({"severity": severity, "check": check, "message": message.into()})
}

fn required_id(arguments: &Value) -> Result<u64, String> {
    arguments
        .get("id")
        .and_then(Value::as_u64)
        .filter(|id| *id > 0)
        .ok_or_else(|| "id (positive integer) is required".to_string())
}

fn required_name(arguments: &Value) -> Result<String, String> {
    let name = arguments
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty() && name.len() <= 24)
        .ok_or_else(|| "name (1-24 characters) is required".to_string())?;
    Ok(name.to_string())
}

fn optional_reason(arguments: &Value) -> String {
    arguments
        .get("reason")
        .and_then(Value::as_str)
        .map(|reason| reason.chars().take(200).collect())
        .filter(|reason: &String| !reason.is_empty())
        .unwrap_or_else(|| "pnet-mcp operator action".to_string())
}

fn tool_ok(value: Value) -> Value {
    let text = value.to_string();
    json!({
        "content": [{"type": "text", "text": text}],
        "structuredContent": value,
        "isError": false
    })
}

fn tool_error(message: impl Into<String>) -> Value {
    json!({
        "content": [{"type": "text", "text": message.into()}],
        "isError": true
    })
}

fn write_json(output: &mut impl Write, value: &Value) -> Result<(), String> {
    writeln!(output, "{value}").map_err(|error| error.to_string())?;
    output.flush().map_err(|error| error.to_string())
}

fn object_schema(properties: Value, required: Value) -> Value {
    json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false
    })
}

fn tool_definitions(read_only: bool) -> Value {
    let tools = json!([
        {
            "name": "pnet_health",
            "description": "Read the server health, tick, player, vehicle, NPC and anti-cheat counters.",
            "inputSchema": object_schema(json!({}), json!([])),
        },
        {
            "name": "pnet_players",
            "description": "List connected players from the admin view. The admin API does not return IP addresses.",
            "inputSchema": object_schema(json!({}), json!([])),
        },
        {
            "name": "pnet_vehicles",
            "description": "List the current vehicle snapshots for maintenance checks.",
            "inputSchema": object_schema(json!({}), json!([])),
        },
        {
            "name": "pnet_join_policy",
            "description": "Read whether allowlist-only joining is enabled and the allow/block counts.",
            "inputSchema": object_schema(json!({}), json!([])),
        },
        {
            "name": "pnet_net_guard",
            "description": "Read-only network guard: checks health, tick, capacity, anti-cheat counters and the join policy.",
            "inputSchema": object_schema(json!({}), json!([])),
        },
        {
            "name": "pnet_tunnel_probe",
            "description": "Check that the admin API is reachable through the local tunnel and report latency.",
            "inputSchema": object_schema(json!({}), json!([])),
        },
        {
            "name": "pnet_audit_tail",
            "description": "Read the latest admin audit entries for maintenance and incident review.",
            "inputSchema": object_schema(json!({
                "lines": {"type": "integer", "minimum": 1, "maximum": 200}
            }), json!([])),
        },
        {
            "name": "pnet_kick",
            "description": "Kick one online player. This is a mutating protection action.",
            "inputSchema": object_schema(json!({
                "id": {"type": "integer", "minimum": 1},
                "reason": {"type": "string", "maxLength": 200}
            }), json!(["id"])),
        },
        {
            "name": "pnet_ban",
            "description": "Disconnect and block one player by id. This is a mutating protection action.",
            "inputSchema": object_schema(json!({
                "id": {"type": "integer", "minimum": 1},
                "reason": {"type": "string", "maxLength": 200}
            }), json!(["id"])),
        },
        {
            "name": "pnet_allow",
            "description": "Allow a player name through the join policy.",
            "inputSchema": object_schema(json!({
                "name": {"type": "string", "minLength": 1, "maxLength": 24},
                "reason": {"type": "string", "maxLength": 200}
            }), json!(["name"])),
        },
        {
            "name": "pnet_block",
            "description": "Block a player name from joining and disconnect matching online players.",
            "inputSchema": object_schema(json!({
                "name": {"type": "string", "minLength": 1, "maxLength": 24},
                "reason": {"type": "string", "maxLength": 200}
            }), json!(["name"])),
        },
        {
            "name": "pnet_unban",
            "description": "Lift a ban or a block by name. It also takes the name off the allow list. pnet_join_policy shows the names.",
            "inputSchema": object_schema(json!({
                "name": {"type": "string", "minLength": 1, "maxLength": 24},
                "reason": {"type": "string", "maxLength": 200}
            }), json!(["name"])),
        },
        {
            "name": "pnet_maintenance",
            "description": "Enable or disable allowlist-only joining. Existing sessions are not kicked; this locks new joins during maintenance.",
            "inputSchema": object_schema(json!({
                "enabled": {"type": "boolean"}
            }), json!(["enabled"])),
        },
        {
            "name": "pnet_joins_pause",
            "description": "Close the door for a while: nobody new gets in, whoever is on stays, admins always get in. Refused games keep trying by themselves. A restart opens the door again.",
            "inputSchema": object_schema(json!({
                "on": {"type": "boolean"},
                "reason": {"type": "string", "maxLength": 120, "description": "What refused players read. Without it: the server is being updated"}
            }), json!(["on"])),
        },
        {
            "name": "pnet_announce",
            "description": "Show one line from the server to every player, in the chat of their game.",
            "inputSchema": object_schema(json!({
                "text": {"type": "string", "minLength": 1, "maxLength": 200}
            }), json!(["text"])),
        },
        {
            "name": "pnet_server_status",
            "description": "Read the full live status: state (running, stopped, starting), players, vehicles, NPCs, world clock and weather, allowlist mode and the running and available resources.",
            "inputSchema": object_schema(json!({}), json!([])),
        },
        {
            "name": "pnet_player_detail",
            "description": "Read one online player: name, health, armor, vehicle, seat, balance, level, XP and admin flag. Call pnet_players for the full list.",
            "inputSchema": object_schema(json!({
                "id": {"type": "integer", "minimum": 1}
            }), json!(["id"])),
        },
        {
            "name": "pnet_grant",
            "description": "Add or remove money from one online player's balance (live player management). This is a mutating action.",
            "inputSchema": object_schema(json!({
                "id": {"type": "integer", "minimum": 1},
                "amount": {"type": "integer", "minimum": -1000000, "maximum": 1000000},
                "reason": {"type": "string", "maxLength": 200}
            }), json!(["id", "amount"])),
        },
        {
            "name": "pnet_world_time",
            "description": "Set the server world clock to hour:minute (UTC-style 24 h clock of the game world). Every player sees the new time. Mutating action.",
            "inputSchema": object_schema(json!({
                "hour": {"type": "integer", "minimum": 0, "maximum": 23},
                "minute": {"type": "integer", "minimum": 0, "maximum": 59}
            }), json!(["hour"])),
        },
        {
            "name": "pnet_world_weather",
            "description": "Set the server weather by index 0-8 (0 clear; the game's own weather order). Every player sees the new weather. Mutating action.",
            "inputSchema": object_schema(json!({
                "index": {"type": "integer", "minimum": 0, "maximum": 8}
            }), json!(["index"])),
        },
        {
            "name": "pnet_resources",
            "description": "List the Lua/JavaScript resources that are running and the ones on disk that can be started.",
            "inputSchema": object_schema(json!({}), json!([])),
        },
        {
            "name": "pnet_resource",
            "description": "Start, stop or restart one resource while players are online. Mutating action.",
            "inputSchema": object_schema(json!({
                "name": {"type": "string", "minLength": 1, "maxLength": 32},
                "action": {"type": "string", "enum": ["start", "stop", "restart"]},
                "reason": {"type": "string", "maxLength": 200}
            }), json!(["name", "action"])),
        },
        {
            "name": "pnet_vehicle_remove",
            "description": "Remove one vehicle from the server; its occupants end up on foot. Mutating action.",
            "inputSchema": object_schema(json!({
                "id": {"type": "integer", "minimum": 1},
                "reason": {"type": "string", "maxLength": 200}
            }), json!(["id"])),
        },
        {
            "name": "pnet_server_restart",
            "description": "Restart the game shard: everyone is disconnected, the world is saved and a fresh shard starts. The admin API stays up. Mutating action.",
            "inputSchema": object_schema(json!({}), json!([])),
        },
        {
            "name": "pnet_server_stop",
            "description": "Stop the game shard: everyone is disconnected and the world is saved. The process and admin API stay up so pnet_server_start can bring it back. Mutating action.",
            "inputSchema": object_schema(json!({}), json!([])),
        },
        {
            "name": "pnet_server_start",
            "description": "Start a stopped game shard again and wait until it accepts players. Mutating action.",
            "inputSchema": object_schema(json!({}), json!([])),
        },
        {
            "name": "pnet_characters",
            "description": "List saved player characters from the shard's character store (up to 200).",
            "inputSchema": object_schema(json!({}), json!([])),
        },
        {
            "name": "pnet_vehicle_spawn",
            "description": "Spawn one vehicle at a map position from its model key (hex like 6B13B6B43F959856, or decimal). Mutating action.",
            "inputSchema": object_schema(json!({
                "model": {"type": "string", "minLength": 1, "maxLength": 32},
                "x": {"type": "number", "minimum": -100000, "maximum": 100000},
                "y": {"type": "number", "minimum": -100000, "maximum": 100000},
                "z": {"type": "number", "minimum": -100000, "maximum": 100000}
            }), json!(["model"])),
        },
        {
            "name": "pnet_economy_transfer",
            "description": "Transfer money from one online player to another (1 to 1000000). Mutating action.",
            "inputSchema": object_schema(json!({
                "from": {"type": "integer", "minimum": 1},
                "to": {"type": "integer", "minimum": 1},
                "amount": {"type": "integer", "minimum": 1, "maximum": 1000000}
            }), json!(["from", "to", "amount"])),
        }
    ]);
    if !read_only {
        return tools;
    }
    let filtered: Vec<Value> = tools
        .as_array()
        .into_iter()
        .flatten()
        .filter(|tool| {
            !matches!(
                tool["name"].as_str().unwrap_or_default(),
                "pnet_kick"
                    | "pnet_ban"
                    | "pnet_allow"
                    | "pnet_block"
                    | "pnet_unban"
                    | "pnet_maintenance"
                    | "pnet_joins_pause"
                    | "pnet_announce"
                    | "pnet_grant"
                    | "pnet_world_time"
                    | "pnet_world_weather"
                    | "pnet_resource"
                    | "pnet_vehicle_remove"
                    | "pnet_server_restart"
                    | "pnet_server_stop"
                    | "pnet_server_start"
                    | "pnet_vehicle_spawn"
                    | "pnet_economy_transfer"
            )
        })
        .cloned()
        .collect();
    Value::Array(filtered)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server(read_only: bool) -> McpServer {
        let admin = AdminClient::new("http://127.0.0.1:9", "test-token").unwrap();
        McpServer::new(admin, read_only, DEFAULT_MAX_PLAYERS)
    }

    #[test]
    fn initialize_declares_tools() {
        let response = server(false)
            .handle(json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}))
            .unwrap();
        assert_eq!(response["result"]["protocolVersion"], "2024-11-05");
        assert_eq!(response["result"]["serverInfo"]["name"], "pnet-mcp");
        assert!(response["result"]["capabilities"]["tools"].is_object());
    }

    #[test]
    fn tool_list_contains_the_control_plane() {
        let response = server(false)
            .handle(json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}))
            .unwrap();
        let tools = response["result"]["tools"].as_array().unwrap();
        let names: Vec<_> = tools
            .iter()
            .filter_map(|tool| tool["name"].as_str())
            .collect();
        for expected in [
            "pnet_health",
            "pnet_players",
            "pnet_vehicles",
            "pnet_join_policy",
            "pnet_net_guard",
            "pnet_tunnel_probe",
            "pnet_audit_tail",
            "pnet_kick",
            "pnet_ban",
            "pnet_allow",
            "pnet_block",
            "pnet_unban",
            "pnet_maintenance",
            "pnet_joins_pause",
            "pnet_announce",
            "pnet_server_status",
            "pnet_player_detail",
            "pnet_grant",
            "pnet_world_time",
            "pnet_world_weather",
            "pnet_resources",
            "pnet_resource",
            "pnet_vehicle_remove",
            "pnet_server_restart",
            "pnet_server_stop",
            "pnet_server_start",
            "pnet_characters",
            "pnet_vehicle_spawn",
            "pnet_economy_transfer",
        ] {
            assert!(names.contains(&expected), "missing {expected}");
        }
    }

    #[test]
    fn read_only_catalog_hides_mutating_tools() {
        let response = server(true)
            .handle(json!({"jsonrpc": "2.0", "id": 20, "method": "tools/list"}))
            .unwrap();
        let names: Vec<_> = response["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|tool| tool["name"].as_str())
            .collect();
        assert!(names.contains(&"pnet_audit_tail"));
        assert!(names.contains(&"pnet_server_status"));
        assert!(names.contains(&"pnet_player_detail"));
        assert!(names.contains(&"pnet_resources"));
        assert!(names.contains(&"pnet_characters"));
        for hidden in [
            "pnet_kick",
            "pnet_ban",
            "pnet_allow",
            "pnet_block",
            "pnet_unban",
            "pnet_maintenance",
            "pnet_joins_pause",
            "pnet_announce",
            "pnet_grant",
            "pnet_world_time",
            "pnet_world_weather",
            "pnet_resource",
            "pnet_vehicle_remove",
            "pnet_server_restart",
            "pnet_server_stop",
            "pnet_server_start",
            "pnet_vehicle_spawn",
            "pnet_economy_transfer",
        ] {
            assert!(
                !names.contains(&hidden),
                "read-only catalog exposed {hidden}"
            );
        }
    }

    #[test]
    fn new_tools_validate_their_arguments_before_connecting() {
        for (name, arguments, needle) in [
            ("pnet_grant", json!({"id": 3, "amount": 0}), "amount"),
            ("pnet_grant", json!({"id": 3, "amount": 5000000}), "amount"),
            ("pnet_grant", json!({"id": 3, "amount": i64::MIN}), "amount"),
            ("pnet_grant", json!({"id": 3, "amount": i64::MAX}), "amount"),
            ("pnet_world_time", json!({"hour": 24}), "hour"),
            ("pnet_world_time", json!({"hour": 12, "minute": 60}), "minute"),
            ("pnet_world_weather", json!({"index": 9}), "index"),
            ("pnet_resource", json!({"name": "../etc", "action": "start"}), "name"),
            ("pnet_resource", json!({"name": "demo", "action": "explode"}), "action"),
            ("pnet_player_detail", json!({}), "id"),
            ("pnet_vehicle_remove", json!({"id": 0}), "id"),
            ("pnet_vehicle_spawn", json!({}), "model"),
            ("pnet_vehicle_spawn", json!({"model": "../etc"}), "model"),
            ("pnet_vehicle_spawn", json!({"model": "6B13B6B43F959856", "x": 1000000}), "x"),
            ("pnet_economy_transfer", json!({"from": 1, "to": 2, "amount": 0}), "amount"),
            ("pnet_economy_transfer", json!({"from": 1, "to": 2, "amount": 5000000}), "amount"),
            ("pnet_economy_transfer", json!({"from": 0, "to": 2, "amount": 5}), "from"),
            ("pnet_economy_transfer", json!({"from": 1, "to": 2}), "amount"),
        ] {
            let response = server(false)
                .handle(json!({
                    "jsonrpc": "2.0",
                    "id": 30,
                    "method": "tools/call",
                    "params": {"name": name, "arguments": arguments}
                }))
                .unwrap();
            assert_eq!(response["result"]["isError"], true, "{name} accepted bad arguments");
            let text = response["result"]["content"][0]["text"].as_str().unwrap();
            assert!(text.contains(needle), "{name}: {text}");
        }
    }

    #[test]
    fn read_only_blocks_live_management_tools() {
        for (name, arguments) in [
            ("pnet_grant", json!({"id": 3, "amount": 100})),
            ("pnet_resource", json!({"name": "demo", "action": "restart"})),
            ("pnet_server_restart", json!({})),
            ("pnet_server_stop", json!({})),
            ("pnet_server_start", json!({})),
            ("pnet_vehicle_spawn", json!({"model": "6B13B6B43F959856", "x": 1.0})),
            ("pnet_economy_transfer", json!({"from": 1, "to": 2, "amount": 10})),
        ] {
            let response = server(true)
                .handle(json!({
                    "jsonrpc": "2.0",
                    "id": 31,
                    "method": "tools/call",
                    "params": {"name": name, "arguments": arguments}
                }))
                .unwrap();
            assert_eq!(response["result"]["isError"], true, "{name}");
            assert!(response["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("read-only"));
        }
    }

    #[test]
    fn guard_fails_closed_when_join_policy_is_unavailable() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::thread;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let handle = thread::spawn(move || {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buffer = [0u8; 4096];
                let read = stream.read(&mut buffer).unwrap();
                let request = String::from_utf8_lossy(&buffer[..read]);
                let (status, body) = if request.starts_with("GET /v1/health ") {
                    (
                        "200 OK",
                        r#"{"ok":true,"players":2,"tick":10,"anticheat":{}}"#,
                    )
                } else {
                    ("404 Not Found", r#"{"ok":false,"error":"not found"}"#)
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                stream.write_all(response.as_bytes()).unwrap();
            }
        });

        let admin = AdminClient::new(&url, "test-token").unwrap();
        let response = McpServer::new(admin, false, DEFAULT_MAX_PLAYERS)
            .handle(json!({
                "jsonrpc": "2.0",
                "id": 21,
                "method": "tools/call",
                "params": {"name": "pnet_net_guard", "arguments": {}}
            }))
            .unwrap();
        assert_eq!(
            response["result"]["structuredContent"]["status"].as_str(),
            Some("critical")
        );
        assert!(response["result"]["structuredContent"]["findings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|finding| finding["check"] == "join_policy"));
        handle.join().unwrap();
    }

    #[test]
    fn read_only_blocks_mutating_tools() {
        let response = server(true)
            .handle(json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {"name": "pnet_kick", "arguments": {"id": 7}}
            }))
            .unwrap();
        assert_eq!(response["result"]["isError"], true);
        assert!(response["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("read-only"));
    }

    #[test]
    fn missing_arguments_are_tool_errors() {
        let response = server(false)
            .handle(json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": {"name": "pnet_maintenance", "arguments": {}}
            }))
            .unwrap();
        assert_eq!(response["result"]["isError"], true);
        assert!(response["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("enabled"));
    }

    #[test]
    fn net_guard_reads_health_and_join_policy() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::thread;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let handle = thread::spawn(move || {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buffer = [0u8; 4096];
                let read = stream.read(&mut buffer).unwrap();
                let request = String::from_utf8_lossy(&buffer[..read]);
                let body = if request.starts_with("GET /v1/health ") {
                    r#"{"ok":true,"server":"test","players":2,"tick":10,"anticheat":{"rejected_movement":0,"kicked":0}}"#
                } else if request.starts_with("GET /v1/joins ") {
                    r#"{"ok":true,"allowlist_only":false,"allowed":1,"blocked":0}"#
                } else {
                    r#"{"ok":false,"error":"unexpected path"}"#
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                stream.write_all(response.as_bytes()).unwrap();
            }
        });

        let admin = AdminClient::new(&url, "test-token").unwrap();
        let response = McpServer::new(admin, false, DEFAULT_MAX_PLAYERS)
            .handle(json!({
                "jsonrpc": "2.0",
                "id": 5,
                "method": "tools/call",
                "params": {"name": "pnet_net_guard", "arguments": {}}
            }))
            .unwrap();
        assert_eq!(response["result"]["isError"], false);
        assert_eq!(
            response["result"]["structuredContent"]["status"].as_str(),
            Some("ok")
        );
        assert_eq!(
            response["result"]["structuredContent"]["join_policy"]["allowlist_only"].as_bool(),
            Some(false)
        );
        handle.join().unwrap();
    }

    #[test]
    fn every_tool_schema_is_an_object() {
        let tools = tool_definitions(false);
        for tool in tools.as_array().unwrap() {
            assert_eq!(tool["inputSchema"]["type"], "object");
            assert_eq!(
                tool["inputSchema"]["additionalProperties"].as_bool(),
                Some(false)
            );
        }
    }
}
