#!/bin/bash
# 启动 CodeBuddy 网关（幂等：已在跑就只报状态）
set -u
DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PORT="$(node -e "console.log(require('$DIR/config.json').port||8327)" 2>/dev/null || echo 8327)"
NODE="$(command -v node || echo /opt/homebrew/bin/node)"

if lsof -nP -iTCP:"$PORT" -sTCP:LISTEN >/dev/null 2>&1; then
  PID="$(lsof -nP -iTCP:"$PORT" -sTCP:LISTEN -t | head -1)"
  echo "已在运行：http://127.0.0.1:$PORT  (PID $PID)"
  exit 0
fi

cd "$DIR" || exit 1
nohup "$NODE" server.mjs >> "$DIR/gateway.log" 2>&1 &
sleep 2

if lsof -nP -iTCP:"$PORT" -sTCP:LISTEN >/dev/null 2>&1; then
  echo "已启动：http://127.0.0.1:$PORT"
  tail -8 "$DIR/gateway.log"
else
  echo "启动失败，日志："
  tail -20 "$DIR/gateway.log"
  exit 1
fi
