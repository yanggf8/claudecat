//! Rollout advice from the last push. No remote commands or gate admissions.
use crate::{fleet_cmd, fleet_sessions::rows_of, fleet_store::execute, gate};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    fs,
    path::Path,
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

const INTERVAL: Duration = Duration::from_millis(250);
const MAX_SAMPLE: Duration = Duration::from_secs(1);

#[derive(Clone, Copy)]
struct Counters {
    input: u64,
    output: u64,
}
fn counters(root: &Path) -> Option<Counters> {
    let vm = fs::read_to_string(root.join("vmstat")).ok()?;
    let read = |prefix| {
        vm.lines()
            .find_map(|line| line.strip_prefix(prefix))?
            .trim()
            .parse()
            .ok()
    };
    Some(Counters {
        input: read("pswpin ")?,
        output: read("pswpout ")?,
    })
}

#[derive(Debug, Serialize, Deserialize)]
struct Paging {
    sample_ms: u64,
    swap_in_kib_s: f64,
    swap_out_kib_s: f64,
    sustained: bool,
}

fn rates([a, b, c]: [Counters; 3], page_bytes: u64, elapsed: Duration) -> Option<Paging> {
    if elapsed < INTERVAL * 2 || elapsed > MAX_SAMPLE || page_bytes == 0 {
        return None;
    }
    let delta = |x: Counters, y: Counters| {
        Some((
            y.input.checked_sub(x.input)?,
            y.output.checked_sub(x.output)?,
        ))
    };
    let active = |d: (u64, u64)| d != (0, 0);
    let first = delta(a, b)?;
    let last = delta(b, c)?;
    let rate = |pages: u64| pages as f64 * page_bytes as f64 / 1024.0 / elapsed.as_secs_f64();
    Some(Paging {
        sample_ms: elapsed.as_millis().try_into().ok()?,
        swap_in_kib_s: rate(c.input - a.input),
        swap_out_kib_s: rate(c.output - a.output),
        sustained: active(first) && active(last),
    })
}

pub(crate) struct Sample {
    started: Instant,
    result: mpsc::Receiver<Paging>,
    total_mb: Option<u64>,
}
impl Sample {
    // Overlap both intervals with the usual fleet collection. A late or
    // incomplete sample never extends the collector's outer deadline.
    pub fn start() -> Option<Self> {
        if !cfg!(target_os = "linux") {
            return None;
        }
        let root = gate::proc_root();
        let mem = fs::read_to_string(root.join("meminfo")).ok()?;
        let total_mb = mem
            .lines()
            .find_map(|s| s.strip_prefix("SwapTotal:"))
            .and_then(|s| s.trim().strip_suffix("kB")?.trim().parse::<u64>().ok())
            .map(|k| k / 1024);
        let (tx, result) = mpsc::channel();
        let started = Instant::now();
        thread::Builder::new()
            .spawn(move || -> Option<()> {
                // SAFETY: sysconf takes no pointer and returns -1 on failure.
                let bytes = u64::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).ok()?;
                let a = counters(&root)?;
                let at = Instant::now();
                thread::sleep(INTERVAL);
                let b = counters(&root)?;
                thread::sleep(INTERVAL);
                let c = counters(&root)?;
                let paging = rates([a, b, c], bytes, at.elapsed())?;
                tx.send(paging).ok()
            })
            .ok()?;
        Some(Self {
            started,
            result,
            total_mb,
        })
    }
}

pub(crate) fn attach(status: &mut Value, sample: Option<Sample>, budget: Duration) {
    let (min_mb, cargo_mb, psi_limit) = gate::rollout_memory_limits();
    let total = sample.as_ref().and_then(|s| s.total_mb);
    let paging = sample.and_then(|s| {
        s.result
            .recv_timeout(budget.min(MAX_SAMPLE.saturating_sub(s.started.elapsed())))
            .ok()
    });
    status["rollout"] = serde_json::json!({
        "swap_total_mb":total,"paging":paging,"min_mb":min_mb,"cargo_mb":cargo_mb,"psi_limit":psi_limit
    });
}

#[derive(Default, Serialize)]
pub(crate) struct Report {
    age_secs: Option<u64>,
    mem_available_mb: Option<u64>,
    mem_headroom_mb: Option<u64>,
    psi_some_avg10: Option<f64>,
    swap_used_mb: Option<u64>,
    swap_total_mb: Option<u64>,
    paging: Option<Paging>,
    reasons: Vec<&'static str>,
    advice: &'static str,
}
impl Report {
    pub fn unknown() -> Self {
        Self {
            advice: "unknown",
            ..Self::default()
        }
    }
    fn read(st: &Value, age: u64, limit: u64) -> Self {
        let mut r = Self {
            age_secs: Some(age),
            ..Self::unknown()
        };
        if age > limit {
            r.reasons.push("stale");
            return r;
        }
        let meta = &st["rollout"];
        r.mem_available_mb = st["mem_available_mb"].as_u64();
        r.mem_headroom_mb = st["capacity"]["mem_headroom_mb"]
            .as_u64()
            .filter(|&n| r.mem_available_mb.is_some_and(|a| n <= a));
        r.psi_some_avg10 = st["mem_pressure_some_avg10"]
            .as_f64()
            .filter(|v| (0.0..=100.0).contains(v));
        r.swap_used_mb = st["swap_used_mb"].as_u64();
        r.swap_total_mb = meta["swap_total_mb"].as_u64();
        r.paging = serde_json::from_value::<Paging>(meta["paging"].clone())
            .ok()
            .filter(|p| {
                (500..=1000).contains(&p.sample_ms)
                    && p.swap_in_kib_s >= 0.0
                    && p.swap_out_kib_s >= 0.0
            });
        let min = meta["min_mb"].as_u64();
        let cargo = meta["cargo_mb"].as_u64();
        let psi = meta["psi_limit"].as_f64();
        if r.mem_available_mb.zip(min).is_some_and(|(n, l)| n < l) {
            r.reasons.push("low-available");
        }
        if r.mem_headroom_mb.zip(cargo).is_some_and(|(n, l)| n < l) {
            r.reasons.push("low-headroom");
        }
        if r.psi_some_avg10.zip(psi).is_some_and(|(n, l)| n > l) {
            r.reasons.push("high-psi");
        }
        if r.paging.as_ref().is_some_and(|p| p.sustained) {
            r.reasons.push("paging-both-intervals");
        }
        if !r.reasons.is_empty() {
            r.advice = "wait-or-check-compatible-binary";
        } else if min.is_some()
            && cargo.is_some()
            && psi.is_some()
            && r.mem_headroom_mb.is_some()
            && r.psi_some_avg10.is_some()
            && r.paging.is_some()
        {
            r.advice = "native-candidate";
        }
        r
    }
    pub fn text(&self) -> String {
        let n = |v: Option<u64>| v.map_or_else(|| "?".to_owned(), |x| x.to_string());
        let psi = self
            .psi_some_avg10
            .map_or_else(|| "?".to_owned(), |x| format!("{x:.2}"));
        let paging = self.paging.as_ref().map_or_else(
            || "?/?KiB/s sample=?".to_owned(),
            |p| {
                format!(
                    "{:.1}/{:.1}KiB/s sample={}ms",
                    p.swap_in_kib_s, p.swap_out_kib_s, p.sample_ms
                )
            },
        );
        format!("age={}s available={}MiB headroom={}MiB psi_some_avg10={psi} swap={}/{}MiB in/out={paging} {} {}",
            n(self.age_secs),n(self.mem_available_mb),n(self.mem_headroom_mb),n(self.swap_used_mb),n(self.swap_total_mb),
            self.advice,self.reasons.join(",")).trim_end().to_owned()
    }
}

pub(crate) fn reports() -> Result<BTreeMap<String, Report>, String> {
    use crate::fleet_settings::{parse_report_stale_min, DEFAULT_REPORT_STALE_MIN};
    use crate::fleet_view::parse_rfc3339_utc;
    fleet_cmd::with_store("rollout resources", |store| {
        let limit = store
            .pipeline(vec![execute(
                "SELECT value FROM claudecat_fleet_settings WHERE key='report_stale_min'",
            )])
            .ok()
            .and_then(|v| {
                parse_report_stale_min(rows_of(v.first()?).first()?[0]["value"].as_str()?)
            })
            .unwrap_or(DEFAULT_REPORT_STALE_MIN)
            .saturating_mul(60);
        let results = store.pipeline(vec![crate::fleet_store::select_request()])?;
        let now = gate::unix_now();
        Ok(rows_of(&results[0])
            .iter()
            .filter_map(|row| {
                let host = row[0]["value"].as_str()?;
                let updated = parse_rfc3339_utc(row[1]["value"].as_str()?)?;
                let snap: Value = serde_json::from_str(row[2]["value"].as_str()?).ok()?;
                if snap["host"] != host {
                    return None;
                }
                let captured = parse_rfc3339_utc(snap["collected_at"].as_str()?)?;
                let age = now.checked_sub(updated)?.max(now.checked_sub(captured)?);
                Some((host.to_owned(), Report::read(&snap["status"], age, limit)))
            })
            .collect())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn measured_time_and_page_size_with_two_independent_intervals() {
        let point = |input, output| Counters { input, output };
        let a = point(10, 20);
        let b = point(12, 20);
        let c = point(12, 23);
        let half = Duration::from_millis(500);
        let p = rates([a, b, c], 16384, half).unwrap();
        assert_eq!((p.swap_in_kib_s, p.swap_out_kib_s), (64.0, 96.0));
        assert!(p.sustained);
        let burst = rates([a, a, c], 4096, Duration::from_secs(1)).unwrap();
        assert_eq!(burst.swap_in_kib_s, 8.0);
        assert!(!burst.sustained);
        for bad in [[b, a, c], [a, c, b], [c, b, c]] {
            assert!(rates(bad, 4096, half).is_none());
        }
        for elapsed in [Duration::ZERO, Duration::from_secs(2)] {
            assert!(rates([a, b, c], 4096, elapsed).is_none());
        }
        let temp = tempfile::tempdir().unwrap();
        fs::write(temp.path().join("vmstat"), "pswpin 100\n").unwrap();
        assert!(counters(temp.path()).is_none());
    }

    #[test]
    fn high_swap_alone_is_not_a_reason_to_avoid_building() {
        let mut st = json!({
            "mem_available_mb":20000, "swap_used_mb":8191, "mem_pressure_some_avg10":0.0,
            "capacity":{"mem_headroom_mb":17000},
            "rollout":{"min_mb":1536,"cargo_mb":2048,"psi_limit":10.0,"swap_total_mb":8192,
                "paging":{"sample_ms":501,"swap_in_kib_s":0.0,"swap_out_kib_s":0.0,"sustained":false}}
        });
        let preview = |s: &Value| Report::read(s, 10, 60);
        assert_eq!(preview(&st).advice, "native-candidate");
        let stale = Report::read(&st, 61, 60);
        assert_eq!(stale.advice, "unknown");
        assert!(stale.mem_available_mb.is_none() && stale.paging.is_none());
        st["capacity"]["mem_headroom_mb"] = json!(1700);
        st["mem_pressure_some_avg10"] = json!(10.1);
        st["rollout"]["paging"] =
            json!({"sample_ms":500,"swap_in_kib_s":100.0,"swap_out_kib_s":100.0,"sustained":true});
        let stressed = preview(&st);
        assert_eq!(
            stressed.reasons,
            ["low-headroom", "high-psi", "paging-both-intervals"]
        );
        assert_eq!(stressed.advice, "wait-or-check-compatible-binary");
        st["mem_available_mb"] = json!(1000);
        assert!(preview(&st).reasons.contains(&"low-available"));
        st["rollout"] = Value::Null;
        assert_eq!(preview(&st).advice, "unknown");
        assert!(preview(&st).paging.is_none());
    }
}
