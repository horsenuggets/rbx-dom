return function()
	local RbxDom = require(script.Parent)

	it("should load", function()
		expect(RbxDom).to.be.ok()
	end)

	local PropertyDescriptor = require(script.Parent.PropertyDescriptor)

	local function descriptor(className, name, scriptability)
		return PropertyDescriptor.fromRaw({
			DataType = { Value = "String" },
			Scriptability = scriptability or "Custom",
		}, className, name)
	end

	it("should stop attribute operations after an immediate change callback revokes access", function()
		for _, desired in { { First = "new", Second = "new" }, {} } do
			local attributes = { Keep = "sentinel", Other = "sentinel" }
			local reads, writes = 0, 0
			local protected = false
			local refused = {}
			local atProtection
			local instance = {
				GetAttributes = function()
					reads += 1
					return table.clone(attributes)
				end,
				SetAttribute = function(_, name, value)
					writes += 1
					attributes[name] = value
					-- Model an immediate AttributeChanged listener, not a deferred task.
					protected = true
					atProtection = table.clone(attributes)
				end,
			}
			local function checkAccess()
				if protected then
					error(refused, 0)
				end
			end
			local property = descriptor("Instance", "Attributes")
			local success, problem = pcall(property.writeGuarded, property, instance, desired, checkAccess)
			expect(success).to.equal(false)
			expect(problem).to.equal(refused)
			expect(reads).to.equal(1)
			expect(writes).to.equal(1)
			for name, value in atProtection do
				expect(attributes[name]).to.equal(value)
			end
			expect(pcall(property.read, property, instance, checkAccess)).to.equal(false)
			expect(pcall(property.writeGuarded, property, instance, {}, checkAccess)).to.equal(false)
			expect(reads).to.equal(1)
			expect(writes).to.equal(1)
		end
	end)

	it("should fence individual tag additions and removals and retain ordinary callers", function()
		local tags = descriptor("Instance", "Tags")
		local collection = game:GetService("CollectionService")
		local instance = Instance.new("Folder")
		collection:AddTag(instance, "Keep")
		local checks = 0
		local function checkAccess()
			checks += 1
			-- Permit the initial read and first add, but no subsequent engine access.
			assert(checks <= 2, "Access revoked.")
		end
		local success = pcall(tags.writeGuarded, tags, instance, { "First", "Second" }, checkAccess)
		local first = collection:HasTag(instance, "First")
		local second = collection:HasTag(instance, "Second")
		local kept = collection:HasTag(instance, "Keep")
		local ordinary = tags:write(instance, { "Ordinary" })
		local readSuccess, values = tags:read(instance)
		tags:write(instance, { "First", "Second" })
		checks = 0
		local removed = pcall(tags.writeGuarded, tags, instance, {}, checkAccess)
		local remaining = collection:GetTags(instance)
		instance:Destroy()
		expect(removed).to.equal(false)
		expect(#remaining).to.equal(1)
		expect(success).to.equal(false)
		expect(first).to.equal(true)
		expect(second).to.equal(false)
		expect(kept).to.equal(true)
		expect(ordinary).to.equal(true)
		expect(readSuccess).to.equal(true)
		expect(#values).to.equal(1)
		expect(values[1]).to.equal("Ordinary")
	end)

	it("should require a function before any guarded property access", function()
		local accesses = 0
		local instance = setmetatable({}, {
			__index = function()
				accesses += 1
				error("An invalid guard must refuse before property access.")
			end,
			__newindex = function()
				accesses += 1
				error("An invalid guard must refuse before property mutation.")
			end,
		})
		local property = descriptor("Instance", "Attributes")
		local success, problem = pcall(property.writeGuarded, property, instance, {})
		expect(success).to.equal(false)
		expect(tostring(problem):find("writeGuarded requires an access check function.", 1, true) ~= nil).to.equal(true)
		expect(pcall(property.writeGuarded, property, instance, {}, true)).to.equal(false)
		expect(accesses).to.equal(0)
	end)

	it("should refuse unsupported properties without accessing the instance", function()
		local accesses, checks = 0, 0
		local instance = setmetatable({}, {
			__index = function()
				accesses += 1
				error("A property refusal must not read the instance.")
			end,
			__newindex = function()
				accesses += 1
				error("A property refusal must not mutate the instance.")
			end,
		})
		local function checkAccess()
			checks += 1
			error("Access refused.")
		end
		for _, scriptability in { "None", "Read", "Write", "Custom" } do
			local property = descriptor("MissingCustomClass", "Value", scriptability)
			if scriptability ~= "Read" then
				local success, problem = property:read(instance, checkAccess)
				expect(success).to.equal(false)
				expect(problem.kind).to.equal("PropertyNotReadable")
				expect(problem.extra).to.equal("MissingCustomClass.Value")
			end
			if scriptability ~= "Write" then
				local success, problem = property:writeGuarded(instance, "forbidden", checkAccess)
				expect(success).to.equal(false)
				expect(problem.kind).to.equal("PropertyNotWritable")
				expect(problem.extra).to.equal("MissingCustomClass.Value")
			end
		end
		expect(accesses).to.equal(0)
		expect(checks).to.equal(0)
	end)

	it("should refuse guarded Source synchronously for Script and ModuleScript", function()
		for _, className in { "Script", "ModuleScript" } do
			local accesses, checks = 0, 0
			local instance = setmetatable({}, {
				__index = function()
					accesses += 1
					error("Guarded Source must refuse before instance access.")
				end,
				__newindex = function()
					accesses += 1
					error("Guarded Source must refuse before mutation.")
				end,
			})
			local function checkAccess()
				checks += 1
			end
			local property = descriptor(className, "Source")
			for _, write in { property.write, property.writeGuarded } do
				local success, problem = pcall(write, property, instance, "forbidden", checkAccess)
				expect(success).to.equal(false)
				expect(
					tostring(problem):find(
						"Guarded asynchronous Source writes are unsupported by this synchronous API.",
						1,
						true
					) ~= nil
				).to.equal(true)
			end
			task.wait()
			expect(accesses).to.equal(0)
			expect(checks).to.equal(0)
		end
	end)

	it("should preserve ordinary asynchronous Source writes for Script and ModuleScript", function()
		for _, className in { "Script", "ModuleScript" } do
			local property = descriptor(className, "Source")
			local instance = Instance.new(className)
			local success = property:write(instance, "-- Ordinary Source remains asynchronous.")
			local deadline = os.clock() + 2
			local readable, source
			repeat
				task.wait()
				readable, source = property:read(instance)
			until (readable and source == "-- Ordinary Source remains asynchronous.") or os.clock() >= deadline
			instance:Destroy()
			expect(success).to.equal(true)
			expect(readable).to.equal(true)
			expect(source).to.equal("-- Ordinary Source remains asynchronous.")
		end
	end)

	it("should preserve custom and direct property callers without an access check", function()
		local attributes = { Old = "remove", RBXReserved = "retain" }
		local instance = {
			GetAttributes = function()
				return table.clone(attributes)
			end,
			SetAttribute = function(_, name, value)
				attributes[name] = value
			end,
		}
		local property = descriptor("Instance", "Attributes")
		expect(property:write(instance, { New = "value" })).to.equal(true)
		expect(attributes.Old).to.equal(nil)
		expect(attributes.New).to.equal("value")
		expect(attributes.RBXReserved).to.equal("retain")
		local success, value = property:read(instance)
		expect(success).to.equal(true)
		expect(value.New).to.equal("value")
		local direct = descriptor("StringValue", "Value", "ReadWrite")
		expect(direct:write(instance, "ordinary")).to.equal(true)
		local readSuccess, directValue = direct:read(instance)
		expect(readSuccess).to.equal(true)
		expect(directValue).to.equal("ordinary")
		local function refuse()
			error("Access refused.", 0)
		end
		expect(pcall(direct.write, direct, instance, "forbidden", refuse)).to.equal(false)
		expect(pcall(direct.read, direct, instance, refuse)).to.equal(false)
		expect(instance.Value).to.equal("ordinary")
	end)

	it("should recheck each Terrain read and write and StyleRule cleanup", function()
		local accesses = 0
		local function checkAccess()
			assert(accesses == 0, "Access revoked by the previous engine operation.")
		end
		local terrain = {
			GetMaterialColor = function()
				accesses += 1
				return Color3.new()
			end,
			SetMaterialColor = function()
				accesses += 1
			end,
		}
		local colors = descriptor("Terrain", "MaterialColors")
		expect(pcall(colors.read, colors, terrain, checkAccess)).to.equal(false)
		expect(accesses).to.equal(1)
		accesses = 0
		expect(pcall(colors.write, colors, terrain, {
			[Enum.Material.Grass] = Color3.new(),
			[Enum.Material.Sand] = Color3.new(),
		}, checkAccess)).to.equal(false)
		expect(accesses).to.equal(1)

		for _, revokeOnRead in { false, true } do
			accesses = 0
			local existing = { Keep = "sentinel" }
			local rule = {
				GetProperties = function()
					if revokeOnRead then
						accesses += 1
					end
					return table.clone(existing)
				end,
				SetProperties = function()
					accesses += 1
				end,
				SetProperty = function(_, name, value)
					existing[name] = value
					accesses += 1
				end,
			}
			local properties = descriptor("StyleRule", "Properties")
			expect(pcall(properties.write, properties, rule, {}, checkAccess)).to.equal(false)
			expect(accesses).to.equal(1)
			expect(existing.Keep).to.equal("sentinel")
		end
	end)
end
