-- 分布式令牌桶原子 Lua 脚本（返回 {allowed, retry_after_ms, remaining}）
-- ARGV: [capacity, refill_rate, cost]
-- 性能契约：常规连续 Denied 分支零写入直接返回，避免限流攻击期触发大量无效 HSET/PEXPIRE 写放大。
local key = KEYS[1]
local capacity = tonumber(ARGV[1])
local refill_rate = tonumber(ARGV[2])
local cost = tonumber(ARGV[3])

local t = redis.call('TIME')
local now_ms = tonumber(t[1]) * 1000 + math.floor(tonumber(t[2]) / 1000)

local vals = redis.call('HMGET', key, 'tokens', 'ts')
local tokens = tonumber(vals[1])
local last_ts = tonumber(vals[2])
local initialized = false

if tokens == nil or last_ts == nil then
  tokens = capacity
  last_ts = now_ms
  initialized = true
else
  local elapsed = now_ms - last_ts
  if elapsed > 0 then
    tokens = math.min(capacity, tokens + (elapsed * refill_rate / 1000.0))
    last_ts = now_ms
  end
end

local ttl_ms = math.max(1000, math.ceil(capacity * 1000.0 / math.max(1, refill_rate)) * 2)
if tokens >= cost then
  tokens = tokens - cost
  redis.call('HSET', key, 'tokens', tokens, 'ts', last_ts)
  redis.call('PEXPIRE', key, ttl_ms)
  return {1, 0, math.floor(tokens)}
else
  local deficit = cost - tokens
  local retry_after_ms = math.max(1, math.ceil(deficit * 1000.0 / math.max(1, refill_rate)))
  if initialized then
    redis.call('HSET', key, 'tokens', tokens, 'ts', last_ts)
    redis.call('PEXPIRE', key, ttl_ms)
  end
  return {0, retry_after_ms, math.floor(tokens)}
end
