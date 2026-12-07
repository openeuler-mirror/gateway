#!/usr/bin/env bash
#
# 开启/关闭某个 deployment —— 走 debug 构建专用测试端点
# PUT /admin/deployments/{deployment_id}/enabled（release 网关无此路由，返回 404）
#
# 用法：
#   ./scripts/set_deployment_enabled.sh <master_key> <deployment_id> <0|1> [网关地址]
#
# 参数：
#   $1  master_key    必填，config.yaml 里的 master_key
#   $2  deployment_id 必填
#   $3  0|1           必填，0=disable，1=enable
#   $4  网关地址       可选，默认 http://localhost:8080
#
# 退出码：0 成功 | 1 参数错误 | 2 请求失败 | 3 接口返回错误
#
# 示例：
#   ./scripts/set_deployment_enabled.sh sk-xxx worker-a 0
#   ./scripts/set_deployment_enabled.sh sk-xxx worker-a 1 http://1.2.3.4:4001

set -uo pipefail

if [[ $# -lt 3 ]]; then
  echo "用法: $0 <master_key> <deployment_id> <0|1> [网关地址]" >&2
  exit 1
fi

MASTER_KEY="$1"
DEPLOYMENT_ID="$2"
FLAG="$3"
GATEWAY="${4:-http://localhost:8080}"

if [[ "$FLAG" != "0" && "$FLAG" != "1" ]]; then
  echo "错误: 第三个参数必须是 0(disable) 或 1(enable)，收到: $FLAG" >&2
  exit 1
fi

command -v curl >/dev/null || { echo "错误: 缺少 curl" >&2; exit 1; }

if [[ "$FLAG" == "1" ]]; then
  ENABLED=true
  ACTION="enable"
else
  ENABLED=false
  ACTION="disable"
fi

RESP_FILE="$(mktemp)"
trap 'rm -f "$RESP_FILE"' EXIT

HTTP_CODE=$(curl -sS -o "$RESP_FILE" -w '%{http_code}' \
  -X PUT "$GATEWAY/admin/deployments/$DEPLOYMENT_ID/enabled" \
  -H "Authorization: Bearer $MASTER_KEY" \
  -H "Content-Type: application/json" \
  -d "{\"enabled\":$ENABLED}" 2>&1)
CURL_RC=$?

if [[ $CURL_RC -ne 0 ]]; then
  echo "错误: 请求失败（网关不通？${GATEWAY}）" >&2
  echo "$HTTP_CODE" >&2
  exit 2
fi

RESP=$(cat "$RESP_FILE")

case "$HTTP_CODE" in
  200)
    MODELS=$(echo "$RESP" | sed -n 's/.*"models"[[:space:]]*:[[:space:]]*\[\([^]]*\)\].*/\1/p' | tr -d '"' | tr ',' ' ')
    echo "✓ $ACTION $DEPLOYMENT_ID（model: ${MODELS:-?}）"
    echo "$RESP"
    exit 0
    ;;
  401)
    echo "错误: 认证失败（master_key 不对）" >&2
    exit 3
    ;;
  404)
    echo "错误: 404 —— 网关是 release 构建（该端点仅 debug 构建存在），或 deployment_id/路径不对" >&2
    exit 3
    ;;
  *)
    echo "错误: 接口返回 HTTP $HTTP_CODE" >&2
    echo "响应: $RESP" >&2
    exit 3
    ;;
esac
