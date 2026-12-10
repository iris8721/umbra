local t = {}
local sum = 0
for rep = 1, 5 do
    for i = 1, 2000000 do t[i] = i * 2 end
    for i = 1, 2000000 do sum = sum + t[i] end
end
print(sum)
