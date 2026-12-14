# Fleet Coordinator Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 第一版 fleet 總管支援：守則全文/來源健康/未結事項存 Turso，`fleet coordinator show` 一次顯示旗艦、喚醒能力、工具登入與待辦，`transfer` 一次改派交接。

**Architecture:** 新增 `src/fleet_coordinator.rs`（三張表存取 + 型別 + 能力分類純函數 + show 渲染），CLI 接在既有 `fleet_cmd.rs`/`main.rs` 模式上；snapshot 新增每列實際前景程式 comm 供能力檢查比對登記 launcher。旗艦事實來源仍是 `claudecat_fleet_sessions_v2` 的 flagship 列，coordinator 表只以 squad 為鍵補充守則/備援/角色。

**Tech Stack:** Rust、Turso HTTP pipeline（既有 `Store`）、clap、`tests/fleet_cli_test.rs` 的 Sqlited stub。

**Spec:** `docs/superpowers/specs/2026-12-14-fleet-coordinator-design.md`

## Global Constraints

- 共用 Turso 表一律 `claudecat_` 前綴；新表：`claudecat_fleet_coordinators`、`claudecat_fleet_coordinator_sources`、`claudecat_fleet_coordinator_items`。建表全部 `CREATE TABLE IF NOT EXISTS`，冪等；新欄語意見 spec 資料模型。
- item 狀態只用：`received`、`read`、`working`、`waiting-evidence`、`accepted`。轉 `accepted` 必須有非空 evidence（本次給定或既有欄位），否則拒絕並說明。
- items 自然鍵 `(squad, source, source_ref)` 去重：`add` 已存在時不新增、回報既有列。
- `backup` 格式同既有 `notify`：`aib:<board>:<to>`，沿用 `parse_notify` 驗證；格式錯拒絕寫入。
- 守則檔上限 1 MiB（1_048_576 bytes），超過拒絕；空檔拒絕。`runbook_hash` = sha256 hex 前 12 碼。
- 第一版非目標：不讀 `cort role who`（`role` 僅顯示）、不打字進 Codex pane、不自動同步 Jira/AIB。
- SQL 讀取以位置讀 cells；新表欄位順序照 spec 表格（後續加欄只能加在後段，見 `fleet_sessions.rs` 既有註解慣例）。
- owner 一律 `"host/session"` 字串，預設為該隊旗艦列。

## Review Focus

1. `transfer` 中途失敗留下「旗艦已換、items 未改派」：重跑必須冪等補完（旗艦已是目標 = no-op；owner 改派以 `WHERE owner=舊旗艦 AND status!='accepted'` 重跑安全）。Task 5 測試釘住。
2. 同一票在交接期間被重複 `add`：自然鍵 PK 擋下並回報既有列，不得出現兩列或 owner 被重置。Task 2 測試釘住。
3. 實際程式資料過舊（主機睡眠 snapshot 很舊）誤導能力判斷：`show` 必須顯示 snapshot 年齡並以主表慣例 `*` 標示「尚無法確認」，不得宣稱不符。Task 4 測試釘住。
4. coordinator 列與旗艦列不一致的組合（有守則無旗艦、無守則有旗艦）：`show` 兩方向都明示缺哪塊、不 panic、不捏造。Task 4 測試釘住。
5. 來源查詢失敗被呈現成「零筆」：只有 `last_error_*`、無 `last_ok_at` 時顯示查詢失敗與種類，且不能被讀成無待辦。Task 2/4 測試釘住。

---

### Task 1: 三張表與存取層

**Files:**
- Create: `src/fleet_coordinator.rs`
- Modify: `src/lib.rs`（模組宣告，與其他 fleet 模組同處）

**Interfaces:**
- Consumes: `crate::fleet_store::Store` 的 `pipeline`/`execute`/`text_arg` 等既有方法（照 `src/fleet_settings.rs` 範本抄形狀）；`crate::fleet_sessions::parse_notify` 驗證 backup。
- Produces:
  - `pub struct Coordinator { squad: String, runbook_text: Option<String>, runbook_hash: Option<String>, runbook_updated_at: Option<i64>, runbook_updated_by: Option<String>, backup: Option<String>, role: Option<String>, created_at: i64, updated_at: i64 }`
  - `pub struct SourceHealth { source: String, last_ok_at: Option<i64>, last_error_at: Option<i64>, last_error_kind: Option<String> }`
  - `pub enum ItemStatus { Received, Read, Working, WaitingEvidence, Accepted }`（`parse(&str) -> Option<Self>`、`as_str()`）
  - `pub struct CoordinatorItem { squad, source, source_ref, title, owner, status: ItemStatus, next_step: Option<String>, due_at: Option<i64>, evidence: Option<String>, last_seen_at: i64, created_at: i64, updated_at: i64 }`
  - `pub fn ensure_tables(store: &Store) -> Result<(), String>`（三條 CREATE 一次 pipeline）
  - `pub fn get_coordinator(store, squad) -> Result<Option<Coordinator>, String>`
  - `pub fn put_coordinator(store, squad, patch: &CoordinatorPatch, now: i64, by_host: &str) -> Result<(), String>`，`CoordinatorPatch { runbook_text: Option<Option<String>>, backup: Option<String>, role: Option<String> }`（runbook 給定時在此算 hash/less 1MiB 與空檔檢查由呼叫端在 Task 2 做，存取層只寫入並更新 hash/updated_at/by）
  - `pub fn list_sources(store, squad) -> Result<Vec<SourceHealth>, String>`
  - `pub fn record_source_ok(store, squad, source, now)`, `pub fn record_source_error(store, squad, source, kind, now)`
  - `pub fn add_item(store, item: &CoordinatorItem) -> Result<CoordinatorItem, String>`（新增或回既有列）
  - `pub fn list_items(store, squad, include_accepted: bool) -> Result<Vec<CoordinatorItem>, String>`
  - `pub fn update_item(store, squad, source, source_ref, patch: &ItemPatch, now) -> Result<CoordinatorItem, String>`，`ItemPatch { status: Option<ItemStatus>, title: Option<String>, next_step: Option<Option<String>>, due_at: Option<Option<i64>>, evidence: Option<String>, owner: Option<String>, last_seen_at: Option<i64> }`。轉 accepted 無 evidence 時回 `Err` 明確訊息。
  - `pub fn reassign_items(store, squad, from_owner, to_owner, now) -> Result<usize, String>`（只改未 accepted）
  - `pub fn runbook_hash(text: &str) -> String`

- [ ] **Step 1: Write failing tests**（同檔 `#[cfg(test)]`，照 `fleet_settings.rs` 的 fake pipeline 模式）
  - `tables_are_created_idempotently`：`ensure_tables` 送出三條 CREATE IF NOT EXISTS。
  - `an_item_turned_accepted_without_evidence_is_refused`、`an_item_with_evidence_can_be_accepted`。
  - `add_item_returns_the_existing_row_for_a_duplicate_ref`。
- [ ] **Step 2: Run to verify RED**
  Run: `cargo test --lib fleet_coordinator`
  Expected: 編譯失敗（型別/函數不存在）。
- [ ] **Step 3: Implement** 三表 CREATE SQL、上述存取函數、hash（用既有相依的 sha256 來源；若 repo 無 sha2 相依，查既有 hash 用法如 `short_build` 一帶，照同法短 hash 即可，不新增 crate）。
- [ ] **Step 4: Run to verify GREEN**
  Run: `cargo test --lib fleet_coordinator`
  Expected: PASS。
- [ ] **Step 5: Commit**
  ```bash
  git add src/fleet_coordinator.rs src/lib.rs
  git commit -m "fleet: coordinator tables and store"
  ```

### Task 2: CLI 寫入面（set / source set / items add|list|update|accept）

**Files:**
- Modify: `src/main.rs`（`fleet coordinator` 子命令 clap 定義，照 `SessionsAction` 模式）
- Modify: `src/fleet_cmd.rs`（分派與參數組裝，薄層：讀檔驗證後呼叫 Task 1 函數）
- Test: `tests/fleet_cli_test.rs`（Sqlited 端到端）

**Interfaces:**
- Consumes: Task 1 全部函數；`parse_notify`（backup）；sessions 表讀取 helper（取旗艦 owner，用既有 `fleet_sessions` 讀法）。
- Produces: 指令 `fleet coordinator set|source set|items add|items list|items update|items accept`，行為照 spec「指令面」節（`set` 讀 `--file`、大小/空檔檢查、hash 由存取層寫；`items add` 預設 owner = 旗艦 `"host/session"`，無旗艦時拒絕並說明）。

- [ ] **Step 1: Write failing integration tests**
  - `coordinator_set_then_items_add_list_update_accept_round_trip`
  - `items_add_is_deduped_by_source_and_ref`（Review Focus 2）
  - `source_error_without_ok_is_shown_as_a_failed_source`（Review Focus 5 的寫入端：`source set --error login_expired` 後再 `source set --ok` 清錯誤）
  - `coordinator_set_rejects_an_empty_runbook_file_and_a_bad_backup`
- [ ] **Step 2: Run to verify RED**
  Run: `cargo test --test fleet_cli_test coordinator`
  Expected: FAIL（未知子命令/找不到指令）。
- [ ] **Step 3: Implement** clap 定義與薄分派層。
- [ ] **Step 4: Run to verify GREEN**
  Run: `cargo test --test fleet_cli_test coordinator`
  Expected: PASS。

### Task 3: snapshot 新增實際前景程式（comm）

**Files:**
- Modify: `src/fleet_sessions.rs`（`ActualState` 加 `program: Option<String>` 並進 snapshot JSON 序列化；既有欄位順序慣例注意）
- Modify: 收集點（`src/fleet_actual.rs` / `src/fleet.rs` 中組 ActualState 者，實作時以程式碼為準定位）

**Interfaces:**
- Consumes: 既有 pane/process 掃描（tmux list-panes 資訊或 /proc 子行程掃描，擇既有路徑能拿到前景 comm 者；`CLAUDECAT_PROC_ROOT` 假 proc 模式需相容）。
- Produces: 每列 actual 多 `program`：`"claude"`、`"codex"`、其他 comm 字串、或 `None`（查無）。舊 snapshot 無此欄位時讀取降級為 `None`，不失敗。

- [ ] **Step 1: Write failing tests**
  - 單元：ActualState JSON round-trip 含 program；舊 JSON（無 program）讀入為 None。
  - 以假 proc/tmux fixture 斷言：pane 前景是 codex 時 program = `"codex"`。
- [ ] **Step 2: Run to verify RED**：`cargo test --lib actual`（以實作時測試名為準）Expected: FAIL。
- [ ] **Step 3: Implement** 收集前景 comm 時排除 shell 自身（sh/bash/zsh 記為 None 而非 other）。
- [ ] **Step 4: Run to verify GREEN**：`cargo test --lib` 相關測試 PASS。
- [ ] **Step 5: Commit**（與 Task 4 可分開 commit）。

### Task 4: `show` 與能力檢查

**Files:**
- Modify: `src/fleet_coordinator.rs`（`pub fn wake_capability(launcher: &str, actual: Option<&str>, backup: Option<&str>, actual_known_fresh: bool) -> WakeCapability` 與 `pub fn render_show(...) -> String`）
- Modify: `src/fleet_cmd.rs`、`src/main.rs`（`show --squad [--full] [--json]`）
- Test: 同檔單元測試 + `tests/fleet_cli_test.rs`

**Interfaces:**
- Consumes: Task 1 型別；sessions 表（旗艦列 + 隊員清單）；既有 snapshot/tools 讀取（`Summary`/tools row 的 `logged_in` 與年齡，照 `fleet_view.rs` 既有形狀）。
- Produces:
  - `pub enum WakeCapability { BoardWake, NotifyOnly, Unknown }` + `describe()` 產出 spec 表格的呈現文字（含 ⚠️ 不符、備援對象）。
  - `render_show` 純函數：輸入 `(Option<Coordinator>, Option<FlagshipView>, Vec<SourceHealth>, Vec<CoordinatorItem>, host_tools Option)`，輸出人讀文字；`--json` 由呼叫端組既有 JSON 慣例（欄位名以 spec 名稱為準）。

- [ ] **Step 1: Write failing tests**
  - `capability_table`：spec 四列分類逐一斷言（claude/claude 可喚醒；claude/codex 不符+備援；codex/codex 僅通知；actual None 尚無法確認）。
  - `show_flags_a_stale_actual_as_unconfirmed`（Review Focus 3）
  - `show_with_no_flagship_says_so_and_lists_members`、`show_with_coordinator_but_no_flagship`（Review Focus 4）
  - `show_lists_open_items_and_only_counts_accepted`
  - `show_warns_when_the_flagship_launcher_codex_is_not_logged_in`
- [ ] **Step 2: Run to verify RED**，**Step 3: Implement**，**Step 4: Run GREEN**：`cargo test --lib fleet_coordinator` 與 `cargo test --test fleet_cli_test coordinator`。

### Task 5: `transfer`

**Files:**
- Modify: `src/fleet_coordinator.rs`（`pub fn transfer(store, squad, to_host, to_session, now) -> Result<TransferReport, String>`，`TransferReport { from: Option<String>, to: String, reassigned: usize }`）
- Modify: `src/fleet_cmd.rs`、`src/main.rs`（`transfer --squad X --to H/S [--note T]`）
- Test: 同檔單元 + `tests/fleet_cli_test.rs`

**Interfaces:**
- Consumes: Task 1 `reassign_items`；`fleet_sessions` 的讀列與 `upsert_session`（旗艦切換：先把舊列以其原內容 `flagship=false` upsert，再把目標列 `flagship=true` upsert——注意 `set` 整列取代語意，必須保留目標列其餘欄位原樣）。
- 目標列不存在或不屬於該 squad 時拒絕，不動任何資料。`--note` 僅印出與選寫入 items 的 evidence 前綴？不寫入（第一版不落欄），只在輸出回報中顯示。

- [ ] **Step 1: Write failing tests**
  - `transfer_swaps_flagship_and_reassigns_open_items_only`（accepted 不改派）
  - `transfer_rerun_is_a_noop`（Review Focus 1）
  - `transfer_to_a_row_outside_the_squad_is_refused_and_changes_nothing`
- [ ] **Step 2: RED** → **Step 3: Implement** → **Step 4: GREEN**（同 Task 4 指令）。

### Task 6: 文件與全量驗證

**Files:**
- Modify: `README.md`（`fleet coordinator` 指令與概念，一節，與既有 fleet 章節同處）

- [ ] **Step 1:** README 補 `fleet coordinator` 用法（set/show/items/source/transfer）與第一版非目標。
- [ ] **Step 2:** `cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test` 全綠。
- [ ] **Step 3:** 活驗證：本機 build release 後對 bsr 隊（或測試 squad）跑 set/show/items/transfer 一輪，確認輸出；測試資料清理或明示為演練列。
- [ ] **Step 4:** Commit（README 與任何收尾修正）。

## Self-review 對應

- spec 資料模型 → Task 1；指令面 set/source/items → Task 2；能力檢查與 actual comm → Task 3+4；show → Task 4；transfer → Task 5；驗收案例 1→Task 4、2→Task 2(list/update)、3→Task 2(waiting-evidence/accept)、4→Task 2+5、5→Task 2+4；README → Task 6。
- 非目標（cort 自動讀取、Codex 喚醒、自動同步）不進任何 Task，符合 spec。
