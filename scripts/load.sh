#!/usr/bin/env bash
# HTTP 压测与延迟分位。
#
# 前置：起好 PG / Redis / im-api，注册一个账号（脚本会自己注册）。
#
# 用法：
#   ./scripts/load.sh                    # 默认 50 并发 × 2000 请求
#   ./scripts/load.sh 200 20000          # 200 并发 × 2 万请求
#   PATH_KIND=read ./scripts/load.sh     # 只打读路径
#
# # 为什么不用 wrk / hey / k6
#
# 那三个都要额外安装，而它们在这里能提供的东西（多线程压、脚本化场景）
# 我们用不到：真正的瓶颈是 PG 的行锁与 Redis 的往返，单个 curl 进程的
# 开销远小于一次数据库事务。想要更专业的数字时装 `hey` 再跑一遍即可，
# 这些脚本不排斥它——只是不强制依赖。
#
# # 这个脚本回答什么
#
# 「在 N 并发下，写一条消息的 P99 是多少」。它**不**回答「能扛多少 QPS」：
# 那个数字要用固定速率打、观察错误率和延迟拐点，得用 k6 那类工具。
# 把两者混在一起的结果通常是「压到极限时的平均延迟」——一个既不代表
# 日常也不代表极限的数字。

set -euo pipefail

BASE="${BASE:-http://127.0.0.1:8080}"
CONCURRENCY="${1:-50}"
TOTAL="${2:-2000}"
PATH_KIND="${PATH_KIND:-write}"

need() { command -v "$1" >/dev/null || { echo "缺少 $1"; exit 1; }; }
need curl
need awk

say() { printf '\n\033[1m== %s\033[0m\n' "$*"; }

# --- 准备一个可用账号与频道 ---
HANDLE="load$(date +%s)"
say "注册 $HANDLE"
REG=$(curl -fsS -X POST "$BASE/v1/auth/register" \
  -H 'content-type: application/json' \
  -d "{\"handle\":\"$HANDLE\",\"email\":\"$HANDLE@example.com\",\"password\":\"pass1234\"}")
TOKEN=$(echo "$REG" | jq -r '.token.access_token')
CH=$(curl -fsS -X POST "$BASE/v1/channels" \
  -H "authorization: Bearer $TOKEN" -H 'content-type: application/json' \
  -d '{"name":"load-room","kind":"group"}')
CID=$(echo "$CH" | jq -r '.id')
echo "channel=$CID"

WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT

one() {
  local i="$1" out
  case "$PATH_KIND" in
    read)
      out=$(curl -s -o /dev/null -w '%{http_code} %{time_total}' \
        "$BASE/v1/channels/$CID/messages?after=0&limit=20" \
        -H "authorization: Bearer $TOKEN")
      ;;
    *)
      out=$(curl -s -o /dev/null -w '%{http_code} %{time_total}' \
        -X POST "$BASE/v1/channels/$CID/messages" \
        -H "authorization: Bearer $TOKEN" \
        -H 'content-type: application/json' \
        -H "Idempotency-Key: 00000000-0000-7000-8000-$(printf '%012d' "$i")" \
        -d "{\"content\":{\"text\":\"load $i\"}}")
      ;;
  esac
  echo "$out" >> "$WORK/raw"
}

export -f one
export BASE TOKEN CID PATH_KIND WORK

say "压测：$PATH_KIND 路径，$CONCURRENCY 并发，$TOTAL 请求"
START=$(date +%s%N)

seq 1 "$TOTAL" | xargs -P "$CONCURRENCY" -I{} bash -c 'one {}'

END=$(date +%s%N)
ELAPSED_MS=$(( (END - START) / 1000000 ))
[ "$ELAPSED_MS" -lt 1 ] && ELAPSED_MS=1

say "结果"
awk -v total="$TOTAL" -v ms="$ELAPSED_MS" '
{
  code = $1
  t = $2 * 1000            # 秒 → 毫秒
  if (code >= 200 && code < 300) ok++
  else if (code == 429) throttled++
  else if (code == 403) denied++
  else failed++
  lat[NR] = t
  sum += t
}
END {
  n = asort(lat)           # gawk 的内置排序；busybox awk 没有，见下面提示
  p = function(x) { return lat[int(n * x) < 1 ? 1 : int(n * x)] }
  printf "请求数      %d\n", total
  printf "耗时        %d ms\n", ms
  printf "吞吐        %.1f req/s\n", total * 1000 / ms
  printf "2xx         %d\n", ok
  printf "429 限流    %d\n", throttled
  printf "403 拒绝    %d\n", denied
  printf "其他失败    %d\n", failed
  printf "平均延迟    %.2f ms\n", sum / n
  printf "P50         %.2f ms\n", p(0.50)
  printf "P95         %.2f ms\n", p(0.95)
  printf "P99         %.2f ms\n", p(0.99)
  printf "MAX         %.2f ms\n", lat[n]
}
' "$WORK/raw"

cat <<'NOTE'

注：P99 用 gawk 的 asort 计算。如果上面报 "function asort never defined"，
说明系统 awk 是 busybox / mawk —— 把 awk 换成 gawk，或者用：
  sort -k2 -n raw | awk '{a[NR]=$2} END {print a[int(NR*0.99)]}'

再强调一次：这个脚本给的是「固定并发下的延迟分位」。要 QPS 上限，
用 `hey -z 60s -c 200` 或 k6 逐步加压，看错误率从哪里开始抬头。
NOTE
