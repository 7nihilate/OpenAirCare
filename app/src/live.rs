//! Live mode: the app is the whole session on the bootable USB image
//! (`live/` in the repository), switched on with `OPENAIRCARE_LIVE=1`.
//!
//! The image is read-only and already set up, so the Setup tab's password
//! actions are hidden, and with no desktop around it the app offers to shut
//! the computer down itself.

use std::ffi::OsStr;
use std::process::Command;

/// Set by the image's session launcher.
const LIVE_ENV: &str = "OPENAIRCARE_LIVE";

/// How often to look for a Bluetooth adapter while none is found, so a
/// dongle plugged in later is picked up without a click (seconds).
pub const ADAPTER_POLL_SECS: f64 = 3.0;

/// Time the session thread gets to send the "restore the buds" commands
/// before the computer goes down (seconds).
pub const POWER_DELAY_SECS: f64 = 0.8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PowerAction {
    ShutDown,
    Restart,
}

pub fn enabled() -> bool {
    flag_on(std::env::var_os(LIVE_ENV).as_deref())
}

/// Unset, empty and `0` mean off.
fn flag_on(value: Option<&OsStr>) -> bool {
    match value.and_then(OsStr::to_str) {
        Some(v) => !matches!(v.trim(), "" | "0"),
        None => value.is_some(),
    }
}

/// Ask systemd to power off or reboot. The local session user is allowed
/// to without a password. The error is worded for the user.
pub fn power(action: PowerAction) -> Result<(), String> {
    let verb = match action {
        PowerAction::ShutDown => "poweroff",
        PowerAction::Restart => "reboot",
    };
    log::info!("live: systemctl {verb}");
    match Command::new("systemctl").arg(verb).status() {
        Ok(status) if status.success() => Ok(()),
        Ok(status) => Err(format!("Could not {} the computer (systemctl {verb}: {status}). Hold the power button instead.", wording(action))),
        Err(e) => Err(format!("Could not {} the computer ({e}). Hold the power button instead.", wording(action))),
    }
}

fn wording(action: PowerAction) -> &'static str {
    match action {
        PowerAction::ShutDown => "shut down",
        PowerAction::Restart => "restart",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_flag_is_off_when_unset_empty_or_zero() {
        assert!(!flag_on(None));
        assert!(!flag_on(Some(OsStr::new(""))));
        assert!(!flag_on(Some(OsStr::new("0"))));
        assert!(!flag_on(Some(OsStr::new(" 0 "))));
        assert!(flag_on(Some(OsStr::new("1"))));
        assert!(flag_on(Some(OsStr::new("yes"))));
    }
}
