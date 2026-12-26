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
# 通知誰：fleet patrol notify 設的 aib:<板>:<收件人>（規則同 parse_notify）。沒寫收件人的訊息叫不醒任何
# session。有事要講才讀，最多等 20 秒；沒設、不合規則或讀不到就照舊貼 claude-code、不帶收件人，原因寫到
# stderr：寧可沒人被叫醒，也不能不貼
BOARD= TO=
if [ -s "$STATE.lines" ]; then
    WATCHER=$(python3 - <<'PY'
import re, subprocess, sys
try:
    r = subprocess.run(["claudecat", "fleet", "patrol", "notify"], stdin=subprocess.DEVNULL,
                       stdout=subprocess.PIPE, timeout=20)
    said = r.stdout.decode("utf-8", "replace") if r.returncode == 0 else ""
except (OSError, subprocess.TimeoutExpired):
    said = ""
word = r"([A-Za-z0-9._,][A-Za-z0-9._,-]{0,63})"
m = re.fullmatch(f"aib:{word}:{word}\n?", said)
if m:
    print(*m.groups())
else:
    print("patrol notify is not set or cannot be read: posted to claude-code, addressed to nobody", file=sys.stderr)
PY
    ) || WATCHER=
    if [ -n "$WATCHER" ]; then BOARD="${WATCHER% *}"; TO="${WATCHER#* }"; fi
fi
# 24 小時內講過：$1 是整個鍵
told() {
    [ -f "$STATE" ] && k="$1" awk '{ sub(/^[0-9]+ /, ""); if ($0 == ENVIRON["k"]) f=1 } END { exit !f }' "$STATE"
}
while IFS="$(printf '\t')" read -r host why text; do
    # 去重看的是整個鍵 <主機>|<原因>，子字串不算。鍵經由環境交給 awk，不用 -v：-v 會把鍵裡的反斜線
    # 當跳脫序列讀（主機名裡的控制字元在原因裡寫成 \u{3}），同一件事就會每輪重講
    if told "$host|$why"; then continue; fi
    # 沒帶收件人的貼文另記一種鍵（`-|` 開頭）：之後寄得到收件人時，同一件事還要寄給他一次。帶收件人的
    # 貼不出去（例如板不收這個名字）也照舊貼一則不帶的
    if [ -n "$TO" ] && llm4cc board post "$BOARD" "$text" --to "$TO"; then
        echo "$now $host|$why" >> "$STATE"
    elif ! told "-|$host|$why"; then
        llm4cc board post claude-code "$text"
        echo "$now -|$host|$why" >> "$STATE"
    fi
done < "$STATE.lines"
rm -f "$STATE.lines"
