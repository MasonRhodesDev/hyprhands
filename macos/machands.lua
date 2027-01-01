local M = {}

local json = hs.json
local types = hs.eventtap.event.types
local props = hs.eventtap.event.properties

M.TAG = 0x6d616368
M.VERSION = "0.3.0"

local HOME = os.getenv("HOME")
local STATE_DIR = HOME .. "/.local/state/machands"
local STOP_FILE = STATE_DIR .. "/stop"
local SESSION_IDLE = 300
local LINGER = 2.5
local TREE_NODE_CAP = 3000
local TREE_TIME_CAP = 2.0
local TREE_SLICE = 0.012
local AX_TIMEOUT = 0.25
local VALUE_CHARS = 2000
local LABEL_VALUE_CHARS = 120
local TOLERANCE = 64
local COOLOFF = 5
local CAPTURE_SETTLE = 0.06
local TYPE_PACE = 0.003
local TYPE_COST = 0.008
local TYPE_SECONDS = 24
local TYPE_LIMIT = 28
local FOCUS_SETTLE = 0.2
local ANSWER_TIMEOUT = 0.05
local ANSWER_GAP = 0.03
local NO_ANSWER = "Messaging failed"
local ANSWER_PROMPT = 0.01
local ANSWER_LIMIT = 3
local FIELD_LIMIT = 2
local FIELD_SPARE = 1
local COUNT_LIMIT = 0.5
local WAKE_LIMIT = 0.3
local BUSY_GAP = 0.25
local OPEN_GAP = 0.05
local OPEN_LIMIT = 20
local WINDOWLESS_AFTER = 3
local NEW_WINDOW_LIMIT = 2
local COUNTER_SETTLE = 0.05
local HELPER_HEIGHTS = 100
local ASK_SHARE = 3
local CLIENT_GONE = 3
local MAX_CLICKS = 3
local LINES_PER_NOTCH = 3
local FLICK_STEP = 0.01
local FLICK_DECAY = 5
local JOB_TTL = 120
local PASSWORD_FIELD = "AXSecureTextField"
local TREE_SWITCH = "AXManualAccessibility"
local TEXT_ROLES = { AXTextField = true, AXTextArea = true, AXComboBox = true, AXSearchField = true }
local NO_SUCH_ATTRIBUTE = "Attribute is not supported by target"
local ANSWERS_WITHOUT_VALUE = {
  [NO_SUCH_ATTRIBUTE] = true, ["Requested value does not exist"] = true,
  ["Function or method not implemented"] = true,
}

local sessions = {}
local idled = {}
local refs = {}
local refBase = 0
local treeBases = {}
local jobs = {}
local typing = nil
local flicking = nil
local helperHeight = 0
local askHolderAfter = 0
local opening = nil
local target = nil
local targetUnknown = nil
local settling = false
local settleTimer = nil
local ripples = {}
local nextId = 0
local overlay = nil
local lingerTimer = nil
local watcher = nil
local guardTimer = nil
local cooloff = { since = 0, why = "" }
local focusMovedAt = 0
local focusMoving = false
local agentCursor = { x = -1e6, y = -1e6 }
local ownerMods = {}

local function now()
  return hs.timer.secondsSinceEpoch()
end

local function newId(prefix)
  nextId = nextId + 1
  return string.format("%s%d-%d", prefix, math.floor(now()), nextId)
end

local function exists(path)
  return hs.fs.attributes(path) ~= nil
end

local function ensureStateDir()
  hs.fs.mkdir(HOME .. "/.local")
  hs.fs.mkdir(HOME .. "/.local/state")
  hs.fs.mkdir(STATE_DIR)
  os.execute("/bin/chmod 700 '" .. STATE_DIR .. "'")
end

function M.ours(event)
  return event:getProperty(props.eventSourceUserData) == M.TAG
end

local function post(event)
  event:setProperty(props.eventSourceUserData, M.TAG)
  event:post()
end

local function screenNamed(name)
  if not name then return hs.screen.mainScreen() end
  for _, s in ipairs(hs.screen.allScreens()) do
    if s:name() == name or tostring(s:id()) == tostring(name) then return s end
  end
  return nil
end

local function toLocal(screen, x, y)
  local f = screen:fullFrame()
  return x - f.x, y - f.y
end

local function toGlobal(screen, x, y)
  local f = screen:fullFrame()
  return { x = x + f.x, y = y + f.y }
end

local function localFrame(screen, frame)
  if not frame then return nil end
  local x, y = toLocal(screen, frame.x, frame.y)
  return { x, y, frame.w, frame.h }
end

local function monitorOf(screen)
  local f = screen:fullFrame()
  local mode = screen:currentMode() or {}
  return { name = screen:name(), id = screen:id(), width = f.w, height = f.h, scale = mode.scale or 1 }
end

local function screenLocked()
  local p = hs.caffeinate.sessionProperties() or {}
  return p.CGSSessionScreenIsLocked == true
end

local MOD_NAMES = {
  cmd = "cmd", command = "cmd", super = "cmd", alt = "alt", option = "alt", opt = "alt",
  ctrl = "ctrl", control = "ctrl", shift = "shift", fn = "fn",
}

local KEY_NAMES = {
  enter = "return", ["return"] = "return", esc = "escape", escape = "escape",
  backspace = "delete", delete = "delete", del = "forwarddelete", forwarddelete = "forwarddelete",
  comma = ",", period = ".", slash = "/", backslash = "\\", semicolon = ";", quote = "'",
  minus = "-", equal = "=", backtick = "`", grave = "`",
  leftsquarebracket = "[", rightsquarebracket = "]", space = "space", tab = "tab",
  up = "up", down = "down", left = "left", right = "right",
}

local function canonicalKey(k)
  k = string.lower(k)
  return KEY_NAMES[k] or k
end

local function parseCombo(combo)
  if type(combo) ~= "string" or combo == "" then error("no key combo given") end
  local parts = {}
  local key
  local body = combo
  if string.sub(combo, -2) == "++" then
    key = "+"
    body = string.sub(combo, 1, -3)
  end
  for part in string.gmatch(body, "[^+]+") do parts[#parts + 1] = part end
  if not key then
    if combo == "+" then key = "+" else key = table.remove(parts) end
  end
  if not key then error("no key in combo " .. combo) end
  local mods = {}
  for _, m in ipairs(parts) do
    local name = MOD_NAMES[string.lower(m)]
    if not name then error("unknown modifier " .. m .. " in " .. combo) end
    mods[#mods + 1] = name
  end
  return mods, canonicalKey(key)
end

local function drawOverlay(screen)
  local f = screen:fullFrame()
  local c = hs.canvas.new(f)
  c:level(hs.canvas.windowLevels.screenSaver)
  c:behavior({ "canJoinAllSpaces", "stationary", "ignoresCycle" })
  c:clickActivating(false)
  c:canvasMouseEvents(false, false, false, false)
  c[1] = {
    type = "rectangle", action = "stroke", strokeWidth = 10,
    strokeColor = { hex = "#111111" }, frame = { x = 5, y = 5, w = f.w - 10, h = f.h - 10 },
  }
  c[2] = {
    type = "rectangle", action = "stroke", strokeWidth = 10, strokeDashPattern = { 22, 22 },
    strokeColor = { hex = "#ffd400" }, frame = { x = 5, y = 5, w = f.w - 10, h = f.h - 10 },
  }
  c[3] = {
    type = "rectangle", action = "fill", fillColor = { hex = "#ffd400", alpha = 0.92 },
    roundedRectRadii = { xRadius = 6, yRadius = 6 }, frame = { x = f.w / 2 - 330, y = f.h - 50, w = 660, h = 30 },
  }
  c[4] = {
    type = "text", text = "", textSize = 15, textColor = { hex = "#111111" },
    textAlignment = "center", frame = { x = f.w / 2 - 320, y = f.h - 46, w = 640, h = 24 },
  }
  c:orderAbove()
  c:show()
  return { canvas = c, screen = screen }
end

local function caption(text, stopped)
  if not overlay then return end
  local c = overlay.canvas
  c[1].strokeColor = stopped and { hex = "#d0021b" } or { hex = "#111111" }
  c[2].strokeColor = stopped and { hex = "#ffffff" } or { hex = "#ffd400" }
  c[3].fillColor = stopped and { hex = "#d0021b", alpha = 0.92 } or { hex = "#ffd400", alpha = 0.92 }
  c[4].textColor = stopped and { hex = "#ffffff" } or { hex = "#111111" }
  c[4].text = "machands: " .. text
end

local function ripple(screen, x, y)
  local g = toGlobal(screen, x, y)
  local r = hs.canvas.new({ x = g.x - 22, y = g.y - 22, w = 44, h = 44 })
  r:level(hs.canvas.windowLevels.screenSaver)
  r:canvasMouseEvents(false, false, false, false)
  r[1] = { type = "circle", action = "stroke", strokeWidth = 3, strokeColor = { hex = "#7cff00" } }
  r:show()
  r:hide(0.45)
  local id = newId("r")
  ripples[id] = hs.timer.doAfter(0.6, function()
    r:delete()
    ripples[id] = nil
  end)
end

local function liveSessions()
  local n = 0
  for _, s in pairs(sessions) do
    if now() - s.seen <= SESSION_IDLE then n = n + 1 end
  end
  return n
end

local function closeOverlay()
  if liveSessions() == 0 and overlay then
    overlay.canvas:delete()
    overlay = nil
  end
end

local function stopSettling()
  if settleTimer then settleTimer:stop() settleTimer = nil end
end

local function loseTarget(why)
  stopSettling()
  target, targetUnknown, settling = nil, why, false
end

local function holdInput(why)
  cooloff = { since = now(), why = why }
  if settling then loseTarget(why .. " before the window in front was known") end
end

local function latch(reason)
  holdInput("the owner used the Mac")
  for _, s in pairs(sessions) do
    if not s.takeover then s.takeover = reason end
  end
  if liveSessions() > 0 then caption("stopped: " .. reason, true) end
end

local function watcherLive()
  return watcher ~= nil and watcher:isEnabled()
end

local POINTER_MOVES = {
  [types.mouseMoved] = true, [types.leftMouseDragged] = true, [types.rightMouseDragged] = true,
  [types.otherMouseDragged] = true,
}

local function armWatcher()
  if watcherLive() then return end
  holdInput("the takeover watch was off")
  if watcher then
    watcher:start()
    if watcher:isEnabled() then return end
  end
  watcher = hs.eventtap.new({
    types.mouseMoved, types.leftMouseDragged, types.rightMouseDragged, types.otherMouseDragged,
    types.leftMouseDown, types.rightMouseDown, types.otherMouseDown, types.scrollWheel,
    types.keyDown, types.flagsChanged,
  }, function(event)
    if M.ours(event) then return false end
    local t = event:getType()
    if t ~= types.keyDown then ownerMods = event:getFlags() end
    if POINTER_MOVES[t] then
      local p = hs.mouse.absolutePosition()
      local dx, dy = p.x - agentCursor.x, p.y - agentCursor.y
      if dx * dx + dy * dy > TOLERANCE * TOLERANCE then latch("the owner moved the mouse") end
    elseif t == types.keyDown or t == types.flagsChanged then
      latch("the owner pressed a key")
    else
      latch("the owner clicked or scrolled")
    end
    return false
  end)
  watcher:start()
end

local function endSession(id, why)
  local s = sessions[id]
  if not s then return end
  sessions[id] = nil
  if s.takeover then caption("stopped: " .. s.takeover, true) elseif why then caption(why) end
  if liveSessions() == 0 then
    if lingerTimer then lingerTimer:stop() end
    lingerTimer = hs.timer.doAfter(LINGER, closeOverlay)
  end
end

local function dropJob(id, why)
  if jobs[id] then jobs[id].ended = why end
  jobs[id] = nil
end

local function sweep()
  local t = now()
  for id, s in pairs(sessions) do
    if t - s.seen > SESSION_IDLE then
      if s.takeover then
        closeOverlay()
      else
        endSession(id, "idle")
        idled[id] = true
      end
    end
  end
  for id, j in pairs(jobs) do
    if t - j.started > JOB_TTL then dropJob(id, "it took too long") end
  end
end

local function guard()
  armWatcher()
  sweep()
end

local function session(req)
  local s = req.session and sessions[req.session]
  if not s and idled[req.session] then error("idle session " .. req.session .. " was closed; send hello first") end
  if not s then error("no session " .. tostring(req.session) .. "; send hello first") end
  s.seen = now()
  return s
end

local function frontWindow()
  local w = hs.window.focusedWindow()
  if not w then
    local app = hs.application.frontmostApplication()
    w = app and app:focusedWindow() or (app and app:mainWindow())
  end
  return w
end

local function windowInfo(screen, w)
  if not w then return nil end
  local app = w:application()
  local id = w:id()
  return {
    address = id and tostring(id) or nil,
    class = app and app:name() or "",
    bundle = app and app:bundleID() or "",
    pid = app and app:pid() or 0,
    title = w:title() or "",
    frame = localFrame(screen, w:frame()),
  }
end

local function axString(v)
  if type(v) == "string" then return v end
  return nil
end

local function subroleOf(el)
  local subrole, err = el:attributeValue("AXSubrole")
  if err == NO_SUCH_ATTRIBUTE then err = nil end
  return axString(subrole), err
end

local function isPasswordField(el)
  local subrole, err = subroleOf(el)
  if err then error("refused: whether that is a password field could not be read (" .. err .. ")") end
  return subrole == PASSWORD_FIELD
end

local function wakeTree(root)
  root:attributeValue("AXRole")
end

local function switchTreeOn(root)
  pcall(root.setAttributeValue, root, TREE_SWITCH, true)
  wakeTree(root)
end

local function takesText(el)
  local role, unread = el:attributeValue("AXRole")
  if not role and unread == NO_ANSWER then return false, unread end
  if role == "AXPopUpButton" then return false end
  local editable, untold = el:isAttributeSettable("AXSelectedText")
  if editable or untold == NO_ANSWER then return editable == true, untold end
  if not TEXT_ROLES[role] then return false end
  if el:isAttributeSettable("AXValue") then return true end
  local webId, unknown = el:attributeValue("AXDOMIdentifier")
  return webId == nil and unknown ~= NO_ANSWER, unknown
end

local function squash(text)
  local r = string.gsub(text, "%s+", " ")
  r = string.gsub(r, "^ ", "")
  r = string.gsub(r, " $", "")
  return r
end

local function axLabel(title, desc, value)
  for _, t in ipairs({ title, desc }) do
    if t and string.find(t, "%S") then return squash(t) end
  end
  if value and string.find(value, "%S") and #value <= LABEL_VALUE_CHARS then return squash(value) end
  return ""
end

local function offScreen(frame, w, h)
  if not frame then return false end
  local x, y, fw, fh = frame[1], frame[2], frame[3], frame[4]
  if fw <= 0 or fh <= 0 then return false end
  return x >= w or y >= h or x + fw <= 0 or y + fh <= 0
end

local LABEL_HOLDERS = { AXCell = true, AXRow = true, AXGroup = true }
local LABEL_BORROWERS = {
  AXCheckBox = true, AXRadioButton = true, AXSwitch = true, AXButton = true, AXPopUpButton = true,
  AXSlider = true, AXTextField = true, AXImage = true, AXMenuButton = true,
}

local function lendLabels(nodes, byId)
  local text = {}
  for _, n in ipairs(nodes) do
    if n.role == "AXStaticText" and n.label ~= "" and not text[n.parent] then text[n.parent] = n.label end
  end
  for _, n in ipairs(nodes) do
    local parent = byId[n.parent]
    if n.label == "" and LABEL_BORROWERS[n.role] and parent and LABEL_HOLDERS[parent.role] then
      n.label = parent.label ~= "" and parent.label or text[parent.id] or ""
    end
  end
end

local function keepRefs(found, base)
  treeBases[#treeBases + 1] = base
  while #treeBases > 2 do table.remove(treeBases, 1) end
  local oldest = treeBases[1]
  for id in pairs(refs) do
    if id <= oldest then refs[id] = nil end
  end
  for id, el in pairs(found) do refs[id] = el end
end

local function newRef(el)
  refBase = refBase + 1
  refs[refBase] = el
  return refBase
end

local function walkTree(s, root, done)
  local sf = s.screen:fullFrame()
  local nodes, byId, found = {}, {}, {}
  local base = refBase
  local queue = { { root, 0 } }
  local head = 1
  local started = now()
  local sliceStart = started
  local capped = false
  while head <= #queue do
    local t = now()
    if #nodes >= TREE_NODE_CAP or t - started > TREE_TIME_CAP then
      capped = true
      break
    end
    if t - sliceStart > TREE_SLICE then
      hs.coroutineApplicationYield()
      sliceStart = now()
    end
    local el, parent = queue[head][1], queue[head][2]
    head = head + 1
    local role = axString(el:attributeValue("AXRole")) or ""
    local subrole, unread = subroleOf(el)
    local title = axString(el:attributeValue("AXTitle"))
    local desc = axString(el:attributeValue("AXDescription"))
    local rawValue = el:attributeValue("AXValue")
    local value = axString(rawValue)
    local pos = el:attributeValue("AXPosition")
    local size = el:attributeValue("AXSize")
    local frame = nil
    if type(pos) == "table" and type(size) == "table" and pos.x and size.w then
      frame = { pos.x - sf.x, pos.y - sf.y, size.w, size.h }
    end
    local okActions, actions = pcall(el.actionNames, el)
    if not okActions or type(actions) ~= "table" then actions = {} end
    local press = false
    for _, a in ipairs(actions) do if a == "AXPress" then press = true break end end
    refBase = refBase + 1
    local id = refBase
    found[id] = el
    local secure = unread ~= nil or subrole == PASSWORD_FIELD
    local node = {
      id = id, parent = parent, role = role, label = secure and (title or desc or "") or axLabel(title, desc, value),
      frame = frame, press = press,
    }
    if subrole then node.subrole = subrole end
    if role == "AXTextField" or role == "AXTextArea" or role == "AXComboBox" or role == "AXSearchField" then
      if not secure and value then node.value = string.sub(value, 1, VALUE_CHARS) end
      local ph = axString(el:attributeValue("AXPlaceholderValue"))
      if ph then node.placeholder = ph end
    end
    if (role == "AXStaticText" or role == "AXHeading") and node.label == "" and value and string.find(value, "%S") then
      node.value = string.sub(value, 1, VALUE_CHARS)
    end
    if (role == "AXCheckBox" or role == "AXRadioButton" or role == "AXSwitch") and type(rawValue) == "number" then
      node.checked = rawValue ~= 0
    end
    if el:attributeValue("AXFocused") == true then node.focused = true end
    nodes[#nodes + 1] = node
    byId[id] = node
    if role ~= "AXMenu" and not offScreen(frame, sf.w, sf.h) then
      local kids = el:attributeValue("AXChildren")
      if type(kids) == "table" then
        for _, k in ipairs(kids) do
          if k ~= el and k ~= root then queue[#queue + 1] = { k, id } end
        end
      end
    end
  end
  lendLabels(nodes, byId)
  done(nodes, found, base, capped, now() - started)
end

local function captureTo(s, path, format, logical, area)
  local part = area and { x = area[1], y = area[2], w = area[3], h = area[4] }
  local img = s.screen:snapshot(part)
  if not img then error("the screen could not be captured (Screen Recording off, or the display asleep)") end
  local f = part or s.screen:fullFrame()
  local scale = logical and 1 or ((s.screen:currentMode() or {}).scale or 1)
  local w, h = math.floor(f.w * scale + 0.5), math.floor(f.h * scale + 0.5)
  if logical then img = img:bitmapRepresentation({ w = w, h = h }) end
  if not img:saveToFile(path, true, format) then error("could not write " .. path) end
  return w, h, scale
end

local function stillDriven(job)
  if sessions[job.driver.id] ~= job.driver then
    job.ended = job.ended or "its session ended"
  elseif now() - job.polled > CLIENT_GONE then
    job.ended = job.ended or "its client went away"
  end
  return not job.ended and not job.result
end

local function refuseInput(s, job)
  if not watcherLive() then
    armWatcher()
    error("refused: the takeover watch was not running; input resumes after it has run for " .. COOLOFF .. "s")
  end
  if s.takeover then error("refused: " .. s.takeover) end
  local quiet = now() - cooloff.since
  if quiet < COOLOFF then
    error(string.format("refused: %s %.0fs ago (input resumes %ds after that)", cooloff.why, quiet, COOLOFF))
  end
  if typing and typing ~= job and stillDriven(typing) then error("refused: another text is still being typed") end
  if flicking and flicking ~= job and stillDriven(flicking) then error("refused: a flick is still running") end
  if opening and opening ~= job and stillDriven(opening) then
    error("refused: " .. opening.awaits .. " is still being brought to the front")
  end
  if exists(STOP_FILE) then error("refused: the stop file exists (machands resume clears it)") end
  if screenLocked() then error("refused: the screen is locked") end
  if hs.eventtap.isSecureInputEnabled() then
    error("refused: secure input is on (a password field has the keyboard, and it is the owner's)")
  end
end

local function aimed(s, x, y)
  agentCursor = toGlobal(s.screen, x, y)
  s.cursor = agentCursor
end

local function mouseEvent(kind, point)
  return hs.eventtap.event.newMouseEvent(kind, point)
end

local function number(v, name)
  local n = tonumber(v)
  if not n then error(name .. " must be a number") end
  return n
end

local function jsonText(value)
  if type(value) == "number" then return string.format("%.14g", value) end
  return string.sub(json.encode({ value }), 2, -2)
end

local function wrong(req, name, wanted)
  error(string.format('"%s" is %s, not %s', name, jsonText(req[name]), wanted))
end

local function whole(req, name, low, high)
  local n = type(req[name]) == "number" and math.tointeger(req[name])
  if not n or n < low or n > high then wrong(req, name, string.format("a whole number from %d to %d", low, high)) end
  return n
end

local function wholePixels(req)
  local v = req.pixels
  if type(v) ~= "number" or not (v >= -100000 and v <= 100000) then wrong(req, "pixels", "a number from -100000 to 100000") end
  return math.tointeger(v) or error('"pixels" is ' .. jsonText(v) .. ", and the Mac scrolls whole px only")
end

local function placeOf(s, address)
  local id, bounds = tonumber(address), nil
  for _, w in ipairs(hs.window.list(true)) do
    if w.kCGWindowNumber == id then bounds = w.kCGWindowBounds end
  end
  if not bounds then
    if not hs.window.get(id) then error("no window " .. tostring(address)) end
    error("window " .. tostring(address) .. " is minimized, hidden or on another Space")
  end
  local screen = s.screen:fullFrame()
  local x, y = toLocal(s.screen, bounds.X, bounds.Y)
  local left, top = math.ceil(math.max(x, 0)), math.ceil(math.max(y, 0))
  local right, bottom = math.floor(math.min(x + bounds.Width, screen.w)), math.floor(math.min(y + bounds.Height, screen.h))
  if left >= right or top >= bottom then error("no part of window " .. tostring(address) .. " is on " .. s.screen:name()) end
  return {
    address = string.format("%d", id), frame = { x, y, bounds.Width, bounds.Height },
    visible = { left, top, right - left, bottom - top },
  }
end

local function isInWindow(req)
  if req.origin ~= nil and req.origin ~= "monitor" and req.origin ~= "window" then wrong(req, "origin", '"monitor" or "window"') end
  if req.address ~= nil and req.origin ~= "window" then error('a point in the window with an "address" needs "origin": "window"') end
  return req.origin == "window"
end

local function frontAddress()
  local w = frontWindow()
  return w and w:id() or error("there is no front window to point in")
end

local function pointOnScreen(s, req, optional)
  local place = isInWindow(req) and placeOf(s, req.address == nil and frontAddress() or req.address)
  if optional and req.x == nil and req.y == nil then return nil end
  local x, y = number(req.x, "x"), number(req.y, "y")
  if not place then return x, y end
  local left, top, width, height = table.unpack(place.visible)
  local onX, onY = place.frame[1] + x, place.frame[2] + y
  if not (onX >= left and onX < left + width and onY >= top and onY < top + height) then
    error(string.format("%s, %s is outside the visible part of the %sx%s window", jsonText(x), jsonText(y), jsonText(place.frame[3]), jsonText(place.frame[4])))
  end
  return onX, onY
end

local STRICT_AMOUNTS = {
  notches = function(req) return whole(req, "notches", -1000, 1000) end,
  pixels = wholePixels,
  lines = function(req) return -whole(req, "lines", -3000, 3000) end,
}

local LENIENT_AMOUNTS = {
  notches = function(req) return math.floor(tonumber(req.notches) or 0) end,
  lines = function(req) return -math.floor(number(req.lines, "lines")) end,
}

local function scrollUnit(req)
  local unit
  for _, name in ipairs({ "notches", "pixels", "lines" }) do
    if req[name] ~= nil then
      if unit then error(string.format('a scroll takes "%s" or "%s", not both', unit, name)) end
      unit = name
    end
  end
  return unit
end

local function parseScroll(req)
  local unit = scrollUnit(req)
  if req.axis == nil and req.pixels == nil and req.flick == nil and req.duration == nil then
    unit = unit or "notches"
    return { horizontal = false, unit = unit, amount = LENIENT_AMOUNTS[unit](req) }
  end
  local horizontal = req.axis == "horizontal"
  if not horizontal and req.axis ~= nil and req.axis ~= "vertical" then wrong(req, "axis", '"vertical" or "horizontal"') end
  if not unit then error('a scroll needs "notches" or "pixels"') end
  local scroll = { horizontal = horizontal, unit = unit, amount = STRICT_AMOUNTS[unit](req) }
  if req.flick ~= nil and type(req.flick) ~= "boolean" then wrong(req, "flick", "true or false") end
  if not req.flick then
    if req.duration ~= nil then error('"duration" needs "flick": true') end
    return scroll
  end
  if unit ~= "pixels" then error(string.format('"flick" needs "pixels", not "%s"', unit)) end
  scroll.duration = (req.duration == nil and 1000 or whole(req, "duration", 0, 10000)) / 1000
  return scroll
end

local function postScroll(scroll, amount)
  local offset = -amount * (scroll.unit == "notches" and LINES_PER_NOTCH or 1)
  local offsets = scroll.horizontal and { offset, 0 } or { 0, offset }
  post(hs.eventtap.event.newScrollEvent(offsets, {}, scroll.unit == "pixels" and "pixel" or "line"))
end

local AMOUNT_NAMES = { notches = "", pixels = " px", lines = " lines" }

local function scrollCaption(req)
  local ok, scroll = pcall(parseScroll, req)
  if not ok then return "scroll" end
  local directions = scroll.horizontal and { "left", "right" } or { "up", "down" }
  return string.format("%s %s %.0f%s", scroll.duration and "flick" or "scroll", directions[scroll.amount < 0 and 1 or 2],
    math.abs(scroll.amount), AMOUNT_NAMES[scroll.unit])
end

local function focusMayMove()
  focusMovedAt = now()
  focusMoving = true
end

local function frontApp()
  local app = hs.application.frontmostApplication()
  return app and { app = app, pid = app:pid(), name = app:name() or "an app without a name" }
end

local function isStalled(pid)
  local app = hs.application.applicationForPID(pid)
  local root = app and hs.axuielement.applicationElement(app)
  if not root then return false end
  root:setTimeout(ANSWER_TIMEOUT)
  local _, err = root:attributeValue("AXRole")
  return err == NO_ANSWER
end

local function askHolder(front)
  if now() < askHolderAfter then return nil, false end
  if target and target.holder ~= front.pid and isStalled(target.holder) then return nil, false end
  local asked = now()
  local holder, err = hs.axuielement.systemWideElement():attributeValue("AXFocusedApplication")
  if err == NO_ANSWER then askHolderAfter = now() + (now() - asked) * ASK_SHARE end
  return holder and holder:pid(), not err or ANSWERS_WITHOUT_VALUE[err] == true
end

local function askWindow(front)
  front.root = hs.axuielement.applicationElement(front.app)
  if not front.root then return false end
  front.root:setTimeout(ANSWER_TIMEOUT)
  local window, err = front.root:attributeValue("AXFocusedWindow")
  if err and not ANSWERS_WITHOUT_VALUE[err] then return false end
  local holder, answered = askHolder(front)
  front.window, front.holder = window, holder or front.pid
  return answered
end

local function sameWindow(a, b)
  return a.pid == b.pid and a.window == b.window and a.holder == b.holder
end

local function setTarget(front)
  target, targetUnknown, settling = front, nil, false
end

local function settle(last, deadline)
  settleTimer = nil
  local front = frontApp()
  if not (front and askWindow(front)) then front = nil end
  if front and last and sameWindow(front, last) then
    setTarget(front)
  elseif now() < deadline then
    settleTimer = hs.timer.doAfter(front and ANSWER_GAP or BUSY_GAP, function() settle(front, deadline) end)
  end
end

local function settleSoon()
  stopSettling()
  settleTimer = hs.timer.doAfter(FOCUS_SETTLE, function() settle(nil, now() + ANSWER_LIMIT) end)
end

local function retarget()
  focusMayMove()
  target, targetUnknown, settling = nil, nil, true
  settleSoon()
end

local function click(s, x, y, button, count)
  local p = toGlobal(s.screen, x, y)
  aimed(s, x, y)
  post(mouseEvent(types.mouseMoved, p))
  local down, up = types.leftMouseDown, types.leftMouseUp
  if button == "right" then down, up = types.rightMouseDown, types.rightMouseUp end
  for i = 1, count do
    local d, u = mouseEvent(down, p), mouseEvent(up, p)
    d:setProperty(props.mouseEventClickState, i)
    u:setProperty(props.mouseEventClickState, i)
    post(d)
    hs.timer.usleep(15000)
    post(u)
    hs.timer.usleep(30000)
  end
  retarget()
  ripple(s.screen, x, y)
end

local function releases(mods)
  local down, held, flags = hs.eventtap.checkKeyboardModifiers(), {}, {}
  for m in pairs(ownerMods) do held[m] = down[m] end
  for m in pairs(held) do flags[m] = true end
  for _, m in ipairs(mods) do flags[m] = true end
  local events = {}
  for _, m in ipairs(mods) do
    if flags[m] and not held[m] then
      flags[m] = nil
      events[#events + 1] = hs.eventtap.event.newKeyEvent(m, false):setFlags(flags)
    end
  end
  return events
end

local function key(s, combo)
  local mods, k = parseCombo(combo)
  if not hs.keycodes.map[k] then error("no key named " .. k) end
  local d = hs.eventtap.event.newKeyEvent(mods, k, true)
  local u = hs.eventtap.event.newKeyEvent(mods, k, false)
  local ups = releases(mods)
  post(d)
  hs.timer.usleep(10000)
  post(u)
  for _, up in ipairs(ups) do post(up) end
  focusMayMove()
end

local function typeChar(s, ch)
  if ch == "\n" then
    key(s, "return")
    return
  end
  local d = hs.eventtap.event.newKeyEvent({}, "a", true)
  local u = hs.eventtap.event.newKeyEvent({}, "a", false)
  d:setUnicodeString(ch)
  u:setUnicodeString(ch)
  post(d)
  post(u)
  if string.find(ch, "%c") then focusMayMove() end
end

local function progress(job)
  if job.length then return string.format("typed %d of %d characters", job.typed, job.length) end
  return job.pixels and string.format("scrolled %d of %d px", math.abs(job.scrolled), math.abs(job.pixels))
end

local function rest(job, delay)
  hs.coroutineApplicationYield(delay)
  if not stillDriven(job) then error("the " .. job.what .. " stopped: " .. job.ended) end
  if job.limit and now() - job.started > job.limit then
    error("the " .. job.what .. " stopped: it took longer than " .. job.limit .. "s")
  end
end

local function pause(s, job, delay)
  rest(job, delay)
  refuseInput(s, job)
end

local function unanswered()
  error("the typing stopped: the app in front did not answer for " .. ANSWER_LIMIT .. "s, so the focus is unknown")
end

local function refuseOtherWindow(job, front)
  local where = front and front.name .. " is in front" or "no app is in front"
  if front and front.pid == target.pid then
    local holder = front.holder ~= target.holder and hs.application.applicationForPID(front.holder)
    where = holder and holder:name() .. " has the keyboard" or "another window of " .. front.name .. " has the focus"
  end
  if job.typed > 0 then where = where .. " and may have got the last characters" end
  error("refused: the text is for a window of " .. target.name .. ", but " .. where
    .. "; click the window or open its app again, then send the text")
end

local function inTargetApp(s, job)
  local front = frontApp()
  if target and not (front and front.pid == target.pid) then
    refuseInput(s, job)
    refuseOtherWindow(job, front)
  end
  return front
end

local function inTargetWindow(s, job, front)
  if target and not sameWindow(front, target) then
    refuseInput(s, job)
    refuseOtherWindow(job, front)
  end
end

local function holdTarget(s, job)
  local deadline = now() + ANSWER_LIMIT
  while true do
    local front = inTargetApp(s, job)
    local asked = now()
    if target and (job.skipOnce or asked < job.askAgain) then
      job.skipOnce = false
      refuseInput(s, job)
      return
    end
    if front and askWindow(front) then
      local took = now() - asked
      job.askAgain = now() + took * ASK_SHARE
      job.skipOnce = true
      inTargetWindow(s, job, front)
      if not target then setTarget(front) end
      if took < ANSWER_PROMPT then
        refuseInput(s, job)
      else
        pause(s, job, TYPE_PACE)
        inTargetApp(s, job)
      end
      return
    else
      job.askAgain = 0
      if now() > deadline then unanswered() end
      pause(s, job, ANSWER_GAP)
    end
  end
end

local function refusePasswordField()
  error("refused: a password field has the keyboard, and it is the owner's")
end

local function keyboardRoot()
  if target.holder == target.pid then return target.root end
  local app = hs.application.applicationForPID(target.holder)
  local root = app and hs.axuielement.applicationElement(app)
  if root then root:setTimeout(ANSWER_TIMEOUT) end
  return root
end

local function textFieldIn(root)
  local el, err = root:attributeValue("AXFocusedUIElement")
  if not el then return false, err end
  el:setTimeout(ANSWER_TIMEOUT)
  local subrole, unread = subroleOf(el)
  if subrole == PASSWORD_FIELD then return false, PASSWORD_FIELD end
  if unread then return false, unread end
  local found, untold = takesText(el)
  return found, untold, el
end

local function rememberField(job, el)
  if job.field then return end
  job.field = { el = el, count = el:attributeValue("AXNumberOfCharacters"), typed = job.typed }
end

local function fieldGrew(job)
  local field = job.field
  local count = field.count and field.el:attributeValue("AXNumberOfCharacters")
  return count ~= nil and count - field.count >= job.typed - field.typed
end

local function awaitField(s, job)
  local started, limit, woken = now(), job.fieldWait, false
  while true do
    holdTarget(s, job)
    local root = keyboardRoot()
    if not root then return false end
    local found, err, el = textFieldIn(root)
    if err == PASSWORD_FIELD then refusePasswordField() end
    if found then
      rememberField(job, el)
      job.fieldWait = math.max(0, job.fieldWait - (now() - started))
      return true
    end
    if err ~= NO_ANSWER then
      local switch, unread = root:attributeValue(TREE_SWITCH)
      if switch ~= nil then
        if not woken then switchTreeOn(root) end
        woken = true
      elseif unread ~= NO_ANSWER then
        if el then return false end
        if not woken then wakeTree(root) end
        woken, limit = true, math.min(limit, WAKE_LIMIT)
      end
    end
    if now() - started > limit then
      job.fieldWait = 0
      return false
    end
    pause(s, job, ANSWER_GAP)
  end
end

local function stillInField(job, partway)
  local started = now()
  while true do
    local root = keyboardRoot()
    if not root then return false end
    local found, err = textFieldIn(root)
    if partway and err == PASSWORD_FIELD then refusePasswordField() end
    if found or err == PASSWORD_FIELD or fieldGrew(job) then return err ~= PASSWORD_FIELD end
    if now() - started > (err == NO_ANSWER and ANSWER_LIMIT or job.field.count and COUNT_LIMIT or 0) then return false end
    rest(job, ANSWER_GAP)
  end
end

local function answeringFront(s, job)
  local front = inTargetApp(s, job)
  if not (front and askWindow(front)) then return nil end
  inTargetWindow(s, job, front)
  local el, err = front.root:attributeValue("AXFocusedUIElement")
  if err and err ~= NO_SUCH_ATTRIBUTE then return nil end
  if not el then return front end
  el:setTimeout(ANSWER_TIMEOUT)
  local subrole, unread = subroleOf(el)
  if subrole == PASSWORD_FIELD then refusePasswordField() end
  if unread then return nil end
  local found, untold = takesText(el)
  if untold == NO_ANSWER then return nil end
  front.field = found and front.holder == front.pid and el or nil
  return front
end

local function awaitFocus(s, job)
  pause(s, job, math.max(TYPE_PACE, focusMovedAt + FOCUS_SETTLE - now()))
  local deadline = now() + ANSWER_LIMIT
  local answered = nil
  while true do
    local front = answeringFront(s, job)
    if front and answered and sameWindow(front, answered) then
      answered = front
      break
    end
    answered = front
    if now() > deadline then unanswered() end
    pause(s, job, ANSWER_GAP)
  end
  pause(s, job, TYPE_PACE)
  if not target then setTarget(answered) end
  focusMoving = false
  if answered.field then rememberField(job, answered.field) end
  return answered.field ~= nil
end

local function plainError(err)
  return (tostring(err):gsub("^.-:%d+: ", ""))
end

local function counted(job, work)
  return function(...)
    local ok, result = pcall(work, ...)
    if not ok then error(plainError(result) .. "; " .. progress(job), 0) end
    return result
  end
end

local function startJob(work, driven)
  local id = newId("j")
  local job = driven or {}
  job.started, job.polled = now(), now()
  jobs[id] = job
  coroutine.wrap(function()
    local ok, result = pcall(work, job)
    if ok then
      result = result or {}
      if result.ok == nil then result.ok = true end
      job.result = result
    else
      job.result = { ok = false, error = plainError(result) }
    end
  end)()
  return { pending = id }
end

local ops = {}

function ops.hello(req)
  ensureStateDir()
  armWatcher()
  local screen = screenNamed(req.monitor)
  if not screen then error("no monitor " .. tostring(req.monitor)) end
  local id = newId("s")
  sessions[id] = { id = id, screen = screen, seen = now(), cursor = hs.mouse.absolutePosition(), client = req.client or "" }
  if type(req.takeover) == "string" then sessions[id].takeover = req.takeover end
  if lingerTimer then lingerTimer:stop() lingerTimer = nil end
  if not req.quiet then
    if overlay and overlay.screen:id() ~= screen:id() then overlay.canvas:delete() overlay = nil end
    if not overlay then overlay = drawOverlay(screen) end
    if sessions[id].takeover then
      caption("stopped: " .. sessions[id].takeover, true)
    else
      caption(req.client and (req.client .. " is driving") or "driving")
    end
  end
  return {
    session = id, monitor = monitorOf(screen), a11y = hs.accessibilityState(false),
    screen_recording = hs.screenRecordingState(false), locked = screenLocked(),
    stop_file = exists(STOP_FILE), watching = watcherLive(),
    version = M.VERSION, platform = "macos",
  }
end

function ops.bye(req)
  if req.session then endSession(req.session, "done") end
  return {}
end

function ops.state(req)
  local s = session(req)
  local p = hs.mouse.absolutePosition()
  local x, y = toLocal(s.screen, p.x, p.y)
  return {
    window = windowInfo(s.screen, frontWindow()), cursor = { x, y }, takeover = s.takeover,
    stop_file = exists(STOP_FILE), locked = screenLocked(), owner_quiet = now() - cooloff.since,
    secure_input = hs.eventtap.isSecureInputEnabled(), watching = watcherLive(),
  }
end

local EXTENSIONS = { jpeg = "jpg", png = "png" }

local function regionOf(s, req)
  local screen, region = s.screen:fullFrame(), {}
  for i = 1, 4 do
    local v = type(req.region) == "table" and #req.region == 4 and req.region[i]
    region[i] = type(v) == "number" and v > -math.huge and v < math.huge and math.floor(v + 0.5) or nil
  end
  local x, y, w, h = table.unpack(region, 1, 4)
  if not (x and y and w and h and x >= 0 and y >= 0 and w > 0 and h > 0 and x + w <= screen.w and y + h <= screen.h) then
    wrong(req, "region", string.format("the [x, y, width, height] of a part of the %sx%s screen", jsonText(screen.w), jsonText(screen.h)))
  end
  return region
end

local function captured(s, req)
  if req.address ~= nil and req.region ~= nil then error('a screenshot takes an "address" or a "region", not both') end
  if req.region ~= nil then return { region = regionOf(s, req) } end
  if req.address == nil then return {} end
  local place = placeOf(s, req.address)
  return { address = place.address, frame = place.frame, region = place.visible }
end

function ops.screenshot(req)
  local s = session(req)
  local format = req.format == nil and "png" or req.format
  if not EXTENSIONS[format] then wrong(req, "format", '"jpeg" or "png"') end
  local capture = captured(s, req)
  local path = req.path or (STATE_DIR .. "/" .. newId("shot") .. "." .. EXTENSIONS[format])
  local job = newId("j")
  jobs[job] = { started = now() }
  local shown = overlay
  if shown then shown.canvas:hide() end
  jobs[job].timer = hs.timer.doAfter(shown and CAPTURE_SETTLE or 0, function()
    local ok, w, h, scale = pcall(captureTo, s, path, format, req.logical, capture.region)
    if shown and overlay == shown then shown.canvas:show() end
    if not jobs[job] then return end
    jobs[job].timer = nil
    if ok then
      jobs[job].result = {
        ok = true, path = path, width = w, height = h, format = format, scale = scale,
        address = capture.address, frame = capture.frame, region = capture.region,
      }
    else
      jobs[job].result = { ok = false, error = tostring(w) }
    end
  end)
  return { pending = job }
end

function ops.tree(req)
  local s = session(req)
  local target
  if req.address then
    local w = hs.window.get(tonumber(req.address))
    if not w then error("no window " .. tostring(req.address)) end
    target = w:application()
  else
    local w = frontWindow()
    target = w and w:application() or hs.application.frontmostApplication()
  end
  if not target then return { nodes = {}, capped = false } end
  local root = hs.axuielement.applicationElement(target)
  root:setTimeout(AX_TIMEOUT)
  if root:attributeValue(TREE_SWITCH) ~= true then switchTreeOn(root) end
  local result
  local job = startJob(function()
    walkTree(s, root, function(nodes, found, base, capped, seconds)
      keepRefs(found, base)
      result = {
        app = target:name(), bundle = target:bundleID(), pid = target:pid(),
        nodes = nodes, capped = capped, seconds = seconds,
      }
    end)
    return result
  end)
  return job
end

function ops.focused(req)
  local s = session(req)
  local el = hs.axuielement.systemWideElement():attributeValue("AXFocusedUIElement")
  if not el then return {} end
  local pos, size = el:attributeValue("AXPosition"), el:attributeValue("AXSize")
  local frame = nil
  if type(pos) == "table" and type(size) == "table" then
    local x, y = toLocal(s.screen, pos.x, pos.y)
    frame = { x, y, size.w, size.h }
  end
  local subrole, unread = subroleOf(el)
  local value = not unread and subrole ~= PASSWORD_FIELD and axString(el:attributeValue("AXValue")) or nil
  return {
    field = {
      id = newRef(el), role = axString(el:attributeValue("AXRole")) or "", subrole = subrole,
      label = axLabel(axString(el:attributeValue("AXTitle")), axString(el:attributeValue("AXDescription")), nil),
      placeholder = axString(el:attributeValue("AXPlaceholderValue")) or "",
      value = value and string.sub(value, 1, VALUE_CHARS) or "", frame = frame,
    },
  }
end

local function ref(req)
  local id = tonumber(req.id)
  local el = id and refs[id]
  if not el then error("no element " .. tostring(req.id) .. " in the last two trees; read the tree again") end
  return el
end

function ops.ax_press(req)
  local s = session(req)
  refuseInput(s)
  local el = ref(req)
  local ok, err = el:performAction("AXPress")
  agentCursor = hs.mouse.absolutePosition()
  retarget()
  return { done = ok ~= nil and ok ~= false and err == nil }
end

function ops.ax_focus(req)
  local s = session(req)
  refuseInput(s)
  local el = ref(req)
  local ok, err = el:setAttributeValue("AXFocused", true)
  retarget()
  return { done = ok ~= nil and ok ~= false and err == nil }
end

function ops.ax_set_value(req)
  local s = session(req)
  refuseInput(s)
  local el = ref(req)
  if isPasswordField(el) then error("refused: that is a password field, and it is the owner's") end
  if type(req.text) ~= "string" then error("text must be a string") end
  local ok, err = el:setAttributeValue("AXValue", req.text)
  return { done = ok ~= nil and ok ~= false and err == nil }
end

function ops.ax_value(req)
  session(req)
  local el = ref(req)
  if isPasswordField(el) then return {} end
  return { value = axString(el:attributeValue("AXValue")) }
end

function ops.find_window(req)
  local s = session(req)
  if type(req.class) ~= "string" or req.class == "" then error("class must name an app") end
  local app = hs.application.get(req.class) or hs.application.find(req.class, true)
  if type(app) ~= "userdata" then return {} end
  local w = app:mainWindow() or app:focusedWindow()
  local info = windowInfo(s.screen, w)
  return { address = info and info.address or nil, window = info }
end

function ops.windows(req)
  local s = session(req)
  local out = {}
  for _, w in ipairs(hs.window.orderedWindows()) do out[#out + 1] = windowInfo(s.screen, w) end
  return { windows = out }
end

function ops.click(req)
  local s = session(req)
  refuseInput(s)
  local count = math.min(MAX_CLICKS, math.max(1, math.floor(tonumber(req.count) or 1)))
  local button = req.button == nil and "left" or req.button
  if button ~= "left" and button ~= "right" then wrong(req, "button", '"left" or "right"') end
  local x, y = pointOnScreen(s, req)
  click(s, x, y, button, count)
  return {}
end

function ops.move(req)
  local s = session(req)
  refuseInput(s)
  if req.steps ~= nil or req.duration ~= nil then error('the pointer of a Mac jumps, so move takes no "steps" or "duration"') end
  local x, y = pointOnScreen(s, req)
  aimed(s, x, y)
  post(mouseEvent(types.mouseMoved, toGlobal(s.screen, x, y)))
  return {}
end

local function shareScrolled(elapsed, duration)
  if elapsed >= duration then return 1 end
  return (1 - math.exp(-FLICK_DECAY * elapsed / duration)) / (1 - math.exp(-FLICK_DECAY))
end

local function flick(s, job, scroll)
  flicking = job
  local started, share = now(), 0
  while share < 1 do
    pause(s, job, FLICK_STEP)
    share = math.max(share, shareScrolled(now() - started, scroll.duration))
    local due = math.floor(scroll.amount * share + 0.5)
    if due ~= job.scrolled then
      postScroll(scroll, due - job.scrolled)
      job.scrolled = due
    end
  end
end

function ops.scroll(req)
  local s = session(req)
  refuseInput(s)
  local scroll = parseScroll(req)
  local x, y = pointOnScreen(s, req, true)
  if x then
    aimed(s, x, y)
    post(mouseEvent(types.mouseMoved, toGlobal(s.screen, x, y)))
  end
  if scroll.duration then
    local job = { what = "flick", driver = s, pixels = scroll.amount, scrolled = 0 }
    return startJob(counted(job, function() flick(s, job, scroll) end), job)
  end
  postScroll(scroll, scroll.amount)
  return {}
end

function ops.key(req)
  local s = session(req)
  refuseInput(s)
  key(s, req.combo)
  retarget()
  return {}
end

local function unconfirmed(job, app)
  return string.format("sent %d characters, but could not confirm where they went, because %s named no focused text field at the start or at the end. "
    .. "Look at the screen before you type again, because the text may be there already and would be typed twice", job.length, app)
end

local function typeText(s, job, text)
  typing = job
  stopSettling()
  if targetUnknown then
    error("refused: the window for the text is not known (" .. targetUnknown .. "); click the window or open its app, then send the text")
  end
  local confirmed, inField = true, false
  for _, code in utf8.codes(text) do
    local ch = utf8.char(code)
    if focusMoving then
      inField = awaitFocus(s, job)
    else
      rest(job, TYPE_PACE)
    end
    if confirmed and not inField then
      confirmed = awaitField(s, job)
      inField = confirmed
      pause(s, job, TYPE_PACE)
    elseif confirmed and string.find(ch, "%c") then
      local started = now()
      confirmed = stillInField(job, true)
      if now() - started > ANSWER_PROMPT then pause(s, job, TYPE_PACE) end
    end
    holdTarget(s, job)
    typeChar(s, ch)
    job.typed = job.typed + 1
  end
  local app = target and target.name
  if focusMoving then
    retarget()
  elseif confirmed and job.length > 0 then
    rest(job, TYPE_PACE)
    confirmed = stillInField(job)
  end
  if confirmed then return { typed = job.length } end
  return { ok = false, sent = job.length, error = unconfirmed(job, app) }
end

function ops.type(req)
  local text = req.text
  if type(text) ~= "string" then error("text must be a string") end
  local length = utf8.len(text)
  if length == nil then error("text is not valid UTF-8") end
  local job = { what = "typing", limit = TYPE_LIMIT, typed = 0, length = length, askAgain = 0 }
  return counted(job, function()
    local s = session(req)
    job.driver = s
    local _, breaks = string.gsub(text, "%c", "")
    local seconds = length * TYPE_COST + breaks * (FOCUS_SETTLE + ANSWER_GAP)
    if seconds > TYPE_SECONDS then
      error(string.format("text needs about %.0fs to type and the limit is %ds; send it in parts", seconds, TYPE_SECONDS))
    end
    job.fieldWait = math.min(FIELD_LIMIT, TYPE_SECONDS - seconds + FIELD_SPARE)
    refuseInput(s)
    return startJob(counted(job, function()
      local ok, result = pcall(typeText, s, job, text)
      if ok then return result end
      if settling then settleSoon() end
      error(result, 0)
    end), job)
  end)()
end

local function awaitFront(s, job, wanted)
  local seen, since, unchanged = nil, nil, nil
  while true do
    pause(s, job, OPEN_GAP)
    local current = frontApp()
    if now() - job.started > OPEN_LIMIT then
      error(string.format("%s did not come to the front with a window within %ds, and %s is in front",
        job.awaits, OPEN_LIMIT, current and current.name or "no app"))
    end
    local front = wanted.app(current)
    if front and not (askWindow(front) and front.holder == front.pid) then front = nil end
    if front and wanted.window and not wanted.window(front) then
      front, unchanged = nil, unchanged or now()
      if now() - unchanged > NEW_WINDOW_LIMIT then
        local missing = string.format("%s showed no new window within %ds", job.awaits, NEW_WINDOW_LIMIT)
        loseTarget(missing)
        focusMayMove()
        return { note = missing .. "; it may be a new tab or still loading, so look at the screen and click where the text should go" }
      end
    end
    if not (front and seen and sameWindow(front, seen)) then
      seen, since = front, now()
    elseif front.window or now() - since > WINDOWLESS_AFTER then
      break
    end
  end
  setTarget(seen)
  focusMayMove()
  local info = windowInfo(s.screen, frontWindow())
  return { address = info and info.address, window = info }
end

local function bringing(s, what, start)
  local job = { what = "wait for " .. what, awaits = what, driver = s }
  return startJob(function()
    loseTarget(what .. " did not come to the front")
    opening = job
    return awaitFront(s, job, start(job))
  end, job)
end

function ops.bring(req)
  local s = session(req)
  refuseInput(s)
  local w = hs.window.get(tonumber(req.address))
  if not w then error("no window " .. tostring(req.address)) end
  local app, element = w:application(), hs.axuielement.windowElement(w)
  return bringing(s, "the window of " .. app:name(), function()
    w:focus()
    agentCursor = hs.mouse.absolutePosition()
    return { app = function(front)
      if not (front and front.pid == app:pid() and askWindow(front)) then return nil end
      return (front.window == nil or front.window == element) and front or nil
    end }
  end)
end
ops.focus = ops.bring

local function helperNumber(height)
  for _, w in ipairs(hs.window.list(true)) do
    local size = w.kCGWindowBounds or {}
    if w.kCGWindowOwnerPID == hs.processInfo.processID and size.Width == 1 and size.Height == height then
      return w.kCGWindowNumber
    end
  end
end

local function windowCounter(s, job)
  helperHeight = helperHeight % HELPER_HEIGHTS + 1
  local height, deadline, counter = helperHeight, now() + NEW_WINDOW_LIMIT, nil
  local canvas = hs.canvas.new({ x = 0, y = 0, w = 1, h = height }):show()
  local function look()
    counter = helperNumber(height)
    if counter or now() > deadline then
      canvas:delete()
    else
      job.timer = hs.timer.doAfter(COUNTER_SETTLE, look)
    end
  end
  job.timer = hs.timer.doAfter(COUNTER_SETTLE, look)
  while not counter and now() < deadline + COUNTER_SETTLE do pause(s, job, COUNTER_SETTLE) end
  return counter or math.huge
end

local function openedSince(counter, before)
  return function(front)
    if not front.window then return false end
    if before and before.window and before.pid == front.pid and before.window ~= front.window then return true end
    local w = front.window:asHSWindow()
    return w and (w:id() or 0) > counter
  end
end

local function bareName(name)
  return (string.gsub(string.gsub(string.lower(name), "/+$", ""), "%.app$", ""))
end

local function isNamed(app, wanted)
  if string.find(wanted, "/", 1, true) then
    local path = hs.fs.pathToAbsolute(wanted)
    return path ~= nil and path == hs.fs.pathToAbsolute(app:path() or "")
  end
  local file = string.match(app:path() or "", "([^/]+)/*$") or ""
  return bareName(file) == bareName(wanted) or bareName(app:name() or "") == bareName(wanted)
end

function ops.launch(req)
  local s = session(req)
  refuseInput(s)
  if type(req.app) ~= "string" or req.app == "" or string.sub(req.app, 1, 1) == "-" then error("app must name an application") end
  local args = { "-a", req.app }
  if req.url ~= nil then
    if type(req.url) ~= "string" or string.sub(req.url, 1, 1) == "-" then error("url must not start with -") end
    args[#args + 1] = req.url
  end
  if type(req.args) == "table" and #req.args > 0 then
    args[#args + 1] = "--args"
    for _, a in ipairs(req.args) do args[#args + 1] = tostring(a) end
  end
  return bringing(s, req.app, function(job)
    local exit, complaint, isNew
    if req.url then
      local counter, before = windowCounter(s, job), frontApp()
      isNew = openedSince(counter, before and askWindow(before) and before or nil)
      refuseInput(s, job)
    end
    job.task = hs.task.new("/usr/bin/open", function(code, _, err) exit, complaint = code, err end, args)
    job.task:start()
    local known = {}
    return { window = isNew, app = function(front)
      if exit and exit ~= 0 then error(req.app .. " could not be opened: " .. string.gsub(complaint, "%s+$", "")) end
      if not exit or not front then return nil end
      if known[front.pid] == nil then known[front.pid] = isNamed(front.app, req.app) end
      return known[front.pid] and front or nil
    end }
  end)
end
ops.spawn = ops.launch

function ops.result(req)
  local j = jobs[req.job]
  if not j then error("no job " .. tostring(req.job)) end
  if j.driver and not j.result and not stillDriven(j) then
    local count = progress(j)
    error("the " .. j.what .. " stopped: " .. j.ended .. (count and "; " .. count or ""))
  end
  j.polled = now()
  if not j.result then return { pending = req.job } end
  jobs[req.job] = nil
  if j.result.sent then return j.result end
  if not j.result.ok then error(j.result.error) end
  j.result.ok = nil
  return j.result
end

function ops.cancel(req)
  local job = jobs[req.job]
  dropJob(req.job or "", "its client gave up")
  return { count = job and progress(job) }
end

function ops.doctor()
  return {
    version = M.VERSION, hammerspoon = hs.processInfo.version,
    a11y = hs.accessibilityState(false), screen_recording = hs.screenRecordingState(false),
    locked = screenLocked(), stop_file = exists(STOP_FILE), sessions = liveSessions(),
    screens = hs.fnutils.map(hs.screen.allScreens(), monitorOf),
    watching = watcherLive(), secure_input = hs.eventtap.isSecureInputEnabled(),
  }
end

local function pointCaption(verb)
  return function(r)
    return string.format("%s %.0f, %.0f%s", verb, tonumber(r.x) or 0, tonumber(r.y) or 0, r.origin == "window" and " in the window" or "")
  end
end

local CAPTIONS = {
  click = pointCaption("click"),
  move = pointCaption("move to"),
  key = function(r) return "key " .. tostring(r.combo) end,
  type = function(r) return string.format("type %d characters", type(r.text) == "string" and (utf8.len(r.text) or 0) or 0) end,
  scroll = scrollCaption,
  launch = function(r) return "open " .. tostring(r.app) end,
  ax_press = function() return "press" end,
  ax_set_value = function() return "set a value" end,
}

local function encode(reply)
  local ok, text = pcall(json.encode, reply)
  if ok then return text end
  return '{"ok":false,"error":"the reply could not be encoded as JSON"}'
end

function M.call(body)
  local okDecode, req = pcall(json.decode, body)
  if not okDecode or type(req) ~= "table" then
    return encode({ ok = false, error = "the request is not JSON" })
  end
  local op = ops[req.op or ""]
  if not op then return encode({ ok = false, error = "no op " .. tostring(req.op) }) end
  local ok, reply = pcall(function()
    guard()
    local s = req.session and sessions[req.session]
    if s and overlay and CAPTIONS[req.op] and not s.takeover then
      caption(type(req.caption) == "string" and req.caption or CAPTIONS[req.op](req))
    end
    return op(req)
  end)
  if not ok then
    return encode({ ok = false, error = plainError(reply) })
  end
  reply = reply or {}
  if reply.ok == nil then reply.ok = true end
  return encode(reply)
end

function M.start()
  hs.axuielement.systemWideElement():setTimeout(AX_TIMEOUT)
  armWatcher()
  if guardTimer then guardTimer:stop() end
  guardTimer = hs.timer.doEvery(2, guard)
end

function M.stop()
  if guardTimer then guardTimer:stop() guardTimer = nil end
  stopSettling()
  if watcher then watcher:stop() watcher = nil end
  for id in pairs(sessions) do endSession(id) end
  closeOverlay()
end

M.stopFile = STOP_FILE
M.stateDir = STATE_DIR

M.start()

return M
