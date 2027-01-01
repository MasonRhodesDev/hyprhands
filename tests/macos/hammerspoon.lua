local unpackArgs = table.unpack

local mac = {
  clock = 1000000,
  lag = 0,
  secure = false,
  locked = false,
  tapsBlind = false,
  stopFile = false,
  tapCanStart = true,
  focusDelay = nil,
}

local posted, timers, taps, frames, dispatched, down = {}, {}, {}, {}, {}, {}
local timerCount = 0

local json = {}

local ESCAPES = { ['"'] = '"', ["\\"] = "\\", ["/"] = "/", b = "\b", f = "\f", n = "\n", r = "\r", t = "\t" }

local function decodeAt(s, i)
  i = string.find(s, "%S", i) or error("unexpected end")
  local c = string.sub(s, i, i)
  if c == "{" or c == "[" then
    local out, count, close = {}, 0, c == "{" and "}" or "]"
    i = string.find(s, "%S", i + 1) or error("unexpected end")
    if string.sub(s, i, i) == close then return out, i + 1 end
    while true do
      local key, value
      if c == "{" then
        key, i = decodeAt(s, i)
        i = select(2, string.find(s, "^%s*:", i)) or error("expected a colon")
        i = i + 1
      else
        count = count + 1
        key = count
      end
      value, i = decodeAt(s, i)
      out[key] = value
      i = string.find(s, "%S", i) or error("unexpected end")
      local mark = string.sub(s, i, i)
      if mark == close then return out, i + 1 end
      if mark ~= "," then error("expected a comma") end
      i = i + 1
    end
  elseif c == '"' then
    local out, high = {}, nil
    i = i + 1
    while true do
      c = string.sub(s, i, i)
      if c == "" then error("unexpected end") end
      if c == '"' then return table.concat(out), i + 1 end
      if c ~= "\\" then
        out[#out + 1] = c
        i = i + 1
      elseif string.sub(s, i + 1, i + 1) == "u" then
        local code = tonumber(string.sub(s, i + 2, i + 5), 16)
        i = i + 6
        if code >= 0xd800 and code < 0xdc00 then
          high = code
        elseif high and code >= 0xdc00 and code < 0xe000 then
          out[#out + 1] = utf8.char(0x10000 + (high - 0xd800) * 0x400 + code - 0xdc00)
          high = nil
        else
          out[#out + 1] = utf8.char(code)
        end
      else
        out[#out + 1] = ESCAPES[string.sub(s, i + 1, i + 1)] or error("bad escape")
        i = i + 2
      end
    end
  end
  for word, value in pairs({ ["true"] = true, ["false"] = false }) do
    if string.sub(s, i, i + #word - 1) == word then return value, i + #word end
  end
  if string.sub(s, i, i + 3) == "null" then return nil, i + 4 end
  local number = string.match(s, "^-?[%d.]+[eE]?[+-]?%d*", i) or error("unexpected character")
  return tonumber(number), i + #number
end

function json.decode(s)
  local value, i = decodeAt(s, 1)
  if string.find(s, "%S", i) then error("trailing characters") end
  return value
end

local function encoded(value)
  if type(value) == "string" then
    return '"' .. string.gsub(value, '[%c"\\]', function(c) return string.format("\\u%04x", string.byte(c)) end) .. '"'
  elseif type(value) == "number" then
    return tostring(math.tointeger(value) or value)
  elseif type(value) ~= "table" then
    return tostring(value)
  end
  local parts = {}
  if next(value) == nil or #value > 0 then
    for _, item in ipairs(value) do parts[#parts + 1] = encoded(item) end
    return "[" .. table.concat(parts, ",") .. "]"
  end
  for k, item in pairs(value) do parts[#parts + 1] = encoded(tostring(k)) .. ":" .. encoded(item) end
  return "{" .. table.concat(parts, ",") .. "}"
end

function json.encode(value)
  if type(value) ~= "table" then error("incorrect type '" .. type(value) .. "' for argument 1 (expected table)") end
  return encoded(value)
end

local function after(delay, fn)
  timerCount = timerCount + 1
  local timer = { at = mac.clock + delay, order = timerCount, fn = fn }
  function timer:stop() self.stopped = true end
  timers[#timers + 1] = timer
  return timer
end

local front = {}

local function resetFront()
  front.queue, front.landed, front.busyUntil, front.asked, front.longestWait = {}, {}, 0, 0, 0
  front.panelWaits, front.switched = {}, 0
  front.pid, front.name, front.window, front.windows = 1, "Before", nil, 0
end

local newElement

local function showWindow()
  front.windows = front.windows + 1
  front.window = newElement({ AXRole = "AXWindow" })
  front.window.number = front.windows
end

local function bringForward(name)
  front.pid, front.name = front.pid + 1, name
  showWindow()
end

resetFront()

local function movesFocus(event)
  return event.key == "return" or event.key == "tab" or event.text == "\t" or event.text == "\r"
end

local function pageReady()
  return not mac.page or mac.clock >= mac.page.readyAt and mac.clock < (mac.page.goneAt or math.huge)
end

local function handleQueue()
  while #front.queue > 0 and mac.clock >= front.busyUntil do
    local event = table.remove(front.queue, 1)
    if pageReady() then front.landed[#front.landed + 1] = {
      key = event.key, text = event.text, secure = mac.secure, pid = front.pid, window = front.window.number,
    } end
    if mac.handling and movesFocus(event) then
      front.busyUntil = mac.clock + mac.handling
      after(mac.handling, function()
        mac.secure = mac.passwordNext == true
        handleQueue()
      end)
    end
  end
end

local function answer(element)
  front.asked = front.asked + 1
  if front.asked == mac.secureAtRequest then mac.secure = true end
  if front.asked == mac.ownerAtRequest then dispatched[#dispatched + 1] = mac.newEvent("keyDown") end
  if mac.noAccessibility then return false end
  if element.isPanel then
    local wait = math.min(math.max(0, (mac.panelBusyUntil or 0) - mac.clock), element.timeout or mac.processTimeout)
    front.panelWaits[#front.panelWaits + 1] = wait
    mac.clock = mac.clock + wait
    return mac.clock >= (mac.panelBusyUntil or 0)
  end
  if mac.answerTime then mac.clock = mac.clock + mac.answerTime end
  local wait = math.min(math.max(0, front.busyUntil - mac.clock), element.timeout or mac.processTimeout)
  front.longestWait = math.max(front.longestWait, wait)
  mac.clock = mac.clock + wait
  return mac.clock >= front.busyUntil
end

local function deliver()
  while #dispatched > 0 do
    local event = table.remove(dispatched, 1)
    for _, tap in ipairs(taps) do
      if tap.enabled and not mac.tapsBlind and tap.watches[event.kind] then tap.fn(event) end
    end
    if event.kind == "keyDown" and event.key then
      front.queue[#front.queue + 1] = event
      handleQueue()
    end
  end
end

local function advance(seconds)
  local target = mac.clock + seconds
  deliver()
  while true do
    local due, index
    for i, t in ipairs(timers) do
      if not due or t.at < due.at or (t.at == due.at and t.order < due.order) then due, index = t, i end
    end
    if not due or due.at > target then break end
    table.remove(timers, index)
    mac.clock = math.max(mac.clock, due.at)
    if not due.stopped then
      due.fn()
      deliver()
    end
  end
  mac.clock = math.max(mac.clock, target)
end

local MODIFIERS = { cmd = true, alt = true, ctrl = true, shift = true, fn = true }

local function set(list)
  local out = {}
  for _, name in ipairs(list or {}) do out[name] = true end
  return out
end

local function sorted(names)
  local out = {}
  for name in pairs(names) do out[#out + 1] = name end
  table.sort(out)
  return out
end

local function press(event)
  if event.kind == "flagsChanged" and not event.flags[event.key] then down[event.key] = nil end
  for name in pairs(event.flags) do down[name] = true end
end

local eventMethods = {}
eventMethods.__index = eventMethods
function eventMethods:getProperty(name) return self.props[name] or 0 end
function eventMethods:setProperty(name, value) self.props[name] = value return self end
function eventMethods:getType() return self.kind end
function eventMethods:getFlags() return set(sorted(self.flags)) end
function eventMethods:setFlags(flags) self.flags = set(sorted(flags)) return self end
function eventMethods:setUnicodeString(text) self.text, self.flags = text, {} return self end
function eventMethods:post()
  posted[#posted + 1] = {
    kind = self.kind, key = self.key, text = self.text, at = mac.clock, secure = mac.secure,
    point = self.point and { self.point.x, self.point.y }, offsets = self.offsets, unit = self.unit,
    flags = sorted(self.flags), tag = self.props.eventSourceUserData, pid = front.pid, window = front.window.number, panel = mac.panel,
    busy = mac.clock < front.busyUntil,
  }
  press(self)
  dispatched[#dispatched + 1] = self
  local movesFocus = self.key == "return" or self.key == "tab" or self.text == "\t" or self.text == "\r"
  if mac.focusDelay and self.kind == "keyDown" and movesFocus then
    after(mac.focusDelay, function() mac.secure = true end)
  end
end

local function newEvent(kind, fields)
  local event = setmetatable({ kind = kind, props = {}, flags = {} }, eventMethods)
  for k, v in pairs(fields or {}) do event[k] = v end
  return event
end

mac.newEvent = newEvent

local tapMethods = {}
tapMethods.__index = tapMethods
function tapMethods:start() self.enabled = mac.tapCanStart return self end
function tapMethods:stop() self.enabled = false return self end
function tapMethods:isEnabled() return self.enabled end

local systemElement
local elementMethods = {}
elementMethods.__index = elementMethods
local function landedText()
  local count = 0
  for _, event in ipairs(front.landed) do count = count + (event.text and 1 or 0) end
  return count
end

function elementMethods:attributeValue(name)
  if self == systemElement then self.isPanel = mac.panel ~= nil end
  if (self.inApp or self.isPanel or name == "AXFocusedApplication") and not answer(self) then return nil, "Messaging failed" end
  if self.errors[name] then return nil, self.errors[name] end
  if mac.page and self.process == nil and self.attributes.AXRole == "AXApplication" and not self.isPanel then
    if name == "AXManualAccessibility" then
      if mac.page.noSwitch then return nil, "Attribute is not supported by target" end
      return false
    end
    if name == "AXFocusedUIElement" and not (pageReady() and mac.treeOnAt and mac.clock >= mac.treeOnAt) then return nil end
  end
  if mac.suggests and self.attributes.AXFocusedUIElement and name == "AXFocusedUIElement" and landedText() > 0 then
    return newElement({ AXRole = "AXStaticText" })
  end
  if mac.suggests and self.inApp and name == "AXNumberOfCharacters" then
    return mac.suggests == "lost" and 7 or 7 + landedText()
  end
  if name == "AXRole" and mac.page and mac.page.readRole ~= nil and self.attributes.AXRole == "AXApplication" and (mac.page.noSwitch or front.switched > 0) then
    mac.treeOnAt = math.min(mac.treeOnAt or math.huge, mac.clock)
  end
  return self.attributes[name]
end
function elementMethods:isAttributeSettable(name)
  if (self.inApp or self.isPanel) and not answer(self) then return nil, "Messaging failed" end
  return self.settable ~= nil and self.settable[name] == true
end
function elementMethods:setAttributeValue(name, value)
  if name == "AXManualAccessibility" then
    front.switched = front.switched + 1
    if mac.page then mac.treeOnAt = mac.treeOnAt or mac.clock + (mac.page.treeDelay or 0) end
    return self
  end
  self.attributes[name] = value
  return self
end
function elementMethods:asHSWindow()
  local number = self.number
  return number and { id = function() return number end }
end
function elementMethods:pid() return self.process or front.pid end
function elementMethods:actionNames() return { "AXPress" } end
function elementMethods:performAction() return self end
function elementMethods:setTimeout(seconds) self.timeout = seconds return self end

function newElement(attributes)
  return setmetatable({ attributes = attributes, errors = {} }, elementMethods)
end

local field = newElement({ AXRole = "AXTextField", AXTitle = "Account", AXValue = "hunter2" })
local appElement = newElement({ AXRole = "AXApplication", AXTitle = "App", AXChildren = { field } })
systemElement = newElement({ AXFocusedUIElement = field })
function systemElement:setTimeout(seconds) mac.processTimeout = seconds return self end
setmetatable(systemElement.attributes, { __index = function(_, name)
  if name ~= "AXFocusedApplication" then return nil end
  local holder = newElement({})
  holder.process = mac.panel
  return holder
end })
appElement.attributes.AXFocusedUIElement = field
appElement.inApp, field.inApp = true, true
showWindow()
setmetatable(appElement.attributes, { __index = function(_, name)
  if name == "AXFocusedWindow" and not mac.windowless then return front.window end
end })

local function integerPart(value) return value < 0 and math.ceil(value) or math.floor(value) end

local function newImage(width, height, shows)
  local image = {}
  function image:bitmapRepresentation(size) return newImage(size.w, size.h, shows) end
  function image:saveToFile(path, _, kind)
    if kind ~= "png" and kind ~= "jpeg" then error("hs.image:saveToFile:: invalid file type specified") end
    local file = assert(io.open(path, "w"))
    file:write(string.format("%s %gx%g of %s", kind, width, height, shows))
    return file:close()
  end
  return image
end

local function overlayShown()
  for canvas in pairs(frames) do if not canvas.hidden then return true end end
  return false
end

local function newScreen(id, name, frame, scale)
  local screen = {}
  function screen:fullFrame() return { x = frame[1], y = frame[2], w = frame[3], h = frame[4] } end
  function screen:currentMode() return { scale = scale } end
  function screen:name() return name end
  function screen:id() return id end
  function screen:snapshot(rect)
    if mac.asleep then return nil end
    local area = { 0.0, 0.0, frame[3], frame[4] }
    if rect then
      local asked, whole = { rect.x or -1, rect.y or -1, rect.w or -1, rect.h or -1 }, false
      for _, value in ipairs(asked) do whole = whole or integerPart(value) == -1 end
      if not whole and asked[3] > 0 and asked[4] > 0 then area = asked end
    end
    local shows = string.format("%s %g,%g %gx%g", name, area[1], area[2], area[3], area[4])
    return newImage(area[3] * scale, area[4] * scale, shows .. (overlayShown() and " with the overlay" or ""))
  end
  return screen
end

local screens = {
  newScreen(1, "Screen", { 0.0, 0.0, 1440.0, 900.0 }, 2),
  newScreen(2, "Second", { 1440.0, -100.0, 1280.0, 720.0 }, 1),
}

local app = {}
function app:name() return front.name end
function app:path() return "/Applications/" .. front.name .. ".app" end
function app:bundleID() return "app.example" end
function app:pid() return front.pid end
function app:focusedWindow() return nil end
function app:mainWindow() return nil end

local desktop = {
  { id = 501, app = "Notes", title = "Whole", frame = { 100.0, 200.0, 800.0, 600.0 } },
  { id = 502, app = "Maps", title = "Cut", frame = { -100.5, 649.5, 501.0, 400.0 } },
  { id = 503, app = "Mail", title = "Elsewhere", frame = { 1540.0, 0.0, 600.0, 400.0 } },
  { id = 504, app = "Music", title = "Minimized", frame = { 300.0, 300.0, 400.0, 300.0 }, unlisted = true },
}

local function desktopWindow(wanted)
  for _, w in ipairs(desktop) do
    if w.id == wanted or w.title == wanted then
      return {
        id = function() return w.id end,
        title = function() return w.title end,
        frame = function() return { x = w.frame[1], y = w.frame[2], w = w.frame[3], h = w.frame[4] } end,
        application = function()
          return { name = function() return w.app end, bundleID = function() return "app." .. w.app end, pid = function() return w.id end }
        end,
      }
    end
  end
end

local function eachListed(visit)
  for _, w in ipairs(desktop) do if not w.unlisted then visit(w) end end
end

local markers = {}

local function newCanvas(frame)
  local canvas = {}
  if frame.w == 1 then
    front.windows = front.windows + 1
    local marker = {
      kCGWindowOwnerPID = 4242, kCGWindowNumber = front.windows, kCGWindowBounds = { X = 0, Y = 0, Width = frame.w, Height = frame.h },
    }
    after(mac.helperAfter or 0.01, function() if not rawget(canvas, "gone") then markers[canvas] = marker end end)
    function canvas:show() return self end
  end
  if frame.w > 1000 then
    frames[canvas], canvas.hidden = true, false
    function canvas:hide() self.hidden, mac.hides = true, (mac.hides or 0) + 1 end
    function canvas:show() self.hidden = false end
  end
  function canvas:delete() frames[canvas], markers[canvas], canvas.gone = nil, nil, true end
  return setmetatable(canvas, {
    __index = function(_, name) if type(name) == "string" then return function() end end end,
  })
end

local function named(names)
  local out = {}
  for name in string.gmatch(names, "%S+") do out[name] = name end
  return out
end

local function openApp(finished)
  after(mac.opens.exitsAfter or 0.05, function()
    if mac.opens.fails then finished(1, "", mac.opens.fails .. "\n") else finished(0, "", "") end
  end)
  if mac.opens.fails or mac.opens.never then return end
  if mac.opens.document then
    if mac.opens.behind then
      after(mac.opens.after / 2, function()
        bringForward("App")
        front.window.number = 0
      end)
    end
    after(mac.opens.after, function()
      if mac.opens.document == "tab" then return end
      showWindow()
      if mac.opens.document == "raised" then front.window.number = 0 end
    end)
    return
  end
  after(mac.opens.after, function()
    bringForward("App")
    if mac.opens.answersEarly then
      after(mac.opens.stall, function() mac.secure = true end)
      return
    end
    front.busyUntil = mac.clock + mac.opens.stall
    after(mac.opens.stall, function()
      mac.secure = true
      handleQueue()
    end)
  end)
end

local namedWindow = newElement({ AXRole = "AXWindow" })

local function showNamed()
  front.window = namedWindow
  namedWindow.number = 77
end

local keyMap = named("return tab escape delete space a b c h cmd alt ctrl shift fn")

hs = {
  json = json,
  processInfo = { version = "stub", processID = 4242 },
  accessibilityState = function() return true end,
  screenRecordingState = function() return true end,
  caffeinate = { sessionProperties = function() return { CGSSessionScreenIsLocked = mac.locked } end },
  fs = {
    mkdir = function() return true end,
    pathToAbsolute = function(path) return path end,
    attributes = function(path)
      if mac.stopFile and string.sub(path, -5) == "/stop" then return { mode = "file" } end
    end,
  },
  fnutils = { map = function(list, fn)
    local out = {}
    for i, v in ipairs(list) do out[i] = fn(v) end
    return out
  end },
  timer = {
    secondsSinceEpoch = function() return mac.clock end,
    usleep = function(us) mac.clock = mac.clock + us / 1e6 end,
    doAfter = after,
    doEvery = function(period, fn)
      local every = {}
      local function tick()
        if every.stopped then return end
        fn()
        after(period, tick)
      end
      after(period, tick)
      function every:stop() self.stopped = true end
      return every
    end,
  },
  mouse = { absolutePosition = function() return mac.pointer or { x = 700, y = 400 } end },
  screen = { mainScreen = function() return screens[1] end, allScreens = function() return screens end },
  canvas = { windowLevels = { screenSaver = 1 }, new = newCanvas },
  task = { new = function(_, finished) return { start = function() openApp(finished) end } end },
  keycodes = { map = keyMap },
  window = {
    list = function()
      if not select(2, coroutine.running()) then return { false } end
      local out = {}
      eachListed(function(w)
        out[#out + 1] = {
          kCGWindowOwnerPID = w.id, kCGWindowNumber = w.id,
          kCGWindowBounds = { X = w.frame[1], Y = w.frame[2], Width = w.frame[3], Height = w.frame[4] },
        }
      end)
      for _, marker in pairs(markers) do out[#out + 1] = marker end
      for _, size in ipairs(mac.olderOwnWindows or {}) do
        out[#out + 1] = {
          kCGWindowOwnerPID = 4242, kCGWindowNumber = 0, kCGWindowBounds = { X = 0, Y = 0, Width = size[1], Height = size[2] },
        }
      end
      return out
    end,
    focusedWindow = function() return mac.focused and desktopWindow(mac.focused) end,
    orderedWindows = function()
      local out = {}
      eachListed(function(w) out[#out + 1] = desktopWindow(w.id) end)
      return out
    end,
    get = function(id)
      if id ~= 77 then return desktopWindow(id) end
      return { application = function() return app end, focus = function() after(mac.bringAfter or 0, showNamed) end }
    end,
  },
  application = {
    frontmostApplication = function() return app end,
    applicationForPID = function() return { isPanel = true, name = function() return "Panel" end } end,
  },
  axuielement = {
    systemWideElement = function() return systemElement end,
    applicationElement = function(which)
      if not which.isPanel then return appElement end
      local panel = newElement({ AXRole = "AXApplication", AXFocusedUIElement = newElement({ AXRole = "AXTextField" }) })
      panel.isPanel = true
      return panel
    end,
    windowElement = function() return namedWindow end,
  },
  eventtap = {
    isSecureInputEnabled = function() return mac.secure end,
    checkKeyboardModifiers = function() return set(sorted(down)) end,
    new = function(kinds, fn)
      local tap = setmetatable({ fn = fn, watches = {}, enabled = false }, tapMethods)
      for _, kind in ipairs(kinds) do tap.watches[kind] = true end
      taps[#taps + 1] = tap
      return tap
    end,
    event = {
      types = named([[mouseMoved leftMouseDown leftMouseUp rightMouseDown rightMouseUp otherMouseDown otherMouseUp
        leftMouseDragged rightMouseDragged otherMouseDragged keyDown keyUp flagsChanged scrollWheel]]),
      properties = named("eventSourceUserData mouseEventClickState"),
      newMouseEvent = function(kind, point) return newEvent(kind, { point = point }) end,
      newKeyEvent = function(mods, key, isDown)
        if type(key) == "boolean" then mods, key, isDown = {}, mods, key end
        local kind = MODIFIERS[key] and "flagsChanged" or isDown and "keyDown" or "keyUp"
        return newEvent(kind, { key = key, flags = set(mods) })
      end,
      newScrollEvent = function(offsets, _, unit)
        return newEvent("scrollWheel", {
          offsets = { math.tointeger(offsets[1]) or 0, math.tointeger(offsets[2]) or 0 }, unit = unit == "pixel" and "pixel" or "line",
        })
      end,
    },
  },
}

function hs.coroutineApplicationYield(delay)
  local thread, isMain = coroutine.running()
  if isMain then error("attempt to yield from outside a coroutine", 2) end
  after((delay or 0) + mac.lag, function() assert(coroutine.resume(thread)) end)
  coroutine.yield()
end

os.execute = function() return true end

local commands = {}

function commands.load(path)
  for _, tap in ipairs(taps) do tap:stop() end
  timers, taps, frames, dispatched = {}, {}, {}, {}
  resetFront()
  showWindow()
  mac.processTimeout = 6
  Machands = dofile(path)
end

function commands.call(body) return Machands.call(body) end
function commands.advance(seconds) advance(seconds) end
function commands.clock() return mac.clock end
function commands.set_clock_back(seconds)
  mac.clock = mac.clock - seconds
  for _, timer in ipairs(timers) do timer.at = timer.at - seconds end
end
function commands.set(name, value) mac[name] = value end
function commands.front()
  return { landed = front.landed, asked = front.asked, longestWait = front.longestWait, panelWaits = front.panelWaits, pid = front.pid, switched = front.switched }
end
function commands.reset_front() resetFront() showWindow() end
function commands.new_window() showWindow() end
function commands.other_app(name) bringForward(name) end
function commands.other_app_after(seconds, name) after(seconds, function() bringForward(name) end) end
function commands.stall(seconds)
  front.busyUntil = mac.clock + seconds
  after(seconds + 0.01, handleQueue)
end
function commands.stall_panel(seconds) mac.panelBusyUntil = mac.clock + seconds end
function commands.focused_element(present) appElement.attributes.AXFocusedUIElement = present and field or nil end
function commands.tap_off() for _, tap in ipairs(taps) do tap:stop() end end
function commands.unnamed_element(err)
  appElement.attributes.AXFocusedUIElement, appElement.errors.AXFocusedUIElement = nil, err
end
function commands.page(readyIn, treeDelay, goneIn)
  mac.treeOnAt = nil
  mac.page = readyIn and { readRole = treeDelay == 2.05 or nil, readyAt = mac.clock + readyIn, treeDelay = treeDelay, goneAt = goneIn and mac.clock + goneIn }
end
function commands.no_switch() mac.page.noSwitch, mac.page.readRole = true, true end
function commands.role(role, settable, webId)
  field.attributes.AXDOMIdentifier = webId
  field.attributes.AXRole, field.settable = role, settable and { [settable] = true }
end
function commands.subrole(value, err)
  field.attributes.AXSubrole = value
  field.errors.AXSubrole = err
end

function commands.owner(kind, x, y, mods)
  if x then mac.pointer = { x = x, y = y } end
  if kind ~= "keyDown" then down = set(mods) end
  dispatched[#dispatched + 1] = newEvent(kind, { flags = set(mods) })
  deliver()
end

function commands.look()
  local shown, captions = 0, {}
  for canvas in pairs(frames) do
    shown = shown + 1
    captions[shown] = canvas[4].text
  end
  return { posted = posted, frames = shown, captions = captions, hides = mac.hides or 0, field = field.attributes.AXValue, down = sorted(down), processTimeout = mac.processTimeout }
end

for line in io.lines() do
  local request = json.decode(line)
  local ok, value = pcall(commands[request["do"]], unpackArgs(request.args, 1, request.n))
  io.write(json.encode({ ok = ok, value = value }), "\n")
  io.flush()
end
