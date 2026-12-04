#!/bin/bash
# 剪贴板（文字/富文本/图片/文件）双向同步端到端测试：Xvfb 作被控端桌面，浏览器里粘贴，再用 cliptool 读写被控端 X11 剪贴板。
# 用法：scripts/e2e/clip.sh（先 cd agent && cargo build；需要 Xvfb；cliptool 是一个用 arboard 读写剪贴板的小程序，
# 首次运行时编译到 $CLIPTOOL_DIR，默认 /tmp/rdesk-cliptool）
set -u
R=$(cd "$(dirname "$0")/../.." && pwd); T=$(mktemp -d); P=${PORT:-18083}; D=${XDISPLAY:-:96}
CT=${CLIPTOOL_DIR:-/tmp/rdesk-cliptool}
if [ ! -x "$CT/target/debug/cliptool" ]; then
  mkdir -p "$CT/src" && cp "$R/scripts/e2e/cliptool.rs" "$CT/src/main.rs"
  printf '[package]\nname = "cliptool"\nversion = "0.1.0"\nedition = "2021"\n[dependencies]\narboard = { version = "3.7", default-features = false, features = ["image-data"] }\n' > "$CT/Cargo.toml"
  (cd "$CT" && cargo build -q) || exit 1
fi
Xvfb $D -screen 0 1280x720x24 > "$T/xvfb.log" 2>&1 & X=$!
sleep 1
"$R/agent/target/debug/rdesk-agent" server -addr :$P -agent-token t -admin-pass pw -turn-port 0 -data "$T/domains.json" > "$T/server.log" 2>&1 & S=$!
sleep 1
DISPLAY=$D RDESK_STATE="$T/agent-state.json" "$R/agent/target/debug/rdesk-agent" run --server ws://127.0.0.1:$P --token t --id xvfb --name 剪贴板测试 --status-port 47813 > "$T/agent.log" 2>&1 & A=$!
sleep 2
DISPLAY=$D CLIPTOOL="$CT/target/debug/cliptool" E2E_TMP="$T" node "$R/scripts/e2e/clip.js" http://127.0.0.1:$P; rc=$?
kill $A $S $X 2>/dev/null; pkill -f "$CT/target/debug/cliptool" 2>/dev/null
[ $rc -ne 0 ] && echo "日志：$T"
exit $rc
