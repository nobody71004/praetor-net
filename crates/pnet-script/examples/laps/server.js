// Lap times on every map that has timing gates (docs/MULTIMAP.md): a track of Assetto Corsa has them, Neon Bay too, and a map of your own when
// it has places called place_time_0_l and place_time_0_r, place_time_1_l and so on: l is on the left of whoever drives, r on his right. Gate 0
// is the line where a lap begins and ends.
//
// The game of whoever drives measures, because only it sees every frame (client/laps.lua). What it says is checked here: a lap takes at least as
// long as it takes, nobody is faster than FASTEST from gate to gate, and he is at the line when he says so.
const FASTEST = 130; // metres a second
const SHORTEST = 15_000; // milliseconds, for a track that has only its line
const KEPT = 10;

let tracks = new Map(); // the map's name -> { title, gates, least, line }
const there = new Map(); // player -> { name, since }

const clock = (ms) => Math.floor(ms / 60000) + ":" + ((ms % 60000) / 1000).toFixed(3).padStart(6, "0");
const board = (name) => kvpGet("laps:" + name) ?? [];
const metres = (a, b) => Math.hypot(a[0] - b[0], a[1] - b[1], a[2] - b[2]);
// Whose lap it is: the account's, because names change. Without one, and in what was kept before 0.6.1, there is only the name.
const his = (player) => {
  const account = getPlayerAccount(player), name = getPlayerName(player);
  return (lap) => (lap.account && account ? lap.account === account : !lap.account && lap.who === name);
};

function read() {
  tracks = new Map();
  for (const map of maps.list()) {
    const sides = {};
    for (const p of maps.places(map.name) ?? []) {
      const [, number, side] = /^time_(\d+)_([lr])$/.exec(p.name) ?? [];
      if (side) (sides[number] ??= {})[side] = [p.x, p.y, p.z].map((v) => Math.round(v * 100) / 100);
    }
    const gates = [];
    for (let g; (g = sides[gates.length]) && g.l && g.r; ) gates.push([...g.l, ...g.r]);
    if (!gates.length) continue;
    const middle = gates.map((g) => [(g[0] + g[3]) / 2, (g[1] + g[4]) / 2, (g[2] + g[5]) / 2]);
    const way = middle.reduce((sum, at, i) => sum + metres(at, middle[(i + 1) % middle.length]), 0);
    tracks.set(map.name, { title: map.title || map.name, gates, line: middle[0], least: gates.length > 1 ? (way / FASTEST) * 1000 : SHORTEST });
  }
}

// What the HUD of somebody who is there says of the best ones.
function tell(player, name) {
  const all = board(name), own = all.find(his(player));
  emitClient("laps:best", player, own ? own.ms : null, all.length ? all[0].ms : null, all.length ? all[0].who : null);
}
function begin(player, name) {
  const track = tracks.get(name);
  if (!track) return end(player);
  there.set(player, { name, since: Date.now() });
  emitClient("laps:track", player, name, track.title, track.gates.length);
  track.gates.forEach((gate, i) => emitClient("laps:gate", player, i + 1, ...gate));
  tell(player, name);
}
function end(player) {
  if (there.delete(player)) emitClient("laps:none", player);
}

on("mapEntered", (player, name) => begin(player, name));
on("mapLeft", (player) => end(player));
on("playerDropped", (player) => there.delete(player));
on("mapsChanged", () => {
  read();
  // Its gates may be somewhere else now.
  for (const [player, { name }] of [...there]) begin(player, name);
});
// His game has the script now, and he may have been in the map for a while.
onNet("laps:where", (player) => {
  const at = there.get(player);
  if (at) begin(player, at.name);
});

onNet("laps:lap", (player, name, ms) => {
  const at = there.get(player), track = at && at.name === name && tracks.get(name);
  if (!track || typeof ms !== "number" || !Number.isFinite(ms)) return;
  ms = Math.round(ms);
  const took = Date.now() - at.since, stands = getPlayerPosition(player);
  if (ms < track.least || took < ms * 0.98 - 300 || !stands || metres([stands.x, stands.y, stands.z], track.line) > 150) {
    print(getPlayerName(player) + ": a lap of " + ms + " ms on " + name + " does not count (" + took + " ms since the last one)");
    return;
  }
  at.since = Date.now();
  const who = getPlayerName(player), all = board(name), old = all.find(his(player)), first = all[0];
  if (old && old.ms <= ms) return;
  const lap = { who, ms, account: getPlayerAccount(player) };
  const now = [...all.filter((one) => one !== old), lap].sort((a, b) => a.ms - b.ms).slice(0, KEPT);
  kvpSet("laps:" + name, now);
  if (now[0] === lap) {
    const before = first && first !== old ? ", " + ((first.ms - ms) / 1000).toFixed(3) + " s faster than " + first.who : "";
    sendChat(-1, who + " has driven " + track.title + " in " + clock(ms) + ": the fastest lap on this server" + before);
    for (const [other, { name: on_ }] of there) if (on_ === name) tell(other, name);
  } else {
    if (now.includes(lap)) sendChat(player, "Your best lap on " + track.title + ": " + clock(ms) + ", place " + (now.indexOf(lap) + 1));
    tell(player, name);
  }
});

registerCommand("laps", (player) => {
  const at = there.get(player), name = at ? at.name : null;
  const items = name
    ? board(name).map((lap, i) => ({ id: "lap" + i, label: i + 1 + ". " + lap.who, right: clock(lap.ms) }))
    : [...tracks].map(([map, track]) => ({ id: map, label: track.title, detail: board(map)[0]?.who ?? "Nobody has driven it yet", right: board(map)[0] ? clock(board(map)[0].ms) : "" }));
  ui.open(player, {
    id: "board", title: name ? tracks.get(name).title : "Lap times", subtitle: name ? "The fastest laps" : "The fastest lap on each track", focus: true, width: 460,
    children: [{ type: "list", id: "laps", rows: Math.min(10, Math.max(3, items.length)), items, placeholder: name ? "Nobody has driven it yet." : "This server has no track with timing gates." }],
  });
});

read();
