# The client

`pnet_core::client::Client` is one player's connection. It has a UDP socket and a state machine; there is no thread behind it and no async
runtime. You call `tick` from your own loop, 60 times a second or as often as your game draws a picture, and get back what has happened.

A complete one is [`examples/join.rs`](../crates/pnet-core/examples/join.rs): it joins, walks in a circle and tells who is near.

```bash
cargo run --release --example join -- 127.0.0.1:39400 keys/server.pub
```

## Joining

| Function | What it does |
| --- | --- |
| `Client::new(key, server, name, protocol)` | Opens a socket and sends the first packet. `key` is the content of `server.pub` |
| `Client::new_with_token(..., token)` | The same with a join token, for a server that asks for one |
| `Client::new_bound(..., address)` | The same from a chosen address of this machine |
| `Client::connect(...)`, `connect_with_token(...)` | Wait until the join is through, or for the time given. For tools |
| `set_session_token(token)` | The ticket of the account service, for a server that knows accounts. Before the first `tick` |
| `set_state_v11(Some(CellMode::State))` | Ask for the state of everybody in range as `ClientEvent::State`. Before the first `tick` |

A join without an answer fails after 25 seconds, with `ClientEvent::Failed`.

## Every turn of your loop

`tick(now_ms)` reads what has come, sends what is due, and returns events. `now_ms` is a clock of yours that only goes forward.

| Event | When |
| --- | --- |
| `Welcome8 { player_id, server_name }` | You are in. `client.welcomed` is true from now on |
| `State { state, npcs }` | The world as this client knows it, after every change: `state.to_snapshot()` has players and vehicles, `state.to_npc_batch()` the NPCs |
| `App { kind, data }` | A message of the game protocol as it came ([GAME_PROTOCOL.md](GAME_PROTOCOL.md)) |
| `Rtt(ms)` | A new measurement of the way there and back. `client.rtt_ms` has the last one |
| `Transfer(...)`, `Claimed(...)` | Only with several shards that hand players over ([SCALE.md](SCALE.md)) |
| `Failed(why)` | It is over, or never began. Make a new `Client` to try again |

## Telling the server

| Function | What it does |
| --- | --- |
| `send_input(&Input)` | Where you are, for positions only |
| `send_game_player(&PlayerInput)` | The same with speed, health, weapon, car, seat and looks |
| `send_raw_data(kind, body)` | One message that may get lost |
| `send_raw_reliable(kind, body)` | One message that arrives, in order |
| `input_spacing_ms()` | How long to wait between two states at least. A full server asks for fewer |
| `rebind()` | Moves to a new local port, and the connection with it |
| `close()` | Says goodbye |

Number your states: `seq` has to go up, and older ones are thrown away. The server checks each of them
([what it refuses](OPERATING.md#what-the-report-says)).

`client.set_wan(loss, jitter)` makes a bad line out of a good one, for tests.
