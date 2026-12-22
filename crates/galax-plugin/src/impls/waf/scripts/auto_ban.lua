-- WAF 自动封禁窗口计数与封禁原子脚本
-- KEYS[1]: waf:ban:<namespace>:<ip>
-- ARGV: [trigger_score, window_ms, ban_ms, score_delta]
-- 返回值: {banned(0/1), score, ban_until_ms}
-- 值格式: "<ban_until_ms>:<window_start_ms>:<score>"，全部时间取 Redis 服务端 TIME 消除节点时钟漂移。
local key = KEYS[1]
local trigger = tonumber(ARGV[1])
local window_ms = tonumber(ARGV[2])
local ban_ms = tonumber(ARGV[3])
local delta = tonumber(ARGV[4])

local t = redis.call('TIME')
local now_ms = tonumber(t[1]) * 1000 + math.floor(tonumber(t[2]) / 1000)

local raw = redis.call('GET', key)
local ban_until = 0
local window_start = now_ms
local score = 0
if raw then
  local a, b, c = string.match(raw, '^(%d+):(%d+):(%d+)$')
  if a and b and c then
    ban_until = tonumber(a)
    window_start = tonumber(b)
    score = tonumber(c)
  end
end

if ban_until > now_ms then
  return {1, score, ban_until}
end

if now_ms - window_start >= window_ms then
  window_start = now_ms
  score = 0
end

score = score + delta
local banned = 0
local ttl_ms
if score >= trigger then
  banned = 1
  ban_until = now_ms + ban_ms
  ttl_ms = ban_ms
else
  ban_until = 0
  local remaining = window_ms - (now_ms - window_start)
  if remaining < 1000 then
    remaining = 1000
  end
  ttl_ms = remaining
end

redis.call('SET', key, string.format('%d:%d:%d', ban_until, window_start, score), 'PX', ttl_ms)
return {banned, score, ban_until}
