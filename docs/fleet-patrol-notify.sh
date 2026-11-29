#!/bin/sh
# ~/.local/bin/claudecat-fleet-patrol-notify.sh
set -eu
RESULT="${XDG_DATA_HOME:-$HOME/.local/share}/claudecat/fleet-patrol-result.json"
STATE="$HOME/.local/state/claudecat/patrol-notified"   # 一行一筆：<時間> <主機>|<原因>
mkdir -p "$(dirname "$STATE")"
now=$(date +%s)
# 只留 24 小時內通知過的
[ -f "$STATE" ] && awk -v cut=$((now - 86400)) '$1 > cut' "$STATE" > "$STATE.new" && mv "$STATE.new" "$STATE"
python3 - "$RESULT" <<'PY' > "$STATE.lines"
import json, sys
r = json.load(open(sys.argv[1]))
me = r.get("host", "?")
# 整輪的原因（備援接手、角色表讀不到）：鍵是固定的 `fleet`。不能留空或以 tab 開頭，
# `read` 會把開頭的 IFS 空白吃掉，整行就錯位
if r.get("reason"):
    print(f"fleet\t{r['reason']}\tfleet patrol on {me}: {r['reason']}")
for h in r.get("hosts", []):
    if h["result"] in ("ok", "attention"):
        continue
    n = h.get("consecutive", 1)
    # unreachable 連續未滿 3 輪還不是錯誤（設計 §5.2）：不通知
    if h["result"] == "unreachable" and n < 3:
        continue
    print(f"{h['host']}\t{h['result']}: {h['reason']}\t{me} patrol {h['host']}: {h['result']} x{n} — {h['reason']}")
PY
while IFS="$(printf '\t')" read -r host why text; do
    if grep -qF " $host|$why" "$STATE" 2>/dev/null; then continue; fi
    llm4cc board post claude-code "$text"
    echo "$now $host|$why" >> "$STATE"
done < "$STATE.lines"
rm -f "$STATE.lines"
