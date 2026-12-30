# ClaudeCat V3 — 重工輔助與管理（給共用一台機器的 coding agent）

## 定位（V3，2026-10-24 重定位）

同一台機器上常同時跑好幾個 Claude Code／Codex／Kimi session，再加上它們委派出去的模型；
大家各自開 build、測試、E2E，負載或 swap 一衝高，使用者連打字都會卡（2026-10-24 晚上 swap 到
1.1 GiB 時，按 Enter 送不出去）。ClaudeCat 管的是這些**重工**：看機器資源、決定誰可以開跑，並幫
agent 把重工跑得不擾民。

把關（gating）是 ClaudeCat 的主要功能；跨機器看全局、查哪台放得下（`claudecat fleet`）是它的延伸。

## 負責什麼、不負責什麼

| 事項 | 歸屬 | 說明 |
|---|---|---|
| 機器資源規則：負載（含預留負載）、記憶體壓力與可用記憶體（含預留）、`nice`、殘留程序；沒有名額、沒有編譯鎖 | **ClaudeCat** | 門檻只在這裡維護一份。這些規則跟專案無關，以前散在各專案的派工腳本與各 session 的記憶裡。 |
| 各專案自己的派工流程：誰寫誰審、工單、認領、推送規矩 | 各專案 | 各專案只管流程，要開重工前問 ClaudeCat（`claudecat gate check`），不再自己維護門檻。 |
| Agent 與專案記憶 | cortexyoung/cort | `cort memory` 是唯一的帳本；ClaudeCat 不另存一份。 |
| Agent 工作方式的量測：收集與分析 | cortexyoung/cort | `cort measure` 由 cort 自己的 hook 觸發、自己分析。ClaudeCat 不再上傳或稽核任何東西；V2 導航的本機統計（`usage.db`）已隨 V2 導航一起移除，ClaudeCat 不再記任何本機統計。 |
| Claude Code／Codex／Kimi 上的 hook | cortexyoung/cort | ClaudeCat 不另裝 hook，經 cort 的通用轉交點被呼叫。 |

依賴方向只有一個：ClaudeCat → cort。cort 不指名 ClaudeCat，拿掉 ClaudeCat 對 cort 沒有任何影響。

## 管理

- **放行只看資源**：把關是 ClaudeCat 的主要功能。重工開始前看負載（含預留負載）、記憶體壓力、可用記憶體（含預留）；
  沒有名額，也沒有編譯鎖（2026-11-28 起，AI-Board claude-code #5955）。拒絕原因有五種，都是 exit 75：

  | 原因 | 什麼時候 |
  |---|---|
  | `load`、`memory`、`reserved` | 資源不夠，依 kind 走下表其中一列 |
  | `duplicate` | 同目錄、同 target、同參數的 Cargo 指令已在執行（負載判斷之前就擋，見下面「`duplicate`」） |
  | `resources` | 讀不到負載或記憶體（沒有數字就分不出閒置的機器和正在 swap 的機器，見下面「內部錯誤」） |

  拒絕訊息維持 `gate denied (<原因>) ` 前綴，多個原因以逗號相接。輸出的串流依入口而定：**`gate check`／`gate run` 寫 stderr；
  `gate hook` 寫 stdout**（那是給 agent 看的拒絕說明與重試指示；放行時 gate 自己不輸出任何東西）。

  | kind | `load` | `memory` | `reserved` |
  |---|---|---|---|
  | build／test／e2e（cargo、Gradle、認不出的建置） | `load_1m + reserved_load + held_load + need_load > 上限` | PSI `some avg10` > 10，或 MemAvailable < 1536 MB | `MemAvailable − reserved_mb < need_mb` |
  | other（含 JS／Python 測試執行器；`gate check`／`gate run` 的預設） | `load_1m + held_load > 上限`，不吃別人的暖機預留負載 | 同上 | `MemAvailable − reserved_mb < 1024` |

  `need_mb`、`need_load` 是這個指令自己的估計值（由指令內容推得，kind 只決定走哪一列）；`reserved_load`、`reserved_mb`
  是暖機窗內其他工作的預留，`held_load` 是 `gate run --hold-load` 持有者整段存活期間保留的負載（見下）。
  「上限」一般是 `max_load`，有時限的工作是較低的 timed 上限（見下）。`load` 拒絕會印 `load=`（「目前／上限」）、
  `reserved_load=`、`need_load=`、`held_load=`，並在前面用一句話說明加總與上限，例如
  `load: 3.2 measured + 8.0 held by gate run pid 1234 (<指令前 60 字>) > limit 16.00, wait until that holder ends`、
  `load: 12.1 > timed limit 11.20 (0.7 × 16)`。
- **門檻**：負載上限 `max_load` = CPU 數 × 1.0（NUC 的 WSL 是 6 顆，即 6）。記憶體看 PSI `some avg10` > 10 或
  MemAvailable < 1536 MB，任一成立就擋；`nice` 只讓得出 CPU、讓不出記憶體，所以負載不高時也可能卡，記憶體要分開擋。
  可用 `CLAUDECAT_MAX_LOAD`、`CLAUDECAT_MAX_MEM_PRESSURE`、`CLAUDECAT_MIN_AVAILABLE_MB` 調整（不是正數就用預設）。
  kernel 沒有 PSI 時只看 MemAvailable。swap 已用量照樣顯示，但不是擋下的理由：WSL2 上長駐程序的閒置分頁會一直留在 swap，
  已用量不會降，機器閒著也會被永遠擋住。
  - **macOS 上 `load_1m` 是「忙碌核心數」的一分鐘平均，不是 load average。** macOS 的 load average 遠高於機器真的
    要的 CPU：8 核的 Mac 幾乎閒置（CPU 約 90% idle）時也有 3.2–3.7，照它擋會在機器很閒時拒絕工作。macOS 因此改由
    CPU tick 算兩次讀取之間「忙碌／全部」的比例 × CPU 數，再做時間常數 60 秒的指數平均（跟上、放下的速度同
    `load_1m`）。欄位名不變，規則照舊；`status --json` 在 macOS 的頂層與 `capacity` 另帶 `load_source` 與
    `loadavg_1m`（getloadavg 的原始值，供對照）：`load_source: "cpu_busy_ewma60"` 表示數字是忙碌核心數，文字版
    `capacity:` 行印成 `load_1m=1.23 (cpu busy, 1-min avg; loadavg 3.40)`。
    忙碌核心數不會超過 CPU 數，所以預設 `max_load` = CPU 數 × 1.0 時，滿載的機器單看它也從不超載，`other` 列
    （`load_1m > max_load`）照樣放行。因此忙碌核心數 ≥ 0.9 × CPU 數時，數字改取它與 load average 的較大者；
    取到 load average 時 `load_source: "loadavg_saturated"`，文字版印成
    `load_1m=9.57 (loadavg; cpu ≥ 90% busy, 1-min avg)`。Linux 沒有這兩欄。
    上次讀取的 tick 與平滑值存在 gate 目錄的 `cpu-busy.json`：沒有狀態、狀態超過 120 秒或計數對不上時，現場取樣
    500 ms 重新起算（那一次多花 0.5 秒）。讀取只在 gate 被呼叫時發生，隔很久的兩次讀取之間的平均不代表此刻，
    所以不把它平均進來。CPU tick 讀不到就退回 load average，跟沒有這項功能時一樣。
- **有時限的工作用較低的負載上限**：kind 為 `e2e`，或指令（略過 `env`、`nice`、`timeout` 等包裝，再看穿 `npx`／`bunx`、
  `pnpm`／`yarn` [`exec`／`dlx`]、`npm exec`／`npm x`、`bun x`，以及 `sh -c` 裡的各段）實際執行的是 vitest、playwright、jest
  （啟動器帶值的選項連同值一起略過：`--dir`／`-C`、`--filter`／`-F`、`--prefix`、`--package`／`-p`、`--workspace`／`-w`、
  `--cwd`，`--opt=value` 算一個字；pnpm 的 `-w` 是 `--workspace-root`，不帶值；hook 收到的整串指令只要任一段是這些 runner，
  例如 `cargo test && npx vitest run`，整串就算有時限），load 判斷改用 `max_load × CLAUDECAT_TIMED_LOAD_FACTOR`（預設 0.7，有效範圍 (0, 1]，不合法時用預設）。
  原因：16 核的 mgpu 上 load 14–19 照樣放行，vitest（jsdom 5 秒逾時）與 Playwright E2E 在這區間會出假紅燈；
  Gradle、cargo 編譯與測試不受逾時影響，維持 `max_load`（AI-Board claude-code #7189）。`npm test` 這類只寫 package.json
  腳本名的指令看不出實際跑什麼，不算有時限。`status` 的 `limits:` 一行印出 `timed_max_load=11.20 [0.7 × max_load]`，
  `--json` 的 `limits` 帶 `timed_load_factor`、`timed_max_load`。
- **整段預留（`gate run --hold-load N`）**：長工作（例如 10 分鐘的 sit-ready）在**整段存活期間**替自己保留 N 核，
  讓新的重工等它（AI-Board claude-code #7122）。N 要是正數、不超過本機 `max_load`，否則參數錯誤（exit 2，不執行指令）。
  N 寫進持有者鎖檔的 `hold_load`（舊鎖檔沒有這欄，當沒保留）；只要持有者還活著就計入 `held_load`，不受暖機窗限制、
  不隨時間遞減，暖機窗內原有的預留另計。build／test／e2e 與 `other` 都算 `held_load`，hook 走同一條判斷。
  持有者結束、被訊號殺掉（kernel 放掉 flock，殘檔由下一個列舉者清掉）就自動釋放，不另做清理。
  在持有者底下執行的 gate（`gate run` 經環境變數 `CLAUDECAT_HOLDER_PIDS` 把自己的 `pid@started_at` 傳給子程序，
  與鎖檔的 pid、`started_at` 都相符才豁免；只有 pid 的舊格式當作不豁免，免得 pid 被另一個持有者重用時，
  留在背景的子程序誤豁免新工作的保留）不把這份保留算進去，免得自己等自己；`status` 與 fleet 回報的容量照樣扣掉每一份保留。被保留擋下時，hook 的等待提示是
  「等該持有者結束」，不是等暖機。
- **排隊等待（`gate run --wait 90s|10m|1h`）**：被擋時不退出，每 5 秒重新判斷一次，能跑就登記並執行；時間到時再問最後一次，仍被擋才印最後一次的
  `gate denied …` 並回 75，指令不會執行。用它就不必自己寫 `until claudecat gate check …; do sleep …; done`：`gate check` 通過後才另外執行的
  指令不登記，中間也可能被別的工作搶先。
  - 等待期間不登記、不預留，也沒有先來後到：有空位時，先問到的先跑。
  - stderr 開始等時印一行 `gate wait: (<原因>) no room yet, waiting up to Ns`，開跑時印 `gate wait: starting after Ns`，放棄時在拒絕訊息後印
    `gate wait: gave up after Ns; the command did not run`。沒等就能跑則什麼都不印。整段等待在拒絕紀錄裡只有一列。
  - 讀不到負載或記憶體（`resources`）也照樣等；拿不到 `admission.lock` 仍是警告後執行，和沒帶 `--wait` 一樣。
  - 只等「能不能開工」：指令開跑後自己回 75，就是它的結果，不會重跑。呼叫端外面若包了 `timeout`，等待時間也算在內。
- **`duplicate`**：hook 在負載判斷前找同目錄、同 target、同參數的執行中 Cargo 指令，找到就擋，即使機器閒置（詳見下面「`gate hook`」）。
- **沒有名額、沒有編譯鎖**：`gate run` 要開幾個就開幾個，只受上面的規則約束；不同專案的 cargo 可以同時編，同一個 target 目錄由
  cargo 自己的檔案鎖排隊。已經有人在跑 `rustc`，或有 Gradle worker 正在吃 CPU，都不再是拒絕的理由：`status` 的 `compiling`
  列出 rustc 與 CPU tick 有增長的 `GradleWorkerMain`（取樣兩次 CPU tick，預設間隔 100 ms，`CLAUDECAT_GRADLE_SAMPLE_MS`
  可改），純供參考。`CLAUDECAT_SLOTS`、`CLAUDECAT_OTHER_SLOTS` 不再有作用：設了的話，文字版 `claudecat status`
  在 stderr 印一行提示（不進 `--json`）。
- **預留（暖機窗內）**：剛起動（預設 60 秒，`CLAUDECAT_RESERVE_WARMUP_SECS`）的工作還沒把資源用出來，gate 先替它預留估計值；
  暖機後的實際用量已在 `load_1m` 與 `MemAvailable` 裡，不再重複預留。誰在預留：`gate run` 的持有者（登記在 gate 目錄的
  `run-<pid>-<隨機>.lock`，數量不設上限；換版前起動、還沒結束的舊 `slot-N`／`other-N`／`compiler-*.lock` 也算）加 hook 的放行紀錄。
  - 提早放行：只含 Gradle 的 hook 放行紀錄，還要指令文字看得出它唯一的 Gradle run 在整串指令獲准時就立刻開跑（前面各段
    只是指定值／重導向，或 `cd`、`export`、`echo`、`pwd` 這類即時指令；任何命令／程序替換 `$(`、反引號、`<(`、`>(`，
    或 heredoc、lex 解析失敗，一律算可能拖延），過了起動寬限（預設 10 秒，`CLAUDECAT_GRADLE_CLIENT_GRACE_SECS`）後，
    若本 uid 已看不到 Gradle 用戶端 JVM（`GradleWrapperMain`／`GradleMain`，跟指令同生同死；daemon 與 worker 不算），
    就視為跑完、不再預留。看不出來的（`sleep 30 && ./gradlew test`、`./gradlew build && ./gradlew test`，或舊版寫的列）
    比照 cargo 按整個暖機窗預留：時間戳是整串指令獲准時蓋的，「沒有用戶端」也可能是「還沒輪到 Gradle」（#36）。
    短的 Gradle 指令不會再把下一支擋滿整個暖機窗。
  - 記憶體：gradle 3072 MB、cargo 1536 MB、`other` 1024 MB（`CLAUDECAT_RESERVE_GRADLE_MB`、`CLAUDECAT_RESERVE_CARGO_MB`、
    `CLAUDECAT_RESERVE_OTHER_MB`）；`MemAvailable` 扣掉預留後不夠新指令的估計值就拒絕（`reserved`）。Gradle **測試**
    （gradle／gradlew 帶 `test` 或 `*:test` 任務；`-x test` 這類選項值不算）的 Gradle 預留是「fork 數 × 3072 MB」：fork 數取
    `-PtestForks=N`（或 `-P testForks=N`），沒寫就照 build 的預設——本機 MemTotal ≥ 8192 MB 且 ≥ 4 CPU 取 2，否則（含讀不到）取 1。
    原因：2 個 fork 的後端測試在 mgpu 實測尖峰約 5.4 GB，固定 3 GB 低估（2026-11-23，AI-Board claude-code #4781）。
    拿掉 other 池後，派工沒有數量上限，風險在記憶體（gpu 上 other 的 RSS p50 1.6 GB、p90 6.9 GB、最大 12 GB），
    所以 other 的 holder 在暖機窗內各留 1024 MB，新的 other 要過 `reserved`。
  - 負載：cargo `max(2.0, cpus × 0.25)`（16 核 → 4.0、6 CPU → 2.0）、Gradle `1.0 × fork 數`（非測試 Gradle＝1）、其他 0
    （`CLAUDECAT_RESERVE_CARGO_LOAD`、`CLAUDECAT_RESERVE_GRADLE_LOAD`；預設值暫定，等 `gate usage` 的量測校正）。
    在窗內線性遞減：經過 t 秒時計入「估計值 × (1 − t／窗長)」，大致跟上 `load_1m` 反映實際負載的速度，窗尾不重複計、
    窗後不漏計，幾秒的短指令也不會把預留卡滿 60 秒。
- **hook 放行紀錄**：`gate hook` 放行的建置／測試指令是由 Claude 直接執行，不會登記持有者，所以 hook 在放行時會在 gate 目錄的 `admitted.jsonl` 追加一行 `{ts, session, toolchains}`，Gradle 測試多於 1 fork 時另帶 `gradle_forks`，指令文字看得出唯一的 Gradle run 立刻開跑時另帶 `starts_at_once`（兩欄同樣不寫即預設：fork 算 1、`starts_at_once` 算 false；舊版寫的列沒有這些欄，照預設讀；不含指令文字），在同一個暖機視窗內與持有者一樣按 toolchain 計入預留（`reserved=` 與 `status` 都會顯示），讓同一輪同時發出的 `cargo test` 與 `./gradlew test` 不會都通過、也讓直接執行的 Gradle 暖機期可見。超過暖機視窗的列忽略並在下次寫入時清除，最多保留 64 列。檢查與寫入由 `admission.lock` 序列化（等候上限約 50 ms）；鎖逾時或任何 I/O 錯誤時**不記錄放行紀錄，但判斷照常**：hook 用鎖外的快照（連同其中讀到的持有者與放行紀錄）決定放行或拒絕，資源不夠一樣擋，不是一律放行（見下面「共用臨界區」）。被拒絕的指令、`gate check`、`gate run`（已登記持有者）都不寫入。同一個 session 對同一 toolchain 的新紀錄會取代舊紀錄（循序執行的指令不會累積預留；不同 session、不同 toolchain 各自保留）；時間戳在未來的列與同列重複的 toolchain 一律忽略或只算一次。取捨：hook 放行後實際沒執行的指令，其預留會留到暖機視窗結束。
- **共用臨界區**：hook 與 `gate run` 的「檢查→登記」都在 `admission.lock` 內完成：鎖內重新列舉持有者與放行紀錄、判斷、登記
  （hook 寫一行 `admitted.jsonl`；`gate run` 把登記檔換成正式名稱），所以同一輪同時發出的兩個 cargo 不會都看到「還有餘裕」。
  hook 等鎖至多 50 ms，等不到或拿鎖時出錯，就用鎖外的快照判斷、不記錄；`gate run` 等至多 2 秒，逾時（或拿鎖時出錯）印一行警告後**不經判斷**直接執行，
  拿得到鎖但登記寫不進去時也是警告一行後執行。Gradle 的 CPU
  取樣留在鎖外。因預留而起的拒絕，hook 的等待提示是「等暖機過（最多 N 秒）」。
- **登記是鎖，不是公告**：`gate run` 的登記用 `flock`，程序死掉時由 kernel 釋放，不會留下過期紀錄；鎖檔記著持有者的 pid 與指令，
  「誰在跑」就是從鎖算出來的。被 SIGTERM 的 `gate run` 沒有訊號處理，會留下殘檔：下一個列舉的 claudecat 清掉它，不計為持有者。
  gate 目錄權限 `0700`；換版前建立的目錄若權限過寬，`status` 會提示。
- **兩個入口，同一套門檻**：
  - shell 與派工腳本呼叫 `claudecat gate check`，用 exit code 回答；
  - agent 直接下的指令，經 cort 的 `PreToolUse` hook 轉交過來。Claude Code、Codex、Kimi 三邊都裝了
    cort 的 hook，所以委派出去的模型也管得到。轉交有時間上限，ClaudeCat 不在、逾時或出錯一律放行。
- **內部錯誤**：讀不到負載與記憶體時擋住（exit 75，原因 `resources`），因為沒有數字就分不出閒置的機器和正在 swap 的機器；
  gate 目錄建不起來等錯誤則放行，只印一行警告。

## 輔助

- 被擋下時說清楚在等什麼：現在的負載、記憶體壓力（PSI、MemAvailable）與 swap、誰在跑（`gate run` 的持有者）、哪些編譯程序在跑、從什麼時候開始；因預留而起的拒絕會說明最多還要暖機幾秒。
- 以低優先序（`nice`）執行重工，使用者的終端機保持順暢。
- 一個指令看整台機器的現況，人和 agent 看到的是同一份；包括 Codex 工作結束後留下來的孤兒
  `app-server-broker`／`codex app-server`（每組約 45 MB，不會自己結束），以及它們屬於哪個工作目錄。
  孤兒的判定是「parent 已不是 codex-companion」，不是「parent 是 pid 1」：WSL 會把孤兒交給
  session 自己的 `/init`，它的 pid 不是 1。
  只回報，不自動收掉。

## 介面（建置中）

| 指令 | 用途 | 回答 |
|---|---|---|
| `claudecat gate check [--kind build\|test\|e2e\|other]` | 腳本與 shell 問「現在能不能開工」 | exit 0 可以；**exit 75**（EX_TEMPFAIL）＝排隊，原因印在 stderr |
| `claudecat gate run [--kind …] [--hold-load N] [--wait 10m] -- <cmd>` | 登記、判斷，以 `nice` 執行，結束時註銷；`--hold-load` 在整段存活期間保留 N 核；`--wait` 被擋時排隊等，等到能跑就跑 | 指令本身的 exit code；被擋回 75（帶 `--wait` 則是等到時間用完才回 75）；`--hold-load`、`--wait` 不合法回 2 |
| `claudecat status [--json]` | 整台現況：負載、記憶體壓力（PSI、MemAvailable）、swap、容量（`capacity`）、`gate run` 持有者、編譯程序、孤兒 Codex broker | 只回報 |
| `claudecat gate usage [--json] [--days N]` | 彙總 `gate run` 的實測用量，供校準預留記憶體與門檻 | 無記錄時輸出空表、exit 0 |
| `claudecat fleet [--json]`、`claudecat fleet pick …` | 各機器的容量一張表；列出放得下一件工作的機器（見下面「Fleet」） | 沒有機器合適時 exit 1 |
| `claudecat gate hook` | 由 cort 轉交 Bash payload，從 stdin 讀 `tool_input.command` | 重工被擋時 stdout 一行原因與重試指示、exit 75；其他情況安靜放行 |
| `claudecat gate install` | 透過 `cort hook-gate set` 安裝目前的 ClaudeCat | 原樣顯示 cort 輸出與 exit code |
| `claudecat gate uninstall` | 透過 `cort hook-gate clear` 移除轉交 | 原樣顯示 cort 輸出與 exit code |

負載門檻依本機資源推得（`claudecat status` 的 `limits:` 一行列出數值與依據）：負載上限 = CPU 數 × 1.0
（NUC 的 WSL 是 6 顆，即舊值 6），讀不到 cpuinfo 時退回 6。門檻用 `CLAUDECAT_MAX_LOAD`、
`CLAUDECAT_MAX_MEM_PRESSURE`、`CLAUDECAT_MIN_AVAILABLE_MB` 覆寫（不是正數就用推得值或預設）；預留用
`CLAUDECAT_RESERVE_WARMUP_SECS`、`CLAUDECAT_RESERVE_GRADLE_MB`、`CLAUDECAT_RESERVE_CARGO_MB`、
`CLAUDECAT_RESERVE_OTHER_MB`、`CLAUDECAT_RESERVE_CARGO_LOAD`、`CLAUDECAT_RESERVE_GRADLE_LOAD`、
`CLAUDECAT_GRADLE_CLIENT_GRACE_SECS` 覆寫；有時限工作的上限比例用
`CLAUDECAT_TIMED_LOAD_FACTOR`（(0, 1]，預設 0.7）。
`CLAUDECAT_SLOTS`、`CLAUDECAT_OTHER_SLOTS` 不再有作用。gate 目錄是 `CLAUDECAT_GATE_DIR`，否則
`$XDG_RUNTIME_DIR/claudecat/gate`，再否則 `/tmp/claudecat-<uid>/gate`。`gate check` 只回答「現在能不能開工」，
不登記；要讓 `status` 與 fleet 看得到這件工作，重工本身要經 `gate run` 執行（hook 放行的建置／測試
另有放行紀錄，只在暖機窗內可見）。

`claudecat` 自己被殺時，登記會由 kernel 釋放，但子程序不會跟著結束，所以派工端逾時要殺整個
process group。`gate run` 會原樣回傳子程序的 exit code；子程序自己回 75 時只看 exit code
分不出是排隊，要看 stderr 有沒有 `gate denied`；要排隊就用 `gate run --wait`。

`gate hook` 會辨識引號、跳脫字元、`#` 註解、開頭的重導向（`2>log cargo test`）與 shell 分段符號；各段略過前置變數設定、`nice`、`timeout`、
`env`、`exec`、`command` 後，將 Cargo 的 build/test/clippy/check/bench/run/doc/nextest
和 Gradle 指令視為重工。多段中有 test、bench 或 nextest 時，以測試門檻判斷；`gate run` 那段
已有自己的排隊機制，不再重複攔截。heredoc（`<<EOF` 到結束行）的內容是資料，不當成指令。無法解析的指令放行。已知漏網包括 `$(…)`、反引號、
`bash -c`、`make`／`just` 包裹的指令，以及腳本檔內的重工。

`gate hook` 也會在負載判斷前找同目錄、同 target、同參數的執行中 Cargo 指令；找到就回報 duplicate，
即使機器閒置也會擋。Gradle 不做重複比對。target 只依 `--target-dir`、`CARGO_TARGET_DIR` 或預設目錄估算，
只可能漏抓、不會因此誤擋；一般 Cargo 程序的 `environ` 讀不到時也可能漏抓。目錄先做字面比對，只有不相等時才對新指令目錄
呼叫一次 `canonicalize`；無回應的網路檔案系統可能讓 hook 超過 cort 的 200 ms 時限而放行。
duplicate 訊息的 `since` 只用於 `gate run` 持有者，不用於一般 Cargo 程序。

被擋的重工會記在 `$CLAUDECAT_GATE_LOG`；未設定時依序使用
`$XDG_STATE_HOME/claudecat/gate-denies.jsonl` 或 `$HOME/.local/state/claudecat/gate-denies.jsonl`。
目錄權限為 `0700`、檔案為 `0600`。每列只含時間、session 與 Cargo 指令身分的短雜湊、子命令及原因；
不記指令文字、路徑或原始 session id。Gradle 也會記 deny，但不計重試。相同 session 的 Cargo 指令
反覆被擋時，hook 從第二次起提示重試次數；並行寫入與壓縮可能讓次數成為近似值。
超過七天的列會在**下一次寫入或執行 `claudecat gate log`** 時清除；長時間沒有這兩種操作時舊列仍會留著。
`claudecat gate log [--json] [--days N]`（預設七天）彙總各原因與子命令的 deny 次數、重試分布及放行前等待秒數。
比對執行中 Cargo 指令時，若目錄位於無回應的網路檔案系統，目錄解析可能超過 cort 的 200 ms 時限而放行。

deny 列另外帶 `mem_available_mb`、`psi_some_avg10`、`load_1m`（被擋當下的數字；舊列沒有這幾欄，仍可讀），
供日後校準門檻。

`gate check` 與 `gate run` 的拒絕同樣寫進 deny log（`sub` 為 `check:<kind>`、`run:<kind>`，並帶 `reserved_load`、`need_load`），
放行不寫；換版前因 `slots`、`compiler`、`compiler-lock` 被擋的舊列，`gate log` 照樣彙總。

`gate run` 結束時還會往 `$CLAUDECAT_GATE_USAGE_LOG`（未設定時與 deny 記錄同目錄的 `gate-usage.jsonl`）
追加一列用量，同樣 `0600`、七天清除。取樣執行緒每 `CLAUDECAT_USAGE_SAMPLE_MS`（預設 2000）毫秒走一次
子程序樹（由 `/proc` 的 ppid 往下），加總 `VmRSS` 取峰值；起跑初期會以 50 ms 起倍增的間隔多取幾次，
短工作也有讀數。每列欄位：`ts`、`session`（目前恆為 null）、`toolchain`（`cargo`|`gradle`|`unknown`）、
`class`（`test`|`build`|`compile`|`other`）、`kind`、`wall_secs`、`peak_rss_mb`、`gradle_family_rss_mb`（僅 Gradle：另含已脫離行程樹的 Gradle daemon／worker／Kotlin daemon，同使用者所有 Gradle JVM 的峰值總和）、`cpu_secs`（含已回收的子孫行程）、
`exit`，以及起跑與結束時的 `start`／`end`：`mem_available_mb`、`psi_some_avg10`、`load_1m`、`swap_used_mb`。
不記指令文字。`class` 由 argv 推得（看穿 `sh -c`）：Gradle 的 test／check／`*Test`／`--tests` 為 `test`，
`build`／`bootJar` 等為 `build`，`compile*`／`classes`／`assemble`／`jar` 為 `compile`（同時出現時 test > build > compile）；
Cargo 的 test／nextest／bench 為 `test`，build／check／clippy／doc／run 為 `build`。取樣失敗一律略過，
結束後最多多等 50 ms 收取樣緒。`RSS` 含共享頁，會略高於獨佔量。測試可用 `CLAUDECAT_USAGE_PID_ROOT` 讓取樣讀真的 `/proc`，
閘門自己的數字仍讀 `CLAUDECAT_PROC_ROOT`。
`claudecat gate usage [--json] [--days N]`（預設七天）依 (toolchain, class) 彙總次數、`peak_rss_mb` 的 p50／p90／max、
`wall_secs` 的 p50／p90 與 `cpu_secs` 平均。

安裝轉交需有 cort 的 `hook-gate` 子指令；`gate install` 與 `gate uninstall` 不直接修改 cort 設定檔。

## 艦隊日常操作

### 確認收件身分與連線

`fleet inbox` 比對 `TMUX_PANE` 和本機註冊的專案目錄。以包含工作目錄的最深層目錄為準，同一目錄可有多個 session。兩者不一致時，在查收訊息或啟動 Codex 前停止，印出可選的 `--session`。不會跟著其他使用者切換的 tmux 前景視窗改收件人。

```sh
claudecat fleet inbox --session ccgpu --board claude-code --json
claudecat fleet ssh status --host i5940R3070 --json
claudecat fleet tools --host i5940R3070 --check-ssh
claudecat fleet wake-timer history --host i5940R3070 --limit 10
```

#### 查漏收與指定工作視窗

```sh
claudecat fleet inbox doctor --session ccgpu --board claude-code
claudecat fleet inbox doctor --host i514400RTX4060Ti --session ccgpu --json
claudecat fleet inbox target --session ccgpu
claudecat fleet inbox target --session ccgpu --pane %6
```

`doctor` 唯讀查登記、巡檢角色、收件名、reader、板與回條狀態，並列出工作 pane。指定遠端主機時才透過 SSH 到該機執行。別名比對取自執行指令的環境，無法據此推斷另一個 pane 的環境。未設 `wake_on` 只會手動收件。未設 squad 仍可直接收件，但沒有小隊總管可供升級。請先查 `fleet sessions --json`，避免用不完整的 `sessions set` 覆寫整列。

在目標 Linux 主機先預覽，確認主機、session、視窗、程式與工作目錄後，才在 `target --session ccgpu --pane %6` 後加 `--apply`。範例的 `%6` 要換成該機當下的 pane ID。設定僅存本機，不改 Claude 自啟視窗，也不會開啟 `wake_on`。用 `fleet inbox target --session ccgpu --clear --apply` 解除綁定。自動選擇只接受與登記目錄相同的唯一候選（列有 `--window` 時只在該視窗裡選；清單仍列出全部候選），首次巡檢會記住身分。巡檢仍會避開使用中的 session、草稿和對話框。

綁定認的是同一個位置，不是同一個程序：

- **同一個 pane 裡重開的 Claude／Codex** 自動接上，指定的或自動記住的都一樣。條件是主機、session、tmux server、視窗與 pane 的 ID、pane 的 shell、程式種類和工作目錄都沒變。下一輪巡檢或監聽會把綁定更新成新的 pid。`doctor`、`status` 和 `target` 預覽只顯示可投遞，不寫檔。同一輪兩次讀取之間重開的，那一輪不打字，下一輪再送。
- **`fleet ensure` 自己啟動的 Claude**，在補完後的檢查確認還在時，若原綁定的 pane 已不存在（或 tmux server 已換，例如重開機），綁定改到新的 pane，ensure log 該列的 detail 有 `board: delivery follows to %N`。只限原綁定屬於該列的視窗（列沒有 `--window` 時不限）且程式相同。指定到別的視窗或別種程式的，是人的選擇，不動。
- **其他情況**（pane 重建、換程式、換目錄）仍是 `target-changed`，不會改送旁邊的 pane，請重新預覽與指定。這種狀態持續時會發通知，見「收不到板上訊息的通知」。

#### 收板輪詢與艦隊總覽

```sh
claudecat fleet inbox watch --session ccgpu --board claude-code --once
claudecat fleet inbox watch --session ccgpu --board claude-code --interval 60 --max-backoff 600
claudecat fleet inbox status --host .
claudecat fleet inbox status --squad bsr --json
```

預設只觀察。前景執行用 Ctrl-C 停止，重跑即可恢復。Linux 和 macOS 都能查收，不需要 systemd。同一台每個 session 只允許一個程序。預設查 `wake_on` 的板，若未設定則查所有板。輪詢間隔以秒計，失敗時加倍至退避上限，成功後恢復原間隔。

每輪先接續上次的位置，補齊中斷期間的訊息，再查 `pending`，之後持續監聽到下一輪，有新訊息就提早處理。監聽約每 20 秒看一次板（`--interval` 較短時依 `--interval`），兩輪至少隔 5 秒。`--once` 只補齊和查詢，不監聽。

- **不漏、不重複**：用 `llm4cc board wait --no-receipt` 監聽，不移動任何人的回條。先存待辦編號和時間，再推進監聽位置。中途當掉時會重收同一則，依「板＋編號」去重。
- **起點**：第一次先記下目前位置，再查 `pending` 補既有未讀。一次列不完的板會退回回條的位置，接著補完。沒有回條的板分不出已讀和未讀，第一次從最新 50 則中最舊的一則開始。執行中新增的板從第一則開始。每輪最多補 10 頁（每頁掃 200 則），其餘下輪接續。
- **何時移除**：有回條且未截斷的板，以 `pending` 的結果為準。沒有回條或被截斷的板，會保留已存編號。
- **監聽位置**存在資料目錄的 `inbox-watch-<session>-<範圍>.cursor`。收件名或板改變時從新的起點開始，舊檔會刪除。
- **`stream` 欄位**（`watch --once`、`doctor`、`status --json`）：`ok` 正常，`unsupported` 是 llm4cc 太舊、不支援這種監聽，`unavailable` 是連線或檔案失敗。後兩者仍照間隔查 `pending`，下一輪再試。

Linux 有 systemd 使用者管理員時，可改成背景執行。下面三條依序示範啟動、查狀態、停止。背景服務以使用者管理員的環境執行，程序失敗自動重試，停止後保留待辦。服務只維持到使用者管理員停止，重開機後要重新啟動。沒有 systemd 的機器（Mac 都是）不支援：`--start`、`--stop` 直接說明並 exit 1，`--status` 的 `service` 是 `unsupported`。這時用前景模式，Linux 原有的巡檢照常進行。

```sh
claudecat fleet inbox watch --session ccgpu --board claude-code --start
claudecat fleet inbox watch --session ccgpu --status
claudecat fleet inbox watch --session ccgpu --stop
```

**選用自動投遞**。先用 `doctor` 確認 Linux 主機的 session 已啟用、`wake_on` 及收件名一致、目標正確，且本次開機已執行過 `fleet ensure`。在前景命令或 `--start` 加上 `--deliver` 才會直接嘗試喚醒。只通知登記板上符合 `wake_on` 的訊息。監聽先把待辦編號和時間寫入本機，才取得與巡檢相同的鎖，重查登記並共用游標、提醒間隔和輸入保護。首次沒有游標時從讀者回條開始；沒有回條時，從已知最舊的未讀前一則開始，不會從板的開頭。巡檢若已先看過這個板，並把還沒讀的訊息當成歷史，監聽會退回同一個起點補叫。有回條時，巡檢每次「第一次看板」最多退回一次。沒有回條時，之後若又查到更舊的未讀，會再退回到那一則之前。重開機，或拿掉 `wake_on` 再設回，都會重新算第一次。退回後，起點之後已叫過但沒人讀的各批可能再叫一次。舊版巡檢第一次看板時沒有留下紀錄，那種游標維持不動。巡檢正在執行、目標忙碌或離線時留待下輪。停用時停止服務，再以不帶 `--deliver` 的命令重啟即可。這些操作不會變更登記或停用既有巡檢。

查詢不推進使用者回條。投遞會沿用巡檢專用的 `claudecat-ensure` 讀者。回條缺失或結果截斷時，保留已知待辦，照樣投遞已知的未讀。落後很多時每輪往前讀 200 則，可能要幾輪才叫到。沒有回條時，同一批叫過就不再叫，除非監聽又退回（見上段）。查詢失敗的那輪不送鍵。已讀、一般回覆和正式接單分開判定，現有巡檢的派工逾時未回覆提醒照舊。

`status` 不逐台連線。遠端資料來自新版 `fleet push`，含收件目標、輪詢結果和最近一次投遞流程讀板紀錄（`board_read`），不含板文或終端內容。輪詢失聯而有配置巡檢時顯示 `patrol-fallback`，需搭配最近成功時間確認是否已補查。舊版、資料缺失、快照過期、允許睡眠、回條缺失或結果截斷時，未讀數顯示 `?` 或 JSON `null`。總數不明但已知有未讀時，文字輸出會在該列下方註明。待接、處理中、逾時、已升級的來源見下節。

`status` 和 `doctor` 會說明已知的未讀為什麼不會投遞，JSON 欄位是 `undelivered`。`null` 是沒有確認過的未讀，或沒找到不投遞的理由，不保證會投遞。監聽剛收到、還沒有一次成功的 `pending` 確認的訊息可能已經讀過，不算在內。

| 值 | 意思 |
|---|---|
| `disabled` | session 已停用 |
| `no-wake-on` | 沒有設定 `wake_on` |
| `other-board` | 未讀在 `wake_on` 以外的板 |
| `no-target` | 目前找不到可投遞的視窗 |
| `no-ensure` | 有監聽要投遞，但本次開機還沒執行過 `fleet ensure` |
| `history` | 巡檢第一次看板時把它當成歷史（或即將如此），也沒有監聽以 `--deliver` 執行 |
| `history-part` | 同上，但只限較舊的部分，較新的不在此限 |
| `passed` | 巡檢的游標已越過全部已知未讀，先前可能叫過，目前不會再叫 |
| `stale` | 上次查到時有未讀，之後查詢失敗或過期，現在是否仍未讀不明 |
| `unknown` | 有未讀，但無法判斷會不會投遞，例如舊版快照、沒有監聽投遞且巡檢近期沒有讀板紀錄 |

**`status` 的派工欄位**。只讀，不建表、不寫入、不移動回條、不用 SSH。文字表依序為 `HOST/SESSION TARGET MODE WATCH LAST_OK UNREAD ACCEPT DOING OVERDUE ESCALATED OLDEST ERROR SLEEP SNAPSHOT STEP`，`?`（JSON `null`）是沒有資料或來源讀不到，絕不以 0 代替。

- **待接／處理中**（`awaiting_acceptance`、`in_progress`）：`llm4cc board dispatch list --all-boards --to …` 裡明確標記的派工，每次最多 32 個收件名，全部共用 20 秒期限。收件名與 `inbox` 查收用的相同，不分大小寫、整名比對。`one` 未接時算給每個被點名的 session，接單後算給接單人；接單人不在任何登記列時仍留在收件人名下。`each` 按各自名字計算。`done`、`cancelled` 不顯示。
- **`dispatch`**：`ok`，`unsupported`（llm4cc 或看板 Worker 太舊），`unavailable`（連線、逾時、回覆無法解讀，或該列收件名解析不出），`truncated`。非 `ok` 時相關數字為 `null`，原因印在 stderr 一行。`dispatches` 只含板、編號、`for`、狀態、接單人、時間與 `overdue`／`escalated`，不含標題、作者、證據或內文。`oldest_waiting` 是最早的未接派工（`since` 為 epoch 毫秒）。
- **逾時**（`overdue`）：未接的標記派工超過 `CLAUDECAT_DISPATCH_TIMEOUT_SECS`（預設 1800），加上巡檢仍在追蹤、超時的文字派工。同一板同一訊息有標記時以標記為準。已接單沒有期限。環境值無效、派工清單或追蹤表讀不到時為 `null`。
- **已升級**（`escalated`）：巡檢升級時寫入新表 `claudecat_fleet_dispatch_escalations`（無任何 constraint，只由巡檢建立和寫入），之後收件人回覆或原派工者取消即結案。只算未結案且沒人接單、完成或取消的紀錄。沒有小隊、表讀不到，或小隊監看的任一板在 `report_stale_min` 內沒有新版巡檢完成檢查的紀錄時為 `null`。寫表失敗不影響通知，下一輪補寫，補完前為 `null`。結案沒寫進去時仍會列為已升級，收件人再回覆一次即可。新版巡檢上線前已升級的派工沒有紀錄，不在內。
- **`step`**：依序取第一個符合的 `disabled`、`asleep`、`no-snapshot`、`stale-snapshot`（後兩者限遠端列）、`read-failed`、`escalated`、`overdue`、`awaiting`、`in-progress`、`unread`、`no-receipt`、`not-watching`（限期內沒有成功的監聽或讀板）、`unknown`（任一數字未知）、`clear`。只有所有數字都是已知的 0 才是 `clear`。停用、睡眠或快照過期的列仍保留看板上查得到的派工數字。

#### 用 ilogpipe 判讀異常

先確認執行環境的 PATH 找得到 `ilogpipe`，且已設定判讀服務所需的憑證。服務端可能記錄輸入。手動查詢只在加上 `--explain` 且偵測到異常時才會呼叫服務，不寫去重紀錄。

```sh
claudecat fleet inbox doctor --session ccgpu --explain
claudecat fleet inbox status --json --explain
```

巡檢與實際部署預設不呼叫服務。在執行巡檢或 `fleet rollout --apply` 的程序環境設定 `CLAUDECAT_ILOGPIPE=1` 即可啟用，移除或改成 `0` 即停用。每輪合併判讀一次。巡檢和部署各自在本機資料目錄的 `ilogpipe-*.json` 記錄主機與 session 的雜湊、故障類別及到期時間。連續出現的同一故障一小時內略過，判讀失敗則等五分鐘。故障類別改變（例如 SSH 連續三輪不通），或上一輪已消失又再發，下一輪即可判讀。分批部署只更新本批主機的紀錄。

判讀器只收到固定的異常種類和數量，不含主機名、路徑、板文或終端內容。輸入上限 8 KiB，輸出上限 64 KiB，最多等十秒。建議只寫入 stderr，保留原始 JSON 和退出碼。判讀器缺失、逾時或回覆無效時，仍可看原診斷。建議不會觸發重啟、部署、發板、送鍵或更新回條。

CI 的判讀獨立執行。只有檢查失敗才會將失敗項目、退出碼和錯誤統計交給判讀器，每份日誌最多統計前 8 MiB。只有 `RETRYABLE` 會讓失敗項目各重跑一次，重跑全部通過才轉綠。CI 摘要和看板通知不轉貼模型原文。

#### 連線與歷史

- `ssh status` 用登錄的主機和埠實際登入，連線失敗回非零。未能檢查的狀態顯示 `unknown`。它分別列出監聽、WSL SSH 守護程序、通知單元檔案、兩種未解除告警。通知單元缺席不影響 SSH 連通判定，`patrol check` 才檢查能否擔任巡檢機。
- `ssh status` 另外顯示執行指令的這台機器 SSH 設定是否與登記表一致（`ssh_config`：`ok`、`missing`、`differs`，`ssh config` 會拒絕時是 `conflict`，登記表讀不到是 `unknown`）。不一致時附上要執行的指令（JSON 欄位 `ssh_config_fix`），`conflict` 和 `unknown` 附原因（`ssh_config_reason`）。結束碼不受影響。
- `ssh config` 從 `fleet hosts` 和 `fleet nick` 產生本機的 SSH 設定，讓直接打的 `ssh`、`scp`、`rsync` 和走 SSH 的 git 也用登記的位址、使用者和埠。主機名、小寫主機名、小名和位址都可以用，命令列指定的使用者或 `-p` 仍然優先。埠跟著位址走，所以用其他使用者登入同一位址（`ssh 別人@位址`）也會走登記的埠。中文等非 ASCII 小名在 Mac 等機器上可能被 ssh 拒絕（會略過並在 stderr 註明），英數小名則都能用。

```sh
claudecat fleet ssh config                    # 預覽差異，不寫入
claudecat fleet ssh config --apply            # 寫入，登記表變更後重跑即更新
claudecat fleet ssh config --remove --apply   # 移除
```

- `~/.ssh/claudecat.conf` 整檔由 claudecat 管理，請勿手改。`~/.ssh/config` 只在最前面加一行 `Include ~/.ssh/claudecat.conf`，其餘位元組和權限不變。設定檔是符號連結時改寫連結目標。修改既有的 `config` 前，會先備份成 `~/.ssh/.claudecat-backup-config-<時間戳>` 並印出路徑。`--remove` 只拿掉這一行和有 claudecat 標頭的檔案；檔案不在或不是 claudecat 寫的，就兩者都不動並註明。
- 寫入前用 `ssh -G` 驗證一份副本，寫入後再驗證實際檔案，失敗就還原。沒有安裝 ssh 時會註明並略過驗證。`Match exec` 的命令一律不執行。
- 以下情況拒絕執行，不寫入並回非零：
  - 登記表讀不到或是空的，登記值或小名含空白或 SSH 設定語法。
  - 名稱是 `localhost`、別的 IP 位址，或本機自己的主機名卻登記給別台，或兩台主機用到同一個名稱（不分大小寫）。
  - `config` 或它 `Include` 的檔案裡，比 `Host *` 窄的 `Host` 或 `Match` 會把這些名稱帶到別處（`HostName`、`User`、`Port`、`ProxyJump`、`ProxyCommand`）。`Host *` 視為預設值，登記的設定優先。可能套用到這些名稱的 `Match exec` 區塊只要設了其中任一項就拒絕，因為命令不會執行，無從判斷。
  - 套用後某個名稱的 `ProxyJump` 或 `ProxyCommand` 會跟原本不同（含系統的 `/etc/ssh` 設定），或既有的 `Include` 會讀到備份檔。
  - 要寫入的目錄可由他人寫入，或檔案在寫入前被改過。
- **同一個區網的兩台先走內網**（#54）。兩台都登記同一個 `lan-` 開頭的能力時，互相的設定會多一行 `ProxyCommand`：先試對方在區網的位址，連不上才走登記的位址，最多多花約 2 秒。`ssh`、`scp`、`rsync`、git 和 claudecat 自己都適用，其他機器的設定不變。
  - 登記：`claudecat fleet hosts set <主機> user@addr[:port] --cap lan-home`（`--cap` 會整組取代，原有的要一起寫），再到兩台各跑一次 `ssh config --apply`。
  - 位址不登記，每次用 `<主機名>.local` 查，換了位址也不用改。只採用區網的私有位址。
  - 主機指紋仍照登記的位址核對，內網位址換成別台機器時 ssh 會拒絕。
  - 對方的防火牆要准許從內網連它的 SSH 埠，沒開就照舊走登記的位址。
  - 自己的設定已經替這台指定 `ProxyJump` 或 `ProxyCommand` 時拒絕執行。要暫時跳過：`ssh -o ProxyCommand=none <主機>`。
- 不改金鑰、`known_hosts` 或主機指紋驗證。可加 `--json`。
- `tools --check-ssh` 新增 `off-path`，代表在常見安裝路徑找到可執行檔，但非互動 SSH 找不到該命令。它與 `missing` 都會回非零。快照路徑來自上次回報。
- `wake-timer history` 預設查本機，可用 `--json`。每輪結束在該機資料目錄的 `wake-history.json` 保留最近 256 筆。每次讀 1 到 100 筆，最新在前。遠端查詢需要 SSH 及支援此指令的版本。每筆有 UTC 起訖、Windows 上次喚醒、寫入結果、ensure 階段結果與當時 SSH 監聽。手動與排程執行都會留下紀錄，安裝前的資料不回填。恢復只表示兩次觀測之間由停聽轉為監聽，無法推斷誰啟動了服務。

### 部署 claudecat

在已同步的 claudecat 主工作目錄執行，先預覽再指定完整 SHA。先選一台驗證，再推全艦。

```sh
sha=$(git rev-parse origin/main)
claudecat fleet rollout --all --json
claudecat fleet rollout --all --resources
claudecat fleet rollout --host i51149R3050 --resources --json
claudecat fleet rollout --host i5940R3070 --sha "$sha" --apply
claudecat fleet rollout --all --sha "$sha" --apply
```

一般預覽只列目標，不連各機。`--resources` 會再讀取艦隊快照，可搭配 `--json`，不能和 `--apply` 一起用。它不透過 SSH 取樣，也不會自動切換部署方式。欄位顯示快照的年齡、當時可用記憶體、扣除預留後的餘裕、記憶體壓力（PSI some avg10）、swap 已用量與總量，以及取樣期間的平均換入和換出速率。

新版 Linux 主機在 `fleet push` 收集其他資料時，每隔 250 毫秒讀一次 `/proc/vmstat`，共三次。以 `pswpin`、`pswpout` 的差值、主機頁面大小和實際經過時間計算 KiB/s，取樣最多等一秒。舊版快照、macOS 未提供的欄位、計數器回退或逾時的速率會顯示 `?`，JSON 對應 `null`。超過 `report_stale_min` 的快照只顯示年齡和過期提示。

- `native-candidate` 表示取樣當時可考慮本機編譯。即使 swap 已滿，只要記憶體和餘裕達到該機門檻、PSI 未超標且沒有連續換頁，仍保留這個選項。
- `wait-or-check-compatible-binary` 會附上原因，例如兩段取樣都發生換頁、PSI 過高、可用記憶體不足，或餘裕不足以預留一次 Cargo 編譯。可等候再查，或評估平台相容的預編譯檔。
- `unknown` 表示資料不足以判斷。可先在目標機執行 `claudecat fleet push` 再查。預覽不保證此刻能編譯，實際安裝仍由 gate 依當下資源判定。

安裝要求本機乾淨且 HEAD、origin/main 和指定 SHA 相同。每台依序檢查主機名、`~/a/claudecat` 的 main 和乾淨狀態，只做 fast-forward。用 gate 編譯 release，核對暫存程式的版本後原子替換 `~/.cargo/bin/claudecat`，執行 `fleet push` 並讀回完整 SHA。已同版會略過編譯。各台同時進行，哪台做完就先印哪台；忙碌的機器最多排隊 10 分鐘等 gate（目標機的舊版還沒有 `gate run --wait` 時不等，直接失敗），單台的部署步驟限時 30 分鐘（不含事後讀回快照核對）。失敗會說停在哪一步，編譯失敗另附紀錄的最後 5 行，每行至多 300 字；逾時只知道逾時，看不出停在哪一步。個別失敗不影響其他主機，最後回非零。編譯失敗時 checkout 可能已前進，原執行檔仍在。安裝後回報失敗不會回滾，修正後可重跑。

- 目標機連不上 GitHub 時加 `--bundle`，傳送本機 main 的 Git bundle。
- 目標機記憶體不足時，單機可加 `--binary /absolute/path/to/claudecat`。只指定自己信任、平台相容的產物。仍需同步 checkout，傳輸後會比對 SHA256，再執行版本檢查。兩個選項互斥。

### 升級 Codex

```sh
claudecat fleet tools upgrade codex --to 0.178.0 --dry-run
claudecat fleet tools upgrade codex --to 0.178.0 --host i5940R3070
```

版本為範例。可用 `fleet tools pin codex X.Y.Z` 保存全艦目標，之後省略 `--to`。未指定 `--host` 時沿用 Wrangler 的全艦範圍。正式執行前先將支援此命令的 claudecat 部署到目標機。每台核對快照的主機名與路徑後，只處理解析到的那份安裝。支援 nvm、/usr/local、Apple Silicon Homebrew 的 npm 全域安裝與官方 standalone。後者使用指定版本的 GitHub Release 安裝腳本，先比對該 release 的 SHA256。來源不符或無法驗證會報錯。工具透過 gate 安裝並重讀版本，不代登入、不重啟現有對話。

### 在右側輸入 sudo 密碼

```sh
claudecat fleet sudo --host i5940R3070 --script /absolute/path/on/target.sh --dry-run
claudecat fleet sudo --host i5940R3070 --script /absolute/path/on/target.sh --pane '%6'
```

指定目標機上已審閱的 POSIX sh 腳本，使用絕對路徑。預覽只驗語法和列出 SHA256。正式執行會重新計算摘要，右側窗比對私有副本後才透過 sudo 執行。密碼只在該視窗輸入。預設從目前 pane 向右切，專案不符時用 `tmux list-panes -a` 確認 pane ID 再明示 `--pane`。原命令最多等 15 分鐘，逾時代表結果未知，先看右窗再決定是否重跑。


## Fleet（各機器的容量與 Claude session 回報）

派工前先問「哪台機器現在放得下」：每台機器把自己的快照寫進 cort 記憶用的同一個 Turso 資料庫，協調者一個指令看全局。
各機規格差距大，名額又沒辦法比（每台是照自己的 CPU 與記憶體算的），所以每台用同一把尺回報**絕對容量**。
ClaudeCat 不自動派工：`fleet pick` 只是「哪台放得下」的查詢，派工與編隊由總管機依任務決定。

| 指令 | 用途 |
|---|---|
| `claudecat fleet push` | 收集本機快照並 upsert 自己那一列；收集前，wrangler 的登入需要確認時先跑一次 `wrangler whoami`（不算在下面的期限內，見「Wrangler 版本與登入」）（整段共用一個期限，預設 10 秒、`--timeout-secs N`、N 至少 1；收集先拿到期限減 1 秒，小期限則減半，裡面每個子程序——工具探測、desired 回報、tmux pane 清單、主機名指令——至多跑「自己上限與剩下時間」較小者，逾時被殺並收割，回報的是「說不上來」而不是「不存在」（session CPU 取樣例外：永遠取滿 0.3 秒，縮短了讀到的是胡亂百分比）；主機名說不上來時什麼都不寫，只印一行 `fleet push: this machine's host name cannot be told`、exit 1，不會在佔位名下建一列；逾時錯誤會指出是收集還是請求那一段；其他失敗也是一行錯誤、exit 1；成功會清掉本機「最近一次自動 push 失敗」的 note（最新快照已送出），失敗不寫它——錯誤已印給執行的人看，計入連續失敗次數只會把顯式失敗誤標成自動失敗）。`fleet ensure` 結束時的那次 push 與被巡檢問到回報的 `fleet push` 會重讀 Windows 睡眠逾時，在期限內、距上次嘗試超過一小時、本機是 WSL 時才重讀並寫進 `claudecat_fleet_sleep`（之後那種 `fleet push` 不論是巡檢問的還是人打的都一樣；只有 gate 的自動背景 push 永不重讀，它起的子程序帶標記分得出）——剩下的時間不足以同時留 5 秒給 PowerShell 及 2 秒給寫入時不讀、也不蓋戳記，下次 push 再試並印一行 stderr；要讀之前先蓋時間戳，蓋不成就什麼都不讀，所以 PowerShell 失敗或逾時、主機名說不上來、寫入 Turso 失敗都只印一行 stderr、不改那次 push 的結果，且一小時內不會再起一次 PowerShell；只讀到一個值時另一個值讀不到就保留上次存的數（不覆寫成 NULL），`read_at` 是「至少讀到一個值的那次讀取」的日期，兩個值都讀不到時什麼都不寫|
| `claudecat fleet [--json]` | 全部機器一張表，每台一列（欄位見下）。超過 180 秒沒更新標 `IDLE`，超過報告過舊上限（全 fleet 設定 `report_stale_min`，預設 30 分鐘，見下）標 `STALE`；讀不到資源的機器標 `UNKNOWN`。表格上方另有一行常開主機的睡眠讀數（見「會不會睡著」；`--json` 是每台自己那列的 `sleep` 欄位）。本機自動 push 的失敗 note（見下「回報時機」）還在時，表上方有一行說明，本機那列的 JSON 多一個 `push_failed`（`at_secs`、`consecutive`、`kind`，資料庫回 HTTP 時另有 `http_status`；不存錯誤原文），那行以我們的詞說明失敗種類，並以 `run \`claudecat fleet push\` to see the whole error` 結尾，指明看完整錯誤的路；別台的列與表不變，note 不在時也沒有這個欄位。列表讀不到（資料庫連不到、token 被拒）時表與 JSON 都出不來，那行改印在 stderr（`--json` 的 stdout 保持乾淨）；文字版的列表是空的（還沒有機器 push 過）時同樣改印 stderr；`--json` 時本機沒有列、或本機主機名說不上來，JSON 無處放 `push_failed`，那行也改印在 stderr |
| `claudecat fleet pick [--need-mb N] [--need-load X] [--routable] [--fresh] [--checkout DIR]... [--cap NAME]... [--json]` | 依適合度列出放得下的機器：非 UNKNOWN、沒被擋（`blocked` 為空）、記憶體餘裕 ≥ N MB、負載餘裕 ≥ X 核（兩個旗標預設 0，也就是不要求）。組內負載餘裕最大者優先，同值看記憶體餘裕，再同值照主機名；組的順序是「連得到且報告新鮮 → 連得到但報告過舊 → 連不到（新鮮的在過舊前面）」，預設不丟掉任何主機。連得到指本機或在 `claudecat_fleet_hosts` 有可用列，其餘是 `no-route`；報告超過 `CLAUDECAT_FLEET_STALE_MIN` 分鐘（正整數，預設 120，其他值一行錯誤、exit 2）是 `stale`。hosts 表讀不到時每台的 route 都是 unknown（JSON `null`），stderr 印一行警告；`--routable` 去掉 no-route 的主機（表讀不到時無法奉行，exit 1），`--fresh` 去掉 stale 的。沒有任何機器合適時 exit 1 |
| `claudecat fleet pick --checkout DIR --cap NAME` | 可重複指定，每個 checkout 與 capability 都必須符合；checkout 使用 `~/…` 或本機 HOME 下的絕對路徑。未回報 checkout 或沒有可用 hosts 列的主機不符合；要求 capability 時 hosts 表讀不到則 exit 1。路徑不合法則 exit 2 |
| `claudecat fleet pick --kind gradle\|other` | **已棄用，保留一個版本。** 等於 `--need-mb 3072 --need-load 1`（gradle）或 `--need-mb 1024 --need-load 0`（other）；明寫的 `--need-mb`／`--need-load` 蓋過對應的預設，並在 stderr 印一行提示改用哪兩個旗標。提示裡的是這次實際的需求值：被蓋過的那一個照旗標的值印，照著提示改寫不會改變需求 |
| `claudecat fleet tools [--host H] [--check-ssh] [--json]` | 每台的 codex／turso／wrangler／claude（Claude Code）／agy 版本（前三者加登入狀態）一張表（只需回報；偵測到版本不一致只標 `*`，登入失效只顯示，不會自動升級或重新登入；wrangler 的登入判斷見「Wrangler 版本與登入」）。claude 與 agy 只回報版本，不探測登入（agy 沒有不花額度的探測法，`agy -p` 會跑模型），格子只有版本、沒有登入後綴。claude 是裝在那台的版本，從安裝路徑（`claude/versions/<版本>`）讀，不執行 claude，其他裝法顯示 `?`；更新前就開著的對話可能還在跑舊版。`--host .` 是本機即時收集（同 `fleet push` 的收集，本機還沒 push 過也看得到，不讀資料庫裡的舊列）。顯示中的主機過舊（`STALE`）、或該台的工具全都不知道（整列沒有 `tools`、或這些工具的版本全都沒回報出來）時 exit 1（表與 `--json` 照常印出）；其餘 exit 0。但未篩選（全部主機）時，期望睡眠（`fleet asleep`）的主機兩者都不算紅（睡著本身就是沒有新資料的原因，AGE 的 `*` 已標示）；明確以 `--host` 指定該主機時不豁免，照常算紅。沒這台主機或還沒有機器回報過時也 exit 1。`--check-ssh` 必須搭配 `--host`（`.` 同樣算）：它對該主機的 hosts 表位址發一次非互動 SSH（總逾時 20 秒），在遠端預設 shell 裡逐一 `command -v` codex／turso／wrangler／agy、找得到才跑 `--version`（不 source 任何 rc、不改遠端設定、不問登入、不送模型請求），結果寫進該列的 `ssh_check`（JSON）：`{"host": ..., "status": "ok"|"unreachable"|"timeout", "tools": {<工具>: {"status": "ok"|"missing"|"failed", "version": ...}}}`，表格則印在該主機列的下方。整體 `unreachable`（SSH 連不上／認證失敗，exit 255）或 `timeout`、或任一工具 `missing`／`failed` 時 exit 1（表與 JSON 照常印出），與上面的紅燈規則併計。工具在那台登入了、互動 shell 裡也有，但非互動 SSH 的 PATH 找不到它（nvm 只在互動 shell 初始化時就是這種）時，`tools` 的登入狀態與 `ssh_check` 的 `missing` 同時顯示。主機在 hosts 表沒有可用位址時錯誤退出並指出主機名，不猜位址。不給 `--check-ssh` 時不發任何 SSH 連線，行為與之前完全一致 |
| `claudecat fleet tools pin wrangler X.Y.Z` | 把固定版本寫入艦隊共用設定，不安裝 |
| `claudecat fleet tools upgrade wrangler [--host H] [--to X.Y.Z] [--dry-run]` | 預演或逐台更新已安裝的 npm 全域 Wrangler，詳見下方 |
| `claudecat fleet config install`、`claudecat fleet config status` | 把 binary 內嵌、repo `config/claude/` 裡的那些份（`CLAUDE.md`、`agents/` 下的 `fullstack-engineer`、`software-troubleshooter`，以及 CODER workflow skills `skills/coder-*/`），加上 repo `skills/claudecat/SKILL.md`，同步到本機 claude 設定目錄（`$CLAUDE_CONFIG_DIR` 絕對路徑，否則 `~/.claude`）：`install` 逐份寫入——不存在就寫、相同就報 `unchanged`、不同就先把舊檔按原相對路徑備份到 `<設定目錄>/backups/claudecat-config-<時間戳>/` 再寫入，一行一份；要寫的檔案若在符號連結後面（例如連到 repo checkout 的 `skills/claudecat`），就說出是哪個連結、一份都不寫、exit 1；`status` 只讀比對（`ok`／`differ`／`missing`），全部 `ok` 才 exit 0，任何 drift 或缺少 exit 1。刻意不碰 `settings.json`、`settings.local.json`、`projects/` 與 hook（hook 歸 cort），也不刪任何額外檔案；`agents/agy-reviewer.md` 由 llm4cc（ccr-config）安裝和更新。**另外管 `~/.zshenv` 的一項設定**（#53）：登入 shell（`$SHELL`）是 zsh 時，要有 `[[ -n $CLAUDECODE ]] && setopt sh_word_split no_nomatch`，讓 Claude Code 的指令像 bash 一樣拆開變數、萬用字元找不到檔案時不中斷，一般終端機不變。`install` 只在缺少時加到檔尾（先備份到同一個備份目錄），其他內容不動，檔案是符號連結就不寫、exit 1；`status` 報 `ok`／`missing`，不是 zsh 的報 `not applicable`、不算 drift |

**Wrangler 版本與登入（#20）**

先用 `claudecat fleet tools upgrade wrangler --dry-run --to 4.173.1` 檢查每台的來源、版本與計畫。預演只查快照與設定，不發 SSH、不啟動 npm、不修改目標版本。沒設定版本也沒給 `--to` 時，預演用 4.173.1 當範例，正式執行會拒絕。選定版本後可依序執行以下指令。

```sh
claudecat fleet tools pin wrangler 4.173.1
claudecat fleet tools upgrade wrangler --host . --dry-run
claudecat fleet tools upgrade wrangler --host .
claudecat fleet tools upgrade wrangler
claudecat fleet tools
```

- `pin` 寫入 `claudecat_fleet_settings` 的 `wrangler_version` 設定。`--to` 只覆蓋這一輪，兩者都只接受完整版本。正式執行會安裝指定版本，指定較舊版本也會生效。先在各機安裝支援此指令的 claudecat。
- 清單來自 fleet 快照，包括本機。過期或狀態不明的主機不操作，預期睡眠者列為 `pending-asleep`，未安裝者列為 `skipped-absent`。用 `fleet push` 補齊新快照。可從 `fleet tools --json` 的 `tools.wrangler.path` 查探測來源。先找 PATH，再找家目錄的 .local/bin、.cargo/bin 和最新有 Wrangler 的 nvm bin。macOS 最後再找 `/opt/homebrew/bin/wrangler`。
- 本機直接執行，遠端透過巡檢使用的 SSH 位址和固定命令。目標機比對主機名和完整路徑，接受 `~/.nvm/versions/node/vX.Y.Z/bin/wrangler`，macOS 也接受 `/opt/homebrew/bin/wrangler`，兩者均須指向同一 prefix 的 npm 全域 Wrangler。Homebrew formula 不處理。專案 `node_modules/.bin`、npx 快取、其他來源都不處理。專案版本由自己的 lockfile 管理。
- 同版回報 `already-current`，其餘透過 `gate run --kind build` 執行同一 prefix 的 npm 全域安裝，驗證版本並更新快照。個別失敗繼續下一台，結尾彙總，有失敗時 exit 1。若執行結果不明或快照更新失敗，先到目標機用 `fleet tools --host .` 核對，再執行 `fleet push`。
- **登入檔位置**照 wrangler 的順序：`~/.wrangler` 是目錄就只讀它；否則絕對的 `XDG_CONFIG_HOME` 下的 `.wrangler`；否則 Linux `~/.config/.wrangler`、macOS `~/Library/Preferences/.wrangler`。登入檔是其下的 `config/default.toml`。
- **有 refresh token 的登入**，`expiration_time` 只是約 1 小時的 access token 到期時間，wrangler 下次使用時自動更新，所以不按日期警示，也沒有 `EXPIRING`。
- **何時跑 `wrangler whoami`：**只在 `fleet push` 時（包括 gate 的自動 push、`fleet ensure` 結尾的 push，所以**巡檢**對主機跑 `ensure` 或要求 `push` 時也會），且登入檔有非空的 `refresh_token`、`expiration_time` 已過。同一份登入檔 24 小時最多一次（有效、無效、說不上來都算；判為無效後登入檔有改寫、換了登入檔，或系統時鐘往回調時，會提早再跑），結果與時間存在資料目錄的 `wrangler-login-probe.json`。它**會連網，成功時 wrangler 會改寫登入檔**（換發 token）。最多 45 秒（比 wrangler 自己換發請求的 30 秒長，不會在換發途中殺掉它），不佔 push 與其他探測的期限，所以那一次 push 會比平常久。執行時在家目錄、stdin 關閉（不會互動登入或開瀏覽器），並移除 `CLOUDFLARE_API_TOKEN`／`API_KEY`／`EMAIL`（含 `CF_` 舊名）、`CLOUDFLARE_AUTH_PROFILE`、API base URL 等會換掉受測登入的變數。輸出含 email 與帳號，只用來判斷，不儲存、不回報、不印出；也關掉 wrangler 自己的日誌檔（`WRANGLER_WRITE_LOGS=false`）。「無效」只在 wrangler 說沒有登入，或認證伺服器以 HTTP 400／401 拒絕 refresh token 時成立；伺服器錯誤、連不到、逾時都是「說不上來」。結果只對當時那一份登入檔有效，「無效」在該檔之後有任何改寫就不再沿用。
- **判斷：**無效時 `fleet tools` 顯示 `Wrangler login INVALID` 與實測日期、JSON 有 `wrangler_attention`，巡檢把正常列改列為 `attention`（保留原有錯誤及退出碼）；請 owner 在該主機執行 `wrangler login`。重新登入後，舊的「無效」即失效。日期已過但沒有「有效」結果時，只在 `fleet tools` 顯示 `Wrangler login unverified`（JSON 是 `wrangler_unverified`），巡檢不列。
- **沒有 refresh token**（`logged_in` 是 `false`）仍按 UTC 到期日顯示 `EXPIRED` 或 30 天內的 `EXPIRING`，JSON 有 `wrangler_attention`，巡檢列 `attention`。`logged_in` 說不上來時不按日期警示。升級不代登入、不傳送憑證。

表的欄位：

| 欄位 | 意義 |
|---|---|
| HOST、NICK、STATE、AGE | 主機、小名（`fleet nick` 設的，沒設是 `-`；中日韓字以兩格寬對齊）、狀態（`ok`／`IDLE`／`STALE`／`UNKNOWN`；標了期望睡眠（`fleet asleep`）的主機在狀態後加 `(expected asleep)`，表下另有一行 `ASLEEP <host>: expected asleep…` 帶上它的 note，`STALE` 在這種主機上就是睡著，不是待現場處理的故障）、資料年齡 |
| CPUS、MEM_GB | CPU 數、記憶體總量（GB） |
| LOAD | `load_1m/max_load` |
| HEADROOM | 負載餘裕（核，不小於 0）。近似值：Linux 的 load 含 D 狀態，WSL2 看不到 Windows 主機的負載；macOS 的 `load_1m` 是忙碌核心數的一分鐘平均（見「管理」的門檻） |
| FREE_GB | 記憶體餘裕（GB，一位小數）：可用記憶體扣掉暖機預留 |
| BLOCKED | 此刻會擋下一件 build／test 的原因（`load`、`memory`），逗號分隔；`-` 表示不擋 |
| WARM | 暖機中的工作數 |
| RUN | `gate run` 的工作數（登記的持有者，JSON 的 `holders`）。一件工作底下有幾個編譯程序在跑，都只算一件 |
| COMP | 編譯程序數（rustc、吃 CPU 的 Gradle worker，即 `status` 的 `compiling`；JSON 的 `compiling`）。純供參考，不參與判斷 |
| SESS | 執行中的 Claude session 數 |
| MISS | 期望清單（`fleet sessions`）裡缺 Claude 的列數（missing、failed、attended、running-elsewhere、indeterminate）；`-` 表示那台沒回報；`IDLE`／`STALE` 列的值是最後回報值，帶 `*` |
| NORC | 期望清單裡 Claude 在跑、但列上要求的 `--remote-control` 沒開的列數（`no-rc`，例如 Claude 新版自己重啟後 RC 會掉）；`-` 表示那台沒回報；`IDLE`／`STALE` 列的值是最後回報值，帶 `*` |
| BUILD | 那台 claudecat 是從哪個 commit build 的（前 7 碼；build 時 `src/`、`Cargo.toml`、`Cargo.lock`、`build.rs` 與 HEAD 不同就加 `-dirty`，沒有 git 時是 `unknown`）。取自那台最後一次回報；`-` 表示那台的版本還不回報這一項，`?` 表示回報的值看不懂。`claudecat --version` 也印同一個 commit（完整 40 碼） |

RUN 與 COMP 是兩個數字，不相加。`-` 表示這一列說不上來，不是 0：`IDLE` 與 `STALE` 的列兩欄都是 `-`（機器沒在回報，現在跑著什麼不得而知）；表下另有一行說明 `STALE`：超過上限沒有報告，現在的情況一無所知（`STALE` 列的 LOAD、HEADROOM、FREE_GB、SESS、MISS、NORC 都是最後回報值，帶 `*`；`IDLE` 列的這幾欄同樣是最後回報值，同樣帶 `*`）；
WARM、RUN 在沒有 `capacity`、`holders` 的舊版列也是 `-`（舊版列的 COMP 照它的 `compiling` 顯示）。

名額不再是任何地方的判斷依據，表裡也沒有這一欄。`fleet --json` 每台一個物件，欄位是 `host`、`os`、`state`（`ok`／`idle`／`stale`／`unknown`）、
`updated_at`、`age_secs`、`cpus`、`mem_total_mb`、`load_1m`、`max_load`、`load_headroom`、`mem_available_mb`、
`mem_headroom_mb`、`blocked`、`warming`、`holders`、`compiling`、`sessions_busy`、`sessions_total`、`sessions_unsupported`，
有小名時另有 `nick`；標了期望睡眠時另有 `asleep_expected: true`，有 note 時另有 `note`（沒標或標了沒給 note 都不寫這兩個鍵）；有回報期望清單時另有 `desired_missing`、`desired_no_rc`（MISS、NORC）；`build` 是 BUILD 的完整值，舊版的列是 `null`。
有回報工具時另有 `tools`，裡面是 `codex`、`turso`、`wrangler`、`claude`、`agy` 五項，各有 `version`（原始第一行）、`path`（探測實際用的絕對路徑；表格不顯示，只在 `--json` 出現，找不到該工具時省略）、`logged_in`、`login_expires_at`，wrangler 另可有 `login_probe`（`at`、`result`：`valid`／`invalid`／`unknown`，24 小時內的 `whoami` 結果），回報不到的欄位省略、找不到該工具的機器是 `null`；claude 與 agy 只有 `version` 和 `path`，不回報登入。這兩項另分三態（以 agy 為例）：舊版（還沒回報 agy 的 build）寫的列沒有 `agy` 這個鍵（表格是 `-`，`fleet --json`/`fleet tools --json` 也不寫出這個鍵）、本機沒裝是 `null`（表格 `absent`）、有裝但探測失敗或逾時是 `{}`（表格 `?`）；`fleet tools` 表格裡 `-` 表示那台那個工具沒回報：整列沒有 `tools` 時每欄都是 `-`；還沒回報 claude 或 agy 的舊版 build 的列只有那一欄是 `-`；本版 build 的列這兩欄永遠不會是 `-`（沒裝是 `absent`、探測失敗是 `?`）。`fleet tools --json` 的陣列與 `fleet --json` 相同，只是這一欄的用法一樣。以 `--check-ssh` 檢查過的列另有 `ssh_check`（非互動 SSH 的結果，形狀與 exit 語意見上面 `fleet tools` 一列），其餘列不寫這個鍵。每台另有 `supervisor`（監督的 AFK 狀態，讀 cort 的那一份，欄位見下面「監督在不在」一節；同一個值抄進每一列，不包在頂層，以免破壞照陣列解析的讀者）；`fleet sessions --json` 每列同理。`sleep` 只出現在常開名單讀得到、且該台在名單上時：會睡是 `{"state":"will_sleep","idle_secs":<秒>,"which":"sleep"|"hibernate","unattended_secs":<秒>|null}`（取睡眠與休眠兩個逾時裡短的那個，平手是 `sleep`），兩個逾時都是從不（`0`／`0`）是 `{"state":"never","unattended_secs":…}`，設定讀不到（沒有讀數、或這兩個逾時有一個不知道）是 `{"state":"unknown","unattended_secs":…}`，絕不當成 `never`；`unattended_secs` 是無人看管睡眠逾時（秒，讀到是 `0` 就是 `0`、不知道是 `null`），每台有讀數的主機都帶著（沒有讀數時是 `null`），但它不決定 `state`：Windows 只在機器被喚醒後沒人用時才套用它，不是閒置入睡的一種，睡眠與休眠都是從不、無人看管逾時有設定的機器照樣整天醒著；名單沒設或讀不到時整欄省略。
`holders`、`compiling` 是上面 RUN、COMP 的兩個數；說不上來時是 `null`（`IDLE`、`STALE` 的列、沒有該欄位的舊版列），不是 0。
`fleet pick --json` 每筆有 `host`、`load_headroom`、`mem_headroom_mb`、`cpus`、`mem_total_mb`、`load_1m`、`max_load`、
`blocked`（列得出來的主機一律是 `[]`）、`idle`（`STALE` 主機同 `IDLE`：數字是最後回報值）、`age_secs`（報告年齡，秒）、`stale`（是否超過 `CLAUDECAT_FLEET_STALE_MIN` 分鐘）。注意這兩個上限不同：`CLAUDECAT_FLEET_STALE_MIN`（環境變數，預設 120 分鐘）只給 `fleet pick` 用，超過就排在新鮮主機之後；`report_stale_min`（全 fleet 設定，預設 30 分鐘，`fleet report-stale-min` 設）是報告還能不能當「現在」看的上限，決定 `fleet` 的 `STALE` 與 `fleet sessions` 的過舊顯示，`fleet pick` 不讀它判斷新鮮（`STALE` 主機在 pick 裡照 `IDLE` 一樣列入、數字照舊，只是名字在 fleet 表上不同）
、`caps`（可用 hosts 列的 capability，沒有列或表讀不到時為 `null`）、`checkouts_known`（是否回報 checkout）與 `route`（`true` 連得到：本機或有可用列；`false` 連不到；`null` hosts 表讀不得而知）；`idle: true` 表示記憶體與 load 是舊值。
文字版每台一行：`<host> load_headroom=<核> mem_headroom_mb=<MB> load=<load_1m>/<max_load> age=<年齡>`，
之後視情況接 ` stale` 與 ` no-route`。

**換版遷移（名額與編譯鎖移除後，`fleet --json` 與 `fleet pick --json` 不再有這些欄位）：**

| 已移除的欄位 | 改讀 |
|---|---|
| `slots_used`、`slots_total`、`other_slots_used`、`other_slots_total`（`fleet --json`） | 無：名額已不存在。放不放得下改看 `load_headroom`、`mem_headroom_mb`、`blocked` |
| `compilers`（`fleet --json`） | `compiling`（編譯程序數）；`gate run` 的工作數是 `holders` |
| `free_slots`（`fleet pick --json`） | 無：名額已不存在。列得出的主機都放得下（需求用 `--need-mb`／`--need-load` 指定） |
| `mem_available_mb`（`fleet pick --json`） | `mem_headroom_mb`（可用記憶體扣掉暖機預留） |
| `load_ratio`（`fleet pick --json`） | `load_headroom`（還能再加幾核；排序改依它）。要比值用 `load_1m` 除以 `max_load` |

- **快照內容：**`status --json` 的同一份資料，加上本機執行中的 `claude` 程序（pid、cwd、CPU%、已執行秒數，抓得到時加 tmux session 名），以及「說沒有」需要的讀數讀全了沒有（`panes_told`：`true` 只在 pane 清單整份讀到——清單被截在上限（截在行尾、或截在 session 名中間截短成另一個名字）不算——且每個找到的 claude 沿父 pid 走得到 pane 或頂點（pid 1／0）、macOS 上程序清單也整份讀到時；tmux 找不到、執行失敗、逾時、有一行讀不懂、或有 claude 的鏈斷在讀不到的父 pid 上是 `false`，舊版沒有這欄——所以 `tmux` 是「不在任何 pane」還是「說不上來」分得出，`false` 不當「不在 pane」。Linux 沒找到 claude 時不問 tmux、也不寫這欄（問與不問跟有這欄之前一樣，Linux 的「不在跑」由 desired 回報說），macOS 找到幾個都問、都寫（那台的 `no` 就靠它）。找 tmux 的順序是 PATH、再到 macOS 的 `/opt/homebrew/bin` 與 `/usr/local/bin`（PATH 由 push、ssh 或 launchd 啟動時常沒有 Homebrew 目錄），找到的程式問的仍是預設 server（收集程序自己有 `TMUX_TMPDIR` 時就在那個目錄下），不另指 socket。
  還有 codex／turso／wrangler／claude／agy 的版本第一行與登入狀態（布林與到期日，wrangler 另有 `whoami` 的結果與時間；claude 與 agy 不探測登入，只回報版本，agy 找的地方是 PATH、再到 `~/.local/bin/agy`），不含憑證值：`fleet tools` 的 `-` 是舊版未回報、`absent` 是那台沒有該工具、`?` 是探測失敗或登入狀態不明。
  不含環境變數、指令列參數、檔案內容——唯一的例外在「Fleet sessions」段的實際狀態回報：它讀每個 claude 程序自己的 `CLAUDE_CONFIG_DIR`（Linux 從 `/proc/<pid>/environ` 只找這一個變數，用來找它自己的檔案；值本身不外送）。session 掃描支援 Linux 與 macOS（macOS 把原生安裝的程序命名成版號，所以認執行檔路徑 `…/claude/versions/`，或核心名稱正好是 `claude`）；其他系統回報 `sessions_unsupported: true` 與空清單。
- **容量（`status --json` 的 `capacity`，也是 `fleet push` 上傳的內容）：**`cpus`、`mem_total_mb`、`max_load`、`load_1m`、
  `reserved_load`、`held_load`、`load_headroom`、`mem_available_mb`、`reserved_mb`、`mem_headroom_mb`、`mem_pressure`、`blocked`、`warming`、
  `warmup_secs`（這台機器生效中的暖機窗，即 `CLAUDECAT_RESERVE_WARMUP_SECS`，沒設或不是正數就是 60；預留只能相信這麼久）；
  macOS 另帶 `load_source` 與 `loadavg_1m`（`load_1m` 在那裡是哪一種數字，見「管理」的門檻）。
  `held_load` 是 `gate run --hold-load` 持有者保留的負載合計。
  `load_headroom` = `max(0, max_load − load_1m − reserved_load − held_load)`，**不為負**：餘裕是還能再承受多少，最少是 0，超載多少看
  `load_1m` 與 `blocked`。`blocked` 是此刻會擋下一件 build／test 的原因，讓總管不被「看起來有餘裕」誤導。頂層的 `load_1m`、
  `mem_available_mb`、`swap_used_mb`、`mem_pressure_some_avg10`、`limits.max_load`、`limits.cpus`、`limits.mem_total_mb` 保留，
  舊版總管讀得到；名額與編譯鎖欄位（`slots`、`other_slots`、`compiler_lock`、`compiler_locks`、`limits.slots*`）已移除。
- **新舊列一起看：**還沒換版的機器沒有 `capacity`（更舊的還附名額）。fleet 一律用頂層的 `load_1m`、`limits.max_load`、
  `mem_available_mb`、`limits.cpus`、`limits.mem_total_mb` 判斷：負載餘裕 = `max(0, max_load − load_1m)`、記憶體餘裕 =
  `mem_available_mb`（舊版不回報預留，可用的都是這件工作的），`BLOCKED` 只看得出負載；表的 WARM、RUN 顯示 `-`。
  舊列的名額不參與判斷。
- **列齡：**機器最多 60 秒回報一次，總管讀到時預留多半已過期。暖機窗是**回報那台機器自己的**：列裡的 `capacity.warmup_secs`
  （它的 `CLAUDECAT_RESERVE_WARMUP_SECS`；沒有這個欄位的舊列用預設的 60 秒）。列齡超過暖機窗時，fleet 不再扣
  `reserved_load`／`reserved_mb`：顯示與挑選用的餘裕是 `max(0, max_load − load_1m)` 與 `mem_available_mb`，WARM 當 0；
  `blocked` 裡只因預留而起的 `load`（`load_1m ≤ max_load`）一併去掉，其他原因照舊。暖機窗內的列照機器回報的數字（已扣預留），
  所以一台暖機窗設成 600 秒的機器，它的列到 600 秒前都還是扣過預留的。
  `held_load` 不受暖機窗限制：列不是 `IDLE`／`STALE`（180 秒內有回報、且未超過報告過舊上限；上限設不到 3 分鐘時，「不是 `IDLE`／`STALE`」比 180 秒更嚴，以上限為準）就從負載餘裕扣掉，它造成的 `load` 也留在 `blocked`；
  `IDLE`、`STALE` 的列不扣（機器沒在回報，持有者可能已結束）：負載餘裕重算為 `max(0, max_load − load_1m − 暖機預留)`
  （暖機窗 > 180 秒的機器可能 `IDLE` 了還在暖機窗內，預留照扣；過了暖機窗就是 0），只由保留造成的 `load` 也從 `blocked` 去掉。
  沒有這個欄位的舊列當 0。
- **儲存：**Turso HTTP pipeline API，表 `claudecat_fleet (host PRIMARY KEY, updated_at, payload)`，一台一列；值一律以參數帶入。
  連線設定讀 `cort memory configure` 存的檔（`$CORT_MEMORY_DIR` 或 `$XDG_DATA_HOME/cortexyoung/memory` 或 `$HOME/.local/share/cortexyoung/memory` 下的 `turso-memory.json`），
  也可用 `CLAUDECAT_FLEET_URL` ＋ `CLAUDECAT_FLEET_TOKEN` 覆蓋（兩個要一起設）。token 前後的空白會去掉；去掉後為空、含有 visible ASCII（0x21–0x7e）以外的字元，或含有 `://`（看起來像 URL 貼進了 token 的位置、兩個貼反了）時直接拒絕，錯誤只說 token 來自哪裡（環境變數名或設定檔路徑）、不印 token 本身。URL 前後的空白會去掉；它必須以 `http://`、`https://`、`libsql://` 或 `turso://` 開頭且後面還有內容，否則直接拒絕，錯誤只說 URL 來自哪裡、不印 URL 本身（貼反時 token 在 URL 的位置裡，本來會以主機名出現在連線錯誤中）。拒絕空格與 tab 的理由不是送不出去（ureq 本來送得出空格與 tab）：是 Turso 的 token 不會有空格或 tab，帶著來的那個是貼錯了。token 不會出現在任何輸出或錯誤訊息：錯誤文字（transport、HTTP、或資料庫回的 statement／batch 錯誤）若含 token（設定值或去掉前後空白後的值）整段換成我們的固定句，只留失敗種類。連線不跟隨 redirect（Turso 的 pipeline 不會回 redirect，token 與 host 就留在設定的那裡）：3xx 回應是 `Turso answered HTTP <code>` 一行錯誤。
- **回報時機、不用常駐程式：**`gate check`／`gate run`／`status` 每次最多每 60 秒在背景起一個 `fleet push`（整段逾時 10 秒：收集裡各段自己的上限合計約 8.8 秒——工具探測 4 秒、desired 回報 2 秒、tmux 清單 1 秒、主機名指令 1 秒、session 取樣 0.3 秒、macOS 冷 `status_value` 的 CPU 忙碌取樣 0.5 秒（Linux 沒有這一項）——再留請求的餘裕；10 秒也小於 60 秒間隔，卡住的一次不會疊到下一次；子程序是背景起的，沒人等它，絕不拖慢或擋住閘門；但失敗不再無聲：背景子程序自己在資料目錄的 `fleet-push-failed`（`fleet-last-push` 旁，整檔原子寫入、只留最新一次）只記失敗時間、連續失敗次數與失敗種類 `kind`（固定小寫詞，資料庫回 HTTP 時另存狀態碼數字）——錯誤原文一字不存，所以 token、URL 與主機名都無從進來；種類在錯誤發生的地方就決定，不看印好的句子（只有「主機名說不上來」這一種由收集端以文字回報、由 push 端認出，兩邊共用同一個常數、只寫一份句子，改字只改一處），成功就刪掉它；完全沒有設定（這台機器不在 fleet 裡）時父行程連背景 push 都不起、不蓋時間戳也不留 note，設定存在但壞掉時（JSON 壞掉、缺欄位、環境變數只設一個、token 或 URL 被拒）照常起背景 push，由子行程留 note，`kind` 是 `config_broken`、只記種類不記設定或錯誤原文；寫不進資料目錄時什麼也不變；讀回來時只信一般檔案（symlink、FIFO 等不打開、超過 4 KB 不算），kind 的詞不認得、數字壞掉或行數不對都不算 note。`claudecat fleet` 在這台機器上只要 note 還在，表上方就有一行說明它，JSON 本機列則有 `push_failed` 欄位（列表讀不到時、以及 `--json` 而本機無列或主機名說不上來時，改印 stderr）。note 無鎖：兩個 push 同時跑時，兩次失敗可能只算一次，較舊的失敗也可能晚於較新的成功寫入、留到下一次成功才清掉）；
  時間戳存在資料目錄的 `fleet-last-push`。設了 `CLAUDECAT_PROC_ROOT`（測試用的假 /proc）或 `CLAUDECAT_FLEET_AUTOPUSH=0` 時不推。
  逾時後還可能活著的，只有被後援期限放棄的那條 thread 還在跑的那一段：正常路徑由收集的上限先把子程序殺掉並收割，不留遺留；顯式 `fleet push` 的行程隨即結束、thread 跟著結束（已在自己 process group 起的子程序不會被行程結束波及）；
  行程內呼叫的 `fleet ensure` 則不結束，那條 thread 會跑到各段自己的上限或逾時為止——沒有上限的段落（讀檔）可能超過這次 push 的期限，DNS 解析是其中之一：ureq 在套用任何期限之前先解析名字、而且無法打斷（ureq 2.12.1 文件明說慢 DNS 可能超過逾時；解析一結束，期限已過的檢查就會失敗），所以請求最多在那一次解析裡超過整段逾時。
- **閒置機器：**機器只在跑閘門時回報，所以超過 180 秒沒回報（`IDLE`）就是沒工作量，視為可接工作，`fleet pick` 照常列入。
  超過報告過舊上限（`report_stale_min`，預設 30 分鐘）時同一列改標 `STALE`（JSON `state: "stale"`）：讀法與 `IDLE` 完全相同（數字是最後回報值、RUN/COMP 是 `-`、`fleet pick` 照常列入且 `idle: true`），只是明說這已經不是「現在」。`updated_at` 讀不出來時也當 `STALE`（年齡說不上來，就不能當新鮮）。
  報告超過 `CLAUDECAT_FLEET_STALE_MIN` 分鐘（預設 120，pick 專用，與上一行是兩個不同的上限）就標 `stale`（文字行尾 ` stale`、JSON `stale: true`），
  排在新鮮的主機之後，`--fresh` 直接去掉——不把舊負載當新鮮的挑；組內排序同正常機器。
  `IDLE`、`STALE` 列的 RUN、COMP 顯示 `-`（JSON 為 `null`）：機器沒在回報，現在跑著什麼不得而知，不當 0。忙碌 session 當 0；
  暖機中的工作（WARM）在暖機窗過後當 0。CPU 與記憶體總量照最後一次回報；負載、負載餘裕與記憶體餘裕是最後一次回報的值，
  表格以 `*` 標示（AGE 為資料年齡），pick JSON 的 `idle: true` 同義。
  因此不需要 crontab 或常駐程式定時回報；讀不到資源的機器（`UNKNOWN`）不論新舊都不選。

### 監督在不在：claudecat 只讀 cort 的 AFK 狀態

需要人按一次（UAC、對話框選項）的事，得先知道監督在不在。claudecat **只讀** `cort afk status --format json`（沿用 `CORT_BIN` 的找法：`CORT_BIN`，否則 PATH 上的 `cort`，否則 `~/.cargo/bin/cort`，否則舊的 `~/.local/share/cortexyoung/cort`；systemd／launchd 跑的 ensure 預設的 PATH 沒有 `~/.cargo/bin`，靠的就是第三個；`claudecat memory` 轉給 cort 時用同一個找法。5 秒限時），不另存一份（沒有表、沒有快存檔），也**絕不寫 cort**——`cort afk on/off` 與問題袋都由人或被叫醒的 agent 自己決定。cort 回的形狀是 `{"afk":true|false,"since":"RFC3339"|null,"until":"RFC3339"|null,"note":"…"|null,"maybe_back_at":"RFC3339"|null,"overdue":bool}`（`overdue` 不讀，照舊自己用 `until` 算；`maybe_back_at` 只當提示顯示，見下）；每一次讀只認三種結果：

- **AFK**：`afk` 是 `true`，`since` 是可解析的時間（`until` 與 `maybe_back_at` 有給時也得可解析，否則算讀不到）。`until` 已過但監督還沒 `cort afk off`，照 cort 的回答算 AFK，只標「已過」，絕不自動 off。AFK 期間有非機器來的訊息時 cort 給 `maybe_back_at`：監督**可能**回來了，但只有監督本人 `cort afk off` 才算回來，所以這只是行上的提示，狀態、`is_afk`、通知尾巴、`wsl-keepalive install` 的拒絕與叫醒字句都不變。
- **在**：`afk` 是 `false`（這時 `since`/`until` 不用看）。
- **不知道**：cort 找不到、逾時、結束碼不是 0、回的不是那個形狀（`afk` 缺或不是 bool、AFK 時 `since` 缺或不是時間）——每種都帶一行原因。不知道就是不知道，不當成在，也不當成不在。

**顯示**：`claudecat fleet` 與 `claudecat fleet sessions` 的表格上方一行，三選一（時間是本機的 HH:MM）：

```
監督：AFK，自 18:12（預定 20:00 回）        # until 已過：監督：AFK，自 18:12（預定 20:00 回，已過）；沒有 until 就沒有括號那段
監督：AFK，自 18:12（預定 20:00 回），19:03 有訊息，可能回來了（以 cort afk off 為準）   # 有 maybe_back_at 時多這段；不是今天就帶日期「，2026-12-09 19:03 有訊息…」；沒有這個欄位時整行跟以前一字不差
監督：在
監督：不知道（cort not found）
```

`--json` 兩處照舊是**陣列**（`fleet --json` 每台一個物件、`fleet sessions --json` 每列一個物件）——把陣列包成物件會讓所有照陣列解析的讀者（協調者用程式讀的那條路徑包括在內）直接壞掉，所以頂層的 `supervisor` 物件改放**每一列裡**，欄位是 `state`（`afk`／`present`／`unknown`），有 `since`／`until` 時給原文（RFC3339）、有 `until` 時給 `overdue`（bool，是否已過，自己用 `until` 算，不讀 cort 的 `overdue`）、cort 有給 `maybe_back_at` 時給原文（RFC3339，沒給就省略）、不知道時給 `reason`；不適用的欄位省略，不寫 `null`。清單是空的時沒有列可放，就沒有這個欄位（表格那一行照印）。

**install 先讀狀態**：`claudecat fleet wsl-keepalive install`（不帶 `--print` 時）在寫檔與提權之前先讀一次——AFK 或不知道時 exit 3、一行說明後停手，什麼都不寫、不提權，也沒有任何旗標可以繞過；`--print` 的 install 與 `rm` 完全不啟動 cort，`status` 只在報告要人看時讀一次來接 AFK 尾巴（見下「要人的通知」），不需要人時不啟動 cort：

```
wsl-keepalive install: 監督 AFK，需要人按 UAC 的事請改放 cort question；監督本人回來後 cort afk off 再裝
wsl-keepalive install: 不知道監督在不在：<reason>，需要人按 UAC 的事請改放 cort question；監督本人回來後 cort afk off 再裝
```

**叫醒字句**：claudecat 打進 claude 的每一行字都以固定前綴 `[claudecat wake] ` 開頭——卡住叫醒的預設字句、列上自訂的 `--nudge`（前綴在打字時加，不存進列裡；本來就帶前綴的列不重複加）、板子叫醒的字句都一樣。叫醒在 Claude Code 裡就是一則使用者訊息，前綴讓 cort 的 hook 不會把它誤認成監督回來（名單由 cort 那邊維護，新加的叫醒路徑也要進名單）。字句後面接監督狀態的一句：AFK 時 `（監督 AFK，自 HH:MM，自己決定，不行就放 cort question，不要停下來等）`、不知道時 `（監督在不在：不知道）`、在時不接。狀態是整輪 ensure 讀一次，不是每列讀一次。列上 `--nudge` 的 500 字上限（`NUDGE_RULE`）算的是打出去的全句：超出時接上去的那句改用短句 `（監督 AFK）`，連短句也放不下就不接——不會截成半句，也絕不截列上的字句；前綴加列上字句本身已超過上限的，照原樣打（那是列上定的字句，截它等於改了人設定的話）。畫面檢查（框裡是不是自己打的那句）比對的正是打出的全句，前綴與接句都包括在內。板子叫醒已經在等（pending）的那批保留存檔的字句原文——那就是當初打出的字，不重加前綴也不補接句。卡住叫醒也一樣：同一段卡住（episode）的字句在第一次嘗試存檔時就定下來、寫進狀態檔，之後每次重試都打同一句、拿同一句比對框裡的字——就算這中間監督狀態變了（接句會變），前一次留在框裡的那份還是認得是自己打的，不會被當成人草稿而永遠跳過；新的卡住重新定字句。舊狀態檔沒有這份字句的，第一個嘗試照舊當場組。

**要人的通知**：對話框卡住的通知、開機回報、`wsl-keepalive status` 要人看的理由，照舊貼板／照實回報；監督 AFK 時內文多一句 `（監督 AFK，請改放 cort question）`（開機回報是最後一行、`status` 的每條理由尾巴都接）。`status` 只在有要人看的理由時才讀一次監督狀態，不需要人時不啟動 cort。被叫醒的 agent 要不要同時開 cort question，由它自己判斷，claudecat 不寫 cort。

## Fleet sessions：期望清單、開機自動起與巡檢

把關（gating）仍是 ClaudeCat 的主要功能；這一段是它的延伸：每台機器（Mac 除外）開機後自己補起缺的 Claude session，再由主巡檢機定期叫各台自己補。設計見 `docs/2026-11-28-fleet-sessions-design.md`。

安裝路徑只有一個：`~/.cargo/bin/claudecat`（下面的 systemd unit 與艦隊 ssh 都指這裡），用 `cargo install --path . --force` 更新（再以 `claudecat --version` 的 commit 戳記核對）。不要在 `~/.local/bin` 留指向 `target/release/claudecat` 的 symlink：兩個副本並存時 PATH 先選到哪個就跑哪個，而 `cargo build --release` 只更新 symlink 那側、另一側會靜默過期（2026-12-08 實測）。

| 指令 | 做什麼 |
|---|---|
| `claudecat fleet sessions [set … \| edit … \| rm …] [--host H] [--squad NAME] [--wide \| --json]` | **預設的表只有先要看的欄位**：`SQUAD`、`HOST`、`SESSION`、`EN`、`RUN`、`ACTIVE`、`MODEL`（這列給的 `--model`，下次啟動用的，不是正在跑的）、`PROBLEM`（只列要處理的：列 `invalid` 的原因、`busy`／`idle`／`idle-shells` 以外的 health（含不認得的 `?<status>`）、還沒好的叫醒、FLAG；沒有就是空的）。不在清單上而在跑的，`EN` 是 `-`。`--wide` 印全部欄位，本文件其他地方說的表格欄位都是指它；`--json` 不變，程式請讀它。期望清單（Turso 表 `claudecat_fleet_sessions_v2`）：每台該有哪些 tmux session。`set <host> <session> --dir D --name N [--window W] [--start continue\|new\|resume] [--launcher L] [--arg <旗標> <值>]… [--env KEY=VALUE]… [--nudge TEXT] [--notify aib:BOARD:TO] [--group NAME] [--aib-alias NAME]… [--on-demand] [--disable] [--squad NAME [--flagship]]` 寫一列（`.` 是本機）。`--window W` 是 ensure 打字與判斷的視窗：列有指定時 ensure 只看該視窗的 pane，別的視窗的 claude 不算這一列的（見下面 ensure 一節）；沒有指定時，打字目標取 session 的第一個視窗；有沒有 claude 看整個 session。「有人在用」只看打字目標的視窗。分隊與環境變數見下，aib 名稱見「每個 session 自己的 aib 名稱」一節，實際狀態欄見「實際狀態」一節，`--nudge`／`--notify` 見「叫醒卡住的 session」一節。launcher、旗標與環境變數只能選**該機本機白名單**（`~/.config/claudecat/fleet-allow.toml`）裡的；不合規則的列在讀取端列為 `invalid` 並說明原因，不會靜默丟掉。`--host`／`--squad` 只過濾清單，放在 `set`、`rm`、`restart`（子指令之前）時一律拒絕 |
| `claudecat fleet sessions edit <host> <session> [--model M] [--arg <旗標> <值>]… [--rm-arg <旗標>]… [--env KEY=VALUE]… [--rm-env KEY]… [--dir D] [--name N] [--window W] [--start …] [--launcher L] [--nudge TEXT] [--notify …] [--wake-on …] [--group NAME] [--aib-alias NAME]… [--on-demand \| --always-on] [--enable \| --disable] [--squad NAME] [--flagship \| --no-flagship] [--clear <欄位>]… [--apply]` | 只改既有一列裡給了的欄位，其餘照舊（`set` 是整列取代，漏打的欄位會被清掉）。**預設只列出每個欄位的前後值，加 `--apply` 才寫入。** `--arg` 換掉該旗標的值、沒有就加在最後，`--model M` 等於 `--arg --model M`；`--env` 只動那個 key；`--aib-alias` 取代整份別名；`--clear` 清空可以沒有的欄位（`window`、`nudge`、`notify`、`wake-on`、`group`、`aib-alias`、`squad`）。換隊時旗艦身分不跟著走，要在新隊當旗艦得另給 `--flagship`。遮蔽的 env 值只說哪個 key 有改，不印值。改了啟動內容時：列在本機就用本機允許清單檢查，不會啟動的印警告（不擋）；別台的清單在別台，提示存檔後到該機跑 `fleet ensure --dry-run`。正在跑的 session 不受影響，要套用得用 `fleet sessions restart` | 沒有要改的印 `no change`、exit 0。讀取後那列被別人改過或刪掉就不寫、exit 1；沒有該列、移除不存在的旗標或 key、同一旗標給兩次、同一欄又給又清、要改的旗標在列上出現多次、有讀不出來的欄位（免得當成空的寫回去）、或違反欄位規則也是 exit 1；`--squad`、`--start`、`--clear` 的值不合法是參數錯誤（exit 2）。都是什麼都不寫 |
| `claudecat fleet sessions done [--cancel]` | 在有事才開的 session 裡執行，登記做完了，由巡檢確認條件後關閉（見「有事才開、做完自己關」）。`--cancel` 收回 | 不在 tmux 裡、列沒有登記 `--on-demand`、或 claude 不是由 `fleet ensure` 啟動時不登記、exit 1 |
| `claudecat fleet project show [--dir DIR] [--json]`、`fleet project register --squad S (--project KEY \| --dir DIR) (--as H/S \| --by supervisor --quote 原話) [--replace]`、`fleet project backfill [--apply]` | 專案由哪個小隊負責（Turso 表 `claudecat_fleet_projects`）。專案鍵是正規化的 git `origin`（`host/owner/repo`），沒有遠端時是 `dir:~/…` 或 `dir:/…`（`--project` 給遠端網址會正規化，`dir:` 開頭原樣使用）。`show` 印專案與小隊（未登記印 `未登記`；`--json` 是 `project`／`squad`／`source`）。`register` 先登記者有效；改掉別隊的登記要 `--replace`，且只限監督（`--by supervisor --quote`）。`backfill` 依本機的 session 列列出可寫入與衝突的專案，預覽每筆是 `將寫入：…`；加 `--apply` 才寫入，不覆蓋已登記的，每筆印結果（`已登記`／`未變更（已是同一小隊）`／`已屬其他小隊：<小隊>`／`失敗：<原因>`） | 專案已屬別隊、`backfill --apply` 有衝突或失敗 exit 1；`--replace` 沒有 `--by supervisor`、`--quote` 是空的、或 `--as` 格式不對，exit 2 不寫入 |
| `claudecat fleet project status [--dir DIR] [--json]` | 目前目錄（或 `--dir`）的專案在每台的分支、提交、和 GitHub 差幾個、未提交的檔案。只讀，不 fetch、不改任何一台。同一專案以 git `origin` 認，找 `~/a`、`~/b`、`~/c` 的第一層，和這台同名的路徑；`git worktree` 只報個數。GitHub 的提交由執行的這台問一次；差幾個由這台已有的歷史算，或由那台上次抓到的算（和 GitHub 現在相同時）；算不出來就說不明，先在這台 `git fetch` 可以算得更全。連不到、讀不到的寫「不明」，不會說成一致。`--json` 的 `in_sync` 只有在每台都答全、每份都是 GitHub 同分支的提交、沒有修改（未追蹤的檔案和 `git worktree` 不算）時是 `true` | 目錄不是 git 專案、沒有 `origin`、讀不到主機表時 exit 1；答得出來就是 exit 0，不論是否一致 |
| `claudecat fleet join [--dir DIR] --as H/S [--json]` | 把 session 列加進負責該目錄專案的小隊（只寫還沒有隊的列；`H` 寫 `.` 是本機）。`--json` 是 `project`、`outcome`（`joined`／`already-in`／`other-squad`／`no-row`／`no-squad`）、`squad` | 該列在別隊、或沒有該 session 列時 exit 1；沒有負責的小隊 exit 0；`--as` 格式不對 exit 2 |
| `claudecat fleet captain take [--squad S] --as H/S (--reason 理由 \| --by supervisor --quote 原話)` | 當小隊的隊長（Turso 表 `claudecat_fleet_roles`，一隊一格，寫得進去的才是）。`--squad` 不給時用該 session 的小隊：列上的，否則本機目前目錄的專案所屬的。`--as` 要有已啟用的 session 列；列還沒有隊的，當上後加進該隊。被派工的 session（`CORT_WAKE_CLAIM=0`，或名稱是 `sdk-*`）不行；有事才開的列可以，但會提醒。監督指定（`--by supervisor`）一律取代現任並通知他；自己出來（`--reason`）只在沒有人帶、或現任不在滿 30 分鐘時成立。現任是監督指定的，接手的人是**代理**，記住原隊長，並告訴監督（貼給 `fleet patrol notify` 的收件人；監督不在、不知道在不在、或沒設收件人時，另開一筆監督回來要看的事項）；原隊長只在代理也不在時能直接收回。成立後依序移旗艦、記事件、公告：公告發到該隊總管列 `backup` 指定的板（沒有就是 `claude-code`），收件人是小隊名和被換下的 session。同一個指令再執行一次，或等下一輪巡檢，只補沒做完的 | 有人在帶、別人先一步、不能當、說不出小隊 exit 1，沒有任何更動；已當上但旗艦沒移成 exit 1，再執行一次會補；公告失敗 exit 0 並印原因，由巡檢補發；寫入結果不明且讀不回來 exit 1，先查 `fleet whoami`；參數不對、理由是空的 exit 2 |
| `claudecat fleet captain end [--squad S] --as H/S (--reason 理由 \| --by supervisor --quote 原話)` | 不再帶，或換掉隊長。隊長自己、監督都可以；隊員只能結束自己出來帶的隊長，監督指定的（和他的代理）要請監督。代理自己結束就是**交還**原隊長，`--reason` 寫進行中的事，會放進公告；原隊長看起來不在或查不到時照樣交還，但會警告。其他情況結束後沒有人帶，旗艦不動 | 沒有人在帶、不是隊員、要請監督、讀取後已被改過 exit 1，沒有任何更動；公告失敗 exit 0 並印原因，結束後的公告巡檢不會補；參數不對 exit 2 |
| `claudecat fleet watch [--once] [--every 30]` | 總管視窗：一頁看完等監督決定的事（看板派工的 hold、停在詢問的 session）、進行中的工作（`llm4cc run status` 與看板派工；超時的在前，其次快到期的）和各小隊（隊長、在忙、閒著多久、哪裡不對）。工作列出模型版本，沒記就寫「版本不明」；小隊寫的是登記的 `--model`（多數那個寫在隊名後，不同的寫在 session 後），不是正在跑的。每 `--every` 秒（5–3600）讀一次、每秒重畫，`Ctrl-C` 結束；`--once` 印一次就結束。只讀，每個來源各自最多等 25 秒：讀不到就在原處寫「讀不到」和原因，不當成沒事，也不擋別的區塊。session 的忙閒來自各台最後一次回報，會晚幾分鐘。llm4cc 還不認得 `--everyone` 時，看板派工只查登記在 `fleet sessions` 的收件名 | 讀不到來源仍是 exit 0；沒有 `--once` 而輸出不是終端機 exit 1 |
| `claudecat fleet captain show [--json]` | 每個小隊一行（隊長、旗艦、`啟用 N 台／共 M 台`：啟用列跨幾台、全部列跨幾台）。`--json` 是 `squads`（每隊 `hosts` 啟用台數、`all_hosts` 全部台數） | 讀不到 exit 1 |
| `claudecat fleet whoami --as H/S [--json]` | 這個 session 是什麼。`--json` 固定是 `session`、`known`（有沒有這個 session 列）、`squad`、`squad_source`（`row`：列上的；`project`：沒有列或列沒有隊，由目前目錄的專案推出，只限本機的 session）、`captain`（`label`、`host`、`session`、`state`、`basis`、`quote`、`by`；沒有人帶是 `null`，旗艦不算）、`is_captain`；沒有的是 `null`。稱號：`隊長（監督指定）`、`隊長（自己出來帶）`、`代理隊長`。由 claudecat 判斷，cort 只顯示這份輸出 | 本機的 session：專案沒有小隊時印 `這個專案還沒有小隊`、exit 0。別台的 session 沒有列時印 `沒有 <H/S> 的 session 列`、exit 1；讀不到 exit 1；`--as` 格式不對 exit 2 |
| `claudecat fleet hosts [set <host> <user@addr[:port]> [--cap NAME]... \| rm <host>] [--json]` | 各台怎麼連（`claudecat_fleet_hosts`），給另一台機器跑指令用。只接受 `user@host[:port]`，不接受 `local` |
| `claudecat fleet nick [set <host> <nick> \| rm <host>] [--json]` | 各台的小名（`claudecat_fleet_nicks`），顯示在 `fleet` 表的 NICK 欄與 `fleet --json` 的 `nick`。只是稱呼，主機名在其他地方都不變；1–16 字、不含空白、控制字元、雙向或零寬字元，也不能是 `-`（表上「沒有」的記號）；`.` 是本機。小名讀不到時 `fleet` 照樣列出各台，stderr 印一行警告；某台的小名列不合規（非文字、違反上述規則）時略過該列並每台印一行 stderr |
| `claudecat fleet asleep [set <host> [--note TEXT] \| rm <host>] [--json]` | 標記哪台主機是期望睡眠的（Turso 表 `claudecat_fleet_host_meta`），存它的常駐性質而不是一次性觀察，`set` 整筆取代（`.` 是本機，沒有 `--note` 就是沒 note，note 至多 200 字、不能有控制字元、雙向或零寬字元，空白是句子裡的一部份）。`fleet` 表的 STATE 後帶 `(expected asleep)`、表下有 `ASLEEP` 行與 note；`fleet --json` 那列有 `asleep_expected: true` 與（有 note 時）`note`，即使該台 `STALE`／連不到也照樣顯示——這種主機的 stale／timeout 先讀作睡著，不再呈現為要現場處理的故障。不帶參數列出所有標記（`--json`：`[{"host", "note"}]`，沒 note 是 `null`）；讀不到這張表時 `fleet` 照樣列出各台（不帶標記），stderr 印一行警告；某台的列不合規（主機名不合法、非文字、note 違反上述規則）時略過該列並每台印一行 stderr |
| `claudecat fleet ensure [--boot] [--dry-run] [--include-disabled] [--hold \| --release \| --retry <session>]` | 在**本機**補起缺的 session。不關、不重啟任何在跑的東西；同一段對話不跑兩份；不在有人使用的 pane 打字（見下面「有人在用」）。判斷有沒有 claude 在跑與打字目標：列有指定視窗時只看**該視窗**的 pane（整棵 process 樹）；登記的視窗不在、而 session 裡別的視窗有 claude：session 只剩一個視窗、或那個 claude 的目錄就是這列的目錄、或它的目錄讀不到，該列記 `running-elsewhere`（認不出那個 claude 是不是這一列的：不對它打字；單一視窗時補開只有「把該視窗換名收下」一條路，收走的正是它在跑的視窗），計入 MISS；有多個視窗且那些 claude 都在別的目錄，是別人的，照常另開登記的視窗補起（別的視窗一個字都不打）。登記的視窗**還在**但裡面沒有 claude、別的視窗有 claude 且它的目錄就是這列的目錄，同樣記 `running-elsewhere`（不在登記視窗開第二份；別的目錄的 claude 不算，登記視窗照常補起）。判斷之後、換名之前唯一的視窗裡冒出 claude，這次不換名也不打字；列沒指定視窗時照舊看整個 session。codex 判定（`busy — codex runs in the session`，列有指定視窗時寫 `codex runs in the row's window`；comm 是 `node` 的 codex 靠執行檔路徑與指令列認出）、remote control（`no-rc`）與補完後的檢查同樣只看本列的 pane；別的視窗裡的 codex 不算這一列的，登記的視窗不在而 session 唯一的視窗在跑 codex 時，不把它換名收下，另開登記的視窗。板子叫醒與 `watch --deliver` 沒有另行指定 pane 時只在登記視窗裡選候選（別的視窗的 claude／codex 不會被打字，也不會讓候選變成 `ambiguous`；自動記住的 pane 若不在登記視窗同樣不採用）；用 `fleet inbox target` 指定過的 pane 照指定。訊息附可照抄的修法：`tmux rename-window -t <session>:<實際視窗編號> <列的視窗名>`（同名視窗還在時先把它改名為 `<名>-old`），或用 `claudecat fleet sessions set . <session> …` 不帶 `--window` 重設該列（`set` 整列取代，其他選項要一併再給）。**升級注意**：列有 `--window`、但實際視窗名不同而 claude 在跑的舊列會變 `running-elsewhere`，照訊息改名即可。打字叫醒與監督回來摘要的投遞同樣只認登記視窗裡的 claude／codex（別的視窗才有時不打字，記 `skip:not-in-row-window`）。`fleet sessions restart <host> <session>`（`.` 是本機，只能在該 session 所在的機器上跑）同樣不拿別的視窗當目標：登記的視窗不見時，照上面同一個判斷：認不出是不是這一列的就拒絕、不打任何字，沒有 claude、或 session 有多個視窗且 claude 都在別的目錄，才照 ensure 補起（登記的視窗還在但沒有 claude、別的視窗有同目錄 claude 時也拒絕，附同一條修法）——「session 只剩一個名稱不同的視窗、裡面有閒置 claude」的舊情況以前會被當成這一列的、對它打 `/exit`，從此拒絕。結束碼：`0` 全部正常；`3` 要人看但不算錯（busy、attended、running-elsewhere、indeterminate、untrusted）；`4` 有列是 `no-rc`（Claude 在跑但列上要求的 remote control 沒開；不打字補開）；`5` 有列叫不醒（`cannot-wake`）或對話框一直在（`dialog-stuck`），見「叫醒卡住的 session」；`6` 補完後的檢查發現有啟用的列沒有照列上要求在跑的 Claude（見「開機的 ensure 與補完後的檢查」）；`1` 有錯誤（failed、flapping、invalid、讀不到清單、`--boot` 時 tmux 沒就緒），`1` 優先於 `6`，`6` 優先於 `3`／`4`／`5`。除 `--dry-run` 外每次補完都逐列重新檢查並印出結果。`--boot` 撞到別的 ensure 握著鎖時最多等 20 分鐘，等不到結束碼 `1`；不是 `--boot` 的直接結束（`0`）。macOS 直接結束 |
| `claudecat fleet patrol` | 跑一輪巡檢（只有主巡檢機與備援巡檢機會做事，見下）。結束碼 `0` 沒有錯誤、`1` 有錯誤（busy 不算）或這一輪是備援接手 |
| `claudecat fleet patrol show [--json]` | 主巡檢／備援是誰、`heartbeat_at` 與 `effective_at` 各多久以前；超過 30 分鐘標 WARNING（primary 兩個都看；備援的 `heartbeat_at` 一律看，`effective_at` 只在 primary 停擺或沒有 primary 時才看——待命時它本來就不會動）。`claudecat fleet` 的表格上方也各有一行 |
| `claudecat fleet patrol assign --primary <host> --backup <host> [--skip-check]` | 指定主備兩台（`assigned_by` 記本機名）。拒絕：同一台、不在 hosts 表、是 macOS、或 `patrol check` 不過（兩台**各自**都要能通知）。`--skip-check` 留給「下指令的機器 ssh 不到那兩台」的情形：檢查是從**本機**測的，不是從主巡檢機測的 |
| `claudecat fleet patrol check [--host H]` | 對 hosts 表每台（或只對 `--host` 那台）以 BatchMode ssh 執行一個固定常數指令，只看結束碼（`0` 通了且能通知、`10` 那台沒有通知 unit、`11` 那台沒有 `AI_BOARD_KEY`、`255` ssh 不到）。查的是**那一台**上的 `~/.config/systemd/user/claudecat-fleet-patrol-notify.service` 與 `~/.secrets` 裡的 `AI_BOARD_KEY`；本機不 ssh，改在 Rust 裡查同樣兩樣。值不會印出、遠端的輸出一律丟棄，只回報在不在 |
| `claudecat fleet patrol notify [set aib:<board>:<to> \| rm] [--json]` | 全 fleet 的巡檢看守人（Turso 表 `claudecat_fleet_settings` 的 `patrol_notify`）：每台每次 `fleet ensure --boot` 結束都發一則回報給他（見「開機的 ensure 與補完後的檢查」）。巡檢的錯誤通知（下面的通知 script）也寄給他；收件人要是某列在同一個板上的 `wake_on` 名字，才叫得醒，多人用逗號。不帶參數印目前的值，沒設印 `-`（`--json`：`{"patrol_notify": …}`，沒設是 `null`）；`set` 只收 `aib:<board>:<to>`（規則同列的 `--notify`）；`rm` 沒設時結束碼 `1` |
| `claudecat fleet patrol always-on [set <host>… \| rm] [--json]` | 哪些主機是常開的（Turso 表 `claudecat_fleet_settings` 的 `always_on`，值是一串主機名的 JSON 陣列）：巡檢回報時，這些主機的 Windows 睡眠／休眠逾時不是「從不」就加一句「這台閒置 N 分鐘會睡」，`claudecat fleet` 的表格上方也有一行點名會睡或讀不到的常開主機（見「會不會睡著」），狀態變化時巡檢還會發一則給看守人。不帶參數每台印一行，沒設印 `-`（`--json`：`{"always_on": …}`，沒設是 `null`）；`set` 整份取代（`.` 是本機，同一台寫兩次只留一次）；`rm` 沒設時結束碼 `1`。沒設就什麼都不宣稱；這份名單由人決定，程式裡沒有預設清單 |
| `claudecat fleet report-stale-min [set <minutes> \| rm] [--json]` | 報告過舊上限（Turso 表 `claudecat_fleet_settings` 的 `report_stale_min`，正整數分鐘）：主機報告超過這個年齡，`fleet` 標 `STALE`、`fleet sessions` 不再把快照說的當現在（見「閒置機器」與「實際狀態」）。不帶參數印目前**生效**的分鐘數（沒設或存的值不合規就是預設 30，後者另印一行 stderr 說明；`--json`：`{"report_stale_min": <分鐘>}`）；`set` 只收正整數；`rm` 拿掉後預設 30 生效，沒設時結束碼 `1`。設定的表讀不到時 `fleet`／`fleet sessions` 印一行 stderr、照用 30，不中斷。這個上限與 `CLAUDECAT_FLEET_STALE_MIN`（只給 `fleet pick` 排新鮮／過舊，預設 120，環境變數）是兩個不同的上限，互不影響 |

小隊與隊長：

- session 啟動時什麼都不用登記。沒有角色就是隊員，小隊由所在目錄的專案決定；`claudecat fleet whoami --as H/S` 看得到。
- 隊長由監督指定（`fleet captain take --by supervisor`）。
- 沒有指定、又有事要人帶時，自己出來帶：`claudecat fleet captain take --as H/S --reason <理由>`。
- 隊長每次派工前先查 `fleet whoami`：不是隊長了就停；讀不到就不派新的工。
- 隊長只分配和推進監督核准的事；合併、部署、花錢仍要等監督。

**隊長在不在**由有效的巡檢輪判斷，記在隊長那一格：主機回報沒過舊（`report-stale-min`）且說 claude（或 codex）在跑，就是在，閒著也算；回報沒過舊而沒在跑，或回報過舊、那台又連續三輪連不上（`silent` 的看補報那次 ssh），就從那一輪起算不在。其他情況（回報過舊、讀不到、認不出）什麼都不改。`take` 要看到「不在」滿 30 分鐘、而且最近一次判斷不到 30 分鐘，才讓人接手；否則說明是在、不在幾分鐘，還是查不到。巡檢不連 macOS 跑 `ensure`，所以沒有回報的 Mac 只會是查不到，要換得由監督指定。

### 啟動環境變數（`--env` 與 `[env]` 白名單）

重開的 session 必須走註冊的 launcher，而有的 session 要帶環境變數跑（例如 `CLAUDE_CONFIG_DIR=~/.claude-work`）。用哪個值是協調者的決定；fleet 只儲存、檢查、執行。偵測在跑的程序是否真帶著登記的 env，不在這個範圍（那是另一個工具的事）——只有 `AIB_NAME` 例外：`fleet sessions` 會拿在跑的 claude 的環境來比，見「每個 session 自己的 aib 名稱」一節的 `restart-to-apply`。

- **寫入**：`fleet sessions set … --env KEY=VALUE`（可重複；第一個 `=` 分隔 key 與值；同一 key 給兩次是錯誤，exit 1、不送任何東西）。key 必須 `^[A-Z_][A-Z0-9_]{0,63}$`，值不得含控制字元、至多 1024 位元組。與 `--arg` 一樣 `set` 整列取代：**不給 `--env` 就是清空**（`{}`）。
- **白名單（打字那台機器上的安全邊界）**：fleet-allow.toml 可加一個 `[env]` 表，KEY → 值的 pattern，與旗標同一種整串比對。**預設（沒有檔、或沒有 `[env]`）一律不允許任何 env key**——列上有白名單外的 key、或值不合 pattern，就 `invalid` 並指名那個 key。pattern 對**照寫的值**比對（`~/x` 不先展開）。例：

  ```toml
  launchers = ["claude"]
  [env]
  CLAUDE_CONFIG_DIR = "~/\\.claude-[a-z]+"
  ```

- **永遠不允許的 key**：`PATH`、`HOME`、`SHELL`、`USER`、`LOGNAME`、`IFS`、`ENV`、`BASH_ENV`、`PROMPT_COMMAND`、`PS4`、`TMUX`、`ZDOTDIR`，以及 `LD_`、`DYLD_` 開頭的每一個——它們決定的是這台機器怎麼跑程式，不是這個 session。把其中任何一個寫進 `[env]`，整個白名單檔案就是錯誤（該機一台都不送鍵），不是靜默忽略。
- **執行**：ensure 打進 pane 的行是 `cd -- '<dir>' && env 'KEY=VALUE' … '<launcher>' …`（key 排序；每個 KEY=VALUE 是一個 `quote()` 過的字；`--continue` 的兩次呼叫都帶）。值開頭 `~/`（或正好 `~`）以**打字那台**的 home 展開，與 `dir` 同一套；`~other` 照寫。row 的 env 之外，ensure 還會加上這個 session 自己的 `AIB_NAME`／`AIB_AUTHOR`（規則見下一節）——所以 `--env` 沒給任何東西的列，打進 pane 的行也會帶那兩個（session 名本身不是合法 aib 名的列除外）。
- **下次啟動才生效**：改 env（或 `--group`／`--aib-alias`，見下一節）不會重啟、也不會打字進在跑的 session——ensure 本來就只補缺的，不動在跑的。
- **顯示**：`fleet sessions` 表格多一個 `ENV` 欄（ARGS 之後；緊湊 JSON，讀不到 `-`、空的 `{}`）；`--json` 每列有 `env`。key 名稱含 `KEY`、`TOKEN` 或 `SECRET` 的值在表格、`--json` 與 `set` 的 `saved:` 行都顯示成 `***`（存的與打進 pane 的仍是原值）。
- **儲存與遷移**：表多一欄 `env TEXT NOT NULL DEFAULT '{}'`。新建的表直接就有；舊表在 `fleet sessions`、`fleet sessions set` 或 `fleet` 時走 squad 同一條 ALTER 路徑補上，舊列讀成 `{}`。`fleet ensure` 讀這一欄（本機副本多這一格），表上還沒有時它自己補這一欄——升級後第一次開機的 ensure 不能因為還沒人跑過 `fleet sessions` 而讀不到；它仍不碰 `squad`／`flagship`、也不建一隊一旗艦索引。儲存格不是「字串到字串的 JSON 物件」的列 `invalid`。舊版 binary 的 UPSERT 不 `SET` env，所以在舊版機器上 `set` 同一列**不會清掉**已存的 env；它新增的列是 `{}`。

### 每個 session 自己的 aib 名稱（`--group`、`--aib-alias`、`AIB_NAME`／`AIB_AUTHOR`）

aib 的讀取紀錄用 `AIB_NAME` 的**第一個**名字當讀者，所以 session 名必須排第一。整台機器共用一個 `AIB_NAME` 時，點名到某個 session 的訊息會漏掉，或被另一個 session 當成自己的收下。因此每個 session 啟動時匯出自己的一組名字：session 名（repo 短名＋機器小名，如 `bsrgpu`、`catred`），之後是它也應答的 repo 群組（如 `bsr`、`wf`）、機器名與角色。

- **寫入**：
  - `--group NAME`：repo 群組名。1–32 個 `a-z 0-9 -`，不以 `-` 開頭（大寫不合規則）。**永遠不從 session 名猜**——猜出來的群組只會把訊息送錯人。
  - `--aib-alias NAME`：再加一個名字（機器名、角色，如 `mgpu`、`NUC`）。可重複給，順序照給的存；規則同 `--group`，但大寫可以。
  - `set` 整列取代：**不給 `--group` 就是沒有群組**（`group_name` 是 NULL），**不給 `--aib-alias` 就是清空**（`aib_aliases` 是 `[]`）。`set` 的 `saved:` 行只在有給時才印 `group=…`／`aib_aliases=…`。
- **啟動時匯出**：ensure 起列的時候，在打進 pane 的那一行（與 row 的 `--env` 同一處、同一個 `quote()`）加上：
  - `AIB_NAME=<session>,<group>,<alias…>`：沒給的部份略過，名字重複時只留第一次出現的（session 永遠第一，誰也不能把它擠掉）。
  - `AIB_AUTHOR=<session>`。
  - 例：session `bsrgpu`、group `bsr`、alias `mgpu`、`NUC` → `env 'AIB_AUTHOR=bsrgpu' 'AIB_NAME=bsrgpu,bsr,mgpu,NUC' 'claude' …`（`--continue` 的第一、第二次呼叫都帶）。
  - **row 自己的 `--env AIB_NAME=…`／`--env AIB_AUTHOR=…` 蓋過生成的值**，只蓋各自那一個（另一個照樣生成）；它仍是 row 的 env，照上一節的白名單規則在那台機器上驗證。生成的那兩個不走白名單。
  - session 名不是合法的 aib 名（1–64 個 `A-Z a-z 0-9 - _ . @`，如含空格）時：**不生成** `AIB_NAME`／`AIB_AUTHOR`（row 自己給的 env 除外），列的 `REASON` 會說「`no AIB_NAME or AIB_AUTHOR is generated: …`」。這種 session 名本來就違反 session 名規則（空格不允許），列是 `invalid`、不會被啟動。
- **顯示**：`fleet sessions` 表格在 `WAKE_ON` 之後多 `GROUP`、`ALIASES`（逗號分隔）、`AIB_NAME` 三欄，沒有的是 `-`；`--json` 每列有 `group`（沒有是 `null`）、`aib_name`（這列會匯出的值；匯不出來、或這列是 `invalid`（不會被啟動）時是 `null`）與 `restart_to_apply`（見下面 `restart-to-apply` 一條）。`aib_aliases` 與 `args`、`env` 一樣，只出現在有列的那一行、且儲存格讀得出來時（沒有給 alias 時在那一行是 `[]`；儲存格讀不出來就整欄省略；快照多出來的、沒有列的行沒有這欄）。`AIB_NAME` 欄是「這列會匯出什麼」，不是在跑的程序實際帶的值——兩者要比，看下一條。
- **提醒**：`fleet sessions`（表格與 `--json` 都）對每個**啟用**、**有效（`ok`）**、且沒有 group 的列，在 stderr 印一行 `fleet sessions: <host>/<session> has no group; give one with …`——只提醒，不猜、不改結束碼。`invalid` 的列不提醒：它不會被啟動，沒有要漏掉的群組。只提醒這次列出的列（`--host`／`--squad` 篩選之後）。
- **`restart-to-apply`**：這列若是本機的、有效的，快照說有 claude 在跑（有 pid），`fleet sessions` 就讀 `/proc/<pid>/environ`（Linux、同 uid，且確認該程序的 `comm` 是 `claude`、程序的啟動時間（`stat` 第 22 欄）與快照替那個 pid 記下的相同）裡的 `AIB_NAME`，和這列會匯出的值比。environ 裡同一個 key 給兩次時取第一個（`glibc` 的 `getenv` 回的、也就是在跑的 claude 看到的那個），空值照空值比，第一個值不是 UTF-8 時說不上來：
  - 不同（舊機器共用的值、或改過 `--group`／`--aib-alias`／`--env AIB_NAME` 之後還沒重啟，在跑的還是舊值）：表格的 `FLAG` 加上 `restart-to-apply`（接在快照的 flag 之後），`--json` 的 `restart_to_apply` 是 `true`。
  - 相同：`restart_to_apply` 是 `false`，`FLAG` 不加字。
  - environ 讀不到、不是 claude、pid 不是本機的（別台快照的 pid 在這台指不到東西）、沒有在跑的 pid、或啟動時間與快照記的不一樣／讀不到（快照沒記下啟動時間也算，pid 被別的程序重用時是這種）：`restart_to_apply` 是 `null`，表格不說——「讀不到」絕不猜成「不同」。macOS 沒有 `/proc`，永遠是 `null`。
  - 只看：不重啟、不 signal 任何程序。改了名字設定要套用，還是等那個 session 由人工（或它結束後由 ensure）重起。
- **儲存與遷移**：表多兩欄 `group_name TEXT`（`group` 是 SQL 關鍵字，不能當欄名）與 `aib_aliases TEXT NOT NULL DEFAULT '[]'`（JSON 陣列，順序照給的）。新建的表直接就有；舊表在 `fleet sessions`、`fleet sessions set` 或 `fleet` 時走 squad 同一條 ALTER 路徑補上，舊列讀成無群組、`[]`。`fleet ensure` 讀這兩欄（本機副本多這兩格），表上還沒有時它自己補——和 `env` 一樣，不碰 `squad`／`flagship`、不建一隊一旗艦索引。儲存格不合規（`group_name` 不是文字（NULL 除外，NULL 是沒有群組）、或 `aib_aliases` 是 NULL、不是文字、不是字串的 JSON 陣列）時該列 `invalid` 並指名是哪一欄；文字讀得出來但違反群組／alias 名稱規則的（`group_name` 有大寫、`aib_aliases` 含逗號之類），讀取端驗證時一樣是 `invalid` 並指名規則。舊版 binary 的 UPSERT 不 `SET` 這兩欄，所以在舊版機器上 `set` 同一列**不會清掉**已存的 group／alias；它新增的列是無群組、`[]`。

### 管理 Codex 預設執行權限

`claudecat fleet codex-access` 預設只查看本機。加 `--host HOST` 可指定單機，`--all` 每次重讀登記主機和最新快照。遠端須已安裝支援這個子命令的 claudecat。主機未回報、快照過期或 SSH 失敗時，會列為 pending 並繼續處理其他主機。新機加入或離線主機回報後，重跑同一指令即可補套用。巡檢和一般更新不會自行放寬權限。

```sh
claudecat fleet codex-access status --all
claudecat fleet codex-access apply --host Thinkpade15
claudecat fleet codex-access restore --host Thinkpade15
```

**風險**　`apply` 會為該帳號補入 `sandbox_mode = "danger-full-access"` 和 `approval_policy = "never"`。未另設限制的 Codex 工作階段可直接使用該帳號的檔案與網路，執行命令不再要求逐次核准。只在確認授權的帳號執行。既有業務核准要求照常適用。

- 每台在執行帳號的絕對路徑 `CODEX_HOME` 下操作 `config.toml`，未設定時使用 `~/.codex`。報告含主機、有效 UID 和實際路徑。若互動 shell 或 launcher 另設 `CODEX_HOME`，請在該環境執行本機命令，SSH 的環境不一定相同。
- 只補缺值，原有明確限制、使用中的 profile 選擇、權限表或系統管理設定會保留並回報。工具不更動 profile、專案信任、核准規則或命令列參數。`profiles=review` 表示還要檢查所選 profile。管理設定、明確限制、寫入失敗或 pending 會回傳非零狀態。
- 寫入時鎖住目錄並以 0600 檔案原子替換。重跑不會重複新增。`restore` 只移除完整的管理區塊，保留其他內容。若區塊已改動則停止並回報。原本已有的兩個設定不會被接管。已開啟的工作階段不會被重啟。
- `fleet inbox --codex` 直接傳遞使用者給的參數。`fleet ensure` 只有在本機白名單允許且既有列明確指定 `codex` 時，才用 Codex 語法新開、`resume --last` 或 `resume -- NAME`。同目錄多個 session 建議指定名稱或 UUID。喚醒已開啟的 pane 不會替它切換權限。
- `runtime=unverified` 表示只核對設定檔。逐機驗收時需從實際入口新開、恢復、重啟後再進入，核對權限並測試無副作用的檔案和網路讀取。若受到其他設定層限制，保留限制並記錄原因。可參考 [Codex 設定優先順序](https://developers.openai.com/codex/config-basic/) 和 [受管理的設定](https://developers.openai.com/codex/config-reference/)。

開發時可跑 `python3 scripts/check-codex-access.py target/debug/claudecat`。它用暫存的 `CODEX_HOME` 和真實 Codex app-server 測試重複套用、新開、重啟、合成歷史恢復、工作區外測試檔、回環網路及回復。測試不讀取正式對話，也不送出模型請求。

### 手動啟動 Codex 與查信

在已登記的 tmux pane 內可省略 `--session`。在已經開好的 Codex 內執行第一行，或在 shell 執行第二行啟動 Codex。

```sh
claudecat fleet inbox --session bsrthink --json
claudecat fleet inbox --session bsrthink --codex -- resume
```

`inbox` 會查本機登記，包含停用自啟的列。它用 AIB 自己的 `pending --to-me` 核對主機別名，併入目前的 `AIB_NAME`、session、群組、別名、列上的收件設定與 wake-on 地址，排除同機其他 session 的名字。stderr 列出目前程序的有效名稱、缺少的名稱、合併結果及可直接執行的 `aib pending` 指令。請在要檢查的 Codex 內執行，外部 shell 只能看到自己的環境。

預設查所有板，可用 `--board agent-portal-tpm` 限定一板。合併後一次查詢，由 AIB 去重，固定用 session 名當 reader，查詢不寫已讀。若無法核對主機別名，會印出警告。已開啟的 Codex 保留原環境。`--codex` 只為新程序設定 `AIB_NAME`（session 排第一）和 `AIB_AUTHOR`（session 名），不改全機設定或自啟狀態。

### 明確派工的逾時通知

當值的 `fleet patrol` 每輪在心跳後掃描各小隊 `--wake-on` 指定的板。首次以板尾建立基準，之後用專用 reader `claudecat-dispatch` 追蹤新訊息。小隊中停用自啟的 session 也納入，巡檢不會因此開啟或操作該 pane。主備巡檢程序可各設 `CLAUDECAT_DISPATCH_TIMEOUT_SECS`（正整數，預設 1800），從發文時計算，最早於逾時後的下一輪通知。

- `To:` 必須能唯一對應小隊成員的 session、別名或該板的 wake-on 收件名。首行內文用 `[dispatch]`、`[派工]`、`派工：` 或 `NUC 派工給 bsrthink` 等明確格式。一般公告與 `all`、`*` 廣播略過。
- 收件人以 session 名或可辨識的身分回覆 `Re #訊息ID` 並附內文，即停止追蹤。原派工者可同樣回覆，內文以 `[cancel]`、`取消` 或 `撤回` 開頭。同機多個 session 請用 `aib post ... --author bsrthink --reply-to 9708` 明示作者。打字、畫面回應、idle、讀取進度都不算回覆。
- 通知前重查該小隊的旗艦。沒有唯一且啟用的旗艦就保留待辦。通知送到旗艦 wake-on 的第一個有效地址，未設定時用原板與旗艦 session 名。通知含板名、訊息 ID、收件名、最後一次喚醒結果和讀取進度，無紀錄時標示 `unknown`。
- 小隊沒有唯一且啟用的旗艦時，逾期待辦保留、不寄出通知，巡檢每輪在 stderr 印一行 `fleet patrol: dispatch overdue <board> #<id> session=<s>: squad <q> has no single enabled flagship; kept, nobody notified`；旗艦出現後，下一輪照常只通知一次。
- 派工收件人唯一對應到未設定小隊的登記列時，沒有總管可升級，巡檢在觀察到該訊息時印一次 `fleet patrol: dispatch <board> #<id> session=<s>: no squad, overdue cannot be escalated`；一般公告、`all` 與 `*` 廣播不印。
- 共用 Turso 的 `claudecat_fleet_dispatch_watch` 保存游標與待回覆資料，`claudecat_fleet_dispatch_delivery` 保存送達狀態，兩者都不保存內文。巡檢讀完分頁才告警。發送前以條件更新取得唯一發送權，避免重啟、主備重疊或交接重送。若發送結果不明，巡檢記錄 `dispatch notice unconfirmed`，不自動重送。取得發送權後若程序中斷，這次通知可能漏送。

### 分隊（squad）

期望清單的每一列可以屬於一個隊（例如 bsr 隊、saleslead 隊），每隊最多一個旗艦。隊**只是編組資訊**：`fleet ensure` 與巡檢照舊只看 `enabled`，隊與旗艦不影響誰被補起、怎麼補。

- **寫入**：`fleet sessions set … --squad bsr [--flagship]`。隊名 1–32 個 `a-z 0-9 -`；`--flagship` 一定要搭配 `--squad`，不合規則都是參數錯誤（exit 2），什麼都不送。`set` 整列取代，所以**不給 `--squad` 就是不屬任何隊**（原本的隊會被清掉）。
- **一隊一旗艦**：把一列設成某隊旗艦時，若同隊已有**另一列**是旗艦，拒絕（exit 1、不寫入），訊息指出現有旗艦（`host/session`），先把那列以不帶 `--flagship` 的 `set` 改成隊員再設。同一列重設不算衝突。規則由資料庫的 partial unique index `claudecat_fleet_sessions_v2_one_flagship`（`ON claudecat_fleet_sessions_v2(squad) WHERE flagship = 1`）守住；寫入前的檢查只是為了給友善訊息。兩台同時 `set` 同隊旗艦時，後寫的那台被索引擋下（UNIQUE constraint），再查一次現有旗艦，用同樣的訊息拒絕。
- **列表**：`fleet sessions` 表格第一欄是 `SQUAD`（旗艦 `bsr*`、隊員 `bsr`、無隊 `-`）；排序是有隊的依隊名、同隊旗艦在前、再依 host、session，無隊的排最後（都是逐位元組比，大寫排在小寫前）。`--squad NAME` 只列那一隊（可與 `--host` 併用）。`--json` 每列都有 `squad`（無隊為 `null`）與 `flagship`（bool）。
- **總表**：`claudecat fleet` 表格上方、巡檢那幾行之後，每隊一行：`squad bsr: flagship NUC11i5/bsrnuc (enabled); members: Thinkpade15/bsrthink (disabled), …`（沒有旗艦寫 `flagship -`，沒有隊員寫 `members: -`，`enabled` 讀不出來寫 `unknown`）；沒有任何隊就不印。期望清單讀不到時表格照印，stderr 說一行。`fleet --json` 不變（仍是主機陣列），隊的資訊只在 `fleet sessions --json` 每列的 `squad`／`flagship`。
- **儲存與遷移**：表多兩欄 `squad TEXT`（可 NULL）、`flagship INTEGER NOT NULL DEFAULT 0`，以及上述一隊一旗艦的索引。新建的表直接就有兩欄；舊表在 `fleet sessions`、`fleet sessions set` 或 `fleet` 時補上，分兩趟：先在同一個 pipeline 裡 `CREATE TABLE IF NOT EXISTS` 並讀 `pragma_table_info`，缺哪欄才各送一次 `ALTER TABLE … ADD COLUMN`（Hrana batch 的 condition 分不出錯誤種類，所以不用它）。ALTER 回 `duplicate column name` 視為成功（另一台剛好同時補上）；讀欄位或 ALTER 的其他任何錯誤都讓指令失敗並印出 Turso 的原話。欄位齊了才在下一個 pipeline 開頭 `CREATE UNIQUE INDEX IF NOT EXISTS` 索引。重跑不會再 ALTER。`fleet ensure` 只讀 `squad`（供 board wake 的 AIB 自動同步寫該隊的 coordinator 表）、不讀 `flagship`，也不做這兩欄的遷移；巡檢兩欄都不讀。
- **與舊版共存**：舊版 binary 的 UPSERT 只 `SET` 它列出的欄位，在舊版機器上 `set` 一列**不會清掉**該列的隊；它新增的列是無隊、非旗艦。舊版 SELECT 列欄位名，加欄位不影響它。反過來，要改隊只能用新版。

### 總管（coordinator）：守則、來源健康與未結事項

一隊的總管是誰，事實來源仍是那列旗艦（見上節）；`fleet coordinator` 在它旁邊補三件事，全部存在 Turso 的 `claudecat_fleet_coordinator*` 三張表，任何機器查同一份：守則全文與版本、逐來源的健康、未結事項。接任者打一條 `show` 就看懂誰是總管、守則在哪、能不能叫醒、還欠什麼。

- **守則**：`fleet coordinator set --squad bsr --file RUNBOOK.md [--backup aib:BOARD:TO]`。至少給一個欄位；空檔或超過 1 MiB 的檔拒絕。`--file` 整份取代，存全文與其 sha256 前 12 碼的 hash、更新時間與更新者（本機 hostname）；repo 裡的守則檔仍是編輯來源，上傳動作即發布並釘住版本，漂移看 hash 就知道。`--backup` 格式同列上的 `notify`，空字串（`--backup ""`）清掉該欄。
- **來源健康**：`fleet coordinator source set --squad bsr --source jira (--ok | --error KIND)`（自由字串）。`--ok` 記下成功時間並清掉錯誤；`--error` 只記失敗時間與種類（如 `login_expired`），成功時間不動。從沒回報過的來源不顯示。**只有失敗、沒有成功是「查詢失敗」，不會被讀成零筆待辦**。
- **未結事項**：`items add --squad S --source SRC --ref REF --title T [--owner H/S] [--next T] [--due EPOCH]`。自然鍵是 `(squad, source, source_ref)`：重複 `add` 只刷新 `last_seen_at`、回報既有列，不重複派工、不覆寫 title／owner。owner 預設旗艦，明給時只驗 `HOST/SESSION` 的形狀（`.` 是本機）。`items list [--all]` 預設藏起 accepted。`items update … [--status S] [--next T] [--evidence T] [--due EPOCH] [--owner H/S]` 的狀態可任意互轉（`received`／`read`／`working`／`waiting-evidence`／`accepted`）；`items accept` 是轉 accepted 的簡寫。**轉 accepted 必須有非空 evidence**（本次給定或既有），否則拒絕、不寫入。進 `waiting-evidence` 會清掉 evidence（待補什麼寫在 `--next`），之後要先 `update --evidence` 補上新證據才能 accept。`update` 與 `source set` 都不動 `last_seen_at`。
- **AIB 自動同步**：列設了 `wake_on` 且屬某個隊時，board wake 的讀板結果自動寫進該隊的來源健康與未結事項（不經這節上面的手動指令），來源名逐板分開、形如 `aib:<board>`。讀到給該列的新訊息 → 來源記 ok，每則訊息建一列 open item（`source` 同上、`ref` 是訊息 id、title 是內文第一行有意義的那行——跳過開頭的 `Re #…`／`To:` 頭與空白行、`printable` 跳脫後截斷 80 字、整則只有標頭時用 `aib:<board> #<id>`；owner 是該列的 `host/session`；status `received`；next_step 放看板叫醒的指引一句），同一訊息再讀到只刷新 `last_seen_at`。讀板失敗 → 來源記 error，種類粗分：llm4cc 起不來／等不到／逾時／非零結束屬傳輸類記 `unreachable`，有應答但形狀不對記 `read_failed`；錯誤原文不寫進表也不寫進這條新 log。安靜的一輪（讀到、但沒有給該列的新訊息，含第一次見到板子時的歷史）不寫、游標照舊。沒設 `wake_on` 的列不讀板，沒 squad 的列不寫入（不留無主資料）。寫入失敗（Turso 不通等）只記一條 `board-coordinator-failed` log，叫醒、游標與回執照常。自動建 item 不已讀：它不動該列在板子上的回執、`told` 判定與游標，該讀的仍由該列自己讀。
**Jira 輪詢契約**：claudecat 不內建 Jira 用戶端、不讀也不存 Jira 憑證；Jira 的來源健康與事項由 patron 排程的外部腳本（如 cron 定期跑）以同樣的 `source set`／`items` 指令回報，照 #13 驗收案例 3、5 的形狀：登入失效是查詢失敗（`--error login_expired`）、查到零筆是成功（`--ok`、不建 item），兩者不混；查到的票以自然鍵 `(squad, jira, <票號>)` 建列（acli 查詢本身、JQL 與欄位形狀由 patron 那邊決定，下面只是形狀示範）；回報的附件 CSV 只有標頭就是待補件，把該列轉 `waiting-evidence`，缺什麼寫進 `--next`；補件抵達後先以 `--evidence` 補上新證據，才可 `accept`。

```sh
#!/bin/sh
# Jira 輪詢（形狀示範）：由 patron 排程執行（如 cron 每 N 分鐘一輪），
# claudecat 本身不跑這個、不碰 Jira 憑證。
SQUAD=bsr
CC=claudecat

# 1) 登入失效／查不到：記 error、不建 item（「查詢失敗」不等於「零筆」）
if ! acli jira workitem search --jql '<patron 的 JQL>' >/dev/null 2>&1; then
  $CC fleet coordinator source set --squad "$SQUAD" --source jira --error login_expired
  exit 0
fi
# 查到了（零筆也一樣）：記 ok、不建 item
$CC fleet coordinator source set --squad "$SQUAD" --source jira --ok

# 2) 每張票一列；自然鍵 (squad, source, ref) 去重，重跑同一票只刷新 last_seen
$CC fleet coordinator items add --squad "$SQUAD" --source jira --ref PROJ-123 \
  --title '<票的標題>' --next '<下一步>'

# 3) 回報的 CSV 只有標頭：轉待補件，缺什麼寫在 --next（會清掉 evidence）
$CC fleet coordinator items update --squad "$SQUAD" --source jira --ref PROJ-123 \
  --status waiting-evidence --next 'CSV 只有標頭，缺資料列，請補件'

# 4) 補件後：先用 --evidence 補新證據，再 accept
$CC fleet coordinator items update --squad "$SQUAD" --source jira --ref PROJ-123 \
  --evidence '已收到補件 CSV（資料列已齊），與原回報對上'
$CC fleet coordinator items accept --squad "$SQUAD" --source jira --ref PROJ-123
```

- **交接**：`fleet coordinator transfer --squad bsr --to HOST/SESSION [--note T]`。目標列必須存在、屬於該隊且啟用，否則拒絕、不動任何資料。旗艦切換是手術式的單欄 UPDATE（先清該隊其他列的 `flagship`、再設目標）——不走整列取代，其他欄位與 `updated_at` 都不動。接著把未 accepted、owner 是舊旗艦的 items 全部改派給新旗艦並印出筆數（accepted 不改派）。中途失敗最多留下「旗艦已換、items 未改派」，**重跑同一指令會補完**；目標已是旗艦時切換部分是 no-op。`--note` 不落欄，只在輸出回顯。
- **一次看完**：`fleet coordinator show --squad bsr [--full] [--json]`。印旗艦（host/session、下一行 `隊長：<稱號>`，讀不到角色時是 `-`、登記 launcher、實際前景程式、喚醒能力）、旗艦主機的工具登入（codex／turso／wrangler 的版本與 `logged_in`；登記 launcher 是 codex 而登入未確認時加警告）、守則 hash／時間／更新者（`--full` 印全文）、備援、來源健康逐來源、未結事項（未 accepted 者依狀態與期限排序；accepted 只顯示計數）。這隊沒有旗艦時明說「此隊無旗艦」並列隊員；沒有 coordinator 列時守則寫「未設定」。`--json` 是 script-facing 的最小契約：頂層與旗艦物件都有 `wake_capability`（`board-wake`／`notify-only`／`unknown`）與 `mismatch`，欄位名照資料模型的名稱，`runbook_text` 只在 `--full` 時出現；`captain_label` 是隊長稱號，讀不到角色時是 `null`。

- **監督回來摘要**：`fleet coordinator return-watch [--squad S] [--simulate-return]`、`fleet coordinator return-preview --squad S`、`fleet coordinator return-ack --squad S`。偵測在被指定的監督工作站**本機**進行（先支援 Windows+WSL）：設定沿用 `fleet-allow.toml` 的先例，本機檔 `~/.config/claudecat/fleet-return.toml`（`enable`、`squad`、`idle_threshold_minutes` 預設 10、`poll_interval_secs` 預設 15、`resume_idle_secs` 預設 60），永不進 Turso；無檔案或 `enable=false` = 未啟用，行為完全不變，非 Windows/WSL 主機明確回報不支援而退出。watch 是獨立前台迴圈（Ctrl-C 離開，不進 patrol）：以 powershell.exe 的 `GetLastInputInfo` 取最後輸入 tick（32 位元繞回由取樣序列的純函數狀態機展開），idle 曾超過門檻（watcher 啟動時已超過也算）後回落到接近零才產生一次回來事件——解鎖本身即輸入、idle 歸零，同路徑；鍵盤內容、滑鼠位置、螢幕影像一概不收集，只讀 idle 秒數，排程醒機、SSH、背景測試與艦隊自動輸入不重置 tick、天然不算回來。`--simulate-return` 是人工注入事件的測試入口，不代表偵測結果。去重以「最後輸入時刻」為自然鍵（事件 id 即其 unix 秒）：本機 watcher state 檔（`fleet-return-state.json`，同機重啟不重報）與 coordinator 列的新欄位 `last_return_event_id`／`last_return_at`（跨總管交接不重報；加欄走既有冪等 ALTER 慣例，舊 binary 不受影響）。手動 AFK 以唯讀 `cort afk status --format json` 查詢（絕不寫入 cort）：AFK 中摘要排隊不交付，待明確解除後補送；AFK 無法確認時摘要明示「無法確認」。摘要由 claudecat 只組事實（優先序：需要人決定的事——逾期 due、waiting-evidence、來源 error——最前；其後離席期間新完成、未結依 status、進行中、來源健康變化、cort 未決事項唯讀 `cort question list --open`，查不到就明示未接入；來源逾舊或未接入明說「無資料（最後成功 …／未曾回報）」，不把缺資料寫成沒有工作；無變化時只有表頭與進行中項目），旗艦 pane 可安全打字時（idle 的 claude 或 codex，走既有打字路徑）把單行摘要打進 pane 並記 `delivered`（已通知），忙碌／程式不符／AFK 中存入 `last_return_summary` 等欄位並記 `pending`，之後每次 watcher tick 檢查補送；摘要尾附 `fleet coordinator return-ack --squad S` 一行，總管 agent 回報後執行記 `acked`（`show` 新增「監督回來」區塊，`--json` 帶 `return` 物件，三態分明）。`return-preview` 只組裝印出、不寫任何狀態。專案語意由 pane 裡的總管 agent 負責，claudecat 只做偵測、路由、交付與去重。

**喚醒能力**怎麼分（`show` 與 `--json` 共用）：實際程式是 claude 或 codex → 可喚醒（board wake 會打字進 pane；codex 的回執分級與備援見下面「板子訊息的叫醒」一節的 codex 一條）；實際是其他已知程式 → 僅通知、需人工喚醒，備援是 coordinator 的 `backup`、沒有就旗艦列的 `notify`；實際未知（沒程式、shell 在前景、或快照過舊）→ 尚無法確認，並附 snapshot 年齡。登記與實際同屬已知程式且不同就是「不符」（含登記 claude、實際 codex 與登記 codex、實際 claude 的反向情況；兩者都仍可喚醒，但照樣標不符——登記問題與喚醒能力是兩件事）。實際程式來自快照新增的平行欄位 `program`：`fleet push` 在回報主機上、只看該列 window 的 pane，把前景程序分類成 `claude`／`codex`／其他 comm（nvm 版 codex 的 comm 是 `node`，靠 exe/cmdline 含 `@openai/codex` 等標記認領；分類在本機完成、只存結果，不存原始 cmdline）。它不改變 `running` 的語意、主表與 sessions 列表的呈現；macOS 快照第一版判定不了時記 None。

**旗艦警示**。文字版 `fleet`、實際執行巡檢的 `fleet patrol` 和 `fleet coordinator show` 會警示旗艦停用或主機快照過期，並請人先用 `claudecat fleet sessions` 核對。工具不會自動交接，也不建議交給誰。不比對 cort 的角色租約：租約是每個專案一份，旗艦是每個小隊一個，兩者不同機不算異常。

`fleet --json` 保留原有主機陣列。`coordinator show --json` 有警示時加 `flagship_warning`。

**第一版不做**：Jira 不內建自動巡檢（見上「Jira 輪詢契約」，由 patron 排程以指令回報；AIB 已由 board wake 自動同步，見上「AIB 自動同步」）、守則不從 repo 自動同步（`set --file` 是人工發布點，hash 讓漂移可見）。codex 的板子叫醒（打字與回執）已做，見下面「板子訊息的叫醒」一節；卡住與開機叫醒仍只對 claude。

### 實際狀態（程序層，`fleet sessions` 的 actual 欄）

期望清單原來只顯示「想要的狀態」（`STATE ok`＝那一列有效），讀起來像一顆健康燈：一列 `enabled:false, ok` 的 session 其實在跑、還每個請求都失敗，表面上一點都看不出來。所以 `fleet push` 的 `desired_sessions` 每列**多**回報該 session pane 下實際跑著什麼（新增欄位都可省略，舊讀者照樣讀得懂；`state` 欄位與意義不變，MISS／NORC 計數不變）：

- `running`：本列的 pane（列有 `--window` 時只看該視窗，沒有時整個 session；與 `fleet ensure` 判斷時看的同一批）下有沒有 claude；`pid`、health、variant、model 也只取這一批。**停用的列照樣找**（列停用了，claude 可能還在跑）；列本身讀不出來（`invalid`）則一律不說（None）。
- `pid`：找到的 claude 中最低的 pid。`pid_start` 是那個 pid 的啟動時間（`stat` 第 22 欄，讀不到就省略），供 `fleet sessions` 的 `restart-to-apply` 比對在跑的程序是不是快照那一個（見「每個 session 自己的 aib 名稱」一節）；`fleet sessions --json` 的 `actual` 物件不寫這一欄。
- `activity_at`：該 claude 最後活動時間（RFC 3339 UTC）＝其 pid 檔的 `statusUpdatedAt` 與 transcript 檔案 mtime 中較晚者。
- `health`：busy／dialog／idle／idle-shells／compact-stuck／api-error（來源見下）；說不上來就是 None。status 是回報那台的 claudecat 不認得的值時 health 照樣 None（不猜），但同列另帶 `health_unknown`：那個 status 的原文（至多 32 字），供顯示與除錯；它只在這個情況出現，舊版快照沒有這一欄。
- `health_unknown`：見上一點——pid 檔裡不認得的 `status` 原文（封頂 32 字、印出時跳脫控制字元）；其餘情況省略。
- `wake`：叫醒的結果（`woken`／`not-submitted`／`cannot-wake`／`dialog-stuck`），來自 `fleet ensure` 寫在狀態檔的紀錄；沒有進行中的卡住或對話框就是 None。見「叫醒卡住的 session」。
- `flag`：`desired-not-running`（列啟用、有效、卻沒有 claude）、`closed`（有事才開的列，正常關著）或 `running-not-desired`（列停用、claude 卻在那裡跑）；其餘 None。

另有快照欄位 `undesired_sessions`：本機每個**在 tmux session 裡**、但沒有任何列以該 session 名的 claude（在純終端機裡跑的不算 fleet session；pane 說不出來的不列）。每項帶 tmux session 名、pid、cwd、activity_at、health（不認得的 status 時改帶 `health_unknown`，同上一點）與 `flag: running-not-desired`。這些計算都在 `fleet push` 既有的 2 秒時限內完成（超過就整個不回報，不給半套猜測），不多連任何網路。**在 tmux 之外的 claude 不是 fleet 完全看不到**：`RUN` 與 `run_state` 只說該列 tmux session 的 pane，所以該份工作的一個 tmux 外 claude（例如 `claude --bg` 的背景工作，不在任何 pane 底下）不會出現在該列的 actual 或 `undesired_sessions` 裡，該列顯示 `RUN no`／`not_running`——那只說 pane 裡沒有 claude，不證明沒有人在做那份工作。只是 `fleet` 表的 `SESS`／`sessions_busy` 數的是那台機器上該使用者每個 claude 程序（tmux 內外都算；`IDLE`、`STALE` 列的 `sessions_busy` 當 0，`SESS` 仍是最後回報的總數），而本機 `fleet ensure` 對到同一 `dir` 的 tmux 外 claude 會報 `running-elsewhere`（目錄讀不到時 `indeterminate`）、計入 MISS，也不會再起第二份。

**health 的來源**（都是 Claude Code 的內部檔案，讀不到或不認得的格式一律「不說」，絕不猜）：

- 每個執行中的 claude 一份 `<設定目錄>/sessions/<pid>.json`。設定目錄＝該程序自己的 `CLAUDE_CONFIG_DIR`（絕對路徑才算；Linux 上從 `/proc/<pid>/environ` 讀這一個變數——這是快照唯一碰環境變數的地方，值本身不外送——讀不到就用 `~/.claude`）。檔內 `pid` 相符、且 `procStart` 與程序實際啟動時間（兩邊都知道時）相符，才算這個程序的檔（4.8 的同一條規則）。
- 檔內 `status`：`busy`→busy；`shell`→當成 `idle` 讀 transcript，只是純 idle 的時候 health 叫 `idle-shells`（Claude Code 2.1.341 在回合已結束、但它在背景開的 shell 還在跑時寫這個值——NUC #8516 實測：三個 status 是 `shell` 的 session 畫面都停在提示字元、寫著「done … N shells still running」，沒掛背景 shell 的是 `idle`）。叫醒、板子訊息、compact-stuck／api-error 與 episode 結束都把它當 idle（可以叫醒）；`idle-shells` 這個名字是給要重啟或關 session 的人看的：那裡還有背景工作，重啟會殺掉它們，要當成忙碌；`waiting`（畫面上有對話框或選單）→dialog；`idle`→再讀 transcript：`<設定目錄>/projects/<slug>/<sessionId>.jsonl`，`slug` 是 cwd 裡每個**不是** ASCII 英數字的字元換成 `-`（`/home/yanggf/a/claudecat`→`-home-yanggf-a-claudecat`），只讀**最後 256 KiB**，`isSidechain` 行略過——最後一個 `compact_boundary` 之後沒有 assistant 行、且它超過 `CLAUDECAT_STUCK_COMPACT_MIN` 分鐘→compact-stuck（`compactMetadata.trigger` 是 `manual` 的——有人下了 `/compact`——停在提示字元本來就對，算 idle）；該 compaction 之前的失敗呼叫已過去，不算 api-error；否則最後一個 assistant 行有 `isApiErrorMessage:true`→api-error；再否則 idle。tail 只剩一行（單一訊息比 256 KiB 還長）→不說。其他 status 值→health 不說、也不猜，但不靜默：原文進 `health_unknown`（封頂 32 字、`fleet sessions` 表格的 HEALTH 欄顯示成 `?<status>`、`--json` 的 `actual.health_unknown`，印出時控制字元跳脫），`fleet ensure` 那一列的 detail 也寫 `health cannot be told: status <x>`。
- pane 下若有 claude 跑在另一個 claude 底下（session 把 `claude -p` 當工具跑），只看最外層那個：它才是這個 session 的 Claude；同層好幾個時 pid 取最低、health 不說。
- `CLAUDECAT_STUCK_COMPACT_MIN`（分鐘，預設 10）：不是正整數時印一行 stderr 警告、照用 10，push 絕不為它失敗。

**`fleet sessions` 表格**：標題 `STATE` 更名為 **`ROW`**（它說的是那一列的有效性；JSON 的鍵仍是 `state`）。`REASON` 之後新增以下欄：

| 欄 | 意義 |
|---|---|
| RUN | 該 session 有沒有 claude 在跑。新鮮報告說的照舊是 `yes`／`no`，有事才開而正常關著的是 `closed`；報告過舊（`report_stale_min`，含 `updated_at` 讀不出來的）是 `? (yes 3h ago)`／`? (no 3h ago)`（那時它說的；沒說 running 就只有 `?`），PID、ACTIVE、HEALTH、WAKE、FLAG 那時全是 `-`；回報的建置還不回報這個（平台不回報 desired、快照也沒有 `panes_told` 的舊版 macOS）是 `n/a`，表下一行說明來意；其餘說不上來是 `-`。macOS 新版的 RUN 只說「該 tmux session 的 pane 底下有沒有 claude」，不說它是不是在前景：以快照的 `sessions` 對到該 session 名（同 session 好幾份時先取 cwd 是這列目錄的，`~/…` 以目錄在 home 之後的路徑比對，否則 pid 最低），pane 清單讀得到而沒有就是 `no`、讀不到就是 `-`，PID 只在 `yes` 時有，ACTIVE、HEALTH、WAKE、FLAG 恒 `-` |
| ACTUAL | pane 前景實際在跑的程式（快照的 `program` 分類）：`claude`／`codex`／其他 comm 原樣；`-`＝快照沒說（只有 shell、舊版快照沒有這個欄位、macOS 或說不上來）；`-*`＝報告過舊（超過 `report_stale_min`）時的未知——舊快照的程式不會拿來充現況。它與 `EN`（自啟設定）、`RUN`（指定 launcher 的 claude 在不在）是三件不同的事：停用後手動在同名 pane 跑 Codex，這一列是 `EN 0`、`RUN no`、`ACTUAL codex`。前景程式不等於健康檢查成功，它不改變 RUN／FLAG／health 的判斷 |
| PID | claude 的 pid（多個取最低）；`-`＝沒有或說不上來 |
| ACTIVE | `activity_at` 的年齡（`format_age`：`12s`/`5m`/`3h`/`2d`）；`-`＝說不上來 |
| HEALTH | busy／dialog／idle／idle-shells（在提示字元、背景還有 shell：可叫醒，但重啟會殺掉背景工作）／compact-stuck／api-error；`?<status>`＝health 說不上來、但那台回報的 claude 的 pid 檔 status 是該版不認得的值（原文，封頂 32 字、已跳脫）；`-`＝說不上來 |
| WAKE | 叫醒的結果，卡住那一段（episode）持續期間才有：`woken`（已打過叫醒字句）／`not-submitted`（最後一次打了字句、沒被收下，框裡還留著一份）／`cannot-wake`／`dialog-stuck`；`-`＝沒有（或那台的 binary 還沒有這個欄位） |
| FLAG | `desired-not-running`／`running-not-desired`（快照的），後面可再接 `restart-to-apply`（在跑的 claude 的 `AIB_NAME` 不是這列會匯出的值，見「每個 session 自己的 aib 名稱」一節）；`-`＝無。停用列（`EN 0`）不會在表格顯示成缺席警報：快照若帶 `desired-not-running`（例如停用之前推的、停用後還沒再推一份），表格改顯示 `disabled`（`--json` 仍是快照原本的 flag，不變） |
| SNAP | 那台主機快照（`claudecat_fleet`，與 `fleet` 同一次讀取）的年齡；該台有快照就填（即使快照沒有這個 session 的字），沒有快照才是 `-` |

連線方式：每列以（session, window）對到該主機**最新快照**裡的對應列；對不上（該台沒推過、快照沒回報期望清單、或沒有這個 (session, window)）就整個 actual 說不上來。表下有過舊的列（`?`）時另有一行圖例說明 `?` 是過舊報告的話、不是現在；有 `n/a` 的列時另有一行說明那是回報的建置還不回報 session（舊版 macOS 的快照沒有 `panes_told`）——新版 macOS 快照有 `panes_told` 時就照一般列讀：它的 `actual` 形狀與 Linux 列相同、不知道的欄位一樣省略，`running`／`pid`／`activity_at`／`health`／`health_unknown` 之外全是空（後三項讀 `~/.claude` 下的狀態檔，`procStart` 要和程序啟動時間一致；設定目錄在別處、或還沒升級的說不上來。`flag` 也沒有，所以 macOS 列不會有 `desired-not-running`）。`--json` 每列多 `actual` 物件 `{running, pid, activity_at, health, health_unknown, wake, flag, program, snapshot_at}`（沒說的欄位省略；`health_unknown` 只在 health 說不上來且原因是該版不認得的 status 時出現，同欄位清單上兩點；`program` 是 ACTUAL 欄的值，只有 shell 在前景時省略），說不上來是 `null`；並多四個欄位：`run_state`（每列都有：`running`／`not_running`＝新鮮報告說在跑／不在跑、`stale`＝報告過舊、`platform_not_reported`＝回報的建置還不回報（沒有 `panes_told` 的舊版 macOS 報告，多舊都一樣；新版 macOS 報告過舊一樣是 `stale`）、`not_told`＝其餘說不上來）、`run_reason`（只有 `not_told` 有值：該台快照的 `desired_sessions_error` 原文、或「no snapshot for this host」／「no such session in the snapshot」／「snapshots unreadable」／「the snapshot does not say whether it runs」等，其餘是 `null`）、`snapshot_at`（該台有快照就有它的 `updated_at`，沒有是 `null`）與 `last_seen`。`stale` 時 `actual` 是 `null`、快照那時說的全部在 `last_seen`（形狀同 `actual`），所以舊的 `running: true` 不會被當成現在；其餘狀態 `last_seen` 是 `null`。undesired 的 claude 以**額外的行**附在表尾（期望清單的欄位 `-`、ROW `-`、FLAG `running-not-desired`、SESSION 是它的 tmux session 名、DIR 是它的 cwd），遵守 `--host`，`--squad` 時不列出；它那台的報告過舊時同樣是 `stale`／`? (yes … ago)`。**macOS 沒有 `running-not-desired` 列**：它的快照不回報 undesired 清單，在 macOS 的 claude 只會出現在它所屬 session 那列的 `actual` 裡（或沒有列對到它時不列）。快照表讀不到時：表格照印、actual 那幾欄全 `-`、stderr 說一行、結束碼不變（`--json` 的 `run_state` 全部 `not_told`、`run_reason` 是 `snapshots unreadable`）。

這一切都只描述**程序層**：在不在跑、最後什麼時候動、卡在哪。不評斷帳號或模型。

### 叫醒卡住的 session（wake 與 notify）

Claude 有時在 compaction 之後或 API 錯誤之後停在提示字元，沒人推它就不會動。`fleet ensure`（巡檢每 10 分鐘在每台跑一次）現在對本機每個**啟用且有效**、claude 在其中跑的列判斷一次，必要時打一行字叫醒它。只看程序層：用的是上一節的 health（Claude Code 自己的 pid 檔與 transcript 尾巴）；不讀 transcript 的內容；板子只有設了 `--wake-on` 的列才讀（只讀 `To:` 行與 id，見下），pane 畫面只讀輸入框與 `esc to interrupt`，也沒有角色的概念。

**列上的三個設定**（`fleet sessions set … [--nudge TEXT] [--notify aib:BOARD:TO] [--wake-on aib:BOARD:TO]`；整列取代，不給就是 NULL）：

- `--nudge TEXT`：叫醒時打的字句，1–500 個字元、不得含控制字元（換行也是；字句打完另按一個 Enter，第二行會是第二則訊息）。打字時前面加固定前綴 `[claudecat wake] `（見下面「叫醒前綴」；列上存的是原句，本來就帶前綴的不重複加；AFK／不知道時後面再接一句監督狀態的話，500 字上限算打出的全句，放不下時接句改短句或不接，不截列上的字句，見「監督在不在」一節）。NULL＝預設字句，一行（前綴是字句本身的一部份）：
  `[claudecat wake] this session stopped after a compaction or an API error. Continue the work in progress. This is a scheduled wake, not a reply from the user.`

**叫醒前綴**：claudecat 打進 claude 的每一行字——卡住叫醒的預設字句、列上自訂的 `--nudge`、板子叫醒的固定字句、開機叫醒的固定字句——都以 `[claudecat wake] ` 開頭。叫醒是真的打字並按 Enter 送出，Claude Code 收到的就是一則使用者訊息；cort 的 AFK hook 靠這個前綴認出這是排程叫醒、不是監督回來（板 #8550、#8552，前綴名單由 cort 維護）。前綴在打字時才加、不存進列；畫面檢查（框裡是不是自己打的那句）比對的正是含前綴的全句。升級的兩個例外：(1) 升級前已在等（pending）的那批板子叫醒保留存檔的原文，所以可能沒有前綴——那是當初打出的字，那批結束後新的一批就有前綴；(2) 舊版送不出去、留在框裡的字句（舊的預設字句，或列上字句不帶前綴的樣子）跟現在要打的那句不同，畫面上也分不出它是不是人打的，所以一律算人的草稿：不清、不打、不算一次（輪到叫醒時 log `skip:input-has-draft`；還在重試間隔內的照舊先記間隔的 skip）。草稿不增加次數：升級前次數還沒用完的，不會因此走到 `cannot-wake`、不發通知，那一列在 `fleet sessions` 上一直是 compact-stuck／api-error，要人看到後自己清掉框裡的字；升級前次數已經用完的，照舊記 `cannot-wake` 並照列上的 notify 通知（這在讀框之前，框裡的字一樣不動）。這和舊版放棄後留在框裡的字句是同一個已知限制。
- `--notify aib:BOARD:TO`：叫不醒時由跑 ensure 的那台發到哪個板。BOARD 與 TO 各是 1–64 個 `A-Z a-z 0-9 . _ , -`（TO 可用逗號列好幾個收件人），且不以 `-` 開頭（`llm4cc` 會把它當旗標讀；比 `[A-Za-z0-9._,-]{1,64}` 多這一條）。NULL＝只寫 log。
- `--wake-on aib:BOARD:TO`：板上有人留言給這列時把它叫醒（語法同 `--notify`，TO 也可用逗號列）；見下面的「板子訊息的叫醒（wake-on）」。NULL＝不為這列讀任何板。
- 表格多 `NUDGE`（`default`／字句；讀不出來的列 `-`）、`NOTIFY` 與 `WAKE_ON`（`-`＝只 log／不讀板）三欄，在 `ENV` 之後；`--json` 每列有 `nudge`、`notify`、`wake_on`（NULL 是 `null`）。表上多 `nudge TEXT`、`notify TEXT`、`wake_on TEXT` 三欄（可為 NULL），舊表走 squad 同一條 ALTER 補上；`fleet ensure` 讀這三欄，表上還沒有時它自己補（和 `env` 一樣）。

**什麼時候叫醒**——health 是 `compact-stuck` 或 `api-error`（兩者都要求 pid 檔 `status` 是 `idle` 或 `shell`），而且：

- 沒有正看著目標視窗的 client 在 15 分鐘內打過字（同 attended 的規則，見下面「有人在用」）、session 沒被 `--hold`、pane 不在 copy-mode 也沒死；
- 該 claude 是 pane 終端機的**前景**程序（`comm` 是 `claude`）——字一定落在它的提示字元，不會落進 shell 或別的程式；
- 打字前再讀一次機器（先把次數寫進狀態檔、同步之後）：同一個 claude、同一個 health、同一個 episode，條件仍成立；
- 打字那一刻 tmux 自己再守一次（`if-shell`，同 `fleet ensure` 起 session 時的 guard）：pane 還是讀到的那個 pane、不在 mode 裡、前景程序的名字還是 `claude`、目標視窗沒有人正看著並動過（見下面「有人在用」）。


**有人在用**（`attended`；起 session、卡住／板子／開機叫醒、監聽投遞、重啟都用同一套）：只看**目標視窗**。有 client 正看著那個視窗、而且 15 分鐘內打過字，才算；在同一個 session 的其他視窗打字不算。grouped session（或連到別的 session 的視窗）裡任何一個看著它的 client 都算。tmux 沒說某個 client 看的是哪個視窗（或給的不是 `@數字` 形的視窗 id）時，算它看著自己 session 的每一個視窗。視窗還沒建就沒有人能看著它（新視窗以 `new-window -d` 建，不搶畫面）。打字當下 tmux 自己的 guard 看的是「哪些 session 有人連著、目前顯示的是目標視窗、而且 `session_activity` 在 15 分鐘內」：tmux 沒有逐 client 的按鍵時間可用在這裡，所以比上面嚴——同一 session 另一個 client 在打字也算。tmux 沒有 `session_activity`（3.1 之前）時，看著它的 session 只要有人連著就不打字；不支援逐一走訪 session／視窗／pane（`#{S:}`）時，退回整個 session 一起看。看不出來的部分：在目標視窗打到一半就切走的那行字，之後不再算有人在用（claude 的輸入框另有草稿檢查，起 session 打進的 shell 沒有）。
任何一條不成立：不打字、**不計次**，log 寫 `skip:<原因>`（`not-idle`、`held`、`attended`、`no-single-pane`、`pane-busy`、`claude-not-in-foreground`、`guard`、`changed-before-keys`、`state-unwritable`、`clients-unreadable`；打字途中另有 `input-unreadable`、`input-has-draft`、`input-not-cleared`、`typed-not-seen`、`changed-mid-wake`，見下）。

**怎麼打字並送出**：Claude Code 把一口氣送進來的「文字加 Enter」當成貼上，裡面的 Enter 會被吞掉，字句就堆在輸入框裡沒送出（起 session 時打進 shell 的 `send` 不受影響，仍是那一條路；叫醒不用它）。叫醒改成分開的按鍵，每一次都是獨立的一次 tmux 執行、各自在 tmux 的 `if-shell` guard 之下（條件同上一節）：

1. **先讀輸入框**（`capture-pane -p -e`）：框是畫面最下面兩條 `─` 橫線之間，第一行**從第 0 欄**（escape sequence 不算）以 `❯` 加 U+00A0（no-break space）開頭、其餘縮排；對話框的選單縮排、`❯` 後是普通空格（例如 ` ❯ No, exit`），不是框。橫線之間、或下橫線之下 3 行內，有任何一行像選單（去掉空白後以數字加 `.` 開頭，或含 `Enter to confirm`／`Esc to cancel`），整個畫面就當讀不出來（`skip:input-unreadable`）——對話框裡被選中的項目有顏色時，單看顏色會被讀成空框，這一條就是防這個。灰色的 placeholder 與游標不算輸入：用 `-e` 帶出的 escape sequence 判斷，字元在 dim（SGR 2）、有自己的前景色或反白（游標）之下就不是輸入，只有預設顏色的字才是。找不到框：`skip:input-unreadable`，不打字、不計次。框裡有字、但不是這一列字句的一份或多份（每份一行，折行與空白不計）：那是人的草稿，`skip:input-has-draft`，不打字、不清、不計次，**草稿的字絕不寫進 log、狀態檔或板子**。一個例外：開機叫醒打了沒送出、或打到一半結果不明的字句，原文存在狀態檔（以 session 名為鍵；舊檔沒有這一份，讀成空的），之後的卡住叫醒與板子叫醒在框裡看到恰好那一句一份（折行與空白不計）也當 claudecat 自己的：照第 2 步清掉再打這次的字句（清的途中只剩那句的開頭也算還沒清完）；那一句出現兩份一樣當人的草稿（第二份不是 claudecat 的，不清）；框裡多任何別的字——那句加上人的話也一樣——照舊當人的草稿。框裡沒看到那句、或這次叫醒送出後，就把存的那份忘掉。已知限制：清到一半中斷（按過幾下 `C-u` 就停了或當掉）時，框裡只剩那句的開頭，這一次叫醒還認得出，之後的叫醒因為框裡沒有完整那句就把存的那份忘掉，剩下的開頭從此當人的草稿、不再被叫醒。接受如此：開頭也可能是人打的字，不能只憑開頭就清。恰好一份：前一輪打了沒送出，直接進第 3 步（只按 Enter，不重打）。多份：先清（第 2 步的清）再打一次。空的：直接打。
2. **清與打**：清＝`send-keys C-u`（只清游標所在那一行；在空行上則把空行併回上一行，所以 n 行要按 2n−1 次），每按一次就等 300 毫秒、再讀一次框，空了就停；最多「2×原有行數＋1」次，還不空＝`skip:input-not-cleared`（已按過鍵，**計次**）。打＝`send-keys -l -- <字句>`，**不帶 Enter**；等 1 秒，再讀一次畫面——叫醒的字句真的在框裡、畫面上沒有任何對話框、claude 還在提示字元，才往下按 Enter；否則這次不按 Enter，字句留在框裡等下一輪（讀不到這一份字句照舊 `skip:typed-not-seen`，計次）。

**第一個鍵之前**：claude 必須先閒置一段短時間——連續兩次讀數、相隔 2 秒（程式常數 `IDLE_CONFIRM_INTERVAL`），兩次都在提示字元，才按第一個鍵。等回答或等核准的 claude（status 是 `waiting`）、status 或畫面讀不出來的，一律當在等答案：一個鍵都不按。

**每一次按鍵之前**（每個 `C-u`、打字）：輸入框看的是前一步的讀數（`C-u` 之前只有那句字句的份數、打字之前是空的），按鍵的當下再核對一次 claude——先取程序快照、確認還是同一個 claude（pid 與啟動時間，記下的啟動時間讀不到時只憑 pid 與程式名；換了一個 claude 接手同一個 pane 或同一個 pid 就不按任何鍵，tmux 的 guard 只看得到 pane 與前景的名字、看不到是哪一個 claude），最後讀它自己的 pid 檔狀態，然後就是 tmux 那一次執行。狀態必須還是 `idle`（對話框是 `waiting`，讀不出來也當在等答案）。這條按鍵路徑上讀狀態只讀 pid 檔、不讀 transcript。看到草稿（任何時候）立刻停、不碰它，`skip:input-has-draft`；其他不符一律 `skip:changed-mid-wake`；已經按過鍵就計次，沒按過就不計。Enter 是例外：它按的是緊接在它前面那一次讀數的結果，那次讀數的順序是畫面、程序快照與身分、最後才是 pid 檔狀態，核對完立刻送出，中間不再多讀一次畫面、不等、不再讀狀態（見第 3 步）；剩下的空隙見第 3 步後。
3. **Enter 單獨按**（`send-keys Enter`）：按之前那一次讀數（打字後的那次，或框裡已有一份時現讀的一次，每次重按 Enter 之前都現讀一次）必須看到框裡恰好一份這次的字句、畫面上沒有任何對話框、claude 還在提示字元；對話框是 `waiting` 的 status 或畫面上的選單，status 或畫面讀不出來的當在等答案。不符就不按、這次結束，字句留給下一輪。核對到送出鍵之間沒有別的讀取與等待——但讀數之後到 tmux 真的把鍵送進 pane 之間，Claude Code 的狀態仍可能變（例如它正好等到一個回答），這段在 Claude Code 之外沒有辦法再縮短，它非常短，但不是零，照實留著。
4. **確認**：每 1 秒讀一次畫面，最多 10 秒；框空了、或下橫線之下 3 行內（Claude Code 的 footer 行，working 時如 `⏵⏵ bypass permissions on (shift+tab to cycle) · esc to interrupt · …`）出現 `esc to interrupt` 就是成功（上橫線之上出現的同一句話是 transcript 文字，不算），action `woken`。沒成功就只再按 Enter（不重打）再等一輪，最多再按 2 次；還是沒有＝`not-submitted`，**算一次叫醒**；下一輪（隔 `CLAUDECAT_WAKE_RETRY_MIN`）會看到框裡一份字句，只按 Enter。字句存檔只留到它還可能在框裡的時候：`woken` 後把存的那份清掉（框已空、沒有內容可比對），下一輪同一 episode 的叫醒重新依當下監督狀態組字句；`not-submitted` 或結果不明的試保留存的那份，下一輪認出框裡那份是自己的、只按 Enter。

任何一步 guard 拒絕：立刻停，`skip:guard`；還沒有任何鍵送出就不計次，已經送出過就保留計次。tmux 出錯（含讀畫面失敗）照 `skip:send-failed (…)`，計次。等待的秒數與次數是程式裡的常數（第一個鍵之前兩次閒置讀數相隔 2 秒、每次 `C-u` 後 0.3 秒、打字後 1 秒、確認 1 秒×10 次、再按 2 次），沒有環境變數也沒有旗標。一次叫醒最壞約 35 秒、跑很多次 tmux，這是刻意的，不另外縮短。

**叫醒送出紀錄**：每次送出（一種叫醒的一次 `submit_nudge`，含只按 Enter 的）都在資料目錄的 `fleet-wake-sends.log`（同狀態檔的資料目錄：`CLAUDECAT_DATA_DIR`、`XDG_DATA_HOME`、`~/.local/share/claudecat`，0600、一行一個 JSON）留一筆：`ts`（時間）、`host`、`session`、是哪一種叫醒（`stuck` 卡住、`board` 板子、`boot` 開機、`remind` 到期提醒）、第一個鍵之前最後讀到的 status（一個鍵都沒送時是放棄前最後讀到的；讀不到寫 `-`）、結尾（`submitted` 已送出、`not-submitted` 字打了 Enter 沒被收、`given-up` 這次放棄了）。ensure log（下一節）本來就記每個決定的 action，但沒有主機、是哪一種叫醒、送出前 status 與結尾這四樣合在一起的一筆，所以另有這個檔。只增寫（append-only）；超過 1 MiB（程式常數 `WAKE_SENDS_MAX_BYTES`）時把前一半丟掉（從中點起第一個換行之後留下；中點之後沒有換行就整個清空）、剩下整檔重寫，檔裡永遠只有這些欄位。畫面內容與板子訊息的內容絕不進這個檔，`host`、`session`、`status` 照其他欄位一樣跳脫（status 並封頂 32 字）。紀錄寫不進去不改這次叫醒的任何結果，只在 stderr 印一行說明。

**episode 與次數**：一次停住是一個 episode，key 是讓它停住那一行的 `uuid`——`compact-stuck` 用 compaction 邊界行的 `uuid`（沒有就用它的 timestamp），`api-error` 用失敗的 assistant 行的 `uuid`（沒有 uuid 就沒有 key：不叫醒，log `skip:no-episode-key`）。每個 episode 最多叫醒 `CLAUDECAT_WAKE_MAX` 次（預設 3），兩次至少隔 `CLAUDECAT_WAKE_RETRY_MIN` 分鐘（預設 15）。次數與時間記在 ensure 狀態檔（每列一份，舊檔沒有這一段，讀成空的）。transcript 裡那一行之後出現 assistant 行（health 回到 `idle`，背景還有 shell 時是 `idle-shells`）＝episode 結束，狀態清掉（log `recovered`）；`busy` 不算結束（它不說 transcript 的事：對話框紀錄清除、episode 保留；pid 檔 `shell` 不是 busy，它照 idle 讀 transcript，見上面 health 的來源），之後在同一行又停住，次數與間隔照舊算。用完次數、間隔也過了、還是停著＝`cannot-wake`。　API 還沒好時，每次叫醒 Claude 都會重打一次、再寫一行新的失敗行（新的 `uuid`）：同一列連著的 `api-error` 都算**同一個** episode（次數照累計、照樣走到 `cannot-wake` 與通知），直到 claude 回到 idle 且沒有問題（`recovered`）才結束；episode 與對話框屬於一個 claude process（pid 加 process 啟動時間，記在狀態檔），那個 process 被換掉（claude 結束後重開）就結束，新的 claude 重新計次（log `claude-restarted`；舊狀態檔沒有這個記錄，視為已換）；`compact-stuck` 才以新的 compaction 開新的 episode。`api-error` 是 `rate_limit` 且 `quotaLimits.resetsAt` 可用（正整數、離現在不超過 8 天——最長的額度週期是一週，更遠的不相信，當沒有重置時間）時，重置時間還沒到就不打字、不計次：episode 照樣建立或保留，但 `wakes`、`last_wake_at`、`gave_up`、`notified_at` 都不動、不發通知，log 與回報寫 `skip:quota-until-HH:MM`（本機時間，不在同一天連日期一起寫）；這在用完次數的放棄判斷之前，所以先前用掉的次數不會在重置前就走到 `cannot-wake`。到了重置時間就一切照舊、用原來的次數繼續。這條規則之前已經因拒絕用掉次數或已經放棄的 episode 不特別處理。沒有可用的 `resetsAt`、或不是 `rate_limit`，照舊叫醒。

**對話框**：health 是 `dialog`（pid 檔 `waiting`）時**絕不打字**。連續 `CLAUDECAT_DIALOG_STUCK_MIN` 分鐘（預設 10；每輪 ensure 看一次，中間 health 變成別的就重新算）＝`dialog-stuck`。

**「Run anyway?」**：auto mode 擋下指令後問的這個框，出現時 pid 檔仍是 `idle`，所以由畫面認：緊貼輸入框上方、從行首開始的 `╭ Run anyway?` 到 `╰ … deny` 那一框（對話裡引用的有縮排，不算）。每輪在各種叫醒之後看一次，停滿同樣的分鐘數也是 `dialog-stuck`、也通知。它不擋叫醒：叫醒的字打進輸入框，Claude 接著做事，框就不見了。Claude Code 改版換字就認不出來，和沒有這個功能一樣，不會按到任何鍵。

**環境變數**（都是正整數；不是的印一行 stderr、照用預設，ensure 絕不為它失敗）：`CLAUDECAT_WAKE_MAX`（3）、`CLAUDECAT_WAKE_RETRY_MIN`（15）、`CLAUDECAT_DIALOG_STUCK_MIN`（10）、`CLAUDECAT_BOOT_WAKE_MAX_AGE_MIN`（60，一次執行離開機多久還打開機叫醒，見「開機叫醒」）；compact-stuck 的年齡仍是 `CLAUDECAT_STUCK_COMPACT_MIN`（10）。

**怎麼報**：每個決定在 ensure log（`fleet-ensure.log`，一行一個 JSON）寫一行 `{"ts","kind":"wake","session","health","episode","action"}`，action 是 `woken`、`not-submitted`、`skip:<原因>`（含 `skip:input-unreadable`、`skip:input-has-draft`、`skip:input-not-cleared`、`skip:typed-not-seen`、`skip:changed-mid-wake`）、`skip:retry-in-N-min`、`skip:quota-until-HH:MM`（不在同一天連日期一起寫）、`cannot-wake`、`dialog-waiting:N-min`、`dialog-stuck`、`recovered`、`claude-restarted`、`notified`、`notify-failed: …`，以及板子叫醒的 `board-cursor-set`、`board-read-failed: …`、`board-woken:#<id>`、`board-gave-up:#<id>`（見下）。`fleet push` 的 `desired_sessions` 每列多 `wake`，`fleet sessions` 多 `WAKE` 欄（HEALTH 旁）。health 說不上來且原因是 pid 檔的 `status` 是該版不認得的值時，這個判斷本身不寫 wake log、也不改狀態；唯一的例外先發生、且與新的 health 無關：狀態檔裡的 episode 或對話框若屬於另一個 claude process（pid 或啟動時間不同），`wake_row` 會先清掉舊 episode 與對話框、寫一行 `claude-restarted`，新的 status 就算不認得也一樣。同一 process 的未知 status 才不改任何狀態，但那一列的 detail 會接 `; health cannot be told: status <x>`（原文封頂 32 字、已跳脫），`fleet sessions` 則在 HEALTH 欄以 `?<status>`、`--json` 的 `actual.health_unknown` 顯示同一個值。`cannot-wake` 或 `dialog-stuck` 的列讓 ensure 結束碼是 **5**，巡檢把那台記成 `attention`，原因固定（不含 session 名）：`ensure answered exit 5: a session could not be woken or sits in a dialog`。巡檢只看得到結束碼，所以原因帶不了 session 名與 health；哪一列看 `claudecat fleet sessions` 的 WAKE 欄，或看下面的板上訊息。

**通知（notify）**：列上有 `notify` 時，跑 ensure 的那台對每個 episode（對話框是每一段）發**一則**固定句，之後只要還成立，至多每 60 分鐘再發一次：

```
llm4cc board post <board> --to <to> --author claudecat@<host> --body "<host>/<session>: <compact-stuck|api-error> not woken after N tries"
llm4cc board post <board> --to <to> --author claudecat@<host> --body "<host>/<session>: dialog for N min"
```

列上**沒有** `notify` 時，只有對話框和「Run anyway?」會通知，發給 `fleet patrol notify` 設的收件人，句尾加「請轉告監督，不要代按」。第一則的作者是 `fleet-dispatch`，會叫醒收件的 session；之後每 60 分鐘那則是 `claudecat@<host>`，只貼不叫醒；收件人有 `all` 時第一則也是，免得叫醒該列自己。該列自己 `wake_on` 的名字不列為收件人，免得叫醒它把詢問蓋掉。沒設 `fleet patrol notify`、或扣掉後沒有人，就不發。「Run anyway?」的句子是 `<host>/<session>: 停在「Run anyway?」已 N 分鐘，等監督回答`。

句子只有主機、session、health、次數與分鐘；絕不含 transcript 或 pane 的內容。`llm4cc` 找不到、結束碼不是 0、或 30 秒沒結束：log `notify-failed`、下一輪再試，ensure 不因此失敗。systemd user unit 的 PATH 沒有 `~/.local/bin`，所以呼叫前先把 `~/.local/bin` 與 `~/.cargo/bin` 放到 PATH 前面。

**收不到板上訊息的通知**：啟用且有 `wake_on` 的列，agent 在跑，投遞卻因 `target-changed`、`ambiguous` 或 `project-mismatch` 被跳過時，ensure 會告訴別人。連續兩次 ensure 都這樣才發（重開到一半不算；`--boot` 的多次嘗試算一次），之後只要還成立，至多每 24 小時一次，期間換了原因也不另發。恢復投遞就清掉紀錄（ensure 狀態檔的 `unreached`，同一次開機內有效）。

- **發給誰**：列上有 `notify` 就發到那裡，作者 `claudecat@<host>`。沒有時發給小隊唯一且啟用的旗艦，地址的算法同「明確派工的逾時通知」。該列自己就是旗艦時，發給小隊裡其他啟用且有 `wake_on` 的列（不限主機），各用 `wake_on` 的第一個有效地址。後兩種的作者是 `fleet-dispatch`，因為 `claudecat@…` 的貼文不會叫醒任何 session。
- **沒有人可通知**：每輪在 ensure log 與 stderr 各寫一行 `unreached:<原因>: nobody to tell: …`。
- **內容**：主機與 session、從何時起、原因，以及預覽和套用的兩個指令。監督 AFK 時接上同樣那一句。
- **失敗**：要發時才從 Turso 讀小隊的列。讀不到或發不出去都 log `notify-failed: …`，下一輪再試；多個收件人只補沒發成的。`--dry-run` 不發也不寫。結束碼和該列的狀態不變。

**板子訊息的叫醒（wake-on）**：列上有 `--wake-on aib:BOARD:TO` 時，ensure 每輪用 `llm4cc board read <board> --since <cursor> --reader claudecat-ensure --json` 讀那個板，把 `To:` 標頭點到這列的新訊息叫醒閒置的 claude——claudecat 自己發的通知（作者 `claudecat@…`）永遠不算。訊息內容只用在這個比對：**絕不寫進 log、狀態檔、快照、板子或 pane**，到處都只有 id。`--wake-on` 的 TO 不可有空名字（`aib:b:catgpu,`、`aib:b:,x` 會被 `set` 拒絕）。每個 read 都帶 `--reader claudecat-ensure`：ensure 自己的 receipt、沒人用它，所以無論 ensure 環境裡或 `~/.secrets` 裡的預設名是什麼，ensure 的讀取都只會把板子標成 `claudecat-ensure` 已讀，絕不會標成任何真實名字已讀（只刪環境變數的 `AIB_NAME` 不夠，llm4cc 會退回 secrets 裡的名字）。

- **`To:` 標頭**（照板子自己的契約，同 `aib wait --to`）：標頭是第 1 行（以 `To:` 開頭），或是第 1 行去空白後恰為 `Re #<數字>`、第 2 行以 `To:` 開頭——沒有別的形狀（`Re #1` 後面再一行 `Re #2`、`Re #x` 都不算）。`To:` 不分大小寫，第 1 行開頭的 BOM（U+FEFF）略過，CRLF 換行照常。名字以逗號分開、去空白、空名字略過，名字之間**不分大小寫（ASCII）**比對；標頭裡有 `all` 或 `*` 是廣播，對每一列都算。
- **游標**：ensure 狀態檔每個有 wake_on 的列記一個游標（該板已處理到的最後 id），以**列的 session 名**為鍵（同一台上唯一），所以 `sessions set` 改了列（`updated_at` 變了）游標還在，不會把 `set` 之前的訊息當歷史。第一次看到一個板先讀 `--last 1`，游標設成那則的 id（空板是 0）、log `board-cursor-set`，**歷史訊息一律不叫醒**（有開 `watch --deliver` 的 session 例外：監聽會為了還沒讀的訊息把這個第一次的游標退回，見「選用自動投遞」）。列的 wake_on 換了板，游標重來；列的 wake_on 被拿掉或列不在了，它的游標一併刪掉。沒有給這列的訊息時，游標照樣推進到這輪讀到的最大 id，什麼都不留。板子回 `truncated: true` 時（`--since` 給的是最舊的最多 200 則，更新的可能還有）游標仍推到讀到的最大 id，其餘的下一輪接著讀。
- **以 claude 自己讀到的為準（receipt）**：指令裡的名字就是它啟動時 `AIB_NAME` 的全部名字（逗號分開、去空白、空名略過、順序不變），不加上 TO 裡的名字；讀者是 `AIB_NAME` 的第一個名字，照那裡的拼法，receipt 只屬於它，後面的群組名與 alias 不問。**只有 wake-on 的 TO 的每個名字（不分大小寫比對）都在這組 `AIB_NAME` 名字裡，這列才進 receipt 模式**，指令的 `--to` 列的也正是這組名字——TO 裡有不在 `AIB_NAME` 裡的名字（這隻 claude 啟動時沒有的 alias）時不進：那隻 claude 自己的另一種讀法（`aib wait --to-me`、它自己的 `aib read --to-me`）會把同一個 receipt 推過去，卻沒有顯示過給 alias 的信，訊息會被當成已讀而漏掉叫醒。所以這種列只看游標照舊叫（純文字、沒有指令），就算 receipt 已經越過這則訊息也一樣。有名字含 `[A-Za-z0-9._@-]` 以外的字、沒有讀者、或帶指令的字句超過 `NUDGE_MAX_CHARS`：這列也不進 receipt 模式，log `board-receipt-none`、只看游標。第一次看到板之後，只有這輪讀板有帶到給這列的訊息時，才用 `llm4cc board pending <board> --to <reader> --json` 問 receipt；安靜的一輪（沒有給這列的訊息）不問、log 也沒有 receipt 這一行。`pending` 不標已讀，問它不會把板標成已讀；`pending` 只取該板那個 receipt，它的訊息一律不看（落後與否用讀板判定，見下）。receipt 有回：只叫醒 id 大於 receipt、且是給這列的訊息，claude 已讀過的不再叫。沒回（null、問不到）：log 一行 `board-receipt-none`／`board-receipt-failed: <原因>`，這輪照舊只看游標叫醒，絕不因此停下叫醒。ensure 的 llm4cc 命令也不帶 ensure 自己環境的 `AIB_NAME`／`AIB_SELF`／`AIB_AUTHOR`（post 本來就帶 `--author`、pending 帶 `--to` 明確讀者）；但 read 不靠這個——它靠每個 read 都帶的 `--reader claudecat-ensure`（見上），因為光刪變數擋不住 llm4cc 退回 `~/.secrets` 的預設名。
- **叫了但還沒讀（told）**：receipt 有回時，叫醒被確認送出後游標不越過這批，狀態另外記 `told`（叫到最高的 id、時間、提醒次數），訊息留在從游標讀得到的範圍裡。之後還沒讀的都在 `told` 以下：30 分鐘後提醒一次、最多 2 次，之後 log `board-unread:#<first>`、游標移到 `told`、不發任何通知。`told` 之上有還沒讀的：在讀到它的那一輪新叫一次，字句取最低的未讀 id——但 `told` 期間游標停在原處，主讀一輪只有游標之後最舊的 200 則，所以新訊息若在 200 則之外，要等游標往前讀到那一頁的那輪才看得到，不保證立刻。claude 讀完（receipt 追上）就清掉 `told`、游標照常推進。receipt 中途不見時，`told` 以下的算已處理，不會為同一批叫第二次。舊的狀態檔直接讀（游標是基準、沒有 `told`，歷史一律不叫醒），新狀態檔舊版也讀得（多一個 `told` 欄，舊版忽略）。
- **落後（behind）**：`pending` 只給 receipt `r`，不看它的訊息。`r` 在游標以上或相等：不落後，也不再多打一次讀板。`r` 在游標以下：多打一頁 `board read --since r`（一樣帶 `--reader claudecat-ensure`）：裡面有一則 id 在游標以下、給這組 `AIB_NAME` 名字任一名的訊息（claudecat 自己的貼文不算，`told` 的訊息在游標以上也不算），就是未讀的歷史；這一頁滿 200 則卻還沒讀到游標的，頁面之後有什麼說不上來，也算落後。這隻 claude 不讀歷史清不乾淨，也不能被送去讀（舊交代），所以這輪只看游標照舊叫（下面固定字句的純文字那形、沒有命令），log 一行 `board-receipt-behind`，不設 `told`、不提醒。那一頁讀板失敗：log `board-receipt-failed: <原因>`，這輪只看游標。`board-unread` 放棄之後游標移到 `told`，沒讀的那批就在游標以下，於是這一列就回到這一輪的行為，直到它的 claude 自己追上為止。
- **什麼時候打字**：只有 claude 的 health 是 `idle`、沒有進行中的卡住 episode 或對話框的那輪（卡住與對話框走它們自己的路；busy 或讀不出來就不打字，游標也不越過還沒處理的訊息，等它閒下來）。接著同卡住叫醒的 `can_type` 檢查（held、attended、mode、前景……），再走同一條 `submit_nudge`（讀框、草稿不碰、清自己的份數、單獨打字、單獨 Enter、確認、只補 Enter、每個鍵前重讀）。一輪最多叫一次，卡住叫醒已動手的那輪絕不再叫。
- **跑 codex 的列**：pane 前景是 codex（分類照上面 `program` 的規則，nvm 的 `node` 也算）而沒有 claude 在跑時，板子叫醒一樣打字，但不走 claude 的 pid 檔與 `submit_nudge`：判閒置是畫面——`─` 橫線之間的 `›` 輸入框在、且框上緣之上幾行沒有 `Working (… • esc to interrupt)` 那一行（busy 就 log `skip:codex-busy`、不打字，跟上面 busy 一樣等下一輪，節奏不另造）；人的草稿不碰，框裡若是上一試留下的自己那一份只補 Enter、不重打（多份不清除，codex 的清行鍵沒實測過）。回執分三級，log 與該列的 `; board:` 都看得到：打字與 Enter 都送出只是「已打字」；之後觀測窗（同確認那 10 秒 × 最多 3 次 Enter）內看到 Working 行出現又回到閒置、或已送出的訊息出現在框上方變成對話行（`board-responded:#<first>`，游標／`told` 照已確認那樣處理）才是「已回應」；框已空（訊息確實被收進去）但兩者都沒看到是 `board-no-response:#<first>`，這批在只看游標時就算處理完（receipt 模式則留 `told`、照提醒的路走）、**並走列上的 `notify` 備援**（`aib:<board>:<to>`，同一次通知一小時內不重發，log 與狀態都看得到；codex 試滿 `BOARD_WAKE_MAX` 放棄時也發；claude 放棄仍不發，見「次數」）。框裡的字一直沒被送出（`not-submitted`）跟 claude 一樣計一次、下一輪只補 Enter。codex 以外的程式一律不打字，維持僅通知。
- **固定字句**：`[claudecat wake] 看 <board> 板 #<first> 起給 <to> 的新訊息`，`<first>` 是這批訊息最小的 id、`<to>` 是列上 TO 的原文。receipt 有判定的那一批在結尾加上讓 receipt 動起來的指令：`（aib read <board> --since <receipt> --reader <reader> --to <names>；有下一頁的提示就帶同樣的 --reader、--to 接著讀完）`，之後照舊接監督狀態那一句（見「監督在不在」一節），`<names>` 恰好是這列的 `AIB_NAME` 全部名字（見 receipt 一條；TO 有名字不在其中就不進 receipt 模式、用純文字）。為什麼指令自己點名：`--reader` 是 receipt 的主人，讀的要讓它的 receipt 動；`--to` 列出 `AIB_NAME` 的全部名字，這隻 claude 就算不是用這組 `AIB_NAME` 啟動的，也看得到那些名字的訊息——`--to-me` 只看它實際啟動時的名字。為什麼是 `--since <receipt>` 不是 `--since <first-1>`：receipt 只在讀取從它連續延伸時才會動——跳過 receipt 與 `<first>` 之間給別人的訊息去讀，receipt 原地不動，這隻 claude 會一直被提醒它讀過的東西、永遠清不乾淨；`--since <receipt>` 從 receipt 本身連續讀，`--to` 的過濾在 claude 端、整頁讀完之後才做，中間給別人的訊息一樣算進連續讀取。指令裡也寫明有下一頁的提示就帶同樣的 `--reader`、`--to` 接著讀完：只讀第一頁，receipt 只推進到那頁的最後一則，剩下的之後提醒再讀（續讀若沒帶同樣的兩個旗標，receipt 可能落在別的讀者名下或根本不動）。沒有 receipt（或落後那一輪）就用沒有指令的純文字。字句只由板名、`to`、讀者、名字與 id 組成，存進這批的 pending 狀態；已經在等的 pending 那批保留存的原文不變。這批還在等（有未完成的叫醒）時 `<first>` 取狀態檔記下的那個，不是這輪重讀的最小 id，所以字句不變——前一輪留在框裡的一份不管是純文字還是帶指令，都認得出是自己打的，不會被當成人的草稿：跟這批字句完全相同的那一份只按 Enter 把它送出（不重打）；另一形（純文字對帶指令、或反過來）才清掉、換上這批的字句重打。已知限制：字句打進框裡卻沒送出、之後這隻 claude 自己把那些訊息讀了（receipt 追上、那批就算處理完）時，框裡那份會留在框裡、下一輪當成人的草稿（擋住之後的叫醒，要人自己清）——那時已沒有 pending 可認它了，而它有可能真的是人打的字，不能只憑字面就清。
- **先存檔再打字**：每次試之前先把這次的計次寫進狀態檔並存檔（同卡住叫醒的 `type_nudge`），存不了就不打字、log `skip:state-unwritable`；之後沒有任何按鍵送出就把這次計次退回。讀板最多 30 秒，讀完後會重讀 pane、程序與 claude 的檔案，claude 不再閒置、session 被 hold 等都只 log 那個 `skip:*` 然後等，不算一次。
- **結果立刻存檔**：按鍵送出後馬上套用結果（游標推過、或留下 `told`、或留下最終計次）並存檔，不等整輪 ensure 結束；所以 ensure 在後面的列被殺掉，也不會重打，一批訊息即使跨過崩潰也絕不超過 `BOARD_WAKE_MAX` 次（進場時已用完次數的批次直接放棄、不送任何鍵）。叫醒字句也存在這批的狀態裡，列的 TO 中途被改也不變。
- **次數**：一批訊息最多試 `BOARD_WAKE_MAX`＝3 次（常數，沒有環境變數）；只有真的送出過按鍵才計次，框裡有草稿或 claude 忙只是等。用完就放棄：游標推過這批、log `board-gave-up:#<first>`、**不發任何通知**（codex 例外：發列上的 `notify` 備援，見上一條）。讀板失敗：log `board-read-failed: <原因>`，其他什麼都不動。
- **不是 attention**：板子叫醒絕不改 ensure 的結束碼、絕不設 WAKE 欄（那欄仍只講卡住的 episode）；它的結果只接在該列報告的後面（`; board: woken #8166` 這樣）。dry run 不打字也不動游標。

**到期提醒的叫醒（`cort remind`，#48）**：提醒標明 `wake` 是 `<主機>/<session>` 時，到期後由那台的 `fleet ensure` 叫醒那個 session。沒有 `wake` 的提醒不叫任何人。

- **叫誰**：提醒是整個專案共用，同一專案常在好幾台有 session，所以由提醒指名，和該列的 `host`、`session` 完全相同才算，同目錄的其他列都不叫。列要啟用。session 沒在跑時，ensure 先照常重開，等它閒下來再叫。只叫 Claude，不叫 codex。
- **何時**：該列的 claude 閒置時，每輪執行 `cort remind list --open --root <列的目錄> --format json`（唯讀，5 秒上限）。現在時間到了 `due_at` 才叫，不看 `lead`，所以提前顯示的不會先叫。
- **字句**：`[claudecat wake] cort 提醒 <id 前 12 碼> 到期了，內容看 cort remind show <id>，處理完請關閉或延期`，之後照舊接監督狀態那一句。提醒的內文不打字、不寫 log、不存檔。
- **不重複**：以「id＋`due_at`」記在資料目錄的 `fleet-reminders.json`（0600），重開機也留著。叫過仍沒關閉，30 分鐘後再提醒，最多再 2 次，之後 log `remind-unhandled:<id>`。延期後 `due_at` 不同，到期會重新叫；關閉就不再叫，紀錄一併刪掉。這個檔壞掉時不叫（log `remind-memory-unreadable`），不當成沒叫過。
- **保護**：與板子叫醒同一套檢查：15 分鐘內有人在用、框裡有草稿、有對話框、忙碌、held 都不打字，也不算一次。字打了卻沒送出，下一輪只補 Enter，試滿 3 次放棄（log `remind-gave-up:<id>`）。打過的字先記在狀態檔的 `remind_left` 再打，框裡若還留著完整的一份，之後各種叫醒都認得是自己打的，會清掉再打，不當成人的草稿；提醒已關閉也一樣。清到一半被中斷而剩下半句時認不得，要人自己清。
- **一輪只叫一件**：板子有新訊息時先叫板子，提醒等下一輪；同時到期的多筆也是一輪一筆，先到期的先叫。
- **失敗**：cort 不在、逾時或答錯都只 log `remind-read-failed: <原因>`，不影響 ensure 的結束碼和板子叫醒。標了這個 session、但 id 或 `due_at` 不能用的，log `remind-unusable:<筆數>`。舊版 cort 不會印 `wake`，等於都沒標。

**有事才開、做完自己關（`--on-demand`，#48）**：`fleet sessions edit <host> <session> --on-demand --apply` 登記的列，沒事就讓它關著。改回一直開著用 `--always-on`。沒登記的列完全照舊。

- **離開**：在視窗輸入 `/exit` 就算同意它關著。之後巡檢不重開、不報錯，狀態是 `closed`。
- **怎麼分正常離開和當掉**：`fleet ensure` 啟動這種列時，在啟動指令後加 `--settings <資料目錄>/on-demand/<session>.settings.json`，只替那一個 claude 掛 `SessionEnd`、`UserPromptSubmit` 兩個 hook，使用者自己的 `settings.json` 和 hook 不動、照跑。`/exit`、兩次 Ctrl-C 或 Ctrl-D、登出會留下記號；被砍掉、關掉視窗、重開機不會。巡檢見過它在跑、後來不見又沒有記號，就當成沒有正常結束。已經登記做完才被砍掉的，不算。
- **什麼時候開**（任一成立）：
  1. 沒有正常結束：重開，並在它閒下來後叫醒一次，請它接著做沒做完的事。
  2. 有到期、`wake` 指名這個 session、而且還沒為它叫醒過的 `cort remind`。
  3. `wake_on` 的板上有寄給它、未讀的派工：第一行以 `[派工]`、`[dispatch]`、`派工：` 等開頭（規則見「明確派工的逾時通知」），或用 `dispatch mark` 標記且還沒人接的。副本、通知、寄給 `all` 的都不算。關著之前已經為它叫醒過的不再開。第一次看板時從該收件人讀到的地方看起；沒有讀取紀錄的，當時已在板上的都不算。
- **開了之後**：`--start continue` 接回同一段對話，訊息和提醒由下一輪巡檢照原本的方式叫醒，所以從開到叫醒最多隔一輪。人要自己開，用 `fleet sessions restart . <session>`。自己在視窗打 `claude` 也可以，但那樣沒有 hook，離開時會被當成沒有正常結束而重開一次。
- **做完關閉**：session 自己執行 `claudecat fleet sessions done`（`--cancel` 收回）。之後只要有新的輸入（人打的、叫醒的都算），登記就自動失效。
- **關之前全部要成立**：claude 閒置、沒有對話框、沒有背景 shell、輸入框是空的、15 分鐘內沒人在用、沒有 held、沒有上面第 2、3 點的事。任一項不成立或查不到就不關，原因寫在該列報告後面（`; done, not closed: …`），下一輪再看。都成立才送 `/exit`。
- **限制**：只能是 claude（codex 沒有這些 hook）；列上不能另有 `--settings`；目錄要是 cort 認得的專案（有 `origin` 的 git 目錄），否則 cort 每次都答錯，登記做完也不會關；session 名稱只能用 `A-Za-z0-9._-`。原本在跑的列改成 `--on-demand` 後，要 `fleet sessions restart` 一次才有 hook。讀板失敗時不開，原因寫在報告裡，下一輪再讀。
- **紀錄**：資料目錄的 `fleet-on-demand.json` 記每列最後見到的 claude 和板子讀到哪裡，重開機也留著，不含訊息內文。ensure log 有 `on-demand-open:<原因>`、`on-demand-closed`、`on-demand-not-closed: <原因>`。

**沒有從 ap-compact-watch 接過來的**：它的 Monitor 檢查（`aib wait` 是否在跑、游標落後）、板子事件與心跳的叫醒、coordinator 缺席的警報、以 `claude agents --json` 找背景 session 再用臨時 `cw-wake-` tmux session `claude attach` 去叫醒的路徑（這裡只對本機 tmux session 裡、列所登記的 claude 打字），都還留在原專案。fleet 只接了「compaction／API 錯誤之後卡住的叫醒」與「對話框卡住的通知」。

**專案怎麼關掉自己的 watcher**：先在該機把列設好（`fleet sessions set … --notify aib:<板>:<收件人>`），讓 `fleet sessions` 的 `HEALTH`／`WAKE` 欄對得上實際（例如刻意讓一個測試 session 停在 compaction 之後，看 ensure log 出現 `woken`、之後 `recovered`），再確認巡檢那台的 `fleet patrol show` 正常；確認後才把原專案 `ap-compact-watch` 的排程（compact 叫醒與 stuck-dialog 通知那兩段）停掉。兩邊同時開著時，兩邊各自打字，一個 episode 會被叫醒超過上限。

### 巡檢怎麼運作（設計 §5）

- **角色表** `claudecat_fleet_patrol`：`role`（primary｜backup）、`host`、`heartbeat_at`、`effective_at`、`assigned_by`、`assigned_at`。時間一律是 **Turso 的時鐘**：寫入用 SQL 的 `strftime('%Y-%m-%dT%H:%M:%SZ','now')`，年齡也在 SQL 裡算，WSL2 休眠後本機時鐘落後不會造成誤判。
- 本機是 **primary** → 巡檢。本機是 **backup** → 只有 primary 的 `effective_at` 超過 30 分鐘才接手；那一輪以 exit 1 結束，結果檔的原因寫「primary 停擺」。primary 正常時 exit 0 不巡檢，只更新自己的 `heartbeat_at`（不動 `effective_at`、不寫結果檔），所以備援在待命時心跳仍是新的、`show` 不會標 WARNING；心跳寫不進去時 exit 1，結果檔寫明原因（不帶主機），歷史不動。兩者都不是 → exit 0 不做事。角色表讀不到 → 不巡檢、exit 1。
- **一輪的內容**：對每台有 enabled 列的 host（最新快照說是 macOS 的跳過）跑 `fleet ensure`。目標是本機 → 以同一個 binary 起子程序，不經 ssh；否則以**參數陣列**（不經本機 shell）執行：
  `ssh -o BatchMode=yes -o ConnectTimeout=10 -o ForwardAgent=no -o ClearAllForwardings=yes -o ServerAliveInterval=15 -o ServerAliveCountMax=4 [-p <port>] -- <user>@<host> 'sh -c "exec \"$HOME/.cargo/bin/claudecat\" fleet ensure"'`。
  遠端指令是固定常數（不含任何 Turso 的資料）；hosts 表的列每次重新驗證，不能用的列只回報、絕不執行。每台總逾時 10 分鐘，逾時殺掉該子程序與它的 process group。整輪有預算 2 小時（`ROUND_BUDGET`；unit 的 `TimeoutStartSec=2h15m`）：用完後不再開始新的主機，還沒輪到的回報 `skipped`（原因 `round budget`）。另一台超過 `CLAUDECAT_PATROL_SILENT_DAYS` 天（正整數，預設 2；不合法時印一行 stderr 並用預設）沒有回報、或根本沒有快照時，這一輪不巡檢它，結果記為 `silent`（原因寫沒回報多久），不算錯誤、也不通知；它重新回報後就恢復巡檢。被視為 `silent` 的機器不會觸發告警：如果它的 push 壞了（例如 Turso 憑證失效）而 session 也死了，巡檢不會注意到——`claudecat fleet pick` 只會看見它的 `age=` 後標 `stale`（超過 `CLAUDECAT_FLEET_STALE_MIN`，預設 120 分鐘），`claudecat fleet` 的表格裡 `STATE` 是 `IDLE`。本機永遠不跳過。
- **沒被這一輪連上的主機補報一次**：整輪的 ensure 都跑完、結果檔與歷史寫好、心跳也刷過之後（在睡眠狀態貼文之前），對 hosts 表每一列可用列——這一輪沒被連上的，包括 macOS、`silent`、只有停用列的主機——以同一條 ssh 路（參數陣列、`ssh_argv`）執行固定常數指令 `sh -c "exec \"$HOME/.cargo/bin/claudecat\" fleet push"`，請它自己再 `fleet push` 一次：本機、這一輪 ensure 已連上（ssh 以非 255 結束）、ssh 剛失敗過（255、逾時或起不來，同一輪再問也只會再失敗）的主機都不問，不能用的列只在 stderr 印一行、絕不執行。全部主機**同時**跑、每台 75 秒（容得下那台一天一次的 `wrangler whoami`；逾時連 process group 一起殺掉並 reap），所以這一步最多約 75 秒，不會被一台睡著的機器拉長；它在結果檔、歷史與心跳之後才跑（與後面的睡眠貼文合計至多 30＋95 秒——那一步的外層界是內層 60 秒加一則貼文的整個逾時，見下——遠在 `ROUND_MARGIN` 5 分鐘之內），所以這些都不會被它拖住，失敗也只每台印一行 stderr，不改任何主機的結果與原因、`consecutive`、結束碼、通知或心跳（`attempted_remote` 與 `reached` 照 ensure 那幾次算）。整輪預算用完（有主機被 `skipped`）時這一步不開始，並印一行說明。`silent` 主機答了這次 push 就是重新回報，下一輪起恢復巡檢（見上一條）。補報的那次 `fleet push` 會在距上次嘗試超過一小時、本機是 WSL 且期限內時順便重讀睡眠逾時讀數並寫入（印章與 ensure 結束時的那次 push 共用、一小時最多一次；gate 的自動背景 push 不讀，補報不是那條路），所以補報有機會刷新睡眠讀數，不必等這一輪的 ensure。逾時殺掉的範圍照實說：只殺逾時當下**還在跑的 ssh 的 process group**（leader 與組內 descendant 都算）；巡檢自己被殺、或 ssh 已結束但留下了 descendant 時，那個 descendant 不在保護範圍內、不會被追殺。它請求的只是一次 `fleet push`：收集與送出有自己的期限，寫的是那台自己的一列；兩次重疊時，最壞是那一列暫時留著相近兩次讀數中較舊的一次，到下次 push 為止。同一道理：另有一列主機名不同、ssh 卻指回本機的 hosts 列時，它也會被問、再 `fleet push` 一次。
- **結束碼分類**：`0` 正常；`3` busy／attended（attention，不算錯誤）；`4` `no-rc`（有 session 的 RC 沒開，算錯誤、會通知，第一輪就算）；`5` 有 session 叫不醒或卡在對話框（attention，不算錯誤；原因固定是「ensure answered exit 5: a session could not be woken or sits in a dialog」，哪個 session 看 `claudecat fleet sessions` 的 WAKE 欄，或該列 `notify` 發到板上的訊息）；`6` ensure 補完後有 session 沒有在跑的 Claude（算錯誤；原因固定是「ensure answered exit 6: a session has no running claude after ensure (its notify boards were told)」，哪個 session 看該列 `notify` 發到板上的回報）；`1` 錯誤；`2` 對方版本過舊、沒有 `ensure`；`127` 對方沒裝 claudecat；`255` unreachable（**連續 3 輪**才算錯誤）；逾時、不能用的列與 `skipped` 一律是錯誤。
- **心跳**：只能刷自己那一列（`WHERE role = ? AND host = <本機> AND generation = <本輪開始時讀到的世代>`）。`assign` 每次把 `generation` 加 1：被換下的機器刷不到，被換下又換回來的舊一輪也刷不到新指定的心跳。`effective_at` 只在這一輪至少連上一台**遠端**（ssh 的結束碼不是 255）時才動，或這一輪根本沒有嘗試連遠端時（其餘機器全是 `silent`、或沒有遠端可巡）也動；在**本機**跑 ensure 本身不算，ssh 255、不能用的列、預算用完而被 `skipped` 的遠端都算嘗試過，所以「連得到 Turso 但 ssh 全失敗」的 primary 30 分鐘後會被備援接手，遠端全 `silent` 的不會。`assign` 把兩個心跳都設為現在（新指定的寬限）。正確性不依賴「只有一台在巡檢」：兩台同時巡檢時，本機鎖讓多出的那份 ensure 直接結束。
- **會不會睡著**：每台 WSL 主機把 Windows 目前電源計畫在市電（AC）的自動睡眠（`STANDBYIDLE`）、休眠（`HIBERNATEIDLE`）與無人看管睡眠逾時（隱藏設定，以 GUID 讀、不用 `powercfg` 的文字）逾時（秒，`0` 是從不）與讀取時間存在 Turso 的 `claudecat_fleet_sleep`（無人看管逾時不是閒置入睡的一種：Windows 只在機器被喚醒後沒人用時才套用它，實測睡眠與休眠都是從不、它設 120 的兩台整天醒著，所以只存下來當事實、不參與會不會睡的判斷，它讀不到也不改任何狀態；只讀到它、沒讀到睡眠或休眠的那次讀數存下這個值，但不移動讀取時間，以免存下的睡眠與休眠逾時看起來像剛讀的）——它自己的表，不放在快照的 payload 裡：payload 每分鐘被 gate 的自動 push（以及不懂這欄位的舊 binary）重寫，放那裡的讀數會被下一次沒讀的 push 洗掉。讀值不靠 `powercfg` 的文字（那是機器語言與主機碼頁寫的）：以 GUID 從 CIM `Win32_PowerSettingDataIndex` 讀目前作用中計畫（registry 的 `ActivePowerScheme`）AC 那一列，讀不到就是「不知道」，絕不寫 0；macOS 與一般 Linux 沒有讀數。重讀 PowerShell 要花上秒級，所以它不在每次 push：`fleet ensure` 結束時的 push 與被巡檢問到回報的 `fleet push` 在本機印章（`fleet-sleep-read`）超過一小時才重讀一次（用這次 push 自己的總期限扣掉，逾時不讀、也不改印章），所以一台健康常開、不需要巡檢 ensure 的機器（或剛升級的機器）也會在補報時刷新讀數，不必等到有人要它 ensure；gate 的自動背景 push 永不讀（它起的子程序帶標記分得出）。巡檢這一輪讀這張表與 `always_on` 設定（就在巡檢時讀，不由 gate 或每次 push 讀），讀不到就什麼都不說、巡檢照常——不懂這張表的舊 binary 也不會被它弄壞。回報的 `reason` 在原結果旁邊加，不取代它：常開名單上的主機睡眠或休眠不是 0 時加「這台閒置 N 分鐘會睡（sleep\|hibernate）」（取兩個裡短的那個，N 不是整分鐘就寫小數或秒）；連不到（`unreachable`）的主機若上次讀數不是 0（在不在名單上都一樣）再加「可能睡著了（上次讀數日期 …）」；因為好幾天沒回報而這一輪沒被巡檢的 `silent` 主機也一樣，只在上次讀數不是 0 時加這一句。沒有讀數、或讀數是 0／0、或只有不知道的值時，跟今天一樣只印原結果；結束碼、歷史與連續次數都不變。`claudecat fleet`（文字版）在表格上方另有一行「常開主機睡眠：<主機> 閒置 N 分鐘會睡（sleep\|hibernate）、…」，點名常開名單上最後讀數不是 0 的主機，分鐘與是哪一個逾時照上面取兩個裡短的；有 wake-timer 設定的主機若無人看管逾時已知且不是 0，在這一行另加一句「被喚醒後沒人用，閒置 N 分鐘會再睡」（該逾時只在被喚醒後沒人用時才套用，所以只對有 wake-timer 設定的主機說；只有這一句時這一行也印，只說常開睡眠狀態時它不出現）；沒有這種主機就不印這一行，名單沒設時什麼都不宣稱。設定讀不到的常開主機——沒有讀數、或有逾時不知道（例如一個是 0、另一個讀不到）——在這一行寫「讀不到」，絕不當成 0，所以它也讓這一行印出來（`--json` 的 `sleep` 欄位形狀見上面「Fleet」的欄位說明）。這一行為了讀名單與讀數只多發一個 Turso 請求（兩個查詢同一次 pipeline；表已有新欄位時就這一個，不先查欄位，只有查詢被拒絕說缺欄位時，才補該表的欄位並重送該表那一條一次）；表或設定讀不到時不印這一行、stderr 至多一行、`--json` 沒有 `sleep` 欄位，其餘的 `fleet` 照常。巡檢這一輪還會把常開主機睡眠狀態的**變化**發一則給看守人（`patrol_notify`，用 `fleet ensure --boot` 發給他的同一條路）：變成會睡貼一則、回到從不貼一則、已知變成讀不到貼一則「讀不到」（絕不說成不會睡）；狀態相同不貼，分鐘數改變但仍會睡也不貼。第一次讀數就是會睡時貼一則、第一次是從不時不貼、只記下狀態，從來沒讀到過的不貼也不記（所以先設名單、之後才讀到從不也不貼）。上次已告訴看守人的狀態存在 Turso 的 `claudecat_fleet_sleep_told`，兩台巡檢的機器看的是同一份，所以接手的那台不會重貼——但貼文是「至少貼一次」：它在貼文成功之後才寫記錄，貼文失敗不寫、下一輪再試；如果貼文成功了但記錄寫不進去，同樣的狀態下一輪會再貼一次，兩台巡檢在同一時刻跑時也可能各貼一次。看守人沒設時什麼都不貼、也不記錄、也不忘掉已告訴的狀態，所以主機在這段期間離開常開名單又放回來，仍保留它上次已告訴的狀態；有看守人時主機離開常開名單就忘掉它的已告訴狀態，再放回名單時當第一次讀數重新算。這一步（讀取、看守人、貼文與已告訴紀錄，以及排程喚醒的通知，見下）整步在自己的執行緒上跑（`fleet_cmd::run_phase`）：內層以 60 秒為界，不再開始新的貼文；外層期限是內層加上一則貼文的整個逾時（30 秒，殺掉並 reap 也算在內）再加 5 秒餘裕，所以在內層界之前才開始的貼文會在這一步裡結束並寫下已告訴紀錄，它的 `llm4cc` 不會沒人管地活過這一輪。只有某次資料庫呼叫或 DNS 卡住時才會碰到外層期限，到時就以「用完了、下一輪再說」結束這一輪，結束碼與鎖的釋放照常，不被卡住的呼叫拖住；若恰好在貼文之後、寫入已告訴紀錄之前被切斷，那一項下一輪可能再說一次（貼文成功但紀錄沒寫進去，本來就這個性質）。兩種通知互不牽連，都在這同一個內層界內、睡眠的先說：睡眠表、常開名單或睡眠已告訴表讀不到（或名單沒設）只停睡眠的通知，排程喚醒的通知照說；喚醒的表讀不到也只停喚醒的。睡眠的那半用完時間時，喚醒的可以留到下一輪；睡眠的那半出錯時不行，喚醒的照說。這一切只看常開名單上的主機（排程喚醒的通知看的是有 wake-timer 設定的主機），不改這一輪的結束碼、結果、歷史與連續次數——exit 0 的那一輪也會有人收到睡眠狀態的變化，不再只剩巡檢那台的 log 一行。
- **結果檔** `fleet-patrol-result.json`（資料目錄 `~/.local/share/claudecat/`，0600、整檔原子寫入）：`host`、`role`、`reason`（備援接手，或整輪讀不到角色表時）、`hosts[]`——每台的 `host`、`result`、`reason`、`consecutive`（連續幾輪同一結果）。不做事的輪次不寫。
- **歷史與鎖**：`consecutive` 的來源是另一個檔 `fleet-patrol-history.json`（同樣 0600、原子寫入）：讀不到角色表而**不能開始**的一輪只寫結果檔（原因、沒有 `hosts`），不動歷史，所以 `unreachable` 的連續次數不會被歸零。同一台機器同一時間只跑一輪：資料目錄的 `fleet-patrol.lock`（flock），撞上的第二輪直接 exit 0 並說明。

### systemd unit 範本（設計 §6.1）

**只是範本**：claudecat 不安裝、不寫 `~/.config/systemd`。逐台安裝與換機順序見設計 §6，要用戶確認後才做。換掉舊 unit 時對它**不下 `stop`、不 `disable --now`**，只 `disable`。

```ini
# ~/.config/systemd/user/claudecat-fleet-ensure.service — 開機補起本機缺的 session
[Unit]
Description=ClaudeCat: start the Claude sessions this machine is missing

[Service]
Type=oneshot
# 不設 RemainAfterExit：設了之後 stop 這個 unit 會連 cgroup 裡的 tmux 與 Claude 一起殺
ExecStart=%h/.cargo/bin/claudecat fleet ensure --boot
# 3／4／5 是 ensure「要人看」的回答（3／4 見上面的結束碼、5 是有 session 叫不醒或卡在對話框），列為成功狀態，unit 不因它們被標 failed。
# 6（有 session 沒起來）刻意不列：unit 要被記成 failed
SuccessExitStatus=3 4 5
# `--boot` 最多先等 20 分鐘鎖（排程一輪的 ensure 最長握鎖 15 分鐘，`BOOT_LOCK_WAIT` 由 `ROUND_TOTAL` 加 5 分鐘 margin 推導，兩者不會再分開）；失敗會在同一個程序裡再試，最多 3 次：每次最多 60 秒 tmpfiles + 60 秒
# Turso + 120 秒等 tmux session + 60 秒等 restore，中間兩次各等 60 秒；最後讀巡檢看守人最多 60 秒；開機
# 叫醒另等最多 60 秒（claude 到提示字元）與 120 秒（看它有沒有動，每個 session 從自己送出那刻起算、
# 之間也持續看還沒輪到的）（以上合計 41 分鐘）。每次每列另有最多
# 15 秒等新 pane 的 shell 與 30 秒等 claude 出現（12 列時共 27 分鐘）。開機叫醒一個 session 打完才打下一個，
# 每個最多約 35 秒（12 個 7 分鐘，含打字前兩次閒置讀數相隔 2 秒）。最後
# 發回報每則最多 30 秒（12 列各設不同收件人、加巡檢看守人共 13 則是 6.5 分鐘），再加 push 與 key 同步的
# 幾次請求（每次最多 10 秒），其餘是餘裕。本機超過 12 列時這個值可能要調大。
# 在嘗試途中被這個逾時殺掉不寫開機標記；已經到開機叫醒才被殺，標記已寫、只是沒有回報。沒算進去的：每次
# 嘗試裡卡住／板子叫醒讀板（每列最多 30 秒）與打字、開機時讀 Windows 狀態（最多 30 秒）、叫醒送出紀錄的
# 本機追加（每次送出一行，超過 1 MiB 才整檔重寫），慢的時候會吃掉餘裕（fleet_ensure::BOOT_UNIT_TIMEOUT，測試會比對；85 分鐘對 12 列的模型仍夠：加進來的都是每次幾秒、不是幾分鐘）
TimeoutStartSec=85min

[Install]
WantedBy=default.target
```

#### 開機的 ensure 與補完後的檢查

- **`--boot` 等鎖**：別的 ensure（多半是巡檢剛起的、或排程喚醒那一輪的 ensure）握著鎖時每秒再試，最多 20 分鐘（排程一輪的 ensure 最長握鎖 15 分鐘 `ROUND_TOTAL`，`--boot` 的等待由它推導、加 5 分鐘 margin，兩者不會再分開）；這 20 分鐘數的是它實際睡過的秒數、不看牆上的時鐘，所以等待中有人把時鐘往前或往後校正一小時，都不會把等待縮短或拉長。不是 `--boot` 的 ensure 不等，照舊。拿到就照常做；仍拿不到就寫開機標記、不動任何 session、發回報（原因 `lock held by another ensure for N s`），結束碼 `1`。
- **`--boot` 等什麼**：tmux server 還不在、或在但還沒有任何 session（`no current target` 之類），是「還沒就緒」不是錯誤：每秒再問一次，最多 120 秒。時間到仍沒有 server，照舊在 scope 裡起暫時的 `claudecat-boot` session；server 在卻仍沒有 session，這次嘗試算失敗（列照樣處理）。接著照舊等 pane 集合連續 5 秒不變，最多 60 秒；到時還在變，這次嘗試算失敗（`tmux restore not settled after 60 s`，列照樣處理）。所以沒有別的東西在開機時起 tmux 的機器，開機 ensure 會多等 120 秒。不是 `--boot` 的 ensure 不等：沒有 session 的 server 就是沒有任何 pane（每一列都缺）。
- **重試**：一次嘗試失敗（上面兩種、讀不到清單或 tmux、起不了 server，或下面的檢查有列 failed）就等 60 秒，整個 ensure 重讀重做，連第一次共最多 3 次。只回報最後一次的結果。
- **開機叫醒**（只有 `--boot` 且非 `--dry-run`）：重開機後原本掛著的背景工作、值守板、定時提醒都沒了，接回來的 claude 只是停在提示字元。最後一次嘗試之後（開機標記與 push 之後、回報之前），每個啟用且最後檢查是 `ok` 的列打一行字並送出：`[claudecat wake] 開機 HH:MM，機器剛重開：你的背景工作、值守、定時提醒都斷了。請讀板、核對沒做完的、重派並掛回`（HH:MM 是這次開機的本地時間；列有 `--wake-on` 時「請讀板」寫成「請讀 <board> 板給 <to> 的訊息」；AFK／不知道照樣接那一句；列的 `--nudge` 在這裡不用）。打字走和其他叫醒同一條路（同樣的檢查、打字前重讀、tmux guard、輸入框規則）。只看本列的 pane（列有 `--window` 時是該視窗，沒有時整個 session）：裡面不只一個 claude，或裡面沒有而 session 別的視窗有（claude 不在列指定的 window），不打字、列出來；別的視窗另有 claude 不影響叫醒登記視窗那一個。
  - **一次開機一次**：打字前先把 session 名寫進 ensure 狀態檔並存檔（存不了就不打；一個鍵都沒送出就拿掉）。同一次開機再跑 `--boot` 不重打，打字途中當掉也不重打；下一次重開機重新叫。送出了、但沒看到它動過的（沒動靜、被額度拒絕……），那次的結果沒有存下來，再跑 `--boot` 也不再讀一次：列在 `叫醒後沒動` 寫「這次開機已經送過叫醒字句，結果沒有再讀一次」，巡檢看守人那行因此是 `partial`。前一次沒有確認送出（沒送出、打到一半停住、途中當掉）時，再跑 `--boot` 的回報把它列在 `叫醒後沒動`，不當成叫醒過——除非那次已經看到它動了：看到動的那一刻另寫一個「已見移動」的記號（和留給「字可能還在框裡」的原文記號分開，看到動不丟掉原文：它可能是遠端輸入讓它忙起來、字還在框裡），之後再跑 `--boot` 就把它列在 `叫醒後有動`，不說沒確認送出。開機當時沒叫到的 session（有人在用、`--hold`、正在工作，或那次開機還是舊版）沒有記號：同一次開機之後手動再跑 `--boot` 會叫它，字句仍是「機器剛重開」——但只在這次執行離開機還不超過下面的上限時；超過就不叫了。字打了沒送出、或打到一半結果不明時，原文留在狀態檔，之後的卡住／板子叫醒認得出框裡那句是 claudecat 自己的、清掉再打它們的字句，不會被當成人的草稿而永遠跳過（見「怎麼打字並送出」第 1 步）。
  - **太久之後的手動 `--boot` 不叫**：這次執行開始時離開機已經超過 `CLAUDECAT_BOOT_WAKE_MAX_AGE_MIN` 分鐘（正整數，預設 60；不合法印一行 stderr、照用預設，同 `CLAUDECAT_PATROL_SILENT_DAYS` 的讀法），就不打字：字句寫的是「機器剛重開」，久了就不屬實。這些 session 列在回報的 `沒有叫醒` 寫 `這次開機已經很久了，不叫醒`，`ok` 不變（照「沒有叫醒」其他原因），也不寫任何記號。怎麼分「這次執行太晚」和「這次執行自己很慢」：看的是這次執行自己的開始時間（執行一開始就記下）對開機時間，不看開機叫醒開始時的時間——開機的 unit 在開機時就啟動、只是嘗試很慢（最慢 85 分鐘，見 unit 的逾時），到開機叫醒時已經超過一小時分界的，照樣叫；手動在開機一小時之後才跑的，開始時就超過分界，不叫。
  - **等多久**：還沒到提示字元的 claude 最多等 60 秒，這段時間裡已經打完字的也一併每輪看有沒有動、動了就定案（不等這段等完，才不會漏掉「忙一下又閒下來」的那種動）；打完最多看 2 分鐘有沒有動。第一段是所有 session 共用一個期限；第二段每個 session 從它自己送出那一刻起算 2 分鐘，送出之間也持續看先打完的，所以先打完的不會拿後打完的時間來算。第一段的看不另加時間。這段時間鎖還握著，巡檢的 ensure 碰到就直接結束（`0`）。
  - **怎麼算有動**：transcript 在叫醒之後多了真的 assistant 行（Claude Code 接回被打斷的對話時自己補的 `<synthetic>` 行不算）就是有動，立刻定案。只看到 `busy`、transcript 裡這段時間既沒有真的 assistant 行、也沒有 API 錯誤行，不立刻定案：看到同一個 claude（pid 與啟動時間）自己的期限（送出後 2 分鐘）到了、還沒等到 API 錯誤，就在期限算有動。API 失敗那種行是第三種：它出現後沒有真的 assistant 行跟上，就是被拒絕、沒有動（它之後若有真的 assistant 行，是它重試了，算有動；真的 assistant 行在它之前出現也一樣算有動——同一輪讀到的、或之後才讀到的，順序不影響：叫醒後出現過真的 assistant 行就是有動，後面接 API 錯誤，claude 是做過工了，那次停住由普通 ensure 處理、等額度重置，不改成被拒絕），就算前面看到過 `busy` 也不算；claude 還 `busy` 時先不定案（可能還在重試），回到提示字元或期限到才定案。transcript 讀不到時，`busy` 照舊算有動。transcript 從叫醒時的位元組位置接著增量讀（記住檔案的 device 與 inode；換了檔案、或檔案比讀過的位置短，就是無法判斷），固定大小的緩衝、只看完整的行（最後一行還沒換行就等下一次），超過 1 MiB 的行跳過不留，已經讀過的不重讀。一輪看 transcript 最多讀 4 MiB（程式常數，剩下的下一輪再讀），不會一輪讀到檔尾沒完沒了。一輪讀到上限還沒讀到檔尾時，這輪讀到的 API 錯誤行不當場定案為被拒絕：下一輪接著讀，讀到真的 assistant 行就立刻算有動；期限到了仍有資料沒讀到，就只能寫無法判斷（不判被拒絕、也不憑 `busy` 判有動）。中途被截斷又長回超過讀過位置的（inode 與長度都看不出來）靠另一個指紋分：每輪記下讀過位置前最後 4 KiB 的雜湊，下一輪先核對那段還是同一段，不對就是無法判斷。照實講：換掉的內容如果連那最後 4 KiB 都一字不差（只換更前面的），這個指紋看不出來。不看畫面：spinner、時鐘會變但什麼都沒做。
  - **額度用完的拒絕**：API 回 `rate_limit` 的拒絕列在 `叫醒後沒動` 寫「叫醒了，但額度用完，HH:MM 重置」（重置時間跟回報其他時間一樣用本機時間，不在同一天連日期一起寫；`resetsAt` 不是正整數或離現在超過 8 天就寫「，重置時間不明」），其他 API 錯誤寫「叫醒了，但 claude 回 API 錯誤（<錯誤>）」——錯誤只在是 `[a-z_]{1,40}` 的單詞時照寫，否則寫「API 錯誤」；訊息文字永遠不留、不印。`rate_limit` 且 `resetsAt` 可用時不另留任何紀錄：之後的普通 `fleet ensure` 看到的就是 `api-error`（最後一行正是這次失敗），走平常的卡住叫醒——重置時間到之前不打字、不計次、不發通知（見「叫醒卡住的 session」的 episode 一段，log 寫 `skip:quota-until-…`），到了 `resetsAt` 或之後就照平常一樣打列上的叫醒字句（不是開機字句）。被拒絕的 session 不算「有動」：`叫醒後有動` 不列它，巡檢看守人那行因此是 `partial`，結束碼不變；ensure log 寫 `boot-wake:refused:<錯誤>`。
  - **回報**：沒動的原因是「已送出，2 分鐘內沒有動靜」、`not-submitted`、沒有打字（附原因）、打字途中停住、無法判斷、或上面的 API 拒絕；有任何一個，巡檢看守人那行的 `ok` 變 `partial`（不會變 `failed`），結束碼不變。等到最後、它自己 pid 檔的 status 是 `busy` 的不算沒動：列在 `沒有叫醒` 寫 `正在工作`，`ok` 不變 `partial`。每個沒打字的 log（`boot-wake:skip:not-idle`）接著寫是哪個 status（`busy`、`waiting`……；讀不到就寫 `cannot be told`）。每個決定與結果在 ensure log 寫 `boot-wake:…` 一行。回報與 log 都不含畫面、transcript 或板子的文字。
- **開機標記的意思**：現在是「開機 ensure **的嘗試跑完了**」，不是「成功了」——最後仍失敗也寫，平常的 ensure 不會因為開機失敗被擋 15 分鐘。標記在開機叫醒與回報之前就寫（嘗試結束、push 之後）：在嘗試途中被殺掉的不寫、照舊等 15 分鐘；已經到開機叫醒才被殺的，標記已經寫了、只是沒有回報。
- **補完後的檢查**（開機與平常的 ensure 都做，`--dry-run` 不做）：重新讀一次 pane 與程序，檢查本機每個啟用且有效的列（`--include-disabled` 時 ensure 處理過的停用列也一樣檢查）：session 有 pane、pane 下有 claude（還活著、在前景）、列上有 `--remote-control <name>` 時該 claude 命令列上的名字相同（命令列寫成 `--remote-control=<name>` 也讀得到；讀不到名字不算錯；RC 沒開仍是 `no-rc`／結束碼 4，剛起的 claude 這一輪不判 RC 開沒開）。stdout 一列一行：`<session> ok`、`<session> failed: <原因>`、`<session> <原有標籤>`（held、attended、busy、running-elsewhere、untrusted、indeterminate、no-rc、cannot-wake、dialog-stuck、disabled、invalid——不算 failed）。剛打字確認起來的 claude 在這次檢查時已經死了（原因 `claude (pid N) died after it was started`），算一次失敗的啟動：打字前記下的那次失敗不重置、不算進「一小時內啟動次數」（flapping 的窗口），記下的結果是 `failed`；連著兩次就和從未起來的 `failed` 一樣不再打字，直到改列、重開機或 `--retry`。該次執行仍以檢查失敗的結束碼 `6` 回報（該列那一行先印的是確認當下的 `started`）。`--boot` 的第三次嘗試若遇上這個「兩次失敗就不再打字」的停手，整列就不打字、結束碼是 `1`；停手的那幾行（ensure 的列行、補完後檢查的 failed 行，及經它們組成的開機／平常失敗回報）若原因已知，尾端都加 `; last start: <上次啟動失敗的原因>`（例如 `claude (pid N) died after it was started`、`start not confirmed`）：原因是每次失敗啟動時寫進 state 檔該列的，成功啟動或 `--retry` 就清除它，每次嘗試在打字前計次時也先在同一次存檔清除——所以原因未知就不加這一段：上一次嘗試在原因寫下之前就中斷（crash）時原因不知道，這個欄位出現之前的舊 state 檔也沒有原因。
- **通知誰**：本機**所有**列（含停用的）的 `notify` 裡每個不同的 `(board, to)` 各發一則，作者 `claudecat@<host>`。`--boot`（非 dry run）每次結束都發「開機回報」，不節流；平常的 ensure 在有列 failed 時發「ensure 失敗回報」。沒有任何列設 `notify` 就不發給列的收件人，stdout 說一聲。發送失敗寫 ensure log（`notify-failed: …`），不改結束碼。
- **巡檢看守人**：每次 `--boot`（非 dry run）不論結果，另發一則給 `fleet patrol notify` 設的收件人。第一行固定是 `[boot-recover] <host> <開機時間> ok|partial|failed`，其後是同一份開機回報。`ok`：最後一次嘗試沒有失敗原因、沒有列 failed、`叫醒後沒動` 也是空的；`failed`：列根本沒檢查到，或有列 failed 而沒有任何列 ok；其餘是 `partial`。他同時是某列的收件人時只收這一則。值和列一樣從 Turso 讀、同樣重試 60 秒（沒有本機副本）；沒設、讀不到或格式不對時 stdout 說一聲、不發這一則，其他不變。連列都還沒讀就結束的開機 ensure（沒有 runtime 目錄、systemd user manager 不回應之類）只發給他；開機時間讀不到寫 `-`。
- **WSL 上的開機回報**多兩行：`Windows 開機時間` 與 `WSL 近 10 分鐘開機次數`（讀不到寫 `unknown`；找 `powershell.exe`、問 Windows 與讀 `last` 合計最多等 30 秒，兩段共用同一份預算，沒剩下時間就不開始下一段）。次數 ≥ 3，或 Windows 比這個 WSL 早開機超過 10 分鐘，各再多一行 `注意：…`。它們隨回報送給列的收件人與巡檢看守人，不改 `ok|partial|failed`、不改結束碼；不是 WSL 的機器沒有這些行。見「Fleet wsl-keepalive」。
- **失敗回報不每輪重複**：每個收件人上次被告知的失敗清單（排序過的「列、原因」，原因裡的 pid 不算）與時間記在 `$XDG_STATE_HOME/claudecat/fleet-failures-posted.json`（沒設就是 `~/.local/state/claudecat/`；0600、原子寫入）。平常的 ensure 只在清單和上次不同、或相同但已過 60 分鐘時再發。之後某一輪沒有任何列 failed，發一則「已恢復」給被告知過的收件人（原本失敗的列現在是 `ok`、被留著不動的標籤，或「已不在清單」），然後清掉。列沒有檢查到的一輪不算恢復。開機回報不受節流，發出後清單換成它的失敗。發送失敗時紀錄不動，下一輪再試。
- **回報內容**：主機名、這次開機的時間（runtime 目錄建立時間，本地時區）、嘗試次數、最後一次的失敗原因、已恢復／失敗（附原因）／保留原狀的列。開機回報的「已恢復」改寫成 `接回：`（只代表 pane 與 claude 在），後面接開機叫醒的結果（見「開機叫醒」）：`叫醒後有動：a, b`（沒有就是 `無`）、`叫醒後沒動`（逐個附原因）、`沒有叫醒`（有人在用、`--hold`、列停用、這次執行開始時離開機太久的 `這次開機已經很久了，不叫醒`、等到最後還在工作的 `正在工作`）；開機回報另列**未管理的 pane**（開機前在跑 claude、沒有任何列、現在也沒有 claude）：`<session>:<window> — 未管理，需人工重開`。不含訊息內容、畫面、環境變數或參數。
- **claude pane 清單檔**：`$XDG_STATE_HOME/claudecat/fleet-claude-panes.json`（沒設就是 `~/.local/state/claudecat/`；0600，暫存檔再 rename）。每次 ensure 寫下看到 claude 在跑的 tmux session 名、window 名、本機是否有列對得上（session 相同，列有指定 window 時 window 也相同），並另外保留「這次開機前」的那一份。檔案不在或讀不出來，回報寫 `unknown`，不猜。

```ini
# ~/.config/systemd/user/claudecat-fleet-patrol.timer — 每 10 分鐘一輪
[Unit]
Description=ClaudeCat: run the fleet patrol every 10 minutes

[Timer]
OnBootSec=5min
OnUnitActiveSec=10min
AccuracySec=30s

[Install]
WantedBy=timers.target
```

```ini
# ~/.config/systemd/user/claudecat-fleet-patrol.service
[Unit]
Description=ClaudeCat: one patrol round
# 結束碼不是 0 時交給通知 unit；它讀 fleet-patrol-result.json。OnFailure 是 [Unit] 的指令：
# 寫在 [Service] 裡會被忽略，而不會有錯
OnFailure=claudecat-fleet-patrol-notify.service

[Service]
Type=oneshot
# 一輪是逐台跑的，每台最多 10 分鐘，所以 unit 的逾時要容得下整輪。Type=oneshot 不設的話沒有啟動
# 逾時（systemd 對 oneshot 預設停用），卡住的一輪會一直卡著，所以明寫一個上限；太短則一輪跑不完就
# 被殺，結果檔寫不出來。巡檢自己有整輪的預算 2 小時（ROUND_BUDGET）：用完
# 就不再開始新的主機。預算用完前最後開始的那台還能跑滿 10 分鐘，再加寫結果檔、歷史與心跳的
# 5 分鐘餘裕，所以是 2h + 10min + 5min = 2h15m（fleet_patrol::UNIT_TIMEOUT，測試會比對這個數）
TimeoutStartSec=2h15m
ExecStart=%h/.cargo/bin/claudecat fleet patrol
```

```ini
# ~/.config/systemd/user/claudecat-fleet-patrol-notify.service
[Unit]
Description=ClaudeCat: tell the board what the patrol found

[Service]
Type=oneshot
ExecStart=%h/.local/bin/claudecat-fleet-patrol-notify.sh
```

**通知 script 範例**（設計 §5.3）。claudecat 是公開 repo，不依賴 AI-Board：這支是巡檢機自己的事，用 `llm4cc board post` 貼給 `fleet patrol notify` 設的收件人（沒設、讀不到或寄不出去時貼 `claude-code`、不帶收件人，原因寫到 stderr，這時不會叫醒任何 session），依（主機、原因）24 小時去重（沒帶收件人的那次不算數，之後讀得到收件人會再寄一次）；busy／正常／`silent` 不通知。它需要 `~/.secrets` 裡有 `AI_BOARD_KEY`——`fleet patrol check` 查的就是這個。結果檔的路徑與 claudecat 同一個順序（`CLAUDECAT_DATA_DIR`、`XDG_DATA_HOME`、`~/.local/share`），它自己寫的狀態檔一律 0600。整份檔案也在 `docs/fleet-patrol-notify.sh`（與下面這段相同，測試會比對並以 `sh` 跑它）。`unreachable` 連續未滿 3 輪不算錯誤，不通知；整輪的原因（備援接手）以固定的鍵 `fleet` 送出——鍵留空會讓 `read` 吃掉開頭的 tab、整行錯位。

```sh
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
```

## Fleet wsl-keepalive：從 Windows 這邊讓 WSL 活著

WSL 只有在 **Windows 那邊**有 `wsl.exe` 在跑時才保住它的 VM；WSL 裡面的 tmux、claude 不算數。Windows Update 重開機而沒人登入時，WSL 會每分鐘被起來又收掉，或根本不起來，那台上的東西全部停擺。解法是一個 Windows 開機就跑的排程工作，抓著一個 `wsl.exe … sleep infinity`。只有 WSL 機器能用（有 `/proc/sys/fs/binfmt_misc/WSLInterop` 或設了 `WSL_DISTRO_NAME`），其他機器一律說明後結束碼 `2`。

| 指令 | 做什麼 |
|---|---|
| `claudecat fleet wsl-keepalive install [--distro D] [--print]` | distro 是 `--distro`，否則 `$WSL_DISTRO_NAME`，再否則 `/` 的 Windows 路徑（`wslpath -w /`，如 `\\wsl.localhost\<distro>\`）裡的名字——開機時 `su -` 起的 tmux 沒有這個環境變數；三個都沒有才拒絕；使用者是目前的 Linux 使用者。兩個名字只收 `A-Z a-z 0-9 . _ -`、不以 `-` 開頭。在 `%USERPROFILE%\claudecat\` 寫 `wsl-keepalive.ps1`（迴圈：`wsl.exe -d D -u U -e sleep infinity`，結束了記一行到旁邊的 `wsl-keepalive.log`、10 秒後再起；每次啟動只留 log 最後 1000 行，執行中每 60 輪（`wsl.exe` 每結束一次算一輪）再只留最後 1000 行，所以 `wsl.exe` 每 10 秒失敗一次時 log 不會一直長到下次重啟）與 `wsl-keepalive-register.ps1`（提權的部分，不過那份只是留檔看的副本，檔頭會說明它不是真正執行的內容）。提權的部分不從檔案執行：腳本文字（裡面寫的是從 `%USERPROFILE%` 產生的 loop 與 result 檔絕對路徑，路徑含控制字元、`'` 或排版引號就拒絕）以 `-EncodedCommand` 交給 PowerShell，所以寫檔到按 UAC 之間沒人能改它再提權執行；工作的 principal 是核准 UAC 的人的 `DOMAIN\USERNAME`（由另一個管理員核准，工作就以那個帳號跑，`status` 會列為要人看，見下）。要求提權，最多等 5 分鐘讀它留下的 `wsl-keepalive-result.json`；沒等到、失敗或 UAC 被拒，結束碼 `1`。監督 AFK 或讀不到監督在不在時（先讀 cort 的狀態，`--print` 除外），exit `3` 一行說明後停手，什麼都不寫、不提權，沒有旗標可繞（見「監督在不在」一節的原句）。重跑會重寫檔案、以 `-Force` 重新註冊，並停掉舊的那一次再啟動。loop 腳本照舊是檔案：它以非提權身分由使用者自己跑，改它也得不到比本人更高的權限，提權保護它沒有意義 |
| `claudecat fleet wsl-keepalive status [--json]` | 不需提權，讀 Windows 實際的樣子：工作在不在、狀態、工作是哪個使用者（自己的 `task user` 一行，`--json` 是 `task.user_id`，空、只有空白或缺就寫 `-`／`null`）、logon type、run level、觸發條件、上次執行時間與結果、`wsl.exe … sleep infinity` 有沒有在跑（讀 **Linux 這邊**的 `/proc`：這個使用者自己的 `sleep infinity`，父的 `comm` 是 `Relay(<pid>)`、祖父是 `SessionLeader`——Windows 端 `wsl.exe -e` 起的命令就是這個形狀，tmux 或 shell 下的是別的；S4U 工作的 `wsl.exe` 命令列對非提權讀者是隱藏的，所以不看它）、在哪個 Windows session（命令列看得到時才說得出）、其他和 WSL 有關的工作、log 最後 10 行、Windows 開機時間、這個 WSL（distro 的 pid 1）啟動時間、近 10 分鐘 WSL 開機次數。工作的使用者與這次查詢的身分（`me`，`DOMAIN\USERNAME`，就是工作該跑的那個使用者）比對：大小寫不敏感；`UserId` 有時有 `DOMAIN\` 有時沒有，任一邊沒有 `\` 時只比最後一個 `\` 之後的名稱，兩邊都有時比完整身分；任一邊是本機形式 `.\name` 時只比名稱（`PC\name` 與 `.\name` 是同一個人）；`name@domain` 這種 UPN 形式沒有 `\`，照裸名稱比，所以與 `PC\name` 視為不同人（fleet 裡沒見過這種形式）。工作使用者是 SID（`S-1-…`）時無法用名字比對，見結束碼；查詢的身分有一邊為空（`\name`、`DOMAIN\`、`\`）時視為未知，見結束碼。結束碼：`0` 正常；`3` 要人看（沒安裝、不是 S4U、run level 不是 `Limited`（會提權執行）、沒有開機觸發、沒在跑、工作不是以查詢的那個使用者身分跑（理由寫出兩個身分，請先 `rm` 再重新 `install`，並以那個使用者核准 UAC）、說不出工作是哪個使用者的（`user_id` 空、只有空白或缺）、10 分鐘內開機 ≥ 3 次、Windows 比 WSL 早開機超過 10 分鐘）；`1` 讀不到（有項目說不出來，而且沒有已知要人看的事，例如查詢的身分未知、`me` 缺／空／只有空白或有一邊為空、或工作使用者是 SID 無法比對名字）。說不出來的寫 `-`（`--json` 是 `null`），不當成 0 或否 |
| `claudecat fleet wsl-keepalive rm [--print]` | 同 install 的流程，以 `-EncodedCommand` 執行 unregister 腳本（`wsl-keepalive-unregister.ps1` 只是留檔副本）：只停掉並移除 `claudecat-wsl-keepalive`（有 `claudecat-wsl-keepalive-probe` 的話一併移除，並說出來），不碰其他工作；寫過的檔案與 log 留著 |

**install／rm 需要主人按一次 UAC**：WSL 的 interop 拿到的是沒提權的 token，註冊「開機就跑、不必登入」的工作會被拒。claudecat 只開出 UAC 提示，**由主人在那台的桌面上核准**，看完結果按 Enter 關視窗；claudecat 不在任何視窗打字、不經手密碼。**按之前先把腳本給 NUC 看**：`--print` 印出完整腳本（可讀文字，不是 base64）與確切的提權指令，不寫檔、不啟動任何東西（它只向 Windows 讀 `%USERPROFILE%` 與現有工作）。那行提權指令是給 POSIX shell 貼上的：整串以單引號包住（裡面的 `'` 以 `'\''` 跳脫），路徑裡的 `$` 或反引號貼到 bash 也不會被展開。

**實測**（mgpu，Windows 10.0.26300、WSL 3.0.5.0，2026-12-10）：以 `-LogonType S4U -RunLevel Limited`、`-AtStartup` 註冊的工作在 session 0 以使用者身分執行，**不儲存密碼**；`wsl --shutdown` 後迴圈 5 秒內把 distro 帶回來。非提權的使用者可以讀、停、啟動這個工作。PowerShell 5 會把帶空白的引號參數拆開，所以傳給 `wsl.exe` 的參數都不含空白。

**其他工作只回報（probe 除外）**：`WSLup`、`claudecat-wsl-keepalive-probe`、任何動作提到 `wsl` 的工作（例如手寫的 watchdog），`install` 與 `status` 列出名稱、State 與 logon type，除 probe 外**絕不更改**。`install` 的提權腳本在註冊並啟動 keepalive 工作之後，若 `claudecat-wsl-keepalive-probe` 存在就一併停掉並解除註冊（不存在時靜默略過，移除失敗也不讓整個註冊失敗）；`status` 的 `other task:` 行自此也印出該工作的 State。

**開機次數的來源**：`last -x --time-format iso reboot`（`/var/log/wtmp`）——systemd 在 distro 每次啟動時寫一筆，VM 的 kernel 沒重開也算得到（`journalctl --list-boots` 看不到這種）。distro 在 10 分鐘內啟動卻沒有任何紀錄（沒有 systemd 的 distro）、或讀不到時是 unknown。wtmp 剛好在這 10 分鐘內輪替的話會少算。

**注意**：「Windows 比 WSL 早開機」比的是兩個啟動時間，所以開機很久之後才 `wsl --shutdown` 或更新 WSL 套件重啟，`status` 會一直回 `3`，直到 Windows 下次重開機。

## Fleet wake-timer：會睡的機器自己定時醒來做一輪

允許睡眠的機器整天不在艦隊裡。Windows 工作排程器可以在設定的時間把機器喚醒（用它自己的時鐘，不需要網路；但工作是以 `Interactive` 身分執行的，使用者必須先登入過——鎖定畫面即可，Windows 重新開機之後要等有人登入才會跑；錯過的啟動不會補跑，沒有人登入的那一次就不跑）；醒來後在 WSL 裡做它原本就會做的事——一輪 `claudecat fleet wake-timer round`：先記下上次喚醒（Windows 事件的時間、來源與睡前狀態、排程的下次啟動；來源是排程工作時取事件文字裡未翻譯的 `'NT TASK\<path>'`，自己的工作記成 `claudecat 的排程`）到 Turso 的 `claudecat_fleet_wake`（一台一列，每輪取代；只有「自己的工作曾喚醒過這台」這個事實不被後來的紀錄洗掉，而它只在全部成立時才成立：事件文字恰好點名本工作的路徑、且是從睡眠（不是休眠、不是不明狀態）被喚醒；從休眠被本工作喚醒時來源字樣仍是自己的工作、事實卻不成立，只靠 owner／context 含工作名的「計時器」永遠不算證明，舊紀錄缺該欄位或為 NULL（沒有欄位值）也一律不算），再跑一輪 `claudecat fleet ensure`（巡檢跑的同一個，不是開機用的 `--boot`：睡醒不是重開機，不發開機回報、也不打「機器剛重開」）並等它做完。一輪分三段、各有一個期限：ensure 之前，兩次 Windows 讀取、記錄與其重試共用 60 秒（每次呼叫只拿到剩下的時間，期限用完就不開始；寫入在自己的執行緒上跑，DNS 卡住也只會被放棄成一筆失敗的記錄，絕不擋下 ensure）；ensure 拿到 15 分鐘預算中剩下的部分；ensure 之後，第二次讀取與它可能的寫入共用另一個 2 分鐘期限。三段合計最多 17 分鐘，小於工作排程的 20 分鐘執行上限、還留有餘裕。它不會讓機器醒著不睡，也不會改任何電源設定；做完就照機器自己的電源設定再睡回去。只有 WSL 機器能註冊與執行排程（macOS 與一般 Linux 說明後結束碼 `2`），`set`／`show`／`rm` 任何機器都能跑。

| 指令 | 做什麼 |
|---|---|
| `claudecat fleet wake-timer set <host> --days <mon-fri \| mon,wed,…> --from HH:MM --to HH:MM --every <minutes>` | 把一台主機的喚醒設定寫進 `claudecat_fleet_settings` 的 `wake_timer:<host>`（JSON 值）。`.` 是這台。四個選項都必要、沒有任何預設：`from` 必須早於 `to` 且不得早於 08:00（嚴格 `HH:MM`，一律 Asia/Taipei；再早的話起始邊界在 UTC 是前一天，Windows 如何據此評估 `DaysOfWeek` 無法證明是對的日子，故拒絕），`every` 至少 5、至多 `to-from` 的分鐘數，且必須整除窗長（例如 09:00-10:00 只能用能整除 60 的值，`every 40` 會被拒絕並點名最後一次啟動本會落在 09:40），這樣最後一次啟動正好在 `to`。 |
| `claudecat fleet wake-timer show [host] [--json]` | 列出全部主機的設定，或只看一台。讀不到的舊值會在 stderr 點名並視同未設定。 |
| `claudecat fleet wake-timer rm <host>` | 拿掉一台的設定；沒設定過是結束碼 `1`（和 `patrol notify rm` 一樣）。 |
| `claudecat fleet wake-timer install [--print]` | 在這台（WSL）上註冊一個 Windows 工作 `claudecat-wake-timer`：每週在選定的日子、`from` 時刻觸發，每 `every` 分鐘重複一次，持續到 `to` 再多一分鐘（所以最後一次正好在 `to`；持續到剛好 `to` 會漏掉那一次）；`WakeToRun` 開、電池上也允許啟動與不中斷、不重疊執行（`IgnoreNew`）、執行上限 20 分鐘、錯過不補跑（`StartWhenAvailable` 關）。以目前使用者、`Interactive`、`Limited` 執行，不提權——本機沒有管理員權限會拒絕註冊時，講明需要管理員、印出完整腳本並以結束碼 `3` 停手，claudecat 絕不自己要求提權。註冊前還會拒絕：Windows 時區不是 UTC+8 且無日光節約。動作是 `conhost.exe --headless wsl.exe -d <distro> -u <user> -e <claudecat 絕對路徑> fleet wake-timer round`；distro 與 user 只收純詞、路徑只收 `[A-Za-z0-9._/-]`。註冊後會把工作讀回來逐項比對（恰好一個觸發器與一個動作、觸發器啟用、每週一次、無結束時間、觸發時刻與日子、重複間隔與持續、喚醒旗標、電池旗標、防重疊、執行上限、principal 與動作），有差異就是錯誤並點名；讀不到的值也算差異，不會當成相符。接著說下次啟動時間，並印出作用中電源計畫市電與電池的「允許喚醒計時器」值；市電不是 `1` 時警告說明（`0` 不會被喚醒、`2` 多半不會）與手動更改的位置，claudecat 從不改電源設定；若 `claudecat-wsl-keepalive` 工作不在，警告說明沒有它這一輪自己的 `wsl.exe` 是唯一撐著 WSL 的東西、這一輪帶回來的 session 會跟著這一輪結束，並告訴用 `claudecat fleet wsl-keepalive install` 裝它（該工作在不在讀不到時警告說讀不到）；並說明從休眠喚醒取決於主機板韌體、本指令不驗證。`--print` 只印腳本全文，什麼都不做。重跑 `install` 會取代既有工作。 |
| `claudecat fleet wake-timer uninstall` | 移除該工作並讀回確認已消失；本來就不在就說一聲以 `0` 結束。權限不足時同 install 的處理。 |
| `claudecat fleet wake-timer status [--json]` | 只讀：工作在不在、啟用與否、下次與上次啟動及上次結果；與設定的差異（有差異就叫你跑 `install`）；上次喚醒（時間、什麼喚醒的、從睡眠還是休眠、睡自何時，依 Windows 事件的 `Data` 名稱讀，不看翻譯過的文字；排程工作的身分只從 `WakeSourceText` 裡沒被翻譯的那一段 `'NT TASK\<path>'` 取（恰好一個、無控制字元、有長度上限，句子的其餘部分一個字都不讀）：我們自己的工作整個比對後是 `claudecat 的排程`，別的工作是 `排程工作 <path>`，文字沒命名任何工作的計時器仍依 owner 顯示，`--json` 的 `last_wake.source`、存進 `claudecat_fleet_wake` 的紀錄與 `fleet` 行都是同一串；沒有事件只表示「系統紀錄裡沒有喚醒事件」；在自己的工作曾把這台喚醒過（存下來的紀錄裡有此一事，之後的紀錄洗不掉它；要算數，事件文字必須恰好點名本工作的路徑、且是從睡眠喚醒——這次即時讀到的事件也只在這個形狀下計入，休眠（來源字樣仍顯示自己的工作）與只靠 owner 的「計時器」都不算；存下來的紀錄缺 `own_task_wake_seen` 欄位或為 NULL 就是沒見過，不從來源字樣倒推）之前，喚醒行旁邊加「尚未實測睡眠喚醒」，`--json` 的 `own_task_wake_seen` 是這個事實（讀不到存下來的紀錄時是 `null`）；以及主要電源的睡眠逾時、休眠逾時、混合睡眠、允許喚醒計時器（市電與電池）、無人看管睡眠逾時（隱藏設定，`powercfg /query` 看不到、要 `/qh`；這裡以 GUID 讀，不靠它的文字）。另外讀有沒有人在 Windows 互動登入：看還在跑的 `explorer` 程序有沒有 `SessionId` 大於 0 的（不看 `Win32_LogonSession`——沒人登入時它的第 2 型 session 還在，Windows 自己的程式在用，那個讀法永遠說有人；別人的桌面也算有人登入，剛當掉的 `explorer` 會暫時算成沒人）；沒人登入時文字版明說「沒有人登入 Windows，不會自己醒來跑」（`--json` 的 `interactive_logged_on` 是 `false`），程序清單讀不到就是讀不到（文字版寫「讀不到」、`--json` 是 `null`），絕不當成沒人或有人。讀不到的一律寫「讀不到」（`--json` 是 `null`），絕不寫成 `0` 或關。結束碼：相符、或沒有設定也沒有工作 `0`；不符、有設定而沒安裝、有工作而沒有設定、或允許喚醒計時器（市電）不是 `1`（同 `install` 的警告）`3`；讀不到（包括允許喚醒計時器與互動登入讀不到）`1`。 |
| `claudecat fleet wake-timer round` | 排程實際跑的指令，分三段、各一個期限：ensure 之前，讀上次喚醒與下次啟動並記錄——兩次讀取、記錄與重試（網路還沒好時）共用 60 秒，每次呼叫只拿到剩下的時間，期限用完就不再開始，記錄也不會被自己的重試拖過期限；每一次寫入都在自己的執行緒上以剩餘時間為界（DNS 沒有期限可中斷，所以卡住的寫入到期限就放棄，當成一筆失敗的記錄），記錄失敗只在 stderr 一行（排程跑時同一行也先寫進 journal），絕不擋下 ensure。接著跑 `claudecat fleet ensure` 並等它（`3`／`4`／`5` 是要人看、不算失敗），用 15 分鐘預算中剩下的部分；逾時以 `1` 結束。ensure 之後（成功、失敗或逾時都一樣）再讀一次，並在有差異、第一次記錄失敗、或這期間系統時鐘被校正過（剛喚醒的 WSL 時鐘可能落後數小時，那筆會被當成舊的而不寫入）時補記一次，第二次讀取與這次寫入共用另一個 2 分鐘期限；三段合計最多 17 分鐘，小於工作排程的 20 分鐘執行上限。最後另用最多 60 秒檢查本機 SSH 監聽並通知看守人，總計最多 18 分鐘。有 systemd 時，它先把開頭一行 `started`、每一行與怎麼結束（成功是 `ensure ended without failure`，失敗帶結束碼）寫進 journal、再印到 stderr：`journalctl -t claudecat-wake-timer`（工作排程的「上次結果」不代表這一輪的結果）。 |

**WSL 的 ensure 執行方式**

- 有 systemd 時，排程仍透過 `systemd-run --user --wait --collect` 建立臨時 unit。若呼叫端沒有 `XDG_RUNTIME_DIR`，只為這次呼叫補上 `/run/user/<uid>`。逾時會終止客戶端，unit 本身有 15 分鐘的 `RuntimeMaxSec` 上限。使用者管理器無法連線時會報錯，不會改走直接執行。
- 沒有 systemd 時，排程直接執行同一支 claudecat 的 `fleet ensure`，逾時終止這次啟動的程序群組。不依賴開機 unit 或等待它的完成標記。排程和互動式 ensure 共用 `/dev/shm/claudecat-wsl-<uid>/claudecat/` 的鎖，即使 `XDG_RUNTIME_DIR` 未設或指到 `/mnt/wslg/runtime-dir` 也一樣。父目錄下的帳號專屬目錄必須由本人持有、權限 0700，連結或權限過寬都會拒絕。`--dry-run` 不建立目錄或鎖檔。
- WSL 發行版重啟時，核心可能仍在執行。無 systemd 的路徑以核心 boot ID 和 PID 1 啟動刻度辨認本次開機，首次執行 ensure 或睡眠後校時都不會重置本次開機的重試紀錄。

實機驗收可在未啟用 systemd 且可執行 Windows 程式的 WSL 上跑 `cargo test --locked --test fleet_cli_test systemdless_wsl_round_records_windows -- --ignored`。測試讀取 Windows 的喚醒資訊，用臨時 HOME、獨立 tmux socket 和記憶體資料庫執行一輪，使用該帳號的實際 ensure 鎖。它不修改 Windows 工作排程或電源設定。

**安全注意（從 ssh 進 WSL 起 Windows 程式的時候）**：從 ssh 進 WSL 的 session 起 Windows 程式，若這個 WSL 是由開機時以 S4U 登入跑起來的，該程式可能直接擁有完整的管理員權限、連 UAC 提示都沒有。把它視為管理員權限執行：任何會改系統設定的動作都要先檢查、先給人看過，不靠「會跳 UAC」當保護。本節的註冊腳本不提權，但它在這種 WSL 裡跑時仍要照管理員權限看待。

**喚醒後的 SSH 檢查**

- 每次 `wake-timer round` 跑完原流程後，從 `fleet hosts` 讀本機 SSH 埠（省略時為 22），查 Linux 的 IPv4、IPv6 TCP 監聽表。未監聽時把主機、UTC 時間、埠和 `sudo service ssh start` 提示傳給 `patrol notify`。讀取失敗只記錄錯誤，不更動 ensure 的結果。埠有人監聽不保證能登入。
- 巡檢機沿用 SSH 執行 ensure 或要求補報的結果。有排程設定且在檢查前 11 分鐘內有 round 紀錄的主機，連線退出 255 或逾時會通知看守人。這段時間涵蓋一次 10 分鐘巡檢及排程誤差，主機若提早睡回去仍可能觸發警告。遠端程式回傳其他結束碼表示 SSH 已連上。沒有巡檢、回報太舊或無法取得紀錄時，不會據此宣稱連線正常。
- 本機監聽與跨機登入各自通知故障和恢復。持續故障不重貼，第一次正常不貼。通知成功後才更新 `claudecat_fleet_settings` 的 `ssh_alert:listen:<host>` 或 `ssh_alert:patrol:<host>`，恢復後刪除該鍵。貼文失敗會在下次仍有相同狀態時重試，貼文成功但寫入失敗或並行巡檢可能重貼。未設定看守人時不貼文。檢查本身不執行 sudo，也不停止或重啟服務。

**選用的 SSH 自動復原**

`scripts/wsl-ssh-guard` 只供未啟用 systemd、使用 Ubuntu SysV ssh 服務的 WSL。部署 claudecat 不會安裝它。啟用後，即使是人工停掉 ssh 也會再啟動。維護前先由管理員建立 `/etc/claudecat-ssh-guard.disabled`，等守護程式退出再停服務。它每分鐘查詢服務狀態，只在服務已停止或留有失效 PID 檔時執行 `service ssh start`，不會重啟仍在執行的 sshd，也不會調整防火牆或登入設定。

由管理員審查後將腳本以 root 所有、0755 權限安裝為 `/usr/local/sbin/claudecat-ssh-guard`。在 `/etc/wsl.conf` 的 `[boot]` 設定保留原有開機指令並接續執行該絕對路徑，不要讓開機指令指向使用者可寫的檔案。移除停用檔並以 root 執行一次該程式可立即啟用。不需要免密碼 sudo。要撤回時先停用，再還原原有開機設定並移除安裝的副本。

**看上次與下次喚醒**：`claudecat fleet` 的表格上方、睡眠行旁邊會有一行，例如 `定時喚醒：<host> 上次 12/11 10:30（計時器）、下次 12/11 11:00`（時間以 Asia/Taipei 的月/日與時刻顯示）。還沒有紀錄就寫「尚無紀錄」；在我們自己的工作曾把該主機喚醒過（存下來的紀錄裡有此一事，之後別的喚醒的紀錄洗不掉它；要算數必須事件文字恰好點名本工作的路徑且是從睡眠喚醒，休眠與 owner 的「計時器」都不算）之前，該主機那段在喚醒文字旁邊加「尚未實測睡眠喚醒」——由本工作從睡眠喚醒這件事，還沒有被觀察到過（`--json` 的 `wake_timer.own_task_wake_seen` 是這個事實）；`next_at` 已過但還在一輪能記錄的時間內（17 分鐘）就寫「下次時間已到，等待回報」，超過就寫「下次時間已過，沒有回報」，不會把舊時間當下次。那一輪記錄到沒有人登入 Windows 時（`--json` 的 `wake_timer.interactive_logged_on` 是 `false`；讀不到是 `null`），該主機那段直接寫「沒有人登入 Windows，不會自己醒來跑」，不只顯示下次時間；登入狀態存的是那一輪讀到的值，讀不到就存 NULL 蓋過前一輪的 `false`，不會沿用舊值繼續說沒人登入。`--json` 時該主機列上多一個 `wake_timer` 欄位。巡檢在最後一步（同睡眠狀態變化貼給看守人的那條路，不另開一條）各說一次、說過就不再說（已告訴的排程喚醒另存 Turso 的 `claudecat_fleet_wake_told`，一台一列主機加種類、值與更新時間，兩個巡檢主機看同一份，接手的不重貼；不放進 `claudecat_fleet_sleep_told`：舊版巡檢會刪掉不在常開名單上的睡眠已告訴列，放那裡的排程列會被舊版忘掉而反覆重說，兩版輪流跑尤其如此——自己的表舊版從不點名，刪不到）：第一次由自己的排程喚醒時一則；在設定的日子、窗內的某次開始之後過了整整一個重複間隔仍沒有回報時一則（同一次靜默只說一次；最後一筆回報早於被說的那次開始減去 60 秒的寬限，就還在同一次靜默裡，從那裡起的回報才重新武裝——包括開始前 30 秒送出、遲到的那一筆，它本來就被算成那次開始的回報，所以下一次漏掉仍會再說一則），窗外的時刻不算；而且只看當天（Asia/Taipei 的今天）：前幾天的開始永遠不會在今天被算成漏掉，窗結束之後的同天仍算（最後一次開始要晚一個間隔才到期）。沒有任何主機有設定時，這一行、欄位都不出現，`fleet` 與以前完全一樣；這次讀取併入睡眠行既有的一次管線請求（欄位不預先確認：表已有欄位時就這一個請求；只有該表的查詢被拒絕說缺欄位時，才補該表的欄位並重送該表那一條一次）。睡眠、喚醒（和隨之讀到的睡眠或喚醒紀錄）的寫入也一樣先照原樣送：只有缺欄位的拒絕才補欄位並重送一次，那次被拒絕的寫入沒有寫進任何東西，所以重送不會重複寫；其他的拒絕就照原樣回報，不重送。巡檢開頭讀睡眠讀數、結尾那一步讀到的幾張表也是這條規則，所以表齊了的時候不多發任何請求。每張表各自看自己的結果：喚醒表讀不到時睡眠行照常顯示、只少喚醒行，睡眠表讀不到時喚醒行照常顯示、只少睡眠行，兩種情況都只在 stderr 寫一行點名讀不到的表，其餘照舊。`fleet pick`、STATE 與 stale 門檻都不變。

**它不做的事**：

- 工作做到一半機器又睡回去時，進行中的工作會被切斷；Windows 對無人看管的喚醒至少給 2 分鐘，長工作不是在這裡保證的。
- 從休眠（S4 而非睡眠 S3）喚醒取決於主機板韌體，本指令不驗證；若不會醒，把主要電源的休眠逾時拿掉、改只睡眠是一種方式，由人決定。
- 機器是關機（不是睡眠）時不會被喚醒。
- 不留機器醒著、不改電源設定、不自己要求提權、不貼留言板。

## Fleet keys：艦隊 ssh public key 分發

機器之間的 ssh 直連自己補齊：每台把自己的 public key 登記到 Turso，其他機器**在本機明確信任**之後才裝進自己的 `~/.ssh/authorized_keys`。新機器或離線過的機器上線後，不必再由人經 NUC 一台台 scp key。

| 指令 | 做什麼 |
|---|---|
| `claudecat fleet keys publish [--key PATH]` | 把本機 public key 登記為本機**唯一**的一把（表 `claudecat_fleet_keys`，主鍵 `host, fingerprint`）：預設 `~/.ssh/id_ed25519.pub`，沒有就依序 `id_ecdsa.pub`、`id_rsa.pub`。host 是本機名（同其他 fleet 指令）。寫入新的一列之後，刪掉本機在表上其他指紋的列（換 key 就是換掉） |
| `claudecat fleet keys [--json]` | 表上每把 key：`HOST`、`FINGERPRINT`（`SHA256:…`，與 `ssh-keygen -lf` 同格式）、`COMMENT`、`STATE`。STATE 是**本機**看到的：`self`（本機自己的）、`installed`（key 本體已在 authorized_keys，不論 options 與 comment）、`trusted`（已信任、還沒裝）、`untrusted`、`invalid`（指紋與 key 本身算出的不符、不是接受的型別、讀不出來；附原因，絕不使用）。`--json` 每列有 `host`、`fingerprint`、`key`、`comment`、`updated_at`、`state`；`invalid` 的列**只有** `host`、`fingerprint`、`state`、`reason`，不印 key 原文。任一欄（host、fingerprint、key、comment、updated_at，集中在一個函式檢查）含 `PRIVATE KEY` 字樣的列，表格與 JSON 都只說 `looks like a private key; hidden`，key、comment、updated_at 都不印。`installed` 的判斷用與 sync 相同的安全開檔（只讀、不加鎖）；authorized_keys 被拒（symlink、FIFO、不是本人的…）時列表照印，stderr 多一行 `fleet keys: warning: which keys are installed cannot be told: …`，這時沒有任何列判為 `installed` |
| `claudecat fleet keys trust <host> <fingerprint>` | 在本機信任那台的那把 key。指紋必須等於表上那把 key **實際算出**的指紋（只比對表上的指紋欄不算），否則拒絕（exit 1）。信任清單存在本機資料目錄的 `fleet-trusted-keys`（`~/.local/share/claudecat/`，0600，整檔原子寫入），**不放 Turso**；每筆記 host、指紋與 key 本體。trust、untrust 與 sync 對同目錄的 `fleet-trusted-keys.lock` 取 `flock` 排他鎖：trust／untrust 在鎖內讀—改—rename，sync 在鎖內讀信任清單並寫完 authorized_keys，所以 untrust 一返回，之後不會再有 sync 把那把 key 寫進去。鎖是有限等待（`LOCK_NB` 每 50 ms 重試）：手動的 `fleet keys trust／untrust／sync` 最多等 30 秒，`fleet ensure` 的 keys 步驟最多 5 秒；逾時回錯、什麼都不改（ensure 裡就是一行 warning，結束碼不變） |
| `claudecat fleet keys untrust <host> <fingerprint>` | 從信任清單移除；之後的 sync 不再加它。**不刪** authorized_keys 裡任何一行，而是印出要人手動刪的那一行。不連 Turso |
| `claudecat fleet keys sync [--dry-run]` | 把「表上有、本機已 trust（同 host、同指紋、同 key 本體）、authorized_keys 還沒有」的 key append 進 `~/.ssh/authorized_keys`，每把一行 `<type> <base64> claudecat-fleet:<host>`，並印出加了哪幾把。比對看 key 本體（type + base64），不看 comment 與 options。`--dry-run` 只說會加哪幾把，不寫。sync（含 dry run）規劃前一律先以安全開檔讀 authorized_keys，**用同一個 fd 的內容規劃**，沒有要加的也照樣檢查、不合格就報錯（exit 1）。信任清單是空的時候不連 Turso，也不碰 authorized_keys |

**流程**：

1. 每台跑一次 `claudecat fleet keys publish`（之後 `fleet ensure` 每次都會順手再登記一次）。
2. 在要放行的機器上，`claudecat fleet keys` 看表上的指紋，**和來源機器本機的 `ssh-keygen -lf ~/.ssh/id_ed25519.pub` 對照**（在來源機器上看，或經另一條你本來就信得過的管道，不要只看表），相符才 `claudecat fleet keys trust <host> <fingerprint>`。
3. `claudecat fleet keys sync`（Linux 上 `fleet ensure` 每次結束前也會跑；Mac 的 ensure 直接結束，所以 Mac 要手動跑 sync）。

**安全原則**：

- **表只負責分發，不自動授權。** 能寫 Turso 表的人改不了任何一台的 authorized_keys：沒有在那台本機以指紋 trust 過的 key，sync 不會加。trust 綁的是 host + 指紋 + key 本體；表上的 key 被換掉（同 host 新指紋），舊的 trust **不轉移**，sync 不加新的，並提示去比對新指紋再 trust。有人把表上的 key 換掉卻留著舊指紋，那列算出的指紋對不上，列為 `invalid`，trust 與 sync 都不用它。
- **信任清單的檔案**以 `O_NOFOLLOW` 開一次，對**同一個 fd** `fstat`：本人的、一般檔、mode 不給 group/other 任何權限（0600），再從該 fd 讀；它所在的目錄與其上每一層直到 `/` 都要合格（見下方「資料目錄的假設」），否則拒絕。claudecat 建的目錄一律 0700。
- **sync 只新增，永不刪除或改寫**任何既有的行（包括不是 claudecat 加的）。`~/.ssh` 不存在時以 0700 建；它是 symlink、不是本人的、或 group/other 可寫時拒絕。authorized_keys 以 `O_RDWR|O_APPEND|O_NOFOLLOW` 開**一次**（不存在時 `O_CREAT|O_EXCL` 0600，不先建再 chmod），`fstat` 確認是本人的一般檔，**從同一個 fd 讀**內容做去重與結尾換行判斷，再**用同一個 fd append**：開檔之後檔案被換掉，寫入的仍是當初開啟的那個檔；mode 不動。authorized_keys 是 symlink 或不是一般檔案時拒絕、什麼都不寫。同一把 key 已經在檔裡（例如帶 `command=` 限制的那行），不會再加一行不受限的。
- **只接受 public key**：`ssh-ed25519`、`ecdsa-sha2-nistp256/384/521`、`ssh-rsa`（至少 3072 bits）；key 內部的型別、曲線、長度都檢查。帶 options 前綴（`command=`、`from=`、`no-pty`…）的行、憑證、`sk-` key、多行、含控制字元的都拒絕。`publish` 只開檔名以 `.pub` 結尾的檔，`O_NOFOLLOW`（symlink 拒絕）、`fstat` 須是一般檔，**只讀第一行**（逐位元組讀到換行為止，最多 16 KiB），第一行不是合法 public key（例如 `-----BEGIN … PRIVATE KEY-----`）就拒絕、不再往下讀；錯誤訊息不引用檔案內容。**不讀取、不上傳、不印出 private key。**
- **刻意不做的事（遇到就拒絕，訊息會說原因與怎麼處理）**：
  - `~/.ssh` 是 symlink：claudecat 只寫真的 `~/.ssh` 目錄，不經 link 寫。改成真目錄（0700），或手動加那一行。
  - authorized_keys 是 symlink、FIFO 或其他非一般檔、不是本人的：不讀也不寫（列表照印，但看不出 `installed`）。
  - authorized_keys 唯讀：有要加的 key 時拒絕，**不改它的 mode**；`chmod u+w` 後再 sync，或手動加。沒有要加的就不算錯。
  - `~/.ssh` 不是本人的、或 group/other 可寫：拒絕。
  - 手動加的那一行格式是 `<type> <base64> claudecat-fleet:<host>`，key 用 `claudecat fleet keys --json` 的 `key` 欄。
- **資料目錄（信任清單與鎖）的假設**：路徑先 `canonicalize` 一次，再對每一層 `lstat` 檢查，一路查到 `/`：每一層必須是本人或 root 的（`$HOME` 以內只能是本人的），且 group/other 不可寫；唯一例外是 root 擁有、設了 sticky bit 的目錄（如 `/tmp`），條件是它的下一層屬於本人且他人不可寫。之後以**路徑**開檔，不是目錄 fd 相對操作（`openat`）。這安全的前提是：檢查通過時，路徑上每一層只有本人或 root 能改名或替換，所以檢查與開檔之間別人換不掉其中任何一層；root 不在防範之內。檢查之後本人自己改 mode 或搬目錄，不在防範之內。
- **`fleet ensure` 的這一步**：在 push 之後做 `publish` 與 `sync`（dry run 與 Mac 不做）。任一步失敗只在 stderr 印一行 `fleet ensure: warning: fleet keys: …`，**不改變 ensure 的結束碼**；加了哪幾把印在 stdout。

## 不再提供的東西

- **V2 導航地圖**（`scan`、`update`、`navigate`、`explore`、`track`、`cort-status`，與本機導覽統計
  `claudecat usage`、`memory usage`）：做出來過，也寫進過 agent 的指示檔，但 30 天內 agent 呼叫 0 次
  （當時的 `claudecat usage`），Claude Code 的 transcript 裡沒有任何一次呼叫；相關程式碼已隨 V3 移除
  （#5950）。最上層的這七個子命令（`scan`、`update`、`navigate`、`explore`、`track`、`cort-status`、
  `usage`）現在一律被拒絕（`unrecognized subcommand`，exit 2）。`claudecat memory usage` 不再由
  ClaudeCat 自己回答：它不是被拒絕，而是和其他 memory 子指令一樣原樣轉交給 cort。各機器上既有的 `usage.db`
  與 `projects/` 下的地圖檔是使用者資料，原樣留在原地：ClaudeCat 不再讀寫，也不會刪除。
  還留著舊指令的 skill 或指示檔，改掉即可。
- **用量上傳與每日稽核**（`claudecat telemetry`、`cort-audit`、`findings`、`doctor`、`CORT-AUDIT.md`）：
  改由 `cort measure` 負責；表格的歷史已匯入 cort 的量測資料庫（`cort measure import-audit`）。
  **升級前先清舊排程**：這些子命令已經不存在，還留著舊條目的機器在升級後會每天報 unknown
  subcommand。要清的是 crontab 裡呼叫 `claudecat cort-audit` 的 09:17 條目與跑每日分析的 09:29 條目，
  以及 `claudecat-telemetry-sync.timer`／`.service`（`systemctl --user disable --now` 後刪 unit 檔）。

## 授權

MIT

主機快照的 `checkouts` 是 `~/a`、`~/b`、`~/c` 下含 `.git` 的第一層目錄，排序後最多 500 筆；無法讀取時省略。

```sh
claudecat fleet hosts set i514400RTX4060Ti yanggf@100.93.98.4 --cap heavy
claudecat fleet pick --checkout ~/c/oec-bsr-revamp-tpm --cap heavy
```

`fleet hosts set <host> <ssh> [--cap NAME]...` 以指定 capability 完整取代該列，未指定則清空；名稱為小寫英數開頭，後接小寫英數或 `-`，最多 32 字元，不可重複。`fleet hosts` 的 CAPS 欄以逗號分隔，JSON 欄位為 `caps`。

### cort 版本與升級

`claudecat fleet tools --host . --json` 即時讀本機，省略 `--host .` 則看艦隊最近的快照。舊快照沒有 `tools.cort`。新版回報解析到的 cort 執行路徑、版本、Claude 與 Codex 各自的 SKILL.md SHA-256，以及 .cortexyoung-managed 簽名和雜湊是否符合。只讀現有檔案，不傳設定或技能內容。

```sh
target=$(git -C "$repo" rev-parse HEAD)
skill=$(git -C "$repo" show HEAD:skills/cort/SKILL.md | shasum -a 256 | cut -d' ' -f1)
claudecat fleet cort --target "$target" --skill "$skill"
# 逐台確認 status 與 gate。僅在授權的主機、本機可信且乾淨的 cortexyoung checkout 執行
claudecat status
claudecat gate check --kind build
claudecat fleet cort --target "$target" --skill "$skill" --apply "$repo"
```

清單來自 fleet 快照，應與 `fleet hosts` 對照，未報過快照的主機要另查。預期睡眠的舊快照列為 pending-asleep，等醒來再做同一目標。`fleet cort` 的 exit 0 表示無醒著的主機未通過：pending-asleep 不算失敗，不會讓 exit code 變非零（嚴格模式不在此版，沒有把 pending-asleep 計為未完成的開關）。只有明確指定 --apply 才會在本機透過 build gate 跑該 checkout 的 install.sh。既有安裝由 cort_upgrade 處理。已符合時省略安裝。cort 版本只顯示八碼，因此另外核對來源完整 SHA 和兩份 skill。以有核准網路的環境在專案內執行，最後用 cort question list --open 唯讀驗證（要連得到共用資料）。ProbeFailed 僅代表本次探測未通過。結果與時間會寫入本機資料目錄的 cort-rollout.json，並用 fleet push 同步。若推送中斷，可重新 fleet push。已載入舊 skill 的 session 於下次重新載入時生效，不自動重啟。

### 工單執行結束時自動回報

```sh
claudecat fleet coordinator items run --squad bsr --source aib:agent-portal-tpm \
  --ref "$item" --to NUC --author bsrgpu --stage "$revision 後端測試" --next "交總管複審" \
  -- claudecat gate run --kind test -- ./gradlew test
```

僅對已授權回報的開放工單使用。命令會在前景執行一次。請把 gate 放在雙橫線後，拒絕也能回報。階段、下一步、作者、工單編號及結束碼會送至指定看板，勿填敏感值。子命令參數和輸出不會自動上傳。會追加協調工單證據並讀回，保留原狀態與執行中被改過的下一步。已換人或已驗收時不追加。aib post --json 讀回相同內容才提供 id。任一回執失敗時，子命令成功則回 74，子命令失敗則保留其結束碼。先核對兩邊再單獨補回報，勿重跑工作。若工作程序連同本工具遭強制終止，須另查結果。這個命令不會替總管驗收。
