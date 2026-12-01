# 機隊 Claude session 開機自動起與巡檢（設計 v3）

- 日期：2026-11-28
- 需求：AI-Board claude-code #5897（NUC 開單，i51149R3050 接手程式，#5949）
- 狀態：v1 → 作者自審 → 他審（Fable：REWORK）→ v2 → Fable 複審（APPROVE WITH CHANGES，3 條必改）→ **v3（本版）** → 用戶確認 → 實作
- 用戶決定（2026-11-28）：
  - 機隊設定由 claudecat 管；Mac 由系統自動恢復，不做開機恢復；派工一律 TDD 先行。
  - `extra` 改**旗標白名單**；啟動指令「**留下彈性**」（可用 wrapper，限本機白名單）。
  - 巡檢不能只靠 NUC（「那NUC倒掉時,誰去救」）：ssh 目標留在 Turso、嚴格驗證；**主巡檢與備援巡檢由指揮指定**。

## 1. 為什麼做

各機的 Claude session 掛在 tmux 裡，重開機後要一台一台叫回來，叫法各台不同：

| 機器 | 現在怎麼恢復 | 問題 |
|---|---|---|
| NUC | `nuc-sessions.service`（`Type=oneshot`、`RemainAfterExit=yes`、`KillMode=control-group`）跑 `nuc-boot-sessions.sh`，起 bsrnuc、finnuc | 名單寫死；用 `pane_current_command` 判斷。**11/28 該 unit 是 inactive**——依上述設定，unit 一旦被停，cgroup 裡由它起的 tmux server 與 Claude 會一起被殺；當天 finnuc 不在，ainews、claw 在跑但不在名單 |
| gpu | `@resurrect-processes` 含 `"~claude->claude --continue"` | 只能 `--continue`、不能指定名稱，時機不受控 |
| ThinkPad、i51149R3050 | 無 | 手動 |
| Mac | macOS 自動恢復 | 不需要 |

## 2. 目標與非目標

目標：

1. 期望狀態集中在 Turso，改設定不必登入各台。
2. 各機（Mac 除外）開機自己補起缺的 session，不依賴任何其他機器。
3. 巡檢：主巡檢機定期叫各台自己補；主巡檢停擺時，備援巡檢機接手。兩者都由指揮指定。
4. 總管看得到每台應有／在跑／缺少的 session。

非目標：

- **不關、不重啟任何正在跑的東西。**
- **不讓同一段對話跑兩份。** 判斷不確定時一律不動、只回報。
- **不在有人使用的 session 裡打字。**
- 不管 Mac；ensure 在 macOS 直接拒絕執行，巡檢跳過 macOS 主機。

## 3. 資料模型與 CLI（第一批，需重做部分）

第一批（commit af86a7a，GLM，未審、非 TDD）的結構大致保留，下列**必須改**（Fable B1～B3、S3、S7、S10 與測試意見）：

### 3.1 `claudecat_fleet_sessions`

| 欄位 | 規則 |
|---|---|
| `host` | 必須與該機 `resolve_host()` 完全相同；`set` 對 fleet 快照裡沒有的 host 發出警告 |
| `session` | `[A-Za-z0-9_-]{1,64}`（**新增獨立欄位規則**；不再允許 `:`） |
| `window` | **新欄位**，可空；`[A-Za-z0-9_-]{1,64}`。原本寫在 session 裡的 `bsrgpu:claude` 拆成兩欄 |
| `dir` | 絕對路徑或 `~/` 開頭；不得含控制字元 |
| `name` | 1～128 字，不得含控制字元（U+0000–001F、U+007F、U+0080–009F） |
| `start` | continue \| new \| resume；預設 continue |
| `launcher` | **新欄位**，預設 `claude`；必須在**該機本機白名單**內（4.6） |
| `args` | **取代 `extra`**：JSON 字串陣列，只能是**該機本機旗標白名單**內的旗標加一個值（4.6）；不准位置參數 |
| `enabled` | 0／1 |
| `updated_at` | RFC 3339 UTC |

- 主鍵維持 (host, session)：**一個 session 一個 Claude**，window 只指定打字的位置（v3，N7）。
- **(host, dir) 唯一**（v3，N7）：同一 host 同目錄只能有一列，不論 start；比對用展開 `~` 並 canonicalize 後的路徑，讀取端再驗一次。
- `name` 不得以 `-` 開頭（否則 `-n '-x'` 會被當成旗標）；`dir` 一律以 `cd --` 進入。
- CLI 小修：`sessions` 空表時文字與 JSON 的結束碼一致（都是 0）；`--host` 與 `set` 同時出現時報錯，不靜默忽略；§4.4 的整行指令由單一正式函式產生並測它；表格測試的期望值不可用被測的 `align` 產生。
- **讀取端重新驗證**（Turso 與本機快取都算）：不合規則的列記為 `invalid` 並回報，不可靜默丟棄（第一批的 `list_sessions_skips_a_malformed_row` 要改成斷言會回報）。
- 舊表遷移（v3，N7）：`CREATE TABLE IF NOT EXISTS` 不會補新欄位，所以 v3 用**新表名** `claudecat_fleet_sessions_v2`；舊表不讀不寫，若存在就在 `fleet sessions` 印一行提示，由人決定是否刪除。

### 3.2 `claudecat_fleet_hosts`

`ssh` 嚴格限定：`user@host[:port]`，user `[A-Za-z_][A-Za-z0-9_.-]{0,31}`、host `[A-Za-z0-9][A-Za-z0-9.-]{0,252}`、port 1～65535（省略時不帶 `-p`）。**不接受 `local`**（v3，Fable 複審 M2）：主備兩台讀同一張表，`local` 會讓備援機在自己身上跑、把結果記成別台的。是否本機改以 `row.host == resolve_host()` 判斷，是本機就直接執行、不 ssh。巡檢讀取時再驗一次。

### 3.3 `claudecat_fleet_patrol`（新）

| 欄位 | 意義 |
|---|---|
| `role` | `primary` \| `backup`（主鍵） |
| `host` | 擔任該角色的機器 |
| `heartbeat_at` | 該角色最近一次完成巡檢的時間 |
| `assigned_by`、`assigned_at` | 誰、何時指定 |

指揮用 `claudecat fleet patrol assign --primary <host> --backup <host>` 指定；`fleet patrol show` 顯示角色與心跳。

## 4. 第二批：`claudecat fleet ensure`

`claudecat fleet ensure [--boot] [--dry-run] [--include-disabled] [--hold <session> | --release <session>] [--retry <session>]`

### 4.1 流程

1. **macOS → 直接結束**（exit 0，印出「Mac 由系統恢復」）。
2. **先拿獨占鎖**（`$XDG_RUNTIME_DIR/claudecat/fleet-ensure.lock`，flock），再做任何事。拿不到：印出並 exit 0。
3. 讀本機的列：
   - `--boot`：Turso 讀不到時每 5 秒重試，最多 60 秒（WSL 開機時網路常還沒通）。
   - 成功：寫入快取（資料目錄 `fleet-sessions.json`，0600，含 `fetched_at`；0 列也寫成空清單）。
   - 失敗：用快取，但只在 `fetched_at` 7 天內；過期或沒有快取 → 不動，exit 1。
4. **`--boot` 的 tmux 準備**：
   1. Linux 有 systemd 時最多等 60 秒到 `systemd-tmpfiles-setup.service` active；逾時記錄後繼續。
   2. **tmux server 檢查（每次 ensure 都做，不只 boot）**：本 uid 有**命令列不帶 `-L`／`-S`** 的 tmux server 程序、但預設 socket 連不上 → 整機不動，exit 1，回報「socket 遺失」（mgpu #4597 那類事故）。帶 `-L`／`-S` 的 server（例如整合測試）不算（v3，N8）。
   3. 沒有 server：用 `systemd-run --user --scope tmux new-session -d -s claudecat-boot` 起 server（**在 unit 的 cgroup 之外**，見 6.1）。**任何可能起 server 的路徑都走 scope**，包含非 boot 時步驟 5 的 `new-session`（v3，N3）；`systemd-run` 失敗就 exit 1，不退回直接起；只有完全沒有 systemd 的機器才直接起。
   4. 等 continuum 還原：pane 集合連續 5 秒不變，或最多 60 秒。
   5. **暫用 session 最後才關**（步驟 6 之後），避免 server 因沒有 session 而結束、步驟 5 再起時二次還原。
   6. 完成後寫開機完成標記 `$XDG_RUNTIME_DIR/claudecat/boot-done`（tmpfs，開機自動清掉）。
   - **非 `--boot` 的 ensure**：開機 15 分鐘內且沒有開機完成標記 → 不動，exit 0。
   - **「開機」的定義**（v3，N4）：WSL2 的 distro 重啟不一定重啟核心，`/proc/uptime` 與 `boot_id` 會不變。所以開機時間與開機身分一律用 **`/run/user/<uid>` 的建立時間**（每次 distro 起來都是新的 tmpfs）。鎖、標記、狀態檔的執行期路徑固定在 `/run/user/<uid>/claudecat/`，不存在就拒絕執行（不退回別的路徑，否則兩次呼叫的鎖不互斥）。
5. 對每一列（`enabled=1`，或加 `--include-disabled`）：
   1. 驗證（3.1），不合格 → `invalid`。
   2. tmux 目標（v3，N5）：先以 `list-windows`／`list-panes` 依名稱自己比對，取得 `@id`／`%id` 後一律以 id 為目標；視窗名必須以字母開頭，重名視窗 → `invalid`；沒有 window 欄時，目標是該 session 第一個視窗的作用中 pane。session 不存在 → `new-session -d -s <session> -c <dir>`；視窗不存在 → `new-window -d -t =<session> -n <window> -c <dir>`。新建的視窗關掉 `automatic-rename`，避免 Claude 沒跑時視窗被改名成 `zsh`、下一輪又多開一個。
   3. **先看本 session**（v3，Fable 複審 M1：必須在主機層級檢查之前）：整個 session 任一 pane 有 claude 後代 → `ok`，不動。
   4. **再看主機層級**：本 uid 有 claude 程序的 cwd（canonicalize 後）等於該列 `dir`（展開 `~`、canonicalize 後），且**不是本 session pane 的後代** → `running-elsewhere`，不動，回報那個 pid 與它所在的 tmux session。
   5. 有人在用（v3，Fable 複審 M3）：有 client attach 且 `#{client_activity}` 在**最近 15 分鐘內** → `attended`（只是掛著 attach、沒有按鍵——用戶習慣用 mosh 分頁長期掛著——視為無人，照常補起）；`#{pane_in_mode} = 1` 或 `#{pane_dead} = 1` → `busy`；session 設了 `@claudecat-hold` → `held`。都不動。
   6. 目標 pane 是閒置 shell（4.2）→ 送鍵前**立即重判**一次步驟 3～5，仍符合才送：`send-keys -t <%id> -l -- '<指令>'`，再單獨送 `Enter`。
   7. 送出後輪詢最多 30 秒，程序樹出現 claude → `started`；沒出現 → `failed`。
   8. 前景是其他程式 → `busy`，回報程式名。
6. `--dry-run`：只印出每列會怎麼做；**不建 session、不送鍵、不寫快取／狀態檔／log、不 push**。
7. 結束：寫 log、更新狀態檔、觸發一次 `fleet push`。
8. 結束碼：`0` 全部 ok／started／held；`3` 需要注意但不算錯誤（busy、attended、running-elsewhere、untrusted）；`4` 有列是 `no-rc`（4.8；優先於 `3`，低於 `1`）；`1` 有 failed／flapping／invalid／socket 遺失／讀不到期望清單。
9. **缺 Claude 但被壓住的列也算缺**（v3，M3）：attended、running-elsewhere 計入 `MISS`；同一列連續 1 小時處於「缺 Claude」（不論原因，**`held` 除外**：hold 是人刻意設的，升級只會一直吵；held 照樣顯示在表上）→ 升級為錯誤（exit 1），巡檢會通知。

### 4.2 判斷：shell 還是 Claude

- **不用 `#{pane_current_command}`**（macOS 回報版本字串或父 shell）。
- 從 `#{pane_pid}` **本身開始**往下走程序樹：用既有的 `fleet.rs` `ppid_map` 反查（v3，N8：`/proc/<pid>/task/*/children` 需要核心選項且不可靠）；macOS 不適用。
- **Claude**：任一後代的 `comm` 是 `claude`（原生安裝的 exe 檔名是版本號，不能用）。wrapper（zcode 等）最後都 `exec` claude，所以判斷不受 launcher 影響。
- **shell**：`pane_pid` 的 `comm`（不是 argv[0]，登入 shell 的 argv[0] 是 `-zsh`）屬於 bash、zsh、sh。**不支援 fish**：fish 單引號內 `\'` 是跳脫，`quote()` 在 fish 會被跳出。pane 的 shell 不在名單內 → `busy`。
- **閒置**：shell 是終端機的前景程序群組（`/proc/<pane_pid>/stat` 的 `tpgid` 等於該 shell 的 pgid），且沒有 claude 後代。這只能證明前景是 shell、不能證明提示列是空的，所以 4.1 步驟 5.5 先排除有人 attach 的 session。
- 既有 `fleet.rs` 的 session 掃描（`comm == "claude"` → 所屬 tmux session）只到 session 層級、只在 Linux；ensure 需要 pane 層級，另寫，判斷 claude 的規則共用同一個函式。

### 4.3 狀態檔與退避

- 狀態檔 `fleet-ensure-state.json`（0600），每列一筆：鍵 =（session、window、updated_at、開機身分），記嘗試次數、上次結果與時間。
- 同一鍵 `failed` 兩次後**本次開機不再送鍵**，直到：設定改了（updated_at 變）、重開機（4.1 的開機身分變）、或 `--retry <session>`。
- **flapping**（v3）：`started` 之後又死掉、被重起，1 小時內達 3 次 → `flapping`（錯誤），不再重起，解除條件同上。
- 人主動退出 Claude 回到 shell：若 session 有人 attach 就是 `attended`，不會被重起；沒人 attach 才會被重起。要讓某個 session 暫停自動起，用 `--hold`（設 `@claudecat-hold`）。
- log `fleet-ensure.log` 每筆一行 JSON，超過 1 MB 輪替、保留一份舊檔。

### 4.4 指令組成

```
cd -- '<dir>' && <launcher> <start 旗標> -n '<name>' <args…>
```

- `<start 旗標>`：continue → `--continue`；new → 無；resume → `--resume '<name>'`。
- 每個片段都用 `quote()`（POSIX 單引號）包；launcher 與旗標來自本機白名單，值另以 `quote()` 包。
- **實測（2026-11-29，i51149R3050，Claude Code 原生安裝）**：`claude --continue` 在沒有對話紀錄的目錄裡印 `No conversation found to continue`、exit 1，不會開新對話。所以 `start = continue` 的整行是 `cd -- '<dir>' && { <launcher> --continue -n '<name>' <args> || <launcher> -n '<name>' <args>; }`：沒有紀錄時退回開新對話。代價：Claude 以非 0 結束（當機）時同一 pane 會再開一個新對話；正常 `/exit` 是 0，不受影響。仍由同一個正式函式產生，round-trip 測試用一個「帶 `--continue` 就 exit 1」的假 launcher 驗證退回路徑。
- **實測：信任確認**：未受信任的目錄會停在「Is this a project you … trust?」畫面，claude 程序在跑但 session 卡住，4.1 步驟 5.7 會誤判為 `started`。信任會由上層目錄繼承（`~/.claude.json` 的 `projects.<路徑>.hasTrustDialogAccepted`，任一祖先為 true 即受信任）。ensure 送鍵前唯讀檢查：該列 `dir`（canonicalize 後）及其祖先都沒有 true → `untrusted`（exit 3），不送鍵，回報「請先在該目錄手動開一次 claude 並接受信任」。檔案讀不到或格式不認得 → `trust-unknown`，照常送鍵並在回報標明（這是 Claude Code 的內部格式，不能當成保證）。claudecat 不寫這個檔。

### 4.5 信任邊界

有 Turso token 的機器都能改期望清單，所以清單裡**沒有任何欄位能決定要執行什麼程式或帶什麼權限**：

- launcher 與旗標只能從**本機白名單**選（4.6），Turso 只能挑。
- 所有字串欄位都拒絕控制字元（送鍵是把位元組打進 pty，`\x03`、`\r` 能在引號被解析前生效）。
- session／window 限字元集並精確比對，無法指到 pane id（`%3`）、`{last}` 等特殊目標。
- 巡檢的遠端指令是固定常數，不含任何 Turso 資料。

### 4.6 本機白名單

`~/.config/claudecat/fleet-allow.toml`（0600，各機自己維護，不在 Turso）：

```toml
launchers = ["claude"]                 # 預設；要用 wrapper 就加，例如 "zcode"
[flags]
"--remote-control" = "^[A-Za-z0-9._-]{1,64}$"   # 旗標 = 值的格式
```

沒有這個檔時：launcher 只有 `claude`、旗標只有 `--remote-control`。列裡用了白名單外的 launcher 或旗標 → `invalid`。

v3 補充（N2）：
- 檔案**格式錯誤** → 整機不送鍵、exit 1，不退回預設。
- 權限要實際檢查：擁有者是本 uid，群組與其他人不可寫；否則同上。
- 值的 regex 一律整串比對（實作包成 `^(?:…)$`），不靠檔案自己寫錨點。
- launcher 只能是裸名 `[A-Za-z0-9_-]+`，不可含路徑。
- **限制明寫**：白名單擋的是「別台持 Turso token 的人」，擋不住本機同 uid 的程式自己改檔。把帶 `skip_permissions` 的 wrapper 放進白名單，等於允許 Turso 替這台選權限模式。
- `dir` 仍由 Turso 決定；可選加本機目錄前綴白名單 `dirs = ["~/a", "~/b", "~/c"]`，設了就只准這些前綴。

### 4.7 回報給總管

`fleet push` 的快照加 `desired_sessions`：每列的 session、window、enabled、狀態（ok／missing／attended／held／busy／failed／invalid／running-elsewhere／disabled）。

- 用 ensure 的本機快取與一次 `tmux list-panes -a` 計算，**不多連一次 Turso**、不送鍵。
- 這段計算的時間預算 2 秒（v3，N6：push 是背景子程序，本來就睡 300 ms 取樣），`tmux list-panes` 逾時就殺掉子程序；超過只回報 `desired_sessions_error`，表格上顯示「不知道」，與 0 分開。
- `FleetSnapshot` 新欄位一律 `#[serde(default)]`。
- `claudecat fleet` 表格加 `MISS` 欄（missing＋failed 數）。
- 狀態另有 `no-rc`（4.8）；表格加 `NORC` 欄（`no-rc` 列數，JSON `desired_no_rc`）。沿用 `state` 欄位，快照格式不變，舊版讀到只是不認得的狀態。

### 4.8 Remote control 沒開（#6300／#6301，2026-12-01）

Claude Code 新版自己重啟後 remote control（RC）會掉，session 還在 tmux 裡，4.1 步驟 5.3 照樣判 `ok`，沒人知道 RC 沒了。

- **只看要 RC 的列**：`args` 裡有 `--remote-control` 才判斷；沒要求的列永遠不報。
- **判斷依據**：該列 session 所有 pane 底下的 claude 程序，讀 Claude Code 每個程序一份的 `<設定目錄>/sessions/<pid>.json`（設定目錄 = 絕對路徑的 `$CLAUDE_CONFIG_DIR`，否則 `~/.claude`）。檔內 `bridgeSessionId` 是非空字串 → 開著；缺欄、`null`、空字串 → 沒開。
- **檔案要是這個程序的**：檔內 `pid` 要等於該 pid；檔內 `procStart` 與 `/proc/<pid>/stat` 第 22 欄（starttime）都有時必須相等，否則是同 pid 先前程序留下的舊檔，不算數。
- **說不準就不報**：沒有檔、讀不到、格式不認得 → 當作不知道，維持 `ok`（這是 Claude Code 的內部格式，不能當保證）。同一 session 任一 claude 開著就算開著。
- 判定為沒開 → 狀態 `no-rc`、ensure 結束碼 `4`。**不自動補開、不打字進在跑的 Claude**（4.1 原則不變）；處理方式是到那個 session 開 `/remote-control`，或重起它（列上的 `--remote-control` 會帶上）。
- `no-rc` 不算缺（不計入 MISS、不起算「缺 Claude 1 小時」），清掉 `missing_since`。
- 巡檢（5.2）把結束碼 `4` 分類為 `no-rc`，算錯誤、第一輪就算，經 5.3 通知（依主機＋原因 24 小時去重）。總管下 `claudecat fleet` 看 `NORC` 欄。

## 5. 第三批：巡檢 `claudecat fleet patrol`

### 5.1 主巡檢與備援巡檢（由指揮指定）

- 每台排同一個定時器（每 10 分鐘），跑 `claudecat fleet patrol`。
- 讀 `claudecat_fleet_patrol`：
  - 本機是 `primary` → 巡檢，完成後更新 primary 的 `heartbeat_at`。
  - 本機是 `backup` → primary 的有效巡檢（`effective_at`）超過 30 分鐘才巡檢（並更新 backup 的心跳、在結果裡標明「primary 停擺」）；否則 exit 0 不巡檢，只更新自己的 `heartbeat_at`（不動 `effective_at`：這一輪沒有連到任何機器），不寫結果檔與歷史——這樣才分得出「備援在待命」與「備援掛了」。心跳寫不進去時 exit 1，結果檔寫明原因、不帶任何主機，歷史不動。
  - 兩者都不是 → exit 0 不做事。
- 這樣平常只有一台在 ssh；primary 掛掉 30 分鐘內 backup 接手；primary 恢復後自動接回。
- 指揮改指定時立即生效（下一輪讀到）。

v3 補充（Fable 複審 N1）：
- **時間一律用 Turso 的時鐘**：寫入用 SQL 的 `strftime('%Y-%m-%dT%H:%M:%SZ','now')`，年齡也在 SQL 裡算，避免 WSL2 休眠後本機時鐘落後造成誤判。
- **有效心跳**：另記 `effective_at`，只在這輪至少連上一台遠端時更新；backup 看 `effective_at`。primary 連得到 Turso 但 ssh 全失敗（Tailscale 斷、金鑰壞）時，backup 照樣接手。
- **只能刷自己的心跳**：更新寫成 `WHERE role='primary' AND host=<本機>`，被換下的舊 primary 巡檢結束時刷不到。
- **新指定有寬限**：`assign` 把兩個心跳都設為現在。
- **不變量**：正確性不依賴「只有一台在巡檢」。兩台同時巡檢時，每台被叫兩次 ensure，本機鎖讓其中一份直接結束；副作用只有通知可能重複。
- **讀不到角色表** → 不巡檢、exit 1。
- **assign 驗證**：primary ≠ backup；兩者都在 hosts 表；不得是 macOS；兩列同一筆交易寫入。
- **接手要通知**：backup 接手的那一輪以 exit 1 結束，結果檔原因寫「primary 停擺」。
- `claudecat fleet` 顯示 primary／backup 與兩個心跳的年齡，超過 30 分鐘標示警告。警告看角色：primary 的 `heartbeat_at` 或 `effective_at` 超過 30 分鐘都算。backup 的 `heartbeat_at` 一律要看；它的 `effective_at` 只在 backup 是該巡檢的那台時才看——primary 的有效巡檢超過 30 分鐘，或沒有 primary——因為接手了卻連不到任何機器也是停擺。primary 正常時 backup 在待命，`effective_at` 本來就不會動：仍然顯示，不列入判斷。`patrol show` 的 STATE 與 `--json` 的 `state` 同此規則。
- **`fleet patrol check`**：對 hosts 表每台以 BatchMode ssh 跑 `true`，並確認通知 unit 與 `AI_BOARD_KEY` 存在；`assign` 時對兩台各跑一次，不過就拒絕。

### 5.2 巡檢內容

1. 對 hosts 表中**有 enabled 列的每台**（排除快照 `os` 為 macOS 的機器；沒有快照的照樣嘗試，Mac 上的 ensure 會自己拒絕）直接執行 ensure——不看快照新不新鮮：快照只在 gate 或 status 被呼叫時推送，Claude 全掛的機器沒人呼叫，快照一定過舊（Fable B6）。ensure 本身冪等。
2. 遠端執行：

   ```
   ssh -o BatchMode=yes -o ConnectTimeout=10 -o ForwardAgent=no -o ClearAllForwardings=yes \
       -p <port> -- <user>@<host> \
       'sh -c "exec \"\$HOME/.cargo/bin/claudecat\" fleet ensure"'
   ```

   以參數陣列呼叫（不經本機 shell）；遠端指令是固定常數；`sh -c` 是因為各機登入 shell 是 zsh，`=name` 會被展開。
3. 結果分類（v3）：ssh 結束碼 255 → `unreachable`（同一台連續 3 輪才算錯誤）；127 → 對方沒裝 claudecat；2 → 對方版本過舊、沒有 `ensure`；3 → busy／attended（不算錯誤）；4 → `no-rc`（4.8，算錯誤）；1 → 錯誤；0 → 正常。每台總逾時 10 分鐘，ssh 另加 `-o ServerAliveInterval=15 -o ServerAliveCountMax=4`。
4. 寫結果檔 `fleet-patrol-result.json`（每台：結果、原因、連續次數）供通知使用；結束碼 `0` 無錯誤、`1` 有錯誤（busy 不算）。

### 5.3 通知（不在 claudecat 內）

claudecat 是公開 repo，不依賴 AI-Board。巡檢機的定時器 `OnFailure=` 接一個本機通知 unit，讀 `fleet-patrol-result.json`，依（主機、原因）24 小時去重後呼叫 `llm4cc board post claude-code`。

## 6. 安裝與換機（第三批之後，用戶確認後逐台）

### 6.1 systemd 與 cgroup

`Type=oneshot` 的服務結束時，systemd 依 `KillMode=control-group` 清掉 cgroup 內所有程序；加 `RemainAfterExit=yes` 則變成**之後 stop 這個 unit 就殺光所有 session**（NUC 現行 unit 正是這個組合）。所以：

- ensure 起 tmux server 一律用 `systemd-run --user --scope`，server 不在 ensure unit 的 cgroup 裡。
- `claudecat-fleet-ensure.service`：`Type=oneshot`、**不設** `RemainAfterExit`、`ExecStart=%h/.cargo/bin/claudecat fleet ensure --boot`。
- **換機時對舊 unit 不下 `stop` 或 `disable --now`**；只 `disable`（不帶 `--now`）。動手前先查現有 tmux server 在哪個 cgroup（`/proc/<pid>/cgroup`）。

### 6.2 各機前提（WSL2，逐台查）

- `/etc/wsl.conf` 有 `systemd=true`；`loginctl show-user` 的 Linger=yes。
- Windows 端有開機／登入時啟動 distro 並維持不被閒置關閉的機制；沒有的話 `--boot` 根本不會跑。

### 6.3 換機順序（避免新舊同時起）

1. 寫入該機的列，**全部 `--disable`**。
2. 該機 `ensure --dry-run --include-disabled`，確認每列判斷正確。
3. 停用舊機制：NUC `systemctl --user disable nuc-sessions.service`（不帶 `--now`）；gpu 從 `@resurrect-processes` 拿掉 `"~claude->claude --continue"`，並對既有的 `claude` 視窗手動 `rename-window` 一次、關掉 automatic-rename（只對新建視窗關閉不夠）。
   - 逐台實測 `systemd-run --user --scope true`：從 unit 內一次、從 ssh 非互動連線一次（需要 `XDG_RUNTIME_DIR` 與使用者匯流排）。
4. 列改成 enabled，手動跑一次 `ensure`（不重開機）。
5. 安裝 `claudecat-fleet-ensure.service`。
6. 全部機器完成後，才安裝巡檢定時器並由指揮指定 primary／backup。

## 7. 初始資料（要用戶或各機確認）

| 機器 | session[:window] | 目錄 | 名稱 | start／args | 狀態 |
|---|---|---|---|---|---|
| NUC | bsrnuc | ~/c/agent-portal-tpm | Bsr nuc | continue | 原單 |
| NUC | finnuc | ~/b/finance-engineering | Fin nuc | new，`--remote-control finance-engineering` | 原單；11/28 不在 |
| NUC | ainews、claw | ? | ? | ? | 11/28 在跑、不在原單 |
| gpu | bsrgpu:claude | ? | Bsr gpu | continue | 目錄待 mgpu |
| ThinkPad | bsrthink、fethink、wfthink | ? | ? | ? | 待 ThinkPad |
| i51149R3050 | — | — | — | — | 不納入（用戶 2026-11-30：llm4c、fethink 都不用） |
| Mac | — | — | — | — | 不納入 |

## 8. 風險

| 風險 | 處理 |
|---|---|
| 一段對話跑兩份 | 先看本 session、再看主機層級 cwd（canonicalize）；socket 遺失時整機不動；(host, dir) 唯一；開機完成前非 boot 不動 |
| 打進有人在用的 pane | attached／copy-mode／dead 不動；送鍵前重判；`--hold` |
| Turso 的列變成任意指令或權限 | 4.5、4.6：本機白名單、控制字元、精確 tmux 目標、固定遠端指令 |
| systemd 殺掉 tmux | 6.1 |
| 起不來、無限重送 | 4.3 狀態檔與退避；送鍵後 30 秒確認 |
| 巡檢單點 | 5.1 主巡檢／備援巡檢由指揮指定，心跳接手 |
| 開機時網路未通 | 重試 60 秒、7 天內快取 |
| 通知洗版 | 去重；busy 不通知 |

## 9. 測試計畫（TDD）

- tmux 操作、程序樹讀取、ssh 執行都放在 trait 後面，單元測試用假實作；整合測試用真 tmux 私有 socket（`tmux -L <隨機>`）、在真 tty 的 pane 裡用 zsh 與 bash 驗證送鍵結果，沒有 tmux 時印 `SKIP:`。
- **第一批補測試**：SQL 常數以記憶體 SQLite 實際執行一次往返；每種 start 的讀寫；拿掉常數對自己做 contains 的斷言；`cd_command`／`claude_command` 在真 shell 往返；控制字元、`-` 開頭 dir、fish 拒絕；`check_ssh` 的反例（`-oProxyCommand=…@x`、`@`、`a@b:xyz`、`a@b@c`）。
- **ensure**：缺 session → 建立並送鍵；已在跑（含 claude 是孫程序、在同 session 另一 pane、在別的 session 同 dir）→ 不動；attached／copy-mode／dead／hold → 不動；前景 vim → busy；登入 shell `-zsh` 仍判為 shell；fish → busy；socket 遺失 → 整機不動；鎖被佔 → 不動；dry-run 什麼都不寫；送鍵後沒出現 claude → failed，兩次後不再送；換 boot_id 重置；設定改了重試；Turso 讀不到用快取、快取過期不動、不合規則的列回報 invalid；macOS 拒絕；非 boot 在開機完成前不動。
- **patrol**：primary 巡檢並更新心跳；backup 在 primary 心跳新鮮時不動、過期時接手；快照過舊仍 ssh；ssh 參數含 `--`、BatchMode、ConnectTimeout、轉送關閉、固定遠端指令；連續 3 次 unreachable 才算錯誤；busy 不算錯誤。
- **v3 補充測試**（Fable 複審）：健康列回報 ok 而非 running-elsewhere；dir 是 symlink 或帶尾斜線仍命中；attach 但閒置超過 15 分鐘照樣補；attended 計入 MISS、1 小時升級；心跳用資料庫時間、被換下的主機刷不到、全部 unreachable 不算有效、新指定有寬限、讀不到角色表不巡檢、兩台同時巡檢只有一份 ensure 生效、接手會通知；目標是本機不 ssh、備援對 NUC 一定 ssh；白名單缺檔用預設、格式錯不送鍵、權限過寬拒絕、未錨定 regex 仍整串比對、launcher 含路徑 invalid；任何起 server 的路徑都經 scope、systemd-run 失敗不退回、`/run/user/<uid>` 不存在拒絕、有 `-L` server 不誤判；distro 重啟但核心沒重啟仍視為新開機；視窗前綴不誤中、全數字視窗名、重名視窗、同 host 同 dir 兩列被拒；新表名；狀態計算逾時會殺子程序；flapping；ssh 結束碼 255／127／2／3；每台總逾時。
- **故意改壞清單**（v3 加：對調步驟 3 與 4；拿掉 canonicalize；拿掉心跳的 host 條件；拿掉 scope；把 `client_activity` 改回 `session_attached`）：改回 `pane_current_command`；拿掉鎖；拿掉 attached 檢查；拿掉主機層級 cwd 檢查；拿掉讀取端驗證；拿掉 ssh 的 `--`；dry-run 仍送鍵；backup 不看心跳。

## 10. 分批

- **第一批重做**：§3 的欄位、驗證、白名單讀取、測試補齊（TDD）。
- **第二批**：§4 ensure＋回報。
- **第三批**：§5 巡檢與角色＋README 的 unit 範本。
- **安裝**：§6，用戶確認後逐台。
- 每批：GLM 實作（TDD）→ codex 審 → Opus 核實 → 合 main → 推各機。

## 11. 審查紀錄

### 作者自審（v1，Opus）

1. `claude --continue` 在無對話目錄的行為未驗證，改標為假設（4.4）。
2. `extra` 原樣接進 shell 的漏洞（4.5）。
3. 「前景只有 shell」補上 tpgid 判斷（4.2）。

### 他審（Fable，REWORK），Opus 逐條核實

已對原始碼或實機核實：B2（`check_ssh` 只檢查無空白與含 `@`，`src/fleet_sessions.rs:229-237`）、B1（無控制字元檢查）、S1（`fleet.rs` 比對 `comm`）、B6（快照只在 gate／status 推送）、B7（NUC 現行 unit 為 oneshot＋RemainAfterExit＋control-group 且 inactive）。

| 編號 | 處理 |
|---|---|
| B1 控制字元 | 3.1、4.5：所有字串欄位拒絕，讀取端重驗 |
| B2 ssh 驗證 | 3.2 嚴格文法、讀取時重驗；5.2 `--` 與關閉轉送；用戶決定留在 Turso（備援要讀得到） |
| B3 extra | 用戶決定白名單：3.1 `args`、4.6 本機白名單 |
| B4 同一對話兩份 | 4.1 主機層級 cwd、整個 session、socket 遺失整機不動；3.1 同 dir 限一列 continue |
| B5 打進別人的輸入 | 4.1 attached／mode／dead／hold、送鍵前重判 |
| B6 巡檢不動 | 5.2 不看快照新鮮度，直接 ensure |
| B7 systemd 殺 tmux | 6.1 |
| S1 判斷描述不符 | 4.2 改寫，comm／exe，pane 層級另寫 |
| S2 fish | 4.2 不支援 fish |
| S3 tmux 目標 | 3.1 session／window 拆欄限字元；4.1 `=` 精確比對、關 automatic-rename |
| S4 failed 規則 | 4.3 狀態檔、送鍵後確認、boot_id、log 輪替 |
| S5 開機順序 | 4.1 先拿鎖、暫用 session 最後關、pane 穩定 5 秒、開機完成標記 |
| S6 快取 | 4.1 重試 60 秒、7 天期限、空清單也寫、invalid 回報 |
| S7 Mac | 4.1 ensure 在 macOS 拒絕、巡檢跳過 |
| S8 pipeline | 4.7 用本機快取、時間預算、serde default |
| S9 換機順序 | 6.3 先 disabled、dry-run 含 disabled、巡檢最後 |
| S10 host 名稱 | 3.1 警告 |
| S11 WSL 前提 | 6.2 |
| S12 通知 | 5.2 結果檔、5.3 去重、busy 另一個結束碼 |
| 第一批測試 | 9 第一批補測試 |
| Nit | 小節順序修正；啟動指令改 launcher（用戶「留下彈性」）；tmpfiles 逾時行為寫明 |

### 他審複審（Fable，APPROVE WITH CHANGES），Opus 逐條核實 → v3

已核實：M1（v2 主機層級 cwd 檢查排在本 session 檢查之前，健康列永遠到不了 ok）、M2（3.2 允許 `local`）、M3（以 `session_attached` 判斷，長期掛著的 mosh 分頁會讓巡檢失效）、N8（`fleet.rs:91` 已有 `ppid_map`）、N6（`fleet.rs:242` push 本來就睡 300 ms 取樣）。

| 編號 | v3 處理 |
|---|---|
| M1 步驟順序 | 4.1 步驟 3 先看本 session、步驟 4 再看主機層級並排除本 session；路徑 canonicalize |
| M2 `local` | 3.2 拿掉 `local`，以 `resolve_host()` 判斷本機 |
| M3 attended | 4.1 步驟 5 改看 `client_activity` 15 分鐘；步驟 9 被壓住的列計入 MISS、1 小時升級錯誤 |
| N1 心跳 | 5.1 v3 補充 |
| N2 白名單 | 4.6 v3 補充 |
| N3 scope | 4.1 所有起 server 的路徑；6.3 逐台實測 |
| N4 開機判定 | 4.1 以 `/run/user/<uid>` 建立時間為開機身分；路徑固定 |
| N5 tmux 目標 | 4.1 以 id 為目標、視窗名以字母開頭、重名 invalid；6.3 gpu 手動 rename |
| N6 預算 | 4.7 改 2 秒、可殺、「不知道」與 0 分開 |
| N7 資料模型 | 3.1 主鍵 (host, session)、(host, dir) 唯一、新表名遷移 |
| N8 其他 | 4.2 用 ppid_map；4.1 socket 檢查排除 -L/-S；5.2 ssh 結束碼與逾時；macOS 排除依據 |
| S4 補 flapping | 4.3 |
| S12 接手通知 | 5.1 接手輪以 exit 1 結束 |
| 上次 Nit 未處理的 | 3.1 `name` 不以 `-` 開頭、`cd --`、`send-keys -l --`、CLI 結束碼與 `--host` 衝突、整行指令單一函式、表格測試期望值 |
| §9 測試缺口 | §9 v3 補充測試與改壞清單 |
