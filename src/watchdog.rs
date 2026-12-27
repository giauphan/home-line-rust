use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::config::Settings;

struct DialEvent {
    t_ms: u64,
    ok: bool,
    ms: u64,
}

struct DegradeWatchdog {
    events: VecDeque<DialEvent>,
    keep_ms: u64,
    w1_ms: u64,
    w1_min: usize,
    w1_rate: f64,
    w2_ms: u64,
    w2_min: usize,
    w2_rate: f64,
    w2_span_ms: u64,
    slow_ms: u64,
    slow_share: f64,
}

impl DegradeWatchdog {
    fn new(s: &Settings) -> Self {
        Self {
            events: VecDeque::new(),
            keep_ms: s.degrade_w1_ms.max(s.degrade_w2_ms) + 5 * 60 * 1000,
            w1_ms: s.degrade_w1_ms,
            w1_min: s.degrade_w1_min,
            w1_rate: s.degrade_w1_rate,
            w2_ms: s.degrade_w2_ms,
            w2_min: s.degrade_w2_min,
            w2_rate: s.degrade_w2_rate,
            w2_span_ms: s.degrade_w2_span_ms,
            slow_ms: s.degrade_slow_ms,
            slow_share: s.degrade_slow_share,
        }
    }

    fn stats(&self, t_ms: u64, win_ms: u64) -> (usize, f64, f64, u64) {
        let from = t_ms.saturating_sub(win_ms);
        let mut n = 0usize;
        let mut ok = 0usize;
        let mut slow_or_fail = 0usize;
        let mut oldest = u64::MAX;
        for e in &self.events {
            if e.t_ms < from {
                continue;
            }
            n += 1;
            if e.ok {
                ok += 1;
            }
            if !e.ok || e.ms >= self.slow_ms {
                slow_or_fail += 1;
            }
            if e.t_ms < oldest {
                oldest = e.t_ms;
            }
        }
        let rate = if n > 0 { ok as f64 / n as f64 } else { 1.0 };
        let slow_share = if n > 0 {
            slow_or_fail as f64 / n as f64
        } else {
            0.0
        };
        let span = if n > 0 {
            t_ms.saturating_sub(oldest)
        } else {
            0
        };
        (n, rate, slow_share, span)
    }

    fn record(&mut self, t_ms: u64, ok: bool, ms: u64) -> Option<&'static str> {
        self.events.push_back(DialEvent { t_ms, ok, ms });
        let cutoff = t_ms.saturating_sub(self.keep_ms);
        while let Some(front) = self.events.front() {
            if front.t_ms < cutoff {
                self.events.pop_front();
            } else {
                break;
            }
        }
        while self.events.len() > 2000 {
            self.events.pop_front();
        }

        let (n1, rate1, _, _) = self.stats(t_ms, self.w1_ms);
        if n1 >= self.w1_min && rate1 <= self.w1_rate {
            return Some("severe");
        }
        let (n2, rate2, slow_share2, span2) = self.stats(t_ms, self.w2_ms);
        if n2 >= self.w2_min
            && span2 >= self.w2_span_ms
            && rate2 <= self.w2_rate
            && slow_share2 >= self.slow_share
        {
            return Some("degraded");
        }
        None
    }
}

pub struct Watchdog {
    started_at: Instant,
    fail_threshold: usize,
    min_uptime_ms: u64,
    consecutive_failures: AtomicUsize,
    exit_on_selfheal: bool,
    exiting: AtomicBool,
    degrade: Option<Mutex<DegradeWatchdog>>,
}

impl Watchdog {
    pub fn new(settings: &Settings, exit_on_selfheal: bool) -> Arc<Self> {
        Arc::new(Self {
            exit_on_selfheal,
            started_at: Instant::now(),
            fail_threshold: settings.selfheal_fail_threshold,
            min_uptime_ms: settings.selfheal_min_uptime_ms,
            consecutive_failures: AtomicUsize::new(0),
            exiting: AtomicBool::new(false),
            degrade: if settings.selfheal_degrade {
                Some(Mutex::new(DegradeWatchdog::new(settings)))
            } else {
                None
            },
        })
    }

    pub fn is_exiting(&self) -> bool {
        self.exiting.load(Ordering::Relaxed)
    }

    fn now_ms(&self) -> u64 {
        self.started_at.elapsed().as_millis() as u64
    }

    fn try_self_heal(&self, reason: String) {
        if self.exiting.load(Ordering::SeqCst) {
            return;
        }
        let uptime_ms = self.now_ms();
        if uptime_ms < self.min_uptime_ms {
            eprintln!(
                "self-heal: {reason} but uptime {}s < gate {}s, holding",
                uptime_ms / 1000,
                self.min_uptime_ms / 1000
            );
            return;
        }
        if self
            .exiting
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }
        if self.exit_on_selfheal {
            eprintln!("self-heal: {reason}, exiting for platform restart");
            tokio::spawn(async {
                tokio::time::sleep(Duration::from_millis(250)).await;
                std::process::exit(1);
            });
        } else {
            eprintln!("self-heal triggered (embedded GUI mode): {reason}");
            self.exiting.store(false, Ordering::SeqCst);
        }
    }

    fn record_outcome(&self, ok: bool, ms: u64) {
        if self.is_exiting() {
            return;
        }
        if let Some(ref mutex) = self.degrade {
            let verdict =
                mutex
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .record(self.now_ms(), ok, ms);
            if let Some(v) = verdict {
                self.try_self_heal(format!("dial path {v} (sliding-window trigger)"));
            }
        }
    }

    pub fn note_success(&self, ms: u64) {
        self.consecutive_failures.store(0, Ordering::Relaxed);
        self.record_outcome(true, ms);
    }

    /// Upstream edge answered (even with a refusal): relay is healthy, problem is exit-side.
    pub fn note_reachable(&self) {
        self.consecutive_failures.store(0, Ordering::Relaxed);
    }

    pub fn note_failure(&self, kind: &str, ms: u64) {
        let count = self.consecutive_failures.fetch_add(1, Ordering::Relaxed) + 1;
        eprintln!(
            "dial failure ({kind}), consecutive: {count}/{}",
            self.fail_threshold
        );
        self.record_outcome(false, ms);
        if count >= self.fail_threshold {
            self.try_self_heal(format!("{count} consecutive dial failures"));
        }
    }
}
