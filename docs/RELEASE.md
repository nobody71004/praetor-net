# Release status — PRAETOR NET/1

This page records what is built in version 0.6.3, how it is tested, and what is
still open. Every code item below is in this build. Two gates are external: an
independent audit and human soak runs.

Changes in 0.6.3. A server keeps a clock of its own while it runs: what the clock on the wall said when it started, and from there on one that
nobody sets. Until 0.6.2 a second in which a player's packets are counted did not end while the clock on the wall had been put back, and a few
seconds later everybody was thrown out for "too many movement packets". Around one player a server now shares up to 64 cars and 96 people of
the city (24 and 40 before; the hint for how many a game should make itself stays), and a snapshot has room for as many and for 128 people
in cars: a game had to hide whatever was more, in front of its player. `pnet-load --taxi` drives a way of its own for tests of a ride
(`--taxi-plan`, `--taxi-route`, `--taxi-speed`), also one in which the driver leaves the game or his PC goes off. Archives with maps are read with multimap 0.1.2.
Clients, gateways and zones of 0.6.2 work with it.
`cargo test --release --workspace` with a MySQL database: 612 passed, 0 failed, 9 ignored (they measure cost or print a table).

Changes in 0.6.2. One address has only so many unfinished handshakes at once, so nobody can fill the queue at the door with joins that he
never finishes: `--hs-per-ip` counts how many an address may start in a second and how many it may leave unfinished, and an IPv6 /64 counts as
one address. A confirm that comes before the server has answered ends nobody's handshake. What a game says about its player (view, health,
armor) is handed on as a possible number only. A ban or a block can be lifted by programs too: `pnet_unban` in the MCP server, which has 29 tools
now, and `POST /v1/joins/lift`. A server without `--name` is called Praetor Server. A server that ends no longer warns that its zones do too.
Archives with maps are read with a newer library (multimap 0.1.1; the old one had six known holes). New for people who write a client:
[`join.rs`](../crates/pnet-core/examples/join.rs) joins and tells who is near, and [CLIENT.md](CLIENT.md) says what goes over the line; for
people who run a server, [OPERATING.md](OPERATING.md). Clients and zones of 0.6.1 work with it.
`cargo test --release --workspace` with a MySQL database: 608 passed, 0 failed, 9 ignored (they measure cost or print a table).

Changes in 0.6.1, all about names. On a server with a character database a character kept the name that it had begun with, whatever its player
chose later, and a new player whose name somebody else had there was turned away. Now a character is renamed at the next join when the name
is free, whoever comes with a taken one plays as Ghost2 and is told so in the chat, and the names of deleted accounts come free within two
seconds. Servers that share a database agree on who has which name, also when two give one away in the same moment. A name in `--admins`
that nobody has yet is an open door to the admin menu for whoever takes it: with a database it is now kept for the accounts in `--owners`
(or, without owners, for the account with this username), and any other server says in its log which of these names are still free. An admin
by name keeps his. Scripts know a player by `getPlayerAccount(id)`, and `getPlayers()` has `account`: keep what belongs to somebody under it
and not under his name. Whoever is on already is told "still on this server from before", so that a client can wait. Names of servers, regions,
admins and owners may begin with a dash. On a cluster whose name has more than 34 letters, the welcome of a zone with about fifteen players
could be too big for one message, and the player was turned away: now as many of the others go into it as fit. A gateway and its zones must be
of the same version (internal protocol 11). Two tests that need a database waited for a sentence that the server no longer says; without a
database they pass without looking, so nobody saw it.
`cargo test --release --workspace` with a MySQL database: 605 passed, 0 failed, 9 ignored (they measure cost or print a table).

Changes in 0.6.0: other maps than the game's own ([README](../README.md#maps)): a folder of them that a running server
watches, their files over HTTP (TCP, on the game's port), one shared world of coordinates, menus, admins and scripts that send people
there (`maps.*`), and a map that is put into the game's own city; the states of the NPCs that a player's game runs are timed by that
game's clock instead of by their arrival, so an uneven line no longer makes them tremble (`pnet_core::own_time`); how an NPC looks, what has
happened to a car and what somebody sits on is kept with him and told to whoever comes later (`leonida:npc:about`); `pnet-load
--npc-owner FILE` runs the NPCs of a recorded game again. Scripts change while the server runs (`--no-hot-reload` turns it off):
a resource whose server part was saved starts again by itself, one whose client part was saved is only loaded anew by the games, a
mistake changes nothing, and maps are made anew when their file is saved. When a player's PC stands still, the NPCs that his game ran
are handed to whoever is nearest. `POST /v1/announce` and `POST /v1/joins/pause` are for programs that look after servers, and so are the
new parts of `/v1/status`. Clients of 0.5, 0.4, 0.3, 0.2 and 0.1 can join.
`cargo test --release --workspace`: 597 passed, 0 failed, 9 ignored (they measure cost or print a table).

Changes in 0.5.0: a server with room to spare sends 60 snapshots a second, and a state goes out once ([WIRE.md](WIRE.md));
one datagram for the moves of a player, his car and the NPCs his game runs (kind 26, section 3.7), which is half the
upload; signed tickets of an account service instead of passwords or sessions on a game server (`pnet_core::ticket`,
`--accounts-url`, `--require-account`), and bans that go by account; what a car wears, and cars that nobody drives, for
every client; a leave right after a zone border reaches the other zone; a claim seats its driver as far away as a claim may
be (30 m); the store says why it kept a character's row. The HTTP server is the maintained copy of `tiny_http`
(`vendor/tiny_http`), the MySQL client is 28. `pnet-load --partner` drives beside a real player. Clients of 0.4, 0.3, 0.2 and
0.1 can join. `cargo test --release --workspace`: 573 passed, 0 failed, 9 ignored (they measure cost or print a table).

Changes in 0.4.0: 30 snapshots a second; nine load stages with one budget that crowds can use, which go straight to where
they fit ([ZONE_SERVERS.md](ZONE_SERVERS.md#load-stages)); a server that survives everybody joining or leaving at once;
snapshot passes that do not wait for threads the machine has not let run; rings that go by how old a position is, and up
to six players that a client watches come in every frame ([WIRE.md](WIRE.md)); states numbered by the sender's clock, sent
no more often than is useful; the uplink's limit comes from the network card; the map kit (markers, one destination per
vehicle, where the others are) with `map.marker` and `map.destination` for scripts; `pnet-load --mapper`, `--join-rate`,
`--far-rate`, bots that aim, brake and walk on slopes. Clients of 0.3, 0.2 and 0.1 can join.
`cargo test --release --workspace`: 496 passed, 0 failed, 8 ignored (they need a database or a long run).

Changes in 0.3.0: state protocol 11 sends everybody in range ([WIRE.md](WIRE.md), section 3.6); load stages keep an
overloaded cluster in time by sending less often; `--players N` up to 65,536 places; UI events for scripts; `ring` for
ChaCha20-Poly1305 and `mimalloc`; `pnet-load` joins again like a real client. 60,000 bots stayed in for 7.5 minutes at 2.9
updates a second each on one shared machine ([ZONE_SERVERS.md](ZONE_SERVERS.md)). Clients of 0.2 and 0.1 can join.
`cargo test --release --workspace`: 458 passed, 0 failed, 6 ignored.

Changes in 0.2.1: in a zone cluster, a joining player's client scripts and rights are sent once the gateway knows his
front (they were lost for some joins); an NPC of another player's game moves to the player who fights it from up to
300 m away instead of 60; `pnet-load --fighter X,Y`. The wire is the same. `cargo test --release --workspace`: 425
passed, 0 failed, 5 ignored.

## 1. Signed, short-lived join tokens — implemented

`pnet-core` verifies an Ed25519 token on a worker queue. The packet thread keeps
the per-IP budget and allocates a slot only after a valid result. Tokens can
bind a name, have a fixed TTL and are checked for expiry. Tests cover missing,
expired and wrong-name tokens. Local runs: an 8,192-client bad-token flood
admitted nobody; a 10,000-client run filled the verify queue and counted the
drops; 200 valid clients then joined on the same server. These token-run reports
are not archived in `docs/benchmarks/`. Tokens are still bearer credentials;
one-use tokens need a replay store and are out of scope.

## 2. In-place rekey and sequence rollover — implemented

The 21-byte record header carries a 32-bit key epoch. The next key is
`HMAC-SHA256(current, "PRAETOR/1/rekey" || epoch)`; both sides derive the chain
without a handshake. A sender rotates before 2^24 records by default
(`rekey_records` in `ServerConfig`), restarts its sequence and keeps the epoch
in every header. A receiver derives forward on demand, keeps four old epochs
for reordered records and rejects an epoch more than 64 ahead. Tests cover the
rollover, a lost keyframe chain, old-epoch rejection and a sequence reset that
does not reuse a nonce.

The wire cannot be made to emit 2^32 records in a test. The boundary is enforced
by the counter check and the epoch jump limit; a multi-hour high-rate soak is
not part of this run.

## 3. Congestion control, pacing and send budgets — implemented

`flow.rs` holds a loss-based target rate, a 2-256 packet congestion window and a
token bucket. Snapshots are paced per session. The current loopback 8,192-client
run measured 17.44 Hz per client (p05 17.05); an earlier build measured 18.55 Hz.
The 15 Hz p05 bar is the regression gate in `pnet-load`.

## 4. Delta snapshots and optional compression — implemented

A client sets `FLAG_DELTA_CAPABLE` on input. The server then sends a delta named
by base tick, with the absolute own position, removed slots and a field mask per
changed entity. The client applies the delta to the exact base in its 16-frame
history. If the base is not there, it sends a NACK and the next frame is a
keyframe; a keyframe also arrives every 40 frames. A second flag enables an
optional RLE variant, and the server sends it only when it is smaller. AFK or
static peers cost a few bytes per frame instead of 11.

Tests cover the encoder and decoder, a lost baseline, NACK recovery, the RLE
round-trip and a real client applying deltas at 100 Hz. The 8,192-client rerun
measured 17.442 Hz per client (p05 17.05), all synced and zero errors; 92.3% of
server snapshots were deltas. The base is the newest snapshot the client
acknowledged, so a lost delta does not break the chain. An earlier 60 s-lifetime
report showed 46.7%; its extra 20 s after the load were keyframes to idle
sessions until the idle timeout, not ACK failures. Raw reports: `docs/benchmarks/load-8192-delta.json`
and `server-8192-delta.json`.

## 5. Stateless handshake cookies — implemented

The server sends a 32-byte challenge before it allocates a pending slot:
`HMAC(cookie_secret, address || port || ten-second slot)`, current and previous
slot accepted. A spoofed flood gets one challenge and fills no slot; a test sends
32 cookie-less inits and asserts 32 challenges, zero handshakes and zero
sessions. A real client answers in one retry and joins. Cookies are authentication
of reachability only, not identity.

## 6. Rebinding, migration and path validation — implemented

A valid record from a new address starts an encrypted path challenge to that
address. The old address stays authoritative until the peer echoes the nonce.
After the switch, a record from the old path starts a fresh challenge and is not
processed. `Client::rebind()` moves the local socket without a new handshake.
The integration test rebinds a live client and asserts the session keeps
receiving snapshots and the server records a migration. This is not NAT hole
punching; a symmetric NAT still needs another mechanism.

## 7. Cross-shard handoff and rendezvous — implemented as a transport + service

`pnet_core::handoff` defines a signed, expiring export ticket and a two-sided
state machine: the source keeps authority while it prepares, the target verifies
and stages, and only `commit` moves authority. A duplicate import fails; an abort
leaves the source authoritative. Tests cover the happy path, tampering, expiry,
wrong target, duplicate and abort.

`pnet_core::handoff_transport` carries Hold, Import, Commit, Abort, Status and a
loopback-only Export over framed TCP. A target verifies the ticket against a
pinned source key before staging and accepts several `--handoff-trust
SHARD_ID=PATH` sources. The source must hold the entity before export and
releases only after the commit reply. If that reply is lost, a Status query
decides the result. Staged imports expire with the ticket. The two-process test
starts two `pnet-server` binaries, sends one entity from shard 1 to shard 2,
checks that the target holds it, the source released it, a duplicate export is
rejected, an untrusted source is rejected and the target's JSONL report recorded
the commit. `pnet-server serve --handoff-port ...` starts the listener;
`--handoff-report` writes committed entities; `handoff-keygen` creates the
Ed25519 keypair. The game adapter still owns placing the committed entity in its
world through the commit hook.

`pnet_core::rendezvous` keeps shard health, capacity and load. `pnet-server
rendezvous` serves `/v1/register`, `/v1/heartbeat`, `/v1/lookup` and `/v1/health`.
Lookup picks a healthy shard with enough free slots and the lowest load.

## 8. Metrics and structured tracing — implemented

The packet loop publishes counters to `pnet_core::metrics::Metrics` once per
second. `pnet-server --metrics` serves Prometheus text at `/metrics` on a
loopback port with the admin bearer token, and refuses a non-loopback bind. The
per-second JSON status line is unchanged. Handshake, token-verify and snapshot
passes emit `tracing` spans; `RUST_LOG=debug` shows them with the existing
subscriber.

## 9. Fuzzing and property tests — implemented; audit open

`fuzz/` is a standalone `cargo-fuzz` workspace with six targets: init parsing,
record decryption, snapshots (compact, delta and compression), input with
fragments, join tokens, and the scale-out frames (prioritized snapshots,
selective acks and transfer orders). `crates/pnet-core/tests/properties.rs` runs deterministic
encode/decode, tamper, rekey-boundary and arbitrary-byte tests. A nightly GitHub
workflow runs each target for 60 seconds. CI runs the workspace tests in release
mode.

**Open:** an independent security audit. The new rekey and cookie code should be
reviewed by someone outside this repository. No audit report exists yet.

## 10. Soak and WAN profiles — profiles implemented; human runs open

`pnet-load --profile cable|wan|lossy|mobile` applies fixed loss and jitter
presets. Reports include p05/p50 per-client Hz, sessions below the bar, synced
count, RSS on Linux and a pass flag. `scripts/soak.sh` runs one shard per
profile for two hours and writes `out/soak-<profile>-{load,server}.json`. Short
synthetic runs: WAN 18.00 Hz (p05 17.0), lossy 17.14 Hz (p05 15.0), mobile
16.70 Hz (p05 15.3, 100 clients, 10 s). All pass the 15 Hz p05 gate at these
sample sizes. A 20-client, 3-second mobile sample failed at p05 14.0 before the
100-client run; it is a small-sample result, not a stable pass. The lossy run
initially exposed a delta-chain stall at 11 Hz; the ACK-based base and the
client history apply fixed it.

**Open:** two-hour runs with real human clients on every profile. Synthetic bots
prove the transport and the server loop, not gameplay.

## 1.0 gates

- [x] Every code workstream is in the build and has a test.
- [x] The wire format is documented in `WIRE.md` at version 3.
- [ ] An independent audit finds no open critical or high issue.
- [ ] Two-hour human soak runs pass on cable, WAN, lossy and mobile profiles.
- [x] The 8,192-client benchmark is rerun with delta snapshots and recorded.
