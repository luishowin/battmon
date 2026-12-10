//! Per-app CPU time from systemd's cgroup tree, for the "what used your
//! battery" estimate.
//!
//! GNOME launches every app in its own `app-…scope` under the user manager's
//! `app.slice`, and cgroup v2 keeps a cumulative `usage_usec` for each one in
//! `cpu.stat`, readable without root. The daemon reads those counters once per
//! stored sample and records how much each app's counter moved.
//!
//! Linux has no per-app energy counter, so CPU time is the proxy: it is what
//! drives package power on a laptop. GPU, screen and radios are not attributed
//! to apps here.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

/// Overrides the cgroup2 mount point (tests).
pub const CGROUP_ENV: &str = "BATTMON_CGROUP_ROOT";
const DEFAULT_CGROUP_ROOT: &str = "/sys/fs/cgroup";

/// Bucket for the user session: GNOME Shell, the compositor, portals.
pub const SHELL_ID: &str = "@shell";
/// Bucket for system services and the user's background services.
pub const SERVICES_ID: &str = "@services";
/// Tabs of a VTE terminal whose app cannot be told from the unit name.
pub const TERMINAL_ID: &str = "@terminal";

/// Where the counters live on this machine.
#[derive(Debug, Clone, Default)]
pub struct CgroupLayout {
    /// `…/user@UID.service/app.slice`: one child per app.
    pub app_slice: Option<PathBuf>,
    /// Read as single buckets.
    pub buckets: Vec<(PathBuf, &'static str)>,
}

impl CgroupLayout {
    /// Discover the layout for the current user.
    pub fn discover() -> Self {
        match std::env::var_os(CGROUP_ENV) {
            Some(root) if !root.is_empty() => Self::scan(Path::new(&root), None),
            _ => {
                let root = Path::new(DEFAULT_CGROUP_ROOT);
                Self::scan(root, own_user_service(root))
            }
        }
    }

    /// Build the layout under `root`. `user_service` is the
    /// `user@UID.service` directory when known; otherwise the first one found
    /// is used.
    pub fn scan(root: &Path, user_service: Option<PathBuf>) -> Self {
        let user_service = user_service.or_else(|| first_user_service(root));

        let mut buckets = Vec::new();
        let mut app_slice = None;
        if let Some(user) = &user_service {
            let apps = user.join("app.slice");
            if apps.is_dir() {
                app_slice = Some(apps);
            }
            buckets.push((user.join("session.slice"), SHELL_ID));
            buckets.push((user.join("background.slice"), SERVICES_ID));
        }
        buckets.push((root.join("system.slice"), SERVICES_ID));
        buckets.retain(|(path, _)| path.join("cpu.stat").exists());

        Self { app_slice, buckets }
    }

    /// Cumulative CPU time per cgroup, keyed by cgroup path.
    pub fn read(&self) -> Vec<(PathBuf, String, u64)> {
        let mut out = Vec::new();

        if let Some(slice) = &self.app_slice
            && let Ok(entries) = fs::read_dir(slice)
        {
            for entry in entries.flatten() {
                let path = entry.path();
                if !path.is_dir() {
                    continue;
                }
                let Some(unit) = path.file_name().and_then(|name| name.to_str()) else {
                    continue;
                };
                let Some(app) = app_id_from_unit(unit) else {
                    continue;
                };
                if let Some(usec) = usage_usec(&path) {
                    out.push((path.clone(), app, usec));
                }
            }
        }

        for (path, id) in &self.buckets {
            if let Some(usec) = usage_usec(path) {
                out.push((path.clone(), (*id).to_owned(), usec));
            }
        }
        out
    }
}

/// Turns cumulative counters into per-interval deltas, merged by app id.
#[derive(Debug, Default)]
pub struct CpuTracker {
    last: HashMap<PathBuf, u64>,
    primed: bool,
}

impl CpuTracker {
    /// CPU milliseconds used by each app since the previous call.
    ///
    /// The first call only primes the counters. After that, a cgroup that was
    /// not there last time started during the interval, so all of its usage
    /// counts. A counter that went backwards (cgroup recreated under the same
    /// name) counts from zero.
    pub fn deltas(&mut self, readings: Vec<(PathBuf, String, u64)>) -> Vec<(String, i64)> {
        let mut per_app: HashMap<String, u64> = HashMap::new();
        let mut next = HashMap::with_capacity(readings.len());

        for (path, app, usec) in readings {
            let delta = match self.last.get(&path) {
                Some(&previous) if usec >= previous => usec - previous,
                Some(_) => usec,
                None if self.primed => usec,
                None => 0,
            };
            if delta > 0 {
                *per_app.entry(app).or_default() += delta;
            }
            next.insert(path, usec);
        }

        self.last = next;
        self.primed = true;

        let mut out: Vec<(String, i64)> = per_app
            .into_iter()
            .map(|(app, usec)| (app, i64::try_from(usec / 1_000).unwrap_or(i64::MAX)))
            .filter(|(_, ms)| *ms > 0)
            .collect();
        out.sort();
        out
    }
}

/// Map a systemd unit name to an application id.
///
/// Follows the XDG naming convention for app units:
/// `app[-<launcher>]-<ApplicationID>-<RANDOM>.scope`,
/// `app[-<launcher>]-<ApplicationID>[@<RANDOM>].service` and
/// `app[-<launcher>]-<ApplicationID>.slice`. Dashes inside the id are escaped
/// as `\x2d`, so splitting on raw `-` is safe before unescaping.
pub fn app_id_from_unit(unit: &str) -> Option<String> {
    let (stem, kind) = unit.rsplit_once('.')?;
    if !matches!(kind, "scope" | "service" | "slice") {
        return None;
    }

    let stem = stem.split('@').next().unwrap_or(stem);
    if stem.is_empty() {
        return None;
    }

    // Terminal tabs run in their own scopes; count them toward the terminal.
    if stem.starts_with("ptyxis-spawn-") {
        return Some("org.gnome.Ptyxis".to_owned());
    }
    if stem.starts_with("vte-spawn-") {
        return Some(TERMINAL_ID.to_owned());
    }
    // D-Bus activated apps: `dbus-:1.2-org.gnome.Nautilus@5.service`.
    if let Some(rest) = stem.strip_prefix("dbus-:") {
        let (_, name) = rest.split_once('-')?;
        return (!name.is_empty()).then(|| unescape(name));
    }

    let raw = match stem.strip_prefix("app-") {
        None => stem.trim_start_matches('_'),
        Some(rest) => {
            let parts: Vec<&str> = rest.split('-').collect();
            let id = match (kind, parts.as_slice()) {
                // launcher, id, random
                ("scope", [_, id, _]) => *id,
                // id, random
                ("scope", [id, _]) => *id,
                (_, [.., id]) => *id,
                _ => return None,
            };
            id
        }
    };

    let id = unescape(raw);
    let id = id.strip_suffix(".desktop").unwrap_or(&id).to_owned();
    (!id.is_empty()).then_some(id)
}

/// Undo systemd's `\xNN` escaping.
fn unescape(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'\\'
            && bytes.get(index + 1) == Some(&b'x')
            && let Some(hex) = raw.get(index + 2..index + 4)
            && let Ok(byte) = u8::from_str_radix(hex, 16)
        {
            out.push(byte);
            index += 4;
            continue;
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn usage_usec(cgroup: &Path) -> Option<u64> {
    let stat = fs::read_to_string(cgroup.join("cpu.stat")).ok()?;
    stat.lines()
        .find_map(|line| line.strip_prefix("usage_usec "))
        .and_then(|value| value.trim().parse().ok())
}

/// `user@UID.service` from this process's own cgroup path.
fn own_user_service(root: &Path) -> Option<PathBuf> {
    let raw = fs::read_to_string("/proc/self/cgroup").ok()?;
    let path = raw.lines().find_map(|line| line.strip_prefix("0::"))?;

    let mut out = root.to_path_buf();
    for component in path.trim().trim_start_matches('/').split('/') {
        out.push(component);
        if component.starts_with("user@") && component.ends_with(".service") {
            return Some(out);
        }
    }
    None
}

fn first_user_service(root: &Path) -> Option<PathBuf> {
    let mut slices: Vec<PathBuf> = fs::read_dir(root.join("user.slice"))
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("user-") && name.ends_with(".slice"))
        })
        .collect();
    slices.sort();

    for slice in slices {
        let Ok(entries) = fs::read_dir(&slice) else {
            continue;
        };
        let found = entries.flatten().map(|entry| entry.path()).find(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("user@") && name.ends_with(".service"))
        });
        if found.is_some() {
            return found;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unit_names_map_to_app_ids() {
        let cases = [
            ("app-gnome-google\\x2dchrome-5241.scope", Some("google-chrome")),
            ("app-com.google.Chrome-5241.scope", Some("com.google.Chrome")),
            ("app-gnome-ai.opencode.desktop-77806.scope", Some("ai.opencode")),
            ("app-flatpak-org.gnome.Maps-1234.scope", Some("org.gnome.Maps")),
            ("app-gnome-org.gnome.Ptyxis-99.scope", Some("org.gnome.Ptyxis")),
            ("app-gnome\\x2dsession\\x2dmanager.slice", Some("gnome-session-manager")),
            ("app-cgroupify.slice", Some("cgroupify")),
            ("app-gnome-org.gnome.Evolution\\x2dalarm\\x2dnotify-3000.scope", Some("org.gnome.Evolution-alarm-notify")),
            ("app-org.gnome.Terminal@abc123.service", Some("org.gnome.Terminal")),
            ("battmond.service", Some("battmond")),
            ("dbus-:1.2-org.gnome.Nautilus@5.service", Some("org.gnome.Nautilus")),
            ("dbus-:1.20-org.a11y.atspi.Registry@0.service", Some("org.a11y.atspi.Registry")),
            ("ptyxis-spawn-34ef0f0d-0e4a-4854-8bd0-91d6bbb6bdcf.scope", Some("org.gnome.Ptyxis")),
            ("vte-spawn-34ef0f0d-0e4a-4854-8bd0-91d6bbb6bdcf.scope", Some(TERMINAL_ID)),
            ("_io.github.luishowin.Sam.service", Some("io.github.luishowin.Sam")),
            ("dbus.socket", None),
            ("cpu.stat", None),
            ("app-.scope", None),
        ];
        for (unit, expected) in cases {
            assert_eq!(app_id_from_unit(unit).as_deref(), expected, "{unit}");
        }
    }

    fn temp_root(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "battmon-cgroup-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }

    fn write_usage(dir: &Path, usec: u64) {
        fs::create_dir_all(dir).unwrap();
        fs::write(
            dir.join("cpu.stat"),
            format!("usage_usec {usec}\nuser_usec {usec}\nsystem_usec 0\n"),
        )
        .unwrap();
    }

    #[test]
    fn layout_reads_apps_and_buckets_and_tracker_reports_deltas() {
        let root = temp_root("layout");
        let user = root.join("user.slice/user-1000.slice/user@1000.service");
        let apps = user.join("app.slice");
        write_usage(&apps, 0);
        write_usage(&apps.join("app-gnome-google\\x2dchrome-5241.scope"), 1_000_000);
        write_usage(&apps.join("app-com.google.Chrome-5241.scope"), 0);
        write_usage(&user.join("session.slice"), 500_000);
        write_usage(&root.join("system.slice"), 2_000_000);

        let layout = CgroupLayout::scan(&root, None);
        assert_eq!(layout.app_slice.as_deref(), Some(apps.as_path()));
        assert_eq!(layout.buckets.len(), 2, "background.slice is absent");

        let mut tracker = CpuTracker::default();
        assert!(tracker.deltas(layout.read()).is_empty(), "first read primes");

        write_usage(&apps.join("app-gnome-google\\x2dchrome-5241.scope"), 4_000_000);
        write_usage(&user.join("session.slice"), 700_000);
        write_usage(&apps.join("app-gnome-org.gnome.Ptyxis-77.scope"), 250_000);

        let deltas = tracker.deltas(layout.read());
        assert_eq!(
            deltas,
            vec![
                (SHELL_ID.to_owned(), 200),
                ("google-chrome".to_owned(), 3_000),
                // New since the last read: all of its usage counts.
                ("org.gnome.Ptyxis".to_owned(), 250),
            ]
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn counter_reset_counts_from_zero() {
        let mut tracker = CpuTracker::default();
        let path = PathBuf::from("/x/app-foo-1.scope");
        tracker.deltas(vec![(path.clone(), "foo".into(), 5_000_000)]);
        assert_eq!(
            tracker.deltas(vec![(path, "foo".into(), 2_000_000)]),
            vec![("foo".to_owned(), 2_000)]
        );
    }

    #[test]
    fn missing_root_is_empty() {
        let layout = CgroupLayout::scan(Path::new("/nonexistent/battmon/cgroup"), None);
        assert!(layout.app_slice.is_none());
        assert!(layout.read().is_empty());
    }
}
