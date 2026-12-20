# Multi-zone game servers

`pnet-server` has a prototype multi-zone mode for one logical open-world map.
One client-facing **gateway** keeps every player's encrypted UDP session, and
one or more **zone** processes run the authoritative `Core` simulation for
rectangular parts of the map.

```text
client UDP ──▶ gateway (pnet transport, sessions, merged StateFrame)
                  │  authenticated TCP zone RPC (HMAC-SHA256)
                  ├──▶ zone 1 (Core: players, vehicles, NPCs)
                  └──▶ zone 2 (Core: players, vehicles, NPCs)
                         ▲
                         └── zone-to-zone live handoff (TCP)
```

## IDs

Every cluster zone has an id in `1..=4095`; zone `0` is the legacy single
server and keeps ids `1, 2, 3, ...`.

* Player and vehicle ids carry the origin zone in the high 32 bits:
  `(zone_id << 32) | local_id`.
* NPC ids carry the origin zone in the high 12 bits:
  `(zone_id << 20) | local_id`.

The zone tag keeps ids unique after a handoff. It is **not** the current owner:
the gateway keeps a live `player_id -> zone_id` route table and updates it from
each handoff reply. `pnet_core::zone` contains the tag helpers and the
non-overlapping `ZoneMap` used to find the owner of a position.

## Handoff

When a player's position (or their vehicle's position while seated) is outside
the source zone's rectangle, the source zone:

1. exports a `ZoneTransfer` with the full live `Player` record, the vehicle they
   sit in, every occupant of that vehicle, and each occupant's record;
2. sends the transfer to the target zone with an `Import` RPC;
3. removes its copy only after the target zone confirms the import.

The target inserts the exact live records under the same origin-tagged ids. If
the target's `Import` reply is lost, the source retries the handoff on its next
reconciliation tick (every ~250 ms) even when the player stands still. An
all-ids-already-present transfer is treated as a committed replay and refreshes
the target with the source's newer live state; a partial collision is rejected
without changing target state. Route moves reach the gateway in the message
reply or the next event poll. If a player disconnects while a handoff is
uncertain or its moved route has not reached the gateway yet, the source
forwards the `Leave` to the handoff target so no duplicate remains there.

Parked vehicles and vehicles owned by a player staying behind stay in their
zone. Zones disable the 30-second missing-owner sweep, so a parked car survives
its owner walking across a border; normal claimed-vehicle idle cleanup still
runs.

## RPC authentication

Zone RPC uses two separate 32-byte shared keys:

* **Gateway role** (`--gateway-key`): shared by `pnet-server gateway` and every
  zone. It may call `Join`, `Leave`, `Message`, `MessageBatch`, `Welcome`,
  `RawState` and `PollEvents`, plus the gateway admin requests `AdminPlayers`,
  `AdminCharacters`, `AdminKick` and `AdminBan`.
* **Peer role** (`--peer-key`): shared by the zones only. It may call `Import`
  for handoff state and the forwarded `Leave` for a handoff target. It cannot
  join, poll, send messages or read state.

Create both keys once:

```sh
pnet-server cluster-keygen --out keys
```

This writes `keys/rpc-gateway.key` and `keys/rpc-peer.key` (32 raw bytes each;
mode 0600 on Unix) and refuses to overwrite existing key files. A key file can
also hold 64 hex characters. Every zone needs both files; the gateway needs
only `--gateway-key`. Do not give the peer key to the gateway, and use different
keys for the two roles.

Every connection must complete a mutual HMAC-SHA256 challenge-response
handshake before any RPC frame is accepted. The server sends a random 32-byte
nonce. The client sends its role, a random 32-byte nonce and a proof bound to
both nonces and the role. The server checks the proof with the key for that
role and returns its own proof. Both sides then derive separate request and
reply keys from the nonces. Each frame has a monotonic 64-bit sequence number
and an HMAC-SHA256 tag over the sequence, length and payload. A bad handshake,
wrong tag, wrong sequence or request that the role may not use is rejected.
The zone RPC protocol version is 3 (3 added `MessageBatch`, see
[Message forwarding](#message-forwarding)). A gateway and zones of different
versions refuse each other at the first frame, so update them together.

The payloads are authenticated but not encrypted. The gateway `Join` request
carries the client's account session token, so keep zone RPC on a trusted
network or run it through an encrypted tunnel.

## Gateway snapshots

The gateway runs a background poller per zone that caches `RawState`, queued
zone events and route moves. Tick and snapshot passes read those caches, so a
slow or dead zone does not block input or snapshots for players in the other
zones. A dead zone's last cached players and vehicles stay visible and its
events pause until the poller reconnects. Messages use a short request timeout,
and a leave that cannot reach its zone is queued and retried by the poller when
the zone answers again.

The gateway merges the cached players, vehicles and NPCs, deduplicating ids
with the live route table, and builds one shared protocol-10 `StateFrame` for
all clients.

The merged view is built once per change, not once per client or call. Every
new `RawState` from a poller bumps a shared generation counter; the first
snapshot pass after a bump merges the zones, indexes players and vehicles in a
grid whose cell is the interest radius (a protocol-9 snapshot looks at the 3×3
cells around the player instead of every entity), and builds the `StateFrame`
lazily on first use. Passes in between reuse it. Each zone's whole state is
fetched at twice the snapshot rate (`500 / --snapshot-hz` ms, 15–50 ms; 25 ms
at 20 Hz); events, route moves and retried leaves are still polled every 15 ms. This lets a client see players and vehicles in a neighbouring zone
across the border without reconnecting. Protocol 9 snapshot requests and NPC
batches are also built from the merged cache within the normal interest radius
and caps. The gateway replaces the zone's Welcome `server_name`, `tick_hz` and
`snapshot_hz` with its own.

## Message forwarding

Client messages (movement samples, vehicle and NPC data, chat, events) never
wait for a zone on the gateway's packet loop. `message()` puts each one in a
queue for the zone that owns the player and returns. One forwarder thread per
zone, on its own authenticated connection, takes what is queued (up to 8,192
messages or 4 MiB) and sends it as one `MessageBatch` request. The zone handles
the messages in arrival order, runs one rebalance (border check) for the whole
batch, and replies with every resulting frame and route move. The forwarder
puts them in the zone cache, and the gateway's next tick sends the frames and
applies the moves, as for polled events.

Before this (0.10.7 review), every message was one blocking round trip to the
zone on the packet loop, and each one also ran a rebalance over every player of
the zone. With 1,000 game clients sending 10 movement samples a second, that
froze the gateway for up to 4 s at a time (snapshots at 15.7 Hz instead of 20,
a 1.2 s gap for every client, 21,662 packets dropped). With batching the same
run holds 20 Hz, its longest gap is 77 ms and nothing is dropped.

Details:

* A queue holds at most 800,000 messages per zone (about 10 s of 8,000 players
  at 10 Hz); past that new messages are dropped and counted. The frame queue a
  zone's replies go through holds 16,384 frames (dropped frames are counted).
* The forwarder link waits up to 3 s for a batch reply (a zone busy with a
  join ramp and handoffs answered a 5,875-message batch in 0.9 s). It does not
  decide zone health: the state poller does (750 ms). Messages for a zone the
  poller marks down are dropped until it answers again.
* Replies to messages (a pong, a vehicle claim answer) leave on the next gateway
  tick, up to one tick (33 ms at 30 Hz) later than before.
* A message queued just before its player crosses to another zone goes to the
  old zone, which no longer has the player and drops it. Movement makes up for
  itself on the next sample; a reliable event sent in that moment can be lost.
* Every 10 s each forwarder logs one `cluster message forwarding` line:
  messages and batches a second, average and largest batch, average and longest
  round trip, queue length and peak, failed messages, messages dropped for a
  full queue and frames dropped.

The single `Message` request still works (one message, one rebalance) for
tools and tests.

## Gateway options

Besides the zone map (`--map`), the zones (`--zone`) and `--gateway-key`, the
gateway takes the client-facing options of `serve`, with the same meaning:

| Option | Default | Meaning |
|---|---|---|
| `--bind`, `--port` | `127.0.0.1`, `39001` | Client UDP address |
| `--key`, `--public-key` | `keys/server.key`, next to it | The pinned server identity |
| `--sessions` | `2048` | Most client sessions |
| `--tick-hz`, `--snapshot-hz` | `30`, `20` | Gateway tick and snapshot rates (they replace the zone's in Welcome) |
| `--radius`, `--entities` | serve's | Player interest radius and cap per snapshot |
| `--vehicle-radius`, `--vehicles` | serve's | Vehicle interest radius and cap |
| `--snap-threads`, `--handshake-workers` | `8`, `8` | Snapshot and handshake threads |
| `--hs-per-ip` | `100000` | Handshake attempts per IP per second (loopback is not counted) |
| `--join-public-key`, `--allow-open` | none | A non-loopback bind needs signed join tokens or an explicit `--allow-open` |
| `--master-url`, `--master-token`, `--master-official-token`, `--master-interval` | off | Registry heartbeat, as `serve` (tokens also from the environment) |
| `--public-address`, `--region`, `--registry-name`, `--registry-version` | detected, `Community`, `--name`, crate version | What the registry shows |
| `--metrics`, `--metrics-bind`, `--metrics-port` | off | Loopback Prometheus endpoint (needs the admin token) |
| `--admin-port`, `--admin-bind`, `--audit-log` | 39010 with a token | Gateway admin API (below) |
| `--report` | none | JSON report at exit |
| `--initial-zone` | the zone with (0, 0) | Where new players join |

The gateway logs its view limits, whether the registry is on and the zones at
start, and a status line a second unless `--quiet`.

## Accounts, characters and progression

Zones can use the same account database and progression backup as serve mode.
All these features are optional; without `--database-url` and
`PRAETOR_DATABASE_URL`, zones create name-based players exactly as before.

* **Progression file.** `--progression PATH` defaults to `progression.json`.
  Each zone loads it at startup and saves every 30 seconds and on shutdown.
  When several zones share one file, a save takes an operating-system lock on
  a small lock file next to it and merges the records already on disk, keeping
  the newest timestamp for each player.
* **Account database.** `--database-url URL` (or `PRAETOR_DATABASE_URL`) turns
  on accounts and characters. The zone connects to MariaDB/MySQL with the same
  schema as `pnet-server serve`, loads active sessions and character rows, and
  starts one background character writer. The gateway passes the client's
  Hello session token to the initial zone in its `Join` RPC. A zone with a
  database requires a valid token and loads the character by account, never by
  the requested Hello name.
* **Cluster id.** Every zone in one cluster must use the same `--cluster-id`
  (default `cluster`) when they share a database. Each zone announces itself
  as `CLUSTER_ID/zone-ID`. Handoff imports carry the account owner and live
  values; the target zone saves the character at handoff and on leave, and the
  account sync does not treat the source zone's old online row as a competing
  login. Other `serve` shards on the same database still treat the cluster as
  another shard.
* **Character save points.** A character is saved when the player leaves a
  zone, every 30 seconds, on live handoff to another zone, and on zone
  shutdown. The target zone of a handoff owns the character row and keeps its
  account name mapping, even if it started before the account existed.
* **Zone admin and login API.** Like serve mode, a zone can start the loopback
  admin/account HTTP API when `PRAETOR_SERVER_TOKEN` is set
  (`/v1/auth/register`, `/v1/auth/login`, `/v1/auth/check`, `/v1/auth/refresh`,
  `/v1/characters`, `/v1/players`, and the other admin routes). With a
  database the token is required for account logins, like serve mode. The
  default port is `39002 + (zone id - 1)` (39002 for zone 1); `--admin-port
  PORT` overrides it. Pass `--no-admin` to keep database auth without opening
  a zone admin listener; another zone or process must then serve account
  logins and the other admin routes. Sessions issued through one zone are
  shared through the database; other zones pick them up within about two
  seconds. A client waits up to three seconds on an unknown token, like serve
  mode. Without a token the API stays off with a warning.
* `--starting-balance` and `--admins` have the same meaning as in serve mode.

Example with accounts on two zones and login on zone 1:

```sh
export PRAETOR_SERVER_TOKEN=change-me
pnet-server zone --id 1 --port 41001 \
  --map 1=-1000,-1000,100,1000 --map 2=100,-1000,1100,1000 \
  --peer 2=127.0.0.1:41002 \
  --gateway-key keys/rpc-gateway.key --peer-key keys/rpc-peer.key \
  --database-url "$PRAETOR_DATABASE_URL" \
  --cluster-id prod --progression progression.json \
  --admin-port 39002

pnet-server zone --id 2 --port 41002 \
  --map 1=-1000,-1000,100,1000 --map 2=100,-1000,1100,1000 \
  --peer 1=127.0.0.1:41001 \
  --gateway-key keys/rpc-gateway.key --peer-key keys/rpc-peer.key \
  --database-url "$PRAETOR_DATABASE_URL" \
  --cluster-id prod --progression progression.json \
  --no-admin
```

The gateway needs no database flags. Zone 2 uses `--no-admin`, so only zone
1 serves the account/login API on port 39002; both zones still share accounts
through the database. Players sign in through zone 1's account API and pass
the session token to the client; the gateway forwards it on join. The gateway
admin endpoint for players, kick, ban and characters uses the same admin token
and `--admin-port PORT` (default 39010 when the token is set; pass another
port when 39010 is in use).

## Gateway admin API

The gateway can serve one loopback admin endpoint for cluster operations, so
zones do not need their own admin ports for these actions. Set the admin token
(any existing admin token variable, such as `PRAETOR_SERVER_TOKEN`) and pass
`--admin-port PORT` to `pnet-server gateway`. Without `--admin-port`, a set
token uses port `39010`, which does not collide with the zone 1 login API on
39002. The bind address defaults to `127.0.0.1`; a non-loopback address is
refused. Without a token the endpoint stays off.

The endpoint uses the same bearer token check as the other admin APIs and
forwards over the authenticated zone RPC:

* `GET /v1/players` returns the player admin views from every zone, merged by
  player id.
* `GET /v1/characters` returns character rows from the zones, keeping the
  newest row for each account or name (at most 200). If no zone has a
  character database, the reply is `503` with `no character database is
  configured`.
* `POST /v1/players/{id}/kick` and `POST /v1/players/{id}/ban` send the action
  to the zone that owns the player. If the route is missing or stale during a
  handoff, the gateway tries the other zones. The audit log records the action
  under `--audit-log` (default `logs/admin-audit.log`).
* An unknown player returns `404` with `{"ok": false}`. A missing or wrong
  bearer token returns `401`.

Other admin and account routes (`/v1/auth/*`, `/v1/joins/*`, `/v1/vehicles`,
`/v1/economy/*`) are not served by the gateway. Use a zone admin API for those
and for account login/registration. Keep the admin listener loopback-only.

## Run an example cluster

Create a server keypair and cluster RPC keys once:

```sh
pnet-server keygen --out keys
pnet-server cluster-keygen --out keys
```

Start two zones. Zone 1 covers `x < 100`, zone 2 covers `x >= 100`:

```sh
pnet-server zone --id 1 --port 41001 \
  --map 1=-1000,-1000,100,1000 --map 2=100,-1000,1100,1000 \
  --peer 2=127.0.0.1:41002 \
  --gateway-key keys/rpc-gateway.key --peer-key keys/rpc-peer.key

pnet-server zone --id 2 --port 41002 \
  --map 1=-1000,-1000,100,1000 --map 2=100,-1000,1100,1000 \
  --peer 1=127.0.0.1:41001 \
  --gateway-key keys/rpc-gateway.key --peer-key keys/rpc-peer.key
```

Start the gateway:

```sh
PRAETOR_SERVER_TOKEN=change-me pnet-server gateway --port 39001 \
  --key keys/server.key --gateway-key keys/rpc-gateway.key \
  --admin-port 39002 \
  --map 1=-1000,-1000,100,1000 --map 2=100,-1000,1100,1000 \
  --zone 1=127.0.0.1:41001 --zone 2=127.0.0.1:41002
```

The gateway admin API serves players, kick, ban and character requests on
`--admin-port` when the admin token is set. Without a database the zones do not
need an admin token or admin ports.

New players join the zone that contains `(0, 0)` unless `--initial-zone` is
given. `pnet-server gateway` keeps the normal pnet handshake, encryption,
reliable channel and protocol-10 state wire.

## Prototype limits

* Client messages are batched to the zones (see Message forwarding): replies
  can come one gateway tick later, and a message sent in the instant of a zone
  crossing can be lost.
* The zone RPC is bincode over TCP. Handshakes and frames are authenticated
  with HMAC-SHA256 and sequence numbers, but payloads are not encrypted; use a
  trusted network or an encrypted tunnel.
* The gateway admin API serves only players, kick, ban and characters. Zone
  admin APIs still serve account login/registration and the other admin
  routes; a zone with a database needs the admin token for its login API unless
  it runs with `--no-admin` (then another zone or process must serve logins). A
  zone admin API only changes players in that zone, while characters and
  sessions are shared through the database. Mods, resources, appearance
  storage, PvP damage and Lua/JavaScript extensions still run only in `serve`
  mode.
* Account session tokens travel in the zone `Join` RPC payload, which is
  authenticated but not encrypted, so keep the zone RPC on a trusted network or
  an encrypted tunnel.
* Without a database, progression backup is a shared JSON file; with a
  database it is only a backup. Zones do not load character rows on every
  join; they use startup rows plus the two-second shared-database sync.
* The gateway merges global `RawState` from every zone per snapshot pass. It is
  correct for border visibility, but it is not yet the final per-zone halo
  frame design for very large populations.
* A dead zone's cached entities freeze on screen until the zone returns; there
  is no cross-gateway failover or zone replacement.
* Protocol 10 is the intended cluster wire. Protocol 9 snapshots and periodic
  NPC batches also use the merged cache, with the legacy radius limits.
* Cross-zone voice targeting, NPC ownership handoff, player damage and script
  events are local to a zone. Chat broadcasts from a zone are relayed globally
  by the gateway.
* Parked vehicles stay in the zone where they were left and expire by the
  normal claimed-vehicle idle timeout, not when their owner crosses a border.
* One gateway owns the route table; several gateways sharing a set of zones are
  not coordinated.
* `pnet_core::handoff` and `handoff_transport` remain the signed two-shard
  service used by `pnet-server serve --handoff-port`; the zone cluster uses the
  live `Core` transfer described above.

## Shard 2: the cluster as an option for testing

> This section and the next describe how the LeonidaMP game project runs this
> prototype; the workflows and scripts named here are in the LeonidaMP
> repository (github.com/LeonidaMP/LeonidaMP), and the environment variables
> there use the `LEONIDAMP_` prefix where this repository uses `PRAETOR_`.

The LeonidaMP VPS can run this prototype on **Shard 2** (UDP 49250) for
temporary testing. It is **off by default**: Shard 2 normally runs
`leonidamp-pnet2` (`serve`), and the official server (`leonidamp-pnet`, UDP
49251) is never part of it.

Switch it with the GitHub workflow **Deploy Shard 2 (zone cluster option)**
(`.github/workflows/deploy-pnet-shard2.yml`, run by hand):

| Input | Default | Meaning |
|---|---|---|
| `cluster` | `off` | `on`: build `pnet-server` from the chosen ref and run the cluster on Shard 2. `off`: the normal Shard 2 server again. `status`: print what runs. |
| `split_x` | `-322.8` | The zone border: zone 1 is west of this x, zone 2 east of it |

`on` runs `scripts/deploy-pnet2-cluster-vps.sh`, which sends
`scripts/pnet2-cluster-remote.sh` to the VPS. There it:

1. installs the binary as `/opt/leonidamp/pnet2/bin/pnet-server` (its own copy:
   the official server's `/opt/leonidamp/pnet/bin` is not touched), keeping a
   dated backup;
2. creates the zone RPC keys once in `/opt/leonidamp/pnet2/keys/cluster`
   (`cluster-keygen`, owner `leonidamp`, mode 0600);
3. writes three units: `leonidamp-pnet2-zone1` and `leonidamp-pnet2-zone2`
   (loopback TCP 41101 and 41102) and `leonidamp-pnet2-gateway` (UDP 49250 with
   Shard 2's server key, name, registry entry and view limits, region
   "Shard 2 (zones test)", admin API on 39004, metrics on 39194);
4. starts the zones, stops and disables `leonidamp-pnet2`, starts the gateway,
   and waits until the gateway holds UDP 49250 and the registry lists Shard 2
   at the release version with the new region;
5. writes the marker `/opt/leonidamp/pnet2/CLUSTER_ON`.

If any step fails it prints the last journal lines of the three units, stops
them and starts `leonidamp-pnet2` again. `off` does the same on purpose.

While the marker is there, **Deploy Praetor** (the release deploy) updates the
cluster with the new build, at the same border, instead of starting
`leonidamp-pnet2` on the gateway's port. Without the marker it deploys Shard 2
as before.

The Shard 2 zones run **without the account database** (no `server.env` in
their units): a database zone refuses a join without an account session token,
and the load-test bots have none. Players on the cluster are name-based, with
progression in `/opt/leonidamp/data2/cluster-progression.json`. The gateway
reads `server.env` and `pnet.env` for the registry and admin tokens only.
Mods, resources, appearance storage, PvP damage and scripts do not run in
cluster mode (see Prototype limits).

Logs: `journalctl -u leonidamp-pnet2-gateway` (a status line a second and the
forwarder lines every 10 s), `-u leonidamp-pnet2-zone1`, `-u leonidamp-pnet2-zone2`.

## Load test with real bots

The workflow **Load test (real bots on the VPS)**
(`.github/workflows/pnet-loadtest.yml`) runs `pnet-load` on the VPS itself:
every bot is a real encrypted UDP client that sends 10 movement samples a
second and checks the server's echo of its own position.

| Input | Default | Meaning |
|---|---|---|
| `runs` | `both` | `cluster` (Shard 2, needs the cluster on), `baseline`, or both (cluster first) |
| `clients` | `8000` | Bots |
| `cluster_seconds`, `baseline_seconds` | `600`, `180` | Measured seconds after every bot is in |
| `center`, `height` | `-322.8,45.6`, `3.4` | Where the swarm stands in the game world |
| `spacing`, `wander` | `3`, `1.5` | Metres between bots, radius of each bot's walking circle |
| `threads` | `16` | pnet-load threads |

* **cluster**: the bots join Shard 2 on `127.0.0.1:49250` with Shard 2's
  pinned key. The run is long so game clients can join Shard 2 and stand in the
  swarm meanwhile (the LeonidaMP harness part `VIEW` does this and logs what
  each game is sent and draws).
* **baseline**: a temporary `serve` with Shard 2's limits on
  `127.0.0.1:49290`, with the cluster's binary and an empty environment (no
  database, registry or admin token), stopped at the end.

The bots run at `nice 10` so the game servers on the box keep the CPU first.
Loopback handshakes are not charged to the per-IP budget, so 8,000 bots on the
box do not wait on `--hs-per-ip 32`. Every 5 s the run records each server
process's CPU (from `/proc`) and memory, the gateway's metrics and the load
average. The job log ends each run with a `SUMMARY` line:

* the bots' report (connected, synced, saw other players, snapshot rate
  p05/p50, longest gap, round trip, handshake times, bandwidth per client,
  keyframes, NACKs, stale or malformed frames);
* the server's status lines while every bot was in (CPU, loop lag, snapshot
  pass time, Mbit/s, receive drops, tick rate, loop split, frame build time);
* cores and memory per process (gateway and each zone, or the baseline server);
* the gateway's last forwarder lines and the warnings of each unit.

Everything (the bots' JSON report, journals, samples) is in the `loadtest`
artifact.

`pnet-load` options for a swarm a game client can look at:

| Option | Default | Meaning |
|---|---|---|
| `--plane` | `xz` | `xz`: the old benchmark layout (x and z vary, y = 0). `xy`: the game's map plane, height in z |
| `--center X,Y` | `0,0` | Grid centre (with `--plane xy`) |
| `--spacing` | `20` | Metres between grid neighbours, 100 per row |
| `--wander` | `6` | Radius of each bot's slow walking circle |
| `--height` | `0` | Height of the swarm (with `--plane xy`) |

With `--plane xy` the centre and height are game coordinates (z up). The client
sends y-up positions and turns them into the game's (`proto8::to_game_position`
swaps y and z), so the bots walk on the map at that height. (Before this was
fixed, `xy` put each bot's row into the height: the first 8,000-bot run stood as
a wall up to about 120 m tall instead of on the street.)

A local run of the same shape:

```sh
pnet-server cluster-keygen --out keys
M="--map 1=-8000,-8000,-322.8,10000 --map 2=-322.8,-8000,8000,10000"
pnet-server zone --id 1 --port 41101 $M --peer 2=127.0.0.1:41102 \
  --gateway-key keys/rpc-gateway.key --peer-key keys/rpc-peer.key --no-admin &
pnet-server zone --id 2 --port 41102 $M --peer 1=127.0.0.1:41101 \
  --gateway-key keys/rpc-gateway.key --peer-key keys/rpc-peer.key --no-admin &
pnet-server gateway --port 49250 --key keys/server.key --gateway-key keys/rpc-gateway.key $M \
  --zone 1=127.0.0.1:41101 --zone 2=127.0.0.1:41102 --sessions 8000 \
  --radius 350 --entities 64 --vehicle-radius 450 --vehicles 128 &
pnet-load --server 127.0.0.1:49250 --public-key keys/server.pub --protocol game \
  --clients 1000 --plane xy --center=-322.8,45.6 --spacing 3 --wander 1.5 --height 3.4 \
  --seconds 30 --steady --report load.json
```

## Load test results (19 December 2026)

The LeonidaMP VPS: two Xeon E5-2680 v4 (56 threads), shared with other
services (load average 17–33 during the runs; one packet seal took 1,660 ns
there against about 600 ns on a desktop). 8,000 `pnet-load` bots on the same
box (nice 10), protocol 10, 10 movement samples a second, 3 m apart on the
street at (-322.8, 45.6); zone border through the middle of the swarm. Two real
game clients (protocol 9) stood in the swarm during the cluster run.

| 8,000 bots | Cluster (gateway + 2 zones) | `serve` baseline |
|---|---|---|
| Connected / synced | 8,000 / 7,164 | 8,000 / 8,000 |
| Join ramp | hit the 300 s limit | 2.7 s |
| Snapshot rate | 3.9 Hz average, median 0 | 7.1 Hz (p05 7.1) |
| CPU | gateway 5.8 cores (9.3 peak), zones 0.3 and 0.4 | 9.8 cores |
| Loop | 87 % in the tick phase, stalls up to 8.7 s | 65 % snapshots, 34 % packets |
| Receive drops | 3.9 million | 90,000 |
| Round trip p50 | – | 139 ms |

With about 1,000 bots (the first run, stopped by the shell's file limit) both
held 19–20 Hz: the cluster at 19.3 Hz (2.7 gateway cores, 344 ms longest gap),
`serve` at 20.0 Hz (1.7 cores, 70 ms).

What the runs showed, in order of weight:

1. **The gateway's tick is the cluster's limit at 8,000.** The zones stay
   light; the gateway spends its loop applying zone events and frames. Next
   step: count and time what `ClusterBackend::tick` and the frames it returns
   cost per tick (broadcast versus targeted frames, handoff events), then cut
   the fan-out of broadcast frames to 8,000 reliable channels.
2. **Handoff contention at the border.** Both zones log "zone handoff busy"
   retries when players cross both ways at once (bots walking circles across
   the border); each retry is another round trip and its events.
3. **`serve` on this box tops out near 7 Hz at 8,000**, CPU-bound in the
   snapshot pass (95 ms a pass), with every bot in sync.
4. **NPC batches for every player.** With any protocol 9 client present the
   backends built and serialised an NPC batch for every player ten times a
   second, then dropped all but the protocol 9 ones. Fixed:
   `GameBackend::periodic_for` builds them only for protocol 9 sessions.
5. **Player counts are per zone.** Games are told each zone's count, not the
   cluster's total.
6. **The game draws only players with an identity.** Each game client was sent
   its 63–64 nearest bots (all within 30 m, 0 bad frames), but the adapter makes
   a body only once a player has published a model or character, and the bots
   publish none. To see a swarm rendered, the bots need a model (a `pnet-load`
   option) or the adapter a placeholder body until the identity arrives.
7. Two game instances at 1440p on one PC ran at 4–20 frames a second (the
   title's world at 34–39 % of real time): a client-side limit, not the network.
