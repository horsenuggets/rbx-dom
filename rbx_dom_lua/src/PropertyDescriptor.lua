local Error = require(script.Parent.Error)
local customProperties = require(script.Parent.customProperties)

-- A wrapper around a property descriptor from the reflection database with some
-- extra convenience methods.
--
-- The aim of this API is to facilitate looking up a property once, then reading
-- from it or writing to it multiple times. It's also useful when a consumer
-- wants to check additional constraints on the property before trying to use
-- it, like scriptability.
local PropertyDescriptor = {}
PropertyDescriptor.__index = PropertyDescriptor

local function get(container, key)
	return container[key]
end

local function set(container, key, value)
	container[key] = value
end

function PropertyDescriptor.fromRaw(data, className, propertyName)
	local key, value = next(data.DataType)

	return setmetatable({
		-- The meanings of the key and value in DataType differ when the type of
		-- the property is Enum. When the property is of type Enum, the key is
		-- the name of the type:
		--
		-- { Enum = "<name of enum>" }
		--
		-- When the property is not of type Enum, the value is the name of the
		-- type:
		--
		-- { Value = "<data type>" }
		dataType = key == "Enum" and key or value,

		scriptability = data.Scriptability,
		className = className,
		name = propertyName,
	}, PropertyDescriptor)
end

-- checkAccess is optional and must throw to refuse access. It is called immediately
-- before each engine operation, including individual accesses inside custom properties.
-- Refusals propagate to the caller rather than becoming ordinary property errors.
function PropertyDescriptor:read(instance, checkAccess)
	if self.scriptability == "ReadWrite" or self.scriptability == "Read" then
		if checkAccess then
			checkAccess()
		end
		local success, value = xpcall(get, debug.traceback, instance, self.name)

		if success then
			return success, value
		else
			return false, Error.new(Error.Kind.Roblox, value)
		end
	end

	if self.scriptability == "Custom" then
		if customProperties[self.className] == nil then
			local fullName = ("%s.%s"):format(self.className, self.name)
			return false, Error.new(Error.Kind.PropertyNotReadable, fullName)
		end

		local interface = customProperties[self.className][self.name]

		return interface.read(instance, self.name, checkAccess)
	end

	if self.scriptability == "None" or self.scriptability == "Write" then
		local fullName = ("%s.%s"):format(self.className, self.name)

		return false, Error.new(Error.Kind.PropertyNotReadable, fullName)
	end

	error(("Internal error: unexpected value of 'scriptability': %s"):format(tostring(self.scriptability)), 2)
end

function PropertyDescriptor:write(instance, value, checkAccess)
	if self.scriptability == "ReadWrite" or self.scriptability == "Write" then
		if checkAccess then
			checkAccess()
		end
		local success, err = xpcall(set, debug.traceback, instance, self.name, value)

		if success then
			return success
		else
			return false, Error.new(Error.Kind.Roblox, err)
		end
	end

	if self.scriptability == "Custom" then
		if customProperties[self.className] == nil then
			local fullName = ("%s.%s"):format(self.className, self.name)
			return false, Error.new(Error.Kind.PropertyNotWritable, fullName)
		end

		local interface = customProperties[self.className][self.name]

		return interface.write(instance, self.name, value, checkAccess)
	end

	if self.scriptability == "None" or self.scriptability == "Read" then
		local fullName = ("%s.%s"):format(self.className, self.name)

		return false, Error.new(Error.Kind.PropertyNotWritable, fullName)
	end

	error(("Internal error: unexpected value of 'scriptability': %s"):format(tostring(self.scriptability)), 2)
end

-- This explicit entry point requires a check function and guarantees per-access checks
-- instead of silently ignoring an extra argument in an older descriptor implementation.
-- Asynchronous Source writes cannot honor this synchronous contract and throw before
-- scheduling work or accessing Source, even when the supplied check would allow access.
function PropertyDescriptor:writeGuarded(instance, value, checkAccess)
	assert(typeof(checkAccess) == "function", "writeGuarded requires an access check function.")
	return self:write(instance, value, checkAccess)
end

return PropertyDescriptor
