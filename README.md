<p align="center">
  <a href="docs/banner.png"><img src="docs/banner.png" alt="PRAETOR NET, the game networking stack of the future" width="100%"></a>
</p>

<h1 align="center">PRAETOR NET / pnet</h1>

<p align="center">
  <strong>The game networking stack of the future.</strong><br>
  Encrypted raw UDP, and a multiplayer server that shares one world among a cluster of zones.
</p>

<p align="center">
  <a href="#quick-start">Quick start</a> ·
  <a href="#what-is-in-it">What is in it</a> ·
  <a href="#how-much-it-carries">How much it carries</a> ·
  <a href="#run-a-server">Run a server</a> ·
  <a href="#put-it-into-a-game">Put it into a game</a> ·
  <a href="#security">Security</a>
</p>

<p align="center">
  <em>Version 0.6.1 · Rust · AGPL-3.0-or-later · public preview</em>
</p>

pnet is a library and a server in one repository.

- **The library, `pnet-core`,** gives a game encrypted connections over UDP: a post-quantum handshake, state that is always fresh and
  never held up by a lost packet, a small channel for what must arrive, and a client that you call from your own loop.
- **The server, `pnet-server`,** runs a world with players, vehicles, NPCs, chat and voice. It has scripts in Lua and JavaScript that
  change while people play, other maps than the game's own, accounts, bans and an admin API. One command starts it. It cuts the world into
  zones, each a process of its own, and moves their borders to where the crowd is. Players see, hear, hit and drive each other across them.

[LeonidaMP](https://leonidamp.org) runs on it: three ports of one game, the official servers, and those that players host themselves. This
repository has no game in it, and no launcher, mod or map.

## Quick start

You need Git and a current stable Rust (it is built and tested with 1.97) on Linux, Windows or macOS.

```bash
git clone https://github.com/nobody71004/praetor-net.git
cd praetor-net
cargo build --release

./target/release/pnet-server keygen --out keys          # the server's key pair
./target/release/pnet-server serve --key keys/server.key --port 39400
```

That is a whole server on your own machine: a gateway and its zones. In a second terminal, 200 programs join it as players, each with a
socket and a handshake of its own. They walk about and check that the server has them where they are:

```bash
./target/release/pnet-load --server 127.0.0.1:39400 --public-key keys/server.pub \
  --protocol game --clients 200 --threads 8 --seconds 12
```

It ends with a report. `welcomed` says how many got in, `synced` how many were in step with the server, and `snapshot_hz` how many updates a
second each of them had: 59 on a small machine.

## What is in it

| Part | What it does |
| --- | --- |
| **Handshake** | X-Wing (ML-KEM-768 and X25519) to a key that the client knows beforehand, and an ephemeral X25519 exchange for forward secrecy. A stateless cookie comes first, so a forged address costs the server nothing |
| **Packets** | ChaCha20-Poly1305, 37 bytes around each one, protection against replay, new keys while the connection goes on |
| **State** | Each player gets what is in his range, everybody in it however many they are: 30 updates a second, 60 while the server has room to spare. Deltas against what he has confirmed; congestion control and pacing for each connection |
| **Messages** | A reliable, ordered channel with selective acknowledgements and three classes of urgency; large messages in fragments |
| **New addresses** | A player whose address changes keeps his connection, once the new address has answered a challenge |
| **The cluster** | 2 to 16 zones by the machine, up to 16 network fronts on one port (Linux), borders that follow the crowd. A zone that dies is started again while the others play on. When the machine gets full, snapshots become smaller first and rarer then, evenly for everybody |
| **The world** | Players, cars with seats and damage, NPCs that each game runs a share of and hands on, hits, chat, voice by distance, time and weather, markers on the map |
| **Scripts** | Lua 5.4 and JavaScript, on the server and in the games. A saved file runs within a second; a mistake changes nothing and is told with file and line |
| **Maps** | More worlds than the game's own, from [multimap](https://github.com/LeonidaMP/multimap): `.glb`, `.fbx`, `.obj`, `.bsp` and others. Players get the pieces around them while they walk |
| **Who is who** | Signed tickets of an account service (Ed25519), or names only. Characters in MariaDB or MySQL if you want them. Bans go by name and account |
| **Running it** | Admin API with an audit log, admins with roles, announcements, a door that can be closed while everybody stays, Prometheus metrics, and an [MCP server](docs/MCP.md) for AI tools |
| **Beside it** | `pnet-gns`, a drop-in for Valve's GameNetworkingSockets; `pnet-load`, which plays thousands of real clients |

## How much it carries

Players who move, 15 % of them in cars, all in one world. Server and players ran on one machine (56 threads of a Xeon E5-2680 v4), and
half of it was busy with other people's servers. Updates a second for each player (0.4.0, 23 and 24 December 2026):

| Players | Cluster | One process | GNS |
| ---: | ---: | ---: | ---: |
| 2,000 | **30.0** | 19.9 | 0.4, a fifth lost |
| 4,000 | **30.0** | 17.6 | |
| 8,000 | **25.6** | 8.5, ¾ in step | |
| 16,000 | **15.5** | | |
| 30,000 | **7.9**, all in step | | |
| 60,000 | **2.8**, 99 % in at the end | | |

GNS is Valve's GameNetworkingSockets with the server that LeonidaMP had before. In the cluster everybody gets all players in range, here up
to 480 of them; the other two send the nearest few dozen. From 16,000 players on that machine was full.

What this does not show: these players are programs, on the server's own machine. Nobody has played with thousands of people over the
internet yet. An early build, with 2,000 clients on a real long-distance line and loss and jitter added, gave 2.4 updates a second and failed
our own bar of 15. And 60,000 players in one world means a server that does not fall over; on one machine it is no smooth game.

All runs, with their raw files and how to repeat them: [ZONE_SERVERS.md](docs/ZONE_SERVERS.md#load-test-results-23-and-24-december-2026-040)
for the cluster, [CAPACITY.md](docs/CAPACITY.md) for one process (8,192 clients at 17.4 updates a second) and for long lines.

## How it works

```mermaid
flowchart TB
    P["Players"] <-->|encrypted UDP| F["Gateway, 1 to 16 fronts<br/>sessions, snapshots, names, scripts"]
    F --- D[("characters, bans, maps")]
    F <-->|encrypted links| A["Zone 1<br/>players, cars and NPCs<br/>of its part of the map"]
    F <--> B["Zone 2"]
    F <--> C["Zone n"]
    A <-.->|who crosses the border| B
    B <-.-> C
```

The gateway holds the connections. It decrypts what comes in, gives each message to the zone that has the player, and builds everybody's
picture of the world out of what the zones report. A zone runs its part of the map and decides there: who moved how far, who hit whom, who
sits in which car. Somebody who crosses a border is handed over in two steps and stays in step meanwhile.

State is thrown away when it is old: a lost packet is not sent again, the next one has something newer. Only what must arrive is
repeated, such as a join, a hit or a line of chat.

`serve --legacy` runs the same world as one process, the way it was until 0.2.0.

More: [the cluster](docs/ZONE_SERVERS.md), [the architecture](docs/ARCHITECTURE.md), [every byte on the wire](docs/WIRE.md),
[zones on several machines](docs/SCALE.md).

## Run a server

```bash
./target/release/pnet-server serve --bind 0.0.0.0 --port 49251 --key keys/server.key \
  --name "My city" --players 2048 --allow-open \
  --master-url https://leonidamp.org/leonidamp
```

`--allow-open` lets in whoever has `server.pub`. Without it, a server that other machines can reach wants signed join tokens
(`--join-public-key`; `pnet-server token` makes them). `--master-url` puts it on a public list, which hands out `server.pub` too. Keep
`server.key` to yourself: whoever has it can pretend to be your server.

The options that most servers need. `pnet-server serve --help` has all of them, and [ZONE_SERVERS.md](docs/ZONE_SERVERS.md#gateway-options)
explains the rest.

| Option | Without it | What it is for |
| --- | --- | --- |
| `--bind`, `--port` | `127.0.0.1`, `39400` | Where players connect, UDP |
| `--players` | 2,048 places | How many can be on, up to 65,536 |
| `--zones`, `--fronts` | by the machine, `1` | How the cluster is cut |
| `--snapshot-hz` | `30` | Updates a second, twice as many while there is room |
| `--hs-per-ip` | `32` | Joins a second from one address; this machine itself is not counted |
| `--resources`, `--mods-dir` | `resources`, `mods` | Lua and JavaScript, and mods that are only data |
| `--no-hot-reload` | off | Leaves scripts alone when their files change |
| `--maps`, `--maps-port`, `--maps-begin` | the folder `maps`, the port's number as TCP, the game's own world | Other maps |
| `--accounts-url` | `https://leonidamp.org/api/account` | Whose sign-ins count. `off`: names only |
| `--require-account` | off | Only lets in who is signed in |
| `--database-url` | none | MariaDB or MySQL for characters |
| `--admins`, `--owners` | nobody | Names with the admin menus, and accounts that manage the server from the web |
| `--moderation` | `moderation.json` | Bans, blocked names, the allow list |
| `--admin-bind`, `--admin-port` | `127.0.0.1`, `39002` | The admin API. It is off until `PRAETOR_SERVER_TOKEN` is set |
| `--metrics`, `--metrics-port` | off, `39003` | Prometheus, on this machine only |

Before you open it to the world:

- Open only the UDP port, and the TCP port of the maps if you have some. The admin port stays on the machine.
- Do not run it as root, and give the system bigger buffers for many players: [OPERATING.md](docs/OPERATING.md) has a service for
  systemd, what the keys are for, and what the numbers in the server's report mean.
- Many servers at once: [LeonidaMP Fleet](https://github.com/LeonidaMP/fleet) updates them, watches them and backs them up.

### Scripts

A folder below `resources` with a `resource.json` that names its scripts. Save it, and it runs.

```json
{ "description": "Says hello", "version": "1.0.0", "server_scripts": ["server.lua"] }
```

```lua
on("playerJoined", function(id, name)
  sendChat(id, "Welcome, " .. name)
end)

registerCommand("where", function(id)
  local at = getPlayerPosition(id)
  if at then sendChat(id, string.format("You are at %.0f, %.0f", at.x, at.y)) end
end)
```

What scripts can do, with examples in both languages: [the scripting docs of LeonidaMP](https://leonidamp.org/developers/docs/scripting.html).

### Maps

Put a map into `maps` while the server runs. It becomes a place far out in the same world that everybody shares, and a few seconds later
players can go there.

```bash
./target/release/pnet-server maps build track.glb -o maps/track.lmap      # or just copy track.glb into maps
```

What a game needs to show one is in the headers of [`multimap/cpp`](https://github.com/LeonidaMP/multimap/tree/main/cpp).

## Put it into a game

The client is a state machine without threads or an async runtime. You call `tick` from your loop and get events back.

```rust
let mut client = Client::new_with_token(&server_key, server, "Anna", Protocol::Game, None)?;
client.set_state_v11(Some(CellMode::State)); // everybody in range, whenever something changes

loop {
    for event in client.tick(started.elapsed().as_millis() as u64) {
        match event {
            ClientEvent::Welcome8 { player_id, .. } => println!("in, as player {player_id}"),
            ClientEvent::State { state, .. } => draw(state.to_snapshot().players),
            ClientEvent::Failed(why) => anyhow::bail!("not connected: {why}"),
            _ => {}
        }
    }
    if client.welcomed {
        seq += 1;
        client.send_input(&Input { seq, x, y, z, yaw, pitch, flags: 1 });
    }
    // ... the rest of your frame
}
```

The whole program is [`examples/join.rs`](crates/pnet-core/examples/join.rs). With the server and the 200 players from above:

```bash
cargo run --release --example join -- 127.0.0.1:39400 keys/server.pub
# on Praetor Official as player 5043322781
# 129 players here: bot-25, bot-50, bot-26, bot-27, bot-51 ...
```

Every function and event of it: [CLIENT.md](docs/CLIENT.md).

`Protocol::Game` is an open-world schema with players, vehicles, NPCs, chat and voice: [GAME_PROTOCOL.md](docs/GAME_PROTOCOL.md) says what
your side has to bring. `Protocol::Compact` is only positions, 11 bytes for each player, for a transport of your own ideas. A game that uses
GameNetworkingSockets today can load `pnet-gns` in its place.

## Security

Protected: only the holder of the server's key can answer a client; everything after the handshake is encrypted and authenticated; recorded
traffic stays closed when the key is lost later; replayed packets are dropped before they are decrypted; a forged address takes no place on
the server; a new address has to answer before a connection moves to it.

Open, and good to know:

- **Nobody outside has audited it.** The construction is documented and tested, and that is not the same.
- **A join token can be copied.** The first packet is not encrypted, and a token works until it ends. Give them a short life.
- **It does not get through every NAT.** A connection survives a new address; two players behind strict NATs still need a server between them.
- **The handoff between single shards has no TLS.** Keep its port in a private network. The cluster's own links are encrypted.

The exact bytes are in [WIRE.md](docs/WIRE.md), how to report something is in [SECURITY.md](SECURITY.md).

## Tests

```bash
cargo test --release --workspace
```

Over 600 tests, with real servers on free ports and the real client: handshakes, forged and replayed packets, lost keys, moving addresses,
joins and leaves, cars, voice, zones that die, borders that move, a server that is restarted while people are on. `fuzz/` has targets for
`cargo-fuzz`. With `PRAETOR_TEST_DATABASE_URL` the tests of accounts and characters run too. Larger ones:

```bash
./scripts/scale-test.sh     # 8,192 clients against one process
./scripts/soak.sh           # two hours each on a cable, a long line, one with losses, and a phone
```

## What is where

```text
crates/pnet-core      handshake, packets, sessions, the world, game schema, client
crates/pnet-server    the server: gateway, zones, accounts, admin API, maps
crates/pnet-script    Lua and JavaScript
crates/pnet-mcp       the admin API for AI tools
crates/pnet-load      thousands of real clients, and what they measure
crates/pnet-gns       in the place of GameNetworkingSockets
vendor/praetor-rs     the hybrid post-quantum construction, as it came
vendor/tiny_http      the small web server of the admin API, with changes of ours
docs/                 OPERATING, CLIENT, ZONE_SERVERS (the cluster), ARCHITECTURE, WIRE, GAME_PROTOCOL, SCALE, CAPACITY, MCP, RELEASE
docs/benchmarks/      the raw reports of the load tests
deploy/, scripts/     units for systemd, load tests, tunnels
fuzz/                 targets for cargo-fuzz
```

## How far it is

Public preview: the interface of the library and the wire format (version 3) can still change. Everything on the list for 1.0 that is code is
done. Two things are open that code cannot close, an audit by somebody else and two-hour runs with real people on every kind of line:
[RELEASE.md](docs/RELEASE.md).

## Licence

GNU AGPL v3.0 or later, [LICENSE](LICENSE). Whoever offers a changed server over a network offers its source to the players. The hybrid
construction in `vendor/praetor-rs` is by the PRAETOR contributors, under the same licence; [NOTICE.md](NOTICE.md) has the details.
