# fleet coordinator：總管守則、能力檢查與未結事項追蹤（第一版設計）

日期：2026-12-14
對應 issue：#13（第一版範圍；Codex 真喚醒與 cort 租約自動同步為後續）

## 意圖與為什麼

一次跨機交接中，coordinator 租約與 fleet 旗艦都已切換，但新總管實際用 Codex、fleet 登記的卻是已停用的 Claude：巡檢收得到 Jira/AIB 更新、叫不醒當班對話，另一台的測試回報等了約 35 分鐘。接任者無從得知該看哪些來源、還欠哪些回覆、這台機器能不能持續值守。

第一版目標：接任者打一條指令就看懂「誰是總管、守則在哪、能不能叫醒、還欠什麼」。不做 Codex 真喚醒（後續依各 launcher 分別實作），不做 Jira 自動同步（由當班者用指令回報來源健康與事項）。

## 現況（盤點結論，已查證）

- 總管沒有資料模型。最接近的是 flagship：`claudecat_fleet_sessions_v2` 的 `squad` + `flagship` 欄位，partial unique index 保證一隊一旗艦（`src/fleet_sessions.rs:61`），`fleet sessions set --squad --flagship` 設定（`src/fleet_cmd.rs:1642`）。
- claudecat 程式不呼叫 cort role；租約資訊（誰、哪個 session/model）無資料來源。第一版以 flagship 列為持有人事實來源，cort 角色名僅為顯示欄位。
- 喚醒只對 Claude 有效：actual 判定只認 `comm == "claude"`（`src/fleet.rs:319`）、`can_type` 拒絕非 claude（`src/fleet_wake.rs:816`）、起始行旗標寫死 Claude 語法。登記 launcher 與實際程式無任何比對。
- AIB 已整合（`llm4cc board post/read/pending`，`notify`/`wake_on` 設定面）；Jira/acli 不存在於 repo。
- Turso 遷移慣例：`CREATE TABLE IF NOT EXISTS claudecat_...` + `pragma_table_info` 後逐欄 ALTER，全部冪等；無 schema version 機制。新表成本低。

## 決定的作法（B：全存 Turso）

守則本文、來源健康、未結事項全部存 Turso 新表，任何機器查詢同一份資料，不依賴旗艦機在線或 ssh 讀檔。守則以檔案上傳（`--file`），claudecat 計算內容 hash 作為版本；repo 裡的守則檔仍是編輯來源，上傳動作即發布並釘住版本，顯示時明示 hash 與更新時間，漂移可見。

## 資料模型（新表，皆 `claudecat_` 前綴）

### `claudecat_fleet_coordinators`（PK: squad）

| 欄位 | 說明 |
|---|---|
| `squad` | 隊名，與 sessions 表的 `squad` 對應 |
| `runbook_text` | 守則全文（上傳內容，可空） |
| `runbook_hash` | 全文 sha256 前 12 碼，版本識別 |
| `runbook_updated_at` | epoch 秒 |
| `runbook_updated_by` | 上傳的主機名 |
| `backup` | 備援通知對象，格式同 `notify`：`aib:<board>:<to>`，沿用 `parse_notify` 驗證 |
| `role` | cort 角色名（僅顯示，第一版不自動讀租約） |
| `created_at`, `updated_at` | epoch 秒 |

### `claudecat_fleet_coordinator_sources`（PK: squad, source）

| 欄位 | 說明 |
|---|---|
| `last_ok_at` | 該來源最後查詢成功時間（可空） |
| `last_error_at`, `last_error_kind` | 最後失敗時間與種類（如 `login_expired`、`unreachable`） |

查詢失敗與「零筆」必須分開呈現：只有 `last_error_at` 沒有 `last_ok_at` 的來源顯示為查詢失敗，而不是無待辦。

### `claudecat_fleet_coordinator_items`（PK: squad, source, source_ref；去重鍵）

| 欄位 | 說明 |
|---|---|
| `title` | 摘要 |
| `owner` | `"host/session"`，預設旗艦 |
| `status` | `received` → `read` → `working` → `accepted`；旁路 `waiting-evidence`（待補件） |
| `next_step` | 下一步 |
| `due_at` | 期限 epoch 秒，可空 |
| `evidence` | 驗收證據（文字），轉 `accepted` 時必填 |
| `last_seen_at` | 該來源事件最後被看到的時間 |
| `created_at`, `updated_at` | epoch 秒 |

## 指令面（`claudecat fleet coordinator ...`）

- `set --squad X [--file PATH] [--backup aib:B:T] [--role NAME]`
  至少給一個欄位更新。`--file` 讀檔、算 hash、整份取代並更新 `runbook_updated_by`（本機 hostname）。不接受空檔。
- `show --squad X [--full] [--json]`
  一次顯示：旗艦（host/session、登記 launcher、實際程式、喚醒能力）、工具登入（旗艦主機的 fleet tools row：codex/turso/wrangler 的版本與登入）、守則（hash、更新時間、更新者；`--full` 印全文）、備援、來源健康（逐來源最後成功/最後失敗）、未結事項（未 accepted 者，依 status 與 due 排序；accepted 只顯示計數）。
  旗艦不存在時明示「此隊無旗艦」並列隊員；coordinators 列不存在時守則區塊顯示「未設定」。
- `items add --squad X --source S --ref R --title T [--owner H/S] [--next T] [--due EPOCH]`
  自然鍵已存在時不新增，回報既有列（去重，不重複派工）。
- `items list --squad X [--all]`：預設隱藏 accepted。
- `items update --squad X --source S --ref R [--status S] [--next T] [--evidence T] [--due EPOCH] [--owner H/S]`
  轉 `accepted` 必須有 evidence（本次給定或既有欄位非空），否則拒絕並說明。
- `items accept ...`：`update --status accepted` 的簡寫，語意相同。
- `source set --squad X --source S (--ok | --error KIND)`
  `--ok` 更新 `last_ok_at=now` 並清除 `last_error_*`；`--error` 更新錯誤時間與種類，不動 `last_ok_at`。
- `transfer --squad X --to HOST/SESSION [--note T]`
  交接（交班步驟 3 的 claudecat 部分）：
  1. 驗證目標列存在且屬於該 squad（讀 sessions 表）。
  2. 目標列設為旗艦：先清除舊旗艦的 `flagship`、再設定目標（順序由 partial unique index 決定）；旗艦變更沿用 `upsert_session` 路徑。
  3. 未 accepted 的 items，owner 為舊旗艦者全部改派給新旗艦（`WHERE squad=? AND owner=? AND status!='accepted'`），印出改派筆數。
  4. 每一步可重跑：旗艦已是目標、owner 已改派時重跑為 no-op 並回報。此指令中途失敗最多留下「旗艦已換、items 未改派」的狀態，重跑即補完；文件與測試釘住此冪等性。

喚醒能力分類（`show` 與能力檢查共用，純函數，可單測）：

| 登記 launcher | 實際程式 | 呈現 |
|---|---|---|
| claude | claude | 可喚醒（board wake） |
| claude | codex | ⚠️ 不符：僅通知、需人工喚醒，備援 `<backup 或旗艦列 notify>` |
| codex | codex | 僅通知、需人工喚醒，備援同上 |
| 任一 | `other` / 未運行 / 資料過舊 | 尚無法確認，附 snapshot 年齡 |

實際程式來源：主機 snapshot 新增本列前景程式的 comm（Claude/Codex/其他名稱）。資料過舊時沿用主表慣例加 `*` 並附 legend。

工具登入納入檢查：旗艦的登記 launcher 若為 codex，查該主機 tools row 的 codex `logged_in`；未登入或未知時在喚醒能力區塊加警告行。資料來自既有 `fleet tools` snapshot，不新增探測。

## 非目標（第一版明確不做）

- Codex 真喚醒（打字進 codex pane）與回執：後續依 Claude/Codex 各自支援方式實作。
- 讀 `cort role who` 自動同步持有人：role 欄位僅顯示；交接以 `transfer` 指令為準。
- Jira/AIB 自動巡檢寫入：守則描述巡檢方式，健康與事項由當班者（其 patron 腳本或 agent）以 `source set` / `items` 指令回報。AIB 既有 board wake 游標不改。
- 守則從 repo 自動同步：`set --file` 是人工發布點，hash 讓漂移可見。

## 對 #13 驗收案例的對應

1. 旗艦登記 Claude、實際 Codex → `show` 的喚醒能力區塊明示不符與備援；不另啟第二總管（transfer 才換旗艦）。
2. Jira 與 GPU 回報同時抵達、處理 Jira 後 → GPU item 狀態仍在（`read` 不清除；只有 `accepted` 離開未結清單），換機後 `show` 仍列出。
3. GPU 回報 100 筆、CSV 只有標頭 → `update --status waiting-evidence --evidence <說明>` 保留該列；後續回報以 `update --evidence` 補證據後才可 `accept`。
4. 交接途中來新票 → `items add` 自然鍵去重；`transfer` 改派未結事項，重跑冪等；同一時間只有一面旗艦（unique index）。
5. Jira 登入失效、AIB 正常 → 來源健康逐來源顯示：Jira 顯示最後失敗（kind）與最後成功時間，AIB 顯示其最後成功，互不影響。

## 測試

- 新模組同檔單元測試：建表 SQL 冪等、能力分類純函數、`items` 自然鍵去重、`accepted` 無 evidence 拒絕、transfer 的 SQL 順序與改派範圍、show 的渲染（含不符警告、來源失敗分開呈現、旗艦缺席）。
- `tests/fleet_cli_test.rs` 整合：以 Sqlited stub 端到端跑 `coordinator set/show/items/transfer/source`，斷言落入真 sqlite（含旗艦唯一性經由既有 sessions 表）。
- 實際程式 comm 的捕捉以既有 fake `/proc`（`CLAUDECAT_PROC_ROOT`）或 tmux 假物件模式測，不假裝能控制真程序。

## 實作順序（給 plan 的切分建議）

1. 表與存取層（coordinators / sources / items 的 upsert/select，照 `fleet_settings` 範本）。
2. `set` / `source set` / `items add|list|update|accept`（寫入面與去重）。
3. snapshot 新增實際前景程式 comm（影響面：collect 與顯示）。
4. `show`（含能力檢查）與 `transfer`。
5. README 對應章節與測試補齊。

## 開放給 builder 的決定（不改變對外契約）

- snapshot 中實際程式的欄位命名與 JSON 形狀（沿用既有 sessions snapshot 結構）。
- hash 演算法細節（sha256 hex 前綴即可）與 `--full` 的全文上限（比照既有輸出上限慣例）。
- `show` 表格欄位順序與對齊（沿用 `align` helper 與主表慣例）。

## 實作定案（builder check，2026-12-14）

設計經一位未參與設計的 builder 檢查後，以下十點由實作者自決並釘住測試：

1. 實際程式：用既有 `ProcSnapshot::foreground_program`（該列 window 的 pane），本機分類後只存結果（claude/codex/其他 comm 名稱/None）；nvm 版 codex 的 comm 是 `node`，以 exe 路徑/cmdline 含 `@openai/codex`/`bin/codex` 認領；shell 前景記 None。macOS 無法判定記 None。分類一般化：wakeable iff actual==claude；mismatch iff 登記與實際皆已知且不同。
2. transfer 旗艦切換用手術式單欄 UPDATE（先清同隊其他列、再設目標），不走整列 upsert、不動 updated_at；目標不存在/不屬該隊/停用時拒絕且不寫入任何資料。
3. 狀態轉換 any-to-any，accepted 可明確 reopen；進入 waiting-evidence 時清 evidence，須補新 evidence 才可 accepted。
4. 重複 add 只刷新 last_seen_at 並回既有列；update/source set 不動 last_seen_at。
5. owner 預設旗艦；無旗艦且未給 owner 時拒絕；明給只驗 host/session 格式，`.` 正規化為本機名，不驗存在性。
6. transfer --note 不落欄，僅回顯。
7. 實際程式欄位只供 coordinator show，不改既有 running 語意與主表呈現；過舊沿用 report_stale 與 `*` 慣例。
8. 欄位清空用空字串（--backup "" 等）；部分更新用單句 CASE WHEN partial SQL，不做整列 read-modify-write（accepted evidence 檢查除外）。
9. 來源名與 error kind 皆自由字串；從未回報的來源不顯示。
10. show --json 為最小 script 契約：wake_capability 固定 enum（board-wake/notify-only/unknown）+ mismatch bool；runbook_text 僅 --full。
