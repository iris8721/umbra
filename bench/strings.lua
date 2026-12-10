local parts = {}
for i = 1, 200000 do parts[#parts + 1] = "w" .. i .. " " end
local s = table.concat(parts)
local n = 0
for w in string.gmatch(s, "%a%d+") do n = n + #w end
local acc = ""
for i = 1, 20000 do acc = acc .. "x" end
print(n, #acc)
