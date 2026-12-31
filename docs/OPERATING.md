# Running a server

What the [README](../README.md#run-a-server) has no room for. The cluster and all its options are in [ZONE_SERVERS.md](ZONE_SERVERS.md).

## Keys and tokens

```bash
pnet-server keygen --out keys
```

| File | What it is |
| --- | --- |
| `server.pub` | The server's public key, 1,216 bytes. Every client needs it, and the server list hands it out |
| `server.key` | The secret to it. It never leaves the server and never goes into git |
| `join.pub`, `join.key` | The pair for join tokens. The server gets `join.pub`; `join.key` stays with whoever hands tokens out |

`pnet-server join-keygen --out keys` makes only the second pair. On Linux and macOS the secret files are made for their owner alone.

A server that other machines can reach starts only with `--join-public-key` or `--allow-open`. With the first, everybody needs a token:

```bash
pnet-server token --join-key keys/join.key --name Anna --ttl-seconds 600
```

A token has no server in it, so give each server a pair of its own. Without `--name`, any name can use it. It can be copied while it is valid:
keep the time short.

A new server key means that everybody needs the new `server.pub`. Start a second server with it and let people move over, or change it while
nobody is on.

## As a service on Linux

```bash
sudo useradd --system --home /opt/pnet --shell /usr/sbin/nologin pnet
sudo mkdir -p /opt/pnet/bin /etc/pnet/keys
sudo cp target/release/pnet-server /opt/pnet/bin/
sudo cp keys/server.key /etc/pnet/keys/
sudo chown -R pnet:pnet /opt/pnet /etc/pnet
sudo chmod 600 /etc/pnet/keys/server.key
sudo cp deploy/pnet.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now pnet
journalctl -u pnet -f
```

[`deploy/pnet.service`](../deploy/pnet.service) is a test server that everybody with `server.pub` can join; its comments say what to change.
Tokens such as `PRAETOR_SERVER_TOKEN` go into `/etc/pnet/pnet.env`, readable for `pnet` only.

- Open the UDP port of the game, and the TCP port of the maps if there are other maps. Leave the admin and the metrics port on `127.0.0.1`
  and reach them through an SSH tunnel.
- The system limits how much may wait in a socket. For many players put these two into `/etc/sysctl.d/90-pnet.conf`; the server's log says
  at the start what it got:

  ```text
  net.core.rmem_max = 16777216
  net.core.wmem_max = 16777216
  ```

- When the server stops, it saves its characters first. Give it the time: systemd's usual 90 seconds are enough.

## What the report says

The server prints one when it stops, and `--report FILE` writes it into a file. Most of the numbers are in `/metrics` too, while it runs
(`--metrics`). These are worth knowing:

| Number | What it means |
| --- | --- |
| `recv_dropped` | Packets that were thrown away because the server did not get round to them. The log says `receive queue full`. The machine is too small, or the socket's buffer |
| `packets_shed` | Packets left unread on purpose while the server was behind. Only the newest of each player counted |
| `snapshot_pass_p95_ms`, `loop_lag_max_ms` | How long a round of updates takes, and how late the loop was at worst |
| `handshake_rate_limited` | Joins refused because one address asked too often (`--hs-per-ip`) |
| `handshake_failures`, `cookie_failures` | Joins that were wrong or too old. A few are normal, thousands are somebody trying |
| `violations` | States of players that the world refused. The packets were fine, their content was not |

`violation_reasons` splits the last one: `non_finite` (not a number), `out_of_bounds` (more than 100 km out), `impossible_move` (faster than
300 metres a second, with 8 metres to spare), `weapon_out_of_range`, `invalid_slot`. Somebody who gets into a car or out of it may jump to it, as
long as he is near enough to do so.
