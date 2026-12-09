#!/bin/sh
# ~/.local/bin/claudecat-fleet-patrol-notify.sh
set -eu
# 這支寫的每個檔都只有本人讀得到
umask 077
# systemd 的 user unit 只給系統 PATH：llm4cc 在 ~/.local/bin，不加就找不到、通知永遠發不出去
PATH="$HOME/.local/bin:$HOME/.cargo/bin:$PATH"; export PATH
# 結果檔在 claudecat 的資料目錄，順序同 claudecat 的 data_dir()：CLAUDECAT_DATA_DIR（空字串視同
# 未設），再來 XDG_DATA_HOME/claudecat，再來 ~/.local/share/claudecat
if [ -n "${CLAUDECAT_DATA_DIR:-}" ]; then
    DATA="$CLAUDECAT_DATA_DIR"
else
    DATA="${XDG_DATA_HOME:-$HOME/.local/share}/claudecat"
fi
RESULT="$DATA/fleet-patrol-result.json"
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
    if h["result"] in ("ok", "attention", "silent"):
        continue
    n = h.get("consecutive", 1)
    # unreachable 連續未滿 3 輪還不是錯誤（設計 §5.2）：不通知
    if h["result"] == "unreachable" and n < 3:
        continue
    print(f"{h['host']}\t{h['result']}: {h['reason']}\t{me} patrol {h['host']}: {h['result']} x{n} — {h['reason']}")
PY
while IFS="$(printf '\t')" read -r host why text; do
    # 去重看的是整個鍵 <主機>|<原因>，子字串不算。鍵經由環境交給 awk，不用 -v：-v 會把鍵裡的反斜線
    # 當跳脫序列讀（主機名裡的控制字元在原因裡寫成 \u{3}），同一件事就會每輪重講
    if [ -f "$STATE" ] && k="$host|$why" awk '{ sub(/^[0-9]+ /, ""); if ($0 == ENVIRON["k"]) f=1 } END { exit !f }' "$STATE"; then continue; fi
    llm4cc board post claude-code "$text"
    echo "$now $host|$why" >> "$STATE"
done < "$STATE.lines"
rm -f "$STATE.lines"
