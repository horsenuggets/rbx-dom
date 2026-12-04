-- Authenticate only the owned unpublished, stopped fixture. Metadata mode only
-- describes public reflection metadata. Selected mode inventories complete owned
-- closures and transfers native bytes only after the explicit session-bound handoff.
-- Selected mode observes only approved MaterialVariant Content source kinds. Neither
-- mode reads Source or attributes, starts Play, or saves a place.
local connections = {}
local refusalReason = "The owned reflection fixture was refused."
local function run()
	assert(MODE == "metadata" or MODE == "selected")
	if game.PlaceId ~= 0 or game.GameId ~= 0 then
		return
	end

	local function arrayLength(array, maximum)
		assert(type(array) == "table" and getmetatable(array) == nil)
		local length = #array
		assert(length <= maximum)
		local count = 0
		for index in pairs(array) do
			assert(type(index) == "number" and index % 1 == 0 and index >= 1 and index <= length)
			count += 1
		end
		assert(count == length)
		return length
	end

	-- Local plugins can run before the document's instances or name have loaded. Wait
	-- only on metadata until the exact nonce-named file is identified, without looking
	-- up any services or children in other places.
	local deadline = os.clock() + 30
	while game.Name ~= FIXTURE do
		if os.clock() >= deadline or game.PlaceId ~= 0 or game.GameId ~= 0 then
			return
		end
		task.wait()
	end

	local function isOwnedDocument()
		return game.PlaceId == 0 and game.GameId == 0 and game.Name == FIXTURE
	end
	if not isOwnedDocument() then
		return
	end
	local RunService = game:GetService("RunService")
	local function isUnpublishedEdit()
		return isOwnedDocument() and RunService:IsStudio() and RunService:IsEdit() and not RunService:IsRunning()
	end
	if not isUnpublishedEdit() then
		return
	end

	local storage, marker
	while isUnpublishedEdit() do
		storage = game:FindFirstChild("ReplicatedStorage")
		if storage then
			if not storage:IsA("ReplicatedStorage") then
				return
			end
			marker = storage:FindFirstChild(MARKER_NAME)
			if marker then
				if not marker:IsA("StringValue") or marker.Value ~= SESSION then
					return
				end
				break
			end
		end
		if os.clock() >= deadline then
			return
		end
		task.wait()
	end

	local function isDisconnected()
		-- Inspect only an already exposed read-only status API. Never load, connect or
		-- disconnect Rojo, or inspect any of its session/configuration payloads.
		local rojo = if type(shared) == "table" then rawget(shared, "Rojo") else nil
		if rojo ~= nil then
			assert(type(rojo) == "table")
			local getStatus = rawget(rojo, "getStatus")
			if type(getStatus) ~= "function" then
				return false
			end
			local status = getStatus()
			return type(status) == "table" and status.status == "NotConnected"
		end
		return true
	end
	local function isCurrentFixture()
		return isUnpublishedEdit()
			and storage ~= nil
			and marker ~= nil
			and storage.Parent == game
			and storage.Name == "ReplicatedStorage"
			and marker.Parent == storage
			and marker.Name == MARKER_NAME
			and marker.Value == SESSION
			and game:FindFirstChild("ReplicatedStorage") == storage
			and storage:FindFirstChild(MARKER_NAME) == marker
			and isDisconnected()
	end
	if not isCurrentFixture() then
		return
	end

	local ReflectionService = game:GetService("ReflectionService")
	if not isCurrentFixture() then
		return
	end
	-- Security here is only a description filter for public reflection metadata. It
	-- grants no capabilities and never obtains any of the described private services.
	local capabilityItems = Enum.SecurityCapability:GetEnumItems()
	assert(arrayLength(capabilityItems, MAX_CAPABILITIES) > 0)
	local allCapabilities = SecurityCapabilities.new(table.unpack(capabilityItems))
	local function permitRequirements(permit)
		local requirements = {}
		if permit == nil then
			return requirements
		end
		-- Every required bit must be represented by the current public enum. The
		-- all-capabilities metadata filter is not a grant to use these APIs.
		assert(typeof(permit) == "SecurityCapabilities")
		assert(allCapabilities:Contains(permit))
		for _, item in ipairs(capabilityItems) do
			if permit:Contains(item) then
				assert(#item.Name > 0 and #item.Name <= MAX_CAPABILITY_NAME)
				table.insert(requirements, item.Name)
			end
		end
		table.sort(requirements)
		return requirements
	end
	if not isCurrentFixture() then
		return
	end
	local metadataFilter = { Security = allCapabilities, ExcludeDisplay = true }
	local reflectedClasses = ReflectionService:GetClasses(metadataFilter)
	if not isCurrentFixture() then
		return
	end
	-- The injected names came from the independently byte-verified dump. Querying a
	-- missing name describes metadata only, never construction or service access.
	assert(arrayLength(EXPECTED_NAMES, MAX_CLASSES) > 0)
	local expected = {}
	for _, name in ipairs(EXPECTED_NAMES) do
		assert(type(name) == "string" and #name > 0 and #name <= MAX_CLASS_NAME)
		assert(string.match(name, "^[%a_][%w_]*$") and not expected[name])
		expected[name] = true
	end
	arrayLength(reflectedClasses, MAX_CLASSES)
	local classes = {}
	local records = {}
	local unavailable = {}
	local seen = {}
	local function addClass(class, requestedName)
		assert(type(class) == "table" and type(class.Name) == "string")
		assert(#class.Name > 0 and #class.Name <= MAX_CLASS_NAME and string.match(class.Name, "^[%a_][%w_]*$"))
		assert(expected[class.Name] and not seen[class.Name])
		assert(requestedName == nil or class.Name == requestedName)
		assert(class.Serialized == nil or type(class.Serialized) == "boolean")
		assert(type(class.Permits) == "table")
		seen[class.Name] = true
		records[class.Name] = class
		table.insert(classes, {
			name = class.Name,
			-- An absent field stays absent on the wire, distinct from explicit false.
			serialized = class.Serialized,
			constructible = class.Permits.New ~= nil,
			newRequirements = permitRequirements(class.Permits.New),
			service = class.Permits.GetService ~= nil,
			serviceRequirements = permitRequirements(class.Permits.GetService),
		})
	end
	for _, class in ipairs(reflectedClasses) do
		addClass(class, nil)
	end
	for _, name in ipairs(EXPECTED_NAMES) do
		if not seen[name] then
			if not isCurrentFixture() then
				return
			end
			local class = ReflectionService:GetClass(name, metadataFilter)
			if not isCurrentFixture() then
				return
			end
			if class == nil then
				table.insert(unavailable, name)
			else
				addClass(class, name)
			end
		end
	end
	if not isCurrentFixture() then
		return
	end
	local methods = ReflectionService:GetMethodsOfClass("SerializationService", {
		Security = allCapabilities,
		ExcludeInherited = true,
		ExcludeDisplay = true,
	})
	if not isCurrentFixture() then
		return
	end
	local serializationMethod
	if methods ~= nil then
		arrayLength(methods, MAX_CLASSES)
		for _, method in ipairs(methods) do
			assert(type(method) == "table")
			if method.Name == "SerializeInstancesAsync" and method.Owner == "SerializationService" then
				assert(serializationMethod == nil)
				assert(method.CanYield == nil or type(method.CanYield) == "boolean")
				assert(method.Permits == nil or type(method.Permits) == "table")
				serializationMethod = method
			end
		end
	end
	local callPermit = if serializationMethod and serializationMethod.Permits
		then serializationMethod.Permits.Call
		else nil
	local serialization = {
		available = serializationMethod ~= nil,
		callable = callPermit ~= nil,
		requirements = permitRequirements(callPermit),
		-- Missing public behavior metadata remains unknown, not false.
		canYield = if serializationMethod then serializationMethod.CanYield else nil,
	}

	local HttpService = game:GetService("HttpService")
	if not isCurrentFixture() then
		return
	end
	local studioVersion = string.split(version(), ".")
	local major = tonumber(studioVersion[1])
	local minor = tonumber(studioVersion[2])
	local patch = tonumber(studioVersion[3])
	local build = tonumber(studioVersion[4])
	local response = {
		classes = classes,
		unavailable = unavailable,
		serialization = serialization,
		fixture = FIXTURE,
		session = SESSION,
		stage = "metadata",
		version = { major, minor, patch, build },
	}
	local invalidated = false
	local constructionDeadline
	local saveDeadline
	local checkTargets
	local checkFrozen
	local function checkCurrent()
		if not isCurrentFixture() then
			invalidated = true
		end
		assert(not invalidated)
		assert(constructionDeadline == nil or os.clock() < constructionDeadline)
		assert(saveDeadline == nil or os.clock() < saveDeadline)
		if checkTargets then
			checkTargets()
		end
	end
	local function post(envelope, limit, requireFrozen)
		if requireFrozen then
			checkFrozen()
		else
			assert(isCurrentFixture())
		end
		local body = HttpService:JSONEncode(envelope)
		assert(#body <= limit)
		if requireFrozen then
			checkFrozen()
		else
			assert(isCurrentFixture())
		end
		local reply = HttpService:PostAsync(ENDPOINT, body, Enum.HttpContentType.ApplicationJson)
		if requireFrozen then
			checkFrozen()
		else
			assert(isCurrentFixture())
		end
		return reply
	end
	if MODE == "metadata" then
		post(response, MAX_BODY, false)
		return
	end

	-- The injected allowlist can narrow, but never widen, these ordinary public
	-- categories. Unknown or elevated enum names are not construction authority.
	local ordinaryCapabilities = {
		Animation = true,
		Audio = true,
		Avatar = true,
		AvatarAppearance = true,
		AvatarBehavior = true,
		Basic = true,
		CSG = true,
		Chat = true,
		CreateInstances = true,
		DataStore = true,
		Environment = true,
		Input = true,
		LegacySound = true,
		Material = true,
		Network = true,
		Physics = true,
		Players = true,
		RemoteEvent = true,
		UI = true,
	}
	local enumNames = {}
	for _, item in ipairs(capabilityItems) do
		enumNames[item.Name] = true
	end
	arrayLength(PUBLIC_CAPABILITIES, MAX_CAPABILITIES)
	local publicCapabilities = {}
	for _, name in ipairs(PUBLIC_CAPABILITIES) do
		assert(type(name) == "string" and ordinaryCapabilities[name] and enumNames[name])
		assert(not publicCapabilities[name])
		publicCapabilities[name] = true
	end
	assert(type(SAVE_TIMEOUT) == "number" and SAVE_TIMEOUT % 1 == 0 and SAVE_TIMEOUT > 0 and SAVE_TIMEOUT <= 180)
	assert(MAX_CONSTRUCTION_NODES == 1024 and MAX_CONSTRUCTION_DEPTH == 64)
	assert(type(MAX_NATIVE_SAVE_BYTES) == "number" and MAX_NATIVE_SAVE_BYTES % 1 == 0)
	assert(MAX_NATIVE_SAVE_BYTES > 0 and MAX_NATIVE_SAVE_BYTES <= 64 * 1024 * 1024)
	assert(type(NATIVE_ENDPOINT) == "string" and #NATIVE_ENDPOINT > 0)

	local function checkSerializationPermits()
		-- Behavior proof comes from the session's independently verified API dump.
		-- It never supplies permission; the actual public permits remain mandatory.
		assert(type(SERIALIZATION_CONTRACT) == "table" and getmetatable(SERIALIZATION_CONTRACT) == nil)
		local fields = 0
		for key in pairs(SERIALIZATION_CONTRACT) do
			assert(key == "owner" or key == "method" or key == "input" or key == "output" or key == "yields")
			fields += 1
		end
		assert(fields == 5)
		assert(SERIALIZATION_CONTRACT.owner == "SerializationService")
		assert(SERIALIZATION_CONTRACT.method == "SerializeInstancesAsync")
		assert(SERIALIZATION_CONTRACT.input == "Instances" and SERIALIZATION_CONTRACT.output == "buffer")
		assert(SERIALIZATION_CONTRACT.yields == true)
		local service = records.SerializationService
		assert(service ~= nil and service.Name == "SerializationService" and service.Permits.GetService ~= nil)
		assert(serializationMethod ~= nil and serializationMethod.Name == "SerializeInstancesAsync")
		assert(serializationMethod.Owner == "SerializationService")
		assert(serializationMethod.CanYield == nil or serializationMethod.CanYield == true)
		assert(serializationMethod.Permits ~= nil and serializationMethod.Permits.Call ~= nil)
		-- This exception is for exactly these two APIs, never Instance.new or a
		-- broader capability grant. Recheck the actual described permits each time.
		for _, permit in ipairs({ service.Permits.GetService, serializationMethod.Permits.Call }) do
			for _, name in ipairs(permitRequirements(permit)) do
				assert(ordinaryCapabilities[name] == true or name == "PluginOrOpenCloud")
			end
		end
	end
	checkSerializationPermits()

	-- Validate the entire exact graph before constructing anything. Zero is a virtual
	-- parent in the manifest, not permission to parent a selected root to game.
	local approvedPlan = {
		{ class = "Part", operation = "new", name = "RbxDomCapture_Part", parent = 0 },
		{ class = "Model", operation = "new", name = "RbxDomCapture_Model", parent = 0 },
		{ class = "StringValue", operation = "new", name = "RbxDomCapture_StringValue", parent = 0 },
		{ class = "ParticleEmitter", operation = "new", name = "RbxDomCapture_ParticleEmitter", parent = 1 },
		{ class = "ModuleScript", operation = "new", name = "RbxDomCapture_ModuleScript", parent = 0 },
		{ class = "MaterialVariant", operation = "new", name = "RbxDomCapture_MaterialVariant", parent = 0 },
	}
	local function checkPermit(operation)
		local record = records[operation.class]
		assert(record ~= nil and record.Name == operation.class and record.Serialized == true)
		assert(operation.operation == "new" and record.Permits.New ~= nil)
		for _, name in ipairs(permitRequirements(record.Permits.New)) do
			assert(publicCapabilities[name] == true)
		end
	end
	assert(arrayLength(CONSTRUCTION_PLAN, 6) == 6)
	local plan = {}
	for index, operation in ipairs(CONSTRUCTION_PLAN) do
		assert(type(operation) == "table" and getmetatable(operation) == nil)
		local fields = 0
		for key in pairs(operation) do
			assert(key == "class" or key == "operation" or key == "name" or key == "parent")
			fields += 1
		end
		assert(fields == 4)
		local approved = approvedPlan[index]
		assert(operation.class == approved.class and operation.operation == approved.operation)
		assert(operation.name == approved.name and operation.parent == approved.parent)
		assert(type(operation.parent) == "number" and operation.parent % 1 == 0)
		assert(operation.parent >= 0 and operation.parent < index)
		checkPermit(operation)
		plan[index] = {
			class = operation.class,
			operation = operation.operation,
			name = operation.name,
			parent = operation.parent,
		}
	end

	constructionDeadline = os.clock() + 30
	saveDeadline = os.clock() + SAVE_TIMEOUT
	local ids = {}
	local nextId = 2
	local sealed = false
	local function identity(node)
		local id = ids[node]
		if id == nil then
			assert(not sealed)
			if nextId > MAX_CONSTRUCTION_NODES then
				refusalReason = "The owned reflection fixture exceeded its inventory node limit."
				error(refusalReason, 0)
			end
			id = nextId
			nextId += 1
			ids[node] = id
		end
		return id
	end
	local before = { { id = 1, parent = 0, class = "DataModel", name = "DataModel" } }
	local outcomes = {}
	local targets = {}
	local usedTargets = {}
	for index, operation in ipairs(plan) do
		checkCurrent()
		checkPermit(operation)
		local parent = if operation.parent == 0 then nil else targets[operation.parent]
		assert(operation.parent == 0 or parent ~= nil)
		local target = Instance.new(operation.class)
		checkCurrent()
		assert(typeof(target) == "Instance" and target.ClassName == operation.class)
		assert(target.Parent == nil and ids[target] == nil and not usedTargets[target])
		target.Name = operation.name
		checkCurrent()
		target.Parent = parent
		checkCurrent()
		assert(target.ClassName == operation.class and target.Name == operation.name and target.Parent == parent)
		usedTargets[target] = true
		targets[index] = target
		table.insert(outcomes, {
			class = operation.class,
			operation = "new",
			name = operation.name,
			parentId = if parent == nil then 1 else identity(parent),
			targetId = identity(target),
			existed = false,
			status = "accepted",
		})
	end
	local roots = {}
	local rootTargets = {}
	local contentTargetIndex
	for index, operation in ipairs(plan) do
		local target = targets[index]
		if operation.parent == 0 then
			rootTargets[target] = true
			table.insert(roots, target)
		end
		if operation.class == "MaterialVariant" then
			assert(contentTargetIndex == nil)
			contentTargetIndex = index
		end
	end
	checkTargets = function()
		local rootCount = 0
		for index, operation in ipairs(plan) do
			local target = targets[index]
			local parent = if operation.parent == 0 then nil else targets[operation.parent]
			assert(typeof(target) == "Instance" and usedTargets[target] and ids[target] == outcomes[index].targetId)
			assert(target.ClassName == operation.class and target.Name == operation.name and target.Parent == parent)
			if operation.parent == 0 then
				assert(rootTargets[target] and target.Parent == nil)
				rootCount += 1
			else
				assert(not rootTargets[target])
			end
		end
		assert(arrayLength(roots, #plan) == rootCount)
		local seenRoots = {}
		for _, root in ipairs(roots) do
			assert(rootTargets[root] and usedTargets[root] and not seenRoots[root])
			seenRoots[root] = true
		end
	end
	local contentProperties = {}
	if contentTargetIndex ~= nil then
		arrayLength(CONTENT_PROPERTIES, 32)
		local previous
		for _, property in ipairs(CONTENT_PROPERTIES) do
			assert(type(property) == "string" and #property > 0 and #property <= 128)
			assert(string.match(property, "^[%a_][%w_]*$") and (previous == nil or previous < property))
			table.insert(contentProperties, property)
			previous = property
		end
	end
	local function emptyContents()
		checkCurrent()
		local observations = {}
		if contentTargetIndex ~= nil then
			local target = targets[contentTargetIndex]
			local outcome = outcomes[contentTargetIndex]
			assert(usedTargets[target] and ids[target] == outcome.targetId)
			assert(target.ClassName == "MaterialVariant" and outcome.class == "MaterialVariant")
			local sourceTypes = Enum.ContentSourceType
			for _, property in ipairs(contentProperties) do
				local content = target[property]
				assert(typeof(content) == "Content")
				local sourceType = content.SourceType
				assert(typeof(sourceType) == "EnumItem" and sourceType.EnumType == sourceTypes)
				assert(
					sourceType == sourceTypes.None or sourceType == sourceTypes.Uri or sourceType == sourceTypes.Object
				)
				if sourceType == sourceTypes.None then
					table.insert(
						observations,
						{ targetId = outcome.targetId, property = property, sourceType = "None" }
					)
				end
			end
		end
		checkCurrent()
		return observations
	end
	local function snapshot()
		checkCurrent()
		local flat = { { id = 1, parent = 0, class = "DataModel", name = "DataModel" } }
		local queue = {}
		local visited = {}
		for _, root in ipairs(roots) do
			assert(rootTargets[root] and usedTargets[root] and root.Parent == nil and not visited[root])
			visited[root] = true
			table.insert(queue, { node = root, depth = 1 })
		end
		local cursor = 1
		while cursor <= #queue do
			local entry = queue[cursor]
			local node = entry.node
			assert(typeof(node) == "Instance" and node.Parent == entry.parent)
			local class = node.ClassName
			local name = node.Name
			assert(type(class) == "string" and #class > 0 and #class <= MAX_CLASS_NAME and records[class] ~= nil)
			assert(type(name) == "string")
			if #name > 512 then
				refusalReason = "The owned reflection fixture exceeded its inventory name limit."
				error(refusalReason, 0)
			end
			table.insert(flat, {
				id = identity(node),
				parent = if entry.parent == nil then 1 else identity(entry.parent),
				class = class,
				name = name,
			})
			local children = node:GetChildren()
			assert(type(children) == "table")
			if #children > MAX_CONSTRUCTION_NODES - 1 - #queue then
				refusalReason = "The owned reflection fixture exceeded its inventory node limit."
				error(refusalReason, 0)
			end
			arrayLength(children, MAX_CONSTRUCTION_NODES)
			for _, child in ipairs(children) do
				if entry.depth >= MAX_CONSTRUCTION_DEPTH then
					refusalReason = "The owned reflection fixture exceeded its inventory depth limit."
					error(refusalReason, 0)
				end
				assert(typeof(child) == "Instance" and child.Parent == node and not visited[child])
				visited[child] = true
				table.insert(queue, { node = child, parent = node, depth = entry.depth + 1 })
			end
			cursor += 1
		end
		checkCurrent()
		table.sort(flat, function(left, right)
			return left.id < right.id
		end)
		return flat, queue
	end
	local after, nodes = snapshot()
	local afterById = {}
	for _, record in ipairs(after) do
		afterById[record.id] = record
	end
	for _, outcome in ipairs(outcomes) do
		local record = afterById[outcome.targetId]
		assert(record ~= nil and record.parent == outcome.parentId)
		assert(record.class == outcome.class and record.name == outcome.name)
	end
	sealed = true
	local function invalidate()
		invalidated = true
	end
	local function observe(signal)
		table.insert(connections, signal:Connect(invalidate))
	end
	-- Only the selected closure is observed. Unrelated runtime UI or services are
	-- outside this domain; the bootstrap marker stays unchanged and outside it too.
	for _, root in ipairs(roots) do
		observe(root.DescendantAdded)
		observe(root.DescendantRemoving)
	end
	for _, entry in ipairs(nodes) do
		observe(entry.node:GetPropertyChangedSignal("Name"))
		observe(entry.node:GetPropertyChangedSignal("Parent"))
	end
	if contentTargetIndex ~= nil then
		local target = targets[contentTargetIndex]
		for _, property in ipairs(contentProperties) do
			observe(target:GetPropertyChangedSignal(property))
		end
	end
	for _, node in ipairs({ storage, marker }) do
		observe(node:GetPropertyChangedSignal("Name"))
		observe(node:GetPropertyChangedSignal("Parent"))
	end
	observe(marker:GetPropertyChangedSignal("Value"))
	observe(game:GetPropertyChangedSignal("Name"))
	observe(game:GetPropertyChangedSignal("PlaceId"))
	observe(game:GetPropertyChangedSignal("GameId"))
	observe(RunService:GetPropertyChangedSignal("RunState"))
	local function compare(left, right)
		assert(#left == #right)
		for index, record in ipairs(left) do
			local other = right[index]
			assert(record.id == other.id and record.parent == other.parent)
			assert(record.class == other.class and record.name == other.name)
		end
	end
	local originalEmptyContents = emptyContents()
	local function compareEmptyContents(current)
		assert(#originalEmptyContents == #current)
		for index, observation in ipairs(originalEmptyContents) do
			local other = current[index]
			assert(observation.targetId == other.targetId and observation.property == other.property)
			assert(observation.sourceType == other.sourceType)
		end
	end
	checkCurrent()
	task.wait()
	local frozen = snapshot()
	compare(after, frozen)
	checkFrozen = function()
		checkCurrent()
		compare(frozen, snapshot())
		local current = emptyContents()
		compareEmptyContents(current)
		checkCurrent()
		return current
	end
	checkFrozen()
	response.stage = "selected-constructed"
	response.construction = {
		before = before,
		after = after,
		frozen = frozen,
		outcomes = outcomes,
		emptyContents = originalEmptyContents,
	}
	local reply = post(response, MAX_BODY, true)
	-- An HTTP acknowledgement alone is not serialization authority. Rust must persist
	-- ORIGINAL before returning this exact, small, session-bound instruction object.
	assert(type(reply) == "string" and #reply > 0 and #reply <= 4096)
	assert(string.match(reply, "^%s*{") and string.match(reply, "}%s*$"))
	local instruction = HttpService:JSONDecode(reply)
	assert(type(instruction) == "table" and getmetatable(instruction) == nil)
	local fields = 0
	for key in pairs(instruction) do
		assert(key == "action" or key == "session" or key == "fixture")
		fields += 1
	end
	assert(fields == 3 and instruction.action == "serialize-selected")
	assert(instruction.session == SESSION and instruction.fixture == FIXTURE)
	checkFrozen()
	constructionDeadline = nil

	checkSerializationPermits()
	checkFrozen()
	local SerializationService = game:GetService("SerializationService")
	checkFrozen()
	assert(typeof(SerializationService) == "Instance" and SerializationService.ClassName == "SerializationService")
	checkSerializationPermits()
	checkFrozen()
	-- Native calls cannot be preempted here. The unchanged deadline and latched guards
	-- reject late or invalid results immediately after the yielding API returns.
	local native = SerializationService:SerializeInstancesAsync(roots)
	checkFrozen()
	assert(typeof(native) == "buffer")
	if buffer.len(native) > MAX_NATIVE_SAVE_BYTES then
		refusalReason = "The owned reflection fixture exceeded its native byte limit."
		error(refusalReason, 0)
	end
	local bytes = buffer.tostring(native)
	checkFrozen()
	local uploaded = HttpService:RequestAsync({
		Url = NATIVE_ENDPOINT,
		Method = "POST",
		Headers = {
			["Content-Type"] = "application/octet-stream",
			["X-Rbx-Dom-Session"] = SESSION,
			["X-Rbx-Dom-Fixture"] = FIXTURE,
			["X-Rbx-Dom-Stage"] = "selected-native",
		},
		Body = bytes,
	})
	checkFrozen()
	assert(type(uploaded) == "table" and uploaded.Success == true)

	-- Sequential status acknowledgements begin only after exact-byte transfer. There
	-- is no baseline recapture, deadline reset or recovery from latched invalidation.
	while os.clock() < saveDeadline do
		task.wait(math.min(0.25, saveDeadline - os.clock()))
		if os.clock() >= saveDeadline then
			break
		end
		local currentEmptyContents
		if not invalidated then
			local current, observations = pcall(checkFrozen)
			if current then
				currentEmptyContents = observations
			else
				invalidated = true
			end
		end
		local status = {
			fixture = FIXTURE,
			session = SESSION,
			stage = if invalidated then "invalidated" else "frozen",
			version = response.version,
			emptyContents = currentEmptyContents,
		}
		local body = HttpService:JSONEncode(status)
		assert(#body <= 4096 and os.clock() < saveDeadline)
		HttpService:PostAsync(ENDPOINT, body, Enum.HttpContentType.ApplicationJson)
		assert(os.clock() < saveDeadline)
		if not invalidated then
			local current = pcall(checkFrozen)
			if not current then
				invalidated = true
			end
		end
	end
end

-- No native error strings, object dumps or rejected objects escape this boundary.
-- Do not destroy failed results; only the owner of the fixture process cleans up.
local ok = pcall(run)
for _, connection in ipairs(connections) do
	connection:Disconnect()
end
if not ok then
	warn(refusalReason)
end
