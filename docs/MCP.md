# Agent MCP tunnel pipeline

`pnet-mcp` is a small stdio [Model Context Protocol](https://modelcontextprotocol.io/)
server for operating a PRAETOR NET shard. It has its own tool set for network
protection and development maintenance. It is separate from the old GNS
`leonida-mp mcp` command. It does not start or stop the operating-system
process; the shard lifecycle tools restart, stop and start the game shard while
the process and its admin listener stay up.

The MCP process talks only to the loopback admin API. A remote operator uses an
SSH local-forward, so the admin port is never opened on the public interface.

```text
MCP client
   │ stdio (JSON-RPC)
pnet-mcp
   │ HTTP 127.0.0.1:<local-port>
SSH local-forward  ── encrypted ──>  remote 127.0.0.1:39002
                                         │
                                    pnet-server admin API
```

## Safety model

- The admin listener must stay on `127.0.0.1`. The MCP client refuses a URL
  that is not a plain `http://` origin.
- The bearer token comes from `PRAETOR_SERVER_TOKEN`. It is never a command
  line argument, never written to the repository and never returned by a tool.
- The MCP server has no shell, file, process or generic HTTP tool. Each tool maps
  to one admin route.
- Mutating tools are explicit. They are rejected and omitted from
  `tools/list` when the process starts with `--read-only`.
- Player output comes from the admin view, which does not include IP addresses.
- The guard is an admin-level protection check: health, tick, capacity,
  anti-cheat counters and join policy. It is not a packet capture or a DDoS
  scrubbing engine. Use a firewall and a scrubbing layer in front of the shard.

It controls a server, not the game: there are no MCP tools for the game client.
For automatic tests in the game see `GAME-TESTS.md` in the [LeonidaMP devkit](https://leonidamp.org/developers/).

## Get it

The LeonidaMP devkit has it ready built from 0.10.9 on: `tools/pnet-mcp.exe`, with
the tunnel script next to it. The source is `crates/pnet-mcp`.

You need a Praetor server of your own and its admin token
(`PRAETOR_SERVER_TOKEN` on the server host). Whoever has that token controls the
server, so never give it to somebody who only wants the tools. For people who help
you run a server, add them as admins on the Owners page instead.

## Build and run locally

```bash
cd praetor-net
cargo build -p pnet-mcp --release
```

Set the admin token in the environment of the MCP client. Do not paste it into
a shell history or a committed configuration file.

```powershell
$env:PRAETOR_SERVER_TOKEN = "<admin token from the server host>"
.\target\release\pnet-mcp.exe --admin-url http://127.0.0.1:39002 --max-players 2048
```

The server must have been started with its admin listener on the same loopback
port, for example:

```bash
pnet-server serve --admin-bind 127.0.0.1 --admin-port 39002
```

Set `--max-players` to the shard's configured `--sessions` value. The default
is 8192, the most a shard can have. The guard uses this value for its capacity finding.

Use `--read-only` for an observer or an AI agent that should only inspect the
shard. The tool catalog then contains only read-only tools:

```powershell
.\target\release\pnet-mcp.exe --admin-url http://127.0.0.1:39002 --read-only
```

## Tunnel pipeline for a remote shard

[`scripts/pnet-mcp-tunnel.ps1`](../scripts/pnet-mcp-tunnel.ps1) starts an SSH
local-forward and then runs `pnet-mcp` on the same stdio streams. The MCP client
sees one command; the wrapper cleans up SSH when the client closes the pipe.

```powershell
cd praetor-net
cargo build -p pnet-mcp --release
$env:PRAETOR_SERVER_TOKEN = "<admin token>"
.\scripts\pnet-mcp-tunnel.ps1 `
    -SshTarget root@your-server `
    -SshKey "$HOME\.ssh\your_key" `
    -LocalPort 39012 `
    -RemotePort 39002 `
    -MaxPlayers 2048
```

The equivalent raw tunnel, for a client that manages SSH itself, is:

```bash
ssh -i ~/.ssh/your_key -o IdentitiesOnly=yes -o ExitOnForwardFailure=yes \
    -N -L 39012:127.0.0.1:39002 root@your-server
```

Then point the client at `http://127.0.0.1:39012`.

An MCP client configuration is normally:

```json
{
  "mcpServers": {
    "praetor-net": {
      "command": "powershell.exe",
      "args": [
        "-NoProfile",
        "-ExecutionPolicy", "Bypass",
        "-File", "C:\\path\\to\\praetor-net\\scripts\\pnet-mcp-tunnel.ps1"
      ],
      "env": {
        "PRAETOR_SERVER_TOKEN": "<set in the client secret store, not in a commit>"
      }
    }
  }
}
```

Add `-ReadOnly` to the wrapper for an observer. Set `-MaxPlayers` to the
shard's configured session cap. Build `target\release\pnet-mcp.exe` first, or
pass `-McpPath` to the wrapper.
The wrapper waits up to 15 seconds for the local port before it starts the MCP
server.

## Tools

| Tool | Access | Purpose |
| --- | --- | --- |
| `pnet_health` | read | Health, tick, players, vehicles, NPCs and anti-cheat counters. |
| `pnet_players` | read | Connected-player admin view. No IP addresses. |
| `pnet_vehicles` | read | Current vehicle snapshots. |
| `pnet_join_policy` | read | Allowlist-only mode plus allow/block counts. |
| `pnet_net_guard` | read | Health, capacity, tick, anti-cheat and join-policy findings with a severity. |
| `pnet_tunnel_probe` | read | Admin reachability and latency through the tunnel. |
| `pnet_audit_tail` | read | Latest admin audit entries for maintenance and incident review. |
| `pnet_kick` | write | Kick one player by numeric id, with an optional reason. |
| `pnet_ban` | write | Disconnect and block one player by numeric id. |
| `pnet_allow` | write | Allow a player name through the join policy. |
| `pnet_block` | write | Block a player name and disconnect matching sessions. |
| `pnet_unban` | write | Lift a ban or a block by name; it also takes the name off the allow list. |
| `pnet_maintenance` | write | Enable or disable allowlist-only joining. Existing sessions stay online. |
| `pnet_joins_pause` | write | Nobody new gets in for now, with a reason they can read. Whoever is on stays, admins get in, and the next restart opens the door again. |
| `pnet_announce` | write | One line from the server to every player. |
| `pnet_server_status` | read | Full live status: state, players, vehicles, NPCs, world clock and weather, allowlist mode, resources. |
| `pnet_player_detail` | read | One online player: health, armor, vehicle, balance, level, XP and admin flag. |
| `pnet_characters` | read | Saved player characters from the character store (up to 200). |
| `pnet_resources` | read | Running resources and the resources on disk that can be started. |
| `pnet_grant` | write | Add or remove money on one online player, between -1000000 and 1000000. |
| `pnet_economy_transfer` | write | Transfer money between two online players, 1 to 1000000. |
| `pnet_world_time` | write | Set the world clock to hour 0-23 and minute 0-59. |
| `pnet_world_weather` | write | Set the weather by index 0-8. |
| `pnet_vehicle_spawn` | write | Spawn one vehicle at x, y, z from its model key (hex or decimal). |
| `pnet_vehicle_remove` | write | Remove one vehicle; its occupants end up on foot. |
| `pnet_resource` | write | Start, stop or restart one resource by name. |
| `pnet_server_restart` | write | Save the world, disconnect everyone and start a fresh shard. |
| `pnet_server_stop` | write | Save the world, disconnect everyone and keep the shard stopped. |
| `pnet_server_start` | write | Start a stopped shard and wait until it accepts players. |

Typical guard-first flow:

1. `pnet_tunnel_probe` confirms that the SSH forward and token work.
2. `pnet_net_guard` returns `status: ok`, `attention` or `critical` and a
   `findings` list.
3. Inspect `pnet_players`, `pnet_vehicles` or `pnet_audit_tail` before acting.
4. Use `pnet_kick`, `pnet_ban`, `pnet_allow`, `pnet_block` or `pnet_unban` only for a named
   player id or name, with a reason.
5. Use `pnet_maintenance` to lock new joins while work is in progress, then
   disable it when the shard is ready.
6. Use `pnet_server_status` for the full live picture (world clock, weather,
   resources) and `pnet_player_detail` before a grant, kick or ban.

`pnet_audit_tail` accepts `{"lines": 50}` and returns at most 200 entries.
It reads the same admin audit file used for kick, ban and policy changes.

`pnet_maintenance` does not kick existing players. To empty a server before
an update, call `pnet_joins_pause` and tell the players with `pnet_announce`:
nobody new gets in, the refused games keep trying by themselves, and after the
restart they are in again. For many servers at once there is
[LeonidaMP Fleet](https://leonidamp.org/fleet/). `pnet_server_restart`,
`pnet_server_stop` and `pnet_server_start` control the game shard inside the
supervisor: the process, its admin listener and `pnet-mcp` stay up. A restart
or stop disconnects every player. All three are rejected when `pnet-mcp` runs
with `--read-only`.

`pnet_vehicle_spawn` validates the model key and each coordinate (finite,
within -100000 to 100000) before it calls the admin API. `pnet_grant` and
`pnet_economy_transfer` enforce the same 1000000 limit as the admin API and the
owner console.

## Admin API additions

`GET /v1/joins` returns the current admission state used by `pnet_join_policy`
and `pnet_maintenance`:

```json
{"ok": true, "allowlist_only": false, "paused": "", "allowed": 2, "blocked": 1, "banned": 1,
 "names": {"allowed": ["ann", "ben"], "blocked": ["mallory"], "banned": ["eve"]}}
```

The existing POST routes remain the only way to change the policy:

- `POST /v1/joins/allow` with `{"name": "...", "reason": "..."}`
- `POST /v1/joins/block` with `{"name": "...", "reason": "..."}`
- `POST /v1/joins/lift` with `{"name": "...", "reason": "..."}`: off every list, a ban too
- `POST /v1/joins/allowlist-mode` with `{"enabled": true}`
- `POST /v1/joins/pause` with `{"on": true, "reason": "..."}`; it is not kept over a restart

`POST /v1/announce` with `{"text": "..."}` shows a line to every player.

`GET /v1/audit?lines=50` returns recent audit entries (maximum 200). It is
read-only and uses the same bearer token as the other admin routes.

Routes used by the live-management and lifecycle tools:

- `GET /v1/status` - full live status (state, players, world, resources)
- `GET /v1/characters` - saved characters (up to 200)
- `POST /v1/players/{id}/grant` with `{"amount": 100, "reason": "..."}`
- `POST /v1/economy/transfer` with `{"from": 1, "to": 2, "amount": 50}`
- `POST /v1/world/time` with `{"hour": 12, "minute": 0}`
- `POST /v1/world/weather` with `{"index": 0}`
- `POST /v1/vehicles/spawn` with `{"model": "6B13B6B43F959856", "position": {"x": 0, "y": 0, "z": 0}}`
- `POST /v1/vehicles/{id}/remove`
- `POST /v1/resources/{name}/{start|stop|restart}`
- `POST /v1/server/{restart|stop|start}` - shard lifecycle; answers 409 when the action does not apply to the current state, 202 when a restart or stop is still in progress after 15 seconds

The admin token routes answer 503 while the shard is stopped or starting,
except `/v1/health`, `/v1/status` and `/v1/server/*`. Site owners use the same
operations through `/v1/owner/*` with their account session instead of the
admin token.

## MCP methods

The server implements `initialize`, `tools/list`, `tools/call`, `ping` and
`shutdown` over JSON-RPC 2.0 on stdio, with MCP protocol version `2024-11-05`.
All tool calls return MCP `content` plus `structuredContent`; a failed tool call
returns `isError: true` and a short message.

## Checks

```bash
cd praetor-net
cargo test -p pnet-mcp
cargo test -p pnet-server
```

The MCP tests cover the URL policy, bearer authentication, admin errors, tool
registration, read-only catalog filtering, read-only rejection, argument
validation, guard success and guard fail-closed behavior. Build `pnet-server`
with the new admin routes before you deploy the binary.
