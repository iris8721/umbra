local m = {}
for i = 1, 200000 do m["key" .. i] = i end
local sum = 0
for rep = 1, 10 do
    for i = 1, 200000, 7 do sum = sum + m["key" .. i] end
end
local cnt = 0
for k, v in pairs(m) do cnt = cnt + 1 end
print(sum, cnt)
