#!/bin/bash
# 停止 CodeBuddy 网关
set -u
DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PORT="$(node -e "console.log(require('$DIR/config.json').port||8327)" 2>/dev/null || echo 8327)"

PIDS="$(lsof -nP -iTCP:"$PORT" -sTCP:LISTEN -t 2>/dev/null)"
if [ -z "$PIDS" ]; then
  echo "端口 $PORT 没有在跑的服务"
  exit 0
fi
for pid in $PIDS; do
  kill "$pid" 2>/dev/null && echo "已停止 PID $pid"
done
sleep 1
lsof -nP -iTCP:"$PORT" -sTCP:LISTEN >/dev/null 2>&1 && echo "警告：端口仍被占用" || echo "端口 $PORT 已释放"
