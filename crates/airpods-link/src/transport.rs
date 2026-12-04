//! Transport abstraction: something that can find AirPods and open a
//! packet-oriented (L2CAP SEQPACKET) channel to a given PSM.
//!
//! A transport pumps the socket into a pair of tokio channels so that the
//! session loop can `select!` over several links without caring how the
//! bytes move. The `rx` side closes when the remote hangs up.

use std::future::Future;
use std::pin::Pin;

use tokio::sync::mpsc;

#[derive(Debug, thiserror::Error)]
pub enum LinkError {
    #[error("no paired AirPods found (pair them on the Setup tab first)")]
    NoDevice,
    #[error("adapter error: {0}")]
    Adapter(String),
    #[error("connect to PSM {psm:#06x} failed: {msg}")]
    Connect { psm: u16, msg: String },
    #[error("connect to PSM {0:#06x} timed out")]
    Timeout(u16),
    #[error("link closed")]
    Closed,
    #[error("ATT request timed out")]
    AttTimeout,
    #[error("ATT error response: request {request_opcode:#04x} handle {handle:#06x} code {code:#04x}")]
    AttError { request_opcode: u8, handle: u16, code: u8 },
    #[error("not connected")]
    NotConnected,
    #[error("{0}")]
    Other(String),
}

/// A bonded device as seen by the transport.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceEntry {
    pub mac: String,
    pub name: String,
    pub connected: bool,
    /// Advertises the AACP service UUID.
    pub is_airpods: bool,
    /// Bonded with this host (a device seen in a scan is listed but not paired).
    pub paired: bool,
}

/// What the Setup tab needs to know about this computer's Bluetooth.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HostStatus {
    /// `None` when a Bluetooth adapter was found, otherwise why not.
    pub adapter_error: Option<String>,
    /// The adapter in use (`hci0`), chosen by [`pick_adapter`].
    pub adapter_name: Option<String>,
    pub powered: bool,
    /// The adapter advertises Apple's vendor ID (`DeviceID = bluetooth:004C:...`).
    /// AirPods refuse the Hearing Health channel (PSM 31) without it.
    pub apple_identity: bool,
    /// Set when this process is not allowed to open an L2CAP socket.
    pub socket_error: Option<String>,
    pub paired_airpods: Vec<DeviceEntry>,
}

impl HostStatus {
    /// Nothing left to do on the Setup tab.
    pub fn ready(&self) -> bool {
        self.adapter_error.is_none()
            && self.apple_identity
            && self.socket_error.is_none()
            && !self.paired_airpods.is_empty()
    }
}

/// Same rule as `setup.sh`: the AACP UUID is only known once BlueZ has
/// talked to the device, so fall back to the name.
pub fn looks_like_airpods(d: &DeviceEntry) -> bool {
    d.is_airpods || d.name.to_ascii_lowercase().contains("airpods")
}

/// What [`pick_adapter`] needs to know about one Bluetooth adapter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdapterFacts {
    /// BlueZ name, `hci0`.
    pub name: String,
    /// `XX:XX:XX:XX:XX:XX`, empty if it could not be read.
    pub address: String,
    pub powered: bool,
    /// AirPods are paired with this adapter (or, when connecting, the
    /// device being connected to is).
    pub has_airpods: bool,
}

/// `hci10` sorts after `hci2`.
fn adapter_order(name: &str) -> (u32, &str) {
    let digits = name.trim_start_matches(|c: char| !c.is_ascii_digit());
    (digits.parse().unwrap_or(u32::MAX), name)
}

/// Choose which adapter to use and return its index in `adapters`.
///
/// `wanted` (the `OPENAIRCARE_ADAPTER` variable) names one by `hciN` or by
/// address and always wins. Otherwise an adapter that is switched on beats
/// one that is not (a built-in chip without firmware never powers up), then
/// one that already has the AirPods paired, then the lowest name.
pub fn pick_adapter(adapters: &[AdapterFacts], wanted: Option<&str>) -> Result<usize, LinkError> {
    if adapters.is_empty() {
        return Err(LinkError::Adapter("no Bluetooth adapter found".into()));
    }
    if let Some(wanted) = wanted.map(str::trim).filter(|w| !w.is_empty()) {
        return adapters
            .iter()
            .position(|a| a.name.eq_ignore_ascii_case(wanted) || a.address.eq_ignore_ascii_case(wanted))
            .ok_or_else(|| {
                let names: Vec<&str> = adapters.iter().map(|a| a.name.as_str()).collect();
                LinkError::Adapter(format!(
                    "OPENAIRCARE_ADAPTER={wanted} is not a Bluetooth adapter on this computer (found: {})",
                    names.join(", ")
                ))
            });
    }
    let best = adapters
        .iter()
        .enumerate()
        .min_by_key(|(_, a)| (!a.powered, !a.has_airpods, adapter_order(&a.name)))
        .map(|(i, _)| i);
    Ok(best.unwrap_or(0))
}

fn unsupported<T>() -> Result<T, LinkError> {
    Err(LinkError::Other("not supported by this Bluetooth backend".into()))
}

/// One open L2CAP channel.
pub struct Link {
    pub tx: mpsc::Sender<Vec<u8>>,
    pub rx: mpsc::Receiver<Vec<u8>>,
}

impl Link {
    pub async fn send(&self, sdu: &[u8]) -> Result<(), LinkError> {
        self.tx.send(sdu.to_vec()).await.map_err(|_| LinkError::Closed)
    }
}

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub trait Transport: Send + Sync {
    /// Human readable backend name for the UI ("BlueZ", "mock").
    fn name(&self) -> &'static str;

    /// List bonded devices, flagging AirPods (AACP UUID present).
    fn devices(&self) -> BoxFuture<'_, Result<Vec<DeviceEntry>, LinkError>>;

    /// Open an L2CAP SEQPACKET channel to `mac` on `psm`.
    fn connect<'a>(&'a self, mac: &'a str, psm: u16) -> BoxFuture<'a, Result<Link, LinkError>>;

    /// Drop the whole ACL link to `mac` (all channels). AirPods keep
    /// refusing PSM 31 once they closed it themselves until the link is
    /// re-established; the session calls this as a last resort.
    fn bounce<'a>(&'a self, mac: &'a str) -> BoxFuture<'a, Result<(), LinkError>>;

    /// Check the adapter, the Apple identity and the pairing for the Setup tab.
    fn host_status(&self) -> BoxFuture<'_, HostStatus> {
        Box::pin(async {
            HostStatus { adapter_error: Some("not supported by this Bluetooth backend".into()), ..Default::default() }
        })
    }

    /// Discover nearby devices for `secs` seconds and return the unpaired
    /// ones that look like AirPods (or, failing that, anything newly seen).
    fn scan(&self, _secs: u64) -> BoxFuture<'_, Result<Vec<DeviceEntry>, LinkError>> {
        Box::pin(async { unsupported() })
    }

    /// Pair with, trust and connect to `mac`.
    fn pair<'a>(&'a self, _mac: &'a str) -> BoxFuture<'a, Result<(), LinkError>> {
        Box::pin(async { unsupported() })
    }

    /// Remove the pairing with `mac`.
    fn forget<'a>(&'a self, _mac: &'a str) -> BoxFuture<'a, Result<(), LinkError>> {
        Box::pin(async { unsupported() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn adapter(name: &str, powered: bool, has_airpods: bool) -> AdapterFacts {
        let n = name.trim_start_matches("hci");
        AdapterFacts { name: name.into(), address: format!("00:11:22:33:44:{n:0>2}"), powered, has_airpods }
    }

    #[test]
    fn no_adapters_is_an_error() {
        assert!(matches!(pick_adapter(&[], None), Err(LinkError::Adapter(_))));
        assert!(matches!(pick_adapter(&[], Some("hci0")), Err(LinkError::Adapter(_))));
    }

    #[test]
    fn a_single_adapter_is_used_even_when_off() {
        assert_eq!(pick_adapter(&[adapter("hci0", false, false)], None).unwrap(), 0);
    }

    #[test]
    fn a_powered_adapter_beats_one_that_is_off() {
        // Built-in chip without firmware, plus a working dongle.
        let list = [adapter("hci0", false, false), adapter("hci1", true, false)];
        assert_eq!(pick_adapter(&list, None).unwrap(), 1);
        // Even when the AirPods were once paired with the dead one.
        let list = [adapter("hci0", false, true), adapter("hci1", true, false)];
        assert_eq!(pick_adapter(&list, None).unwrap(), 1);
    }

    #[test]
    fn paired_airpods_break_the_tie() {
        let list = [adapter("hci0", true, false), adapter("hci1", true, true)];
        assert_eq!(pick_adapter(&list, None).unwrap(), 1);
    }

    #[test]
    fn otherwise_the_lowest_name_wins_numerically() {
        let list = [adapter("hci10", true, false), adapter("hci2", true, false)];
        assert_eq!(pick_adapter(&list, None).unwrap(), 1);
    }

    #[test]
    fn the_override_wins_by_name_or_address() {
        let list = [adapter("hci0", true, true), adapter("hci1", false, false)];
        assert_eq!(pick_adapter(&list, Some("hci1")).unwrap(), 1);
        assert_eq!(pick_adapter(&list, Some(" HCI1 ")).unwrap(), 1);
        assert_eq!(pick_adapter(&list, Some("00:11:22:33:44:01")).unwrap(), 1);
        // Blank means unset.
        assert_eq!(pick_adapter(&list, Some("  ")).unwrap(), 0);
    }

    #[test]
    fn an_unknown_override_names_what_exists() {
        let list = [adapter("hci0", true, false)];
        let err = pick_adapter(&list, Some("hci7")).unwrap_err().to_string();
        assert!(err.contains("hci7") && err.contains("hci0"), "{err}");
    }
}
