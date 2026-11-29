local M = {}

local json = hs.json
local types = hs.eventtap.event.types
local props = hs.eventtap.event.properties

M.TAG = 0x6d616368
M.VERSION = "0.1.0"

local HOME = os.getenv("HOME")
local STATE_DIR = HOME .. "/.local/state/machands"
local STOP_FILE = STATE_DIR .. "/stop"
local SESSION_IDLE = 20
local LINGER = 2.5
local TREE_NODE_CAP = 3000
local TREE_TIME_CAP = 2.0
local TREE_SLICE = 0.012
local AX_TIMEOUT = 0.25
local VALUE_CHARS = 2000
local LABEL_VALUE_CHARS = 120
local TOLERANCE = 64
local COOLOFF = 10
local CAPTURE_SETTLE = 0.06

local sessions = {}
local refs = {}
local jobs = {}
local nextId = 0
local overlay = nil
local lingerTimer = nil
local watcher = nil
local watcherTimer = nil
local sweeper = nil
local ownerAt = 0
local agentCursor = { x = -1e6, y = -1e6 }

local function newId(prefix)
  nextId = nextId + 1
  return string.format("%s%d-%d", prefix, math.floor(hs.timer.secondsSinceEpoch()), nextId)
end

local function exists(path)
  return hs.fs.attributes(path) ~= nil
end

local function ensureStateDir()
  hs.fs.mkdir(HOME .. "/.local")
  hs.fs.mkdir(HOME .. "/.local/state")
  hs.fs.mkdir(STATE_DIR)
  hs.execute("/bin/chmod 700 '" .. STATE_DIR .. "'")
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

local function normalizeCombo(combo)
  local parts = {}
  for part in string.gmatch(string.lower(combo), "[^+%-]+") do parts[#parts + 1] = part end
  local key = table.remove(parts)
  local aliases = { command = "cmd", option = "alt", opt = "alt", control = "ctrl" }
  local mods = {}
  for _, m in ipairs(parts) do mods[#mods + 1] = aliases[m] or m end
  table.sort(mods)
  return mods, key
end

local function comboKey(mods, key)
  local all = {}
  for _, m in ipairs(mods) do all[#all + 1] = m end
  table.sort(all)
  all[#all + 1] = key
  return table.concat(all, "+")
end

local bindsCache = nil
local bindsAt = 0

local function loadBinds()
  if bindsCache and hs.timer.secondsSinceEpoch() - bindsAt < 60 then return bindsCache end
  local binds = {}
  local out, ok = hs.execute("aerospace config --get mode.main.binding --json 2>/dev/null", true)
  if ok and out and #out > 0 then
    local decoded = json.decode(out)
    if type(decoded) == "table" then
      for combo, action in pairs(decoded) do
        local mods, key = normalizeCombo(combo)
        binds[comboKey(mods, key)] = type(action) == "table" and table.concat(action, "; ") or tostring(action)
      end
    end
  end
  bindsCache, bindsAt = binds, hs.timer.secondsSinceEpoch()
  return binds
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
  hs.timer.doAfter(0.6, function() r:delete() end)
end

local function liveSessions()
  local n = 0
  for _ in pairs(sessions) do n = n + 1 end
  return n
end

local function closeOverlay()
  if liveSessions() == 0 and overlay then
    overlay.canvas:delete()
    overlay = nil
  end
end

local function ownerQuietFor()
  return hs.timer.secondsSinceEpoch() - ownerAt
end

local function stopWatcherIfIdle()
  if liveSessions() > 0 then return end
  if lingerTimer then lingerTimer:stop() end
  lingerTimer = hs.timer.doAfter(LINGER, closeOverlay)
  if watcherTimer then watcherTimer:stop() end
  watcherTimer = hs.timer.doAfter(COOLOFF, function()
    if liveSessions() == 0 then
      if watcher then watcher:stop() watcher = nil end
      if sweeper then sweeper:stop() sweeper = nil end
    end
  end)
end

local function latch(reason)
  ownerAt = hs.timer.secondsSinceEpoch()
  for _, s in pairs(sessions) do
    if not s.takeover then s.takeover = reason end
  end
  if liveSessions() > 0 then caption("stopped: " .. reason, true) end
end

local function startWatcher()
  if watcherTimer then watcherTimer:stop() watcherTimer = nil end
  if watcher then return end
  watcher = hs.eventtap.new({
    types.mouseMoved, types.leftMouseDown, types.rightMouseDown, types.leftMouseDragged,
    types.keyDown, types.scrollWheel,
  }, function(event)
    if M.ours(event) then return false end
    local t = event:getType()
    if t == types.mouseMoved or t == types.leftMouseDragged then
      local p = hs.mouse.absolutePosition()
      local dx, dy = p.x - agentCursor.x, p.y - agentCursor.y
      if dx * dx + dy * dy > TOLERANCE * TOLERANCE then
        latch("the owner moved the mouse")
      end
    elseif t == types.keyDown then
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
  stopWatcherIfIdle()
end

local function sweep()
  local now = hs.timer.secondsSinceEpoch()
  for id, s in pairs(sessions) do
    if now - s.seen > SESSION_IDLE then endSession(id, "idle") end
  end
  for id, j in pairs(jobs) do
    if now - j.started > 60 then jobs[id] = nil end
  end
end

local function startSweeper()
  if not sweeper then sweeper = hs.timer.doEvery(5, sweep) end
end

local function session(req)
  local s = req.session and sessions[req.session]
  if not s then error("no session " .. tostring(req.session) .. "; send hello first") end
  s.seen = hs.timer.secondsSinceEpoch()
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
  return {
    address = tostring(w:id()),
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

local function lendLabels(nodes)
  local text = {}
  for _, n in ipairs(nodes) do
    if n.role == "AXStaticText" and n.label ~= "" and not text[n.parent] then text[n.parent] = n.label end
  end
  for _, n in ipairs(nodes) do
    local parent = nodes[n.parent]
    if n.label == "" and LABEL_BORROWERS[n.role] and parent and LABEL_HOLDERS[parent.role] then
      n.label = parent.label ~= "" and parent.label or text[parent.id] or ""
    end
  end
end

local function walkTree(s, root, done)
  local screen = s.screen
  local sf = screen:fullFrame()
  local nodes, found = {}, {}
  local queue = { { root, 0 } }
  local head = 1
  local started = hs.timer.secondsSinceEpoch()
  local sliceStart = started
  local capped = false
  while head <= #queue do
    local now = hs.timer.secondsSinceEpoch()
    if #nodes >= TREE_NODE_CAP or now - started > TREE_TIME_CAP then
      capped = true
      break
    end
    if now - sliceStart > TREE_SLICE then
      hs.coroutineApplicationYield()
      sliceStart = hs.timer.secondsSinceEpoch()
    end
    local el, parent = queue[head][1], queue[head][2]
    head = head + 1
    local role = axString(el:attributeValue("AXRole")) or ""
    local subrole = axString(el:attributeValue("AXSubrole"))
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
    local id = #nodes + 1
    found[id] = el
    local node = {
      id = id, parent = parent, role = role, label = axLabel(title, desc, value), frame = frame,
      press = press,
    }
    if subrole then node.subrole = subrole end
    if role == "AXTextField" or role == "AXTextArea" or role == "AXComboBox" or role == "AXSearchField" then
      if subrole ~= "AXSecureTextField" and value then node.value = string.sub(value, 1, VALUE_CHARS) end
      local ph = axString(el:attributeValue("AXPlaceholderValue"))
      if ph then node.placeholder = ph end
    end
    if (role == "AXCheckBox" or role == "AXRadioButton" or role == "AXSwitch") and type(rawValue) == "number" then
      node.checked = rawValue ~= 0
    end
    if el:attributeValue("AXFocused") == true then node.focused = true end
    nodes[id] = node
    if role ~= "AXMenu" and not offScreen(frame, sf.w, sf.h) then
      local kids = el:attributeValue("AXChildren")
      if type(kids) == "table" then
        for _, k in ipairs(kids) do queue[#queue + 1] = { k, id } end
      end
    end
  end
  lendLabels(nodes)
  done(nodes, found, capped, hs.timer.secondsSinceEpoch() - started)
end

local function captureTo(s, path, format, logical)
  local img = s.screen:snapshot()
  if not img then error("the screen could not be captured (Screen Recording off, or the display asleep)") end
  local f = s.screen:fullFrame()
  local scale = logical and 1 or ((s.screen:currentMode() or {}).scale or 1)
  local w, h = math.floor(f.w * scale + 0.5), math.floor(f.h * scale + 0.5)
  if logical then img = img:bitmapRepresentation({ w = w, h = h }) end
  if not img:saveToFile(path, true, format) then error("could not write " .. path) end
  return w, h
end

local function refuseInput(s)
  if s.takeover then error("refused: " .. s.takeover) end
  local quiet = ownerQuietFor()
  if quiet < COOLOFF then
    error(string.format("refused: the owner used the Mac %.0fs ago (input resumes after %ds without them)", quiet, COOLOFF))
  end
  if exists(STOP_FILE) then error("refused: the stop file exists (machands resume clears it)") end
  if screenLocked() then error("refused: the screen is locked") end
end

local function afterInput(s)
  s.cursor = hs.mouse.absolutePosition()
  agentCursor = s.cursor
end

local function mouseEvent(kind, point)
  return hs.eventtap.event.newMouseEvent(kind, point)
end

local function click(s, x, y, button, count)
  local p = toGlobal(s.screen, x, y)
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
  ripple(s.screen, x, y)
end

local function key(s, combo)
  local mods, k = normalizeCombo(combo)
  local bound = s.binds[comboKey(mods, k)]
  if bound then error("refused " .. combo .. ": an AeroSpace bind (" .. bound .. ")") end
  local names = { enter = "return", esc = "escape", backspace = "delete", del = "forwarddelete" }
  k = names[k] or k
  if not hs.keycodes.map[k] then error("no key named " .. k) end
  local d = hs.eventtap.event.newKeyEvent(mods, k, true)
  local u = hs.eventtap.event.newKeyEvent(mods, k, false)
  post(d)
  hs.timer.usleep(10000)
  post(u)
end

local function typeText(s, text)
  if hs.eventtap.isSecureInputEnabled() then
    error("refused: secure input is on (a password field has the keyboard)")
  end
  for _, code in utf8.codes(text) do
    if s.takeover then error("refused: " .. s.takeover) end
    local ch = utf8.char(code)
    if ch == "\n" then
      key(s, "return")
    else
      local d = hs.eventtap.event.newKeyEvent({}, "a", true)
      local u = hs.eventtap.event.newKeyEvent({}, "a", false)
      d:setUnicodeString(ch)
      u:setUnicodeString(ch)
      post(d)
      post(u)
      hs.timer.usleep(4000)
    end
  end
end

local function scroll(s, req)
  if req.x and req.y then post(mouseEvent(types.mouseMoved, toGlobal(s.screen, req.x, req.y))) end
  local lines = req.lines and math.floor(req.lines) or -math.floor(req.notches or 0) * 3
  post(hs.eventtap.event.newScrollEvent({ 0, lines }, {}, "line"))
end

local ops = {}

function ops.hello(req)
  ensureStateDir()
  local screen = screenNamed(req.monitor)
  if not screen then error("no monitor " .. tostring(req.monitor)) end
  local id = newId("s")
  sessions[id] = {
    id = id, screen = screen, seen = hs.timer.secondsSinceEpoch(), binds = loadBinds(),
    cursor = hs.mouse.absolutePosition(), client = req.client or "",
  }
  if lingerTimer then lingerTimer:stop() lingerTimer = nil end
  agentCursor = hs.mouse.absolutePosition()
  if not req.quiet then
    if overlay and overlay.screen:id() ~= screen:id() then overlay.canvas:delete() overlay = nil end
    if not overlay then overlay = drawOverlay(screen) end
    caption(req.client and (req.client .. " is driving") or "driving")
  end
  startWatcher()
  startSweeper()
  local n = 0
  for _ in pairs(sessions[id].binds) do n = n + 1 end
  return {
    session = id, monitor = monitorOf(screen), a11y = hs.accessibilityState(false),
    screen_recording = hs.screenRecordingState(false), locked = screenLocked(),
    stop_file = exists(STOP_FILE), binds = n, version = M.VERSION, platform = "macos",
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
    stop_file = exists(STOP_FILE), locked = screenLocked(),
    secure_input = hs.eventtap.isSecureInputEnabled(),
  }
end

function ops.screenshot(req)
  local s = session(req)
  local format = req.format == "jpeg" and "jpeg" or "png"
  local path = req.path or (STATE_DIR .. "/" .. newId("shot") .. "." .. (format == "jpeg" and "jpg" or "png"))
  local job = newId("j")
  jobs[job] = { started = hs.timer.secondsSinceEpoch() }
  local shown = overlay
  if shown then shown.canvas:hide() end
  hs.timer.doAfter(shown and CAPTURE_SETTLE or 0, function()
    local ok, w, h = pcall(captureTo, s, path, format, req.logical)
    if shown and overlay == shown then shown.canvas:show() end
    if ok then
      jobs[job].result = { ok = true, path = path, width = w, height = h, format = format }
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
    if not w then error("no window " .. req.address) end
    target = w:application()
  else
    local w = frontWindow()
    target = w and w:application() or hs.application.frontmostApplication()
  end
  if not target then return { nodes = {}, capped = false } end
  local root = hs.axuielement.applicationElement(target)
  root:setTimeout(AX_TIMEOUT)
  if root:attributeValue("AXManualAccessibility") ~= true then
    pcall(root.setAttributeValue, root, "AXManualAccessibility", true)
  end
  local job = newId("j")
  jobs[job] = { started = hs.timer.secondsSinceEpoch() }
  coroutine.wrap(function()
    local ok, err = pcall(walkTree, s, root, function(nodes, found, capped, seconds)
      refs = found
      jobs[job].result = {
        ok = true, app = target:name(), bundle = target:bundleID(), pid = target:pid(),
        nodes = nodes, capped = capped, seconds = seconds,
      }
    end)
    if not ok then jobs[job].result = { ok = false, error = tostring(err) } end
  end)()
  return { pending = job }
end

function ops.focused(req)
  local s = session(req)
  local el = hs.axuielement.systemWideElement():attributeValue("AXFocusedUIElement")
  if not el then return { field = nil } end
  local pos, size = el:attributeValue("AXPosition"), el:attributeValue("AXSize")
  local frame = nil
  if type(pos) == "table" and type(size) == "table" then
    local x, y = toLocal(s.screen, pos.x, pos.y)
    frame = { x, y, size.w, size.h }
  end
  local subrole = axString(el:attributeValue("AXSubrole"))
  local value = subrole ~= "AXSecureTextField" and axString(el:attributeValue("AXValue")) or nil
  local id = #refs + 1
  refs[id] = el
  return {
    field = {
      id = id, role = axString(el:attributeValue("AXRole")) or "", subrole = subrole,
      label = axLabel(axString(el:attributeValue("AXTitle")), axString(el:attributeValue("AXDescription")), nil),
      placeholder = axString(el:attributeValue("AXPlaceholderValue")) or "",
      value = value and string.sub(value, 1, VALUE_CHARS) or "", frame = frame,
    },
  }
end

local function ref(s, req)
  local el = refs[tonumber(req.id)]
  if not el then error("no element " .. tostring(req.id) .. " in the last tree") end
  return el
end

function ops.ax_press(req)
  local s = session(req)
  refuseInput(s)
  local ok = pcall(function() return ref(s, req):performAction("AXPress") end)
  afterInput(s)
  return { done = ok }
end

function ops.ax_focus(req)
  local s = session(req)
  refuseInput(s)
  local ok = pcall(function() return ref(s, req):setAttributeValue("AXFocused", true) end)
  return { done = ok }
end

function ops.ax_set_value(req)
  local s = session(req)
  refuseInput(s)
  local ok = pcall(function() return ref(s, req):setAttributeValue("AXValue", req.text) end)
  return { done = ok }
end

function ops.ax_value(req)
  local s = session(req)
  local v = ref(s, req):attributeValue("AXValue")
  return { value = axString(v) }
end

function ops.find_window(req)
  local s = session(req)
  local app = hs.application.get(req.class) or hs.application.find(req.class, true)
  if type(app) ~= "userdata" then return { address = nil } end
  local w = app:mainWindow() or app:focusedWindow()
  return { address = w and tostring(w:id()) or nil, window = windowInfo(s.screen, w) }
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
  click(s, req.x, req.y, req.button or "left", math.max(1, math.floor(req.count or 1)))
  afterInput(s)
  return {}
end

function ops.move(req)
  local s = session(req)
  refuseInput(s)
  post(mouseEvent(types.mouseMoved, toGlobal(s.screen, req.x, req.y)))
  afterInput(s)
  return {}
end

function ops.scroll(req)
  local s = session(req)
  refuseInput(s)
  scroll(s, req)
  afterInput(s)
  return {}
end

function ops.key(req)
  local s = session(req)
  refuseInput(s)
  key(s, req.combo)
  return {}
end

function ops.type(req)
  local s = session(req)
  refuseInput(s)
  typeText(s, req.text or "")
  return {}
end

function ops.bring(req)
  local s = session(req)
  refuseInput(s)
  local w = hs.window.get(tonumber(req.address))
  if not w then error("no window " .. tostring(req.address)) end
  w:focus()
  afterInput(s)
  return {}
end
ops.focus = ops.bring

function ops.launch(req)
  local s = session(req)
  refuseInput(s)
  local args = { "-a", req.app }
  if req.url then args[#args + 1] = req.url end
  if req.args and #req.args > 0 then
    args[#args + 1] = "--args"
    for _, a in ipairs(req.args) do args[#args + 1] = a end
  end
  hs.task.new("/usr/bin/open", nil, args):start()
  return {}
end
ops.spawn = ops.launch

function ops.result(req)
  local j = jobs[req.job]
  if not j then error("no job " .. tostring(req.job)) end
  if not j.result then return { pending = req.job } end
  jobs[req.job] = nil
  if not j.result.ok then error(j.result.error) end
  j.result.ok = nil
  return j.result
end

function ops.doctor()
  local out, ok = hs.execute("command -v aerospace", true)
  return {
    version = M.VERSION, hammerspoon = hs.processInfo.version,
    a11y = hs.accessibilityState(false), screen_recording = hs.screenRecordingState(false),
    locked = screenLocked(), stop_file = exists(STOP_FILE), sessions = liveSessions(),
    screens = hs.fnutils.map(hs.screen.allScreens(), monitorOf),
    aerospace = ok and (out:gsub("%s+$", "")) or nil,
    secure_input = hs.eventtap.isSecureInputEnabled(),
  }
end

local CAPTIONS = {
  click = function(r) return string.format("click %d, %d", r.x or 0, r.y or 0) end,
  move = function(r) return string.format("move to %d, %d", r.x or 0, r.y or 0) end,
  key = function(r) return "key " .. tostring(r.combo) end,
  type = function(r) return string.format("type %d characters", utf8.len(r.text or "") or 0) end,
  scroll = function(r) return "scroll " .. tostring(r.notches or r.lines) end,
  launch = function(r) return "open " .. tostring(r.app) end,
  ax_press = function() return "press" end,
  ax_set_value = function() return "set a value" end,
}

function M.call(body)
  sweep()
  local okDecode, req = pcall(json.decode, body)
  if not okDecode or type(req) ~= "table" then
    return json.encode({ ok = false, error = "the request is not JSON" })
  end
  local op = ops[req.op or ""]
  if not op then return json.encode({ ok = false, error = "no op " .. tostring(req.op) }) end
  local s = req.session and sessions[req.session]
  if s and overlay and CAPTIONS[req.op] and not s.takeover then
    caption(req.caption or CAPTIONS[req.op](req))
  end
  local ok, reply = pcall(op, req)
  if not ok then
    local msg = tostring(reply):gsub("^.-:%d+: ", "")
    return json.encode({ ok = false, error = msg })
  end
  reply = reply or {}
  reply.ok = true
  return json.encode(reply)
end

M.stopFile = STOP_FILE
M.stateDir = STATE_DIR

return M
