//! Habit and usage reports computed from stored samples.
//!
//! Everything here is pure: it takes the rows the daemon wrote and returns
//! numbers, so the maths is unit-tested without GTK or a database.

use crate::model::Status;
use crate::store::{AppCpu, Sample};
use std::collections::HashMap;

/// Longest gap between two stored samples that still counts as continuous
/// time. Longer gaps are suspend or shutdown (same limit the daemon uses for
/// its discharge counter).
pub const MAX_INTERVAL_SECS: i64 = 300;

/// Discharging samples this soon after unplugging, waking or a gap are left out
/// of power statistics. This HP reports a ceiling value (39.8 W, a 3.45 A
/// reading) right after those events, which is not real draw.
pub const TRANSIENT_SECS: i64 = 180;

/// Bucket for the baseline draw (screen, idle, radios) in the app breakdown.
pub const IDLE_ID: &str = "@idle";

/// Level thresholds the report and the chart guide lines share.
pub const HIGH_PCT: f64 = 80.0;
pub const LOW_PCT: f64 = 20.0;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct TimeSplit {
    pub charging_secs: i64,
    /// On AC but not charging: full, or held by the firmware.
    pub plugged_idle_secs: i64,
    /// On battery, battery saver off (or unknown).
    pub battery_secs: i64,
    /// On battery with the power-saver profile.
    pub saver_secs: i64,
}

impl TimeSplit {
    pub fn total(&self) -> i64 {
        self.charging_secs + self.plugged_idle_secs + self.battery_secs + self.saver_secs
    }

    pub fn plugged_secs(&self) -> i64 {
        self.charging_secs + self.plugged_idle_secs
    }

    pub fn on_battery_secs(&self) -> i64 {
        self.battery_secs + self.saver_secs
    }
}

/// One plug-in, from the level when it started to the level when unplugged.
#[derive(Debug, Clone, PartialEq)]
pub struct ChargeSession {
    pub start_ts: i64,
    pub end_ts: i64,
    pub start_pct: f64,
    pub end_pct: f64,
}

/// Power into the battery for one 10 % band of charge level.
#[derive(Debug, Clone, PartialEq)]
pub struct TaperBand {
    /// Lower edge: 0, 10, …, 90.
    pub from_pct: u8,
    pub avg_w: f64,
    /// 90th percentile, so a single odd reading does not set the "peak".
    pub high_w: f64,
    pub samples: usize,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct SaverEffect {
    pub saver_median_w: Option<f64>,
    pub normal_median_w: Option<f64>,
    pub saver_samples: usize,
    pub normal_samples: usize,
}

impl SaverEffect {
    /// Fraction of draw that battery saver removes, when both sides have data.
    pub fn saving_fraction(&self) -> Option<f64> {
        match (self.saver_median_w, self.normal_median_w) {
            (Some(saver), Some(normal)) if normal > 0.0 => Some(1.0 - saver / normal),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct AppEnergy {
    /// App id from [`crate::apps`], or [`IDLE_ID`] for the baseline.
    pub app: String,
    pub wh: f64,
    pub cpu_ms: i64,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct AppBreakdown {
    /// Sorted by energy, largest first; includes the idle bucket.
    pub apps: Vec<AppEnergy>,
    pub total_wh: f64,
    /// Discharge power the split treats as the floor (screen, idle).
    pub baseline_w: Option<f64>,
    /// How much on-battery time had app data behind it.
    pub covered_secs: i64,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Report {
    /// Days between the first and last sample, at least one.
    pub span_days: f64,
    pub time: TimeSplit,
    /// Plugged in at or above [`HIGH_PCT`]: the main wear factor.
    pub high_on_charger_secs: i64,
    /// Any state at or above [`HIGH_PCT`].
    pub high_secs: i64,
    /// Below [`LOW_PCT`].
    pub low_secs: i64,
    pub drops_below_20: u32,
    pub drops_below_10: u32,
    pub sessions: Vec<ChargeSession>,
    /// Energy that came out of the battery.
    pub battery_wh: f64,
    pub avg_full_wh: Option<f64>,
    pub taper: Vec<TaperBand>,
    pub saver: SaverEffect,
    /// Median draw on battery, transients excluded.
    pub median_discharge_w: Option<f64>,
}

impl Report {
    /// Hours per day for a total in seconds.
    pub fn per_day_h(&self, secs: i64) -> f64 {
        secs as f64 / 3_600.0 / self.span_days.max(1.0)
    }

    /// Full-battery equivalents drawn per week.
    pub fn cycles_per_week(&self) -> Option<f64> {
        let full = self.avg_full_wh.filter(|full| *full > 0.0)?;
        Some(self.battery_wh / full / self.span_days.max(1.0) * 7.0)
    }

    pub fn avg_session_start(&self) -> Option<f64> {
        mean(self.sessions.iter().map(|session| session.start_pct))
    }

    pub fn avg_session_end(&self) -> Option<f64> {
        mean(self.sessions.iter().map(|session| session.end_pct))
    }

    /// Share of charge sessions that ended at 95 % or more.
    pub fn sessions_to_full_fraction(&self) -> Option<f64> {
        if self.sessions.is_empty() {
            return None;
        }
        let full = self
            .sessions
            .iter()
            .filter(|session| session.end_pct >= 95.0)
            .count();
        Some(full as f64 / self.sessions.len() as f64)
    }

    /// Band with the highest average charge power.
    pub fn fastest_band(&self) -> Option<&TaperBand> {
        self.taper
            .iter()
            .filter(|band| band.samples >= 5)
            .max_by(|a, b| a.avg_w.total_cmp(&b.avg_w))
    }
}

/// Build the habit report for `samples` (oldest first).
pub fn build(samples: &[Sample]) -> Report {
    let mut report = Report::default();
    let (Some(first), Some(last)) = (samples.first(), samples.last()) else {
        return report;
    };
    report.span_days = ((last.ts - first.ts) as f64 / 86_400.0).max(1.0);

    let transient = transient_flags(samples);

    for pair in samples.windows(2) {
        let (a, b) = (&pair[0], &pair[1]);
        let dt = b.ts - a.ts;
        let level = a.level_pct();
        let b_level = b.level_pct();

        // Low-battery crossings count even across a suspend.
        if dt > 0 {
            if level >= LOW_PCT && b_level < LOW_PCT {
                report.drops_below_20 += 1;
            }
            if level >= 10.0 && b_level < 10.0 {
                report.drops_below_10 += 1;
            }
        }

        if !(1..=MAX_INTERVAL_SECS).contains(&dt) {
            continue;
        }

        let plugged = a.plugged_in();
        match (a.status, plugged, a.profile.is_saver()) {
            (Status::Charging, _, _) => report.time.charging_secs += dt,
            (_, true, _) => report.time.plugged_idle_secs += dt,
            (_, false, true) => report.time.saver_secs += dt,
            (_, false, false) => report.time.battery_secs += dt,
        }

        if level >= HIGH_PCT {
            report.high_secs += dt;
            if plugged {
                report.high_on_charger_secs += dt;
            }
        }
        if level < LOW_PCT {
            report.low_secs += dt;
        }

        if a.status == Status::Discharging && b.status == Status::Discharging {
            let dropped = a.energy_wh - b.energy_wh;
            if dropped.is_finite() && dropped > 0.0 {
                report.battery_wh += dropped;
            }
        }
    }

    report.avg_full_wh = mean(samples.iter().map(|sample| sample.full_wh));
    report.sessions = charge_sessions(samples);
    report.taper = taper(samples);

    let mut saver = Vec::new();
    let mut normal = Vec::new();
    let mut all = Vec::new();
    for (sample, is_transient) in samples.iter().zip(&transient) {
        if sample.status != Status::Discharging || *is_transient {
            continue;
        }
        let Some(power) = sample.display_power_w().filter(|power| *power > 0.0) else {
            continue;
        };
        all.push(power);
        match sample.profile {
            crate::model::PowerProfile::PowerSaver => saver.push(power),
            crate::model::PowerProfile::Balanced | crate::model::PowerProfile::Performance => {
                normal.push(power);
            }
            crate::model::PowerProfile::Unknown => {}
        }
    }
    report.saver = SaverEffect {
        saver_samples: saver.len(),
        normal_samples: normal.len(),
        saver_median_w: percentile(saver, 0.5),
        normal_median_w: percentile(normal, 0.5),
    };
    report.median_discharge_w = percentile(all, 0.5);

    report
}

/// Split on-battery energy between apps by their CPU share.
///
/// For each continuous discharging interval that has app rows: the energy
/// up to the baseline (10th percentile of discharge power) goes to
/// [`IDLE_ID`]; the rest is divided by each app's CPU milliseconds in that
/// interval. Intervals without app data are skipped, so old history from
/// before app tracking does not dilute the split.
pub fn app_breakdown(samples: &[Sample], usage: &[AppCpu]) -> AppBreakdown {
    let mut by_ts: HashMap<i64, Vec<&AppCpu>> = HashMap::new();
    for row in usage {
        by_ts.entry(row.ts).or_default().push(row);
    }
    if by_ts.is_empty() {
        return AppBreakdown::default();
    }

    let transient = transient_flags(samples);
    let powers: Vec<f64> = samples
        .iter()
        .zip(&transient)
        .filter(|(sample, is_transient)| sample.status == Status::Discharging && !**is_transient)
        .filter_map(|(sample, _)| sample.display_power_w())
        .filter(|power| *power > 0.0)
        .collect();
    let Some(baseline) = percentile(powers, 0.1) else {
        return AppBreakdown::default();
    };

    let mut wh: HashMap<String, f64> = HashMap::new();
    let mut cpu: HashMap<String, i64> = HashMap::new();
    let mut covered = 0;

    for (index, pair) in samples.windows(2).enumerate() {
        let (a, b) = (&pair[0], &pair[1]);
        let dt = b.ts - a.ts;
        if !(1..=MAX_INTERVAL_SECS).contains(&dt)
            || a.status != Status::Discharging
            || b.status != Status::Discharging
            || transient[index + 1]
        {
            continue;
        }
        let Some(rows) = by_ts.get(&b.ts) else {
            continue;
        };
        let Some(power) = b.display_power_w().filter(|power| *power > 0.0) else {
            continue;
        };

        let hours = dt as f64 / 3_600.0;
        let idle_wh = power.min(baseline) * hours;
        let active_wh = (power - baseline).max(0.0) * hours;
        *wh.entry(IDLE_ID.to_owned()).or_default() += idle_wh;
        covered += dt;

        let total_ms: i64 = rows.iter().map(|row| row.cpu_ms.max(0)).sum();
        for row in rows {
            *cpu.entry(row.app.clone()).or_default() += row.cpu_ms.max(0);
            if total_ms > 0 {
                *wh.entry(row.app.clone()).or_default() +=
                    active_wh * row.cpu_ms.max(0) as f64 / total_ms as f64;
            }
        }
        if total_ms == 0 {
            *wh.entry(IDLE_ID.to_owned()).or_default() += active_wh;
        }
    }

    let mut apps: Vec<AppEnergy> = wh
        .into_iter()
        .map(|(app, wh)| AppEnergy {
            cpu_ms: cpu.get(&app).copied().unwrap_or(0),
            app,
            wh,
        })
        .filter(|entry| entry.wh > 0.0)
        .collect();
    apps.sort_by(|a, b| b.wh.total_cmp(&a.wh).then_with(|| a.app.cmp(&b.app)));

    AppBreakdown {
        total_wh: apps.iter().map(|entry| entry.wh).sum(),
        apps,
        baseline_w: Some(baseline),
        covered_secs: covered,
    }
}

/// `true` for discharging samples taken within [`TRANSIENT_SECS`] of
/// unplugging, a status change or a gap.
pub fn transient_flags(samples: &[Sample]) -> Vec<bool> {
    let mut flags = Vec::with_capacity(samples.len());
    let mut event_ts: Option<i64> = None;

    for (index, sample) in samples.iter().enumerate() {
        let event = match index.checked_sub(1).map(|previous| &samples[previous]) {
            None => true,
            Some(previous) => {
                previous.status != sample.status || sample.ts - previous.ts > MAX_INTERVAL_SECS
            }
        };
        if event {
            event_ts = Some(sample.ts);
        }
        let recent = event_ts.is_some_and(|ts| sample.ts - ts <= TRANSIENT_SECS);
        flags.push(sample.status == Status::Discharging && recent);
    }
    flags
}

/// Plug-in sessions in which the battery actually charged.
fn charge_sessions(samples: &[Sample]) -> Vec<ChargeSession> {
    let mut sessions = Vec::new();
    let mut index = 0;

    while index < samples.len() {
        if !samples[index].plugged_in() {
            index += 1;
            continue;
        }

        let begin = index;
        while index < samples.len() && samples[index].plugged_in() {
            index += 1;
        }
        let run = &samples[begin..index];
        if !run.iter().any(|sample| sample.status == Status::Charging) {
            continue;
        }

        // The level when it was plugged in is the last on-battery reading
        // just before, when that is close enough to be the same moment.
        let start_pct = begin
            .checked_sub(1)
            .map(|previous| &samples[previous])
            .filter(|previous| run[0].ts - previous.ts <= MAX_INTERVAL_SECS)
            .map(Sample::level_pct)
            .unwrap_or_else(|| run[0].level_pct());
        let end = &run[run.len() - 1];

        sessions.push(ChargeSession {
            start_ts: run[0].ts,
            end_ts: end.ts,
            start_pct,
            end_pct: end.level_pct(),
        });
    }
    sessions
}

/// Power into the battery per 10 % level band while charging.
fn taper(samples: &[Sample]) -> Vec<TaperBand> {
    let mut bands: Vec<Vec<f64>> = vec![Vec::new(); 10];
    for sample in samples {
        if sample.status != Status::Charging {
            continue;
        }
        let Some(power) = sample.display_power_w().filter(|power| *power > 0.3) else {
            continue;
        };
        let band = ((sample.level_pct() / 10.0).floor() as usize).min(9);
        bands[band].push(power);
    }

    bands
        .into_iter()
        .enumerate()
        .filter(|(_, powers)| !powers.is_empty())
        .map(|(band, powers)| TaperBand {
            from_pct: (band * 10) as u8,
            avg_w: powers.iter().sum::<f64>() / powers.len() as f64,
            samples: powers.len(),
            high_w: percentile(powers, 0.9).unwrap_or(0.0),
        })
        .collect()
}

/// Nearest-rank percentile; `None` for an empty set.
pub fn percentile(mut values: Vec<f64>, fraction: f64) -> Option<f64> {
    values.retain(|value| value.is_finite());
    if values.is_empty() {
        return None;
    }
    values.sort_by(f64::total_cmp);
    let rank = (fraction.clamp(0.0, 1.0) * (values.len() - 1) as f64).round() as usize;
    Some(values[rank])
}

fn mean(values: impl Iterator<Item = f64>) -> Option<f64> {
    let (sum, count) = values.fold((0.0, 0_usize), |(sum, count), value| (sum + value, count + 1));
    (count > 0).then(|| sum / count as f64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::PowerProfile;

    const FULL: f64 = 30.0;

    fn sample(ts: i64, status: Status, level: f64, power: f64, profile: PowerProfile) -> Sample {
        Sample {
            ts,
            status,
            ac_online: status.is_on_ac(),
            energy_wh: FULL * level / 100.0,
            full_wh: FULL,
            power_w: Some(power),
            voltage_v: Some(12.0),
            temp_c: None,
            profile,
            power_actual_w: Some(power),
        }
    }

    /// One sample a minute: `minutes` of `status`, level moving by `step` per
    /// minute, starting at `ts` and `level`.
    fn run(
        out: &mut Vec<Sample>,
        ts: &mut i64,
        level: &mut f64,
        minutes: i64,
        status: Status,
        step: f64,
        power: f64,
        profile: PowerProfile,
    ) {
        for _ in 0..minutes {
            out.push(sample(*ts, status, *level, power, profile));
            *ts += 60;
            *level = (*level + step).clamp(0.0, 100.0);
        }
    }

    fn day() -> Vec<Sample> {
        let mut out = Vec::new();
        let mut ts = 1_000_000;
        let mut level = 90.0;
        // 2 h on battery, balanced, 90 → 50 %.
        run(&mut out, &mut ts, &mut level, 120, Status::Discharging, -1.0 / 3.0, 8.0, PowerProfile::Balanced);
        // 2 h on battery with saver, 50 → 14 %.
        run(&mut out, &mut ts, &mut level, 120, Status::Discharging, -0.3, 5.0, PowerProfile::PowerSaver);
        // 1.5 h charging, 14 → 100 %.
        run(&mut out, &mut ts, &mut level, 90, Status::Charging, 1.0, 24.0, PowerProfile::Balanced);
        // 3 h held at full on the charger.
        run(&mut out, &mut ts, &mut level, 180, Status::NotCharging, 0.0, 0.0, PowerProfile::Balanced);
        out
    }

    #[test]
    fn time_split_and_thresholds() {
        let report = build(&day());
        assert_eq!(report.time.battery_secs, 120 * 60);
        assert_eq!(report.time.saver_secs, 120 * 60);
        assert_eq!(report.time.charging_secs, 90 * 60);
        // The last sample opens no interval.
        assert_eq!(report.time.plugged_idle_secs, 179 * 60);

        assert_eq!(report.drops_below_20, 1);
        assert_eq!(report.drops_below_10, 0, "it bottoms out at 14 %");
        // ≥ 80 % on the charger: the top of the charge plus the 3 h hold.
        assert!(report.high_on_charger_secs >= 179 * 60);
        assert!(report.low_secs > 0);
        assert!((report.battery_wh - FULL * (90.0 - 14.3) / 100.0).abs() < 0.05, "{}", report.battery_wh);
    }

    #[test]
    fn charge_sessions_start_at_the_unplugged_level() {
        let report = build(&day());
        assert_eq!(report.sessions.len(), 1);
        let session = &report.sessions[0];
        assert!((session.start_pct - 14.3).abs() < 0.05, "{}", session.start_pct);
        assert_eq!(session.end_pct, 100.0);
        assert_eq!(report.sessions_to_full_fraction(), Some(1.0));
    }

    #[test]
    fn plugged_in_without_charging_is_not_a_session() {
        let mut out = Vec::new();
        let (mut ts, mut level) = (0, 100.0);
        run(&mut out, &mut ts, &mut level, 30, Status::Full, 0.0, 0.0, PowerProfile::Balanced);
        assert!(build(&out).sessions.is_empty());
    }

    #[test]
    fn saver_effect_compares_medians_and_ignores_unknown() {
        let mut samples = day();
        // Old rows without a profile must not land on either side.
        for sample in samples.iter_mut().take(10) {
            sample.profile = PowerProfile::Unknown;
        }
        let saver = build(&samples).saver;
        assert_eq!(saver.normal_median_w, Some(8.0));
        assert_eq!(saver.saver_median_w, Some(5.0));
        assert!((saver.saving_fraction().unwrap() - 0.375).abs() < 1e-9);
    }

    #[test]
    fn taper_bands_follow_level() {
        let mut out = Vec::new();
        let (mut ts, mut level) = (0, 10.0);
        run(&mut out, &mut ts, &mut level, 40, Status::Charging, 1.0, 24.0, PowerProfile::Balanced);
        run(&mut out, &mut ts, &mut level, 40, Status::Charging, 1.0, 9.0, PowerProfile::Balanced);
        let report = build(&out);
        assert_eq!(report.taper.first().unwrap().from_pct, 10);
        assert_eq!(report.fastest_band().unwrap().avg_w, 24.0);
        let top = report.taper.iter().find(|band| band.from_pct == 80).unwrap();
        assert_eq!(top.avg_w, 9.0);
    }

    #[test]
    fn transient_after_unplug_is_flagged_and_excluded() {
        let mut out = Vec::new();
        let (mut ts, mut level) = (0, 90.0);
        run(&mut out, &mut ts, &mut level, 10, Status::Charging, 0.5, 10.0, PowerProfile::Balanced);
        // Unplug: first reading is the 39.8 W ceiling.
        out.push(sample(ts, Status::Discharging, level, 39.8, PowerProfile::Balanced));
        ts += 60;
        run(&mut out, &mut ts, &mut level, 30, Status::Discharging, -0.2, 7.0, PowerProfile::Balanced);

        let flags = transient_flags(&out);
        assert!(flags[10], "the first discharging sample is transient");
        assert!(flags[13], "three minutes later is still transient");
        assert!(!flags[14]);
        assert!(!flags[0], "charging samples are never flagged");

        assert_eq!(build(&out).median_discharge_w, Some(7.0));
    }

    #[test]
    fn app_split_uses_baseline_and_cpu_share() {
        let mut out = Vec::new();
        let (mut ts, mut level) = (0, 90.0);
        // Ten minutes at 6 W (the floor), then ten at 10 W.
        run(&mut out, &mut ts, &mut level, 10, Status::Discharging, -0.2, 6.0, PowerProfile::Balanced);
        run(&mut out, &mut ts, &mut level, 10, Status::Discharging, -0.2, 10.0, PowerProfile::Balanced);

        // App data only for the 10 W stretch: 3:1 split between two apps.
        let mut usage = Vec::new();
        for sample in out.iter().skip(11) {
            usage.push(AppCpu { ts: sample.ts, app: "firefox".into(), cpu_ms: 3_000 });
            usage.push(AppCpu { ts: sample.ts, app: "@shell".into(), cpu_ms: 1_000 });
        }

        let breakdown = app_breakdown(&out, &usage);
        assert_eq!(breakdown.baseline_w, Some(6.0));
        assert_eq!(breakdown.covered_secs, 9 * 60);

        let get = |app: &str| breakdown.apps.iter().find(|entry| entry.app == app).unwrap().wh;
        let hours = 9.0 / 60.0;
        assert!((get(IDLE_ID) - 6.0 * hours).abs() < 1e-9);
        assert!((get("firefox") - 4.0 * hours * 0.75).abs() < 1e-9);
        assert!((get("@shell") - 4.0 * hours * 0.25).abs() < 1e-9);
        assert_eq!(breakdown.apps[0].app, IDLE_ID);
        assert!((breakdown.total_wh - 10.0 * hours).abs() < 1e-9);
    }

    #[test]
    fn no_app_rows_means_no_breakdown() {
        assert_eq!(app_breakdown(&day(), &[]), AppBreakdown::default());
    }

    #[test]
    fn empty_history_is_an_empty_report() {
        let report = build(&[]);
        assert_eq!(report.time.total(), 0);
        assert_eq!(report.cycles_per_week(), None);
        assert_eq!(report.sessions_to_full_fraction(), None);
    }

    #[test]
    fn percentile_is_nearest_rank() {
        assert_eq!(percentile(vec![], 0.5), None);
        assert_eq!(percentile(vec![3.0, 1.0, 2.0], 0.5), Some(2.0));
        assert_eq!(percentile(vec![1.0, 2.0, 3.0, 4.0, 100.0], 0.1), Some(1.0));
        assert_eq!(percentile(vec![f64::NAN, 4.0], 0.5), Some(4.0));
    }
}
