# Security policy

## Scope

PRAETOR NET/1 is a private-preview networking stack. This build includes a
hybrid post-quantum handshake, stateless handshake cookies, signed join tokens,
in-place rekeying, authenticated records, replay defence, source-address
validation, per-session congestion control and input validation.

It has **not** had an independent cryptographic audit. Treat it as
research-grade infrastructure until that audit is closed. One-use join tokens
are out of scope for 1.0: a token is a bearer credential and a replay store is
needed to make it single-use.

## Reporting a vulnerability

Do not open a public issue for a security problem. Use the repository's private
security advisory feature on GitHub:

1. Open the **Security** tab.
2. Choose **Advisories**.
3. Create a private draft advisory with the details and a reproduction.

Include:

- affected version or commit
- a minimal reproduction
- impact and attack path
- any suggested fix

## Implemented protections

- **Admission:** a new source must answer a stateless cookie bound to its
  address, port and a ten-second time slot before the server allocates a pending
  slot. A spoofed flood fills no handshake state and triggers no ML-KEM work.
- **Join authentication:** an Ed25519 token with an expiry and an optional name
  binding is checked before the KEM step. Tokens are bearer credentials.
- **Rekey:** a send direction rotates its key before 2^24 records by default.
  The next key is an HMAC of the current key and the epoch; the receiver derives
  forward and keeps four old epochs for reordering. The chain is one-way. The
  epoch is authenticated in every record, so a lost packet cannot break the
  schedule, and a key epoch more than 64 ahead is rejected without derivation.
- **Migration:** a valid record from a new address triggers a nonce challenge to
  that address. The session switches only after the echo; the old address stays
  authoritative until then. An off-path attacker cannot forge either message.
- **Replay:** 32-packet window per epoch; a replay is rejected before decrypt.
- **Liveness:** only a packet the player's key opens counts as a sign of life. A
  forged packet with a player's address and session number does not keep a dead
  session open.
- **Overload:** per-player log lines and old state packets are thinned out before
  they can hold up the packet loop, so a flood costs snapshot rate, not
  sessions ([docs/ZONE_SERVERS.md](docs/ZONE_SERVERS.md#when-the-machine-is-too-small)).

## Exposure that remains

- **Join tokens are bearer credentials.** Anyone who sees a valid token can use
  it until it expires. The init is plaintext, so a network observer can copy a
  token. Use short lifetimes and a firewall. Tokens are not one-use. Use a
  different join key per shard; there is no audience field.
- **Handoff tickets trust the source shard's key.** A target must pin the
  public key of each source shard it accepts, with one
  `--handoff-trust SHARD_ID=PATH` per source. The TCP handoff listener checks
  that key before staging. It has no TLS layer, so run the handoff port on a
  private network or VPN. `Hold` and `Export` are loopback-only; imports are
  authenticated by the signed ticket. Staged imports expire with the ticket
  lifetime, but authority and replay state are in memory: a target restart can
  accept a replayed ticket until its TTL ends.
- **Path validation does not traverse a symmetric NAT.** It preserves a
  session through rebinding; it does not punch a new hole.
- **Compression is optional and off by default.** The RLE decoder has a
  declared-length bound and rejects overruns; it is not a general compression
  library.
- **Not audited.** The construction is documented and tested, but it is not a
  substitute for an independent cryptographic review. A source crash after the
  target commits but before the source releases can leave both sides
  authoritative; a production deployment needs a journal or reconciliation.

The transport uses the vendored Praetor X-Wing construction and a new datagram
record profile. It is **not** PSEAL/1, and it does not claim PSEAL's SIV or key
commitment properties. See [`docs/WIRE.md`](docs/WIRE.md) for the exact bytes
and [`SECURITY.md`](SECURITY.md) for reporting.

## Operational baseline

- Keep `server.key`, `join.key` and the shard handoff keys private. Ship only
  `server.pub`; give `join.pub` to the shard.
- Set `--join-public-key keys/join.pub` on a public shard. A non-loopback bind
  refuses to start without it; do not use `--allow-open` on a public address.
- Issue short-lived tokens; the init is plaintext, so a copied bearer token is
  valid until it expires. Use a different join key per shard; there is no
  audience field.
- Use a firewall; open only the UDP game port.
- Keep `--hs-per-ip` low on a public address (the default is 32; until 0.1.0
  it was 100,000). It is how many handshakes an address may start in a second,
  and how many it may leave unfinished: each of those holds a place for ten
  seconds.
- Zone RPC is encrypted and authenticated, but keep its ports on loopback or a
  private network all the same. Give the peer key to zones only.
- `moderation.json` holds the bans. A server that finds it damaged does not
  start, so a ban never disappears unnoticed.
- Do not run as root.
- Use a DDoS scrubbing layer before a public launch.
- Keep the metrics and admin ports on loopback. They require the admin token
  and refuse a non-loopback bind.
- Do not rely on pnet for account identity or anti-cheat.
