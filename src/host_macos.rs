//! macOS 的主機讀數：macOS 沒有 `/proc`，gate 原本讀 `loadavg`、`meminfo`、`/proc/<pid>/…` 的地方
//! 在這裡改用系統呼叫（`host_processor_info`、getloadavg、sysctl、libproc）。負載在這裡不看 loadavg，
//! 看 CPU tick 算出的忙碌核心數（見 `gate_cpu_busy`）。只在「真的沒有 proc 樹」時使用——
//! 測試用 `CLAUDECAT_PROC_ROOT` 指到的假 proc 目錄照舊走檔案，所以 Linux 與 fixture 行為不變。
//! fleet 的 session 掃描（`fleet::scan_sessions_native`）也從這裡讀程序，而且一律讀本機的程序，
//! 不看 `CLAUDECAT_PROC_ROOT`——Linux 的 `fleet::collect` 掃的也是真的 `/proc`。

use std::collections::BTreeMap;
use std::ffi::{c_void, CStr};
use std::io;
use std::mem::{size_of, MaybeUninit};
use std::path::Path;

/// proc 根目錄根本不存在（macOS 的 `/proc`）才改走系統呼叫；存在的目錄（測試 fixture）照舊讀檔，
/// fixture 少了某個檔就照 Linux 的規則處理（讀不到 ⇒ gate 擋下），不偷偷換成讀這台機器。
pub fn native(root: &Path) -> bool {
    !root.exists()
}

pub fn uid() -> u32 {
    // SAFETY: getuid 不會失敗、沒有參數。
    unsafe { libc::getuid() }
}

fn sysctl_raw<T: Copy>(name: &CStr) -> Option<T> {
    let mut value = MaybeUninit::<T>::uninit();
    let mut len = size_of::<T>();
    // SAFETY: 緩衝區大小就是 T；核心寫入的長度不等於 T 就丟掉結果。
    let rc = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            value.as_mut_ptr().cast::<c_void>(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    (rc == 0 && len == size_of::<T>()).then(|| unsafe { value.assume_init() })
}

pub fn cpus() -> Option<usize> {
    sysctl_raw::<i32>(c"hw.logicalcpu")
        .or_else(|| sysctl_raw::<i32>(c"hw.ncpu"))
        .and_then(|n| usize::try_from(n).ok())
        .filter(|n| *n > 0)
}

pub fn mem_total_mb() -> Option<u64> {
    sysctl_raw::<u64>(c"hw.memsize").map(|b| b / 1024 / 1024)
}

/// 負載數字與它的來源。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Load {
    /// 進入 gate 判斷的數字，也就是 `load_1m`。
    pub figure: f64,
    /// getloadavg 的 1 分鐘值，原始數字。
    pub loadavg_1m: f64,
    /// `figure` 是哪一種（見 `gate_cpu_busy::load_figure`）：`cpu_busy_ewma60` 是忙碌核心數的一分鐘指數平均；
    /// `loadavg_saturated` 是 loadavg——九成以上的 CPU 忙碌，而它比忙碌核心數大。
    /// None 表示讀不到 CPU tick，`figure` 就是 `loadavg_1m`，跟沒有這個功能時一樣。
    pub source: Option<&'static str>,
}

extern "C" {
    /// libSystem 的 `mach_port_deallocate`。libc crate 沒有它：0.2.55 起 mach 相關的都標成
    /// 「改用 `mach2` crate」，這裡不為了一個函式加依賴，自己宣告。
    fn mach_port_deallocate(
        task: libc::mach_port_t,
        name: libc::mach_port_t,
    ) -> libc::kern_return_t;
}

/// (負載、已用 swap MB、可用記憶體 MB)。
/// 可用記憶體取 `kern.memorystatus_level`（核心估的「可用」百分比，`memory_pressure` 印的
/// 「System-wide memory free percentage」就是它）乘上實體記憶體——它把可回收的 inactive／purgeable
/// 頁算進去，語意最接近 Linux 的 MemAvailable；只算 free 頁會把 macOS 正常的檔案快取當成不足。
///
/// 負載：macOS 的 load average 遠高於機器真的要的 CPU——8 核的 Mac 幾乎閒置（CPU 約 90% idle、
/// 忙碌 0.5–0.9 核）時，1 分鐘值也有 3.2–3.7（2026-12-02 實測），照它擋會在機器很閒時拒絕工作。
/// 所以給了 gate 目錄（`state_dir`，狀態檔放那裡）又讀得到 CPU tick 時，負載改用「忙碌核心數」的
/// 一分鐘指數平均（見 `gate_cpu_busy`）。忙碌核心數不會超過 CPU 數，所以九成以上忙碌時改取它與 loadavg
/// 的較大者（見 `gate_cpu_busy::load_figure`）；`Load::source` 說最後是哪一種。讀不到 tick 或沒有目錄，
/// 就還是 loadavg，跟沒有這個功能時一樣。
pub fn metrics(state_dir: Option<&Path>) -> io::Result<(Load, u64, u64)> {
    use crate::gate_cpu_busy::{measure, now_ms, FRESH_SAMPLE};
    let mut loads = [0f64; 3];
    // SAFETY: 陣列長 3，正好是要的筆數。
    if unsafe { libc::getloadavg(loads.as_mut_ptr(), 3) } < 1 {
        return Err(io::Error::other("missing load average"));
    }
    let swap = sysctl_raw::<libc::xsw_usage>(c"vm.swapusage")
        .map(|s| s.xsu_used / 1024 / 1024)
        .ok_or_else(|| io::Error::other("missing vm.swapusage"))?;
    let total = mem_total_mb().ok_or_else(|| io::Error::other("missing hw.memsize"))?;
    let level = sysctl_raw::<i32>(c"kern.memorystatus_level")
        .and_then(|n| u64::try_from(n).ok())
        .filter(|n| *n <= 100)
        .ok_or_else(|| io::Error::other("missing kern.memorystatus_level"))?;
    // 忙碌核心數的平滑值，和那台機器的 CPU 數。狀態兩分鐘沒更新就重新取樣（見 `gate_cpu_busy`）。
    let busy = state_dir.and_then(|dir| {
        let cpus = cpus()?;
        #[allow(clippy::cast_precision_loss)]
        let cores = cpus as f64;
        measure(
            dir,
            now_ms(),
            cpus,
            || cpu_ticks().map(|(busy, all)| crate::gate_cpu_busy::Ticks { busy, total: all }),
            FRESH_SAMPLE,
        )
        .map(|busy| (busy, cores))
    });
    let load = load_of(busy, loads[0]);
    Ok((load, swap, total * level / 100))
}

/// 這一次讀數的負載：`busy` 是讀到的忙碌核心數平滑值與那台機器的 CPU 數（讀不到 ⇒ None），`loadavg_1m` 是
/// getloadavg 的 1 分鐘值。數字依 `gate_cpu_busy::load_figure` 的規則而來，來源說它是哪一種；讀不到忙碌核心數，
/// 就還是 loadavg，跟沒有這個功能時一樣。
fn load_of(busy: Option<(f64, f64)>, loadavg_1m: f64) -> Load {
    let Some((busy, cpus)) = busy else {
        return Load {
            figure: loadavg_1m,
            loadavg_1m,
            source: None,
        };
    };
    let figure = crate::gate_cpu_busy::load_figure(busy, loadavg_1m, cpus);
    Load {
        figure: figure.load_1m,
        loadavg_1m,
        source: Some(figure.source),
    }
}

/// 全部 CPU 的 tick 計數（忙碌、全部），取 `host_processor_info(PROCESSOR_CPU_LOAD_INFO)`：忙碌＝user＋system＋nice，
/// 全部＝忙碌＋idle，各 CPU 加總。跟 `top` 算 %CPU 的是同一組計數，每顆 CPU 每秒 100 tick——閒置時記在 idle，忙碌時
/// 記在另外三格。拿不到 ⇒ None。
///
/// 不用 `host_statistics(HOST_CPU_LOAD_INFO)`：數字一樣，但 XNU 的 `rate_limit_host_statistics`（osfmk/kern/host.c）
/// 只對 Apple 平台簽署的執行檔即時回答，別的一律限流：同一種 flavor 每個一秒的視窗隨機只給 2–10 次新答案，
/// 其餘回上一份真實答案的複本，額度由整台機器的程序共用——同一秒裡別的協力廠商程序也在問，現場取樣的兩次
/// 就可能都是複本。2026-12-03 在 macOS 27.2.1 實測（協力廠商執行檔）：隔 2 ms 讀 2000 次，98% 讀到同一份；
/// 隔 100 ms 讀 300 次，47–61% 是舊的；隔 500 ms 讀近 100 次，有 1 次讀到同一份。
/// 前後兩次讀到同一份，會被當成「一個 tick 都沒過」，現場取樣就失敗，那一次只能退回 loadavg。
/// `host_processor_info` 沒有這個限制（隔 2 ms 讀 2000 次 94% 是新的，隔 5 ms 讀 200 次、隔 500 ms 讀 118 次
/// 全都不同），數字與它相同；它回的陣列是核心配置的，每顆 CPU 四格、共 `count` 個 `natural_t`，要用
/// `vm_deallocate` 還。
///
/// 回傳 u32 而不是 u64：核心的計數就是 32 位元、會回繞（8 顆每秒 800 tick，2³² 個約 62 天一圈），差值要在
/// u32 上用 `wrapping_sub` 算才對（見 `gate_cpu_busy`），先轉成 u64 就錯了。
pub fn cpu_ticks() -> Option<(u32, u32)> {
    // SAFETY: mach_host_self 每次都拿一個 send right，用完要還給核心，不然每讀一次漏一個 port。
    #[allow(deprecated)]
    let host = unsafe { libc::mach_host_self() };
    let mut cpus: libc::natural_t = 0;
    let mut ticks: libc::processor_info_array_t = std::ptr::null_mut();
    let mut count: libc::mach_msg_type_number_t = 0;
    // SAFETY: host 是上面剛拿到的 send right；核心自己配置一塊記憶體放計數，把 CPU 數、它的位址、長度寫回後三個參數。
    let rc = unsafe {
        libc::host_processor_info(
            host,
            libc::PROCESSOR_CPU_LOAD_INFO,
            &mut cpus,
            &mut ticks,
            &mut count,
        )
    };
    // 成敗都先釋放 port，再看結果：釋放失敗無計可施，也不影響這次的讀數。
    // SAFETY: mach_task_self 是自己程序的 task port；host 是上面剛拿到的 send right。
    #[allow(deprecated)]
    let _ = unsafe { mach_port_deallocate(libc::mach_task_self(), host) };
    if rc != libc::KERN_SUCCESS {
        return None;
    }
    let read = sum_cpu_ticks(ticks, cpus, count);
    // 核心配置的那塊記憶體，內容對不對都要還。
    if let Some(bytes) = usize::try_from(count)
        .ok()
        .and_then(|n| n.checked_mul(size_of::<libc::natural_t>()))
    {
        // SAFETY: ticks 與 count 是 host_processor_info 剛給的，這塊只還這一次；mach_task_self 是自己程序的 task port。
        #[allow(deprecated)]
        let _ = unsafe { libc::vm_deallocate(libc::mach_task_self(), ticks as usize, bytes) };
    }
    read
}

/// 把 `host_processor_info` 回的陣列加總成（忙碌、全部）：每顆 CPU 四格，依次是 user、system、idle、nice。
/// 陣列的形狀不對 ⇒ None。
fn sum_cpu_ticks(
    ticks: libc::processor_info_array_t,
    cpus: libc::natural_t,
    count: libc::mach_msg_type_number_t,
) -> Option<(u32, u32)> {
    // 每顆 CPU 四格，順序同 cpu_state_t。
    const _: () = assert!(
        libc::CPU_STATE_USER == 0
            && libc::CPU_STATE_SYSTEM == 1
            && libc::CPU_STATE_IDLE == 2
            && libc::CPU_STATE_NICE == 3
            && libc::CPU_STATE_MAX == 4
    );
    const STATES: usize = 4;
    if ticks.is_null() || cpus == 0 {
        return None;
    }
    let count = usize::try_from(count).ok()?;
    if usize::try_from(cpus).ok()?.checked_mul(STATES)? != count {
        return None;
    }
    // SAFETY: 核心回成功，而且在 ticks 寫了 count 個 natural_t；格式上是 integer_t，位元寬度、對齊都一樣。
    let ticks = unsafe { std::slice::from_raw_parts(ticks.cast::<libc::natural_t>(), count) };
    let mut sum = [0u32; STATES];
    // 上面查過 count 是整數個四格的一組，所以沒有剩餘。
    for cpu in ticks.as_chunks::<STATES>().0 {
        for (slot, &ticks) in sum.iter_mut().zip(cpu) {
            *slot = slot.wrapping_add(ticks);
        }
    }
    let [user, system, idle, nice] = sum;
    let busy = user.wrapping_add(system).wrapping_add(nice);
    Some((busy, busy.wrapping_add(idle)))
}

/// 一個程序的基本資料；拿不到（已結束、權限不足）就是 None。
pub struct Proc {
    pub uid: u32,
    pub ppid: u32,
    pub name: String,
    /// 程序開始時間（秒＋微秒），用來辨認 pid 有沒有被重用。
    pub start: u64,
}

fn c_chars(buf: &[libc::c_char]) -> String {
    let bytes: Vec<u8> = buf
        .iter()
        .take_while(|c| **c != 0)
        .map(|c| *c as u8)
        .collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

fn pidinfo<T>(pid: u32, flavor: libc::c_int) -> Option<T> {
    let pid = libc::c_int::try_from(pid).ok()?;
    let mut value = MaybeUninit::<T>::uninit();
    let size = libc::c_int::try_from(size_of::<T>()).ok()?;
    // SAFETY: 緩衝區大小就是 T；回傳的位元組數不等於 T 視為失敗。
    let n =
        unsafe { libc::proc_pidinfo(pid, flavor, 0, value.as_mut_ptr().cast::<c_void>(), size) };
    (n == size).then(|| unsafe { value.assume_init() })
}

pub fn proc_info(pid: u32) -> Option<Proc> {
    let bsd: libc::proc_bsdinfo = pidinfo(pid, libc::PROC_PIDTBSDINFO)?;
    // pbi_name 是 2×MAXCOMLEN，較長；空的才退回 pbi_comm（同 Linux comm 的 15 字截斷）。
    let name = Some(c_chars(&bsd.pbi_name))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| c_chars(&bsd.pbi_comm));
    Some(Proc {
        uid: bsd.pbi_uid,
        ppid: bsd.pbi_ppid,
        name,
        start: bsd
            .pbi_start_tvsec
            .saturating_mul(1_000_000)
            .saturating_add(bsd.pbi_start_tvusec),
    })
}

pub fn all_pids() -> Vec<u32> {
    all_pids_whole().0
}

/// 全部 pid 與它讀沒讀全：第一次問數量、第二次把清單寫進多留了 64 格的緩衝；第二次填滿了整塊緩衝，
/// 程式可能在第一次之後多出來、被截在外面，加上自己都不在清單裡的，都不算讀全。`false` 只說「名單
/// 可能少了程序」，不說少了哪一個。
pub fn all_pids_whole() -> (Vec<u32>, bool) {
    // SAFETY: 先用空緩衝問數量，再配置多一點空間；回傳值是實際寫入的 pid 數。
    let n = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    if n <= 0 {
        return (Vec::new(), false);
    }
    let cap = usize::try_from(n).unwrap_or(0) + 64;
    let mut buf = vec![0 as libc::pid_t; cap];
    let bytes = libc::c_int::try_from(cap * size_of::<libc::pid_t>()).unwrap_or(libc::c_int::MAX);
    let got = unsafe { libc::proc_listallpids(buf.as_mut_ptr().cast::<c_void>(), bytes) };
    let got = usize::try_from(got).unwrap_or(0);
    buf.truncate(got.min(cap));
    let pids: Vec<u32> = buf
        .into_iter()
        .filter_map(|p| u32::try_from(p).ok())
        .filter(|p| *p > 0)
        .collect();
    let whole = pid_list_whole(got >= cap, &pids, std::process::id());
    (pids, whole)
}

/// 一份 pid 清單讀沒讀全：緩衝沒被填滿，而且自己的 pid 還在裡面。
fn pid_list_whole(filled: bool, pids: &[u32], self_pid: u32) -> bool {
    !filled && pids.contains(&self_pid)
}

/// 程序的執行檔路徑（`proc_pidpath`：核心依 vnode 組出的真實路徑，符號連結已解析）；
/// 已結束或權限不足 ⇒ None。
pub fn exe_path(pid: u32) -> Option<String> {
    let pid = libc::c_int::try_from(pid).ok()?;
    let mut buf = [0 as libc::c_char; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    let bytes = libc::c_uint::try_from(size_of_val(&buf)).ok()?;
    // SAFETY: 緩衝區有 PROC_PIDPATHINFO_MAXSIZE 大；回傳值是寫入的位元組數（含結尾 NUL），0 才是失敗。
    let n = unsafe { libc::proc_pidpath(pid, buf.as_mut_ptr().cast::<c_void>(), bytes) };
    (n > 0).then(|| c_chars(&buf)).filter(|s| !s.is_empty())
}

/// 父 pid。用 `PROC_PIDT_SHORTBSDINFO`：`proc_info` 的 `PROC_PIDTBSDINFO` 讀不到別的使用者的程序
/// （EPERM），終端機的 `login` 就是 root 的，鏈會斷在那裡；短版不限使用者。已結束 ⇒ None。
fn parent_pid(pid: u32) -> Option<u32> {
    let short: libc::proc_bsdshortinfo = pidinfo(pid, libc::PROC_PIDT_SHORTBSDINFO)?;
    Some(short.pbsi_ppid)
}

/// pid → 父 pid，全機的程序都有（同 Linux 逐欄讀 `/proc/<pid>/stat` 的 ppid）；已結束的不列。
pub fn ppid_map() -> BTreeMap<u32, u32> {
    ppid_map_whole().0
}

/// `ppid_map` 與它讀沒讀全：pid 清單讀全了（`all_pids_whole`）、而自己的 pid 也讀得到自己的父 pid，
/// 才算讀全；清單少了程序、或自己的那一列讀不到，沿著父 pid 的鏈就走不到底。
pub fn ppid_map_whole() -> (BTreeMap<u32, u32>, bool) {
    let (pids, listed_whole) = all_pids_whole();
    let map: BTreeMap<u32, u32> = pids
        .into_iter()
        .filter_map(|pid| Some((pid, parent_pid(pid)?)))
        .collect();
    let whole = listed_whole && map.contains_key(&std::process::id());
    (map, whole)
}

/// 工作目錄；別人的程序或已結束 ⇒ None。
pub fn cwd(pid: u32) -> Option<String> {
    let info: libc::proc_vnodepathinfo = pidinfo(pid, libc::PROC_PIDVNODEPATHINFO)?;
    let flat: Vec<libc::c_char> = info.pvi_cdir.vip_path.iter().flatten().copied().collect();
    Some(c_chars(&flat)).filter(|s| !s.is_empty())
}

/// argv 與環境變數（KERN_PROCARGS2：argc、exec 路徑、argv、environ，皆以 NUL 分隔）。
/// 只有自己的程序讀得到環境；讀不到 ⇒ None。
pub fn args_env(pid: u32) -> Option<(Vec<String>, Vec<u8>)> {
    let mut argmax: libc::c_int = 0;
    let mut len = size_of::<libc::c_int>();
    let mut mib = [libc::CTL_KERN, libc::KERN_ARGMAX];
    // SAFETY: mib 兩項、輸出是一個 c_int。
    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            2,
            (&raw mut argmax).cast::<c_void>(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 || argmax <= 0 {
        return None;
    }
    let mut buf = vec![0u8; usize::try_from(argmax).ok()?];
    let mut size = buf.len();
    let mut mib = [
        libc::CTL_KERN,
        libc::KERN_PROCARGS2,
        libc::c_int::try_from(pid).ok()?,
    ];
    // SAFETY: 緩衝區長度 size，核心回寫實際長度。
    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            buf.as_mut_ptr().cast::<c_void>(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 || size < size_of::<libc::c_int>() {
        return None;
    }
    buf.truncate(size);
    parse_procargs(&buf)
}

/// KERN_PROCARGS2 的版面：argc（4 位元組）、exec 路徑、補齊用的 NUL、argv、environ。
/// 不信任長度：任何一段短少都回 None，不切片越界（核心回的長度不足時 gate 不能崩）。
fn parse_procargs(buf: &[u8]) -> Option<(Vec<String>, Vec<u8>)> {
    let argc = usize::try_from(i32::from_ne_bytes(buf.get(..4)?.try_into().ok()?)).ok()?;
    let mut rest = buf.get(4..)?;
    // 跳過 exec 路徑與它後面補齊用的 NUL。
    let skip = rest.iter().position(|b| *b == 0)?;
    rest = &rest[skip..];
    let start = rest.iter().position(|b| *b != 0)?;
    rest = &rest[start..];
    let mut parts = rest.split(|b| *b == 0);
    let argv: Vec<String> = parts
        .by_ref()
        .take(argc)
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect();
    let env: Vec<u8> = parts
        .take_while(|s| !s.is_empty())
        .flat_map(|s| s.iter().copied().chain([0]))
        .collect();
    Some((argv, env))
}

/// 一個程序的一次 CPU／RSS 取樣。
pub struct TaskSample {
    /// 使用者＋系統 CPU 時間，單位 10ms tick。
    pub ticks: u64,
    /// 常駐記憶體，單位 kB。
    pub rss_kb: u64,
    /// 程序開始時間（秒＋微秒），同 `Proc::start`。
    pub start: u64,
}

/// mach absolute time 換成奈秒：一秒有 `hw.tbfrequency` 格。
/// 核心給的程序 CPU 時間是 mach absolute time，不是標頭檔寫的奈秒：Apple Silicon 的 timebase 是
/// 24MHz（一格 125/3 ns），Intel 才是 1GHz。直接當奈秒，Apple Silicon 上會少算 41.7 倍。
fn abs_time_ns(ticks: u64) -> Option<u64> {
    let hz = sysctl_raw::<u64>(c"hw.tbfrequency").filter(|hz| *hz > 0)?;
    u64::try_from(u128::from(ticks) * 1_000_000_000 / u128::from(hz)).ok()
}

/// 程序的 CPU 時間與 RSS：CPU 取 `PROC_PIDTASKINFO` 的 user＋system，換成 10ms tick（＝Linux 100Hz，
/// 和 `/proc/<pid>/stat` 同單位）；RSS 取 `pti_resident_size` 換成 kB，同 `/proc/<pid>/status` 的
/// VmRSS。開始時間那一個 flavor 沒有，另取 `proc_info`。
/// 別人的程序或已結束的（還沒被收的殭屍也算）⇒ None，同 `proc_info`。
pub fn task_sample(pid: u32) -> Option<TaskSample> {
    let task: libc::proc_taskinfo = pidinfo(pid, libc::PROC_PIDTASKINFO)?;
    let start = proc_info(pid)?.start;
    let ns = abs_time_ns(task.pti_total_user.checked_add(task.pti_total_system)?)?;
    Some(TaskSample {
        ticks: ns / 10_000_000,
        rss_kb: task.pti_resident_size / 1024,
        start,
    })
}

/// (使用者＋系統 CPU 時間，單位 10ms＝Linux 100Hz tick；程序開始時間)，即 `task_sample` 的 CPU 部分。
/// 換成 tick 是為了和 Linux 的 `/proc/<pid>/stat` 同單位，`compiling` 只比前後是否增加。
pub fn cpu_sample(pid: u32) -> Option<(u64, u64)> {
    let sample = task_sample(pid)?;
    Some((sample.ticks, sample.start))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn procargs_short_or_malformed_buffers_are_none_not_panics() {
        for buf in [
            &b""[..],
            &b"\x01"[..],
            &b"\x01\x00\x00"[..],
            &b"\x01\x00\x00\x00"[..],
            &b"\x01\x00\x00\x00/bin/x"[..],
        ] {
            assert!(parse_procargs(buf).is_none(), "{buf:?}");
        }
    }

    #[test]
    fn procargs_layout() {
        let mut buf = 2i32.to_ne_bytes().to_vec();
        buf.extend_from_slice(b"/bin/node\0\0\0node\0app.mjs\0PATH=/bin\0HOME=/h\0\0junk");
        let (argv, env) = parse_procargs(&buf).expect("parsed");
        assert_eq!(argv, ["node", "app.mjs"]);
        assert_eq!(env, b"PATH=/bin\0HOME=/h\0");
    }

    #[test]
    fn reads_this_machine() {
        let (load, _swap, avail) = metrics(None).expect("metrics");
        assert!(load.figure >= 0.0);
        let total = mem_total_mb().expect("memsize");
        assert!(avail <= total && total > 0);
        assert!(cpus().expect("cpus") > 0);
    }

    // cpu_ticks 讀得到，而且兩次讀取之間只增不減。計數是 u32、會回繞，所以不比大小，比差值。
    #[test]
    fn cpu_ticks_increase() {
        let (busy, total) = cpu_ticks().expect("cpu ticks");
        std::thread::sleep(std::time::Duration::from_millis(60));
        let (busy_after, total_after) = cpu_ticks().expect("cpu ticks again");
        let passed = total_after.wrapping_sub(total);
        assert!(passed > 0, "total {total} -> {total_after}");
        assert!(
            busy_after.wrapping_sub(busy) <= passed,
            "busy {busy} -> {busy_after}"
        );
    }

    // 每次讀取都要是新的。XNU 對非 Apple 平台簽署的執行檔限流 `host_statistics`：同一種 flavor 每個一秒的視窗只給
    // 2–10 次新答案，其餘回上一份真實答案的複本（`rate_limit_host_statistics`），額度由整台機器的所有程序共用。
    // 兩次讀取隔 5 ms：每顆 CPU 每秒約 100 個 tick，幾乎每次都讀到新的（實測 200 次有 199 次）；被限流的話一秒只動幾次。
    #[test]
    fn cpu_ticks_are_new_at_every_reading_not_a_copy_the_kernel_repeats() {
        const READS: usize = 100;
        let mut moved = 0;
        let mut previous = cpu_ticks().expect("cpu ticks");
        for _ in 0..READS {
            std::thread::sleep(std::time::Duration::from_millis(5));
            let ticks = cpu_ticks().expect("cpu ticks again");
            moved += usize::from(ticks != previous);
            previous = ticks;
        }
        assert!(
            moved * 4 > READS,
            "{moved} of {READS} readings showed new ticks: the kernel is repeating an answer"
        );
    }

    // 有 gate 目錄放狀態，負載就由忙碌核心數而來：機器接近滿載（九成 CPU 忙碌）時，是它與 loadavg 的較大者。
    // 沒有目錄，就還是 loadavg。
    #[test]
    fn load_is_busy_cores_with_a_state_dir_and_the_load_average_without() {
        let (load, _swap, _avail) = metrics(None).expect("metrics");
        assert_eq!(load.source, None, "{load:?}");
        assert_eq!(load.figure, load.loadavg_1m);
        let dir = tempfile::tempdir().expect("tempdir");
        let (load, _swap, _avail) = metrics(Some(dir.path())).expect("metrics");
        let cpus = cpus().expect("cpus") as f64;
        // 狀態檔留的是忙碌核心數；進入判斷的數字由它和 loadavg 依規則而來。
        let state =
            std::fs::read_to_string(dir.path().join("cpu-busy.json")).expect("cpu-busy.json");
        let state: serde_json::Value = serde_json::from_str(&state).expect("the state file parses");
        let busy = state["ewma"].as_f64().expect("ewma");
        assert!((0.0..=cpus).contains(&busy), "{busy} on {cpus} cpus");
        // 狀態檔的數字是 serde_json 剖析的，沒開 `float_roundtrip` 時可能差 1 ulp，所以比到 1e-9。
        let same = |a: f64, b: f64| (a - b).abs() < 1e-9;
        if busy >= 0.9 * cpus && load.loadavg_1m > busy {
            assert_eq!(
                load.source,
                Some(crate::gate_cpu_busy::SOURCE_SATURATED),
                "{load:?}"
            );
            assert!(same(load.figure, load.loadavg_1m), "{load:?}");
        } else {
            assert_eq!(load.source, Some(crate::gate_cpu_busy::SOURCE), "{load:?}");
            assert!(same(load.figure, busy), "{load:?}");
        }
    }

    // `metrics` 把讀到的忙碌核心數交給規則（`gate_cpu_busy::load_figure`）：進入判斷的數字與來源照規則而來，
    // loadavg 一律是原始值；讀不到忙碌核心數就沒有來源，數字是 loadavg。這條是確定的，不靠機器此刻有多忙——
    // 上面那條只讀這台機器，機器不忙時走不到取 loadavg 的那一支。
    #[test]
    fn the_load_of_a_reading_follows_the_rule_whatever_the_machine_is_doing() {
        use crate::gate_cpu_busy::{SOURCE, SOURCE_SATURATED};
        // 九成未滿：是忙碌核心數，loadavg 再高也一樣。
        assert_eq!(
            load_of(Some((1.5, 8.0)), 3.9),
            Load {
                figure: 1.5,
                loadavg_1m: 3.9,
                source: Some(SOURCE)
            }
        );
        // 九成以上，loadavg 較大：數字是 loadavg，來源也這麼說。
        assert_eq!(
            load_of(Some((7.3, 8.0)), 9.5),
            Load {
                figure: 9.5,
                loadavg_1m: 9.5,
                source: Some(SOURCE_SATURATED)
            }
        );
        // 九成以上，loadavg 較小：還是忙碌核心數。
        assert_eq!(
            load_of(Some((7.9, 8.0)), 2.0),
            Load {
                figure: 7.9,
                loadavg_1m: 2.0,
                source: Some(SOURCE)
            }
        );
        // 讀不到忙碌核心數：loadavg，跟沒有這個功能時一樣。
        assert_eq!(
            load_of(None, 3.9),
            Load {
                figure: 3.9,
                loadavg_1m: 3.9,
                source: None
            }
        );
    }

    #[test]
    fn sees_own_process() {
        let me = std::process::id();
        assert!(all_pids().contains(&me));
        let p = proc_info(me).expect("own bsdinfo");
        assert_eq!(p.uid, uid());
        let (argv, env) = args_env(me).expect("own procargs");
        assert!(!argv.is_empty());
        assert!(
            env.windows(5).any(|w| w == b"PATH="),
            "own environment readable"
        );
        assert_eq!(
            cwd(me).as_deref(),
            std::env::current_dir()
                .ok()
                .and_then(|p| p.to_str().map(str::to_owned))
                .as_deref()
        );
        assert!(cpu_sample(me).is_some());
    }

    #[test]
    fn exe_path_is_the_file_this_process_ran() {
        let expected = std::env::current_exe()
            .ok()
            .and_then(|p| std::fs::canonicalize(p).ok())
            .map(|p| p.to_string_lossy().into_owned());
        assert_eq!(exe_path(std::process::id()), expected);
    }

    // 一份 pid 清單讀全了沒：緩衝填滿了、或自己不在裡面，都還差幾格的餘裕、差一個自己，都不算讀全。
    #[test]
    fn a_pid_list_is_whole_only_unfilled_and_holding_this_process() {
        assert!(pid_list_whole(false, &[10, 42, 99], 42));
        assert!(!pid_list_whole(true, &[10, 42, 99], 42), "填滿整塊的清單");
        assert!(!pid_list_whole(false, &[10, 99], 42), "自己不在的清單");
        assert!(!pid_list_whole(false, &[], 42));
        // 在這台機器上真的讀：清單裡有自己，而且名單讀全了。
        let (pids, whole) = all_pids_whole();
        assert!(pids.contains(&std::process::id()), "自己不在 pid 清單裡");
        assert!(whole, "緩衝填滿了");
        let (map, whole) = ppid_map_whole();
        assert!(map.contains_key(&std::process::id()), "自己的父 pid 讀不到");
        assert!(whole, "父 pid 名單讀不全");
    }

    #[test]
    fn ppid_map_tells_this_process_its_parent() {
        // SAFETY: getppid 不會失敗、沒有參數。
        let ppid = unsafe { libc::getppid() };
        assert_eq!(ppid_map().get(&std::process::id()), Some(&(ppid as u32)));
        // pid 1 是 root 的：別的使用者的程序也讀得到父 pid，鏈才走得過 root 的 `login`
        assert_eq!(ppid_map().get(&1), Some(&0));
    }

    // `task_sample` 與 `cpu_sample` 同源：自己的程序 RSS 大於 0，開始時間與 CPU tick 單位一致。
    // tick 在兩次取樣之間只增不減，所以夾在不等式裡比，不比相等。
    #[test]
    fn task_sample_of_own_process_agrees_with_cpu_sample() {
        let me = std::process::id();
        let (before, start) = cpu_sample(me).expect("own cpu_sample");
        let sample = task_sample(me).expect("own task_sample");
        let (after, _) = cpu_sample(me).expect("own cpu_sample again");
        assert!(sample.rss_kb > 0, "rss_kb {}", sample.rss_kb);
        assert_eq!(sample.start, start);
        assert!(
            before <= sample.ticks && sample.ticks <= after,
            "ticks {before} {} {after}",
            sample.ticks
        );
    }

    /// 這一條執行緒已經用掉的 CPU 時間（奈秒）。
    fn thread_cpu_ns() -> u128 {
        let mut ts = MaybeUninit::<libc::timespec>::uninit();
        // SAFETY: 緩衝區大小就是 timespec；回傳 0 才成功，也才讀它。
        let rc = unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, ts.as_mut_ptr()) };
        let ts = (rc == 0)
            .then(|| unsafe { ts.assume_init() })
            .expect("thread cpu clock");
        (ts.tv_sec as i128 * 1_000_000_000 + ts.tv_nsec as i128) as u128
    }

    // tick 真的是 10ms：自己的程序用滿 0.2 秒 CPU 之後，tick 數要跟 getrusage(RUSAGE_SELF) 對得上。
    // 上面那條只比 `task_sample` 跟 `cpu_sample`，同源，單位錯了兩個一起錯；這條跟核心的 rusage 比。
    // 核心給的是 mach absolute time（Apple Silicon 一格 125/3 ns），當奈秒直接除只會剩 1/41.7。
    #[test]
    fn task_sample_counts_ten_millisecond_ticks() {
        // 轉到這條執行緒自己用滿 0.2 秒 CPU 為止，機器再忙也燒得到。
        std::thread::spawn(|| {
            let until = thread_cpu_ns() + 200_000_000;
            let mut x = 0u64;
            while thread_cpu_ns() < until {
                x = x.wrapping_add(1);
            }
            x
        })
        .join()
        .unwrap();
        let me = std::process::id();
        let before = task_sample(me).expect("own task_sample").ticks;
        let mut own = MaybeUninit::<libc::rusage>::uninit();
        // SAFETY: rusage 是整數結構；回傳 0 才成功，也才讀它。
        let rc = unsafe { libc::getrusage(libc::RUSAGE_SELF, own.as_mut_ptr()) };
        let own = (rc == 0)
            .then(|| unsafe { own.assume_init() })
            .expect("getrusage");
        let secs = |t: libc::timeval| t.tv_sec as f64 + t.tv_usec as f64 / 1e6;
        let own_ticks = (secs(own.ru_utime) + secs(own.ru_stime)) * 100.0;
        let (after, _) = cpu_sample(me).expect("own cpu_sample");
        assert!(before >= 19, "0.2 s of CPU: {before} ticks");
        assert!(
            own_ticks >= before as f64 - 1.0 && own_ticks <= after as f64 + 1.0,
            "getrusage {own_ticks:.1} vs task_sample {before}..{after} ticks"
        );
    }
}
