//! Session & Daily (`S/D`) disk/network accumulators with JSON state persistence,
//! legacy CSV compatibility (`merge by max`), DST-safe daily rollover, reboot detection,
//! sanity caps, `7d`/`30d` rolling sums, and throttled atomic writes.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Result;
use jiff::Zoned;
use serde::{Deserialize, Serialize};

use crate::config::write_bytes_atomic;

pub const HISTORY_DISK_HEADER: &str = "Date,ReadBytes,WriteBytes,ReadGiB,WriteGiB";
pub const HISTORY_NET_HEADER: &str = "Date,DownBytes,UpBytes,DownGiB,UpGiB";

const SAVE_INTERVAL_SECS: i64 = 300;
const DIRTY_THRESHOLD_BYTES: u64 = 1024;
const MAX_DISK_BYTES_PER_SEC: f64 = 20.0 * 1024.0 * 1024.0 * 1024.0; // 20 GiB/s
const MAX_NET_BYTES_PER_SEC: f64 = 5.0 * 1024.0 * 1024.0 * 1024.0; // 5 GiB/s
const GIB: f64 = 1_073_741_824.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsageScope {
    Disk,
    Net,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsageResetKind {
    Session,
    Daily,
}

/// Clean JSON state persisted to `%LOCALAPPDATA%\SlateHUD\Cache\usage-state.json`
/// (eliminates the legacy `C:123,456` vs `C:=123,456` serialization mismatch).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct UsageState {
    pub usage_date: String,
    pub saved_boot_unix: i64,
    pub session_disk_read: u64,
    pub session_disk_write: u64,
    pub day_disk_read: u64,
    pub day_disk_write: u64,
    pub session_net_rx: u64,
    pub session_net_tx: u64,
    pub day_net_rx: u64,
    pub day_net_tx: u64,
    pub per_drive_today: BTreeMap<String, [u64; 2]>,
    pub last_raw_disk: BTreeMap<String, [u64; 2]>,
    pub last_raw_net: BTreeMap<String, [u64; 2]>,
}

/// Read-only snapshot returned from `UsageTracker::step`.
#[derive(Debug, Clone, Default)]
pub struct UsageSnapshot {
    pub usage_date: String,
    pub session_disk_read: u64,
    pub session_disk_write: u64,
    pub day_disk_read: u64,
    pub day_disk_write: u64,
    pub session_net_rx: u64,
    pub session_net_tx: u64,
    pub day_net_rx: u64,
    pub day_net_tx: u64,
    pub disk_rate_read_bps: f64,
    pub disk_rate_write_bps: f64,
    pub net_rate_rx_bps: f64,
    pub net_rate_tx_bps: f64,
    pub disk_7d_read: u64,
    pub disk_7d_write: u64,
    pub disk_30d_read: u64,
    pub disk_30d_write: u64,
    pub disk_all_read: u64,
    pub disk_all_write: u64,
    pub net_7d_rx: u64,
    pub net_7d_tx: u64,
    pub net_30d_rx: u64,
    pub net_30d_tx: u64,
    pub net_all_rx: u64,
    pub net_all_tx: u64,
}

/// Howard Hinnant's Gregorian civil-day formula (timezone/DST independent).
pub fn civil_day_index(date_str: &str) -> Option<i32> {
    if date_str.len() != 10 {
        return None;
    }
    let bytes = date_str.as_bytes();
    if bytes[4] != b'-' || bytes[7] != b'-' {
        return None;
    }
    let y: i32 = date_str[0..4].parse().ok()?;
    let m: i32 = date_str[5..7].parse().ok()?;
    let d: i32 = date_str[8..10].parse().ok()?;
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    let yc = y - i32::from(m <= 2);
    let era = if yc >= 0 { yc } else { yc - 399 } / 400;
    let yoe = yc - era * 400;
    let mp = m + if m > 2 { -3 } else { 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146_097 + doe - 719_468)
}

fn is_date_key(s: &str) -> bool {
    civil_day_index(s).is_some()
}

/// DST-safe usage day calculation using civil calendar dates (never subtracting 24 h).
pub fn compute_usage_day(reset_hour: u8, local_now: &Zoned) -> String {
    let cutoff = i8::try_from(reset_hour.min(23)).unwrap_or(4);
    let date = local_now.date();
    let effective = if local_now.hour() < cutoff {
        date.yesterday().unwrap_or(date)
    } else {
        date
    };
    format!(
        "{:04}-{:02}-{:02}",
        effective.year(),
        effective.month(),
        effective.day()
    )
}

/// Formats history CSV matching legacy Rainmeter column order exactly.
pub fn format_history_csv(header: &str, entries: &BTreeMap<String, [u64; 2]>) -> String {
    let mut out = String::with_capacity(header.len() + entries.len() * 48);
    out.push_str(header);
    out.push('\n');
    for (date, &[a, b]) in entries {
        out.push_str(&format!(
            "{date},{a},{b},{:.3},{:.3}\n",
            a as f64 / GIB,
            b as f64 / GIB
        ));
    }
    out
}

/// Loads a `disk-history.csv` or `net-history.csv`, merging duplicate dates via `max`.
pub fn load_csv_into(path: &Path, dest: &mut BTreeMap<String, [u64; 2]>) {
    let Ok(raw) = fs::read_to_string(path) else {
        return;
    };
    for line in raw.lines() {
        let trimmed = line.trim_start_matches('\u{feff}').trim();
        let mut parts = trimmed.split(',');
        let Some(date) = parts.next().map(str::trim) else {
            continue;
        };
        if !is_date_key(date) {
            continue;
        }
        let a = parts.next().map(parse_u64_lenient).unwrap_or(0);
        let b = parts.next().map(parse_u64_lenient).unwrap_or(0);
        dest.entry(date.to_string())
            .and_modify(|prev| {
                prev[0] = prev[0].max(a);
                prev[1] = prev[1].max(b);
            })
            .or_insert([a, b]);
    }
}

fn parse_u64_lenient(s: &str) -> u64 {
    let t = s.trim();
    if let Ok(v) = t.parse::<u64>() {
        return v;
    }
    if let Ok(f) = t.parse::<f64>()
        && f.is_finite()
        && f > 0.0
        && f < u64::MAX as f64
    {
        return f.round() as u64;
    }
    0
}

/// Stateful accumulator for disk read/write and network down/up usage.
pub struct UsageTracker {
    cache_dir: PathBuf,
    reset_hour: u8,
    loaded: bool,
    has_baseline: bool,
    force_flush_pending: bool,
    session_dirty: bool,
    last_flush_unix: i64,
    saved_date: String,
    saved_totals: (u64, u64, u64, u64),
    state: UsageState,
    disk_rate_r: f64,
    disk_rate_w: f64,
    net_rate_rx: f64,
    net_rate_tx: f64,
    disk_history: BTreeMap<String, [u64; 2]>,
    net_history: BTreeMap<String, [u64; 2]>,
    past_disk_7: [u64; 2],
    past_disk_30: [u64; 2],
    past_disk_all: [u64; 2],
    past_net_7: [u64; 2],
    past_net_30: [u64; 2],
    past_net_all: [u64; 2],
}

impl UsageTracker {
    pub fn new(cache_dir: PathBuf, reset_hour: u8) -> Self {
        Self {
            cache_dir,
            reset_hour: reset_hour.min(23),
            loaded: false,
            has_baseline: false,
            force_flush_pending: false,
            session_dirty: false,
            last_flush_unix: 0,
            saved_date: String::new(),
            saved_totals: (0, 0, 0, 0),
            state: UsageState::default(),
            disk_rate_r: 0.0,
            disk_rate_w: 0.0,
            net_rate_rx: 0.0,
            net_rate_tx: 0.0,
            disk_history: BTreeMap::new(),
            net_history: BTreeMap::new(),
            past_disk_7: [0; 2],
            past_disk_30: [0; 2],
            past_disk_all: [0; 2],
            past_net_7: [0; 2],
            past_net_30: [0; 2],
            past_net_all: [0; 2],
        }
    }

    pub fn set_reset_hour(&mut self, hour: u8) {
        self.reset_hour = hour.min(23);
    }

    pub fn state_json_path(&self) -> PathBuf {
        self.cache_dir.join("usage-state.json")
    }

    pub fn disk_csv_path(&self) -> PathBuf {
        self.cache_dir.join("disk-history.csv")
    }

    pub fn net_csv_path(&self) -> PathBuf {
        self.cache_dir.join("net-history.csv")
    }

    pub fn ensure_loaded(&mut self, local_now: &Zoned, now_unix: i64) {
        if self.loaded {
            return;
        }
        self.loaded = true;
        let today = compute_usage_day(self.reset_hour, local_now);
        self.state.usage_date = today.clone();

        load_csv_into(&self.disk_csv_path(), &mut self.disk_history);
        load_csv_into(&self.net_csv_path(), &mut self.net_history);

        if let Some(&[r, w]) = self.disk_history.get(&today) {
            self.state.day_disk_read = r;
            self.state.day_disk_write = w;
        }
        if let Some(&[rx, tx]) = self.net_history.get(&today) {
            self.state.day_net_rx = rx;
            self.state.day_net_tx = tx;
        }

        if let Ok(raw_json) = fs::read_to_string(self.state_json_path())
            && let Ok(loaded) = serde_json::from_str::<UsageState>(&raw_json)
        {
            self.has_baseline = loaded.saved_boot_unix > 0;
            self.state.saved_boot_unix = loaded.saved_boot_unix;
            self.state.session_disk_read = loaded.session_disk_read;
            self.state.session_disk_write = loaded.session_disk_write;
            self.state.session_net_rx = loaded.session_net_rx;
            self.state.session_net_tx = loaded.session_net_tx;
            self.state.last_raw_disk = loaded.last_raw_disk;
            self.state.last_raw_net = loaded.last_raw_net;

            if loaded.usage_date == today {
                self.state.day_disk_read = self.state.day_disk_read.max(loaded.day_disk_read);
                self.state.day_disk_write = self.state.day_disk_write.max(loaded.day_disk_write);
                self.state.day_net_rx = self.state.day_net_rx.max(loaded.day_net_rx);
                self.state.day_net_tx = self.state.day_net_tx.max(loaded.day_net_tx);
                self.state.per_drive_today = loaded.per_drive_today;
            } else if is_date_key(&loaded.usage_date) {
                merge_history_entry(
                    &mut self.disk_history,
                    &loaded.usage_date,
                    loaded.day_disk_read,
                    loaded.day_disk_write,
                );
                merge_history_entry(
                    &mut self.net_history,
                    &loaded.usage_date,
                    loaded.day_net_rx,
                    loaded.day_net_tx,
                );
                self.state.per_drive_today.clear();
                self.force_flush_pending = true;
            }
        }

        self.recompute_past_sums(&today);
        self.saved_totals = (
            self.state.day_disk_read,
            self.state.day_disk_write,
            self.state.day_net_rx,
            self.state.day_net_tx,
        );
        self.saved_date = self.state.usage_date.clone();
        self.last_flush_unix = now_unix;
    }

    fn rollover_if_needed(&mut self, today: &str) {
        if self.state.usage_date == today {
            return;
        }
        if is_date_key(&self.state.usage_date)
            && (self.state.day_disk_read > 0
                || self.state.day_disk_write > 0
                || self.disk_history.contains_key(&self.state.usage_date))
        {
            merge_history_entry(
                &mut self.disk_history,
                &self.state.usage_date,
                self.state.day_disk_read,
                self.state.day_disk_write,
            );
        }
        if is_date_key(&self.state.usage_date)
            && (self.state.day_net_rx > 0
                || self.state.day_net_tx > 0
                || self.net_history.contains_key(&self.state.usage_date))
        {
            merge_history_entry(
                &mut self.net_history,
                &self.state.usage_date,
                self.state.day_net_rx,
                self.state.day_net_tx,
            );
        }
        self.state.usage_date = today.to_string();
        self.state.day_disk_read = 0;
        self.state.day_disk_write = 0;
        self.state.day_net_rx = 0;
        self.state.day_net_tx = 0;
        self.state.per_drive_today.clear();
        self.recompute_past_sums(today);
        self.force_flush_pending = true;
    }

    fn recompute_past_sums(&mut self, today: &str) {
        self.past_disk_7 = [0; 2];
        self.past_disk_30 = [0; 2];
        self.past_disk_all = [0; 2];
        self.past_net_7 = [0; 2];
        self.past_net_30 = [0; 2];
        self.past_net_all = [0; 2];

        let Some(today_idx) = civil_day_index(today) else {
            return;
        };
        for (date, &[a, b]) in &self.disk_history {
            if date == today {
                continue;
            }
            self.past_disk_all[0] = self.past_disk_all[0].saturating_add(a);
            self.past_disk_all[1] = self.past_disk_all[1].saturating_add(b);
            if let Some(idx) = civil_day_index(date) {
                let diff = today_idx - idx;
                if (1..=6).contains(&diff) {
                    self.past_disk_7[0] = self.past_disk_7[0].saturating_add(a);
                    self.past_disk_7[1] = self.past_disk_7[1].saturating_add(b);
                }
                if (1..=29).contains(&diff) {
                    self.past_disk_30[0] = self.past_disk_30[0].saturating_add(a);
                    self.past_disk_30[1] = self.past_disk_30[1].saturating_add(b);
                }
            }
        }
        for (date, &[a, b]) in &self.net_history {
            if date == today {
                continue;
            }
            self.past_net_all[0] = self.past_net_all[0].saturating_add(a);
            self.past_net_all[1] = self.past_net_all[1].saturating_add(b);
            if let Some(idx) = civil_day_index(date) {
                let diff = today_idx - idx;
                if (1..=6).contains(&diff) {
                    self.past_net_7[0] = self.past_net_7[0].saturating_add(a);
                    self.past_net_7[1] = self.past_net_7[1].saturating_add(b);
                }
                if (1..=29).contains(&diff) {
                    self.past_net_30[0] = self.past_net_30[0].saturating_add(a);
                    self.past_net_30[1] = self.past_net_30[1].saturating_add(b);
                }
            }
        }
    }

    /// Feeds one raw counter sample and returns updated `UsageSnapshot`.
    pub fn step(
        &mut self,
        now_unix: i64,
        boot_unix: i64,
        local_now: &Zoned,
        disk_raw: &BTreeMap<String, [u64; 2]>,
        net_raw: &BTreeMap<String, [u64; 2]>,
        elapsed_sec: f64,
    ) -> UsageSnapshot {
        self.ensure_loaded(local_now, now_unix);
        let today = compute_usage_day(self.reset_hour, local_now);
        self.rollover_if_needed(&today);

        let dt = if elapsed_sec.is_finite() && elapsed_sec >= 0.25 {
            elapsed_sec
        } else {
            0.25
        };

        let uptime_secs = now_unix.saturating_sub(boot_unix).max(0);
        let booted_today = local_now
            .checked_sub(jiff::SignedDuration::from_secs(uptime_secs))
            .map(|boot_local| compute_usage_day(self.reset_hour, &boot_local) == today)
            .unwrap_or(false);

        if !self.has_baseline {
            self.has_baseline = true;
            self.state.saved_boot_unix = boot_unix;
            self.state.last_raw_disk = disk_raw.clone();
            self.state.last_raw_net = net_raw.clone();
            if booted_today {
                let raw_dr: u64 = disk_raw.values().map(|v| v[0]).sum();
                let raw_dw: u64 = disk_raw.values().map(|v| v[1]).sum();
                let raw_nrx: u64 = net_raw.values().map(|v| v[0]).sum();
                let raw_ntx: u64 = net_raw.values().map(|v| v[1]).sum();
                self.state.day_disk_read = self.state.day_disk_read.max(raw_dr);
                self.state.day_disk_write = self.state.day_disk_write.max(raw_dw);
                self.state.day_net_rx = self.state.day_net_rx.max(raw_nrx);
                self.state.day_net_tx = self.state.day_net_tx.max(raw_ntx);
                self.state.per_drive_today = disk_raw.clone();
            }
            self.state.session_disk_read = 0;
            self.state.session_disk_write = 0;
            self.state.session_net_rx = 0;
            self.state.session_net_tx = 0;
            self.disk_rate_r = 0.0;
            self.disk_rate_w = 0.0;
            self.net_rate_rx = 0.0;
            self.net_rate_tx = 0.0;
            self.force_flush_pending = true;
        } else if boot_unix.abs_diff(self.state.saved_boot_unix) > 120 {
            // Reboot detected: reset raw baselines and session totals while preserving daily totals.
            self.state.saved_boot_unix = boot_unix;
            self.state.last_raw_disk.clear();
            self.state.last_raw_net.clear();
            let (dr, dw) = apply_device_deltas(
                disk_raw,
                &mut self.state.last_raw_disk,
                Some(&mut self.state.per_drive_today),
                booted_today,
                u64::MAX,
            );
            let (nrx, ntx) = apply_device_deltas(
                net_raw,
                &mut self.state.last_raw_net,
                None,
                booted_today,
                u64::MAX,
            );
            self.state.day_disk_read = self.state.day_disk_read.saturating_add(dr);
            self.state.day_disk_write = self.state.day_disk_write.saturating_add(dw);
            self.state.day_net_rx = self.state.day_net_rx.saturating_add(nrx);
            self.state.day_net_tx = self.state.day_net_tx.saturating_add(ntx);
            self.state.session_disk_read = 0;
            self.state.session_disk_write = 0;
            self.state.session_net_rx = 0;
            self.state.session_net_tx = 0;
            // Never divide cumulative post-boot counters by `dt` (prevents multi-GiB/s spikes).
            self.disk_rate_r = 0.0;
            self.disk_rate_w = 0.0;
            self.net_rate_rx = 0.0;
            self.net_rate_tx = 0.0;
            self.force_flush_pending = true;
        } else {
            let max_disk = (MAX_DISK_BYTES_PER_SEC * dt).max(MAX_DISK_BYTES_PER_SEC) as u64;
            let max_net = (MAX_NET_BYTES_PER_SEC * dt).max(MAX_NET_BYTES_PER_SEC) as u64;
            let (dr, dw) = apply_device_deltas(
                disk_raw,
                &mut self.state.last_raw_disk,
                Some(&mut self.state.per_drive_today),
                false,
                max_disk,
            );
            let (nrx, ntx) = apply_device_deltas(
                net_raw,
                &mut self.state.last_raw_net,
                None,
                false,
                max_net,
            );

            self.state.day_disk_read = self.state.day_disk_read.saturating_add(dr);
            self.state.day_disk_write = self.state.day_disk_write.saturating_add(dw);
            self.state.session_disk_read = self.state.session_disk_read.saturating_add(dr);
            self.state.session_disk_write = self.state.session_disk_write.saturating_add(dw);
            self.state.day_net_rx = self.state.day_net_rx.saturating_add(nrx);
            self.state.day_net_tx = self.state.day_net_tx.saturating_add(ntx);
            self.state.session_net_rx = self.state.session_net_rx.saturating_add(nrx);
            self.state.session_net_tx = self.state.session_net_tx.saturating_add(ntx);

            self.disk_rate_r = dr as f64 / dt;
            self.disk_rate_w = dw as f64 / dt;
            self.net_rate_rx = nrx as f64 / dt;
            self.net_rate_tx = ntx as f64 / dt;
        }

        let dirty_delta = self.state.day_disk_read.saturating_sub(self.saved_totals.0)
            + self.state.day_disk_write.saturating_sub(self.saved_totals.1)
            + self.state.day_net_rx.saturating_sub(self.saved_totals.2)
            + self.state.day_net_tx.saturating_sub(self.saved_totals.3);

        let should_flush = self.force_flush_pending
            || self.state.usage_date != self.saved_date
            || (now_unix.saturating_sub(self.last_flush_unix) >= SAVE_INTERVAL_SECS
                && (dirty_delta >= DIRTY_THRESHOLD_BYTES || self.session_dirty));

        if should_flush {
            let _ = self.flush_internal(now_unix);
        }

        self.snapshot()
    }

    /// Resets session or daily totals manually and flushes immediately.
    pub fn reset(
        &mut self,
        scope: UsageScope,
        kind: UsageResetKind,
        now_unix: i64,
        local_now: &Zoned,
    ) -> Result<()> {
        self.ensure_loaded(local_now, now_unix);
        let today = compute_usage_day(self.reset_hour, local_now);
        self.rollover_if_needed(&today);

        match (scope, kind) {
            (UsageScope::Disk, UsageResetKind::Session) => {
                self.state.session_disk_read = 0;
                self.state.session_disk_write = 0;
            }
            (UsageScope::Disk, UsageResetKind::Daily) => {
                self.state.session_disk_read = 0;
                self.state.session_disk_write = 0;
                self.state.day_disk_read = 0;
                self.state.day_disk_write = 0;
                self.state.per_drive_today.clear();
                self.disk_history.insert(today.clone(), [0, 0]);
                self.recompute_past_sums(&today);
            }
            (UsageScope::Net, UsageResetKind::Session) => {
                self.state.session_net_rx = 0;
                self.state.session_net_tx = 0;
            }
            (UsageScope::Net, UsageResetKind::Daily) => {
                self.state.session_net_rx = 0;
                self.state.session_net_tx = 0;
                self.state.day_net_rx = 0;
                self.state.day_net_tx = 0;
                self.net_history.insert(today.clone(), [0, 0]);
                self.recompute_past_sums(&today);
            }
        }
        self.session_dirty = true;
        self.force_flush_pending = true;
        self.flush_internal(now_unix)
    }

    /// Flushes state & CSVs atomically if `force` or dirty.
    pub fn flush(&mut self, force: bool, now_unix: i64) -> Result<()> {
        if !self.loaded {
            return Ok(());
        }
        let current_totals = (
            self.state.day_disk_read,
            self.state.day_disk_write,
            self.state.day_net_rx,
            self.state.day_net_tx,
        );
        if force
            || self.force_flush_pending
            || self.session_dirty
            || self.state.usage_date != self.saved_date
            || current_totals != self.saved_totals
        {
            self.flush_internal(now_unix)?;
        }
        Ok(())
    }

    pub fn last_flush_unix(&self) -> i64 {
        self.last_flush_unix
    }

    pub fn snapshot(&self) -> UsageSnapshot {
        UsageSnapshot {
            usage_date: self.state.usage_date.clone(),
            session_disk_read: self.state.session_disk_read,
            session_disk_write: self.state.session_disk_write,
            day_disk_read: self.state.day_disk_read,
            day_disk_write: self.state.day_disk_write,
            session_net_rx: self.state.session_net_rx,
            session_net_tx: self.state.session_net_tx,
            day_net_rx: self.state.day_net_rx,
            day_net_tx: self.state.day_net_tx,
            disk_rate_read_bps: self.disk_rate_r,
            disk_rate_write_bps: self.disk_rate_w,
            net_rate_rx_bps: self.net_rate_rx,
            net_rate_tx_bps: self.net_rate_tx,
            disk_7d_read: self.past_disk_7[0].saturating_add(self.state.day_disk_read),
            disk_7d_write: self.past_disk_7[1].saturating_add(self.state.day_disk_write),
            disk_30d_read: self.past_disk_30[0].saturating_add(self.state.day_disk_read),
            disk_30d_write: self.past_disk_30[1].saturating_add(self.state.day_disk_write),
            disk_all_read: self.past_disk_all[0].saturating_add(self.state.day_disk_read),
            disk_all_write: self.past_disk_all[1].saturating_add(self.state.day_disk_write),
            net_7d_rx: self.past_net_7[0].saturating_add(self.state.day_net_rx),
            net_7d_tx: self.past_net_7[1].saturating_add(self.state.day_net_tx),
            net_30d_rx: self.past_net_30[0].saturating_add(self.state.day_net_rx),
            net_30d_tx: self.past_net_30[1].saturating_add(self.state.day_net_tx),
            net_all_rx: self.past_net_all[0].saturating_add(self.state.day_net_rx),
            net_all_tx: self.past_net_all[1].saturating_add(self.state.day_net_tx),
        }
    }

    fn flush_internal(&mut self, now_unix: i64) -> Result<()> {
        if is_date_key(&self.state.usage_date) {
            self.disk_history.insert(
                self.state.usage_date.clone(),
                [self.state.day_disk_read, self.state.day_disk_write],
            );
            self.net_history.insert(
                self.state.usage_date.clone(),
                [self.state.day_net_rx, self.state.day_net_tx],
            );
        }

        let disk_csv = format_history_csv(HISTORY_DISK_HEADER, &self.disk_history);
        let net_csv = format_history_csv(HISTORY_NET_HEADER, &self.net_history);
        let json_bytes = serde_json::to_vec_pretty(&self.state)?;

        write_bytes_atomic(&self.disk_csv_path(), disk_csv.as_bytes())?;
        write_bytes_atomic(&self.net_csv_path(), net_csv.as_bytes())?;
        write_bytes_atomic(&self.state_json_path(), &json_bytes)?;

        self.saved_totals = (
            self.state.day_disk_read,
            self.state.day_disk_write,
            self.state.day_net_rx,
            self.state.day_net_tx,
        );
        self.saved_date = self.state.usage_date.clone();
        self.last_flush_unix = now_unix;
        self.force_flush_pending = false;
        self.session_dirty = false;
        Ok(())
    }
}

fn merge_history_entry(map: &mut BTreeMap<String, [u64; 2]>, date: &str, a: u64, b: u64) {
    map.entry(date.to_string())
        .and_modify(|prev| {
            prev[0] = prev[0].max(a);
            prev[1] = prev[1].max(b);
        })
        .or_insert([a, b]);
}

fn apply_device_deltas(
    raw_now: &BTreeMap<String, [u64; 2]>,
    raw_prev: &mut BTreeMap<String, [u64; 2]>,
    mut per_drive: Option<&mut BTreeMap<String, [u64; 2]>>,
    add_full_boot_raw: bool,
    max_delta: u64,
) -> (u64, u64) {
    let mut total_a = 0u64;
    let mut total_b = 0u64;

    for (key, &[a, b]) in raw_now {
        let (da, db) = if let Some(&[prev_a, prev_b]) = raw_prev.get(key) {
            let cand_a = if a >= prev_a { a - prev_a } else { 0 };
            let cand_b = if b >= prev_b { b - prev_b } else { 0 };
            (
                if cand_a <= max_delta { cand_a } else { 0 },
                if cand_b <= max_delta { cand_b } else { 0 },
            )
        } else if add_full_boot_raw {
            (a, b)
        } else {
            (0, 0)
        };
        raw_prev.insert(key.clone(), [a, b]);
        total_a = total_a.saturating_add(da);
        total_b = total_b.saturating_add(db);
        if let Some(pd) = per_drive.as_deref_mut()
            && (da > 0 || db > 0)
        {
            pd.entry(key.clone())
                .and_modify(|prev| {
                    prev[0] = prev[0].saturating_add(da);
                    prev[1] = prev[1].saturating_add(db);
                })
                .or_insert([da, db]);
        }
    }
    (total_a, total_b)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(name: &str) -> PathBuf {
        let id = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "slatehud_usage_test_{name}_{}_{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn zoned_utc(s: &str) -> Zoned {
        s.parse::<jiff::civil::DateTime>()
            .unwrap()
            .to_zoned(jiff::tz::TimeZone::UTC)
            .unwrap()
    }

    #[test]
    fn daily_rollover_at_04_00_and_dst_safe() {
        let before_4 = zoned_utc("2026-12-25T03:59:59");
        let at_4 = zoned_utc("2026-12-25T04:00:00");
        assert_eq!(compute_usage_day(4, &before_4), "2026-12-24");
        assert_eq!(compute_usage_day(4, &at_4), "2026-12-25");

        let dir = temp_dir("rollover");
        let mut tracker = UsageTracker::new(dir.clone(), 4);
        let mut d = BTreeMap::from([("C:".to_string(), [10_000, 5_000])]);
        let n = BTreeMap::from([("eth0".to_string(), [2_000, 1_000])]);

        let s1 = tracker.step(1_000, 500, &before_4, &d, &n, 1.0);
        assert_eq!(s1.usage_date, "2026-12-24");
        assert_eq!(s1.day_disk_read, 10_000);

        d.insert("C:".to_string(), [14_000, 7_000]);
        let s2 = tracker.step(1_001, 500, &at_4, &d, &n, 1.0);
        assert_eq!(s2.usage_date, "2026-12-25");
        assert_eq!(s2.day_disk_read, 4_000);
        assert_eq!(s2.day_disk_write, 2_000);
        assert_eq!(s2.disk_7d_read, 14_000);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn reboot_resets_raw_baseline_while_preserving_daily_totals() {
        let dir = temp_dir("reboot");
        let t0 = zoned_utc("2026-12-25T10:00:00");
        let mut tracker = UsageTracker::new(dir.clone(), 4);
        let d1 = BTreeMap::from([("C:".to_string(), [50_000, 20_000])]);
        let n1 = BTreeMap::from([("eth0".to_string(), [10_000, 4_000])]);

        let _ = tracker.step(10_000, 9_000, &t0, &d1, &n1, 1.0);
        let d2 = BTreeMap::from([("C:".to_string(), [60_000, 25_000])]);
        let s_before = tracker.step(10_010, 9_000, &t0, &d2, &n1, 10.0);
        assert_eq!(s_before.day_disk_read, 60_000);
        assert_eq!(s_before.session_disk_read, 10_000);

        // Reboot: boot_unix jumps by >120s and raw counter starts small again.
        let d_post = BTreeMap::from([("C:".to_string(), [3_000, 1_000])]);
        let n_post = BTreeMap::from([("eth0".to_string(), [500, 250])]);
        let s_after = tracker.step(10_600, 10_550, &t0, &d_post, &n_post, 1.0);
        assert_eq!(s_after.day_disk_read, 63_000);
        assert_eq!(s_after.day_disk_write, 26_000);
        assert_eq!(s_after.session_disk_read, 0);
        assert_eq!(s_after.day_net_rx, 10_500);
        // First tick after reboot zeroes rates rather than dividing full boot counters by dt.
        assert_eq!(s_after.disk_rate_read_bps, 0.0);
        assert_eq!(s_after.disk_rate_write_bps, 0.0);
        assert_eq!(s_after.net_rate_rx_bps, 0.0);
        assert_eq!(s_after.net_rate_tx_bps, 0.0);

        // Next normal tick computes real throughput delta cleanly.
        let d_next = BTreeMap::from([("C:".to_string(), [7_000, 3_000])]);
        let n_next = BTreeMap::from([("eth0".to_string(), [1_500, 750])]);
        let s_next = tracker.step(10_602, 10_550, &t0, &d_next, &n_next, 2.0);
        assert_eq!(s_next.disk_rate_read_bps, 2_000.0);
        assert_eq!(s_next.disk_rate_write_bps, 1_000.0);
        assert_eq!(s_next.net_rate_rx_bps, 500.0);
        assert_eq!(s_next.net_rate_tx_bps, 250.0);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sanity_caps_drop_disk_over_20_gib_per_sec_and_net_over_5_gib_per_sec() {
        let dir = temp_dir("caps");
        let t0 = zoned_utc("2026-12-25T10:00:00");
        let mut tracker = UsageTracker::new(dir.clone(), 4);
        let d0 = BTreeMap::from([("C:".to_string(), [1_000, 1_000])]);
        let n0 = BTreeMap::from([("eth0".to_string(), [1_000, 1_000])]);
        let _ = tracker.step(10_000, 1_000, &t0, &d0, &n0, 1.0);

        let gib = 1_073_741_824u64;
        // dt = 1.0s: 21 GiB disk jump and 6 GiB net jump MUST be rejected.
        let d_spike = BTreeMap::from([("C:".to_string(), [1_000 + 21 * gib, 1_000 + 1024])]);
        let n_spike = BTreeMap::from([("eth0".to_string(), [1_000 + 6 * gib, 1_000 + 512])]);
        let s = tracker.step(10_001, 1_000, &t0, &d_spike, &n_spike, 1.0);

        assert_eq!(s.session_disk_read, 0);
        assert_eq!(s.session_disk_write, 1024);
        assert_eq!(s.session_net_rx, 0);
        assert_eq!(s.session_net_tx, 512);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rolling_7d_30d_sums_and_csv_merge_by_max() {
        let dir = temp_dir("sums");
        // Write duplicate dates to test merge-by-max.
        let csv = format!(
            "{HISTORY_DISK_HEADER}\n\
             2026-12-24,100,200,0.000,0.000\n\
             2026-12-24,500,100,0.000,0.000\n\
             2026-12-19,300,300,0.000,0.000\n\
             2026-12-18,400,400,0.000,0.000\n\
             2026-11-26,700,700,0.000,0.000\n\
             2026-11-25,900,900,0.000,0.000\n"
        );
        fs::write(dir.join("disk-history.csv"), csv).unwrap();

        let t_now = zoned_utc("2026-12-25T10:00:00");
        let mut tracker = UsageTracker::new(dir.clone(), 4);
        let d = BTreeMap::from([("C:".to_string(), [50, 60])]);
        let n = BTreeMap::new();
        let s = tracker.step(10_000, 1_000, &t_now, &d, &n, 1.0);

        // Today (2026-12-25) = 50/60; past 6 days (diff 1..=6: 12-24 merged=500/200, 12-19=300/300)
        assert_eq!(s.disk_7d_read, 50 + 500 + 300);
        assert_eq!(s.disk_7d_write, 60 + 200 + 300);
        // Past 29 days (diff 1..=29: + 12-18=400, + 11-26=700; 11-25 diff=30 excluded)
        assert_eq!(s.disk_30d_read, 50 + 500 + 300 + 400 + 700);
        // All-time includes 11-25 (900)
        assert_eq!(s.disk_all_read, 50 + 500 + 300 + 400 + 700 + 900);

        // Verify JSON state file written cleanly (no legacy C:123,456 format).
        let json_text = fs::read_to_string(dir.join("usage-state.json")).unwrap();
        let parsed: UsageState = serde_json::from_str(&json_text).unwrap();
        assert_eq!(parsed.usage_date, "2026-12-25");
        assert!(parsed.last_raw_disk.contains_key("C:"));

        let _ = fs::remove_dir_all(&dir);
    }
}
