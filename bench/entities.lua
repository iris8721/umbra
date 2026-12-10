local Entity = {}
Entity.__index = Entity
function Entity.new(x, y, vx, vy) return setmetatable({x = x, y = y, vx = vx, vy = vy, alive = true}, Entity) end
function Entity:update(dt)
    self.x = self.x + self.vx * dt
    self.y = self.y + self.vy * dt
    if self.x < 0.0 or self.x > 1000.0 then self.vx = -self.vx end
    if self.y < 0.0 or self.y > 1000.0 then self.vy = -self.vy end
end
local ents = {}
for i = 1, 10000 do ents[i] = Entity.new(i % 1000 + 0.5, (i * 7) % 1000 + 0.5, (i % 13) - 6.0, (i % 17) - 8.0) end
for frame = 1, 300 do
    for i = 1, #ents do ents[i]:update(0.016) end
end
local sx = 0.0
for i = 1, #ents do sx = sx + ents[i].x end
print(math.floor(sx))
