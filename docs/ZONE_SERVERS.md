# Cluster servers

Since 0.10.9 `pnet-server serve` runs a **cluster**: one client-facing
**gateway** that keeps every player's encrypted UDP session, and several
**zone** processes that each run the authoritative `Core` simulation for a part
of the map. The players see one server and one world. The single process of
0.10.8 and before is `pnet-server serve --legacy`.

```text
client UDP ──▶ gateway: UDP front 0 … front N (pnet transport, 8,192 sessions each, one port on Linux)
                  │  routes, joins, merged world, borders, voice, looks,
                  │  scripts, chat commands, admin menu, admin and account API
                  │  encrypted TCP zone RPC (ChaCha20-Poly1305)
                  ├──▶ zone 1 (Core: players, vehicles, NPCs, hits, characters)
                  ├──▶ zone 2        ▲
                  ├──▶ zone 3        └── zone-to-zone live handoff
                  └──▶ zone 4            (ImportBatch on persistent peer links)
```

* [One command](#one-command): what `serve` starts
* [Borders that move](#borders-that-move): how a crowd is shared out
* [Across a border](#across-a-border): what works between players in two zones
* [When a zone dies](#when-a-zone-dies)
* [When the machine is too small](#when-the-machine-is-too-small)
* [Database for many players](#database-for-many-players)
* [Load test results](#load-test-results-22-december-2026-030)

## One command

```sh
pnet-server keygen --out keys
pnet-server serve --bind 0.0.0.0 --port 39001 --allow-open --key keys/server.key
```

That is a gateway with one zone for every two CPU cores, but not more than one
for every 500 places (at least 2, at most 16): a server for 64 friends runs two
zones on any PC. `--zones N` sets the number, `--fronts N` the UDP fronts:
each front holds `--sessions` players (at most 8,192). On Linux all fronts share
`--port`, and the kernel sends each client address to one of them, so
`--fronts 8` takes 65,536 players on one address. Elsewhere the fronts take
`--port`, `--port + 1`, and so on. `--players N` works both out by itself:
`--players 60000` runs 15 fronts with room to spare for an uneven share.

`serve` keeps every option it had. The gateway runs in this process and starts
the zones as child processes on free loopback ports, with RPC keys it makes
once (`rpc-gateway.key` and `rpc-peer.key` next to the server key, or in the
temporary folder when that place cannot be written). A zone that ends is
started again after 1 s, then 2, 4, 8 and 16 s when it keeps failing. The zones
hold their standard input open: when this process ends, however it ends, it
closes, and each zone saves its players and stops. The database URL reaches
them through the environment, never the command line.

`serve` runs the single process instead, and says why in its first log line,
with `--legacy`, with `--protocol compact`, and with any `--handoff-` option.

| | cluster (default) | `--legacy` |
|---|---|---|
| Players | `--fronts` × 8,192 | 8,192 |
| Processes | gateway + zones | 1 |
| Scripts, mods, looks, voice, hits, admin menu, accounts, owner panel | yes | yes |
| Parked car of a player who left | gone after 30 s | `--vehicle-orphan-seconds` |
| `--handoff-` options, compact protocol | no | yes |

To run the zones on several machines, start `gateway` and `zone` yourself: see
[Run an example cluster](#run-an-example-cluster).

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
2. sends every transfer for one target zone found by the same rebalance in one
   `ImportBatch` RPC, on a persistent authenticated peer link to that zone (one
   per peer; 0.10.7 opened a new connection and ran a new handshake for every
   single handoff);
3. removes its copy of each transfer only after the target zone confirms that
   transfer's import (one result per transfer).

The target imports under its core lock only. Before the rework it also took its own
handoff lock and refused with "zone handoff busy" while it was handing someone
off itself, so two zones with players crossing a busy border in both directions
refused each other over and over (the 8,000-bot run logged these retries in
both zones). A player who has not reported a position since joining (still at
the join placeholder) is not handed off: it stays in the zone that admitted it
until its first position arrives.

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

## Borders that move

*Since 0.3.0 borders only move while a zone is busy: see [Load stages](#load-stages).*

A crowd in one place would load the one zone that owns it. Handing single
players to other zones does not help: 0.10.8 did that in id order, and two
players side by side ended up in different zones, where they could not hit,
hear or board each other.

Since 0.10.9 the **borders** move (`borders.rs`). The map is a tree of straight
cuts. Once a second (`--balance-interval-ms`) the gateway looks where the
players stand and, when a zone has clearly more than its share, moves the cuts
so that each side has players in proportion to its zones. Players who stand
together stay in one zone, except along a cut.

* It starts when a zone holds more than its share by a margin, and stops when
  the loads are close, so borders do not move back and forth.
* One round moves at most an eighth of the players (at least 500), so a large
  shift takes several seconds instead of one long pause.
* No zone gets narrower than 16 m. A border crossing needs 1.5 m, so a player
  on the line does not bounce.
* Every zone gets the new map with an epoch (`SetMap`) and hands its players
  over through the normal border handoff. A map with an older epoch is ignored.
* `--fixed-borders` keeps the configured rectangles. A map with holes, or one
  that is not made of straight cuts, keeps them too (one log line says so).

The gateway logs `cluster borders` every 10 s: players per zone, average, moved
players, epoch and dead zones. Metrics: `pnet_cluster_balance_enabled`,
`pnet_cluster_balance_moves_total`, `pnet_cluster_zone_players{zone="N"}`.

## Across a border

| What | How |
|---|---|
| Seeing each other | snapshots come from the merged world |
| Hits | the gateway sends a hit to the victim's zone with the attacker's position and health (`Via::Guest`); that zone checks it like its own |
| Voice | the gateway finds the listeners in the merged world (nearest 96 in `--voice-range`) |
| Looks | the gateway keeps every character's look and sends each player the looks of the people around him, once, and again when one changes |
| Getting into a car | the player is handed to the car's zone first, then gets in (`Via::Follow`) |
| Doors, horns, car events | a zone names a place and a radius; the gateway finds everyone there |
| Chat | goes to everybody |
| Scripts, `/commands`, admin menu | run once, on the gateway, with the merged world (`cluster/control.rs`) |
| What a player gets when he joins (client scripts of the resources, his rights) | sent once the gateway knows his front. Before 0.2.1 it could go out earlier and was lost for some joins |
| A fight with an NPC of another player | the player's zone moves the NPC to his game, up to 300 m away (60 m before 0.2.1) |
| Time and weather | all zones follow one clock; a zone that restarted takes it over |
| Bans, blocks, allowlist | kept by the gateway (`--moderation`, default `moderation.json`), sent to every zone, and kept over a restart |

When a resource is running, chat and hits pass through the scripts first
(`chatMessage`, `playerDamage`), as on a single server.

Each player may send 300 messages a second with a burst of 600; a game sends
about 120 in a fight in a car with voice. More is dropped and counted.

## Everybody sees everybody

Up to 0.2.1 a player saw the nearest 48 to 64 others, because every one of them cost the server work for every
receiver. Since 0.3.0 the state wire is protocol 11 ([WIRE.md](WIRE.md), section 3.6): the merger encodes the world once
per frame, the fronts copy ready pieces of it, and a player gets everyone within `--radius`. `--entities` and `--vehicles`
only count for clients that still speak protocol 9 or 10. `--no-state-v11` turns it off.

A game has bodies for the nearest 40 to 240 players, as many as the PC draws well; the others in range are drawn as
figures (`docs/GAME_ADAPTER.md`). Looks (outfits) come for the nearest 320.

## Load stages

A server that runs out of time without a plan becomes slower for everybody at once. The cluster measures once a second
how much of its time every part needs, and acts before anything is late (`cluster/stages.rs`):

1. **A zone works alone** as long as it has time to spare, however many players it holds. The borders stay where they
   are. Only when its world is in use for more than 45 % of the time (`--share-at`), or its tick comes 40 ms late, do its
   borders move and its neighbours take players over ([Borders that move](#borders-that-move)). They go on until the zones
   are even and below 25 %. `--share-at 0` always shares, as 0.2.0 did.
2. **The snapshots get smaller first, then rarer.** When a front works more than 80 % of its time (reading packets and
   making snapshots), or a third of its snapshot passes starts late, three seconds in a row, the stage rises. Merging the
   zones counts the same way, averaged over some seconds, but only up to stage 7: after that the world is not merged less
   often. A second or two in which the whole machine is slow changes nothing. The stage falls when the one below should
   need less than 75 %, three seconds in a row. That is an estimate, so it is a try: a stage that has to rise again within
   30 seconds is left alone for 10 seconds, then 20, and so on up to five minutes, so a full server does not swing. When
   the lower stage would need less than 40 %, it falls without waiting.

   When the passes need more than one and a half times what there is, the stage does not climb by one: it goes at once to
   the first one that should fit. Players on their way in count too: with twice as many as a second ago, the next second
   is taken to cost twice as much. And a stage does not fall because sessions are silent and cost nothing for the moment:
   their players are about to come back (see [below](#when-everybody-comes-or-goes-at-once)).

   | Stage | Bytes of other players, cars and NPCs per snapshot, on average | Snapshots a second |
   |---|---|---|
   | 0 swift | 3,500 | 60 |
   | 1 lavish | 6,100 | 30 |
   | 2 wide | 3,500 | 30 |
   | 3 open | 1,950 (two datagrams) | 30 |
   | 4 roomy | 920 (one datagram) | 30 |
   | 5 busy | 920 | 20 |
   | 6 crowded | 920 | 15 |
   | 7 packed | 920 | 10 |
   | 8 dense | 920 | 7.5 |
   | 9 full | 920 | 5 |

   (With `--snapshot-hz 30`, the default since 0.4.0; the rates go with it.) There are two turns per interval, 60 a
   second, and each player has one turn in 1, 2, 3, 4, 6, 8 or 12: so the steps are small, and at every stage the work is
   spread evenly. A front makes a snapshot pass for each turn, at the last two stages for two or three together.

   Stage 0 is new in 0.5.0: a server with room to spare sends every state it has the moment it has it, 60 a second, so
   others are up to 17 ms nearer to where they are. It costs little, since a state goes out once: a snapshot carries only
   who has moved since the last one that this player got.

   The bytes are an **average over everybody**. Most players have a handful of others around them and need 200 bytes; what
   they leave goes to whoever stands in a crowd, up to 6,100 bytes in one snapshot (1.5 Mbit/s). Once a second the server
   sets how much that is, so that all snapshots together stay at what the stage allows (`Throttle::balance`). In a crowd of
   1,500 on 120 by 120 metres, somebody 25 m away comes 9 times a second with 6,100 bytes, 2.7 times with 1,950. A stage
   that would save nothing (nobody has that many others around) is skipped.

   A player whose own line is too thin for that gets shorter snapshots before he gets fewer (`flow.rs`): 6,100, 3,500,
   1,950, 920 bytes, then half as many. They grow again, slowly, when nothing is lost any more.

   Nobody is left out at any stage: fewer bytes mean that far players come less often. A datagram that is half full
   costs the same work as a full one, so no stage sends less than one full datagram.

   Each snapshot says when the next one is due, and the clients send their own state no more often than that is useful
   (`pnet_core::pace`): on a full server two packets in three were what the players sent. From stage 6 on at three
   quarters of the interval, from stage 8 on once per interval; four times a second while they stand still, and half as
   often in a vehicle, whose driver tells where it is. What happens (a shot, a hit, a jump) goes out at once at every
   stage. Zones are asked for their state, and merged, once per pass while that is cheap, and at most 100 ms apart.
3. **The uplink has its own limit.** `--uplink-mbit 5000` shares 5 Gbit/s between everybody online; `0` sets none.
   Without the option it is four fifths of what the network card says it can do (Linux: the card of the default route, or
   the fastest real one below a bridge, a bond or a VLAN), and none when the server listens on 127.0.0.1 only. The log
   says which card and how much at the start. 60,000 players at 5 snapshots a second need about 2.5 Gbit/s; on 1 Gbit/s
   each of them gets a third of that.

What it does is in the log (`load stage changed`, `a zone is busy`), in the metrics (`pnet_cluster_load_stage`,
`pnet_cluster_snapshot_busy_ratio`, `pnet_cluster_snapshot_late_ratio`, `pnet_cluster_merge_busy_ratio`,
`pnet_cluster_sharing`, `pnet_cluster_zone_busy_ratio{zone="N"}`, `pnet_cluster_zone_tick_late_ms{zone="N"}`), in
`/v1/status` (`load`) and on the Owners page.

`--players 60000` sets the fronts and sessions for that many places (at most 65,536) and is what the server list shows.
A join beyond it is answered with "the server is full".

## When a zone dies

* The gateway keeps showing the last state of a zone that stops answering.
* A zone whose process is gone is dead after 3 s. One that is still there and
  only does not answer in time gets 15 s: on a busy machine it is slow, not
  dead, and sending its players to join again would make it slower.
* Its neighbours get the area of a dead zone, and its players get
  an empty message that ends their session without a kick screen. The game's
  bridge joins again within 1.5 s (bridges before 0.10.9 after 12 s of silence).
  With a character database they come back with everything up to the last save.
* A zone that was restarted within those 3 s has forgotten its players. The
  gateway notices that nobody knows them and sends them to join again after 2 s.
  The other way round, players a zone holds without a session leave after 2 s.
* When the zone is back it gets an area, the policy and the clock again.
* A zone gives out ids from a counter that starts with the time, so a new
  player never gets the id of one who walked into the next zone before the
  crash.

## When everybody comes or goes at once

A server restarts, or a machine stands still for some seconds, and thousands of players are there in the same moment.
On 24 December 2026, 60,000 bots joined a test build within half a minute. A snapshot pass took fifty times its time in
the first second, players heard nothing for 12 seconds and joined again, every one who left cost a zone 2.5 ms, the zones
fell behind until the gateway took them for dead, and their players joined again too: 1.8 million joins in a quarter of an
hour, and no way back. Since then (0.4.0):

* **Leaving costs the same however many are there.** A batch of players leaves in one step, and the others are looked at
  only when somebody who left owned NPCs, once for the whole batch (`Core::leave_many`). 6,000 leave in a few ms.
* **New connections wait for those inside.** While a front's snapshots begin late, or it has to leave packets out, it works
  on at most 512 joins at once, shared by all fronts of the gateway (32 each with 16 of them). The others ask again on
  their own. The threads for the handshakes are shared by the fronts too, and on Linux they stand behind the others
  (`nice` 10).
* **The load stage jumps** to where it fits, as above.
* **One line for many** joins that nobody took.

`joins_put_off` in the status line counts the joins that were asked to wait.

## When the machine is too small

A server that gets more than it can handle has to become slower for everybody,
not lose players. What the gateway (and `serve --legacy`) does about it since
0.10.9, all of it found by the 30,000-bot test of 22 December 2026 on a machine
other tenants kept busy:

* **The log never holds the game up.** A thread of its own writes the log and
  the status lines. If whoever reads them (journald, a file, a pipe) is too
  slow, lines are left out and one line says how many. Before, 30,000 joins in
  ten seconds wrote 30,000 lines from the packet loop, and the loop waited for
  journald. The same test with a log that nobody reads at all: 0.10.8 stopped at
  1 of 600 bots, 0.10.9 stayed at 20 Hz with all 600.
* **Old packets go first.** When more waits in the receive queue than can be read
  in the time of two snapshots, only the newest state packets of each player
  are read. A position is whole and an acknowledgement covers the ones before
  it, so the older ones say nothing new. Reliable messages, handshakes and
  address checks always stay. The log says `more packets than this server can
  read in time`, and `packets_shed` in the status line counts them.
* **The server's own delay is not the player's silence.** When one round of the
  packet loop takes longer than 250 ms, the time is given back to every
  session's 20-second limits ("silent", "not confirming messages").
* **One line for many.** Joins that waited are one line a second, and of the
  sessions closed in one second the first 20 have a line of their own.
* **A pass does not wait for threads that have not come** (0.4.0). A snapshot
  pass has helpers (`--snap-threads`), and all of them take the next few players
  from one list. On a machine with more to do than processors a helper needs
  some 100 ms to wake up. The pass used to wait for it, although everybody had
  been served long before: 60,000 players got one snapshot a second or less at a
  stage of five. Now it is over when the list is empty and those who helped are
  done.
* **A late pass makes up for the ones it missed** (0.4.0). It covers every turn
  whose time has come, so nobody loses his snapshot because the server was
  busy with something else for a moment.

## RPC authentication

Zone RPC uses two separate 32-byte shared keys:

* **Gateway role** (`--gateway-key`): shared by `pnet-server gateway` and every
  zone. It may call `Join`, `JoinBatch`, `Leave`, `LeaveBatch`, `Message`,
  `MessageBatch`, `Welcome`, `RawState`, `PollEvents`, `SetMap` and `Order`
  (kicks, grants, clock, cars, policy: `cluster/control.rs`), plus
  `AdminPlayers` and `AdminCharacters`.
* **Peer role** (`--peer-key`): shared by the zones only. It may call `Import`,
  `ImportBatch` and `PlayerMessage` (a message handed on after its sender) for
  handoff, and the forwarded `Leave` and `LeaveBatch` for a handoff target. It cannot join, poll,
  send messages or read state.

Create both keys once:

```sh
pnet-server cluster-keygen --out keys
```

This writes `keys/rpc-gateway.key` and `keys/rpc-peer.key` (32 raw bytes each;
mode 0600 on Unix) and refuses to overwrite existing key files. A key file can
also hold 64 hex characters. Every zone needs both files; the gateway needs
only `--gateway-key`. Do not give the peer key to the gateway, and use different
keys for the two roles.

Every connection starts with a mutual HMAC-SHA256 challenge and response. The
server sends a random 32-byte nonce, the client answers with its role, its own
nonce and a proof bound to both; the server checks it with the key of that role
and proves itself. Both derive one key per direction from the nonces.

Every frame after that is encrypted and authenticated with ChaCha20-Poly1305.
The 64-bit sequence number is the nonce, and the header (version, length,
sequence) is authenticated with it, so a changed, repeated, reordered or cut
frame ends the connection. The payloads carry account session tokens; until
0.10.8 they were only signed. The RPC protocol version is 8. A gateway and
zones of different versions refuse each other at the first frame, so update
them together.

## Gateway snapshots

The gateway runs a background poller per zone that caches `RawState`, queued
zone events and route moves. Tick and snapshot passes read those caches, so a
slow or dead zone does not block input or snapshots for players in the other
zones. A silent zone's last cached players and vehicles stay visible until it
answers or is declared dead ([When a zone dies](#when-a-zone-dies)). Messages use a short request timeout,
and a leave that cannot reach its zone is queued and retried by the poller when
the zone answers again.

The gateway merges the cached players, vehicles and NPCs, deduplicating ids
with the live route table, and builds one shared protocol-10 `StateFrame` for
all clients.

The merged view is built once per change, not once per client or call. Every
new `RawState` from a poller bumps a shared generation counter. A **merger
thread** watches it and, at most twice per snapshot interval (every 17 ms at
30 Hz), merges the zones and builds the protocol 10 `StateFrame` with it; the
snapshot passes of every UDP front only take a reference to the latest result,
so none of them waits for a merge. (Before the rework the first snapshot pass
after a change did the merge on its packet loop and the other passes waited for
it.) The merge sorts every zone's players by id instead of inserting them into
a map, and keeps one shared name string per player between merges; the frame's
grid sorts precomputed cell keys. For 30,000 players on four zones a merge
takes about 3 ms and the frame about 5 ms (a `#[ignore]` test,
`merge_cost_at_30k_players`, prints these). The players-by-id map and the grid
whose cell is the interest radius (a protocol-9 snapshot looks at the 3×3 cells
around the player instead of every entity) are built on the first protocol 9
snapshot of a view only: a cluster of protocol 10 clients never needs them. Each zone's whole state is
fetched at twice the snapshot rate (`500 / --snapshot-hz` ms, 12–50 ms; 17 ms
at 30 Hz) while that is cheap; events, route moves and retried leaves are still polled every 15 ms. This lets a client see players and vehicles in a neighbouring zone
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

A forwarder sends at most one batch every 4 ms while fewer than 256 messages
wait (one wake-up per batch, not one per movement sample), and a zone runs the
rebalance after a batch at most every 20 ms; the zone tick still reconciles
every ~250 ms. Before this a forwarder sent a batch per round trip: about 1,200
tiny batches a second to each zone, each with its own rebalance, RPC and MAC.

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
  old zone. That zone knows where it sent him and passes the message on
  (`passed_on` in the zone's log line), and it does not act on one while it is
  handing him over. Until 0.2.1 it was answered with "unknown player": who got
  into a car right behind a border sometimes stayed outside. Movement is not
  passed on, the next sample makes up for it.
* The zone frame queue on the gateway holds 65,536 frames per zone, and the
  zone's own queue 16,384 (both count what they drop).
* Every 10 s each forwarder logs one `cluster message forwarding` line:
  messages and batches a second, average and largest batch, average and longest
  round trip, queue length and peak, failed messages, messages dropped for a
  full queue and frames dropped.

The single `Message` request still works (one message, one rebalance) for
tools and tests.

## Scaling to 30,000 players

The 8,000-bot run of 19 December (below) found the limits of the first
prototype: one gateway is one pnet server (8,192 sessions), every join waited
for a zone on the packet loop and went into one zone (which refuses joins at
8,192 players), and the gateway's tick spent 87% of its loop sending frames
nobody needed. What changed:

**UDP fronts.** `--fronts N` runs N full pnet servers in the gateway process,
each with its own UDP socket (`--port`, then `--port + 1`, ... or the ports
given with `--front-ports`), its own 8,192 slots, packet loop, snapshot workers
and handshake workers. They share the zones, the route table, the message
forwarders, the merged world and the admin API: a player on front 2 sees,
hears and crosses borders exactly like one on front 0. Each front's tick takes
the frames waiting for its own players; whichever front ticks first moves the
zones' frames to the fronts (a targeted frame to the front that serves its
player, a broadcast to every front). Four fronts hold 32,768 sessions. The
registry heartbeat (front 0's) reports the whole cluster: every front's players
and capacity. The metrics endpoint adds the fronts' counters up and keeps the
worst snapshot pass and loop lag, plus `pnet_cluster_*` gauges (players, fronts,
healthy zones, merged players, joins in flight, queued messages).

**Joins off the packet loop.** A join returns `JOIN_PENDING` at once and goes
into the gateway's join queue. Each zone has its own join thread on its own
connection, which sends queued joins to that zone in batches of up to 256
(`JoinBatch`); the packet loop asks again every 15 ms (without a log line per
wait) and gets the ticket when the zone has answered. A pending join may
wait 23 s (`JOIN_PENDING_WAIT_MS`, just under the 25 s of a 0.10.9 client; older
ones give up after 12 s), other held joins 8 s. Name checks are one
lookup in a set of taken names (0.10.7 compared every name on the packet loop).
A finished join that no session takes within 30 s (the client gave up) is left
again so the zone keeps no ghost. The Welcome is kept per player, so a client
that repeats its confirm gets it without a zone round trip.

**Joins spread over the zones, in parallel.** New players join the initial
zone until it holds `--join-spread-at` players (4,096). Past that, every healthy
zone whose load (players plus joins in flight to it) is within one batch of the
least loaded zone's takes the next batch, so all the zones admit at once. A
player stays in the zone that admitted it until it reports a position; then the
normal rebalance moves it to the zone that owns that position. The first 30,000
run had one join thread for all zones: one 84 ms round trip per 256 joins, about
3,000 a second, left 2,443 joins of the ramp past the 8 s wait. A front's list
of held joins was also checked with a linear `contains` per slot on every loop
(7,500 waiting joins: 56 million comparisons a loop); it is rebuilt once per
retry round now, and the loop skips it until the earliest retry is due.

**No wasted frames.** The zone tick no longer builds a periodic NPC batch for
every player of the zone (with game-client NPCs near an 8,000-bot crowd that was
up to 80,000 frames a second through the gateway to protocol 10 bots that never
read them); the gateway builds them from the merged world for its protocol 9
sessions only. Each zone's `leonida:population` event counted only that zone
(games announced "963 players" and "1278 players" on one shard): zones drop it
and the gateway sends the cluster's (at most once a second, every 5 s above
1,000 players, and every 30 s).

**Leaves in batches.** A leave forgets the player on the gateway at once and is
queued for its zone; the zone's poller sends every queued leave in one
`LeaveBatch` on its next poll (0.10.7 sent one leave per poll, on the packet
loop when the zone answered). A zone whose player has just crossed into another
one passes the batch on to it. In 0.4.0 the other zone refused that, and
whoever left right after a border stood there until the gateway noticed; since
0.5.0 it is accepted, and an answer other than yes is logged.

**Cheaper snapshots.** A protocol 10 snapshot picks the 64 nearest players
from a grid of 64 m cells. The grid was a hash map of cells, so a 350 m view
hashed 121 cells for every snapshot; it is a compressed table now (the cells of
a row follow each other, built by a counting sort), and a view reads 11
contiguous runs. A player's name is compared by pointer before by text (the
gateway's merge keeps one name per player across frames). Measured with
`encode_cost_at_30k_players` (`cargo test --release -p pnet-core -- --ignored
encode_cost --nocapture`: 30,000 players, a 400-player crowd, the rest over 12
by 14 km): 12.5 µs a snapshot before, 6.3 µs after; frame build 8.9 ms to 4.4
ms.

**Datagrams in batches.** On Linux every snapshot worker queues its sealed
datagrams (`SendBatch`) and hands up to 64 to the kernel in one `sendmmsg`; the
receive thread reads up to 64 in one `recvmmsg`. At 30,000 players and 20 Hz
that is 600,000 snapshot datagrams a second, and each system call's entry and
exit on a virtual machine cost about as much as sealing the packet. A datagram
the kernel refuses (full send buffer) is dropped and counted, as a failed
`send_to` was. Elsewhere both paths send and read one datagram per call, as
before. The status line shows both: `send_batch` and `recv_batch` with
`datagrams`, `calls` and `per_call` (a local 1,200-bot run: 59 datagrams per
send call, 9.7 per receive call).

**Names once per connection.** A whole-state poll carried every player's name
(7,500 names a poll at 30 polls a second per zone: strings to copy on the zone,
send, decode and compare on the gateway). A zone connection now sends a name
once (`RawStateNames`); afterwards an empty name means "the same as before"
(game names are never empty). A player missing from a poll is forgotten, so a
player who comes back, or a new connection, gets the name again; a rename goes
out at once. The gateway's poller keeps one shared string per player
(`PolledNames`) and the merge takes it without comparing or copying. RPC
version 5.

**Persistent snapshot threads.** A pass ran on threads started for it and
ended after it: 15 a pass, 20 passes a second, per front (2,400 thread starts
and stack mappings a second with eight fronts, on a machine already full).
The threads are kept now (`pool.rs`): a pass hands them one job, runs it on the
packet loop as well, and returns when every thread is done; each thread keeps
its buffers (plain text, view scratch, send batch) from pass to pass.

**Eight fronts.** A front's packet loop is one thread: at 7,500 players a front
(four fronts at 30,000) it took 118,000 datagrams a second and fell behind
("receive queue full"). Shard 2 runs eight fronts for 30,000 players, with 48
snapshot threads in all (`48 / fronts`, 4 to 16 a front) instead of 16 each.

**Logs.** Every 10 s:

* the gateway logs `cluster gateway`: players, players per front, merged
  players, vehicles and NPCs, merges a second and their average and longest
  time, dispatches a second and their time, targeted and broadcast frames a
  second, the ten busiest frame kinds (by `ServerMessage` and `WorldEvent`
  variant, with their size), frames with no front to go to, frames a front
  dropped, zone population events dropped, population events sent, route moves,
  joins queued, admitted, refused and never taken, join batches and their round
  trip, leaves, and per zone its players, whole-state polls a second, their
  time and KB/s, leaves sent and frames dropped;
* every zone logs `zone stats`: players, vehicles, NPCs, messages a second,
  joins, leaves, frames queued and dropped, population events dropped, the
  share of time spent in RPC handlers, rebalances a second and their time,
  handoff batches, their round trip, transfers, players moved, rejected and
  failed, players imported and imports refused, and its eight busiest RPC
  requests with their rate, average and longest time; and `zone tick`: ticks a
  second, average and longest tick;
* each forwarder logs `cluster message forwarding` (above).

The gateway's threads have names, so `top -H`, `/proc/PID/task` and a profile
tell them apart: `gateway-front-N` (a front's packet loop), `pnet-snapshot` (its
snapshot workers), `pnet-receive` (its receive thread), `pnet-handshake` and
`pnet-verify`, `zone-poll-N` and `zone-forward-N` (per zone), `cluster-join-N`
(per zone), `cluster-merger` and `pnet-metrics`.

## Gateway options

Besides the zone map (`--map`), the zones (`--zone`) and `--gateway-key`, the
gateway takes the client-facing options of `serve`, with the same meaning:

| Option | Default | Meaning |
|---|---|---|
| `--bind`, `--port` | `127.0.0.1`, `39001` | Client UDP address (front 0) |
| `--players` | fronts × sessions | Most players on the whole cluster, at most 65,536 |
| `--share-at` | `0.45` | A zone works alone until its world is in use for this share of the time ([Load stages](#load-stages)); `0`: always share |
| `--uplink-mbit` | four fifths of the network card | Most megabits a second for snapshots, shared by everyone (0: no limit) |
| `--no-state-v11` | off | Refuse the protocol 11 state wire; those games join with 10 |
| `--fronts` | `1` | UDP fronts (1-16), each a pnet server with `--sessions` slots |
| `--shared-port` | off (`serve`: on, on Linux) | Every front on `--port`; the kernel shares the clients out by address |
| `--front-ports` | `--port + 1`, ... | Ports of fronts 1, 2, ... when the next ports are taken |
| `--join-spread-at` | `4096` | Players in the initial zone before joins go to the least loaded zone |
| `--key`, `--public-key` | `keys/server.key`, next to it | The pinned server identity |
| `--sessions` | `2048` | Most client sessions per front (at most 8,192) |
| `--tick-hz`, `--snapshot-hz` | `30`, `30` | Gateway tick and snapshot rates (they replace the zone's in Welcome) |
| `--radius`, `--entities` | serve's | Player interest radius, and the cap per snapshot for protocol 9 and 10 clients (protocol 11 has none) |
| `--vehicle-radius`, `--vehicles` | serve's | Vehicle interest radius and cap |
| `--legacy-entities`, `--legacy-vehicles` | `--entities`, `--vehicles` | Cap in one protocol 9 snapshot (a real game client through the bridge), so a viewer can see a bigger crowd than the protocol 10 load bots |
| `--snap-threads`, `--handshake-workers` | `8`, `8` | Threads for snapshots per front; threads for handshakes (with several fronts twice this number for all of them, at least two each) |
| `--hs-per-ip` | `32` | Handshakes that one IP address may start in a second, and have waiting at once; an IPv6 /64 counts as one address, loopback is not counted, `0` is no limit |
| `--join-public-key`, `--allow-open` | none | A non-loopback bind needs signed join tokens or an explicit `--allow-open` |
| `--master-url`, `--master-token`, `--master-official-token`, `--master-interval` | off | Registry heartbeat, as `serve` (tokens also from the environment) |
| `--public-address`, `--region`, `--registry-name`, `--registry-version` | detected, `Community`, `--name`, crate version | What the registry shows |
| `--metrics`, `--metrics-bind`, `--metrics-port` | off | Loopback Prometheus endpoint (needs the admin token) |
| `--admin-port`, `--admin-bind`, `--audit-log` | 39010 with a token | Gateway admin API (below) |
| `--report` | none | JSON report at exit (front N writes `<name>-frontN.json`) |
| `--initial-zone` | the zone with (0, 0) | Where new players join |
| `--fixed-borders` | off | Keep the configured borders ([Borders that move](#borders-that-move)) |
| `--balance-interval-ms` | `1000` | How often borders and zones are checked |
| `--voice-range` | `60` | Voice range in metres, 0 for none |
| `--resources`, `--resource-data` | `resources`, `resource-data` | Lua/JavaScript resources for the whole cluster |
| `--moderation` | `moderation.json` | Bans, blocked names, allowlist |
| `--appearance-store` | `appearances.json` | Every character's look |
| `--admins`, `--owners` | none | Names with the admin menu; accounts with the owner panel |
| `--database-url` | none | Sign-ins through this gateway's API |
| `--no-pvp`, `--no-state-v10`, `--compress-snapshots` | off | As `serve` (give the zones `--no-pvp` too) |

The gateway logs its view limits, whether the registry is on, the zones and the
fronts' ports at start, and a status line a second unless `--quiet` (front 0
only).

## Accounts, characters and progression

Zones can use the same account database and progression backup as serve mode.
All these features are optional; without `--database-url` and
`PRAETOR_DATABASE_URL`, zones create name-based players exactly as before.

* **Progression file.** `--progression PATH` defaults to `progression.json`.
  Each zone loads it at startup and saves it every 30 seconds (every two
  minutes with a database) and on shutdown.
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

Zone 2 uses `--no-admin`, so only zone
1 serves the account/login API on port 39002; both zones still share accounts
through the database. Players sign in through zone 1's account API and pass
the session token to the client; the gateway forwards it on join. The gateway
admin endpoint for players, kick, ban and characters uses the same admin token
and `--admin-port PORT` (default 39010 when the token is set; pass another
port when 39010 is in use).

## Database for many players

The game plays from memory; the database only has to keep up. (0.10.8 wrote
every character by itself and every online account every two seconds, from one
thread per server.)

| | 0.10.8 | 0.10.9 |
|---|---|---|
| Characters | one `INSERT ... ON DUPLICATE KEY` and one commit each, one thread | up to 1,000 in one transaction, 4 writers per zone, each with its own accounts |
| Who is online | every account again every 2 s | who came and who left, and one `UPDATE` every 4 s |
| Sessions | the whole table every 2 s | what changed lately; the whole table every 20 s |
| An ended session | row deleted | row marked, so other servers drop the token within 2 s; removed after a day |
| Progression file | read, merged and written under the game's lock every 30 s | written by its own thread; every 2 minutes when there is a database |
| Schema changes | each server by itself | one at a time (`GET_LOCK`) |

A burst of saves for one character becomes one row, newest values. A save never
replaces newer values that another zone wrote. When the database is away the
rows wait in memory and go out when it is back.

Measured with MariaDB 10.11 on a 2-core machine, default durability
(`innodb_flush_log_at_trx_commit=1`), 60,000 characters:

| | |
|---|---|
| Queue all 60,000 (what the game loop waits for) | 19-34 ms |
| Save all 60,000 | 0.5 s new, 1.3-1.4 s updated |
| The 0.10.8 way, from 5,000 | 0.60 ms each, 36 s for 60,000 |
| One zone of 16: say who came and left | 30 ms |
| One zone of 16: read the others' 56,250 players and all 60,000 changed characters | 109 ms |

```sh
PRAETOR_TEST_DATABASE_URL=mysql://user:pass@127.0.0.1/leonidamp_test PNET_DB_PLAYERS=60000 \
  cargo test --release -p pnet-server --bin pnet-server -- --ignored database_with_a_full_cluster --nocapture
```

## Gateway admin API

The gateway serves the same loopback API as a single server, for the whole
cluster: `/v1/health`, `/v1/status`, `/v1/players`, `/v1/characters`,
`/v1/vehicles`, `/v1/world`, `/v1/joins`, `/v1/economy`, `/v1/resources`,
`/v1/server/restart|stop|start`, the companion routes, the owner panel
(`--owners`) and, with `--database-url`, `/v1/auth/*`. Set an admin token
(`PRAETOR_SERVER_TOKEN`). `serve` listens on `--admin-port` 39002; `gateway`
alone defaults to 39010. Only loopback addresses are accepted.

* What concerns one player goes to his zone, and to the others when he is just
  crossing. Numbers are added up over the zones.
* A transfer between players in two zones takes the money first and gives it
  back when the other side refuses.
* `restart` saves and stops the zones and builds the whole cluster again in the
  same process; under `gateway` alone it restarts the gateway.

A zone's own API (`zone --admin-port`) only sees that zone.

### Admins, rights and the server log

`--admins` names people for the F4 menu, `--owners` the accounts that own the
server. Since 0.10.9 an owner also adds admins on the website's Owners page (or
with the routes below), for people who are online or not. They are kept in the
`--moderation` file and work at once, in the game and on the page.

Whoever has a name of `--admins` is an admin, so each of these names should belong
to somebody. With a database, one that nobody has yet is kept for the accounts in
`--owners` (without owners, for the account with this username). Any other server
says at its start which of them are still free: join once under each of them.

| Role | Rights it starts with |
| --- | --- |
| `moderator` | `players` (kick, ban), `joins` (allowlist, blocks), `console` (the Owners page) |
| `admin` | the same, `money`, `vehicles`, `world`, `resources`, `tools` (the F4 menu), `logs` |
| `super` | everything, with `power` (restart, stop) and `admins` (manage the other admins) |

Rights can be chosen one by one, an admin can have an end date and a note, and
can be paused. An owner can change everybody. A super admin can change moderators
and admins, not other super admins and not himself, and gives only rights he has.
An entry in this list decides over `--admins` for the same person. The server
checks the right for every single action, in the game and on the page; the page
only hides what would be refused.

| Route | |
| --- | --- |
| `GET /v1/admins` | Admins with role, rights, end, who added them, what they did last, online or not; owners; `--admins` names |
| `GET /v1/people?q=NAME` | Accounts and characters by name, online or not. Empty: the last ones who played |
| `POST /v1/admins/save` | `account_id` or `name` (new) or `key` (change); `role`, `rights`, `note`, `until_ms`, `suspended` |
| `POST /v1/admins/remove` | `key` |
| `GET /v1/logs?after=CURSOR&limit=N` | The last 4,000 lines of the gateway and every zone, oldest first, and the cursor for the next call. Player addresses and long keys are cut |

Under `/v1/owner/` the same routes take the session of a signed-in account
instead of the admin token. `GET /v1/owner/me` says which rights it has. Every
change is in the audit log, and so is what admins do in the game.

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

For more than 8,192 players give the gateway more UDP fronts and the map more
zones. Four zones in a 2 x 2 grid crossing at (-322.8, 45.6), and four fronts
(39001-39004):

```sh
M="--map 1=-8000,-8000,-322.8,45.6 --map 2=-322.8,-8000,8000,45.6 \
   --map 3=-8000,45.6,-322.8,10000 --map 4=-322.8,45.6,8000,10000"
for z in 1 2 3 4; do
  peers=""; for p in 1 2 3 4; do [ $p = $z ] || peers="$peers --peer $p=127.0.0.1:4100$p"; done
  pnet-server zone --id $z --port 4100$z $M $peers \
    --gateway-key keys/rpc-gateway.key --peer-key keys/rpc-peer.key --no-admin &
done
pnet-server gateway --port 39001 --fronts 4 --sessions 8192 --key keys/server.key \
  --gateway-key keys/rpc-gateway.key $M \
  --zone 1=127.0.0.1:41001 --zone 2=127.0.0.1:41002 \
  --zone 3=127.0.0.1:41003 --zone 4=127.0.0.1:41004
```

Give each client one of the fronts (`pnet-load --server` takes the list and
spreads its bots over it). New players join the zone that contains `(0, 0)`
(or `--initial-zone`) until it holds `--join-spread-at` players, then the least
loaded zone. `pnet-server gateway` keeps the normal pnet handshake, encryption,
reliable channel and protocol-10 state wire.

## Limits

* The gateway fetches every zone's whole state at twice the snapshot rate and
  merges it (30,000 players: 3 ms to merge, 5 ms to build the frame). The cost
  grows with the world, not with what one player sees.
* One gateway process owns the routes. Several gateways on the same zones are
  not coordinated, and a gateway that dies takes the sessions with it: the
  players join again when it is back.
* A zone refuses joins at 8,192 players. Players walking in are not limited.
* An NPC near a border can be claimed by a game in each zone.
* Every zone keeps every character of the database in memory.
* `pnet_core::handoff` remains the signed service between two single servers
  (`serve --handoff-port`).

## Shard 2: the cluster as an option for testing

> This section and the next describe how the LeonidaMP game project runs this
> prototype; the workflows and scripts named here are in the LeonidaMP
> repository (github.com/LeonidaMP/LeonidaMP), and the environment variables
> there use the `LEONIDAMP_` prefix where this repository uses `PRAETOR_`.

The LeonidaMP VPS can run the cluster on **Shard 2** (UDP 49250) for
load tests, without accounts, because bots have none. It is **off by default**:
Shard 2 normally runs `leonidamp-pnet2`, a cluster of its own with the accounts
and characters of the official server, and that one (`leonidamp-pnet`, UDP
49251) is never part of it.

Switch it with the GitHub workflow **Deploy Shard 2 (zone cluster option)**
(`.github/workflows/deploy-pnet-shard2.yml`, run by hand):

| Input | Default | Meaning |
|---|---|---|
| `cluster` | `off` | `on`: build `pnet-server` from the chosen ref and run the cluster on Shard 2. `off`: the normal Shard 2 server again. `status`: print what runs. |
| `split_x` | `-322.8` | `X`: two zones, zone 1 west of this x, zone 2 east of it. `X,Y`: four zones in a 2 x 2 grid crossing at (X, Y) (1 south-west, 2 south-east, 3 north-west, 4 north-east). `X,Y,FRONTS`: also FRONTS UDP fronts (front 0 on 49250, the others on 49270, 49271, ... for bots on the VPS) |

`on` runs `scripts/deploy-pnet2-cluster-vps.sh`, which sends
`scripts/pnet2-cluster-remote.sh` to the VPS. There it:

1. installs the binary as `/opt/leonidamp/pnet2/bin/pnet-server` (its own copy:
   the official server's `/opt/leonidamp/pnet/bin` is not touched), keeping a
   dated backup;
2. creates the zone RPC keys once in `/opt/leonidamp/pnet2/keys/cluster`
   (`cluster-keygen`, owner `leonidamp`, mode 0600);
3. writes the units: `leonidamp-pnet2-zone1` to `-zone4` (loopback TCP
   41101-41104; a layout with fewer zones stops and disables the others) and
   `leonidamp-pnet2-gateway` (UDP 49250, and 49270+ for extra fronts, with
   Shard 2's server key, name, registry entry and view limits, 8,000 sessions
   per front, region "Shard 2 (zones test)", admin API on 39004, metrics on
   39194); it checks first that the ports it needs are free or held by its own
   units;
4. starts the zones, stops and disables `leonidamp-pnet2`, starts the gateway,
   and waits until the gateway holds UDP 49250 and the registry lists Shard 2
   at the release version with the new region;
5. writes the marker `/opt/leonidamp/pnet2/CLUSTER_ON` (with `split_x=`,
   `zones=` and `fronts=`; the load test reads the fronts from it).

If any step fails it prints the last journal lines of the three units, stops
them and starts `leonidamp-pnet2` again. `off` does the same on purpose.

While the marker is there, **Deploy Praetor** (the release deploy) updates the
cluster with the new build, with the same layout (it passes the marker's
`split_x=` back), instead of starting
`leonidamp-pnet2` on the gateway's port. Without the marker it deploys Shard 2
as before.

The Shard 2 zones run **without the account database** (no `server.env` in
their units): a database zone refuses a join without an account session token,
and the load-test bots have none. Players on the cluster are name-based, with
progression in `/opt/leonidamp/data2/cluster-progression.json`. The gateway
reads `server.env` and `pnet.env` for the registry and admin tokens only.
Everything else works as on a single server.

Logs: `journalctl -u leonidamp-pnet2-gateway` (a status line a second, the
`cluster gateway` and forwarder lines every 10 s), `-u leonidamp-pnet2-zone1` to
`-zone4` (`zone stats` and `zone tick` every 10 s).

## Load test with real bots

The workflow **Load test (real bots on the VPS)**
(`.github/workflows/pnet-loadtest.yml`) runs `pnet-load` on the VPS itself:
every bot is a real encrypted UDP client that sends 10 movement samples a
second and checks the server's echo of its own position.

| Input | Default | Meaning |
|---|---|---|
| `runs` | `both` | `cluster` (Shard 2, needs the cluster on), `baseline`, or both (cluster first) |
| `clients` | `8000` | Bots, or steps: `30000,16000,8000,4000,2000,1000`. Each step starts from an empty server |
| `cluster_seconds`, `baseline_seconds` | `600`, `180` | Measured seconds of the first step after every bot is in |
| `center`, `height` | `-322.8,45.6`, `3.4` | Where the swarm stands in the game world, and options (below) |
| `spacing`, `wander` | `3`, `1.5` | Metres between bots, radius of each bot's walking circle |
| `threads` | `16` | pnet-load threads (32 at least above 12,000 bots) |

The `center` input may carry options after the centre, `;`-separated
(`-322.8,45.6;area=-6000,-6000,6000,8000;crowd=400;model=6B13B6B43F959856,FBF1DAE41545B75D;step=90;gns=1`):

| Option | Meaning |
|---|---|
| `area=MINX,MINY,MAXX,MAXY` | Spread the bots over the map; the first `crowd` stand on a square grid at the centre |
| `crowd=N` | Bots on the grid at the centre with `area` (default 400): what a game client standing there sees |
| `model=HEX[,HEX]` | The game models the bots send (story Jason and Lucia above), so game clients draw their bodies |
| `step=S` | Measured seconds of every step after the first (default 90) |
| `gns=1` | The baseline run also measures the legacy GNS server |
| `roam=1` | Stress movement: bots run between waypoints over the area (the crowd around the centre) |
| `drivers=F` | With `roam`: this share of the bots claims a car and drives it |
| `dip=X,Y` | With `roam`: the crowd bots dip back and forth across the zone border at X,Y |
| `dipradius=R` | With `dip`: farthest a bot dips across the border, in metres (default 80) |

* **cluster**: the bots join Shard 2 with Shard 2's pinned key, spread over
  every UDP front the marker names (`127.0.0.1:49250`, `49270`, ...). Above
  20,000 bots they bind to `127.0.0.1` to `127.0.0.8` (one local address has
  about 28,000 ephemeral ports). Between steps the run waits until the
  gateway's `pnet_cluster_players` is 0. The first step is long so game clients
  can join Shard 2 and stand in the swarm meanwhile (the LeonidaMP harness part
  `VIEW` does this and logs what each game is sent and draws).
* **baseline**, "stock PNET": the released official server binary
  (`/opt/leonidamp/pnet/bin/pnet-server`, 0.10.7) as a temporary `serve` with
  Shard 2's limits on `127.0.0.1:49290`, an empty environment (no database,
  registry or admin token), restarted for every step up to 8,000 (one serve
  shard has 8,192 slots).
* **baseline**, "GNS" (with `gns=1`): the legacy LeonidaMP server on Valve's
  GameNetworkingSockets (`server/`, `leonida-mp server`, `127.0.0.1:49390`)
  with its own GNS bots (`leonida-mp client`, one thread per bot) in groups of
  256 at random points of the area, 40 m apart inside a group, steps up to
  2,048 (its player limit). The runner builds it (cmake, protobuf, OpenSSL,
  clang for the `gns-sys` bindings) while the cluster run goes, and sends it
  with the `libprotobuf` it links. On the ubuntu-24.04 runner libclang picked
  GCC 14, whose C++ headers are not installed: the GNS headers did not parse
  and the bindings came out opaque ("no field `m_hConn`"). The build installs
  `libstdc++-14-dev` and passes the system g++'s include path in
  `BINDGEN_EXTRA_CLANG_ARGS`, and prints the `gns-sys` build output if it still
  fails. A
  bot group prints `GNSLOAD {json}`: joined, disconnected, snapshot rate
  average, p05 and p50 and the longest gaps after a 60 s join ramp.

The bots run at `nice 10` so the game servers on the box keep the CPU first.
Every bot has its own UDP socket, so the script raises the shell's open-file
limit first (an SSH shell's default 1,024 stopped the first run at 1,021 bots;
the summary now says when bots are missing).
Loopback handshakes are not charged to the per-IP budget, so the bots on the
box do not wait on `--hs-per-ip 32`. Every 5 s the run records the CPU (from
`/proc`) and memory of every server process and every bot process, the
gateway's metrics, the load average and the whole machine's busy time. The job
log prints a `STEP {json}` line per system and step and a `SUMMARY` at the end:

* the bots' report (connected, synced, saw other players, snapshot rate
  average, p05 and p50, clients under 15 Hz, longest gap, round trip, handshake
  times, bandwidth per client, stale or malformed frames), or the GNS bots'
  `GNSLOAD` lines added up;
* cores and memory of the server processes and of the bots over the measured
  window, and the machine's busy cores and load;
* for the cluster: the worst snapshot pass and loop lag from the metrics, the
  last `cluster gateway` and `zone stats` lines and the warnings of every unit;
  for stock PNET: the server's snapshot pass, loop lag and receive drops while
  every bot was in;
* `gateway_threads`: the cores of the gateway's (or the one server's) threads
  by name over the measured window (`gateway-front`, `pnet-snapshot`,
  `pnet-receive`, `zone-poll`, ...) and the share spent in the kernel, from
  every thread's `/proc` ticks sampled every 5 s (`threads.txt`);
* `perf_top`: for steps of 8,000 bots and more, when `perf` is installed on the
  box (nothing is installed for it), a 15 s profile of the gateway taken 20 s
  after the cluster holds 95% of the bots (`perf.txt`, `perf-dso.txt`).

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
| `--server A,B,...` | one | Several servers (a gateway's fronts): bot i joins server i mod n |
| `--area MINX,MINY,MAXX,MAXY` | none | Spread the bots over the map (with `--plane xy`) |
| `--crowd N` | `0` | With `--area`: the first N bots on a square grid at `--center` |
| `--model HEX[,HEX]` | none | Game model keys the bots send with their inputs (bot i sends model i mod n), so a game client draws them |
| `--bind-ips LIST` | any | Local addresses for the bots' sockets (`127.0.0.1-8` or a list): bot i binds address i mod n |
| `--roam` | off | Bots move like players: waypoints over `--area`, the crowd around `--center` |
| `--drivers F` | `0` | With `--roam`: share of bots (0..1) that claims a car and drives it |
| `--dip X,Y` | none | With `--roam`: the `--crowd` bots (the others still roam the area) alternate between their home spot and a target 5..`--dip-radius` m across the nearest zone border line (x = X or y = Y). Use the zone corner `-322.8,45.6` for a four-zone map |
| `--fighter X,Y` | none | Not a load run: armed bots for a test with one real game (0.2.1). One bot per `--model` body, the first at X,Y and the next ones 3 m further along Y. The first one hits the nearest real player for 3 health every 3 seconds and runs two pedestrians; every answer and every hit a bot takes is printed with its time |
| `--dip-radius R` | `80` | With `--dip`: farthest a bot dips across the border, in metres (min 10) |
| `--crowd-radius M` | `90` | With `--roam`: how far from `--center` the `--crowd` bots walk |
| `--crowd-on-foot` | off | With `--roam`: nobody of the crowd takes a car, whatever `--drivers` says |
| `--slope X,Y` | `0,0` | With `--roam`: what the ground gains for each metre to +x and to +y from `--center` (an apron of 200 m is not level) |
| `--aimers F` | `0` | With `--roam`: this share of the bots carries a pistol and walks with it pointed at `--center` on half of its ways |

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

## Load test results (23 and 24 December 2026, 0.4.0)

The same machine as below (56 threads, E5-2680 v4 at 2.4 GHz, a load of 30 and more before the test, nothing paused), with
the bots on it too. 30 snapshots a second instead of 20, nine load stages, clients that send no more often than is useful.
From 2,000 to 30,000 on 23 December, a crowd of 400 and the others all over the map, all of them joining at once:

| Bots | Snapshots a second | 0.3.0 |
| ---: | ---: | ---: |
| 2,000 | 30.0 | 20.0 |
| 4,000 | 30.0 | 20.0 |
| 8,000 | 25.6 | 19.6 |
| 16,000 | 15.5 | 10.1 |
| 24,000 | 11.7 | 6.3 |
| 30,000 | 7.9 | 6.4 |

60,000 on 24 December, 5,000 of them on foot within 90 m of the corner where the four zones meet. The first try, with all of
them joining at once, never got steady ([why](#when-everybody-comes-or-goes-at-once)). Then 600 joined in a second, and those
outside of the crowd sent four times a second instead of ten, because the machine that serves them also has to play them:

| | Snapshots a second, avg / p05 | In at the end | Joined again | Round trip p50 / p95 | In range of one, avg / most | Server, bots, everything (threads busy) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| before the two fixes to the [snapshot passes](#when-the-machine-is-too-small), 15 minutes | 1.0 / 0.7 | 60,000 | 18,740 | 64 / 163 ms | 288 / 1,655 | |
| with them, 2.5 minutes | 2.8 / 1.8 | 59,625 | 30,353 | 141 / 231 ms | 266 / 1,992 | 18.2, 10.1, 53.7 of 56 |

Nearly all of those who joined again did so while everybody was coming in: the machine had no time for their handshakes. The
second run had a load of 130 on 56 threads. 0.3.0 reached 2.9 with the other tenants paused, and 1.2 without.

## Load test results (22 December 2026, 0.3.0)

The 0.3.0 cluster on Shard 2: 4 zones, 16 UDP fronts, a Xeon E5-2680 v4 with 28 cores (56 threads) that also runs the
bots, the official server and other tenants. The bots (`pnet-load --roam`) run over the whole map, 15 % claim a car and
drive it, and a crowd stands where the zones meet.

**With the other tenants running** (they use 15 to 30 threads), a crowd of 400, one minute from the moment all bots are in,
as in the 0.2.0 test. All of them join within one to four seconds, which no server sees in practice:

| Bots | In sync | Snapshots avg / p05 (Hz) | Longest gap | Round trip p50 / p95 | In range of one, avg / most | Joined again | Server CPU (cores) |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 2,000 | 2,000 | 20.0 / 20.0 | 82 ms | 20 / 21 ms | 85 / 402 | 0 | 5.0 |
| 4,000 | 4,000 | 20.0 / 20.0 | 101 ms | 20 / 21 ms | 52 / 403 | 0 | 7.4 |
| 8,000 | 8,000 | 18.5 / 18.4 | 169 ms | 20 / 21 ms | 46 / 415 | 0 | 10.8 |
| 16,000 | 16,000 | 12.6 / 12.6 | 464 ms | 20 / 40 ms | 66 / 433 | 0 | 15.3 |
| 24,000 | 24,000 | 6.3 / 6.2 | 621 ms | 20 / 40 ms | 87 / 475 | 0 | 15.6 |
| 30,000 | 30,000 | 6.4 / 6.4 | 1,323 ms | 20 / 61 ms | 98 / 483 | 0 | 18.6 |

The same for three minutes, so that the time after the rush counts for more:

| Bots | In sync | Snapshots avg / p05 (Hz) | Longest gap | Round trip p50 / p95 | In range of one, avg / most | Joined again | Server CPU (cores) |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 8,000 | 8,000 | 19.6 / 19.5 | 202 ms | 20 / 21 ms | 48 / 415 | 0 | 11.0 |
| 16,000 | 16,000 | 10.1 / 10.0 | 510 ms | 20 / 21 ms | 67 / 442 | 0 | 14.0 |
| 24,000 | 24,000 | 6.3 / 6.3 | 560 ms | 20 / 41 ms | 90 / 472 | 0 | 14.9 |

**With the four Windows machines and four browsers of the other tenants paused**, a crowd of 2,000. 60,000 ran for
seven and a half minutes. This was before the last change to the rule for the stages, which matters at 30,000 and below:

| Bots | In sync | Snapshots avg / p05 (Hz) | Longest gap | Round trip p50 / p95 | In range of one, avg / most | Joined again | Server CPU (cores) |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 30,000 | 30,000 | 5.0 / 5.0 | 1,045 ms | 20 / 40 ms | 188 / 1,810 | 0 | 15.4 |
| 45,000 | 45,000 | 4.2 / 4.1 | 910 ms | 40 / 100 ms | 199 / 1,843 | 0 | 20.7 |
| 60,000 | 59,990 | 2.9 / 2.8 | 1,729 ms | 82 / 181 ms | 237 / 2,130 | 3,949 | 23.3 |

**Everybody in one zone.** The same 60,000 bots inside 5.3 by 5.7 km, all of it in one zone at the start: 60,000 in
sync, 2.9 Hz, round trip 80 ms, 1,227 players in range on average and 2,618 at most. The zone shared its players
with its neighbours until every zone had about 15,000.

**A dense crowd.** 2,500 bots, 2,000 of them in one place, other tenants running: 20.0 Hz with 1,599 players in range on
average, 0 errors, round trip 20 ms, 7.4 cores. A real game stood among them: 18 to 19 frames a second in the thick of the crowd, 28 alone.

Graphs: [`benchmarks/cluster-0.11.0-2026-12-22.png`](benchmarks/cluster-0.11.0-2026-12-22.png)
([numbers](benchmarks/cluster-0.11.0-2026-12-22.json)).

![The 0.3.0 cluster under load, compared with 0.2.0, one process and GNS](benchmarks/cluster-0.11.0-2026-12-22.png)

* **60,000 players fit, and it is not smooth.** All of them got in, moved, drove and stayed. 3,949 joined again once
  while the machine was full, by themselves; nobody was lost for good. 2.9 snapshots a second is a server that does
  not fall over, not a game that feels right.
* **What limits it is the machine.** At 60,000 the server used 23 cores and the bots 13, and all 56 threads together were
  88 % busy. More than a third of the server's time is the kernel handing out packets: 128 iptables and 234 nftables rules
  and connection tracking look at each of them. Bots on other machines, no connection tracking for the game's port and a
  machine of its own would each help; none of the three is measured.
* **Rate against 0.2.0.** With 8,000 to 24,000 bots 0.3.0 sends less often than 0.2.0 did: 10 to 13 a second instead of 16 at 16,000. With
  30,000 it sends more (6.4 instead of 5.7). Everybody in range is in it now, up to 483 instead of 64, and the rate
  falls before the queues grow: the round trip stays at 20 ms, where 0.2.0 went from 27 to 114.
* **It sends far more than before.** 0.2.0 stopped at 64 players; here a player gets everybody in range, up to
  2,618 in these runs. It costs little more CPU for that (10.8 instead of 9.5 cores at 8,000), because protocol 11 encodes
  the world once a frame and shares it.
* The first run with 16 fronts (45 minutes earlier) lost 16,800 of the 60,000: the server dropped packets it had no time
  for and then took the silence for players who had left. It forgives that now, and takes joins in turns.

## Load test results (22 December 2026, 0.10.9)

The 0.10.9 cluster on Shard 2 (4 zones that move their borders, 8 UDP fronts),
the server that ran the official server until now (stock PNET 0.10.7, one
process) and the legacy GNS server, one after the other on the same VPS. The
bots (`pnet-load --roam`) run over the whole map, 15% claim a car and drive it,
400 stand at the corner where the zones meet. Each step runs 60 s after all bots
are in, the first 120 s.

**The machine was not quiet.** It has 56 threads and is shared: other tenants
kept 25 to 35 of them busy, and the bots ran on it too. At 16,000 bots and more
it was full (53 of 56), so the numbers there show what the server does when it
does not get the CPU it asks for.

| Cluster 0.10.9 | In sync | All in after | Snapshots avg / p05 | Longest gap | Round trip p50 / p95 | Server CPU |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 2,000 | 2,000 | 1.4 s | 20.0 / 20.0 Hz | 105 ms | 22 / 24 ms | 3.1 cores |
| 4,000 | 4,000 | 1.4 s | 20.0 / 20.0 Hz | 164 ms | 26 / 28 ms | 5.7 cores |
| 8,000 | 8,000 | 1.7 s | 19.9 / 19.7 Hz | 366 ms | 27 / 37 ms | 9.5 cores |
| 16,000 | 16,000 | 4.3 s | 16.0 / 15.0 Hz | 774 ms | 48 / 94 ms | 15.4 cores |
| 24,000 | 24,000 | 6.0 s | 6.9 / 6.5 Hz | 1,228 ms | 103 / 166 ms | 12.4 cores |
| 30,000 | 30,000 | 12.5 s | 5.7 / 5.5 Hz | 801 ms | 114 / 189 ms | 13.1 cores |

| Stock PNET 0.10.7 | In sync | All in after | Snapshots avg / p05 | Longest gap | Server CPU |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 2,000 | 2,000 | 1.4 s | 19.9 / 19.9 Hz | 171 ms | 1.6 cores |
| 4,000 | 4,000 | 1.4 s | 17.6 / 17.3 Hz | 2.6 s | 2.9 cores |
| 8,000 | 5,987 | not in 6 minutes | 8.5 / 0 Hz | 120 s | 2.8 cores |

| GNS | In sync | Snapshots avg / p05 | Longest gap | Server CPU |
| ---: | ---: | ---: | ---: | ---: |
| 250 | 250 | 20.0 / 20.0 Hz | 100 ms | 0.5 cores |
| 500 | 500 | 20.0 / 19.7 Hz | 2.6 s | 1.3 cores |
| 1,000 | 892 | 1.0 / 0 Hz | 36 s | 1.4 cores |
| 2,000 | 1,584 | 0.4 / 0 Hz | 60 s | 1.2 cores |

Graphs: [`benchmarks/cluster-0.10.9-2026-12-22.png`](benchmarks/cluster-0.10.9-2026-12-22.png),
the same with every value to look up:
[`benchmarks/cluster-0.10.9-2026-12-22.html`](benchmarks/cluster-0.10.9-2026-12-22.html)
([numbers](benchmarks/cluster-0.10.9-2026-12-22.json)).

![Zone cluster, stock PNET and GNS under load](benchmarks/cluster-0.10.9-2026-12-22.png)

* **At the full rate the cluster holds four times the players of one process**:
  8,000 against 2,000, and 16 times those of GNS. It uses more CPU per player for
  it (1.2 cores per 1,000 at 8,000 bots, one process 0.7 at 4,000).
* **Out of CPU, it gets slower for everybody instead of losing anybody.** At
  30,000 all bots stayed in sync and the worst wait for a snapshot was 0.8 s,
  where one process at 8,000 left a client without any for two minutes.
* **15 snapshots a second for 30,000 is not reached on this machine today.** The
  released 0.10.8 cluster reached 18.7 Hz with 30,000 standing in one crowd while
  the machine was quiet (run 8 below). Bots that run and drive cost more than
  bots that stand, and today the servers got 13 cores instead of 24. For 30,000
  moving players plan a machine of their own with 48 cores or more; that is a
  calculation from these numbers, not a measurement.

**A crowd in one place.** 16,000 bots, 12,000 of them in one crowd inside one
zone (same evening, before the join change): the borders moved 5,665 players to
the other zones within seconds, after that every zone had 3,786 to 4,297. 16.7 Hz
on average, 16.3 for the slowest 5%, nobody below 15 Hz, 12.5 server cores.

### What this run fixed: 7,600 players who never got in

The run before it (`51151046290`) had 22,357 of 30,000 bots in after six minutes.
A zone took its lock once for every join. With a fair lock that also serves the
tick and the polls, 256 joins took about 160 ms, the queue grew past the 11
seconds a client waits, and the joins came through for players who had given up
and asked again. Since then:

* a zone takes a whole batch of joins (64) with one lock, and finds names in use
  through an index instead of a search through all players,
* a 0.10.9 client waits 25 s for its place, the gateway 23 s, and it asks again
  slower when the server says it is waiting,
* a place nobody takes is given back after 30 s.

The same 30,000 now come in within 12.5 seconds.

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


## Load test results (20 December 2026)

The same VPS: two Xeon E5-2680 v4, 56 hardware threads, shared with other
services. The bots run on the box itself at `nice 10`, so the servers, the
bots and everything else share the 56 threads. Shard 2 runs the cluster: one
gateway with 8 UDP fronts, 4 zones in a 2 x 2 grid crossing at
(-322.8, 45.6). The bots spread over `area=-6000,-6000,6000,8000`
(12 x 14 km). 400 of them (`crowd`) stand around the zone corner where the game
clients join. Stock PNET is the released official server binary (0.10.7) as a
temporary `serve`. GNS is the legacy server on GameNetworkingSockets with its
own bots. Every step starts from an empty server. The first step holds
15–30 minutes, the others 90 s after every bot is in.

Graphs: [`benchmarks/zone-cluster-stress-30k-2026-12-20.png`](benchmarks/zone-cluster-stress-30k-2026-12-20.png)
and the interactive page
[`benchmarks/zone-cluster-stress-30k-2026-12-20.html`](benchmarks/zone-cluster-stress-30k-2026-12-20.html)
(the rows are in the `.json` beside them).

### Bots strolling in place (runs 1–4)

Each bot walks a 1.5 m circle around its spot. The first run is the starting
point. Each run after it adds the gateway changes above it on this page.

| 30,000 bots | Run 1 (4 fronts) | Run 2 (8 fronts, batched UDP, parallel joins) | Run 3 (+ prefetch; the VPS 15–20 cores busier) | Run 4 (+ step drain, GNS fix) |
|---|---|---|---|---|
| In sync | 27,557 | 30,000 | 30,000 | 30,000 |
| Snapshot rate avg / p05 | 7.0 / 0 Hz | 9.6 / 8.9 Hz | 5.5 / 4.9 Hz | 10.2 / 9.1 Hz |
| Round trip p50 / p95 | 127 / 243 ms | 131 / 203 ms | 214 / 312 ms | 132 / 178 ms |
| Gateway + zones | 24.9 cores | 27.6 cores | 18.8 cores | 26.2 cores |
| Bots | 16.4 cores | 18.9 cores | 15.5 cores | 20.1 cores |
| Whole machine busy | 47.4 | 53.4 | 53.8 | 53.4 of 56 |

Run 4, every system:

| Bots | Cluster | Stock PNET | GNS |
|---|---|---|---|
| 250 / 500 | – | – | 20 Hz |
| 1,000 | 20 Hz, 1.9 cores | 20 Hz, 1.2 cores | 13.7 Hz (p05 0) |
| 2,000 | 20 Hz, 2.7 cores | 20 Hz, 2.0 cores | 0.6 Hz, 360 dropped |
| 4,000 | 20 Hz, 4.4 cores | 20 Hz, 3.8 cores | over its 2,048 limit |
| 8,000 | 20 Hz, 7.8 cores | 15.9 Hz, 4.8 cores | – |
| 16,000 | 20 Hz, 17.9 cores | over its 8,192 slots | – |
| 24,000 | 16.1 Hz (p05 14.1), all in sync | – | – |
| 30,000 | 10.2 Hz (p05 9.1), all in sync | – | – |

Two game clients (protocol 10, the 0.10.5 adapter) stood in the crowd during
the 30,000 step. Both passed: Alpha got 15.2 snapshots/s (12.4 at the lowest)
and drew 64 bodies (56.4 on average), longest wait 16 ms. Beta got 10.1/s and
drew 60 bodies (52.0 on average). Neither logged a fault.

Gateway threads at 30,000 (run 4): snapshot workers 12.3 cores (40 threads,
35% in the kernel), front packet loops 4.6, receive threads 1.4, zone polls
1.5, forwarders 1.0, merger 0.8. In the profile, `StateEncoder::encode` takes
16% of the samples and `PlayerQ::mask` 3.8% (13.2% before the prefetch).
SHA-256 for the zone RPC frames and Poly1305 for the client packets take a
few percent each.

### Stress: bots run the map and drive (runs 5 and 6)

`roam=1;drivers=0.15`. Every bot runs between waypoints (walking, jogging or
sprinting, and stopping now and then). The 400 at the corner stay within
90 m of it, crossing the borders of all four zones. The others take
200–900 m legs over the whole map. 15% claim a Ganado and drive it: at the
corner within 220 m at 9–20 m/s, elsewhere on 0.8–2.5 km legs at 15–38 m/s
(`--roam`, above). The GNS bots do the same (`leonida-mp client --roam`).

| Bots | Cluster | Stock PNET | GNS |
|---|---|---|---|
| 250 | – | – | 20 Hz, 36 cars |
| 500 | – | – | 20 Hz, 67 cars (33 claims refused) |
| 1,000 | 20 Hz, 129 cars, 3.8 cores | 20 Hz, 1.0 cores | 3.6 Hz (p05 0), 33 dropped |
| 2,000 | 20 Hz, 280 cars, 4.7 cores | 19.9 Hz, 1.7 cores | 0.2 Hz, 765 of 2,000 dropped |
| 4,000 | 20 Hz, 559 cars, 6.6 cores | 18.4 Hz, loop lag up to 3.2 s, 3.25 M receive drops | – |
| 8,000 | 20 Hz, 1,156 cars, 11.1 cores | **1.9 Hz (p05 0)**, 7,937 in sync, loop lag up to 31 s, 27 M receive drops | – |
| 16,000 | 19.7 Hz (p05 19.3), 2,340 cars, 26.0 cores | – | – |
| 24,000 | 9.3 Hz (p05 8.3), all in sync, 3,533 cars | – | – |
| 30,000 | **6.7 Hz (p05 6.1), all 30,000 in sync, 4,406 cars, 0 claims refused**, 25.0 cores | – | – |

At 30,000 the bots covered 275,061 km in the 30-minute hold. The zones handed
over 25 players a second (median of the 5 s rates; most of them at the corner,
with their cars), with 0 handoffs rejected or failed. The zones sent 1,792 to
2,610 vehicle events each, to about 135 players per event on average (the corner
crowd), where the whole server would have been 30,000. The machine was
53.5 of 56 threads busy (gateway and zones 25.0, bots 20.6).

What the stress showed:

1. **Stock PNET collapses at 8,000 with cars.** It sends every vehicle event
   to every player: 1,156 claims made 2,312 events for 8,000 players each, as
   reliable messages. Its loop stalled for up to 31 s and dropped 27 million
   datagrams, and 63 bots never finished the ramp. That broadcast is the
   change in `Core::event_scope` (above); the cluster has it and stayed at
   20 Hz there.
2. **The cluster's 30,000 limit is the machine.** Strolling bots got
   10.2 Hz, roaming and driving bots 6.7 Hz, both with every bot in sync. The
   gateway spends about 57 µs of CPU per client snapshot (11.5 snapshot cores
   for 30,000 x 6.7 a second). 20 Hz would take about 34 snapshot cores plus
   about 10 for the fronts, receive, polls and merger, next to the bots' 20.
   That is more than the 56 threads. On this box, 16,000 is what it holds at a
   full 20 Hz, with bots running and driving.
3. **The merger is on the critical path.** It merges the four zones'
   states into one world 14 times a second at 30,000 under stress, 68 ms each
   (34 ms with strolling bots; 9 ms on an idle 2-core machine,
   `merge_cost_at_30k_players` with `MERGE_COST_CARS=1`). It runs on one
   thread and the snapshot workers and bots starve it. Next: run it ahead of
   the snapshot workers, or merge per zone incrementally.
4. **Encoding rose with movement.** `StateEncoder::encode` went from 16% to
   26% of the profile, and `VehicleQ::mask` and `write` appeared (2.8%):
   every player moves every tick and up to 128 cars are in view.
5. **GNS** holds 20 Hz at 500 players or fewer, then drops players.

### In game under the stress (one client)

One game client (Alpha) joined the 30,000 roaming bots at the zone corner.

**Round 1, 0.10.5 adapter: failed.** The server sent it 70–80 players
the whole time, with 0 bad frames. It drew only 5.7 bodies on average
(29 at most), against 56–64 with strolling bots. It received 6.1 snapshots
a second (the bridge counted 5.5–10, the server's 30,000-player rate) at
6 frames a second.

The 64 nearest of 400 running bots change all the time: about four players a
second leave the view and four enter (the server's 10% hysteresis; 0.49 would
take only 13% off, measured in a simulation). The game builds one body at a
time. Its queue still built bodies for players who had already left, so the
queue grew to 520 and new players waited behind them. Car replicas spawned
(218) and drove (9–25 m/s). At the fixed `--height` they float over lower
ground.

**Fix (adapter 0.10.8):** the ped creator skips a remote's queued body when
that player is no longer in the interest set, or a newer request replaced it
(`gns_clone_job_wanted`, up to 64 skipped a frame). A player who comes back
queues a fresh body.

**Round 2, with that fix: better, still failing.** The server sent up to 121
players, 8.5 snapshots a second on average (6.8 at the lowest), longest wait
141 ms, 0 bad frames. The game drew 9.8 bodies on average and 60 at most,
against 5.7 and 29 in round 1. It ran at 5 frames a second. The player also
moved during the check, and the log shows both sides of the limit:

* Away from the corner crowd, the 64 nearest players hardly change. The body
  count climbed from 17 to 57 in 45 s (about one body a second) and held.
* Back in the running crowd, about five players a second enter the view, more
  than the game can build. After about 140 bodies built and deleted in two
  minutes, the title's create-ped task stopped finishing ("task did not
  finish; releasing the task handle"). Then the queue grew to 342 and the
  count fell to 1–3.

So in a crowd of hundreds running through one spot, the limit is how fast the
game builds bodies, not the network. The client gets every player in time.
Next: reuse a body that leaves the view for the next player that enters it,
instead of deleting one and creating another. Also keep the bodies for the
nearest players stable while the view changes around them.

### Tooling

* `pnet-load --roam --drivers F --car-model HEX` (`roam.rs`) and
  `leonida-mp client --roam --drivers F --area ...` for the GNS bots.
* The load test reports, per step: `roam`, `drivers`, `driving`,
  `claims_refused`, `travelled_km`. Cluster steps also get `handoffs_per_s`
  (the median 5 s rate of `pnet_cluster_route_moves_total`),
  `targeted_frames_per_s`, `broadcast_frames_per_s` and `vehicles`.
* `zones30k.ps1 -Roam -Drivers 0.15 -Solo -PlayMinutes N` (LeonidaMP's
  harness): the stress options, one game client instead of two, and the game
  kept open N minutes after its check.

## Load test results (21-22 December 2026)

Run 5b (`20261221-235931-dipcluster`) on the LeonidaMP VPS (56 threads): 30,000
`pnet-load` bots, protocol 10, 5 inputs a second, on the same box as an 8-front
gateway and four zones. Gateway: `--balance-zones --radius 250 --entities 12
--vehicles 6 --legacy-entities 48 --legacy-vehicles 24 --snap-threads 48`;
fronts on 49250 and 49270-49276 (3,750 bots each). `pnet-load`: `--roam --crowd
30000 --area -6000,-6000,6000,8000 --center=-149.8,217.6 --spacing 2
--dip=-322.8,45.6 --dip-radius 80 --drivers 0 --seconds 720 --steady --rate 5
--min-hz 15 --bind-ips 127.0.0.1-8`, 32 threads. The crowd stands in the
north-east zone next to the four-zone corner at (-322.8, 45.6) and dips 5-80 m
across the borders.

| 30,000 bots, 720 s | Result |
|---|---|
| Connected / welcomed / synced | 30,000 / 30,000 / 30,000 |
| Saw other players | 30,000 |
| Snapshot rate | 14.79 Hz average, p05 13.86 Hz, p50 14.73 Hz |
| Round trip | 72 ms average, p50 61 ms, p95 121 ms |
| Per-client traffic | 6.3 kbps up, 19.5 kbps down |
| Errors / malformed / stale frames | 0 / 0 / 0 |
| Zone players at the end | 7,501 / 7,315 / 7,350 / 7,834 |
| Balance moves | 25,056 in the first 30 s, then 0 |
| Border handoffs | 1 / 490 / 527 / 983 per zone, 0 failed |
| Gateway CPU | 23.1 cores average |
| Load generator CPU | 15.4 cores average |
| Load average | about 69 |

**Balancing.** In the first 30 s the balancer moved 25,056 players out of the
crowded north-east zone: 24,297 in the first round, then 379 and 380. From
00:00:31 the gateway logged `moves=0` for the rest of the run: every zone was
inside the ±5% band around the 7,500 target (7,125-7,875) and stayed there,
although bots kept crossing the corner border both ways (handoff transfers and
1,988 route moves). The remaining spread (about 7,300-7,870) is bots walking
back over a border plus the balancer's dead band, not load in one zone.

**Front cost.** Each front held 3,751 sessions and used 2.89 cores. Its loop was
98.5% busy: 49.3% packets, 44.7% snapshots, 3.4% tick, 1.1% other, 1.5% idle.
Snapshot passes took 31.9 ms on average and 45.4 ms at p95; tick rate averaged
14.45 Hz. A front received 18,654 inputs a second (26.4 us of loop time per
input) and built 51,819 snapshots a second at 45.8 us of CPU each (the sparse
bench measures 6.3 us). The gateway averaged 23.1 cores at 0.770 ms of CPU per
bot per second; the load generator averaged 15.4 cores. Flow pacing (the
`rtt_ms - path_min - 80 ms` rule) skipped 4.9% of inputs after 60 s; each
front's flow rate averaged 16.66 of 20 Hz (minimum 5, last 19.93 Hz) at 141 ms
average round trip and 0% loss. The gateway logged 31 `receive queue full`
warnings (1,207-28,770 dropped in a pass, loop lag 0.46-0.61 s, snapshot pass
14-38 ms) while the bots moved.

**Caveats.** The bots' report says `passed: false`: the `--min-hz 15` gate was
not met. The average was 14.79 Hz and 22,042 of 30,000 sessions fell below
15 Hz at some point. A front tops out at about 4,000-4,400 bots at 15 Hz under
this load. 60,000 bots at 15 Hz needs about 46 gateway cores (of 56) at today's
0.770 ms of CPU per bot per second, so it also needs the load generator on
another machine and about 35% less CPU per bot (mostly snapshot building in a
dense crowd), or more fronts with more snapshot threads each. The deploy script
splits `--snap-threads` as 48/fronts clamped to 4-16 and `--fronts` is capped
at 16.

Two later runs of the same test with the snapshot changes in this tree
(`20261222-021621-dipcluster` and `20261222-032951-dipcluster`) also report
`passed: false`: snapshot rate 8.32 Hz (p05 7.56) and 8.78 Hz (p05 8.32, p50
8.64), all 30,000 sessions below 15 Hz at some point; 0 errors, 0 malformed
frames and no gateway warning. The host was
busy with other tenants then (four Windows VMs, 12.5-26 cores): load average
26-94 (81 average over run 7, 67 in run 5b) on the 56 threads, and the
gateway status line (one front's loop, the whole process CPU) shows it:
`cpu_pct` 860-1724 against 2254-2698 in run 5b,
`flow_rate_hz_avg` 5-20 of 20 Hz (17.6-20.0 in run 5b), `flow_rtt_ms_avg`
65-641 ms (92-155 in run 5b), `loop_lag_max_ms` 1271 (592-1481 in run 5b);
the loop time went to packets (44-74%) and snapshots (25-52%), `idle` 0.
Zone polls took 43-54 ms each and merges averaged 48 ms. The bots' round
trip was 165-171 ms at p50 against 61 ms. So those two runs left the 15 Hz
gate without a clean result for the snapshot change.

**Run 8:** on 22 December 05:15-05:27 UTC the same test ran on the released
0.10.8 Linux server (`pnet-server-linux-x86_64`, SHA-256 `80878683…`) with
the same cluster flags, while the host was quiet (load average 5.4 at the
start; 1-minute average 65.7, maximum 80.8 over the run, against about 69 in
run 5b).

| 30,000 bots, 720 s (run 8) | Result |
|---|---|
| Connected / welcomed / synced | 30,000 / 30,000 / 30,000 |
| Saw other players | 30,000 |
| Snapshot rate | 18.67 Hz average, p05 18.08 Hz, p50 18.46 Hz |
| Sessions below 15 Hz at some point | 6 of 30,000 |
| Round trip | 81 ms average, p50 84 ms, p95 121 ms |
| Per-client traffic | 6.4 kbps up, 21.4 kbps down |
| Errors / malformed / stale frames | 0 / 0 / 0 |
| Entity checks | 0 (`checked_entities` 0; wrong/missing counters 0) |
| Zone players at the end | 7,500 / 7,431 / 7,434 / 7,635 |
| Balance moves | 25,345 in the first 48 s, then 0 |
| Border handoffs | 0 rejected, 0 failed in every zone |
| Gateway CPU | median 2,370% (23.7 cores), range 1,800-2,582% |
| Host load average (1 min) | average 65.7, maximum 80.8 |
| Gateway warnings | 0 |

**The gate is met.** The bots' report says `passed: true`: 18.67 Hz average
and 18.08 Hz at p05 against the 15 Hz gate, 30,000 synced, 0 errors,
0 malformed frames. The gate's `wrong_entities` counter is 0, but the roam
scene checks no entities (`checked_entities` 0), so that counter is no
evidence of entity agreement here. Six sessions fell below 15 Hz at some
point (22,042 in run 5b; the gate counts the average and p05, not single
sessions). This is one run at that load. The gateway logged no warning and no `receive queue
full` line; `recv_dropped` stayed 0 on every status line (queue peak
10,637-11,788 packets). The gateway status line over the steady window
(median): `cpu_pct` 2,370% of process CPU, `snapshot_pass_ms` 25 ms (pass p95
32.7 ms), `tick_hz_actual` 19.8 Hz, `flow_rate_hz_avg` 20.0 of 20 Hz (p05
16.6), `flow_rtt_ms_avg` 71 ms (p95 124 ms); loop time: packets 45.2%,
snapshots 48.8%, idle 2.0%, tick 0.7%, other 1.7%. The gateway held 29 merges a second
(average 30.6 ms, maximum 98 ms) and polled the zones 20 times a second
(average 47.6 ms).

**Balancing.** In the first 48 s the balancer moved 25,345 players out of the
north-east zone (24,536 in the first round, then 809); the gateway logged 3
failed moves in its first two 10-second balance lines and 0 from 05:16:23
UTC, when it logged `moves=0` for the rest of the run. On the gateway's own
10-second balance lines the zone spread averaged 260 and reached 364
against a tolerance of 375. The 5-second metrics samples of the steady
window (143) had a spread average of 271 and a maximum of 951; 132 of 143
were inside the ±5% band around 7,500 and 139 within twice the tolerance.
Zone warnings were only `progression save failed: file busy` (14/5/16/17
lines, retried on the next save).

### Game client in the swarm (VIEW)

A game bridge normally joins the protocol 10 state session, and `--entities 12`
caps a protocol 10 client at 12 bots. With `LEONIDAMP_STATE_V10=0` the bridge
joins as a protocol 9 (legacy) client instead, and `--legacy-entities 48`
applies.

In the run `rtbalance6` (22 December, 00:03-00:05 UTC) a game client stood at
the corner in the 30,000-bot dip swarm and joined as a protocol 10 client: for
105 s it was sent 11 players (the `--entities 12` cap), drew all 11 bodies, saw
0 bad frames and 0 fault lines, received 9.2-13.2 snapshots a second (bridge
RTT 63-145 ms, late 0, bad 0) and ran at 25-35 frames a second. That run ended
when the PC's GPU device was suspended (`0x887A0005`) before the autotest
printed its final RESULT line, so
the 24-visible-bodies gate has no pass yet. On 20 December (`rtview30k`, an
earlier gateway configuration) a protocol 9 client was sent up to 121 players
(60 within 30 m) and drew up to 60 bodies with 0 bad frames, but the run
failed the rate gates (5 frames a second, 8.5 snapshots a second average).

The protocol 9 run with `--legacy-entities 48` ran on 22 December (the run
script sets `EAGLE_EYE_VIEW_TEST_MIN=47`; the default gate is 24 bodies). In
`rtview47` (03:37-03:41 UTC) the client stood at the corner in the 30,000-bot
dip swarm (`20261222-032951-dipcluster`): the server said 30,001 players
online, 47 within this player's view range; every 5 s sample was sent 47
players and drew 47 bodies, 47 visible (the gate of 47 met), with 0 bad frames,
0 fault lines and 20-35 frames a second (average 24). The snapshot rate was
7-13 a second from +25 s to +110 s, then 3-7 a second (2.8 at the end), and
the bridge round trip rose to 600-900 ms: `RESULT FAIL: 44 samples; players
sent max 47; bodies max 47 avg 47.0; visible max 47 (need 47); snapshots avg
7.9/s min 2.8/s, longest wait 1016 ms; frames/s avg 24 min 20`. The 30,000
bots of that run got only 8.78 Hz (see above: host load average 80-93, front
`flow_rtt_ms_avg` up to 641 ms), so the viewer's rate followed the server's,
not the protocol 9 path.

The same test against a 6,000-bot corner crowd on the same cluster
(`20261222-034943-minicluster`, same gateway and flags) passed: `RESULT PASS:
44 samples; players sent max 47; bodies max 47 avg 47.0; visible max 47 (need
47); snapshots avg 29.6/s min 27.6/s, longest wait 78 ms; frames/s avg 26 min
14`, 0 bad frames, 0 fault lines (the nearest bot was 91-102 m away, none in
30 m). The bots of that run averaged 20.0 Hz (p05 20.0; gate 15 Hz met) at a
host load average of 27 (min 20, max 36), 0 errors, gateway 546% CPU and
87.4% idle.

The same test ran again inside the run 8 swarm on the quiet host
(`rtview47c`, 05:20-05:26 UTC, against the 0.10.8 server) and passed:
`RESULT PASS: 44 samples; players sent max 47; bodies max 47 avg 47.0;
visible max 47 (need 47); snapshots avg 21.0/s min 15.1/s, longest wait 94 ms;
frames/s avg 24 min 18`, 0 bad frames, 0 fault lines. The server said 30,001
players online; the client was sent 47 players in every sample (21-36 within
30 m, nearest 1.0-10.1 m) and drew 47 bodies in each of 44 samples except
one (46 at +85 s). The bridge round trip stayed at 46-138 ms while the bots
ran at 18.67 Hz.
