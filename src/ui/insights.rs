//! The Insights page: charging habits, charging speed, battery saver and the
//! per-app estimate, all computed by [`battmon::report`] from stored history.

use adw::prelude::*;
use battmon::format;
use battmon::report::{self, AppBreakdown, Report};
use battmon::store::{AppCpu, Sample};
use gtk::gio;
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

/// How much history the page loads: the whole retention window.
pub const WINDOW_SECS: i64 = 30 * 86_400;

/// Above this, time held near full on the charger gets a warning.
const HIGH_ON_CHARGER_WARN_H: f64 = 4.0;
/// Rows shown in the app list before the rest is folded into "Other".
const TOP_APPS: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Span {
    Week,
    Month,
}

impl Span {
    fn seconds(self) -> i64 {
        match self {
            Self::Week => 7 * 86_400,
            Self::Month => 30 * 86_400,
        }
    }
}

struct Data {
    samples: Vec<Sample>,
    usage: Vec<AppCpu>,
    now: i64,
    span: Span,
    names: AppNames,
}

#[derive(Clone)]
pub struct Insights {
    pub root: gtk::ScrolledWindow,
    content: gtk::Box,
    data: Rc<RefCell<Data>>,
}

impl Insights {
    pub fn new() -> Self {
        let title = gtk::Label::new(Some("Insights"));
        title.set_xalign(0.0);
        title.add_css_class("title-2");
        title.set_hexpand(true);

        let week = adw::Toggle::new();
        week.set_label(Some("7 days"));
        let month = adw::Toggle::new();
        month.set_label(Some("30 days"));
        let group = adw::ToggleGroup::new();
        group.add(week);
        group.add(month);
        group.set_active(0);
        group.set_valign(gtk::Align::Center);

        let header = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        header.append(&title);
        header.append(&group);

        let content = gtk::Box::new(gtk::Orientation::Vertical, 24);

        let page = gtk::Box::new(gtk::Orientation::Vertical, 18);
        page.set_margin_top(18);
        page.set_margin_bottom(28);
        page.set_margin_start(18);
        page.set_margin_end(18);
        page.append(&header);
        page.append(&content);

        let clamp = adw::Clamp::builder()
            .maximum_size(720)
            .tightening_threshold(1000)
            .child(&page)
            .build();

        let root = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vexpand(true)
            .child(&clamp)
            .build();

        let data = Rc::new(RefCell::new(Data {
            samples: Vec::new(),
            usage: Vec::new(),
            now: format::now_secs(),
            span: Span::Week,
            names: AppNames::default(),
        }));

        let insights = Self {
            root,
            content,
            data,
        };

        group.connect_active_notify({
            let insights = insights.clone();
            move |group| {
                let span = if group.active() == 0 {
                    Span::Week
                } else {
                    Span::Month
                };
                insights.data.borrow_mut().span = span;
                insights.rebuild();
            }
        });

        insights.rebuild();
        insights
    }

    /// Replace the history (up to [`WINDOW_SECS`]) and redraw.
    pub fn set_data(&self, samples: Vec<Sample>, usage: Vec<AppCpu>) {
        {
            let mut data = self.data.borrow_mut();
            data.samples = samples;
            data.usage = usage;
            data.now = format::now_secs();
        }
        self.rebuild();
    }

    fn rebuild(&self) {
        while let Some(child) = self.content.first_child() {
            self.content.remove(&child);
        }

        let mut guard = self.data.borrow_mut();
        let data = &mut *guard;
        let since = data.now - data.span.seconds();
        let first = data.samples.partition_point(|sample| sample.ts < since);
        let samples = &data.samples[first..];

        if samples.len() < 2 {
            let status = adw::StatusPage::builder()
                .icon_name("battery-symbolic")
                .title("Not enough history yet")
                .description("Insights appear once the background service has recorded a few hours.")
                .build();
            self.content.append(&status);
            return;
        }

        let report = report::build(samples);
        let usage_first = data.usage.partition_point(|row| row.ts < since);
        let breakdown = report::app_breakdown(samples, &data.usage[usage_first..]);

        self.content.append(&habits_group(&report));
        self.content.append(&speed_group(&report));
        self.content.append(&saver_group(&report));
        let names = &mut data.names;
        self.content.append(&apps_group(&breakdown, names));
    }
}

impl Default for Insights {
    fn default() -> Self {
        Self::new()
    }
}

fn group(title: &str, description: &str) -> adw::PreferencesGroup {
    adw::PreferencesGroup::builder()
        .title(title)
        .description(description)
        .build()
}

/// A row with a right-aligned value.
fn row(title: &str, subtitle: &str, value: &str) -> adw::ActionRow {
    let row = adw::ActionRow::builder()
        .title(title)
        .subtitle(subtitle)
        .use_markup(false)
        .build();
    if !value.is_empty() {
        let label = gtk::Label::new(Some(value));
        label.add_css_class("numeric");
        label.set_valign(gtk::Align::Center);
        row.add_suffix(&label);
    }
    row
}

fn warn(row: &adw::ActionRow) {
    let icon = gtk::Image::from_icon_name("dialog-warning-symbolic");
    icon.add_css_class("warning");
    icon.set_tooltip_text(Some("Worth changing"));
    row.add_prefix(&icon);
}

fn good(row: &adw::ActionRow) {
    let icon = gtk::Image::from_icon_name("emblem-ok-symbolic");
    icon.add_css_class("success");
    row.add_prefix(&icon);
}

fn hours(value: f64) -> String {
    if value < 0.05 {
        "0 h".to_owned()
    } else if value < 10.0 {
        format!("{value:.1} h")
    } else {
        format!("{value:.0} h")
    }
}

fn habits_group(report: &Report) -> adw::PreferencesGroup {
    let group = group(
        "Charging habits",
        "Lithium-ion batteries age slowest between 20 % and 80 %. Hours are per day.",
    );

    let high = report.per_day_h(report.high_on_charger_secs);
    let high_row = if high >= HIGH_ON_CHARGER_WARN_H {
        let row = row(
            "Plugged in above 80 %",
            "The biggest wear factor here. Unplug around 80 %, or look for a battery-care \
             or adaptive-charging option in the HP BIOS (it holds the battery near full \
             while plugged in).",
            &hours(high),
        );
        warn(&row);
        row
    } else {
        let row = row(
            "Plugged in above 80 %",
            "Little time sitting near full on the charger.",
            &hours(high),
        );
        good(&row);
        row
    };
    group.add(&high_row);

    let low = report.per_day_h(report.low_secs);
    let drops = match (report.drops_below_20, report.drops_below_10) {
        (0, _) => "Never dropped below 20 %.".to_owned(),
        (below_20, 0) => format!("Dropped below 20 % {below_20}× and never below 10 %."),
        (below_20, below_10) => format!(
            "Dropped below 20 % {below_20}×, below 10 % {below_10}×. Plugging in a little \
             earlier avoids the deep end."
        ),
    };
    let low_row = row("Below 20 %", &drops, &hours(low));
    if report.drops_below_10 > 0 {
        warn(&low_row);
    } else {
        good(&low_row);
    }
    group.add(&low_row);

    if let (Some(start), Some(end), Some(full)) = (
        report.avg_session_start(),
        report.avg_session_end(),
        report.sessions_to_full_fraction(),
    ) {
        let subtitle = format!(
            "Typically plugged in at {start:.0} % and unplugged at {end:.0} %. \
             {:.0} % of charges ran to full.",
            full * 100.0
        );
        group.add(&row("Charges", &subtitle, &report.sessions.len().to_string()));
    }

    let time = &report.time;
    let split = format!(
        "Charging {} · plugged in, not charging {} · battery {} · battery saver {}",
        hours(report.per_day_h(time.charging_secs)),
        hours(report.per_day_h(time.plugged_idle_secs)),
        hours(report.per_day_h(time.battery_secs)),
        hours(report.per_day_h(time.saver_secs)),
    );
    group.add(&row(
        "On battery",
        &split,
        &hours(report.per_day_h(time.on_battery_secs())),
    ));

    let use_subtitle = match report.cycles_per_week() {
        Some(cycles) => format!("About {cycles:.1} full charges' worth a week."),
        None => String::new(),
    };
    group.add(&row(
        "Drawn from the battery",
        &use_subtitle,
        &format!("{:.0} Wh", report.battery_wh / report.span_days.max(1.0)),
    ));

    group
}

fn speed_group(report: &Report) -> adw::PreferencesGroup {
    let laptop = report
        .median_discharge_w
        .map(|watts| format!(" This laptop typically draws about {watts:.0} W on its own."))
        .unwrap_or_default();
    let group = group(
        "Charging speed",
        &format!(
            "Watts going into the battery. The charger also runs the laptop and loses about \
             a tenth as heat, and the battery sets its own limit, slowing down as it fills. \
             That is why a 45 W charger never shows 45 W here.{laptop}"
        ),
    );

    if report.taper.is_empty() {
        group.add(&row("No charging recorded", "Plug in to see the charge curve.", ""));
        return group;
    }

    let fastest = report.fastest_band().map(|band| band.from_pct);
    for band in &report.taper {
        let subtitle = if Some(band.from_pct) == fastest {
            format!("Fastest · up to {:.0} W", band.high_w)
        } else {
            format!("up to {:.0} W", band.high_w)
        };
        let title = format!("{}–{} %", band.from_pct, band.from_pct + 10);
        group.add(&row(&title, &subtitle, &format!("{:.1} W", band.avg_w)));
    }
    group
}

fn saver_group(report: &Report) -> adw::PreferencesGroup {
    let group = group(
        "Battery saver",
        "Median draw on battery, with and without the Power Saver mode.",
    );
    let saver = &report.saver;

    match (saver.saver_median_w, saver.normal_median_w) {
        (Some(on), Some(off)) => {
            group.add(&row("With battery saver", "", &format!("{on:.1} W")));
            group.add(&row("Without", "", &format!("{off:.1} W")));
            if let (Some(fraction), Some(full)) = (saver.saving_fraction(), report.avg_full_wh) {
                let gain = full / on - full / off;
                let subtitle = if fraction > 0.0 {
                    format!(
                        "About {} more on a full charge.",
                        format::format_duration(gain * 3_600.0)
                    )
                } else {
                    "No saving measured yet; heavy work under saver can hide it.".to_owned()
                };
                group.add(&row(
                    "Saving",
                    &subtitle,
                    &format!("{:.0} %", fraction * 100.0),
                ));
            }
        }
        (None, Some(off)) => {
            group.add(&row(
                "Not used in this period",
                "Turn on Power Saver from the quick settings to compare.",
                &format!("{off:.1} W"),
            ));
        }
        (Some(on), None) => {
            group.add(&row("Always on in this period", "", &format!("{on:.1} W")));
        }
        (None, None) => {
            group.add(&row(
                "Collecting",
                "Battery saver tracking started with this version.",
                "",
            ));
        }
    }
    group
}

fn apps_group(breakdown: &AppBreakdown, names: &mut AppNames) -> adw::PreferencesGroup {
    let group = group(
        "What used your battery",
        "Estimated on battery: the draw above idle is split by each app's CPU time. \
         Screen and idle draw is shown separately, GPU work is not attributed, and \
         programs started from a terminal count toward the terminal.",
    );

    if breakdown.apps.is_empty() || breakdown.total_wh <= 0.0 {
        group.add(&row(
            "Collecting",
            "App usage appears after some time on battery with the updated background service.",
            "",
        ));
        return group;
    }

    // Merge ids that resolve to the same app (e.g. two Chrome launchers).
    let mut merged: Vec<(AppLabel, f64, i64)> = Vec::new();
    let mut index_by_name: HashMap<String, usize> = HashMap::new();
    for entry in &breakdown.apps {
        let label = names.resolve(&entry.app);
        match index_by_name.get(&label.name) {
            Some(&index) => {
                merged[index].1 += entry.wh;
                merged[index].2 += entry.cpu_ms;
            }
            None => {
                index_by_name.insert(label.name.clone(), merged.len());
                merged.push((label, entry.wh, entry.cpu_ms));
            }
        }
    }
    merged.sort_by(|a, b| b.1.total_cmp(&a.1));

    let total = breakdown.total_wh;
    let mut other = (0.0, 0_i64);
    for (rank, (label, wh, cpu_ms)) in merged.into_iter().enumerate() {
        if rank >= TOP_APPS {
            other.0 += wh;
            other.1 += cpu_ms;
            continue;
        }
        group.add(&app_row(&label, wh, cpu_ms, total));
    }
    if other.0 > 0.0 {
        let label = AppLabel {
            name: "Other".to_owned(),
            icon: None,
            icon_name: Some("view-more-symbolic".to_owned()),
        };
        group.add(&app_row(&label, other.0, other.1, total));
    }

    if let Some(baseline) = breakdown.baseline_w {
        group.add(&row(
            "Measured on battery",
            &format!(
                "{} with app data; idle floor {baseline:.1} W",
                format::format_duration(breakdown.covered_secs as f64)
            ),
            &format!("{total:.1} Wh"),
        ));
    }
    group
}

fn app_row(label: &AppLabel, wh: f64, cpu_ms: i64, total: f64) -> adw::ActionRow {
    let share = if total > 0.0 { wh / total } else { 0.0 };
    let cpu = if cpu_ms > 0 {
        format!(" · {} CPU", cpu_time(cpu_ms))
    } else {
        String::new()
    };
    let row = row(&label.name, &format!("{wh:.1} Wh{cpu}"), "");

    let image = match (&label.icon, &label.icon_name) {
        (Some(icon), _) => gtk::Image::from_gicon(icon),
        (None, Some(name)) => gtk::Image::from_icon_name(name),
        (None, None) => gtk::Image::from_icon_name("application-x-executable-symbolic"),
    };
    image.set_pixel_size(32);
    row.add_prefix(&image);

    let bar = gtk::LevelBar::for_interval(0.0, 1.0);
    bar.set_value(share.clamp(0.0, 1.0));
    bar.set_size_request(90, -1);
    bar.set_valign(gtk::Align::Center);
    // Plain bar: the share is not a good/bad level.
    bar.remove_offset_value(Some(gtk::LEVEL_BAR_OFFSET_LOW));
    bar.remove_offset_value(Some(gtk::LEVEL_BAR_OFFSET_HIGH));
    bar.remove_offset_value(Some(gtk::LEVEL_BAR_OFFSET_FULL));

    let percent = gtk::Label::new(Some(&format!("{:.0} %", share * 100.0)));
    percent.add_css_class("numeric");
    percent.set_width_chars(5);
    percent.set_xalign(1.0);

    row.add_suffix(&bar);
    row.add_suffix(&percent);
    row
}

fn cpu_time(ms: i64) -> String {
    let secs = ms / 1_000;
    if secs < 60 {
        format!("{secs} s")
    } else if secs < 3_600 {
        format!("{} min", secs / 60)
    } else {
        format!("{} h {} min", secs / 3_600, (secs % 3_600) / 60)
    }
}

#[derive(Clone)]
struct AppLabel {
    name: String,
    icon: Option<gio::Icon>,
    icon_name: Option<String>,
}

/// App id → display name and icon, from the installed `.desktop` files.
#[derive(Default)]
struct AppNames {
    installed: Option<HashMap<String, (String, Option<gio::Icon>)>>,
}

impl AppNames {
    fn resolve(&mut self, id: &str) -> AppLabel {
        let fixed = |name: &str, icon: &str| AppLabel {
            name: name.to_owned(),
            icon: None,
            icon_name: Some(icon.to_owned()),
        };
        match id {
            report::IDLE_ID => return fixed("Display & idle", "video-display-symbolic"),
            battmon::apps::SHELL_ID => return fixed("Desktop shell", "user-desktop-symbolic"),
            battmon::apps::SERVICES_ID => return fixed("System services", "emblem-system-symbolic"),
            battmon::apps::TERMINAL_ID => return fixed("Terminal sessions", "utilities-terminal-symbolic"),
            _ => {}
        }

        let installed = self.installed.get_or_insert_with(|| {
            gio::AppInfo::all()
                .into_iter()
                .filter_map(|info| {
                    let key = info.id()?.trim_end_matches(".desktop").to_ascii_lowercase();
                    Some((key, (info.display_name().to_string(), info.icon())))
                })
                .collect()
        });

        match installed.get(&id.to_ascii_lowercase()) {
            Some((name, icon)) => AppLabel {
                name: name.clone(),
                icon: icon.clone(),
                icon_name: None,
            },
            None => AppLabel {
                name: fallback_name(id),
                icon: None,
                icon_name: None,
            },
        }
    }
}

/// `org.gnome.Ptyxis` → `Ptyxis`, `google-chrome` → `google-chrome`.
fn fallback_name(id: &str) -> String {
    if id.contains('.') {
        id.rsplit('.').next().unwrap_or(id).to_owned()
    } else {
        id.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hours_and_cpu_time_are_compact() {
        assert_eq!(hours(0.01), "0 h");
        assert_eq!(hours(4.26), "4.3 h");
        assert_eq!(hours(12.4), "12 h");
        assert_eq!(cpu_time(45_000), "45 s");
        assert_eq!(cpu_time(600_000), "10 min");
        assert_eq!(cpu_time(5_400_000), "1 h 30 min");
    }

    #[test]
    fn fallback_names_drop_reverse_dns() {
        assert_eq!(fallback_name("org.gnome.Ptyxis"), "Ptyxis");
        assert_eq!(fallback_name("battmond"), "battmond");
    }
}
