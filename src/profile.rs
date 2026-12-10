//! Active power profile (battery saver) for the daemon.
//!
//! The authority is the power-profiles D-Bus API (`ActiveProfile`), served by
//! power-profiles-daemon or, on Fedora, tuned-ppd. It is queried through
//! `busctl`, which ships with systemd, so the daemon needs no D-Bus crate.
//!
//! `/etc/tuned/ppd_base_profile` is *not* enough: GNOME's "power saver on low
//! battery" uses a profile hold, which changes the active profile without
//! touching that file. tuned does rewrite `/etc/tuned/active_profile` on every
//! switch, holds included, so that file is read every tick purely as a cheap
//! change detector; when it changes, D-Bus is asked again straight away.

use crate::model::PowerProfile;
use std::path::PathBuf;
use std::process::{Command, Stdio};

/// Forces a profile name and skips D-Bus entirely (tests, fixtures).
pub const PROFILE_ENV: &str = "BATTMON_PROFILE";

/// A file whose contents change whenever tuned switches profile.
const TUNED_ACTIVE_PROFILE: &str = "/etc/tuned/active_profile";

/// D-Bus names, newest first.
const BUSES: [(&str, &str, &str); 2] = [
    (
        "org.freedesktop.UPower.PowerProfiles",
        "/org/freedesktop/UPower/PowerProfiles",
        "org.freedesktop.UPower.PowerProfiles",
    ),
    (
        "net.hadess.PowerProfiles",
        "/net/hadess/PowerProfiles",
        "net.hadess.PowerProfiles",
    ),
];

#[derive(Debug, Clone)]
pub struct ProfileSource {
    forced: Option<PowerProfile>,
    watch: Option<PathBuf>,
}

impl Default for ProfileSource {
    fn default() -> Self {
        Self::from_env()
    }
}

impl ProfileSource {
    pub fn from_env() -> Self {
        let forced = std::env::var(PROFILE_ENV)
            .ok()
            .filter(|value| !value.is_empty())
            .map(|value| PowerProfile::parse(&value));
        let watch = PathBuf::from(TUNED_ACTIVE_PROFILE);
        Self {
            forced,
            watch: watch.exists().then_some(watch),
        }
    }

    /// A source that always reports `profile`, for tests.
    pub fn fixed(profile: PowerProfile) -> Self {
        Self {
            forced: Some(profile),
            watch: None,
        }
    }

    /// Cheap token that changes when the profile probably changed. `None` when
    /// there is nothing to watch; callers then rely on periodic queries.
    pub fn watch_token(&self) -> Option<String> {
        let path = self.watch.as_ref()?;
        std::fs::read_to_string(path)
            .ok()
            .map(|raw| raw.trim().to_owned())
    }

    /// Ask D-Bus for the active profile. Costs one short-lived process, so
    /// the daemon calls it when a row is due or the watch token changed.
    pub fn query(&self) -> PowerProfile {
        if let Some(profile) = self.forced {
            return profile;
        }
        for (service, object, interface) in BUSES {
            let output = Command::new("busctl")
                .args([
                    "--system",
                    "--timeout=2",
                    "get-property",
                    service,
                    object,
                    interface,
                    "ActiveProfile",
                ])
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .output();
            if let Ok(output) = output
                && output.status.success()
            {
                let profile = PowerProfile::parse(&String::from_utf8_lossy(&output.stdout));
                if profile != PowerProfile::Unknown {
                    return profile;
                }
            }
        }
        PowerProfile::Unknown
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_source_never_spawns_busctl() {
        let source = ProfileSource::fixed(PowerProfile::PowerSaver);
        assert_eq!(source.query(), PowerProfile::PowerSaver);
        assert_eq!(source.watch_token(), None);
    }
}
