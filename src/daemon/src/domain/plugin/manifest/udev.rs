// SPDX-License-Identifier: GPL-3.0-or-later
//! Deterministic Linux udev rules derived from plugin hardware declarations.

use std::collections::{BTreeMap, BTreeSet};

use super::PluginManifest;

/// The shipped file is regenerated on every release, so its baseline is
/// everything before the generated section marker.
const SHIPPED_RULES: &str = include_str!("../../../../../../udev/60-halod.rules");
const GENERATED_MARKER: &str =
    "# ─── Plugin devices (generated) ──────────────────────────────────────────────";

fn baseline_rules() -> &'static str {
    SHIPPED_RULES
        .split_once(GENERATED_MARKER)
        .map_or(SHIPPED_RULES, |(baseline, _)| baseline)
        .trim_end()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum NodeKind {
    Hidraw,
    BluetoothHidraw,
    Usb,
}

impl NodeKind {
    fn render(self, vid: u16, pid: Option<u16>) -> String {
        let product = pid.map_or_else(String::new, |pid| {
            format!(", ATTRS{{idProduct}}==\"{pid:04x}\"")
        });
        let selector = match self {
            Self::Hidraw => {
                format!("KERNEL==\"hidraw*\", ATTRS{{idVendor}}==\"{vid:04x}\"{product}")
            }
            Self::BluetoothHidraw => {
                format!("KERNEL==\"hidraw*\", KERNELS==\"{BLUETOOTH_BUS}:{vid:04X}:*\"")
            }
            Self::Usb => format!("SUBSYSTEM==\"usb\", ATTRS{{idVendor}}==\"{vid:04x}\"{product}"),
        };
        format!("{selector}, TAG+=\"uaccess\"")
    }
}

type RuleKey = (NodeKind, u16, Option<u16>);

/// Bluetooth HID nodes have no USB parent carrying `idVendor`; their HID
/// parent is named `<bus>:<VID>:<PID>.<instance>` in uppercase hex.
const BLUETOOTH_BUS: &str = "0005";

/// Assemble daemon-owned baseline rules with access rules inferred from the
/// same scoped HID/USB/SMBus declarations that bound each plugin at runtime.
pub fn assemble(manifests: &[PluginManifest]) -> String {
    let mut rules: BTreeMap<RuleKey, BTreeSet<String>> = BTreeMap::new();
    let mut chipset_i2c = BTreeSet::new();
    let mut gpu_i2c: BTreeMap<u16, BTreeSet<String>> = BTreeMap::new();
    for manifest in manifests.iter().filter(|manifest| {
        manifest.platforms.is_empty() || manifest.platforms.iter().any(|p| p == "linux")
    }) {
        let label = format!("{} ({})", manifest.display_name(), manifest.plugin_id);
        let raw_usb = manifest.transports.usb.is_some();
        let vendor_wide = manifest
            .transports
            .hid
            .as_ref()
            .is_some_and(|hid| hid.udev_vendor_wide);
        let hidraw_pid = |pid: u16| (!vendor_wide).then_some(pid);

        for device in &manifest.devices {
            if let Some(hid) = device.hid() {
                if let Some(vid) = hid.vid {
                    if vendor_wide {
                        insert(&mut rules, (NodeKind::Hidraw, vid, None), &label);
                        insert(&mut rules, (NodeKind::BluetoothHidraw, vid, None), &label);
                    }
                    for pid in hid.pids.iter().copied() {
                        insert(&mut rules, (NodeKind::Hidraw, vid, hidraw_pid(pid)), &label);
                        if raw_usb {
                            insert(&mut rules, (NodeKind::Usb, vid, Some(pid)), &label);
                        }
                    }
                }
            }
            if let Some(usb) = device.usb() {
                for &pid in &usb.pids {
                    insert(&mut rules, (NodeKind::Usb, usb.vid, Some(pid)), &label);
                }
            }
            if let Some(smbus) = device.smbus() {
                match smbus.bus.as_str() {
                    "chipset" => {
                        chipset_i2c.insert(label.clone());
                    }
                    "gpu" => {
                        for vendor in smbus.pci_match.iter().filter_map(|pci| pci.vendor) {
                            gpu_i2c.entry(vendor).or_default().insert(label.clone());
                        }
                    }
                    _ => {}
                }
            }
        }

        if let Some(usb) = &manifest.transports.usb {
            for device in &usb.devices {
                if let (Some(vid), Some(pid)) = (device.vid, device.pid) {
                    insert(&mut rules, (NodeKind::Usb, vid, Some(pid)), &label);
                }
            }
        }
    }

    let mut output = baseline_rules().to_owned();
    if !rules.is_empty() || !chipset_i2c.is_empty() || !gpu_i2c.is_empty() {
        output.push_str("\n\n");
        output.push_str(GENERATED_MARKER);
        output.push('\n');
        for ((kind, vid, pid), plugins) in rules {
            output.push_str("\n# ");
            output.push_str(&plugins.into_iter().collect::<Vec<_>>().join(", "));
            output.push('\n');
            output.push_str(&kind.render(vid, pid));
            output.push('\n');
        }
        if !chipset_i2c.is_empty() {
            output.push_str("\n# ");
            output.push_str(&chipset_i2c.into_iter().collect::<Vec<_>>().join(", "));
            output.push_str(" — chipset SMBus\n");
            output.push_str(
                "SUBSYSTEM==\"i2c-dev\", DRIVERS==\"i801_smbus|piix4_smbus\", GROUP=\"halod\", MODE=\"0660\"\n",
            );
        }
        for (vendor, plugins) in gpu_i2c {
            output.push_str("\n# ");
            output.push_str(&plugins.into_iter().collect::<Vec<_>>().join(", "));
            output.push_str(" — GPU SMBus\n");
            output.push_str(&format!(
                "SUBSYSTEM==\"i2c-dev\", ATTRS{{vendor}}==\"0x{vendor:04x}\", GROUP=\"halod\", MODE=\"0660\"\n"
            ));
        }
    } else {
        output.push('\n');
    }
    output
}

pub fn status(rules: &str, manifests: &[PluginManifest]) -> halod_shared::types::UdevRulesStatus {
    #[cfg(target_os = "linux")]
    {
        const PATHS: &[&str] = &[
            "/etc/udev/rules.d/60-halod.rules",
            "/run/udev/rules.d/60-halod.rules",
            "/usr/local/lib/udev/rules.d/60-halod.rules",
            "/usr/lib/udev/rules.d/60-halod.rules",
            "/lib/udev/rules.d/60-halod.rules",
        ];
        status_at_paths(rules, manifests, PATHS.iter().map(std::path::Path::new))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (rules, manifests);
        halod_shared::types::UdevRulesStatus::default()
    }
}

#[cfg(any(target_os = "linux", test))]
fn status_at_paths<'a>(
    rules: &str,
    manifests: &[PluginManifest],
    paths: impl IntoIterator<Item = &'a std::path::Path>,
) -> halod_shared::types::UdevRulesStatus {
    let installed = paths.into_iter().find_map(|path| {
        std::fs::read(path)
            .ok()
            .map(|contents| (path.display().to_string(), contents))
    });
    let generated_rule_count = device_rule_count(rules);
    let mut contributing_plugin_ids = manifests
        .iter()
        .filter(|manifest| device_rule_count(&assemble(std::slice::from_ref(manifest))) > 0)
        .map(|manifest| manifest.plugin_id.clone())
        .collect::<Vec<_>>();
    contributing_plugin_ids.sort();
    let missing_rules_by_plugin = manifests
        .iter()
        .filter_map(|manifest| {
            let plugin_rules = assemble(std::slice::from_ref(manifest));
            let required = generated_device_rules(&plugin_rules);
            let missing = installed.as_ref().map_or_else(
                || required.iter().map(|rule| (*rule).to_owned()).collect(),
                |(_, contents)| {
                    let installed = String::from_utf8_lossy(contents);
                    required
                        .iter()
                        .filter(|rule| !installed.lines().any(|line| line == **rule))
                        .map(|rule| (*rule).to_owned())
                        .collect::<Vec<_>>()
                },
            );
            (!missing.is_empty()).then(|| (manifest.plugin_id.clone(), missing))
        })
        .collect::<std::collections::BTreeMap<_, _>>();
    let plugins_requiring_update = missing_rules_by_plugin.keys().cloned().collect();
    match installed {
        Some((path, contents)) => halod_shared::types::UdevRulesStatus {
            supported: true,
            current: {
                let installed = String::from_utf8_lossy(&contents);
                generated_device_rules(rules)
                    .iter()
                    .all(|rule| installed.lines().any(|line| line == *rule))
            },
            installed_path: Some(path),
            generated_rule_count,
            plugins_requiring_update,
            missing_rules_by_plugin,
            contributing_plugin_ids,
        },
        None => halod_shared::types::UdevRulesStatus {
            supported: true,
            current: generated_rule_count == 0,
            installed_path: None,
            generated_rule_count,
            plugins_requiring_update,
            missing_rules_by_plugin,
            contributing_plugin_ids,
        },
    }
}

#[cfg(any(target_os = "linux", test))]
fn device_rule_count(rules: &str) -> usize {
    generated_device_rules(rules).len()
}

#[cfg(any(target_os = "linux", test))]
fn generated_device_rules(rules: &str) -> Vec<&str> {
    rules
        .lines()
        .filter(|line| {
            line.contains("ATTRS{idVendor}")
                || line.contains("KERNELS==")
                || line.starts_with("SUBSYSTEM==\"i2c-dev\"")
        })
        .collect()
}

fn insert(rules: &mut BTreeMap<RuleKey, BTreeSet<String>>, key: RuleKey, plugin: &str) {
    rules.entry(key).or_default().insert(plugin.to_owned());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::plugin::parse_manifest_from_dir;

    fn plugin(root: &std::path::Path, id: &str, manifest: &str) -> PluginManifest {
        let dir = root.join(id);
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(
            dir.join("plugin.yaml"),
            format!("id: {id}\nversion: 1.0.0\napi: \"1.0\"\n{manifest}"),
        )
        .unwrap();
        std::fs::write(dir.join("main.lua"), "return {}").unwrap();
        parse_manifest_from_dir(&dir).unwrap()
    }

    #[test]
    fn derives_hid_primary_usb_and_companion_rules() {
        let temp = tempfile::tempdir().unwrap();
        let manifest = plugin(
            temp.path(),
            "cooler",
            "name: Cooler\ndevices:\n  - vendor: Acme\n    model: One\n    match: { hid: { vid: 0x1234, pids: [0x0002, 0x0001] } }\ntransports:\n  hid: {}\n  usb:\n    devices:\n      - { id: primary, control: {} }\n      - { id: screen, vid: 0xabcd, pid: 0x0102, control: {} }\n",
        );

        let output = assemble(&[manifest]);
        assert!(output.contains(
            "KERNEL==\"hidraw*\", ATTRS{idVendor}==\"1234\", ATTRS{idProduct}==\"0001\""
        ));
        assert!(output
            .contains("SUBSYSTEM==\"usb\", ATTRS{idVendor}==\"1234\", ATTRS{idProduct}==\"0002\""));
        assert!(output
            .contains("SUBSYSTEM==\"usb\", ATTRS{idVendor}==\"abcd\", ATTRS{idProduct}==\"0102\""));
    }

    #[test]
    fn udev_vendor_wide_grants_hidraw_by_vendor_but_keeps_usb_per_product() {
        let temp = tempfile::tempdir().unwrap();
        let manifest = plugin(
            temp.path(),
            "logi",
            "devices:\n  - vendor: Logitech\n    model: Family\n    match: { hid: { vid: 0x046d, pids: [0xc547, 0xc095] } }\ntransports:\n  hid: { udev_vendor_wide: true }\n  usb:\n    devices:\n      - { id: primary, control: {} }\n",
        );

        let output = assemble(&[manifest]);
        let hidraw: Vec<_> = output
            .lines()
            .filter(|line| line.starts_with("KERNEL==\"hidraw*\""))
            .collect();
        assert_eq!(
            hidraw,
            [
                "KERNEL==\"hidraw*\", ATTRS{idVendor}==\"046d\", TAG+=\"uaccess\"",
                "KERNEL==\"hidraw*\", KERNELS==\"0005:046D:*\", TAG+=\"uaccess\"",
            ]
        );
        assert_eq!(
            output
                .matches("SUBSYSTEM==\"usb\", ATTRS{idVendor}==\"046d\", ATTRS{idProduct}")
                .count(),
            2
        );
        assert_eq!(device_rule_count(&output), 4);
    }

    #[test]
    fn only_vendor_wide_plugins_grant_bluetooth_hidraw() {
        let temp = tempfile::tempdir().unwrap();
        let manifest = plugin(
            temp.path(),
            "scoped",
            "devices:\n  - vendor: Acme\n    model: One\n    match: { hid: { vid: 0x046d, pid: 0xc547 } }\ntransports: { hid: {} }\n",
        );
        assert!(!assemble(&[manifest]).contains("KERNELS=="));
    }

    #[test]
    fn status_requires_the_vendor_wide_hidraw_rule() {
        let temp = tempfile::tempdir().unwrap();
        let manifest = plugin(
            temp.path(),
            "logi",
            "devices:\n  - vendor: Logitech\n    model: Receiver\n    match: { hid: { vid: 0x046d, pid: 0xc547 } }\ntransports: { hid: { udev_vendor_wide: true } }\n",
        );
        let installed = temp.path().join("installed.rules");
        std::fs::write(
            &installed,
            "KERNEL==\"hidraw*\", ATTRS{idVendor}==\"046d\", ATTRS{idProduct}==\"c547\", TAG+=\"uaccess\"\n",
        )
        .unwrap();
        let manifests = [manifest];
        let rules = assemble(&manifests);

        let stale = status_at_paths(&rules, &manifests, [installed.as_path()]);
        assert!(!stale.current);
        assert_eq!(stale.plugins_requiring_update, ["logi"]);

        std::fs::write(
            &installed,
            "KERNEL==\"hidraw*\", ATTRS{idVendor}==\"046d\", TAG+=\"uaccess\"\n",
        )
        .unwrap();
        let usb_only = status_at_paths(&rules, &manifests, [installed.as_path()]);
        assert_eq!(
            usb_only.missing_rules_by_plugin["logi"],
            ["KERNEL==\"hidraw*\", KERNELS==\"0005:046D:*\", TAG+=\"uaccess\""]
        );

        std::fs::write(&installed, &rules).unwrap();
        let current = status_at_paths(&rules, &manifests, [installed.as_path()]);
        assert!(current.current);
        assert_eq!(current.generated_rule_count, 2);
    }

    #[test]
    fn usb_match_family_emits_a_rule_per_pid_and_no_placeholder() {
        let temp = tempfile::tempdir().unwrap();
        let manifest = plugin(
            temp.path(),
            "usb_family",
            "devices:\n  - vendor: Acme\n    model: Family\n    match: { usb: { vid: 0x1234, pids: [0xAAAA, 0xBBBB] } }\n",
        );

        let output = assemble(&[manifest]);
        assert!(output
            .contains("SUBSYSTEM==\"usb\", ATTRS{idVendor}==\"1234\", ATTRS{idProduct}==\"aaaa\""));
        assert!(output
            .contains("SUBSYSTEM==\"usb\", ATTRS{idVendor}==\"1234\", ATTRS{idProduct}==\"bbbb\""));
        assert!(!output.contains("ATTRS{idProduct}==\"0000\""));
    }

    #[test]
    fn excludes_windows_only_plugins_and_deduplicates_rules() {
        let temp = tempfile::tempdir().unwrap();
        let linux = plugin(
            temp.path(),
            "linux_device",
            "devices:\n  - vendor: Acme\n    model: One\n    match: { hid: { vid: 1, pid: 2 } }\ntransports: { hid: {} }\n",
        );
        let also_linux = plugin(
            temp.path(),
            "also_linux_device",
            "devices:\n  - vendor: Acme\n    model: Two\n    match: { hid: { vid: 1, pid: 2 } }\ntransports: { hid: {} }\n",
        );
        let windows = plugin(
            temp.path(),
            "windows_device",
            "platforms: [windows]\ndevices:\n  - vendor: Acme\n    model: Win\n    match: { hid: { vid: 3, pid: 4 } }\ntransports: { hid: {} }\n",
        );

        let output = assemble(&[windows, also_linux, linux]);
        assert_eq!(output.matches("ATTRS{idProduct}==\"0002\"").count(), 1);
        assert!(!output.contains("ATTRS{idProduct}==\"0004\""));
    }

    #[test]
    fn baseline_hwmon_rule_is_driver_agnostic() {
        let output = assemble(&[]);
        assert!(output.contains("SUBSYSTEM==\"hwmon\""));
        assert!(output.contains("/sys%p/pwm[1-7]"));
        assert!(!output.contains("ATTR{name}"));
        assert!(!output.contains("SUBSYSTEM==\"i2c-dev\""));
    }

    #[test]
    fn derives_chipset_and_gpu_i2c_rules_from_smbus_matches() {
        let temp = tempfile::tempdir().unwrap();
        let manifest = plugin(
            temp.path(),
            "smbus_rgb",
            "devices:\n  - vendor: Acme\n    model: DRAM\n    match:\n      smbus: { bus: chipset, addresses: [0x70] }\n  - vendor: Acme\n    model: GPU\n    match:\n      smbus:\n        bus: gpu\n        addresses: [0x67]\n        pci_match:\n          - { vendor: 0x10de, sub_vendor: 0x1043 }\n          - { vendor: 0x1002, sub_vendor: 0x1043 }\n          - { vendor: 0x10de, sub_vendor: 0x19da }\n",
        );

        let output = assemble(&[manifest]);
        assert_eq!(
            output
                .matches("DRIVERS==\"i801_smbus|piix4_smbus\"")
                .count(),
            1
        );
        assert_eq!(output.matches("ATTRS{vendor}==\"0x10de\"").count(), 1);
        assert_eq!(output.matches("ATTRS{vendor}==\"0x1002\"").count(), 1);
        assert_eq!(output.matches("GROUP=\"halod\"").count(), 3);
        assert!(!output.contains("GROUP=\"i2c\""));
        assert_eq!(device_rule_count(&output), 3);
    }

    #[test]
    fn baseline_excludes_the_generated_section_of_the_shipped_file() {
        let baseline = assemble(&[]);
        assert!(!baseline.contains(GENERATED_MARKER));
        assert_eq!(device_rule_count(&baseline), 0);
        assert!(SHIPPED_RULES.starts_with(baseline.trim_end()));
    }

    #[test]
    fn status_rule_count_ignores_baseline_rules() {
        let rules = assemble(&[]);
        assert_eq!(device_rule_count(&rules), 0);
    }

    #[test]
    fn status_uses_first_installed_file_and_accepts_a_catalog_wide_superset() {
        let temp = tempfile::tempdir().unwrap();
        let first = plugin(
            temp.path(),
            "first",
            "devices:\n  - vendor: Acme\n    model: One\n    match: { hid: { vid: 1, pid: 2 } }\ntransports: { hid: {} }\n",
        );
        let second = plugin(
            temp.path(),
            "second",
            "devices:\n  - vendor: Acme\n    model: Two\n    match: { hid: { vid: 3, pid: 4 } }\ntransports: { hid: {} }\n",
        );
        let override_path = temp.path().join("etc.rules");
        let vendor_path = temp.path().join("usr.rules");
        let catalog_wide = assemble(&[first.clone(), second.clone()]);
        std::fs::write(&override_path, assemble(&[])).unwrap();
        std::fs::write(&vendor_path, &catalog_wide).unwrap();

        let installed = [first];
        let rules = assemble(&installed);
        let paths = [override_path.as_path(), vendor_path.as_path()];
        let stale = status_at_paths(&rules, &installed, paths);
        assert!(!stale.current);
        assert_eq!(stale.installed_path.as_deref(), override_path.to_str());

        std::fs::write(&override_path, &catalog_wide).unwrap();
        assert!(status_at_paths(&rules, &installed, paths).current);
        assert!(status_at_paths(&assemble(&[]), &[], paths).current);
    }

    #[test]
    fn status_identifies_only_plugins_with_missing_device_rules() {
        let temp = tempfile::tempdir().unwrap();
        let first = plugin(
            temp.path(),
            "first",
            "devices:\n  - vendor: Acme\n    model: One\n    match: { hid: { vid: 1, pid: 2 } }\ntransports: { hid: {} }\n",
        );
        let second = plugin(
            temp.path(),
            "second",
            "devices:\n  - vendor: Acme\n    model: Two\n    match: { hid: { vid: 3, pid: 4 } }\ntransports: { hid: {} }\n",
        );
        let installed_path = temp.path().join("installed.rules");
        std::fs::write(&installed_path, assemble(std::slice::from_ref(&first))).unwrap();

        let manifests = [first, second];
        let expected = assemble(&manifests);
        let status = status_at_paths(&expected, &manifests, [installed_path.as_path()]);

        assert!(!status.current);
        assert_eq!(status.plugins_requiring_update, ["second"]);
        assert_eq!(
            status.missing_rules_by_plugin["second"],
            generated_device_rules(&assemble(std::slice::from_ref(&manifests[1])))
        );
        assert_eq!(status.contributing_plugin_ids, ["first", "second"]);
    }
}
