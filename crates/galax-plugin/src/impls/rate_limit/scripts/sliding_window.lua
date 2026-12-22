-- 分布式双窗口加权滑动计数器 Lua 脚本（O(1) 内存，无 ZSET 无限增长）
-- ARGV: [window_ms, max_requests, cost]
-- 性能契约：同窗口内连续 Denied 零写入直接返回，仅在窗口初始化/滚动或放行扣减时写回 Redis。
local key = KEYS[1]
local window_ms = tonumber(ARGV[1])
local max_requests = tonumber(ARGV[2])
local cost = tonumber(ARGV[3])

local t = redis.call('TIME')
local now_ms = tonumber(t[1]) * 1000 + math.floor(tonumber(t[2]) / 1000)
local win_idx = math.floor(now_ms / window_ms)
local elapsed = now_ms - (win_idx * window_ms)

local vals = redis.call('HMGET', key, 'win', 'curr', 'prev')
local stored_win = tonumber(vals[1])
local curr_cnt = tonumber(vals[2]) or 0
local prev_cnt = tonumber(vals[3]) or 0
local dirty = false

if stored_win == nil then
  stored_win = win_idx
  curr_cnt = 0
  prev_cnt = 0
  dirty = true
elseif win_idx == stored_win + 1 then
  prev_cnt = curr_cnt
  curr_cnt = 0
  stored_win = win_idx
  dirty = true
elseif win_idx > stored_win + 1 then
  prev_cnt = 0
  curr_cnt = 0
  stored_win = win_idx
  dirty = true
end

local weight = (window_ms - elapsed) / window_ms
local est = prev_cnt * weight + curr_cnt
local ttl_ms = math.max(1000, window_ms * 2)

if est + cost <= max_requests then
  curr_cnt = curr_cnt + cost
  local remaining = math.max(0, math.floor(max_requests - est - cost))
  redis.call('HSET', key, 'win', stored_win, 'curr', curr_cnt, 'prev', prev_cnt)
  redis.call('PEXPIRE', key, ttl_ms)
  return {1, 0, remaining}
else
  local retry_after_ms = math.max(1, window_ms - elapsed)
  if dirty then
    redis.call('HSET', key, 'win', stored_win, 'curr', curr_cnt, 'prev', prev_cnt)
    redis.call('PEXPIRE', key, ttl_ms)
  end
  return {0, retry_after_ms, 0}
end
