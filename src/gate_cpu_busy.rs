//! The load figure the gate judges by on macOS: busy cores, averaged over a minute. The load
//! average there sits far above the demand for CPU -- 3 to 4 on an 8-core machine that is 90%
//! idle (2026-12-02) -- and judging by it denies work to an idle machine. Linux reads
//! `/proc/loadavg` and is not in this at all.
//!
//! A reading cannot see a minute, so each one leaves its counters and its figure in the gate
//! directory (`cpu-busy.json`) and the next smooths the interval between them in -- unless the
//! two are more than two minutes apart, when the gap says nothing about the minute behind the
//! reading and the figure starts over from a fresh sample.
//!
//! Busy cores never exceed the CPUs, so by that figure alone a machine is never past a load of
//! one per CPU. From nine CPUs in ten busy the figure is therefore the larger of the busy cores
//! and the load average ([`load_figure`]).
//!
//! Everything here is plain arithmetic and files: only the reading of the counters is macOS's
//! (see `host_macos::cpu_ticks`).

use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// What the status document names as the source of `load_1m` when the figure is the busy cores.
pub const SOURCE: &str = "cpu_busy_ewma60";
/// The same when the figure is the load average: from [`SATURATED_SHARE`] of the CPUs busy,
/// where that is the larger of the two.
pub const SOURCE_SATURATED: &str = "loadavg_saturated";
const STATE_FILE: &str = "cpu-busy.json";
/// How far apart the two readings of a fresh sample are.
pub const FRESH_SAMPLE: Duration = Duration::from_millis(500);
/// An interval shorter than this says nothing yet.
const MIN_INTERVAL_MS: u64 = 1_000;
/// The oldest state that still makes an interval with a reading: two minutes. Readings come
/// whenever the gate is called, and a gap is averaged whole: ten minutes without one, idle but
/// for half a minute on all eight cores at the end, read as 0.4 busy cores where the machine is
/// on all eight now. Past this the reading takes a fresh sample, and the figure starts over
/// from what it shows.
const STALE_MS: u64 = 120_000;
/// The time constant of the average: that of a 1-minute load average.
const PERIOD_MS: f64 = 60_000.0;
/// From this share of the CPUs busy, the figure is the larger of the busy cores and the load
/// average (`load_figure`).
pub const SATURATED_SHARE: f64 = 0.9;
/// Ticks a second the kernel counts on a CPU, whatever it is doing: idle ticks on an idle one,
/// user or system ticks on a busy one. Measured on an 8-core Mac: 800 a second over all eight,
/// at any load.
const TICKS_PER_CPU_S: f64 = 100.0;
/// How many times `TICKS_PER_CPU_S` an interval may show before it is not an interval.
const ABSURD: f64 = 100.0;
/// A state is a few dozen bytes; a file with more than this is not one.
const STATE_MAX_BYTES: u64 = 512;

/// The CPU tick counters of one reading, as the kernel keeps them: 32 bits, so they wrap around.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ticks {
    /// Ticks every CPU spent running something: user, system and nice together.
    pub busy: u32,
    /// Those and the idle ticks together.
    pub total: u32,
}

/// What one reading leaves for the next: when it was, the counters then, and the figure as of
/// then. This is what the state file holds.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
struct CpuState {
    ts_ms: u64,
    busy: u32,
    total: u32,
    ewma: f64,
}

/// What a reading comes to.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Decision {
    /// There is no usable interval: the caller reads the counters again `FRESH_SAMPLE` later,
    /// and the figure starts at what those two readings show.
    Sample,
    /// Too short an interval to mean anything: the figure stays, and so does the state.
    Unchanged(f64),
    /// A new figure, and the state the next reading smooths from.
    Smoothed(CpuState),
}

/// What a reading of `ticks` at `now_ms` comes to on the state the last reading left.
///
/// With no state, or none that makes an interval with this reading, the figure has to start
/// over. Less than `MIN_INTERVAL_MS` after the state, nothing is measured and nothing is
/// written. In between, and no further than `STALE_MS`, the interval shows how many cores were
/// busy, and the figure moves that far in exact exponential fashion, as far as the interval is
/// long.
fn busy_cores_update(prev: Option<CpuState>, now_ms: u64, ticks: Ticks, cpus: f64) -> Decision {
    let Some(prev) = prev else {
        return Decision::Sample;
    };
    // Whatever the file said, the figure carried over is a number of busy cores.
    let carried = prev.ewma.clamp(0.0, cpus);
    let Some(elapsed_ms) = elapsed_ms(prev.ts_ms, now_ms) else {
        return Decision::Sample;
    };
    if elapsed_ms < MIN_INTERVAL_MS {
        return Decision::Unchanged(carried);
    }
    let from = Ticks {
        busy: prev.busy,
        total: prev.total,
    };
    match interval_busy_cores(from, ticks, elapsed_ms, cpus) {
        Some(v) => Decision::Smoothed(CpuState {
            ts_ms: now_ms,
            busy: ticks.busy,
            total: ticks.total,
            ewma: smooth(carried, v, elapsed_ms),
        }),
        None => Decision::Sample,
    }
}

/// The milliseconds from the stamp of a state to a reading, if the two make an interval: no
/// further apart than `STALE_MS`. A state stamped a little ahead was written just before the
/// clock was set back: nothing has passed since, and it is still the latest there is unless it
/// is further ahead than a state may be old.
fn elapsed_ms(then_ms: u64, now_ms: u64) -> Option<u64> {
    if now_ms >= then_ms {
        return (now_ms - then_ms <= STALE_MS).then_some(now_ms - then_ms);
    }
    (then_ms - now_ms < STALE_MS).then_some(0)
}

/// The busy cores over the `elapsed_ms` between two readings: the share of the ticks that were
/// busy, counted over all the CPUs. None when the two readings make no interval: no tick
/// passed; more passed than the CPUs could have counted, as after the counters were reset (the
/// difference then reads as nearly 2³²); or more were busy than passed at all.
#[allow(clippy::cast_precision_loss)]
fn interval_busy_cores(from: Ticks, to: Ticks, elapsed_ms: u64, cpus: f64) -> Option<f64> {
    // The counters are 32 bits and wrap around, so the difference has to be taken as u32
    // arithmetic: that is right across a wrap, and widening the counters first would not be.
    let total = u64::from(to.total.wrapping_sub(from.total));
    let busy = u64::from(to.busy.wrapping_sub(from.busy));
    if total == 0 || busy > total {
        return None;
    }
    // Differences of 32-bit counters and minutes of time: both exact as f64. A short interval
    // is judged by what it shows, not by its length: the bound is never under a second's worth.
    let seconds = ((elapsed_ms as f64) / 1_000.0).max(1.0);
    let most = seconds * cpus * TICKS_PER_CPU_S * ABSURD;
    if total as f64 > most {
        return None;
    }
    Some(busy as f64 / total as f64 * cpus)
}

/// The figure after `elapsed_ms` of a signal that held `v` the whole time: the exact exponential
/// average, which takes such a step e^(−elapsed / `PERIOD_MS`) of the way.
#[allow(clippy::cast_precision_loss)]
fn smooth(prev: f64, v: f64, elapsed_ms: u64) -> f64 {
    v + (prev - v) * f64::exp(-(elapsed_ms as f64) / PERIOD_MS)
}

/// A fresh sample: what two readings `elapsed_ms` apart show, and the state the second of them
/// leaves, stamped `second_at_ms`.
fn sample(
    first: Ticks,
    second: Ticks,
    elapsed_ms: u64,
    second_at_ms: u64,
    cpus: f64,
) -> Option<(f64, CpuState)> {
    let ewma = interval_busy_cores(first, second, elapsed_ms, cpus)?;
    Some((
        ewma,
        CpuState {
            ts_ms: second_at_ms,
            busy: second.busy,
            total: second.total,
            ewma,
        },
    ))
}

impl CpuState {
    /// The state `path` holds: none when there is no file, or what it holds is not a state.
    /// Through no symlink, and nothing longer than a state: only `write` ever makes one, and
    /// anything else at that name is not to be read.
    fn read(path: &Path) -> Option<Self> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)
            .ok()?;
        let mut text = Vec::new();
        file.take(STATE_MAX_BYTES + 1).read_to_end(&mut text).ok()?;
        if text.len() as u64 > STATE_MAX_BYTES {
            return None;
        }
        serde_json::from_slice(&text).ok()
    }

    /// Whole or not at all: into a new temporary file of this reading's own, then renamed over
    /// the state file. Readings racing each other each have their temporary file, and whichever
    /// renames last is the one the next reading finds.
    fn write(self, path: &Path) -> io::Result<()> {
        let temporary = path.with_extension(format!("{}.tmp", std::process::id()));
        // A new file, which is to say through no symlink and over nobody's file.
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temporary)?;
        let written = serde_json::to_vec(&self)
            .map_err(io::Error::from)
            .and_then(|data| file.write_all(&data));
        match written {
            Ok(()) => fs::rename(&temporary, path),
            Err(e) => {
                let _ = fs::remove_file(&temporary);
                Err(e)
            }
        }
    }
}

/// The busy cores of a reading at `now_ms` on a machine with `cpus` CPUs, whose counters `read`
/// gives (none when they cannot be read), with the state kept in `dir`. None when there is no
/// figure to give. A reading that has to start over reads the counters twice, `pause` apart.
///
/// Leaving the state is done on a best effort: one that cannot be left costs the next reading
/// its sample, and nothing else.
pub fn measure(
    dir: &Path,
    now_ms: u64,
    cpus: usize,
    mut read: impl FnMut() -> Option<Ticks>,
    pause: Duration,
) -> Option<f64> {
    let path = dir.join(STATE_FILE);
    #[allow(clippy::cast_precision_loss)]
    let cpus = cpus as f64;
    let first = read()?;
    let state = match busy_cores_update(CpuState::read(&path), now_ms, first, cpus) {
        Decision::Unchanged(figure) => return Some(figure),
        Decision::Smoothed(state) => state,
        Decision::Sample => {
            thread::sleep(pause);
            let pause_ms = u64::try_from(pause.as_millis()).unwrap_or(u64::MAX);
            sample(
                first,
                read()?,
                pause_ms,
                now_ms.saturating_add(pause_ms),
                cpus,
            )?
            .1
        }
    };
    let _ = state.write(&path);
    Some(state.ewma)
}

/// What a reading gives the gate as its load figure, and which of two numbers it is.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Figure {
    /// The figure: `load_1m` to the gate and to the status document.
    pub load_1m: f64,
    /// [`SOURCE`] when that is the smoothed busy cores, [`SOURCE_SATURATED`] when it is the
    /// load average.
    pub source: &'static str,
}

/// The load figure of a reading: the busy cores as smoothed to `busy_ewma`, on `cpus` CPUs whose
/// 1-minute load average is `loadavg_1m`.
///
/// Below [`SATURATED_SHARE`] of the CPUs busy the figure is the busy cores, whatever the load
/// average says: on macOS that sits far above the demand for CPU, which is the reason for this
/// whole module. From there on it is the larger of the two, because the busy cores never exceed
/// the CPUs: by them alone no machine could ever be past a load of one per CPU, and work that
/// asks for none of them would never be denied, a saturated machine or not. The load average is
/// taken only where it is the larger: a saturated machine whose load average is below its busy
/// cores keeps the figure it had.
#[must_use]
pub fn load_figure(busy_ewma: f64, loadavg_1m: f64, cpus: f64) -> Figure {
    let from_load_average = busy_ewma >= SATURATED_SHARE * cpus && loadavg_1m > busy_ewma;
    Figure {
        load_1m: if from_load_average {
            loadavg_1m
        } else {
            busy_ewma
        },
        source: if from_load_average {
            SOURCE_SATURATED
        } else {
            SOURCE
        },
    }
}

/// The system clock in milliseconds since the epoch: what states are stamped with. The wall
/// clock, not a monotonic one, because a state outlives the reading that wrote it.
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |passed| {
            u64::try_from(passed.as_millis()).unwrap_or(u64::MAX)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Some instant, in ms since the epoch.
    const NOW: u64 = 1_700_000_000_000;
    const CPUS: f64 = 8.0;
    /// A reading of the counters.
    const TICKS: Ticks = Ticks {
        busy: 30_000,
        total: 120_000,
    };

    /// The state of a reading `ago_ms` before `NOW` that left `ewma`, on the counters of `TICKS`.
    fn state(ago_ms: u64, ewma: f64) -> CpuState {
        CpuState {
            ts_ms: NOW - ago_ms,
            busy: TICKS.busy,
            total: TICKS.total,
            ewma,
        }
    }

    /// `from` after `ms` more, with `cores` of the CPUs busy meanwhile: the kernel counts 100
    /// ticks a second on each. A fraction of a core is so many ticks fewer.
    fn advanced(from: Ticks, ms: u64, cores: f64) -> Ticks {
        let ticks = |cores: f64| u32::try_from((ms as f64 * cores / 10.0) as u64).expect("fits");
        Ticks {
            busy: from.busy.wrapping_add(ticks(cores)),
            total: from.total.wrapping_add(ticks(CPUS)),
        }
    }

    fn after(ms: u64, cores: f64) -> Ticks {
        advanced(TICKS, ms, cores)
    }

    /// The figure of a decision and the state it leaves; anything else is a failure.
    fn smoothed(decision: Decision) -> (f64, CpuState) {
        match decision {
            Decision::Smoothed(state) => (state.ewma, state),
            other => panic!("not a new figure: {other:?}"),
        }
    }

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9
    }

    /// `measure` on `dir` at `now_ms`, the counters coming from `reads` in turn and from nowhere
    /// once they are used up: the figure, and how many readings it took. A sample's two readings
    /// are taken back to back, with nothing between them.
    fn measured(dir: &Path, now_ms: u64, reads: &[Option<Ticks>]) -> (Option<f64>, usize) {
        let mut reads = reads.iter().copied().flatten();
        let mut taken = 0;
        let figure = measure(
            dir,
            now_ms,
            CPUS as usize,
            || {
                taken += 1;
                reads.next()
            },
            Duration::ZERO,
        );
        (figure, taken)
    }

    fn tempdir() -> tempfile::TempDir {
        tempfile::tempdir().expect("tempdir")
    }

    /// The clock the state files are stamped with: milliseconds since the epoch, as the system
    /// clock counts them.
    #[test]
    fn now_is_the_system_clock_in_milliseconds() {
        let millis = |t: SystemTime| {
            u64::try_from(t.duration_since(UNIX_EPOCH).unwrap().as_millis()).unwrap()
        };
        let before = millis(SystemTime::now());
        let now = now_ms();
        let after = millis(SystemTime::now());
        assert!(before <= now && now <= after, "{before} {now} {after}");
    }

    #[test]
    fn without_a_state_the_figure_needs_a_fresh_sample() {
        assert_eq!(busy_cores_update(None, NOW, TICKS, CPUS), Decision::Sample);
    }

    /// 999 ms: the counters moved and the machine looks four times as busy, and none of it counts
    /// yet. A second is the shortest interval that does.
    #[test]
    fn an_interval_shorter_than_a_second_leaves_the_figure_and_the_state_alone() {
        let decision = busy_cores_update(Some(state(999, 1.5)), NOW, after(999, 7.0), CPUS);
        assert_eq!(decision, Decision::Unchanged(1.5));
        let decision = busy_cores_update(Some(state(1_000, 1.5)), NOW, after(1_000, 7.0), CPUS);
        assert!(matches!(decision, Decision::Smoothed(_)), "{decision:?}");
    }

    /// Nothing was busy before, then 4 of 8 cores for a minute: the figure goes 63% of the way,
    /// as a 1-minute load average would (4 × (1 − e⁻¹) = 2.53). The state moves to now.
    #[test]
    fn a_minute_of_four_busy_cores_takes_the_figure_most_of_the_way() {
        let ticks = after(60_000, 4.0);
        let (ewma, state) = smoothed(busy_cores_update(
            Some(state(60_000, 0.0)),
            NOW,
            ticks,
            CPUS,
        ));
        assert!(close(ewma, 4.0 * (1.0 - f64::exp(-1.0))), "{ewma}");
        assert_eq!(
            (state.ts_ms, state.busy, state.total),
            (NOW, ticks.busy, ticks.total)
        );
        assert_eq!(state.ewma, ewma);
    }

    /// The weight of the old figure is e^(−Δt / 60 s), for whatever Δt passed.
    #[test]
    fn the_average_is_exact_for_whatever_time_passed() {
        // 2.0 down to an idle half minute: 2 × e^(−½) = 1.21.
        let (ewma, _) = smoothed(busy_cores_update(
            Some(state(30_000, 2.0)),
            NOW,
            after(30_000, 0.0),
            CPUS,
        ));
        assert!(close(ewma, 2.0 * f64::exp(-0.5)), "{ewma}");
        // 1.0 up to 3 busy cores over five seconds: 3 − 2 × e^(−1/12) = 1.16.
        let (ewma, _) = smoothed(busy_cores_update(
            Some(state(5_000, 1.0)),
            NOW,
            after(5_000, 3.0),
            CPUS,
        ));
        assert!(close(ewma, 3.0 - 2.0 * f64::exp(-5.0 / 60.0)), "{ewma}");
        // The longest interval that still counts, two minutes: the old figure is e^(−2).
        let (ewma, _) = smoothed(busy_cores_update(
            Some(state(120_000, 7.0)),
            NOW,
            after(120_000, 1.0),
            CPUS,
        ));
        assert!(close(ewma, 1.0 + 6.0 * f64::exp(-2.0)), "{ewma}");
    }

    /// Nine CPUs in ten busy is the line. Below it the figure is the busy cores, whatever the
    /// load average says: on macOS that sits far above the demand for CPU, which is the reason
    /// for this whole module.
    #[test]
    fn below_nine_cpus_in_ten_busy_the_figure_is_the_busy_cores() {
        let line = 0.9 * CPUS;
        for (busy, loadavg) in [(0.0, 3.5), (4.0, 4.0), (line - 0.01, 12.0)] {
            assert_eq!(
                load_figure(busy, loadavg, CPUS),
                Figure {
                    load_1m: busy,
                    source: SOURCE
                },
                "{busy} busy, load average {loadavg}"
            );
        }
    }

    /// On the line and above it, the figure is the larger of the two. The busy cores never
    /// exceed the CPUs, so by them alone no machine could ever be past a load of one per CPU,
    /// and work that asks for none of them would never be denied, a saturated machine or not.
    #[test]
    fn from_nine_cpus_in_ten_busy_the_figure_is_the_larger_of_the_two() {
        let line = 0.9 * CPUS;
        for (busy, loadavg) in [(line, line + 0.01), (line, 9.5), (CPUS, 78.0)] {
            assert_eq!(
                load_figure(busy, loadavg, CPUS),
                Figure {
                    load_1m: loadavg,
                    source: SOURCE_SATURATED
                },
                "{busy} busy, load average {loadavg}"
            );
        }
    }

    /// The load average is taken when it is the larger, not obeyed: a saturated machine whose
    /// load average is below its busy cores keeps the figure it had. Equal, the figure is the
    /// same number and still the busy cores'.
    #[test]
    fn a_load_average_below_the_busy_cores_leaves_the_figure_alone() {
        let line = 0.9 * CPUS;
        for (busy, loadavg) in [(line, line), (7.5, 3.0), (CPUS, 0.0)] {
            assert_eq!(
                load_figure(busy, loadavg, CPUS),
                Figure {
                    load_1m: busy,
                    source: SOURCE
                },
                "{busy} busy, load average {loadavg}"
            );
        }
    }

    /// The line is a share of the CPUs, not a number of cores: 1.8 of 2, 5.4 of 6, 14.4 of 16.
    #[test]
    fn the_line_is_a_share_of_the_cpus() {
        for cpus in [2.0, 6.0, 16.0] {
            let line = 0.9 * cpus;
            assert_eq!(
                load_figure(line, cpus + 1.0, cpus),
                Figure {
                    load_1m: cpus + 1.0,
                    source: SOURCE_SATURATED
                },
                "{cpus} cpus"
            );
            assert_eq!(
                load_figure(line - 0.01, cpus + 1.0, cpus),
                Figure {
                    load_1m: line - 0.01,
                    source: SOURCE
                },
                "{cpus} cpus"
            );
        }
    }

    /// The counters are 32 bits and wrap around every couple of months. Across one, 240 ticks to
    /// the wrap and 400 after it, 512 of the 640 busy: 6.4 cores.
    #[test]
    fn counters_that_wrapped_around_still_measure_their_interval() {
        let prev = CpuState {
            ts_ms: NOW - 1_000,
            busy: 0xFFFF_FF00,
            total: 0xFFFF_FF10,
            ewma: 2.0,
        };
        let ticks = Ticks {
            busy: 0x100,
            total: 0x190,
        };
        let (ewma, state) = smoothed(busy_cores_update(Some(prev), NOW, ticks, CPUS));
        assert!(
            close(ewma, 6.4 + (2.0 - 6.4) * f64::exp(-1.0 / 60.0)),
            "{ewma}"
        );
        assert_eq!((state.busy, state.total), (0x100, 0x190));
    }

    /// Two minutes is the oldest state that still makes an interval with the reading. One older
    /// says nothing about the minute behind the reading.
    #[test]
    fn a_state_two_minutes_old_makes_an_interval_and_one_older_needs_a_fresh_sample() {
        let decision = busy_cores_update(Some(state(120_000, 1.0)), NOW, after(120_000, 4.0), CPUS);
        assert!(matches!(decision, Decision::Smoothed(_)), "{decision:?}");
        let decision = busy_cores_update(Some(state(120_001, 1.0)), NOW, after(120_001, 4.0), CPUS);
        assert_eq!(decision, Decision::Sample);
    }

    /// The reason for that limit. Readings come whenever the gate is called, and a gap is
    /// averaged whole: ten minutes without a reading, idle but for a busy half minute at the
    /// end, and the old state would smooth the gap in to 0.4 cores, against the 8 the machine is
    /// on now, which a fresh sample shows. Two minutes is still an interval: one reading.
    #[test]
    fn a_long_quiet_gap_is_not_averaged_into_the_figure() {
        let dir = tempdir();
        let path = dir.path().join(STATE_FILE);
        state(600_000, 0.1).write(&path).expect("written");
        let gap = after(600_000, 0.4);
        let (figure, taken) = measured(
            dir.path(),
            NOW,
            &[Some(gap), Some(advanced(gap, 500, CPUS))],
        );
        assert_eq!(
            (figure, taken),
            (Some(CPUS), 2),
            "the figure is the sample's, of two readings"
        );
        let fresh: CpuState =
            serde_json::from_slice(&fs::read(&path).expect("state file")).expect("it parses");
        assert_eq!((fresh.ts_ms, fresh.ewma), (NOW, CPUS));

        let dir = tempdir();
        state(120_000, 0.1)
            .write(&dir.path().join(STATE_FILE))
            .expect("written");
        let (figure, taken) = measured(dir.path(), NOW, &[Some(after(120_000, 4.0))]);
        assert!(
            taken == 1 && figure.is_some_and(|f| close(f, 4.0 - 3.9 * f64::exp(-2.0))),
            "{figure:?} {taken}"
        );
    }

    /// The counters of two readings make an interval only if the second can follow from the first.
    #[test]
    fn counters_that_cannot_follow_from_the_old_reading_need_a_fresh_sample() {
        // They were reset, by a reboot, and read as almost 2³² ticks in a minute.
        let reset = CpuState {
            ts_ms: NOW - 60_000,
            busy: 0x7FFF_FF00,
            total: 0x7FFF_FF10,
            ewma: 1.0,
        };
        let ticks = Ticks {
            busy: 1_000,
            total: 9_000,
        };
        assert_eq!(
            busy_cores_update(Some(reset), NOW, ticks, CPUS),
            Decision::Sample
        );
        // Not one tick passed in a minute: the machine was asleep, or counts nothing.
        assert_eq!(
            busy_cores_update(Some(state(60_000, 1.0)), NOW, TICKS, CPUS),
            Decision::Sample
        );
        // Busy grew faster than everything did.
        let odd = CpuState {
            ts_ms: NOW - 60_000,
            busy: 1_000,
            total: 10_000,
            ewma: 1.0,
        };
        let ticks = Ticks {
            busy: 2_000,
            total: 10_500,
        };
        assert_eq!(
            busy_cores_update(Some(odd), NOW, ticks, CPUS),
            Decision::Sample
        );
    }

    /// Whatever a state file says, the figure is a number of busy cores.
    #[test]
    fn the_figure_never_leaves_zero_to_the_cpus() {
        let decision = busy_cores_update(Some(state(500, 99.0)), NOW, TICKS, CPUS);
        assert_eq!(decision, Decision::Unchanged(8.0));
        let (ewma, _) = smoothed(busy_cores_update(
            Some(state(60_000, 99.0)),
            NOW,
            after(60_000, 8.0),
            CPUS,
        ));
        assert_eq!(ewma, 8.0);
        let (ewma, _) = smoothed(busy_cores_update(
            Some(state(60_000, -5.0)),
            NOW,
            after(60_000, 0.0),
            CPUS,
        ));
        assert_eq!(ewma, 0.0);
    }

    /// The clock was set back: a state stamped a little ahead is still the latest there is, and
    /// the interval too short; one stamped further ahead than a state may be old says nothing.
    #[test]
    fn a_state_stamped_far_ahead_is_no_state() {
        let ahead = CpuState {
            ts_ms: NOW + STALE_MS + 1,
            ..state(0, 1.0)
        };
        assert_eq!(
            busy_cores_update(Some(ahead), NOW, TICKS, CPUS),
            Decision::Sample
        );
        let ahead = CpuState {
            ts_ms: NOW + 1_000,
            ..state(0, 1.0)
        };
        assert_eq!(
            busy_cores_update(Some(ahead), NOW, TICKS, CPUS),
            Decision::Unchanged(1.0)
        );
    }

    /// A fresh sample is what two readings show: 3 cores busy over the 500 ms between them.
    #[test]
    fn a_fresh_sample_is_what_two_readings_show() {
        let second = after(500, 3.0);
        let (figure, state) = sample(TICKS, second, 500, NOW + 500, CPUS).expect("a sample");
        assert_eq!(figure, 3.0);
        assert_eq!(
            state,
            CpuState {
                ts_ms: NOW + 500,
                busy: second.busy,
                total: second.total,
                ewma: 3.0,
            }
        );
        // Counters that did not move show nothing.
        assert_eq!(sample(TICKS, TICKS, 500, NOW + 500, CPUS), None);
    }

    /// No state: two readings, and the figure is what they show, stamped as of now. The next
    /// reading, long enough after, smooths its interval in; one half a second after that still
    /// changes nothing, the file included.
    #[test]
    fn readings_without_a_state_sample_and_leave_one_for_what_comes_next() {
        let dir = tempdir();
        let path = dir.path().join(STATE_FILE);
        let first = advanced(TICKS, 500, 4.0);
        let idle = advanced(first, 1_700, 0.0);
        assert_eq!(
            measured(dir.path(), NOW, &[Some(TICKS), Some(first)]),
            (Some(4.0), 2)
        );
        let state: CpuState = serde_json::from_slice(&fs::read(&path).expect("state file"))
            .expect("the state file parses");
        assert_eq!(
            (state.ts_ms, state.busy, state.total, state.ewma),
            (NOW, first.busy, first.total, 4.0)
        );
        // 4.0 over an idle 1.7 s: 4 × e^(−1.7/60).
        let decayed = 4.0 * f64::exp(-1.7 / 60.0);
        let (figure, taken) = measured(dir.path(), NOW + 1_700, &[Some(idle)]);
        assert!(
            taken == 1 && figure.is_some_and(|f| close(f, decayed)),
            "{figure:?} {taken}"
        );
        let written = fs::read(&path).expect("state file");
        assert!(matches!(
            measured(dir.path(), NOW + 2_200, &[Some(advanced(idle, 500, 7.0))]),
            (figure, 1) if figure.is_some_and(|f| close(f, decayed))
        ));
        assert_eq!(fs::read(&path).expect("state file"), written);
    }

    #[test]
    fn counters_that_cannot_be_read_are_no_figure_and_leave_no_state() {
        let dir = tempdir();
        let path = dir.path().join(STATE_FILE);
        // Nothing to read at all.
        assert_eq!(measured(dir.path(), NOW, &[None]), (None, 1));
        // The first reading of a sample, then nothing.
        assert_eq!(measured(dir.path(), NOW, &[Some(TICKS), None]), (None, 2));
        // Counters that stand still between the two readings of a sample.
        assert_eq!(
            measured(dir.path(), NOW, &[Some(TICKS), Some(TICKS)]),
            (None, 2)
        );
        assert!(!path.exists());
    }

    /// Whatever is in the file that does not parse is no state: the reading samples afresh rather
    /// than measure an interval from figures that mean nothing.
    #[test]
    fn a_state_file_that_does_not_parse_is_no_state() {
        let dir = tempdir();
        for junk in [
            "",
            "{",
            "not json",
            r#"{"ts_ms": 1, "busy": 2}"#,
            r#"{"ts_ms": -1, "busy": 2, "total": 3, "ewma": 1.0}"#,
            r#"{"ts_ms": 1, "busy": 4294967296, "total": 3, "ewma": 1.0}"#,
            r#"{"ts_ms": 1, "busy": 2, "total": 3.5, "ewma": 1.0}"#,
            r#"{"ts_ms": 1, "busy": 2, "total": 3, "ewma": 1e999}"#,
        ] {
            fs::write(dir.path().join(STATE_FILE), junk).expect("junk");
            assert_eq!(
                measured(dir.path(), NOW, &[Some(TICKS), Some(after(500, 2.0))]),
                (Some(2.0), 2),
                "{junk:?}"
            );
        }
    }

    /// A state from another age parses, and is as good as none.
    #[test]
    fn a_state_from_long_ago_is_read_as_none() {
        let dir = tempdir();
        let old = CpuState {
            ts_ms: 1,
            busy: 2,
            total: 3,
            ewma: 1.0,
        };
        old.write(&dir.path().join(STATE_FILE)).expect("written");
        assert_eq!(
            measured(dir.path(), NOW, &[Some(TICKS), Some(after(500, 2.0))]),
            (Some(2.0), 2)
        );
    }

    /// A state file that is not one of ours is no state: a symlink to some other file, or a file
    /// too long to be a state. The reading samples afresh.
    #[test]
    fn a_state_file_that_is_not_ours_is_no_state() {
        let dir = tempdir();
        let path = dir.path().join(STATE_FILE);
        let elsewhere = dir.path().join("elsewhere");
        state(0, 1.0).write(&elsewhere).expect("written");
        std::os::unix::fs::symlink(&elsewhere, &path).expect("symlink");
        assert_eq!(CpuState::read(&path), None, "a symlink");
        fs::remove_file(&path).expect("remove");
        fs::write(&path, "x".repeat(513)).expect("a long file");
        assert_eq!(CpuState::read(&path), None, "too long");
        assert_eq!(
            measured(dir.path(), NOW, &[Some(TICKS), Some(after(500, 2.0))]),
            (Some(2.0), 2)
        );
    }

    /// The temporary file is a new one: a file already at its name is left as it is, and no
    /// state is written over anything.
    #[test]
    fn a_file_in_the_way_of_the_temporary_one_is_left_alone() {
        let dir = tempdir();
        let path = dir.path().join(STATE_FILE);
        let temporary = path.with_extension(format!("{}.tmp", std::process::id()));
        fs::write(&temporary, "not ours").expect("in the way");
        assert!(state(0, 1.0).write(&path).is_err());
        assert_eq!(fs::read_to_string(&temporary).unwrap(), "not ours");
        assert!(!path.exists());
    }

    #[test]
    fn the_state_crosses_its_file() {
        let dir = tempdir();
        let path = dir.path().join(STATE_FILE);
        let state = CpuState {
            ts_ms: NOW,
            busy: 0xFFFF_FF00,
            total: 0xFFFF_FF10,
            ewma: 2.5,
        };
        assert_eq!(CpuState::read(&path), None, "no file yet");
        state.write(&path).expect("written");
        assert_eq!(CpuState::read(&path), Some(state));
    }

    /// Nowhere to leave the state: this reading still has its figure, and the next samples afresh.
    #[test]
    fn a_state_that_cannot_be_written_still_gives_the_figure() {
        let dir = tempdir();
        let missing = dir.path().join("missing");
        assert_eq!(
            measured(&missing, NOW, &[Some(TICKS), Some(after(500, 4.0))]),
            (Some(4.0), 2)
        );
    }
}
