-- 分布式冷启动预热令牌桶 Lua 脚本（与单机 WarmUpTokenBucketLimiter 数学语义一致）
-- ARGV: [capacity, refill_rate, cost, warm_up_ms, cold_factor]
-- 性能契约：高频连续 Denied 分支仅在首次初始化或预热进度显著推进（>= 100ms）时落盘，避免写放大。
local key = KEYS[1]
local capacity = tonumber(ARGV[1])
local max_rate = tonumber(ARGV[2])
local cost = tonumber(ARGV[3])
local warm_up_ms = math.max(1, tonumber(ARGV[4]))
local cold_factor = math.max(2, tonumber(ARGV[5]))
local cold_rate = math.max(0.001, max_rate / cold_factor)

local t = redis.call('TIME')
local now_ms = tonumber(t[1]) * 1000 + math.floor(tonumber(t[2]) / 1000)

local vals = redis.call('HMGET', key, 'tokens', 'warm_ms', 'ts')
local tokens = tonumber(vals[1])
local warm_ms = tonumber(vals[2])
local last_ts = tonumber(vals[3])
local initialized = false
local prev_warm_ms = warm_ms or 0

if tokens == nil or warm_ms == nil or last_ts == nil then
  tokens = math.min(capacity, 1)
  warm_ms = 0
  last_ts = now_ms
  initialized = true
else
  local elapsed = now_ms - last_ts
  if elapsed > 0 then
    local ratio = math.min(1.0, math.max(0.0, warm_ms / warm_up_ms))
    local rate = cold_rate + (max_rate - cold_rate) * ratio
    local added = elapsed * rate / 1000.0
    if tokens + added >= capacity then
      local needed = math.max(0, capacity - tokens)
      local fill_ms = needed * 1000.0 / math.max(0.001, rate)
      local idle_ms = math.max(0, elapsed - fill_ms)
      tokens = capacity
      warm_ms = math.min(warm_up_ms, math.max(0, warm_ms + fill_ms - idle_ms))
    else
      tokens = tokens + added
      warm_ms = math.min(warm_up_ms, warm_ms + elapsed)
    end
    last_ts = now_ms
  end
end

local ratio = math.min(1.0, math.max(0.0, warm_ms / warm_up_ms))
local effective_rate = cold_rate + (max_rate - cold_rate) * ratio
local ttl_ms = math.max(1000, math.ceil((warm_up_ms + capacity * 1000.0 / cold_rate) * 2))

if tokens >= cost then
  tokens = tokens - cost
  redis.call('HSET', key, 'tokens', tokens, 'warm_ms', warm_ms, 'ts', last_ts)
  redis.call('PEXPIRE', key, ttl_ms)
  return {1, 0, math.floor(tokens)}
else
  local deficit = cost - tokens
  local retry_after_ms = math.max(1, math.ceil(deficit * 1000.0 / math.max(0.001, effective_rate)))
  if initialized or math.abs(warm_ms - prev_warm_ms) >= 100 then
    redis.call('HSET', key, 'tokens', tokens, 'warm_ms', warm_ms, 'ts', last_ts)
    redis.call('PEXPIRE', key, ttl_ms)
  end
  return {0, retry_after_ms, math.floor(tokens)}
end
