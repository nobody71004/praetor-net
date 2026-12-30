// Praetor resource runtime, JavaScript side. Loaded into every resource's
// JavaScript context before its own files. __lmp_host, __lmp_now,
// __lmp_functions and __lmp_side come from the runtime and are removed here.
(function (g) {
  const host = g.__lmp_host;
  const now = g.__lmp_now;
  const functions = JSON.parse(g.__lmp_functions);
  const side = g.__lmp_side;
  delete g.__lmp_host;
  delete g.__lmp_now;
  delete g.__lmp_functions;
  delete g.__lmp_side;

  const call = (name, args) => {
    const text = host(name, JSON.stringify(args, (k, v) => (v === undefined ? null : v)));
    return text === undefined || text === null || text === "" ? undefined : JSON.parse(text);
  };
  const report = (where, error) => {
    const text = error && error.stack ? String(error) + "\n" + error.stack : String(error);
    call("log", ["error", where + ": " + text]);
  };

  const handlers = new Map();
  const nets = new Map();
  const commands = new Map();
  const timers = new Map();
  const ticks = [];
  let nextTimer = 1;

  const add = (map, name, fn, what) => {
    if (typeof name !== "string" || typeof fn !== "function") {
      throw new TypeError(what + " expects (name, function)");
    }
    if (!map.has(name)) map.set(name, []);
    map.get(name).push(fn);
    return fn;
  };

  g.on = (name, fn) => add(handlers, name, fn, "on");
  g.onNet = (name, fn) => add(nets, name, fn, "onNet");
  g.off = (name, fn) => {
    for (const map of [handlers, nets]) {
      const list = map.get(name);
      if (!list) continue;
      for (let i = list.length - 1; i >= 0; i--) if (list[i] === fn) list.splice(i, 1);
    }
  };
  g.emit = (name, ...args) => { call("emit", [name, ...args]); };
  if (side === "server") {
    g.emitClient = (name, target, ...args) => { call("emitClient", [name, target, ...args]); };
  } else {
    g.emitServer = (name, ...args) => { call("emitServer", [name, ...args]); };
  }

  g.setTimeout = (fn, ms) => {
    if (typeof fn !== "function") throw new TypeError("setTimeout expects (function, ms)");
    const id = nextTimer++;
    timers.set(id, { fn, at: now() + Math.max(0, Number(ms) || 0), every: 0 });
    return id;
  };
  g.setInterval = (fn, ms) => {
    const id = g.setTimeout(fn, ms);
    timers.get(id).every = Math.max(1, Number(ms) || 0);
    return id;
  };
  g.clearTimer = (id) => { timers.delete(id); };
  g.clearTimeout = g.clearTimer;
  g.clearInterval = g.clearTimer;

  g.registerCommand = (name, fn, restricted) => {
    if (typeof name !== "string" || typeof fn !== "function") {
      throw new TypeError("registerCommand expects (name, function[, restricted])");
    }
    commands.set(name, fn);
    call("registerCommand", [name, restricted === true]);
  };
  g.onTick = (fn) => {
    if (typeof fn !== "function") throw new TypeError("onTick expects a function");
    ticks.push(fn);
    return fn;
  };

  const line = (args) => args.map((a) => (typeof a === "string" ? a : JSON.stringify(a))).join(" ");
  g.console = {
    log: (...a) => call("log", ["info", line(a)]),
    info: (...a) => call("log", ["info", line(a)]),
    warn: (...a) => call("log", ["warn", line(a)]),
    error: (...a) => call("log", ["error", line(a)]),
  };
  g.print = g.console.log;

  for (const name of functions) {
    g[name] = (...args) => call(name, args);
  }

  // ui: panels a script describes as objects (docs/SCRIPT_UI.md). The definition goes to the game as data; functions in it
  // (onClick, onChange, onSubmit, onSelect, onClose) stay here and run when the player does it.
  if (g.__ui) {
    const raw = g.__ui;
    delete g.__ui;
    const server = side === "server";
    const EVENTS = { onClick: "click", onChange: "change", onSubmit: "submit", onSelect: "select", onClose: "close" };
    // Who has it open and the panel's id -> { nodes: node id -> { event: fn }, count }; the node "" is the panel itself.
    // On the server every player has their own, so what one player's click runs is what was opened for that player; -1 is
    // everybody's.
    const panels = new Map();
    const at = (target, id) => (server ? target : "") + "\n" + id;
    const forget = (target, id) => {
      for (const key of [...panels.keys()]) {
        const cut = key.indexOf("\n");
        if ((!server || target === -1 || key.slice(0, cut) === String(target)) && (id === undefined || key.slice(cut + 1) === id)) panels.delete(key);
      }
    };

    // A copy of a widget without its functions, which go into `kept`.
    const plain = (def, kept, count, panel, depth) => {
      if (def === null || typeof def !== "object" || Array.isArray(def)) return def;
      if (depth > 14) throw new Error("ui: rows and columns more than 12 deep");
      const copy = {};
      let mine = null;
      for (const key of Object.keys(def)) {
        const value = def[key];
        if (value === undefined) continue;
        if (typeof value === "function") {
          if (!EVENTS[key]) throw new TypeError(`ui: ${key} is a function; only onClick, onChange, onSubmit, onSelect and onClose can be`);
          (mine = mine || {})[EVENTS[key]] = value;
        } else if (key === "children" && Array.isArray(value)) {
          copy.children = value.filter((c) => c !== null && c !== undefined && c !== false).map((c) => plain(c, kept, count, false, depth + 1));
        } else copy[key] = value;
      }
      if (mine) {
        if (!panel && copy.id === undefined) copy.id = "#" + ++count.n;
        kept.set(panel ? "" : String(copy.id), mine);
      }
      return copy;
    };
    const send = (target, ...rest) => (server ? raw(target, ...rest) : raw(...rest));

    class Panel {
      constructor(id, target) { this.id = id; this.target = target; }
      // panel.set("price", { text: "$20" }) changes a widget, panel.set({ title: "..." }) the panel itself.
      set(node, props) {
        if (node !== null && typeof node === "object") { props = node; node = ""; }
        if (props === null || typeof props !== "object") throw new TypeError("panel.set expects (id, object) or (object)");
        const list = panels.get(at(this.target, this.id));
        const kept = new Map();
        const copy = plain(props, kept, list ? list.count : { n: 0 }, node === "", 1);
        if (list) {
          for (const [id, events] of kept) {
            // Functions given to `set` belong to the widget that is changed.
            const to = id === String(copy.id) && node !== "" ? node : id;
            list.nodes.set(to, Object.assign(list.nodes.get(to) || {}, events));
          }
        }
        if (node !== "") delete copy.id;
        send(this.target, "set", this.id, String(node), copy);
        return this;
      }
      on(node, event, fn) {
        if (fn === undefined) { fn = event; event = node; node = ""; }
        if (typeof fn !== "function") throw new TypeError("panel.on expects (id, event, function)");
        const list = panels.get(at(this.target, this.id));
        if (list) list.nodes.set(node, Object.assign(list.nodes.get(node) || {}, { [EVENTS[event] || event]: fn }));
        return this;
      }
      close() { if (server) g.ui.close(this.target, this.id); else g.ui.close(this.id); }
    }

    g.ui = {
      open(target, def) {
        if (!server) { def = target; target = undefined; }
        if (def === null || typeof def !== "object" || (server && typeof target !== "number")) {
          throw new TypeError(server ? "ui.open expects (player, object)" : "ui.open expects an object");
        }
        if (typeof def.id !== "string" || !def.id) throw new TypeError("ui.open: a panel needs an id");
        const kept = new Map();
        const count = { n: 0 };
        const copy = plain(def, kept, count, true, 1);
        if (copy.children === undefined) copy.children = [];
        if (target === -1) forget(-1, def.id);
        panels.set(at(target, def.id), { nodes: kept, count });
        send(target, "open", def.id, "", copy);
        return new Panel(def.id, target);
      },
      close(target, id) {
        if (!server) { id = id === undefined ? target : id; target = undefined; }
        send(target, "close", id === undefined ? "" : String(id), "", {});
        forget(target, id === undefined ? undefined : String(id));
      },
      closeAll(target) {
        send(target, "close", "", "", {});
        forget(target);
      },
    };

    const me = call("getResourceName", []);
    const heard = (source, resource, panel, node, kind, value) => {
      if (resource !== me) return;
      const list = panels.get(at(source, panel)) || (server ? panels.get(at(-1, panel)) : undefined);
      const events = list && list.nodes.get(node);
      const fn = events && events[kind];
      if (kind === "close") panels.delete(at(source, panel));
      if (fn) { if (server) fn(source, value); else fn(value); }
    };
    if (server) {
      g.onNet("leonida:ui", heard);
      g.on("playerDropped", (id) => { if (typeof id === "number" && id !== -1) forget(id); });
    } else g.on("leonida:ui", (...args) => heard(undefined, ...args));
  }

  // onKey("E", fn): when a key goes down in the game (not while the player types).
  if (g.isKeyDown) {
    const codes = { SPACE: 0x20, ENTER: 0x0d, TAB: 0x09, ESCAPE: 0x1b, BACKSPACE: 0x08, SHIFT: 0x10, CTRL: 0x11, ALT: 0x12, PAGEUP: 0x21,
      PAGEDOWN: 0x22, END: 0x23, HOME: 0x24, LEFT: 0x25, UP: 0x26, RIGHT: 0x27, DOWN: 0x28, INSERT: 0x2d, DELETE: 0x2e };
    g.onKey = (key, fn) => {
      let code = key;
      if (typeof key === "string") {
        const name = key.toUpperCase();
        const f = /^F(\d+)$/.exec(name);
        code = codes[name] || (f && f[1] >= 1 && f[1] <= 24 ? 0x6f + Number(f[1]) : /^[A-Z0-9]$/.test(name) ? name.charCodeAt(0) : undefined);
      }
      if (typeof code !== "number" || typeof fn !== "function") throw new TypeError("onKey expects (key, function)");
      let down = true; // a key that is held when the script starts does not count
      g.onTick(() => {
        const is = g.isKeyDown(code);
        if (is && !down) fn();
        down = is;
      });
    };
  }

  // map: markers a script puts on the players' maps (docs/MAP.md). The game itself draws them; they go when the resource
  // stops.
  if (g.__map) {
    const raw = g.__map;
    delete g.__map;
    class Marker {
      constructor(id) { this.id = id; }
      // marker.set({ label: "Closed", colour: "grey" }) changes what the object names, marker.set({ x, y }) moves it.
      set(def) { raw("set", this.id, def); return this; }
      remove() { raw("remove", this.id); }
    }
    g.map = Object.freeze({
      marker: (def) => new Marker(raw("add", def)),
      remove: (marker) => { raw("remove", marker instanceof Marker ? marker.id : marker); },
      clear: () => { raw("clear"); },
      // (player, x, y, z), (player, { x, y, z }), or (player) for none.
      destination: (player, x, y, z) => {
        if (x !== null && typeof x === "object") ({ x, y, z } = x);
        raw("destination", player, x === undefined ? null : x, y === undefined ? null : y, z === undefined ? null : z);
      },
    });
  }

  // maps: other maps than the game's own (docs/MULTIMAP.md). A place is one on that map.
  if (g.__maps) {
    const raw = g.__maps;
    delete g.__maps;
    g.maps = Object.freeze({
      list: () => raw("list"),
      // What has a name on that map, in the world: [{ name, vehicle, x, y, z, heading }, ...]
      places: (map) => raw("places", map),
      // (player, "name") to where people begin there, (player, "name", { x, y, z, heading }), or (player) back to the game's own world.
      go: (player, map, at) => { raw("go", player, map === undefined ? null : map, at === undefined ? null : at); },
      // ("name", { x, y, z, turn }): its own 0, 0, 0 is there from now on, in the city; ("name"): it stands at its own place again.
      place: (map, at) => { raw("place", map, at === undefined ? null : at); },
    });
  }

  const run = (where, fn, args) => {
    try {
      return fn(...args);
    } catch (error) {
      report(where, error);
      return undefined;
    }
  };

  g.__lmp_dispatch = (kind, name, argsJson) => {
    const args = JSON.parse(argsJson);
    if (kind === "command") {
      const fn = commands.get(name);
      if (fn) run("command /" + name, fn, args);
      return "true";
    }
    const list = (kind === "net" ? nets : handlers).get(name);
    if (!list) return "true";
    let keep = true;
    for (const fn of list.slice()) {
      if (run(kind + " " + name, fn, args) === false) keep = false;
    }
    return keep ? "true" : "false";
  };

  g.__lmp_timers = () => {
    const t = now();
    const due = [];
    for (const [id, timer] of timers) if (timer.at <= t) due.push(id);
    due.sort((a, b) => a - b);
    for (const id of due) {
      const timer = timers.get(id);
      if (!timer) continue;
      if (timer.every) timer.at = t + timer.every;
      else timers.delete(id);
      run("timer", timer.fn, []);
    }
  };

  g.__lmp_tick = () => {
    for (const fn of ticks) run("tick", fn, []);
  };
})(globalThis);
