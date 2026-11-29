use std::{path::Path, process::Command};

use cursive::{
    Cursive,
    view::{Resizable, Scrollable},
    views::{Dialog, LinearLayout, RadioButton, RadioGroup, TextView},
};

use crate::config_builder::{BridgeMode, CURRENT_CONFIG};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InterfaceOption {
    pub name: String,
    pub label: String,
}

pub fn get_interfaces() -> anyhow::Result<Vec<String>> {
    Ok(get_interface_options()?
        .into_iter()
        .map(|iface| iface.name)
        .collect())
}

pub fn get_interface_options() -> anyhow::Result<Vec<InterfaceOption>> {
    let mut interfaces = nix::ifaddrs::getifaddrs()?
        .filter(|iface| interface_supports_lqos(&iface.interface_name).is_ok())
        .map(|iface| iface.interface_name)
        .collect::<Vec<_>>();
    interfaces.sort();
    interfaces.dedup();
    let mut options: Vec<InterfaceOption> = interfaces
        .into_iter()
        .map(|name| InterfaceOption {
            label: interface_label(&name),
            name,
        })
        .collect();
    // Card #1: the ports setup already bound to DPDK have no netdev, so the
    // list above cannot see them. Offer them under their configured names.
    for bound in bound_interface_options(&bound_facts()) {
        if !options.iter().any(|o| o.name == bound.name) {
            options.push(bound);
        }
    }
    Ok(options)
}

/// The facts [`bound_interface_options`] decides over, gathered once from the
/// host: the effective WAN/LAN pair (systemd's env order), each BDF's current
/// driver, and the configured names.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BoundFacts {
    /// `(role, bdf, current driver, configured name)` for WAN then LAN.
    pub ports: Vec<(&'static str, String, Option<String>, Option<String>)>,
}

fn bound_facts() -> BoundFacts {
    let config = lqos_config::load_config().ok();
    // A two-port bridge names WAN and LAN; on-a-stick names one interface
    // that is both (review finding 6: that port was never offered).
    let names = config.as_ref().and_then(|c| {
        c.bridge
            .as_ref()
            .map(|b| (b.to_internet.clone(), b.to_network.clone()))
            .or_else(|| {
                c.single_interface
                    .as_ref()
                    .map(|si| (si.interface.clone(), si.interface.clone()))
            })
    });
    let mut ports = Vec::new();
    for (role, key) in [("WAN", "LQOS_DPDK_WAN_BDF"), ("LAN", "LQOS_DPDK_LAN_BDF")] {
        let Some(bdf) = lqos_setup::bootstrap::bridge_env_value(key) else {
            continue;
        };
        let driver = lqos_setup::port_class::driver_of_bdf(&bdf);
        let name = names.as_ref().map(|(wan, lan)| {
            if role == "WAN" { wan.clone() } else { lan.clone() }
        });
        ports.push((role, bdf, driver, name.filter(|n| !n.is_empty())));
    }
    BoundFacts { ports }
}

/// Card #1 (pure): a port is offered as "bound" only when the EFFECTIVE pair
/// names it, its CURRENT driver is a DPDK driver, and the config names it. A
/// role is never taken from the role-keyed bind STATE (card R4).
pub fn bound_interface_options(facts: &BoundFacts) -> Vec<InterfaceOption> {
    facts
        .ports
        .iter()
        .filter_map(|(role, bdf, driver, name)| {
            let driver = driver.as_deref()?;
            if !lqos_setup::nic_bind::is_dpdk_driver(driver) {
                return None;
            }
            let name = name.clone()?;
            Some(InterfaceOption {
                label: format!("{name} - bound to DPDK ({role}, {bdf}, in use by the bridge)"),
                name,
            })
        })
        .collect()
}

/// Card #2: one line per network device the list above does NOT offer, with
/// the reason, so a missing NIC is never a silent mystery.
pub fn hidden_interface_reasons() -> Vec<String> {
    let mut reasons = Vec::new();
    let offered: Vec<String> = get_interface_options()
        .map(|opts| opts.into_iter().map(|o| o.name).collect())
        .unwrap_or_default();
    // Hardware netdevs that exist but were filtered out.
    if let Ok(entries) = std::fs::read_dir("/sys/class/net") {
        let mut names: Vec<String> = entries
            .flatten()
            .filter_map(|e| e.file_name().to_str().map(str::to_string))
            .filter(|n| Path::new("/sys/class/net").join(n).join("device").exists())
            .collect();
        names.sort();
        for name in names {
            if offered.contains(&name) {
                continue;
            }
            if let Err(why) = interface_supports_lqos(&name) {
                reasons.push(format!("{name}: {why}"));
            } else if Path::new("/sys/class/net").join(&name).join("master").exists() {
                reasons.push(format!("{name}: enslaved to a bond or bridge"));
            }
        }
    }
    // PCI network functions with no netdev.
    let pair = bound_facts().ports;
    let bound_bdfs: Vec<String> = pair
        .iter()
        .filter(|(_, _, _, name)| name.as_ref().is_some_and(|n| offered.contains(n)))
        .map(|(_, bdf, _, _)| bdf.clone())
        .collect();
    if let Ok(entries) = std::fs::read_dir("/sys/bus/pci/devices") {
        let mut bdfs: Vec<String> = entries
            .flatten()
            .filter_map(|e| e.file_name().to_str().map(str::to_string))
            .collect();
        bdfs.sort();
        for bdf in bdfs {
            let dev = Path::new("/sys/bus/pci/devices").join(&bdf);
            let class = std::fs::read_to_string(dev.join("class")).unwrap_or_default();
            if !class.trim().starts_with("0x02") || pci_has_netdev(&dev) {
                continue;
            }
            // sysfs BDFs are lowercase; an operator-written env may not be.
            if bound_bdfs.iter().any(|b| b.eq_ignore_ascii_case(&bdf)) {
                continue;
            }
            let role = pair
                .iter()
                .find(|(_, b, _, _)| b.eq_ignore_ascii_case(&bdf))
                .map(|(role, _, _, _)| *role);
            let reason =
                hidden_pci_reason(lqos_setup::port_class::driver_of_bdf(&bdf).as_deref(), role);
            reasons.push(format!("{bdf}: {reason}"));
        }
    }
    reasons
}

/// True when a PCI function has a kernel netdev: `<dev>/net` for most NICs, or
/// `<dev>/virtioN/net` for virtio, whose netdev hangs off the virtio device one
/// level down. Missing the virtio case listed every virtio NIC as "created no
/// network interface".
pub fn pci_has_netdev(dev: &Path) -> bool {
    if dev.join("net").exists() {
        return true;
    }
    std::fs::read_dir(dev)
        .map(|entries| {
            entries.flatten().any(|entry| {
                entry.file_name().to_string_lossy().starts_with("virtio")
                    && entry.path().join("net").exists()
            })
        })
        .unwrap_or(false)
}

/// Card #2 (pure): why a PCI network function without a netdev is not offered.
pub fn hidden_pci_reason(driver: Option<&str>, pair_role: Option<&str>) -> String {
    match driver {
        Some(d) if lqos_setup::nic_bind::is_dpdk_driver(d) && pair_role.is_some() => format!(
            "bound to DPDK ({d}) as the bridge's {} port, but lqos.conf names no \
             interface for it; use \"Release bound ports\" below to choose ports \
             again",
            pair_role.unwrap_or_default()
        ),
        Some(d) if lqos_setup::nic_bind::is_dpdk_driver(d) => format!(
            "bound to DPDK ({d}) and not in the configured pair; release it with \
             `sudo lqos_setup bind-nics --unbind` to select it"
        ),
        Some(d) => format!("driver {d} created no network interface (see `dmesg`)"),
        None => "no kernel driver loaded (see `dmesg`; for Intel 82599/X520, an \
                 unsupported SFP+ module is a common cause)"
            .to_string(),
    }
}

/// Card #3 (pure): the default `(to_internet, to_network)` for an empty config:
/// two DIFFERENT interfaces when there are at least two.
pub fn default_bridge_pair(interfaces: &[InterfaceOption]) -> Option<(String, String)> {
    let first = interfaces.first()?.name.clone();
    let second = interfaces
        .iter()
        .find(|o| o.name != first)
        .map(|o| o.name.clone())
        .unwrap_or_else(|| first.clone());
    Some((first, second))
}

pub(crate) fn interface_supports_lqos(interface: &str) -> anyhow::Result<()> {
    let path = format!("/sys/class/net/{interface}/queues/");
    let sys_path = Path::new(&path);
    if !sys_path.exists() {
        return Err(anyhow::anyhow!(
            "/sys/class/net/{interface}/queues/ does not exist. Does this card only support one queue (not supported)?"
        ));
    }

    let mut counts = (0, 0);
    let paths = std::fs::read_dir(sys_path)?;
    for path in paths {
        if let Ok(path) = &path
            && path.path().is_dir()
            && let Some(filename) = path.path().file_name()
            && let Some(filename) = filename.to_str()
        {
            if filename.starts_with("rx-") {
                counts.0 += 1;
            } else if filename.starts_with("tx-") {
                counts.1 += 1;
            }
        }
    }

    if counts.0 == 0 || counts.1 == 0 {
        return Err(anyhow::anyhow!(
            "Interface {} does not have both RX and TX queues.",
            interface
        ));
    }
    if counts.0 == 1 || counts.1 == 1 {
        return Err(anyhow::anyhow!(
            "Interface {} only has one RX or TX queue. This is not supported.",
            interface
        ));
    }

    Ok(())
}

fn interface_label(interface: &str) -> String {
    let mut parts = vec![interface.to_string()];
    if let Some(speed) = interface_speed_label(interface) {
        parts.push(speed);
    }
    if let Some(kind) = interface_kind_label(interface) {
        parts.push(kind);
    }
    parts.join(" - ")
}

fn interface_speed_label(interface: &str) -> Option<String> {
    let path = Path::new("/sys/class/net").join(interface).join("speed");
    let raw = std::fs::read_to_string(path).ok()?;
    let speed = raw.trim().parse::<u64>().ok()?;
    if speed == 0 || speed == u32::MAX as u64 || speed == u64::MAX {
        return None;
    }

    let label = match speed {
        1000 => "1G".to_string(),
        2500 => "2.5G".to_string(),
        5000 => "5G".to_string(),
        10000 => "10G".to_string(),
        25000 => "25G".to_string(),
        40000 => "40G".to_string(),
        50000 => "50G".to_string(),
        100000 => "100G".to_string(),
        value if value >= 1000 && value % 1000 == 0 => format!("{}G", value / 1000),
        value => format!("{value}M"),
    };
    Some(label)
}

fn interface_kind_label(interface: &str) -> Option<String> {
    if let Some(port) = interface_port_label(interface) {
        return Some(port);
    }

    let driver_path = Path::new("/sys/class/net")
        .join(interface)
        .join("device/driver");
    if let Ok(target) = std::fs::read_link(driver_path)
        && let Some(driver) = target.file_name().and_then(|name| name.to_str())
    {
        return Some(driver.to_string());
    }

    let device_path = Path::new("/sys/class/net").join(interface).join("device");
    if !device_path.exists() {
        return Some("virtual".to_string());
    }

    None
}

fn interface_port_label(interface: &str) -> Option<String> {
    let output = Command::new("ethtool").arg(interface).output().ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    for line in stdout.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        if key.trim() != "Port" {
            continue;
        }
        return normalize_port_label(value.trim());
    }
    None
}

fn normalize_port_label(port: &str) -> Option<String> {
    match port {
        "FIBRE" => Some("fiber".to_string()),
        "Twisted Pair" => Some("RJ45".to_string()),
        "Direct Attach Copper" => Some("DAC".to_string()),
        "Backplane" => Some("backplane".to_string()),
        "AUI" | "MII" | "BNC" => Some(port.to_ascii_lowercase()),
        "Other" | "Unknown" | "Internal" => None,
        _ if port.is_empty() => None,
        _ => Some(port.to_string()),
    }
}

fn build_interface_list(
    interfaces: &[InterfaceOption],
    group: &mut RadioGroup<String>,
    active: String,
) -> Vec<RadioButton<String>> {
    let mut buttons = Vec::new();
    for iface in interfaces {
        if iface.name != active {
            buttons.push(group.button(iface.name.clone(), iface.label.clone()));
        } else {
            let mut button = group.button(iface.name.clone(), iface.label.clone());
            button.select();
            buttons.push(button);
        }
    }
    buttons
}

fn build_layout() -> LinearLayout {
    let bridge_mode = CURRENT_CONFIG.lock().bridge_mode;
    match bridge_mode {
        BridgeMode::Linux => {
            let interfaces = get_interface_options().expect("Failed to get interfaces");

            // Empty fields default to two DIFFERENT interfaces (card #3).
            if let Some((wan, lan)) = default_bridge_pair(&interfaces) {
                let mut config = CURRENT_CONFIG.lock();
                if config.to_internet.is_empty() {
                    config.to_internet = wan;
                }
                if config.to_network.is_empty() {
                    config.to_network = if lan != config.to_internet {
                        lan
                    } else {
                        interfaces
                            .iter()
                            .map(|o| o.name.clone())
                            .find(|n| *n != config.to_internet)
                            .unwrap_or(lan)
                    };
                }
            }

            // Build up the Internet interface selection list
            let mut internet_group = RadioGroup::new().on_change(|_s, iface: &String| {
                let mut config = CURRENT_CONFIG.lock();
                config.to_internet = iface.to_string();
            });
            let internet_buttons = build_interface_list(
                &interfaces,
                &mut internet_group,
                CURRENT_CONFIG.lock().to_internet.clone(),
            );
            let mut internet_layout = LinearLayout::vertical();
            internet_layout.add_child(TextView::new("To Internet:"));
            for button in internet_buttons {
                internet_layout.add_child(button);
            }

            // Build up the Network interface selection list
            let mut network_group = RadioGroup::new().on_change(|_s, iface: &String| {
                let mut config = CURRENT_CONFIG.lock();
                config.to_network = iface.to_string();
            });
            let network_buttons = build_interface_list(
                &interfaces,
                &mut network_group,
                CURRENT_CONFIG.lock().to_network.clone(),
            );
            let mut network_layout = LinearLayout::vertical();
            network_layout.add_child(TextView::new("To Network:"));
            for button in network_buttons {
                network_layout.add_child(button);
            }

            LinearLayout::horizontal()
                // Left panel: To Internet
                .child(internet_layout)
                // Spacer between columns
                .child(TextView::new(" "))
                // Right panel: To Network
                .child(network_layout)
        }
        BridgeMode::Single => {
            let interfaces = get_interface_options().expect("Failed to get interfaces");

            // If the configuration has empty interface field, set it to the first available interface
            {
                let mut config = CURRENT_CONFIG.lock();
                if config.to_internet.is_empty() && !interfaces.is_empty() {
                    config.to_internet = interfaces[0].name.clone();
                }
            }

            let mut internet_group = RadioGroup::new().on_change(|_s, iface: &String| {
                let mut config = CURRENT_CONFIG.lock();
                config.to_internet = iface.to_string();
            });
            let internet_buttons = build_interface_list(
                &interfaces,
                &mut internet_group,
                CURRENT_CONFIG.lock().to_internet.clone(),
            );
            let mut internet_layout = LinearLayout::vertical();
            internet_layout.add_child(TextView::new("To Internet:"));
            for button in internet_buttons {
                internet_layout.add_child(button);
            }

            let (internet_vlan, network_vlan) = {
                let config = CURRENT_CONFIG.lock();
                (config.internet_vlan, config.network_vlan)
            };
            let vlan_layout = LinearLayout::vertical()
                .child(TextView::new("Internet VLAN:"))
                .child(
                    cursive::views::EditView::new()
                        .content(internet_vlan.to_string())
                        .on_edit(|s, content, _cursor| {
                            if content.is_empty() {
                                return;
                            }
                            if let Ok(vlan) = content.parse::<u32>() {
                                let mut config = CURRENT_CONFIG.lock();
                                config.internet_vlan = vlan;
                            } else {
                                s.add_layer(Dialog::info("Invalid VLAN number"));
                            }
                        })
                        .fixed_width(15),
                )
                .child(TextView::new("Network VLAN:"))
                .child(
                    cursive::views::EditView::new()
                        .content(network_vlan.to_string())
                        .on_edit(|s, content, _cursor| {
                            if content.is_empty() {
                                return;
                            }
                            if let Ok(vlan) = content.parse::<u32>() {
                                let mut config = CURRENT_CONFIG.lock();
                                config.network_vlan = vlan;
                            } else {
                                s.add_layer(Dialog::info("Invalid VLAN number"));
                            }
                        })
                        .fixed_width(15),
                );

            LinearLayout::horizontal()
                // Left panel: Single Interface
                .child(internet_layout)
                // Spacer between columns
                .child(TextView::new(" "))
                // Right panel: VLAN selection
                .child(vlan_layout)
        }
    }
}

pub fn interface_menu(s: &mut Cursive) {
    get_interfaces().expect("Failed to get interfaces");
    let hidden = hidden_interface_reasons();
    let mut body = LinearLayout::vertical().child(build_layout());
    if !hidden.is_empty() {
        body.add_child(TextView::new("\nNot shown:"));
        for line in hidden {
            body.add_child(TextView::new(format!("  {line}")));
        }
    }
    let any_bound = bound_facts().ports.iter().any(|(_, _, driver, _)| {
        driver
            .as_deref()
            .is_some_and(lqos_setup::nic_bind::is_dpdk_driver)
    });
    let mut dialog = Dialog::around(body).title("Select Interfaces");
    if any_bound {
        // Card #224 follow-up #3: re-selecting ports on a bound box needs the
        // ports handed back to the kernel first. Offer it here, in one step.
        dialog.add_button("Release bound ports", confirm_release_ports);
    }
    s.add_layer(
        dialog
            .button("OK", |s| {
                // Card #3: refuse a same-port two-port bridge right here.
                let same = {
                    let config = CURRENT_CONFIG.lock();
                    !matches!(config.bridge_mode, BridgeMode::Single)
                        && !config.to_internet.is_empty()
                        && config.to_internet == config.to_network
                };
                if same {
                    s.add_layer(Dialog::info(
                        "'To Internet' and 'To Network' are the same interface. A two-port \
                         bridge needs two different interfaces.",
                    ));
                    return;
                }
                s.pop_layer();
            })
            .full_screen(),
    );
}

/// Ask before stopping the bridge: releasing the ports stops shaping until the
/// operator saves a selection and the bridge restarts.
fn confirm_release_ports(s: &mut Cursive) {
    s.add_layer(
        Dialog::around(TextView::new(
            "Release the dataplane ports so you can choose different ones?\n\n\
             This stops libreqos-bridge (traffic is NOT shaped until setup is saved \
             and the bridge starts again) and hands both ports back to their kernel \
             drivers. They then appear in the list under their normal names.",
        ))
        .title("Release bound ports")
        .button("Cancel", |s| {
            s.pop_layer();
        })
        .button("Release", |s| {
            s.pop_layer();
            let report = release_bound_ports();
            s.add_layer(
                Dialog::around(TextView::new(report).scrollable())
                    .title("Release bound ports")
                    .button("OK", |s| {
                        // Reopen the menu so the released ports are listed.
                        s.pop_layer();
                        s.pop_layer();
                        interface_menu(s);
                    }),
            );
        }),
    );
}

/// Stop the bridge, then run this binary's own `bind-nics --unbind` (the one
/// restore path, with its original-driver precedence). Returns a report.
///
/// The unbind runs ONLY after the bridge stopped: pulling a port from under a
/// running DPDK process can hang the device (review finding 2).
fn release_bound_ports() -> String {
    let stop = Command::new("systemctl")
        .args(["stop", "libreqos-bridge.service"])
        .output();
    let mut report = match stop {
        Ok(out) if out.status.success() => String::from("Stopped libreqos-bridge.\n"),
        Ok(out) => return release_stop_failed(&String::from_utf8_lossy(&out.stderr)),
        Err(err) => return release_stop_failed(&format!("unable to run systemctl: {err}")),
    };
    let exe = std::env::current_exe().unwrap_or_else(|_| "lqos_setup".into());
    match Command::new(exe).args(["bind-nics", "--unbind"]).output() {
        Ok(out) => {
            report.push_str(String::from_utf8_lossy(&out.stdout).trim());
            report.push('\n');
            report.push_str(String::from_utf8_lossy(&out.stderr).trim());
            if out.status.success() {
                report.push_str("\nPorts released. Choose the new ports, then save setup.");
            } else {
                report.push_str(RELEASE_UNBIND_FAILED);
            }
        }
        Err(err) => {
            report.push_str(&format!("Unable to run bind-nics --unbind: {err}"));
            report.push_str(RELEASE_UNBIND_FAILED);
        }
    }
    report
}

/// The bridge is stopped but the unbind did not finish: say exactly that.
const RELEASE_UNBIND_FAILED: &str = "\nRelease failed. libreqos-bridge is stopped, and a port \
may already be back on its kernel driver. See the messages above. To go back to \
shaping without changing ports: sudo systemctl start libreqos-bridge";

/// The report when the bridge did not stop. Nothing was unbound.
fn release_stop_failed(detail: &str) -> String {
    format!(
        "systemctl stop libreqos-bridge failed: {}\n\nThe ports were NOT released: they \
         stay bound while the bridge may still be using them. Nothing was changed. Check \
         'systemctl status libreqos-bridge', then try again.",
        detail.trim()
    )
}

#[cfg(test)]
mod bound_port_tests {
    //! Card setup_bound_ports_and_boot_gate #1-#3 (pure decisions).
    use super::{
        BoundFacts, InterfaceOption, bound_interface_options, default_bridge_pair,
        hidden_pci_reason, pci_has_netdev,
    };

    fn facts(wan_drv: Option<&str>, names: bool) -> BoundFacts {
        BoundFacts {
            ports: vec![
                (
                    "WAN",
                    "0000:65:00.0".into(),
                    wan_drv.map(str::to_string),
                    names.then(|| "enp101s0f0".to_string()),
                ),
                (
                    "LAN",
                    "0000:65:00.1".into(),
                    Some("vfio-pci".into()),
                    names.then(|| "enp101s0f1".to_string()),
                ),
            ],
        }
    }

    #[test]
    fn a_vfio_bound_configured_pair_is_offered_and_labelled() {
        let opts = bound_interface_options(&facts(Some("vfio-pci"), true));
        let names: Vec<_> = opts.iter().map(|o| o.name.as_str()).collect();
        assert_eq!(names, ["enp101s0f0", "enp101s0f1"]);
        assert!(opts[0].label.contains("bound to DPDK (WAN, 0000:65:00.0"), "{}", opts[0].label);
    }

    #[test]
    fn a_kernel_bound_or_unnamed_port_is_not_offered_as_bound() {
        // Still on its kernel driver: the live list offers it, not this one.
        let opts = bound_interface_options(&facts(Some("ixgbe"), true));
        assert_eq!(opts.len(), 1, "only the vfio LAN");
        // Cold/first-tick: bound, but no lqos.conf names -> nothing to offer.
        assert!(bound_interface_options(&facts(Some("vfio-pci"), false)).is_empty());
        assert!(bound_interface_options(&BoundFacts::default()).is_empty());
    }

    #[test]
    fn hidden_reasons_name_the_cause() {
        assert!(hidden_pci_reason(Some("vfio-pci"), Some("WAN")).contains("bridge's WAN port"));
        assert!(hidden_pci_reason(Some("vfio-pci"), None).contains("bind-nics --unbind"));
        assert!(hidden_pci_reason(None, None).contains("SFP+"));
        assert!(hidden_pci_reason(Some("ixgbe"), None).contains("no network interface"));
    }

    fn opt(name: &str) -> InterfaceOption {
        InterfaceOption {
            name: name.into(),
            label: name.into(),
        }
    }

    #[test]
    fn defaults_pick_two_different_ports() {
        assert_eq!(
            default_bridge_pair(&[opt("a"), opt("b")]),
            Some(("a".into(), "b".into()))
        );
        assert_eq!(default_bridge_pair(&[opt("a")]), Some(("a".into(), "a".into())));
        assert_eq!(default_bridge_pair(&[]), None);
    }

    /// A virtio NIC's netdev is `<dev>/virtio0/net`; a plain NIC's is
    /// `<dev>/net`; a bound port has neither.
    #[test]
    fn virtio_netdevs_are_found_one_level_down() {
        let root = std::env::temp_dir().join(format!("lqos-netdev-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let virtio = root.join("0000:00:13.0");
        std::fs::create_dir_all(virtio.join("virtio1/net/ens19")).unwrap();
        let plain = root.join("0000:65:00.0");
        std::fs::create_dir_all(plain.join("net/enp101s0f0")).unwrap();
        let bound = root.join("0000:65:00.1");
        std::fs::create_dir_all(&bound).unwrap();
        assert!(pci_has_netdev(&virtio));
        assert!(pci_has_netdev(&plain));
        assert!(!pci_has_netdev(&bound));
        let _ = std::fs::remove_dir_all(&root);
    }
}

