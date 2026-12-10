local live = {}
for i = 1, 100000 do live[i] = {i} end
local sum = 0
for i = 1, 5000000 do
    local t = {x = i, y = i + 1}
    sum = sum + t.x + t.y
    if i % 50 == 0 then live[(i // 50) % 100000 + 1] = t end
end
print(sum)
