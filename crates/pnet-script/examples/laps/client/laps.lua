-- Measures laps. The gates come from the server (server.js); between two frames a car goes a metre or more, so the moment in which it went through
-- a gate is worked out from where it was before and where it is now.
local track, title, count, gates = nil, "", 0, {}
local due = 1             -- the gate that comes next; 1 is the line
local began, lastLap      -- when this lap began; how long the last one took
local before, beforeTime  -- the frame before this one
local best, record, holder
local hud

local function clock(ms)
  if not ms then return "-" end
  ms = math.floor(ms + 0.5)
  return string.format("%d:%06.3f", ms // 60000, (ms % 60000) / 1000)
end

-- Where between two places, from 0 to 1, somebody went through a gate, the right way round; nil: he did not.
local function through(gate, a, b)
  local dx, dy = gate[4] - gate[1], gate[5] - gate[2]  -- along the gate, to the right of whoever drives
  local mx, my = b.x - a.x, b.y - a.y
  local cross = mx * dy - my * dx                      -- below 0: he goes ahead
  if cross >= 0 then return nil end
  local qx, qy = gate[1] - a.x, gate[2] - a.y
  local t, s = (qx * dy - qy * dx) / cross, (qx * my - qy * mx) / cross
  if t < 0 or t > 1 or s < -0.05 or s > 1.05 then return nil end
  local up = a.z + (b.z - a.z) * t - (gate[3] + gate[6]) / 2
  if up < -4 or up > 9 then return nil end
  return t
end

local function show(part, text, color) if hud then hud:set(part, { text = text, color = color or "white" }) end end

local function passed(gate, time)
  if gate == 1 then
    if began and due == 1 then
      lastLap = time - began
      show("last", clock(lastLap), best and lastLap < best and "green" or "white")
      emitServer("laps:lap", track, math.floor(lastLap + 0.5))
    elseif began then
      notify("You have missed a gate: that lap does not count")
    end
    began, due = time, count > 1 and 2 or 1
  else
    due = gate < count and gate + 1 or 1
  end
  show("gate", began and count > 1 and string.format("%d of %d", due == 1 and count or due - 1, count) or "")
end

onTick(function()
  if not track or #gates < count then return end
  local me, now = getLocalPlayer(), getTime()
  local at = me and me.position
  if at and before then
    local far = (at.x - before.x) ^ 2 + (at.y - before.y) ^ 2
    if far > 3600 then
      began, due = nil, 1  -- he was put somewhere else
    elseif far > 0 then
      local t = through(gates[due], before, at)
      if t then
        passed(due, beforeTime + t * (now - beforeTime))
      elseif due ~= 1 then
        t = through(gates[1], before, at)
        if t then passed(1, beforeTime + t * (now - beforeTime)) end
      end
    end
  end
  before, beforeTime = at, now
end)

setInterval(function()
  if hud then hud:set("time", { text = began and string.format("%d:%04.1f", (getTime() - began) // 60000, (getTime() - began) % 60000 / 1000) or "0:00.0", muted = not began }) end
end, 100)

local function line(name, id, text)
  return { type = "row", children = { { type = "text", text = name, muted = true, size = 14, grow = 1 }, { type = "text", id = id, text = text, size = 16, bold = true, align = "right" } } }
end
local function open()
  hud = ui.open({
    id = "laps", anchor = "right", x = 0.985, y = 0.34, width = 230, pad = 14, gap = 6, opacity = 0.7,
    children = {
      { type = "row", children = { { type = "text", text = title, bold = true, size = 15, grow = 1 }, { type = "text", id = "gate", text = "", muted = true, size = 13 } } },
      { type = "text", id = "time", text = "0:00.0", size = 38, bold = true, align = "right", muted = true },
      line("Last lap", "last", clock(lastLap)), line("Your best", "best", clock(best)), line("Fastest here", "record", clock(record)),
      { type = "text", id = "holder", text = holder or "", muted = true, size = 13, align = "right" },
    },
  })
end

onNet("laps:track", function(name, what, many)
  if name ~= track then lastLap, best, record, holder = nil, nil, nil, nil end
  track, title, count, gates = name, what, many, {}
  began, due, before = nil, 1, nil
  open()
end)
onNet("laps:gate", function(number, lx, ly, lz, rx, ry, rz) gates[number] = { lx, ly, lz, rx, ry, rz } end)
onNet("laps:best", function(own, fastest, who)
  best, record, holder = own, fastest, who
  show("best", clock(best))
  show("record", clock(record))
  if hud then hud:set("holder", { text = holder or "" }) end
end)
onNet("laps:none", function()
  track, gates, count, began, before = nil, {}, 0, nil, nil
  if hud then hud:close() end
  hud = nil
end)

emitServer("laps:where")
