#!/usr/bin/env bash
# 端到端冒烟：注册 → 建频道 → 发消息 → 拉历史 → 验幂等 → 验风控
#
# 前置：docker compose up -d && cargo run -p im-api
# 依赖：curl、jq
#
# 这个脚本故意不复位数据库：重复跑会得到 409（handle 已被占用），
# 那本身就是一次「唯一约束确实生效」的验证。想看干净输出就换 HANDLE。

set -euo pipefail

BASE="${BASE:-http://127.0.0.1:8080}"
HANDLE="smoke$(date +%s)"
EMAIL="${HANDLE}@example.com"
PASS="pass1234"

say() { printf '\n\033[1m== %s\033[0m\n' "$*"; }
need() { command -v "$1" >/dev/null || { echo "缺少 $1"; exit 1; }; }
need curl
need jq

say "健康检查"
curl -fsS "$BASE/v1/healthz" && echo
curl -fsS "$BASE/v1/readyz" | jq -c '{ok, db, cache, risk}'

say "注册 $HANDLE"
REG=$(curl -fsS -X POST "$BASE/v1/auth/register" \
  -H 'content-type: application/json' \
  -d "{\"handle\":\"$HANDLE\",\"email\":\"$EMAIL\",\"password\":\"$PASS\",\"display_name\":\"冒烟用户\"}")
TOKEN=$(echo "$REG" | jq -r '.token.access_token')
REFRESH=$(echo "$REG" | jq -r '.token.refresh_token')
UID=$(echo "$REG" | jq -r '.user.id')
echo "user_id=$UID"

say "建频道"
CH=$(curl -fsS -X POST "$BASE/v1/channels" \
  -H "authorization: Bearer $TOKEN" -H 'content-type: application/json' \
  -d '{"name":"smoke-room","kind":"text"}')
CID=$(echo "$CH" | jq -r '.id')
echo "channel_id=$CID"

say "发消息（带 Idempotency-Key）"
KEY=$(uuidgen 2>/dev/null || echo "11111111-2222-3333-4444-555555555555")
MSG=$(curl -fsS -X POST "$BASE/v1/channels/$CID/messages" \
  -H "authorization: Bearer $TOKEN" \
  -H 'content-type: application/json' \
  -H "Idempotency-Key: $KEY" \
  -d '{"content":{"text":"hello from smoke"}}')
SEQ1=$(echo "$MSG" | jq -r '.seq')
echo "seq=$SEQ1"

say "同一幂等键重发，应当拿到同一条"
AGAIN=$(curl -fsS -X POST "$BASE/v1/channels/$CID/messages" \
  -H "authorization: Bearer $TOKEN" \
  -H 'content-type: application/json' \
  -H "Idempotency-Key: $KEY" \
  -d '{"content":{"text":"hello from smoke"}}')
SEQ2=$(echo "$AGAIN" | jq -r '.seq')
[ "$SEQ1" = "$SEQ2" ] && echo "幂等 OK（两次都是 seq=$SEQ1）" || { echo "幂等失败：$SEQ1 != $SEQ2"; exit 1; }

say "编辑刚才那条消息"
curl -fsS -X PATCH "$BASE/v1/channels/$CID/messages/$SEQ1" \
  -H "authorization: Bearer $TOKEN" -H 'content-type: application/json' \
  -d '{"content":{"text":"edited by smoke"}}' | jq -c '{seq, content}'

say "拉历史"
curl -fsS "$BASE/v1/channels/$CID/messages?after=0&limit=10" \
  -H "authorization: Bearer $TOKEN" | jq -c '{count:(.messages|length), first:.messages[0].seq}'

say "撤回一条（作者本人）"
SEQ3=$(curl -fsS -X POST "$BASE/v1/channels/$CID/messages" \
  -H "authorization: Bearer $TOKEN" -H 'content-type: application/json' \
  -d '{"content":{"text":"to be deleted"}}' | jq -r '.seq')
curl -fsS -X DELETE "$BASE/v1/channels/$CID/messages/$SEQ3" \
  -H "authorization: Bearer $TOKEN" | jq -c .
DEL_CODE=$(curl -s -o /dev/null -w '%{http_code}' -X DELETE "$BASE/v1/channels/$CID/messages/$SEQ3" \
  -H "authorization: Bearer $TOKEN")
[ "$DEL_CODE" = "404" ] && echo "重复撤回返回 404 OK" || echo "重复撤回返回 $DEL_CODE（预期 404）"

say "刷新令牌（旧 refresh 应当立刻失效）"
curl -fsS -X POST "$BASE/v1/auth/refresh" \
  -H 'content-type: application/json' \
  -d "{\"refresh_token\":\"$REFRESH\"}" | jq -c '.token.access_token | length'
CODE=$(curl -s -o /dev/null -w '%{http_code}' -X POST "$BASE/v1/auth/refresh" \
  -H 'content-type: application/json' \
  -d "{\"refresh_token\":\"$REFRESH\"}")
[ "$CODE" = "401" ] && echo "旧 refresh 已失效 OK" || { echo "旧 refresh 仍然可用：$CODE"; exit 1; }

say "风控：10 秒内连发 12 条，应当触发 Challenge 档以上"
for i in $(seq 1 12); do
  curl -s -o /dev/null -X POST "$BASE/v1/channels/$CID/messages" \
    -H "authorization: Bearer $TOKEN" -H 'content-type: application/json' \
    -d "{\"content\":{\"text\":\"flood $i\"}}" || true
done
echo "（被拦会返回 403 risk_denied，未被拦说明阈值或 Redis 计数未生效）"

# ---------------------------------------------------------------------------
# 公会 / 角色 / 私有频道 / 权限覆盖
# ---------------------------------------------------------------------------
# 这一段验证的是「层级」：角色有 position，覆盖受层级约束，私有频道让
# `@everyone` 失效。任何一步 403 都说明提权防护比预期更严——脚本会直接
# 因为 `curl -f` 失败退出，不会静默放过。
say "建公会"
G=$(curl -fsS -X POST "$BASE/v1/guilds" \
  -H "authorization: Bearer $TOKEN" -H 'content-type: application/json' \
  -d "{\"slug\":\"smoke-$HANDLE\",\"name\":\"冒烟公会\"}")
GID=$(echo "$G" | jq -r '.id')
echo "guild_id=$GID"

say "建角色（MANAGE_MESSAGES = 4）"
ROLE=$(curl -fsS -X POST "$BASE/v1/guilds/$GID/roles" \
  -H "authorization: Bearer $TOKEN" -H 'content-type: application/json' \
  -d '{"name":"moderator","color":65280,"permissions":"4"}')
RID=$(echo "$ROLE" | jq -r '.id')
echo "role_id=$RID position=$(echo "$ROLE" | jq -r '.position')"

say "把自己设为 moderator"
curl -fsS -X PUT "$BASE/v1/guilds/$GID/members/$UID/roles" \
  -H "authorization: Bearer $TOKEN" -H 'content-type: application/json' \
  -d "{\"role_ids\":[\"$RID\"]}" | jq -c .

say "重建一个挂在公会下的公开频道"
GC=$(curl -fsS -X POST "$BASE/v1/channels" \
  -H "authorization: Bearer $TOKEN" -H 'content-type: application/json' \
  -d "{\"name\":\"general\",\"guild_id\":\"$GID\"}")
GCID=$(echo "$GC" | jq -r '.id')
echo "channel_id=$GCID is_private=$(echo "$GC" | jq -r '.is_private')"

say "建私有频道（@everyone 不打底）"
PC=$(curl -fsS -X POST "$BASE/v1/channels" \
  -H "authorization: Bearer $TOKEN" -H 'content-type: application/json' \
  -d "{\"name\":\"secret\",\"guild_id\":\"$GID\",\"is_private\":true}")
PCID=$(echo "$PC" | jq -r '.id')
echo "private_channel_id=$PCID is_private=$(echo "$PC" | jq -r '.is_private')"

say "频道覆盖：给 @everyone 角色 deny VIEW_CHANNEL"
EVERYONE=$(curl -fsS "$BASE/v1/guilds/$GID/roles" -H "authorization: Bearer $TOKEN" \
  | jq -r '.roles[] | select(.is_default) | .id')
curl -fsS -X PUT "$BASE/v1/channels/$GCID/overwrites/role/$EVERYONE" \
  -H "authorization: Bearer $TOKEN" -H 'content-type: application/json' \
  -d '{"deny":"1"}' | jq -c .
echo "（deny=1 是 VIEW_CHANNEL；会长短路，自己仍然能看到这个频道）"

say "越权探针：把角色调到比自己高，应当 403"
BAD=$(curl -s -o /dev/null -w '%{http_code}' -X PATCH "$BASE/v1/guilds/$GID/roles/$RID" \
  -H "authorization: Bearer $TOKEN" -H 'content-type: application/json' \
  -d '{"position":9999}')
[ "$BAD" = "403" ] && echo "层级校验 OK（403）" || { echo "层级校验失效：$BAD"; exit 1; }

# ---------------------------------------------------------------------------
# 搜索 / 已读回执 / 资料编辑
# ---------------------------------------------------------------------------
say "频道内搜索"
curl -fsS "$BASE/v1/channels/$CID/messages/search?q=edited" \
  -H "authorization: Bearer $TOKEN" | jq -c '{hits:(.messages|length), first:.messages[0].content.text}'

say "上报已读"
curl -fsS -X POST "$BASE/v1/channels/$CID/read" \
  -H "authorization: Bearer $TOKEN" -H 'content-type: application/json' \
  -d "{\"seq\":$SEQ1}" | jq -c .

say "改昵称"
curl -fsS -X PATCH "$BASE/v1/auth/me" \
  -H "authorization: Bearer $TOKEN" -H 'content-type: application/json' \
  -d '{"display_name":"冒烟用户（已改名）"}' | jq -c '{handle, display_name}'

# ---------------------------------------------------------------------------
# 上传预签名 / 转让 / 解散
# ---------------------------------------------------------------------------
say "上传预签名（未配置对象存储时应当 503，这是设计行为）"
UP=$(curl -s -o /dev/null -w '%{http_code}' -X POST "$BASE/v1/uploads/presign" \
  -H "authorization: Bearer $TOKEN" -H 'content-type: application/json' \
  -d '{"kind":"avatar","content_type":"image/png"}')
case "$UP" in
  200) curl -fsS -X POST "$BASE/v1/uploads/presign" \
        -H "authorization: Bearer $TOKEN" -H 'content-type: application/json' \
        -d '{"kind":"avatar","content_type":"image/png"}' \
        | jq -c '{object_key, expires_in, method}' ;;
  503) echo "503：未配置 IM_S3_*，上传功能按设计关闭" ;;
  *) echo "意外的状态码 $UP"; exit 1 ;;
esac

say "非法类型必须被拒（text/html）"
BAD_CT=$(curl -s -o /dev/null -w '%{http_code}' -X POST "$BASE/v1/uploads/presign" \
  -H "authorization: Bearer $TOKEN" -H 'content-type: application/json' \
  -d '{"kind":"file","content_type":"text/html"}')
[ "$BAD_CT" = "400" ] || [ "$BAD_CT" = "503" ] && echo "拒绝 OK（$BAD_CT）" || { echo "非法类型未被拒：$BAD_CT"; exit 1; }

say "注册第二个用户，用于转让"
H2="smoke2$(date +%s)"
REG2=$(curl -fsS -X POST "$BASE/v1/auth/register" \
  -H 'content-type: application/json' \
  -d "{\"handle\":\"$H2\",\"email\":\"$H2@example.com\",\"password\":\"$PASS\"}")
TOKEN2=$(echo "$REG2" | jq -r '.token.access_token')
UID2=$(echo "$REG2" | jq -r '.user.id')
echo "user2=$UID2"

say "把第二个人拉进群，然后转让群主"
curl -fsS -X POST "$BASE/v1/channels/$CID/members" \
  -H "authorization: Bearer $TOKEN" -H 'content-type: application/json' \
  -d "{\"user_ids\":[\"$UID2\"]}" | jq -c .
curl -fsS -X POST "$BASE/v1/channels/$CID/transfer" \
  -H "authorization: Bearer $TOKEN" -H 'content-type: application/json' \
  -d "{\"new_owner_id\":\"$UID2\"}" | jq -c '{created_by}'

say "原群主现在应当没有 MANAGE_CHANNELS（权限位里第 4 位，值 8）"
PERMS=$(curl -fsS "$BASE/v1/channels/$CID" -H "authorization: Bearer $TOKEN" | jq -r '.permissions')
if [ $(( PERMS & 8 )) -ne 0 ]; then echo "转让后原群主仍有权：$PERMS"; exit 1; fi
echo "权限位 $PERMS，已失去管理权 OK"

say "公会转让给第二个人（先入会）"
curl -fsS -X POST "$BASE/v1/guilds/$GID/join" \
  -H "authorization: Bearer $TOKEN2" -H 'content-type: application/json' -d '{}' > /dev/null
curl -fsS -X POST "$BASE/v1/guilds/$GID/transfer" \
  -H "authorization: Bearer $TOKEN" -H 'content-type: application/json' \
  -d "{\"new_owner_id\":\"$UID2\"}" | jq -c '{owner_id}'

say "解散公会（软删）"
curl -fsS -X DELETE "$BASE/v1/guilds/$GID" \
  -H "authorization: Bearer $TOKEN2" | jq -c .
GONE=$(curl -s -o /dev/null -w '%{http_code}' "$BASE/v1/guilds/$GID" \
  -H "authorization: Bearer $TOKEN2")
[ "$GONE" = "404" ] && echo "解散后查询 404 OK" || { echo "解散后仍可查：$GONE"; exit 1; }

say "冒烟完成"
