# 艦隊角色（#47）實作計畫

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 讓 claudecat 在 Turso 裡記錄並管理三種角色：隊長、同機協調員、總管。session 啟動時先找負責自己專案的小隊並加入；找不到時才登記預備隊長。隊長必須經監督指定或 Agent 選出才產生。

**Architecture:** 新增兩個模組：`fleet_project`（專案到小隊的對應）和 `fleet_roles`（角色、候選、異議、事件紀錄）。兩者各有自己的 `claudecat_` 表，CLI 處理放在新的 `fleet_role_cmd`，只在 `main.rs`、`lib.rs` 和 `coordinator_show` 接線。旗艦欄位 `flagship` 仍代表「誰」坐在旗艦；角色表另外記錄「怎麼產生的」（預備、指定或選出）。

**Tech Stack:** Rust、clap、Turso HTTP pipeline（`Store`/`Http`）、測試用記憶體 SQLite（rusqlite）。

**Spec:** GitHub issue yanggf8/claudecat#47 及其留言。監督的決定都記在 cort（`topic=roles`）：
`coordinator-three-roles`、`captain-election-procedure`、`captain-election-first-come-objection`、`captain-candidate-registers-in-claudecat`、`squad-project-match-git-remote`、`fleet-roles-authority-turso`、`agent-org-owned-by-claudecat`、`cort-displays-claudecat-roles`。

## Global Constraints

- Turso 表一律 `claudecat_` 前綴；建表用 `CREATE TABLE IF NOT EXISTS`，惰性且冪等，沒有 migration 檔。
- 角色資料以 claudecat Turso 為準；cort 只負責顯示，不判斷角色。
- 小隊比對專案預設用正規化的 git 遠端網址；也能按需手動登記。
- 隊長只有兩條路：監督指定（存原話）或 Agent 選出（先到先得加異議）。
- 候選人必須先在 claudecat 登記，再公告；先後以 Turso 唯一鍵決定。
- 監督指定的隊長也可以被異議更動，但必須先在隊內通告（通告失敗就不更動）；監督 AFK 或狀態不明時照樣可以換，但要在小隊的 coordinator 事項（`claudecat_fleet_coordinator_items`）開一筆，讓監督回來的摘要（`fleet_return`）告知監督，不可只靠板上通告。AFK 狀態一律讀 `fleet_afk::read_at`。
- 舊版 binary 會照舊改寫 session 列，不認得新表：新功能不可改 `claudecat_fleet_sessions_v2` 的欄位。
- 新程式放在新模組，不擴大 `fleet_ensure.rs`、`fleet_patrol.rs`、`fleet_sessions.rs`。
- 對人顯示的文字用台灣繁體中文；稱人類為「監督」。
- 不加 feature flag。

## 設計決定（實作者照用，不必再決定）

**專案鍵 `ProjectKey`**
- 有 `origin` 遠端時，正規化成 `host/owner/repo`：去掉 scheme、`user@`、結尾 `.git` 和 `/`，把 `git@host:owner/repo` 改成 `host/owner/repo`，host 轉小寫，owner/repo 保留原大小寫。
  - `https://github.com/yanggf8/claudecat.git` → `github.com/yanggf8/claudecat`
  - `git@github.com:lisyanggf/oec-bsr-revamp-tpm.git` → `github.com/lisyanggf/oec-bsr-revamp-tpm`
- 沒有遠端時，鍵是 `dir:` 加上以 `~` 開頭的目錄（例如 `dir:~/.claude-code-router`）；不在家目錄下就用絕對路徑。

**資料表**
```sql
CREATE TABLE IF NOT EXISTS claudecat_fleet_projects (project TEXT PRIMARY KEY, squad TEXT NOT NULL, source TEXT NOT NULL, registered_by TEXT NOT NULL, quote TEXT, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL)
-- source: 'git-remote' | 'manual' | 'backfill'

CREATE TABLE IF NOT EXISTS claudecat_fleet_roles (scope TEXT NOT NULL, role TEXT NOT NULL, host TEXT, session TEXT, state TEXT NOT NULL, basis TEXT NOT NULL, quote TEXT, by TEXT NOT NULL, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL, PRIMARY KEY (scope, role))
-- (scope, role) 組合：
--   (squad, 'captain')         state: 'reserve' | 'captain'；basis: 'registered' | 'supervisor' | 'elected'
--   (host,  'host-coordinator') state: 'held'；basis: 'claimed' | 'supervisor'
--   ('fleet','steward')        state: 'held'；basis: 'supervisor'；quote 存監督指定的範圍原話

CREATE TABLE IF NOT EXISTS claudecat_fleet_role_events (id INTEGER PRIMARY KEY AUTOINCREMENT, scope TEXT NOT NULL, role TEXT NOT NULL, action TEXT NOT NULL, host TEXT, session TEXT, by TEXT NOT NULL, quote TEXT, at INTEGER NOT NULL)
-- action: 'register' | 'appoint' | 'elect' | 'object' | 'claim' | 'release' | 'join' | 'project'
```

**身分**：Agent 的動作帶 `--as HOST/SESSION`（`.` 代表本機）。監督的動作帶 `--by supervisor --quote "<原話>"`；只有指定隊長、指定總管、強制換同機協調員才必須帶 quote。現有程式本來就沒有真正的身分驗證，這裡沿用（只靠旗標，並記進事件表）。

**隊長狀態機（小隊範圍）**
1. `fleet join` 找不到小隊時，只印出可以登記候選人。
2. `fleet role candidate --squad NAME --as H/S`：
   - 這個專案鍵已對到**別的**小隊 → 拒絕，改叫它 join。
   - 已對到**同一個**小隊、但小隊沒有隊長（例如異議撤銷後）→ 照樣可登記預備隊長，先到先得由 roles 主鍵決定；不另訂接手規則。
   - 用 `INSERT` 寫入 projects 和 roles（`state=reserve`、`basis=registered`），靠主鍵決定誰先：後到的被拒，並告知誰先登記。
   - 寫入成功後，把該列 session 的 `squad` 設成 NAME（只改 `squad IS NULL` 的列），再到板上公告。公告失敗不回滾登記，但要回報。
3. `fleet role elect --squad --as H/S`：預備隊長本人申請當選。條件是：
   - 小隊在兩台以上機器有 enabled 的列（監督：「cc claudecat 還沒有跨多機」所以只能預備）；
   - 自己是登記的預備隊長；
   - 沒有生效中的異議（異議會直接刪除 reserve 列，所以「沒有異議」就等於 reserve 列還在）。
   當選後 `state=captain`、`basis=elected`，並呼叫既有的 `fleet_coordinator::transfer` 把旗艦設給自己。
4. `fleet role appoint --squad --to H/S --by supervisor --quote`：監督直接指定，不受跨機條件限制。`state=captain`、`basis=supervisor`，同樣經 `transfer` 設旗艦。
5. `fleet role object --squad (--as H/S | --by supervisor) --quote`：撤銷隊長，刪除 roles 列並記錄事件。旗艦欄位不動（誰接手另行指定）。每次異議都在隊內通告。
   - 對 reserve 或 elected 的隊長：通告後撤銷；通告失敗時照樣撤銷，但回報失敗。
   - 對監督指定的隊長（`basis=supervisor`），由 Agent 提出時：
     - **先通告，通告成功才撤銷**；通告失敗就不撤銷，回報原因。監督在場或 AFK 都一樣。
     - 監督 AFK 或狀態不明（`Supervisor::Afk`／`Unknown`）：撤銷後另在該小隊開一筆 coordinator 事項（`source=role`、`source_ref=<事件 id>`、`owner=supervisor`、`status=received`、標題「隊長更換告知：<H/S> 因異議撤銷（監督指定）」、`evidence` 放異議原話），監督回來的摘要會列出它；監督看過後由監督或隊長把它標成 accepted。
   - 監督自己提出的異議：直接撤銷並通告。
   - 通告目標和候選人公告相同：板子取自小隊 coordinator 的 `backup`（`aib:BOARD:TO`），沒有就用 `claude-code`，收件人是小隊名稱。

**顯示**：
- 有 `flagship` 卻沒有 captain 列，或 captain 列 `state=reserve` → 顯示「預備隊長（未經指定或選出）」。
- `state=captain` → 顯示「隊長（監督指定）」或「隊長（Agent 選出）」。

**總管**：沒有 steward 列時顯示「由各隊長兼任」。有列時顯示持有者和範圍原話。

## File Structure

- Create `src/fleet_project.rs`：`ProjectKey`、遠端正規化、從目錄算出專案鍵、projects 表的登記、查詢和回填。
- Create `src/fleet_roles.rs`：roles 和 events 表；candidate、elect、appoint、object、host-coordinator claim/release、steward set；`RolesView`（給 show 用）。
- Create `src/fleet_role_cmd.rs`：CLI 處理（接 `with_store`、印出結果、`--json`），不擴大 `fleet_cmd.rs`。
- Create `src/fleet_test_turso.rs`（`#[cfg(test)]`）：共用的記憶體 SQLite `Http` 假物件，依 `fleet_patrol.rs` 測試模組裡 `Sqlite` 的做法，但只保留 `new()` 和 `bodies`。
- Modify `src/lib.rs`：宣告四個模組。
- Modify `src/main.rs`：新增 `fleet join`、`fleet project`、`fleet role` 子命令。
- Modify `src/fleet_cmd.rs`（`coordinator_show`，約 2491 行）：加上角色區塊。
- Modify `README.md`、`skills/claudecat/SKILL.md`：命令說明。

## Review Focus

1. **兩個 session 同時登記同一個專案**：只能有一個成功，另一個要看到「已由 H/S 先登記」，而且不可改到它自己那列的 `squad`。→ Task 3 的 `candidate_race_second_loses`。
2. **session 列已屬於另一個小隊時 join**：不改寫，回報衝突。這是 tools 小隊含多個專案的真實情況。→ Task 4 的 `join_refuses_row_in_other_squad`。
3. **沒有 git 遠端或不是 git repo 的目錄**（`~/.claude-code-router`）：要退回 `dir:` 鍵，不能報錯中止。→ Task 1 的 `key_falls_back_to_dir`。
4. **單機小隊的預備隊長申請當選**：要被拒，並說明是因為還沒有跨多機。→ Task 3 的 `elect_refused_single_host`。
5. **板子連不上時登記候選人**：登記照樣成立，結束碼仍是 0，但輸出要明說公告失敗，不能假裝已公告。→ Task 5 的 `candidate_board_down_still_registered`。

---

### Task 1：專案鍵與 projects 表

**Files:**
- Create: `src/fleet_project.rs`
- Create: `src/fleet_test_turso.rs`
- Modify: `src/lib.rs`

**Interfaces:**
- Produces:
  - `pub fn normalize_remote(url: &str) -> Option<String>`
  - `pub fn project_key(dir: &Path, home: &Path) -> Result<String, String>`：在 `dir` 執行 `git -C dir remote get-url origin`（用 `fleet_tmux::run_bounded`，5 秒）。成功就正規化；失敗或沒有遠端就回 `dir:` 鍵。
  - `pub const CREATE_PROJECTS_SQL: &str`
  - `pub struct ProjectRow { pub project: String, pub squad: String, pub source: String, pub registered_by: String, pub quote: Option<String>, pub created_at: i64 }`
  - `pub fn lookup<H: Http>(store: &Store<'_, H>, project: &str) -> Result<Option<ProjectRow>, String>`
  - `pub fn register<H: Http>(store: &Store<'_, H>, row: &ProjectRow, replace: bool) -> Result<Registered, String>`
  - `pub enum Registered { New, Same, Taken(ProjectRow), Replaced(ProjectRow) }`：`replace=false` 時用純 `INSERT`，主鍵衝突就回 `Taken`。
  - `fleet_test_turso::Sqlite::new() -> Sqlite`，實作 `Http`。

- [ ] **Step 1：寫會失敗的測試**（放在 `fleet_project.rs` 的 `mod tests`）
  - `normalize_https`：`normalize_remote("https://github.com/yanggf8/claudecat.git") == Some("github.com/yanggf8/claudecat")`
  - `normalize_scp`：`normalize_remote("git@github.com:lisyanggf/oec-bsr-revamp-tpm.git") == Some("github.com/lisyanggf/oec-bsr-revamp-tpm")`
  - `normalize_user_and_case`：`normalize_remote("ssh://git@GitHub.com/Foo/Bar/") == Some("github.com/Foo/Bar")`
  - `normalize_rejects_garbage`：`normalize_remote("not a url") == None`
  - `key_falls_back_to_dir`：在暫存目錄（不是 git repo）、home 等於其父目錄時 → `Ok("dir:~/<name>")`
  - `key_uses_origin`：在暫存目錄裡 `git init` 並加上 origin `https://github.com/a/b.git` → `Ok("github.com/a/b")`
  - `register_first_wins`：兩次 `register` 同一個鍵、不同小隊，`replace=false` → 第一次 `New`，第二次 `Taken`（帶第一列）
  - `register_same_is_same`：同鍵同小隊再登記一次 → `Same`
  - `register_replace`：`replace=true` → `Replaced(old)`，`lookup` 讀到新的小隊
- [ ] **Step 2：** `cargo test --lib fleet_project` → 編譯失敗（模組不存在）。
- [ ] **Step 3：** 實作上面列出的 Interfaces，並在 `lib.rs` 加 `pub mod fleet_project;` 和 `#[cfg(test)] mod fleet_test_turso;`。
- [ ] **Step 4：** `cargo test --lib fleet_project` → 全部通過。
- [ ] **Step 5：** commit `fleet project: project key from git remote or dir, and the project-to-squad table (#47)`

### Task 2：projects 的 CLI（按需登記、查詢、回填）

**Files:**
- Create: `src/fleet_role_cmd.rs`
- Modify: `src/main.rs`、`src/lib.rs`

**Interfaces:**
- Consumes：Task 1 的全部介面。
- Produces（CLI）：
  - `claudecat fleet project show [--dir DIR] [--json]`：印出專案鍵，以及對應的小隊或「未登記」。
  - `claudecat fleet project register --squad S [--project KEY | --dir DIR] (--as H/S | --by supervisor --quote Q) [--replace]`：手動登記。`--replace` 只有監督能用。
  - `claudecat fleet project backfill [--apply]`：讀本機有 `squad` 的 session 列，算出專案鍵，列出要寫入的對應；加 `--apply` 才寫（`source=backfill`、`registered_by=<host>`）。同一個鍵對到兩個不同小隊時列為衝突，不寫。
  - `pub fn project_show(dir: Option<PathBuf>, json: bool) -> i32` 等三個處理函式，放在 `fleet_role_cmd.rs`。

- [ ] **Step 1：寫會失敗的測試**（純函式部分）：`backfill_plan(rows: &[Listed], keys: &dyn Fn(&str) -> String) -> BackfillPlan` 放在 `fleet_project.rs`。
  - `backfill_groups_same_remote`：bsr 兩個不同目錄、同一個遠端 → 計畫一筆 `github.com/lisyanggf/oec-bsr-revamp-tpm → bsr`
  - `backfill_conflict`：同一個鍵對到 `bsr` 和 `tools` → `conflicts` 一筆、`writes` 零筆
  - `backfill_skips_no_squad`：`squad=None` 的列（如 ainews）不列入
- [ ] **Step 2：** `cargo test --lib fleet_project::tests::backfill` → 失敗。
- [ ] **Step 3：** 實作 `backfill_plan` 和三個 CLI 處理函式，並在 `main.rs` 接上 `FleetAction::Project`。
- [ ] **Step 4：** 測試通過；`cargo run -- fleet project show` 在本 repo 印出 `github.com/yanggf8/claudecat` 和「未登記」（不寫 Turso）。
- [ ] **Step 5：** commit `fleet project: show, register on demand and backfill from session rows (#47)`

### Task 3：roles 表與隊長狀態機

**Files:**
- Create: `src/fleet_roles.rs`
- Modify: `src/lib.rs`

**Interfaces:**
- Consumes：`fleet_project::{register, ProjectRow, Registered}`、`fleet_coordinator::transfer`、`fleet_sessions` 的列讀取（`SELECT_SQUAD_ROWS_SQL` 的同等查詢：小隊內 enabled 列的 host 集合）。
- Produces：
  - `pub const CREATE_ROLES_SQL`、`CREATE_ROLE_EVENTS_SQL`
  - `pub enum Actor { Agent { host: String, session: String }, Supervisor { quote: String } }`，`impl Actor { pub fn by(&self) -> String }`：Agent 回傳 `"H/S"`，監督回傳 `"supervisor"`。
  - `pub struct RoleRow { pub scope: String, pub role: String, pub host: Option<String>, pub session: Option<String>, pub state: String, pub basis: String, pub quote: Option<String>, pub by: String, pub updated_at: i64 }`
  - `pub enum CandidateOutcome { Registered, ProjectTaken(ProjectRow), SquadHasCaptain(RoleRow) }`
  - `pub fn candidate<H: Http>(store, project: &str, squad: &str, host: &str, session: &str, now: i64) -> Result<CandidateOutcome, String>`：projects 用 `INSERT` 寫入（source `git-remote`，或 `dir:` 鍵時 `manual`）；roles 用 `INSERT` 寫 `(squad,'captain','reserve','registered')`；session 列做 `UPDATE ... SET squad=? WHERE host=? AND session=? AND squad IS NULL`；寫一筆 `register` 事件。全部放在同一個 pipeline，順序是 projects INSERT 在前。projects 主鍵衝突時，後面的語句不可生效：用 `INSERT ... WHERE NOT EXISTS` 或依第一個結果分兩次 pipeline，由實作者擇一，但 Review Focus 第 1 點的測試必須過。
  - `pub enum ElectOutcome { Elected, NotReserve, SingleHost { hosts: usize }, NoRow }`
  - `pub fn elect<H: Http>(store, squad: &str, host: &str, session: &str, now: i64) -> Result<ElectOutcome, String>`
  - `pub fn appoint<H: Http>(store, squad: &str, host: &str, session: &str, quote: &str, now: i64) -> Result<(), String>`
  - `pub enum ObjectOutcome { Revoked { row: RoleRow, posted: Result<(), String>, told_on_return: bool }, NoCaptain, NotAnnounced(String) }`
  - `pub fn object<H: Http, B: Board>(store, board: &B, notice: &Notice, supervisor: &fleet_afk::Supervisor, squad: &str, actor: &Actor, quote: &str, now: i64) -> Result<ObjectOutcome, String>`
  - `pub struct Notice { pub board: String, pub to: String }`；`pub fn squad_notice<H: Http>(store, squad: &str) -> Result<Notice, String>`（依上面的通告目標規則）

- [ ] **Step 1：寫會失敗的測試**（用 `fleet_test_turso::Sqlite`，先建好 sessions 表和列）
  - `candidate_registers_reserve`：沒有任何登記 → `Registered`；roles 有 `(s,'captain')` 的 `state=reserve`；session 列的 `squad=s`；事件表有一筆 `register`。
  - `candidate_race_second_loses`：A 登記之後，B 用同一個專案鍵、另一個小隊登記 → `ProjectTaken`（`registered_by` 是 A）；B 的 session 列 `squad` 仍是 NULL；roles 沒有 B 小隊的列。
  - `candidate_squad_has_captain`：小隊已有 captain 列 → `SquadHasCaptain`。
  - `elect_refused_single_host`：預備隊長所在小隊只有一台機器有 enabled 列 → `SingleHost { hosts: 1 }`，roles 不變。
  - `elect_two_hosts`：兩台機器 → `Elected`；`state=captain`、`basis=elected`；該列 `flagship=1`。
  - `elect_not_reserve`：別人來申請 → `NotReserve`。
  - `appoint_sets_captain_and_flagship`：`state=captain`、`basis=supervisor`、`quote` 已存、`flagship=1`。單機也可以。
  - `object_revokes_reserve`：Agent 異議 → `Revoked`；roles 列消失；事件有 `object` 和 quote；`FakeBoard` 收到一則通告。
  - `object_reserve_board_down_still_revoked`：board 失敗 → 仍 `Revoked`，`posted` 是 `Err`。
  - `object_supervisor_captain_present`：`basis=supervisor`、`Supervisor::Present`、Agent 異議 → 通告一則後 `Revoked`。
  - `object_supervisor_captain_board_down`：同上但 board 失敗 → `NotAnnounced`，roles 列不變。
  - `object_supervisor_captain_afk`：`Supervisor::Afk{..}` → 通告一則後 `Revoked{told_on_return:true}`；`claudecat_fleet_coordinator_items` 有一筆 `source=role`、`owner=supervisor`、`status=received`，evidence 含異議原話。
  - `object_supervisor_captain_unknown`：`Supervisor::Unknown(..)` → 與 AFK 相同。
  - `object_supervisor_captain_present_no_item`：`Present` 時 `told_on_return:false`，不開事項。
  - `object_by_supervisor`：`Actor::Supervisor` 異議監督指定的隊長 → `Revoked`（不讀 AFK）。
- [ ] **Step 2：** `cargo test --lib fleet_roles` → 失敗。
- [ ] **Step 3：** 實作上面列出的 Interfaces。
- [ ] **Step 4：** `cargo test --lib fleet_roles` → 全部通過。
- [ ] **Step 5：** commit `fleet roles: captain by registration, election across hosts, appointment and objection (#47)`

### Task 4：`fleet join`（啟動時找小隊並加入）

**Files:**
- Modify: `src/fleet_roles.rs`、`src/fleet_role_cmd.rs`、`src/main.rs`

**Interfaces:**
- Consumes：`fleet_project::{project_key, lookup}`。
- Produces：
  - `pub enum JoinOutcome { Joined { squad: String }, AlreadyIn { squad: String }, OtherSquad { mine: String, project: String }, NoRow { squad: String }, NoSquad { project: String } }`
  - `pub fn join<H: Http>(store, project: &str, host: &str, session: &str, now: i64) -> Result<JoinOutcome, String>`：查到小隊後，對 `squad IS NULL` 的那列做 `UPDATE`，並寫一筆 `join` 事件。
  - CLI：`claudecat fleet join [--dir DIR] --as H/S [--json]`。`NoSquad` 時印出 `沒有負責 <project> 的小隊；可登記預備隊長：claudecat fleet role candidate --squad <名稱> --as H/S`，結束碼 0。`OtherSquad` 時結束碼 1。
- [ ] **Step 1：寫會失敗的測試**
  - `join_adds_row_to_squad`：projects 有 `k → tools`，列的 `squad=NULL` → `Joined{tools}`，列的 `squad=tools`。
  - `join_already_in`：列的 `squad=tools` → `AlreadyIn`，不寫事件。
  - `join_refuses_row_in_other_squad`：列的 `squad=bsr`、專案對到 `tools` → `OtherSquad{mine:"bsr"}`，列不變。
  - `join_no_row`：本機沒有這個 session 的列 → `NoRow{tools}`，提示先 `fleet sessions set`。
  - `join_no_squad`：projects 沒有這個鍵 → `NoSquad`。
- [ ] **Step 2：** 跑測試 → 失敗。
- [ ] **Step 3：** 實作 `join` 和 CLI。
- [ ] **Step 4：** 測試通過。
- [ ] **Step 5：** commit `fleet join: find the squad of this session's project and join it (#47)`

### Task 5：`fleet role` CLI 與板上公告

**Files:**
- Modify: `src/fleet_role_cmd.rs`、`src/main.rs`

**Interfaces:**
- Consumes：Task 3 的函式、`fleet_wake::Board`（正式環境用 `Llm4cc`）、`fleet_afk::read_at`（正式環境的 `object`）。
- Produces（CLI）：
  - `fleet role candidate --squad S [--dir DIR] --as H/S [--board BOARD]`：`--board` 預設取自小隊 coordinator 的 `backup`（`aib:BOARD:TO`）；沒有就用 `claude-code`。公告內容：`預備隊長登記：<H/S> 登記為 <S>（專案 <key>）的預備隊長。先到先得，可提出異議：claudecat fleet role object --squad <S> --quote "<理由>"`
  - `fleet role elect --squad S --as H/S`
  - `fleet role appoint --squad S --to H/S --by supervisor --quote Q`
  - `fleet role object --squad S (--as H/S | --by supervisor) --quote Q`
  - `pub fn role_candidate_with<H: Http, B: Board>(store, board: &B, …) -> Result<CandidateReport, String>`，讓測試能注入 `FakeBoard`。`pub struct CandidateReport { pub outcome: CandidateOutcome, pub posted: Result<(), String> }`
- [ ] **Step 1：寫會失敗的測試**
  - `candidate_posts_once`：用 `FakeBoard`，`Registered` 之後恰好公告一次，內文含 `H/S` 和 `S`。
  - `candidate_taken_posts_nothing`：`ProjectTaken` 時不公告。
  - `candidate_board_down_still_registered`：board 回 `Err` → roles 列仍存在；`posted` 是 `Err`；CLI 輸出含「公告失敗」，結束碼 0。
  - `appoint_requires_quote`：用 clap 解析 `appoint` 時缺 `--quote` → 解析錯誤。
- [ ] **Step 2：** 跑測試 → 失敗。
- [ ] **Step 3：** 實作 CLI。
- [ ] **Step 4：** 測試通過。
- [ ] **Step 5：** commit `fleet role: candidate with a board notice, elect, appoint and object (#47)`

### Task 6：同機協調員與總管

**Files:**
- Modify: `src/fleet_roles.rs`、`src/fleet_role_cmd.rs`、`src/main.rs`

**Interfaces:**
- Produces：
  - `pub enum ClaimOutcome { Claimed, AlreadyMine, HeldBy(RoleRow) }`
  - `pub fn host_coordinator_claim<H: Http>(store, host: &str, session: &str, actor: &Actor, now: i64) -> Result<ClaimOutcome, String>`：沒有人持有就用 `INSERT` 認領。已被別人持有時回 `HeldBy`；只有 `Actor::Supervisor` 能改派（`basis=supervisor`）。
  - `pub fn host_coordinator_release<H: Http>(store, host: &str, session: &str, now: i64) -> Result<bool, String>`：只能放掉自己持有的。
  - `pub fn steward_set<H: Http>(store, host: &str, session: &str, scope_quote: &str, now: i64) -> Result<(), String>`：只有監督能用。
  - CLI：`fleet role host-coordinator claim|release|show [--host H] --as H/S [--by supervisor --quote Q]`、`fleet role steward set --to H/S --by supervisor --quote Q`、`fleet role steward show`。
- [ ] **Step 1：寫會失敗的測試**
  - `host_claim_vacant`：沒有人持有 → `Claimed`。
  - `host_claim_held`：B 認領 A 已持有的 → `HeldBy(A)`，列不變。
  - `host_claim_supervisor_overrides`：監督改派 → `Claimed`，`basis=supervisor`，事件有 quote。
  - `host_release_only_own`：B 放掉 A 持有的 → `false`。
  - `steward_set_and_show`：寫入後讀到持有者和範圍原話。
- [ ] **Step 2：** 跑測試 → 失敗。
- [ ] **Step 3：** 實作。
- [ ] **Step 4：** 測試通過。
- [ ] **Step 5：** commit `fleet role: one host coordinator per host, and the steward with the supervisor's scope (#47)`

### Task 7：顯示（`role show`、`coordinator show`、`--json` 給 cort）

**Files:**
- Modify: `src/fleet_roles.rs`、`src/fleet_role_cmd.rs`、`src/fleet_cmd.rs`（`coordinator_show`）、`src/main.rs`、`README.md`、`skills/claudecat/SKILL.md`

**Interfaces:**
- Produces：
  - `pub struct RolesView { pub squads: Vec<SquadRole>, pub host_coordinators: Vec<RoleRow>, pub steward: Option<RoleRow> }`
  - `pub struct SquadRole { pub squad: String, pub flagship: Option<String>, pub captain: Option<RoleRow>, pub label: String, pub hosts: usize }`
  - `pub fn roles_view<H: Http>(store) -> Result<RolesView, String>`
  - `pub fn captain_label(flagship: Option<&str>, captain: Option<&RoleRow>) -> String`：回傳 `隊長（監督指定）`、`隊長（Agent 選出）`、`預備隊長（未經指定或選出）` 或 `無隊長`。
  - CLI：`fleet role show [--json]`、`fleet whoami --as H/S [--json]`（這個 session 所屬小隊、在小隊裡的角色、本機的同機協調員、總管）。`--json` 的鍵名固定為 `squad`、`captain`、`label`、`host_coordinator`、`steward`，給 cort 顯示用。
  - `coordinator show` 在旗艦那行之後多印一行 `隊長：<label>`，`--json` 多一個 `captain_label` 鍵。
- [ ] **Step 1：寫會失敗的測試**
  - `label_reserve_when_flagship_without_row`：`captain_label(Some("NUC11i5/persona"), None) == "預備隊長（未經指定或選出）"`
  - `label_supervisor`、`label_elected`、`label_none`
  - `view_steward_default`：沒有 steward 列 → `steward=None`；CLI 文字顯示「由各隊長兼任」。
  - `whoami_json_keys`：輸出的 JSON 恰好含上面列的鍵。
- [ ] **Step 2：** 跑測試 → 失敗。
- [ ] **Step 3：** 實作，並更新 README 和 SKILL.md 的命令說明（說明啟動流程：`fleet join` → 找不到就 `fleet role candidate`）。
- [ ] **Step 4：** 全套驗證：
  - `cargo test` → 全過，passed 數不少於 `~/a/claudecat-work/test-count.txt`。
  - `cargo clippy --all-targets -- -D warnings`、`cargo fmt --check` 乾淨。
  - Mac 用 `mactest.sh`（各 worktree 用自己的 target 目錄）。
- [ ] **Step 5：** commit `fleet role show and whoami: captain label, host coordinator and steward for cort to display (#47)`

### Task 8：上線與回填（需要監督同意的步驟）

- [ ] 用 `~/a/claudecat-work/land.sh` 落地（rebase 後 merge --squash；範圍限定在上面列出的檔案），CI 要綠燈。
- [ ] 推上 main 和部署到六台機器之前，先在板上確認並經監督同意。
- [ ] 在每台機器跑 `claudecat fleet project backfill` 預覽，把衝突列給監督看。監督同意後才加 `--apply`。
- [ ] 開 cortexyoung issue：wake 簡報呼叫 `claudecat fleet whoami --json` 並顯示角色（cort 只顯示，不判斷）。
- [ ] 在 #47 回報結果；監督確認後才關 issue。

---

## 自我檢查紀錄

- **需求對應**：#47 的六項需求分別由 Task 4（找小隊）、Task 3 和 5（公示與登記）、Task 3（隊長產生）、Task 6（同機協調員、總管）、Task 7（顯示）處理；「按需登記」由 Task 2 處理；cort 顯示由 Task 7 的 JSON 和 Task 8 的 issue 處理。
- **需要監督確認的解讀**：
  1. 先到先得的候選人在**小隊跨兩台以上機器**時，才能自行申請當選（依「ccgpu 只能是預備隊長，因為還沒有跨多機」）。
  2. ~~監督指定的隊長，只有監督能撤銷。~~ 監督已修正（cort `captain-objection-supervisor-appointed`）：可以被異議更動，但要隊內通告；監督 AFK 時照樣可以換，但要排進監督回來的摘要告知監督。
  3. 已確認（cort `roles-few-rules-agents-resolve`）：異議只撤銷隊長登記並通告，誰接手由 agent 自己解決（照一般的先到先得登記），不另訂細則；規則能少就少，只為不衝突。
