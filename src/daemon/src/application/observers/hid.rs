// SPDX-License-Identifier: GPL-3.0-or-later
use anyhow::Result;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;

use crate::application::usecases::registry::registration;
use crate::application::usecases::registry::runtime;
use crate::domain::plugin::MatchScope;
use crate::domain::registry::identity::normalize_hid_path;
use crate::infrastructure::drivers::transports::hid::physical_path_stem;
use crate::util::backoff::{respawn_wait, FailureStreak};
use crate::{
    application::state::{AppState, HidTrackingEntry},
    domain::device::Device,
    domain::registry::observers::discovery::{DiscoveryHandle, TransportScanner},
};
use halod_shared::ids::DeviceId;

const MAX_ENUMERATION_BACKOFF: Duration = Duration::from_secs(30);

async fn back_off(streak: &mut Option<FailureStreak>) {
    let wait = respawn_wait(FailureStreak::record_in(streak, Instant::now()));
    tokio::time::sleep(wait.min(MAX_ENUMERATION_BACKOFF)).await;
}

/// Background service driven from `main`: re-enumerates HID devices every 2 s,
/// adding newly connected devices and removing disconnected ones. Backs off
/// exponentially after repeated failures (e.g. post-suspend).
pub async fn hotplug_monitor(app: Arc<AppState>) {
    let mut streak: Option<FailureStreak> = None;
    loop {
        tokio::time::sleep(Duration::from_secs(2)).await;

        let live: Vec<HidDeviceInfo> = match tokio::task::spawn_blocking(|| {
            hidapi::HidApi::new().map(|api| api.device_list().map(HidDeviceInfo::from).collect())
        })
        .await
        {
            Ok(Ok(v)) => {
                streak = None;
                v
            }
            Ok(Err(e)) => {
                if streak.is_none() {
                    log::debug!("HID enumeration failed: {e}");
                } else {
                    log::warn!("HID enumeration failed again: {e}");
                }
                back_off(&mut streak).await;
                continue;
            }
            Err(e) => {
                log::warn!("HID enumeration task panicked: {e}");
                back_off(&mut streak).await;
                continue;
            }
        };

        let live_keys: HashSet<String> = live
            .iter()
            .map(|i| hid_key(i.vid, i.pid, &i.serial, &i.path))
            .collect();
        let tracked_keys: HashSet<String> = app.hid.keys().await;
        let live_paths: HashSet<String> =
            live.iter().map(|i| normalize_hid_path(&i.path)).collect();
        app.registry
            .retain_init_rejections(|path| live_paths.contains(path));

        for key in tracked_keys
            .difference(&live_keys)
            .cloned()
            .collect::<Vec<_>>()
        {
            handle_hid_key_removed(Arc::clone(&app), key).await;
        }

        // Re-snapshot so a key freed this cycle can be re-added in the same pass.
        let tracked_keys: HashSet<String> = app.hid.keys().await;

        let revision = app.device_registry.revision();
        let picked = pick_hid_devices(|probe| app.registry.match_scope(probe), &live);
        for (info, idx) in devices_to_register(&picked, &tracked_keys) {
            let serial_opt = (!info.serial.is_empty()).then_some(info.serial.as_str());
            add_hid_device(
                &app,
                info.vid,
                info.pid,
                &info.path,
                serial_opt,
                idx,
                info.usage_page,
                info.usage,
                Some(info.iface),
            )
            .await;
        }
        runtime::topology_changed_since(&app, revision).await;
    }
}

async fn discover(app: Arc<AppState>) -> Result<()> {
    let entries: Vec<HidDeviceInfo> = match tokio::task::spawn_blocking(|| {
        hidapi::HidApi::new().map(|api| api.device_list().map(HidDeviceInfo::from).collect())
    })
    .await
    {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => {
            log::error!("Failed to initialize HIDAPI: {e}");
            return Ok(());
        }
        Err(e) => {
            log::error!("HID discover: spawn_blocking panicked: {e}");
            return Ok(());
        }
    };

    // Skip already-registered devices so a rescan never opens a second handle to
    // hardware in use (a rival listener corrupts HID++ messaging for both).
    let tracked_keys: HashSet<String> = app.hid.keys().await;
    let picked = pick_hid_devices(|probe| app.registry.match_scope(probe), &entries);
    for (info, idx) in devices_to_register(&picked, &tracked_keys) {
        log::debug!(
            "Checking HID {:04x}:{:04x} path={} iface={}",
            info.vid,
            info.pid,
            info.path,
            info.iface
        );
        let serial = (!info.serial.is_empty()).then_some(info.serial.as_str());
        add_hid_device(
            &app,
            info.vid,
            info.pid,
            &info.path,
            serial,
            idx,
            info.usage_page,
            info.usage,
            Some(info.iface),
        )
        .await;
    }

    Ok(())
}

pub(crate) const SCANNER: TransportScanner = TransportScanner {
    name: "HID",
    detail: halod_shared::types::DiscoveryDetail::Hid,
    platform: None,
    scan: |app| {
        Box::pin(async move {
            if let Err(e) = discover(app).await {
                log::error!("HID discovery failed: {e}");
            }
        })
    },
};

/// Owned snapshot of a single enumerated HID collection.
///
/// On Windows one USB interface can expose several collections, each a separate
/// entry sharing vid/pid/iface/serial but differing by `usage_page`/`usage`.
struct HidDeviceInfo {
    vid: u16,
    pid: u16,
    path: String,
    iface: i32,
    serial: String,
    usage_page: u16,
    usage: u16,
}

impl From<&hidapi::DeviceInfo> for HidDeviceInfo {
    fn from(i: &hidapi::DeviceInfo) -> Self {
        HidDeviceInfo {
            vid: i.vendor_id(),
            pid: i.product_id(),
            path: i.path().to_string_lossy().into_owned(),
            iface: i.interface_number(),
            serial: i
                .serial_number()
                .filter(|s| !s.is_empty())
                .map(String::from)
                .unwrap_or_default(),
            usage_page: i.usage_page(),
            usage: i.usage(),
        }
    }
}

/// Resolve enumerated HID entries to one entry per physical device,
/// keyed by [`hid_key`].
///
/// Keeps entries `match_scope` recognises. When several collections of one
/// physical device are recognised, the first matched by a spec naming its
/// product wins over vendor-wide matches. Result order follows enumeration
/// first-occurrence so device `idx` assignment stays stable.
fn pick_hid_devices(
    match_scope: impl Fn(&DiscoveryHandle<'_>) -> Option<MatchScope>,
    entries: &[HidDeviceInfo],
) -> Vec<&HidDeviceInfo> {
    let make_probe = |e: &HidDeviceInfo| DiscoveryHandle::Hid {
        vid: e.vid,
        pid: e.pid,
        path: "",
        serial: None,
        idx: 0,
        usage_page: e.usage_page,
        usage: e.usage,
        interface_number: Some(e.iface),
    };

    let mut order: Vec<String> = Vec::new();
    let mut best: HashMap<String, (MatchScope, &HidDeviceInfo)> = HashMap::new();

    for e in entries {
        let Some(scope) = match_scope(&make_probe(e)) else {
            continue;
        };
        let key = hid_key(e.vid, e.pid, &e.serial, &e.path);
        match best.get(&key) {
            None => {
                order.push(key.clone());
                best.insert(key, (scope, e));
            }
            Some((kept, _)) if scope > *kept => {
                best.insert(key, (scope, e));
            }
            Some(_) => {}
        }
    }

    order.into_iter().map(|key| best[&key].1).collect()
}

/// Tracking key of one physical HID device: `vid:pid:serial`, or for a device
/// that reports no serial, `vid:pid:` followed by its [`physical_path_stem`].
pub(crate) fn hid_key(vid: u16, pid: u16, serial: &str, path: &str) -> String {
    if serial.is_empty() {
        format!("{vid:04x}:{pid:04x}:{}", physical_path_stem(path))
    } else {
        format!("{vid:04x}:{pid:04x}:{serial}")
    }
}

/// From the picker's output, the entries not already tracked, each tagged with
/// the device index it should receive. Filtering out tracked devices avoids
/// registering a second `Device` (and rival listener) for open hardware; indices
/// continue past the tracked devices of the same `(vid, pid)` so IDs stay unique.
fn devices_to_register<'a>(
    picked: &[&'a HidDeviceInfo],
    tracked_keys: &HashSet<String>,
) -> Vec<(&'a HidDeviceInfo, usize)> {
    let mut counts: HashMap<(u16, u16), usize> = tracked_keys
        .iter()
        .filter_map(|k| {
            let mut p = k.splitn(3, ':');
            let vid = u16::from_str_radix(p.next()?, 16).ok()?;
            let pid = u16::from_str_radix(p.next()?, 16).ok()?;
            Some((vid, pid))
        })
        .fold(HashMap::new(), |mut m, k| {
            *m.entry(k).or_insert(0) += 1;
            m
        });

    let mut out = Vec::new();
    for &info in picked {
        if tracked_keys.contains(&hid_key(info.vid, info.pid, &info.serial, &info.path)) {
            continue;
        }
        let counter = counts.entry((info.vid, info.pid)).or_insert(0);
        let idx = *counter;
        *counter += 1;
        out.push((info, idx));
    }
    out
}

/// Handles a HID key that has disappeared from the enumeration.
///
pub(crate) async fn handle_hid_key_removed(app: Arc<AppState>, key: String) {
    let entry = app.hid.untrack(&key).await;
    if let Some(HidTrackingEntry::Primary(arcs)) = entry {
        // Children a receiver registered after it was tracked (a paired device
        // that woke later) share its worker and die with it.
        let owned_children = {
            let tracked: HashSet<&DeviceId> = arcs.iter().map(|d| d.id()).collect();
            let mut owners = app.device_registry.children.lock().await;
            let owned: HashSet<DeviceId> = tracked
                .iter()
                .filter_map(|id| owners.remove(*id))
                .flatten()
                .collect();
            for children in owners.values_mut() {
                children.retain(|id| !tracked.contains(id) && !owned.contains(id));
            }
            owned
        };
        let to_close: Vec<Arc<dyn Device>> = {
            let mut devs = app.device_registry.write().await;
            let closing: Vec<_> = devs
                .iter()
                .filter(|d| {
                    arcs.iter().any(|a| Arc::ptr_eq(a, d)) || owned_children.contains(d.id())
                })
                .cloned()
                .collect();
            devs.retain(|d| !closing.iter().any(|c| Arc::ptr_eq(c, d)));
            closing
        };
        let mut should_rescan_controllers = false;
        for device in &to_close {
            if device.wire_connection_type().await
                == Some(halod_shared::types::ConnectionType::Wired)
            {
                should_rescan_controllers = true;
                break;
            }
        }
        // Children register after their root, so reverse order closes them first.
        for d in to_close.iter().rev() {
            registration::close_device(&app, d).await;
        }
        log::info!("Hotplug: removed device(s) for key {key}");
        runtime::topology_changed(&app).await;

        // The device may now be available through its paired receiver, whose
        // pairing table only shows the slot once the cable is gone — rescan
        // every controller after a short delay.
        if should_rescan_controllers {
            let app2 = Arc::clone(&app);
            tokio::spawn(async move {
                if let Err(e) = async {
                    tokio::time::sleep(tokio::time::Duration::from_secs(2)).await;
                    let revision = app2.device_registry.revision();
                    let controllers: Vec<Arc<dyn Device>> = app2
                        .device_registry
                        .read()
                        .await
                        .iter()
                        .filter(|d| d.as_controller().is_some())
                        .cloned()
                        .collect();
                    for ctrl_dev in controllers {
                        if let Some(ctrl) = ctrl_dev.as_controller() {
                            let children = ctrl.rescan_children().await;
                            for child in children {
                                registration::register_device(&app2, child).await;
                            }
                        }
                    }
                    runtime::topology_changed_since(&app2, revision).await;
                    Ok::<_, anyhow::Error>(())
                }
                .await
                {
                    log::error!("controller rescan task failed: {e}");
                }
            });
        }
    }
}

/// Creates, initializes, and registers one HID device (plus any hub children).
///
/// The new device is registered as a `Primary` entry. Wired/wireless duplicate
/// arbitration is handled by the central plugin registration lifecycle.
#[allow(clippy::too_many_arguments)] // HID identity and usage tuple comes directly from hidapi
async fn add_hid_device(
    app: &Arc<AppState>,
    vid: u16,
    pid: u16,
    path: &str,
    serial: Option<&str>,
    idx: usize,
    usage_page: u16,
    usage: u16,
    interface_number: Option<i32>,
) {
    let handle = DiscoveryHandle::Hid {
        vid,
        pid,
        path,
        serial,
        idx,
        usage_page,
        usage,
        interface_number,
    };
    // Scoped-plugin gate: under `PluginSet`, only in-scope handles (the
    // changed plugins' hardware) register. A scoped device otherwise goes
    // through the same register → children → track flow as a normal one, so a
    // re-enabled plugin gets its children and HID tracking too — only the
    // native-eviction below and skipping the TransportSwitchable adoption are
    // scoped-specific.
    let scoped = {
        use crate::domain::registry::observers::discovery::DiscoveryScope;
        match &*app.discovery_scope.read().await {
            DiscoveryScope::PluginSet { filter, .. } => {
                if !filter.matches(&handle) {
                    return;
                }
                true
            }
            DiscoveryScope::Clean | DiscoveryScope::Full => false,
        }
    };

    let Some(impl_) = app.registry.make_device(app, &handle) else {
        return;
    };
    let key = hid_key(vid, pid, serial.unwrap_or(""), path);

    let _ = scoped;

    registration::release_wireless_twin(app, impl_.id()).await;

    // Register as a new primary device via the centralised registration lifecycle.
    if !registration::register_device_and_children(app, impl_.clone()).await {
        return;
    }

    // Collect the parent and all devices registered after it in a single lock
    // to avoid a TOCTOU race with the hotplug monitor. Find the parent by Arc
    // pointer equality rather than a stale index.
    let arcs: Vec<Arc<dyn Device>> = {
        let devs = app.device_registry.read().await;
        match devs.iter().position(|d| Arc::ptr_eq(d, &impl_)) {
            Some(pos) => devs[pos..].to_vec(),
            None => return,
        }
    };
    app.hid.track(key, HidTrackingEntry::Primary(arcs)).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{app_with, MockDevice};
    use std::sync::atomic::Ordering;

    const RECEIVER_A_SHORT: &str =
        "\\\\?\\HID#VID_046D&PID_C547&MI_02&Col01#b&3090b098&0&0000#{4d1e55b2-f16f-11cf-88cb-001111000030}";
    const RECEIVER_A_LONG: &str =
        "\\\\?\\HID#VID_046D&PID_C547&MI_02&Col02#b&3090b098&0&0001#{4d1e55b2-f16f-11cf-88cb-001111000030}";
    const RECEIVER_B_SHORT: &str =
        "\\\\?\\HID#VID_046D&PID_C547&MI_02&Col01#d&28800fc7&0&0000#{4d1e55b2-f16f-11cf-88cb-001111000030}";

    fn entry(path: &str, serial: &str, usage: u16) -> HidDeviceInfo {
        HidDeviceInfo {
            vid: 0x046d,
            pid: 0xc547,
            path: path.into(),
            iface: 2,
            serial: serial.into(),
            usage_page: 0xff00,
            usage,
        }
    }

    #[test]
    fn serial_less_twins_get_distinct_keys_and_a_serial_wins_over_the_path() {
        assert_ne!(
            hid_key(0x046d, 0xc547, "", RECEIVER_A_SHORT),
            hid_key(0x046d, 0xc547, "", RECEIVER_B_SHORT)
        );
        assert_eq!(
            hid_key(0x046d, 0xc547, "S1", RECEIVER_A_SHORT),
            hid_key(0x046d, 0xc547, "S1", RECEIVER_B_SHORT)
        );
    }

    #[test]
    fn picker_registers_both_serial_less_receivers_once_each() {
        let entries = [
            entry(RECEIVER_A_LONG, "", 2),
            entry(RECEIVER_A_SHORT, "", 1),
            entry(RECEIVER_B_SHORT, "", 1),
        ];
        let short_only = |probe: &DiscoveryHandle<'_>| {
            matches!(probe, DiscoveryHandle::Hid { usage: 1, .. }).then_some(MatchScope::Product)
        };
        let picked = pick_hid_devices(short_only, &entries);
        let paths: Vec<&str> = picked.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(paths, [RECEIVER_A_SHORT, RECEIVER_B_SHORT]);

        let registered = devices_to_register(&picked, &HashSet::new());
        let idx: Vec<usize> = registered.iter().map(|(_, idx)| *idx).collect();
        assert_eq!(idx, [0, 1]);

        let tracked: HashSet<String> = [hid_key(0x046d, 0xc547, "", RECEIVER_A_LONG)].into();
        let late = devices_to_register(&picked, &tracked);
        assert_eq!(late.len(), 1);
        assert_eq!(late[0].0.path, RECEIVER_B_SHORT);
        assert_eq!(late[0].1, 1);
    }

    #[test]
    fn picker_prefers_the_collection_a_product_spec_matches() {
        let node = "/dev/hidraw7";
        let collection = |usage| HidDeviceInfo {
            vid: 0x046d,
            pid: 0xc354,
            path: node.into(),
            iface: 0,
            serial: String::new(),
            usage_page: 0xff43,
            usage,
        };
        let entries = [collection(0x1a02), collection(0x1a08), collection(0x0001)];
        let scope = |probe: &DiscoveryHandle<'_>| match probe {
            DiscoveryHandle::Hid { usage: 0x1a02, .. } => Some(MatchScope::VendorWide),
            DiscoveryHandle::Hid { usage: 0x1a08, .. } => Some(MatchScope::Product),
            _ => None,
        };
        let picked = pick_hid_devices(scope, &entries);
        assert_eq!(picked.len(), 1);
        assert_eq!(picked[0].usage, 0x1a08);

        let vendor_wide_only = |probe: &DiscoveryHandle<'_>| {
            scope(probe).filter(|scope| *scope == MatchScope::VendorWide)
        };
        let picked = pick_hid_devices(vendor_wide_only, &entries);
        assert_eq!(picked.len(), 1);
        assert_eq!(picked[0].usage, 0x1a02);
    }

    #[tokio::test]
    async fn removing_a_hid_key_closes_children_registered_after_tracking() {
        let root = Arc::new(MockDevice::new("logitech-c547"));
        let late_child = Arc::new(MockDevice::new("logitech-6B3DD4CD"));
        let unrelated = Arc::new(MockDevice::new("other"));
        let app = app_with(vec![root.clone()]);
        app.hid
            .track(
                "046d:c547:".into(),
                HidTrackingEntry::Primary(vec![root.clone()]),
            )
            .await;
        {
            let mut devices = app.device_registry.write().await;
            devices.push(late_child.clone());
            devices.push(unrelated.clone());
        }
        app.device_registry
            .children
            .lock()
            .await
            .entry("logitech-c547".parse().unwrap())
            .or_default()
            .insert("logitech-6B3DD4CD".parse().unwrap());

        handle_hid_key_removed(Arc::clone(&app), "046d:c547:".into()).await;

        let remaining: Vec<DeviceId> = app
            .device_registry
            .read()
            .await
            .iter()
            .map(|d| d.id().to_owned())
            .collect();
        assert_eq!(remaining, vec!["other".to_owned()]);
        assert!(root.closed.load(Ordering::SeqCst));
        assert!(late_child.closed.load(Ordering::SeqCst));
        assert!(!unrelated.closed.load(Ordering::SeqCst));
        assert!(app
            .device_registry
            .children
            .lock()
            .await
            .get("logitech-c547")
            .is_none());
    }
}
