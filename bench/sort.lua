math.randomseed(42)
local t = {}
for i = 1, 300000 do t[i] = math.random(1, 1000000) end
table.sort(t, function(a, b) return a > b end)
local u = {}
for i = 1, 300000 do u[i] = math.random(1, 1000000) end
table.sort(u)
print(t[1] >= t[2], u[1] <= u[2])
