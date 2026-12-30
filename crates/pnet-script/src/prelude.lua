-- Praetor resource runtime, Lua side. Loaded into every resource's Lua state
-- before its own files. __lmp_host, __lmp_now and __lmp_functions come from the
-- runtime and are removed from the globals here.
local host, now, functions, side = __lmp_host, __lmp_now, __lmp_functions, __lmp_side
__lmp_host, __lmp_now, __lmp_functions, __lmp_side = nil, nil, nil, nil

local handlers, nets, commands, timers, ticks = {}, {}, {}, {}, {}
local nextTimer = 1
local pack, unpack = table.pack, table.unpack

local function report(where, err)
  host("log", pack("error", where .. ": " .. tostring(err)))
end

local function add(list, name, fn, what)
  if type(name) ~= "string" or type(fn) ~= "function" then
    error(what .. " expects (name, function)", 3)
  end
  local l = list[name]
  if not l then l = {}; list[name] = l end
  l[#l + 1] = fn
  return fn
end

function on(name, fn) return add(handlers, name, fn, "on") end
function onNet(name, fn) return add(nets, name, fn, "onNet") end
function off(name, fn)
  for _, list in ipairs({ handlers, nets }) do
    local l = list[name]
    if l then
      for i = #l, 1, -1 do if l[i] == fn then table.remove(l, i) end end
    end
  end
end
function emit(name, ...) host("emit", pack(name, ...)) end
if side == "server" then
  function emitClient(name, target, ...) host("emitClient", pack(name, target, ...)) end
else
  function emitServer(name, ...) host("emitServer", pack(name, ...)) end
end

function setTimeout(fn, ms)
  if type(fn) ~= "function" then error("setTimeout expects (function, ms)", 2) end
  local id = nextTimer
  nextTimer = id + 1
  timers[id] = { fn = fn, at = now() + math.max(0, tonumber(ms) or 0) }
  return id
end
function setInterval(fn, ms)
  local id = setTimeout(fn, ms)
  timers[id].every = math.max(1, tonumber(ms) or 0)
  return id
end
function clearTimer(id) timers[id] = nil end
clearTimeout, clearInterval = clearTimer, clearTimer

function registerCommand(name, fn, restricted)
  if type(name) ~= "string" or type(fn) ~= "function" then
    error("registerCommand expects (name, function[, restricted])", 2)
  end
  commands[name] = fn
  host("registerCommand", pack(name, restricted == true))
end

function onTick(fn)
  if type(fn) ~= "function" then error("onTick expects a function", 2) end
  ticks[#ticks + 1] = fn
  return fn
end

function print(...)
  local parts = pack(...)
  for i = 1, parts.n do parts[i] = tostring(parts[i]) end
  host("log", pack("info", table.concat(parts, " ", 1, parts.n)))
end

for _, name in ipairs(functions) do
  _G[name] = function(...) return host(name, pack(...)) end
end

-- ui: panels a script describes as tables (docs/SCRIPT_UI.md). The definition goes to the game as data; functions in it
-- (onClick, onChange, onSubmit, onSelect, onClose) stay here and run when the player does it.
if __ui then
  local raw = __ui
  __ui = nil
  local EVENTS = { onClick = "click", onChange = "change", onSubmit = "submit", onSelect = "select", onClose = "close" }
  -- Who has it open -> panel id -> { nodes = { node id -> { event -> fn } }, count }; the node "" is the panel itself. On
  -- the server every player has their own, so what one player's click runs is what was opened for that player; -1 is
  -- everybody's. On the client there is only 0.
  local panels = {}
  local function key_of(target) return side == "server" and target or 0 end
  local function get(target, id)
    local own = panels[key_of(target)]
    return own and own[id]
  end
  local function forget(target, id)
    for who, own in pairs(panels) do
      if side ~= "server" or target == -1 or who == target then
        if id then own[id] = nil end
        if not id or next(own) == nil then panels[who] = nil end
      end
    end
  end
  local WHERE = side == "server" and "ui.open expects (player, table)" or "ui.open expects a table"

  -- A copy of a widget without its functions, which go into `kept`.
  local function plain(def, kept, count, panel, depth)
    if type(def) ~= "table" then return def end
    if depth > 14 then error("ui: rows and columns more than 12 deep", 0) end
    local copy, mine = {}, nil
    for key, value in pairs(def) do
      if type(value) == "function" then
        if not EVENTS[key] then error("ui: " .. tostring(key) .. " is a function; only onClick, onChange, onSubmit, onSelect and onClose can be", 0) end
        mine = mine or {}
        mine[EVENTS[key]] = value
      elseif key == "children" and type(value) == "table" then
        local children, n = {}, 0
        for i = 1, #value do
          if value[i] ~= false and value[i] ~= nil then
            n = n + 1
            children[n] = plain(value[i], kept, count, false, depth + 1)
          end
        end
        copy.children = children
      else
        copy[key] = value
      end
    end
    if mine then
      if not panel and copy.id == nil then
        count.n = count.n + 1
        copy.id = "#" .. count.n
      end
      kept[panel and "" or tostring(copy.id)] = mine
    end
    return copy
  end

  local Panel = {}
  Panel.__index = Panel
  local function send(target, ...)
    if side == "server" then return raw(target, ...) end
    return raw(...)
  end
  -- panel:set("price", { text = "$20" }) changes a widget, panel:set({ title = "..." }) the panel itself.
  function Panel:set(node, props)
    if type(node) == "table" then node, props = "", node end
    if type(props) ~= "table" then error("panel:set expects (id, table) or (table)", 2) end
    local kept = {}
    local list = get(self.target, self.id)
    local copy = plain(props, kept, list and list.count or { n = 0 }, node == "", 1)
    if list then
      -- Functions given to `set` belong to the widget that is changed.
      if node ~= "" and copy.id ~= nil and kept[tostring(copy.id)] then
        local own = kept[tostring(copy.id)]
        kept[tostring(copy.id)] = nil
        kept[node] = own
      end
      for id, events in pairs(kept) do
        list.nodes[id] = list.nodes[id] or {}
        for event, fn in pairs(events) do list.nodes[id][event] = fn end
      end
    end
    if node ~= "" then copy.id = nil end
    send(self.target, "set", self.id, tostring(node), copy)
    return self
  end
  function Panel:on(node, event, fn)
    if fn == nil then node, event, fn = "", node, event end
    if type(fn) ~= "function" then error("panel:on expects (id, event, function)", 2) end
    local list = get(self.target, self.id)
    if list then
      list.nodes[node] = list.nodes[node] or {}
      list.nodes[node][EVENTS[event] or event] = fn
    end
    return self
  end
  function Panel:close() ui.close(side == "server" and self.target or self.id, self.id) end

  ui = {}
  function ui.open(target, def)
    if side ~= "server" then target, def = nil, target end
    if type(def) ~= "table" or (side == "server" and type(target) ~= "number") then error(WHERE, 2) end
    if type(def.id) ~= "string" or def.id == "" then error("ui.open: a panel needs an id", 2) end
    local kept, count = {}, { n = 0 }
    local ok, copy = pcall(plain, def, kept, count, true, 1)
    if not ok then error(copy, 2) end
    if copy.children == nil then copy.children = {} end
    if target == -1 then forget(-1, def.id) end
    local who = key_of(target)
    panels[who] = panels[who] or {}
    panels[who][def.id] = { nodes = kept, count = count }
    send(target, "open", def.id, "", copy)
    return setmetatable({ id = def.id, target = target }, Panel)
  end
  function ui.close(target, id)
    if side ~= "server" then id = id or target; target = nil end
    send(target, "close", id or "", "", {})
    forget(target, id)
  end
  function ui.closeAll(target)
    send(target, "close", "", "", {})
    forget(target)
  end

  local me = host("getResourceName", pack())
  local function heard(source, resource, panel, node, kind, value)
    if resource ~= me then return end
    local list = get(source, panel) or (side == "server" and get(-1, panel) or nil)
    local events = list and list.nodes[node]
    local fn = events and events[kind]
    if kind == "close" then
      local own = panels[key_of(source)]
      if own then own[panel] = nil end
    end
    if fn then
      if side == "server" then fn(source, value) else fn(value) end
    end
  end
  if side == "server" then
    onNet("leonida:ui", heard)
    on("playerDropped", function(id) if type(id) == "number" and id ~= -1 then forget(id) end end)
  else on("leonida:ui", function(...) heard(nil, ...) end) end
end

-- onKey("E", fn): when a key goes down in the game (not while the player types).
if isKeyDown then
  local codes = { SPACE = 0x20, ENTER = 0x0D, TAB = 0x09, ESCAPE = 0x1B, BACKSPACE = 0x08, SHIFT = 0x10, CTRL = 0x11, ALT = 0x12,
    PAGEUP = 0x21, PAGEDOWN = 0x22, END = 0x23, HOME = 0x24, LEFT = 0x25, UP = 0x26, RIGHT = 0x27, DOWN = 0x28, INSERT = 0x2D,
    DELETE = 0x2E }
  function onKey(key, fn)
    local code = key
    if type(key) == "string" then
      local name = key:upper()
      local f = tonumber(name:match("^F(%d+)$"))
      code = codes[name] or (f and f >= 1 and f <= 24 and 0x6F + f) or (name:match("^[A-Z0-9]$") and name:byte()) or nil
    end
    if type(code) ~= "number" or type(fn) ~= "function" then error("onKey expects (key, function)", 2) end
    local down = true  -- a key that is held when the script starts does not count
    onTick(function()
      local is = isKeyDown(code)
      if is and not down then fn() end
      down = is
    end)
  end
end

-- map: markers a script puts on the players' maps (docs/MAP.md). The game itself draws them; they go when the resource
-- stops.
if __map then
  local raw = __map
  __map = nil
  local Marker = {}
  Marker.__index = Marker
  -- marker:set({ label = "Closed", colour = "grey" }) changes what the table names, marker:set({ x = .., y = .. }) moves it.
  function Marker:set(def) raw("set", self.id, def) return self end
  function Marker:remove() raw("remove", self.id) end
  map = {
    marker = function(def) return setmetatable({ id = raw("add", def) }, Marker) end,
    remove = function(marker) raw("remove", type(marker) == "table" and marker.id or marker) end,
    clear = function() raw("clear") end,
    -- (player, x, y, z), (player, { x, y, z by name }), or (player) for none.
    destination = function(player, x, y, z)
      if type(x) == "table" then x, y, z = x.x, x.y, x.z end
      raw("destination", player, x, y, z)
    end,
  }
end

-- maps: other maps than the game's own (docs/MULTIMAP.md). A place is one on that map.
if __maps then
  local raw = __maps
  __maps = nil
  maps = {
    list = function() return raw("list") end,
    -- What has a name on that map, in the world: { name, vehicle, x, y, z, heading by name }, ...
    places = function(map) return raw("places", map) end,
    -- (player, "name") to where people begin there, (player, "name", { x, y, z, heading by name }), or (player) back to the game's own world.
    go = function(player, map, at) raw("go", player, map, at) end,
    -- ("name", { x, y, z, turn by name }): its own 0, 0, 0 is there from now on, in the city; ("name"): it stands at its own place again.
    place = function(map, at) raw("place", map, at) end,
  }
end

local function call(where, fn, args)
  local ok, result = xpcall(fn, debug and debug.traceback or tostring, unpack(args, 1, args.n or #args))
  if not ok then report(where, result); return nil end
  return result
end

function __lmp_dispatch(kind, name, args)
  if kind == "command" then
    local fn = commands[name]
    if fn then call("command /" .. name, fn, args) end
    return true
  end
  local list = (kind == "net") and nets[name] or handlers[name]
  if not list then return true end
  local copy = { unpack(list) }
  local keep = true
  for _, fn in ipairs(copy) do
    if call(kind .. " " .. name, fn, args) == false then keep = false end
  end
  return keep
end

function __lmp_timers()
  local t = now()
  local due = {}
  for id, timer in pairs(timers) do
    if timer.at <= t then due[#due + 1] = id end
  end
  table.sort(due)
  for _, id in ipairs(due) do
    local timer = timers[id]
    if timer then
      if timer.every then timer.at = t + timer.every else timers[id] = nil end
      call("timer", timer.fn, { n = 0 })
    end
  end
end

function __lmp_tick()
  for _, fn in ipairs(ticks) do call("tick", fn, { n = 0 }) end
end
