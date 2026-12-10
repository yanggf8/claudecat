//! 主機名探測：`/etc/hostname`（Linux 慣例）優先；macOS 沒有這個檔，退回 `hostname` 指令。
use std::time::Duration;

/// `hostname` 指令在收集（`fleet::collect_inner`）裡的上限：它不在時讀 `/etc/hostname` 就夠了，
/// 這支指令只在 macOS（或 Linux 上該檔缺失時）跑，本來就是毫秒級的回答。收集有期限的呼叫端
/// （`fleet push` 經 `collect_within`）和沒有期限的（`collect`）都用這一秒，它是 `fleet push`
/// 總和裡的那一項（見 `fleet_cmd`）。
pub(crate) const HOSTNAME_BUDGET: Duration = Duration::from_secs(1);
/// `resolve_host()` 自己的上限，給沒有期限的呼叫端（ensure、patrol、keys、pick）：這些路徑
/// 以前跑這支指令是沒上限的，一秒對一台忙碌的機器太短——慢的回答會變成 None，呼叫端會把
/// 「說不上來」當成「這台機器不存在」。五秒是給載入中的機器足夠的餘裕，又不會讓一個掛住的
/// `hostname` 拖住這些呼叫端太久。
pub(crate) const RESOLVE_HOST_BUDGET: Duration = Duration::from_secs(5);

/// host 名：`/etc/hostname`（Linux 慣例）優先；macOS 沒有這個檔，退回 `hostname` 指令。
/// 兩條路都拿不到才回 None——一條永遠 ✗ 的檢查在 Mac 上等於把這台機器永遠記成 unknown。
pub fn resolve_host() -> Option<String> {
    resolve_host_within(RESOLVE_HOST_BUDGET)
}

/// `resolve_host`，但 `hostname` 指令至多跑 `left`：逾時就殺掉它（`run_bounded`，自己一個
/// process group），回 None——說不上來，不是猜一個名字。`left` 由呼叫端定：收集裡是
/// `HOSTNAME_BUDGET` 往下收到期限所剩的時間（`fleet::CollectBudget`），沒有期限的呼叫端經
/// `resolve_host` 拿到的是 `RESOLVE_HOST_BUDGET`。讀檔那條路不跑任何子程序，不受 `left` 影響；
/// `left` 為零時不再起指令。
pub fn resolve_host_within(left: Duration) -> Option<String> {
    if let Ok(h) = std::fs::read_to_string("/etc/hostname") {
        let h = h.trim();
        if !h.is_empty() {
            return Some(h.to_string());
        }
    }
    if left.is_zero() {
        return None;
    }
    match crate::fleet_tmux::run_bounded("hostname", &[], left) {
        crate::fleet_tmux::BoundedOutcome::Ran(status, out) if status.success() => {
            let h = out.trim();
            (!h.is_empty()).then(|| h.to_string())
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_host_has_its_own_bound_above_collects() {
        // 沒有期限的呼叫端用五秒：以前這支指令沒上限，一秒是收集裡期限總和的一項，不能搬來用。
        assert_eq!(RESOLVE_HOST_BUDGET, Duration::from_secs(5));
        assert_eq!(HOSTNAME_BUDGET, Duration::from_secs(1));
        assert!(RESOLVE_HOST_BUDGET > HOSTNAME_BUDGET);
    }
}
