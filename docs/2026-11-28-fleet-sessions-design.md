# 機隊 Claude session 開機自動起與巡檢（設計 v1）

- 日期：2026-11-28
- 需求：AI-Board claude-code #5897（NUC 開單，i51149R3050 接手程式，#5949）
- 狀態：草稿 → 作者自審 → 他審（Fable）→ 用戶確認 → 實作
- 相關決定：機隊設定由 claudecat 管（用戶 11/27）；Mac 由系統自動恢復，不做開機恢復（用戶 11/28）；派工一律 TDD 先行（用戶 11/28）

## 1. 為什麼做

各機的 Claude session 掛在 tmux 裡。重開機後要有人一台一台把 session 叫回來，而且叫法各台不同：

| 機器 | 現在怎麼恢復 | 問題 |
|---|---|---|
| NUC | `nuc-sessions.service` 跑 `~/.local/bin/nuc-boot-sessions.sh`，起 bsrnuc、finnuc | 名單寫死在腳本；判斷「在跑 claude」用 `pane_current_command`；2026-11-28 實際在跑的是 ainews、bsrnuc、claw，finnuc 不在 |
| gpu | tmux-resurrect 的 `@resurrect-processes` 含 `"~claude->claude --continue"`，continuum 還原時直接起 | 只能 `--continue`、不能指定名稱；還原時機不受控 |
| ThinkPad | 無 | 手動 |
| i51149R3050 | 無 | 手動 |
| Mac | macOS 自動恢復 | 不需要（用戶 11/28） |

用戶 11/27：「好，用 claudecat」。目標是一份放在 Turso 的「應有 session」清單，各機開機時自己照清單補起，總管（NUC）定期巡檢，補不起來才通知人。

## 2. 目標與非目標

目標：

1. **期望狀態集中管理**：每台要有哪些 session、在哪個目錄、用什麼方式起 Claude，存在 Turso，改設定不必登入各台。
2. **開機自動補起**：各機（Mac 除外）開機時，照清單補起缺的 session。
3. **巡檢**：NUC 定期看各機回報，有缺就遠端叫那台補，補不起來才通知。
4. **總管看得到**：`claudecat fleet` 顯示每台應有／在跑／缺少的 session。

非目標：

- **不關、不重啟任何正在跑的東西。** 移除清單上的一列只是不再自動起；已在跑的 session 不動。
- **不在同一個 pane 起第二個 Claude。** 判斷不確定時一律不動、只回報。
- 不管 Mac 的恢復；Mac 的列只供顯示（`enabled=0`）。
- 不處理 tmux 以外的執行方式。

## 3. 第一批（已完成，待審）：期望狀態與 CLI

分支 `feat/fleet-sessions`，commit af86a7a（GLM 實作，**未審、非 TDD**；已 rebase 到 main 57ebd50 之上，284 個測試全過）。

- **Turso 表**（`claudecat_` 前綴，與 cort 共用資料庫）：
  - `claudecat_fleet_sessions(host, session, dir, name, start, extra, enabled, updated_at)`，主鍵 (host, session)。`session` 是 tmux 目標，可帶視窗（`bsrgpu:claude`）。`start` ∈ continue | new | resume，預設 continue（resume 遇到不存在的名稱會跳出選單，無人值守時卡住）。`extra` 原樣接在 claude 指令後面。
  - `claudecat_fleet_hosts(host, ssh, updated_at)`：巡檢怎麼連到那台，`local` 或 `user@addr[:port]`。
- **CLI**：`fleet sessions [--host H] [--json]`、`fleet sessions set <host> <session> --dir --name [--start] [--extra] [--disable]`、`fleet sessions rm`、`fleet hosts [set|rm]`。`.` 代表本機。
- **純函式**：`claude_command(row)`（`claude --continue -n '<name>'` 等，名稱以 POSIX 單引號包）、`cd_command(dir, home)`（展開 `~`、單引號包）。

合併前要補的（見 §8）：TDD 追認（每個測試要能被對應的改壞抓到）、codex 審、本設計的他審意見。

## 4. 第二批：`claudecat fleet ensure [--boot] [--dry-run]`

在本機執行，冪等，可以手動跑任意次。

### 4.1 流程

1. 讀 Turso 中本機（`resolve_host()`）`enabled=1` 的列。讀不到 Turso：用上次成功讀到的快取（資料目錄下的 `fleet-sessions.json`，0600），並在輸出註明；連快取都沒有就結束、回報錯誤，不猜。
2. `--boot` 才做的事（取代 NUC 腳本的開頭）：
   - Linux 且有 systemd：最多等 60 秒直到 `systemd-tmpfiles-setup.service` 為 active。原因：tmpfiles 清 `/tmp` 會刪掉先起來的 tmux socket，下一個 tmux 會另起一個 server，同一段對話跑兩份（mgpu #4597，2026-11-21）。
   - 沒有 tmux server 時，用一個暫用 session 起 server，最多等 30 秒讓 continuum 還原（清單上的 session 都出現，或時間到），然後關掉暫用 session。
3. 取得獨占鎖（資料目錄下 `fleet-ensure.lock`，flock），避免開機服務與巡檢同時跑兩份 ensure。拿不到鎖就說明並結束（exit 0：另一份正在做同一件事）。
4. 對每一列：
   1. tmux session 不存在 → `new-session -d -s <session> -c <dir>`；指定的視窗不存在 → `new-window -d -t <session> -n <window> -c <dir>`。
   2. 判斷 pane 狀態（4.2）：
      - **已在跑 Claude** → `ok`，不動。
      - **是 shell、沒有前景子程序** → 送鍵 `cd <dir> && <claude 指令>` 加 Enter（用 `send-keys -l` 送字面文字，再單獨送 Enter），記為 `started`。
      - **其他程式在前景** → 不動，記為 `busy`，回報是哪個程式。
   3. `--dry-run` 只印出會做什麼，不建 session、不送鍵。
5. 結束時：寫一行 log（資料目錄 `fleet-ensure.log`，每列一筆 JSON：時間、session、結果、原因），印出摘要，並觸發一次 `fleet push`，讓總管立刻看到新狀態。
6. 結束碼：全部 ok／started 為 0；有 `busy` 或錯誤為 1（巡檢靠這個判斷要不要通知）。

### 4.2 判斷 pane 是否在跑 Claude

**不能用 `#{pane_current_command}`。** 2026-11-28 實測：

- Linux（NUC、gpu、i51149R3050）：回報 `claude`，可用。
- macOS：ccmac、wfmac 回報版本字串 `2.1.332`；bsrmac 回報 `zsh`，但 claude 其實在跑，是 pane 的 shell → 子 shell → claude 的孫程序。

所以一律從 `#{pane_pid}` 往下走程序樹（Linux 讀 `/proc/<pid>/task/*/children` 或掃 `/proc/*/stat` 的 ppid；macOS 用既有 `host_macos.rs` 的程序清單），任何後代的 argv[0] 檔名是 `claude` 就算在跑。`claudecat fleet push` 既有的 session 掃描已經在做「claude 程序 → 所屬 tmux session」（`fleet.rs` 的 `tmux_session_for`），兩邊共用同一份判斷。

「是 shell、沒有前景子程序」：pane 的 shell（`#{pane_pid}`，檔名是 bash、zsh、sh、fish 之一）就是終端機的前景程序群組——Linux 比對 `/proc/<pane_pid>/stat` 的 `tpgid` 與該 shell 的 pgid，macOS 用 `proc_pidinfo` 取同樣兩個值——且沒有 claude 後代。前景是別的程式（vim、less、正在跑的指令）時兩者不相等。

### 4.3 起不來的保護（避免巡檢每 10 分鐘重送）

**未驗證的假設**：`claude --continue` 在沒有對話紀錄的目錄裡可能直接結束、讓 pane 回到 shell（也可能改成開新對話）。實作前先實測；下面的保護兩種情況都成立。如果只看「是 shell 就送鍵」，巡檢會每 10 分鐘重送一次，永遠起不來也沒人知道。

- ensure 在 log 記下每次 `started` 的時間。
- 下次 ensure 發現同一 session 在上次 `started` 後 10 分鐘內又是 shell：記為 `failed`（附上次送出的指令），**不再送鍵**，直到該列的 `updated_at` 變了（有人改設定）或手動 `ensure --retry <session>`。
- `failed` 算錯誤（結束碼 1）。

### 4.5 信任邊界：期望清單不能變成任意指令

ensure 會把列裡的內容打進 shell。有 Turso token 的人（各機都有）因此能決定每台開機時跑什麼。

- `dir`、`name` 已單引號包住，不會被 shell 解讀（第一批 `cd_command`、`claude_command`）。
- **`extra` 不能原樣接。** 改成：存成一串參數（JSON 陣列），每個參數只能是 `-`、`--` 開頭的選項或不含 shell 特殊字元的值（字元集 `[A-Za-z0-9._/:=@%+,-]`），送鍵時逐一單引號包。第一批目前存成單一字串，要改（§3 合併前修）。
- 指令一律以 `claude` 開頭，ensure 不提供改執行檔的欄位。
- hosts 表的 `ssh` 目標同理只接受 `user@host[:port]`（第一批的 `check_ssh` 已驗證），巡檢不經 shell 拼接，以參數陣列呼叫 ssh。

### 4.4 回報給總管

`fleet push` 的快照加上 `desired_sessions`：本機每列的 session、名稱、enabled、狀態（ok／missing／busy／failed／disabled），由與 ensure 相同的判斷計算（不送鍵）。`claudecat fleet` 的表格加一欄 `MISS`（缺少數），`fleet --json` 帶完整清單。

push 本來就會連 Turso；期望狀態在同一個 pipeline 請求裡一起讀，不多一次連線。

## 5. 第三批：`claudecat fleet patrol`（NUC 用）

1. 讀所有機器的快照與 hosts 表。
2. 對每台：快照新鮮（未過 IDLE 門檻）且 `MISS > 0`，或狀態有 `failed`／`busy` → 處理；快照過舊（機器可能關機）→ 不 ssh，只在輸出列出。
3. 處理方式：`local` 直接跑 `claudecat fleet ensure`；其他用 `ssh -o BatchMode=yes -o ConnectTimeout=10 <user@addr> -p <port> 'sh -c "$HOME/.cargo/bin/claudecat fleet ensure"'`。透過 `sh -c` 是因為各機登入 shell 是 zsh，`=name` 會被 zsh 展開成指令路徑（2026-11-28 在 Mac 踩到）。
4. 結束碼：所有處理成功為 0，否則 1，並印出每台的結果。
5. **通知不寫進 claudecat。** claudecat 是公開 repo，不依賴 AI-Board。NUC 的 systemd timer 用 `OnFailure=` 接一個本機的通知 unit，由它呼叫 `llm4cc board post claude-code`；同一個失敗原因 24 小時內只貼一次（通知 unit 自己記錄）。

## 6. 安裝（第三批之後、用戶確認後逐台做）

claudecat 不內建安裝排程（2026-11-20 拿掉 `install-cron` 的同一原則）；README 給出 unit 範本，由 agent 照用戶指示逐台安裝。

- **各機（Linux）**：`~/.config/systemd/user/claudecat-fleet-ensure.service`（Type=oneshot，`ExecStart=%h/.cargo/bin/claudecat fleet ensure --boot`），`systemctl --user enable`；需要 `loginctl enable-linger`（NUC 已有）。
- **NUC**：另加 `claudecat-fleet-patrol.service`＋`.timer`（每 10 分鐘），`OnFailure=claudecat-fleet-notify.service`。
- **換掉舊機制，順序固定**（避免新舊同時起、一段對話跑兩份）：
  1. 寫入該機的期望清單 → `ensure --dry-run` 確認判斷正確。
  2. 停用舊機制：NUC `systemctl --user disable nuc-sessions.service`；gpu 從 `@resurrect-processes` 拿掉 `"~claude->claude --continue"`。
  3. 啟用新 unit，手動跑一次 `ensure`（不重開機）確認。
- **Mac**：不裝。

## 7. 初始資料（要用戶或各機確認）

| 機器 | session | 目錄 | 名稱 | start | 狀態 |
|---|---|---|---|---|---|
| NUC | bsrnuc | ~/c/agent-portal-tpm | Bsr nuc | continue | 原單給定 |
| NUC | finnuc | ~/b/finance-engineering | Fin nuc | new，extra `--remote-control finance-engineering` | 原單給定；**11/28 NUC 上沒有 finnuc**，要確認還要不要 |
| NUC | ainews、claw | ? | ? | ? | **11/28 在跑但不在原單**，要確認 |
| gpu | bsrgpu:claude | ? | Bsr gpu | continue | 目錄待 mgpu 回覆 |
| ThinkPad | bsrthink、fethink、wfthink | ? | ? | ? | 待 ThinkPad 貼（原單要求） |
| i51149R3050 | llm4c、fethink | ~/.claude-code-router、~/b/finance-engineering | ? | ? | **不在原單**，要用戶決定 |
| Mac | — | — | — | — | 不納入（只可加 enabled=0 的顯示列） |

## 8. 風險

| 風險 | 處理 |
|---|---|
| 一段對話跑兩份 | 獨占鎖；程序樹判斷；舊機制先停再啟新的；tmpfiles 等待 |
| 判斷錯把別的程式當 shell 送鍵 | 只有前景程序群組全是 shell 才送；其他一律 busy |
| `--continue` 起不來、巡檢無限重送 | 4.3 的 failed 狀態 |
| Turso 斷線時開機 | 本機快取；沒快取就不動 |
| 名稱含引號、目錄含空白 | 第一批的 quote／cd_command（測試已涵蓋） |
| **Turso 的列變成任意指令執行** | 見 §4.5 |
| 巡檢 ssh 卡住 | BatchMode、ConnectTimeout、逐台逾時 |
| 通知洗版 | 通知 unit 24 小時去重 |

## 9. 測試計畫（TDD）

- tmux 操作與程序樹讀取放在 trait 後面，單元測試用假實作；另有一組整合測試用真 tmux 的私有 socket（`tmux -L <隨機>`），沒有 tmux 時印 `SKIP:`。
- 每條規則一個先紅後綠的測試：缺 session → 建立並送鍵；已在跑（含 claude 是孫程序）→ 不動；前景是 vim → busy；`--dry-run` 不送鍵；鎖被佔 → 結束碼 0 且不動；送鍵後 10 分鐘內又是 shell → failed 且不再送；設定改了 → 再試；Turso 讀不到 → 用快取；沒快取 → 不動。
- 巡檢：快照新鮮且缺 → 呼叫 ensure（假的 ssh 執行器記錄參數）；過舊 → 不 ssh；ssh 參數含 BatchMode、ConnectTimeout、sh -c。
- 故意改壞清單：拿掉程序樹判斷改回 `pane_current_command`；拿掉鎖；拿掉 failed 判斷；dry-run 仍送鍵。

## 10. 分批

- **第一批（已實作）**：補 TDD 追認與審查後合併。
- **第二批**：§4 ensure＋回報（含 §9 對應測試）。
- **第三批**：§5 巡檢＋README 的 unit 範本。
- **安裝**：§6，用戶確認後逐台。
- 每批：GLM 實作（TDD）→ codex 審 → Opus 核實 → 合 main → 推各機。

## 11. 作者自審（Opus）

對照第一批原始碼與 2026-11-28 各機實測，修進正文的三處：

1. `claude --continue` 在無對話目錄的行為沒有驗證過，原稿寫成事實；改標為假設，並註明 4.3 的保護兩種情況都成立（4.3）。
2. 原稿讓 `extra` 原樣接進 shell，有 Turso token 就能讓每台開機跑任意指令；補 4.5 信任邊界，`extra` 改成驗證過的參數陣列，第一批合併前要改。
3. 「前景只有 shell」原稿沒說怎麼判斷；補上以終端機前景程序群組（tpgid）比對（4.2）。

留給他審判斷：

- 4.3 的 10 分鐘與巡檢週期相同，是否會在「剛送鍵、Claude 還在起動」時誤判 failed。
- 開機時 continuum 還原與 ensure 的先後：還原出的 session 內容是 shell，ensure 送鍵；若某台的 `@resurrect-processes` 仍會起 claude（gpu 換機前），兩者是否可能同時起。
- 各台 WSL 是否都啟用 systemd 與 linger（NUC 已確認，其他未查）。
