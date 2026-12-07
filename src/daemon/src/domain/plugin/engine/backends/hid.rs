// SPDX-License-Identifier: GPL-3.0-or-later
//! HID plugin transport backend: a byte-stream `Transport` opened from the
//! matched device's HID path.

use std::sync::Arc;

use anyhow::{bail, Result};

use crate::domain::plugin::engine::transport::{
    accept_spec, Discovery, PluginIo, PluginTransportDescriptor,
};
use crate::domain::plugin::manifest::{DeviceSpec, PluginManifest};
use crate::domain::plugin::ResolvedConfig;
use crate::domain::registry::observers::discovery::DiscoveryHandle;
use crate::infrastructure::drivers::transports::hid::{
    physical_path_stem, HidTransport, ReportFilter,
};
use crate::infrastructure::drivers::transports::usb::UsbCollection;
use crate::infrastructure::drivers::transports::usb::UsbSelector;

fn matches(spec: &DeviceSpec, handle: &DiscoveryHandle<'_>) -> bool {
    let Some(spec) = spec.hid() else {
        return false;
    };
    let DiscoveryHandle::Hid {
        vid,
        pid,
        usage_page,
        usage,
        interface_number,
        ..
    } = handle
    else {
        return false;
    };
    let pid_ok = spec.pids.is_empty() || spec.pids.contains(pid);
    (spec.any || spec.vid == Some(*vid))
        && pid_ok
        // hidapi reads usages from the report descriptor and reports zero when
        // it cannot parse one; zero matches any usage selector.
        && spec
            .usage_page
            .is_none_or(|u| *usage_page == 0 || u == *usage_page)
        && spec.usage.is_none_or(|u| *usage == 0 || u == *usage)
        && spec.interface.is_none_or(|i| Some(i) == *interface_number)
}

fn open(
    manifest: &PluginManifest,
    handle: &DiscoveryHandle<'_>,
    _config: &ResolvedConfig,
    granted: &[halod_shared::types::Permission],
    limit: Option<halod_shared::types::WriteRateLimit>,
) -> Result<PluginIo> {
    if !granted.contains(&halod_shared::types::Permission::Hid) {
        bail!("HID permission was not granted");
    }
    let DiscoveryHandle::Hid {
        path,
        vid,
        pid,
        serial,
        interface_number,
        ..
    } = handle
    else {
        bail!("plugin '{}' matched a non-HID handle", manifest.plugin_id);
    };
    let hid = manifest.transports.hid.clone().unwrap_or_default();
    // `report_size = 0` means raw passthrough (no report-id prepend, no padding):
    // the plugin builds the exact wire buffer itself.
    let report_size = (hid.report_size != 0).then_some(hid.report_size);
    let transport = if let Some(companion) = &hid.companion {
        let api = hidapi::HidApi::new()?;
        let serial = serial.filter(|value| !value.is_empty());
        // Twin receivers share vid/pid/interface and report no serial; only a
        // collection of the matched interface itself may carry its long replies.
        let interface = physical_path_stem(path);
        let companion_path = api
            .device_list()
            .filter(|device| device.vendor_id() == *vid && device.product_id() == *pid)
            .filter(|device| {
                interface_number.is_none_or(|interface| device.interface_number() == interface)
            })
            .filter(|device| serial.is_none_or(|value| device.serial_number() == Some(value)))
            .filter(|device| {
                device.usage_page() == companion.usage_page && device.usage() == companion.usage
            })
            .map(|device| device.path().to_string_lossy().into_owned())
            .find(|candidate| physical_path_stem(candidate) == interface);

        HidTransport::open_dual(
            path,
            companion_path.as_deref().unwrap_or(""),
            report_size,
            hid.timeout_ms,
            hid.feature_report,
            limit,
        )?
    } else {
        HidTransport::open(path, report_size, hid.timeout_ms, hid.feature_report, limit)?
    };
    let transport = transport.admitting(ReportFilter::new(
        manifest
            .device_for(handle)
            .and_then(DeviceSpec::hid)
            .and_then(|hid| hid.event_report_ids.clone()),
    ));
    let usb = if manifest.transports.usb.is_some() {
        Some(super::usb::open_usb(
            manifest,
            UsbSelector {
                vid: *vid,
                pid: *pid,
                serial: serial.map(str::to_owned),
                index: handle_idx(handle),
                ..Default::default()
            },
            granted,
            limit,
        )? as Arc<dyn UsbCollection>)
    } else {
        None
    };
    Ok(PluginIo::Stream {
        transport: Arc::new(transport),
        usb,
    })
}

fn handle_idx(handle: &DiscoveryHandle<'_>) -> usize {
    match handle {
        DiscoveryHandle::Hid { idx, .. } => *idx,
        _ => 0,
    }
}

fn id_suffix(handle: &DiscoveryHandle<'_>) -> String {
    match handle {
        DiscoveryHandle::Hid {
            serial: Some(s), ..
        } => (*s).to_owned(),
        // `idx` counts within one (vid, pid), so it alone collides across two
        // serial-less models of the same plugin (e.g. a wireless receiver and a
        // direct-USB headset both landing on 0).
        DiscoveryHandle::Hid { pid, idx, .. } => format!("{pid:04x}-{idx}"),
        _ => "0".to_owned(),
    }
}

pub(super) const DESCRIPTOR: PluginTransportDescriptor = PluginTransportDescriptor::Discovered {
    kind: "hid",
    open,
    discovery: Discovery {
        matches,
        id_suffix,
        validate: accept_spec,
    },
};

#[cfg(test)]
mod tests {
    use super::*;

    fn hid(pid: u16, serial: Option<&'static str>, idx: usize) -> DiscoveryHandle<'static> {
        DiscoveryHandle::Hid {
            vid: 0x1234,
            pid,
            path: "",
            serial,
            idx,
            usage_page: 0,
            usage: 0,
            interface_number: Some(2),
        }
    }

    #[test]
    fn serial_less_models_of_one_plugin_get_distinct_ids() {
        // Two serial-less models: both are idx 0 within their own (vid, pid).
        assert_ne!(
            id_suffix(&hid(0x1111, None, 0)),
            id_suffix(&hid(0x2222, None, 0))
        );
    }

    #[test]
    fn same_model_instances_stay_distinct() {
        assert_ne!(
            id_suffix(&hid(0x1111, None, 0)),
            id_suffix(&hid(0x1111, None, 1))
        );
    }

    #[test]
    fn serial_identifies_the_device_across_reenumeration() {
        assert_eq!(
            id_suffix(&hid(0x1111, Some("ABC123"), 0)),
            id_suffix(&hid(0x1111, Some("ABC123"), 3))
        );
    }
}
