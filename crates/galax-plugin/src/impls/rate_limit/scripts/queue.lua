-- 分布式有界匀速排队 GCRA Lua 脚本（单 String key 存 tat，不在 Redis 内阻塞）
-- ARGV: [capacity, refill_rate, cost, max_wait_ms]
-- 返回 {1, 0, remaining} 立即放行，{1, wait_ms, remaining} 预留槽位等待，{0, retry_after_ms, 0} 拒绝
local key = KEYS[1]
local capacity = tonumber(ARGV[1])
local refill_rate = math.max(1, tonumber(ARGV[2]))
local cost = tonumber(ARGV[3])
local max_wait_ms = math.max(0, tonumber(ARGV[4]))

local t = redis.call('TIME')
local now_ms = tonumber(t[1]) * 1000 + math.floor(tonumber(t[2]) / 1000)

local interval_ms = 1000.0 * cost / refill_rate
local tolerance_ms = 1000.0 * capacity / refill_rate
local tat = tonumber(redis.call('GET', key)) or now_ms
if tat < now_ms then
  tat = now_ms
end

local new_tat = tat + interval_ms
local allow_at = new_tat - tolerance_ms
local wait_ms = allow_at - now_ms
if wait_ms < 0 then
  wait_ms = 0
end

if wait_ms <= max_wait_ms then
  local ttl_ms = math.max(1000, math.ceil(math.max(new_tat - now_ms, tolerance_ms) * 2))
  redis.call('PSETEX', key, ttl_ms, tostring(new_tat))
  local remaining = math.max(0, math.floor((tolerance_ms - wait_ms) / math.max(0.001, interval_ms)))
  return {1, math.ceil(wait_ms), remaining}
else
  return {0, math.max(1, math.ceil(wait_ms)), 0}
end
